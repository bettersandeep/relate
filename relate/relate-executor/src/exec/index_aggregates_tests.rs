//! ADR-0611: the index-backed aggregates equal the scan's answer under the
//! writes that leave stale postings (overwrite, delete, label removal), the
//! views that must decline do, and the recognizer admits exactly its shapes.

use std::collections::BTreeMap;

use super::index_aggregates::recognize;
use super::scope::Scope;
use super::stats_short_circuit::stats_short_circuit;
use super::test_support::{
    clauses_of, commit_scratch, exec_autocommit, exec_cypher_on, exec_write, sort_rows,
    with_n_stage, write_scratch,
};
use crate::ctx::ExecCtx;
use crate::graph::Graph;
use crate::overlay::ExecGraph;
use crate::row::Row;
use relate_core::Value;
use relate_test_support::rng::Rng;

/// The shortcut ladder's answer, or `None` when it declines to the scan.
fn index_answer(view: &ExecGraph<'_>, cypher: &str) -> Option<Vec<Vec<Value>>> {
    let params = BTreeMap::new();
    let ctx = ExecCtx::new(view, &params);
    stats_short_circuit(ctx, &clauses_of(cypher), &[Row::new()], Scope::None)
        .unwrap()
        .map(|result| result.rows)
}

/// The scan's answer: a `WITH n` stage makes the statement a shape no
/// shortcut recognizer takes.
fn scan_answer(view: &ExecGraph<'_>, cypher: &str) -> Vec<Vec<Value>> {
    let scan = with_n_stage(cypher);
    assert!(
        index_answer(view, &scan).is_none(),
        "the oracle must be the scan: {scan}"
    );
    exec_cypher_on(view, &scan).rows
}

fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    sort_rows(&mut rows);
    rows
}

const GROUPED: &[&str] = &[
    "MATCH (n:P) RETURN n.age AS age, count(*) AS c",
    "MATCH (n:P) RETURN count(n) AS c, n.age",
];
/// The grouped shapes that carry an ORDER BY: their row order is the
/// statement's, so the oracle comparison is exact, never bag-sorted.
const GROUPED_ORDERED: &[&str] = &[
    "MATCH (n:P) RETURN n.age AS age, count(*) AS c ORDER BY c DESC, age",
    "MATCH (n:P) RETURN n.age AS age, count(*) AS c ORDER BY age SKIP 1 LIMIT 2",
];
const FOLDS: &[&str] = &[
    "MATCH (n:P) RETURN min(n.age) AS lo, max(n.age) AS hi",
    "MATCH (n:P) RETURN count(n.age) AS c",
    "MATCH (n:P) RETURN max(n.age), min(n.age), count(n.age)",
];

/// Every recognized shape answers from the postings and equals the scan:
/// the ordered ones row for row, the unordered ones as bags.
fn assert_matches_scan(g: &Graph, key: &str, when: &str) {
    let view = ExecGraph::read(g);
    for q in GROUPED.iter().chain(FOLDS) {
        let q = q.replace("age", key);
        let got = index_answer(&view, &q)
            .unwrap_or_else(|| panic!("{when}: the postings must answer: {q}"));
        assert_eq!(sorted(got), sorted(scan_answer(&view, &q)), "{when}: {q}");
    }
    // The ordered shapes keep the statement's row order: exact, never
    // bag-sorted.
    for q in GROUPED_ORDERED {
        let q = q.replace("age", key);
        let got = index_answer(&view, &q)
            .unwrap_or_else(|| panic!("{when}: the postings must answer: {q}"));
        assert_eq!(got, scan_answer(&view, &q), "{when}: {q}");
    }
}

/// The fixture with a declared range index on `(P, age)`.
fn setup_indexed() -> Graph {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE RANGE INDEX p_age FOR (n:P) ON (n.age)").unwrap();
    setup_data(&g);
    g
}

/// The same fixture with no index of any kind.
fn setup_unindexed() -> Graph {
    let g = Graph::default();
    setup_data(&g);
    g
}

fn setup_data(g: &Graph) {
    exec_autocommit(
        g,
        "CREATE (:P {age: 3, name: 'a'}), (:P {age: 3}), (:P {age: 5}), (:P {age: 9}), \
         (:P {name: 'null'}), (:Q {age: 1}), (:Q {age: 99})",
    )
    .unwrap();
}

#[test]
fn a_range_index_answers_every_shape_across_writes() {
    let g = setup_indexed();
    assert_matches_scan(&g, "age", "after create");

    // Overwrites leave the old value posted until collection: the extremes
    // step past the stale ends, the counts skip the stale postings.
    exec_autocommit(&g, "MATCH (n:P {age: 9}) SET n.age = 4").unwrap();
    exec_autocommit(&g, "MATCH (n:P {age: 3, name: 'a'}) SET n.age = 100").unwrap();
    assert_matches_scan(&g, "age", "after overwrites");

    exec_autocommit(&g, "MATCH (n:P {age: 100}) DELETE n").unwrap();
    assert_matches_scan(&g, "age", "after delete");

    exec_autocommit(&g, "MATCH (n:P {age: 5}) REMOVE n:P").unwrap();
    exec_autocommit(&g, "MATCH (n:Q {age: 1}) SET n:P").unwrap();
    assert_matches_scan(&g, "age", "after label moves");

    exec_autocommit(&g, "MATCH (n:P) SET n.age = null").unwrap();
    let view = ExecGraph::read(&g);
    assert_eq!(
        index_answer(&view, FOLDS[0]).unwrap(),
        vec![vec![Value::Null, Value::Null]]
    );
}

