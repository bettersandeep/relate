//! The compile-time plan gates (ADR-0116 §2/§3/§4, ADR-0121 §3, ADR-0227 §1,
//! ADR-0378, ADR-0830) and the query-type/write-route
//! classification, extracted from `connection.rs` to keep it under the
//! repository's file-size budget. `Connection::plan_gate_classify` is the
//! one entry point: it plans, enforces the preview gate, validates `CALL`s,
//! enforces the 42N79 `USE`-with-administration-command gate (§2), the
//! namespace and ontology gates, and classifies the statement
//! — all under one read guard, above the EXPLAIN early-return and the
//! dispatch split, so no path can skip a gate.

mod namespace;

use std::collections::BTreeMap;

use crate::connection::Connection;
use crate::procedures::{call_is_write, plan_mutates_store, validate_calls};
use crate::{Error, Result, Value};
use relate_core::{ce_messages, ListedNamespace};
use relate_executor::{is_ontology_write_procedure, CHECKPOINT_PROCEDURE};
use relate_ir::{Clause, Query};
use relate_planner::{
    is_write, plan_with_tokens_and_safe_mode, query_type, query_type_under_guard, LogicalPlan,
    QueryType,
};

/// A statement's transaction-mixing class (ADR-0667) — the one
/// three-valued fact behind the mixing rule, shared by the admission
/// classification and the open transaction's history: an ontology write
/// call (`set`, `drop`, `apply`) is a schema update, a data update is
/// the other class, and a read or a schema command (`CREATE CONSTRAINT`,
/// …) is neither. The two non-`None` classes are mutually exclusive by
/// construction: [`Connection::gates_classify_under_guard`] refuses a
/// statement carrying both, so no stamp, history cell or gate arm ever
/// re-spells the exclusivity as a negation guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum MixClass {
    /// Neither class: a read or a schema command — a statement that
    /// records nothing into an open transaction's history.
    None,
    /// The statement calls an ontology write procedure (`set`, `drop`,
    /// `apply`) and performs no data update — a schema update in the
    /// transaction-mixing sense.
    OntologySchema,
    /// The statement performs data updates and calls no ontology write —
    /// the other side of the mixing rule. Schema commands are not data
    /// updates (the query type's `s` class excludes them).
    Data,
}

/// The metadata stamped onto every `QueryResult` at construction: the
/// namespace the statement ran in (ADR-0117 §7) and its plan-derived query
/// type (ADR-0162), plus the auto-commit write-route decision (ADR-0121:
/// statements calling a `writes`-flagged built-in such as the ontology
/// write procedures must reach the write path even when no data clause
/// classifies them as writes) and the statement's transaction-mixing
/// class (ADR-0667) — the fact the explicit-transaction arm records into
/// the open transaction's history after the statement succeeds. All are
/// resolved in `plan_gate_classify` above the EXPLAIN/dispatch split and
/// carried into `dispatch` as one bundle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResultStamp {
    pub(crate) namespace: ListedNamespace,
    pub(crate) qtype: QueryType,
    pub(crate) write_route: bool,
    /// Whether the statement calls `db.checkpoint` (ADR-0839): the gate
    /// admitted it as the whole statement, and dispatch runs the checkpoint
    /// before the executor answers the row.
    pub(crate) calls_checkpoint: bool,
    pub(crate) terminates_transactions: bool,
    /// The statement's transaction-mixing class (ADR-0667) — exclusive
    /// by construction (see [`MixClass`]).
    pub(crate) mix_class: MixClass,
}

/// Plan-intrinsic gate facts captured once when a cached plan passes
/// `gates_classify_compiling_under_guard` (and refreshed on re-plan).
/// The variant encodes which plan-wide walks a cache hit may skip. The
/// query type is never stored: it depends on the statement's own literals
/// (a constant-false predicate), so a hit stamps `Read` when the plan has
/// no data write and derives it from the run's params otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CachedGateFacts {
    /// Plan contains at least one `CALL` procedure: cache hits must run the
    /// live procedure-registry and call-gate sequence (ADR-0162).
    HasCalls,
    /// Plan contains no `CALL` procedures: its intrinsic facts are fixed for
    /// the lifetime of the immutable `LogicalPlan`, so cache hits skip the
    /// six plan-wide walks while still running every connection-state gate.
    CallFree {
        has_in_transactions: bool,
        statement_writes: bool,
    },
}

#[cfg(test)]
impl CachedGateFacts {
    pub(crate) fn for_test() -> Self {
        Self::CallFree {
            has_in_transactions: false,
            statement_writes: false,
        }
    }
}

