//! Clause dispatchers: `run_clauses` (write path) and
//! `execute_part_read_seeded` (read path).

use std::collections::BTreeMap;

use relate_core::{Error, Result, Value};
use relate_ir::Clause;

use crate::consumer::StreamSink;
use crate::ctx::{ExecCtx, PartStrategies, QueryCtx};
use crate::graph::QueryStats;
use crate::metrics::{ParkedRecord, PlanMetricsSite};
use crate::overlay::ExecGraph;
use crate::row::Row;

mod carrier;
mod handoff;
mod pre_loop;
pub(crate) mod read_parts;
mod zero_row;

pub(in crate::exec) use carrier::ClauseCarrier;
use carrier::{StreamOrProject, StreamingProjection};
use handoff::{
    call_product_parks, defer_produced, park_and_defer, projection_follows, write_and_defer,
    ClauseFootprint,
};
use pre_loop::run_generator_batches;
use zero_row::ZeroRowSkipPlan;

use super::aggregate::EmptyKeylessAgg;
use super::batch_tail::generator_seeded_tail;
use super::call::{
    call_subquery_feed_over, eval_conditional_grouped_into, eval_conditional_into,
    exec_call_in_transactions, exec_call_subquery, SubquerySpec,
};
use super::catalog::{catalog_result, execute_catalog};
use super::catalog_show::show_indexes_result;
use super::classification::{ClassSlots, ProjectionFields};
use super::clause_arms::{create_from_stream, exec_delete, exec_merge, exec_remove, exec_set};
use super::closed_conjuncts::check_part_closed_conjuncts;
use super::conditional_branches::ConditionalBranches;
use super::ddl::{exec_create_index, exec_drop_index};
use super::foreach::{foreach_from_stream, ForeachSpec};
use super::ladder_facts::LadderFacts;
use super::load_csv::{exec_load_csv, load_csv_feed, LoadCsvSpec};
use super::match_arm::exec_match_arm;
use super::procedures::{exec_call_clause, CallClauseOut, CallPipeline, CallSpec};
use super::profile_tick::{finish_parked_feed, profile_tick, record_fused_clauses, ProfileTick};
use super::project::{
    classed, maps_each_row, project_rows, return_result, stream_terminal_return, stream_with,
    TerminalProjection,
};
use super::scope::{scope_names_before_call, ExecScope, Scope};
use super::stats_short_circuit::stats_short_circuit_profiled;
use super::stream::RowStream;
use super::unwind::unwind_feed;
use super::QueryResult;

/// Read/write mode for the unified clause dispatcher. Both clause loops —
/// the write-capable [`run_clauses`] and the read-only
/// [`read_parts::execute_part_read_seeded`] — are the same loop over the
/// same `Clause` arms; the mode only decides whether write clauses run or
/// are rejected and which stats a `RETURN` reports. Clause-independent
/// concerns (the loop-top cancellation check, per-clause dispatch) live in
/// exactly one place: [`run_clause_loop`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ClauseMode {
    Read,
    Write,
}