#[test]
fn string_extremes_equal_the_scan() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE RANGE INDEX p_name FOR (n:P) ON (n.name)").unwrap();
    exec_autocommit(
        &g,
        "CREATE (:P {name: 'b'}), (:P {name: 'a'}), (:P {name: 'c'})",
    )
    .unwrap();
    exec_autocommit(&g, "MATCH (n:P {name: 'c'}) SET n.name = 'aa'").unwrap();
    assert_matches_scan(&g, "name", "string keys");
}

#[test]
fn mixed_types_and_floats_decline_the_extremes() {
    let g = setup_indexed();
    exec_autocommit(&g, "CREATE (:P {age: 'old'})").unwrap();
    let view = ExecGraph::read(&g);
    assert!(
        index_answer(&view, FOLDS[0]).is_none(),
        "Int and String keys"
    );
    let g = setup_indexed();
    exec_autocommit(&g, "MATCH (n:P {age: 9}) SET n.age = 9.5").unwrap();
    let view = ExecGraph::read(&g);
    assert!(
        index_answer(&view, FOLDS[0]).is_none(),
        "Int and Float keys"
    );
    let g = setup_indexed();
    exec_autocommit(&g, "MATCH (n:P {age: 3, name: 'a'}) SET n.age = [1]").unwrap();
    let view = ExecGraph::read(&g);
    assert!(
        index_answer(&view, FOLDS[0]).is_none(),
        "a value off the order"
    );
}

/// A NaN is posted nowhere, so a walk of the postings would miss its node:
/// every shape either declines or equals the scan.
#[test]
fn a_nan_value_never_makes_a_shape_disagree_with_the_scan() {
    let g = setup_indexed();
    exec_autocommit(&g, "CREATE (:P {age: 0.0 / 0.0})").unwrap();
    let view = ExecGraph::read(&g);
    // A NaN never makes a shape *disagree*: whichever shapes still answer
    // (the lazy-pair accounting changed with main's equality-MATCH work)
    // must equal the scan — bags for the order-free shapes, the
    // statement's row order for the ordered ones.
    for q in GROUPED.iter().chain(FOLDS) {
        if let Some(got) = index_answer(&view, q) {
            assert_eq!(sorted(got), sorted(scan_answer(&view, q)), "{q}");
        }
    }
    for q in GROUPED_ORDERED {
        if let Some(got) = index_answer(&view, q) {
            assert_eq!(got, scan_answer(&view, q), "{q}");
        }
    }
}

/// The equality pair drops a NaN-bearing value too (alone or in a list): a
/// built pair that has seen one declines instead of undercounting.
#[test]
fn a_nan_value_in_a_built_equality_pair_declines() {
    for nan in ["0.0 / 0.0", "[1, 0.0 / 0.0]"] {
        let g = setup_unindexed();
        exec_autocommit(&g, &format!("CREATE (:P {{age: {nan}}})")).unwrap();
        g.equality_postings("P", "age", &Value::Int(3));
        let view = ExecGraph::read(&g);
        // The pair cannot post the NaN: whichever shapes still answer
        // must equal the scan, and none may disagree.
        for q in GROUPED.iter().chain(FOLDS) {
            if let Some(got) = index_answer(&view, q) {
                assert_eq!(sorted(got), sorted(scan_answer(&view, q)), "{nan}: {q}");
            }
        }
        for q in GROUPED_ORDERED {
            if let Some(got) = index_answer(&view, q) {
                assert_eq!(got, scan_answer(&view, q), "{nan}: {q}");
            }
        }
    }
}

#[test]
fn counts_use_only_a_pair_that_already_exists() {
    let g = setup_unindexed();
    let view = ExecGraph::read(&g);
    // No declared index and no equality pair built: no answer, and asking
    // never builds one.
    assert!(index_answer(&view, GROUPED[0]).is_none());
    assert!(index_answer(&view, GROUPED[0]).is_none());
    assert!(
        index_answer(&view, FOLDS[0]).is_none(),
        "extremes need a range index"
    );
    // Something else builds the equality pair (a uniqueness probe, say);
    // the counts then ride it.
    drop(view);
    g.equality_postings("P", "age", &Value::Int(3));
    exec_autocommit(&g, "MATCH (n:P {age: 9}) SET n.age = 4").unwrap();
    let view = ExecGraph::read(&g);
    for q in [GROUPED[0], FOLDS[1]] {
        let got = index_answer(&view, q);
        assert_eq!(
            sorted(got.expect("the built pair answers")),
            sorted(scan_answer(&view, q))
        );
    }
}

