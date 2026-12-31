//! Shared test helpers for physical-operator unit tests (`tests_ordered`,
//! `tests_multiseek`).

use std::cell::RefCell;
use std::collections::BTreeMap;

use relate_core::{Result, Value};
use relate_front::parse_and_lower;
use relate_planner::{plan_with_tokens, LogicalPlan, NoPatternStats};

use super::plan::PhysicalOp;
use super::{try_compile_physical, PhysicalPlan};
use crate::exec::test_support::ClauseRecords;
use crate::exec::{execute_read_at, ExecRequest, QueryResult, ReadAdmission};
use crate::graph::Graph;
use crate::metrics::ClauseMetricsRecord;

/// The statement planned the way the engine plans it: names resolved to the
/// store's tokens, so a key the store never interned is `Token::Absent`.
pub(super) fn plan_query(g: &Graph, cypher: &str) -> LogicalPlan {
    let q = parse_and_lower(cypher).expect("parse and lower");
    plan_with_tokens(q, &mut |_| false, &NoPatternStats, g).expect("plan")
}

pub(super) fn compile(g: &Graph, q: &str) -> Option<PhysicalPlan> {
    try_compile_physical(&plan_query(g, q), g, &g.schema_snapshot())
}

/// One run of `q` at snapshot `ts`: the physical plan when `physical`, else
/// the interpreter. The metrics are the clause records of the run.
pub(super) fn run_at(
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
    let sink = ClauseRecords(RefCell::new(Vec::new()));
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
    (res, sink.0.into_inner())
}

pub(super) fn run_both(g: &Graph, q: &str, params: &BTreeMap<String, Value>) -> Vec<Vec<Value>> {
    let pin = g.pin_now().unwrap();
    let (on, _) = run_at(g, pin.ts(), q, params, true);
    let (off, _) = run_at(g, pin.ts(), q, params, false);
    let (on, off) = (on.expect("physical"), off.expect("interpreter"));
    assert_eq!(on.columns, off.columns, "{q}");
    assert_eq!(on.rows, off.rows, "{q}");
    on.rows
}

/// Recursive predicate over every [`PhysicalOp`] node in a physical plan tree.
pub(super) fn any_op(op: &PhysicalOp, pred: &impl Fn(&PhysicalOp) -> bool) -> bool {
    if pred(op) {
        return true;
    }
    match op {
        PhysicalOp::NodeScan { .. }
        | PhysicalOp::NodeIndexSeek { .. }
        | PhysicalOp::NodeIndexMultiSeek { .. }
        | PhysicalOp::OrderedIndexScan { .. }
        | PhysicalOp::IndexFolds { .. }
        | PhysicalOp::IndexGroupCount { .. }
        | PhysicalOp::ConstantProject { .. } => false,
        PhysicalOp::Filter { input, .. }
        | PhysicalOp::FilterExpr { input, .. }
        | PhysicalOp::Project { input, .. }
        | PhysicalOp::Limit { input, .. }
        | PhysicalOp::SlotLimit { input, .. }
        | PhysicalOp::TopK { input, .. }
        | PhysicalOp::Aggregate { input, .. }
        | PhysicalOp::GroupCount { input, .. } => any_op(input, pred),
        PhysicalOp::Concat { arms } => arms.iter().any(|a| any_op(a, pred)),
        PhysicalOp::ChooseAccess {
            preferred,
            fallback,
        } => any_op(preferred, pred) || any_op(fallback, pred),
    }
}
