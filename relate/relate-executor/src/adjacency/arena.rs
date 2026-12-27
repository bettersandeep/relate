//! The sealed tier's arena (ADR-0599): one graph-level, node-major `Vec<u8>`
//! of every folded chunk's encoded stream, addressed by per-node spans of
//! 12-byte entries, with the versioned tombstones that filter the streams.
//! Split out of `adjacency/mod.rs` (the fold constants, the stream merge and
//! the reclaim stay there with the delta's vocabulary).
//!
//! The tier sits behind one lock; a read is a shared lock, a write an
//! exclusive one. A fold appends the new encoding and marks the replaced
//! range dead; compaction re-lays the live streams and re-indexes the spans.

use std::collections::HashSet;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use relate_core::{NodeId, RelId};
use relate_names::RelTypeId;

use crate::memory::{fit_exact, fit_reserved, id_map_growth, reserved_len};

use super::codec;
use super::delta::{cmp_ts_desc, resolve, DeltaChunk};
use super::span_table::{SpanTable, MAX_SPAN_TYPES};
use super::Hop;

/// What superseded a sealed position. The fold needs it: a deleted row has
/// no successor hop, a repositioned one is still live at its delta hop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Supersede {
    /// The row was deleted.
    Deleted,
    /// A ts update moved the row to a new hop.
    Repositioned,
}

/// One superseded or deleted sealed position: the hop id and two version
/// stamps. `xmax` is when the sealed position was superseded; `deleted` is
/// when the id's delta hop was deleted. A delete after a reposition needs
/// both: the sealed position is gone from the reposition on, while the
/// relocated delta hop stays readable until the delete. A snapshot older
/// than a stamp still sees what it hides, so the tombstone is versioned like
/// a version chain's `xmax`. Ids are monotonic and never reused, so the id
/// alone names the hop (ADR-0551 §Invariants).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tombstone {
    pub id: RelId,
    /// When the sealed position was superseded (a reposition or a delete);
    /// `hidden_at` filters the sealed stream on it.
    pub xmax: u64,
    /// When the id's delta hop was deleted; `None` while a reposition keeps
    /// it live. The reclaim drops the delta hop on it.
    pub deleted: Option<u64>,
}

/// One sealed chunk's fixed header in the arena (ADR-0599): its rel type,
/// the offset of its encoded stream in [`SealedArena`]'s bytes, and its hop
/// count. Twelve bytes — the codec's own leading `u32` hop-count header is
/// gone (the count rides here), and the stream the `off` points at leads
/// with the first raw id. Entries sit type-sorted inside their node's span,
/// so a `(node, type)` lookup is a binary search, not a linear scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub type_id: RelTypeId,
    pub off: u32,
    pub hops: u32,
}

impl Entry {
    /// A zero-hop placeholder entry founded for a never-sealed type's tombstone.
    fn zero_hop(type_id: RelTypeId) -> Self {
        Self {
            type_id,
            off: 0,
            hops: 0,
        }
    }

    /// Whether the entry holds a stream — the one spelling of the fact
    /// `mark_dead`, the compaction walk, and the readers all key on.
    pub(super) fn has_stream(self) -> bool {
        self.hops > 0
    }
}

/// One direction's sealed tier (ADR-0551 / ADR-0599): a graph-level,
/// node-major arena of every folded chunk's encoded stream, a dense
/// id-indexed span table into a shared 12-byte entry array, and the
/// versioned tombstones that filter the streams. A node that never folds has
/// no entry and pays nothing.
///
/// The whole tier sits behind one lock; a read is a shared lock, a write an
/// exclusive one. Callers reach a node's slice through [`SealedArena::region`],
/// a cheap `Copy` handle that re-locks per access — the lock is never held
/// across a hop callback, so a re-entrant walk ([`crate::graph::Graph`]'s
/// neighbor iteration) cannot deadlock on it.
pub(crate) struct SealedArena {
    store: RwLock<ArenaStore>,
}

impl Default for SealedArena {
    fn default() -> Self {
        Self {
            store: RwLock::new(ArenaStore::default()),
        }
    }
}

impl std::fmt::Debug for SealedArena {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = self.read();
        let nodes = s.spans.live_node_count();
        f.debug_struct("SealedArena")
            .field("nodes", &nodes)
            .field("entries", &s.entries.len())
            .field("arena_bytes", &s.bytes.len())
            .finish()
    }
}

/// One shard's sealed output of a wholesale build (ADR-0608): the encoded
/// streams in a buffer of its own and the entries addressing them, built
/// off the arena's lock and laid in by [`SealedArena::install`]. Offsets are
/// local to the shard's buffer until the install rebases them.
#[derive(Default)]
pub(crate) struct SealedStream {
    bytes: Vec<u8>,
    /// `(node, entry)`, a node's entries contiguous and — once
    /// [`Self::end_node`] runs — type-sorted, as the arena's span wants.
    entries: Vec<(NodeId, Entry)>,
    /// Where the node being built starts in `entries`.
    node_start: usize,
}

