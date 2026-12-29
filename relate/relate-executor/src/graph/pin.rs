//! Snapshot pins: the lock-free pin-slot protocol that keeps GC from
//! dropping versions a statement still reads (ADR-0023, ADR-0038,
//! ADR-0111). Split out of `graph/mod.rs` (LABS-677).

use relate_core::atomic64::AtomicU64;
use std::sync::atomic::Ordering;

use relate_core::Result;

use super::Graph;

/// 256 in-flight statements; excess pins retry a bounded number of times and
/// then fail with a typed "snapshot pin" error (ADR-0038, ADR-0111).
const PIN_SLOTS: usize = 256;
const PIN_FREE: u64 = 0;
const PIN_CLAIMING: u64 = u64::MAX;
/// Bounded retry budget for a full pin table. Each retry scans all 256 slots
/// and yields once; the budget is deliberately small so a saturated table
/// fails in microseconds to low milliseconds rather than stalling forever
/// (ADR-0111). The slot array and lock-free protocol are unchanged (ADR-0038).
const PIN_ACQUIRE_RETRIES: u32 = 1024;

fn encode_pin_ts(ts: u64) -> u64 {
    ts.saturating_add(1)
}

fn decode_pin_ts(raw: u64) -> u64 {
    raw.checked_sub(1)
        .expect("decode_pin_ts requires a non-free pin slot value")
}

/// Lock-free pin-slot table owned by [`Graph`]: `pins` holds `PIN_FREE` /
/// `PIN_CLAIMING` / `ts + 1`, `gens` bumps on every acquire and release to
/// invalidate handles from prior occupancies, and `cursor` spreads probes.
#[derive(Debug)]
pub(super) struct PinSlots {
    pins: Box<[AtomicU64]>,
    gens: Box<[AtomicU64]>,
    cursor: AtomicU64,
}

impl Default for PinSlots {
    fn default() -> Self {
        Self {
            pins: (0..PIN_SLOTS).map(|_| AtomicU64::new(PIN_FREE)).collect(),
            gens: (0..PIN_SLOTS).map(|_| AtomicU64::new(0)).collect(),
            cursor: AtomicU64::new(0),
        }
    }
}

/// Decoded state of one raw pin slot word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PinSlotState {
    Free,
    Claiming,
    Pinned(u64),
}

impl PinSlotState {
    #[inline]
    fn decode(raw: u64) -> Self {
        match raw {
            PIN_FREE => Self::Free,
            PIN_CLAIMING => Self::Claiming,
            v => Self::Pinned(decode_pin_ts(v)),
        }
    }
}

impl PinSlots {
    fn bump_generation(&self, slot: usize) -> u64 {
        self.gens[slot]
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    fn live_with(&self, handle: PinHandle, cur: u64) -> bool {
        !matches!(PinSlotState::decode(cur), PinSlotState::Free)
            && self.gens[handle.slot].load(Ordering::Acquire) == handle.generation
    }

    fn is_live(&self, handle: PinHandle) -> bool {
        self.live_with(handle, self.pins[handle.slot].load(Ordering::Acquire))
    }

    fn release(&self, handle: PinHandle) {
        if !self.is_live(handle) {
            return;
        }
        self.bump_generation(handle.slot);
        self.pins[handle.slot].store(PIN_FREE, Ordering::Release);
    }

    pub(super) fn advance(&self, handle: PinHandle, new_ts: u64) -> Result<()> {
        let encoded = encode_pin_ts(new_ts);
        let updated =
            self.pins[handle.slot].try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                self.live_with(handle, cur).then_some(encoded)
            });
        // Re-check liveness after the CAS in case a concurrent release bumped
        // `gens` between reading `gens` inside the closure and the CAS write.
        if updated.is_err() || !self.is_live(handle) {
            return Err(relate_core::Error::internal(
                "snapshot pin handle was released before advance",
            ));
        }
        Ok(())
    }
}

/// Opaque handle minted from a live [`SnapshotPin`] authorizing in-place
/// advance via [`Graph::apply_redo_preflighted`]. The owning [`SnapshotPin`]
/// must outlive every apply that advances through this handle.
#[derive(Clone, Copy, Debug)]
pub struct PinHandle {
    slot: usize,
    generation: u64,
}

/// Owned, non-copy release token returned by [`SnapshotPin::detach`] for
/// explicit transactions that release their pin later via
/// [`Graph::release_pin`], or take its guard back via
/// [`Graph::reattach_pin`] — never by a slot number that could name another
/// statement's pin.
#[derive(Debug)]
#[must_use = "a detached pin stays held until it is released or reattached"]
pub struct DetachedPin {
    handle: PinHandle,
    ts: u64,
    /// Address of the graph the pin was taken on: identity only, never
    /// dereferenced.
    graph: usize,
}