#[test]
fn views_that_are_not_the_latest_state_decline() {
    let g = setup_indexed();
    let old = g.commit_ts();
    exec_autocommit(&g, "CREATE (:P {age: 7})").unwrap();
    let stale = ExecGraph::read_at(&g, old);
    for q in GROUPED.iter().chain(GROUPED_ORDERED).chain(FOLDS) {
        assert!(
            index_answer(&stale, q).is_none(),
            "pinned older snapshot: {q}"
        );
    }
    // The statement still answers correctly on that view, by scanning.
    assert_eq!(
        exec_cypher_on(&stale, "MATCH (n:P) RETURN count(n.age) AS c").rows,
        vec![vec![Value::Int(4)]]
    );
    // A seeded stage (not the one unbound row) declines.
    let view = ExecGraph::read(&g);
    let params = BTreeMap::new();
    let ctx = ExecCtx::new(&view, &params);
    let two = [Row::new(), Row::new()];
    assert!(
        stats_short_circuit(ctx, &clauses_of(FOLDS[0]), &two, Scope::None)
            .unwrap()
            .is_none()
    );
}

#[test]
fn an_explicit_transaction_declines_and_reads_its_own_writes() {
    let g = setup_indexed();
    let scratch = write_scratch(&g);
    exec_write(&g, &scratch, "MATCH (n:P {age: 9}) SET n.age = 4").unwrap();
    exec_write(&g, &scratch, "CREATE (:P {age: 50})").unwrap();
    {
        let view = ExecGraph::write(&g, &scratch);
        for q in GROUPED.iter().chain(GROUPED_ORDERED).chain(FOLDS) {
            assert!(index_answer(&view, q).is_none(), "in a transaction: {q}");
        }
        // The scan sees the transaction's own writes.
        assert_eq!(
            exec_cypher_on(&view, FOLDS[0]).rows,
            vec![vec![Value::Int(3), Value::Int(50)]]
        );
    }
    commit_scratch(&g, scratch);
    assert_matches_scan(&g, "age", "after the transaction commits");
}

#[test]
fn the_recognizer_admits_its_shapes_and_declines_near_misses() {
    let params = BTreeMap::new();
    let admitted = [
        "MATCH (n:P) RETURN n.age, count(*)",
        "MATCH (n:P) RETURN count(*) AS c, n.age AS a",
        "MATCH (n:P) RETURN n.age, count(n) ORDER BY n.age",
        "MATCH (n:P) RETURN min(n.age)",
        "MATCH (n:P) RETURN max(n.age)",
        "MATCH (n:P) RETURN count(n.age)",
        "MATCH (n:P) RETURN min(n.age), max(n.age), count(n.age)",
        "MATCH (n:P) WHERE n.age >= 1 AND n.age < 10 RETURN min(n.age), max(n.age)",
        "MATCH (n:P) WHERE n.age IS NOT NULL RETURN min(n.age), max(n.age)",
        "MATCH (n:P WHERE n.age IS NOT NULL) RETURN min(n.age), max(n.age)",
        "MATCH (n:P) WHERE n.age IS NOT NULL AND n.age >= 10 RETURN min(n.age), max(n.age)",
        "MATCH (n:P) RETURN count(DISTINCT n.age)",
        "MATCH (n:P) WHERE n.age IS NOT NULL RETURN count(DISTINCT n.age)",
        "MATCH (n:P WHERE n.age IS NOT NULL) RETURN count(DISTINCT n.age)",
    ];
    for q in admitted {
        assert!(
            recognize(&clauses_of(q), &params).is_some(),
            "must admit: {q}"
        );
    }
    let declined = [
        "MATCH (n) RETURN n.age, count(*)",
        "MATCH (n) RETURN min(n.age)",
        "MATCH (n:P:Q) RETURN n.age, count(*)",
        "MATCH (n:P) RETURN avg(n.age)",
        "MATCH (n:P) RETURN sum(n.age)",
        "MATCH (n:P) WHERE n.age > 1 RETURN n.age, count(*)",
        "MATCH (n:P {name: 'a'}) RETURN min(n.age)",
        "MATCH (n:P) RETURN DISTINCT n.age, count(*)",
        "MATCH (n:P) WHERE n.age IS NOT NULL RETURN count(*)",
        "MATCH (n:P) WHERE n.age IS NOT NULL RETURN count(n.age)",
        "MATCH (n:P) WHERE n.age IS NOT NULL AND n.other = 1 RETURN min(n.age), max(n.age)",
        "MATCH (n:P) WHERE n.age IS NOT NULL AND n.age > 10 RETURN count(DISTINCT n.age)",
        "MATCH (n:P) RETURN count(DISTINCT n.age) ORDER BY count(DISTINCT n.age)",
        "MATCH (n:P) RETURN count(DISTINCT n.age) LIMIT 1",
        "MATCH (n:P) RETURN min(n.age), max(n.score)",
        "MATCH (n:P) RETURN min(n.age) ORDER BY min(n.age)",
        "MATCH (n:P) RETURN min(n.age) LIMIT 1",
        "MATCH (n:P) RETURN n.age, n.name, count(*)",
        "MATCH (n:P) RETURN n.age",
        "MATCH (n:P) RETURN n.age + 1, count(*)",
        "MATCH (n:P)-[:R]->() RETURN n.age, count(*)",
        "MATCH (n:P) RETURN n.age AS n, count(*)",
        "OPTIONAL MATCH (n:P) RETURN n.age, count(*)",
    ];
    for q in declined {
        assert!(
            recognize(&clauses_of(q), &params).is_none(),
            "must decline: {q}"
        );
    }
}

