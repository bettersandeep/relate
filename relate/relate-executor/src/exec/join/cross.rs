//! Cross-clause composable HashJoin and SemiMask SIP operator across `MATCH ... WITH ... MATCH`.
//!
//! Subsumes nested-loop re-expansion across clause boundaries (`SNW q7`) by evaluating the
//! second pattern once into `BuildTable::Multiplicity` or `BuildTable::Rows` with a dense
//! `SemiMask` pushed into the scan/probe, and streaming rows through without buffering
//! an unbounded `Vec<Row>` (ADR-0555).

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::rc::Rc;

use relate_core::Result;
use relate_ir::{path_pattern_vars, Expr, MatchMode, PathPattern};
use relate_names::SmallName;
use relate_planner::{
    cross_clause_anchor_var, cross_clause_eligible, evaluate_cross_clause_cost, AnchorRows,
    CrossClauseCost,
};

use crate::ctx::ExecCtx;
use crate::exec::ladder_facts::MatchClauseInputs;
use crate::exec::sink::SinkProjection;
use crate::hash_seed::IdSet;
use crate::overlay::ExecGraph;
use crate::pattern_walk::{node_candidates, LadderArm, UsedRels, WalkLadder};
use crate::row::Row;

use crate::exec::expand::{match_node, PathMatch};
use crate::exec::far_probe::FarProbe;
use crate::exec::graph_stats::GraphStats;
use crate::exec::kernels::matcher;
use crate::exec::morsel_agg_types::VarSlot;
use crate::exec::morsel_pipeline::{MorselChunk, PipelineRunner};
use crate::exec::morsel_pipeline_sink::{binding_value, named_bindings, MorselSink};
use crate::exec::one_path::PathFilters;
use crate::exec::pattern_policies::{MatchReduce, MatchTail};
use crate::exec::predicate_spec;
use crate::exec::profiling::count_hash_join;
use crate::exec::pushdown::{flatten_and_owned, residual_ok, MatchCap, Residual};
use crate::exec::rel_seek::{first_rel_seek, RelSeek};
use crate::exec::rider::BindingSink;
use crate::exec::WalkTallies;
use crate::pattern_walk::CandidateStream;
use crate::row::RowNames;

use super::build_storage::{merge_missing_columns, BuildStorage, ChargedBuildTable};
use super::index::JoinKey;
use super::semi_mask::SemiMask;
use super::{
    downstream_projection, internal_vars_unused_downstream, min_side_rows, try_row_join_key,
    try_row_node_id,
};

/// Detect cross-clause hash-join applicability: `rows` binds one or more node variables
/// in `patterns`, with no rel variable intersection and supported pattern shapes.
fn cross_clause_applies<'p>(
    patterns: &'p [PathPattern],
    match_mode: MatchMode,
    rows: &[Row],
    where_clause: Option<&Expr>,
) -> Option<Vec<&'p SmallName>> {
    if patterns.len() != 1 || rows.is_empty() || match_mode == MatchMode::RepeatableElements {
        return None;
    }
    let p = &patterns[0];
    let where_slice = where_clause.as_slice();
    let shared = cross_clause_eligible(p, where_slice, &|name| {
        rows.iter().any(|r| r.get(name).is_some())
    })?;
    if !shared.iter().all(|v| {
        rows.iter()
            .all(|r| matches!(r.get_name(v), Some(relate_core::Value::Node(_))))
    }) {
        return None;
    }
    Some(shared)
}

struct CrossClauseDecision<'p> {
    shared_vars: Vec<&'p SmallName>,
    conjuncts: Vec<Expr>,
    cost: CrossClauseCost,
}

fn rows_are_distinct_on(rows: &[Row], var: &SmallName) -> bool {
    let mut seen = IdSet::default();
    for row in rows {
        let Some(id) = try_row_node_id(row, var) else {
            return false;
        };
        if !seen.insert(id) {
            return false;
        }
    }
    true
}

