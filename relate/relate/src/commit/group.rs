//! Group-commit queue, `try_wal_commit`, ADR-0210 per-batch commit sink, and
//! flush orchestration (ADR-0019), sitting over `commit/records.rs`,
//! `commit/admission.rs`, and `commit/preflight.rs`.

use std::cell::Cell;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use relate_executor::PinHandle;
use web_time::Instant;

use super::admission;
use super::gate::AdmittedRedo;
use super::preflight::commit_preflighted;
use super::records::{encode_for_append, fail_waiters, CommitSlot, CommitWaiter, Waiters};
use crate::checkpoint::{begin_commit_publication, lock_wal_checked};
use crate::commit_timing::{CommitTiming, CommitTimingBuf, TimingSink};
use crate::{Error, Result, Shared};

enum LeaderState<'a> {
    Held(&'a Arc<Shared>),
    Released,
}

/// RAII owner of group-commit leadership: `Held` while leadership is active
/// and `Released` after normal drain completion or `release_and_fail`; `Drop`
/// handles unwind exits so leadership is never stuck and never released twice.
struct LeaderGuard<'a>(LeaderState<'a>);

impl<'a> LeaderGuard<'a> {
    fn drain(shared: &'a Arc<Shared>) {
        let mut guard = Self(LeaderState::Held(shared));
        loop {
            let batch = {
                let mut gc = shared.lock_group();
                match gc.take_batch_or_finish() {
                    Some(batch) => batch,
                    None => {
                        guard.disarm();
                        return;
                    }
                }
            };
            if let Err(e) = flush_group(shared, batch) {
                guard.release_and_fail(&e);
                return;
            }
        }
    }

    fn disarm(&mut self) {
        self.0 = LeaderState::Released;
    }

    fn release_and_fail(&mut self, error: &Error) {
        let LeaderState::Held(shared) = std::mem::replace(&mut self.0, LeaderState::Released)
        else {
            return;
        };
        let rest = {
            let mut gc = shared.lock_group();
            gc.end_leadership()
        };
        fail_waiters(rest.into_iter().map(|slot| slot.waiter), error);
    }
}

