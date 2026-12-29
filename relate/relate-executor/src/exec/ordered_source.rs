//! The ordered index arms of the start-node candidate funnel (ADR-0853,
//! ADR-0991): a range index's postings walked in key order, or a POINT
//! index's tree walked in distance order, so an `ORDER BY … LIMIT` window
//! can stop reading once it is full.

use std::collections::BTreeMap;

use relate_core::{NodeId, Result, Value};
use relate_ir::{
    is_key, rejects_null_property, where_cannot_fail_over_vars, BinaryOp, Expr, NodePattern,
    PathPattern,
};
use relate_names::{LabelId, NamedToken, PropKeyId, SmallName};

use super::expr_safety::is_bare_node_scan_of;
use super::fold::RowFold;
use super::order::resolve_page_bounds;
use super::order_basis::OrderBasis;
use super::pushdown::{flatten_and_owned, parse_property_bound, BoundSide, Residual};
use crate::graph::NEAREST_MAX_K;
use crate::graph::{Extremum, OrderedPostedWalk, OrderedWalkStart};
use crate::overlay::ExecGraph;
use crate::row::Row;

#[path = "ordered_id_walk.rs"]
mod id_walk;

pub(crate) use id_walk::{ordered_node_id_arm, NodeIdWalk};

const SMALL_IN_LIST_CROSSOVER: usize = 32;

fn is_small_range_in_list(expr: &Expr, params: &BTreeMap<String, Value>) -> bool {
    match expr {
        Expr::List(xs) => {
            xs.len() <= SMALL_IN_LIST_CROSSOVER
                && xs
                    .iter()
                    .all(|v| matches!(v, Expr::Int(_) | Expr::String(_)))
        }
        Expr::Parameter(name) => match params.get(name) {
            Some(Value::List(xs)) => {
                xs.len() <= SMALL_IN_LIST_CROSSOVER
                    && xs
                        .iter()
                        .all(|v| matches!(v, Value::Int(_) | Value::String(_)))
            }
            _ => false,
        },
        Expr::RuntimeValue(Value::List(xs)) => {
            xs.len() <= SMALL_IN_LIST_CROSSOVER
                && xs
                    .iter()
                    .all(|v| matches!(v, Value::Int(_) | Value::String(_)))
        }
        _ => false,
    }
}

/// True when an ordered walk (`OrderBasis::Property` or `OrderBasis::Id`)
/// should decline in favor of a selective seek whose bounded candidate count
/// fits within `cap`. Overlay safety and index eligibility live in
/// [`Seek::cardinality_capped`] / [`ExecGraph`], and label names are
/// materialized lazily only when a property seek is actually inspected.
pub(super) fn ordered_walk_declines_to_seek(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    conjuncts: &[Expr],
    params: &BTreeMap<String, Value>,
    basis: &OrderBasis,
    cap: usize,
) -> bool {
    let var = basis.var();
    let basis_key = basis_property_key(basis);
    let mut all: Vec<&Expr> = Vec::with_capacity(conjuncts.len() + 1);
    for c in conjuncts {
        super::pushdown::and_conjuncts(c, &mut all);
    }
    if let Some(w) = np.where_clause.as_ref() {
        super::pushdown::and_conjuncts(w, &mut all);
    }
    let prop_labels_allowed = !np.force_scan && !graph.has_property_defaults();
    let labels: std::cell::OnceCell<Vec<String>> = std::cell::OnceCell::new();
    let get_labels = || -> &[String] {
        if !prop_labels_allowed {
            return &[];
        }
        labels.get_or_init(|| {
            np.labels
                .iter()
                .map(|(l, _)| l.with_str(str::to_owned))
                .collect()
        })
    };
    all.into_iter().any(|expr| {
        if let Some(key) = basis_key {
            let Expr::Binary {
                op: BinaryOp::In,
                left,
                right,
            } = expr
            else {
                return false;
            };
            if !is_key(left, var, key) || !is_small_range_in_list(right, params) {
                return false;
            }
        }
        let Some(seek) = crate::pattern_walk::leaf_seek(var, expr, graph, row, params) else {
            return false;
        };
        if basis_key.is_some() && !matches!(seek, crate::pattern_walk::Seek::Range(..)) {
            return false;
        }
        seek.cardinality_capped(graph, get_labels(), cap).is_some()
    })
}

