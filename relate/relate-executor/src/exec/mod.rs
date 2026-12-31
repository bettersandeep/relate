//! Query execution entry points, plan folding, and the `exec/` submodule
//! wiring.

use std::collections::BTreeMap;

use relate_core::{CancelToken, Error, QueryClockGuard, Result, Value};
use relate_ir::{Clause, LabelExpr, PathPattern};
use relate_names::{SmallName, Token};
use relate_planner::{clause_mutates_store, clause_writes_store, plan_any_clause, LogicalPlan};

use crate::ctx::PartStrategies;
use crate::metrics::PlanMetricsSite;
use crate::row::Row;

// The instrumentation cluster (LABS-448's extraction) — one private
// module, re-exported here so the walkers' `super::` paths keep working:
// the store-read counters and the walk-start slot. The phase clocks live
// in `crate::ctx` (LABS-668), the lowest module both walk engines share.
mod profiling;
use crate::graph::{Graph, QueryStats, SchemaSnapshot};
use crate::overlay::ExecGraph;
use crate::procedure_registry::call_writes_store;
use crate::StatementEffect;
pub(crate) use profiling::{
    arm_store_profiling, combine_path, combine_path_guard, count_frontier, count_fulltext_scan,
    count_hop_expands, count_neighbor_walks, count_vector_scan, count_zone_skip,
    fulltext_scan_counters, note_combine_fused, note_combine_source, record_memos,
    record_walk_start, restore_store_profiling, take_combine_profile, take_walk_start,
    vector_scan_counters, CombinePathGuard, DeltaSnapshot, StageDelta, WalkStartSwap, WalkTallies,
};
#[cfg(test)]
pub(crate) use profiling::{
    disarm_store_profiling, memo_counters, take_frontier_counters, take_hop_expands,
    take_neighbor_walks, take_node_reads, take_zone_skips,
};

pub(crate) mod agg_fold;
pub(crate) mod aggregate;
pub(crate) mod batch;
pub(crate) mod batch_tail;
pub(crate) mod bulk;
pub(crate) mod call;
pub(crate) mod candidates;
pub(crate) mod catalog;
pub(crate) mod catalog_schema;
pub(crate) mod catalog_show;
pub(crate) mod chain_dp;
#[cfg(test)]
mod chain_dp_tests;
mod closed_conjuncts;
pub(crate) mod create_admission;
mod cross_filter_prepared;
// ADR-0468's SoA chunk type layer: the types, the conversion, and the
// operator-serving constructions the batch chain (exec/batch.rs) reads.
pub(crate) mod chunk;
pub(crate) mod classification;
mod clause_arms;
#[cfg(test)]
mod closed_expression_tests;
pub(crate) mod completion;
pub(crate) mod compose;
mod conditional_branches;
pub(crate) mod constraint_validation;
pub use constraint_validation::{
    deferred_existence_owed, graph_type_violation, validate_deferred_existence, GraphTypeViolation,
};
pub(crate) mod create;
pub(crate) mod ddl;
pub(crate) mod ddl_notifications;
pub(crate) mod ddl_options;
pub(crate) mod default_lookup;
pub(crate) mod dispatch;
#[cfg(test)]
mod eager_boundary_tests;
pub(crate) mod evidence;
pub(crate) mod exists_probe;
pub(crate) mod expand;
pub(crate) mod expand_into;
#[cfg(test)]
mod expand_into_tests;
pub(crate) mod expr_safety;
#[cfg(test)]
mod expression_budget_charge_tests;
pub(crate) mod implicit_keys;
pub(crate) mod schema_conflict;

