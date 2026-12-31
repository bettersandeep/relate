//! Physical aggregate operators (ADR-1083 S6): ID-ordered `NodeScan` +
//! `SlotLimit(1)` + `Aggregate`, single-property `OrderedIndexScan` extrema,
//! `IndexFolds`, and `IndexGroupCount` with O(1) null-group count and
//! `ChooseAccess` fallback.

use std::cell::RefCell;
use std::collections::BTreeMap;

use relate_core::{Result, Value};
use relate_front::parse_and_lower;
use relate_planner::{plan_with_tokens, LogicalPlan, NoPatternStats};

use super::plan::PhysicalOp;
use super::{try_compile_physical, PhysicalPlan};
use crate::exec::test_support::{
    commit_scratch, exec_autocommit, exec_write, sort_rows, write_scratch,
};
use crate::exec::{execute_read_at, ExecRequest, QueryResult, ReadAdmission};
use crate::graph::Graph;
use crate::metrics::{ClauseMetricsRecord, PlanMetricsSink, StatementMemoRecord};

#[derive(Default)]
struct CaptureSink {
    clauses: RefCell<Vec<ClauseMetricsRecord>>,
}

impl PlanMetricsSink for CaptureSink {
    fn record_clause(&self, record: ClauseMetricsRecord) {
        self.clauses.borrow_mut().push(record);
    }

    fn record_statement_memos(&self, _record: StatementMemoRecord) {}
}

fn plan_query(g: &Graph, cypher: &str) -> LogicalPlan {
    let q = parse_and_lower(cypher).expect("parse and lower");
    plan_with_tokens(q, &mut |_| false, &NoPatternStats, g).expect("plan")
}

fn compile(g: &Graph, q: &str) -> Option<PhysicalPlan> {
    try_compile_physical(&plan_query(g, q), g, &g.schema_snapshot())
}

fn run_at(
    g: &Graph,
    ts: u64,
    q: &str,
    params: &BTreeMap<String, Value>,
    physical: bool,
) -> (Result<QueryResult>, Vec<ClauseMetricsRecord>) {
    let lp = plan_query(g, q);
    let schema = g.schema_snapshot();
    let phys = physical
        .then(|| try_compile_physical(&lp, g, &schema).expect("must lower"))
        .map(Box::new);
    let sink = CaptureSink::default();
    let res = execute_read_at(&ReadAdmission {
        graph: g,
        snapshot_ts: ts,
        schema: &schema,
        request: ExecRequest {
            plan: &lp,
            params,
            query_text: q,
            principal: None,
            batch_commit: None,
            plan_metrics: Some(&sink),
            tx_registry: None,
            query_progress: None,
            physical: phys.as_deref(),
        },
        cancel: None,
        ontology_document: None,
    });
    (res, sink.clauses.into_inner())
}

fn rows_equal(a: &[Vec<Value>], b: &[Vec<Value>]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(ra, rb)| {
            ra.len() == rb.len()
                && ra
                    .iter()
                    .zip(rb.iter())
                    .all(|(x, y)| x.order_by_cmp(y).is_eq())
        })
}

fn run_both_at(
    g: &Graph,
    ts: u64,
    q: &str,
    params: &BTreeMap<String, Value>,
    unordered: bool,
) -> (QueryResult, Vec<ClauseMetricsRecord>) {
    let (on, recs) = run_at(g, ts, q, params, true);
    let (off, _) = run_at(g, ts, q, params, false);
    let on = on.unwrap_or_else(|e| panic!("physical failed for `{q}`: {e}"));
    let off = off.unwrap_or_else(|e| panic!("interpreter failed for `{q}`: {e}"));
    assert_eq!(on.columns, off.columns, "columns mismatch for `{q}`");
    if unordered {
        let mut a = on.rows.clone();
        let mut b = off.rows.clone();
        sort_rows(&mut a);
        sort_rows(&mut b);
        assert!(
            rows_equal(&a, &b),
            "rows mismatch for `{q}`: {a:?} != {b:?}"
        );
    } else {
        assert!(
            rows_equal(&on.rows, &off.rows),
            "rows mismatch for `{q}`: {:?} != {:?}",
            on.rows,
            off.rows
        );
    }
    (on, recs)
}

