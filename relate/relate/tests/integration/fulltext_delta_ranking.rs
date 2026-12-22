//! Fulltext delta ranking (ADR-0973): hits after a few committed property
//! edits are ranked from the stale cached corpus through an overlay of the
//! edited documents, and every answer equals a fresh corpus's, ids and score
//! bits. The differential oracle is the uncommitted-overlay path (a rebuild
//! the statement makes for itself); the PROFILE `corpus_delta` fact and the
//! graph-slot build counter say which path served.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use relate::{Connection, Database, Value};
use relate_executor::take_fulltext_corpus_builds;
use relate_model::EntityKind;

use crate::common;
use common::fulltext::{
    answer, assert_agrees, entry_statements as statements, oracle, search_answer as search,
};
use common::plan::{assert_searches, fulltext_scan};

fn builds(labels: &[&str], properties: &[&str]) -> u64 {
    take_fulltext_corpus_builds(EntityKind::Node, labels, properties, "standard")
}

fn q(text: &str) -> BTreeMap<String, Value> {
    common::values::params(&[("q", Value::String(text.into()))])
}

/// `count` nodes `(:label {id, title, body})`: bodies differ in length so a
/// single edit moves the average, and every document carries `common`.
fn seeded(label: &str, index: &str, count: i64) -> (Database, Connection) {
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query(&format!(
        "CREATE FULLTEXT INDEX {index} FOR (n:{label}) ON EACH [n.title, n.body]"
    ))
    .unwrap();
    c.query(&format!(
        "UNWIND range(0, {}) AS i CREATE (:{label} {{id: i, title: 't' + toString(i) + ' common', \
         body: 'common base w' + toString(i) + CASE WHEN i % 5 = 0 THEN ' extra padding words here' ELSE '' END}})",
        count - 1
    ))
    .unwrap();
    (db, c)
}

/// The PROFILE facts of one statement with `$q = term`.
fn facts(c: &mut Connection, statement: &str, term: &str) -> relate::FulltextScanCounters {
    let result = c
        .query_with_params(&format!("PROFILE {statement}"), q(term))
        .unwrap();
    fulltext_scan(&result)
}

/// Warm the slot with an absent term, drain the build counter, then make one
/// committed edit: the next hit query is the first delta candidate.
fn warm_then_edit(c: &mut Connection, stmt: &str, labels: &[&str], edit: &str) {
    assert!(answer(c, stmt, &q("zzqxv")).is_empty());
    let _ = builds(labels, &["title", "body"]);
    c.query(edit).unwrap();
}

#[test]
fn a_hit_after_an_edit_is_a_delta_serve_with_no_rebuild() {
    const LABEL: &[&str] = &["FtDeltaServe"];
    let (_db, mut c) = seeded("FtDeltaServe", "ft_delta_serve", 40);
    let stmt = search("ft_delta_serve", "FtDeltaServe");
    warm_then_edit(
        &mut c,
        &stmt,
        LABEL,
        "MATCH (n:FtDeltaServe {id: 3}) SET n.body = 'needle needle base'",
    );
    let served = facts(&mut c, &stmt, "needle");
    assert_eq!(
        (
            served.corpus_delta,
            served.corpus_builds(),
            served.corpus_warm
        ),
        (1, 0, 0),
        "{served:?}"
    );
    assert_eq!(builds(LABEL, &["title", "body"]), 0);
    assert_eq!(
        answer(&mut c, &stmt, &q("needle")),
        oracle(&mut c, &stmt, &q("needle"))
    );
    // A term the edit did not touch still scores with the corrected N and avgdl.
    assert_eq!(
        answer(&mut c, &stmt, &q("common")),
        oracle(&mut c, &stmt, &q("common"))
    );
    assert_eq!(builds(LABEL, &["title", "body"]), 0);
}

