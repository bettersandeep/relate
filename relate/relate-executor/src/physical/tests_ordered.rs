//! Ordered index access through physical operators (ADR-1083): lowering
//! gates, chunked tie streaming, lazy arms, bound validation, open-time
//! eligibility and PROFILE plan shape. Every execution test compares the
//! physical answer with the interpreter's over the same pin.

use std::cell::RefCell;
use std::collections::BTreeMap;

use relate_core::{Result, Value};
use relate_front::parse_and_lower;
use relate_planner::{plan_with_tokens, LogicalPlan, NoPatternStats};

use super::plan::{PageBound, PhysicalOp};
use super::{try_compile_physical, PhysicalPlan};
use crate::exec::test_support::exec_autocommit;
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

/// The statement planned the way the engine plans it: names resolved to the
/// store's tokens, so a key the store never interned is `Token::Absent`.
fn plan_query(g: &Graph, cypher: &str) -> LogicalPlan {
    let q = parse_and_lower(cypher).expect("parse and lower");
    plan_with_tokens(q, &mut |_| false, &NoPatternStats, g).expect("plan")
}

fn compile(g: &Graph, q: &str) -> Option<PhysicalPlan> {
    try_compile_physical(&plan_query(g, q), g, &g.schema_snapshot())
}

/// One run of `q` at snapshot `ts`: the physical plan when `physical`, else
/// the interpreter. The metrics are the clause records of the run.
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

fn run_both(g: &Graph, q: &str, params: &BTreeMap<String, Value>) -> Vec<Vec<Value>> {
    let pin = g.pin_now().unwrap();
    let (on, _) = run_at(g, pin.ts(), q, params, true);
    let (off, _) = run_at(g, pin.ts(), q, params, false);
    let (on, off) = (on.expect("physical"), off.expect("interpreter"));
    assert_eq!(on.columns, off.columns, "{q}");
    assert_eq!(on.rows, off.rows, "{q}");
    on.rows
}

fn no_params() -> BTreeMap<String, Value> {
    BTreeMap::new()
}

fn items_graph(null_count: usize) -> Graph {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE RANGE INDEX item_k FOR (n:Item) ON (n.k)").unwrap();
    exec_autocommit(
        &g,
        "UNWIND range(1, 12) AS i CREATE (:Item {k: (i * 7) % 13, v: i})",
    )
    .unwrap();
    if null_count > 0 {
        exec_autocommit(
            &g,
            &format!("UNWIND range(1, {null_count}) AS i CREATE (:Item {{v: 100 + i}})"),
        )
        .unwrap();
    }
    g
}

fn ints(rows: &[Vec<Value>]) -> Vec<Option<i64>> {
    rows.iter()
        .map(|r| match &r[0] {
            Value::Int(i) => Some(*i),
            Value::Null => None,
            other => panic!("unexpected {other:?}"),
        })
        .collect()
}

#[test]
fn ordered_shape_lowers_to_concat_with_arms_in_null_order() {
    let g = items_graph(0);
    let asc = compile(&g, "MATCH (n:Item) RETURN n.k ORDER BY n.k LIMIT 2").expect("lowers");
    let PhysicalOp::ChooseAccess { preferred, .. } = &asc.root else {
        panic!("choose access root");
    };
    let PhysicalOp::Limit { input, skip, limit } = preferred.as_ref() else {
        panic!("limit root");
    };
    assert_eq!(*skip, PageBound::Const(0));
    assert_eq!(*limit, Some(PageBound::Const(2)));
    let PhysicalOp::Project { input, .. } = input.as_ref() else {
        panic!("project");
    };
    let PhysicalOp::Concat { arms } = input.as_ref() else {
        panic!("concat");
    };
    assert!(matches!(arms[0], PhysicalOp::OrderedIndexScan { .. }));
    assert!(matches!(arms[1], PhysicalOp::Filter { .. }));

    let desc = compile(
        &g,
        "MATCH (n:Item) RETURN n.k ORDER BY n.k DESC SKIP $s LIMIT $l",
    )
    .expect("lowers");
    let PhysicalOp::ChooseAccess { preferred, .. } = &desc.root else {
        panic!("choose access root");
    };
    let PhysicalOp::Limit { input, skip, limit } = preferred.as_ref() else {
        panic!("limit root");
    };
    assert_eq!(*skip, PageBound::Param("s".into()));
    assert_eq!(*limit, Some(PageBound::Param("l".into())));
    let PhysicalOp::Project { input, .. } = input.as_ref() else {
        panic!("project");
    };
    let PhysicalOp::Concat { arms } = input.as_ref() else {
        panic!("concat");
    };
    assert!(matches!(arms[0], PhysicalOp::Filter { .. }));
    assert!(matches!(arms[1], PhysicalOp::OrderedIndexScan { .. }));
    assert!(asc.estimated_bytes() > 0 && desc.estimated_bytes() > asc.estimated_bytes() - 64);
}

