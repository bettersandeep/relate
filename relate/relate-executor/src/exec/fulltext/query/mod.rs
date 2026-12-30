//! The fulltext query parser: Lucene-style clauses (`AND`/`OR`/`NOT`,
//! `+`/`-`/`!` clause modifiers, grouping parentheses `(...)` with optional
//! `^B` boosts, `field:(...)` field groups, `property:term`, `"exact phrase"`,
//! `term~N` fuzzy, `term*`/`te?m` wildcard, `term^B` boost) folded into a
//! typed [`Group`] tree the scanner ranks.
//!
//! The AST types live here; lexical scanning lives in [`scan`] and recursive
//! query parsing in [`parser`].
//!
//! The supported forms are the ones `docs/reference/cypher-syntax.md`
//! documents. Everything else Lucene accepts — ranges (`[a TO b]`,
//! `{a TO b}`), regular expressions (`/re/`), and phrase slop
//! (`"alpha beta"~N`) — is an authored syntax error naming the offending
//! character, never a silent flat-OR reading of the words it is built from
//! (ADR-0672, ADR-0805, ADR-0927).

mod parser;
mod scan;
#[cfg(test)]
mod tests;

use relate_core::Result;

use super::analyzer::{tokenize, PositionedToken};
use super::fold::fold;
use super::wildcard::Pattern;
use super::Analyzer;
use scan::{malformed, Fuzz, Suffix};

pub(super) use parser::parse;

/// How one parsed query clause takes part in its enclosing boolean group:
/// Lucene's `Occur` flags after `AND`/`OR`/`NOT` and `+`/`-`/`!` are folded
/// onto their neighbours.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Occur {
    Should,
    Must,
    MustNot,
}

/// One analyzed term inside an exact phrase beside its position offset from
/// the phrase's first kept term (`0` for the first, `1` for an adjacent
/// next term, larger when the analyzer dropped stop words between them).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PhraseTerm {
    pub(super) term: String,
    pub(super) offset: u32,
}

/// A non-empty exact phrase: its first term beside the remaining terms in
/// query order (always at least one follower when parsed from a multi-token
/// quoted term), so downstream scheduling and scoring never index `[0]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Phrase {
    pub(super) first: PhraseTerm,
    pub(super) rest: Vec<PhraseTerm>,
}

impl Phrase {
    pub(super) fn len(&self) -> usize {
        1 + self.rest.len()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &PhraseTerm> {
        std::iter::once(&self.first).chain(&self.rest)
    }

    /// Build an exact phrase from two or more positioned tokens in ascending
    /// position order, rebasing every follower's offset relative to `first`
    /// (`first.offset == 0`). Total over its type: a phrase always carries at
    /// least two terms.
    pub(super) fn from_positioned(
        first: PositionedToken,
        second: PositionedToken,
        rest: impl IntoIterator<Item = PositionedToken>,
    ) -> Self {
        let base = first.pos;
        let rest = std::iter::once(second)
            .chain(rest)
            .map(|token| {
                debug_assert!(
                    token.pos >= base,
                    "phrase token positions must be non-decreasing"
                );
                PhraseTerm {
                    term: token.term,
                    offset: token.pos - base,
                }
            })
            .collect();
        Self {
            first: PhraseTerm {
                term: first.term,
                offset: 0,
            },
            rest,
        }
    }

    /// Construct a `Phrase` fixture from `(term, offset)` pairs in ascending
    /// offset order starting at `0` — the one test builder shared across
    /// `query::tests` and `scoring::phrase`.
    #[cfg(test)]
    pub(super) fn from_test_terms(terms: &[(&str, u32)]) -> Self {
        let [first, second, rest @ ..] = terms else {
            panic!("test phrase needs at least two terms");
        };
        debug_assert_eq!(first.1, 0, "test phrase offsets must start at 0");
        let to_tok = |&(term, pos): &(&str, u32)| PositionedToken {
            term: term.to_string(),
            pos,
        };
        Self::from_positioned(to_tok(first), to_tok(second), rest.iter().map(to_tok))
    }
}

/// Which indexed terms a leaf clause matches.
#[derive(Debug, PartialEq)]
pub(super) enum Target {
    /// Exactly this analyzed term.
    Term(String),
    /// Every indexed term within `edits` edits of `term` (`term~n`).
    Fuzzy { term: String, edits: u8 },
    /// Every indexed term the pattern matches (`term*`, `te?m`).
    Wildcard(Pattern),
    /// Exact adjacent phrase (`"alpha beta"`): at least two analyzed terms
    /// matched in order at their relative offsets within one indexed field
    /// (ADR-0805).
    Phrase(Phrase),
}

impl Target {
    /// Clause-budget weight counted against `MAX_QUERY_CLAUSES`: one per
    /// single-term, fuzzy, or wildcard clause, and `phrase.len()` per phrase
    /// clause because each phrase term looks up one posting list.
    pub(super) fn clause_cost(&self) -> usize {
        match self {
            Self::Phrase(phrase) => phrase.len(),
            Self::Term(_) | Self::Fuzzy { .. } | Self::Wildcard(_) => 1,
        }
    }
}

/// One leaf query clause: an optional `property:` filter (explicit or
/// inherited from an enclosing `field:(...)` group), its matched [`Target`],
/// and its `^B` boost (`1.0` when absent).
#[derive(Debug)]
pub(super) struct Leaf {
    /// The `property:` prefix, if the query named one (explicitly or through
    /// an enclosing `field:(...)` group; a name outside the index matches
    /// nothing).
    pub(super) property: Option<String>,
    pub(super) target: Target,
    /// The `^B` multiplier on the leaf's score; `1.0` when absent.
    pub(super) boost: f64,
}

/// Either a leaf term/phrase/wildcard/fuzzy clause or a parenthesized boolean
/// sub-group.
#[derive(Debug)]
pub(super) enum Node {
    Leaf(Leaf),
    Group(Group),
}

/// One member of a boolean [`Group`]: its [`Occur`] role and its leaf or
/// nested sub-group.
#[derive(Debug)]
pub(super) struct QueryClause {
    pub(super) occur: Occur,
    pub(super) node: Node,
}

impl QueryClause {
    /// The analyzed term and optional `property:` filter of an optional
    /// exact-term leaf (`Should`, [`Target::Term`]); `None` for every other
    /// clause.
    pub(super) fn exact_term(&self) -> Option<(&str, Option<&str>)> {
        self.exact_term_for(Occur::Should)
    }

