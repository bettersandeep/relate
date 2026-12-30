mod grouping;

use relate_core::Error;

use super::super::wildcard::{Pattern, MAX_WILDCARD_PARTS};
use super::super::Analyzer;
use super::parser::MAX_QUERY_CLAUSES;
use super::scan::MAX_FUZZY_EDITS;
use super::{parse, Group, Leaf, Node, Occur, Phrase, QueryClause, Target};

fn parse_std(query: &str) -> Group {
    parse(query, Analyzer::Standard).expect("a well-formed query")
}

/// Unwrap a single leaf [`QueryClause`], panicking if it is a nested group.
fn into_leaf(clause: QueryClause) -> (Occur, Leaf) {
    match clause.node {
        Node::Leaf(leaf) => (clause.occur, leaf),
        Node::Group(group) => panic!("expected leaf clause, got group {group:?}"),
    }
}

/// Parse a flat query under `Analyzer::Standard`, returning its top-level leaf
/// clauses (panics if any clause is a nested group).
fn clauses(query: &str) -> Vec<(Occur, Leaf)> {
    parse_std(query)
        .clauses
        .into_iter()
        .map(into_leaf)
        .collect()
}

/// Assert `query` is refused as a typed syntax error under `analyzer`.
fn assert_syntax_error_with(query: &str, analyzer: Analyzer) {
    let error = parse(query, analyzer).expect_err(query);
    assert!(matches!(error, Error::Syntax(_)), "{query}: {error:?}");
}

/// [`assert_syntax_error_with`] under the default analyzer.
fn assert_syntax_error(query: &str) {
    assert_syntax_error_with(query, Analyzer::Standard);
}

fn leaf(clause: &QueryClause) -> &Leaf {
    match &clause.node {
        Node::Leaf(leaf) => leaf,
        Node::Group(group) => panic!("expected leaf clause, got group {group:?}"),
    }
}

fn subgroup(clause: &QueryClause) -> &Group {
    match &clause.node {
        Node::Group(group) => group,
        Node::Leaf(leaf) => panic!("expected group clause, got leaf {leaf:?}"),
    }
}

fn term_of(leaf: &Leaf) -> &str {
    match &leaf.target {
        Target::Term(term) | Target::Fuzzy { term, .. } => term,
        Target::Wildcard(_) | Target::Phrase(_) => {
            panic!("expected a single-term clause, got {:?}", leaf.target)
        }
    }
}

fn edits(clause: &(Occur, Leaf)) -> Option<u8> {
    match clause.1.target {
        Target::Fuzzy { edits, .. } => Some(edits),
        _ => None,
    }
}

fn wildcard(term: &str) -> Target {
    Target::Wildcard(Pattern::must_parse(term))
}

fn phrase(terms: &[(&str, u32)]) -> Target {
    Target::Phrase(Phrase::from_test_terms(terms))
}

#[test]
fn parse_folds_operators_onto_neighbours() {
    let parsed = clauses("princess AND NOT snow");
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].0, Occur::Must);
    assert_eq!(term_of(&parsed[0].1), "princess");
    assert_eq!(parsed[1].0, Occur::MustNot);
    assert_eq!(term_of(&parsed[1].1), "snow");

    // Lowercase `and` stays a term: only uppercase words are operators.
    let parsed = clauses("princess AND and NOT kingdom");
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed[1].0, Occur::Must);
    assert_eq!(term_of(&parsed[1].1), "and");
    assert_eq!(parsed[2].0, Occur::MustNot);

    // Juxtaposed terms are implicit OR (all Should).
    assert!(clauses("lamp lamplighter")
        .iter()
        .all(|clause| clause.0 == Occur::Should));

    // An explicit OR clears a preceding AND's carry-over.
    assert_eq!(
        clauses("a AND b OR c")
            .iter()
            .map(|clause| clause.0)
            .collect::<Vec<_>>(),
        [Occur::Must, Occur::Must, Occur::Should]
    );

    // An analyzer-split flat word before `AND` promotes only the immediately
    // adjacent clause, preserving flat-query parsing (`alpha` stays `Should`).
    let split = clauses("alpha-beta AND gamma");
    assert_eq!(
        split
            .iter()
            .map(|(o, l)| (*o, term_of(l)))
            .collect::<Vec<_>>(),
        [
            (Occur::Should, "alpha"),
            (Occur::Must, "beta"),
            (Occur::Must, "gamma"),
        ]
    );
}

