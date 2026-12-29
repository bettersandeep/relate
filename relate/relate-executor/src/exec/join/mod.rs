//! Composable HashJoin and SemiMasker SIP operator (generalizing and subsuming hub_join).
//!
//! Two-pattern joins: side A rows are indexed into a charged hash index over one
//! or more shared node variables (`JoinKey`). A `SemiMask` SIP bitset is constructed
//! from side A's keys on the primary shared variable and pushed into side B's
//! candidate/node prefilter (`FarProbe`). Side B streams probe rows candidate-by-candidate,
//! checking relationship uniqueness and residual predicates without buffering probe rows into
//! an unbounded `Vec<Row>`.

mod build_storage;
pub(crate) mod cross;
pub(crate) mod csr_intersect;
pub(crate) mod fanout;
pub(crate) mod index;
pub(crate) mod intersect;
pub(crate) mod semi_mask;
pub(crate) mod varlen;
pub(crate) mod wcoj_entry;
mod wcoj_grouped;

#[cfg(test)]
mod cross_tests;
#[cfg(test)]
mod intersect_tests;
#[cfg(test)]
mod multi_match_wcoj_tests;
#[cfg(test)]
mod strategy_crossover_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod varlen_tests;

use fanout::{merged_schema, HashFanOut};
use index::{HashIndex, JoinKey};
use semi_mask::SemiMask;

use std::collections::HashSet;
use std::rc::Rc;

use relate_core::{NodeId, Result};
use relate_ir::{path_pattern_vars, MatchMode, PathPattern};
use relate_names::SmallName;
use relate_planner::Basis;

use crate::ctx::ExecCtx;
use crate::pattern_walk::{node_candidates, LadderArm, WalkLadder};
use crate::row::Row;

use super::far_probe::FarProbe;
use super::graph_stats::{element_estimate, GraphStats, StartEstimate};
use super::one_path::PathFilters;
use super::pattern_policies::{MatchReduce, MatchTail, Matched};
use super::predicate_spec;
use super::profiling::count_hash_join;
use super::pushdown::{MatchCap, Residual};
use super::rel_seek::{first_rel_seek, RelSeek};
use super::stream::RowStream;

/// Minimum side-A row count before the hash join pays for itself.
const HASH_JOIN_MIN_SIDE_ROWS: usize = relate_planner::HASH_JOIN_MIN_SIDE_ROWS as usize;

/// Unmeasured cost margin gate against guess prices.
const HASH_JOIN_GUESS_MARGIN: u64 = 2;

#[cfg(test)]
thread_local! {
    pub(crate) static HASH_JOIN_DISABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static HASH_JOIN_ENGAGED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    pub(crate) static HASH_JOIN_MIN_ROWS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    pub(crate) static HASH_JOIN_FORCED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Test helper: run `f` with the hash join forced off, restoring flag afterwards.
#[cfg(test)]
pub(crate) fn with_hash_join_disabled<R>(f: impl FnOnce() -> R) -> R {
    crate::exec::test_support::with_flag_disabled(&HASH_JOIN_DISABLED, f)
}

/// Test helper: drain the hash join engagement counter.
#[cfg(test)]
pub(crate) fn take_hash_join_engagements() -> u32 {
    HASH_JOIN_ENGAGED.with(|c| c.replace(0))
}

/// Test helper: run `f` with hash join forced to engage regardless of cost gate or row threshold.
#[cfg(test)]
pub(crate) fn with_hash_join_forced<R>(f: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            HASH_JOIN_FORCED.with(|c| c.set(false));
        }
    }
    HASH_JOIN_FORCED.with(|c| c.set(true));
    let _reset = Reset;
    f()
}

/// Test helper: run `f` with a minimum side-A row threshold override.
#[cfg(test)]
pub(crate) fn with_min_side_rows<R>(min: usize, f: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            HASH_JOIN_MIN_ROWS.with(|c| c.set(None));
        }
    }
    HASH_JOIN_MIN_ROWS.with(|c| c.set(Some(min)));
    let _reset = Reset;
    f()
}