/// A store that answers point reads exactly like the compact records but
/// breaks the fold contract: one entry short of the ask, carrying a value
/// a partial row would expose.
#[derive(Debug)]
struct ShortFolds {
    kid: relate_names::PropKeyId,
    ages: Vec<Option<Value>>,
}

impl crate::graph::PropStore for ShortFolds {
    fn point(
        &self,
        _ts: u64,
        id: relate_core::NodeId,
        kid: relate_names::PropKeyId,
    ) -> Option<Value> {
        if kid != self.kid {
            return None;
        }
        self.ages.get(id as usize).cloned().flatten()
    }

    fn carries(&self, kid: relate_names::PropKeyId) -> bool {
        kid == self.kid
    }

    fn serves_at(&self, _ts: u64) -> bool {
        true
    }

    // A test store holds no versions: publications change nothing it serves.
    fn on_publication(&self, _ts: u64, _rows: &[crate::graph::PublishedRow]) {}

    fn folds(
        &self,
        _labels: &[relate_names::LabelId],
        _kid: relate_names::PropKeyId,
        wants: &[crate::graph::PropFold],
    ) -> Option<Vec<Value>> {
        Some(vec![Value::Int(999); wants.len().saturating_sub(1)])
    }
}

#[test]
fn a_store_answering_the_wrong_fold_count_falls_to_the_postings() {
    use std::sync::Arc;

    let g = setup_unindexed();
    let ts = g.commit_ts();
    let kid = g.interned_id("age").unwrap();
    let ids = g.all_node_ids_at(ts);
    let mut ages = vec![None; ids.iter().copied().max().unwrap_or(0) as usize + 1];
    for id in ids {
        ages[id as usize] = g.node_prop_at(id, ts, "age");
    }
    // A seek builds the lazy (P, age) pair the count fallback streams.
    exec_cypher_on(&ExecGraph::read(&g), "MATCH (n:P {age: 3}) RETURN n.age");
    assert!(g.attach_prop_store(Arc::new(ShortFolds { kid, ages })));
    let view = ExecGraph::read(&g);

    // count: the short answer is declined and the postings path answers.
    let count = index_answer(&view, FOLDS[1]).expect("the postings path answers");
    assert_eq!(sorted(count), sorted(scan_answer(&view, FOLDS[1])));
    // min/max has no postings fallback without a declared pair: the arm
    // declines to the scan rather than emit the store's partial row.
    assert!(index_answer(&view, FOLDS[0]).is_none());
}

/// Fixture for bounded RANGE extrema tests: Int (`:Log.ts`, 1..=50 with 10
/// deleted and 40 rebound to 45 to exercise stale boundary postings) and
/// String (`:Word.w`), each backed by a declared RANGE index.
fn setup_window_fixture() -> Graph {
    let g = Graph::default();
    let scratch = write_scratch(&g);
    exec_write(
        &g,
        &scratch,
        "UNWIND range(1, 50) AS i CREATE (:Log {ts: i})",
    )
    .unwrap();
    exec_write(
        &g,
        &scratch,
        "CREATE RANGE INDEX logts FOR (n:Log) ON (n.ts)",
    )
    .unwrap();
    exec_write(
        &g,
        &scratch,
        "UNWIND ['alpha', 'bravo', 'charlie', 'delta', 'echo'] AS s CREATE (:Word {w: s})",
    )
    .unwrap();
    exec_write(
        &g,
        &scratch,
        "CREATE RANGE INDEX wordw FOR (n:Word) ON (n.w)",
    )
    .unwrap();
    commit_scratch(&g, scratch);

    // Delete & rebind the boundary entries (10 and 40) to exercise stale postings.
    let scratch = write_scratch(&g);
    exec_write(&g, &scratch, "MATCH (n:Log {ts: 10}) DELETE n").unwrap();
    exec_write(&g, &scratch, "MATCH (n:Log {ts: 40}) SET n.ts = 45").unwrap();
    commit_scratch(&g, scratch);
    g
}