#[test]
fn sparse_and_seeks_across_edited_and_stale_postings() {
    for edits in [1, 16, 17] {
        let (_db, mut c) = seeded("FtDeltaSeek", "ft_delta_seek", 256);
        let stmt = search("ft_delta_seek", "FtDeltaSeek");
        warm_then_edit(&mut c, &stmt, &["FtDeltaSeek"], &format!(
            "MATCH (n:FtDeltaSeek) WHERE n.id >= 100 AND n.id < {} SET n.body = CASE WHEN n.id = 100 THEN 'common common w115' ELSE 'common replacement' END",
            100 + edits
        ));
        // The edit adds w115 at 100 and, for a long enough journal, removes it at 115.
        for (term, hits) in [
            ("body:common AND body:w115", if edits == 1 { 2 } else { 1 }),
            ("body:common AND body:w240", 1),
        ] {
            let scan = facts(&mut c, &stmt, term);
            assert_eq!(scan.corpus_delta, u64::from(edits <= 16), "{scan:?}");
            assert_eq!(scan.postings_read, 2 * hits, "{scan:?}");
            let ranked = answer(&mut c, &stmt, &q(term));
            assert_eq!(ranked.len() as u64, hits);
            assert_eq!(ranked, oracle(&mut c, &stmt, &q(term)));
        }
    }
}

const ELIGIBLE: &[&str] = &[
    "needle",
    "common",
    "w5",
    "w6",
    "needle common",
    "+needle +common",
    "+common -needle",
    "needle^3 common",
    "(needle OR w6) common",
    "(common AND needle)",
    "NOT needle common",
    "body:needle",
    "title:common",
    "title:t1 body:needle",
    "zzqxv",
];

/// Shapes the overlay does not correct: they take the rebuild and must still
/// match it.
const FALLBACK: &[&str] = &[
    "needle*",
    "\"common needle\"",
    "needle~1",
    "common needle~",
    "needl? common",
];

#[test]
fn edit_steps_match_a_fresh_corpus_for_every_exact_term_shape() {
    let (db, mut c) = seeded("FtDeltaMatrix", "ft_delta_matrix", 64);
    let mut other = db.connect().unwrap();
    let stmts = statements("ft_delta_matrix", "FtDeltaMatrix");
    // `(step, writer is the second connection, statement)`
    let steps: &[(&str, bool, &str)] = &[
        (
            "introduce a term",
            false,
            "MATCH (n:FtDeltaMatrix {id: 1}) SET n.body = 'needle delta'",
        ),
        (
            "length change",
            false,
            "MATCH (n:FtDeltaMatrix {id: 1}) SET n.body = 'needle needle delta delta delta'",
        ),
        (
            "delete the term again",
            false,
            "MATCH (n:FtDeltaMatrix {id: 1}) SET n.body = 'plain'",
        ),
        (
            "string array",
            false,
            "MATCH (n:FtDeltaMatrix {id: 2}) SET n.body = ['needle array', 'second element']",
        ),
        (
            "remove the property",
            false,
            "MATCH (n:FtDeltaMatrix {id: 3}) REMOVE n.body",
        ),
        (
            "non-string value",
            false,
            "MATCH (n:FtDeltaMatrix {id: 4}) SET n.body = 42",
        ),
        (
            "empty string",
            false,
            "MATCH (n:FtDeltaMatrix {id: 5}) SET n.body = ''",
        ),
        (
            "title edit",
            false,
            "MATCH (n:FtDeltaMatrix {id: 6}) SET n.title = 'needle title t6 common'",
        ),
        (
            "both properties",
            false,
            "MATCH (n:FtDeltaMatrix {id: 7}) SET n.title = 'needle', n.body = 'needle body'",
        ),
        (
            "a common term vanishes from one doc",
            false,
            "MATCH (n:FtDeltaMatrix {id: 8}) SET n.body = 'only w8', n.title = 'only'",
        ),
        (
            "second connection edit",
            true,
            "MATCH (n:FtDeltaMatrix {id: 10}) SET n.body = 'needle concurrent common'",
        ),
        (
            "re-edit of a journaled node",
            false,
            "MATCH (n:FtDeltaMatrix {id: 10}) SET n.body = 'needle needle needle'",
        ),
    ];
    for (step, second, edit) in steps {
        // A clean slot per step: the matrix below would otherwise carry the
        // dirt (and its serve allowance) from step to step.
        assert!(answer(&mut c, &stmts[0], &q("zzqxv")).is_empty());
        let writer = if *second { &mut other } else { &mut c };
        writer.query(edit).unwrap();
        let first = facts(&mut c, &stmts[0], "needle");
        assert_eq!(
            first.corpus_delta, 1,
            "{step}: the first hit is a delta serve: {first:?}"
        );
        assert_eq!(first.corpus_builds(), 0, "{step}: {first:?}");
        assert_agrees(&mut c, &stmts, ELIGIBLE, step);
        assert_agrees(&mut c, &stmts[..1], FALLBACK, step);
    }
}

