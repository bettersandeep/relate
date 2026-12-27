//! One node's view into the sealed arena ([`SealedRegion`]) and the held
//! read guard for batched morsel lookups ([`ArenaReadGuard`]) — split out
//! of `arena.rs`; the arena's private state is this child module's to
//! read, one module tree.

use super::*;

/// Classification of how adding a batch of tombstone ids to `(node, type_id)`
/// under `supersede` grows the sealed tier's tombstone storage (ADR-1036).
pub(crate) enum TombstoneGrowth {
    /// Entry already holds a tombstone column; inner map grows by `bytes`.
    Existing(u64),
    /// Chunk joins the outer tombstone side map with a fresh inner column;
    /// `founds_entry` is true when the 12-byte entry is also being founded.
    Joining { founds_entry: bool },
    /// No tombstone is written (e.g. reposition on an unsealed chunk).
    Nothing,
}

/// Held read guard over a [`SealedArena`] for batched per-morsel lookups.
pub(crate) struct ArenaReadGuard<'a>(pub(super) RwLockReadGuard<'a, ArenaStore>);

impl ArenaReadGuard<'_> {
    /// Physical hop count of `node`'s `type_id` sealed chunk — no decode.
    #[inline]
    pub(crate) fn chunk_len(&self, node: NodeId, type_id: RelTypeId) -> usize {
        self.0.chunk_len(node, type_id)
    }

    /// Stream visible `RelId`s of `node`'s live sealed entries matching
    /// `include` without decoding timestamps or allocating.
    #[inline]
    pub(crate) fn for_each_live_entry_visible_hop_ids(
        &self,
        node: NodeId,
        ts: u64,
        include: impl FnMut(RelTypeId) -> bool,
        f: impl FnMut(RelId),
    ) {
        self.0
            .for_each_live_entry_visible_hop_ids(node, ts, include, f);
    }

    /// Merge `delta` with `(node, type_id)`'s sealed stream and emit `RelId`s
    /// in `cmp_ts_desc` order without allocating. Skips decoding timestamps
    /// when `delta` is empty.
    #[inline]
    pub(crate) fn merge_visible_hop_ids(
        &self,
        node: NodeId,
        type_id: RelTypeId,
        ts: u64,
        delta: Option<&DeltaChunk>,
        f: impl FnMut(RelId),
    ) {
        self.0.merge_visible_hop_ids(node, type_id, ts, delta, f);
    }

    /// Visit every live (non-empty stream) sealed entry of `node` in arena
    /// order, passing `(type_id, hop_count)`.
    #[inline]
    pub(crate) fn for_each_live_entry(&self, node: NodeId, mut f: impl FnMut(RelTypeId, usize)) {
        for e in &self.0.entries[self.0.range_of(node)] {
            if e.hops > 0 {
                f(e.type_id, e.hops as usize);
            }
        }
    }
}

/// One node's view into a [`SealedArena`] (ADR-0599). `Copy` — it holds only
/// the arena and the node id, and re-locks on every access, so it is never
/// held across a hop callback.
#[derive(Clone, Copy)]
pub(crate) struct SealedRegion<'a> {
    pub(super) arena: &'a SealedArena,
    pub(super) node: NodeId,
}

