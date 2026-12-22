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

/// A group with one live alternative is not vetoed: the scan reads the
/// postings and the answer carries the same score bits as the query with
/// the dead alternative removed.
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
    assert!(dead_facts.postings_read >= DOCS as u64, "{dead_facts:?}");
    for query in [
        "(absent OR needle) AND common",
        "common AND (absent OR (needle AND common))",
    ] {
        for spelling in SPELLINGS {
            let (facts, rows) = profiled(&mut c, query, spelling);
            assert!(facts.postings_read >= DOCS as u64, "{query}: {facts:?}");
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