impl ClauseMode {
    fn is_read(self) -> bool {
        matches!(self, ClauseMode::Read)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_clauses(
    graph: &ExecGraph<'_>,
    clauses: &[Clause],
    params: &BTreeMap<String, Value>,
    rows: Vec<Row>,
    qctx: QueryCtx<'_>,
    profile: Option<PlanMetricsSite<'_>>,
    scope: Scope<'_>,
    strategies: Option<PartStrategies<'_>>,
) -> Result<(Vec<Row>, Option<QueryResult>)> {
    run_clauses_mode(
        graph,
        ClauseMode::Write,
        clauses,
        params,
        rows,
        qctx,
        profile,
        scope,
        EmptyKeylessAgg::Identity,
        Terminal::Land,
        strategies,
    )
}

/// The subquery-body variant of [`run_clauses`]: `scope` carries the
/// bindings an importing subquery (`CALL (vars) { … }`, `CALL(*) { … }`,
/// an expression subquery) keeps visible for the whole body — an
/// [`ExecScope`], so VALUE definitions surrounding or inside the body ride
/// the same channel, their names and star exclusion beside the bindings.
/// Cypher does not let a body `WITH` drop them, and the value is constant
/// across the body's rows, so the clause loop re-attaches a missing scope
/// binding after every `WITH` projection (`carry_scope_bindings`).
/// Threading the items through the `WITH` instead would make an injected
/// import a grouping key, which loses the keyless aggregation's identity
/// row over an emptied input.
pub(crate) fn run_nested_clauses(
    graph: &ExecGraph<'_>,
    clauses: &[Clause],
    params: &BTreeMap<String, Value>,
    rows: Vec<Row>,
    qctx: QueryCtx<'_>,
    scope: Scope<'_>,
    empty_keyless_agg: EmptyKeylessAgg,
) -> Result<(Vec<Row>, Option<QueryResult>)> {
    graph.nested_evals().tick()?;
    run_clauses_mode(
        graph,
        ClauseMode::Write,
        clauses,
        params,
        rows,
        qctx,
        None,
        scope,
        empty_keyless_agg,
        Terminal::Land,
        None,
    )
}

/// Where a clause loop's terminal `RETURN` delivers (ADR-0682): landed into
/// the part's rows, or handed batch by batch to the statement's consumer.
/// `Stream` is constructed only by
/// [`read_parts::execute_part_read_streamed`], over a part
/// [`read_parts::streamable_part`] admitted, with no PROFILE site and no
/// enclosing scope — so the loop's remaining question is the per-run one:
/// whether the RETURN's input can take the per-batch form.
pub(super) enum Terminal<'s, 'a> {
    Land,
    Stream(&'s mut StreamSink<'a>),
}

#[allow(clippy::too_many_arguments)]
fn run_clauses_mode(
    graph: &ExecGraph<'_>,
    mode: ClauseMode,
    clauses: &[Clause],
    params: &BTreeMap<String, Value>,
    rows: Vec<Row>,
    qctx: QueryCtx<'_>,
    profile: Option<PlanMetricsSite<'_>>,
    scope: Scope<'_>,
    empty_keyless_agg: EmptyKeylessAgg,
    terminal: Terminal<'_, '_>,
    strategies: Option<PartStrategies<'_>>,
) -> Result<(Vec<Row>, Option<QueryResult>)> {
    let scope = if scope.is_empty() { Scope::None } else { scope };
    let value_consts = scope.value_consts_row();
    let ctx = ExecCtx::new(graph, params)
        .with_principal(qctx.principal)
        .with_strategies(strategies)
        .with_scope_consts(&value_consts)
        .with_query_progress(qctx.query_progress);
    // ADR-0895: a closed `WHERE` conjunct that must fail fails the statement
    // when its filter starts, before any row is read, and whichever route
    // runs the part; a filter a closed `false` conjunct kills runs as
    // `WHERE false`. Judged once per part, ahead of every dispatch branch.
    let clauses = &*check_part_closed_conjuncts(ctx, clauses)?;
    if let Some(result) = stats_short_circuit_profiled(ctx, clauses, &rows, scope, profile)? {
        return Ok((Vec::new(), Some(result)));
    }
    if profile.is_none() {
        if let Some(head) = generator_seeded_tail(clauses) {
            return run_generator_batches(mode, ctx.at_clause_offset(1), head, rows, qctx, scope);
        }
    }
    run_clause_loop(
        ctx,
        mode,
        clauses,
        rows,
        qctx,
        profile,
        scope,
        empty_keyless_agg,
        terminal,
    )
}

struct ClauseFrame<'a> {
    index: usize,
    metrics_tick: Option<ProfileTick<'a>>,
    record: Option<ParkedRecord<'a>>,
    skip: usize,
    ladder: Option<LadderFacts>,
}

impl<'a> ClauseFrame<'a> {
    fn begin(graph: &'a ExecGraph<'_>, profile: Option<PlanMetricsSite<'a>>, index: usize) -> Self {
        Self {
            index,
            metrics_tick: profile.map(|site| profile_tick(graph, site)),
            record: profile.map(|site| ParkedRecord::at(site, index)),
            skip: 0,
            ladder: None,
        }
    }