pub(crate) fn min_side_rows() -> usize {
    #[cfg(test)]
    if let Some(min) = HASH_JOIN_MIN_ROWS.with(std::cell::Cell::get) {
        return min;
    }
    HASH_JOIN_MIN_SIDE_ROWS
}

/// Backward compatibility alias for hub_join.
#[cfg(test)]
pub(crate) fn with_hub_join_disabled<R>(f: impl FnOnce() -> R) -> R {
    with_hash_join_disabled(f)
}

/// Backward compatibility alias for hub_join.
#[cfg(test)]
pub(crate) fn take_hub_join_engagements() -> u32 {
    take_hash_join_engagements()
}

/// Detect hash-join applicability: exactly two fixed-length patterns sharing >= 1 node
/// variable and no relationship variables, with no side variable pre-bound in `row`.
fn hash_join_applies<'p>(
    patterns: &'p [PathPattern],
    match_mode: MatchMode,
    row: &Row,
) -> Option<Vec<&'p SmallName>> {
    if patterns.len() != 2 {
        return None;
    }
    if match_mode == MatchMode::RepeatableElements {
        return None;
    }
    for p in patterns {
        if p.nodes.len() < 2
            || p.rels.is_empty()
            || p.rels.len() != p.nodes.len() - 1
            || p.is_shortest_path_function
            || p.needs_gpm()
        {
            return None;
        }
        if !p.all_rels_plain_single() {
            return None;
        }
        for v in path_pattern_vars(p) {
            if row.get_name(v).is_some() {
                return None;
            }
        }
    }

    let a_nodes: HashSet<&SmallName> = patterns[0]
        .nodes
        .iter()
        .filter_map(|n| n.variable.as_ref())
        .collect();
    let b_nodes: HashSet<&SmallName> = patterns[1]
        .nodes
        .iter()
        .filter_map(|n| n.variable.as_ref())
        .collect();
    let mut shared_nodes: Vec<&SmallName> = a_nodes.intersection(&b_nodes).copied().collect();
    if shared_nodes.is_empty() {
        return None;
    }

    let a_rels: HashSet<&SmallName> = patterns[0]
        .rels
        .iter()
        .filter_map(|r| r.variable.as_ref())
        .collect();
    let b_rels: HashSet<&SmallName> = patterns[1]
        .rels
        .iter()
        .filter_map(|r| r.variable.as_ref())
        .collect();
    if a_rels.intersection(&b_rels).next().is_some() {
        return None;
    }
    // Hash join evaluates each side independently, so decline when either
    // pattern's inline predicates reference an unbound variable introduced
    // only by the peer pattern.
    let bound_view = |name: &str| row.get(name).is_some();
    if relate_planner::patterns_have_cross_inline_refs(&patterns[0], &patterns[1], &bound_view) {
        return None;
    }

    shared_nodes.sort();
    Some(shared_nodes)
}

/// Cost gate: join pays when side B's single enumeration is no dearer than
/// side A's nested loop expansions from the bound join key.
fn hash_join_pays(
    ctx: ExecCtx<'_>,
    patterns: &[PathPattern],
    primary_var: &SmallName,
    side_a_rows: usize,
    residual: &Residual<'_>,
) -> bool {
    let side_b = &patterns[1];
    let stats = GraphStats::new(ctx.graph.base(), ctx.params);
    let conjuncts = residual.conjuncts;
    let hub_bound = |name: &str| primary_var == name;
    let unbound = |_: &str| false;
    let hub_idx = side_b
        .nodes
        .iter()
        .position(|n| n.variable.as_ref() == Some(primary_var))
        .expect("primary_var is guaranteed present in side_b");
    let per_hub = element_estimate(&stats, side_b, &hub_bound, conjuncts.iter(), hub_idx).rows;
    let nested = per_hub.saturating_mul(side_a_rows as u64);
    let ends = [0, side_b.nodes.len().saturating_sub(1)];
    let [first, second] =
        ends.map(|end| element_estimate(&stats, side_b, &unbound, conjuncts.iter(), end));
    let full = first.cheaper(second);
    join_beats_nested(full, nested)
}