/// Every procedure call name in a plan (ADR-0121, ADR-0227, ADR-0378),
/// collected in clause-walk order, plus the ontology-procedure subset of
/// that list. Full descent (`walk_plan_clauses`) so a call nested in a
/// `CALL { … }` body, a `WHEN`/`ELSE` branch, a `FOREACH` body, an
/// expression subquery or a `NEXT` stage is gated and routed like a
/// top-level one.
///
/// Every call-name *gate* on this path derives from this one collection:
/// the preview gate reads [`PlanCallNames::all`], the ontology gate reads
/// both `all` (its other-write predicate) and [`PlanCallNames::ontology`],
/// and the write-route predicate reads `ontology`. Compile-time `CALL`
/// validation keeps its own clause walk by design (it validates each call
/// site, not just names); no gate re-walks the plan for names.
struct PlanCallNames {
    /// Every call name, in walk order (rendered text — the plan-gate
    /// narrative owns String).
    all: Vec<String>,
    /// The ontology-procedure subset of `all`, in walk order.
    ontology: Vec<String>,
}

/// Collect a plan's call names for the gates (ADR-0121, ADR-0227,
/// ADR-0378): the one `CALL` walk on the gate path, with the ontology
/// subset derived here too. Which names are ontology procedures, which
/// preview feature gates a name and which of them write stays with the
/// executor's canonical predicates
/// ([`relate_executor::is_ontology_procedure`],
/// [`relate_executor::procedure_preview_feature`],
/// [`relate_executor::is_ontology_write_procedure`]), so the facade and
/// the executor's `CALL` dispatch agree.
fn plan_call_names(logical: &LogicalPlan) -> PlanCallNames {
    let mut all = Vec::new();
    relate_planner::walk_plan_clauses(logical, &mut |clause| {
        if let Clause::Call { name, .. } = clause {
            // Text render: the collected procedure list is String.
            all.push(name.to_string());
        }
    });
    let ontology = all
        .iter()
        .filter(|name| relate_executor::is_ontology_procedure(name.as_str()))
        .cloned()
        .collect();
    PlanCallNames { all, ontology }
}

/// The shared form of the gates' `Option<Error>` verdict: `None` admits,
/// `Some` is the statement's rejection.
fn passes(verdict: Option<Error>) -> Result<()> {
    verdict.map_or(Ok(()), Err)
}

impl Connection {
    /// Plan, preview gate, compile-time CALL validation, the namespace gate
    /// and the query-type classification, under one read guard: all of them
    /// read `graph.procedures` through the `GraphCell` deref, whose contract
    /// requires a read guard or a live pin (a follow reload may `replace`
    /// the graph otherwise, ADR-0137). The guard is dropped before
    /// dispatch, so admission semantics are unchanged. The preview gate
    /// precedes compile-time CALL validation and the namespace gates on
    /// every path (ADR-0378); CALL validation in turn precedes the
    /// namespace gates, so a doubly-invalid statement reports the procedure
    /// error. All run exactly once here, above the EXPLAIN early-return and
    /// the normal dispatch, so no future early-return path can skip them.
    /// ADR-0503: the plan step and the gate/classification step are named
    /// separately ([`Self::gates_classify_under_guard`]) because the plan cache's hit
    /// path enters between them — a cached plan skips the planning but
    /// runs every one of these gates, per statement, from the cached plan.
    pub(crate) fn plan_gate_classify(
        &self,
        query: Query,
        params: &BTreeMap<String, Value>,
        safe_mode: bool,
    ) -> Result<(crate::plan_coherence::AdmittedPlan, ResultStamp)> {
        let read = self.inner.read_guard()?;
        let stamps = crate::plan_coherence::PlanStamps::read_under_guard(&self.inner, &read);
        let (logical, _, stamp, _) = self.plan_and_classify_under_guard(
            &read,
            query,
            params,
            crate::stats::ValuePricing::FromValues,
            safe_mode,
        )?;
        let has_absent_tokens = crate::plan_footprint::plan_has_absent_tokens(&logical);
        let coherence = crate::plan_coherence::PlanCoherence {
            stamps,
            has_absent_tokens,
        };
        let plan =
            crate::plan_coherence::AdmittedPlan::new(std::sync::Arc::new(logical), coherence);
        Ok((plan, stamp))
    }

    /// Plan and classify under one [`relate_core::AutoLiteralGuard`] so
    /// `$__AUTO_*__` parameters are installed and cloned at most once across
    /// both phases.
    pub(crate) fn plan_and_classify_under_guard(
        &self,
        read: &crate::shared::ReadGuard<'_>,
        query: Query,
        params: &BTreeMap<String, Value>,
        pricing: crate::stats::ValuePricing,
        safe_mode: bool,
    ) -> Result<(LogicalPlan, Option<u64>, ResultStamp, CachedGateFacts)> {
        let _auto = relate_core::AutoLiteralGuard::install(params);
        let (logical, key_stats_epoch) =
            self.plan_stamped_with_active_auto_literals(read, query, params, pricing, safe_mode)?;
        let (stamp, facts) =
            self.gates_classify_compiling_with_active_auto_literals(read, &logical, params)?;
        Ok((logical, key_stats_epoch, stamp, facts))
    }