#[test]
fn parse_splits_a_property_prefix_per_term() {
    let parsed = clauses("plot:princess");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].1.property.as_deref(), Some("plot"));
    assert_eq!(term_of(&parsed[0].1), "princess");
    assert_eq!(edits(&parsed[0]), None);
    assert_eq!(parsed[0].1.boost, 1.0);
}

#[test]
fn escaped_and_quoted_syntax_characters_stay_inside_their_word() {
    // An escaped `:` is text, not a field separator: `ab\:` is one term
    // with no property.
    assert!(clauses(r"ab\:").iter().all(|c| c.1.property.is_none()));
    // A quoted multi-token word containing syntax characters becomes an exact
    // phrase with no field prefix or suffix.
    let quoted = clauses(r#""f:x""#);
    assert_eq!(quoted.len(), 1);
    assert_eq!(quoted[0].1.property, None);
    assert_eq!(quoted[0].1.target, phrase(&[("f", 0), ("x", 1)]));
    // Unquoted backslash escapes suppress syntax interpretation (`:`, `~`,
    // `AND`, spaces, punctuation, parens, modifiers) while emitting ordinary
    // OR terms (matching Lucene's `autoGeneratePhraseQueries = false`), never
    // exact phrases.
    for (query, expected_terms) in [
        (r"a\:b", vec!["a", "b"]),
        (r"lamp\~1", vec!["lamp", "1"]),
        (r"\AND", vec!["and"]),
        (r"a\ b", vec!["a", "b"]),
        (r"GPT-4\:", vec!["gpt", "4"]),
        (r"GPT-4\: overview", vec!["gpt", "4", "overview"]),
        (r"\(attention\)\?", vec!["attention"]),
        (r"\+alpha \-beta \!gamma", vec!["alpha", "beta", "gamma"]),
    ] {
        let parsed = clauses(query);
        assert_eq!(
            parsed.iter().map(|(_, l)| term_of(l)).collect::<Vec<_>>(),
            expected_terms,
            "{query}"
        );
        assert!(
            parsed.iter().all(|c| matches!(c.1.target, Target::Term(_))),
            "{query}"
        );
        assert!(parsed.iter().all(|c| c.1.property.is_none()), "{query}");
        assert!(parsed.iter().all(|c| edits(c).is_none()), "{query}");
        assert!(parsed.iter().all(|c| c.0 == Occur::Should), "{query}");
    }
}

#[test]
fn a_quoted_term_the_analyzer_reads_as_several_is_an_exact_phrase() {
    for (query, expected) in [
        (r#""a b""#, phrase(&[("a", 0), ("b", 1)])),
        (r#""a.b""#, phrase(&[("a", 0), ("b", 1)])),
        (r#""/re/ x""#, phrase(&[("re", 0), ("x", 1)])),
        (
            r#""GPT-4: overview""#,
            phrase(&[("gpt", 0), ("4", 1), ("overview", 2)]),
        ),
        (
            r#""what is (attention)?""#,
            phrase(&[("what", 0), ("is", 1), ("attention", 2)]),
        ),
    ] {
        let parsed = clauses(query);
        assert_eq!(parsed.len(), 1, "{query}");
        assert_eq!(parsed[0].1.target, expected, "{query}");
    }
    // One token after analysis stays a single term.
    assert_eq!(clauses(r#""a_b""#)[0].1.target, Target::Term("a_b".into()));
}

#[test]
fn a_suffix_remainder_after_tilde_is_unquoted() {
    for query in [r"x~a\*b", r"x~a\ b", r#""x"~a-b"#] {
        let parsed = clauses(query);
        assert_eq!(parsed.len(), 3, "{query}");
        assert_eq!(
            parsed[0].1.target,
            Target::Fuzzy {
                term: "x".into(),
                edits: MAX_FUZZY_EDITS
            },
            "{query}"
        );
        assert_eq!(parsed[1].1.target, Target::Term("a".into()), "{query}");
        assert_eq!(parsed[2].1.target, Target::Term("b".into()), "{query}");
    }
}

#[test]
fn phrases_compose_with_fields_boosts_operators_and_english_stop_gaps() {
    let parsed = clauses(r#"title:"alpha beta"^2.5 AND NOT body:"gamma delta""#);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].0, Occur::Must);
    assert_eq!(parsed[0].1.property.as_deref(), Some("title"));
    assert_eq!(parsed[0].1.boost, 2.5);
    assert_eq!(parsed[0].1.target, phrase(&[("alpha", 0), ("beta", 1)]));
    assert_eq!(parsed[1].0, Occur::MustNot);
    assert_eq!(parsed[1].1.property.as_deref(), Some("body"));
    assert_eq!(parsed[1].1.boost, 1.0);
    assert_eq!(parsed[1].1.target, phrase(&[("gamma", 0), ("delta", 1)]));

    // English stop words leave position gaps in phrase offsets.
    let parsed =
        parse(r#""the cat in the hat""#, Analyzer::English).expect(r#""the cat in the hat""#);
    assert_eq!(parsed.clauses.len(), 1);
    assert_eq!(
        leaf(&parsed.clauses[0]).target,
        phrase(&[("cat", 0), ("hat", 3)])
    );

    // A quoted phrase reducing to one token under English stays a Term;
    // reducing to zero tokens yields no clause.
    let single = parse(r#""the cat""#, Analyzer::English).expect(r#""the cat""#);
    assert_eq!(single.clauses.len(), 1);
    assert_eq!(leaf(&single.clauses[0]).target, Target::Term("cat".into()));
    assert!(parse(r#""the of""#, Analyzer::English)
        .expect(r#""the of""#)
        .clauses
        .is_empty());
}

#[test]
fn phrase_slop_is_a_typed_syntax_error_naming_tilde() {
    for (query, analyzer) in [
        (r#""alpha beta"~2"#, Analyzer::Standard),
        (r#""alpha beta"~"#, Analyzer::Standard),
        (r#""alpha beta" ~2"#, Analyzer::Standard),
        (r#"title:"alpha beta"~2^3"#, Analyzer::Standard),
        (r#""alpha beta"~1x"#, Analyzer::Standard),
        (r#""the alpha"~2"#, Analyzer::English),
    ] {
        let err = parse(query, analyzer).expect_err(query);
        assert!(matches!(err, Error::Syntax(_)), "{query}: {err:?}");
        assert!(err.to_string().contains("`~`"), "{query}: {err}");
    }
    // A quoted single term still accepts a fuzzy `~N` suffix, and an unquoted
    // backslash-escaped multi-token word stays fuzzy terms rather than phrase
    // slop (matching Lucene / Neo4j).
    let parsed = clauses(r#"title:"alpha"~2"#);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].1.property.as_deref(), Some("title"));
    assert_eq!(
        parsed[0].1.target,
        Target::Fuzzy {
            term: "alpha".into(),
            edits: 2
        }
    );
    let escaped_fuzzy = clauses(r"alpha\ beta~1");
    assert_eq!(
        escaped_fuzzy
            .iter()
            .map(|c| &c.1.target)
            .collect::<Vec<_>>(),
        [
            &Target::Fuzzy {
                term: "alpha".into(),
                edits: 1
            },
            &Target::Fuzzy {
                term: "beta".into(),
                edits: 1
            }
        ]
    );
}

#[test]
fn a_phrase_over_the_clause_cap_is_a_typed_syntax_error() {
    let make = |n: usize| {
        let body = (0..n)
            .map(|i| format!("t{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        format!("\"{body}\"")
    };
    assert_eq!(clauses(&make(MAX_QUERY_CLAUSES)).len(), 1);
    assert_syntax_error(&make(MAX_QUERY_CLAUSES + 1));
}

#[test]
fn fuzzy_suffix_forms_never_leak_digits_as_terms() {
    for (query, expected) in [
        ("kolleger~", 2),
        ("kolleger~0", 0),
        ("kolleger~1", 1),
        ("kolleger~2", 2),
        ("kolleger~1.0", 1),
        ("kolleger~2.0", 2),
        ("kolleger~3.0", 2),
    ] {
        let parsed = clauses(query);
        assert_eq!(parsed.len(), 1, "{query}");
        assert_eq!(term_of(&parsed[0].1), "kolleger", "{query}");
        assert_eq!(edits(&parsed[0]), Some(expected), "{query}");
        assert_eq!(parsed[0].1.boost, 1.0, "{query}");
    }
    // Operators still fold around a fuzzy clause.
    let parsed = clauses("kolleger~1 AND lamp");
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].0, Occur::Must);
    assert_eq!(edits(&parsed[0]), Some(1));
    assert_eq!(parsed[1].0, Occur::Must);
    assert_eq!(edits(&parsed[1]), None);
}

#[test]
fn boost_and_combined_suffixes() {
    let parsed = clauses("lamp^2.5");
    assert_eq!((edits(&parsed[0]), parsed[0].1.boost), (None, 2.5));
    let parsed = clauses("title:kolleger~1^3");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].1.property.as_deref(), Some("title"));
    assert_eq!(term_of(&parsed[0].1), "kolleger");
    assert_eq!((edits(&parsed[0]), parsed[0].1.boost), (Some(1), 3.0));
    // A zero boost is legal; the clause still exists.
    assert_eq!(clauses("lamp^0")[0].1.boost, 0.0);
}

#[test]
fn distance_above_the_maximum_clamps() {
    assert_eq!(edits(&clauses("lamp~7")[0]), Some(MAX_FUZZY_EDITS));
    // A digit run past f64's range is still a distance past the cap.
    let huge = format!("lamp~{}", "9".repeat(400));
    assert_eq!(edits(&clauses(&huge)[0]), Some(MAX_FUZZY_EDITS));
}

#[test]
fn a_wildcard_term_over_the_part_cap_is_a_typed_syntax_error() {
    let at_cap = format!("{}*", "a".repeat(MAX_WILDCARD_PARTS - 1));
    assert!(parse(&at_cap, Analyzer::Standard).is_ok());
    let over = format!("{}*", "a".repeat(MAX_WILDCARD_PARTS));
    assert_syntax_error(&over);
    // Runs of `*` collapse before the count, so they never trip it.
    let stars = "*".repeat(10 * MAX_WILDCARD_PARTS);
    assert!(parse(&format!("a{stars}b"), Analyzer::Standard).is_ok());
}

#[test]
fn a_query_over_the_clause_cap_is_a_typed_syntax_error() {
    let words = |n: usize| {
        (0..n)
            .map(|i| format!("t{i}~2"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    assert_eq!(clauses(&words(MAX_QUERY_CLAUSES)).len(), MAX_QUERY_CLAUSES);
    assert_syntax_error(&words(MAX_QUERY_CLAUSES + 1));
}

#[test]
fn one_word_cannot_append_past_the_clause_cap() {
    // A single word that analyzes into far more tokens than the cap.
    let word = (0..10 * MAX_QUERY_CLAUSES)
        .map(|i| format!("t{i}"))
        .collect::<Vec<_>>()
        .join("-");
    assert_syntax_error(&word);
}

#[test]
fn placement_and_prefix_refusals_quote_the_whole_word() {
    let message = |query: &str| {
        parse(query, Analyzer::Standard)
            .expect_err(query)
            .to_string()
    };
    assert!(message("lamp AND").contains("'AND'"));
    assert!(message("title:").contains("'title:'"));
    assert!(message(":lamp").contains("':lamp'"));
}

#[test]
fn fractions_are_minimum_similarity_relative_to_term_length() {
    // Calibrated against Neo4j 2026.09-enterprise: `~0.8` on the
    // 8-character `kolleger` matches like `~1`; 0 is exact; whole
    // numbers of 1 or more clamp like integers.
    assert_eq!(edits(&clauses("kolleger~0.8")[0]), Some(1));
    assert_eq!(edits(&clauses("kolleger~0.0")[0]), Some(0));
    assert_eq!(edits(&clauses("kolleger~0.1")[0]), Some(2));
    assert_eq!(edits(&clauses("abc~0.5")[0]), Some(1));
    assert_eq!(edits(&clauses("kolleger~2.0")[0]), Some(2));
}

#[test]
fn text_after_a_tilde_is_a_new_word() {
    // `term~1x` is a bare `~` plus the separate term `1x`.
    let parsed = clauses("kolleger~1x");
    assert_eq!(parsed.len(), 2);
    assert_eq!(
        (term_of(&parsed[0].1), edits(&parsed[0])),
        ("kolleger", Some(2))
    );
    assert_eq!((term_of(&parsed[1].1), edits(&parsed[1])), ("1x", None));
    assert_eq!(parsed[1].0, Occur::Should);
    // A suffix remainder may open with a `+`/`-`/`!` modifier (`x~+beta`).
    let parsed = clauses("x~+beta");
    assert_eq!(parsed.len(), 2);
    assert_eq!(
        parsed[0].1.target,
        Target::Fuzzy {
            term: "x".into(),
            edits: MAX_FUZZY_EDITS
        }
    );
    assert_eq!(parsed[1].0, Occur::Must);
    assert_eq!(term_of(&parsed[1].1), "beta");
}

#[test]
fn a_detached_suffix_binds_to_the_previous_word() {
    // `term ~1` reads like `term~1`.
    let parsed = clauses("kolleger ~1");
    assert_eq!(parsed.len(), 1);
    assert_eq!(
        (term_of(&parsed[0].1), edits(&parsed[0])),
        ("kolleger", Some(1))
    );
    let parsed = clauses("a AND kolleger ~1 ^2");
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[1].0, Occur::Must);
    assert_eq!((edits(&parsed[1]), parsed[1].1.boost), (Some(1), 2.0));
    let parsed = clauses("kolleger ~");
    assert_eq!(edits(&parsed[0]), Some(MAX_FUZZY_EDITS));
    let parsed = clauses("a AND kolleger ~1");
    assert_eq!(parsed[0].0, Occur::Must);
}

#[test]
fn wildcard_terms_are_patterns_lowercased() {
    let parsed = clauses("Kollegg* ?ollegger *gger");
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed[0].1.target, wildcard("kollegg*"));
    assert_eq!(parsed[1].1.target, wildcard("?ollegger"));
    assert_eq!(parsed[2].1.target, wildcard("*gger"));
    assert!(parsed.iter().all(|clause| clause.0 == Occur::Should));
}

#[test]
fn wildcards_combine_with_operators_fields_and_boost() {
    let parsed = clauses("title:kolleg*^3 AND NOT lamp*");
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].1.property.as_deref(), Some("title"));
    assert_eq!(parsed[0].1.target, wildcard("kolleg*"));
    assert_eq!((parsed[0].0, parsed[0].1.boost), (Occur::Must, 3.0));
    assert_eq!(parsed[1].0, Occur::MustNot);
    assert_eq!(parsed[1].1.target, wildcard("lamp*"));
    // A bare wildcard may carry a boost; `*:` names every field.
    let parsed = clauses("*:*^2");
    assert_eq!(parsed[0].1.property, None);
    assert_eq!(parsed[0].1.target, wildcard("*"));
    assert_eq!(parsed[0].1.boost, 2.0);
}

#[test]
fn a_fuzzy_suffix_on_a_wildcard_is_ignored() {
    let parsed = clauses("kolleg*~1");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].1.target, wildcard("kolleg*"));
}

#[test]
fn escaped_and_quoted_wildcard_characters_are_ordinary_text() {
    // `kollegger\*` is the term `kollegger`; `"tok1*"` is the term `tok1`
    // (a quoted word is plain text). Grouping parentheses wrap a wildcard.
    assert_eq!(
        clauses(r"kollegger\*")[0].1.target,
        Target::Term("kollegger".into())
    );
    assert_eq!(
        clauses("\"tok1*\"")[0].1.target,
        Target::Term("tok1".into())
    );
    let grouped = parse_std("(tok1*)");
    assert_eq!(grouped.clauses.len(), 1);
    let inner = subgroup(&grouped.clauses[0]);
    assert_eq!(leaf(&inner.clauses[0]).target, wildcard("tok1*"));
}

#[test]
fn a_quoted_operator_modifier_or_regex_is_a_term() {
    // Quoting makes the characters literal: no operator fold, no clause
    // modifier, no regex rejection.
    for query in [r#""AND""#, r#""+alpha""#, r#""/re/""#] {
        let parsed = parse(query, Analyzer::Standard).expect(query);
        assert_eq!(parsed.clauses.len(), 1, "{query}");
        assert_eq!(parsed.clauses[0].occur, Occur::Should, "{query}");
    }
}

#[test]
fn a_wildcard_folds_only_under_a_folding_analyzer() {
    let folding = |query: &str| {
        parse(query, Analyzer::StandardFolding)
            .expect(query)
            .clauses
    };
    assert_eq!(leaf(&folding("M\u{dc}LL*")[0]).target, wildcard("mull*"));
    assert_eq!(leaf(&folding("EIFR\u{c9}*")[0]).target, wildcard("eifre*"));
    // The standard analyzer keeps the accent (lowercased only).
    let plain = clauses("M\u{dc}LL*");
    assert_eq!(plain[0].1.target, wildcard("m\u{fc}ll*"));
    assert_ne!(plain[0].1.target, wildcard("mull*"));
}

#[test]
fn a_fuzzy_term_is_not_folded_by_the_query_parser() {
    let parsed = parse("Eifr\u{e9}m~1", Analyzer::StandardFolding).expect("Eifr\u{e9}m~1");
    assert_eq!(
        leaf(&parsed.clauses[0]).target,
        Target::Fuzzy {
            term: "eifr\u{e9}m".into(),
            edits: 1
        }
    );
    let parsed = parse("Eifr\u{e9}m", Analyzer::StandardFolding).expect("Eifr\u{e9}m");
    assert_eq!(
        leaf(&parsed.clauses[0]).target,
        Target::Term("eifrem".into())
    );
}

/// [ADR-1072]: a group with no `Must` whose every `Should` is an exact term
/// prohibited in the same field admits no document, as does the existing
/// `Must`/`MustNot` contradiction. A surviving optional or required term, a
/// different field, and any non-exact (group, phrase, wildcard, fuzzy)
/// `Should` keep the group alive.
#[test]
fn only_a_wholly_prohibited_optional_group_admits_nothing() {
    for query in [
        "other -other",
        "other AND NOT other",
        "other -other -absent",
        "other^3 -other",
        "common -common other -other",
        "body:other -body:other",
        "+other -other",
        "-other +other",
    ] {
        assert!(parse_std(query).has_contradictory_terms(), "{query}");
    }

    for query in [
        // A surviving optional or required term keeps the group.
        "needle -other",
        "other -needle",
        "+needle other -other",
        // Different fields never contradict.
        "body:other -title:other",
        "title:other -body:other",
        // A group, phrase, wildcard or fuzzy `Should` is not an exact term.
        "other -other (needle)",
        "other -other \"alpha beta\"",
        "other -other oth*",
        "other -other othe~1",
        // A non-exact `MustNot` proves nothing either.
        "other -oth*",
    ] {
        assert!(!parse_std(query).has_contradictory_terms(), "{query}");
    }

    // A `field:(...)` clause nests its own `Group`, inheriting the field for
    // its unqualified leaves; the proof judges that inner group.
    let inner = |query: &str| {
        let outer = parse_std(query);
        assert!(!outer.has_contradictory_terms(), "{query} outer");
        subgroup(&outer.clauses[0]).has_contradictory_terms()
    };
    assert!(inner("body:(other -other)"), "body:(other -other)");
    assert!(
        !inner("body:(other -title:other)"),
        "body:(other -title:other)"
    );
}