pub(crate) mod far_probe;
pub(crate) mod feed;
pub(crate) mod fold;
mod footprint;
pub(crate) mod fulltext;
pub(crate) mod gpm;
pub(crate) mod graph_type_schema;
pub(crate) mod index_key_validation;
mod load_csv;
mod match_arm;
// The plan-grade probe (ADR-0687 decision 6): private module, its two
// public types re-exported below (one public path).
mod plan_grade;
mod profile_chain;
pub(crate) mod profile_tick;
mod read;
// Composable HashJoin and SemiMasker SIP (subsuming hub_join).
pub(crate) mod join;
pub(crate) use join as hash_join;
pub(crate) use join::cross as hash_join_cross;
pub(crate) use join::semi_mask;
pub(crate) use join::varlen as hash_join_varlen;
// Frontier NFA and BFS traversal engine (ADR-0478).
pub(crate) mod frontier;
// ADR-0473 (LABS-644): the contracted traversal kernels — structural
// matcher, cost gate, chain and hub-star operators over the substrate.
pub(crate) mod degree_count;
#[cfg(test)]
mod degree_count_tests;
pub(crate) mod kernels;
pub(crate) mod ladder_facts;
pub(crate) mod match_cap;
mod match_chain;
mod match_chain_plan;
pub(crate) mod match_clause;
mod match_collector;
pub(crate) mod match_consumer;
pub(crate) mod match_folds;
mod match_stage_cache;
pub(crate) mod morsel_agg;
mod morsel_agg_driving;
mod morsel_agg_parallel;
#[cfg(test)]
mod morsel_agg_parallel_tests;
mod morsel_agg_single_node;
mod morsel_agg_top_k;
mod morsel_agg_types;
mod morsel_agg_varlen;
mod morsel_agg_zero_hop;
mod morsel_agg_zero_hop_cartesian;
mod morsel_agg_zero_hop_grouped;
pub(crate) mod morsel_cross_filter;
pub(crate) mod morsel_node_filter;
pub(crate) mod morsel_pipeline;
mod morsel_pipeline_count;
mod morsel_pipeline_sink;
mod morsel_two_hop_intersect;
mod morsel_zero_hop_kit;
pub(crate) mod named_path;
pub(crate) mod order_basis;
pub(crate) mod ordered_distinct;
pub(crate) mod ordered_source;
pub(crate) mod parallel;
mod parallel_budget;
mod rel_id_scan;
mod tracked_fold;
// The one engine fork (`match_one_path`) every per-path consumer routes
// through — the driver's pattern loop (match_clause), the hub join's
// plain-side enumeration, and the exists probe's dispatch — hoisted
// beside `expand` so every consumer imports it downward.
pub(crate) mod one_path;
pub(crate) mod order;
pub(crate) mod pattern_policies;
pub(crate) mod pivot;
pub(crate) mod post_merge;
pub(crate) mod predicate_spec;
pub(crate) mod procedure_rows;
pub(crate) mod procedures;
pub(crate) mod project;
pub(crate) mod property_defaults;
pub(crate) mod pushdown;
pub(crate) mod redo_slice;
pub(crate) mod rel_seek;
pub(crate) mod rider;
mod row_production;
#[cfg(test)]
mod row_production_tests;
pub(crate) mod scope;
mod scope_view;
pub(crate) mod search;
pub(crate) mod search_filters;
mod seeded_body;
mod seeded_count;
#[cfg(test)]
mod seeded_count_tests;
pub(crate) mod shortest_eval;
pub(crate) mod sink;
mod stage_walk;
pub(crate) mod statement_errors;
mod stats_short_circuit;
pub(crate) mod stream;
pub(crate) mod subquery_eval;
mod subquery_fold;
mod subquery_one_hop;
pub(crate) mod top_k;
pub(crate) mod union;
pub(crate) mod unwind;
pub(crate) mod vector;
pub(crate) mod walk_plans;
mod walk_sampler;
pub(crate) mod write;
pub(crate) mod write_boundary;

pub use catalog_show::catalog_create_statements;
pub use plan_grade::GradeProbe;
pub use read::{execute_read_at, execute_read_streaming_at};

/// The read path's one rejection policy: the message a `ClauseMode::Read`
/// clause loop refuses `c` with, or `None` to dispatch it. The dispatcher
/// asks once per clause, before its clause match.
///
/// The table is the planner's published per-clause answer
/// ([`clause_mutates_store`], catalog commands included: the `SHOW` family is
/// a read, a catalog DDL command is a write) plus the two shapes this layer
/// decides: `FOREACH` names itself, and `CALL { … } IN TRANSACTIONS` needs a
/// write transaction. A catalog write reaching a read run is therefore a
/// typed rejection, not a write that only the read-only scratch's panic
/// backstops.
///
/// The name states the policy, not a clause classification: it answers "does
/// the read path reject this clause, and with what message?", which is
/// narrower than the mutation question the composition rules ask
/// ([`mutates_store`]).
pub(crate) fn read_path_rejection(c: &Clause) -> Option<&'static str> {
    match c {
        Clause::Foreach { .. } => Some("internal: FOREACH on read path"),
        Clause::CallSubquery {
            in_transactions: Some(_),
            ..
        } => Some("internal: CALL IN TRANSACTIONS requires a write transaction"),
        other if clause_mutates_store(other) => Some("internal: write clause on read path"),
        _ => None,
    }
}