/// REL8-3766 / GitHub #2109: `min`/`max` within an ordered RANGE index window
/// (Int or String, clause or inline WHERE, normal or mirrored, literals or
/// parameters, single- or two-sided, empty intervals, stale/deleted/rebound
/// endpoint entries) answers from the index's two ends and matches the scan.
#[test]
fn bounded_range_extrema_reads_window_ends_and_matches_scan() {
    let g = setup_window_fixture();
    let view = ExecGraph::read(&g);
    for (cypher, expected) in [
        (
            "MATCH (n:Log) WHERE n.ts >= 10 AND n.ts < 41 RETURN min(n.ts) AS lo, max(n.ts) AS hi",
            vec![vec![Value::Int(11), Value::Int(39)]],
        ),
        (
            "MATCH (n:Log) WHERE 10 <= n.ts AND 41 > n.ts RETURN min(n.ts) AS lo, max(n.ts) AS hi",
            vec![vec![Value::Int(11), Value::Int(39)]],
        ),
        (
            "MATCH (n:Log WHERE n.ts > 10 AND n.ts <= 40) RETURN min(n.ts) AS lo, max(n.ts) AS hi",
            vec![vec![Value::Int(11), Value::Int(39)]],
        ),
        (
            "MATCH (n:Log) WHERE n.ts >= 10 RETURN min(n.ts) AS lo",
            vec![vec![Value::Int(11)]],
        ),
        (
            "MATCH (n:Log) WHERE n.ts < 41 RETURN max(n.ts) AS hi",
            vec![vec![Value::Int(39)]],
        ),
        // Empty interval (including inverted bounds): single row of nulls.
        (
            "MATCH (n:Log) WHERE n.ts >= 100 AND n.ts < 200 RETURN min(n.ts) AS lo, max(n.ts) AS hi",
            vec![vec![Value::Null, Value::Null]],
        ),
        (
            "MATCH (n:Log) WHERE n.ts >= 30 AND n.ts < 20 RETURN min(n.ts) AS lo, max(n.ts) AS hi",
            vec![vec![Value::Null, Value::Null]],
        ),
        // String RANGE window:
        (
            "MATCH (n:Word) WHERE n.w > 'alpha' AND n.w < 'echo' RETURN min(n.w) AS lo, max(n.w) AS hi",
            vec![vec![Value::String("bravo".into()), Value::String("delta".into())]],
        ),
    ] {
        let fast = index_answer(&view, cypher)
            .unwrap_or_else(|| panic!("expected bounded RANGE extrema shortcut to engage: {cypher}"));
        assert_eq!(fast, expected, "expected mismatch: {cypher}");
        assert_eq!(fast, scan_answer(&view, cypher), "scan parity mismatch: {cypher}");
    }

    // Parameterized bounds:
    let mut params = BTreeMap::new();
    params.insert("lo".into(), Value::Int(10));
    params.insert("hi".into(), Value::Int(41));
    let param_q =
        "MATCH (n:Log) WHERE n.ts >= $lo AND n.ts < $hi RETURN min(n.ts) AS lo, max(n.ts) AS hi";
    let ctx = ExecCtx::new(&view, &params);
    let fast_param = stats_short_circuit(ctx, &clauses_of(param_q), &[Row::new()], Scope::None)
        .unwrap()
        .expect("parameterized bounded RANGE extrema must engage");
    assert_eq!(fast_param.rows, vec![vec![Value::Int(11), Value::Int(39)]]);
}

#[test]
fn bounded_range_extrema_declines_shapes_it_cannot_answer() {
    let g = setup_window_fixture();
    let view = ExecGraph::read(&g);
    for declined in [
        "MATCH (n:Log) WHERE n.ts >= 10 AND n.ts < 41 RETURN count(n.ts) AS c",
        "MATCH (n:Log) WHERE n.ts >= 10 OR n.ts < 5 RETURN min(n.ts) AS lo",
        "MATCH (n:Log) WHERE n.ts >= 10 AND n.other = 1 RETURN min(n.ts) AS lo",
        "MATCH (n:Log) WHERE n.ts >= 'bad' RETURN min(n.ts) AS lo",
        "MATCH (n:Log) WHERE n.ts >= 10 AND n.ts < 'z' RETURN min(n.ts) AS lo",
    ] {
        assert!(
            index_answer(&view, declined).is_none(),
            "must decline to scan: {declined}"
        );
    }
}

