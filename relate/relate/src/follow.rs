//! Tail a native WAL and reload when a checkpoint leaves a gap (ADR-0137).

use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use relate_storage::{published_checkpoint_lsn, WalCatchUp};

use crate::checkpoint::{self, begin_follow_apply, begin_reload_swap};
use crate::shared::{ApplyFailure, RecoveryFailure};
#[cfg(test)]
use crate::Database;
use crate::{Result, Shared, ThreadStop};

#[cfg(test)]
#[derive(Default)]
#[expect(clippy::struct_excessive_bools, reason = "predates the lint")]
pub(crate) struct FollowTest {
    pub paused: bool,
    pub parked: bool,
    pub reloads: u64,
    /// Fail the Nth applied record from arming (1-based countdown), then clear.
    pub fail_apply_on: u32,
    /// The next `reload` returns an error, then clears.
    pub fail_reload: bool,
    /// The next poll returns an error before it reads the WAL, then clears.
    pub fail_poll: bool,
}

#[cfg(test)]
impl FollowTest {
    /// Consume the armed poll failure (fire once, then clear).
    pub(crate) fn take_fail_poll(&mut self) -> bool {
        std::mem::take(&mut self.fail_poll)
    }

    /// Consume the armed reload failure (fire once, then clear).
    pub(crate) fn take_fail_reload(&mut self) -> bool {
        std::mem::take(&mut self.fail_reload)
    }

    /// Decrement the armed 1-based apply-failure countdown, returning `true`
    /// on the Nth applied record from arming and clearing to `0`.
    pub(crate) fn countdown_fail_apply(&mut self) -> bool {
        match self.fail_apply_on {
            0 => false,
            1 => {
                self.fail_apply_on = 0;
                true
            }
            n => {
                self.fail_apply_on = n - 1;
                false
            }
        }
    }
}

const POLL: Duration = Duration::from_millis(50);
const PIN_WAIT: Duration = Duration::from_millis(1);
#[cfg(test)]
const PIN_STALL_AFTER: u32 = 2;
#[cfg(not(test))]
const PIN_STALL_AFTER: u32 = 5_000;

/// The follower's test gate under its poison-recovery lock — the one
/// acquire every consumer shares (the follower's poll/apply/reload hooks
/// and the Database test controls below).
#[cfg(test)]
fn follow_test_gate(shared: &Shared) -> std::sync::MutexGuard<'_, FollowTest> {
    shared
        .follow_test
        .lock()
        .unwrap_or_else(|err| err.into_inner())
}

/// Spawn the follow thread and return its handle. Before ADR-0440 this
/// detached the handle immediately — a paused follower waits on its own
/// gate, and joining it from `Database::drop` would stall until that gate
/// opens — and that is still true: `Database::drop` reaches this thread
/// only through [`crate::shared::Shared::signal_background`], which
/// signals without joining. `Database::promote` is the one caller that
/// does join: it needs the thread fully stopped, not just signaled,
/// before it takes the writer lease.
pub(crate) fn spawn(weak: Weak<Shared>, stop: Arc<ThreadStop>) -> Result<JoinHandle<()>> {
    let ctl = Arc::clone(&stop);
    crate::spawn_interval_worker("relate-follow", weak, stop, POLL, move |shared| {
        follow_tick(shared, &ctl)
    })?
    .ok_or_else(|| relate_core::Error::internal("follow thread did not spawn"))
}

fn follow_tick(shared: &Shared, stop: &ThreadStop) {
    park_while_paused(shared);
    if shared.follow_failed() {
        return;
    }
    // A bounded batch per poll (ADR-0555): drain a longer lag within this
    // tick, so catching up is not paced at one batch per interval, and yield
    // to a shutdown between batches.
    match drain(shared, || !stop.stopped()) {
        Ok(()) => shared.clear_transient_failure(),
        Err(err) => shared.record_failure(err),
    }
}

#[derive(PartialEq, Eq)]
enum CatchUp {
    /// A WAL batch landed; another poll may still find frames.
    Applied,
    /// The poll is idle, or a gap/partial-apply recovery replaced the graph.
    Done,
}

/// Poll until the handle reaches the WAL tip. The caller holds the writer
/// lease, so no new commit appears between polls.
pub(crate) fn catch_up_to_tip(shared: &Shared) -> Result<()> {
    drain(shared, || true)
}

/// Poll until the handle reaches the WAL tip or `more` says stop.
fn drain(shared: &Shared, more: impl Fn() -> bool) -> Result<()> {
    while catch_up(shared)? == CatchUp::Applied && more() {}
    Ok(())
}

