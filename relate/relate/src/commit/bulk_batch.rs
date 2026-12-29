//! Batched bulk writes (ADR-0209): the decide-then-execute bulk plan
//! (`BulkBatchPlan::prepare` probes, `run` commits batch-by-batch through the
//! group-commit pipeline).

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use relate_executor::{
    analyze_bulk_write, BulkCursor, BulkTargets, BulkWrite, ExecGraph, QueryResult as ExecResult,
    StatementEffect,
};
use web_time::Instant;

use super::{run_on_scratch, try_wal_commit, AdmittedRedo, CommitTicket};
use crate::commit_timing::{elapsed_nanos, CommitTiming};
use crate::plan_coherence::{AdmittedPlan, Coherent};
use crate::{CancelToken, Error, Result, Shared, Value};

/// A decided batched bulk write (ADR-0209): the plan's bulk shape plus the
/// snapshotted target id space. `prepare` owns the whole probe —
/// eligibility, target collection, threshold — so `run` is only the
/// commit loop and `commit_write` reads as decide-then-execute.
pub(super) struct BulkBatchPlan {
    bulk: BulkWrite,
    targets: BulkTargets,
}

impl BulkBatchPlan {
    /// Decide whether `admitted.logical` runs batched: eligible bulk shape, a
    /// collectable target id space, and enough work to clear the
    /// threshold. `Ok(Coherent::Ready(None))` declines to batch (the caller
    /// runs the single-commit path).
    pub(super) fn prepare(
        shared: &Arc<Shared>,
        admitted: &AdmittedPlan,
    ) -> Result<Coherent<Option<Self>>> {
        let Some(bulk) = analyze_bulk_write(&admitted.logical) else {
            return Ok(Coherent::Ready(None));
        };
        let Coherent::Ready(crate::shared::Pinned {
            guard: _read,
            engine: pinned,
        }) =
            shared.acquire_coherent_pin(admitted, |s| crate::shared::PinTarget::Graph(&s.graph))?
        else {
            return Ok(Coherent::StalePlan);
        };
        if bulk
            .estimate_upper_bound(pinned.engine())
            .is_some_and(|ub| ub < shared.resolved.bulk_batch_threshold)
        {
            return Ok(Coherent::Ready(None));
        }
        let Some(targets) = bulk.collect_targets(pinned.engine(), pinned.pin.ts())? else {
            return Ok(Coherent::Ready(None));
        };
        drop(pinned);
        if targets.total_work() < shared.resolved.bulk_batch_threshold {
            return Ok(Coherent::Ready(None));
        }
        Ok(Coherent::Ready(Some(Self { bulk, targets })))
    }

    /// Run the decided plan in bounded batches — each batch a fresh
    /// scratch committed through the normal group-commit path — and
    /// return the summed result beside the statement's commit sequence
    /// (ADR-0502 §7): the last committed batch's commit timestamp, or
    /// `None` when no batch's redo reached the WAL.
    pub(super) fn run(
        self,
        shared: &Arc<Shared>,
        params: &BTreeMap<String, Value>,
        parse_plan_ns: u64,
        cancel: &CancelToken,
    ) -> Result<(ExecResult, Option<u64>)> {
        let budget = shared.resolved.bulk_batch_budget;
        let timing = shared.timing_on.load(Ordering::Relaxed);
        // The admission-time ontology document (ADR-0121 §3), one Arc clone
        // shared by every batch (same capture rule as commit_optimistic).
        let ontology_document = shared.ontology.get();
        let mut stats = relate_executor::QueryStats::default();
        // ADR-0402 Decision 2: a batched bulk write is a mutation by
        // construction (that is what made it eligible), and it applied a
        // change iff any batch committed redo (`sequence` below is `Some`).
        let mut cursor = BulkCursor::default();
        // One-shot: the first *committed* batch carries the statement's
        // parse/plan time; later batches attribute 0.
        let mut unattributed_parse_ns = Some(parse_plan_ns);
        // The statement's commit sequence (ADR-0502 §7): the last
        // committed batch's timestamp — the position every batch's writes
        // are durable at.
        let mut sequence = None;
        loop {
            if cancel.is_cancelled() {
                return Err(Error::cancelled());
            }
            // ADR-0837 §1: each batch is its own commit — it enters the
            // commit gate before its pin and holds it through its append.
            let ticket = shared.commit_gate.enter(cancel)?;
            let txn_id = shared.next_txn_id.fetch_add(1, Ordering::SeqCst);
            let (snapshot_ts, (done, execute_ns), redo, workspace) = run_on_pinned_scratch(
                shared,
                cancel,
                ontology_document.as_deref(),
                &ticket,
                |view| {
                    // Constraint validation is per-commit, which batching
                    // cannot honor: a constraint created after phase 1 fails
                    // the statement (earlier batches stay committed — the
                    // documented partial-commit semantics).
                    if !view.named_constraints().is_empty() {
                        return Err(Error::execution(
                            "a constraint was created during a batched bulk write; \
                             already-committed batches are not rolled back",
                        ));
                    }
                    let t_exec = timing.then(Instant::now);
                    let done = self.bulk.execute_chunk(
                        view,
                        &self.targets,
                        &mut cursor,
                        budget,
                        params,
                    )?;
                    let execute_ns = elapsed_nanos(t_exec);
                    stats.merge(&view.stats());
                    Ok((done, execute_ns))
                },
            )?;
            if !redo.is_empty() {
                sequence = Some(try_wal_commit(
                    shared,
                    snapshot_ts,
                    txn_id,
                    redo,
                    CommitTiming::new(unattributed_parse_ns.take().unwrap_or(0), execute_ns),
                    None,
                )?);
            }
            // Keep the batch's measured write workspace admitted until its
            // redo has either been rejected or committed to the WAL.
            drop(workspace);
            if done {
                break;
            }
        }
        shared.check_healthy()?;
        // The ADR-0209 batched bulk write is its own statement boundary (no
        // clause loop runs): the batch loop pushed its own redo, so a
        // committed sequence is the applied fact and the attempt is
        // structural — both go through the effect type's own constructor,
        // never a literal.
        Ok((
            ExecResult::finished(
                Vec::new(),
                Vec::new(),
                stats,
                StatementEffect::from_applied(sequence.is_some()),
            ),
            sequence,
        ))
    }
}

/// The pinned-snapshot scaffold every optimistic write commit shares:
/// acquire the guard and pin, build a fresh `WriteScratch`, and run `f`
/// on its write view. Returns the scratch's final snapshot timestamp
/// (identical to the pin's for non-rebasing callers), `f`'s output, the
/// scratch's redo admitted through `ticket`, and its workspace reservation.
fn run_on_pinned_scratch<'t, T>(
    shared: &Arc<Shared>,
    cancel: &CancelToken,
    ontology_document: Option<&str>,
    ticket: &'t CommitTicket,
    f: impl FnOnce(&ExecGraph<'_>) -> Result<T>,
) -> Result<(
    u64,
    T,
    AdmittedRedo<'t>,
    relate_core::tokens::WorkspaceCharge,
)> {
    let crate::shared::Pinned {
        guard: _read,
        engine: pinned,
    } = shared.acquire_guarded_pin(|s| crate::shared::PinTarget::Graph(&s.graph))?;
    let out = run_on_scratch(shared, &pinned.pin, cancel, ontology_document, ticket, f)?;
    drop(pinned);
    Ok(out)
}