    /// The planning half of [`Self::plan_gate_classify`], under the
    /// caller's read guard: ADR-0218 — the planner stays pure;
    /// cardinalities come from this store, read under the plan read
    /// guard. A `USE` retarget still plans against the home store
    /// (ADR-0218 Consequences). The one canonical construction
    /// (ADR-0218) every plan read site builds — see GraphPatternStats::new.
    pub(crate) fn plan_under_guard(
        &self,
        read: &crate::shared::ReadGuard<'_>,
        query: Query,
        params: &BTreeMap<String, Value>,
    ) -> Result<LogicalPlan> {
        self.plan_stamped_under_guard(read, query, params, crate::stats::ValuePricing::FromValues)
            .map(|(plan, _)| plan)
    }

    /// [`Self::plan_under_guard`] plus the plan cache's second freshness
    /// stamp: the per-key statistics epoch the plan was priced at, or
    /// `None` when planning never consulted the statistics (such a plan
    /// has nothing to go stale there, so the cache never compares it). The
    /// epoch is read BEFORE planning, under the same publication read
    /// guard: a publication that lands while the plan is built moves the
    /// epoch past the stamp, so the entry replans once, never the reverse.
    pub(crate) fn plan_stamped_under_guard(
        &self,
        read: &crate::shared::ReadGuard<'_>,
        query: Query,
        params: &BTreeMap<String, Value>,
        pricing: crate::stats::ValuePricing,
    ) -> Result<(LogicalPlan, Option<u64>)> {
        // Same bound-literal window the parameterized parse uses, so a
        // float slice bound fails here the way the original literal does.
        let _auto = relate_core::AutoLiteralGuard::install(params);
        self.plan_stamped_with_active_auto_literals(read, query, params, pricing, false)
    }

    fn plan_stamped_with_active_auto_literals(
        &self,
        read: &crate::shared::ReadGuard<'_>,
        query: Query,
        params: &BTreeMap<String, Value>,
        pricing: crate::stats::ValuePricing,
        safe_mode: bool,
    ) -> Result<(LogicalPlan, Option<u64>)> {
        let mut is_write_proc = |name: &str| call_is_write(self.inner.graph.get(read), name);
        let stats = crate::stats::GraphPatternStats::new(self.inner.graph.get(read), params)
            .with_pricing(pricing);
        // The store's `Graph`, the token resolver.
        let graph: &relate_executor::Graph = self.inner.graph.get(read);
        let epoch = graph.key_stats_epoch();
        #[cfg(test)]
        self.consult_key_stats_for_test(&stats);
        let plan =
            plan_with_tokens_and_safe_mode(query, &mut is_write_proc, &stats, graph, safe_mode)?;
        Ok((plan, stats.consulted_key_stats().then_some(epoch)))
    }

    /// Tests only: consult the statistics of the store's configured
    /// `(label, property)` pair, the way a planner rung will.
    #[cfg(test)]
    fn consult_key_stats_for_test(&self, stats: &crate::stats::GraphPatternStats<'_>) {
        use relate_planner::PatternStats;
        let pair = self.inner.test_plan_consult.lock().unwrap().clone();
        if let Some((label, property)) = pair {
            let nl = relate_names::unresolved::<relate_names::LabelId>(
                relate_names::SmallName::from_name(&label),
            );
            let np = relate_names::unresolved(relate_names::SmallName::from_name(&property));
            let _ = stats.key_stats(&nl, &np);
        }
    }

    /// The plan's token footprint and the per-token counts it was planned
    /// against (ADR-0687), under the caller's read guard: the same
    /// [`crate::stats::GraphPatternStats`] construction (ADR-0218) the
    /// plan was compiled with, so a recorded count is the one the planner
    /// was told. The caller holds the guard across both the plan and this
    /// capture, so no commit can publish between them.
    pub(crate) fn footprint_under_guard(
        &self,
        read: &crate::shared::ReadGuard<'_>,
        plan: &LogicalPlan,
        params: &BTreeMap<String, Value>,
        pricing: crate::stats::ValuePricing,
    ) -> crate::plan_footprint::PlanFootprint {
        let stats = crate::stats::GraphPatternStats::new(self.inner.graph.get(read), params)
            .with_pricing(pricing);
        crate::plan_footprint::plan_footprint(plan, &stats)
    }

