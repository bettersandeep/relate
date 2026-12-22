//! The ordered index arms of the start-node candidate funnel (ADR-0853,
//! ADR-0991): a range index's postings walked in key order, or a POINT
//! index's tree walked in distance order, so an `ORDER BY … LIMIT` window
//! can stop reading once it is full.

use std::collections::BTreeMap;

use relate_core::{NodeId, Result, Value};
use relate_ir::{
    rejects_null_property, where_cannot_fail_over_vars, Expr, NodePattern, PathPattern,
};
use relate_names::{LabelId, PropKeyId, SmallName};

use super::expr_safety::is_bare_node_scan_of;
use super::order::resolve_page_bounds;
use super::order_basis::OrderBasis;
use super::pattern_policies::RowFold;
use super::pushdown::{flatten_and_owned, parse_property_bound, BoundSide, Residual};
use crate::graph::NEAREST_MAX_K;
use crate::graph::{Extremum, OrderedPostedWalk, OrderedWalkStart};
use crate::overlay::ExecGraph;
use crate::row::Row;

#[path = "ordered_id_walk.rs"]
mod id_walk;

pub(crate) use id_walk::{ordered_node_id_arm, NodeIdWalk};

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
    with_ordered_target(graph, np, row, conjuncts, basis, |label, key, direction| {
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
    })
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
    basis: &OrderBasis,
) -> bool {
    with_ordered_target(graph, np, row, conjuncts, basis, |label, key, _| {
        graph.base().ordered_posted_pair(label, key)
    })
    .is_some()
}

fn with_ordered_target<R>(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    conjuncts: &[Expr],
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
    let ([(label, _)], true, None, None) = (
        np.labels.as_slice(),
        np.labels_serve_by_name(),
        np.properties.as_ref(),
        np.where_clause.as_ref(),
    ) else {
        return None;
    };
    if np.variable.as_ref() != Some(var) || row.get_name(var).is_some() {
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
    label.with_str(|label| key.with_str(|key| serve(label, key, *direction)))
}

fn nearest_target(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    basis: &OrderBasis,
) -> Option<(LabelId, PropKeyId)> {
    let OrderBasis::Nearest { var, key, .. } = basis else {
        return None;
    };
    if np.labels.len() != 1
        || np.where_clause.is_some()
        || !id_walk::id_walk_eligible(graph, np, row, var)
    {
        return None;
    }
    let lid = graph.base().smallest_interned_pattern_bucket(&np.labels)?;
    let kid = key.with_str(|name| graph.base().nearest_point_pair(lid, name))?;
    Some((lid, kid))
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
    let k = nearest_page(graph, params, basis)?;
    let epoch = graph.base().write_epoch_snapshot();
    let (lid, kid) = nearest_target(graph, np, row, basis)?;
    let Value::Point(origin) = crate::eval::eval_bound(origin, graph, row, params)? else {
        return None;
    };
    let ids = graph
        .base()
        .nearest_point_ids(lid, kid, graph.snapshot_ts(), &origin, k, epoch)?;
    graph.exact_degree_still_valid(epoch).then_some(ids)
}

thread_local! {
    static TEST_NULLABLE_FIRST_PAGE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// The diagnostic switch `RELATE_NULLABLE_FIRST_PAGE`: `off`, `0`, `false` or `no`
/// disables serving nullable ascending first pages from range index buckets (ADR-1020).
pub(crate) fn nullable_first_page_enabled() -> bool {
    if let Some(forced) = TEST_NULLABLE_FIRST_PAGE.with(|c| c.get()) {
        return forced;
    }
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        !std::env::var("RELATE_NULLABLE_FIRST_PAGE")
            .ok()
            .is_some_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "off" | "0" | "false" | "no"
                )
            })
    })
}

pub fn with_nullable_first_page_disabled<R>(f: impl FnOnce() -> R) -> R {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_NULLABLE_FIRST_PAGE.with(|c| c.set(self.0));
        }
    }
    let prev = TEST_NULLABLE_FIRST_PAGE.with(|c| c.replace(Some(false)));
    let _guard = Reset(prev);
    f()
}

