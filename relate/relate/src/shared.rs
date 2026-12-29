//! The store handle connections share: [`Shared`], the [`GraphCell`]
//! publication contract it holds, and the guards that read it.

use relate_core::atomic64::AtomicU64;
#[cfg(not(target_arch = "wasm32"))]
use relate_storage::WriterLease;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::thread::JoinHandle;

use relate_core::{ce_messages, Namespace};
use relate_executor::Graph;
use relate_storage::{StoreTarget, Wal};

use crate::checkpoint::{self, schedule_checkpoint};
use crate::commit::GroupCommit;
use crate::commit_timing::CommitTimingBuf;
use crate::engines::{self, LiveQuery, LiveWrite};
#[cfg(test)]
use crate::follow;
use crate::plan_cache;
use crate::token_changes;
use crate::{ontology, Error, Result};

#[cfg(test)]
pub(crate) use cell::GraphRead;
pub(crate) use cell::{CellId, CellWitness, GraphCell, PinTarget, Pinned, PinnedEngine, ReadGuard};

pub(crate) struct Shared {
    /// The `neo4j` namespace: the live graph the WAL and snapshots persist
    /// (ADR-0116 §10), behind a cell so a follower can replace it (ADR-0137).
    pub(crate) graph: GraphCell,
    /// The `system` namespace slot (ADR-0116 §10): an empty graph. The
    /// `system_ontologies` namespace has no slot — it is hidden
    /// (ADR-0830): no statement or session can be routed to it, so no
    /// graph can ever be installed there.
    ///
    /// This slot is never replaced by a follow reload, so it is also the
    /// store's surviving handle to the one `StoreServices` bundle: a
    /// replacement `neo4j` graph re-points at it with
    /// `Graph::share_services_from` instead of re-copying store-level
    /// fields. That bundle mixes configuration the store owns (the
    /// procedure registry, the LOAD CSV policy, the resolved preview set)
    /// with durable state restored from a checkpoint (the databases
    /// catalog, ADR-0276). The reload therefore first installs the catalog
    /// the checkpoint load restored into this bundle with
    /// `Graph::install_databases_from`, and only then shares it; a plain
    /// share would keep this slot's stale in-memory catalog over the
    /// checkpoint's newer one. Unlike the `GraphCell` above, this field is
    /// never replaced, so reading it needs no publication read guard — and
    /// the recovery reload, which `read_guard`'s health check would refuse,
    /// can still reach the bundle.
    pub(crate) system: LiveQuery,
    /// The resolved open-time knobs.
    pub(crate) resolved: OpenResolved,
    /// The live writer/draining/follower role (ADR-0440). Starts at
    /// `WriteRole::Writable` or `WriteRole::ReadOnly` from `resolved.mode`;
    /// `Database::promote` transitions `ReadOnly -> Writable` and `demote`
    /// transitions `Writable -> Draining -> ReadOnly` (restoring `Writable` on
    /// error or unwind via `DrainGuard`).
    pub(crate) write_role: AtomicWriteRole,
    /// Serializes [`Database::promote`] and [`Database::demote`] so one
    /// role change finishes, including its follow-thread repair, before
    /// the next begins.
    pub(crate) role: Mutex<()>,
    /// The one `.relate.writer` lease (ADR-0136, ADR-0738). A writable native
    /// open installs it here; [`Database::promote`] installs the same
    /// type; [`Database::demote`] drops it. `None` while this handle is a
    /// follower. Independent of the shared identity lock the store's
    /// `Vfs` holds for the process's whole life.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) writer_lease: Mutex<Option<WriterLease>>,
    pub(crate) store: StoreTarget,
    /// The store's commit gate (ADR-0837): every local commit enters it
    /// and is admitted through it; inert on every store but a folder
    /// store.
    pub(crate) commit_gate: crate::commit::CommitGate,
    pub(crate) persist_on_drop: AtomicBool,
    /// The store's ontology document comes from a committed schema
    /// file (ADR-0649): `db.ontology.set`/`drop` refuse while it is
    /// present — the file is the document's source. Set once, at the
    /// open tail that applied the committed schema.
    pub(crate) committed_ontology: AtomicBool,
    pub(crate) wal: LiveWrite,
    /// Serializes commit/replica application and poison publication with reads.
    pub(crate) publication: RwLock<()>,
    pub(crate) poisoned: AtomicBool,
    pub(crate) safe_lsn: AtomicU64,
    pub(crate) safe_ts: AtomicU64,
    #[cfg(test)]
    pub(crate) fail_after_append: AtomicBool,
    #[cfg(test)]
    pub(crate) fail_after_sync: AtomicBool,
    #[cfg(test)]
    pub(crate) read_pause: Mutex<Option<Arc<ReadPause>>>,
    pub(crate) group: Mutex<GroupCommit>,
    pub(crate) next_txn_id: AtomicU64,
    pub(crate) next_node_id: Arc<AtomicU64>,
    pub(crate) next_rel_id: Arc<AtomicU64>,
    /// `RELATE_COMMIT_TIMING=1`: record encode/write, sync_all, apply_redo.
    pub(crate) timing_on: AtomicBool,