impl SealedStream {
    /// Encode `hops` (in `cmp_ts_desc` order) straight into this stream as
    /// `node`'s `type_id` chunk. `false` leaves the stream as it was: the
    /// node's span is at its `u16` length wall, or the stream's bytes plus
    /// the encoded chunk would cross the arena's 4 GiB wall, and the chunk
    /// stays delta (ADR-0599).
    pub(crate) fn seal_chunk(&mut self, node: NodeId, type_id: RelTypeId, hops: &[Hop]) -> bool {
        if self.entries.len() - self.node_start >= MAX_SPAN_TYPES {
            return false;
        }
        let encoded = codec::encode_chunk(hops);
        if !arena_admits(self.bytes.len() as u64, encoded.len() as u64) {
            return false;
        }
        let entry = Entry {
            type_id,
            off: arena_offset(self.bytes.len()),
            hops: hop_count(hops.len()),
        };
        self.bytes.extend_from_slice(&encoded);
        self.entries.push((node, entry));
        true
    }

    /// Close the node being built: type-sort its entries, the order its
    /// span binary-searches.
    pub(crate) fn end_node(&mut self) {
        self.entries[self.node_start..].sort_unstable_by_key(|(_, entry)| entry.type_id);
        self.node_start = self.entries.len();
    }

    /// Release the buffer's slack, so the shard parts that coexist with
    /// the arena at peak hold the encoded length and no more.
    pub(crate) fn shrink(&mut self) {
        self.bytes.shrink_to_fit();
        self.entries.shrink_to_fit();
    }
}

/// The arena's inner state, behind [`SealedArena`]'s lock.
#[derive(Default)]
struct ArenaStore {
    /// Every folded chunk's encoded stream, node-major; a fold appends.
    bytes: Vec<u8>,
    /// The 12-byte entries, grouped into per-node spans (type-sorted inside).
    entries: Vec<Entry>,
    /// Sparse `(NodeId, RelTypeId) -> TombstoneColumn` side map (ADR-0850,
    /// ADR-1036) so tombstone-free chunks carry no 48-byte header stride.
    tombstones: TombstoneSideMap,
    /// The per-node span table (ADR-0599): each node's live entry range,
    /// the wide-id side map, and the shift scans' high-water start.
    spans: SpanTable,
    /// The dead arena bytes awaiting compaction (ADR-0599): the sum of
    /// every replaced stream's length. The ranges themselves are never
    /// read — the compaction walk re-derives the live layout — so only
    /// the sum is kept.
    dead_bytes: u64,
}

/// The arena's 4 GiB admission wall: whether `arena_bytes` plus a
/// write's `growth` still fits the `u32` offset space — the one
/// predicate the under-lock recheck and the admission pre-check both
/// consult.
pub(crate) fn arena_admits(arena_bytes: u64, growth: u64) -> bool {
    arena_bytes.saturating_add(growth) <= arena_wall()
}

/// The wall's bound: the `u32` offset space, or a lower one a test pins.
fn arena_wall() -> u64 {
    #[cfg(test)]
    {
        if let Some(wall) = WALL_OVERRIDE.with(std::cell::Cell::get) {
            return wall;
        }
    }
    u32::MAX as u64
}

#[cfg(test)]
thread_local! {
    /// The wall a test pins on this thread (see [`with_arena_wall`]).
    static WALL_OVERRIDE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with the arena wall lowered to `wall` on this thread, restoring
/// the previous one afterwards. A real 4 GiB build is not a unit test, so a
/// wholesale build past the wall is driven through this seam; the override
/// is per-thread, so it holds for every shard that runs inline on it.
#[cfg(test)]
pub(crate) fn with_arena_wall<R>(wall: u64, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<u64>);
    impl Drop for Reset {
        fn drop(&mut self) {
            WALL_OVERRIDE.with(|w| w.set(self.0));
        }
    }
    let _reset = Reset(WALL_OVERRIDE.with(|w| w.replace(Some(wall))));
    f()
}

/// Whether the given shard streams, laid end to end, keep the arena under
/// the wall. Each stream checks only its own bytes as it seals, so this is
/// the wholesale build's admission for their sum.
pub(crate) fn streams_admit<'a>(streams: impl IntoIterator<Item = &'a SealedStream>) -> bool {
    let total: u64 = streams.into_iter().map(|s| s.bytes.len() as u64).sum();
    arena_admits(0, total)
}