fn run_both(g: &Graph, q: &str, unordered: bool) -> (QueryResult, Vec<ClauseMetricsRecord>) {
    let pin = g.pin_now().unwrap();
    run_both_at(g, pin.ts(), q, &BTreeMap::new(), unordered)
}

fn setup_indexed() -> Graph {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE RANGE INDEX p_age FOR (n:P) ON (n.age)").unwrap();
    exec_autocommit(
        &g,
        "CREATE (:P {age: 10, tag: 'a'}), (:P {age: 20, tag: 'b'}), (:P {age: 20, tag: 'a'}), \
         (:P {age: 30, tag: 'b'}), (:P {tag: 'a'}), (:P {age: 5, tag: 'b'})",
    )
    .unwrap();
    g
}

#[test]
fn id_extremum_stops_at_first_visible_node_and_handles_filters_and_empty() {
    let g = Graph::default();
    exec_autocommit(&g, "UNWIND range(1, 200) AS i CREATE (:Item {v: i})").unwrap();

    for q in [
        "MATCH (n:Item) RETURN min(id(n)) AS x",
        "MATCH (n:Item) RETURN max(id(n)) AS x",
        "MATCH (n) RETURN min(id(n)) AS x",
        "MATCH (n) RETURN max(id(n)) AS x",
        "MATCH (n:Item) WHERE n.v >= 150 RETURN min(id(n)) AS x",
        "MATCH (n:Item) WHERE n.v <= 50 RETURN max(id(n)) AS x",
        "MATCH (n:Item WHERE n.v = 42) RETURN max(id(n)) AS x",
        "MATCH (n:Empty) RETURN min(id(n)) AS x",
        "MATCH (n:Empty) RETURN max(id(n)) AS x",
    ] {
        let plan = compile(&g, q).unwrap_or_else(|| panic!("must lower: {q}"));
        assert!(
            matches!(
                plan.root,
                PhysicalOp::Aggregate { ref input, .. }
                    if matches!(input.as_ref(), PhysicalOp::SlotLimit { limit: 1, .. })
            ),
            "expected Aggregate(SlotLimit(1, ..)) for {q}: {:?}",
            plan.root
        );
        let (_, recs) = run_both(&g, q, false);
        if q.contains("RETURN min(id(n))") && !q.contains("WHERE") && !q.contains("Empty") {
            assert!(
                recs[0].reads.node_reads <= 64,
                "min(id(n)) must stop at first chunk, got {} reads for {q}",
                recs[0].reads.node_reads
            );
        }
        if q.contains("RETURN max(id(n))") && !q.contains("WHERE") && !q.contains("Empty") {
            assert!(
                recs[0].reads.node_reads <= 64,
                "max(id(n)) must stop at first chunk, got {} reads for {q}",
                recs[0].reads.node_reads
            );
        }
    }
}

#[test]
fn indexed_folds_extrema_and_grouped_counts_match_interpreter_across_writes() {
    let g = setup_indexed();
    let check_all = |g: &Graph| {
        for (q, unordered) in [
            ("MATCH (n:P) RETURN min(n.age)", false),
            ("MATCH (n:P) RETURN max(n.age)", false),
            ("MATCH (n:P) RETURN count(n.age)", false),
            (
                "MATCH (n:P) RETURN min(n.age) AS lo, max(n.age) AS hi, count(n.age) AS c",
                false,
            ),
            (
                "MATCH (n:P) WHERE n.age IS NOT NULL RETURN min(n.age), max(n.age)",
                false,
            ),
            (
                "MATCH (n:P) WHERE NOT (n.age IS NULL) RETURN min(n.age), max(n.age)",
                false,
            ),
            (
                "MATCH (n:P) WHERE n.age >= 10 AND n.age <= 25 RETURN min(n.age), max(n.age)",
                false,
            ),
            ("MATCH (n:P) WHERE n.tag = 'a' RETURN min(n.age)", false),
            ("MATCH (n:P) RETURN n.age, count(*)", true),
            ("MATCH (n:P) RETURN count(n) AS c, n.age AS a", true),
            (
                "MATCH (n:P) RETURN n.age AS a, count(*) AS c ORDER BY c DESC, a ASC LIMIT 3",
                false,
            ),
        ] {
            run_both(g, q, unordered);
        }
        // USING SCAN prunes index-aggregate lowering so parallel scan agg runs.
        assert!(compile(g, "MATCH (n:P) USING SCAN n:P RETURN n.age, count(*)").is_none());
        assert!(compile(
            g,
            "MATCH (n:P) USING SCAN n:P RETURN min(n.age), max(n.age), count(n.age)"
        )
        .is_none());
    };

    check_all(&g);
    // Overwrite, delete, and label-removal mutations leaving stale postings.
    exec_autocommit(&g, "MATCH (n:P {age: 5}) SET n.age = 25").unwrap();
    check_all(&g);
    exec_autocommit(&g, "MATCH (n:P {age: 30}) DELETE n").unwrap();
    check_all(&g);
    exec_autocommit(&g, "MATCH (n:P {age: 10}) REMOVE n:P").unwrap();
    check_all(&g);
    // Mixed-type and NaN values force open-time fallback to scan Aggregate.
    exec_autocommit(&g, "CREATE (:P {age: 12.5}), (:P {age: 0.0 / 0.0})").unwrap();
    check_all(&g);
}