    fn finish(
        self,
        graph: &ExecGraph<'_>,
        clauses: &[Clause],
        scope: &mut Option<ExecScope>,
        carrier: &ClauseCarrier<'_>,
    ) -> usize {
        if let Some(scope) = scope.as_mut() {
            for clause in &clauses[self.index..=self.index + self.skip] {
                if let Clause::With { items, .. } = clause {
                    scope.advance_for_with(graph, items);
                }
            }
        }
        if let Some(tick) = self.metrics_tick {
            tick.record(self.index, carrier.probe(), self.ladder);
        }
        self.index + 1 + self.skip
    }
}

struct ClauseLoop<'a, 's, 't> {
    ctx: ExecCtx<'a>,
    clauses: &'a [Clause],
    qctx: QueryCtx<'a>,
    profile: Option<PlanMetricsSite<'a>>,
    slots: &'a ClassSlots<'a>,
    working: Option<ExecScope>,
    base_scope: Scope<'a>,
    empty_keyless_agg: EmptyKeylessAgg,
    last_result: Option<QueryResult>,
    terminal: Terminal<'s, 't>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_clause_loop(
    ctx: ExecCtx<'_>,
    mode: ClauseMode,
    clauses: &[Clause],
    rows: Vec<Row>,
    qctx: QueryCtx<'_>,
    profile: Option<PlanMetricsSite<'_>>,
    scope: Scope<'_>,
    empty_keyless_agg: EmptyKeylessAgg,
    terminal: Terminal<'_, '_>,
) -> Result<(Vec<Row>, Option<QueryResult>)> {
    let working = scope.values().cloned();
    let _value_guard = scope.publish(ctx.graph);
    let slots = ClassSlots::for_part(clauses.len());
    let mut state = ClauseLoop {
        ctx,
        clauses,
        qctx,
        profile,
        slots: &slots,
        working,
        base_scope: scope,
        empty_keyless_agg,
        last_result: None,
        terminal,
    };
    let skip_plan = ZeroRowSkipPlan::compute(ctx, clauses);
    let mut carrier = ClauseCarrier::held(rows);
    let mut clause_i = 0;
    while clause_i < clauses.len() {
        ctx.graph.check_cancelled()?;
        let skip_target = skip_plan.target(clause_i);
        if mode.is_read() {
            let step_end = skip_target.unwrap_or(clause_i + 1);
            for clause in &clauses[clause_i..step_end] {
                if let Some(reason) = super::read_path_rejection(clause) {
                    return Err(Error::semantic(reason));
                }
            }
        }
        let mut frame = ClauseFrame::begin(ctx.graph, profile, clause_i);
        if let Some(target_i) = skip_target {
            carrier = state.skip_to_barrier(carrier, &mut frame, target_i)?;
        } else {
            let clause = &clauses[clause_i];
            let footprint = ClauseFootprint::of(clause);
            carrier = carrier.drain_across_boundary(&footprint)?;
            carrier = state.dispatch_clause(clause, carrier, &mut frame)?;
            carrier.note_pending(|| footprint.get(), ctx.graph);
        }
        clause_i = frame.finish(ctx.graph, clauses, &mut state.working, &carrier);
    }
    let mut stream = carrier.into_stream()?;
    let rows = stream.drain()?;
    Ok((rows, state.last_result))
}

fn current_scope<'s>(working: &'s Option<ExecScope>, base: Scope<'s>) -> Scope<'s> {
    match working {
        Some(working) => Scope::Values(working),
        None => base,
    }
}

impl<'a> ClauseLoop<'a, '_, '_> {
    fn skip_to_barrier(
        &mut self,
        carrier: ClauseCarrier<'a>,
        frame: &mut ClauseFrame<'a>,
        target: usize,
    ) -> Result<ClauseCarrier<'a>> {
        debug_assert!(target > frame.index);
        carrier.stop()?;
        frame.metrics_tick = None;
        if let Some(site) = self.profile {
            record_fused_clauses(site, frame.index, target - 1, Some(0), 0);
        }
        frame.skip = target - frame.index - 1;
        Ok(ClauseCarrier::empty())
    }

