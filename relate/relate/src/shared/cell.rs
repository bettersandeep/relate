//! The live engine cell and the witnesses that read it (ADR-0137).
//!
//! A follower reload `replace`s the engine under the exclusive publication
//! lock once no snapshot pin is held, dropping the old one in place, so the
//! cell has no safe `Deref`: the engine is reachable only through
//! [`GraphCell::get`], which takes a [`CellWitness`]. Every witness records
//! which cell (or which graph) it was taken for, and each use checks that
//! with an always-on integer compare, so a witness from another cell or from
//! the `system` slot is refused rather than trusted.

use relate_core::atomic64::AtomicU64;
use relate_executor::{DetachedPin, Graph, SnapshotPin};
use std::sync::atomic::Ordering;
use std::sync::RwLockReadGuard;

use crate::checkpoint::Publication;
use crate::engines::{self, LiveQuery};
use crate::Result;

/// A process-unique identity minted for each [`GraphCell`] at construction.
/// The publication lock guards are branded with the id of the cell they
/// guard, so a guard from another store's lock cannot witness this cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CellId(u64);

impl CellId {
    fn mint() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// The publication read guard `Shared::read_guard` hands out — named so a
/// caller can take it as a parameter (the ADR-0137 guard-or-live-pin
/// precondition, made structural at the call sites that need it). It carries
/// the [`CellId`] of the cell its lock guards.
pub(crate) struct ReadGuard<'a> {
    _guard: RwLockReadGuard<'a, ()>,
    cell: CellId,
}

impl<'a> ReadGuard<'a> {
    pub(crate) fn new(guard: RwLockReadGuard<'a, ()>, cell: CellId) -> Self {
        Self {
            _guard: guard,
            cell,
        }
    }
}

/// What a witness vouches for, checked by every use of it.
pub(crate) enum Proof {
    /// A publication lock guard of the cell with this id.
    Lock(CellId),
    /// A snapshot pin taken on the graph at this address (identity only).
    Pin(usize),
}

mod sealed {
    pub(crate) trait Sealed {}
    impl Sealed for super::ReadGuard<'_> {}
    impl Sealed for crate::checkpoint::Publication<'_> {}
    impl Sealed for relate_executor::SnapshotPin<'_> {}
    impl Sealed for relate_executor::DetachedPin {}
}

/// Proof that the [`GraphCell`]'s engine cannot be replaced while the
/// witness lives. Sealed: implemented for the publication read guard, the
/// exclusive publication lock, and a live snapshot pin (attached or
/// detached) only.
///
/// The tie to the cell is enforced: a lock guard names the [`CellId`] it
/// guards and a pin names the graph it was taken on, and the cell asserts
/// the match on every use ([`GraphCell::get`], `pin_engine`, `replace`,
/// `release_pin`, `reattach_pin`). A pin from the `system` slot, or a guard
/// of another cell, panics instead of passing for this cell's.
pub(crate) trait CellWitness: sealed::Sealed {
    fn proof(&self) -> Proof;
}

impl CellWitness for ReadGuard<'_> {
    fn proof(&self) -> Proof {
        Proof::Lock(self.cell)
    }
}
impl CellWitness for Publication<'_> {
    fn proof(&self) -> Proof {
        Proof::Lock(self.cell())
    }
}
impl CellWitness for SnapshotPin<'_> {
    fn proof(&self) -> Proof {
        Proof::Pin(self.graph_addr())
    }
}
impl CellWitness for DetachedPin {
    fn proof(&self) -> Proof {
        Proof::Pin(self.graph_addr())
    }
}

/// Which engine a pinned read targets: the replaceable `neo4j` cell, whose
/// pin is taken under the publication read guard, or the never-replaced
/// `system` slot.
pub(crate) enum PinTarget<'a> {
    Graph(&'a GraphCell),
    System(&'a LiveQuery),
}

impl<'a> PinTarget<'a> {
    /// The engine this target names, for as long as `witness` lives (see
    /// [`GraphCell::get`]); the `system` slot is never replaced and needs
    /// none.
    pub(crate) fn engine<'w>(&self, witness: &'w impl CellWitness) -> &'w LiveQuery
    where
        'a: 'w,
    {
        match *self {
            PinTarget::Graph(cell) => cell.get(witness),
            PinTarget::System(system) => system,
        }
    }
}