    pub(crate) timing_dumped: AtomicBool,
    pub(crate) timing: Mutex<CommitTimingBuf>,
    pub(crate) checkpoint_busy: Mutex<checkpoint::CheckpointState>,
    pub(crate) checkpoint_cv: Condvar,
    /// The checkpoint timer, when one is running. Installed at open for a
    /// writable store, or by `Database::promote`; stopped and joined by
    /// `Database::demote` or `Database::drop` (ADR-0440).
    pub(crate) timer: BgWorker,
    /// The 1s WAL-sync timer (`DurabilityMode::EverySecond`), same lifecycle
    /// as `timer`.
    pub(crate) durability_timer: BgWorker,
    pub(crate) durability_error: Mutex<Option<Error>>,
    /// ADR-0503: the per-store plan cache. Shared by every connection of
    /// the store; entries are template-keyed and stats-generation-coupled
    /// (see `plan_cache`). The mutex is taken only for short data
    /// critical sections — never held across a parse, a plan, or another
    /// lock — and always either alone or inside the publication read
    /// guard, in that order.
    pub(crate) plan_cache: Mutex<plan_cache::PlanCache>,
    /// ADR-0503: the store's stats generation. Advanced by two writers:
    /// [`Shared::publish_data_state`] (with the safe horizon under the
    /// exclusive publication write lock at every applied commit, follower
    /// batch apply, and graph replacement) and [`Shared::invalidate_plans`]
    /// (under the `token_changes` mutex for partial-apply recovery and
    /// poison recovery, which may run under a read guard). Monotonic and
    /// never reset on reload.
    pub(crate) stats_generation: plan_cache::StatsGeneration,
    /// ADR-0687: lock-free mirror of the full-invalidation epoch in
    /// `token_changes`, read with `Acquire` by `PlanStamps::read_under_guard`
    /// without taking the `token_changes` mutex on cache hits.
    pub(crate) token_epoch: Arc<AtomicU64>,
    /// ADR-0687: the per-token last-changed table and the full-invalidation
    /// epoch. Mutated by [`Shared::publish_data_state`] (drains the graph's
    /// changed-token set, stamps it at the new generation, and bumps the
    /// epoch for schema DDL), by [`Shared::invalidate_plans`] (bumps both
    /// generation and epoch for partial-apply recovery and mutex-poison
    /// recovery), and by [`Shared::install_reloaded`] (re-bases it whole on
    /// graph replacement). The admission check reads it under the publication
    /// read guard.
    pub(crate) token_changes: Mutex<token_changes::TokenChanges>,
    /// The store's current ontology document, verbatim (ADR-0120 §1);
    /// `None` when the store holds no ontology. Shared as an `Arc<str>`
    /// handle so the per-statement capture is a pointer clone.
    pub(crate) ontology: ontology::OntologySlot,
    /// The follower's single health fact (ADR-0137): the last transient
    /// error while retrying, or the permanent failed-apply-and-reload error
    /// that fences every later poll until the process reopens.
    pub(crate) follow_health: Mutex<FollowHealth>,
    /// The follow thread, when one is running. Installed at open for
    /// `OpenMode::Follow`, or restarted by `Database::demote`; stopped
    /// (never joined here — see `stop_and_join`'s doc) by `Database::drop`,
    /// and stopped-and-joined by `Database::promote` before it takes the
    /// writer lease (ADR-0440).
    pub(crate) follow_ctl: BgWorker,
    /// The peak transient bytes of the latest load: set by the open, then
    /// replaced by each follower gap reload ([`Database::open_peak_transient_bytes`]).
    pub(crate) open_peak_transient_bytes: AtomicU64,
    /// Store-wide live transaction registry (ADR-0948).
    pub(crate) tx_registry: Arc<crate::tx_registry::LiveTransactionRegistry>,
    /// Timer workers and one-shot rotation checkpoints. Joined from
    /// [`crate::Database`]'s drop before this `Arc` can release the store lock.
    pub(crate) background: Mutex<Vec<JoinHandle<()>>>,
    #[cfg(test)]
    pub(crate) follow_test: Mutex<follow::FollowTest>,
    #[cfg(test)]
    pub(crate) follow_test_cv: Condvar,
    /// Tests only: a `(label, property)` pair every plan-time adapter of
    /// this store consults the per-key statistics for before planning. No
    /// production planner rung consults them yet, so the plan cache's
    /// statistics epoch is driven through this seam.
    #[cfg(test)]
    pub(crate) test_plan_consult: Mutex<Option<(String, String)>>,
    /// Statement-completion seam flag for pending per-key statistics builds
    /// (ADR-0696 §3): fast-path checked with `Acquire` by `Connection::serve_key_statistics`
    /// before taking the publication read guard. Set to `true` on store open,
    /// graph commit/publish, reload, and uncached admissions; cleared to `false`
    /// under guard when `graph.has_pending_key_stats()` is `false`.
    pub(crate) has_pending_key_stats: AtomicBool,
}