#[test]
fn ordered_shape_declines_what_it_does_not_cover() {
    let g = items_graph(0);
    exec_autocommit(&g, "CREATE TEXT INDEX item_t FOR (n:Item) ON (n.t)").unwrap();
    exec_autocommit(&g, "CREATE POINT INDEX item_p FOR (n:Item) ON (n.p)").unwrap();
    // S2: USING SCAN, non-RANGE covers, undeclared keys and unlabeled scans
    // prune the index alternative at compile time and lower to scan + TopK.
    for q in [
        "MATCH (n:Item) USING SCAN n:Item RETURN n.k ORDER BY n.k LIMIT 2",
        "MATCH (n:Item) RETURN n.t ORDER BY n.t LIMIT 2",
        "MATCH (n:Item) RETURN n.p ORDER BY n.p LIMIT 2",
        "MATCH (n:Item) RETURN n.v ORDER BY n.v LIMIT 2",
        "MATCH (n) RETURN n.k ORDER BY n.k LIMIT 2",
    ] {
        let plan = compile(&g, q).unwrap_or_else(|| panic!("must lower to TopK: {q}"));
        assert!(
            matches!(plan.root, PhysicalOp::Project { ref input, .. } if matches!(input.as_ref(), PhysicalOp::TopK { .. })),
            "index alternative must be pruned for {q}: {:?}",
            plan.root
        );
    }
    // Multi-key, alias key, DISTINCT and expression keys still decline.
    for q in [
        "MATCH (n:Item) RETURN n.k ORDER BY n.k, n.v LIMIT 2",
        "MATCH (n:Item) RETURN n.k AS x ORDER BY x LIMIT 2",
        "MATCH (n:Item) RETURN DISTINCT n.k ORDER BY n.k LIMIT 2",
        "MATCH (n:Item) RETURN n.k ORDER BY n.k + 1 LIMIT 2",
    ] {
        assert!(compile(&g, q).is_none(), "must not lower: {q}");
    }
}

#[test]
fn a_text_or_point_index_is_not_a_declared_seek_candidate() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE TEXT INDEX item_t FOR (n:Item) ON (n.t)").unwrap();
    exec_autocommit(&g, "CREATE RANGE INDEX item_k FOR (n:Item) ON (n.k)").unwrap();
    // Both `MATCH (n:Item {x: ..})` seeks still lower (undeclared equality
    // seeks are allowed); the TEXT-covered pair never outranks the RANGE one.
    let both = compile(&g, "MATCH (n:Item {t: 'a', k: 1}) RETURN n.k").expect("lowers");
    let PhysicalOp::Project { input, .. } = &both.root else {
        panic!("project");
    };
    let PhysicalOp::Filter { input, .. } = input.as_ref() else {
        panic!("filter");
    };
    let PhysicalOp::NodeIndexSeek { key, .. } = input.as_ref() else {
        panic!("seek");
    };
    assert_eq!(key.as_ref(), "k");
}

#[test]
fn ordered_answers_match_the_interpreter_across_shapes() {
    for nulls in [0, 3] {
        let g = items_graph(nulls);
        let mut params = BTreeMap::new();
        params.insert("s".to_string(), Value::Int(2));
        params.insert("l".to_string(), Value::Int(4));
        for q in [
            "MATCH (n:Item) RETURN n.k ORDER BY n.k",
            "MATCH (n:Item) RETURN n.k ORDER BY n.k DESC",
            "MATCH (n:Item) RETURN n.k ORDER BY n.k LIMIT 5",
            "MATCH (n:Item) RETURN n.k ORDER BY n.k SKIP 3 LIMIT 5",
            "MATCH (n:Item) RETURN n.k ORDER BY n.k DESC SKIP 3 LIMIT 5",
            "MATCH (n:Item) RETURN n.k ORDER BY n.k SKIP $s LIMIT $l",
            "MATCH (n:Item) RETURN n.k ORDER BY n.k DESC SKIP $s LIMIT $l",
            "MATCH (n:Item) RETURN n.k ORDER BY n.k LIMIT 0",
            "MATCH (n:Item) RETURN n.k ORDER BY n.k SKIP 100",
            "MATCH (n:Item) RETURN id(n) AS i, n.k ORDER BY n.k LIMIT 30",
            "MATCH (n:Item) WHERE n.k IS NOT NULL RETURN n.k ORDER BY n.k LIMIT 5",
            "MATCH (n:Item) WHERE n.v > 4 RETURN n.k, n.v ORDER BY n.k LIMIT 5",
            "MATCH (n:Item) WHERE 4 < n.v RETURN n.k, n.v ORDER BY n.k DESC LIMIT 5",
            "MATCH (n:Item {v: 6}) RETURN n.k ORDER BY n.k",
            "MATCH (n:Item) WHERE n.v = 3 OR n.k = 5 RETURN n.k, n.v ORDER BY n.k",
        ] {
            run_both(&g, q, &params);
        }
        let rows = run_both(&g, "MATCH (n:Item) RETURN n.k ORDER BY n.k", &no_params());
        let ks = ints(&rows);
        assert_eq!(ks.len(), 12 + nulls);
        assert!(ks[..12].windows(2).all(|w| w[0] <= w[1]));
        assert!(
            ks[12..].iter().all(Option::is_none),
            "nulls sort last ascending"
        );
        let rows = run_both(
            &g,
            "MATCH (n:Item) RETURN n.k ORDER BY n.k DESC",
            &no_params(),
        );
        assert!(
            ints(&rows)[..nulls].iter().all(Option::is_none),
            "nulls first descending"
        );
    }
}