/// A live snapshot pin together with the engine it was taken on. The engine
/// is reachable only by borrowing the pin's owner ([`PinnedEngine::engine`]),
/// so the reference cannot outlive the pin that keeps the cell from being
/// replaced (ADR-0137); moving the pin out gives up the engine.
pub(crate) struct PinnedEngine<'a> {
    engine: &'a LiveQuery,
    pub(crate) pin: SnapshotPin<'a>,
}

impl<'a> PinnedEngine<'a> {
    /// The pin of the never-replaced `system` slot.
    pub(crate) fn system(system: &'a LiveQuery) -> Result<Self> {
        Ok(Self {
            engine: system,
            pin: system.pin_now()?,
        })
    }

    pub(crate) fn engine(&self) -> &LiveQuery {
        self.engine
    }
}

/// A live snapshot pin paired with the publication read guard and target
/// graph it was derived under (ADR-0137).
pub(crate) struct Pinned<'a> {
    pub(crate) guard: ReadGuard<'a>,
    pub(crate) engine: PinnedEngine<'a>,
}

/// The query engine behind a cell so a follower can replace it while
/// holding the exclusive publication lock (ADR-0137). The cell has no safe
/// `Deref`: the engine is reachable only through [`GraphCell::get`], which
/// takes a [`CellWitness`] — proof that a reload cannot `replace` the engine
/// for as long as the returned reference lives, and proof, checked on every
/// use, that it was taken for this cell.
///
/// The witnesses are the publication read guard ([`ReadGuard`]), the
/// exclusive publication lock ([`Publication`]) and a live snapshot pin
/// ([`SnapshotPin`], or the explicit transaction's [`DetachedPin`] token)
/// taken under one of them. A pin outlives `read_guard`, and the reference
/// from `get` is tied to the witness it was given, so it may outlive the
/// guard for as long as the pin keeps this cell from being replaced.
pub(crate) struct GraphCell {
    id: CellId,
    engine: std::cell::UnsafeCell<LiveQuery>,
}

// The cell shares the engine across threads and `replace` moves a new one in
// from whichever thread holds the exclusive lock, so `unsafe impl Sync`
// below is only sound while the engine is both.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<LiveQuery>();
};

impl GraphCell {
    pub(crate) fn new(graph: Graph) -> Self {
        Self {
            id: CellId::mint(),
            engine: std::cell::UnsafeCell::new(engines::in_memory(graph)),
        }
    }

    pub(crate) fn id(&self) -> CellId {
        self.id
    }

    /// Refuse a witness taken for another cell or graph: one integer
    /// compare, no allocation, no lock. A mismatch is an invariant
    /// violation of the caller, never a recoverable state.
    fn check(&self, witness: &impl CellWitness) {
        match witness.proof() {
            Proof::Lock(id) => assert!(
                id == self.id,
                "GraphCell witness is a publication guard of another cell"
            ),
            Proof::Pin(addr) => {
                // SAFETY: only the engine's own address is taken, and a pin
                // that belongs to this cell (the only legitimate witness)
                // keeps the engine installed while it is held.
                let engine: &LiveQuery = unsafe { &*self.engine.get() };
                let graph: &Graph = engine;
                assert!(
                    addr == std::ptr::from_ref(graph) as usize,
                    "GraphCell witness is a snapshot pin of another graph"
                );
            }
        }
    }

    /// The live engine, for as long as `witness` lives.
    ///
    /// # Panics
    /// When `witness` was taken for another cell or graph.
    pub(crate) fn get<'a>(&'a self, witness: &'a impl CellWitness) -> &'a LiveQuery {
        self.check(witness);
        // SAFETY: `witness` is a `ReadGuard` (shared publication lock), a
        // `Publication` (exclusive publication lock) or a `SnapshotPin` /
        // `DetachedPin` taken under one of those, and `check` proved it was
        // taken for this cell. `replace` needs the exclusive lock and waits
        // until `snapshot_pinned()` is false, which excludes all of them,
        // so the engine is not replaced while the returned reference
        // (bounded by the witness borrow) lives.
        unsafe { &*self.engine.get() }
    }

