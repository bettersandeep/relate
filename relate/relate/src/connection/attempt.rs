//! Statement attempt and retry leg (ADR-0504, ADR-0663, REL8-1120): prepares
//! an admitted statement, runs dispatch, settles accounting and epilogues,
//! transparently re-admits when a concurrent commit or follower reload
//! invalidated the plan before pin acquisition, and runs the optimistic-hit
//! type-error retry.

use std::collections::BTreeMap;
use std::sync::Arc;

use web_time::Instant;

use relate_error::{error_info, TYPE_ERROR_CODE};
use relate_executor::{GradeProbe, PlanMetricsSink};
use relate_parser::PreambleMode;
use relate_planner::LogicalPlan;

use super::admission::{Admission, AdmittedFacts};
use super::cache::CacheUse;
use super::outcome::{Executed, QueryOutcome};
use super::render::RenderFacts;
use super::reservation::{
    attach_receipt, retain_result_rows, ChargedPlan, LedgerState, StatementLedger,
};
use super::stream::ConsumerStream;
use super::Connection;
use crate::plan_coherence::Coherent;
use crate::profile::ProfileMetrics;
use crate::token_budget::PlanHold;
use crate::{CancelToken, Error, Result, Value};

const MAX_STALE_PLAN_RETRIES: usize = 16;

/// Where a retry leg runs its re-admission: on this thread (the worker body,
/// escalation arm, or caller-stack-asserted fast path), or on the query worker
/// (the cache-hit inline route on an unasserted thread, ADR-0663).
#[derive(Clone, Copy)]
pub(super) enum RetryHost {
    ThisThread,
    #[cfg(not(target_arch = "wasm32"))]
    Worker,
}

impl RetryHost {
    /// The retry host for the ADR-0663 cache-hit inline route: worker on
    /// native targets (unasserted caller thread), in-place on wasm32.
    #[cfg(test)]
    pub(super) fn inline_hit() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Self::Worker
        }
        #[cfg(target_arch = "wasm32")]
        {
            Self::ThisThread
        }
    }
}

struct CompletedAttempt {
    outcome: QueryOutcome,
    plan_cache: crate::PlanCacheOutcome,
}

impl CompletedAttempt {
    fn not_admitted(error: Error) -> Self {
        Self {
            outcome: QueryOutcome::not_admitted(Err(error)),
            plan_cache: crate::PlanCacheOutcome::Bypassed,
        }
    }
}

struct AttemptRun<'a, 's> {
    cypher: &'a str,
    params: &'a BTreeMap<String, Value>,
    token: &'a CancelToken,
    started: Instant,
    stream: Option<&'a mut ConsumerStream<'s>>,
}

struct CacheGrade {
    template: Arc<str>,
    hop_bounds: Arc<[relate_parser::parser::ResolvedHopParam]>,
    probe: GradeProbe,
}

enum PlanCharge {
    Serving(CacheGrade),
    Held(Option<PlanHold>),
}

struct PreparedAttempt {
    facts: AdmittedFacts,
    metrics: Option<ProfileMetrics>,
    ledger: StatementLedger,
    charge: PlanCharge,
}

impl Connection {
    /// The query body after admission (ADR-0504, REL8-1120): runs the admitted
    /// plan, transparently re-admits if a concurrent publish or follower reload
    /// invalidated the plan before pin acquisition, and applies the
    /// optimistic-hit type-error retry leg when eligible.
    pub(super) fn run_admitted(
        &mut self,
        admission: Admission,
        cypher: &str,
        params: &BTreeMap<String, Value>,
        token: &CancelToken,
        retry_host: RetryHost,
        stream: Option<&mut ConsumerStream<'_>>,
    ) -> QueryOutcome {
        let mut run = AttemptRun {
            cypher,
            params,
            token,
            started: admission.facts.started,
            stream,
        };
        let completed = match self.run_admitted_once(admission, &mut run) {
            Coherent::Ready(completed) => completed,
            Coherent::StalePlan => {
                match self.retry_on_host(retry_host, &mut run, CacheUse::Query) {
                    Ok(completed) => completed,
                    Err(e) => return QueryOutcome::not_admitted(Err(e)),
                }
            }
        };
        let stream_engaged = run.stream.as_ref().is_some_and(|stream| stream.engaged());
        let retryable = completed.plan_cache.served_from_cache()
            && !self.txn.is_open()
            && !stream_engaged
            && completed
                .outcome
                .staged_failure()
                .is_some_and(|failure| error_info(&failure.error).neo4j_code == TYPE_ERROR_CODE);
        if !retryable {
            return completed.outcome;
        }
        match self.retry_on_host(retry_host, &mut run, CacheUse::Bypass) {
            Ok(completed) => completed.outcome,
            Err(e) => QueryOutcome::not_admitted(Err(e)),
        }
    }

    fn retry_on_host(
        &mut self,
        retry_host: RetryHost,
        run: &mut AttemptRun<'_, '_>,
        cache: CacheUse,
    ) -> Result<CompletedAttempt> {
        match retry_host {
            #[cfg(not(target_arch = "wasm32"))]
            RetryHost::Worker => Self::run_on_worker(
                self.worker_slot(),
                || self.retry_admit_loop(run, cache),
                None,
            )?,
            RetryHost::ThisThread => self.retry_admit_loop(run, cache),
        }
    }