pub(super) fn is_guess(price: StartEstimate) -> bool {
    price.basis <= Basis::Default
}

pub(super) fn join_beats_nested(full: StartEstimate, nested: u64) -> bool {
    let margin = if is_guess(full) {
        HASH_JOIN_GUESS_MARGIN
    } else {
        1
    };
    full.rows.saturating_mul(margin) <= nested
}

/// Check if relationship types on both sides are explicit, non-empty, and provably disjoint.
fn rel_types_provably_disjoint(patterns: &[PathPattern]) -> bool {
    let mut a_types = HashSet::new();
    for r in &patterns[0].rels {
        if r.types.is_empty() || r.type_expr.is_some() {
            return false;
        }
        for name in r.type_names() {
            a_types.insert(name);
        }
    }
    let mut b_types = HashSet::new();
    for r in &patterns[1].rels {
        if r.types.is_empty() || r.type_expr.is_some() {
            return false;
        }
        for name in r.type_names() {
            b_types.insert(name);
        }
    }
    a_types.is_disjoint(&b_types)
}

/// Resolved downstream projection and optional reduce filter for a join's emitted rows.
pub(super) struct DownstreamProjection<'a> {
    projection: &'a super::sink::SinkProjection<'a>,
    filter: Option<&'a relate_ir::Expr>,
}

/// Resolve the single downstream projection (and optional reduce filter) for a
/// join's emitted rows. Returns `None` when the consumer needs full rows
/// (no projection, or a `Filter`/`Fold` reduce sink).
pub(super) fn downstream_projection<'a>(
    projection: Option<&'a super::sink::SinkProjection<'a>>,
    reduce: Option<&'a MatchReduce<'a>>,
) -> Option<DownstreamProjection<'a>> {
    match (reduce, projection) {
        (Some(r), _) => match &r.sink {
            super::pattern_policies::ReduceSink::Project(proj) => Some(DownstreamProjection {
                projection: proj,
                filter: r.where_clause,
            }),
            super::pattern_policies::ReduceSink::Filter
            | super::pattern_policies::ReduceSink::Fold(_) => None,
        },
        (None, Some(proj)) => Some(DownstreamProjection {
            projection: proj,
            filter: None,
        }),
        (None, None) => None,
    }
}

/// Return true when none of `internal` is referenced by `conjuncts` or `downstream`.
pub(super) fn internal_vars_unused_downstream(
    internal: &HashSet<String>,
    conjuncts: &[relate_ir::Expr],
    downstream: Option<DownstreamProjection<'_>>,
) -> bool {
    if internal.is_empty() {
        return true;
    }
    let Some(downstream) = downstream else {
        return false;
    };

    let mut used = HashSet::new();
    for c in conjuncts {
        crate::eval::expr_vars(c, &mut used);
    }
    if let Some(w) = downstream.filter {
        crate::eval::expr_vars(w, &mut used);
    }
    super::pushdown::projection_needs(downstream.projection.fields(), &mut used);
    !used.iter().any(|v| internal.contains(v))
}

/// Check if side A's non-join variables are unused downstream (subsuming ADR-0713 multiplicity semi-join).
fn is_multiplicity_only(
    patterns: &[PathPattern],
    shared_vars: &[&SmallName],
    residual: &Residual<'_>,
    reduce: Option<&MatchReduce<'_>>,
) -> bool {
    if patterns[0].has_path_name() || !rel_types_provably_disjoint(patterns) {
        return false;
    }
    let non_join: HashSet<String> = path_pattern_vars(&patterns[0])
        .filter(|v| !shared_vars.contains(v))
        .map(|v| v.to_string())
        .collect();
    internal_vars_unused_downstream(
        &non_join,
        residual.conjuncts,
        downstream_projection(None, reduce),
    )
}