/// The loaded graph's next node/relationship ids as the store's `u64`
/// counters, refusing a negative persisted value — the same invariant
/// `check_loaded_graph` enforces, owned where the conversion happens.
fn loaded_graph_counters(graph: &Graph) -> Result<(u64, u64)> {
    let node = u64::try_from(graph.next_node_id())
        .map_err(|_| Error::internal("loaded graph's next node id is negative"))?;
    let rel = u64::try_from(graph.next_rel_id())
        .map_err(|_| Error::internal("loaded graph's next relationship id is negative"))?;
    Ok((node, rel))
}

/// Report one torn WAL tail a writable open trimmed (LABS-1535): one
/// stderr line, the same channel and `relate: ` prefix the resize and
/// staged-degrade notices use. Both writable opens — the bootstrap open
/// (`crate::open`) and a follower's promote (`crate::resize`) — report
/// through this one helper, each as the trim lands (the storage layer's
/// notifying opens), so a trimmed tail is never a silent repair on either
/// path, even when the open fails afterwards. Read-only opens never trim,
/// so they have nothing to report.
pub(crate) fn report_trimmed_tail(tail: &relate_storage::TrimmedTail) {
    eprintln!(
        "relate: WAL recovery trimmed a torn tail in {}: {} bytes discarded (unacknowledged frames, ADR-0114)",
        tail.path, tail.discarded_bytes
    );
}

/// The single write-admission gate every commit path calls before it
/// enqueues anything (ADR-0042, ADR-0440): draining refuses retryably, a
/// non-writable handle (frozen read-only, or a follower that was never
/// promoted) refuses non-retryably as before.
pub(crate) fn ensure_writable(shared: &Shared) -> Result<()> {
    match shared.write_role.load() {
        WriteRole::Writable => Ok(()),
        WriteRole::Draining => Err(Error::resource_limit(Error::WRITER_DRAINING, 0, true)),
        WriteRole::ReadOnly => Err(ce_messages::read_only_write()),
    }
}

/// [`ensure_writable`] for a planned statement: a plan that mutates the
/// store (`plan_mutates_store`, the one write-attempt fact) is refused on a
/// handle that cannot write. The role is one atomic load and the plan walk
/// runs only on a handle that cannot write, so a statement on a writable
/// handle pays nothing.
pub(crate) fn ensure_plan_writable(
    shared: &Shared,
    logical: &relate_planner::LogicalPlan,
) -> Result<()> {
    if !shared.write_role.is_writable() && crate::procedures::plan_mutates_store(logical) {
        ensure_writable(shared)?;
    }
    Ok(())
}