/// An arena byte length at the `u32` offset field's structural boundary —
/// the 4 GiB wall — checked, never truncated. The one spelling every
/// writer of an entry's stream offset routes through.
fn arena_offset(len: usize) -> u32 {
    u32::try_from(len).expect("the arena stays under 4 GiB")
}

/// A chunk's hop count at the `u32` field's structural boundary — checked,
/// never truncated. The one spelling the arena entry and the page header
/// both route through.
pub(crate) fn hop_count(len: usize) -> u32 {
    u32::try_from(len).expect("an adjacency chunk holds at most u32::MAX hops")
}

impl ArenaStore {
    fn range_of(&self, node: NodeId) -> std::ops::Range<usize> {
        self.spans.of(node).range()
    }

    /// The entry index of `type_id` in `node`'s span, or `None`.
    fn entry_index(&self, node: NodeId, type_id: RelTypeId) -> Option<usize> {
        self.span_search(node, type_id).ok()
    }

    /// Physical hop count of `node`'s `type_id` sealed chunk — no decode.
    #[inline]
    fn chunk_len(&self, node: NodeId, type_id: RelTypeId) -> usize {
        self.entry_index(node, type_id)
            .map_or(0, |i| self.entries[i].hops as usize)
    }

    /// Whether every hop in `node`'s `type_id` sealed chunk carries an integer
    /// `ts` — delegates the bitmap layout check to [`codec::all_ts_present`].
    #[inline]
    fn chunk_all_ts_present(&self, node: NodeId, type_id: RelTypeId) -> bool {
        let Some(i) = self.entry_index(node, type_id) else {
            return true;
        };
        let e = self.entries[i];
        codec::all_ts_present(&self.bytes[e.off as usize..], e.hops as usize)
    }

    /// The hop stream `node`'s `type_id` holds, decoded and with tombstones
    /// hidden at `ts` dropped.
    fn visible_hops(&self, node: NodeId, type_id: RelTypeId, ts: u64) -> Vec<Hop> {
        let Some(i) = self.entry_index(node, type_id) else {
            return Vec::new();
        };
        let e = self.entries[i];
        if e.hops == 0 {
            return Vec::new();
        }
        let mut hops = codec::decode_chunk(&self.bytes[e.off as usize..], e.hops as usize);
        if let Some(tombstones) = self.tombstones.get(node, type_id) {
            hops.retain(|h| tombstones.get(&h.id).is_none_or(|t| t.xmax > ts));
        }
        hops
    }

    /// Stream visible `RelId`s of `e` without decoding timestamps or allocating.
    #[inline]
    fn for_each_entry_visible_hop_id(
        &self,
        node: NodeId,
        e: Entry,
        ts: u64,
        mut f: impl FnMut(RelId),
    ) {
        if e.hops == 0 {
            return;
        }
        let stream = &self.bytes[e.off as usize..];
        match self.tombstones.get(node, e.type_id) {
            None => codec::for_each_chunk_id(stream, e.hops as usize, f),
            Some(tombstones) => codec::for_each_chunk_id(stream, e.hops as usize, |id| {
                if tombstones.get(&id).is_none_or(|t| t.xmax > ts) {
                    f(id);
                }
            }),
        }
    }

    /// Stream visible `RelId`s of `(node, type_id)` without decoding timestamps
    /// or allocating on the heap.
    #[inline]
    fn for_each_visible_hop_id(
        &self,
        node: NodeId,
        type_id: RelTypeId,
        ts: u64,
        f: impl FnMut(RelId),
    ) {
        let Some(i) = self.entry_index(node, type_id) else {
            return;
        };
        self.for_each_entry_visible_hop_id(node, self.entries[i], ts, f);
    }

    /// Stream visible [`Hop`]s of `e` without allocating on the heap.
    #[inline]
    fn for_each_entry_visible_hop(&self, node: NodeId, e: Entry, ts: u64, mut f: impl FnMut(Hop)) {
        if e.hops == 0 {
            return;
        }
        let iter = codec::ChunkHopIter::new(&self.bytes[e.off as usize..], e.hops as usize);
        match self.tombstones.get(node, e.type_id) {
            None => {
                for hop in iter {
                    f(hop);
                }
            }
            Some(tombstones) => {
                for hop in iter {
                    if tombstones.get(&hop.id).is_none_or(|t| t.xmax > ts) {
                        f(hop);
                    }
                }
            }
        }
    }

    /// Stream visible [`Hop`]s of `(node, type_id)` without allocating on the heap.
    #[inline]
    fn for_each_visible_hop(&self, node: NodeId, type_id: RelTypeId, ts: u64, f: impl FnMut(Hop)) {
        let Some(i) = self.entry_index(node, type_id) else {
            return;
        };
        self.for_each_entry_visible_hop(node, self.entries[i], ts, f);
    }