#[test]
fn residual_the_bytecode_cannot_express_runs_as_filter_expr() {
    let g = items_graph(2);
    let q = "MATCH (n:Item) WHERE n.v = 3 OR n.k = 5 RETURN n.k ORDER BY n.k";
    let phys = compile(&g, q).expect("lowers");
    fn has_filter_expr(op: &PhysicalOp) -> bool {
        match op {
            PhysicalOp::FilterExpr { .. } => true,
            PhysicalOp::Filter { input, .. }
            | PhysicalOp::Project { input, .. }
            | PhysicalOp::Limit { input, .. } => has_filter_expr(input),
            PhysicalOp::Concat { arms } => arms.iter().any(has_filter_expr),
            PhysicalOp::ChooseAccess {
                preferred,
                fallback,
            } => has_filter_expr(preferred) && has_filter_expr(fallback),
            PhysicalOp::TopK { input, .. } => has_filter_expr(input),
            _ => false,
        }
    }
    run_both(&g, q, &no_params());
    // `size(toString(n.v)) = 1` has no bytecode form: it runs as FilterExpr.
    let q2 = "MATCH (n:Item) WHERE size(toString(n.v)) = 1 RETURN n.k ORDER BY n.k";
    let phys2 = compile(&g, q2).expect("lowers");
    assert!(
        has_filter_expr(&phys2.root),
        "general residual lowers to FilterExpr"
    );
    run_both(&g, q2, &no_params());
    let _ = phys;
}

#[test]
fn tied_buckets_stream_in_chunks_and_resume_across_chunk_boundaries() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE RANGE INDEX tie_k FOR (n:Tie) ON (n.k)").unwrap();
    // 2500 ties on one key (more than two chunks), then singles around it.
    exec_autocommit(&g, "UNWIND range(1, 2500) AS i CREATE (:Tie {k: 5, id: i})").unwrap();
    exec_autocommit(
        &g,
        "UNWIND range(1, 40) AS i CREATE (:Tie {k: 1 + (i % 4) * 4, id: -i})",
    )
    .unwrap();
    exec_autocommit(&g, "UNWIND range(1, 7) AS i CREATE (:Tie {id: 9000 + i})").unwrap();
    for q in [
        "MATCH (n:Tie) RETURN n.id ORDER BY n.k",
        "MATCH (n:Tie) RETURN n.id ORDER BY n.k DESC",
        "MATCH (n:Tie) RETURN n.id ORDER BY n.k SKIP 1020 LIMIT 30",
        "MATCH (n:Tie) RETURN n.id ORDER BY n.k SKIP 1024 LIMIT 1100",
        "MATCH (n:Tie) RETURN n.id ORDER BY n.k DESC SKIP 2040 LIMIT 600",
    ] {
        run_both(&g, q, &no_params());
    }
    // One tied key's chunks together are exactly the key's ids, ascending.
    let rows = run_both(
        &g,
        "MATCH (n:Tie) WHERE n.k = 5 RETURN id(n) ORDER BY n.k",
        &no_params(),
    );
    let ids = ints(&rows);
    assert!(ids.windows(2).all(|w| w[0] < w[1]));
    assert!(ids.len() >= 2500);
}

