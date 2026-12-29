//! Single-hop relationship id-ordered and id-range scan (REL8-3014).
//!
//! Serves single-hop classic patterns `(a)-[r[:T]]->(b)` (and incoming /
//! undirected spellings) inside the walker (`exec/expand.rs`) directly from
//! the relationship `IdVec` in ascending or descending `RelId` order when
//! either:
//! - an `OrderBasis::Id` window orders by `id(r) [ASC|DESC]` (stopping as soon
//!   as the window saturates, with an O(1) exactness-window `SKIP` jump when
//!   unfiltered and dense), or
//! - an `id(r)` range predicate (`id(r) > $a`, etc.) narrows the scan on an
//!   unlabeled, unindexed endpoint shape.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use relate_core::{Result, Value};
use relate_ir::{
    where_cannot_fail_over_vars, Direction, Expr, NodePattern, PathPattern, RelPattern,
};
use relate_names::{RelTypeId, SmallName};

use crate::ctx::ExecCtx;
use crate::graph::{Extremum, NodeScanRange};
use crate::overlay::ExecGraph;
use crate::pattern_walk::{
    bind_node_stub, bind_rel_stub, extract_id_bounds, pattern_node_ok, rel_edge_ok,
    static_rel_type_ok, IdBounds, RelFilter, RelHop, UsedRels,
};
use crate::row::Row;

use super::completion::conjuncts_hold_at;
use super::fold::RowFold;
use super::order_basis::OrderBasis;
use super::profiling::count_hop_expands;
use super::pushdown::{flatten_and_owned, ready_conjuncts, Residual};
use super::rider::BindingSink;

/// Bounded chunk size for streaming relationship-id scans (keeps `LIMIT 10`
/// reads to a tiny fixed slice instead of scanning a 1k block).
const REL_ID_SCAN_CHUNK: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelIdScanMode {
    OrderedUnfiltered {
        direction: Extremum,
    },
    Ordered {
        direction: Extremum,
        bounds: Option<IdBounds>,
    },
    IdRange(IdBounds),
}

impl RelIdScanMode {
    fn is_ordered(self) -> bool {
        matches!(self, Self::OrderedUnfiltered { .. } | Self::Ordered { .. })
    }

    fn descending(self) -> bool {
        matches!(
            self,
            Self::OrderedUnfiltered {
                direction: Extremum::Max
            } | Self::Ordered {
                direction: Extremum::Max,
                ..
            }
        )
    }

    fn bounds(self) -> Option<IdBounds> {
        match self {
            Self::OrderedUnfiltered { .. } => None,
            Self::Ordered { bounds, .. } => bounds,
            Self::IdRange(bounds) => Some(bounds),
        }
    }

    fn allows_dense_skip(self) -> bool {
        matches!(self, Self::OrderedUnfiltered { .. })
    }

    fn scan_range(self, span: usize) -> NodeScanRange {
        match self.bounds() {
            Some(b) => b.to_scan_range(span),
            None => NodeScanRange {
                start: 0,
                end: span,
                include_overflow: true,
            },
        }
    }
}

struct RelIdScanPlan<'a> {
    left_np: &'a NodePattern,
    right_np: &'a NodePattern,
    rp: &'a RelPattern,
    rel_filter: &'a RelFilter,
    mode: RelIdScanMode,
    single_type_id: Option<RelTypeId>,
}

/// Whether `match_clause` should leave this clause to the walker so
/// [`try_walk_rel_id_scan`] serves it instead of a finished-container rung.
pub(crate) fn claims_clause(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    optional: bool,
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    params: &BTreeMap<String, Value>,
    fold: Option<&dyn RowFold>,
) -> bool {
    let ([row], false, [path]) = (rows, optional, patterns) else {
        return false;
    };
    let ([_, _], [rp]) = (path.nodes.as_slice(), path.rels.as_slice()) else {
        return false;
    };
    let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
    let rel_filter = RelFilter::resolve(graph, rp);
    resolve_plan(graph, path, &rel_filter, row, &conjuncts, params, fold).is_some()
}

/// Try to serve a single-hop relationship walk directly from the relationship
/// `IdVec` into the walker's [`BindingSink`]. Returns `Ok(false)` when the
/// pattern declines (falling through to the normal node-start walker).
pub(crate) fn try_walk_rel_id_scan(
    ctx: ExecCtx<'_>,
    path: &PathPattern,
    rel_filters: &[RelFilter],
    residual: &Residual<'_>,
    row: &Row,
    used: &UsedRels,
    sink: &mut dyn BindingSink,
) -> Result<bool> {
    let [rel_filter] = rel_filters else {
        return Ok(false);
    };
    let caps = sink.scan_caps();
    let Some(plan) = resolve_plan(
        ctx.graph,
        path,
        rel_filter,
        row,
        residual.conjuncts,
        ctx.params,
        caps.fold,
    ) else {
        return Ok(false);
    };
    stream_plan(ctx, &plan, residual, row, used, sink)?;
    Ok(true)
}