    fn exact_term_for(&self, occur: Occur) -> Option<(&str, Option<&str>)> {
        if self.occur != occur {
            return None;
        }
        match &self.node {
            Node::Leaf(Leaf {
                property,
                target: Target::Term(term),
                ..
            }) => Some((term, property.as_deref())),
            _ => None,
        }
    }
}

/// A boolean query group — either the top-level query or a parenthesized
/// `(...)` sub-query — evaluated under Lucene's `BooleanQuery` `Occur` rules
/// with an optional `^B` boost (`1.0` when absent).
#[derive(Debug)]
pub(super) struct Group {
    pub(super) clauses: Vec<QueryClause>,
    /// The `^B` multiplier on the group's score; `1.0` when absent.
    pub(super) boost: f64,
}

impl Group {
    /// Whether this group admits no document on any input, so its leaves need
    /// not be opened (ADR-1072). Boosts affect scores, not membership. Only
    /// compare siblings after analysis and field inheritance, never terms
    /// across group boundaries. Two shapes prove it:
    ///
    /// - A `Must` exact term that is also an exact `MustNot` term of the same
    ///   field (the same property): no document satisfies both.
    /// - With no `Must` at all, every `Should` is an exact term and each is an
    ///   exact `MustNot` term of the same field. Admission then needs some
    ///   `Should` to match, but any document matching one is excluded by the
    ///   `MustNot` that prohibits it, so the group admits nothing. A `Should`
    ///   that is a nested group, phrase, wildcard or fuzzy term is not an exact
    ///   term and blocks the proof.
    pub(super) fn has_contradictory_terms(&self) -> bool {
        let prohibited: std::collections::HashSet<_> = self
            .clauses
            .iter()
            .filter_map(|clause| clause.exact_term_for(Occur::MustNot))
            .collect();
        if prohibited.is_empty() {
            return false;
        }
        if self
            .clauses
            .iter()
            .any(|clause| clause.occur == Occur::Must)
        {
            return self
                .clauses
                .iter()
                .filter_map(|clause| clause.exact_term_for(Occur::Must))
                .any(|term| prohibited.contains(&term));
        }
        let mut optional = self
            .clauses
            .iter()
            .filter(|clause| clause.occur == Occur::Should)
            .peekable();
        optional.peek().is_some()
            && optional.all(|clause| {
                clause
                    .exact_term_for(Occur::Should)
                    .is_some_and(|term| prohibited.contains(&term))
            })
    }