#[test]
fn the_first_page_reads_only_what_the_index_serves_and_never_opens_the_null_arm() {
    let g = items_graph(0);
    let pin = g.pin_now().unwrap();
    let q = "MATCH (n:Item) RETURN n.k ORDER BY n.k SKIP 1 LIMIT 2";
    let (res, recs) = run_at(&g, pin.ts(), q, &no_params(), true);
    assert_eq!(res.unwrap().rows.len(), 2);
    assert_eq!(recs[0].served_by, vec![":Item(k)".to_string()]);
    let base_reads = recs[0].reads.node_reads;
    assert!(
        (3..=5).contains(&base_reads),
        "skip+limit probes, got {base_reads}"
    );
    drop(pin);

    // A null node beyond the page changes nothing the page reads.
    exec_autocommit(&g, "CREATE (:Item {v: 1000})").unwrap();
    let pin = g.pin_now().unwrap();
    let (res, recs) = run_at(&g, pin.ts(), q, &no_params(), true);
    assert_eq!(res.unwrap().rows.len(), 2);
    assert_eq!(recs[0].reads.node_reads, base_reads);

    // A page the index cannot fill reads the null arm too.
    let (res, recs) = run_at(
        &g,
        pin.ts(),
        "MATCH (n:Item) RETURN n.k ORDER BY n.k SKIP 10 LIMIT 5",
        &no_params(),
        true,
    );
    assert_eq!(res.unwrap().rows.len(), 3);
    assert!(recs[0].reads.node_reads > base_reads);

    // Descending, the null arm is first and fills a one-row page alone.
    let (res, recs) = run_at(
        &g,
        pin.ts(),
        "MATCH (n:Item) RETURN n.k ORDER BY n.k DESC LIMIT 1",
        &no_params(),
        true,
    );
    assert_eq!(res.unwrap().rows, vec![vec![Value::Null]]);
    assert!(recs[0].served_by.is_empty(), "the index arm never opened");
}

#[test]
fn a_ten_thousand_tie_first_bucket_reads_at_most_one_chunk() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE RANGE INDEX wide_k FOR (n:Wide) ON (n.k)").unwrap();
    exec_autocommit(&g, "UNWIND range(1, 10000) AS i CREATE (:Wide {k: 1})").unwrap();
    let pin = g.pin_now().unwrap();
    let (res, recs) = run_at(
        &g,
        pin.ts(),
        "MATCH (n:Wide) RETURN n.k ORDER BY n.k LIMIT 2",
        &no_params(),
        true,
    );
    assert_eq!(res.unwrap().rows.len(), 2);
    let reads = recs[0].reads.node_reads;
    assert!(
        reads <= 2 + crate::consumer::BATCH_ROWS as u64,
        "reads {reads}"
    );
}

#[test]
fn bounds_resolve_skip_first_and_validate_before_the_limit_zero_short_circuit() {
    let g = items_graph(1);
    let pin = g.pin_now().unwrap();
    let cases: Vec<(&str, Vec<(&str, Value)>)> = vec![
        (
            "MATCH (n:Item) RETURN n.k ORDER BY n.k LIMIT $l",
            vec![("l", Value::Float(1.0))],
        ),
        (
            "MATCH (n:Item) RETURN n.k ORDER BY n.k LIMIT $l",
            vec![("l", Value::Float(f64::NAN))],
        ),
        (
            "MATCH (n:Item) RETURN n.k ORDER BY n.k LIMIT $l",
            vec![("l", Value::Int(-1))],
        ),
        (
            "MATCH (n:Item) RETURN n.k ORDER BY n.k LIMIT $l",
            vec![("l", Value::Null)],
        ),
        ("MATCH (n:Item) RETURN n.k ORDER BY n.k LIMIT $l", vec![]),
        (
            "MATCH (n:Item) RETURN n.k ORDER BY n.k SKIP $s LIMIT 0",
            vec![],
        ),
        (
            "MATCH (n:Item) RETURN n.k ORDER BY n.k SKIP $s LIMIT 0",
            vec![("s", Value::Int(-1))],
        ),
        (
            "MATCH (n:Item) RETURN n.k ORDER BY n.k SKIP $s LIMIT $l",
            vec![("s", Value::Float(2.5)), ("l", Value::Int(-4))],
        ),
    ];
    for (q, ps) in cases {
        let params: BTreeMap<String, Value> =
            ps.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        let (on, _) = run_at(&g, pin.ts(), q, &params, true);
        let (off, _) = run_at(&g, pin.ts(), q, &params, false);
        let (Err(on), Err(off)) = (on, off) else {
            panic!("both must fail: {q} {params:?}");
        };
        assert_eq!(on.to_string(), off.to_string(), "{q} {params:?}");
    }
}

