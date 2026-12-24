//! The live delta tier of the adjacency store (ADR-0031 / ADR-0033): the
//! per-node typed hop chunks in `ts`-DESC order, and the fold that moves
//! them into the node's sealed region of the graph-level arena
//! ([`super::SealedArena`], ADR-0551 / ADR-0599).

use std::mem::size_of;
use std::num::NonZeroU32;

use relate_core::RelId;
use relate_names::RelTypeId;

#[cfg(test)]
use super::Tombstone;
use super::{
    hop_count, merge_chunk, SealedRegion, Supersede, COMPACTION_DELTA_FLOOR, PHYSICAL_READ_TS,
    RESTORE_SEAL_HOPS, STABILITY_SEAL_FLOOR,
};

/// One hop in a typed chunk, as the chunk stores it: the rel id and its
/// raw integer `ts` — 16 bytes (the `Option<i64>` ts had no niche and
/// alone cost the other 8). Whether a hop carries a ts at all is the
/// chunk's presence boundary ([`DeltaChunk::absent`]), never the value:
/// `ts` is user-settable, so no value is provably reserved, and the raw
/// `ts` of an absent hop is dead payload, filled with `0` so the stored
/// bytes stay deterministic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AdjHop {
    pub ts: i64,
    pub id: RelId,
}

/// A hop with its ts presence resolved — the shape every presence-aware
/// boundary sees: the write input, the read output, the batch sorts and
/// merges. [`DeltaChunk`] converts to and from [`AdjHop`] at its edge,
/// the one place presence is packed or unpacked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Hop {
    pub ts: Option<i64>,
    pub id: RelId,
}

/// Decode one raw hop's presence: `present` picks the side of the
/// boundary the hop sits on. The one decode of the presence encoding —
/// [`resolve`]'s element spelling, shared by the read paths
/// ([`merge_chunk`], `TypedAdj`'s iteration), the tests and the insert's
/// comparator.
fn resolve_one(h: &AdjHop, present: bool) -> Hop {
    Hop {
        ts: present.then_some(h.ts),
        id: h.id,
    }
}

/// Resolve hop `i` of a raw hop slice whose first `absent` entries carry
/// no ts.
pub(crate) fn resolve(hops: &[AdjHop], absent: u32, i: usize) -> Hop {
    resolve_one(&hops[i], i >= absent as usize)
}

/// [`resolve`]'s inverse — the one encode of the presence boundary's dead
/// payload, so no second site can pack it differently.
impl From<Hop> for AdjHop {
    fn from(h: Hop) -> Self {
        AdjHop {
            ts: h.ts.unwrap_or(0),
            id: h.id,
        }
    }
}

/// Two-pass stability baseline for the adaptive seal floor: `Unnoted` until
/// noted inside the stability band, `Noted { len }` after one pass, and
/// `Held { len }` once a second pass observes the same length; `reset` clears
/// back to `Unnoted`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ChunkStability {
    #[default]
    Unnoted,
    Noted {
        len: NonZeroU32,
    },
    Held {
        len: NonZeroU32,
    },
}

impl ChunkStability {
    fn note(&mut self, len: usize) {
        let Some(len) = NonZeroU32::new(hop_count(len)) else {
            *self = Self::Unnoted;
            return;
        };
        *self = match *self {
            Self::Noted { len: prev } | Self::Held { len: prev } if prev == len => {
                Self::Held { len }
            }
            Self::Unnoted | Self::Noted { .. } | Self::Held { .. } => Self::Noted { len },
        };
    }

    fn is_held_at(self, len: usize) -> bool {
        matches!(self, Self::Held { len: held } if held.get() as usize == len)
    }
}