/// The walk that serves `np` in `basis` order, when every fact the arm needs
/// holds — and `None` for a clause that runs exactly as before.
pub(crate) fn ordered_arm(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    conjuncts: &[Expr],
    params: &BTreeMap<String, Value>,
    basis: &OrderBasis,
) -> Option<OrderedPostedWalk> {
    with_ordered_target(
        graph,
        np,
        row,
        conjuncts,
        params,
        basis,
        |label, key, direction| {
            let start = ordered_property_cursor(
                basis.var(),
                basis_property_key(basis)?,
                direction,
                conjuncts,
                params,
            );
            graph
                .base()
                .ordered_posted_walk_from(label, key, direction, graph.snapshot_ts(), start)
        },
    )
}

fn basis_property_key(basis: &OrderBasis) -> Option<&SmallName> {
    match basis {
        OrderBasis::Property { key, .. } => Some(key),
        OrderBasis::Id { .. } | OrderBasis::Nearest { .. } => None,
    }
}

fn ordered_property_cursor(
    var: &SmallName,
    key: &SmallName,
    direction: Extremum,
    conjuncts: &[Expr],
    params: &BTreeMap<String, Value>,
) -> OrderedWalkStart {
    if !conjuncts
        .iter()
        .all(|c| where_cannot_fail_over_vars(c, &[var], params))
    {
        return OrderedWalkStart::Open;
    }
    let mut best = OrderedWalkStart::Open;
    for conjunct in conjuncts {
        let Some((side, candidate)) = parse_property_bound(conjunct, var, key, params) else {
            continue;
        };
        let applies = matches!(
            (direction, side),
            (_, BoundSide::Both)
                | (Extremum::Min, BoundSide::Lower)
                | (Extremum::Max, BoundSide::Upper)
        );
        if !applies {
            continue;
        }
        let Some(merged) = best.tighter(candidate, direction) else {
            return OrderedWalkStart::Open;
        };
        best = merged;
    }
    best
}

fn serves_ordered(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    conjuncts: &[Expr],
    params: &BTreeMap<String, Value>,
    basis: &OrderBasis,
) -> bool {
    with_ordered_target(graph, np, row, conjuncts, params, basis, |label, key, _| {
        graph.base().ordered_posted_pair(label, key)
    })
    .is_some()
}

/// Normalize a single folded property equality (`node.properties = {k: expr}`
/// matching `key`) into an explicit `var.k = expr` conjunct and a node with
/// both `properties` and `prop_keys` cleared together. Returns `None` when
/// `node.properties` holds an unrelated or multi-entry map.
pub(super) fn restore_folded_equality<'a>(
    node: &'a NodePattern,
    var: &SmallName,
    key: &SmallName,
    conjuncts: &mut Vec<Expr>,
) -> Option<std::borrow::Cow<'a, NodePattern>> {
    if node.properties.is_none() {
        return Some(std::borrow::Cow::Borrowed(node));
    }
    let (_, prop_name, prop_expr) = node.single_label_single_prop()?;
    if !key.with_str(|k| k == prop_name) {
        return None;
    }
    conjuncts.push(Expr::Binary {
        op: BinaryOp::Eq,
        left: Box::new(Expr::property(Expr::Variable(var.clone()), key.clone())),
        right: Box::new(prop_expr.clone()),
    });
    Some(std::borrow::Cow::Owned(NodePattern {
        properties: None,
        prop_keys: Vec::new(),
        ..node.clone()
    }))
}

/// `USING SCAN` on the node pattern: every arm that serves the page from an
/// index (nearest, range, distinct key, nullable prefix) declines, so the
/// hinted clause runs the label scan. The arms are reached from different
/// entries (`ordered_start_source`, the distinct-key walk), so each consults
/// this one fact.
fn scan_hint_denies_index_arm(np: &NodePattern) -> bool {
    np.force_scan
}