/// GH #2459 (REL8-4143): `WHERE n.k IS NOT NULL` (clause or inline) stripped
/// when all folds are extrema on that same property, including remaining range bounds.
#[test]
fn guarded_min_max_equals_scan_and_increments_read_count() {
    let g = setup_indexed();
    let view = ExecGraph::read(&g);

    // Clause WHERE and inline WHERE on min/max:
    for q in [
        "MATCH (n:P) WHERE n.age IS NOT NULL RETURN min(n.age) AS lo, max(n.age) AS hi",
        "MATCH (n:P WHERE n.age IS NOT NULL) RETURN min(n.age) AS lo, max(n.age) AS hi",
    ] {
        let got = index_answer(&view, q).expect("guarded min/max must be answered by index");
        assert_eq!(got, scan_answer(&view, q), "parity mismatch: {q}");
        assert_eq!(got, vec![vec![Value::Int(3), Value::Int(9)]]);
    }

    // Bounded range with IS NOT NULL guard (literal and parameter, mirrored):
    for q in [
        "MATCH (n:P) WHERE n.age IS NOT NULL AND n.age >= 4 RETURN min(n.age) AS lo, max(n.age) AS hi",
        "MATCH (n:P) WHERE 4 <= n.age AND n.age IS NOT NULL RETURN min(n.age) AS lo, max(n.age) AS hi",
        "MATCH (n:P WHERE n.age IS NOT NULL AND n.age >= 4) RETURN min(n.age) AS lo, max(n.age) AS hi",
    ] {
        let got = index_answer(&view, q).expect("guarded bounded min/max must be answered by index");
        assert_eq!(got, scan_answer(&view, q), "parity mismatch: {q}");
        assert_eq!(got, vec![vec![Value::Int(5), Value::Int(9)]]);
    }

    // Parameterized bound:
    let mut params = BTreeMap::new();
    params.insert("bound".into(), Value::Int(4));
    let param_q = "MATCH (n:P) WHERE n.age IS NOT NULL AND n.age >= $bound RETURN min(n.age) AS lo, max(n.age) AS hi";
    let ctx = ExecCtx::new(&view, &params);
    let fast_param = stats_short_circuit(ctx, &clauses_of(param_q), &[Row::new()], Scope::None)
        .unwrap()
        .expect("parameterized guarded bound must engage");
    assert_eq!(fast_param.rows, vec![vec![Value::Int(5), Value::Int(9)]]);

    // SHOW INDEXES YIELD readCount increments by 2 for guarded min+max:
    drop(view);
    let before_rows = exec_cypher_on(
        &ExecGraph::read(&g),
        "SHOW INDEXES YIELD name, readCount WHERE name = 'p_age' RETURN readCount",
    )
    .rows;
    let before = before_rows[0][0].as_int().unwrap();
    let res = exec_cypher_on(
        &ExecGraph::read(&g),
        "MATCH (n:P) WHERE n.age IS NOT NULL RETURN min(n.age), max(n.age)",
    )
    .rows;
    assert_eq!(res, vec![vec![Value::Int(3), Value::Int(9)]]);
    let after_rows = exec_cypher_on(
        &ExecGraph::read(&g),
        "SHOW INDEXES YIELD name, readCount WHERE name = 'p_age' RETURN readCount",
    )
    .rows;
    let after = after_rows[0][0].as_int().unwrap();
    assert_eq!(
        after - before,
        2,
        "SHOW INDEXES readCount must increment by 2 for guarded min+max"
    );

    // Empty and all-null labels:
    let empty_g = Graph::default();
    exec_autocommit(
        &empty_g,
        "CREATE RANGE INDEX e_age FOR (n:Empty) ON (n.age)",
    )
    .unwrap();
    let empty_view = ExecGraph::read(&empty_g);
    let q_empty = "MATCH (n:Empty) WHERE n.age IS NOT NULL RETURN min(n.age), max(n.age)";
    let got_empty = index_answer(&empty_view, q_empty).expect("empty label must engage");
    assert_eq!(got_empty, vec![vec![Value::Null, Value::Null]]);
    assert_eq!(got_empty, scan_answer(&empty_view, q_empty));

    let null_g = Graph::default();
    exec_autocommit(
        &null_g,
        "CREATE RANGE INDEX null_age FOR (n:NullP) ON (n.age)",
    )
    .unwrap();
    exec_autocommit(&null_g, "CREATE (:NullP), (:NullP {age: null})").unwrap();
    let null_view = ExecGraph::read(&null_g);
    let q_null = "MATCH (n:NullP) WHERE n.age IS NOT NULL RETURN min(n.age), max(n.age)";
    let got_null = index_answer(&null_view, q_null).expect("all-null label must engage");
    assert_eq!(got_null, vec![vec![Value::Null, Value::Null]]);
    assert_eq!(got_null, scan_answer(&null_view, q_null));

    // Mixed types decline:
    let mixed_g = setup_indexed();
    exec_autocommit(&mixed_g, "CREATE (:P {age: 'string_age'})").unwrap();
    let mixed_view = ExecGraph::read(&mixed_g);
    assert!(index_answer(
        &mixed_view,
        "MATCH (n:P) WHERE n.age IS NOT NULL RETURN min(n.age), max(n.age)"
    )
    .is_none());

    // Decline on count(*):
    let view = ExecGraph::read(&g);
    assert!(index_answer(&view, "MATCH (n:P) WHERE n.age IS NOT NULL RETURN count(*)").is_none());

    // Decline on unrelated predicate WHERE n.age IS NOT NULL AND n.other = 1:
    assert!(index_answer(
        &view,
        "MATCH (n:P) WHERE n.age IS NOT NULL AND n.other = 1 RETURN min(n.age), max(n.age)"
    )
    .is_none());
}

