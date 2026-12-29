//! The EXPLAIN/PROFILE render stage of a statement (ADR-0344/0345 phase
//! 2, ADR-0359): the result builders that turn an admitted plan into a
//! rendered EXPLAIN result or a PROFILE-enriched one — extracted from
//! `dispatch.rs` so that module keeps the admission → reservation →
//! dispatch path its doc describes, and this one owns the render
//! lifecycle beside the `crate::explain`/`crate::profile` machinery it
//! drives.

use std::collections::BTreeMap;
use std::time::Duration;
use web_time::Instant;

use super::admission::{Admission, AdmittedFacts};
use super::outcome::{Executed, QueryOutcome};
use super::Connection;
use crate::explain;
use crate::phase_timing::TimingStamp;
use crate::{QueryResult, Result, Value};
use relate_planner::LogicalPlan;

/// The render stage's read-only view of the admission (REL8-1946): every
/// fact the EXPLAIN/PROFILE render paths consume, as ONE named carrier —
/// the connection module's stage hand-off convention (`DispatchCtx`,
/// `AdmitClocks`, `TxnRun`) — so no render signature grows a loose fact
/// clump or an argument-count suppression, and the stage has one shape
/// end to end. The echo's preamble mode rides the carrier from the
/// admission's own parsed preamble — one fact, one source, so it cannot
/// arrive wrong: the dispatch's EXPLAIN branch is guarded by it, the
/// PROFILE epilogue runs only under it, and `Connection::classify` hands
/// it whatever preamble the bare statement parsed to.
pub(super) struct RenderFacts<'a> {
    pub(super) logical: &'a LogicalPlan,
    pub(super) admin: bool,
    pub(super) namespace: relate_core::ListedNamespace,
    /// ADR-0221's statement clock and the admission's measured timing —
    /// the EXPLAIN render stamps its result from them.
    pub(super) started: Instant,
    pub(super) timing: crate::phase_timing::AdmissionTiming,
    /// The stamp's plan-derived query type (ADR-0162), for the render's
    /// header.
    pub(super) qtype: crate::QueryType,
    /// The stamp's write route, for the render's header.
    pub(super) write_route: bool,
    /// The preamble keyword the statement echo strips (ADR-0359): the
    /// admission's parsed preamble, so a bare statement keeps its text
    /// whole and a caller-typed `EXPLAIN`/`PROFILE` strips its own
    /// keyword.
    pub(super) echo: relate_parser::PreambleMode,
    /// Pre-rewrite notification inputs captured at admission before
    /// restated-projection rewriting substitutes them.
    pub(super) pre_rewrite_notices: &'a crate::statement_notifications::PreRewriteNotices,
}

impl<'a> From<&'a AdmittedFacts> for RenderFacts<'a> {
    fn from(facts: &'a AdmittedFacts) -> Self {
        Self {
            logical: facts.plan.logical.as_ref(),
            admin: facts.admin,
            namespace: facts.stamp.namespace,
            started: facts.started,
            timing: facts.timing,
            qtype: facts.stamp.qtype,
            write_route: facts.stamp.write_route,
            echo: facts.preamble,
            pre_rewrite_notices: &facts.pre_rewrite_notices,
        }
    }
}

impl<'a> From<&'a Admission> for RenderFacts<'a> {
    fn from(admission: &'a Admission) -> Self {
        Self::from(&admission.facts)
    }
}

impl Connection {
    /// The EXPLAIN stage: plan, compile-time validate and render the wrapped
    /// statement without executing it. The notification facts read the same
    /// view the statement would run against (ADR-0363 decision 5) — an
    /// explicit transaction's scratch writes included. The echo strips the
    /// admission's own parsed preamble keyword (`facts.echo`).
    pub(super) fn explain_run(
        &self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        facts: &RenderFacts<'_>,
    ) -> Result<QueryResult> {
        // LABS-832: the EXECUTE phase of an EXPLAIN run — the plan render,
        // this path's execute-equivalent stage (the wrapped statement never
        // executes). The window opens here; the stamp itself is taken by
        // the builder after the render (its header construction, below the
        // tree and notification derivation), so the render's cost lands in
        // the EXECUTE arm and the ADR-0221 total — never between phases.
        // The stamping policy itself is spelled once, in
        // `TimingStamp::stamped` (phase_timing.rs).
        let execute_started = Instant::now();
        // The estimates (ADR-0218) read the store under a read guard, like
        // the plan's own admission above.
        let _read = self.inner.read_guard()?;
        let view = self.notification_view(&_read, facts);
        let stats = crate::stats::GraphPatternStats::new(self.inner.graph.get(&_read), params);
        let timing = || {
            // LABS-1120: the EXPLAIN path carves nothing out of its
            // execute-equivalent stage — the render IS the result
            // generation (the tree, the notifications and the header all
            // build inside it) — so the result-generation sub-window is
            // the true zero, and the fine parse sub-split and the
            // plan-cache outcome ride from the admission like every
            // other path's.
            let tail = Instant::now();
            TimingStamp::stamped(
                facts.started,
                tail,
                crate::phase_timing::DispatchWindows {
                    execute: tail.duration_since(execute_started),
                    result_generation: Duration::ZERO,
                },
                facts.timing,
            )
        };
        // The statement-scoped half is fallible (it reads the catalog);
        // EXPLAIN fails with the read's own error rather than silently
        // dropping notes — PROFILE's epilogue settles the same derive with
        // the opposite policy at its own boundary.
        let statement = explain::NotificationInputs {
            view: &view,
            params,
            pre_rewrite: facts.pre_rewrite_notices,
        }
        .derive(facts.logical)?;
        Ok(explain::explain_result(
            facts.logical,
            facts.namespace.into(),
            facts.qtype,
            facts.write_route,
            timing,
            &stats,
            explain::statement_echo(cypher, facts.echo),
            statement,
        ))
    }

