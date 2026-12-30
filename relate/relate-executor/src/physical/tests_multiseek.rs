//! `NodeIndexMultiSeek` and open-time `cardinality_capped` `IN`-list pricing
//! tests (ADR-1083 S4): compile-time `Choice` lowering, `USING SCAN` pruning,
//! open-time selective vs dense arm choice (without a hardcoded 32-element
//! cliff), deduplication / `[1, 1.0]` / `null` / `NaN` / non-list `$param`
//! parity, and `PROFILE` plan-shape assertions across syntactic perturbations.

use std::collections::BTreeMap;

use relate_core::Value;

use super::plan::PhysicalOp;
use super::test_support::{any_op, compile, run_at};
use crate::exec::test_support::exec_autocommit;
use crate::graph::Graph;
use crate::metrics::ClauseMetricsRecord;

fn run_both_sorted(g: &Graph, q: &str, params: &BTreeMap<String, Value>) -> Vec<Vec<Value>> {
    let pin = g.pin_now().unwrap();
    let (on, _) = run_at(g, pin.ts(), q, params, true);
    let (off, _) = run_at(g, pin.ts(), q, params, false);
    let (mut on, mut off) = (on.expect("physical"), off.expect("interpreter"));
    assert_eq!(on.columns, off.columns, "{q}");
    on.rows.sort_by(|a, b| a[0].order_by_cmp(&b[0]));
    off.rows.sort_by(|a, b| a[0].order_by_cmp(&b[0]));
    assert_eq!(on.rows, off.rows, "{q}");
    on.rows
}

fn run_both_ordered(
    g: &Graph,
    q: &str,
    params: &BTreeMap<String, Value>,
) -> (Vec<Vec<Value>>, Vec<ClauseMetricsRecord>) {
    let pin = g.pin_now().unwrap();
    let (on, metrics) = run_at(g, pin.ts(), q, params, true);
    let (off, _) = run_at(g, pin.ts(), q, params, false);
    let (on, off) = (on.expect("physical"), off.expect("interpreter"));
    assert_eq!(on.columns, off.columns, "{q}");
    assert_eq!(on.rows, off.rows, "{q}");
    (on.rows, metrics)
}

fn has_choice(op: &PhysicalOp) -> bool {
    matches!(op, PhysicalOp::ChooseAccess { .. })
        && any_op(op, &|o| matches!(o, PhysicalOp::NodeIndexMultiSeek { .. }))
}

fn seed_indexed_graph(n: i64) -> Graph {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE RANGE INDEX ix_item_k FOR (n:Item) ON (n.k)").unwrap();
    exec_autocommit(
        &g,
        &format!(
            "UNWIND range(0, {}) AS i CREATE (:Item {{k: i, tag: i % 5}})",
            n - 1
        ),
    )
    .unwrap();
    g
}

#[test]
fn unordered_in_lowers_to_choice_and_using_scan_prunes_it() {
    let g = seed_indexed_graph(512);
    let with_idx = compile(&g, "MATCH (n:Item) WHERE n.k IN [5, 500] RETURN n.k AS x").unwrap();
    assert!(
        has_choice(&with_idx.root),
        "expected Choice(NodeIndexMultiSeek, NodeScan)"
    );
    assert!(with_idx.estimated_bytes() > 0);

    let param_idx = compile(&g, "MATCH (n:Item) WHERE n.k IN $ks RETURN n.k AS x").unwrap();
    assert!(has_choice(&param_idx.root));

    let forced = compile(
        &g,
        "MATCH (n:Item) USING SCAN n:Item WHERE n.k IN [5, 500] RETURN n.k AS x",
    )
    .unwrap();
    assert!(
        !has_choice(&forced.root),
        "USING SCAN must prune Choice at compile time"
    );
}

#[test]
fn unordered_in_open_time_pricing_seeks_selective_and_scans_dense() {
    let g = seed_indexed_graph(512);
    let pin = g.pin_now().unwrap();

    // Selective IN list (including >32 elements with only 2 real matches): seeks!
    let mut wide_selective: Vec<Value> = (10_000..10_060).map(Value::Int).collect();
    wide_selective.push(Value::Int(42));
    wide_selective.push(Value::Int(500));
    let params = BTreeMap::from([("ks".into(), Value::List(wide_selective.into()))]);
    let (res, metrics) = run_at(
        &g,
        pin.ts(),
        "MATCH (n:Item) WHERE n.k IN $ks RETURN n.k AS x",
        &params,
        true,
    );
    let mut rows = res.unwrap().rows;
    rows.sort_by(|a, b| a[0].order_by_cmp(&b[0]));
    assert_eq!(rows, vec![vec![Value::Int(42)], vec![Value::Int(500)]]);
    assert!(
        metrics[0].reads.node_reads <= 4,
        "expected selective multi-seek (<= 4 reads), got {}",
        metrics[0].reads.node_reads
    );

    // Dense IN list (300/512 > 25% of label): opens NodeScan fallback cleanly.
    let dense: Vec<Value> = (0..300).map(Value::Int).collect();
    let dense_params = BTreeMap::from([("ks".into(), Value::List(dense.into()))]);
    let rows = run_both_sorted(
        &g,
        "MATCH (n:Item) WHERE n.k IN $ks RETURN n.k AS x",
        &dense_params,
    );
    assert_eq!(rows.len(), 300);
}