    /// The gate-and-classification half of [`Self::plan_gate_classify`],
    /// under the caller's read guard — the one sequence every statement's
    /// admission ends with, cached plan or fresh (ADR-0503: the cache
    /// keys the plan, never the metadata). `params` are the statement's
    /// effective parameters: the caller's map plus, on a cache hit, the
    /// extracted `$__AUTO_*__` values.
    pub(crate) fn gates_classify_under_guard(
        &self,
        read: &crate::shared::ReadGuard<'_>,
        logical: &LogicalPlan,
        params: &BTreeMap<String, Value>,
    ) -> Result<ResultStamp> {
        self.gates_classify_compiling_under_guard(read, logical, params)
            .map(|(stamp, _)| stamp)
    }

    /// Classify a compiling plan (on fresh compilation or replan), capturing both
    /// the [`ResultStamp`] and the plan-intrinsic [`CachedGateFacts`].
    pub(crate) fn gates_classify_compiling_under_guard(
        &self,
        read: &crate::shared::ReadGuard<'_>,
        logical: &LogicalPlan,
        params: &BTreeMap<String, Value>,
    ) -> Result<(ResultStamp, CachedGateFacts)> {
        let _auto = relate_core::AutoLiteralGuard::install(params);
        self.gates_classify_compiling_with_active_auto_literals(read, logical, params)
    }

    fn gates_classify_compiling_with_active_auto_literals(
        &self,
        read: &crate::shared::ReadGuard<'_>,
        logical: &LogicalPlan,
        params: &BTreeMap<String, Value>,
    ) -> Result<(ResultStamp, CachedGateFacts)> {
        // The one call-name collection every gate below reads: each derives
        // its view from it instead of re-walking the plan for `CALL`s.
        let call_names = plan_call_names(logical);
        let has_calls = !call_names.all.is_empty();
        // ADR-0378: the preview gate runs BEFORE compile-time CALL
        // validation and every later gate (see `preview_gate_error`), so a
        // disabled `db.ontology.*` call reports the authored preview error
        // even when it is also malformed.
        passes(self.preview_gate_error(read, &call_names))?;
        // ADR-0116 §3: `USE` routes the statement; the planner resolved
        // the target eagerly, so the resolved target picks the graph and
        // the namespace rules it runs under. Derived once here — the one
        // spelling every namespace-consuming gate below takes as input
        // (the §4 gates, the ontology gates and the stamp).
        let namespace = self.routed_namespace(logical);
        validate_calls(self.inner.graph.get(read), logical, params)?;
        // Every builtin call resolves against the executor's registry
        // here, not first when a row evaluates it: a call the statement
        // never evaluates is refused like one it does.
        relate_executor::validate_function_calls(logical)?;
        passes(self.transaction_gate_error(logical))?;
        let calls_checkpoint = call_names
            .all
            .iter()
            .any(|name| name == CHECKPOINT_PROCEDURE);
        passes(self.checkpoint_gate_error(logical, calls_checkpoint))?;
        let terminates_transactions = relate_planner::plan_terminates_transactions(logical);
        // ADR-0116 §2/§4: admin-use and namespace gates run in one shared
        // order across both fresh compilation and call-free cache hits.
        self.run_namespace_gates(logical, namespace)?;
        // ADR-0121/ADR-0227: the ontology-procedure gates run after the §4
        // namespace gates; the ontology target text fires on `system`.
        passes(self.ontology_gate_error(read, logical, namespace, &call_names))?;
        // ADR-0162: the query type is plan-based and total, classified
        // under the same read guard, so EXPLAIN/PROFILE report the
        // wrapped statement's type without executing it. The predicate
        // reads the store's live procedure registry, so a re-registered
        // procedure re-classifies a cached plan's statement on its next
        // run — the metadata is per statement, never cached.
        let mut is_write_proc = |name: &str| call_is_write(self.inner.graph.get(read), name);
        let qtype = query_type_under_guard(logical, &mut is_write_proc);
        let ontology_schema_update = call_names
            .ontology
            .iter()
            .any(|name| is_ontology_write_procedure(name));
        let statement_writes = is_write(logical);
        let stamp = self.finish_access_and_mixing_gates(
            logical,
            namespace,
            qtype,
            calls_checkpoint,
            terminates_transactions,
            ontology_schema_update,
            statement_writes,
        )?;
        let facts = if has_calls {
            CachedGateFacts::HasCalls
        } else {
            CachedGateFacts::CallFree {
                has_in_transactions: relate_planner::plan_contains_in_transactions(logical),
                statement_writes,
            }
        };
        Ok((stamp, facts))
    }