fn resolve_plan<'a>(
    graph: &ExecGraph<'_>,
    path: &'a PathPattern,
    rel_filter: &'a RelFilter,
    row: &Row,
    conjuncts: &[Expr],
    params: &BTreeMap<String, Value>,
    fold: Option<&dyn RowFold>,
) -> Option<RelIdScanPlan<'a>> {
    let ([left_np, right_np], [rp]) = (path.nodes.as_slice(), path.rels.as_slice()) else {
        return None;
    };
    if path.has_path_name()
        || path.has_path_level_gpm()
        || !rp.is_single_fixed_hop()
        || left_np.where_clause.is_some()
        || rp.where_clause.is_some()
        || right_np.where_clause.is_some()
    {
        return None;
    }
    let rvar = rp.variable.as_ref()?;
    let any_bound = [
        Some(rvar),
        left_np.variable.as_ref(),
        right_np.variable.as_ref(),
    ]
    .into_iter()
    .flatten()
    .any(|v| row.get_name(v).is_some());
    if any_bound {
        return None;
    }

    let ordered_dir = graph
        .sees_exact_base_stats()
        .then(|| {
            fold.and_then(|f| match f.window_basis()? {
                OrderBasis::Id {
                    var,
                    direction,
                    extra_vars,
                } if &var == rvar => {
                    let extra_ok = extra_vars.iter().all(|v| {
                        left_np.variable.as_ref() == Some(v)
                            || right_np.variable.as_ref() == Some(v)
                    });
                    extra_ok.then_some(direction)
                }
                _ => None,
            })
        })
        .flatten();
    let bounds = extract_id_bounds(
        rvar,
        conjuncts,
        None,
        graph,
        row,
        params,
        ordered_dir.is_some(),
    );

    let mode = if let Some(direction) = ordered_dir {
        let own_vars: Vec<&SmallName> = [
            Some(rvar),
            left_np.variable.as_ref(),
            right_np.variable.as_ref(),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !conjuncts
            .iter()
            .all(|p| where_cannot_fail_over_vars(p, &own_vars, params))
        {
            return None;
        }
        let purely_unfiltered = bounds.is_none()
            && conjuncts.is_empty()
            && rp.types.is_empty()
            && rp.type_expr.is_none()
            && rp.properties.is_none()
            && rp.direction != Direction::Both
            && left_np.is_unconstrained()
            && right_np.is_unconstrained()
            && left_np
                .variable
                .as_ref()
                .zip(right_np.variable.as_ref())
                .is_none_or(|(l, r)| l != r);
        if purely_unfiltered {
            RelIdScanMode::OrderedUnfiltered { direction }
        } else {
            RelIdScanMode::Ordered { direction, bounds }
        }
    } else {
        let bounds = bounds.filter(|_| !left_np.declares_shape() && !right_np.declares_shape())?;
        RelIdScanMode::IdRange(bounds)
    };

    let single_type_id = match &rel_filter.types {
        crate::store::RelTypes::Only(ts) if ts.len() == 1 && rp.type_expr.is_none() => ts[0].id,
        _ => None,
    };

    Some(RelIdScanPlan {
        left_np,
        right_np,
        rp,
        rel_filter,
        mode,
        single_type_id,
    })
}

