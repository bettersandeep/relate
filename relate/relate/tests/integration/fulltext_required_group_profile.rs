//! A required boolean group none of whose alternatives has a live stream
//! ends the fulltext scan before any posting is read (ADR-0897 §9 work
//! facts, ADR-0927 grouping): `common AND (missing OR absent)` reads no
//! `common` postings and returns nothing, while a group with one live
//! alternative still scans and scores bit-identically to the same query
//! with a dead alternative stripped.

use relate::{FulltextScanCounters, PreviewFeature, Value};

use crate::common;
use common::fulltext::QuerySource;
use common::rows::score_bits;

const DOCS: i64 = 2000;

/// `DOCS` documents carrying `common`; only the last also carries `needle`.
fn store() -> relate::Connection {
    let mut c = common::fixtures::gated_connection(&[PreviewFeature::HybridSearch]);
    c.query("CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.body]")
        .unwrap();
    c.query(&format!(
        "UNWIND range(1, {DOCS}) AS i CREATE (:Doc {{id: i, \
         body: CASE WHEN i = {DOCS} THEN 'common needle' ELSE 'common' END}})"
    ))
    .unwrap();
    c.query("CALL db.awaitIndexes()").unwrap();
    c
}

/// The two spellings of the query operand every case sweeps.
#[derive(Clone, Copy)]
enum Spelling {
    Inline,
    Bound,
}

const SPELLINGS: [Spelling; 2] = [Spelling::Inline, Spelling::Bound];

impl Spelling {
    fn source(self, query: &str) -> QuerySource<'_> {
        match self {
            Self::Inline => QuerySource::Literal(query),
            Self::Bound => QuerySource::Param,
        }
    }
}

/// The scan's work facts and the answer rows of one PROFILEd query.
fn profiled(
    c: &mut relate::Connection,
    query: &str,
    spelling: Spelling,
) -> (FulltextScanCounters, Vec<Vec<Value>>) {
    common::fulltext::profile_search(c, "Doc", "ft", query, spelling.source(query))
}

/// The one hit of a live-alternative query: its id and score bits.
fn single_hit(rows: &[Vec<Value>], query: &str) -> (i64, u64) {
    assert_eq!(rows.len(), 1, "{query}: {rows:?}");
    score_bits(rows)[0]
}

/// Every spelling of the dead required group reads nothing and returns
/// nothing: inline or bound, either clause order, nested, `+` form.
#[test]
fn a_dead_required_group_reads_no_postings_on_every_spelling() {
    let mut c = store();
    for query in [
        "common AND (missing OR absent)",
        "(missing OR absent) AND common",
        "common AND (missing OR (absent AND other))",
        "common AND ((missing OR absent) OR (gone AND away))",
        "+common +(missing absent)",
    ] {
        for spelling in SPELLINGS {
            let (facts, rows) = profiled(&mut c, query, spelling);
            assert_eq!(facts.postings_read, 0, "{query}: {facts:?}");
            assert_eq!(facts.docs_scored, 0, "{query}: {facts:?}");
            assert!(rows.is_empty(), "{query}: {rows:?}");
        }
    }
}

/// A group with one live alternative is not vetoed, and that alternative
/// drives the AND (ADR-1031): the scan reads the plain query's entries and
/// the answer carries the same score bits as the query with the dead
/// alternative removed.
#[test]
fn a_group_with_one_live_alternative_still_scans_identically() {
    let mut c = store();
    let (dead_facts, dead_rows) =
        profiled(&mut c, "common AND (needle OR absent)", Spelling::Inline);
    let (plain_facts, plain_rows) = profiled(&mut c, "common AND (needle)", Spelling::Inline);
    let hit = single_hit(&dead_rows, "common AND (needle OR absent)");
    assert_eq!(hit.0, DOCS);
    assert_eq!(hit, single_hit(&plain_rows, "common AND (needle)"));
    assert_eq!(dead_facts.postings_read, plain_facts.postings_read);
    assert_eq!(dead_facts.postings_read, 2, "{dead_facts:?}");
    for (query, postings_read) in [
        ("(absent OR needle) AND common", 2),
        // The nested group's own `common` cursor is required as well.
        ("common AND (absent OR (needle AND common))", 3),
    ] {
        for spelling in SPELLINGS {
            let (facts, rows) = profiled(&mut c, query, spelling);
            assert_eq!(facts.postings_read, postings_read, "{query}: {facts:?}");
            assert_eq!(single_hit(&rows, query).0, DOCS, "{query}");
        }
    }
}

