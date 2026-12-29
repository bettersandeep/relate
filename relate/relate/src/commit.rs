//! Optimistic write commits: private-overlay execution and the group-commit
//! WAL append (independent waiters share one `sync_all`, ADR-0019). Timing
//! histograms live in [`commit_timing`].

use std::cell::RefCell;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use web_time::Instant;

use relate_executor::{
    ExecGraph, ExecRequest, QueryResult as ExecResult, RedoOp, SnapshotPin, WriteScratch,
};

use crate::checkpoint::{begin_commit_publication, lock_wal_checked};
use crate::commit_timing::{elapsed_nanos, CommitTiming, TimingSink};
#[cfg(test)]
use crate::Error;
use crate::{CancelToken, Result, Shared};
use relate_core::tokens::WorkspaceCharge;

mod admission;
mod bulk_batch;
mod gate;
mod group;
mod preflight;
mod records;

pub(crate) use gate::{AdmittedRedo, CommitGate, CommitTicket};

use bulk_batch::BulkBatchPlan;
use gate::AdmittingBatch;
#[cfg(test)]
use group::flush_group;
#[cfg(test)]
pub(crate) use group::EnqueueRole;
use group::GroupBatchCommit;
pub(crate) use group::{try_wal_commit, GroupCommit};
use preflight::commit_preflighted;
use records::{encode_for_append, Admitted};
#[cfg(test)]
use records::{CommitSlot, CommitWaiter};
#[cfg(test)]
pub(crate) use records::{WaiterCompletion, WaiterSlot};

/// The ADR-0310 bookmark string form of a commit timestamp — the one
/// spelling of the engine's bookmark (`relate:<n>`, ADR-0502 §7),
/// consulted by both stamping sites: the auto-commit result's
/// ([`crate::QueryResult`]'s `bookmark`) and `Connection::commit`'s return.
pub(crate) fn bookmark_string(commit_ts: u64) -> String {
    format!("{BOOKMARK_PREFIX}{commit_ts}")
}

/// The bookmark string's one prefix, shared by the encoder and decoder.
const BOOKMARK_PREFIX: &str = "relate:";

/// The commit sequence `n` of an ADR-0310 bookmark string — the decoder
/// beside [`bookmark_string`]'s one encoder; `None` for anything that is not
/// exactly `relate:<n>`. Tests compare the parsed sequences, never the
/// strings (`relate:10` sorts before `relate:9`).
#[cfg(test)]
pub(crate) fn bookmark_sequence(bookmark: &str) -> Option<u64> {
    bookmark.strip_prefix(BOOKMARK_PREFIX)?.parse().ok()
}

/// Auto-commit write entry point. ADR-0209: eligible global bulk writes
/// whose estimated touched-entity count reaches the threshold run in
/// bounded batches, one WAL commit per batch; everything else takes the
/// single commit path. The statement's execution facts ride the
/// `ExecRequest` (plan, params, query text, principal, PROFILE sink) —
/// the same bundle `commit_optimistic` executes.
///
/// Returns the executor result beside the statement's commit sequence
/// (ADR-0502 §7): the commit timestamp the WAL boundary assigned the
/// statement's own commit — the last batch's, for the batched paths — or
/// `None` when the statement committed nothing.
pub(crate) fn commit_write(
    shared: &Arc<Shared>,
    request: &ExecRequest<'_>,
    admitted: &crate::plan_coherence::AdmittedPlan,
    parse_plan_ns: u64,
    cancel: &CancelToken,
) -> Result<crate::plan_coherence::Coherent<(ExecResult, Option<u64>)>> {
    match BulkBatchPlan::prepare(shared, admitted)? {
        crate::plan_coherence::Coherent::Ready(Some(plan)) => plan
            .run(shared, request.params, parse_plan_ns, cancel)
            .map(crate::plan_coherence::Coherent::Ready),
        crate::plan_coherence::Coherent::Ready(None) => {
            commit_optimistic(shared, request, admitted, parse_plan_ns, cancel)
        }
        crate::plan_coherence::Coherent::StalePlan => {
            Ok(crate::plan_coherence::Coherent::StalePlan)
        }
    }
}