impl Shared {
    /// The type's birth-state policy: build the `system` slot, derive the
    /// safe horizon, and the counters from the loaded pair and the
    /// resolved open-time knobs. Every background worker starts empty
    /// (ADR-0440): the open path decides, after this call, whether to
    /// install a checkpoint timer, a durability timer, or a follow thread
    /// — the same decision `Database::promote` / `demote` later repeat, so
    /// it lives once in `open.rs` rather than split between here and there.
    pub(crate) fn new(
        graph: Graph,
        store: StoreTarget,
        wal: Wal,
        open: SharedOpenState,
    ) -> Result<Self> {
        let mut system = engines::in_memory(Graph::default());
        system.set_namespace(Namespace::System);
        system.share_services_from(&graph);
        let write_role = if open.resolved.mode.is_read_only() {
            WriteRole::ReadOnly
        } else {
            WriteRole::Writable
        };
        let safe_lsn = wal.lsn;
        let safe_ts = graph.commit_ts();
        let next_txn_id = AtomicU64::new(graph.commit_ts().saturating_add(1));
        let (next_node_id, next_rel_id) = loaded_graph_counters(&graph)?;
        let wal = engines::local_write(store.clone(), wal);
        let token_epoch = Arc::new(AtomicU64::new(0));
        let token_changes = Mutex::new(token_changes::TokenChanges::new(Arc::clone(&token_epoch)));
        Ok(Self {
            graph: GraphCell::new(graph),
            system,
            resolved: open.resolved,
            write_role: AtomicWriteRole::new(write_role),
            role: Mutex::new(()),
            #[cfg(not(target_arch = "wasm32"))]
            writer_lease: Mutex::new(None),
            commit_gate: open.commit_gate,
            store,
            // Armed by the open's tail once it finished: a refused open
            // never checkpoints a state it did not finish.
            persist_on_drop: AtomicBool::new(false),
            committed_ontology: AtomicBool::new(false),
            wal,
            publication: RwLock::new(()),
            poisoned: AtomicBool::new(false),
            safe_lsn: AtomicU64::new(safe_lsn),
            safe_ts: AtomicU64::new(safe_ts),
            #[cfg(test)]
            fail_after_append: AtomicBool::new(false),
            #[cfg(test)]
            fail_after_sync: AtomicBool::new(false),
            #[cfg(test)]
            read_pause: Mutex::new(None),
            group: Mutex::new(GroupCommit::default()),
            next_txn_id,
            next_node_id: Arc::new(AtomicU64::new(next_node_id)),
            next_rel_id: Arc::new(AtomicU64::new(next_rel_id)),
            timing_on: AtomicBool::new(open.commit_timing),

            timing_dumped: AtomicBool::new(false),
            timing: Mutex::new(CommitTimingBuf::default()),
            checkpoint_busy: Mutex::new(checkpoint::CheckpointState::default()),
            checkpoint_cv: Condvar::new(),
            timer: BgWorker::new("relate-checkpoint"),
            durability_timer: BgWorker::new("relate-durability"),
            durability_error: Mutex::new(None),
            plan_cache: Mutex::new(plan_cache::PlanCache::default()),
            stats_generation: plan_cache::StatsGeneration::default(),
            token_epoch,
            token_changes,
            ontology: ontology::OntologySlot::new(open.ontology),
            tx_registry: Arc::new(crate::tx_registry::LiveTransactionRegistry::new()),
            follow_health: Mutex::new(FollowHealth::healthy()),
            follow_ctl: BgWorker::new("relate-follow"),
            open_peak_transient_bytes: AtomicU64::new(open.open_peak_transient_bytes),
            background: Mutex::new(Vec::new()),
            #[cfg(test)]
            follow_test: Mutex::new(follow::FollowTest::default()),
            #[cfg(test)]
            follow_test_cv: Condvar::new(),
            #[cfg(test)]
            test_plan_consult: Mutex::new(None),
            has_pending_key_stats: AtomicBool::new(true),
        })
    }

    /// Move the id and transaction allocators past everything the graph
    /// holds — after a commit applied, and when a follower that applied
    /// other writers' commits becomes the writer (ADR-0440) — and answer
    /// the graph's commit timestamp. A negative graph counter refuses
    /// ([`loaded_graph_counters`]), never wrapping into the allocator.
    pub(crate) fn advance_allocators(&self, witness: &impl CellWitness) -> Result<u64> {
        let graph = self.graph.get(witness);
        let commit_ts = graph.commit_ts();
        let (next_node_id, next_rel_id) = loaded_graph_counters(graph)?;
        self.next_node_id.fetch_max(next_node_id, Ordering::Relaxed);
        self.next_rel_id.fetch_max(next_rel_id, Ordering::Relaxed);
        self.next_txn_id
            .fetch_max(commit_ts.saturating_add(1), Ordering::Relaxed);
        Ok(commit_ts)
    }

    /// Complete a fully synced and applied group or replicated record while
    /// WAL and publication are still serialized. A failed rotation makes the
    /// whole attempted publication uncertain, so the prior safe horizon stays
    /// frozen even though its redo may already be in memory and on disk.
    pub(crate) fn finish_applied_commit(
        self: &Arc<Self>,
        mut wal: MutexGuard<'_, Wal>,
        publication: checkpoint::Publication<'_>,
    ) -> Result<()> {
        let commit_ts = self.advance_allocators(&publication)?;

        let due = checkpoint::rotate_if_due(
            &mut wal,
            self.resolved.durability_mode,
            self.store.is_private_memory(),
        )
        .map_err(|cause| self.poison(&cause))?;
        self.publish_data_state(&publication, wal.lsn, commit_ts);
        drop(wal);
        drop(publication);
        // The checkpoint freezes its own cut; this commit only says one is
        // due. It takes the busy flag itself and returns when it loses.
        if due {
            schedule_checkpoint(self);
        }
        Ok(())
    }