/// Whether one clause mutates the store — the per-clause form of
/// [`plan_mutates_store`], shared with the composition rules that ask the
/// mutation question rather than the read-admission one. The two answers
/// this layer decides below the planner table live here:
///
/// - `LOAD CSV` is `Write` in the clause table (write-*routed* by the
///   conservative access fold, ADR-0332) but only reads a file;
/// - a `CALL` is the procedure registry's writes flag
///   ([`call_writes_store`]) — a registered procedure is a static row table
///   and cannot mutate the store.
pub(crate) fn mutates_store(clause: &Clause) -> bool {
    match clause {
        Clause::Call { name, .. } => name.with_str(call_writes_store),
        other => clause_writes_store(other),
    }
}

/// Static and parameter-only pre-dispatch validation for a `MATCH` clause's
/// patterns (51N23 self-endpoint shortest-path rejection and path-selector
/// count parameter validation), shared by `MATCH` dispatch (`exec_match_arm`)
/// and the zero-row barrier lookahead (`dispatch::zero_row`).
pub(in crate::exec) fn validate_match_patterns(
    patterns: &[PathPattern],
    params: &BTreeMap<String, Value>,
) -> Result<()> {
    for pat in patterns {
        crate::shortest::reject_static_common_end_nodes(pat)?;
        gpm::validate_selector_count(pat.selector.as_ref(), params)?;
    }
    Ok(())
}

/// Whether `plan` holds a mutation operator — the statement's ADR-0402
/// Decision 2 write-attempt fact, recorded once at statement entry (before
/// any rows flow) through the canonical plan walk
/// (`relate_planner::plan_any_clause` over `walk_plan_clauses`): every
/// part, every `NEXT` stage, and every nested body the walk descends into
/// (`CALL { … }`, `WHEN`/`ELSE`, `FOREACH` bodies, expression subqueries). A
/// write inside a body that never dispatches — an empty driving row set, an
/// untaken branch — is therefore still an attempt, which is the same
/// short-circuit the empty top-level pipeline is made of. Both statement
/// boundaries that name an effect record it here — the write path and the
/// read admission — so the fact has one source on every route. The READ
/// access-mode gate (ADR-0742, `relate::gate`) asks the same question, so
/// it is exported from this module, the one that owns `mutates_store` —
/// the clause-level callback the walk applies.
///
/// The planner's [`clause_mutates_store`] answers each clause; the two shapes
/// whose answer lives at this layer are decided by [`mutates_store`], which
/// this walk applies clause by clause.
pub fn plan_mutates_store(plan: &LogicalPlan) -> bool {
    plan_any_clause(plan, &mut mutates_store)
}

/// Record on the statement's view every name the plan declares — the one
/// per-clause vocabulary ([`relate_planner::clause_declared_names`]) and every
/// VALUE definition binding, both folded over the one canonical plan
/// descent: [`relate_planner::walk_plan`]'s clause sink and binding sink
/// (the IR walk's own VALUE-binding coverage — stage, part and
/// nested-body alike), so the set is complete before any clause runs and
/// does not depend on which body has run. A name declared only in a
/// nested body is therefore declared statement-wide; no synthetic
/// column can carry it, because every synthetic prefix is chosen past
/// the declared set ([`ExecGraph::uncolliding_prefix`]). Cumulative: a
/// name dropped by a later `WITH` stays declared, since rows between
/// the two still carry it. Called only by [`ExecGraph::begin_statement`],
/// so the reset and this seeding are one operation no entry can split.
pub(crate) fn declare_plan_names(graph: &ExecGraph<'_>, plan: &LogicalPlan) {
    relate_planner::walk_plan(
        plan,
        &mut |clause| {
            let names = relate_planner::clause_declared_names(clause);
            graph.declare_names(names.iter().map(String::as_str));
        },
        &mut |_| {},
        &mut |name| {
            name.with_str(|text| graph.declare_names(std::iter::once(text)));
        },
    );
}

use dispatch::run_clauses;
use scope::{visible_keys, ExecScope, Scope};
pub(crate) use shortest_eval::{eval_shortest, ShortestAsk};
use stage_walk::walk_statement;
pub(crate) use subquery_eval::{eval_collect_query, eval_count_query, eval_exists_query};

use crate::ctx::QueryCtx;

/// The lowering duplicates a static label/type list into a `LabelExpr`
/// (`labels`/`types` carry the same names). A label expression is
/// batch-safe exactly when it is a tree of static `Label` leaves over
/// precisely those names — no wildcards, dynamics, or negation.
/// Hoisted from `exec/bulk.rs` (round 4, F-4-1): the static-mirror
/// discrimination the bulk-write recognizer and the count-only shape
/// recognizer share — one canonical helper per policy.
pub(crate) fn static_label_tree<K>(expr: &LabelExpr, names: &[(SmallName, Token<K>)]) -> bool {
    fn leaves<'a>(expr: &'a LabelExpr, out: &mut Vec<&'a SmallName>) -> bool {
        match expr {
            LabelExpr::Label(name) => {
                out.push(name);
                true
            }
            LabelExpr::And(parts) | LabelExpr::Or(parts) => {
                parts.iter().all(|part| leaves(part, out))
            }
            _ => false,
        }
    }
    let mut found = Vec::new();
    leaves(expr, &mut found)
        && found.len() == names.len()
        && found
            .iter()
            .all(|name| names.iter().any(|(n, _)| n == *name))
}