    /// Stream visible `RelId`s of every live sealed entry of `node` matching
    /// `include`, without binary-searching per entry or allocating.
    #[inline]
    fn for_each_live_entry_visible_hop_ids(
        &self,
        node: NodeId,
        ts: u64,
        mut include: impl FnMut(RelTypeId) -> bool,
        mut f: impl FnMut(RelId),
    ) {
        for &e in &self.entries[self.range_of(node)] {
            if e.hops > 0 && include(e.type_id) {
                self.for_each_entry_visible_hop_id(node, e, ts, &mut f);
            }
        }
    }

    /// Merge `delta` with `(node, type_id)`'s sealed stream in `cmp_ts_desc`
    /// order without heap allocations.
    #[inline]
    fn merge_visible_hops(
        &self,
        node: NodeId,
        type_id: RelTypeId,
        ts: u64,
        delta: Option<&DeltaChunk>,
        mut f: impl FnMut(Hop),
    ) {
        let Some(chunk) = delta.filter(|c| !c.hops.is_empty()) else {
            self.for_each_visible_hop(node, type_id, ts, f);
            return;
        };
        let Some(i) = self.entry_index(node, type_id) else {
            let absent = chunk.absent_len();
            for idx in 0..chunk.hops.len() {
                f(resolve(&chunk.hops, absent, idx));
            }
            return;
        };
        let e = self.entries[i];
        if e.hops == 0 {
            let absent = chunk.absent_len();
            for idx in 0..chunk.hops.len() {
                f(resolve(&chunk.hops, absent, idx));
            }
            return;
        }
        let tombstones = self.tombstones.get(node, type_id);
        let mut iter = codec::ChunkHopIter::new(&self.bytes[e.off as usize..], e.hops as usize);
        let mut next_sealed = || -> Option<Hop> {
            match tombstones {
                None => iter.next(),
                Some(tmap) => {
                    for hop in iter.by_ref() {
                        if tmap.get(&hop.id).is_none_or(|t| t.xmax > ts) {
                            return Some(hop);
                        }
                    }
                    None
                }
            }
        };
        let absent = chunk.absent_len();
        let mut delta_idx = 0usize;
        let mut cur_sealed = next_sealed();
        while delta_idx < chunk.hops.len() {
            let d_hop = resolve(&chunk.hops, absent, delta_idx);
            match cur_sealed {
                Some(s_hop) if cmp_ts_desc(&s_hop, &d_hop) == std::cmp::Ordering::Less => {
                    f(s_hop);
                    cur_sealed = next_sealed();
                }
                _ => {
                    delta_idx += 1;
                    f(d_hop);
                }
            }
        }
        while let Some(s_hop) = cur_sealed {
            f(s_hop);
            cur_sealed = next_sealed();
        }
    }

    /// Merge `delta` with `(node, type_id)`'s sealed stream and emit `RelId`s
    /// in `cmp_ts_desc` order without heap allocations. When `delta` is empty,
    /// skips decoding the `ts` section completely.
    #[inline]
    fn merge_visible_hop_ids(
        &self,
        node: NodeId,
        type_id: RelTypeId,
        ts: u64,
        delta: Option<&DeltaChunk>,
        mut f: impl FnMut(RelId),
    ) {
        let Some(chunk) = delta.filter(|c| !c.hops.is_empty()) else {
            self.for_each_visible_hop_id(node, type_id, ts, f);
            return;
        };
        let Some(i) = self.entry_index(node, type_id) else {
            for hop in &chunk.hops {
                f(hop.id);
            }
            return;
        };
        if self.entries[i].hops == 0 {
            for hop in &chunk.hops {
                f(hop.id);
            }
            return;
        }
        self.merge_visible_hops(node, type_id, ts, Some(chunk), |hop| f(hop.id));
    }

    /// Search `node`'s span for `type_id` — the one type-sorted lookup,
    /// returning the entry's absolute index or the position its type
    /// sorts at. A hole span's range is empty and its `Err` is never
    /// read: the founding arm computes its own tail position, and
    /// `entry_index` keeps only the `Ok`.
    fn span_search(&self, node: NodeId, type_id: RelTypeId) -> Result<usize, usize> {
        let r = self.range_of(node);
        match self.entries[r.clone()].binary_search_by_key(&type_id, |e| e.type_id) {
            Ok(i) => Ok(r.start + i),
            Err(i) => Err(r.start + i),
        }
    }

    /// Mark entry `i`'s stream dead: its bytes are reclaimed at the next
    /// compaction.
    fn mark_dead(&mut self, i: usize) {
        let e = self.entries[i];
        if !e.has_stream() {
            return;
        }
        let len = codec::stream_len(&self.bytes[e.off as usize..], e.hops as usize);
        debug_assert!(
            arena_admits(e.off as u64, len as u64),
            "a dead stream stays under the arena wall"
        );
        self.dead_bytes += len as u64;
    }