    /// ADR-0503, REL8-3477: Classify a cached plan on a cache hit under the
    /// caller's read guard. For [`CachedGateFacts::CallFree`], the six
    /// plan-wide walks whose answers depend only on the immutable plan are
    /// skipped while every connection-state gate (`namespace`, `access_mode`,
    /// `mixing`, `in_transaction`) runs through the same ordered helpers as
    /// fresh compilation. For [`CachedGateFacts::HasCalls`], delegates to
    /// [`Self::gates_classify_under_guard`] so procedure re-registrations
    /// (ADR-0162), preview/ontology/checkpoint gates, and `validate_calls`
    /// always run live.
    pub(crate) fn gates_classify_cached_under_guard(
        &self,
        read: &crate::shared::ReadGuard<'_>,
        logical: &LogicalPlan,
        params: &BTreeMap<String, Value>,
        facts: CachedGateFacts,
    ) -> Result<ResultStamp> {
        let CachedGateFacts::CallFree {
            has_in_transactions,
            statement_writes,
        } = facts
        else {
            return self.gates_classify_under_guard(read, logical, params);
        };
        let namespace = self.routed_namespace(logical);
        if self.in_transaction() && has_in_transactions {
            return Err(ce_messages::call_in_transactions_implicit_only());
        }
        self.run_namespace_gates(logical, namespace)?;
        // `cache_insert_eligible` admits only `qtype == Read && !write_route`,
        // so every production hit has `!statement_writes` and stamps `Read`
        // without walking the plan. The `statement_writes` arm covers direct
        // callers and any future write caching: a literal-dependent dead
        // write is typed from this run's params, never its template's.
        let qtype = if statement_writes {
            let mut is_write_proc = |name: &str| call_is_write(self.inner.graph.get(read), name);
            query_type(logical, params, &mut is_write_proc)
        } else {
            QueryType::Read
        };
        let terminates_transactions = relate_planner::plan_terminates_transactions(logical);
        self.finish_access_and_mixing_gates(
            logical,
            namespace,
            qtype,
            false,
            terminates_transactions,
            false,
            statement_writes,
        )
    }

    /// The shared ADR-0116 §2/§4 routing-and-namespace gate sequence.
    fn run_namespace_gates(&self, logical: &LogicalPlan, namespace: ListedNamespace) -> Result<()> {
        // ADR-0116 §2 (2026-11-04): explicit-`USE` rejection outranks the
        // routed-namespace gate (pinned by
        // use_targeting_non_system_with_administration_command_is_rejected).
        passes(self.admin_use_gate_error(logical))?;
        // ADR-0116 §4: plan-based namespace gates (apply to EXPLAIN too).
        passes(
            self.nested_use_gate_error(logical)
                .or_else(|| self.namespace_gate_error(logical, namespace)),
        )
    }

    /// The shared ADR-0742 access-mode and ADR-0667 transaction-mixing tail,
    /// producing the statement's [`ResultStamp`].
    #[allow(clippy::too_many_arguments)]
    #[expect(clippy::fn_params_excessive_bools, reason = "predates the lint")]
    fn finish_access_and_mixing_gates(
        &self,
        logical: &LogicalPlan,
        namespace: ListedNamespace,
        qtype: QueryType,
        calls_checkpoint: bool,
        terminates_transactions: bool,
        ontology_schema_update: bool,
        statement_writes: bool,
    ) -> Result<ResultStamp> {
        passes(self.access_mode_gate_error(
            logical,
            namespace,
            calls_checkpoint,
            terminates_transactions,
        ))?;
        let mix_class = mixing_class(qtype, ontology_schema_update, statement_writes)?;
        passes(self.mixing_gate_error(mix_class))?;
        let write_route = statement_writes || ontology_schema_update;
        Ok(ResultStamp {
            namespace,
            qtype,
            write_route,
            calls_checkpoint,
            terminates_transactions,
            mix_class,
        })
    }

    /// ADR-0570: a statement carrying `CALL { … } IN TRANSACTIONS` owns its
    /// own batch commits, so it is an implicit-transaction-only shape — the
    /// same plan-time rule the ontology store ops follow below (live Neo4j
    /// 2026.10.1 raises GQLSTATUS 25N17 inside an open explicit
    /// transaction).
    fn transaction_gate_error(&self, logical: &LogicalPlan) -> Option<Error> {
        (self.in_transaction() && relate_planner::plan_contains_in_transactions(logical))
            .then(ce_messages::call_in_transactions_implicit_only)
    }

    /// ADR-0839: `db.checkpoint` is a store-level act the facade runs before
    /// the statement executes, so it is admitted only where that is
    /// meaningful: as the whole statement (an in-query call would report a
    /// checkpoint the statement's own rows never waited for), outside an
    /// explicit transaction (a checkpoint cannot publish an uncommitted
    /// overlay), and not on a connection armed [`crate::AccessMode::Read`]
    /// (it writes the store's files: its signature is `writes_files`-flagged, so the
    /// query type is a write; the access-mode gate below refuses it).
    fn checkpoint_gate_error(
        &self,
        logical: &LogicalPlan,
        calls_checkpoint: bool,
    ) -> Option<Error> {
        if !calls_checkpoint {
            None
        } else if !logical.is_standalone_call_shape() {
            Some(ce_messages::checkpoint_standalone_only())
        } else {
            self.in_transaction()
                .then(ce_messages::checkpoint_in_transaction)
        }
    }

