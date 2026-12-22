//! The calibrated scoring kernel: the BM25 field scoring (live Neo4j's
//! fitted `K1`/`B` parameters), the fuzzy-clause expansion with its
//! ordering, and the clause resolution a scan's query text goes through
//! — the math [`super`]'s scan orchestration drives over the corpus
//! subsystem's per-field postings ([`super::corpus`]), exposed as
//! document-ordered [`Source`] streams the rank merges. Exact-phrase
//! scheduling and positional intersection live in [`phrase`].
//!
//! A clause scores through its posting lists, never through a per-document
//! token walk: each resolved alternative looks its term up in the
//! addressed field's postings and contributes its weighted BM25 to every
//! carrying document. The addends a document receives — fields in the
//! index's property order, alternatives in their resolution order, each
//! field's alternatives folded into a field sum before the field sums
//! add — are the same addends in the same order and grouping the
//! per-document walk produced, so every score is bit-identical to it.

mod corrected;
mod phrase;

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use relate_core::Result;

use super::delta::FieldDelta;
use super::distance::bounded_distance;
use super::query::{Leaf, Phrase, Target};
use super::wildcard::Pattern;
use super::{DocHeap, DOC_HEAP_SLOT_BYTES};
use crate::fulltext_corpus::{Corpus, CorpusField, DocTfIter, FieldStats, Posting, TermPostings};
use crate::memory::vec_heap_exact;
use crate::overlay::ExecGraph;
use corrected::{CorrectedList, Scoring};
use phrase::{PhraseMatches, ScheduledPhrase};

/// Live Neo4j's fulltext similarity parameters (fitted on 2026.10.1
/// enterprise, see the module docs).
const K1: f64 = 1.2;
const B: f64 = 0.75;

/// Lucene's BM25 IDF factor for one term (`N` carrying documents in the
/// field, `df` carrying the term).
pub(super) fn bm25_idf(n: f64, df: f64) -> f64 {
    (1.0 + (n - df + 0.5) / (df + 0.5)).ln()
}

/// Lucene's calibrated BM25 term/phrase contribution (`weight = 1.0` for
/// exact terms and phrases).
pub(super) fn bm25_score(weight: f64, idf: f64, tf: f64, dl: f64, avgdl: f64) -> f64 {
    weight * idf * tf / (tf + K1 * (1.0 - B + B * dl / avgdl))
}

/// Lucene's `FuzzyQuery` default cap on the terms one fuzzy clause expands
/// to (`maxExpansions`); its `prefixLength` default of 0 means no leading
/// characters are pinned.
const MAX_FUZZY_EXPANSIONS: usize = 50;

/// One index term a clause may match in a field, with the weight its
/// closeness to the query term earns (`1.0` for an exact term).
pub(super) struct Alternative {
    pub(super) term: String,
    pub(super) weight: f64,
}

/// The any-of group of terms a clause matches in one field, and how the
/// match scores.
pub(super) enum FieldMatch {
    /// An exact term is the group of one, a fuzzy term its bounded
    /// expansion; each alternative scores its own weighted BM25.
    Weighted(Vec<Alternative>),
    /// A wildcard (uncapped): the field scores a constant 1.0 when any of
    /// its terms matches the pattern, however many or how often. The
    /// pattern is carried, not its expansion: a vocabulary-sized set per
    /// clause and field would multiply memory by the clause count.
    Constant(Pattern),
    /// An exact adjacent phrase (`"alpha beta"`): every term matched in
    /// order at its relative offset within the field, scored with
    /// `phrase_idf = Σ idf(t)` and `tf = phrase_freq` (ADR-0805).
    Phrase(Phrase),
}

/// The weight of a fuzzy candidate at edit distance `edits` from a query
/// term, Lucene's `FuzzyTermsEnum` similarity: `1 - edits / min(|query|,
/// |candidate|)` in characters, so a closer match outscores a farther one
/// and an exact match keeps weight 1. A candidate whose distance reaches its
/// shorter side's length weighs nothing and is not a match: `None`, the one
/// place the match rule is decided.
///
/// Calibrated against Neo4j 2026.09-enterprise: scores are exactly this
/// weight times the term's BM25 (0.875 at one edit, 0.75 at two on an
/// eight-character term). Lucene's document-frequency blending across the
/// expanded terms is not modelled — each expanded term scores with its own
/// idf.
fn fuzzy_weight(edits: u8, query_chars: usize, candidate_chars: usize) -> Option<f64> {
    let shorter = query_chars.min(candidate_chars);
    (usize::from(edits) < shorter).then(|| 1.0 - f64::from(edits) / shorter as f64)
}