    /// Overwrite entry `i`, marking the entry it replaces dead first —
    /// a founded entry's zero-hop placeholder tallies nothing.
    fn replace_entry(&mut self, i: usize, entry: Entry) {
        self.mark_dead(i);
        self.entries[i] = entry;
    }

    /// Insert a new zero-hop entry into `node`'s span, keeping it
    /// type-sorted and shifting every later node's span. Returns the index.
    fn insert_entry(&mut self, node: NodeId, type_id: RelTypeId) -> usize {
        let pos = if !self.spans.of(node).is_live() {
            // A fresh span at the array's tail: no live span starts at or
            // after it, so there is nothing to shift.
            let idx = self.entries.len();
            self.entries.push(Entry::zero_hop(type_id));
            self.spans.set(node, idx, 1);
            idx
        } else {
            let pos = self
                .span_search(node, type_id)
                .expect_err("a founded type sorts to a gap in its live span");
            self.entries.insert(pos, Entry::zero_hop(type_id));
            // The span grows by one entry, shifting what its own bound says.
            self.spans.grow(node);
            pos
        };
        fit_reserved(&mut self.entries);
        pos
    }

    /// Remove entry `i` from `node`'s span, shifting every later node's
    /// span. The removed entry's stream dies with it — the tally is
    /// taken here, under the same lock, so no removal path can drop
    /// bytes from the exact-reclaim accounting — and any tombstones for
    /// `(node, type_id)` drop from the side map.
    fn remove_entry(&mut self, node: NodeId, i: usize) {
        let type_id = self.entries[i].type_id;
        self.mark_dead(i);
        self.entries.remove(i);
        fit_reserved(&mut self.entries);
        self.tombstones.remove(node, type_id);
        // The span loses one entry, shifting what its own bound says.
        self.spans.shrink(node);
    }

    /// Store one type's stream and tombstones, or drop the type's entry when
    /// both are empty (a fully reclaimed chunk keeps no slot). A fold appends
    /// the new encoding and marks the replaced range dead. Returns whether
    /// it wrote: the field walls are checked here, under the store's one
    /// write lock — a founding needs a span slot under the `u16` length and
    /// the appended stream must keep the arena under the `u32` offset — so
    /// concurrent shard folds cannot pass a check and then cross the wall
    /// behind each other's backs. `false` leaves the tier exactly as it
    /// was; the caller keeps the chunk in the delta tier (ADR-0599).
    fn put_chunk(
        &mut self,
        node: NodeId,
        type_id: RelTypeId,
        hops: &[Hop],
        tombstones: Vec<Tombstone>,
    ) -> bool {
        let existing = self.entry_index(node, type_id);
        if hops.is_empty() && tombstones.is_empty() {
            if let Some(i) = existing {
                // The stream's bytes die with the entry — remove_entry
                // takes the tally, so nothing vanishes from the arena
                // without ever being dead.
                self.remove_entry(node, i);
            }
            return true;
        }
        let stream = codec::encode_chunk(hops);
        // The walls under this lock, in the same spelling the fold's
        // pre-check uses: a founding needs a span slot, and the stream —
        // at the codec's own bound — must keep the arena under the offset.
        if existing.is_none() && !self.spans.has_room_for_type(node) {
            return false;
        }
        if !arena_admits(self.bytes.len() as u64, stream.len() as u64) {
            return false;
        }
        // The stream offset at the u32 field's structural boundary; a
        // tombstone-only chunk holds no stream, so its entry's offset is
        // the zero it is defined to hold rather than a fabricated length.
        let off = if hops.is_empty() {
            0
        } else {
            arena_offset(self.bytes.len())
        };
        self.bytes.extend_from_slice(&stream);
        let entry = Entry {
            type_id,
            off,
            hops: hop_count(hops.len()),
        };
        let i = existing.unwrap_or_else(|| self.insert_entry(node, type_id));
        self.replace_entry(i, entry);
        self.tombstones.set(node, type_id, tombstones);
        true
    }

    /// Record `id`'s sealed position as superseded at `ts`, creating a
    /// zero-hop entry on demand so a never-sealed type's tombstone has a
    /// home (ADR-0551).
    fn tombstone_deleted(
        &mut self,
        node: NodeId,
        type_id: RelTypeId,
        id: RelId,
        ts: u64,
        supersede: Supersede,
    ) {
        let deleted = match supersede {
            Supersede::Deleted => Some(ts),
            Supersede::Repositioned => None,
        };
        if self.entry_index(node, type_id).is_none() {
            // A founding at the span wall leaves the tombstone out of the
            // tier (ADR-0599): a never-sealed type's hop is retired by the
            // version map, and a tombstone that names no sealed position is
            // dropped by the fold anyway (ADR-0551) — so a store whose span
            // the build clamped keeps answering its deletes, where the
            // founding would die in the write guard.
            if !self.spans.has_room_for_type(node) {
                return;
            }
            let _ = self.insert_entry(node, type_id);
        }
        self.tombstones.record(node, type_id, id, ts, deleted);
    }