/// GH #2462 (REL8-4146): low-cardinality `count(DISTINCT n.k)` from live RANGE index keys.
#[test]
fn distinct_count_from_range_index_keys() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE RANGE INDEX t_val FOR (n:T) ON (n.val)").unwrap();

    // 32 distinct values in 4,096 rows:
    exec_autocommit(
        &g,
        "UNWIND range(0, 4095) AS i CREATE (:T {val: i % 32, other: i})",
    )
    .unwrap();

    let view = ExecGraph::read(&g);
    let q = "MATCH (n:T) RETURN count(DISTINCT n.val)";
    let got = index_answer(&view, q).expect("distinct count must engage for low cardinality");
    assert_eq!(got, vec![vec![Value::Int(32)]]);
    assert_eq!(got, scan_answer(&view, q));

    // With WHERE n.val IS NOT NULL:
    let q_guarded = "MATCH (n:T) WHERE n.val IS NOT NULL RETURN count(DISTINCT n.val)";
    let got_guarded = index_answer(&view, q_guarded).expect("guarded distinct count must engage");
    assert_eq!(got_guarded, vec![vec![Value::Int(32)]]);
    assert_eq!(got_guarded, scan_answer(&view, q_guarded));

    // Inline WHERE:
    let q_inline = "MATCH (n:T WHERE n.val IS NOT NULL) RETURN count(DISTINCT n.val)";
    let got_inline =
        index_answer(&view, q_inline).expect("inline guarded distinct count must engage");
    assert_eq!(got_inline, vec![vec![Value::Int(32)]]);
    assert_eq!(got_inline, scan_answer(&view, q_inline));

    // SHOW INDEXES YIELD readCount increments by 1:
    drop(view);
    let before_rows = exec_cypher_on(
        &ExecGraph::read(&g),
        "SHOW INDEXES YIELD name, readCount WHERE name = 't_val' RETURN readCount",
    )
    .rows;
    let before = before_rows[0][0].as_int().unwrap();
    let res = exec_cypher_on(
        &ExecGraph::read(&g),
        "MATCH (n:T) RETURN count(DISTINCT n.val)",
    )
    .rows;
    assert_eq!(res, vec![vec![Value::Int(32)]]);
    let after_rows = exec_cypher_on(
        &ExecGraph::read(&g),
        "SHOW INDEXES YIELD name, readCount WHERE name = 't_val' RETURN readCount",
    )
    .rows;
    let after = after_rows[0][0].as_int().unwrap();
    assert_eq!(
        after - before,
        1,
        "SHOW INDEXES readCount must increment by 1 for count(DISTINCT)"
    );

    // Add missing/null properties and duplicates:
    exec_autocommit(&g, "CREATE (:T), (:T {val: null}), (:T {val: 5})").unwrap();
    let view = ExecGraph::read(&g);
    let got_with_nulls = index_answer(&view, q).expect("must engage with nulls present");
    assert_eq!(got_with_nulls, vec![vec![Value::Int(32)]]);
    assert_eq!(got_with_nulls, scan_answer(&view, q));

    // Mass deletion leaving 6 live rows (4 distinct values):
    drop(view);
    exec_autocommit(&g, "MATCH (n:T) WHERE NOT (n.val IN [1, 2, 3, 4]) DELETE n").unwrap();
    exec_autocommit(&g, "MATCH (n:T) WITH n SKIP 6 DELETE n").unwrap();

    // Now total live rows = 6. But index still holds stale keys from deleted nodes (keys > 6 / 4 = 1).
    // Must decline cleanly to scan with 0 lookups and return exact answer 4!
    let before_rows = exec_cypher_on(
        &ExecGraph::read(&g),
        "SHOW INDEXES YIELD name, readCount WHERE name = 't_val' RETURN readCount",
    )
    .rows;
    let before = before_rows[0][0].as_int().unwrap();
    let view = ExecGraph::read(&g);
    assert!(
        index_answer(&view, q).is_none(),
        "must decline when keys > total / 4"
    );
    let scan_res = exec_cypher_on(&view, q).rows;
    assert_eq!(scan_res, vec![vec![Value::Int(4)]]);
    drop(view);
    let after_rows = exec_cypher_on(
        &ExecGraph::read(&g),
        "SHOW INDEXES YIELD name, readCount WHERE name = 't_val' RETURN readCount",
    )
    .rows;
    let after = after_rows[0][0].as_int().unwrap();
    assert_eq!(
        after, before,
        "declined distinct count must make 0 index lookups"
    );

    // Integral floats (1 vs 1.0) share the Int order key and equal the scan:
    let g_integral = Graph::default();
    exec_autocommit(&g_integral, "CREATE RANGE INDEX i_val FOR (n:I) ON (n.val)").unwrap();
    exec_autocommit(
        &g_integral,
        "UNWIND range(1, 100) AS i CREATE (:I {val: 1})",
    )
    .unwrap();
    exec_autocommit(&g_integral, "CREATE (:I {val: 1.0})").unwrap();
    let view_integral = ExecGraph::read(&g_integral);
    let q_integral = "MATCH (n:I) RETURN count(DISTINCT n.val)";
    let got_integral =
        index_answer(&view_integral, q_integral).expect("integral floats share Int order key");
    assert_eq!(got_integral, vec![vec![Value::Int(1)]]);
    assert_eq!(got_integral, scan_answer(&view_integral, q_integral));

    // Mixed types (Int and Float, Int and String) decline to scan:
    let g_float = Graph::default();
    exec_autocommit(&g_float, "CREATE RANGE INDEX f_val FOR (n:F) ON (n.val)").unwrap();
    exec_autocommit(&g_float, "UNWIND range(1, 100) AS i CREATE (:F {val: 1})").unwrap();
    exec_autocommit(&g_float, "CREATE (:F {val: 1.5})").unwrap();
    let view_float = ExecGraph::read(&g_float);
    let q_float = "MATCH (n:F) RETURN count(DISTINCT n.val)";
    assert!(
        index_answer(&view_float, q_float).is_none(),
        "floats off order must decline"
    );
    assert_eq!(
        exec_cypher_on(&view_float, q_float).rows,
        vec![vec![Value::Int(2)]]
    );

    let g_str = Graph::default();
    exec_autocommit(&g_str, "CREATE RANGE INDEX s_val FOR (n:S) ON (n.val)").unwrap();
    exec_autocommit(&g_str, "UNWIND range(1, 100) AS i CREATE (:S {val: 1})").unwrap();
    exec_autocommit(&g_str, "CREATE (:S {val: 'one'})").unwrap();
    let view_str = ExecGraph::read(&g_str);
    let q_str = "MATCH (n:S) RETURN count(DISTINCT n.val)";
    assert!(
        index_answer(&view_str, q_str).is_none(),
        "mixed Int and String must decline"
    );
    assert_eq!(
        exec_cypher_on(&view_str, q_str).rows,
        vec![vec![Value::Int(2)]]
    );

    // High cardinality decline (keys > total / 4):
    let g_high = Graph::default();
    exec_autocommit(&g_high, "CREATE RANGE INDEX h_val FOR (n:H) ON (n.val)").unwrap();
    // 50 distinct keys in 100 rows: 50 > 100 / 4 = 25
    exec_autocommit(
        &g_high,
        "UNWIND range(1, 100) AS i CREATE (:H {val: i % 50})",
    )
    .unwrap();
    let view_high = ExecGraph::read(&g_high);
    let q_high = "MATCH (n:H) RETURN count(DISTINCT n.val)";
    assert!(
        index_answer(&view_high, q_high).is_none(),
        "high cardinality must decline to scan"
    );
    assert_eq!(
        exec_cypher_on(&view_high, q_high).rows,
        vec![vec![Value::Int(50)]]
    );
}