/// One typed chunk of the delta tier: the header — `type_id` plus the
/// presence boundary in the 4 bytes of padding the old `(u32, Vec)`
/// tuple always carried — and the raw hop vector.
///
/// `absent` counts the leading hops with no ts: `cmp_ts_desc` orders
/// missing-ts hops first, so absence is always a prefix and the boundary
/// is the chunk's whole presence state — `0` is all-present,
/// `hops.len()` is all-absent, and between them the mixed chunk.
///
/// `stability` tracks the two-pass stability baseline read by the adaptive
/// seal floor (`STABILITY_SEAL_FLOOR`). The stride is 40 B — the entry size
/// the floor arithmetic charts.
#[derive(Clone, Debug)]
pub(crate) struct DeltaChunk {
    pub type_id: RelTypeId,
    /// The presence boundary — the count of leading absent hops. Private
    /// like the stability baseline: it is written only by the chunk's own
    /// arms ([`Self::set_hops`], `insert_hop`, [`Self::remove_hop`],
    /// [`Self::take_hops`]) and read through [`Self::absent_len`], so no
    /// outside writer can move `hops` and the boundary independently.
    absent: u32,
    /// Two-pass stability state for the adaptive seal floor.
    stability: ChunkStability,
    pub hops: Vec<AdjHop>,
}

impl DeltaChunk {
    /// An empty chunk for `type_id`: every other field at its default. The
    /// one constructor beside [`DeltaChunk::set_hops`], because a chunk's
    /// type id is never a default — the first type interned is a real type,
    /// so a `Default` chunk would carry a fabricated id (ADR-0900).
    pub(crate) fn empty(type_id: RelTypeId) -> Self {
        Self {
            type_id,
            absent: 0,
            stability: ChunkStability::Unnoted,
            hops: Vec::new(),
        }
    }

    /// The presence boundary as the read paths and the tests see it.
    pub(crate) fn absent_len(&self) -> u32 {
        self.absent
    }

    fn stability(&self) -> ChunkStability {
        self.stability
    }

    /// Remove `rid`'s hop, keeping the chunk's order and presence
    /// boundary — the removal's one spelling, so `hops` and the boundary
    /// never move independently. Returns whether a hop was removed.
    pub(crate) fn remove_hop(&mut self, rid: RelId) -> bool {
        let Some(i) = self.hops.iter().position(|h| h.id == rid) else {
            return false;
        };
        self.hops.remove(i);
        // A removed absent hop shrinks the presence prefix by one.
        if i < self.absent as usize {
            self.absent -= 1;
        }
        true
    }

    /// Sorted insert of one hop, maintaining `cmp_ts_desc` order and the
    /// chunk's presence boundary — the fourth boundary writer, beside its
    /// three siblings. The chunk's two sorted ranges — the absent head by
    /// id DESC, the present tail by (ts, id) DESC — are `cmp_ts_desc`
    /// partitioned by presence, so the probe searches the one range the
    /// hop belongs to: an absent hop can only land inside the head (it
    /// orders before every present hop) and grows the boundary by one; a
    /// present hop lands in the tail and leaves it alone.
    fn insert_hop(&mut self, hop: Hop) {
        let absent = self.absent as usize;
        // The range the hop belongs to, and that range's element decode: an
        // absent hop searches the head by id, a present hop the tail by
        // (ts, id). One search, one offset.
        let (range, decode): (std::ops::Range<usize>, fn(&AdjHop) -> Hop) = match hop.ts {
            None => (0..absent, |h| resolve_one(h, false)),
            Some(_) => (absent..self.hops.len(), |h| resolve_one(h, true)),
        };
        let start = range.start;
        if let Err(i) = self.hops[range].binary_search_by(|h| cmp_ts_desc(&decode(h), &hop)) {
            self.hops.insert(start + i, AdjHop::from(hop));
            self.absent = hop_count(absent + usize::from(hop.ts.is_none()));
            crate::memory::fit_hops_reserved(&mut self.hops);
        }
    }

    fn set_baseline(&mut self, len: usize) {
        self.stability.note(len);
    }

    pub(super) fn mark_sealed(&mut self) {
        self.stability = ChunkStability::Unnoted;
    }