/// Whether an optional label expression is absent or static-matches
/// `names` — the one gate every label-expression-accepting recognizer
/// consults: gate on static-vs-dynamic, never on presence (round 4,
/// F-4-1/F-4-2: the raw front-lowered shape carries the static mirror,
/// and a presence gate would decline real pipeline shapes).
pub(crate) fn label_expr_ok<K>(expr: &Option<LabelExpr>, names: &[(SmallName, Token<K>)]) -> bool {
    expr.as_ref().is_none_or(|e| static_label_tree(e, names))
}

pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub stats: QueryStats,
    /// The engine's truthful write effect for this statement (ADR-0402
    /// Decision 2), named once at the statement boundary from two execution
    /// facts: whether the statement's plan holds a mutation operator (the one
    /// plan walk, [`plan_mutates_store`]) and whether any change reached the
    /// write redo since the statement's entry reset. A read therefore carries
    /// [`StatementEffect::None`]. Results built *inside* a statement (a
    /// clause's rows, a nested body's output) go through the crate-private
    /// `QueryResult::intermediate` and never spell this field: the boundary is
    /// the one place that names it. See [`StatementEffect`] for why neither
    /// the plan's query type nor the mutation counters can answer this.
    pub effect: StatementEffect,
    /// Execution-time notifications emitted during the statement (e.g.
    /// `db.ontology.set` tool validation warnings).
    pub notifications: Vec<relate_model::wire::Notification>,
}

impl QueryResult {
    /// A result a statement boundary finished, its effect named by the
    /// execution that produced it — the construction for a crate outside this
    /// one (the ADR-0209 batched bulk write is its own statement boundary and
    /// runs no clause loop). The effect always comes from
    /// [`StatementEffect`]'s own constructors, so a caller never spells a
    /// zero state at the construction site.
    pub fn finished(
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
        stats: QueryStats,
        effect: StatementEffect,
    ) -> Self {
        Self {
            columns,
            rows,
            stats,
            effect,
            notifications: Vec::new(),
        }
    }

    pub fn new(columns: Vec<String>, rows: Vec<Vec<Value>>, stats: QueryStats) -> Self {
        Self::intermediate(columns, rows, stats)
    }

    /// A result built *inside* a statement — a clause's rows, a nested
    /// body's output, a finishing projection — before the boundary names its
    /// effect.
    ///
    /// The effect starts as the unstamped read state; the statement boundary
    /// ([`execute`] on the write path, `execute_read_at` on the read path) is
    /// the one place that names it from the execution's own facts. Routing
    /// every intermediate construction through this constructor is what keeps
    /// a placeholder out of the construction sites: no clause can hand a
    /// surface an effect that claims a write applied nothing.
    pub(crate) fn intermediate(
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
        stats: QueryStats,
    ) -> Self {
        Self::finished(columns, rows, stats, StatementEffect::None)
    }
}

/// The plan, parameters, source text, and authenticated principal shared by
/// every execution entry point. `query_text` is the source text of the
/// statement (exposed as `SHOW TRANSACTIONS`' `currentQuery` column); the
/// statement's CIP-150 version preamble rides on the plan. `principal` is the
/// connection's authenticated principal (ADR-0273), read by
/// `dbms.showCurrentUser`; `None` reports the documented placeholder.
/// `Copy`: every field is a reference (or an optional reference) — the
/// commit path reuses the caller's request with its own batch-commit
/// sink attached, without rebuilding the bundle field by field.
#[derive(Clone, Copy)]
pub struct ExecRequest<'a> {
    pub plan: &'a LogicalPlan,
    pub params: &'a BTreeMap<String, Value>,
    pub query_text: &'a str,
    pub principal: Option<&'a str>,
    /// ADR-0210: per-batch durable-commit sink for `CALL { … } IN
    /// TRANSACTIONS`; `None` keeps the accumulate-to-statement-end
    /// behavior.
    pub batch_commit: Option<&'a dyn crate::ctx::BatchCommit>,
    /// ADR-0344 phase 2: the PROFILE metrics sink for the statement's own
    /// clauses; `None` on every non-PROFILE run. The dispatch loop
    /// records one entry per clause operator; nested execution strips it.
    pub plan_metrics: Option<&'a dyn crate::metrics::PlanMetricsSink>,
    /// ADR-0914: the opt-in cached physical execution plan; `None` when the
    /// feature is off, when admission declined physical lowering, or when
    /// profiling.
    pub physical: Option<&'a crate::physical::PhysicalPlan>,
    /// ADR-0948: store-wide live transaction registry for SHOW/TERMINATE TRANSACTIONS.
    pub tx_registry: Option<&'a dyn relate_engine_api::TransactionRegistry>,
    /// ADR-0948: live query progress counters mirrored during statement execution.
    pub query_progress: Option<&'a std::sync::Arc<relate_engine_api::LiveQueryProgress>>,
}