    pub(crate) fn publish_data_state(
        &self,
        publication: &checkpoint::Publication<'_>,
        lsn: u64,
        ts: u64,
    ) {
        self.safe_lsn.store(lsn, Ordering::Release);
        self.safe_ts.store(ts, Ordering::Release);
        // ADR-0503: a published data state is a new one, so the generation
        // advances with it — ADR-0687 decides staleness per entry from the
        // stamps below, never from this bump alone. The pair is one
        // operation (this is the only horizon-publish site that is not a
        // data-state change's twin: every caller — the commit tail, the
        // follower's batch apply, a reload's graph install — changed the
        // store), so no future apply path can publish the horizon and forget
        // the generation.
        self.stats_generation.advance();
        // ADR-0687: the same writes' changed-token set is folded in at the
        // generation just advanced to, so a plan compiled before this publish
        // reads the change. The table owns the schema-versus-token decision
        // (`TokenChanges::record`), beside its replacement rule.
        let changes = self.graph.get(publication).take_applied_token_changes();
        self.lock_token_changes()
            .record(&changes, self.stats_generation.current());
        self.has_pending_key_stats.store(true, Ordering::Release);
    }

    /// Lock the group-commit queue under one poison-recovering policy: critical
    /// sections only push, drain, or check emptiness, never panicking mid-update.
    pub(crate) fn lock_group(&self) -> MutexGuard<'_, GroupCommit> {
        self.group
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Lock the store's per-token change table (ADR-0687), recovering from a
    /// poisoned mutex by advancing the full-invalidation epoch: the critical
    /// sections are a handful of slot writes, so a panic mid-section can at
    /// worst leave a torn table, and a torn table must never pass for a clean
    /// one — the epoch re-plans every entry. `clear_poison` leaves the mutex
    /// usable again, so the recovery happens once, not on every later lock.
    pub(crate) fn lock_token_changes(&self) -> MutexGuard<'_, token_changes::TokenChanges> {
        match self.token_changes.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                self.invalidate_plans(&mut guard);
                self.token_changes.clear_poison();
                guard
            }
        }
    }

    /// Advance both wholesale plan-invalidation counters together so cached
    /// plans and in-flight admissions observe one coherent epoch bump.
    pub(crate) fn invalidate_plans(&self, changes: &mut token_changes::TokenChanges) {
        self.stats_generation.advance();
        changes.advance_epoch();
    }

    /// Acquire the publication read guard, derive the target graph under it,
    /// and pin a snapshot before releasing the guard.
    ///
    /// The `pick` closure names the engine; a `GraphCell` is read only under
    /// the guard, and the pin is taken while the guard is held so it cannot
    /// interleave with a follower reload swap between `snapshot_pinned()` and
    /// `replace` (ADR-0137).
    pub(crate) fn acquire_guarded_pin<'a>(
        &'a self,
        pick: impl FnOnce(&'a Self) -> PinTarget<'a>,
    ) -> Result<Pinned<'a>> {
        let guard = self.read_guard()?;
        let engine = match pick(self) {
            PinTarget::Graph(cell) => cell.pin_engine(&guard)?,
            PinTarget::System(system) => PinnedEngine::system(system)?,
        };
        Ok(Pinned { guard, engine })
    }

    /// Acquire a guarded snapshot pin and verify `plan`'s coherence under the
    /// same guard; returns [`crate::plan_coherence::Coherent::StalePlan`] when
    /// the plan must be re-admitted.
    ///
    /// Coherence is always judged against the home `graph` (even when `pick`
    /// routes execution to `system`), because cached plans are ordered and
    /// priced against the home graph's tokens and statistics (ADR-0218).
    pub(crate) fn acquire_coherent_pin<'a>(
        &'a self,
        plan: &crate::plan_coherence::AdmittedPlan,
        pick: impl FnOnce(&'a Self) -> PinTarget<'a>,
    ) -> Result<crate::plan_coherence::Coherent<Pinned<'a>>> {
        let pinned = self.acquire_guarded_pin(pick)?;
        if plan.is_stale_under_guard(self, &pinned.guard) {
            return Ok(crate::plan_coherence::Coherent::StalePlan);
        }
        Ok(crate::plan_coherence::Coherent::Ready(pinned))
    }

    /// Install a graph loaded beside readers as one complete operation.
    /// Caller holds the publication write lock and `snapshot_pinned()` is
    /// false. The WAL lock is taken first and poison-mapped, before any
    /// mutation, and the service-bundle carry, the counters, the safe
    /// horizon, the graph, and the WAL swap all run under that guard: a
    /// failed WAL lock aborts the swap with the previous graph, WAL,
    /// services, and horizon intact, never a half-swapped store. The
    /// publication-write → WAL nesting matches every other taker
    /// (`flush_group`, `apply_replicated`); no path takes
    /// the two locks in the other order.
    ///
    /// Owning the bundle carry here keeps the swap atomic across modules:
    /// the reload caller hands over the pair it opened and `Shared` alone
    /// decides how the surviving `system` slot and the replacement bundle
    /// meet (ADR-0116 §10, ADR-0276).
    /// `_publication` is the exclusive publication lock the swap needs: the
    /// `GraphCell` write and the `system` bundle mutation are safe only
    /// while it is held, so taking it as a parameter makes the compiler
    /// enforce that at every call site (the dynamic `snapshot_pinned() ==
    /// false` half of the contract stays the caller's loop).
    pub(crate) fn install_reloaded(
        &self,
        publication: &checkpoint::Publication<'_>,
        mut graph: Graph,
        mut wal: Wal,
        ontology: Option<String>,
    ) -> Result<()> {
        // The horizon and the counters come from the very objects being
        // installed, so deriving them here (before the moves consume the
        // values) is the only honest source — a caller cannot pass a
        // mismatched pair.
        let commit_ts = graph.commit_ts();
        let lsn = wal.lsn;
        let (next_node_id, next_rel_id) = loaded_graph_counters(&graph)?;
        let mut slot = self.wal.lock()?;
        // ADR-0116 §10 / ADR-0371 / ADR-0378 / ADR-0276: the loaded graph
        // carries a fresh empty bundle. Re-point it at the store's one bundle
        // — carried by the `system` namespace graph, the slot a reload never
        // replaces — instead of copying store-level fields into it. The
        // bundle is frozen once shared (`configure_*` panics after
        // `share_services_from`), so this restores the procedure registry,
        // the LOAD CSV policy, and the resolved preview set exactly. Its
        // databases catalog is durable state, not configuration:
        // `open_store_readonly` already restored the checkpoint's table into
        // the loaded graph's own bundle, so install that into the surviving
        // bundle first or the share would keep the store's stale copy.
        self.system.install_databases_from(&graph);
        graph.share_services_from(&self.system);
        // ADR-0120 §1/§4: the checkpoint's ontology document is store-level
        // durable state like the catalog above — install it with the swap,
        // or a follower parked across a writer's `db.ontology.set` +
        // checkpoint serves the stale document after the gap reload. The
        // canonical installer moves the document and the WAL's segment-magic
        // flag together, so the reloaded WAL cannot disagree with the
        // document it serves.
        ontology::install_ontology_state(self, &mut wal, ontology);
        self.next_node_id.store(next_node_id, Ordering::Relaxed);
        self.next_rel_id.store(next_rel_id, Ordering::Relaxed);
        self.next_txn_id
            .store(commit_ts.saturating_add(1), Ordering::Relaxed);
        self.publish_data_state(publication, lsn, commit_ts);
        // ADR-0687: the replacement graph's interner ids are unrelated to
        // the installed graph's, so no footprint check may cross the swap —
        // the epoch moves past every entry and the table starts empty. The
        // replacement's own open-time application (its committed schema) is
        // its baseline, drained and discarded here rather than read as fresh
        // DDL by the next publish.
        self.lock_token_changes().on_graph_replacement();
        self.graph.replace(publication, graph);
        drop(self.graph.get(publication).take_applied_token_changes());
        *slot = wal;
        Ok(())
    }

    /// The publication read guard for a diagnostic probe that cannot return
    /// an error (`Database::vortex_store_attached` and the like): no health
    /// check, so a failed or recovering handle answers exactly as before.
    /// A poisoned lock is recovered, because the lock guards `()` — a
    /// panicking holder can leave no torn state behind it, and the guard
    /// still excludes a reload's `replace`.
    pub(crate) fn diagnostic_read_guard(&self) -> ReadGuard<'_> {
        ReadGuard::new(
            self.publication
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            self.graph.id(),
        )
    }

    /// Tests only: the live engine read under a fresh publication read
    /// guard that lives as long as the returned value. Never call it while
    /// this thread holds the publication write lock.
    #[cfg(test)]
    pub(crate) fn graph_read(&self) -> GraphRead<'_> {
        GraphRead {
            guard: self.diagnostic_read_guard(),
            cell: &self.graph,
        }
    }

    /// The publication read lock alone, branded with the cell it guards: no
    /// health check, for callers that apply their own.
    pub(crate) fn lock_read(&self) -> Result<ReadGuard<'_>> {
        Ok(ReadGuard::new(self.publication.read()?, self.graph.id()))
    }

    pub(crate) fn read_guard(&self) -> Result<ReadGuard<'_>> {
        let guard = self.lock_read()?;
        self.check_healthy()?;
        Ok(guard)
    }

    /// The store's current commit timestamp, read under the publication
    /// read guard. This is THE way to read `commit_ts()` from a facade
    /// path outside a commit pipeline: the `GraphCell` deref contract
    /// requires the guard (a concurrent `--follow` reload may `replace`
    /// the graph mid-deref otherwise, ADR-0137). The guard is scoped to
    /// this one read and released on return — callers must not hold a
    /// read guard across `try_wal_commit`: that path's flush takes the
    /// publication WRITE lock (`flush_group` → `begin_publication`),
    /// which a held read guard would deadlock on the same thread (the
    /// `commit_optimistic` scoped-guard rule, commit.rs).
    pub(crate) fn commit_ts(&self) -> Result<u64> {
        let read = self.read_guard()?;
        Ok(self.graph.get(&read).commit_ts())
    }
    #[cfg(test)]
    pub(crate) fn pause_admitted_read(&self) {
        let pause = self.read_pause.lock().unwrap().take();
        if let Some(pause) = pause {
            pause.entered.wait();
            pause.release.wait();
        }
    }
    /// Read guard for the follow thread's own reload schema resolution. It
    /// skips the stored error check: that state holds the previous poll's
    /// error, and the reload that clears it must not be refused because of
    /// it. WAL poisoning still refuses the guard.
    pub(crate) fn follow_apply_guard(&self) -> Result<ReadGuard<'_>> {
        let guard = self.lock_read()?;
        self.check_poisoned()?;
        Ok(guard)
    }
    /// The one spelling of a `follow_health` **write** lock: a poisoned
    /// guard is recovered, because this state fences the follower and a
    /// panicked recorder must not unlock it. The reader-side health gate
    /// (`check_healthy`) deliberately poison-maps instead: a reader cannot
    /// prove a torn state is safe to trust.
    fn follow_health_guard(&self) -> MutexGuard<'_, FollowHealth> {
        self.follow_health
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    /// Whether a failed apply's reload also failed: the poll loop must not
    /// try again, and the stored error must not be cleared. The lock is
    /// recovered through a poisoned guard, matching the writers: this is
    /// the state that fences the loop, so a panicked recorder must not
    /// unlock it.
    pub(crate) fn follow_failed(&self) -> bool {
        self.follow_health_guard().is_failed()
    }

    /// A [`crate::FollowGapPolicy::Yield`] follower latched `follow-gap`
    /// and will not load another graph itself (ADR-0441).
    pub(crate) fn needs_reopen(&self) -> bool {
        self.follow_health_guard().is_yielded()
    }
    /// Record a transient follow failure. A permanently failed follower's
    /// error is never downgraded or overwritten — `record_yielded` and
    /// `record_recovery_failure` own terminal states — so the same failure
    /// never lands twice.
    pub(crate) fn record_failure(&self, error: Error) {
        self.follow_health_guard()
            .set_live(LiveHealth::Transient(error));
    }
    /// Fence readers with the apply failure while a partial-apply recovery
    /// reloads from disk.
    pub(crate) fn record_recovering(&self, apply: ApplyFailure) {
        self.follow_health_guard()
            .set_live(LiveHealth::Recovering(apply));
    }
    /// Record a deliberate yield-for-reopen (`FOLLOW_GAP`, ADR-0441).
    pub(crate) fn record_yielded(&self, error: Error) {
        self.follow_health_guard()
            .set_terminal(TerminalCause::Yielded(error));
    }
    /// Record a failed partial-apply recovery carrying both typed causes
    /// (the reload error and the apply failure that triggered recovery).
    pub(crate) fn record_recovery_failure(&self, failure: RecoveryFailure) {
        self.follow_health_guard()
            .set_terminal(TerminalCause::RecoveryFailed(failure));
    }
    /// Clear a transient or recovering failure after a clean poll or reload.
    /// A permanent failure cannot be cleared: its own variant decides, never
    /// a caller-side flag.
    pub(crate) fn clear_transient_failure(&self) {
        self.follow_health_guard().set_live(LiveHealth::Healthy);
    }

    /// Health gate for readers: the stored follow error, then the WAL
    /// poison flag. A poisoned `follow_health` lock — a thread panicked
    /// while holding it, plausibly while recording the very error it was
    /// writing — is itself an error, never a silent clean bill of health:
    /// the lock is poison-mapped like the sibling guards, not skipped.
    pub(crate) fn check_healthy(&self) -> Result<()> {
        let health = self.follow_health.lock()?;
        if let Some(err) = health.error() {
            return Err(err.clone());
        }
        self.check_poisoned()
    }
    pub(crate) fn check_poisoned(&self) -> Result<()> {
        if self.poisoned.load(Ordering::Acquire) {
            Err(Error::storage(format!(
                "uncertain WAL outcome after safe LSN {} / timestamp {}; close and reopen",
                self.safe_lsn.load(Ordering::Acquire),
                self.safe_ts.load(Ordering::Acquire)
            )))
        } else {
            Ok(())
        }
    }

    /// Live graph + index logical bytes across every namespace; the memory
    /// limit covers them all (ADR-0042, ADR-0116 §10).
    pub(crate) fn total_used_bytes(&self, witness: &impl CellWitness) -> u64 {
        self.graph
            .get(witness)
            .used_bytes()
            .saturating_add(self.system.used_bytes())
    }

    /// Called under the exclusive publication lock, before releasing the WAL.
    pub(crate) fn poison(&self, cause: &Error) -> Error {
        self.poisoned.store(true, Ordering::Release);
        self.persist_on_drop.store(false, Ordering::Release);
        self.timer.signal();
        Error::storage(format!(
            "uncertain WAL outcome after safe LSN {} / timestamp {} ({cause}); close and reopen",
            self.safe_lsn.load(Ordering::Acquire),
            self.safe_ts.load(Ordering::Acquire)
        ))
    }
}