/// Each analyzer's tokenization is the corpus builder's own, so stemmed and
/// folded edits score as a rebuild does; a multi-label index shares one
/// corpus across labels.
#[test]
fn analyzer_and_multi_label_variants_match_a_fresh_corpus() {
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    for ddl in [
        "CREATE FULLTEXT INDEX ft_dlt_eng FOR (n:FtDltEng) ON EACH [n.body] \
         OPTIONS {indexConfig: {`fulltext.analyzer`: 'english'}}",
        "CREATE FULLTEXT INDEX ft_dlt_fold FOR (n:FtDltFold) ON EACH [n.body] \
         OPTIONS {indexConfig: {`fulltext.analyzer`: 'standard-folding'}}",
        "CREATE FULLTEXT INDEX ft_dlt_ml FOR (n:FtDltMa|FtDltMb) ON EACH [n.body]",
    ] {
        c.query(ddl).unwrap();
    }
    c.query(
        "UNWIND range(0, 31) AS i CREATE \
         (:FtDltEng {id: i, body: 'the common base ' + toString(i)}), \
         (:FtDltFold {id: i, body: 'common base ' + toString(i)}), \
         (:FtDltMa {id: i, body: 'common ' + toString(i)}), \
         (:FtDltMb {id: 100 + i, body: 'common ' + toString(i)})",
    )
    .unwrap();
    let cases: &[(&str, &str, &[&str], &[&str])] = &[
        (
            "ft_dlt_eng",
            "FtDltEng",
            &["run", "needle", "needles", "the", "common"],
            &[
                "MATCH (n:FtDltEng {id: 1}) SET n.body = 'running the needles'",
                "MATCH (n:FtDltEng {id: 2}) SET n.body = 'a needle'",
            ],
        ),
        (
            "ft_dlt_fold",
            "FtDltFold",
            &["cafe", "caf\u{e9}", "needle", "CAFE", "common"],
            &[
                "MATCH (n:FtDltFold {id: 1}) SET n.body = 'caf\u{e9} needle'",
                "MATCH (n:FtDltFold {id: 2}) SET n.body = 'CAFE'",
            ],
        ),
        (
            "ft_dlt_ml",
            "FtDltMa|FtDltMb",
            &["needle", "common"],
            &[
                "MATCH (n:FtDltMb {id: 101}) SET n.body = 'needle ml'",
                "MATCH (n:FtDltMa {id: 2}) SET n.body = 'plain'",
            ],
        ),
    ];
    for (index, label, terms, edits) in cases {
        let stmt = search(index, label);
        assert!(answer(&mut c, &stmt, &q("zzqxv")).is_empty());
        for edit in *edits {
            c.query(edit).unwrap();
            assert_agrees(
                &mut c,
                std::slice::from_ref(&stmt),
                terms,
                &format!("{index} {edit}"),
            );
        }
    }
}