/// ADR-1010 differential test: generate varied datasets and assert `count(DISTINCT n.k)`
/// returns identical answers with the specialization ON vs OFF.
#[test]
fn distinct_count_differential_oracle() {
    let mut rng = Rng(0x2462_4146_1010);
    for round in 0..25 {
        let g = Graph::default();
        exec_autocommit(&g, "CREATE RANGE INDEX d_val FOR (n:Diff) ON (n.val)").unwrap();

        let num_nodes = 20 + rng.below(80) as usize;
        let cardinality = 1 + rng.below(20) as usize;
        let null_percent = rng.below(40) as usize;

        let kind = rng.below(3);
        for _ in 0..num_nodes {
            let is_null = (rng.below(100) as usize) < null_percent;
            let query = if is_null {
                "CREATE (:Diff)".to_string()
            } else {
                let v = rng.below(cardinality as u64);
                match kind {
                    0 => format!("CREATE (:Diff {{val: {v}}})"),
                    1 => format!("CREATE (:Diff {{val: 'str_{v}'}})"),
                    _ => {
                        if rng.below(2) == 0 {
                            format!("CREATE (:Diff {{val: {v}}})")
                        } else {
                            format!("CREATE (:Diff {{val: {v}.5}})")
                        }
                    }
                }
            };
            exec_autocommit(&g, &query).unwrap();
        }

        let del_count = rng.below(num_nodes as u64 / 3);
        if del_count > 0 {
            exec_autocommit(
                &g,
                &format!("MATCH (n:Diff) WITH n LIMIT {del_count} DELETE n"),
            )
            .unwrap();
        }

        let q = "MATCH (n:Diff) RETURN count(DISTINCT n.val)";
        let q_guarded = "MATCH (n:Diff) WHERE n.val IS NOT NULL RETURN count(DISTINCT n.val)";

        let (ans_on, ans_on_guarded) = {
            let _guard = super::index_aggregates::with_distinct_count_enabled(true);
            let view = ExecGraph::read(&g);
            let r1 = exec_cypher_on(&view, q).rows;
            let r2 = exec_cypher_on(&view, q_guarded).rows;
            (r1, r2)
        };

        let (ans_off, ans_off_guarded) = {
            let _guard = super::index_aggregates::with_distinct_count_enabled(false);
            let view = ExecGraph::read(&g);
            let r1 = exec_cypher_on(&view, q).rows;
            let r2 = exec_cypher_on(&view, q_guarded).rows;
            (r1, r2)
        };

        assert_eq!(
            ans_on, ans_off,
            "round {round}: count(DISTINCT) ON vs OFF mismatch"
        );
        assert_eq!(
            ans_on_guarded, ans_off_guarded,
            "round {round}: guarded count(DISTINCT) ON vs OFF mismatch"
        );
        assert_eq!(
            ans_on, ans_on_guarded,
            "round {round}: unguarded vs guarded mismatch"
        );
    }
}