pub(super) fn with_ordered_target<R>(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    conjuncts: &[Expr],
    params: &BTreeMap<String, Value>,
    basis: &OrderBasis,
    serve: impl FnOnce(&str, &str, Extremum) -> Option<R>,
) -> Option<R> {
    let OrderBasis::Property {
        var,
        key,
        direction,
        ..
    } = basis
    else {
        return None;
    };
    let ([(label, _)], true, None) = (
        np.labels.as_slice(),
        np.labels_serve_by_name(),
        np.properties.as_ref(),
    ) else {
        return None;
    };
    if scan_hint_denies_index_arm(np)
        || np.variable.as_ref() != Some(var)
        || row.get_name(var).is_some()
    {
        return None;
    }
    if !conjuncts
        .iter()
        .any(|conjunct| rejects_null_property(conjunct, var, key))
    {
        return None;
    }
    if !graph.sees_exact_base_stats() {
        return None;
    }
    label.with_str(|label| {
        if ordered_walk_declines_to_seek(
            graph,
            np,
            row,
            conjuncts,
            params,
            basis,
            SMALL_IN_LIST_CROSSOVER,
        ) {
            return None;
        }
        key.with_str(|key| serve(label, key, *direction))
    })
}

/// ADR-1010's off switch for the filtered nearest page:
/// `RELATE_POINT_FILTERED_NEAREST` set to any off spelling (`off`, `0`,
/// `false`, `no`, case-insensitive) runs the ordinary plan, through the one
/// vocabulary every on-by-default engine switch reads. A diagnostic, read
/// per admission so one session can compare both plans; it dies with the
/// arm.
fn filtered_nearest_enabled() -> bool {
    !crate::vector_config::off_spelling(
        std::env::var("RELATE_POINT_FILTERED_NEAREST")
            .ok()
            .as_deref(),
    )
}

/// Nearest can also handle a folded property map. The target checks the
/// map before claiming the walker and again when opening the source.
pub(super) fn is_window_scan_of(
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    basis: &OrderBasis,
    params: &BTreeMap<String, Value>,
) -> bool {
    let OrderBasis::Nearest { var, .. } = basis else {
        return is_bare_node_scan_of(patterns, where_clause, basis.var(), params);
    };
    let [path] = patterns else {
        return false;
    };
    where_clause.is_none()
        && super::one_path::single_node_classic_shape(path)
            .is_some_and(|node| node.variable.as_ref() == Some(var) && node.where_clause.is_none())
}

struct NearestFilter {
    key: NamedToken<PropKeyId>,
    want: Value,
    budget: usize,
}

struct NearestTarget {
    lid: LabelId,
    kid: PropKeyId,
    k: usize,
    filter: Option<NearestFilter>,
}

fn nearest_target(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    params: &BTreeMap<String, Value>,
    basis: &OrderBasis,
) -> Option<NearestTarget> {
    let OrderBasis::Nearest { var, key, .. } = basis else {
        return None;
    };
    if np.labels.len() != 1
        || scan_hint_denies_index_arm(np)
        || np.where_clause.is_some()
        || !id_walk::unbound_scan_eligible(graph, np, row, var)
    {
        return None;
    }
    let k = nearest_page(graph, params, basis)?;
    let filter = if np.properties.is_some() {
        if !filtered_nearest_enabled() {
            return None;
        }
        // The planner folds WHERE n.flag = true into this same map.
        let (label, name, expr) = np.single_label_single_prop()?;
        let want @ Value::Bool(_) = expr.seek_value(params)? else {
            return None;
        };
        Some((label, name, want))
    } else {
        None
    };
    let lid = graph.base().smallest_interned_pattern_bucket(&np.labels)?;
    let kid = key.with_str(|name| graph.base().nearest_point_pair(lid, name))?;
    let filter = if let Some((label, name, want)) = filter {
        // Prefer a small equality seek. The estimate only prices the walk;
        // it never establishes that enough matching points exist.
        let count = label.with_str(|label| graph.equality_bucket_len(label, name, &want));
        let budget = (count / 2).min(512);
        if 4 * k > budget {
            return None;
        }
        Some(NearestFilter {
            key: relate_ir::pattern_prop_key(&np.prop_keys, name),
            want,
            budget,
        })
    } else {
        None
    };
    Some(NearestTarget {
        lid,
        kid,
        k,
        filter,
    })
}