    /// The chunk's hops with ts presence resolved, in chunk order.
    fn to_hops(&self) -> Vec<Hop> {
        (0..self.hops.len())
            .map(|i| resolve(&self.hops, self.absent, i))
            .collect()
    }

    /// Take the chunk's hops as presence-resolved values, resetting it to
    /// empty — the fold's move of the delta out of the chunk. The
    /// stability baseline stays: a fold the walls refuse hands the hops
    /// back and the next pass compares the same one.
    fn take_hops(&mut self) -> Vec<Hop> {
        let hops = self.to_hops();
        self.absent = 0;
        self.hops = Vec::new();
        hops
    }

    /// Install `hops` (which must be in `cmp_ts_desc` order, so the
    /// absent ones lead) as the chunk's storage, packing the presence
    /// boundary — the one place absence is encoded — and fitting the
    /// vector to the hop reservation. Every install (a chunk pushed, a
    /// fold's hand-back) comes through here, so no caller has to remember
    /// the fit and the reservation cannot drift from the charge.
    fn set_hops(&mut self, hops: Vec<Hop>) {
        let absent = hops.iter().take_while(|h| h.ts.is_none()).count();
        debug_assert!(
            !hops.iter().skip(absent).any(|h| h.ts.is_none()),
            "absent hops are the chunk's head"
        );
        self.absent = hop_count(absent);
        self.hops = hops.into_iter().map(AdjHop::from).collect();
        crate::memory::fit_hops_reserved(&mut self.hops);
    }
}

mod chunk_vec;
mod fold;

pub(crate) use self::chunk_vec::{ChunkRef, ChunkVec};

/// Heap of one node's adjacency chunks and hop buffers — beside the two
/// strides it prices. The chunk-vector header is the id slot (ADR-0532),
/// so it is not charged again here. The chunk stride is the delta chunk
/// header — `type_id` plus the ts-presence boundary in the old
/// `(u32, Vec)` tuple's padding — so presence costs no entry bytes; the
/// hop stride is the raw 16-byte [`AdjHop`] at the hop reservation's
/// [`crate::memory::hops_reserved_len`] quantum (ADR-0658), the same
/// policy the chunk's fit applies.
///
/// A single completely empty sealed chunk is stored inline inside
/// [`ChunkVec`] with 0 heap bytes, so a single 0-hop chunk prices to 0.
pub(crate) fn adjacency_bytes(chunk_hops: impl Iterator<Item = usize>) -> u64 {
    let chunk_stride = size_of::<DeltaChunk>() as u64;
    let hop_stride = size_of::<AdjHop>() as u64;
    let mut chunks = 0usize;
    let mut hop_bytes = 0u64;
    for n in chunk_hops {
        chunks += 1;
        hop_bytes += crate::memory::vec_heap_hops(n, hop_stride);
    }
    if chunks == 1 && hop_bytes == 0 {
        return 0;
    }
    crate::memory::vec_heap(chunks, chunk_stride) + hop_bytes
}

/// Per-node typed adjacency chunks (ADR-0031 / ADR-0033). Superset lists.
/// Each chunk is `ts` DESC with missing integer `ts` first (ADR-0035);
/// equal-`ts` hops are newest relationship first (ADR-0203 — see
/// `cmp_ts_desc`).
///
/// `chunks` is the live delta: inserts and repositions touch only it, at the
/// sorted-insert cost. A folded chunk's compressed immutable hop stream and
/// versioned tombstones live in the `Graph`-level [`SealedRegion`] side
/// table (ADR-0551 / ADR-0599), keyed by the same node and direction; a
/// single-type sealed node keeps its type id inline in [`ChunkVec`] (0 heap
/// bytes), while multi-type nodes keep empty delta entries so each type keeps
/// its first-seen iteration slot. A read merges delta first, then the sealed
/// stream, both in `cmp_ts_desc` order.
#[derive(Clone, Debug, Default)]
pub(crate) struct TypedAdj {
    pub chunks: ChunkVec,
}

