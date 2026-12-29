//! Statement dispatch (ADR-0248, ADR-0344/0345 phase 2).
//!
//! Arm routing and per-arm execution live here; the attempt and retry leg
//! lives in `attempt.rs`, the outcome vocabulary in `outcome.rs`, admission in
//! `admission.rs`, the cache in `cache.rs`, and `Connection`'s lifecycle in
//! the parent module.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use web_time::Instant;

use relate_core::ListedNamespace;
use relate_executor::{
    execute_read_at, execute_read_streaming_at, ExecGraph, ExecRequest, Graph, PlanMetricsSink,
    ReadAdmission, WriteScratch,
};

use super::admission::AdmittedFacts;
use super::attempt::RetryHost;
use super::cache::CacheUse;
use super::outcome::{ArmOutput, ArmRun, Executed, QueryOutcome};
use super::render::RenderFacts;
use super::txn::{OpenTxn, TxnRun};
use super::Connection;
use crate::commit::commit_write;
use crate::phase_timing::TimingStamp;
use crate::plan_coherence::Coherent;
use crate::{CancelToken, QueryResult, Result, Value};

struct StatementRun<'a> {
    params: &'a BTreeMap<String, Value>,
    cypher: &'a str,
    token: &'a CancelToken,
    profile_metrics: Option<&'a dyn PlanMetricsSink>,
    query_progress: Option<&'a Arc<relate_engine_api::LiveQueryProgress>>,
}