    fn retry_admit_loop(
        &mut self,
        run: &mut AttemptRun<'_, '_>,
        cache: CacheUse,
    ) -> Result<CompletedAttempt> {
        for _ in 0..MAX_STALE_PLAN_RETRIES {
            run.token.check()?;
            let admission =
                self.admit_running(run.cypher, run.params, cache, run.started, run.token)?;
            match self.run_admitted_once(admission, run) {
                Coherent::Ready(completed) => return Ok(completed),
                Coherent::StalePlan => continue,
            }
        }
        Err(Error::conflict())
    }

    fn run_admitted_once(
        &mut self,
        admission: Admission,
        run: &mut AttemptRun<'_, '_>,
    ) -> Coherent<CompletedAttempt> {
        if admission.facts.preamble == PreambleMode::Explain {
            let outcome =
                match self.explain_run(run.cypher, run.params, &RenderFacts::from(&admission)) {
                    Ok(result) => QueryOutcome::not_admitted(Ok(Executed::Rows(result))),
                    Err(e) => QueryOutcome::not_admitted(Err(e)),
                };
            return Coherent::Ready(CompletedAttempt {
                outcome,
                plan_cache: crate::PlanCacheOutcome::Bypassed,
            });
        }
        let prepared = match self.prepare_attempt(admission, run) {
            Ok(prepared) => prepared,
            Err(error) => {
                return Coherent::Ready(CompletedAttempt::not_admitted(error));
            }
        };
        let PreparedAttempt {
            facts,
            metrics,
            mut ledger,
            charge,
        } = prepared;
        let ledger_state = ledger.state();
        let settled = ledger.run_installed(|| {
            super::admit_hold();
            let profile_metrics: Option<&dyn PlanMetricsSink> =
                metrics.as_ref().map(|m| m as &dyn PlanMetricsSink);
            let params = facts.params(run.params);
            let logical = facts.plan.logical.as_ref();
            let stream = run.stream.as_deref_mut().map(|stream| {
                stream.rename_columns(super::columns::authored_renames(logical, &facts.extracted));
                stream.sink()
            });
            match self.dispatch(
                &facts,
                params,
                run.cypher,
                run.token,
                profile_metrics,
                stream,
            ) {
                Coherent::Ready(outcome) => Coherent::Ready(self.settle_attempt(
                    outcome,
                    &facts,
                    params,
                    run.cypher,
                    metrics,
                    ledger_state,
                )),
                Coherent::StalePlan => Coherent::StalePlan,
            }
        });
        let mut outcome = match settled {
            Coherent::Ready(outcome) => outcome,
            Coherent::StalePlan => return Coherent::StalePlan,
        };
        ledger.settle(&mut outcome);
        if let Ok(executed) = outcome.result.as_mut() {
            super::columns::restore_authored_column_names(
                facts.plan.logical.as_ref(),
                &mut executed.header_mut().columns,
                &facts.extracted,
            );
        }
        match charge {
            PlanCharge::Held(hold) => drop(hold),
            PlanCharge::Serving(grade) => {
                self.grade_served_execution(grade, &facts.plan.logical, &outcome);
            }
        }
        Coherent::Ready(CompletedAttempt {
            outcome,
            plan_cache: facts.timing.plan_cache,
        })
    }

    fn prepare_attempt(
        &mut self,
        admission: Admission,
        run: &AttemptRun<'_, '_>,
    ) -> Result<PreparedAttempt> {
        let Admission { facts, origin } = admission;
        let params = facts.params(run.params);
        let logical = facts.plan.logical.as_ref();
        facts.post_explain.check(params)?;
        self.write_batch_policy(logical)?;
        let reservation = self.reserve_statement(run.cypher, run.params)?;
        let charge = match self.charge_plan(origin)? {
            ChargedPlan::Served {
                template,
                hop_bounds,
            } => PlanCharge::Serving(CacheGrade {
                template,
                hop_bounds,
                probe: GradeProbe::begin(),
            }),
            ChargedPlan::Charged(hold) => PlanCharge::Held(hold),
        };
        let metrics = (facts.preamble == PreambleMode::Profile).then(ProfileMetrics::new);
        let ledger = StatementLedger::open(reservation, metrics.is_some());
        Ok(PreparedAttempt {
            facts,
            metrics,
            ledger,
            charge,
        })
    }

    fn settle_attempt(
        &self,
        mut outcome: QueryOutcome,
        facts: &AdmittedFacts,
        params: &BTreeMap<String, Value>,
        cypher: &str,
        metrics: Option<ProfileMetrics>,
        ledger_state: LedgerState,
    ) -> QueryOutcome {
        let auto_commit_write = self.auto_commit_write(facts.stamp.write_route);
        if ledger_state != LedgerState::None && !auto_commit_write {
            if let Err(error) = retain_result_rows(&outcome) {
                outcome.result = Err(error);
            }
        }
        let render_facts = || RenderFacts::from(facts);
        let mut outcome = if let Some(metrics) = metrics {
            self.profile_epilogue(outcome, &render_facts(), params, cypher, &metrics)
        } else if matches!(facts.stamp.qtype, crate::QueryType::Schema) {
            self.schema_epilogue(outcome, &render_facts(), params)
        } else {
            outcome
        };
        if ledger_state == LedgerState::Admitted {
            attach_receipt(&mut outcome);
        }
        outcome
    }

    fn grade_served_execution(
        &self,
        CacheGrade {
            template,
            hop_bounds,
            probe,
        }: CacheGrade,
        admitted_plan: &Arc<LogicalPlan>,
        outcome: &QueryOutcome,
    ) {
        let reads = probe.finish();
        if outcome.staged_failure().is_some() || outcome.result.is_err() {
            return;
        }
        crate::plan_cache::lock(&self.inner).record_grade(
            &template,
            &hop_bounds,
            admitted_plan,
            reads as f64,
        );
    }
}