impl<'a> ExecRequest<'a> {
    /// The None-default request: no principal, no batch-commit sink, no
    /// PROFILE sink — the statement's own execution with none of the
    /// optional carriers. The one construction site for the defaults, so
    /// a new optional field lands here, not at every caller.
    pub fn new(
        plan: &'a LogicalPlan,
        params: &'a BTreeMap<String, Value>,
        query_text: &'a str,
    ) -> Self {
        Self {
            plan,
            params,
            query_text,
            principal: None,
            batch_commit: None,
            plan_metrics: None,
            physical: None,
            tx_registry: None,
            query_progress: None,
        }
    }
}

/// A read admitted at a caller-pinned timestamp: the `graph`, the pinned
/// `snapshot_ts`, and the `schema` captured together with that pin under the
/// publication read guard, plus the `request` to run and its optional
/// cooperative cancellation token (ADR-0111; `None` is never cancelled).
pub struct ReadAdmission<'a> {
    pub graph: &'a Graph,
    pub snapshot_ts: u64,
    pub schema: &'a SchemaSnapshot,
    pub request: ExecRequest<'a>,
    pub cancel: Option<&'a CancelToken>,
    /// The store's ontology document (verbatim) captured at admission
    /// (ADR-0121 §3, ADR-0227): attached to the read view like `cancel`
    /// and read by `db.ontology.get` / `db.ontology.apply`; `None` when
    /// the store holds no ontology.
    pub ontology_document: Option<&'a str>,
}

/// Execute a write-capable plan, then close the write boundary at the
/// statement scope (ADR-0172). Each call starts a fresh CSV memo even
/// when `graph` is reused across statements.
pub fn execute(graph: &ExecGraph<'_>, request: &ExecRequest<'_>) -> Result<QueryResult> {
    execute_at(graph, request, write_boundary::Boundary::Statement)
}

/// [`execute`] without the constraint validation: the statement's writes
/// stay in the redo slice the next `validate_constraints` checks. The
/// executor's own tests drive this entry (`exec::test_support`); production
/// always takes the validated one.
///
/// It is the same statement boundary, so it names the effect from its own two
/// facts rather than handing back a placeholder: a caller that stops here
/// still cannot read a read state off a statement that wrote.
#[cfg(test)]
pub(crate) fn execute_unvalidated(
    graph: &ExecGraph<'_>,
    request: &ExecRequest<'_>,
) -> Result<QueryResult> {
    execute_at(graph, request, write_boundary::Boundary::Unvalidated)
}

/// The statement entry sequence every write entry shares: run the plan,
/// close the write boundary at `scope`, then name the effect — `execute`
/// and [`execute_unvalidated`] are the two scope-selecting spellings.
/// The statement is this engine's transaction, so the graph type's
/// property default values land at its boundary — after the writes (the
/// statement's own RETURN already saw null, CE1), before the
/// post-statement constraint validation sees the defaulted properties
/// like any other write. They are writes, so they land before the
/// effect's applied fact is read (`finish_statement`).
fn execute_at(
    graph: &ExecGraph<'_>,
    request: &ExecRequest<'_>,
    scope: write_boundary::Boundary,
) -> Result<QueryResult> {
    let (result, attempted) = run_statement(graph, request)?;
    write_boundary::close_boundary(graph, scope)?;
    finish_statement(result, graph, attempted)
}