    /// Whether every leaf of the tree is an exact term (qualified or not):
    /// the shapes a delta overlay corrects (ADR-0973).
    pub(super) fn all_exact_terms(&self) -> bool {
        self.clauses.iter().all(|clause| match &clause.node {
            Node::Leaf(leaf) => matches!(leaf.target, Target::Term(_)),
            Node::Group(group) => group.all_exact_terms(),
        })
    }
}

/// One parsed term beside its raw pre-suffix text (for diagnostics), whether
/// it was quoted (`"..."`), and its parsed `~N`/`^B` [`Suffix`].
#[derive(Clone, Copy)]
struct ParsedTerm<'a> {
    raw: &'a str,
    text: &'a str,
    quoted: bool,
    suffix: Suffix,
}

impl ParsedTerm<'_> {
    /// Dispatch one parsed term across wildcard, fuzzy / phrase-slop, and
    /// analyzed term/phrase modes, streaming each produced [`Target`] directly
    /// into `emit` so clause-cap admission runs without an intermediate buffer
    /// (ADR-0805).
    fn emit_targets(
        &self,
        analyzer: Analyzer,
        mut emit: impl FnMut(Target) -> Result<()>,
    ) -> Result<()> {
        if Pattern::is_wildcard(self.text) {
            self.emit_wildcard(analyzer, &mut emit)
        } else if let Some(fuzz) = self.suffix.fuzzy {
            self.emit_fuzzy(fuzz, analyzer, &mut emit)
        } else {
            self.emit_terms(analyzer, &mut emit)
        }
    }

    /// Wildcard terms are lowercased, and folded under a folding analyzer
    /// (a deliberate deviation from live, which leaves them unfolded:
    /// ADR-0583) — never stemmed or stop filtered — and ignore any `~N`
    /// suffix (calibrated: `kolleg*~1` matches like `kolleg*`).
    fn emit_wildcard(
        &self,
        analyzer: Analyzer,
        emit: &mut impl FnMut(Target) -> Result<()>,
    ) -> Result<()> {
        let folded;
        let input = if analyzer.folds() {
            folded = fold(&self.text.to_lowercase());
            folded.as_str()
        } else {
            self.text
        };
        emit(Target::Wildcard(Pattern::wildcard(input)?))
    }

    /// Fuzzy terms match stored tokens (lowercased, folded only by a folding
    /// index), skipping stemming and folding (Lucene's multi-term
    /// normalisation; calibrated: `eifrém~1` still reaches `eifrem`). Raw
    /// tokenization and analyzer output can disagree on token count (CJK
    /// bigrams split one raw token; stop-word filtering shrinks raw tokens),
    /// so a quoted term spanning > 1 token under either view spells
    /// unsupported `~` phrase slop (ADR-0805).
    fn emit_fuzzy(
        &self,
        fuzz: Fuzz,
        analyzer: Analyzer,
        emit: &mut impl FnMut(Target) -> Result<()>,
    ) -> Result<()> {
        let tokens = tokenize(self.text);
        if self.quoted && (tokens.len() > 1 || analyzer.analyze_positioned(self.text)?.len() > 1) {
            return Err(malformed(
                self.raw,
                "a `~` phrase slop suffix is not supported (escape with `\\~` or quote the term)",
            ));
        }
        for term in tokens {
            let edits = fuzz.edits_for(term.chars().count());
            emit(Target::Fuzzy { term, edits })?;
        }
        Ok(())
    }

    /// Emit an exact [`Phrase`] for a multi-token quoted term, or ordinary
    /// [`Target::Term`] clauses for single tokens and unquoted words
    /// (including backslash-escaped multi-token words, matching Lucene's
    /// `autoGeneratePhraseQueries = false`).
    fn emit_terms(
        &self,
        analyzer: Analyzer,
        emit: &mut impl FnMut(Target) -> Result<()>,
    ) -> Result<()> {
        let mut tokens = analyzer.analyze_positioned(self.text)?.into_iter();
        if self.quoted {
            let Some(first) = tokens.next() else {
                return Ok(());
            };
            if let Some(second) = tokens.next() {
                return emit(Target::Phrase(Phrase::from_positioned(
                    first, second, tokens,
                )));
            }
            return emit(Target::Term(first.term));
        }
        for token in tokens {
            emit(Target::Term(token.term))?;
        }
        Ok(())
    }
}