#[cfg(test)]
pub(crate) struct ReadPause {
    pub(crate) entered: std::sync::Barrier,
    pub(crate) release: std::sync::Barrier,
}

impl Shared {
    /// Signal every background worker, then join the checkpoint and
    /// durability timers and the one-shot dump threads in `background`.
    /// The follow thread is only ever signaled through this, never joined
    /// here: a paused follow test gate waits on its own gate, and joining
    /// it from `Database::drop` would stall until that gate opens
    /// (unchanged from before ADR-0440; `Database::promote` is the one
    /// caller that does join it, outside of `drop`).
    pub(crate) fn stop_background(&self) {
        self.signal_background();
        for worker in [&self.timer, &self.durability_timer] {
            if let Err(err) = worker.stop_and_join() {
                eprintln!("relate: {err}");
            }
        }
        let handles = std::mem::take(
            &mut *self
                .background
                .lock()
                .unwrap_or_else(|err| err.into_inner()),
        );
        for handle in handles {
            if let Err(err) = join_worker(handle, "relate-background") {
                eprintln!("relate: {err}");
            }
        }
    }

    /// Signal every background worker's stop flag without joining any of
    /// them (ADR-0440). The one call both `stop_background` (which then
    /// joins the two timers) and `Drop for Shared` (which joins nothing —
    /// by the time that runs, `stop_background` already has, on every path
    /// that reaches it through `Database::drop`) share, so the three-way
    /// signal lives once instead of twice.
    pub(crate) fn signal_background(&self) {
        self.timer.signal();
        self.durability_timer.signal();
        self.follow_ctl.signal();
    }

    // Background threads exist on native only.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn track_background(&self, handle: Option<JoinHandle<()>>) {
        self.background
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .extend(handle);
    }
}

mod background;
pub(crate) mod capacity;
mod cell;
mod follow_health;
mod load;
mod open_resolved;
mod write_role;

pub(crate) use background::{join_worker, start_follow_thread, start_writer_timers, BgWorker};
pub(crate) use follow_health::{
    ApplyFailure, FollowHealth, LiveHealth, RecoveryFailure, TerminalCause,
};
pub(crate) use load::{check_loaded_folder, check_loaded_graph};
pub(crate) use open_resolved::{OpenResolved, SharedOpenState};
pub(crate) use write_role::{AtomicWriteRole, DrainGuard, WriteRole};

#[cfg(test)]
mod tests;