impl DetachedPin {
    /// Address of the graph this pin was taken on, for a plain identity
    /// compare against a candidate owner; never dereferenced.
    pub fn graph_addr(&self) -> usize {
        self.graph
    }

    /// The snapshot timestamp the pin was acquired at.
    pub fn ts(&self) -> u64 {
        self.ts
    }
}

/// Registered `snapshot_ts` until drop (ADR-0023 / ADR-0038).
pub struct SnapshotPin<'a> {
    graph: &'a Graph,
    ts: u64,
    handle: PinHandle,
}

impl SnapshotPin<'_> {
    /// Address of the graph this pin was taken on, for a plain identity
    /// compare against a candidate owner; never dereferenced.
    pub fn graph_addr(&self) -> usize {
        std::ptr::from_ref(self.graph) as usize
    }

    /// The snapshot timestamp captured when this pin was acquired (unchanged
    /// if the slot is later advanced via [`Self::handle`]).
    pub fn ts(&self) -> u64 {
        self.ts
    }

    pub fn handle(&self) -> PinHandle {
        self.handle
    }

    /// Keep the pin after this guard is forgotten (explicit txn, ADR-0028 / ADR-0038).
    pub fn detach(self) -> DetachedPin {
        let pin = DetachedPin {
            handle: self.handle,
            ts: self.ts,
            graph: self.graph_addr(),
        };
        std::mem::forget(self);
        pin
    }
}

impl Drop for SnapshotPin<'_> {
    fn drop(&mut self) {
        self.graph.pin_slots.release(self.handle);
    }
}

impl Graph {
    /// Pin `commit_ts` so GC cannot drop versions this statement still sees.
    ///
    /// The slot protocol is lock-free (ADR-0038). When every slot is
    /// occupied the wait is bounded: the array is retried a fixed number of
    /// times and then acquisition fails with a typed
    /// `Error::Execution("snapshot pin: …")` instead of spinning forever
    /// (ADR-0111).
    pub fn pin_now(&self) -> Result<SnapshotPin<'_>> {
        self.pin_now_with_retry(std::thread::yield_now)
    }

    /// Run the callback once after each unsuccessful full-table scan.
    fn pin_now_with_retry(&self, mut retry: impl FnMut()) -> Result<SnapshotPin<'_>> {
        let start = self.pin_slots.cursor.fetch_add(1, Ordering::Relaxed) as usize;
        for _ in 0..PIN_ACQUIRE_RETRIES {
            for i in 0..PIN_SLOTS {
                let slot = (start + i) % PIN_SLOTS;
                if self.pin_slots.pins[slot]
                    .compare_exchange(PIN_FREE, PIN_CLAIMING, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let generation = self.pin_slots.bump_generation(slot);
                    let ts = self.commit_ts();
                    self.pin_slots.pins[slot].store(encode_pin_ts(ts), Ordering::Release);
                    return Ok(SnapshotPin {
                        graph: self,
                        ts,
                        handle: PinHandle { slot, generation },
                    });
                }
            }
            retry();
        }
        Err(relate_core::Error::execution(format!(
            "snapshot pin: all {PIN_SLOTS} slots are held"
        )))
    }

    /// Release a detached explicit-transaction pin minted by
    /// [`SnapshotPin::detach`], consuming the token so each detached pin can
    /// only be released once.
    pub fn release_pin(&self, pin: DetachedPin) {
        self.pin_slots.release(pin.handle);
    }

    /// The guard of a pin [`SnapshotPin::detach`] kept (explicit txn,
    /// ADR-0028), consuming the token: the pin is released when the guard
    /// drops, so its owner's every exit unpins once.
    pub fn reattach_pin(&self, pin: DetachedPin) -> SnapshotPin<'_> {
        SnapshotPin {
            graph: self,
            ts: pin.ts,
            handle: pin.handle,
        }
    }

    pub(super) fn validate_pin_advance(&self, handle: PinHandle) -> Result<()> {
        if !self.pin_slots.is_live(handle) {
            return Err(relate_core::Error::internal(
                "snapshot pin handle is no longer active",
            ));
        }
        Ok(())
    }

    /// True while any statement or explicit transaction holds a snapshot pin.
    pub fn snapshot_pinned(&self) -> bool {
        self.pin_slots.pins.iter().any(|slot| {
            !matches!(
                PinSlotState::decode(slot.load(Ordering::Acquire)),
                PinSlotState::Free
            )
        })
    }

    /// Lowest timestamp that may still be read. Dead iff `xmax != 0 && xmax <= horizon`.
    pub fn gc_horizon(&self) -> u64 {
        match self.reclaim_horizon_at(self.commit_ts()) {
            ReclaimHorizon::Claiming => 0,
            ReclaimHorizon::Settled(ts) => ts,
        }
    }

    /// Typed reclaim horizon bounded by `ceiling_ts` (the published or
    /// committing timestamp): distinguishes a mid-claim pin slot from a
    /// settled timestamp so callers cannot conflate `0` with a commit time.
    pub(super) fn reclaim_horizon_at(&self, ceiling_ts: u64) -> ReclaimHorizon {
        let mut min_pin: Option<u64> = None;
        for slot in self.pin_slots.pins.iter() {
            match PinSlotState::decode(slot.load(Ordering::Acquire)) {
                PinSlotState::Claiming => return ReclaimHorizon::Claiming,
                PinSlotState::Free => {}
                PinSlotState::Pinned(ts) => {
                    min_pin = Some(min_pin.map_or(ts, |m| m.min(ts)));
                }
            }
        }
        ReclaimHorizon::Settled(min_pin.unwrap_or(ceiling_ts).min(ceiling_ts))
    }
}