pub fn with_nullable_first_page_enabled<R>(f: impl FnOnce() -> R) -> R {
    struct Reset(Option<bool>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_NULLABLE_FIRST_PAGE.with(|c| c.set(self.0));
        }
    }
    let prev = TEST_NULLABLE_FIRST_PAGE.with(|c| c.replace(Some(true)));
    let _guard = Reset(prev);
    f()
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
    if !nullable_first_page_enabled() {
        return Ok(None);
    }
    let OrderBasis::Property {
        var,
        key,
        direction: Extremum::Min,
        first_page: Some(limit),
    } = basis
    else {
        return Ok(None);
    };
    let [(label, _)] = np.labels.as_slice() else {
        return Ok(None);
    };
    let Some(n) = resolve_page_bounds(graph, params, None, Some(limit))
        .ok()
        .and_then(|p| p.window())
        .filter(|n| n.get() <= 256)
    else {
        return Ok(None);
    };
    if np.force_scan
        || np.where_clause.is_some()
        || graph.has_property_defaults()
        || !id_walk::id_walk_eligible(graph, np, row, var)
    {
        return Ok(None);
    }
    let epoch = graph.base().write_epoch_snapshot();
    let Some(mut walk) = label.with_str(|label| {
        key.with_str(|key| {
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
    let mut ids = Vec::with_capacity(n.get());
    while ids.len() < n.get() {
        graph.cancel_tick()?;
        let Some(bucket) = graph.base().next_ordered_bucket_at(&mut walk).into_next()? else {
            return Ok(None);
        };
        let need = n.get() - ids.len();
        let take = bucket.len().min(need);
        ids.extend_from_slice(&bucket[..take]);
        crate::ctx::count_node_reads(take as u64);
    }
    Ok(graph.exact_degree_still_valid(epoch).then_some(ids))
}

fn serves_nullable_first_page(
    graph: &ExecGraph<'_>,
    node: &NodePattern,
    row: &Row,
    where_clause: Option<&Expr>,
    params: &BTreeMap<String, Value>,
    basis: &OrderBasis,
) -> bool {
    if !nullable_first_page_enabled() || where_clause.is_some() || node.where_clause.is_some() {
        return false;
    }
    let OrderBasis::Property {
        var,
        key,
        direction: Extremum::Min,
        first_page: Some(limit),
    } = basis
    else {
        return false;
    };
    let [(label, _)] = node.labels.as_slice() else {
        return false;
    };
    let Some(_n) = resolve_page_bounds(graph, params, None, Some(limit))
        .ok()
        .and_then(|p| p.window())
        .filter(|n| n.get() <= 256)
    else {
        return false;
    };
    !node.force_scan
        && !graph.has_property_defaults()
        && id_walk::id_walk_eligible(graph, node, row, var)
        && label.with_str(|label| {
            key.with_str(|key| graph.base().ordered_posted_pair(label, key).is_some())
        })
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
        if let Some(ids) = nullable_prefix(params, graph, np, row, basis)? {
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
    if !is_bare_node_scan_of(patterns, where_clause, basis.var(), params) {
        return false;
    }
    match basis {
        OrderBasis::Id {
            direction: Extremum::Min,
            extra_vars,
            ..
        } => extra_vars.is_empty(),
        OrderBasis::Id {
            var,
            direction: Extremum::Max,
            extra_vars,
        } => extra_vars.is_empty() && id_walk::id_walk_eligible(graph, node, row, &var),
        OrderBasis::Nearest { .. } => {
            where_clause.is_none()
                && nearest_page(graph, params, &basis).is_some()
                && nearest_target(graph, node, row, &basis).is_some()
        }
        OrderBasis::Property { .. } => {
            let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
            serves_nullable_first_page(graph, node, row, where_clause, params, &basis)
                || serves_ordered(graph, node, row, &conjuncts, &basis)
        }
    }
}