/// The rows a nearest page needs from the walk (`skip + limit`), resolved
/// through the clause's one page-bound spelling; `None` for a page the walk
/// does not serve (an unresolvable or empty page, or past the walk's bound).
fn nearest_page(
    graph: &ExecGraph<'_>,
    params: &BTreeMap<String, Value>,
    basis: &OrderBasis,
) -> Option<usize> {
    let OrderBasis::Nearest { skip, limit, .. } = basis else {
        return None;
    };
    let bounds = resolve_page_bounds(graph, params, skip.as_deref(), Some(limit)).ok()?;
    bounds
        .window()
        .map(std::num::NonZeroUsize::get)
        .filter(|k| *k <= NEAREST_MAX_K)
}

pub(super) fn nearest_arm(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    params: &BTreeMap<String, Value>,
    basis: &OrderBasis,
) -> Option<Vec<NodeId>> {
    let OrderBasis::Nearest { origin, .. } = basis else {
        return None;
    };
    let epoch = graph.base().write_epoch_snapshot();
    let NearestTarget {
        lid,
        kid,
        k,
        filter,
    } = nearest_target(graph, np, row, params, basis)?;
    let Value::Point(origin) = crate::eval::eval_bound(origin, graph, row, params)? else {
        return None;
    };
    // Each prefix includes all ties at its outer distance. Only a full
    // filtered page proves later points (and null distances) cannot enter.
    let mut ask = if filter.is_some() { 4 * k } else { k };
    loop {
        let mut ids =
            graph
                .base()
                .nearest_point_ids(lid, kid, graph.snapshot_ts(), &origin, ask, epoch)?;
        if let Some(filter) = &filter {
            ids.retain(|&id| graph.node_prop_eq(id, &filter.key, &filter.want));
            if ids.len() < k {
                ask *= 4;
                if ask > filter.budget || !graph.exact_degree_still_valid(epoch) {
                    return None;
                }
                continue;
            }
        }
        if !graph.exact_degree_still_valid(epoch) {
            return None;
        }
        // One served page, however many prefixes it took to fill (ADR-0957).
        graph.base().record_point_read(lid, kid);
        return Some(ids);
    }
}

#[cfg(any(test, feature = "test-hooks"))]
thread_local! {
    static TEST_NULLABLE_FIRST_PAGE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// The diagnostic switch `RELATE_NULLABLE_FIRST_PAGE`: `off`, `0`, `false` or `no`
/// disables serving nullable ascending first pages from range index buckets (ADR-1020).
pub(crate) fn nullable_first_page_enabled() -> bool {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(forced) = TEST_NULLABLE_FIRST_PAGE.with(|c| c.get()) {
        return forced;
    }
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        !crate::vector_config::off_spelling(
            std::env::var("RELATE_NULLABLE_FIRST_PAGE").ok().as_deref(),
        )
    })
}

#[cfg(any(test, feature = "test-hooks"))]
fn with_nullable_first_page_override<T>(enabled: bool, f: impl FnOnce() -> T) -> T {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_NULLABLE_FIRST_PAGE.with(|c| c.set(self.0));
        }
    }
    let prev = TEST_NULLABLE_FIRST_PAGE.with(|c| c.replace(Some(enabled)));
    let _guard = Reset(prev);
    f()
}

#[cfg(any(test, feature = "test-hooks"))]
pub fn with_nullable_first_page_disabled<R>(f: impl FnOnce() -> R) -> R {
    with_nullable_first_page_override(false, f)
}

#[cfg(any(test, feature = "test-hooks"))]
pub fn with_nullable_first_page_enabled<R>(f: impl FnOnce() -> R) -> R {
    with_nullable_first_page_override(true, f)
}

struct FirstPage<'a> {
    label: &'a SmallName,
    key: &'a SmallName,
    limit: usize,
}