impl TypedAdj {
    /// `type_id`'s sealed hop count — `0` when the node holds no sealed
    /// region: the one spelling of the absence contract.
    fn sealed_len(sealed: Option<SealedRegion<'_>>, type_id: RelTypeId) -> usize {
        sealed.map_or(0, |s| s.chunk_len(type_id))
    }

    /// Whether this delta holds no chunk at all — one spelling of the
    /// per-node emptiness predicate that decides whether a node keeps an
    /// entry in a table (the sealed half is the arena span's `len == 0`).
    pub(crate) fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    pub(crate) fn insert(&mut self, type_id: RelTypeId, rid: RelId, ts: Option<i64>) {
        let hop = Hop { ts, id: rid };
        self.chunks.with_vec_mut(|chunks| {
            if let Some(c) = chunks.iter_mut().find(|c| c.type_id == type_id) {
                c.insert_hop(hop);
            } else {
                let mut chunk = DeltaChunk::empty(type_id);
                chunk.set_hops(vec![hop]);
                chunks.push(chunk);
                crate::memory::fit_reserved(chunks);
            }
        });
    }

    /// Append a whole chunk for `type_id`, fitting the chunk vector to its
    /// reserved capacity (the hop vector is [`DeltaChunk::set_hops`]'s).
    /// Used by [`Self::from_runs`] so each bulk-installed chunk - appended in
    /// first-seen order with hops reserved - has one owner.
    fn push_chunk(&mut self, type_id: RelTypeId, hops: Vec<Hop>) {
        let mut chunk = DeltaChunk::empty(type_id);
        chunk.set_hops(hops);
        self.install_chunk(chunk);
    }

    /// Append `chunk`, fitting the chunk vector to its reserved capacity.
    fn install_chunk(&mut self, chunk: DeltaChunk) {
        self.chunks.with_vec_mut(|chunks| {
            chunks.push(chunk);
            crate::memory::fit_reserved(chunks);
        });
    }

    /// Record an empty sealed chunk slot for `type_id`. If this is the node's
    /// first and only chunk, store it inline in [`ChunkVec`] with 0 heap bytes.
    fn install_empty_chunk(&mut self, type_id: RelTypeId) {
        if self.chunks.is_empty() {
            self.chunks = ChunkVec::sealed_single(type_id);
        } else {
            self.install_chunk(DeltaChunk::empty(type_id));
        }
    }

    /// Assemble a node's chunks wholesale from one run per type: each run
    /// carries the type id and its hops — at least one, the precondition
    /// the key derivation below asserts — in any order. The chunk-order
    /// key — the rel id that first created that type's chunk — is derived
    /// here from the hops, never trusted from the caller; each run's hops
    /// are sorted `cmp_ts_desc` and the chunks follow that first rel id,
    /// the shape the incremental [`Self::insert`] path leaves for the same
    /// hops, so a graph rebuilt wholesale and one built by inserts are the
    /// same adjacency.
    ///
    /// The build's own seal gate (ADR-0599 / ADR-0608), horizon 0: a run
    /// of at least [`RESTORE_SEAL_HOPS`] hops is handed sorted to `seal`
    /// in chunk order, and when `seal` took it (`true`) the hops live in
    /// the sealed stream and the chunk stays as an empty slot, keeping
    /// the type's iteration position. A shorter run, or one `seal`
    /// refuses at a tier wall, stays delta.
    pub(crate) fn from_runs(
        runs: impl IntoIterator<Item = (RelTypeId, Vec<Hop>)>,
        mut seal: impl FnMut(RelTypeId, &[Hop]) -> bool,
    ) -> Self {
        let mut runs: Vec<(RelId, RelTypeId, Vec<Hop>)> = runs
            .into_iter()
            .map(|(type_id, hops)| {
                let first = hops.iter().map(|hop| hop.id).min().expect("a run has hops");
                (first, type_id, hops)
            })
            .collect();
        runs.sort_unstable_by_key(|&(first, _, _)| first);
        let mut typed = Self::default();
        for (_, type_id, mut hops) in runs {
            debug_assert!(
                !typed.chunks.iter().any(|c| c.type_id == type_id),
                "one run per type"
            );
            hops.sort_unstable_by(cmp_ts_desc);
            if hops.len() >= RESTORE_SEAL_HOPS && seal(type_id, &hops) {
                typed.install_empty_chunk(type_id);
            } else {
                typed.push_chunk(type_id, hops);
            }
        }
        typed
    }