    /// Reclaim the dead tombstones of `node`'s streamless entries and return
    /// the exact O(node types) signed byte delta of [`Self::entry_bytes`]
    /// without scanning unrelated entries' tombstone maps. Used by commit-time
    /// unpinned delete reclamation so never-sealed deletes leave no zero-hop
    /// sealed entries or dead tombstones behind.
    fn reclaim_streamless_delta(&mut self, node: NodeId, horizon: u64) -> i64 {
        if self.tombstones.is_empty() {
            return 0;
        }
        let range = self.range_of(node);
        let col_before = self.entry_column_bytes();
        let outer_before = bytes::tombstone_side_map_heap(self.tombstones.capacity());
        let mut tombstone_delta: i64 = 0;
        for i in range.rev() {
            let entry = self.entries[i];
            if let Some(freed) = self
                .tombstones
                .reclaim_streamless_column(node, entry, horizon)
            {
                tombstone_delta -= freed;
                self.remove_entry(node, i);
            }
        }
        let outer_delta =
            bytes::tombstone_side_map_heap(self.tombstones.capacity()) as i64 - outer_before as i64;
        let col_delta = self.entry_column_bytes() as i64 - col_before as i64;
        tombstone_delta + outer_delta + col_delta
    }

    fn reclaim_streamless(&mut self, node: NodeId, horizon: u64) {
        let _ = self.reclaim_streamless_delta(node, horizon);
    }

    /// Whether `(node, type_id)` holds any tombstone dead at `horizon`.
    pub(super) fn type_reclaimable(&self, node: NodeId, type_id: RelTypeId, horizon: u64) -> bool {
        self.tombstones
            .get(node, type_id)
            .is_some_and(|col| any_dead_at(col, horizon))
    }

    /// Reclaim the arena's dead data (ADR-0599): drop the dead bytes by
    /// re-laying the live streams in entry order — each entry's new
    /// offset written back in place — and trim the dense span array's
    /// trailing holes.
    fn compact(&mut self) {
        // Nothing dead means nothing to reclaim and the layout is already
        // the compact one — a store that never folded past a replacement
        // keeps the node-major layout its build left, so the re-layout
        // would copy every live stream for nothing. The fit still runs:
        // the arena is charged at its exact length, and a push-grown
        // buffer left unfitted would be charged less than it holds.
        // Only the byte buffer accrues dead data — a replaced stream's
        // range — and the dense span array its trailing holes: the entry
        // column and the tombstones carry live slots only (a removal
        // deletes, a replacement overwrites), so the compaction re-lays
        // the buffer in place, writing each surviving stream's new offset
        // back into its entry, and trims the span tail.
        let dead_bytes = self.dead_bytes;
        if dead_bytes > 0 {
            let before = self.bytes.len() as u64;
            // The dead bytes are a share of the buffer — the tally stays at
            // or under its length, checked here so a corrupt tally refuses
            // rather than under-sizing the replacement.
            let live = self
                .bytes
                .len()
                .checked_sub(dead_bytes as usize)
                .expect("the dead tally stays at or under the arena's length");
            let mut bytes = Vec::with_capacity(live);
            for i in 0..self.entries.len() {
                let e = self.entries[i];
                if !e.has_stream() {
                    continue;
                }
                let off = arena_offset(bytes.len());
                let src_off = e.off as usize;
                let src_len = codec::stream_len(&self.bytes[src_off..], e.hops as usize);
                bytes.extend_from_slice(&self.bytes[src_off..src_off + src_len]);
                // The write-back lands after the copy, and every later entry
                // still holds the offset it was laid at.
                self.entries[i].off = off;
            }
            debug_assert_eq!(
                before - bytes.len() as u64,
                dead_bytes,
                "compaction reclaims exactly the dead bytes"
            );
            self.bytes = bytes;
            self.dead_bytes = 0;
        }
        self.spans.trim_tail();
        self.fit();
    }