/// One in-range fuzzy candidate's heap key in the expansion's result order
/// (edits, then frequency, then term). Terms are unique within a vocabulary,
/// so the key is already total; the weight is derived from it once, for the
/// kept candidates only.
type FuzzyKey<'a> = (u8, Reverse<usize>, &'a str);

/// The bounded expansion of a fuzzy term over one field's vocabulary: every
/// term within `max_edits`, closest first, then most frequent, then
/// lexicographic (determinism over the hash-ordered vocabulary), capped at
/// [`MAX_FUZZY_EXPANSIONS`]. A candidate's frequency is its posting list's
/// length — the document frequency the list subsumes.
fn expand_fuzzy(term: &str, max_edits: u8, stat: &FieldStats) -> Vec<Alternative> {
    // A zero budget admits only the fuzzy token's own spelling, so one
    // dictionary probe answers it instead of a scan of the vocabulary. The
    // token keeps its pre-analysis spelling (a plain term may be stemmed or
    // folded), at the exact-match weight; an empty token matches nothing,
    // as the distance rule would decide.
    if max_edits == 0 {
        return if !term.is_empty() && stat.postings.contains_key(term) {
            vec![Alternative {
                term: term.to_owned(),
                weight: 1.0,
            }]
        } else {
            Vec::new()
        };
    }
    let term_chars: Vec<char> = term.chars().collect();
    let query_chars = term_chars.len();
    // A max-heap on the result order keeps the best `MAX_FUZZY_EXPANSIONS`
    // candidates: the worst kept one sits on top and is evicted first, so
    // memory is bounded by the cap, not by how many terms are in range.
    let mut best: BinaryHeap<FuzzyKey<'_>> = BinaryHeap::new();
    for (candidate, postings) in &stat.postings {
        let Some(edits) = bounded_distance(&term_chars, candidate, max_edits) else {
            continue;
        };
        if fuzzy_weight(edits, query_chars, candidate.chars().count()).is_none() {
            continue;
        }
        best.push((edits, Reverse(postings.df()), candidate.as_str()));
        if best.len() > MAX_FUZZY_EXPANSIONS {
            best.pop();
        }
    }
    best.into_sorted_vec()
        .into_iter()
        .map(|(edits, _, term)| Alternative {
            term: term.to_string(),
            weight: fuzzy_weight(edits, query_chars, term.chars().count())
                .expect("a kept candidate passed the match rule when it was pushed"),
        })
        .collect()
}

/// A parsed leaf clause resolved against the index vocabulary: the addressed
/// fields (the corpus's property order) with the any-of group of terms
/// each matches there. The `property:` filter is applied here, so a
/// field outside it — or a name the index does not carry — leaves the
/// leaf no fields, and it matches nothing.
pub(super) fn resolve_leaf(leaf: &Leaf, corpus: &Corpus) -> Vec<(usize, FieldMatch)> {
    corpus
        .fields
        .iter()
        .enumerate()
        // The `property:` prefix: `None` (or `*:`) addresses every field;
        // a name outside the index addresses none, and the leaf matches
        // nothing.
        .filter(|(_, field)| {
            leaf.property
                .as_deref()
                .is_none_or(|wanted| wanted == field.property.as_ref())
        })
        .map(|(field, corpus_field)| {
            let matched = match &leaf.target {
                Target::Term(term) => FieldMatch::Weighted(vec![Alternative {
                    term: term.clone(),
                    weight: 1.0,
                }]),
                Target::Fuzzy { term, edits } => {
                    FieldMatch::Weighted(expand_fuzzy(term, *edits, &corpus_field.stats))
                }
                Target::Wildcard(pattern) => FieldMatch::Constant(pattern.clone()),
                Target::Phrase(terms) => FieldMatch::Phrase(terms.clone()),
            };
            (field, matched)
        })
        .collect()
}