fn park_while_paused(shared: &Shared) {
    #[cfg(test)]
    {
        let mut gate = follow_test_gate(shared);
        if !gate.paused {
            gate.parked = false;
            return;
        }
        gate.parked = true;
        shared.follow_test_cv.notify_all();
        while gate.paused {
            gate = match shared.follow_test_cv.wait(gate) {
                Ok(gate) => gate,
                Err(err) => err.into_inner(),
            };
        }
        gate.parked = false;
    }
    #[cfg(not(test))]
    {
        let _ = shared;
    }
}

fn apply_record(
    shared: &Shared,
    publication: &checkpoint::Publication<'_>,
    record: relate_storage::WalRecord,
) -> std::result::Result<(), ApplyFailure> {
    #[cfg(test)]
    if follow_test_gate(shared).countdown_fail_apply() {
        return Err(ApplyFailure::Apply(relate_core::Error::storage(
            "injected follow apply failure",
        )));
    }
    // `publication` proves the exclusive publication write lock is held,
    // making both the `GraphCell` read and in-place redo apply sound.
    let graph: &relate_executor::Graph = shared.graph.get(publication);
    shared
        .store
        .record_replayed(&record.ops, record.commit_ts, graph)
        .map_err(ApplyFailure::Record)?;
    graph
        .apply_redo(record.ops, record.commit_ts)
        .map_err(ApplyFailure::Apply)
}

fn apply_follow_batch(
    shared: &Shared,
    publication: &checkpoint::Publication<'_>,
    records: Vec<relate_storage::WalRecord>,
    commit_cursor: impl FnOnce(&mut relate_storage::Wal) -> Result<()>,
) -> std::result::Result<u64, ApplyFailure> {
    for record in records {
        apply_record(shared, publication, record)?;
    }
    let mut wal = shared
        .wal
        .lock()
        .map_err(|e| ApplyFailure::Cursor(e.into()))?;
    commit_cursor(&mut wal).map_err(ApplyFailure::Cursor)?;
    Ok(wal.lsn)
}

/// Poll the WAL once and apply any surviving batch, or run recovery on a gap
/// or torn apply. Returns `CatchUp::Applied` when a batch landed and another
/// poll may still find frames, or `CatchUp::Done` when idle or replaced by
/// recovery.
fn catch_up(shared: &Shared) -> Result<CatchUp> {
    #[cfg(test)]
    if follow_test_gate(shared).take_fail_poll() {
        return Err(relate_core::Error::storage("injected follow poll failure"));
    }
    let checkpoint_lsn = published_checkpoint_lsn(&shared.store)?;
    shared.store.follow_checkpoint(checkpoint_lsn)?;
    let caught = {
        let mut wal = shared.wal.lock()?;
        wal.poll_follow(checkpoint_lsn)?
    };
    match caught {
        WalCatchUp::Idle => Ok(CatchUp::Done),
        WalCatchUp::Records { records, cursor } => {
            let publication = begin_follow_apply(shared)?;
            let lsn = match apply_follow_batch(shared, &publication, records, |wal| {
                wal.commit_follow_cursor(cursor)
            }) {
                Ok(lsn) => lsn,
                Err(failure) => {
                    recover_partial_apply(shared, publication, failure)?;
                    return Ok(CatchUp::Done);
                }
            };
            shared.publish_data_state(
                &publication,
                lsn,
                shared.graph.get(&publication).commit_ts(),
            );
            drop(publication);
            Ok(CatchUp::Applied)
        }
        WalCatchUp::Gap => {
            recover_gap(shared)?;
            Ok(CatchUp::Done)
        }
    }
}

/// If this follower is configured to yield on gap or torn apply (ADR-0441),
/// latch `follow-gap` permanently so [`crate::Database::needs_reopen`]
/// becomes true and return it as `Err`; returns `Ok(())` under
/// `FollowGapPolicy::Reload`.
fn yield_if_configured(shared: &Shared, cause: Option<&ApplyFailure>) -> Result<()> {
    if shared.resolved.follow_gap != crate::FollowGapPolicy::Yield {
        return Ok(());
    }
    if let Some(failure) = cause {
        eprintln!("relate: follow yielding for reopen after {failure}");
    }
    let err = relate_core::Error::resource_limit(relate_core::Error::FOLLOW_GAP, 0, true);
    shared.record_yielded(err.clone());
    Err(err)
}

/// A gap reloads beside the live graph, or latches `follow-gap` when the
/// host asked to reopen this engine itself (ADR-0441).
fn recover_gap(shared: &Shared) -> Result<()> {
    yield_if_configured(shared, None)?;
    reload(shared)
}