/// Attempt to engage the generalized hash join at the pattern-0 -> pattern-1 boundary.
#[cfg(test)]
pub(crate) fn try_hash_join<'a: 'r, 'r>(
    ctx: ExecCtx<'a>,
    patterns: &'r [PathPattern],
    match_mode: MatchMode,
    row: &'r Row,
    a_rows: &'r Matched,
    residual: &'r Residual<'r>,
) -> Result<Option<RowStream<'r>>> {
    try_hash_join_with_reduce(ctx, patterns, match_mode, row, a_rows, residual, None)
}

/// Attempt to engage generalized hash join, carrying downstream reduce to select BuildTable mode.
pub(crate) fn try_hash_join_with_reduce<'a: 'r, 'r>(
    ctx: ExecCtx<'a>,
    patterns: &'r [PathPattern],
    match_mode: MatchMode,
    row: &'r Row,
    a_rows: &'r Matched,
    residual: &'r Residual<'r>,
    reduce: Option<&MatchReduce<'_>>,
) -> Result<Option<RowStream<'r>>> {
    #[cfg(test)]
    if HASH_JOIN_DISABLED.with(std::cell::Cell::get) {
        return Ok(None);
    }

    let Some(shared_vars) = hash_join_applies(patterns, match_mode, row) else {
        return Ok(None);
    };

    #[cfg(test)]
    let forced = HASH_JOIN_FORCED.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let forced = false;

    if !forced && a_rows.len() < min_side_rows() {
        return Ok(None);
    }

    let primary_var = shared_vars[0];
    if !forced && !hash_join_pays(ctx, patterns, primary_var, a_rows.len(), residual) {
        return Ok(None);
    }

    let a_index = if is_multiplicity_only(patterns, &shared_vars, residual, reduce) {
        HashIndex::build_multiplicity(a_rows.iter(), &shared_vars)?
    } else {
        HashIndex::build_rows(a_rows.iter(), &shared_vars)?
    };
    let semi_mask = Rc::new(SemiMask::from_rows(a_rows, |(r, _)| {
        row_node_id(r, primary_var)
    })?);

    let b_filters = PathFilters::resolve(ctx.graph, &patterns[1], match_mode);
    let rel_filters = match b_filters {
        PathFilters::Classic { rels, .. } => rels,
        PathFilters::Gpm { .. } => return Ok(None),
    };

    let mut probe = FarProbe::prepare(ctx.graph, &patterns[1], row, ctx.params, residual)?;
    probe.install_semi_mask((*primary_var).clone(), Rc::clone(&semi_mask));

    let seek = match rel_filters.first() {
        Some(filter) => first_rel_seek(
            ctx.graph,
            &patterns[1],
            &filter.types,
            row,
            ctx.params,
            residual,
        ),
        None => RelSeek::Decline,
    };

    let (forced, rel_seek) = match seek {
        RelSeek::Anchored(anchor, rid) => (Some(anchor), Some(rid)),
        RelSeek::Forced(rid) => (None, Some(rid)),
        RelSeek::Decline => (None, None),
        RelSeek::Gone => {
            count_hash_join(crate::metrics::HashJoinCounters {
                build_rows: a_index.slots as u64,
                probe_rows: 0,
                semi_mask_rejected: semi_mask.rejected(),
            });
            return Ok(Some(RowStream::emitting(std::iter::empty())));
        }
    };

    let (start_k, arm) = if forced.is_none() && rel_seek.is_none() {
        match super::pivot::choose_start(
            ctx.graph,
            &patterns[1],
            row,
            ctx.params,
            residual.conjuncts,
            &RelSeek::Decline,
            None,
        ) {
            Some(crate::pattern_walk::Selection::Cheapest(k)) => (k, LadderArm::Cheapest(k)),
            _ => (0, LadderArm::Cheapest(0)),
        }
    } else {
        (0, LadderArm::Cheapest(0))
    };

    let ladder = WalkLadder::new(
        &ctx.graph.seat_prefixes(),
        row,
        &patterns[1],
        arm,
        patterns[1].binds_path_value(),
    );
    let entry_bound = crate::row::row_bound(row);
    let spec = predicate_spec::WalkSpec::compile(
        ctx.graph,
        &patterns[1],
        ctx.params,
        residual.conjuncts,
        &entry_bound,
    );
    let b_names = ladder.complete.names().to_vec();
    let a_names: Vec<String> = a_rows
        .first()
        .map(|(r, _)| r.keys().cloned().collect())
        .unwrap_or_default();
    let merge = merged_schema(&a_names, &b_names);

    let mut candidates = match forced {
        Some(anchors) => anchors.to_vec(),
        None => node_candidates(
            ctx.graph,
            &patterns[1].nodes[start_k],
            row,
            ctx.params,
            residual.conjuncts,
        )?,
    };

    if patterns[1].nodes[start_k].variable.as_ref() == Some(primary_var) {
        candidates.retain(|&id| semi_mask.contains(id));
    }

    #[cfg(test)]
    HASH_JOIN_ENGAGED.with(|c| c.set(c.get() + 1));

    if candidates.is_empty() {
        count_hash_join(crate::metrics::HashJoinCounters {
            build_rows: a_index.slots as u64,
            probe_rows: 0,
            semi_mask_rejected: semi_mask.rejected(),
        });
        return Ok(Some(RowStream::emitting(std::iter::empty())));
    }

    Ok(Some(RowStream::emitting(HashFanOut::new(
        ctx,
        a_index,
        semi_mask,
        shared_vars,
        merge,
        residual,
        row.clone(),
        candidates,
        probe,
        &patterns[1],
        rel_filters,
        rel_seek,
        ladder,
        start_k,
        spec,
    ))))
}

