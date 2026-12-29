//! Promote a WAL follower to writer, and demote a writer back to follower
//! (ADR-0440, engine ADR-0440): Relate owns the in-process role change
//! so the loaded graph and the open WAL/checkpoint machinery survive the
//! swap. A client implementing embedded Relate owns the decision to call
//! either and the process lifecycle around it; this module knows nothing
//! about that lifecycle or about capacity.
//!
//! Split out of `lib.rs` per the crate's per-concern file convention
//! (ADR-0371's split precedent). Worker start/stop/signal gates live in
//! `crate::shared::background` so open, promote, demote, and drop share one
//! lifecycle module.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use web_time::Instant;

use relate_core::Error;
#[cfg(not(target_arch = "wasm32"))]
use relate_storage::take_writer_lease;

use crate::checkpoint::begin_publication;
use crate::follow;
use crate::shared::{start_follow_thread, start_writer_timers, DrainGuard};
use crate::{Database, Result, Shared};

/// How long [`Database::demote`] waits for the group-commit queue to empty
/// before giving up and handing the writer back to service rather than
/// wedging the handoff forever. `ensure_writable` has already refused every
/// new admission by the time the wait starts, so the queue can only shrink;
/// this bound exists only so a caller that never finishes a commit (a stuck
/// test gate, a bug) fails loudly instead of hanging the whole handoff.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
const DRAIN_POLL: Duration = Duration::from_millis(5);

/// A worker restart after a role change is best-effort. The role has
/// already moved, so a spawn failure is logged and does not change the
/// `Result` the caller reports.
fn best_effort_worker(what: &str, result: Result<()>) {
    if let Err(err) = result {
        eprintln!("relate: {what} failed: {err}");
    }
}

fn restart_timers(shared: &Arc<Shared>) {
    best_effort_worker("writer timer restart", start_writer_timers(shared));
}

fn restart_follow(shared: &Arc<Shared>) {
    best_effort_worker("follow thread restart", start_follow_thread(shared));
}

/// Stop and join both writer timers as one unit; if either panicked, restart
/// both before returning the error so the writer is not left half-running.
fn stop_timers(shared: &Arc<Shared>) -> Result<()> {
    let checkpoint = shared.timer.stop_and_join();
    let durability = shared.durability_timer.stop_and_join();
    if let Err(err) = checkpoint.and(durability) {
        restart_timers(shared);
        return Err(err);
    }
    Ok(())
}

/// Poll the group-commit queue until it is both leaderless and empty, or
/// `DRAIN_TIMEOUT` elapses. Called only after `draining` is set, so no new
/// commit can join the queue while this waits.
fn wait_for_drain(shared: &Shared) -> bool {
    let started = Instant::now();
    loop {
        if shared.lock_group().is_quiescent() {
            return true;
        }
        if started.elapsed() > DRAIN_TIMEOUT {
            return false;
        }
        std::thread::sleep(DRAIN_POLL);
    }
}

/// The lease-then-catch-up body of [`Database::promote`], split out so the
/// public method's only job is the join-then-rollback-on-failure shape.
fn promote_inner(shared: &Arc<Shared>) -> Result<()> {
    if shared.needs_reopen() {
        let err = shared.check_healthy();
        // `promote` already joined the follow thread. The WAL was not
        // swapped, so the thread has to resume.
        restart_follow(shared);
        return err;
    }
    let root = match shared.store.filesystem_dir() {
        Some(root) => root,
        None => {
            restart_follow(shared);
            return Err(Error::semantic(
                "promote is only supported for native directory databases",
            ));
        }
    };
    // The writer lease is a native file lock. wasm cannot open a filesystem
    // database, so a store that still reports a directory adopts the WAL
    // without one.
    #[cfg(not(target_arch = "wasm32"))]
    {
        let wal_dir = relate_storage::wal_dir(&shared.store).unwrap_or(root);
        let lease = match take_writer_lease(root, wal_dir) {
            Ok(lease) => lease,
            Err(err) => {
                restart_follow(shared);
                return Err(err);
            }
        };
        if let Err(err) = adopt_writer(shared) {
            drop(lease);
            restart_follow(shared);
            return Err(err);
        }
        *shared.writer_lease.lock()? = Some(lease);
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = root;
        if let Err(err) = adopt_writer(shared) {
            restart_follow(shared);
            return Err(err);
        }
    }
    if let Err(role) = shared.write_role.try_promote() {
        #[cfg(not(target_arch = "wasm32"))]
        {
            *shared.writer_lease.lock()? = None;
        }
        restart_follow(shared);
        return Err(Error::internal(format!(
            "cannot promote writer from unexpected role {role:?}"
        )));
    }
    shared.persist_on_drop.store(true, Ordering::Release);
    restart_timers(shared);
    Ok(())
}