/// PROFILE plan-shape: the base query and its syntactic perturbations are all
/// delta serves planned as the same `SEARCH`, with no rebuild; the shapes the
/// overlay does not correct take the rebuild, never a wrong answer.
#[test]
fn delta_serving_covers_the_base_query_and_its_perturbations() {
    const LABEL: &[&str] = &["FtDeltaShape"];
    const BASE: &str = "MATCH (n:FtDeltaShape) SEARCH n IN (FULLTEXT INDEX ft_delta_shape FOR $q \
                        LIMIT 10) SCORE AS score RETURN n.id AS id, score";
    let literal = BASE.replace("$q", "'needle'");
    let inner_where = BASE.replace("SCORE AS score", "SCORE AS score WHERE n.id > 3");
    let with_analyzer = BASE.replace("FOR $q", "FOR $q WITH ANALYZER 'standard'");
    let limit_1024 = BASE.replace("LIMIT 10", "LIMIT 1024");
    let limit_1025 = BASE.replace("LIMIT 10", "LIMIT 1025");
    let bounded = "CALL db.index.fulltext.queryNodes('ft_delta_shape', $q, {limit: 10}) \
                   YIELD node, score RETURN node.id AS id, score";
    let open = "CALL db.index.fulltext.queryNodes('ft_delta_shape', $q) \
                YIELD node, score RETURN node.id AS id, score";
    // `(statement, term, served from the overlay, plans the SEARCH operator)`
    let shapes: Vec<(String, &str, bool, bool)> = vec![
        (BASE.to_owned(), "needle", true, true),
        (BASE.to_owned(), "NEEDLE", true, true),
        (BASE.to_owned(), "needle ", true, true),
        (BASE.to_owned(), "common needle", true, true),
        (literal, "needle", true, true),
        (inner_where, "needle", true, true),
        (with_analyzer, "needle", true, true),
        (limit_1024, "needle", true, true),
        (limit_1025, "needle", true, true),
        (bounded.to_owned(), "needle", true, false),
        (open.to_owned(), "needle", true, false),
        (BASE.to_owned(), "needle*", false, true),
        (BASE.to_owned(), "\"common needle\"", false, true),
        (BASE.to_owned(), "needle~1", false, true),
    ];
    for (statement, term, delta, searches) in shapes {
        let (_db, mut c) = seeded("FtDeltaShape", "ft_delta_shape", 40);
        let base_stmt = search("ft_delta_shape", "FtDeltaShape");
        warm_then_edit(
            &mut c,
            &base_stmt,
            LABEL,
            "MATCH (n:FtDeltaShape {id: 1}) SET n.body = 'needle edited common'",
        );
        let params = q(term);
        let profiled = c
            .query_with_params(&format!("PROFILE {statement}"), params.clone())
            .unwrap();
        if searches {
            assert_searches(&profiled, &format!("{term:?} via {statement}"));
        }
        let scan = fulltext_scan(&profiled);
        let context = format!("{term:?} via {statement}: {scan:?}");
        assert_eq!(scan.corpus_delta, u64::from(delta), "{context}");
        assert_eq!(scan.corpus_rebuilt, u64::from(!delta), "{context}");
        assert_eq!(
            builds(LABEL, &["title", "body"]),
            u64::from(!delta),
            "{context}"
        );
        assert_eq!(
            answer(&mut c, &statement, &params),
            oracle(&mut c, &statement, &params),
            "{context}"
        );
    }
}

/// The refresh policy: a dirt serves a bounded number of hits from the stale
/// corpus, then the next hit rebuilds and the journal is clean again.
#[test]
fn a_dirt_serves_a_bounded_number_of_hits_before_the_rebuild() {
    const LABEL: &[&str] = &["FtDeltaRefresh"];
    let (_db, mut c) = seeded("FtDeltaRefresh", "ft_delta_refresh", 40);
    let stmt = search("ft_delta_refresh", "FtDeltaRefresh");
    warm_then_edit(
        &mut c,
        &stmt,
        LABEL,
        "MATCH (n:FtDeltaRefresh {id: 2}) SET n.body = 'needle refresh'",
    );
    // Hits are served from the overlay until the allowance is spent, then
    // exactly one hit rebuilds. The bound is a policy constant; the test pins
    // its shape (a positive allowance, then one rebuild), not its value.
    const CEILING: usize = 1000;
    let mut served = 0;
    let refreshed = loop {
        let scan = facts(&mut c, &stmt, "needle");
        if scan.corpus_delta == 0 {
            break scan;
        }
        served += 1;
        assert!(served < CEILING, "the allowance never ran out");
    };
    assert!(served > 0, "the first hit after an edit is a delta serve");
    assert_eq!(builds(LABEL, &["title", "body"]), 1, "{refreshed:?}");
    assert_eq!(
        (refreshed.corpus_delta, refreshed.corpus_rebuilt),
        (0, 1),
        "{refreshed:?}"
    );
    // The rebuild consumed the dirt: the next hit is a plain warm serve.
    let warm = facts(&mut c, &stmt, "needle");
    assert_eq!((warm.corpus_delta, warm.corpus_warm), (0, 1), "{warm:?}");
    assert_eq!(
        answer(&mut c, &stmt, &q("needle")),
        oracle(&mut c, &stmt, &q("needle"))
    );
}