/// Single decision head for whether a cross-clause hash join applies and pays.
///
/// Decides distinctness lazily without constructing or workspace-charging a
/// [`SemiMask`]: first prices as [`AnchorRows::Multiset`], and only when that
/// pays (and isn't overridden) checks whether the expanded anchor endpoint
/// ([`cross_clause_anchor_var`]) is distinct across `rows`, re-pricing with
/// [`AnchorRows::Distinct`] if so.
fn cross_clause_join_decision<'p>(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    patterns: &'p [PathPattern],
    match_mode: MatchMode,
    where_clause: Option<&Expr>,
    params: &std::collections::BTreeMap<String, relate_core::Value>,
    planning_override: bool,
) -> Option<CrossClauseDecision<'p>> {
    if !planning_override && rows.len() < min_side_rows() {
        return None;
    }
    let shared_vars = cross_clause_applies(patterns, match_mode, rows, where_clause)?;
    let conjuncts = where_clause.map(flatten_and_owned).unwrap_or_default();
    let conjunct_refs: Vec<&Expr> = conjuncts.iter().collect();
    let stats = GraphStats::new(graph.base(), params);
    let mut cost = evaluate_cross_clause_cost(
        &patterns[0],
        &shared_vars,
        &conjunct_refs,
        rows.len() as u128,
        &stats,
        AnchorRows::Multiset,
    );
    if !planning_override {
        if !cost.pays {
            return None;
        }
        if let Some(anchor_var) = cross_clause_anchor_var(&patterns[0], &shared_vars) {
            if rows_are_distinct_on(rows, anchor_var) {
                cost = evaluate_cross_clause_cost(
                    &patterns[0],
                    &shared_vars,
                    &conjunct_refs,
                    rows.len() as u128,
                    &stats,
                    AnchorRows::Distinct,
                );
                if !cost.pays {
                    return None;
                }
            }
        }
    }
    Some(CrossClauseDecision {
        shared_vars,
        conjuncts,
        cost,
    })
}

pub(crate) fn cross_clause_hash_join_eligible_and_pays(
    graph: &ExecGraph<'_>,
    rows: &[Row],
    patterns: &[PathPattern],
    where_clause: Option<&Expr>,
    params: &std::collections::BTreeMap<String, relate_core::Value>,
) -> bool {
    cross_clause_join_decision(
        graph,
        rows,
        patterns,
        MatchMode::DifferentRelationships,
        where_clause,
        params,
        false,
    )
    .is_some()
}

/// Check if pattern-internal variables are unused downstream, allowing `BuildTable::Multiplicity`.
fn is_multiplicity_downstream(
    patterns: &[PathPattern],
    shared_vars: &[&SmallName],
    conjuncts: &[Expr],
    projection: Option<&SinkProjection<'_>>,
    reduce: Option<&MatchReduce<'_>>,
) -> bool {
    let mut internal = HashSet::new();
    for p in patterns {
        if p.has_path_name()
            || p.nodes.iter().any(|n| n.where_clause.is_some())
            || p.rels.iter().any(|r| r.where_clause.is_some())
        {
            return false;
        }
        for v in path_pattern_vars(p) {
            if !shared_vars.contains(&v) {
                internal.insert(v.to_string());
            }
        }
    }
    internal_vars_unused_downstream(
        &internal,
        conjuncts,
        downstream_projection(projection, reduce),
    )
}

struct CrossBuildSink<'a> {
    graph: &'a ExecGraph<'a>,
    shared_vars: &'a [&'a SmallName],
    table: ChargedBuildTable<JoinKey, Row>,
}

impl BindingSink for CrossBuildSink<'_> {
    fn offer(&mut self, _graph: &ExecGraph<'_>, row: Row, _used: &UsedRels) -> Result<()> {
        let Some(key) = try_row_join_key(&row, self.shared_vars) else {
            return Ok(());
        };
        self.table.land(self.graph, key, || row, Row::values)
    }

    fn halted(&self) -> bool {
        false
    }
}

enum CrossBuildMode {
    Multiplicity,
    Rows,
}

enum MorselSinkMode {
    Multiplicity,
    Rows(MorselRowSpec),
}

struct MorselRowSpec {
    row_names: RowNames,
    bindings: Vec<VarSlot>,
}

struct CrossMorselBuildSink<'a, 'b> {
    graph: &'a ExecGraph<'a>,
    table: &'b mut ChargedBuildTable<JoinKey, Row>,
    shared_slots: Vec<usize>,
    semi_mask: Option<&'b SemiMask>,
    primary_slot: usize,
    mode: MorselSinkMode,
}

impl MorselSink for CrossMorselBuildSink<'_, '_> {
    fn consume(&mut self, ctx: ExecCtx<'_>, chunk: &MorselChunk) -> Result<()> {
        let len = chunk.len();
        for r in 0..len {
            ctx.graph.cancel_tick()?;
            if let Some(mask) = self.semi_mask {
                if !mask.contains(chunk.nodes[self.primary_slot][r]) {
                    continue;
                }
            }
            let key = if self.shared_slots.len() == 1 {
                JoinKey::Single(chunk.nodes[self.shared_slots[0]][r])
            } else {
                JoinKey::Multi(
                    self.shared_slots
                        .iter()
                        .map(|&s| chunk.nodes[s][r])
                        .collect(),
                )
            };
            match &self.mode {
                MorselSinkMode::Multiplicity => {
                    self.table.land(self.graph, key, Row::new, Row::values)?;
                }
                MorselSinkMode::Rows(spec) => {
                    self.table.land(
                        self.graph,
                        key,
                        || {
                            let mut vals = Vec::with_capacity(spec.bindings.len());
                            for &b in &spec.bindings {
                                vals.push(binding_value(ctx, chunk, r, b));
                            }
                            Row::from_names(&spec.row_names, vals)
                        },
                        Row::values,
                    )?;
                }
            }
        }
        Ok(())
    }
}