/// Apply the surviving WAL tail onto the loaded graph, then swap in a
/// writable WAL scanned from disk. The graph stays. A checkpoint gap
/// follows [`crate::FollowGapPolicy`] and does not load a second graph
/// when the policy is `Yield` (ADR-0440, ADR-0441).
///
/// Called only with the writer lease already held, so no other writer can
/// append during the scan, and a torn-tail trim is as safe as it is for a
/// bootstrap open.
fn adopt_writer(shared: &Shared) -> Result<()> {
    follow::catch_up_to_tip(shared)?;
    if shared.needs_reopen() {
        return shared.check_healthy();
    }
    // The followed commits created ids this handle's allocators never
    // issued: its first write allocates past them.
    let read = shared.follow_apply_guard()?;
    shared.advance_allocators(&read)?;
    drop(read);
    // ADR-0837: a folder store's load record stayed at this handle's own
    // load while the previous writer checkpointed; the new writer's commit
    // checks and checkpoints read the folder as the last checkpoint left
    // it.
    shared.store.refresh_folder()?;
    let applied = {
        let wal = shared.wal.lock()?;
        wal.lsn
    };
    // A promote trims a torn tail exactly as a bootstrap open does, so it
    // reports it the same way (LABS-1535) — one helper, both writable opens,
    // each tail the moment it is trimmed so a failure below cannot swallow it.
    let mut wal = relate_storage::open_writer_wal_notifying(
        &shared.store,
        shared.resolved.wal_payload_limit,
        &mut crate::report_trimmed_tail,
    )?;
    if wal.lsn != applied {
        return Err(Error::storage(format!(
            "promote WAL LSN {} does not match the applied LSN {applied}",
            wal.lsn
        )));
    }
    wal.set_ontology_held(shared.ontology.get().is_some());
    let mut slot = shared.wal.lock()?;
    *slot = wal;
    Ok(())
}

/// The drain-checkpoint-release body of [`Database::demote`]. On `Err`,
/// the writer lease is still held and `writable` is still `true`: the
/// timers this handle needs as the writer are restarted before returning,
/// so a failed demote leaves the writer exactly as it was.
fn demote_inner(shared: &Arc<Shared>, drain: DrainGuard<'_>) -> Result<()> {
    if !wait_for_drain(shared) {
        return Err(Error::internal(
            "demote timed out waiting for in-flight commits to finish",
        ));
    }
    crate::checkpoint::checkpoint_with(shared, crate::checkpoint::Trigger::Explicit)?;
    stop_timers(shared)?;
    // Hold the publication write lock across the WAL swap and the lease
    // release. `commit_replicated` re-checks `ensure_writable` under that
    // lock, so it either finishes first or observes the follower.
    let publication = match begin_publication(shared) {
        Ok(publication) => publication,
        Err(err) => {
            restart_timers(shared);
            return Err(err);
        }
    };
    // The graph already matches the checkpoint just written. The follow
    // thread only needs a read-only WAL: `poll_follow` refuses the append
    // handle. Swapping that WAL in while this process still holds the
    // writer lease means no other writer can append during the scan.
    if let Err(err) = adopt_follower_wal(shared) {
        drop(publication);
        restart_timers(shared);
        return Err(err);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        *shared.writer_lease.lock()? = None;
    }
    shared.persist_on_drop.store(false, Ordering::Release);
    drain.complete();
    drop(publication);
    Ok(())
}

/// Replace the append WAL with a read-only one positioned at the published
/// checkpoint. The loaded graph stays.
fn adopt_follower_wal(shared: &Shared) -> Result<()> {
    let wal = relate_storage::open_follower_wal(&shared.store, shared.resolved.wal_payload_limit)?;
    let mut slot = shared.wal.lock()?;
    *slot = wal;
    Ok(())
}