#[test]
fn an_unorderable_key_column_declines_at_open_with_the_interpreters_answer() {
    for poison in ["0.0 / 0.0", "2.5"] {
        let g = items_graph(2);
        let q = "MATCH (n:Item) RETURN n.k ORDER BY n.k LIMIT 40";
        let phys = compile(&g, q).expect("lowers while the column is clean");
        exec_autocommit(&g, &format!("CREATE (:Item {{k: {poison}, v: 7}})")).unwrap();
        let pin = g.pin_now().unwrap();
        let schema = g.schema_snapshot();
        let lp = plan_query(&g, q);
        let view_ok = |physical: Option<&PhysicalPlan>| {
            execute_read_at(&ReadAdmission {
                graph: &g,
                snapshot_ts: pin.ts(),
                schema: &schema,
                request: ExecRequest {
                    plan: &lp,
                    params: &no_params(),
                    query_text: q,
                    principal: None,
                    batch_commit: None,
                    plan_metrics: None,
                    tx_registry: None,
                    query_progress: None,
                    physical,
                },
                cancel: None,
                ontology_document: None,
            })
            .unwrap()
        };
        // NaN != NaN, so compare the rendered rows.
        assert_eq!(
            format!("{:?}", view_ok(Some(&phys)).rows),
            format!("{:?}", view_ok(None).rows),
            "{poison}"
        );
    }
}

#[test]
fn an_older_pin_after_an_unpostable_value_is_overwritten_keeps_the_interpreters_answer() {
    let g = items_graph(1);
    let q = "MATCH (n:Item) RETURN n.v ORDER BY n.k LIMIT 40";
    let phys = compile(&g, q).expect("lowers");
    exec_autocommit(&g, "CREATE (:Item {k: 0.0 / 0.0, v: 555})").unwrap();
    let old = g.pin_now().unwrap();
    // Overwrite the NaN with an Int: the live order map is complete again, but
    // the older snapshot's version of this node holds an unpostable value.
    exec_autocommit(&g, "MATCH (n:Item {v: 555}) SET n.k = 99").unwrap();
    let latest = g.pin_now().unwrap();
    assert_ne!(old.ts(), latest.ts());

    let schema = g.schema_snapshot();
    let lp = plan_query(&g, q);
    let exec = |ts: u64, physical: Option<&PhysicalPlan>| {
        execute_read_at(&ReadAdmission {
            graph: &g,
            snapshot_ts: ts,
            schema: &schema,
            request: ExecRequest {
                plan: &lp,
                params: &no_params(),
                query_text: q,
                principal: None,
                batch_commit: None,
                plan_metrics: None,
                tx_registry: None,
                query_progress: None,
                physical,
            },
            cancel: None,
            ontology_document: None,
        })
        .unwrap()
        .rows
    };
    let at_old_interp = exec(old.ts(), None);
    assert!(
        at_old_interp.contains(&vec![Value::Int(555)]),
        "the interpreter at the old pin still sees the NaN row"
    );
    assert_eq!(
        exec(old.ts(), Some(&phys)),
        at_old_interp,
        "old pin: no dropped row"
    );
    assert_eq!(exec(latest.ts(), Some(&phys)), exec(latest.ts(), None));
}

#[test]
fn profile_shape_is_identical_across_syntactic_perturbations() {
    let g = items_graph(2);
    let pin = g.pin_now().unwrap();
    let mut params = BTreeMap::new();
    params.insert("l".to_string(), Value::Int(2));
    let shape = |q: &str, params: &BTreeMap<String, Value>| {
        let (res, recs) = run_at(&g, pin.ts(), q, params, true);
        assert_eq!(res.unwrap().rows.len(), 2, "{q}");
        assert_eq!(recs.len(), 2, "{q}");
        let first = &recs[0];
        (
            (first.stage, first.part, first.clause),
            first.served_by.clone(),
            first.reads.node_reads,
        )
    };
    let base = shape(
        "MATCH (n:Item) RETURN n.k ORDER BY n.k LIMIT 2",
        &no_params(),
    );
    assert_eq!(base.1, vec![":Item(k)".to_string()]);
    assert!(base.2 <= 2, "page reads are the page: {}", base.2);
    for q in [
        "MATCH (n:Item) RETURN n.k ORDER BY n.k ASC LIMIT 2",
        "MATCH (n:Item) RETURN n.k ORDER BY n.k LIMIT $l",
        "MATCH (n:Item) WHERE n.v > 0 RETURN n.k ORDER BY n.k LIMIT 2",
        "MATCH (n:Item) WHERE 0 < n.v RETURN n.k ORDER BY n.k LIMIT 2",
        "MATCH (n:Item WHERE n.v > 0) RETURN n.k ORDER BY n.k LIMIT 2",
    ] {
        let got = shape(q, &params);
        assert_eq!((got.0, &got.1), (base.0, &base.1), "{q}");
        assert!(got.2 <= base.2 + 2, "{q}: reads {}", got.2);
    }
    // Descending starts at the null arm: the page is two nulls, no index read.
    let (_, recs) = run_at(
        &g,
        pin.ts(),
        "MATCH (n:Item) RETURN n.k ORDER BY n.k DESC LIMIT 2",
        &no_params(),
        true,
    );
    assert!(recs[0].served_by.is_empty());
    // The null arm's id-order scan meets the 12 keyed nodes before the 2 nulls.
    assert_eq!(recs[0].reads.node_reads, 14);
}

