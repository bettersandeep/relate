//! A fulltext AND drives from its rarest required posting list and seeks
//! the others (ADR-0951): `common AND needle` over a corpus carrying
//! `common` everywhere and `needle` once reads two postings, where the
//! sequential merge read every `common` posting. PROFILE plan-shape
//! assertions pin the work of the base query and its syntactic
//! perturbations (clause order, `+` modifiers, `$param` vs literal, nested
//! required groups, `SHOULD` and `MUST NOT` followers, boosts) on the
//! same leapfrog profile, and a dense control pins the cost comparison
//! keeping a pair that overlaps heavily on the sequential merge. The
//! answers are compared by score bits with the query spelled as an OR,
//! which folds the same addends in the same order.

use relate::PreviewFeature;

use crate::common;
use common::fulltext::{profile_search, QuerySource};
use common::rows::score_bits;

const DOCS: i64 = 24_000;

/// `DOCS` documents carrying `common`; the first also `ban`, the middle
/// one `rare2`, the last `needle rare2 extra`; the even ones `evenx`.
fn store() -> relate::Connection {
    let mut c = common::fixtures::gated_connection(&[PreviewFeature::HybridSearch]);
    c.query("CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.body]")
        .unwrap();
    c.query(&format!(
        "UNWIND range(1, {DOCS}) AS i CREATE (:Doc {{id: i, body: 'common' \
         + CASE WHEN i = 1 THEN ' ban' ELSE '' END \
         + CASE WHEN i = {half} THEN ' rare2' ELSE '' END \
         + CASE WHEN i = {DOCS} THEN ' needle rare2 extra' ELSE '' END \
         + CASE WHEN i % 2 = 0 THEN ' evenx' ELSE '' END}})",
        half = DOCS / 2
    ))
    .unwrap();
    c.query("CALL db.awaitIndexes()").unwrap();
    c
}

/// Both spellings of one query operand: inline text and the `$q` parameter.
fn spellings(query: &str) -> [QuerySource<'_>; 2] {
    [QuerySource::Literal(query), QuerySource::Param]
}

/// The base query and every perturbation land on the leapfrog's work
/// profile: `needle` (or the rarest required list) proposes the one
/// candidate and each other list is read once at it.
#[test]
fn the_reported_shape_and_its_perturbations_read_only_the_rare_lists() {
    let mut c = store();
    for (query, postings_read) in [
        ("common AND needle", 2),
        ("needle AND common", 2),
        ("+common +needle", 2),
        ("needle^2 AND common", 2),
        ("common AND needle AND rare2", 3),
        ("common AND (needle AND rare2)", 3),
        ("common AND (+needle +rare2)", 3),
        // A `MUST NOT` follower that sits before the candidate is skipped
        // past with no read; a `SHOULD` follower is read at the candidate.
        ("common AND needle -ban", 2),
        ("common AND needle extra", 3),
    ] {
        for source in spellings(query) {
            let (facts, rows) = profile_search(&mut c, "Doc", "ft", query, source);
            assert_eq!(facts.postings_read, postings_read, "{query}: {facts:?}");
            assert_eq!(facts.docs_scored, 1, "{query}: {facts:?}");
            assert_eq!(rows.len(), 1, "{query}: {rows:?}");
            assert_eq!(score_bits(&rows)[0].0, DOCS, "{query}");
        }
    }
}

/// The score of the one hit is the sum the unrestricted OR spelling gives
/// the same document, bit for bit.
#[test]
fn the_leapfrog_hit_scores_the_bits_the_or_spelling_gives_it() {
    let mut c = store();
    for (and_query, or_query) in [
        ("common AND needle", "common needle"),
        ("common AND needle AND rare2", "common needle rare2"),
        ("common AND needle extra", "common needle extra"),
    ] {
        let (_, and_rows) = profile_search(
            &mut c,
            "Doc",
            "ft",
            and_query,
            QuerySource::Literal(and_query),
        );
        let (_, or_rows) = profile_search(
            &mut c,
            "Doc",
            "ft",
            or_query,
            QuerySource::Literal(or_query),
        );
        let top = score_bits(&or_rows)[0];
        assert_eq!(score_bits(&and_rows), vec![top], "{and_query}");
    }
}

/// A mandatory OR group's live alternatives drive the intersection as one
/// union: the union's documents are the candidates and the required
/// `common` list is sought to them, once per candidate. Every spelling and
/// operand source lands on the same work profile, and the two hits score
/// the bits the OR spelling gives them.
#[test]
fn a_mandatory_or_group_drives_from_its_alternatives_union() {
    let mut c = store();
    for (terms, postings_read) in [("ban OR needle", 4), ("rare2 OR needle", 5)] {
        let reference = format!("({terms}) OR common");
        let (_, or_rows) = profile_search(&mut c, "Doc", "ft", &reference, QuerySource::Param);
        let expected = score_bits(&or_rows);
        for query in [
            format!("({terms}) AND common"),
            format!("common AND ({terms})"),
            format!("+common +({terms})"),
        ] {
            for source in spellings(&query) {
                let (facts, rows) = profile_search(&mut c, "Doc", "ft", &query, source);
                assert_eq!(facts.postings_read, postings_read, "{query}: {facts:?}");
                assert_eq!(facts.docs_scored, 2, "{query}: {facts:?}");
                assert_eq!(score_bits(&rows), expected[..2], "{query}");
            }
        }
    }
}

/// A boost changes the score, never the work: the boosted group reads the
/// same four entries. A `MUST NOT` follower is read at the one candidate it
/// sits past, and it still culls the second candidate.
#[test]
fn a_boosted_or_group_and_a_must_not_follower_keep_the_union_driver() {
    let mut c = store();
    for (query, postings_read, docs_scored) in [
        ("(ban^2 OR needle) AND common", 4, 2),
        ("(ban OR needle) AND common -extra", 5, 1),
    ] {
        let (facts, _) = profile_search(&mut c, "Doc", "ft", query, QuerySource::Literal(query));
        assert_eq!(facts.postings_read, postings_read, "{query}: {facts:?}");
        assert_eq!(facts.docs_scored, docs_scored, "{query}: {facts:?}");
    }
}

/// An OR-only query has no required unit to drive, so it keeps the
/// sequential merge and reads just the alternatives' own entries.
#[test]
fn an_or_only_query_reads_the_alternatives_sequentially() {
    let mut c = store();
    let (facts, rows) = profile_search(
        &mut c,
        "Doc",
        "ft",
        "ban OR needle",
        QuerySource::Literal("ban OR needle"),
    );
    assert_eq!(facts.postings_read, 2, "{facts:?}");
    assert_eq!(rows.len(), 2, "{rows:?}");
}

/// A dense control: `evenx` in half the documents beside `common` in all
/// of them. Seeking would cost more than reading through, so the cost
/// comparison keeps the sequential merge and the full postings are read.
#[test]
fn a_dense_pair_stays_on_the_sequential_merge() {
    let mut c = store();
    for query in ["common AND evenx", "evenx AND common"] {
        let (facts, _) = profile_search(&mut c, "Doc", "ft", query, QuerySource::Literal(query));
        assert_eq!(
            facts.postings_read,
            (DOCS + DOCS / 2) as u64,
            "{query}: {facts:?}"
        );
        assert_eq!(facts.docs_scored, (DOCS / 2) as u64, "{query}: {facts:?}");
    }
}