/// The guard-agnostic execute-on-fresh-scratch step: build a fresh
/// `WriteScratch` at `pin`'s snapshot over the pinned graph and run `f` on
/// its write view. Returns the scratch's final snapshot timestamp — the
/// pin's own unless `f` rebased the scratch (ADR-0210 batch commits) —
/// then `f`'s output, the scratch's redo, and the reservation that keeps
/// that write workspace admitted through its WAL boundary — the redo
/// admitted through `ticket`, the gate the caller entered before it took
/// its pin (ADR-0837 §1). The caller holds the guard/pin its lock protocol
/// requires; this step touches neither.
fn run_on_scratch<'t, T>(
    shared: &Arc<Shared>,
    pin: &SnapshotPin<'_>,
    cancel: &CancelToken,
    ontology_document: Option<&str>,
    ticket: &'t CommitTicket,
    f: impl FnOnce(&ExecGraph<'_>) -> Result<T>,
) -> Result<(u64, T, AdmittedRedo<'t>, WorkspaceCharge)> {
    let scratch = RefCell::new(WriteScratch::new(
        pin.ts(),
        Arc::clone(&shared.next_node_id),
        Arc::clone(&shared.next_rel_id),
    ));
    let view = ExecGraph::write(shared.graph.get(pin), &scratch)
        .with_cancel(Some(cancel))
        .with_ontology_document(ontology_document)
        .with_tx_registry(Some(shared.tx_registry.as_ref()));
    let out = f(&view)?;
    let (ops, workspace) = scratch.borrow_mut().take_redo_with_workspace()?;
    let final_ts = scratch.borrow().snapshot_ts();
    let redo = ticket.admit(shared, pin, &view, final_ts, ops)?;
    Ok((final_ts, out, redo, workspace))
}

struct OptimisticRun<'t> {
    result: ExecResult,
    commit_base_ts: u64,
    redo: AdmittedRedo<'t>,
    execute_ns: u64,
    write_workspace: WorkspaceCharge,
    last_batch_commit_ts: Option<u64>,
}

fn run_pinned<'t>(
    shared: &Arc<Shared>,
    request: &ExecRequest<'_>,
    admitted: &crate::plan_coherence::AdmittedPlan,
    ticket: &'t CommitTicket,
    cancel: &CancelToken,
) -> Result<crate::plan_coherence::Coherent<OptimisticRun<'t>>> {
    let timing = shared.timing_on.load(Ordering::Relaxed);
    // ADR-0210: a statement carrying `CALL { … } IN TRANSACTIONS` commits
    // each batch through the group-commit pipeline from inside execution,
    // which needs the publication WRITE lock — so it must not hold the
    // publication read guard across `execute` (same-thread read→write
    // would deadlock). The snapshot pin alone keeps the graph version
    // alive (a pin already outlives the read guard on the read path,
    // ADR-0137), and timestamped version retention keeps mid-execution
    // reads consistent while own batches apply at newer timestamps.
    let batched = relate_planner::plan_contains_in_transactions(request.plan);
    let crate::plan_coherence::Coherent::Ready(crate::shared::Pinned {
        guard: read_guard,
        engine: pinned,
    }) = shared.acquire_coherent_pin(admitted, |s| crate::shared::PinTarget::Graph(&s.graph))?
    else {
        return Ok(crate::plan_coherence::Coherent::StalePlan);
    };
    let sink = batched.then(|| GroupBatchCommit::new(Arc::clone(shared), pinned.pin.handle()));
    // The ontology document the statement reads (ADR-0121 §3), captured
    // with the pin under the publication guard: `db.ontology.get` /
    // `db.ontology.apply` see this admission-time document even if a
    // concurrent store-level ontology commit lands mid-statement. A
    // shared handle — the capture is an `Arc` pointer clone.
    let ontology_document = shared.ontology.get();
    // The two lock protocols share one linear flow; `batched` decides
    // only the guard's lifetime and the batch-commit sink:
    // - batched: drop the guard BEFORE `execute` — batch commits take
    //   the publication WRITE lock from inside `execute`, where a held
    //   read guard would deadlock (the pin outlives the guard, the
    //   read-path pattern, ADR-0137);
    // - unbatched: hold the guard across `execute` (it stays in scope
    //   to the end of the block) — `validate_constraints`'s
    //   live-theater fallback relies on it (overlay/catalog.rs).
    if batched {
        drop(read_guard);
    }
    let (commit_base_ts, (result, execute_ns), redo, write_workspace) = run_on_scratch(
        shared,
        &pinned.pin,
        cancel,
        ontology_document.as_deref(),
        ticket,
        |view| {
            let t_exec = timing.then(Instant::now);
            let mut request = *request;
            let batches = sink.as_ref().map(|sink| AdmittingBatch {
                sink,
                ticket,
                pin: &pinned.pin,
                view,
            });
            request.batch_commit = batches
                .as_ref()
                .map(|batches| batches as &dyn relate_executor::BatchCommit);
            let result = pinned.engine().execute(view, &request)?;
            Ok((result, elapsed_nanos(t_exec)))
        },
    )?;
    let last_batch_commit_ts = sink.as_ref().and_then(GroupBatchCommit::last_commit_ts);
    drop(pinned);
    Ok(crate::plan_coherence::Coherent::Ready(OptimisticRun {
        result,
        commit_base_ts,
        redo,
        execute_ns,
        write_workspace,
        last_batch_commit_ts,
    }))
}