#[test]
fn page_bound_estimated_bytes_cover_the_plan() {
    let g = items_graph(0);
    let narrow = compile(&g, "MATCH (n:Item) RETURN n.k ORDER BY n.k").unwrap();
    let wide = compile(
        &g,
        "MATCH (n:Item) WHERE n.v > 1 OR n.k = 2 RETURN n.k ORDER BY n.k SKIP $skip_bound LIMIT $limit_bound",
    )
    .unwrap();
    assert!(wide.estimated_bytes() > narrow.estimated_bytes());
}

#[test]
fn a_commit_between_admission_and_open_declines_to_the_interpreter() {
    use crate::overlay::ExecGraph;

    let g = items_graph(2);
    let q = "MATCH (n:Item) RETURN n.k ORDER BY n.k DESC LIMIT 20";
    let phys = compile(&g, q).expect("lowers");
    let admitted = g.pin_now().unwrap();
    let schema = g.schema_snapshot();
    assert!(!phys
        .open(
            &ExecGraph::read_at(&g, admitted.ts()).with_schema(&schema),
            &no_params(),
        )
        .expect("opens")
        .used_fallback());
    // A commit lands after the statement's snapshot was taken, before its open.
    exec_autocommit(&g, "CREATE (:Item {k: 99, v: 77})").unwrap();
    assert!(
        phys.open(
            &ExecGraph::read_at(&g, admitted.ts()).with_schema(&schema),
            &no_params(),
        )
        .expect("falls back to TopK")
        .used_fallback(),
        "stale snapshot switches to in-plan TopK fallback before any row flows"
    );
    let (on, _) = run_at(&g, admitted.ts(), q, &no_params(), true);
    let (off, _) = run_at(&g, admitted.ts(), q, &no_params(), false);
    assert_eq!(on.unwrap().rows, off.unwrap().rows);
}

#[test]
fn using_scan_prunes_the_equality_seek_too() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE RANGE INDEX user_id FOR (u:User) ON (u.id)").unwrap();
    exec_autocommit(
        &g,
        "UNWIND range(1, 20) AS i CREATE (:User {id: i, name: 'u' + toString(i)})",
    )
    .unwrap();
    let pin = g.pin_now().unwrap();
    let served = |q: &str| {
        let (res, recs) = run_at(&g, pin.ts(), q, &no_params(), true);
        assert_eq!(res.unwrap().rows.len(), 1, "{q}");
        (recs[0].served_by.clone(), recs[0].reads.node_reads)
    };
    let (by, _) = served("MATCH (u:User) WHERE u.id = 7 RETURN u.name");
    assert_eq!(by, vec![":User(id)".to_string()]);
    let (by, _) = served("MATCH (u:User {id: 7}) RETURN u.name");
    assert_eq!(by, vec![":User(id)".to_string()]);
    for q in [
        "MATCH (u:User) USING SCAN u:User WHERE u.id = 7 RETURN u.name",
        "MATCH (u:User {id: 7}) USING SCAN u:User RETURN u.name",
    ] {
        let (by, reads) = served(q);
        assert!(by.is_empty(), "{q}: the hint names the scan");
        assert_eq!(reads, 20, "{q}");
    }
}