#[test]
fn contradictory_exact_terms_discard_only_their_own_group() {
    let mut c = store();
    for spelling in SPELLINGS {
        for query in [
            "common AND NOT COMMON",
            "-common +common",
            "body:common AND NOT body:common^2",
            "needle AND (common AND NOT common)",
        ] {
            let (facts, rows) = profiled(&mut c, query, spelling);
            assert!(rows.is_empty(), "{query}: {rows:?}");
            assert_eq!((facts.postings_read, facts.docs_scored), (0, 0), "{query}");
        }
        let (_, expected) = profiled(&mut c, "needle", spelling);
        let query = "(common AND NOT common) OR needle";
        let (facts, rows) = profiled(&mut c, query, spelling);
        assert_eq!(facts.postings_read, 1);
        assert_eq!(single_hit(&rows, query), single_hit(&expected, "needle"));

        for query in [
            "body:needle AND NOT title:needle",
            "needle OR absent -absent",
            "needle -the",
        ] {
            let (_, rows) = profiled(&mut c, query, spelling);
            assert_eq!(single_hit(&rows, query), single_hit(&expected, "needle"));
        }
    }
}

/// The issue's fixture: 4,096 documents carrying `common`; the last also
/// `needle`, the rest `other`.
const REPRO_DOCS: i64 = 4096;

fn repro_store() -> relate::Connection {
    let mut c = common::fixtures::gated_connection(&[PreviewFeature::HybridSearch]);
    c.query(&format!(
        "UNWIND range(1, {REPRO_DOCS}) AS i CREATE (:Doc {{id: i, \
         t: CASE WHEN i = {REPRO_DOCS} THEN 'common needle' ELSE 'common other' END}})"
    ))
    .unwrap();
    c.query("CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.t]")
        .unwrap();
    c.query("CALL db.awaitIndexes()").unwrap();
    c
}

/// Four documents over two indexed fields, so the same term lives in
/// different fields: doc 2 is `title:alpha` with `body:beta`, doc 4 is
/// `title:alpha` with `body:gamma`.
fn two_field_store() -> relate::Connection {
    let mut c = common::fixtures::gated_connection(&[PreviewFeature::HybridSearch]);
    c.query("CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.body, n.title]")
        .unwrap();
    c.query(
        "UNWIND range(1, 4) AS i CREATE (:Doc {id: i, \
         body: CASE i WHEN 1 THEN 'alpha' WHEN 2 THEN 'beta' \
         WHEN 3 THEN 'alpha beta' ELSE 'gamma' END, \
         title: CASE WHEN i % 2 = 0 THEN 'alpha' ELSE 'none' END})",
    )
    .unwrap();
    c.query("CALL db.awaitIndexes()").unwrap();
    c
}

fn ids(rows: &[Vec<Value>]) -> Vec<i64> {
    score_bits(rows).into_iter().map(|(id, _)| id).collect()
}

fn sorted_ids(rows: &[Vec<Value>]) -> Vec<i64> {
    let mut ids = ids(rows);
    ids.sort_unstable();
    ids
}