    pub(crate) fn floor_bytes(&self) -> u64 {
        adjacency_bytes(self.chunks.iter().map(|c| c.hops.len()))
    }

    pub(crate) fn reposition(
        &mut self,
        sealed: SealedRegion<'_>,
        type_id: RelTypeId,
        rid: RelId,
        ts: Option<i64>,
        xmax: u64,
    ) {
        // A sealed hop's old position is superseded first: it stays visible
        // to older snapshots through the versioned tombstone (ADR-0551).
        sealed.tombstone_deleted(type_id, rid, xmax, Supersede::Repositioned);
        // The remove-then-reinsert through the two hop policies: a chunk
        // the removal emptied is recreated by the insert below, so the
        // hop lands in a freshly ordered chunk either way.
        self.remove(Some(sealed), type_id, rid);
        self.insert(type_id, rid, ts);
    }

    /// Remove `rid`'s hop from `type_id`'s delta chunk, keeping the chunk's
    /// order and presence boundary, and drop the chunk when the hop was its
    /// last and no sealed stream covers the type — no phantom empty chunks
    /// for `out_chunks` / `hop_counts` to report (F-1-23). The GC's pruning
    /// arm (LABS-1116): a chain the version map no longer holds must leave
    /// adjacency too, or every later scan pays a `rels` map miss on the
    /// ghost hop. A missing hop is a no-op (the removal is idempotent by
    /// construction).
    pub(crate) fn remove(
        &mut self,
        sealed: Option<SealedRegion<'_>>,
        type_id: RelTypeId,
        rid: RelId,
    ) {
        self.remove_inner(sealed, type_id, rid, true);
    }

    /// [`Self::remove`] that leaves the sealed region standing when the
    /// chunk empties (ADR-0850): the commit-time reclaim prunes the delta
    /// hop only — the tombstone the delete recorded names no position, so
    /// the fold drops it, and the region lives until then.
    pub(crate) fn remove_keep_region(
        &mut self,
        sealed: Option<SealedRegion<'_>>,
        type_id: RelTypeId,
        rid: RelId,
    ) {
        self.remove_inner(sealed, type_id, rid, false);
    }

    /// Whether `rid`'s hop sits in `type_id`'s delta chunk — the admission
    /// estimate's residence probe for the reclaim refund (ADR-0850).
    pub(crate) fn chunk_contains(&self, type_id: RelTypeId, rid: RelId) -> bool {
        self.chunk_ref(type_id)
            .is_some_and(|c| c.hops.iter().any(|h| h.id == rid))
    }

    /// Whether every hop of `type_id` across both the delta chunk and `sealed`
    /// carries an integer `ts` (no missing or non-integer `ts`).
    pub(crate) fn all_ts_present(
        &self,
        sealed: Option<SealedRegion<'_>>,
        type_id: RelTypeId,
    ) -> bool {
        self.chunk_ref(type_id).is_none_or(|c| c.absent_len() == 0)
            && sealed.is_none_or(|r| r.chunk_all_ts_present(type_id))
    }