impl Connection {
    /// Build the [`ExecRequest`] shared across auto-commit write, snapshot
    /// read, and explicit-transaction execution arms.
    pub(super) fn exec_request<'a>(
        &'a self,
        plan: &'a relate_planner::LogicalPlan,
        params: &'a BTreeMap<String, Value>,
        cypher: &'a str,
        profile_metrics: Option<&'a dyn PlanMetricsSink>,
        query_progress: Option<&'a Arc<relate_engine_api::LiveQueryProgress>>,
    ) -> ExecRequest<'a> {
        ExecRequest {
            plan,
            params,
            query_text: cypher,
            principal: self.principal.as_deref(),
            batch_commit: None,
            plan_metrics: profile_metrics,
            physical: None,
            tx_registry: Some(self.inner.tx_registry.as_ref()),
            query_progress,
        }
    }
    /// The query body, run on the connection's worker thread (ADR-0259).
    pub(super) fn run_query(
        &mut self,
        cypher: &str,
        params: BTreeMap<String, Value>,
        token: &CancelToken,
        stream: Option<&mut super::stream::ConsumerStream<'_>>,
    ) -> QueryOutcome {
        let admitted = self.admit_running(cypher, &params, CacheUse::Query, Instant::now(), token);
        let admission = match admitted {
            Ok(admission) => admission,
            Err(e) => return QueryOutcome::not_admitted(Err(e)),
        };
        self.run_admitted(
            admission,
            cypher,
            &params,
            token,
            RetryHost::ThisThread,
            stream,
        )
    }

    /// The normal statement dispatch: explicit-transaction overlay,
    /// auto-commit write, or snapshot read — routed by the statement's
    /// target namespace (ADR-0116 §3, §4, §10; ADR-0117 §2).
    pub(super) fn dispatch(
        &mut self,
        facts: &AdmittedFacts,
        params: &BTreeMap<String, Value>,
        cypher: &str,
        token: &CancelToken,
        profile_metrics: Option<&dyn PlanMetricsSink>,
        stream: Option<&mut relate_executor::StreamSink<'_>>,
    ) -> Coherent<QueryOutcome> {
        let execute_started = Instant::now();
        let parse_plan_ns =
            crate::commit_timing::elapsed_nanos(facts.timing_on.then_some(facts.started));
        let logical = facts.plan.logical.as_ref();
        let (query_guard, open_txn) = match self.txn.open().map(|b| &**b) {
            Some(txn) if txn.is_explicit() => (
                self.inner.tx_registry.enter_explicit_query(
                    txn.registry_id().expect("explicit txn is registered"),
                    cypher,
                    params.clone(),
                    token.clone(),
                ),
                Some(txn),
            ),
            other => (
                self.inner.tx_registry.enter_autocommit_query(
                    facts.stamp.namespace.as_str(),
                    self.principal.as_deref(),
                    cypher,
                    params.clone(),
                    token.clone(),
                ),
                other,
            ),
        };
        let run = StatementRun {
            params,
            cypher,
            token,
            profile_metrics,
            query_progress: Some(query_guard.progress()),
        };
        let arm = if let Err(e) = self.run_checkpoint_call(facts.stamp.calls_checkpoint) {
            ArmRun::NotAdmitted(Err(e))
        } else if let Some(txn) = open_txn {
            self.txn_arm(txn, facts, &run)
                .unwrap_or_else(ArmRun::Refused)
        } else if self.auto_commit_write(facts.stamp.write_route) {
            let request = self.exec_request(
                logical,
                run.params,
                run.cypher,
                run.profile_metrics,
                run.query_progress,
            );
            match commit_write(&self.inner, &request, &facts.plan, parse_plan_ns, token) {
                Ok(Coherent::Ready((result, seq))) => {
                    ArmRun::NotAdmitted(Ok(ArmOutput::committed((result, seq))))
                }
                Ok(Coherent::StalePlan) => return Coherent::StalePlan,
                Err(e) => ArmRun::NotAdmitted(Err(e)),
            }
        } else {
            match self.query_read(facts, &run, stream) {
                Ok(Coherent::Ready(arm)) => arm,
                Ok(Coherent::StalePlan) => return Coherent::StalePlan,
                Err(e) => ArmRun::Refused(e),
            }
        };
        let (result, admitted) = match arm {
            ArmRun::Refused(e) => return Coherent::Ready(QueryOutcome::not_admitted(Err(e))),
            ArmRun::Admitted(result) => (result, true),
            ArmRun::NotAdmitted(result) => (result, false),
        };
        let serve_key_statistics = result.is_ok();
        let result_gen_started = Instant::now();
        let stamp_tail = || {
            let tail = Instant::now();
            TimingStamp::stamped(
                facts.started,
                tail,
                crate::phase_timing::DispatchWindows {
                    execute: tail.duration_since(execute_started),
                    result_generation: tail.duration_since(result_gen_started),
                },
                facts.timing,
            )
        };
        let result = Ok(match result {
            Ok(ArmOutput {
                result,
                commit_sequence,
            }) => Executed::Rows(
                QueryResult::from_exec(
                    result,
                    facts.stamp.namespace.into(),
                    facts.stamp.qtype,
                    facts.stamp.write_route,
                    stamp_tail,
                )
                .with_commit_sequence(commit_sequence),
            ),
            Err(error) => Executed::staging_failure(logical, facts.stamp, stamp_tail, error),
        });
        if serve_key_statistics {
            self.serve_key_statistics(token);
        }
        Coherent::Ready(QueryOutcome { result, admitted })
    }

    fn run_checkpoint_call(&self, calls_checkpoint: bool) -> Result<()> {
        if calls_checkpoint {
            crate::checkpoint::explicit(&self.inner)?;
        }
        Ok(())
    }

    fn query_read(
        &self,
        facts: &AdmittedFacts,
        run: &StatementRun<'_>,
        stream: Option<&mut relate_executor::StreamSink<'_>>,
    ) -> Result<Coherent<ArmRun>> {
        // A handle that cannot write refuses a statement whose plan mutates
        // the store — also one the write route does not carry, a direct
        // writes-flagged built-in such as `CALL db.createLabel(...)`, which
        // would otherwise run as a no-op and answer success.
        crate::shared::ensure_plan_writable(&self.inner, facts.plan.logical.as_ref())?;
        let (admin, namespace) = (facts.admin, facts.stamp.namespace);
        let (pinned, ontology_document, schema) = match self
            .inner
            .acquire_coherent_pin(&facts.plan, |_| self.dispatch_target(admin, namespace))?
        {
            Coherent::Ready(crate::shared::Pinned {
                guard: _read,
                engine,
            }) => {
                let ontology_document = self.inner.ontology.get();
                let schema = engine.engine().schema_snapshot_arc();
                (engine, ontology_document, schema)
            }
            Coherent::StalePlan => return Ok(Coherent::StalePlan),
        };
        #[cfg(test)]
        self.inner.pause_admitted_read();
        let mut request = self.exec_request(
            facts.plan.logical.as_ref(),
            run.params,
            run.cypher,
            run.profile_metrics,
            run.query_progress,
        );
        if !self.txn.is_open() {
            request.physical = facts.plan.physical.as_deref();
        }
        let admission = ReadAdmission {
            graph: pinned.engine(),
            snapshot_ts: pinned.pin.ts(),
            schema: &schema,
            request,
            cancel: Some(run.token),
            ontology_document: ontology_document.as_deref(),
        };
        let result = match stream {
            Some(stream) => execute_read_streaming_at(&admission, stream),
            None => execute_read_at(&admission),
        };
        Ok(Coherent::Ready(ArmRun::Admitted(
            result.map(ArmOutput::read),
        )))
    }

    fn txn_arm(
        &self,
        txn: &OpenTxn,
        facts: &AdmittedFacts,
        run: &StatementRun<'_>,
    ) -> Result<ArmRun> {
        let logical = facts.plan.logical.as_ref();
        let shared = &self.inner;
        crate::shared::ensure_plan_writable(shared, logical)?;
        // The transaction's `begin` snapshot pin is the witness for `target`
        // (the installed graph) past the read guard's drop (ADR-0137).
        let target = self
            .dispatch_target(facts.admin, facts.stamp.namespace)
            .engine(&txn.pin);
        let schema = {
            let _read = shared.read_guard()?;
            target.schema_snapshot_arc()
        };
        #[cfg(test)]
        shared.pause_admitted_read();
        Ok(ArmRun::Admitted(
            self.query_in_txn(
                TxnRun {
                    txn,
                    target,
                    schema: &schema,
                    mix_class: facts.stamp.mix_class,
                    profile_metrics: run.profile_metrics,
                    query_progress: run.query_progress,
                },
                logical,
                run.params,
                run.cypher,
                run.token,
            )
            .map(ArmOutput::read),
        ))
    }

    pub(super) fn statement_view<'a>(
        &'a self,
        target: &'a Graph,
        scratch: Option<&'a RefCell<WriteScratch>>,
    ) -> ExecGraph<'a> {
        let view = match scratch {
            Some(scratch) if target.namespace().is_writable() => ExecGraph::write(target, scratch),
            _ => ExecGraph::read_at(target, target.commit_ts()),
        };
        view.with_tx_registry(Some(self.inner.tx_registry.as_ref()))
    }

    pub(super) fn notification_view<'a>(
        &'a self,
        _read: &'a crate::shared::ReadGuard<'_>,
        facts: &RenderFacts<'_>,
    ) -> ExecGraph<'a> {
        let target = self
            .dispatch_target(facts.admin, facts.namespace)
            .engine(_read);
        self.statement_view(target, self.overlay_scratch())
    }

    fn dispatch_target(
        &self,
        admin: bool,
        namespace: ListedNamespace,
    ) -> crate::shared::PinTarget<'_> {
        match (admin, namespace) {
            (true, _) | (false, ListedNamespace::Neo4j) => {
                crate::shared::PinTarget::Graph(&self.inner.graph)
            }
            (false, ListedNamespace::System) => {
                crate::shared::PinTarget::System(&self.inner.system)
            }
        }
    }
}