/// The reported shape: `needle OR (other -other)` reads only `needle`'s
/// single posting, and every perturbation (clause order, a group boost, a
/// `+`-promoted group, an `AND NOT` group) lands on the same work profile and
/// the reference `needle` answer with identical score bits (ADR-1072).
#[test]
fn a_group_of_only_prohibited_optional_terms_reads_only_its_live_sibling() {
    let mut c = repro_store();
    for spelling in SPELLINGS {
        let (_, reference) = profiled(&mut c, "needle", spelling);
        assert_eq!(ids(&reference), vec![REPRO_DOCS]);
        for query in [
            "needle OR (other -other)",
            "(other -other) OR needle",
            "needle OR (other -other)^4",
            "needle OR (+other -other)",
            "needle OR (other AND NOT other)",
            "needle OR (other -other -absent)",
        ] {
            let (facts, rows) = profiled(&mut c, query, spelling);
            assert_eq!(facts.postings_read, 1, "{query}: {facts:?}");
            assert_eq!(facts.docs_scored, 1, "{query}: {facts:?}");
            assert_eq!(ids(&rows), ids(&reference), "{query}");
            assert_eq!(score_bits(&rows), score_bits(&reference), "{query}");
        }
        // Without the parentheses at the top level `needle` is a surviving
        // optional sibling, so the proof does not hold: both dense `other`
        // postings still read and `-other` keeps the answer.
        let (facts, rows) = profiled(&mut c, "needle OR other -other", spelling);
        // Both `other` cursors (the `Should` and the `MustNot`) still read.
        assert_eq!(
            facts.postings_read,
            (REPRO_DOCS * 2 - 1) as u64,
            "no parens: {facts:?}"
        );
        assert_eq!(ids(&rows), vec![REPRO_DOCS], "no parens");
    }
}

/// The proof is confined to one field: a `Should` and a `MustNot` naming the
/// same term in different fields still matches, so the group is not pruned; a
/// same-field prohibited group is pruned to the reference answer; a wildcard
/// `Should` blocks the proof; a required positive beside an emptied group
/// reads nothing (ADR-1072).
#[test]
fn the_proof_holds_only_within_one_field() {
    let mut c = two_field_store();
    for spelling in SPELLINGS {
        let (_, reference) = profiled(&mut c, "beta", spelling);
        assert_eq!(sorted_ids(&reference), vec![2, 3]);

        // Same field: pruned, the answer and scores equal bare `beta`.
        let (same_facts, same_rows) =
            profiled(&mut c, "beta OR (body:alpha -body:alpha)", spelling);
        assert_eq!(ids(&same_rows), ids(&reference), "{same_facts:?}");
        assert_eq!(score_bits(&same_rows), score_bits(&reference));
        assert_eq!(same_facts.postings_read, 2, "{same_facts:?}");

        // Different fields: `title:alpha` survives `-body:alpha`, admitting
        // doc 4 (title alpha, body gamma); the group is not pruned.
        let (_, rows) = profiled(&mut c, "beta OR (title:alpha -body:alpha)", spelling);
        assert_eq!(sorted_ids(&rows), vec![2, 3, 4]);

        // A wildcard `Should` is not an exact term and blocks the proof, so
        // its matches survive the field-qualified `MustNot`.
        let (_, rows) = profiled(&mut c, "beta OR (alph* -body:alpha)", spelling);
        assert_eq!(sorted_ids(&rows), vec![2, 3, 4]);

        // Two emptied groups over both fields read nothing.
        let (facts, rows) = profiled(
            &mut c,
            "(body:alpha -body:alpha) OR (title:alpha -title:alpha)",
            spelling,
        );
        assert!(rows.is_empty(), "{rows:?}");
        assert_eq!(facts.postings_read, 0, "{facts:?}");

        // A nested emptied group leaves the surviving outer alternative, and
        // a required positive beside an emptied group reads nothing.
        let (facts, rows) = profiled(
            &mut c,
            "beta OR ((body:alpha -body:alpha) OR absent)",
            spelling,
        );
        assert_eq!(facts.postings_read, 2, "{facts:?}");
        assert_eq!(ids(&rows), ids(&reference));
        let (facts, rows) = profiled(&mut c, "beta AND (body:alpha -body:alpha)", spelling);
        assert!(rows.is_empty(), "{rows:?}");
        assert_eq!(facts.postings_read, 0, "{facts:?}");
    }
}