impl Database {
    /// Take over as writer from a WAL follower (ADR-0440, engine ADR-0440).
    ///
    /// No-op if this handle is already the writer, whether it opened
    /// [`crate::OpenMode::Writable`] or was promoted before. A `ReadOnly`
    /// open can never become one. A demoted writer, including one that
    /// opened writable, takes the same writer lease a follower's promote
    /// takes.
    ///
    /// Joins the follow thread first — so a concurrent tick cannot race the
    /// catch-up below — then takes the writer lease: a second writer
    /// (another process, or another handle this one already promoted)
    /// fails exactly as a second `Writable` open would, with
    /// [`Error::Locked`]. Only with the lease held does it apply any
    /// surviving WAL tail onto the loaded graph and swap in a writable WAL
    /// rescanned from disk. The graph stays. A checkpoint gap follows
    /// [`crate::FollowGapPolicy`]: `Yield` latches `follow-gap` instead of
    /// loading a second graph. Then it flips the live writable fact and
    /// starts the checkpoint and durability timers. A failure before the
    /// append WAL is installed drops the lease and restarts the follow
    /// thread, leaving this handle a follower. A failure after that swap
    /// does not restart the thread: it would poll the append WAL. A handle
    /// that already needs reopen returns that error without taking the
    /// lease.
    pub fn promote(&self) -> Result<()> {
        let shared = &self.inner;
        // One role change at a time. Two promotes otherwise both pass the
        // writable check, and the loser's failure path restarts a follow
        // thread against the winner's append WAL.
        let _role = shared.role.lock()?;
        if shared.resolved.mode.is_fixed_read_only() {
            return Err(Error::semantic(
                "promote cannot make a read-only open the writer",
            ));
        }
        if shared.write_role.is_writer() {
            return Ok(());
        }
        if let Err(err) = shared.follow_ctl.stop_and_join() {
            restart_follow(shared);
            return Err(err);
        }
        promote_inner(shared)
    }

    /// Hand writer status back to a follower (ADR-0440, engine ADR-0440).
    ///
    /// Releases the one writer lease, whether [`Self::promote`] took it or
    /// a writable open did. No-op if this handle is already a follower.
    /// `:memory:` has no lease to hand off.
    ///
    /// Sets `draining` first: [`crate::shared::ensure_writable`] then
    /// refuses every new write with the retryable `writer-draining`
    /// [`Error::ResourceLimit`] (429 over Relate HTTP, the transient
    /// `MemoryPoolOutOfMemoryError` over Bolt) while a write already
    /// admitted into the group-commit queue finishes and is checkpointed,
    /// never cancelled. Waits for that queue to drain, checkpoints, stops
    /// the timers, reopens the WAL read-only at that checkpoint, and keeps
    /// the loaded graph. Then it releases the writer lease, still holding
    /// the publication write lock, and restarts the follow thread. A
    /// failure before that release leaves this handle the writer — the
    /// timers restart too — because the lease was never released and
    /// `writable` was never cleared. Restarting the follow thread after
    /// the release is best-effort: a spawn failure is logged and does not
    /// report the demotion as failed. `draining` clears whether this
    /// succeeds or fails.
    ///
    /// A writer detaches its database by calling this and then dropping
    /// the handle (ADR-0684): one full checkpoint covers every
    /// acknowledged commit, including under `EverySecond` durability, and
    /// it is published before the lease is released. The drop that
    /// follows writes no second checkpoint. A follower detaches by the
    /// drop alone.
    pub fn demote(&self) -> Result<()> {
        let shared = &self.inner;
        let _role = shared.role.lock()?;
        if shared.write_role.is_read_only() {
            return Ok(());
        }
        if shared.store.filesystem_dir().is_none() {
            return Err(Error::semantic(
                "demote is only supported for native directory databases",
            ));
        }
        let drain = shared
            .write_role
            .begin_drain()
            .map_err(|role| Error::internal(format!("cannot begin demote drain from {role:?}")))?;
        demote_inner(shared, drain)?;
        restart_follow(shared);
        Ok(())
    }

    /// Whether this handle is mid-`demote`: new writes refuse retryably,
    /// but the handle is still the writer until the drain finishes
    /// (ADR-0440). A client implementing embedded Relate can read this
    /// while it still serves the open handle.
    pub fn is_draining(&self) -> bool {
        self.inner.write_role.is_draining()
    }
}