#[test]
fn ordered_in_beats_32_element_cliff_and_falls_back_on_dense_buckets() {
    let g = seed_indexed_graph(512);
    let empty = BTreeMap::new();

    // Perturbations: clause WHERE vs inline WHERE, literal vs $param, ASC vs DESC.
    let mut wide_list: Vec<Value> = (10_000..10_080).map(Value::Int).collect();
    wide_list.push(Value::Int(500));
    wide_list.push(Value::Int(490));
    wide_list.push(Value::Int(510));
    let wide_params = BTreeMap::from([("ks".into(), Value::List(wide_list.into()))]);

    for (q, params, expected) in [
        (
            "MATCH (n:Item) WHERE n.k IN [510, 490, 500] RETURN n.k AS x ORDER BY n.k ASC LIMIT 2",
            &empty,
            vec![vec![Value::Int(490)], vec![Value::Int(500)]],
        ),
        (
            "MATCH (n:Item WHERE n.k IN [510, 490, 500]) RETURN n.k AS x ORDER BY n.k ASC LIMIT 2",
            &empty,
            vec![vec![Value::Int(490)], vec![Value::Int(500)]],
        ),
        (
            "MATCH (n:Item) WHERE n.k IN $ks RETURN n.k AS x ORDER BY n.k DESC LIMIT 2",
            &wide_params,
            vec![vec![Value::Int(510)], vec![Value::Int(500)]],
        ),
    ] {
        let plan = compile(&g, q).expect("must lower");
        assert!(has_choice(&plan.root), "{q}");
        let (rows, metrics) = run_both_ordered(&g, q, params);
        assert_eq!(rows, expected, "{q}");
        assert!(
            metrics[0].reads.node_reads <= 4,
            "{q}: expected <= 4 reads via ordered NodeIndexMultiSeek, got {}",
            metrics[0].reads.node_reads
        );
    }

    // Dense buckets: 2 keys each holding 256 nodes with LIMIT 3 -> OrderedIndexScan
    // stops in the first chunk rather than seeking all 512 ids.
    let g_dense = Graph::default();
    exec_autocommit(&g_dense, "CREATE RANGE INDEX ix_d_k FOR (n:D) ON (n.k)").unwrap();
    exec_autocommit(
        &g_dense,
        "UNWIND range(0, 511) AS i CREATE (:D {k: i % 2, v: i})",
    )
    .unwrap();
    let (rows, metrics) = run_both_ordered(
        &g_dense,
        "MATCH (n:D) WHERE n.k IN [0, 1] RETURN n.k AS x ORDER BY n.k ASC LIMIT 3",
        &empty,
    );
    assert_eq!(
        rows,
        vec![
            vec![Value::Int(0)],
            vec![Value::Int(0)],
            vec![Value::Int(0)]
        ]
    );
    assert!(
        metrics[0].reads.node_reads <= 256,
        "dense IN under LIMIT 3 should stop in first walk chunk (<= 256), got {}",
        metrics[0].reads.node_reads
    );
}

#[test]
fn multiseek_handles_duplicates_int_float_null_nan_and_non_list_params() {
    let g = seed_indexed_graph(64);
    let empty = BTreeMap::new();

    // Duplicates, Int/Float equivalence (5 ≡ 5.0), null, and NaN.
    let mixed = BTreeMap::from([(
        "ks".into(),
        Value::List(
            vec![
                Value::Int(5),
                Value::Float(5.0),
                Value::Null,
                Value::Float(f64::NAN),
                Value::Int(10),
                Value::Int(5),
            ]
            .into(),
        ),
    )]);
    let (rows, _) = run_both_ordered(
        &g,
        "MATCH (n:Item) WHERE n.k IN $ks RETURN n.k AS x ORDER BY n.k ASC",
        &mixed,
    );
    assert_eq!(rows, vec![vec![Value::Int(5)], vec![Value::Int(10)]]);

    // Empty list -> 0 rows, 0 reads.
    let empty_list = BTreeMap::from([("ks".into(), Value::List(Vec::new().into()))]);
    let (rows, metrics) = run_both_ordered(
        &g,
        "MATCH (n:Item) WHERE n.k IN $ks RETURN n.k AS x ORDER BY n.k ASC",
        &empty_list,
    );
    assert!(rows.is_empty());
    assert_eq!(metrics[0].reads.node_reads, 0);

    // Null parameter -> 0 rows (matches interpreter).
    let null_param = BTreeMap::from([("ks".into(), Value::Null)]);
    let (rows, _) = run_both_ordered(
        &g,
        "MATCH (n:Item) WHERE n.k IN $ks RETURN n.k AS x ORDER BY n.k ASC",
        &null_param,
    );
    assert!(rows.is_empty());

    // Scalar parameter -> Cypher scalar equality fallback matches interpreter.
    let scalar_param = BTreeMap::from([("ks".into(), Value::Int(7))]);
    let (rows, _) = run_both_ordered(
        &g,
        "MATCH (n:Item) WHERE n.k IN $ks RETURN n.k AS x ORDER BY n.k ASC",
        &scalar_param,
    );
    assert_eq!(rows, vec![vec![Value::Int(7)]]);

    // Residual predicate alongside IN list.
    let (rows, _) = run_both_ordered(
        &g,
        "MATCH (n:Item) WHERE n.k IN [5, 6, 7, 10] AND n.tag = 0 RETURN n.k AS x ORDER BY n.k ASC",
        &empty,
    );
    assert_eq!(rows, vec![vec![Value::Int(5)], vec![Value::Int(10)]]);
}