    fn remove_inner(
        &mut self,
        sealed: Option<SealedRegion<'_>>,
        type_id: RelTypeId,
        rid: RelId,
        drop_region: bool,
    ) {
        if let Some(tid) = self.chunks.sealed_single_type() {
            if tid != type_id {
                return;
            }
            if Self::sealed_len(sealed, type_id) == 0 && drop_region {
                self.chunks = ChunkVec::new();
                if let Some(sealed) = sealed {
                    sealed.put_chunk(type_id, &[], Vec::new());
                }
            }
            return;
        }
        let Some(ci) = self.chunks.iter().position(|c| c.type_id == type_id) else {
            return;
        };
        let drop_sealed_region = self.chunks.with_vec_mut(|chunks| {
            let removed = chunks[ci].remove_hop(rid);
            // The sealed *stream* holds the slot, not the sealed region: a
            // zero-hop chunk (a never-sealed type that only recorded a tombstone)
            // covers no hop, so the type's slot goes as it did before the
            // tombstone existed. The drop runs whether this remove took the
            // last hop or the commit-time reclaim beat it to the hop
            // (ADR-0850): a chunk left empty covers nothing, and a zero-hop
            // region beside it holds only tombstones whose hops are gone.
            // `drop_region` decides the region: the GC takes it, the reclaim
            // keeps it for the fold's region-only visit arm.
            if chunks[ci].hops.is_empty()
                && Self::sealed_len(sealed, type_id) == 0
                && (removed || drop_region)
            {
                chunks.remove(ci);
                return drop_region;
            }
            false
        });
        if drop_sealed_region {
            if let Some(sealed) = sealed {
                // The drop arm appends no stream: the walls never refuse it.
                sealed.put_chunk(type_id, &[], Vec::new());
            }
        }
        self.chunks.compact_if_sealed_single();
    }

    pub(crate) fn flatten(&self, sealed: Option<SealedRegion<'_>>) -> Vec<RelId> {
        // PHYSICAL_READ_TS (0) hides nothing: a tombstone's xmax is always
        // ≥ 1, so this is the raw physical adjacency in merged order.
        let mut ids = Vec::new();
        self.for_each_hop(sealed, PHYSICAL_READ_TS, |hop| ids.push(hop.id));
        ids
    }

    /// `type_id`'s delta hops with ts presence resolved — the read shape
    /// the assertions compare against; iteration proper goes through
    /// [`Self::for_each_hop_of`], which merges the sealed tier.
    #[cfg(test)]
    pub(crate) fn chunk_hops(&self, type_id: RelTypeId) -> Vec<Hop> {
        self.chunk_ref(type_id)
            .map_or_else(Vec::new, |c| c.to_hops())
    }