fn build_cross_table<'a>(
    ctx: ExecCtx<'a>,
    pm: &PathMatch<'_, '_>,
    candidates: Vec<relate_core::NodeId>,
    empty_row: &Row,
    shared_vars: &'a [&'a SmallName],
    semi_mask: Option<&SemiMask>,
    mode: CrossBuildMode,
) -> Result<ChargedBuildTable<JoinKey, Row>> {
    let storage = match mode {
        CrossBuildMode::Multiplicity => BuildStorage::multiplicity(),
        CrossBuildMode::Rows => BuildStorage::rows(),
    };
    let table = ChargedBuildTable::new(ctx.graph, storage)?;
    let mut build_sink = CrossBuildSink {
        graph: ctx.graph,
        shared_vars,
        table,
    };

    let morsel_chain = if pm.rel_seek.is_none() {
        matcher::compile_chain_in_scope(pm.path, pm.residual.conjuncts, ctx.value_scope())
    } else {
        None
    };

    if let Some(chain) = morsel_chain {
        let shared_slots: Vec<usize> = shared_vars
            .iter()
            .map(|&v| {
                pm.path
                    .nodes
                    .iter()
                    .position(|n| n.variable.as_ref() == Some(v))
                    .expect("shared_vars are derived from pat.nodes")
            })
            .collect();
        let primary_slot = shared_slots[0];
        let sink_mode = match mode {
            CrossBuildMode::Multiplicity => MorselSinkMode::Multiplicity,
            CrossBuildMode::Rows => {
                let (names, bindings): (Vec<_>, Vec<_>) =
                    named_bindings(&chain).into_iter().unzip();
                MorselSinkMode::Rows(MorselRowSpec {
                    row_names: RowNames::new(&names),
                    bindings,
                })
            }
        };
        let starts = CandidateStream::Ids(candidates);
        let mut runner = PipelineRunner::new(ctx, &chain)?;
        let mut morsel_sink = CrossMorselBuildSink {
            graph: build_sink.graph,
            table: &mut build_sink.table,
            shared_slots,
            semi_mask,
            primary_slot,
            mode: sink_mode,
        };
        runner.execute_stream(&starts, &chain.start, None, &mut morsel_sink)?;
    } else {
        for cand in candidates {
            ctx.graph.cancel_tick()?;
            match_node(
                pm,
                0,
                empty_row.clone(),
                UsedRels::default(),
                Some(cand),
                0,
                &mut build_sink,
            )?;
        }
    }

    Ok(build_sink.table)
}