    /// The live engine with no witness: the one unchecked read of the cell,
    /// for `Database::sol_graph`, whose published signature returns a bare
    /// reference.
    ///
    /// Contract: the handle must be quiescent (the quiescent-handle contract
    /// `Database::sol_graph` documents) — no concurrent writes and no follower
    /// reload — for as long as the returned reference lives. A follower reload
    /// during use drops the engine under the reference and is unsound; nothing
    /// here can prevent it.
    ///
    /// # Safety
    /// The caller must guarantee that no follower reload `replace`s the
    /// engine for as long as the returned reference lives.
    #[cfg(feature = "research")]
    pub(crate) unsafe fn get_unguarded(&self) -> &LiveQuery {
        // SAFETY: forwarded to the caller's contract.
        unsafe { &*self.engine.get() }
    }

    /// Pin a snapshot of the live engine under `witness`. The pin outlives
    /// the witness (ADR-0137): once registered it keeps `replace` waiting
    /// (`snapshot_pinned()`), so the pin is tied to the cell, not to the
    /// witness borrow.
    pub(crate) fn pin_now<'a>(&'a self, witness: &impl CellWitness) -> Result<SnapshotPin<'a>> {
        Ok(self.pin_engine(witness)?.pin)
    }

    /// [`GraphCell::pin_now`] that keeps the engine the pin was taken on
    /// with it, as a [`PinnedEngine`].
    pub(crate) fn pin_engine<'a>(&'a self, witness: &impl CellWitness) -> Result<PinnedEngine<'a>> {
        self.check(witness);
        // SAFETY: `witness` excludes `replace` right now (and `check` proved
        // it is this cell's), and the pin taken below (while it is held)
        // keeps `snapshot_pinned()` true until it drops, so the engine stays
        // installed for the pin's lifetime. The reference is handed out only
        // inside `PinnedEngine`, which lends it no longer than the pin lives.
        let engine: &'a LiveQuery = unsafe { &*self.engine.get() };
        let pin = engine.pin_now()?;
        Ok(PinnedEngine { engine, pin })
    }

    /// Release an explicit transaction's detached pin. The token is consumed
    /// by the call and is the witness while it runs.
    ///
    /// # Panics
    /// When the pin was taken on another graph.
    pub(crate) fn release_pin(&self, pin: DetachedPin) {
        self.check(&pin);
        // SAFETY: `pin` is registered until `release_pin` consumes it, so
        // `snapshot_pinned()` is true and `replace` cannot run meanwhile.
        let engine = unsafe { &*self.engine.get() };
        engine.release_pin(pin);
    }

    /// The guard of an explicit transaction's detached pin, consuming the
    /// token. The pin stays registered until the returned guard drops.
    ///
    /// # Panics
    /// When the pin was taken on another graph.
    pub(crate) fn reattach_pin(&self, pin: DetachedPin) -> SnapshotPin<'_> {
        self.check(&pin);
        // SAFETY: as `release_pin`: the pin is registered, and it stays so
        // inside the returned guard.
        let engine = unsafe { &*self.engine.get() };
        engine.reattach_pin(pin)
    }

    /// Replace the live engine. Caller holds the exclusive publication lock
    /// and `snapshot_pinned()` is false: the write lock alone is not
    /// enough, because a pin outlives `read_guard`.
    ///
    /// # Panics
    /// When `publication` is the lock of another cell.
    pub(super) fn replace(&self, publication: &Publication<'_>, graph: Graph) {
        self.check(publication);
        // SAFETY: the exclusive publication lock is held (and is this
        // cell's) and `snapshot_pinned()` is false, so no `read_guard`, live
        // pin, or `apply_redo` can hold a reference from `get`.
        unsafe { *self.engine.get() = engines::in_memory(graph) };
    }
}

// SAFETY: the engine is Send + Sync (asserted above). The cell is written
// only by `replace`, which requires the exclusive publication lock and
// `snapshot_pinned() == false`; every read goes through `get` with a
// `CellWitness` that excludes that write and that `check` tied to this cell.
unsafe impl Sync for GraphCell {}

/// Tests only: [`super::Shared::graph_read`]'s engine reference, bundled
/// with the read guard that makes it sound.
#[cfg(test)]
pub(crate) struct GraphRead<'a> {
    pub(super) guard: ReadGuard<'a>,
    pub(super) cell: &'a GraphCell,
}

#[cfg(test)]
impl std::ops::Deref for GraphRead<'_> {
    type Target = LiveQuery;

    fn deref(&self) -> &LiveQuery {
        self.cell.get(&self.guard)
    }
}