/// The private un-finished runner every write statement entry shares: the
/// per-statement resets, the entry checks, the entry facts, and the plan's
/// execution. It never names the effect and never polls the token ledger —
/// [`finish_statement`] does both, exactly once, so `execute` and
/// `execute_unvalidated` cannot stamp a statement twice.
///
/// Returns the un-finished result and the statement's write-attempt fact
/// ([`plan_mutates_store`]), recorded here before any rows flow and handed to
/// [`finish_statement`] unchanged.
fn run_statement(graph: &ExecGraph<'_>, request: &ExecRequest<'_>) -> Result<(QueryResult, bool)> {
    let entry = begin_statement_entry(graph, request)?;
    let run_part = |part_clauses: &[Clause],
                    part_seeds: Vec<Row>,
                    part_scope: Option<&ExecScope>,
                    site: Option<PlanMetricsSite<'_>>,
                    strategies: PartStrategies<'_>|
     -> Result<QueryResult> {
        let (mut rows, last) = run_clauses(
            graph,
            part_clauses,
            request.params,
            part_seeds,
            entry.ctx,
            site,
            Scope::from(part_scope),
            Some(strategies),
        )?;
        call::concluding_part_result(
            graph,
            part_clauses,
            &mut rows,
            last,
            part_scope,
            graph.stats(),
        )
    };
    let result = walk_statement(
        graph,
        request.plan,
        request.params,
        vec![entry.root],
        request.plan_metrics,
        &run_part,
    )?;
    Ok((result, entry.attempted))
}

/// The statement-entry prelude's one product: the statement's single root
/// seed row, its write-attempt fact ([`plan_mutates_store`], walked before
/// any rows flow), the [`QueryCtx`] its clauses run under, and the statement
/// scope guards (clock and membership-index scope) that must outlive the run.
struct StatementEntry<'q, 'g, 'a> {
    root: Row,
    attempted: bool,
    ctx: QueryCtx<'q>,
    /// Pins the statement's clock; never read, dropped with the entry.
    _clock: QueryClockGuard,
    /// Scopes the thread-local membership index; cleared when the entry drops.
    _membership_index: crate::eval::MembershipIndexGuard,
    /// Detaches query progress on both success and error drop paths.
    _progress: crate::overlay::QueryProgressGuard<'g, 'a>,
}

/// The prelude every statement entry runs, in one place: the one
/// statement-entry operation ([`ExecGraph::begin_statement`]) with the single
/// root row it mints, the cancellation check, the statement clock, the
/// membership-index scope, and the entry facts. Both entries pass the same
/// [`ExecRequest`] bundle, so the request's own fields are the one source of
/// the plan, the query text, the principal and the batch-commit sink — and
/// the clock is the graph's own ([`ExecGraph::transaction_clock`], `None` on
/// a read view, its transaction clock on a write view), never a parameter
/// beside the same fact.
fn begin_statement_entry<'q, 'g, 'a>(
    graph: &'g ExecGraph<'a>,
    request: &'q ExecRequest<'q>,
) -> Result<StatementEntry<'q, 'g, 'a>> {
    let root = graph.begin_statement(request.plan);
    graph.check_cancelled()?;
    let clock = QueryClockGuard::within(graph.transaction_clock());
    let membership_index = crate::eval::MembershipIndexGuard::enter();
    let attempted = plan_mutates_store(request.plan);
    let progress = graph.attach_query_progress(request.query_progress.cloned());
    let ctx = QueryCtx::new(request.query_text)
        .with_principal(request.principal)
        .with_batch_commit(request.batch_commit)
        .with_tx_registry(request.tx_registry)
        .with_query_progress(request.query_progress);
    Ok(StatementEntry {
        root,
        attempted,
        ctx,
        _clock: clock,
        _membership_index: membership_index,
        _progress: progress,
    })
}

/// Name the statement's effect, drain execution-time notifications, and finish
/// the result — the one assignment to [`QueryResult::effect`], the one
/// notification drain, and the one token-ledger poll. Every entry into a
/// statement (the write path, the unvalidated path, a read admission) runs
/// the un-finished runner and ends here exactly once, so no entry can return
/// a fabricated effect for a statement that wrote, and none stamps twice.
///
/// The two facts are taken where they are known: `attempted` from the plan
/// walk at statement entry, `applied` from the statement's own change count —
/// zeroed by the same entry reset as the stats and grown by every redo push,
/// so no baseline has to travel beside it.
pub(crate) fn finish_statement(
    mut result: QueryResult,
    graph: &ExecGraph<'_>,
    attempted: bool,
) -> Result<QueryResult> {
    graph.set_query_progress(None);
    result.effect = StatementEffect::from_facts(attempted, graph.applied_ops() > 0);
    result.notifications = graph.take_notifications();
    let result = finish_tokens(result)?;
    // ADR-0691: last, so the effect stamp and the token poll stay the
    // boundary's exactly-once steps and a refusal is only ever the cap's.
    graph.check_result_expansion(&result.rows)?;
    Ok(result)
}

fn finish_tokens(result: QueryResult) -> Result<QueryResult> {
    relate_core::tokens::poll()?;
    Ok(result)
}