/// One field's contribution stream to a clause: ascending by document,
/// each item the document with the score this source adds to it. The
/// scan merges these streams document by document ([`super::merge`]), so
/// no posting list is ever copied into a per-clause table.
pub(super) enum Source<'a> {
    /// One weighted alternative's posting list: its weighted BM25 per
    /// carrying document.
    Weighted {
        postings: DocTfIter<'a>,
        weight: f64,
        idf: f64,
        stat: &'a FieldStats,
        avgdl: f64,
        /// The list's document frequency, a construction-time fact the
        /// merge's cost gate reads ([`Source::seekable_df`]).
        df: usize,
    },
    /// One exact alternative's stale list read through a delta overlay
    /// (ADR-0973): the scores a fresh corpus would give.
    Corrected(CorrectedList<'a>),
    /// A wildcard's matching lists, unioned: a constant 1.0 per document
    /// any of them carries, however many or how often.
    Union(PostingUnion<'a>),
    /// An exact phrase's matching documents, intersected lazily.
    Phrase(PhraseMatches<'a>),
    /// Another source narrowed to an identity allowlist's documents
    /// ([`super::restrict::allowed_docs`]).
    Restricted(Restricted<'a>),
}

impl<'a> Source<'a> {
    /// This stream narrowed to the `allowed` documents (ascending).
    pub(super) fn restricted_to(self, allowed: &'a [u32]) -> Self {
        Source::Restricted(Restricted::new(self, allowed))
    }

    /// The number of documents a stream that can seek (a posting list, or one
    /// narrowed to an allowlist) will yield at most: the figure the merge's
    /// cost gate weighs and the eligibility test of a leapfrog driver. `None`
    /// for a lazily merged source (wildcard union, phrase), which only reads
    /// up to a target.
    pub(super) fn seekable_df(&self) -> Option<usize> {
        match self {
            Source::Weighted { df, .. } => Some(*df),
            Source::Restricted(restricted) => restricted.seekable_df(),
            Source::Union(_) | Source::Phrase(_) | Source::Corrected(_) => None,
        }
    }

    /// The first remaining entry whose document is `>= target`: a posting
    /// list seeks to it, a lazily merged source (wildcard union, phrase)
    /// reads up to it. Alongside the answer it reports how many entries the
    /// stream yielded on the way (the answer's own included), so a source
    /// that reads through reports its full cost and a seek reports one.
    pub(super) fn next_ge(&mut self, target: u32) -> (Option<(u32, f64)>, u64) {
        match self {
            Source::Weighted { postings, .. } => postings.seek_ge(target),
            // Lazily merged or allowlist-narrowed: read up to the target.
            Source::Union(_) | Source::Phrase(_) | Source::Corrected(_) | Source::Restricted(_) => {
            }
        }
        let mut yielded = 0;
        let mut found = None;
        for entry in self.by_ref() {
            yielded += 1;
            if entry.0 >= target {
                found = Some(entry);
                break;
            }
        }
        // A restricted source costs what its inner source read, not what it
        // yielded.
        let reads = match self {
            Source::Restricted(restricted) => restricted.take_reads(),
            _ => yielded,
        };
        (found, reads)
    }

    /// The stream's next entry, reporting what it cost to reach, in the same
    /// unit as [`Self::next_ge`]: a plain source yields one entry per step,
    /// a restricted one may consume several inner entries to reach its next
    /// allowed document.
    pub(super) fn next_counted(&mut self) -> (Option<(u32, f64)>, u64) {
        let entry = self.next();
        let reads = match self {
            Source::Restricted(restricted) => restricted.take_reads(),
            _ => u64::from(entry.is_some()),
        };
        (entry, reads)
    }

    /// Whether this stream walks inner entries to reach an allowed document
    /// rather than yielding one entry per step ([`Self::restricted_to`]).
    pub(super) fn is_restricted(&self) -> bool {
        matches!(self, Self::Restricted(_))
    }
}

impl Iterator for Source<'_> {
    type Item = (u32, f64);

    fn next(&mut self) -> Option<(u32, f64)> {
        match self {
            Source::Weighted {
                postings,
                weight,
                idf,
                stat,
                avgdl,
                ..
            } => {
                let (doc, tf) = postings.next()?;
                let score = bm25_score(*weight, *idf, f64::from(tf), stat.doc_len(doc), *avgdl);
                Some((doc, score))
            }
            Source::Corrected(list) => list.next(),
            Source::Union(union) => union.next().map(|doc| (doc, 1.0)),
            Source::Phrase(matches) => matches.next(),
            Source::Restricted(restricted) => restricted.next(),
        }
    }
}

/// The deduplicated ascending union of several posting lists' documents,
/// a heap of the lists' heads — O(log lists) per document however many
/// terms the wildcard matched.
pub(super) struct PostingUnion<'a> {
    lists: Vec<std::slice::Iter<'a, Posting>>,
    heads: DocHeap,
}

impl<'a> PostingUnion<'a> {
    /// Take the lists by value: the caller has already charged them.
    fn new(mut lists: Vec<std::slice::Iter<'a, Posting>>) -> Self {
        let heads = lists
            .iter_mut()
            .enumerate()
            .filter_map(|(at, list)| list.next().map(|posting| Reverse((posting.doc, at))))
            .collect();
        Self { lists, heads }
    }

    /// Take the head of list `at` and refill the heap from it.
    fn advance(&mut self, at: usize) {
        if let Some(posting) = self.lists[at].next() {
            self.heads.push(Reverse((posting.doc, at)));
        }
    }
}

impl Iterator for PostingUnion<'_> {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        let Reverse((doc, at)) = self.heads.pop()?;
        self.advance(at);
        while let Some(&Reverse((head, at))) = self.heads.peek() {
            if head != doc {
                break;
            }
            self.heads.pop();
            self.advance(at);
        }
        Some(doc)
    }
}