    fn chunk_ref(&self, type_id: RelTypeId) -> Option<ChunkRef<'_>> {
        self.chunks.iter().find(|c| c.type_id == type_id)
    }

    /// Delta hops of `type_id` without consulting the sealed tier.
    #[inline]
    pub(crate) fn delta_len(&self, type_id: RelTypeId) -> usize {
        self.chunk_ref(type_id).map_or(0, |c| c.hops.len())
    }

    /// Delta plus sealed hops of `type_id` — the degree/estimate length.
    pub(crate) fn total_len(&self, sealed: Option<SealedRegion<'_>>, type_id: RelTypeId) -> usize {
        self.delta_len(type_id) + Self::sealed_len(sealed, type_id)
    }

    /// Delta plus sealed hops of `type_id` under a caller-held [`super::ArenaReadGuard`].
    #[inline]
    pub(crate) fn total_len_with_arena(
        &self,
        arena: &super::ArenaReadGuard<'_>,
        node: relate_core::NodeId,
        type_id: RelTypeId,
    ) -> usize {
        self.delta_len(type_id) + arena.chunk_len(node, type_id)
    }

    /// Total delta plus sealed hops across every chunk under a caller-held [`super::ArenaReadGuard`].
    #[inline]
    pub(crate) fn all_chunks_len_with_arena(
        &self,
        arena: &super::ArenaReadGuard<'_>,
        node: relate_core::NodeId,
    ) -> usize {
        self.chunks
            .iter()
            .map(|c| c.hops.len() + arena.chunk_len(node, c.type_id))
            .sum()
    }

    /// Every chunk's type id with its live delta and sealed hop counts, in
    /// first-seen type order: the one per-chunk length pass. A folded chunk
    /// reports its delta (empty) and sealed tier separately; [`Self::total_len`]
    /// is the per-type twin.
    pub(crate) fn chunk_lens<'a>(
        &'a self,
        sealed: Option<SealedRegion<'a>>,
    ) -> impl Iterator<Item = (RelTypeId, usize, usize)> + 'a {
        self.chunks
            .iter()
            .map(move |c| (c.type_id, c.hops.len(), Self::sealed_len(sealed, c.type_id)))
    }

    /// Visit `type_id`'s merged hop stream at read timestamp `ts`: delta
    /// first, then the sealed stream, in `cmp_ts_desc` order, with the sealed
    /// hops a tombstone hides at `ts` dropped.
    pub(crate) fn for_each_hop_of(
        &self,
        sealed: Option<SealedRegion<'_>>,
        type_id: RelTypeId,
        ts: u64,
        mut f: impl FnMut(Hop),
    ) {
        visit_chunk(self.chunk_ref(type_id), sealed, type_id, ts, &mut f);
    }

    /// Visit every chunk's merged hop stream in first-seen type order.
    pub(crate) fn for_each_hop(
        &self,
        sealed: Option<SealedRegion<'_>>,
        ts: u64,
        mut f: impl FnMut(Hop),
    ) {
        for chunk in &self.chunks {
            visit_chunk(Some(chunk), sealed, chunk.type_id, ts, &mut f);
        }
    }

    /// Visit `type_id`'s merged hop stream at `ts` under a caller-held
    /// [`super::ArenaReadGuard`].
    pub(crate) fn for_each_hop_of_with_arena(
        &self,
        arena: &super::ArenaReadGuard<'_>,
        node: relate_core::NodeId,
        type_id: RelTypeId,
        ts: u64,
        mut f: impl FnMut(Hop),
    ) {
        merge_chunk(
            self.chunk_ref(type_id),
            &arena.visible_hops(node, type_id, ts),
            &mut f,
        );
    }

    /// Visit every chunk's merged hop stream at `ts` under a caller-held
    /// [`super::ArenaReadGuard`].
    pub(crate) fn for_each_hop_with_arena(
        &self,
        arena: &super::ArenaReadGuard<'_>,
        node: relate_core::NodeId,
        ts: u64,
        mut f: impl FnMut(Hop),
    ) {
        for chunk in &self.chunks {
            merge_chunk(
                Some(chunk),
                &arena.visible_hops(node, chunk.type_id, ts),
                &mut f,
            );
        }
    }
}

fn visit_chunk(
    delta: Option<ChunkRef<'_>>,
    sealed: Option<SealedRegion<'_>>,
    type_id: RelTypeId,
    ts: u64,
    f: &mut impl FnMut(Hop),
) {
    // A missing delta chunk is the empty hop slice and a missing sealed
    // region the empty sealed stream — the one merge, against nothing,
    // with the chunk passed whole so its boundary never travels split.
    match sealed {
        Some(region) => merge_chunk(delta, &region.visible_hops(type_id, ts), &mut *f),
        None => merge_chunk(delta, &[], &mut *f),
    }
}

/// OpenCypher: NULL ranks after NUMBER in ASC, so first in DESC.
/// The `RelId` tie-break is DESCENDING (newest first): Neo4j inserts a new
/// relationship at the head of the node's relationship chain, so reference
/// expansions — and therefore its shortestPath tie-breaks and the row order
/// behind aggregation ties — see the newest relationship first (ADR-0203,
/// LABS-255/LABS-258).
pub(crate) fn cmp_ts_desc(a: &Hop, b: &Hop) -> std::cmp::Ordering {
    match (a.ts, b.ts) {
        (None, None) => b.id.cmp(&a.id),
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (Some(ta), Some(tb)) => tb.cmp(&ta).then(b.id.cmp(&a.id)),
    }
}

#[cfg(test)]
mod tests;