fn first_page_plan<'a>(
    graph: &ExecGraph<'_>,
    node: &'a NodePattern,
    row: &Row,
    where_clause: Option<&Expr>,
    params: &BTreeMap<String, Value>,
    basis: &'a OrderBasis,
) -> Option<FirstPage<'a>> {
    if !nullable_first_page_enabled() || where_clause.is_some() || node.where_clause.is_some() {
        return None;
    }
    let OrderBasis::Property {
        var,
        key,
        direction: Extremum::Min,
        first_page: Some(limit),
    } = basis
    else {
        return None;
    };
    let [(label, _)] = node.labels.as_slice() else {
        return None;
    };
    let n = resolve_page_bounds(graph, params, None, Some(limit))
        .ok()
        .and_then(|p| p.window())
        .filter(|n| n.get() <= 256)?;
    if scan_hint_denies_index_arm(node)
        || graph.has_property_defaults()
        || !id_walk::id_walk_eligible(graph, node, row, var)
    {
        return None;
    }
    let is_posted = label.with_str(|label| {
        key.with_str(|key| graph.base().ordered_posted_pair(label, key).is_some())
    });
    if !is_posted {
        return None;
    }
    Some(FirstPage {
        label,
        key,
        limit: n.get(),
    })
}

fn serves_nullable_first_page(
    graph: &ExecGraph<'_>,
    node: &NodePattern,
    row: &Row,
    where_clause: Option<&Expr>,
    params: &BTreeMap<String, Value>,
    basis: &OrderBasis,
) -> bool {
    first_page_plan(graph, node, row, where_clause, params, basis).is_some()
}

// Ascending nulls follow all posted values. Collect complete buckets
// through the cutoff before offering anything to the sink: a short
// prefix must decline so that the scan can still supply missing values.
fn nullable_prefix(
    params: &BTreeMap<String, Value>,
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    basis: &OrderBasis,
) -> Result<Option<Vec<NodeId>>> {
    let Some(plan) = first_page_plan(graph, np, row, None, params, basis) else {
        return Ok(None);
    };
    let epoch = graph.base().write_epoch_snapshot();
    let Some(mut walk) = plan.label.with_str(|label| {
        plan.key.with_str(|key| {
            graph.base().ordered_posted_walk_from(
                label,
                key,
                Extremum::Min,
                graph.snapshot_ts(),
                OrderedWalkStart::Open,
            )
        })
    }) else {
        return Ok(None);
    };
    let mut ids = Vec::with_capacity(plan.limit);
    while ids.len() < plan.limit {
        graph.cancel_tick()?;
        let need = plan.limit - ids.len();
        let Some(bucket) = graph
            .base()
            .next_ordered_bucket_capped_at(&mut walk, need)
            .into_next()?
        else {
            return Ok(None);
        };
        let take = bucket.len().min(need);
        ids.extend_from_slice(&bucket[..take]);
        crate::ctx::count_node_reads(take as u64);
    }
    Ok(graph.exact_degree_still_valid(epoch).then_some(ids))
}

/// The ordered arms of the start-node funnel, in preference order: the
/// POINT index's nearest walk, the range index's ordered property walk, the
/// id-ordered node walk. `None` when the window's basis has no arm that
/// serves this pattern, and the funnel runs as before.
pub(crate) fn ordered_start_source(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    params: &BTreeMap<String, Value>,
    residual: &Residual<'_>,
    caps: &super::rider::ScanCaps<'_>,
    window: Option<&OrderBasis>,
) -> Result<Option<StartSource>> {
    let Some(basis) = window else {
        return Ok(None);
    };
    if let OrderBasis::Nearest { .. } = basis {
        let ids = crate::ctx::phase_seek(|| Ok(nearest_arm(graph, np, row, params, basis)))?;
        return Ok(ids.map(StartSource::Ids));
    }
    if residual.conjuncts.is_empty() {
        if let Some(ids) =
            crate::ctx::phase_seek(|| nullable_prefix(params, graph, np, row, basis))?
        {
            return Ok(Some(StartSource::Ids(ids)));
        }
    }
    if let Some(walk) = ordered_arm(graph, np, row, residual.conjuncts, params, basis) {
        return Ok(Some(StartSource::Walk(walk)));
    }
    let Some((mut walk, exact_avail)) =
        ordered_node_id_arm(graph, np, row, residual.conjuncts, params, basis)
    else {
        return Ok(None);
    };
    if let Some(avail) = exact_avail {
        walk.try_skip_dense(graph, caps, avail);
    }
    Ok(Some(StartSource::NodeIdWalk(walk)))
}