/// One source's stream narrowed to the allowed documents: each step asks the
/// inner stream for its first entry at or past the next allowed document
/// ([`Source::next_ge`]). A posting list seeks there; a wildcard union or a
/// phrase can only read up to it, so for those the restriction saves the
/// scoring and merge work, not the reads.
pub(super) struct Restricted<'a> {
    inner: Box<Source<'a>>,
    allowed: &'a [u32],
    at: usize,
    /// The entries the inner source has yielded since the last
    /// [`Self::take_reads`]: what the restriction costs in reads, whatever
    /// the inner source does to reach each allowed document.
    reads: u64,
}

impl<'a> Restricted<'a> {
    fn new(inner: Source<'a>, allowed: &'a [u32]) -> Self {
        debug_assert!(
            allowed.is_sorted(),
            "a restricted stream's allowed documents ascend"
        );
        Self {
            inner: Box::new(inner),
            allowed,
            at: 0,
            reads: 0,
        }
    }
}

impl Restricted<'_> {
    /// The inner source's entries yielded since the last call.
    fn take_reads(&mut self) -> u64 {
        std::mem::take(&mut self.reads)
    }

    /// At most the allowlist's size, and never more than the inner list.
    fn seekable_df(&self) -> Option<usize> {
        self.inner
            .seekable_df()
            .map(|df| df.min(self.allowed.len()))
    }
}

impl Iterator for Restricted<'_> {
    type Item = (u32, f64);

    fn next(&mut self) -> Option<(u32, f64)> {
        loop {
            let target = *self.allowed.get(self.at)?;
            let (entry, reads) = self.inner.next_ge(target);
            self.reads += reads;
            let (doc, score) = entry?;
            self.at += self.allowed[self.at..].partition_point(|&allowed| allowed < doc);
            if self.allowed.get(self.at) == Some(&doc) {
                self.at += 1;
                return Some((doc, score));
            }
        }
    }
}

/// Append one field's streams for `field_match` over `corpus_field` to
/// `out`, in the walk's addend order (alternatives in resolution order);
/// nothing when no term of the match exists in the field. A term the
/// field's vocabulary does not carry costs its lookup.
///
/// A `prefix*` wildcard reads the field's lazily built term directory (an
/// unbuilt one is checked against the expression budget first); every
/// other wildcard shape visits the vocabulary.
pub(super) fn field_sources<'a>(
    graph: &ExecGraph<'_>,
    field_match: &FieldMatch,
    corpus_field: &'a CorpusField,
    delta: Option<&'a FieldDelta>,
) -> Result<Vec<Source<'a>>> {
    if let Some(delta) = delta {
        return corrected_sources(field_match, corpus_field, delta);
    }
    let mut out = Vec::new();
    let stat = &corpus_field.stats;
    match field_match {
        FieldMatch::Weighted(alternatives) => {
            let n = stat.n();
            let avgdl = stat.avgdl();
            for alternative in alternatives {
                if let Some(postings) = stat.postings.get(&alternative.term) {
                    out.push(Source::Weighted {
                        postings: postings.doc_tf_iter(),
                        weight: alternative.weight,
                        idf: bm25_idf(n, postings.df() as f64),
                        stat,
                        avgdl,
                        df: postings.df(),
                    });
                }
            }
        }
        FieldMatch::Constant(pattern) => {
            let lists = match pattern.literal_prefix() {
                Some(prefix) => {
                    if !corpus_field.directory_built() {
                        graph.check_expression_allocation(vec_heap_exact(
                            corpus_field.directory_bytes(),
                            1,
                        ))?;
                    }
                    charged_union_lists(graph, corpus_field.prefix_postings(&prefix))?
                }
                None => charged_union_lists(
                    graph,
                    stat.postings
                        .iter()
                        .filter(|(term, _)| pattern.matches(term))
                        .map(|(_, postings)| postings),
                )?,
            };
            if !lists.is_empty() {
                out.push(Source::Union(PostingUnion::new(lists)));
            }
        }
        FieldMatch::Phrase(phrase) => {
            if let Some(scheduled) = ScheduledPhrase::schedule(phrase, stat) {
                out.push(Source::Phrase(scheduled.matches()));
            }
        }
    }
    Ok(out)
}