    fn dispatch_clause(
        &mut self,
        clause: &'a Clause,
        carrier: ClauseCarrier<'a>,
        frame: &mut ClauseFrame<'a>,
    ) -> Result<ClauseCarrier<'a>> {
        let ctx = self.ctx;
        let graph = ctx.graph;
        let params = ctx.params;
        let clauses = self.clauses;
        let qctx = self.qctx;
        let i = frame.index;
        let record = frame.record.take();
        let metrics_tick = &mut frame.metrics_tick;
        Ok(match clause {
            Clause::Catalog(command) => {
                let rows = execute_catalog(
                    graph,
                    command,
                    carrier.into_stream()?.drain()?,
                    params,
                    qctx,
                )?;
                if i + 1 == clauses.len() {
                    self.last_result = catalog_result(graph, &rows, command);
                }
                ClauseCarrier::held(rows)
            }
            Clause::Create { patterns, .. } => ClauseCarrier::Stream(defer_produced(
                create_from_stream(graph, carrier.into_stream()?, patterns, params, record)?,
                metrics_tick,
            )),
            Clause::CreateIndex {
                name,
                if_not_exists,
                label,
                property,
            } => {
                let stream = carrier.into_stream()?;
                exec_create_index(graph, name.as_deref(), *if_not_exists, label, property)?;
                ClauseCarrier::Stream(stream)
            }
            Clause::DropIndex { if_exists, target } => {
                let stream = carrier.into_stream()?;
                exec_drop_index(graph, *if_exists, target)?;
                ClauseCarrier::Stream(stream)
            }
            Clause::ShowIndexes => {
                self.last_result = Some(show_indexes_result(graph)?);
                carrier.stop()?;
                ClauseCarrier::empty()
            }
            Clause::Finish => {
                self.last_result = Some(QueryResult::intermediate(
                    Vec::new(),
                    Vec::new(),
                    QueryStats::default(),
                ));
                carrier.stop()?;
                ClauseCarrier::empty()
            }
            Clause::LoadCsv {
                with_headers,
                url,
                variable,
                field_terminator,
            } if projection_follows(clauses.get(i + 1)) => {
                let spec = LoadCsvSpec {
                    with_headers: *with_headers,
                    url,
                    variable,
                    field_terminator: field_terminator.as_deref(),
                };
                ClauseCarrier::Stream(park_and_defer(
                    load_csv_feed(ctx, carrier.into_stream()?, spec, record)?,
                    metrics_tick,
                ))
            }
            Clause::LoadCsv {
                with_headers,
                url,
                variable,
                field_terminator,
            } => ClauseCarrier::held(exec_load_csv(
                ctx,
                carrier.into_stream()?.drain()?,
                LoadCsvSpec {
                    with_headers: *with_headers,
                    url,
                    variable,
                    field_terminator: field_terminator.as_deref(),
                },
            )?),
            Clause::CallSubquery {
                query,
                optional,
                scope,
                in_transactions,
                origin,
                ..
            } => {
                let stream = carrier.into_stream()?;
                let typed_imports = origin.local_callable_imports();
                debug_assert!(
                    typed_imports.is_empty() || matches!(scope, relate_ir::CallScope::Vars(_)),
                    "a typed parameter import rides only the (vars) scope clause"
                );
                let spec = SubquerySpec {
                    query,
                    optional: *optional,
                    scope,
                    origin,
                    typed_imports,
                    braced_block: origin.is_braced_block(),
                };
                if let Some(tx) = in_transactions.as_ref() {
                    let out =
                        exec_call_in_transactions(graph, stream, spec, tx, params, qctx, record)?;
                    ClauseCarrier::Stream(defer_produced(out, metrics_tick))
                } else if call_product_parks(clauses.get(i + 1), clause) {
                    ClauseCarrier::Stream(park_and_defer(
                        call_subquery_feed_over(ctx, qctx, stream, spec, record),
                        metrics_tick,
                    ))
                } else {
                    let mut stream = stream;
                    ClauseCarrier::held(exec_call_subquery(ctx, qctx, stream.drain()?, spec)?)
                }
            }
            Clause::Conditional {
                branches,
                else_query,
            } => {
                let mut stream = carrier.into_stream()?;
                let cond_branches = ConditionalBranches::new(branches, else_query.as_deref());
                let part_scope = current_scope(&self.working, self.base_scope);
                let carry_scope = i + 1 < clauses.len();
                let single_branch = branches.len() == 1 && else_query.is_none();
                let streams = !crate::exec::evidence::clause_evidence(clause).writes
                    && (single_branch
                        || conditional_follower_order_insensitive(clauses.get(i + 1)));
                if !streams {
                    let input = stream.drain()?;
                    let mut out = Vec::new();
                    eval_conditional_grouped_into(
                        graph,
                        input,
                        &cond_branches,
                        params,
                        qctx,
                        part_scope,
                        &mut out,
                    )?;
                    if carry_scope {
                        part_scope.carry_into(&mut out);
                    }
                    ClauseCarrier::held(out)
                } else {
                    let outer_scope = part_scope.to_owned_scope();
                    let mapped = stream.map_batches(
                        move |batch| {
                            let mut out = Vec::new();
                            eval_conditional_into(
                                graph,
                                batch,
                                &cond_branches,
                                params,
                                qctx,
                                Scope::from(outer_scope.as_ref()),
                                &mut out,
                            )?;
                            if carry_scope {
                                Scope::from(outer_scope.as_ref()).carry_into(&mut out);
                            }
                            Ok(out)
                        },
                        record,
                    );
                    ClauseCarrier::Stream(defer_produced(mapped, metrics_tick))
                }
            }
            Clause::Foreach {
                variable,
                list,
                clauses,
                ..
            } => {
                let spec = ForeachSpec {
                    variable,
                    list,
                    clauses,
                };
                let scope = current_scope(&self.working, self.base_scope);
                let foreach = foreach_from_stream(
                    ctx,
                    carrier.into_stream()?,
                    spec,
                    scope,
                    record,
                    move |seed, scope| {
                        run_nested_clauses(
                            ctx.graph,
                            clauses,
                            ctx.params,
                            vec![seed],
                            qctx,
                            scope,
                            EmptyKeylessAgg::Identity,
                        )
                        .map(drop)
                    },
                )?;
                ClauseCarrier::Stream(defer_produced(foreach, metrics_tick))
            }
            Clause::Use { .. } => ClauseCarrier::Stream(carrier.into_stream()?),
            Clause::Match { .. } => {
                let arm = exec_match_arm(
                    ctx,
                    carrier.into_stream()?.drain()?,
                    clauses,
                    i,
                    self.slots,
                    current_scope(&self.working, self.base_scope),
                    self.empty_keyless_agg,
                    self.profile,
                )?;
                self.last_result = arm.last_result.or(self.last_result.take());
                frame.skip = arm.skip;
                frame.ladder = arm.ladder;
                if let Some(tick) = metrics_tick.as_mut() {
                    tick.streamed = arm.streamed;
                }
                arm.carrier
            }
            Clause::Merge {
                pattern,
                on_create,
                on_match,
                ..
            } => ClauseCarrier::Stream(write_and_defer(
                carrier.into_stream()?,
                record,
                |rows| exec_merge(graph, rows, pattern, on_create, on_match, params),
                metrics_tick,
            )),
            Clause::Delete {
                detach,
                expressions,
                ..
            } => ClauseCarrier::held(exec_delete(
                graph,
                carrier.into_stream()?.drain()?,
                *detach,
                expressions,
                params,
            )?),
            Clause::Set { items, .. } => ClauseCarrier::Stream(write_and_defer(
                carrier.into_stream()?,
                record,
                |rows| exec_set(graph, rows, items, params),
                metrics_tick,
            )),
            Clause::Remove { items, .. } => ClauseCarrier::Stream(write_and_defer(
                carrier.into_stream()?,
                record,
                |rows| exec_remove(graph, rows, items, params),
                metrics_tick,
            )),
            Clause::Unwind { expression, alias } => {
                let feed = unwind_feed(
                    ctx,
                    &clauses[i + 1..],
                    carrier.into_stream()?,
                    expression,
                    alias,
                    record,
                );
                ClauseCarrier::Stream(park_and_defer(feed, metrics_tick))
            }
            Clause::Call {
                name,
                args,
                yield_items,
                optional,
                where_clause,
                ..
            } => {
                let part_scope = current_scope(&self.working, self.base_scope);
                match exec_call_clause(
                    ctx,
                    carrier.into_stream()?,
                    CallSpec {
                        name,
                        source: args,
                        yield_items,
                        optional: *optional,
                        where_clause: where_clause.as_ref(),
                    },
                    CallPipeline {
                        record,
                        parks: projection_follows(clauses.get(i + 1)),
                        terminal: i + 1 == clauses.len(),
                    },
                    || scope_names_before_call(graph, &clauses[..i], part_scope),
                )? {
                    CallClauseOut::Ran {
                        rows: call_rows,
                        result: call_result,
                    } => {
                        self.last_result = call_result.or(self.last_result.take());
                        ClauseCarrier::held(call_rows)
                    }
                    CallClauseOut::Parked(feed) => {
                        ClauseCarrier::Stream(park_and_defer(feed, metrics_tick))
                    }
                }
            }
            Clause::With { .. } => {
                let spec = ProjectionFields::of_projection(clause)?;
                let downstream_limit = downstream_has_limit(&clauses[i + 1..]);
                let mode = if maps_each_row(&spec) {
                    StreamingProjection::MappingWith { downstream_limit }
                } else {
                    StreamingProjection::BreakingWith
                };
                match carrier.into_streaming_or_project(mode, RowStream::is_held, RowStream::held) {
                    StreamOrProject::Stream { stream, source } => {
                        ClauseCarrier::Stream(defer_produced(
                            stream_with(
                                ctx,
                                stream,
                                &spec,
                                current_scope(&self.working, self.base_scope),
                                record,
                                source,
                                downstream_limit,
                            )?,
                            metrics_tick,
                        ))
                    }
                    StreamOrProject::Project(carrier) => {
                        let mut rows = project_clause(
                            ctx,
                            carrier,
                            &spec,
                            false,
                            current_scope(&self.working, self.base_scope),
                            self.empty_keyless_agg,
                            metrics_tick,
                        )?;
                        current_scope(&self.working, self.base_scope).carry_into(&mut rows);
                        ClauseCarrier::held(rows)
                    }
                }
            }
            Clause::Return { items, .. } => {
                let spec = ProjectionFields::of_projection(clause)?;
                let part_scope = current_scope(&self.working, self.base_scope);
                let carrier = match &mut self.terminal {
                    Terminal::Stream(sink) => match carrier.into_streaming_or_project(
                        StreamingProjection::TerminalReturn,
                        RowStream::is_held,
                        RowStream::held,
                    ) {
                        StreamOrProject::Stream { stream, source } => {
                            self.last_result = Some(stream_terminal_return(
                                ctx,
                                stream,
                                sink,
                                &TerminalProjection {
                                    class: classed(
                                        graph,
                                        &spec,
                                        part_scope,
                                        EmptyKeylessAgg::Identity,
                                    )?,
                                    scope: part_scope,
                                    clauses,
                                },
                                source,
                            )?);
                            return Ok(ClauseCarrier::empty());
                        }
                        StreamOrProject::Project(carrier) => carrier,
                    },
                    Terminal::Land => carrier,
                };
                let mut rows = project_clause(
                    ctx,
                    carrier,
                    &spec,
                    true,
                    part_scope,
                    EmptyKeylessAgg::Identity,
                    metrics_tick,
                )?;
                if let Some(tick) = metrics_tick.take() {
                    tick.record(i, &rows, frame.ladder);
                }
                self.last_result =
                    Some(return_result(graph, items, clauses, &mut rows, part_scope)?);
                ClauseCarrier::held(rows)
            }
        })
    }
}