    /// ADR-0742: the READ access-mode gate — a connection armed
    /// [`crate::AccessMode::Read`] refuses every statement that would
    /// change the graph or the catalog with the AccessMode error, naming
    /// the namespace the statement was routed to. The key is the
    /// statement's one write-attempt fact (ADR-0402 Decision 2,
    /// `plan_mutates_store`), never the query type: the classifier
    /// counts a read-only top-level `CALL { … }` and any
    /// store-registered procedure call as writes (conservative, the
    /// namespace gates' question), so keying on it would refuse reads.
    /// The fact answers for the clauses themselves over the full-descent
    /// walk (a read-only subquery body admits; the dynamic-label compat
    /// writers are refused as the write clauses the front end rewrites
    /// them into) and for calls through the effect question (a registered
    /// procedure is a static row table; the direct writes-flagged
    /// built-ins — the ontology family, `db.createLabel` — are refused).
    /// The walk runs only under the mode it answers for: the default
    /// `Write` path never pays it. The one access-mode decision point —
    /// every statement's admission runs through this gate.
    fn access_mode_gate_error(
        &self,
        logical: &LogicalPlan,
        namespace: ListedNamespace,
        calls_checkpoint: bool,
        terminates_transactions: bool,
    ) -> Option<Error> {
        // `db.checkpoint` (ADR-0839) and `TERMINATE TRANSACTIONS` write; READ refuses both.
        (self.effective_access_mode() == crate::AccessMode::Read
            && (plan_mutates_store(logical) || calls_checkpoint || terminates_transactions))
            .then(|| ce_messages::write_in_read_access_mode(namespace.namespace().as_str()))
    }

    /// The namespace a planned statement routes to: its `USE` target, or
    /// the connection's own. The one derivation every gate and refusal
    /// that names a namespace consults.
    fn routed_namespace(&self, logical: &LogicalPlan) -> ListedNamespace {
        logical.use_target.unwrap_or(self.namespace)
    }

    /// The access-mode refusal a planned statement earns on this session:
    /// the READ access mode's gate error, or the handle's own write
    /// refusal (`ensure_writable`), when the statement's plan mutates the
    /// store (`plan_mutates_store`, the one write-attempt fact). `None` for
    /// a statement that only reads, on a session that may write, or that
    /// does not plan: the caller keeps the error it already holds. Safe
    /// mode's admission refusal asks it, so a write the session may not
    /// run gets the session's error, which no policy flag lifts, ahead of
    /// the policy's.
    pub(crate) fn write_access_refusal(
        &self,
        query: Query,
        params: &BTreeMap<String, Value>,
    ) -> Option<Error> {
        let read = self.inner.read_guard().ok()?;
        let logical = self.plan_under_guard(&read, query, params).ok()?;
        let namespace = self.routed_namespace(&logical);
        if !plan_mutates_store(&logical) {
            return None;
        }
        // `calls_checkpoint` is `false`: this is asked only of a statement
        // safe mode's shape rules refused, and no rule refuses
        // `CALL db.checkpoint()`.
        self.access_mode_gate_error(&logical, namespace, false, false)
            .or_else(|| crate::ensure_writable(&self.inner).err())
    }

    /// ADR-0667: the transaction-mixing gate — the one gate that reads
    /// transaction state (its siblings above are plan-only), which is why
    /// it sits at the classification tail in
    /// [`Self::gates_classify_under_guard`], after the plan-only gates:
    /// an ontology write is a schema update, so it refuses a transaction
    /// whose history holds data updates, and a data update refuses one
    /// whose history holds an ontology write. A statement carrying both
    /// classes never reaches here — the classification refuses it with
    /// the schema-after-data text before a class exists.
    fn mixing_gate_error(&self, class: MixClass) -> Option<Error> {
        let txn = self.txn.open()?;
        match (class, txn.mix_class_performed()) {
            (MixClass::OntologySchema, MixClass::Data) => {
                Some(ce_messages::ontology_schema_after_data())
            }
            (MixClass::Data, MixClass::OntologySchema) => {
                Some(ce_messages::ontology_data_after_schema())
            }
            _ => None,
        }
    }