/// An exact-term match's streams read through a delta overlay (ADR-0973):
/// each alternative's stale list corrected to the document frequency, document
/// count and average length a fresh corpus would hold. A delta serve is
/// planned only over trees of exact terms (`Group::all_exact_terms`), so any
/// other match here is a planning defect, refused rather than scored against
/// stale statistics.
fn corrected_sources<'a>(
    field_match: &FieldMatch,
    corpus_field: &'a CorpusField,
    delta: &'a FieldDelta,
) -> Result<Vec<Source<'a>>> {
    let FieldMatch::Weighted(alternatives) = field_match else {
        return Err(relate_core::Error::internal(
            "a delta overlay reached a clause that is not an exact term",
        ));
    };
    let stat = &corpus_field.stats;
    let (n, avgdl) = (delta.n(), delta.avgdl());
    let mut out = Vec::new();
    for alternative in alternatives {
        let postings = stat.postings.get(&alternative.term);
        let corrected = delta.term(postings, &alternative.term);
        if corrected.df > 0 {
            out.push(Source::Corrected(CorrectedList::new(
                postings.map(TermPostings::doc_tf_iter),
                delta.docs(),
                corrected.added,
                Scoring {
                    weight: alternative.weight,
                    idf: bm25_idf(n, corrected.df as f64),
                    avgdl,
                },
                stat,
            )));
        }
    }
    Ok(out)
}