/// Everything that voids the journal, or the overlay's budget, falls back to
/// the rebuild and still answers as a rebuild does.
#[test]
fn declined_overlays_take_the_rebuild_and_match_it() {
    const LABEL: &[&str] = &["FtDeltaDecline"];
    let stmt = search("ft_delta_decline", "FtDeltaDecline");
    let edit =
        |id: i64| format!("MATCH (n:FtDeltaDecline {{id: {id}}}) SET n.body = 'needle {id}'");
    let huge = format!(
        "MATCH (n:FtDeltaDecline {{id: 4}}) SET n.body = '{}'",
        "needle ".repeat(40_000)
    );
    let cases: Vec<(&str, Vec<String>)> = vec![
        ("17 distinct edited nodes", (0..17).map(edit).collect()),
        (
            "an edit then a create",
            vec![
                edit(1),
                "CREATE (:FtDeltaDecline {id: 900, body: 'needle'})".to_owned(),
            ],
        ),
        (
            "an edit then a delete",
            vec![
                edit(1),
                "MATCH (n:FtDeltaDecline {id: 6}) DETACH DELETE n".to_owned(),
            ],
        ),
        (
            "an edit then a label change",
            vec![
                edit(1),
                "MATCH (n:FtDeltaDecline {id: 7}) REMOVE n:FtDeltaDecline".to_owned(),
            ],
        ),
        ("a document over the text cap", vec![huge]),
    ];
    for (name, writes) in cases {
        let (_db, mut c) = seeded("FtDeltaDecline", "ft_delta_decline", 40);
        assert!(answer(&mut c, &stmt, &q("zzqxv")).is_empty());
        let _ = builds(LABEL, &["title", "body"]);
        for write in &writes {
            c.query(write).unwrap();
        }
        let scan = facts(&mut c, &stmt, "needle");
        assert_eq!(
            (scan.corpus_delta, scan.corpus_rebuilt),
            (0, 1),
            "{name}: {scan:?}"
        );
        assert_eq!(
            answer(&mut c, &stmt, &q("needle")),
            oracle(&mut c, &stmt, &q("needle")),
            "{name}"
        );
    }
}

/// A reader's own uncommitted write or an older pinned snapshot never reads
/// through the overlay.
#[test]
fn uncommitted_and_pinned_readers_do_not_use_the_overlay() {
    const LABEL: &[&str] = &["FtDeltaPin"];
    let (db, mut c) = seeded("FtDeltaPin", "ft_delta_pin", 40);
    let stmt = search("ft_delta_pin", "FtDeltaPin");
    warm_then_edit(
        &mut c,
        &stmt,
        LABEL,
        "MATCH (n:FtDeltaPin {id: 1}) SET n.body = 'needle one'",
    );
    let mut pinned = db.connect().unwrap();
    pinned.begin_read_only().unwrap();
    c.query("MATCH (n:FtDeltaPin {id: 2}) SET n.body = 'needle two'")
        .unwrap();
    // The pinned reader sees only node 1 as a hit.
    let pinned_rows = answer(&mut pinned, &stmt, &q("needle"));
    assert_eq!(pinned_rows.iter().map(|row| row.0).collect::<Vec<_>>(), [1]);
    let scan = facts(&mut pinned, &stmt, "needle");
    assert_eq!(scan.corpus_delta, 0, "{scan:?}");
    pinned.commit().unwrap();
    // The head reader's own uncommitted write is part of its answer.
    c.begin().unwrap();
    c.query("MATCH (n:FtDeltaPin {id: 3}) SET n.body = 'needle three'")
        .unwrap();
    let own = answer(&mut c, &stmt, &q("needle"));
    let scan = facts(&mut c, &stmt, "needle");
    c.rollback().unwrap();
    assert_eq!(own.len(), 3);
    assert_eq!(
        (scan.corpus_delta, scan.corpus_statement_built),
        (0, 1),
        "{scan:?}"
    );
}