    /// The preview gate (ADR-0371, ADR-0378), enforced at compile time under
    /// the same read guard as the other gates. `calls` is [`plan_call_names`]'
    /// one collection: [`PlanCallNames::all`], in walk order, so the first
    /// call whose feature is disabled decides (later gated calls never
    /// outrank it) and no gate re-walks the plan for `CALL` clauses.
    /// `plan_gate_classify` calls this before `validate_calls` and the
    /// namespace/ontology gates, the ADR-0378 position: a disabled
    /// `db.ontology.*` call reports the authored preview error even when it
    /// is also malformed.
    fn preview_gate_error(
        &self,
        read: &crate::shared::ReadGuard<'_>,
        calls: &PlanCallNames,
    ) -> Option<Error> {
        let preview = self.inner.graph.get(read).preview();
        calls.all.iter().find_map(|name| {
            relate_executor::procedure_preview_feature(name)
                .and_then(|feature| preview.require(feature).err())
        })
    }
}

/// The statement's transaction-mixing class (ADR-0667). The classes are
/// mutually exclusive by construction: the match has no both arm, and a
/// statement whose ontology write call rides beside data updates
/// (`CREATE … CALL db.ontology.apply()`, either clause order, implicit or
/// explicit transaction) is refused here, at the plan gate, with the
/// schema-after-data text the transaction rule uses — the ontology write
/// is the schema update, the data clauses beside it are the data updates
/// it refuses to mix with.
///
/// The data arm masks the write bits the ontology write call itself sets
/// back out (the writers are writes-flagged, so a bare
/// `CALL db.ontology.set` classifies `w` yet is a schema update, not a
/// data update): with the call present, only a clause beside it —
/// `statement_writes`, whose procedure predicate is write-blind — turns
/// the query type's write classes into a data update.
fn mixing_class(
    qtype: QueryType,
    ontology_schema_update: bool,
    statement_writes: bool,
) -> Result<MixClass> {
    let data_update = matches!(qtype, QueryType::Write | QueryType::ReadWrite)
        && (!ontology_schema_update || statement_writes);
    match (ontology_schema_update, data_update) {
        (false, false) => Ok(MixClass::None),
        (true, false) => Ok(MixClass::OntologySchema),
        (false, true) => Ok(MixClass::Data),
        (true, true) => Err(ce_messages::ontology_schema_after_data()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AccessMode, Database};
    use relate_core::ListedNamespace;
    use relate_planner::QueryType;
    use std::collections::BTreeMap;

    fn test_conn() -> (Database, Connection) {
        let db = Database::open(":memory:").unwrap();
        let conn = db.connect().unwrap();
        (db, conn)
    }

    fn compile_plan(
        conn: &Connection,
        cypher: &str,
        params: &BTreeMap<String, Value>,
    ) -> (LogicalPlan, ResultStamp, CachedGateFacts) {
        let query = relate_front::parse_and_lower(cypher).unwrap();
        let read = conn.inner.read_guard().unwrap();
        let plan = conn.plan_under_guard(&read, query, params).unwrap();
        let (stamp, facts) = conn
            .gates_classify_compiling_under_guard(&read, &plan, params)
            .unwrap();
        (plan, stamp, facts)
    }

    /// The cached facts carry no query type: one compiled plan of a
    /// template classifies by the literals each run supplies.
    #[test]
    fn a_cached_plan_types_each_run_by_its_own_literals() {
        let (_db, conn) = test_conn();
        let literals = |a: i64, b: i64| {
            BTreeMap::from([
                ("__AUTO_INT_0__".to_string(), Value::Int(a)),
                ("__AUTO_INT_1__".to_string(), Value::Int(b)),
            ])
        };
        let query = "MATCH (n) WHERE $__AUTO_INT_0__ = $__AUTO_INT_1__ CREATE (:Z)";
        let (plan, stamp, facts) = compile_plan(&conn, query, &literals(1, 2));
        assert_eq!(stamp.qtype, QueryType::Read);
        for (a, b, want) in [
            (2, 2, QueryType::Write),
            (1, 2, QueryType::Read),
            (3, 3, QueryType::Write),
        ] {
            let stamp = conn
                .gates_classify_cached_under_guard(
                    &conn.inner.read_guard().unwrap(),
                    &plan,
                    &literals(a, b),
                    facts,
                )
                .unwrap();
            assert_eq!(stamp.qtype, want, "{a} = {b}");
        }
    }

    #[test]
    fn cached_hit_without_call_matches_uncached_across_modes_and_gates() {
        let (_db, mut conn) = test_conn();
        let params = BTreeMap::new();

        // 1. Read query
        let (read_plan, read_stamp, read_facts) =
            compile_plan(&conn, "MATCH (n) RETURN n", &BTreeMap::new());
        assert_eq!(
            read_facts,
            CachedGateFacts::CallFree {
                has_in_transactions: false,
                statement_writes: false
            }
        );
        let cached_read_stamp = conn
            .gates_classify_cached_under_guard(
                &conn.inner.read_guard().unwrap(),
                &read_plan,
                &params,
                read_facts,
            )
            .unwrap();
        assert_eq!(cached_read_stamp, read_stamp);
        assert_eq!(cached_read_stamp.qtype, QueryType::Read);
        assert!(!cached_read_stamp.write_route);
        assert_eq!(cached_read_stamp.mix_class, MixClass::None);

        // 2. Write query
        let (write_plan, write_stamp, write_facts) =
            compile_plan(&conn, "CREATE (n:Test {x: 1})", &BTreeMap::new());
        assert_eq!(
            write_facts,
            CachedGateFacts::CallFree {
                has_in_transactions: false,
                statement_writes: true
            }
        );
        let cached_write_stamp = conn
            .gates_classify_cached_under_guard(
                &conn.inner.read_guard().unwrap(),
                &write_plan,
                &params,
                write_facts,
            )
            .unwrap();
        assert_eq!(cached_write_stamp, write_stamp);
        assert_eq!(cached_write_stamp.qtype, QueryType::Write);
        assert!(cached_write_stamp.write_route);
        assert_eq!(cached_write_stamp.mix_class, MixClass::Data);

        // 3. USE namespace
        let (use_plan, use_stamp, use_facts) =
            compile_plan(&conn, "USE system SHOW DATABASES", &BTreeMap::new());
        assert!(matches!(use_facts, CachedGateFacts::CallFree { .. }));
        let cached_use_stamp = conn
            .gates_classify_cached_under_guard(
                &conn.inner.read_guard().unwrap(),
                &use_plan,
                &params,
                use_facts,
            )
            .unwrap();
        assert_eq!(cached_use_stamp, use_stamp);
        assert_eq!(cached_use_stamp.namespace, ListedNamespace::System);

        // 4. ReadOnly access mode refusal
        conn.set_access_mode(AccessMode::Read);
        let uncached_err = conn
            .gates_classify_under_guard(&conn.inner.read_guard().unwrap(), &write_plan, &params)
            .unwrap_err();
        let cached_err = conn
            .gates_classify_cached_under_guard(
                &conn.inner.read_guard().unwrap(),
                &write_plan,
                &params,
                write_facts,
            )
            .unwrap_err();
        assert_eq!(uncached_err.to_string(), cached_err.to_string());
        conn.set_access_mode(AccessMode::Write);

        // 5. Explicit transaction mixing refusal
        conn.begin().unwrap();
        conn.txn
            .open()
            .unwrap()
            .record_statement_class(MixClass::OntologySchema);
        let uncached_mix_err = conn
            .gates_classify_under_guard(&conn.inner.read_guard().unwrap(), &write_plan, &params)
            .unwrap_err();
        let cached_mix_err = conn
            .gates_classify_cached_under_guard(
                &conn.inner.read_guard().unwrap(),
                &write_plan,
                &params,
                write_facts,
            )
            .unwrap_err();
        assert_eq!(uncached_mix_err.to_string(), cached_mix_err.to_string());
        assert_eq!(
            uncached_mix_err.to_string(),
            relate_core::ce_messages::ontology_data_after_schema().to_string()
        );
        conn.rollback().unwrap();
    }

    #[test]
    fn cached_hit_with_call_reflects_live_procedure_registration() {
        let (db, conn) = test_conn();
        let params = BTreeMap::new();

        // Compile a query calling built-in read-only procedure `db.labels`
        let label_q = "CALL db.labels() YIELD label RETURN label";
        let (plan, stamp1, facts) = compile_plan(&conn, label_q, &BTreeMap::new());
        assert_eq!(facts, CachedGateFacts::HasCalls);
        assert_eq!(stamp1.qtype, QueryType::Read);

        // Register custom procedure `db.labels` into the store's procedure registry.
        // `call_is_write` checks `graph.has_procedure("db.labels")`, which is now true.
        db.register_procedure(relate_executor::Procedure {
            name: "db.labels".to_string(),
            arg_names: vec![],
            arg_types: vec![],
            yield_names: vec!["label".to_string()],
            rows: vec![],
        })
        .unwrap();

        // On cached hit, `gates_classify_cached_under_guard` sees `facts.has_calls == true`
        // and delegates live to `gates_classify_under_guard`, reflecting the new procedure
        // classification (ADR-0162).
        let stamp2 = conn
            .gates_classify_cached_under_guard(
                &conn.inner.read_guard().unwrap(),
                &plan,
                &params,
                facts,
            )
            .unwrap();
        assert_eq!(stamp2.qtype, QueryType::ReadWrite);
        assert_ne!(stamp1.qtype, stamp2.qtype);
    }
}