    /// Lay a wholesale build's shard streams into this cleared arena, shard
    /// after shard (ADR-0599 / ADR-0608 / ADR-1036). Every buffer is reserved
    /// once, at the size [`Self::fit`] lands it at — the byte buffer exact,
    /// the push-grown entry vector at its reservation, the sparse tombstone
    /// side map empty, and the span table's dense array on its ladder — so the
    /// fit that follows copies nothing.
    fn install(&mut self, streams: Vec<SealedStream>) {
        debug_assert!(
            self.bytes.is_empty() && self.entries.is_empty() && self.tombstones.is_empty(),
            "a wholesale install lands in a cleared arena"
        );
        let total_bytes: usize = streams.iter().map(|s| s.bytes.len()).sum();
        let total_entries: usize = streams.iter().map(|s| s.entries.len()).sum();
        // The wall the build's caller checks before it installs (see
        // `streams_admit`): an over-wall build never reaches this lay-out.
        debug_assert!(
            arena_admits(0, total_bytes as u64),
            "the arena stays under 4 GiB"
        );
        self.bytes.reserve_exact(total_bytes);
        self.entries.reserve_exact(reserved_len(total_entries));
        let widest = streams
            .iter()
            .flat_map(|s| &s.entries)
            .map(|&(node, _)| node)
            .max();
        if let Some(node) = widest {
            self.spans.reserve_for(node);
        }
        for stream in streams {
            let base = arena_offset(self.bytes.len());
            self.bytes.extend_from_slice(&stream.bytes);
            for node_entries in stream.entries.chunk_by(|a, b| a.0 == b.0) {
                let start = self.entries.len();
                self.entries
                    .extend(node_entries.iter().map(|&(_, entry)| Entry {
                        off: base + entry.off,
                        ..entry
                    }));
                self.spans.set(node_entries[0].0, start, node_entries.len());
            }
        }
    }

    /// Re-fit every buffer to the size its floor charges: the arena's byte
    /// buffer exact ([`vec_heap_exact`]), the push-grown entry vector at its
    /// reservation, and the sparse tombstone side map tight (or empty). After
    /// a compaction, and after a wholesale build's install, which reserves
    /// them exactly (ADR-0599 / ADR-0608 / ADR-1036).
    fn fit(&mut self) {
        fit_exact(&mut self.bytes);
        fit_reserved(&mut self.entries);
        self.tombstones.fit();
        self.spans.fit();
    }
}