/// Attempt to engage cross-clause HashJoin across `MATCH ... WITH ... MATCH`.
pub(crate) fn try_cross_clause_hash_join(
    ctx: ExecCtx<'_>,
    rows: &[Row],
    clause: MatchClauseInputs<'_>,
    mut cap: Option<&mut MatchCap<'_>>,
    projection: Option<&SinkProjection<'_>>,
    reduce: Option<&MatchReduce<'_>>,
    planner_selected: bool,
) -> Result<Option<Vec<Row>>> {
    let MatchClauseInputs {
        optional,
        match_mode,
        patterns,
        where_clause,
    } = clause;

    if optional {
        return Ok(None);
    }

    #[cfg(test)]
    if super::HASH_JOIN_DISABLED.with(std::cell::Cell::get) {
        return Ok(None);
    }

    #[cfg(test)]
    let forced = super::HASH_JOIN_FORCED.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let forced = false;

    let planning_override = forced || planner_selected;

    let Some(CrossClauseDecision {
        shared_vars,
        conjuncts,
        cost,
    }) = cross_clause_join_decision(
        ctx.graph,
        rows,
        patterns,
        match_mode,
        where_clause,
        ctx.params,
        planning_override,
    )
    else {
        return Ok(None);
    };

    let primary_var = shared_vars[0];
    let semi_mask = Rc::new(SemiMask::from_rows(
        rows.iter().filter_map(|r| try_row_node_id(r, primary_var)),
        |&id| id,
    )?);
    let search_end = cost.cheapest_end;

    let mut pat = patterns[0].clone();
    if search_end.should_reverse() {
        relate_planner::reverse_path(&mut pat);
    }

    let empty_row = Row::new();
    let scope =
        crate::exec::pushdown::match_scope(ctx.graph, &empty_row, std::slice::from_ref(&pat));
    let residual = Residual::complete(&conjuncts, &scope);

    let filters = PathFilters::resolve(ctx.graph, &pat, match_mode);
    let rel_filters = match filters {
        PathFilters::Classic { rels, .. } => rels,
        PathFilters::Gpm { .. } => return Ok(None),
    };

    let mut probe = FarProbe::prepare(ctx.graph, &pat, &empty_row, ctx.params, &residual)?;
    probe.install_semi_mask(primary_var.clone(), Rc::clone(&semi_mask));

    let seek = match rel_filters.first() {
        Some(filter) => first_rel_seek(
            ctx.graph,
            &pat,
            &filter.types,
            &empty_row,
            ctx.params,
            &residual,
        ),
        None => RelSeek::Decline,
    };

    let (forced_cand, rel_seek) = match seek {
        RelSeek::Anchored(anchor, rid) => (Some(anchor), Some(rid)),
        RelSeek::Forced(rid) => (None, Some(rid)),
        RelSeek::Decline => (None, None),
        RelSeek::Gone => {
            count_hash_join(crate::metrics::HashJoinCounters {
                build_rows: 0,
                probe_rows: rows.len() as u64,
                semi_mask_rejected: semi_mask.rejected(),
            });
            return Ok(Some(Vec::new()));
        }
    };

    let ladder = WalkLadder::new(
        &ctx.graph.seat_prefixes(),
        &empty_row,
        &pat,
        LadderArm::Cheapest(0),
        pat.binds_path_value(),
    );
    let entry_bound = crate::row::row_bound(&empty_row);
    let spec = predicate_spec::WalkSpec::compile(
        ctx.graph,
        &pat,
        ctx.params,
        residual.conjuncts,
        &entry_bound,
    );

    let mut candidates = match forced_cand {
        Some(anchors) => anchors.to_vec(),
        None => node_candidates(
            ctx.graph,
            &pat.nodes[0],
            &empty_row,
            ctx.params,
            residual.conjuncts,
        )?,
    };

    let primary_at_start = pat.nodes[0].variable.as_ref() == Some(primary_var);
    if primary_at_start {
        candidates.retain(|&id| semi_mask.contains(id));
    }

    #[cfg(test)]
    super::HASH_JOIN_ENGAGED.with(|c| c.set(c.get() + 1));

    let build_mode =
        if is_multiplicity_downstream(patterns, &shared_vars, &conjuncts, projection, reduce) {
            CrossBuildMode::Multiplicity
        } else {
            CrossBuildMode::Rows
        };

    let tallies = WalkTallies::default();
    let pm = PathMatch {
        graph: ctx.graph,
        path: &pat,
        params: ctx.params,
        residual: &residual,
        probe: &probe,
        rel_seek,
        spec: &spec,
        ladder: &ladder,
        tallies: &tallies,
        rel_filters: &rel_filters,
    };

    let build_table = build_cross_table(
        ctx,
        &pm,
        candidates,
        &empty_row,
        &shared_vars,
        (!primary_at_start).then_some(semi_mask.as_ref()),
        build_mode,
    )?;

    count_hash_join(crate::metrics::HashJoinCounters {
        build_rows: build_table.build_rows(),
        probe_rows: rows.len() as u64,
        semi_mask_rejected: semi_mask.rejected(),
    });

    let tail = MatchTail::Finish { reduce };
    let mut out = Vec::new();
    let mut out_charge = ctx.graph.retain_bytes(0)?;
    let mut emit = |row: Row| -> Result<ControlFlow<()>> {
        if let Some(finished) = tail.finish_row(ctx.graph, row, cap.as_deref_mut())? {
            out_charge.add_row(ctx.graph, finished.values())?;
            out.push(finished);
        }
        Ok(if tail.halted(cap.as_deref()) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        })
    };

    'probe: for row in rows {
        ctx.graph.cancel_tick()?;
        let Some(key) = try_row_join_key(row, &shared_vars) else {
            continue;
        };
        match build_table.storage() {
            BuildStorage::Multiplicity(counts) => {
                if let Some(&count) = counts.get(&key) {
                    for _ in 0..count {
                        if emit(row.clone())?.is_break() {
                            break 'probe;
                        }
                    }
                }
            }
            BuildStorage::Rows(matched_map) => {
                if let Some(matched_rows) = matched_map.get(&key) {
                    for m in matched_rows {
                        let merged = merge_missing_columns(row, m);
                        if residual_ok(ctx.graph, &merged, ctx.params, &residual)?
                            && emit(merged)?.is_break()
                        {
                            break 'probe;
                        }
                    }
                }
            }
        }
    }

    Ok(Some(out))
}