    /// The PROFILE epilogue: append the profiled plan and its statistics to
    /// a finished result. A failed statement stays failed — PROFILE adds
    /// nothing to a staged execution failure. The epilogue input is
    /// non-optional: `run_admitted_once` calls this only for a PROFILE
    /// statement, so the common case skips the call instead of threading
    /// a `None` through it.
    pub(super) fn profile_epilogue(
        &self,
        outcome: QueryOutcome,
        facts: &RenderFacts<'_>,
        params: &BTreeMap<String, Value>,
        cypher: &str,
        metrics: &crate::profile::ProfileMetrics,
    ) -> QueryOutcome {
        // One signature, one carrier: the admission-derived facts ride as
        // the `RenderFacts` bundle this module defines (REL8-1946) — the
        // stage hand-off convention — and the dependency stays one-way
        // (dispatch imports the carrier from here, never the reverse).
        let QueryOutcome { result, admitted } = outcome;
        let result = match result {
            Ok(Executed::Rows(result)) => Ok(Executed::Rows(
                self.profile_enrich(facts, params, cypher, metrics, result),
            )),
            failed => failed,
        };
        QueryOutcome { result, admitted }
    }

    /// The plain-run schema epilogue (ADR-0876): a `CREATE`/`DROP` of an
    /// index or constraint that applied no schema change carries the same
    /// `00NA0`-`00NA2` notification its `EXPLAIN` derives. A statement that
    /// applied a change reads the catalog it just changed, so it is skipped
    /// here; a failed derivation keeps the finished result un-annotated
    /// (the ADR-0319 policy `profile_enrich` states).
    pub(super) fn schema_epilogue(
        &self,
        outcome: QueryOutcome,
        facts: &RenderFacts<'_>,
        params: &BTreeMap<String, Value>,
    ) -> QueryOutcome {
        let QueryOutcome { result, admitted } = outcome;
        let result = match result {
            Ok(Executed::Rows(result)) if !result.effect.applied() => {
                // Same policy as `profile_enrich`: a refused guard or a
                // failed derivation keeps the finished result un-annotated.
                let notes = self.inner.read_guard().ok().and_then(|read| {
                    let view = self.notification_view(&read, facts);
                    crate::statement_notifications::schema_statement_notifications(
                        facts.logical,
                        &view,
                        params,
                    )
                    .ok()
                });
                Ok(Executed::Rows(match notes {
                    Some(found) if !found.is_empty() => result.with_run_notifications(found),
                    _ => result,
                }))
            }
            other => other,
        };
        QueryOutcome { result, admitted }
    }

    /// Enrich one finished PROFILE result with the estimate tree. It reads
    /// the store for the tree's estimates (ADR-0218) under a fresh read
    /// guard — execution has finished, so this guard cannot nest a dispatch
    /// one.
    ///
    /// The enrichment is a **rendering detail and never discards the
    /// finished result** (ADR-0319: the statement admitted its read and
    /// its rows came off its own pinned snapshot): a refused guard or a
    /// failed notification derivation keeps the rows un-enriched — one
    /// policy, stated here, at its two fallback sites.
    fn profile_enrich(
        &self,
        facts: &RenderFacts<'_>,
        params: &BTreeMap<String, Value>,
        cypher: &str,
        metrics: &crate::profile::ProfileMetrics,
        result: QueryResult,
    ) -> QueryResult {
        let Some(_read) = self.inner.read_guard().ok() else {
            return result;
        };
        let view = self.notification_view(&_read, facts);
        let statement = match (explain::NotificationInputs {
            view: &view,
            params,
            pre_rewrite: facts.pre_rewrite_notices,
        })
        .derive(facts.logical)
        {
            Ok(statement) => statement,
            Err(_) => return result,
        };
        let stats = crate::stats::GraphPatternStats::new(self.inner.graph.get(&_read), params);
        explain::profile_result(
            facts.logical,
            metrics,
            result,
            &stats,
            // This path is reached only under the PROFILE epilogue, so the
            // carrier's echo mode is the PROFILE keyword it strips here.
            explain::statement_echo(cypher, facts.echo),
            statement,
        )
    }
}