/// Readers race a writer editing one node at a time: every answer a reader
/// gets is the fresh-corpus answer for the number of edits it saw, ids and
/// score bits, and the final state equals the fully edited oracle.
#[test]
fn concurrent_readers_see_exactly_a_fresh_corpus_per_snapshot() {
    const EDITS: i64 = 12;
    const READERS: usize = 4;
    // A window past the edit count, so the rows returned are the hits.
    let stmt = search("ft_delta_race", "FtDeltaRace").replace("LIMIT 10", "LIMIT 100");
    let edit =
        |id: i64| format!("MATCH (n:FtDeltaRace {{id: {id}}}) SET n.body = 'needle base w{id}'");
    // The fresh-corpus answer after `j` edits, built sequentially.
    let expected: Vec<Vec<(i64, u64)>> = (0..=EDITS)
        .map(|j| {
            let (_db, mut c) = seeded_race();
            for id in 1..=j {
                c.query(&edit(id)).unwrap();
            }
            oracle(&mut c, &stmt, &q("needle"))
        })
        .collect();
    let (db, mut writer) = seeded_race();
    assert!(answer(&mut writer, &stmt, &q("zzqxv")).is_empty());
    let done = AtomicBool::new(false);
    let delta_serves = AtomicU64::new(0);
    std::thread::scope(|scope| {
        for _ in 0..READERS {
            let (db, done, delta_serves, stmt, expected) =
                (&db, &done, &delta_serves, &stmt, &expected);
            scope.spawn(move || {
                let mut c = db.connect().unwrap();
                while !done.load(Ordering::Acquire) {
                    let result = c
                        .query_with_params(&format!("PROFILE {stmt}"), q("needle"))
                        .unwrap();
                    delta_serves.fetch_add(fulltext_scan(&result).corpus_delta, Ordering::Relaxed);
                    let rows = common::rows::score_bits(&result.rows);
                    // The edited ids are a prefix 1..=j of the writer's order.
                    let j = rows.len();
                    assert!(j <= EDITS as usize, "{rows:?}");
                    assert_eq!(
                        &rows, &expected[j],
                        "a reader saw {j} edits: not a fresh-corpus answer"
                    );
                }
            });
        }
        for id in 1..=EDITS {
            writer.query(&edit(id)).unwrap();
            std::thread::sleep(Duration::from_millis(3));
        }
        // Let the readers cross the final state, then stop them.
        std::thread::sleep(Duration::from_millis(30));
        done.store(true, Ordering::Release);
    });
    assert!(
        delta_serves.load(Ordering::Relaxed) > 0,
        "no reader was served from the overlay"
    );
    assert_eq!(
        answer(&mut writer, &stmt, &q("needle")),
        expected[EDITS as usize]
    );
}

/// Equal-length documents so every hit ties and each answer set is a prefix
/// of the writer's edit order.
fn seeded_race() -> (Database, Connection) {
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    c.query("CREATE FULLTEXT INDEX ft_delta_race FOR (n:FtDeltaRace) ON EACH [n.body]")
        .unwrap();
    c.query(
        "UNWIND range(0, 39) AS i CREATE (:FtDeltaRace {id: i, body: 'common base w' + toString(i)})",
    )
    .unwrap();
    (db, c)
}