/// The posting-list cursors of a wildcard's matching terms, each checked
/// against the expression budget before the table grows (the table and the
/// union's head heap both scale with the vocabulary the pattern matches,
/// not with the query's size; ADR-0463).
fn charged_union_lists<'a>(
    graph: &ExecGraph<'_>,
    matched: impl Iterator<Item = &'a TermPostings>,
) -> Result<Vec<std::slice::Iter<'a, Posting>>> {
    let per_list =
        std::mem::size_of::<std::slice::Iter<'a, Posting>>() as u64 + DOC_HEAP_SLOT_BYTES;
    let mut lists = Vec::new();
    for postings in matched {
        graph.reserve_expression_vec(&mut lists, 1, per_list)?;
        lists.push(postings.postings().iter());
    }
    Ok(lists)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// One field's statistics, the tests' own shape.
    fn stat_of(terms: &[(&str, u32)]) -> FieldStats {
        FieldStats {
            docs: 10,
            total_len: 100,
            postings: terms
                .iter()
                .map(|(term, df)| {
                    let mut tp = TermPostings::default();
                    for doc in 0..*df {
                        tp.push_doc(doc, [0]);
                    }
                    (term.to_string(), tp)
                })
                .collect(),
            lengths: vec![1; 10],
            element_starts: Vec::new(),
        }
    }

    fn terms(alternatives: &[Alternative]) -> Vec<&str> {
        alternatives.iter().map(|a| a.term.as_str()).collect()
    }

    /// A field's streams for `field_match`, each drained into its documents.
    fn streams(field: &CorpusField, field_match: &FieldMatch) -> Vec<Vec<(u32, f64)>> {
        let g = crate::graph::Graph::default();
        let graph = ExecGraph::read(&g);
        field_sources(&graph, field_match, field, None)
            .unwrap()
            .into_iter()
            .map(Iterator::collect)
            .collect()
    }

    #[test]
    fn a_wildcard_group_streams_each_carrying_document_once() {
        // Two lists overlapping on document 0: the union carries it once,
        // ascending, at a constant 1.0.
        let field = CorpusField::new(
            Arc::from("name"),
            stat_of(&[("lampa", 2), ("lampc", 1), ("lampb", 0)]),
        );
        let wildcard = |query: &str| FieldMatch::Constant(Pattern::must_parse(query));
        assert_eq!(streams(&field, &wildcard("lamp?")), [[(0, 1.0), (1, 1.0)]]);
        // A pattern nothing matches contributes no stream.
        assert!(streams(&field, &wildcard("zz*")).is_empty());
    }

    /// The terms the wildcard battery indexes: shared prefixes, a term that
    /// is itself a prefix, metacharacters as ordinary text, accents, CJK.
    const BATTERY_TERMS: [&str; 11] = [
        "a",
        "ab",
        "ab\u{e9}",
        "aba",
        "a*b",
        "a?b",
        "b",
        "\u{e9}",
        "\u{e9}clair",
        "\u{6771}\u{4eac}",
        "\u{6771}\u{4eac}\u{99c5}",
    ];

    fn battery_field() -> CorpusField {
        let mut stats = FieldStats::default();
        for (doc, term) in BATTERY_TERMS.iter().enumerate() {
            let mut list = TermPostings::default();
            list.push_doc(u32::try_from(doc).unwrap(), [0]);
            stats.postings.insert((*term).to_string(), list);
        }
        CorpusField::new(Arc::from("body"), stats)
    }

    /// Every wildcard shape streams the documents the old full dictionary
    /// scan with the general matcher finds, the prefix-directory shape
    /// included: case folding, escapes, collapsed stars, multi-byte
    /// characters, a prefix equal to a whole term, a prefix past every
    /// term, no match, and the shapes that must not use the directory.
    #[test]
    fn wildcard_streams_agree_with_a_full_dictionary_scan() {
        let field = battery_field();
        for query in [
            "a*",
            "ab*",
            "aba*",
            "AB**",
            "abc*",
            "0*",
            "zz*",
            "\u{c9}*",
            "\u{6771}\u{4eac}*",
            "\u{99c5}*",
            "\u{10ffff}*",
            r"a\*b*",
            r"a\?b*",
            r"a\*b?",
            "*",
            "*b",
            "a*b",
            "a?*",
            "?b*",
            "a*b*",
        ] {
            let pattern = Pattern::must_parse(query);
            let expected: Vec<(u32, f64)> = BATTERY_TERMS
                .iter()
                .enumerate()
                .filter(|(_, term)| pattern.matches(term))
                .map(|(doc, _)| (u32::try_from(doc).unwrap(), 1.0))
                .collect();
            let streams = streams(&field, &FieldMatch::Constant(pattern));
            let actual: Vec<(u32, f64)> = streams.into_iter().flatten().collect();
            assert_eq!(actual, expected, "{query}");
        }
    }

    /// Only `prefix*` builds the directory: an exact term, a leading star,
    /// an internal wildcard and a lone star leave the field unbuilt.
    #[test]
    fn only_a_prefix_wildcard_builds_the_directory() {
        let field = battery_field();
        for query in ["*", "*b", "a*b", "a?*", "?b*"] {
            streams(&field, &FieldMatch::Constant(Pattern::must_parse(query)));
            assert!(!field.directory_built(), "{query}");
        }
        let exact = FieldMatch::Weighted(vec![Alternative {
            term: "ab".into(),
            weight: 1.0,
        }]);
        let g = crate::graph::Graph::default();
        field_sources(&ExecGraph::read(&g), &exact, &field, None).unwrap();
        assert!(!field.directory_built());
        streams(&field, &FieldMatch::Constant(Pattern::must_parse("ab*")));
        assert!(field.directory_built());
    }

    #[test]
    fn expansion_orders_closest_then_frequent_then_lexicographic() {
        let stat = stat_of(&[
            ("kollegger", 1),
            ("kolleger", 3),
            ("kollegers", 5),
            ("kolleges", 5),
            ("unrelated", 9),
        ]);
        let expanded = expand_fuzzy("kolleger", 1, &stat);
        // Exact first; then distance 1 by df desc, ties lexicographic.
        assert_eq!(
            terms(&expanded),
            ["kolleger", "kollegers", "kolleges", "kollegger"]
        );
        assert_eq!(expanded[0].weight, 1.0);
        assert!(expanded[1].weight < 1.0 && expanded[1].weight > 0.0);
        // Distance 0 is the exact term only.
        assert_eq!(terms(&expand_fuzzy("kolleger", 0, &stat)), ["kolleger"]);
    }

    #[test]
    fn expansion_is_capped_and_deterministic() {
        let owned: Vec<(String, u32)> = (0..80).map(|i| (format!("lam{i:02}"), 1)).collect();
        let vocabulary: Vec<(&str, u32)> = owned.iter().map(|(t, df)| (t.as_str(), *df)).collect();
        let first = expand_fuzzy("lamp", 2, &stat_of(&vocabulary));
        assert_eq!(first.len(), MAX_FUZZY_EXPANSIONS);
        // Same vocabulary, different hash seeds / insertion order.
        let mut reversed = vocabulary.clone();
        reversed.reverse();
        let second = expand_fuzzy("lamp", 2, &stat_of(&reversed));
        assert_eq!(terms(&first), terms(&second));
        let mut sorted = terms(&first);
        sorted.sort();
        assert_eq!(terms(&first), sorted, "ties break lexicographically");
    }

    #[test]
    fn weight_falls_with_distance_and_never_reaches_zero_in_a_match() {
        assert_eq!(fuzzy_weight(0, 8, 8), Some(1.0));
        let (one_edit, two_edits) = (
            fuzzy_weight(1, 8, 9).expect("one edit on a nine-character candidate matches"),
            fuzzy_weight(2, 8, 9).expect("two edits on a nine-character candidate match"),
        );
        assert!(one_edit > two_edits);
        assert_eq!(fuzzy_weight(2, 2, 9), None);
        assert_eq!(fuzzy_weight(0, 0, 3), None);
        // A 2-char candidate 2 edits away weighs nothing: not a match.
        let stat = stat_of(&[("ab", 1)]);
        assert!(expand_fuzzy("xy", 2, &stat).is_empty());
    }

    fn field_with(docs: &[(u32, &[u32])]) -> CorpusField {
        let mut list = TermPostings::default();
        for (doc, positions) in docs {
            list.push_doc(*doc, positions.iter().copied());
        }
        // Every document 0..=max carries the field (a document without the
        // term still has length), the carriers' length their position count.
        let max = docs
            .iter()
            .map(|(doc, _)| *doc as usize + 1)
            .max()
            .unwrap_or_default();
        let mut lengths = vec![3u32; max];
        for (doc, positions) in docs {
            lengths[*doc as usize] = u32::try_from(positions.len()).unwrap();
        }
        let stats = FieldStats {
            docs: max,
            total_len: lengths.iter().map(|&l| l as usize).sum(),
            postings: [("t".to_string(), list)].into_iter().collect(),
            lengths,
            element_starts: Vec::new(),
        };
        CorpusField::new(Arc::from("p"), stats)
    }

    /// A restricted stream is the unrestricted stream's entries on allowed
    /// documents, entry for entry and score bit for score bit.
    #[test]
    fn a_restricted_stream_is_the_unrestricted_stream_filtered() {
        let docs: Vec<(u32, &[u32])> = (0..200u32)
            .filter(|d| d % 3 != 1)
            .map(|d| (d, if d % 7 == 0 { &[0, 1][..] } else { &[0][..] }))
            .collect();
        let field = field_with(&docs);
        let graph = crate::graph::Graph::default();
        let exec = crate::overlay::ExecGraph::read(&graph);
        let matched = FieldMatch::Weighted(vec![Alternative {
            term: "t".into(),
            weight: 1.0,
        }]);
        let stream = || {
            let mut sources = field_sources(&exec, &matched, &field, None).unwrap();
            sources.pop().unwrap()
        };
        let full: Vec<(u32, f64)> = stream().collect();
        for allowed in [
            vec![],
            vec![0],
            vec![1],
            vec![199],
            vec![5, 6, 7],
            vec![0, 3, 21, 22, 100, 150, 198, 199, 400],
            (0..200).collect(),
        ] {
            let expected: Vec<(u32, f64)> = full
                .iter()
                .filter(|(doc, _)| allowed.contains(doc))
                .copied()
                .collect();
            let got: Vec<(u32, f64)> = Restricted::new(stream(), &allowed).collect();
            assert_eq!(got.len(), expected.len(), "{allowed:?}");
            for (g, e) in got.iter().zip(&expected) {
                assert_eq!((g.0, g.1.to_bits()), (e.0, e.1.to_bits()), "{allowed:?}");
            }
        }
    }
}