#[test]
fn a_property_default_added_after_the_plan_compiled_declines_at_open() {
    use crate::overlay::ExecGraph;

    let g = items_graph(1);
    let q = "MATCH (n:Item) RETURN n.k ORDER BY n.k LIMIT 20";
    let phys = compile(&g, q).expect("lowers");
    let schema = g.schema_snapshot();
    let before = g.pin_now().unwrap();
    assert!(!phys
        .open(
            &ExecGraph::read_at(&g, before.ts()).with_schema(&schema),
            &no_params(),
        )
        .expect("opens")
        .used_fallback());
    drop(before);
    // The DDL spelling is gated off in every build, so install the type the way
    // a restore does.
    g.restore_graph_type_spec(Some("{ (:Item => {p :: STRING DEFAULT ON COMMIT 'x'}) }"))
        .unwrap();
    let schema = g.schema_snapshot();
    let after = g.pin_now().unwrap();
    assert!(
        phys.open(
            &ExecGraph::read_at(&g, after.ts()).with_schema(&schema),
            &no_params(),
        )
        .expect("falls back to TopK")
        .used_fallback(),
        "the cached plan cannot know of the default; open switches to TopK fallback"
    );
    let (on, _) = run_at(&g, after.ts(), q, &no_params(), true);
    let (off, _) = run_at(&g, after.ts(), q, &no_params(), false);
    assert_eq!(on.unwrap().rows, off.unwrap().rows);
}

#[test]
fn a_relationship_constraint_does_not_cover_a_node_label_of_the_same_name() {
    let g = Graph::default();
    exec_autocommit(
        &g,
        "CREATE CONSTRAINT rel_k FOR ()-[r:Item]-() REQUIRE r.k IS UNIQUE",
    )
    .unwrap();
    exec_autocommit(&g, "CREATE (:Item {k: 1, v: 1}), (:Item {k: 2, v: 2})").unwrap();
    let q = "MATCH (n:Item) RETURN n.k ORDER BY n.k LIMIT 2";
    let without_node_idx = compile(&g, q).expect("lowers to TopK");
    assert!(
        !matches!(without_node_idx.root, PhysicalOp::ChooseAccess { .. }),
        "no node index covers (Item, k): {:?}",
        without_node_idx.root
    );
    exec_autocommit(
        &g,
        "CREATE CONSTRAINT node_k FOR (n:Item) REQUIRE n.k IS UNIQUE",
    )
    .unwrap();
    let with_node_idx = compile(&g, q).expect("lowers to ChooseAccess");
    assert!(
        matches!(with_node_idx.root, PhysicalOp::ChooseAccess { .. }),
        "a node constraint covers (Item, k): {:?}",
        with_node_idx.root
    );
}

#[test]
fn non_null_guard_and_not_is_null_elide_concat_and_null_arm() {
    let g = items_graph(50);
    let pin = g.pin_now().unwrap();
    for q in [
        "MATCH (n:Item) WHERE n.k IS NOT NULL RETURN n.k ORDER BY n.k LIMIT 5",
        "MATCH (n:Item) WHERE NOT (n.k IS NULL) RETURN n.k ORDER BY n.k LIMIT 5",
        "MATCH (n:Item) WHERE n.k >= 10 RETURN n.k ORDER BY n.k LIMIT 5",
    ] {
        let plan = compile(&g, q).expect("lowers");
        let PhysicalOp::ChooseAccess { preferred, .. } = &plan.root else {
            panic!("expected ChooseAccess for {q}");
        };
        let debug = format!("{preferred:?}");
        assert!(
            !debug.contains("Concat"),
            "non-null guard must elide Concat/null arm for {q}: {debug}"
        );
        let (on, recs) = run_at(&g, pin.ts(), q, &no_params(), true);
        let (off, _) = run_at(&g, pin.ts(), q, &no_params(), false);
        assert_eq!(on.unwrap().rows, off.unwrap().rows, "{q}");
        assert_eq!(recs[0].served_by, vec![":Item(k)".to_string()], "{q}");
    }
}