impl SealedRegion<'_> {
    /// Physical hop count of `type_id`'s chunk — no decode.
    pub(crate) fn chunk_len(&self, type_id: RelTypeId) -> usize {
        self.arena.read().chunk_len(self.node, type_id)
    }

    /// Whether every hop in `type_id`'s sealed chunk carries an integer `ts`.
    pub(crate) fn chunk_all_ts_present(&self, type_id: RelTypeId) -> bool {
        self.arena.read().chunk_all_ts_present(self.node, type_id)
    }

    /// Whether the node holds a sealed chunk for `type_id`.
    pub(crate) fn has_chunk(&self, type_id: RelTypeId) -> bool {
        self.arena.read().entry_index(self.node, type_id).is_some()
    }

    /// The span's entry type ids — the span length's own vocabulary, one
    /// read under one lock. A type whose delta chunk a fold's
    /// fully-reclaimed arm removed keeps its sealed entry (the tombstones
    /// it still holds), so the delta's chunk list alone undercounts the
    /// span; the admission wall reads this, never the delta alone.
    pub(crate) fn type_ids(&self) -> Vec<RelTypeId> {
        let s = self.arena.read();
        s.entries[s.range_of(self.node)]
            .iter()
            .map(|e| e.type_id)
            .collect()
    }

    /// Every live (non-empty stream) entry's `(type_id, hop_count)` in arena
    /// order — excludes streamless tombstone-only entries (ADR-1046).
    pub(crate) fn live_entries(&self) -> Vec<(RelTypeId, usize)> {
        let s = self.arena.read();
        s.entries[s.range_of(self.node)]
            .iter()
            .filter(|e| e.hops > 0)
            .map(|e| (e.type_id, e.hops as usize))
            .collect()
    }

    /// Non-allocating probe: whether any live (non-empty) sealed entry of this
    /// node matching `include` holds a tombstone reclaimable at `horizon`.
    pub(crate) fn has_reclaimable_live(
        &self,
        horizon: u64,
        mut include: impl FnMut(RelTypeId) -> bool,
    ) -> bool {
        let s = self.arena.read();
        if s.tombstones.is_empty() {
            return false;
        }
        s.entries[s.range_of(self.node)].iter().any(|e| {
            e.hops > 0 && include(e.type_id) && s.type_reclaimable(self.node, e.type_id, horizon)
        })
    }

    /// How many sealed chunks the node holds (one per type).
    #[cfg(any(test, feature = "research", feature = "test-hooks"))]
    pub(crate) fn chunk_count(&self) -> usize {
        self.arena.read().range_of(self.node).len()
    }

    /// Whether a tombstone can be reclaimed at `horizon` (ADR-0551): its
    /// sealed position or its delta hop is at or below it.
    pub(crate) fn reclaimable(&self, type_id: RelTypeId, horizon: u64) -> bool {
        self.arena
            .read()
            .type_reclaimable(self.node, type_id, horizon)
    }

    /// How adding `ids` to `(self.node, type_id)` under `supersede` grows the
    /// sealed tier's tombstone storage (ADR-0551, ADR-0850, ADR-1036): one
    /// entry lookup and at most one side-map probe + one inner-map probe per id.
    pub(crate) fn tombstone_growth_bytes(
        &self,
        type_id: RelTypeId,
        ids: &HashSet<RelId>,
        supersede: Supersede,
    ) -> TombstoneGrowth {
        let s = self.arena.read();
        if s.entry_index(self.node, type_id).is_none() {
            return match supersede {
                Supersede::Deleted => TombstoneGrowth::Joining { founds_entry: true },
                Supersede::Repositioned => TombstoneGrowth::Nothing,
            };
        }
        match s.tombstones.get(self.node, type_id) {
            Some(col) => {
                let fresh = ids.iter().filter(|id| !col.contains_key(*id)).count();
                TombstoneGrowth::Existing(id_map_growth(
                    col.len(),
                    fresh,
                    tombstone_bucket_stride(),
                ))
            }
            None => TombstoneGrowth::Joining {
                founds_entry: false,
            },
        }
    }

    /// The hop stream `type_id` holds, decoded, tombstones unfiltered.
    pub(crate) fn decoded(&self, type_id: RelTypeId) -> Vec<Hop> {
        let s = self.arena.read();
        match s.entry_index(self.node, type_id) {
            Some(i) => {
                let e = s.entries[i];
                codec::decode_chunk(&s.bytes[e.off as usize..], e.hops as usize)
            }
            None => Vec::new(),
        }
    }

    /// The hop stream `type_id` holds, decoded and with the hops a tombstone
    /// hides at `ts` dropped.
    pub(crate) fn visible_hops(&self, type_id: RelTypeId, ts: u64) -> Vec<Hop> {
        self.arena.read().visible_hops(self.node, type_id, ts)
    }

    /// A copy of `type_id`'s tombstones (tests and the fold's clone). The
    /// map's iteration order is arbitrary; the fold's consumption is
    /// order-independent (ADR-0850).
    pub(crate) fn tombstones(&self, type_id: RelTypeId) -> Vec<Tombstone> {
        let s = self.arena.read();
        s.tombstones
            .get(self.node, type_id)
            .map_or_else(Vec::new, |col| {
                col.iter()
                    .map(|(&id, t)| Tombstone {
                        id,
                        xmax: t.xmax,
                        deleted: t.deleted,
                    })
                    .collect()
            })
    }

    /// Record a versioned tombstone for a hop the write superseded (ADR-0551).
    pub(crate) fn tombstone_deleted(
        &self,
        type_id: RelTypeId,
        rid: RelId,
        ts: u64,
        supersede: Supersede,
    ) {
        self.arena
            .write()
            .tombstone_deleted(self.node, type_id, rid, ts, supersede);
    }

    /// Reclaim the streamless entries' dead tombstones of a region-only
    /// node (ADR-0850): the commit-time reclaim dropped the delta entry,
    /// so no delta hop survives for a tombstone to hide — an entry whose
    /// tombstones are all dead at `horizon` drops outright, as the fold's
    /// zero-hop reclaim arm does for chunk-driven nodes.
    pub(crate) fn reclaim_streamless(&self, horizon: u64) {
        self.arena.write().reclaim_streamless(self.node, horizon);
    }

    /// Store one type's sealed hop stream and tombstones, or drop the type's
    /// entry when both are empty.
    pub(crate) fn put_chunk(
        &self,
        type_id: RelTypeId,
        hops: &[Hop],
        tombstones: Vec<Tombstone>,
    ) -> bool {
        self.arena
            .write()
            .put_chunk(self.node, type_id, hops, tombstones)
    }
}