pub(crate) fn result_seed_rows(result: &QueryResult) -> Vec<Row> {
    result
        .rows
        .iter()
        .map(|values| {
            result
                .columns
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    (
                        name.clone(),
                        values
                            .get(i)
                            .cloned()
                            .expect("QueryResult rows are rectangular with respect to its columns"),
                    )
                })
                .collect()
        })
        .collect()
}

/// Result of the rows' visible keys (sorted). This clones: the clause-exit
/// PROFILE tick still reads these rows. [`materialize_rows`] is the move
/// path, used once a tick has already recorded the clause.
pub(crate) fn rows_as_result(graph: &ExecGraph<'_>, rows: &[Row]) -> QueryResult {
    let mut columns = rows
        .first()
        .map(|row| visible_keys(graph, row))
        .unwrap_or_default();
    columns.sort();
    let data = rows
        .iter()
        .map(|row| {
            read_declared_columns(row, &columns, Missing::Null)
                .expect("padding a missing result column with null is infallible")
        })
        .collect();
    QueryResult::intermediate(columns, data, graph.stats())
}

/// How the one materialization loop treats a declared column the row does
/// not bind.
#[derive(Clone, Copy)]
pub(crate) enum Missing {
    /// Pad the cell with null (the CALL export policy).
    Null,
    /// A miss is the engine contract break it is — every declared column is
    /// bound by the same rule that declared it.
    Error,
}

/// One cell of a declared column under the one miss policy — the single
/// spelling both halves of the cell loop read, so the borrowed and the
/// moving read cannot disagree on what a miss means.
fn declared_cell(value: Option<Value>, column: &str, missing: Missing) -> Result<Value> {
    match (value, missing) {
        (Some(value), _) => Ok(value),
        (None, Missing::Null) => Ok(Value::Null),
        (None, Missing::Error) => Err(missing_column_error(column)),
    }
}

/// The one miss message — for [`declared_cell`] and for the arms that read a
/// column without going through the cell loop (the borrowed single-column
/// DISTINCT key), so a miss reads the same wherever it is reported.
pub(crate) fn missing_column_error(column: &str) -> Error {
    Error::internal(format!("row is missing declared result column {column:?}"))
}

/// One row's declared columns, moved out — for a caller that owns its rows
/// and does not need them again. A miss under [`Missing::Error`] is the
/// engine contract break it is.
pub(crate) fn take_declared_columns(
    row: &mut Row,
    columns: &[String],
    missing: Missing,
) -> Result<Vec<Value>> {
    columns
        .iter()
        .map(|column| declared_cell(row.take_value(column), column, missing))
        .collect()
}

/// One row's declared columns, cloned — the borrowed half of the same
/// loop, for a caller that still needs the row (a clause-exit PROFILE tick
/// has read it, a catalog row is read twice).
pub(crate) fn read_declared_columns(
    row: &Row,
    columns: &[String],
    missing: Missing,
) -> Result<Vec<Value>> {
    columns
        .iter()
        .map(|column| declared_cell(row.get(column).cloned(), column, missing))
        .collect()
}

/// The one materialization loop: move each cell of `rows` onto `columns`.
/// The source slots are left null; callers that still need the values must
/// clone (or record their metrics) before this.
fn materialize_rows_with(
    rows: &mut [Row],
    columns: &[String],
    missing: Missing,
) -> Result<Vec<Vec<Value>>> {
    rows.iter_mut()
        .map(|row| take_declared_columns(row, columns, missing))
        .collect()
}

/// Materialize `rows` onto `columns`, moving each cell and padding misses
/// with null. See [`materialize_rows_with`] for the move semantics.
pub(crate) fn materialize_rows(rows: &mut [Row], columns: &[String]) -> Vec<Vec<Value>> {
    materialize_rows_with(rows, columns, Missing::Null)
        .expect("padding a missing result column with null is infallible")
}

/// Materialize `rows` onto `columns`, moving each cell and treating a miss
/// as the engine contract break it is. The projection result path's policy.
pub(crate) fn materialize_rows_strict(
    rows: &mut [Row],
    columns: &[String],
) -> Result<Vec<Vec<Value>>> {
    materialize_rows_with(rows, columns, Missing::Error)
}