impl SealedArena {
    fn read(&self) -> RwLockReadGuard<'_, ArenaStore> {
        self.store.read().expect("sealed arena lock")
    }

    /// Acquire one shared read guard over the arena for batched morsel lookups.
    pub(crate) fn read_guard(&self) -> ArenaReadGuard<'_> {
        ArenaReadGuard(self.read())
    }

    fn write(&self) -> RwLockWriteGuard<'_, ArenaStore> {
        self.store.write().expect("sealed arena lock")
    }

    /// The node's sealed region — a cheap handle that re-locks per access —
    /// or `None` when the node has no sealed chunk.
    pub(crate) fn region(&self, node: NodeId) -> Option<SealedRegion<'_>> {
        if self.read().spans.of(node).len == 0 {
            None
        } else {
            Some(SealedRegion { arena: self, node })
        }
    }

    /// The node's sealed region, always — the fold's and the delete's path,
    /// which creates the region when it is absent. The handle re-locks per
    /// access, so a no-entry node reads empty until a write lands.
    pub(crate) fn region_or_default(&self, node: NodeId) -> SealedRegion<'_> {
        SealedRegion { arena: self, node }
    }

    /// Record a versioned tombstone for a hop the write superseded (ADR-0551),
    /// creating the node's zero-hop entry on demand.
    pub(crate) fn tombstone_deleted(
        &self,
        node: NodeId,
        type_id: RelTypeId,
        id: RelId,
        ts: u64,
        supersede: Supersede,
    ) {
        self.write()
            .tombstone_deleted(node, type_id, id, ts, supersede);
    }

    /// The tier's reserved heap minus the span table — the arena bytes and
    /// the entry column. [`Self::array_bytes`] carries the span table
    /// beside it, so the two compose the whole tier (the heap census's
    /// `arena` and `index` split); the dead bytes are the scalar
    /// [`ArenaStore::dead_bytes`], not a heap term.
    #[cfg(test)]
    pub(crate) fn floor_bytes(&self) -> u64 {
        self.read().floor_bytes()
    }

    /// Reserved bytes of the span table — the dense array plus one side-map
    /// entry per wide id (the span-table share of the heap census's sealed
    /// `index_bytes`).
    #[cfg(test)]
    pub(crate) fn array_bytes(&self) -> u64 {
        self.read().spans.table_bytes()
    }

    /// The arena byte buffer at its exact encoded length — the admission
    /// term of the `u32` entry-offset bound (ADR-0599).
    pub(crate) fn arena_bytes(&self) -> u64 {
        self.read().arena_bytes()
    }

    /// Dense span length, holes included.
    pub(crate) fn span(&self) -> usize {
        self.read().spans.len()
    }

    /// `(entries, tombstone_keys)` — the entry-array length and the sparse
    /// tombstone side-map length the growth terms ride (ADR-1036).
    pub(crate) fn entry_counts(&self) -> (usize, usize) {
        let s = self.read();
        (s.entries.len(), s.tombstones.len())
    }

    pub(crate) fn reclaim_streamless_delta(&self, node: NodeId, horizon: u64) -> i64 {
        self.write().reclaim_streamless_delta(node, horizon)
    }

    /// Every node whose span holds any entry (streamed or streamless) with a
    /// tombstone dead at `horizon` — drives fold reclamation for sealed-only
    /// nodes that hold no delta entry (ADR-0850 / ADR-1046).
    pub(crate) fn reclaimable_nodes(&self, horizon: u64) -> Vec<NodeId> {
        let s = self.read();
        if s.tombstones.is_empty() {
            return Vec::new();
        }
        s.spans
            .live_spans()
            .filter_map(|(node, span)| {
                s.entries[span.range()]
                    .iter()
                    .any(|e| s.type_reclaimable(node, e.type_id, horizon))
                    .then_some(node)
            })
            .collect()
    }

    /// Visit every node in the arena that has at least one live (non-empty)
    /// sealed chunk, passing `(node, chunk_count, total_hops)`.
    #[cfg(feature = "research")]
    pub(crate) fn for_each_live_node(&self, mut f: impl FnMut(NodeId, usize, usize)) {
        let s = self.read();
        for (node, span) in s.spans.live_spans() {
            let mut chunks = 0usize;
            let mut hops = 0usize;
            for e in &s.entries[span.range()] {
                if e.hops > 0 {
                    chunks += 1;
                    hops += e.hops as usize;
                }
            }
            if chunks > 0 {
                f(node, chunks, hops);
            }
        }
    }

    pub(crate) fn clear(&self) {
        // The whole state is replaced, not reset field by field: a
        // hand-listed reset already drifted once in this file's history
        // (it dropped the dead ranges).
        *self.write() = ArenaStore::default();
    }

    /// The arena's live byte length and its dead ranges' byte sum — the
    /// before/after pair the fully-reclaimed-chunk test asserts around
    /// compaction (ADR-0599's exact-reclaim invariant).
    #[cfg(test)]
    pub(crate) fn reclaim_pair(&self) -> (u64, u64) {
        let s = self.read();
        (s.bytes.len() as u64, s.dead_bytes)
    }

    /// Compact the arena: drop the dead ranges and re-lay the live streams
    /// node-major. Rides the checkpoint fold (ADR-0599).
    pub(crate) fn compact(&self) {
        self.write().compact();
    }

    /// Lay a wholesale build's shard streams into the cleared arena under
    /// one write lock, the build's only touch of it (ADR-0608).
    pub(crate) fn install(&self, streams: Vec<SealedStream>) {
        self.write().install(streams);
    }

    /// Fit the arena's buffers to the exact sizes its floor charges.
    pub(crate) fn fit(&self) {
        self.write().fit();
    }

    /// The three dense buffers' addresses, and the byte buffer's capacity and
    /// length — what a fit that copies nothing leaves unchanged (ADR-1036: the
    /// sparse tombstone side map allocates nothing on a tombstone-free install).
    #[cfg(test)]
    pub(crate) fn buffer_probe(&self) -> ([usize; 3], usize, usize) {
        let s = self.read();
        let ptrs = [
            s.bytes.as_ptr() as usize,
            s.entries.as_ptr() as usize,
            s.spans.as_ptr() as usize,
        ];
        (ptrs, s.bytes.capacity(), s.bytes.len())
    }

    /// Assert every buffer holds exactly the capacity its floor charges — the
    /// byte buffer at its exact length ([`vec_heap_exact`]), the entry vector
    /// at its reservation, the sparse tombstone side map and its per-entry
    /// tombstone maps on a ladder rung at or above their length (ADR-0850,
    /// ADR-1036): an empty side map holds zero capacity, and every present
    /// inner map is non-empty. Returns the count of entries with a non-empty
    /// tombstone map.
    #[cfg(test)]
    pub(crate) fn assert_fit(&self) -> usize {
        fn assert_capacity<T>(v: &Vec<T>, want: usize, what: &str) {
            assert_eq!(v.capacity(), want, "{what} holds its reservation");
        }
        let s = self.read();
        assert_capacity(&s.bytes, s.bytes.len(), "the arena byte buffer (exact)");
        assert_capacity(&s.entries, reserved_len(s.entries.len()), "the entry array");
        let count = s.tombstones.assert_fit();
        s.spans.assert_fit();
        count
    }
}

mod bytes;
pub(crate) use bytes::{
    entry_column_growth, tombstone_bucket_stride, tombstone_side_map_bucket_stride,
    tombstone_slots_heap,
};
mod region;
pub(crate) use region::{ArenaReadGuard, SealedRegion, TombstoneGrowth};
mod tombstones;
use tombstones::{any_dead_at, TombstoneColumn, TombstoneSideMap, TombstoneStamps};