fn stream_plan(
    ctx: ExecCtx<'_>,
    plan: &RelIdScanPlan<'_>,
    residual: &Residual<'_>,
    row: &Row,
    used: &UsedRels,
    sink: &mut dyn BindingSink,
) -> Result<()> {
    let graph = ctx.graph;
    let params = ctx.params;
    let span = graph.base().rel_scan_span();
    let mode = plan.mode;
    let descending = mode.descending();
    let ordered = mode.is_ordered();
    let bounds = mode.bounds();
    let mut range = mode.scan_range(span);
    if mode.allows_dense_skip() && used.len() == 0 {
        if let Some(dense_span) = graph.exact_dense_rel_span() {
            let jumped = sink.scan_caps().claim_dense_skip(dense_span);
            range.skip_leading(jumped, descending);
        }
    }

    let ready = {
        let mut probe_row = row.clone();
        for var in [
            plan.left_np.variable.as_ref(),
            plan.rp.variable.as_ref(),
            plan.right_np.variable.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            probe_row.insert(var.to_string(), Value::Null);
        }
        ready_conjuncts(residual, &probe_row, None, &[])
    };

    let left_same_as_right = plan
        .left_np
        .variable
        .as_ref()
        .zip(plan.right_np.variable.as_ref())
        .is_some_and(|(l, r)| l == r);
    let hop = RelHop {
        pattern: plan.rp,
        filter: plan.rel_filter,
    };

    graph.for_each_rel_chunk_in_range(
        range,
        REL_ID_SCAN_CHUNK,
        plan.single_type_id,
        descending,
        |chunk| {
            for &rid in chunk {
                graph.cancel_tick()?;
                if sink.halted() || (ordered && sink.scan_caps().order_saturated()) {
                    return Ok(ControlFlow::Break(()));
                }
                if bounds.is_some_and(|b| !b.contains(rid)) || used.contains(rid) {
                    continue;
                }
                if plan.single_type_id.is_none()
                    && !static_rel_type_ok(graph, rid, &plan.rel_filter.types)
                {
                    continue;
                }
                if !rel_edge_ok(graph, rid, hop, row, params)? {
                    continue;
                }
                let Some(rel) = graph.rel_stub(rid) else {
                    continue;
                };
                count_hop_expands(1);
                let pairs: &[(relate_core::NodeId, relate_core::NodeId)] = match plan.rp.direction {
                    Direction::Outgoing => &[(rel.start, rel.end)],
                    Direction::Incoming => &[(rel.end, rel.start)],
                    Direction::Both if rel.start != rel.end => {
                        &[(rel.start, rel.end), (rel.end, rel.start)]
                    }
                    Direction::Both => &[(rel.start, rel.end)],
                };
                for &(left_id, right_id) in pairs {
                    if left_same_as_right && left_id != right_id {
                        continue;
                    }
                    if !pattern_node_ok(graph, left_id, plan.left_np, row, params)?
                        || !pattern_node_ok(graph, right_id, plan.right_np, row, params)?
                    {
                        continue;
                    }
                    let mut row2 = row.clone();
                    if let Some(var) = plan.left_np.variable.as_ref() {
                        row2.insert(var.to_string(), bind_node_stub(graph, left_id));
                    }
                    if let Some(var) = plan.rp.variable.as_ref() {
                        row2.insert(var.to_string(), bind_rel_stub(graph, rid));
                    }
                    if let Some(var) = plan.right_np.variable.as_ref() {
                        row2.insert(var.to_string(), bind_node_stub(graph, right_id));
                    }
                    if !conjuncts_hold_at(graph, &row2, &ready, params, residual.completion())? {
                        continue;
                    }
                    let mut used2 = used.clone();
                    used2.insert(rid);
                    sink.offer(graph, row2, &used2)?;
                    if sink.halted() || (ordered && sink.scan_caps().order_saturated()) {
                        return Ok(ControlFlow::Break(()));
                    }
                }
            }
            Ok(ControlFlow::Continue(()))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::RelIdScanMode;
    use crate::graph::Extremum;
    use crate::pattern_walk::IdBounds;

    #[test]
    fn rel_id_scan_mode_enforces_variant_invariants() {
        let unfiltered_asc = RelIdScanMode::OrderedUnfiltered {
            direction: Extremum::Min,
        };
        assert!(unfiltered_asc.is_ordered());
        assert!(!unfiltered_asc.descending());
        assert!(unfiltered_asc.bounds().is_none());
        assert!(unfiltered_asc.allows_dense_skip());
        assert_eq!(unfiltered_asc.scan_range(10).end, 10);

        let unfiltered_desc = RelIdScanMode::OrderedUnfiltered {
            direction: Extremum::Max,
        };
        assert!(unfiltered_desc.is_ordered());
        assert!(unfiltered_desc.descending());
        assert!(unfiltered_desc.allows_dense_skip());

        let bounds = IdBounds::default();
        let ordered = RelIdScanMode::Ordered {
            direction: Extremum::Max,
            bounds: Some(bounds),
        };
        assert!(ordered.is_ordered());
        assert!(ordered.descending());
        assert!(ordered.bounds().is_some());
        assert!(!ordered.allows_dense_skip());

        let range = RelIdScanMode::IdRange(bounds);
        assert!(!range.is_ordered());
        assert!(!range.descending());
        assert!(range.bounds().is_some());
        assert!(!range.allows_dense_skip());
    }
}