/// The rows a projection consumes: the one inter-clause stream — a held
/// container or a generator clause fused into the projection (ADR-0660) —
/// or the aggregation a producer already folded the rows into. The stream
/// is the only row-bearing form; a `Folded` feed holds no rows, so its
/// consumer finishes it (`aggregate_rows`) instead of walking it. The
/// projection pipeline's input shape lives here — the seam the dispatcher
/// (which builds one), the generator producers (which feed one) and the
/// projection and aggregation consumers (which read one) all already
/// reach; the stream machinery itself lives in [`stream`], beside this seam.
pub(crate) enum RowFeed<'a> {
    /// The one inter-clause stream: a held container, or a generator the
    /// projection is fused with.
    Held(stream::RowStream<'a>),
    /// Rows already folded into an [`aggregate::Aggregation`] by the
    /// producer: the projection only finishes it. Built by the streaming
    /// match sink.
    Folded(Box<aggregate::Aggregation<'a>>),
}

impl<'a> RowFeed<'a> {
    /// The rows already in hand, for the decisions that read the row shape
    /// before the walk starts. A generated stream has none yet.
    pub(crate) fn probe(&self) -> &[Row] {
        match self {
            RowFeed::Held(stream) => stream.probe(),
            RowFeed::Folded(_) => &[],
        }
    }
}

#[cfg(test)]
mod aggregate_avg_tests;
#[cfg(test)]
mod aggregate_charge_tests;
#[cfg(test)]
mod aggregate_footprint_tests;
#[cfg(test)]
mod aggregate_percentile_tests;
#[cfg(test)]
mod aggregate_pool_tests;
#[cfg(test)]
mod aggregate_tests;
#[cfg(test)]
mod batch_limit_tests;
#[cfg(test)]
mod batch_tests;
#[cfg(test)]
mod breaker_stream_tests;
#[cfg(test)]
mod chunk_tests;
#[cfg(test)]
mod completion_tests;
#[cfg(test)]
mod conditional_tests;
mod count_stats;
#[cfg(test)]
mod count_stats_tests;
#[cfg(test)]
mod ddl_tests;
#[cfg(test)]
mod direct_fold_tests;
#[cfg(test)]
mod distinct_cap_tests;
#[cfg(test)]
mod effect_tests;
#[cfg(test)]
mod exists_probe_tests;
#[cfg(test)]
mod exists_unbounded_contract_pins;
#[cfg(test)]
mod exists_unbounded_regression_tests;
#[cfg(test)]
mod expand_tests;
#[cfg(test)]
mod far_node_tests;
mod foreach;
#[cfg(test)]
mod foreach_tests;
#[cfg(test)]
mod gql_value_tests;
pub mod graph_stats;
#[cfg(test)]
mod graph_stats_key_tests;
#[cfg(test)]
mod graph_stats_tests;
#[cfg(test)]
mod hub_join_gate_tests;
#[cfg(test)]
mod id_seek_tests;
mod index_aggregates;
#[cfg(test)]
mod index_aggregates_tests;
#[cfg(test)]
mod integer_arg_tests;
#[cfg(test)]
mod kernels_tests;
mod label_set_groups;
#[cfg(test)]
mod label_set_groups_tests;
#[cfg(test)]
mod limit_where_tests;
#[cfg(test)]
mod match_cap_tests;
#[cfg(test)]
mod match_chain_tests;
#[cfg(test)]
mod match_fold_tests;
#[cfg(test)]
mod match_memory_tests;
#[cfg(test)]
mod morsel_agg_tests;
#[cfg(test)]
mod morsel_agg_zero_hop_tests;
#[cfg(test)]
mod morsel_pipeline_tests;
#[cfg(test)]
mod nested_eval_tests;
#[cfg(test)]
mod next_handoff_tests;
#[cfg(test)]
mod one_hop_fold_tests;
#[cfg(test)]
mod ordered_ts_cap_tests;
#[cfg(test)]
mod parallel_tests;
#[cfg(test)]
mod path_fold_lookup_tests;
#[cfg(test)]
mod path_fold_tests;
#[cfg(test)]
mod perturbation_proptest;
#[cfg(test)]
mod pivot_tests;
#[cfg(test)]
mod plan_grade_tests;
#[cfg(test)]
mod predicate_spec_tests;
#[cfg(test)]
mod procedures_tests;
#[cfg(test)]
mod profiling_tests;
#[cfg(test)]
mod project_order_error_tests;
#[cfg(test)]
mod project_tests;
#[cfg(test)]
mod pushdown_tests;
#[cfg(test)]
mod range_start_tests;
#[cfg(test)]
mod rel_list_binding_tests;
#[cfg(test)]
mod rel_seek_tests;
#[cfg(test)]
mod seek_readiness_tests;
#[cfg(test)]
mod seek_union_limit_tests;
#[cfg(test)]
mod set_labels_function_tests;
pub(crate) mod shortcut_common;
#[cfg(test)]
mod shortest_expression_tests;
#[cfg(test)]
mod shortest_path_tests;
#[cfg(test)]
mod subquery_eval_tests;
#[cfg(test)]
mod subquery_one_hop_tests;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod text_seek_tests;
#[cfg(test)]
mod walk_plans_tests;
#[cfg(test)]
mod write_tests;