/// Returns the raw executor result beside the statement's commit sequence
/// (ADR-0502 §7); the caller (`Connection::dispatch`) stamps the resolved
/// namespace, like it does for every sibling path. The sequence is the
/// commit timestamp the statement's own WAL commit was assigned — or, when
/// the statement's batches committed mid-execution and no final redo
/// followed (`CALL { … } IN TRANSACTIONS`, ADR-0210), the last batch's —
/// `None` when the statement committed nothing.
fn commit_optimistic(
    shared: &Arc<Shared>,
    request: &ExecRequest<'_>,
    admitted: &crate::plan_coherence::AdmittedPlan,
    parse_plan_ns: u64,
    cancel: &CancelToken,
) -> Result<crate::plan_coherence::Coherent<(ExecResult, Option<u64>)>> {
    // ADR-0837 §1: the commit gate, entered before the pin and held
    // through the WAL append, so the state it validates is the state that
    // lands.
    let ticket = shared.commit_gate.enter(cancel)?;
    let txn_id = shared.next_txn_id.fetch_add(1, Ordering::SeqCst);
    let crate::plan_coherence::Coherent::Ready(run) =
        run_pinned(shared, request, admitted, &ticket, cancel)?
    else {
        return Ok(crate::plan_coherence::Coherent::StalePlan);
    };
    // The result remains resident after the write commits, until the
    // surface has consumed it. Reserve it before the WAL boundary: once a
    // WAL record is accepted, this request must report its committed write,
    // never turn into a retryable token-limit error.
    let result_reservation = crate::token_budget::reserve_result_rows(&run.result.rows)?;
    // The statement's own final commit supersedes any batch's: its
    // timestamp is greater (the sequence is monotonic) and covers the
    // remaining redo. With no final redo (ADR-0502 §7: a batched statement
    // whose redo drained through the sink, or a write-shaped statement that
    // produced none) the bookmark is the last batch's commit timestamp
    // the sink recorded, or `None` when no batch committed.
    let sequence = if run.redo.is_empty() {
        run.last_batch_commit_ts
    } else {
        Some(try_wal_commit(
            shared,
            run.commit_base_ts,
            txn_id,
            run.redo,
            CommitTiming::new(parse_plan_ns, run.execute_ns),
            None,
        )?)
    };
    // The one tail: release the write workspace, hand the result
    // reservation to the ledger, then the health check.
    drop(run.write_workspace);
    result_reservation.transfer_to_ledger();
    shared.check_healthy()?;
    Ok(crate::plan_coherence::Coherent::Ready((
        run.result, sequence,
    )))
}

/// Apply one replicated record through the shared commit core — the replica
/// write path's whole choreography, every step delegated to its named
/// canonical helper (`ensure_writable`, `begin_commit_publication`,
/// `admit_redo_capacity`, `lock_wal_checked`) beside the group-commit
/// leader, so the entry is self-fencing like `try_wal_commit`. On a folder
/// store whose codec checks commits the record applies unchecked under
/// the store's turn and its nodes join the pending set
/// ([`CommitGate::enter_replicated`], ADR-0837 §1).
pub(crate) fn commit_replicated(
    shared: &Arc<Shared>,
    commit_ts: u64,
    ops: Vec<RedoOp>,
) -> Result<u64> {
    crate::ensure_writable(shared)?;
    // ADR-0837 §1: unchecked, but under a checked folder store's turn,
    // its nodes recorded as pending once it lands.
    let replica = shared.commit_gate.enter_replicated(shared, &ops)?;
    let (encoded, _wal_workspace) = encode_for_append(shared, &ops)?;
    let publication = begin_commit_publication(shared)?;
    // Authoritative admission. This path never joins the group-commit
    // queue, so `demote` cannot see it in `wait_for_drain`. The publication
    // write lock is the same one `demote` holds across releasing the writer
    // lease, so a commit that passed the check above either finishes before
    // that release or is refused here.
    crate::ensure_writable(shared)?;
    // The canonical capacity admission and durability-fenced WAL acquire:
    // this path spells neither policy itself.
    shared.admit_redo_capacity(&publication, &ops)?;
    let wal = lock_wal_checked(shared)?;
    // The replicated path records no group-commit timing: it passes
    // `TimingSink::Off`, so it pays for no samples it would drop.
    let committed = commit_preflighted(
        shared,
        wal,
        vec![Admitted::replicated(ops, encoded, commit_ts)],
        publication,
        TimingSink::Off,
    )?;
    if replica.is_some_and(|replica| replica.landed(commit_ts)) {
        crate::checkpoint::schedule_checkpoint(shared);
    }
    shared.check_healthy()?;
    Ok(committed.last_lsn)
}

#[cfg(test)]
mod tests;