#[test]
fn bounded_ordered_window_starts_at_bound_and_stops_at_far_bound() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE RANGE INDEX item_k FOR (n:Item) ON (n.k)").unwrap();
    exec_autocommit(&g, "UNWIND range(1, 100) AS i CREATE (:Item {k: i, v: i})").unwrap();
    exec_autocommit(&g, "UNWIND range(1, 10) AS i CREATE (:Item {v: 200 + i})").unwrap();
    let pin = g.pin_now().unwrap();

    let q_lit = "MATCH (n:Item) WHERE n.k >= 40 AND n.k <= 45 RETURN n.k ORDER BY n.k LIMIT 20";
    let (on, recs) = run_at(&g, pin.ts(), q_lit, &no_params(), true);
    let (off, _) = run_at(&g, pin.ts(), q_lit, &no_params(), false);
    let on_rows = on.unwrap().rows;
    assert_eq!(on_rows.len(), 6);
    assert_eq!(on_rows, off.unwrap().rows);
    assert_eq!(recs[0].served_by, vec![":Item(k)".to_string()]);
    // Only keys 40..=45 (6 nodes) should be read; ignoring the window would
    // scan from key 1 (>= 45 reads).
    assert!(
        recs[0].reads.node_reads <= 12,
        "bounded window must stop at far bound, got {} reads",
        recs[0].reads.node_reads
    );

    let q_param =
        "MATCH (n:Item) WHERE n.k >= $lo AND n.k <= $hi RETURN n.k ORDER BY n.k DESC LIMIT 20";
    let mut params = no_params();
    params.insert("lo".into(), Value::Int(40));
    params.insert("hi".into(), Value::Int(45));
    let (on_p, recs_p) = run_at(&g, pin.ts(), q_param, &params, true);
    let (off_p, _) = run_at(&g, pin.ts(), q_param, &params, false);
    let on_p_rows = on_p.unwrap().rows;
    assert_eq!(on_p_rows.len(), 6);
    assert_eq!(on_p_rows, off_p.unwrap().rows);
    assert_eq!(recs_p[0].served_by, vec![":Item(k)".to_string()]);
    // Ignoring the window in DESC order would scan from key 100 (>= 60 reads).
    assert!(
        recs_p[0].reads.node_reads <= 12,
        "param bounded DESC window must stop at far bound, got {} reads",
        recs_p[0].reads.node_reads
    );
}

#[test]
fn topk_exercises_bounded_eviction_and_unbounded_fallback() {
    let g = Graph::default();
    exec_autocommit(&g, "CREATE RANGE INDEX tag_k FOR (n:Tag) ON (n.k)").unwrap();
    // Insert keys out of order with varying string sizes so bounded TopK
    // triggers both heap eviction and positive byte-delta charging.
    exec_autocommit(
        &g,
        "UNWIND range(1, 30) AS i CREATE (:Tag {k: CASE WHEN i % 2 = 0 THEN 'a' + toString(31 - i) + 'xxxxxxxxxxxx' ELSE 'z' + toString(i) END, v: i})",
    )
    .unwrap();
    for q in [
        "MATCH (n:Tag) USING SCAN n:Tag RETURN n.k, n.v ORDER BY n.k ASC LIMIT 3",
        "MATCH (n:Tag) USING SCAN n:Tag RETURN n.k, n.v ORDER BY n.k DESC SKIP 1 LIMIT 3",
    ] {
        run_both(&g, q, &no_params());
    }
    // Unindexed unbounded ORDER BY stays on the general sort (declines).
    assert!(compile(&g, "MATCH (n:Tag) USING SCAN n:Tag RETURN n.k ORDER BY n.k").is_none());

    // Mixed-type indexed column without LIMIT opens the unbounded TopK fallback.
    exec_autocommit(&g, "CREATE (:Tag {k: 1, v: 99})").unwrap();
    let q_unbounded = "MATCH (n:Tag) RETURN n.k, n.v ORDER BY n.k DESC";
    let plan = compile(&g, q_unbounded).expect("indexed unbounded ORDER BY lowers");
    let pin = g.pin_now().unwrap();
    let view = crate::overlay::ExecGraph::read_at(&g, pin.ts());
    let opened = plan.open(&view, &no_params()).expect("opens fallback");
    assert!(opened.used_fallback());
    run_both(&g, q_unbounded, &no_params());
}

#[test]
fn literal_page_bounds_take_the_interpreters_sign_and_width_validation() {
    use relate_ir::Expr;

    use super::compile::parse_page_bounds;

    let bounds = |skip: Option<Expr>, limit: Option<Expr>| {
        parse_page_bounds(skip.as_ref(), limit.as_ref(), false)
    };
    assert_eq!(
        bounds(Some(Expr::Int(3)), Some(Expr::RuntimeValue(Value::Int(5)))),
        Some((PageBound::Const(3), Some(PageBound::Const(5))))
    );
    // Negative bounds stay with the interpreter, which words the error.
    assert_eq!(bounds(Some(Expr::Int(-1)), None), None);
    assert_eq!(bounds(None, Some(Expr::RuntimeValue(Value::Int(-7)))), None);
    // The widest literal is `skip_limit_count`'s decision: kept where `usize`
    // holds it, declined where it would truncate (32-bit targets).
    let wide = i64::MAX;
    let expected = crate::exec::order::skip_limit_count(&Value::Int(wide)).ok();
    assert_eq!(
        bounds(None, Some(Expr::Int(wide))).map(|(_, l)| l),
        expected.map(|n| Some(PageBound::Const(n)))
    );
    // A float literal is not an integer bound at all.
    assert_eq!(bounds(None, Some(Expr::Float(1.0))), None);
}