#[test]
fn pinned_older_snapshot_and_explicit_transaction_use_fallback_accurately() {
    let g = setup_indexed();
    let older = g.pin_now().unwrap();
    exec_autocommit(&g, "CREATE (:P {age: 1}), (:P {age: 999})").unwrap();

    for (q, unordered) in [
        ("MATCH (n:P) RETURN min(n.age)", false),
        (
            "MATCH (n:P) RETURN min(n.age), max(n.age), count(n.age)",
            false,
        ),
        ("MATCH (n:P) RETURN n.age, count(*)", true),
    ] {
        let plan = compile(&g, q).expect("lowers");
        let view = crate::overlay::ExecGraph::read_at(&g, older.ts());
        let opened = plan.open(&view, &BTreeMap::new()).expect("opens fallback");
        assert!(
            opened.used_fallback(),
            "older pin must use fallback for {q}"
        );
        run_both_at(&g, older.ts(), q, &BTreeMap::new(), unordered);
    }

    // Explicit transaction with uncommitted write falls back cleanly.
    let scratch = write_scratch(&g);
    exec_write(&g, &scratch, "CREATE (:P {age: -50})").unwrap();
    commit_scratch(&g, scratch);
    run_both(&g, "MATCH (n:P) RETURN min(n.age), max(n.age)", false);
    run_both(&g, "MATCH (n:P) RETURN n.age, count(*)", true);
}

#[test]
fn profile_plan_shape_is_identical_across_syntactic_perturbations() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE RANGE INDEX item_k FOR (n:Item) ON (n.k)").unwrap();
    exec_autocommit(
        &g,
        "UNWIND range(1, 100) AS i CREATE (:Item {k: i, v: i % 5})",
    )
    .unwrap();
    let pin = g.pin_now().unwrap();

    let mut params = BTreeMap::new();
    params.insert("lo".to_string(), Value::Int(20));
    params.insert("hi".to_string(), Value::Int(30));

    for q in [
        "MATCH (n:Item) WHERE n.k >= 20 AND n.k <= 30 RETURN min(n.k)",
        "MATCH (n:Item WHERE n.k >= 20 AND n.k <= 30) RETURN min(n.k)",
        "MATCH (n:Item) WHERE 20 <= n.k AND 30 >= n.k RETURN min(n.k)",
        "MATCH (n:Item) WHERE n.k >= $lo AND n.k <= $hi RETURN min(n.k)",
        "MATCH (n:Item) WHERE n.k >= $lo AND n.k <= $hi RETURN max(n.k)",
    ] {
        let (res, recs) = run_both_at(&g, pin.ts(), q, &params, false);
        assert_eq!(res.rows.len(), 1);
        assert_eq!(recs[0].served_by, vec![":Item(k)".to_string()], "{q}");
        assert!(
            recs[0].reads.node_reads <= 64,
            "bounded extremum must not scan whole label for {q}: {} reads",
            recs[0].reads.node_reads
        );
    }

    // Grouped count with $skip / $limit parameters.
    let mut page_params = BTreeMap::new();
    page_params.insert("s".to_string(), Value::Int(1));
    page_params.insert("l".to_string(), Value::Int(5));
    run_both_at(
        &g,
        pin.ts(),
        "MATCH (n:Item) RETURN n.k AS k, count(*) AS c ORDER BY k DESC SKIP $s LIMIT $l",
        &page_params,
        false,
    );
}