fn project_clause<'a>(
    ctx: ExecCtx<'a>,
    carrier: ClauseCarrier<'a>,
    spec: &ProjectionFields<'a>,
    inflate: bool,
    scope: Scope<'_>,
    empty_keyless_agg: EmptyKeylessAgg,
    tick: &mut Option<ProfileTick<'a>>,
) -> Result<Vec<Row>> {
    let (facts, input) = carrier.into_projection_input();
    let rows = project_rows(ctx, input, spec, inflate, scope, empty_keyless_agg)?;
    finish_parked_feed(facts, tick.as_mut());
    Ok(rows)
}

/// Whether the clause immediately following a multi-branch read-only
/// `Clause::Conditional` is insensitive to incoming row order, so streaming in
/// input-row order produces the same answer as branch-grouped order (ADR-0883):
/// a projection without `WHERE` or order-sensitive aggregates (`collect`) that
/// either sorts its output (`ORDER BY`) or performs an ungrouped aggregation
/// (emitting at most one row, so group landing order is not observable).
fn conditional_follower_order_insensitive(next: Option<&Clause>) -> bool {
    let Some(fields) = next.and_then(ProjectionFields::from_clause) else {
        return false;
    };
    if fields.where_clause.is_some() {
        return false;
    }
    if fields
        .items
        .iter()
        .any(|item| expr_has_order_sensitive_aggregate(&item.expr))
    {
        return false;
    }
    let ungrouped_aggregate = matches!(
        fields.group_by,
        relate_ir::GroupBy::Infer | relate_ir::GroupBy::ExplicitEmpty
    ) && !fields.items.is_empty()
        && fields
            .items
            .iter()
            .all(|item| crate::eval::is_agg_expr(&item.expr));
    !fields.order.is_empty() || ungrouped_aggregate
}

fn expr_has_order_sensitive_aggregate(expr: &relate_ir::Expr) -> bool {
    expr.any(&mut |node| {
        matches!(
            node,
            relate_ir::Expr::Function { name, .. }
                if name.with_str(relate_ir::classify_aggregate)
                    == Some(relate_ir::AggregateKind::Collect)
        )
    })
}

/// Whether `tail` reaches a non-sorting, non-aggregating `WITH`/`RETURN` with
/// `LIMIT` through zero or more row-mapping `WITH` clauses, so an upstream
/// streaming `WITH`/`FILTER` can stop early once that page is full (REL8-2878).
fn downstream_has_limit(tail: &[Clause]) -> bool {
    for clause in tail {
        let Some(fields) = ProjectionFields::from_clause(clause) else {
            return false;
        };
        if fields.order.is_empty()
            && fields.group_by.is_infer()
            && !fields.items_aggregate()
            && !fields.subclause_aggregates()
            && fields.limit.is_some()
        {
            return true;
        }
        if matches!(clause, Clause::With { .. }) && crate::exec::project::maps_each_row(&fields) {
            continue;
        }
        return false;
    }
    false
}