/// The in-memory graph may already contain partial mutations from this batch.
/// When configured to yield (ADR-0441), latch `follow-gap` under the
/// publication lock so the host reopens; otherwise fence readers with the
/// typed apply `failure` before releasing the publication lock, invalidate
/// cached plans, and reload from disk (`reload` clears the recovery fence
/// under its swap lock on success). If the reload fails, stop the follower
/// permanently with a typed [`RecoveryFailure`] carrying both the reload
/// error and the apply failure that triggered recovery.
fn recover_partial_apply(
    shared: &Shared,
    publication: checkpoint::Publication<'_>,
    failure: ApplyFailure,
) -> Result<()> {
    yield_if_configured(shared, Some(&failure))?;
    shared.record_recovering(failure.clone());
    {
        let mut changes = shared.lock_token_changes();
        shared.invalidate_plans(&mut changes);
    }
    drop(publication);
    match reload(shared) {
        Ok(()) => Ok(()),
        Err(reload_err) => {
            let recovery = RecoveryFailure {
                reload: reload_err.clone(),
                apply: failure,
            };
            eprintln!(
                "relate: follow reload failed while recovering from {}: {}",
                recovery.apply, recovery.reload
            );
            shared.record_recovery_failure(recovery);
            Err(reload_err)
        }
    }
}

/// Reload the loaded graph and WAL from disk, read-only (ADR-0137). Used
/// by the follow tick after a gap. [`Database::demote`] does not call this:
/// the graph it just checkpointed is already current, and the follow thread
/// only needs the WAL reopened read-only.
pub(crate) fn reload(shared: &Shared) -> Result<()> {
    #[cfg(test)]
    {
        let mut gate = follow_test_gate(shared);
        if gate.take_fail_reload() {
            return Err(relate_core::Error::storage(
                "injected follow reload failure",
            ));
        }
    }
    // The replacement is private until the swap. Queries keep reading the
    // installed graph for the whole disk load.
    // ADR-0804: the reload's walk runs under the SESSION's frozen
    // admission — the open's resolution, read here off the surviving
    // services bundle — so an edited `relate.yaml` changes the next
    // open, never this session's admission or its `SHOW SETTINGS` row
    // (the preview set's own mid-follow rule). The reload's own config
    // read stays the load's, inside the open.
    let admission =
        relate_storage::OpenAdmission::Frozen(shared.system.markdown_exclude().to_vec());
    // ADR-0837: a folder store's reload loads — and replays the WAL —
    // into a fork of its folder state, installed only once the reloaded
    // graph serves: a refused reload leaves the state the old graph's
    // commit gate and checkpoint read untouched.
    let store = shared.store.with_forked_folder();
    let (
        crate::open::ScreenedOpen {
            graph,
            wal,
            ontology,
            committed,
            // ADR-0719: the reload's load re-read the config for the
            // locator (the discovery above consumed it); the preview
            // declaration is deliberately not re-consulted — the
            // dialect set is the open's own, carried frozen on the
            // services bundle, so a config edit mid-follow changes
            // the next open, never this session.
            config: _,
            folder_keys,
        },
        peak,
    ) = crate::open::open_store_scoped(
        &store,
        crate::OpenMode::ReadOnly,
        shared.resolved.wal_payload_limit,
        shared.resolved.load_threads,
        &admission,
        // A follower applies incremental WAL commits after reload and may
        // promote to writer (ADR-0440), so it always retains reverse maps.
        false,
    )?;
    crate::check_loaded_graph(&graph)?;
    // ADR-0703: a reload builds a fresh graph — the resolved opt-in
    // re-attaches the store here, or the banner's attached claim would
    // silently stop being true after the first gap the follower reloads
    // through. The quiescence is the reload's own (queries keep reading
    // the installed graph until the swap). A refusal degrades —
    // [`reattach_resolved_store`] owns that policy and its note.
    if let Some(note) = crate::open::reattach_resolved_store(&graph, shared.resolved.vortex_store) {
        eprintln!("note: {note}");
    }
    // The reload re-applies the committed schema (ADR-0649): the file
    // may have changed while following, and the reloaded graph carries
    // only the checkpointed state. The facts run against the replacement
    // graph — private until the swap, so before the pin wait and the
    // publication write lock — and a failing application refuses the
    // reload with the old graph still serving, never a half-applied
    // state. The committed state follows the swap — installed when the
    // file is present, cleared when the reload read none — so the flag
    // always mirrors the store the handle serves.
    // ADR-0719's re-cut, the reload arm: the document half decides
    // over the open's own resolved set — carried frozen on the services
    // bundle, never re-resolved by a reload — read under the publication
    // read guard the live graph's deref requires (ADR-0137): the follow
    // thread's own, which a stored transient follow error does not refuse,
    // since this reload is what clears it.
    let committed = match committed {
        Some(committed) => {
            let read = shared.follow_apply_guard()?;
            Some(crate::committed::resolve(
                committed,
                shared.graph.get(&read).preview(),
            ))
        }
        None => None,
    };
    // The open's store-schema install (facts, implicit keys, and the
    // ADR-0837 folder check) on the replacement graph — a refused reload
    // keeps the old graph serving, and a full-graph scan never holds the
    // readers' publication lock.
    crate::committed::apply_store_schema(&graph, &store, committed.as_ref(), folder_keys.as_ref())?;
    // An open statement or explicit transaction holds a pin after it has
    // dropped `read_guard`. Wait until those pins are gone, and hold the
    // publication write lock across the swap so a new pin cannot start.
    let publication =
        wait_for_unpinned_publication(shared, "follow reload is waiting for a snapshot pin")?;
    // `install_reloaded` carries the services bundle, catalog, and the
    // checkpoint's ontology document; see its doc.
    // The reloaded document state is decided before the swap and
    // installed with the WAL's segment magic by the one paired installer.
    let installed = crate::committed::installed_document(committed.as_ref(), ontology);
    shared.install_reloaded(&publication, graph, wal, installed)?;
    shared.store.adopt_folder(&store);
    shared
        .open_peak_transient_bytes
        .store(peak, std::sync::atomic::Ordering::Relaxed);
    crate::ontology::set_committed_source(shared, committed.is_some());
    // Clear any transient recovery or pin-stall fence before releasing the
    // publication write lock so readers immediately observe the clean graph.
    shared.clear_transient_failure();
    // Count before the write unlock. A query that then observes the new
    // graph happens-after this increment.
    #[cfg(test)]
    {
        let mut gate = follow_test_gate(shared);
        gate.reloads = gate.reloads.saturating_add(1);
    }
    drop(publication);
    Ok(())
}