/// Where the start-node loop's candidates come from (ADR-0853): an id list
/// the clause's own funnel produced, a range index read in key order, or an
/// id-ordered chunked node walk.
pub(crate) enum StartSource {
    Ids(Vec<NodeId>),
    Walk(OrderedPostedWalk),
    NodeIdWalk(NodeIdWalk),
}

impl StartSource {
    pub(crate) fn next_chunk(&mut self, graph: &ExecGraph<'_>) -> Result<Option<Vec<NodeId>>> {
        match self {
            StartSource::Ids(ids) if ids.is_empty() => Ok(None),
            StartSource::Ids(ids) => Ok(Some(std::mem::take(ids))),
            StartSource::Walk(walk) => {
                let bucket = graph.base().next_ordered_bucket_at(walk).into_next()?;
                if let Some(ids) = &bucket {
                    crate::ctx::count_node_reads(ids.len() as u64);
                }
                Ok(bucket)
            }
            StartSource::NodeIdWalk(walk) => walk.next_chunk(graph),
        }
    }
}

pub(crate) fn is_ordered_node_scan(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    optional: bool,
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    params: &BTreeMap<String, Value>,
    fold: &dyn RowFold,
) -> bool {
    let ([row], false, [path]) = (rows, optional, patterns) else {
        return false;
    };
    let (Some(node), Some(basis)) = (path.nodes.first(), fold.window_basis()) else {
        return false;
    };
    if !is_window_scan_of(patterns, where_clause, &basis, params) {
        return false;
    }
    match basis {
        OrderBasis::Id {
            direction: Extremum::Min,
            ref extra_vars,
            ..
        } => {
            let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
            extra_vars.is_empty()
                && !ordered_walk_declines_to_seek(
                    graph,
                    node,
                    row,
                    &conjuncts,
                    params,
                    &basis,
                    id_walk::ID_WALK_CHUNK,
                )
        }
        OrderBasis::Id {
            ref var,
            direction: Extremum::Max,
            ref extra_vars,
        } => {
            let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
            extra_vars.is_empty()
                && id_walk::id_walk_eligible(graph, node, row, var)
                && !ordered_walk_declines_to_seek(
                    graph,
                    node,
                    row,
                    &conjuncts,
                    params,
                    &basis,
                    id_walk::ID_WALK_CHUNK,
                )
        }
        OrderBasis::Nearest { .. } => nearest_target(graph, node, row, params, &basis).is_some(),
        OrderBasis::Property { .. } => {
            let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
            serves_nullable_first_page(graph, node, row, where_clause, params, &basis)
                || serves_ordered(graph, node, row, &conjuncts, params, &basis)
        }
    }
}

/// Whether `try_fold_morsel_agg` should yield an unfiltered single-node
/// `min(id(n))` / `max(id(n))` to the streaming `MatchFold` + `NodeIdWalk`
/// path so it stops at the first visible ID instead of scanning the label.
pub(crate) fn yields_to_node_id_extremum(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    params: &BTreeMap<String, Value>,
    items: &[relate_ir::Projection],
) -> bool {
    if where_clause.is_some() || rows.len() > 1 || !graph.sees_exact_base_stats() {
        return false;
    }
    let Some(OrderBasis::Id { var, .. }) = super::order_basis::single_id_extremum(items) else {
        return false;
    };
    if !is_bare_node_scan_of(patterns, where_clause, &var, params) {
        return false;
    }
    let node = &patterns[0].nodes[0];
    node.where_clause.is_none()
        && rows
            .first()
            .is_none_or(|row| id_walk::id_walk_eligible(graph, node, row, &var))
}