/// Outcome of sampling the snapshot pin slots for version reclamation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReclaimHorizon {
    /// Every pin slot is settled; versions with `xmax != 0 && xmax <= ts` are dead.
    Settled(u64),
    /// A reader is mid-claim on a pin slot, so reclamation must skip this pass.
    Claiming,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::redo::RedoOp;

    #[test]
    fn claiming_pin_blocks_gc_horizon() {
        let g = Graph::default();
        g.apply_redo(
            vec![RedoOp::create_node(0, vec!["A".into()], BTreeMap::new())],
            1,
        )
        .unwrap();
        assert_eq!(g.gc_horizon(), g.commit_ts());
        g.pin_slots.pins[0].store(PIN_CLAIMING, Ordering::Release);
        assert_eq!(g.gc_horizon(), 0);
        g.pin_slots.pins[0].store(PIN_FREE, Ordering::Release);
        assert_eq!(g.gc_horizon(), g.commit_ts());
    }

    #[test]
    fn full_pin_table_fails_fast_with_snapshot_pin_and_recovers() {
        let g = Graph::default();
        let mut held = Vec::new();
        for _ in 0..PIN_SLOTS {
            held.push(g.pin_now().unwrap());
        }
        // Count the real acquisition loop's retries, not scheduler-dependent elapsed time.
        let mut retries = 0;
        let error = g
            .pin_now_with_retry(|| {
                retries += 1;
                assert!(
                    retries <= PIN_ACQUIRE_RETRIES,
                    "pin acquisition exceeded its retry budget"
                );
            })
            .err()
            .expect("a full pin table must fail");
        assert_eq!(retries, PIN_ACQUIRE_RETRIES);
        assert_eq!(
            error,
            relate_core::Error::Execution(format!("snapshot pin: all {PIN_SLOTS} slots are held"))
        );
        // Releasing one pin lets the next acquisition succeed again (ADR-0111).
        held.pop();
        assert!(g.pin_now().is_ok());
    }

    #[test]
    fn stale_pin_handle_is_rejected_even_after_slot_reuse() {
        let g = Graph::default();
        g.apply_redo(
            vec![RedoOp::create_node(0, vec!["Open".into()], BTreeMap::new())],
            1,
        )
        .unwrap();
        let pin = g.pin_now().unwrap();
        let stale = pin.handle();
        drop(pin);

        assert!(g.apply_redo_preflighted(vec![], 2, Some(stale)).is_err());

        g.pin_slots
            .cursor
            .store(stale.slot as u64, Ordering::Release);
        let fresh = g.pin_now().unwrap();
        assert_eq!(fresh.handle().slot, stale.slot);
        assert_ne!(fresh.handle().generation, stale.generation);
        assert!(g.apply_redo_preflighted(vec![], 2, Some(stale)).is_err());
        assert_eq!(g.gc_horizon(), 1);
        g.pin_slots.release(stale);
        assert!(g.snapshot_pinned());
        drop(fresh);
    }

    /// ADR-0028: a detached pin keeps its snapshot pinned past its guard,
    /// and reattaching it releases exactly that pin when the guard drops.
    #[test]
    fn a_detached_pin_stays_held_until_it_is_reattached() {
        let g = Graph::default();
        let other = g.pin_now().unwrap();
        let detached = g.pin_now().unwrap().detach();
        assert_eq!(detached.ts(), other.ts());
        drop(other);
        assert!(g.snapshot_pinned(), "the detached pin outlives its guard");
        let reattached = g.reattach_pin(detached);
        assert!(g.snapshot_pinned());
        drop(reattached);
        assert!(!g.snapshot_pinned(), "reattaching released the pin");
    }
}