/// The join's entry point from match_clause pattern loop.
#[allow(clippy::too_many_arguments)]
pub(crate) fn hash_join_answer<'a: 'r, 'r>(
    ctx: ExecCtx<'a>,
    patterns: &'r [PathPattern],
    match_mode: MatchMode,
    base: &'r Row,
    current: &'r Matched,
    residual: &'r Residual<'r>,
    reduce: Option<&MatchReduce<'_>>,
    mut cap: Option<&mut MatchCap<'_>>,
) -> Result<Option<Vec<Row>>> {
    let Some(mut stream) =
        try_hash_join_with_reduce(ctx, patterns, match_mode, base, current, residual, reduce)?
    else {
        return Ok(None);
    };

    let tail = MatchTail::Finish { reduce };
    let mut out = Vec::new();
    while let Some(batch) = stream.next_batch()? {
        for row in batch {
            if let Some(finished) = tail.finish_row(ctx.graph, row, cap.as_deref_mut())? {
                out.push(finished);
            }
            if tail.halted(cap.as_deref()) {
                drop(stream);
                return Ok(Some(out));
            }
        }
    }
    Ok(Some(out))
}

pub(crate) fn try_row_node_id(row: &Row, var: &SmallName) -> Option<NodeId> {
    crate::pattern_walk::classify(Some(var), row, crate::pattern_walk::node_id).bound_id()
}

pub(crate) fn try_row_join_key(row: &Row, vars: &[&SmallName]) -> Option<JoinKey> {
    if vars.len() == 1 {
        Some(JoinKey::Single(try_row_node_id(row, vars[0])?))
    } else {
        let mut ids = Vec::with_capacity(vars.len());
        for &v in vars {
            ids.push(try_row_node_id(row, v)?);
        }
        Some(JoinKey::Multi(ids))
    }
}

pub(crate) fn row_join_key(row: &Row, vars: &[&SmallName]) -> JoinKey {
    if vars.len() == 1 {
        JoinKey::Single(row_node_id(row, vars[0]))
    } else {
        JoinKey::Multi(vars.iter().map(|&v| row_node_id(row, v)).collect())
    }
}

pub(crate) fn row_node_id(row: &Row, var: &SmallName) -> NodeId {
    try_row_node_id(row, var).expect("a bound join variable always holds a node")
}