impl Drop for LeaderGuard<'_> {
    fn drop(&mut self) {
        self.release_and_fail(&Error::internal(
            "commit leader dropped without flushing queue",
        ));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EnqueueRole {
    Leader,
    Follower,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub(crate) enum GroupCommit<S = CommitSlot> {
    #[default]
    Idle,
    Active {
        queue: Vec<S>,
    },
}

impl<S> GroupCommit<S> {
    pub(crate) fn enqueue(&mut self, slot: S) -> EnqueueRole {
        match self {
            Self::Idle => {
                *self = Self::Active { queue: vec![slot] };
                EnqueueRole::Leader
            }
            Self::Active { queue } => {
                queue.push(slot);
                EnqueueRole::Follower
            }
        }
    }

    pub(crate) fn take_batch_or_finish(&mut self) -> Option<Vec<S>> {
        match self {
            Self::Active { queue } if !queue.is_empty() => Some(std::mem::take(queue)),
            Self::Active { .. } | Self::Idle => {
                *self = Self::Idle;
                None
            }
        }
    }

    /// The one place leadership ends on error or unwind: transitions to
    /// `Idle` and hands back any residual queued slots to fail.
    pub(crate) fn end_leadership(&mut self) -> Vec<S> {
        match std::mem::replace(self, Self::Idle) {
            Self::Idle => Vec::new(),
            Self::Active { queue } => queue,
        }
    }

    /// No leader flushing a batch and nothing waiting to join one —
    /// the drain target [`Database::demote`] (ADR-0440) polls for once
    /// `ensure_writable` has refused every new admission, so this can
    /// only become true and stay true.
    pub(crate) fn is_quiescent(&self) -> bool {
        matches!(self, Self::Idle)
    }
}

impl GroupCommit<CommitSlot> {
    fn commit(shared: &Arc<Shared>, slot: CommitSlot) -> Result<()> {
        let role = {
            let mut gc = shared.lock_group();
            shared.check_healthy()?;
            // Authoritative admission. `ensure_writable` above can pass, then
            // `demote` can set `draining` and observe an empty queue, before this
            // slot is pushed. Re-checking under the group lock means the write
            // either joins the queue the drain waits on or is refused retryably.
            crate::ensure_writable(shared)?;
            gc.enqueue(slot)
        };
        if role == EnqueueRole::Leader {
            LeaderGuard::drain(shared);
        }
        Ok(())
    }
}

/// WAL append is the serialize point. Independent waiters share one fsync
/// (ADR-0019). Conflict is returned to the client (ADR-0017). It takes
/// only redo the store's commit gate admitted ([`AdmittedRedo`]), and on a
/// checked folder store records the nodes it wrote as pending once it
/// landed (ADR-0837 §1). On success returns the commit timestamp this
/// record was assigned at admission — the value the per-batch sink
/// (`GroupBatchCommit`) must rebase onto, not a re-read of the live commit
/// clock.
pub(crate) fn try_wal_commit(
    shared: &Arc<Shared>,
    snapshot_ts: u64,
    txn_id: u64,
    redo: AdmittedRedo<'_>,
    timing: CommitTiming,
    pin: Option<PinHandle>,
) -> Result<u64> {
    let (ops, landing) = redo.into_parts();
    shared.check_healthy()?;
    crate::ensure_writable(shared)?;
    let (encoded, _wal_workspace) = encode_for_append(shared, &ops)?;
    let waiter = CommitWaiter::new();
    let slot = CommitSlot {
        snapshot_ts,
        txn_id,
        ops,
        encoded,
        timing,
        pin,
        enqueued: Instant::now(),
        waiter: Arc::clone(&waiter),
    };
    GroupCommit::commit(shared, slot)?;
    let ts = waiter.wait()?;
    // ADR-0837 §1: a checked folder store's pending set is bounded by
    // checkpoints — the commit that passes the bound asks for one, the
    // same scheduled checkpoint a WAL rotation asks for.
    if landing.is_some_and(|landing| landing.landed(ts)) {
        crate::checkpoint::schedule_checkpoint(shared);
    }
    shared.check_healthy()?;
    Ok(ts)
}

/// ADR-0210 per-batch commit sink for `CALL { … } IN TRANSACTIONS`: each
/// batch's admitted redo goes through the same group-commit pipeline as a
/// whole statement (`try_wal_commit`), so every batch is WAL-logged and
/// applied before the next one starts. The executor reaches it through
/// [`super::AdmittingBatch`], which admits each batch first.
pub(super) struct GroupBatchCommit {
    pub(super) shared: Arc<Shared>,
    pin: PinHandle,
    /// The last committed batch's own commit timestamp (ADR-0502 §7), or
    /// `None` while no batch has committed — the statement's commit
    /// sequence when its final redo is empty, recorded here rather than
    /// re-derived from the scratch's rebase. The sink is single-threaded
    /// inside one statement.
    last_commit_ts: Cell<Option<u64>>,
}

impl GroupBatchCommit {
    /// Commit one batch's admitted `redo`. `snapshot_ts` is the batch's
    /// base — the previous batch's commit (or the statement's start for
    /// the first).
    pub(super) fn commit(&self, redo: AdmittedRedo<'_>, snapshot_ts: u64) -> Result<u64> {
        let txn_id = self.shared.next_txn_id.fetch_add(1, Ordering::SeqCst);
        // The batch's own assigned commit timestamp, handed back by the
        // commit pipeline — never `graph.commit_ts()` re-read after the
        // publication guard is released: a concurrent writer's commit
        // landing in between would rebase the scratch past a foreign
        // commit, letting later batches observe another transaction's
        // mid-statement writes.
        let commit_ts = try_wal_commit(
            &self.shared,
            snapshot_ts,
            txn_id,
            redo,
            CommitTiming::default(),
            Some(self.pin),
        )?;
        self.last_commit_ts.set(Some(commit_ts));
        Ok(commit_ts)
    }

    /// A sink over `shared` with no batch committed yet — the one
    /// construction, so the tracker always starts unset.
    pub(super) fn new(shared: Arc<Shared>, pin: PinHandle) -> Self {
        Self {
            shared,
            pin,
            last_commit_ts: Cell::new(None),
        }
    }

    /// The last batch's commit timestamp, `None` when no batch committed
    /// through this sink (ADR-0502 §7).
    pub(super) fn last_commit_ts(&self) -> Option<u64> {
        self.last_commit_ts.get()
    }
}

pub(super) fn flush_group(shared: &Arc<Shared>, batch: Vec<CommitSlot>) -> Result<()> {
    let mut waiters = Waiters::new(&batch);
    // Acquire the publication and WAL guards and run the commit core inside
    // one closure, so the guards release exactly when the group's outcome is
    // known; the single terminal `match` is the only place that completes or
    // fails every waiter.
    let result = (|| -> Result<CommitTimingBuf> {
        // The commit path's one publication acquire: the closed-segment
        // budget's back-pressure gate runs inside it, before any guard.
        let publication = begin_commit_publication(shared)?;
        let wal = lock_wal_checked(shared)?;
        let batch_start = Instant::now();
        let records =
            admission::admit_group(shared, &publication, batch, &mut waiters, batch_start);
        let timing = TimingSink::new(shared.timing_on.load(Ordering::Relaxed), records.len());
        commit_preflighted(shared, wal, records, publication, timing)
            .map(|committed| committed.timing)
    })();
    match result {
        Ok(delta) => {
            if !delta.is_empty() {
                shared
                    .timing
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .absorb(delta);
            }
            waiters.complete_ok();
            Ok(())
        }
        Err(e) => {
            waiters.fail_all(&e);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_commit_transitions_prevent_stranded_waiters() {
        let mut gc = GroupCommit::<u8>::default();
        assert!(gc.is_quiescent());
        assert_eq!(gc.take_batch_or_finish(), None);
        assert!(gc.is_quiescent());

        assert_eq!(gc.enqueue(1), EnqueueRole::Leader);
        assert!(!gc.is_quiescent());
        assert_eq!(gc.enqueue(2), EnqueueRole::Follower);

        assert_eq!(gc.take_batch_or_finish(), Some(vec![1, 2]));
        assert!(!gc.is_quiescent());

        assert_eq!(gc.enqueue(3), EnqueueRole::Follower);
        assert_eq!(gc.end_leadership(), vec![3]);
        assert!(gc.is_quiescent());
    }
}
