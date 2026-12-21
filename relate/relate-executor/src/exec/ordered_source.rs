//! The ordered index arm of the start-node candidate funnel (ADR-0853): a
//! range index's postings walked in key order, so an `ORDER BY n.p … LIMIT`
//! window can stop reading once it is full.

use std::collections::BTreeMap;

use relate_core::{NodeId, Result, Value};
use relate_ir::{
    rejects_null_property, where_cannot_fail_over_vars, Expr, NodePattern, PathPattern,
};
use relate_names::SmallName;

use super::expr_safety::is_bare_node_scan_of;
use super::order_basis::OrderBasis;
use super::pattern_policies::RowFold;
use super::pushdown::{flatten_and_owned, parse_property_bound, BoundSide};
use crate::graph::{Extremum, NearestWalk, OrderedPostedWalk, OrderedWalkStart};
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

/// Where the start-node loop's candidates come from (ADR-0853): an id list
/// the clause's own funnel produced, a range index read in key order, or an
/// id-ordered chunked node walk.
pub(crate) enum StartSource {
    Ids(Vec<NodeId>),
    Walk(OrderedPostedWalk),
    NodeIdWalk(NodeIdWalk),
    /// A POINT index's nearest points in exact distance order, one tie
    /// group per chunk (REL8-3564).
    Nearest(NearestWalk),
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
            StartSource::Nearest(walk) => {
                graph.cancel_tick()?;
                Ok(graph
                    .base()
                    .next_nearest_chunk(walk)?
                    .map(|chunk| chunk.ids))
            }
        }
    }

    /// Whether a full window may stop once a chunk is done: the chunks of a
    /// range walk, and of a nearest walk still in index order, each end at
    /// a bucket boundary no later candidate can tie or beat.
    pub(crate) fn stops_at_chunk(&self) -> bool {
        match self {
            StartSource::Walk(_) => true,
            StartSource::Nearest(walk) => walk.is_ordered(),
            StartSource::Ids(_) | StartSource::NodeIdWalk(_) => false,
        }
    }
}

/// The nearest walk that serves `np` in `basis` order, when every fact the
/// arm needs holds — `None` leaves the clause running exactly as before.
pub(crate) fn nearest_arm(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    params: &BTreeMap<String, Value>,
    basis: &OrderBasis,
) -> Option<NearestWalk> {
    // The epoch first: a write that starts after this read moves it, one
    // that started before is in the window the exactness check refuses.
    let epoch = graph.base().write_epoch_snapshot();
    let target = nearest_target(graph, np, row, params, basis)?;
    graph
        .base()
        .nearest_walk(target.pair, &target.origin, graph.snapshot_ts(), epoch)
}

/// Whether [`nearest_arm`] would serve (no walk built): the whole
/// eligibility question, so the claim and the arm cannot drift.
fn serves_nearest(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    params: &BTreeMap<String, Value>,
    basis: &OrderBasis,
) -> bool {
    nearest_target(graph, np, row, params, basis).is_some()
}

struct NearestTarget {
    pair: (relate_names::LabelId, relate_names::PropKeyId),
    origin: relate_core::PointValue,
}

/// The shared eligibility of the nearest arm: one bare labelled node scan,
/// a view that mirrors the base exactly, a finite Cartesian-2D origin, and
/// a POINT index that posts one keyed point per node of the label.
fn nearest_target(
    graph: &ExecGraph<'_>,
    np: &NodePattern,
    row: &Row,
    params: &BTreeMap<String, Value>,
    basis: &OrderBasis,
) -> Option<NearestTarget> {
    let OrderBasis::Nearest { var, key, origin } = basis else {
        return None;
    };
    // An inline `WHERE` is a residual filter like a clause `WHERE`: the
    // window counts only rows that pass it, so it never touches the order.
    let ([(label, _)], true, None) = (
        np.labels.as_slice(),
        np.labels_serve_by_name(),
        np.properties.as_ref(),
    ) else {
        return None;
    };
    if np.variable.as_ref() != Some(var) || row.get_name(var).is_some() {
        return None;
    }
    if !graph.sees_exact_base_stats() {
        return None;
    }
    let Some(Value::Point(origin)) = crate::eval::eval_bound(origin, graph, row, params) else {
        return None;
    };
    if origin.srid != crate::spatial::SRID_CARTESIAN_2D
        || origin.z.is_some()
        || !(origin.x.is_finite() && origin.y.is_finite())
    {
        return None;
    }
    label.with_str(|label| {
        let lid = graph.base().interned_label_id(label)?;
        let expected = graph.exact_live_label_count(lid)?;
        let pair = key.with_str(|key| graph.base().nearest_pair(label, key, expected))?;
        Some(NearestTarget {
            pair,
            origin: *origin,
        })
    })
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
        OrderBasis::Property { .. } => {
            let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
            serves_ordered(graph, node, row, &conjuncts, &basis)
        }
        OrderBasis::Nearest { .. } => serves_nearest(graph, node, row, params, &basis),
    }
}