/// Wait until no reader holds a snapshot pin, then return the publication
/// write guard already held across that check. Shared by this module's own
/// `reload` (back to a read-only follower) and `Database::promote`'s
/// writable reload (ADR-0440): both swap the loaded graph and WAL under
/// exactly this guard, so the pin-wait loop lives once. `stall_message`
/// names what is waiting, for the health record raised after
/// `PIN_STALL_AFTER` waits — the two callers wait for different things, so
/// the message is the caller's to choose.
pub(crate) fn wait_for_unpinned_publication<'a>(
    shared: &'a Shared,
    stall_message: &'static str,
) -> Result<checkpoint::Publication<'a>> {
    let mut waits = 0u32;
    loop {
        let publication = begin_reload_swap(shared)?;
        if !shared.graph.get(&publication).snapshot_pinned() {
            return Ok(publication);
        }
        drop(publication);
        waits = waits.saturating_add(1);
        if waits == PIN_STALL_AFTER {
            shared.record_failure(relate_core::Error::storage(stall_message));
        }
        std::thread::sleep(PIN_WAIT);
    }
}

/// The test controls of the follower (the gate the impl above parks on):
/// one poison-recovery acquire of the gate for every control — the
/// follow end-to-end suite (src/tests/follow.rs) drives the follower
/// through them.
#[cfg(test)]
impl Database {
    /// Park the follower and wait until it is parked — one operation, so a
    /// test cannot pause without waiting (the pair was mandatory anyway).
    pub(crate) fn park_follow(&self) {
        {
            let mut gate = follow_test_gate(&self.inner);
            gate.paused = true;
        }
        self.inner.follow_test_cv.notify_all();
        self.wait_follow_parked();
    }

    /// Resume the parked follower.
    pub(crate) fn resume_follow(&self) {
        {
            let mut gate = follow_test_gate(&self.inner);
            gate.paused = false;
        }
        self.inner.follow_test_cv.notify_all();
    }

    fn wait_follow_parked(&self) {
        let mut gate = follow_test_gate(&self.inner);
        let started = std::time::Instant::now();
        while !gate.parked {
            let (next, timeout) = self
                .inner
                .follow_test_cv
                .wait_timeout(gate, std::time::Duration::from_secs(2))
                .unwrap_or_else(|e| e.into_inner());
            gate = next;
            if timeout.timed_out() || started.elapsed() > std::time::Duration::from_secs(2) {
                break;
            }
        }
        assert!(gate.parked, "follower did not park");
    }

    pub(crate) fn fail_follow_apply_on(&self, n: u32) {
        follow_test_gate(&self.inner).fail_apply_on = n;
    }

    pub(crate) fn fail_next_follow_reload(&self) {
        follow_test_gate(&self.inner).fail_reload = true;
    }

    pub(crate) fn fail_next_follow_poll(&self) {
        follow_test_gate(&self.inner).fail_poll = true;
    }

    pub(crate) fn follow_reloads(&self) -> u64 {
        follow_test_gate(&self.inner).reloads
    }
}
