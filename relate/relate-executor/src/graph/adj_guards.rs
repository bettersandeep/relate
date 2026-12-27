//! Per-morsel read-guard batching over adjacency (`IdVec<TypedAdj>` +
//! `SealedArena`) and relationship version (`IdVec<Chain<LiveRel>>`) stores.
//!
//! Acquiring guards once per bounded morsel (and dropping them before any
//! recursive stage flush or store re-entry) eliminates per-node/per-edge
//! `RwLock::read()` atomic RMW contention across parallel worker threads
//! without starving writers.

use relate_core::{NodeId, RelId};
use relate_ir::Direction;
use relate_names::PropKeyId;
use relate_names::RelTypeId;
use relate_names::{LabelId, SmallName};

use crate::adjacency::{ArenaReadGuard, TypedAdj};
use crate::store::{LiveNode, LiveRel, RelTypes};

use super::access::visible_version;
use super::chain::Chain;
use super::id_vec::IdReadGuard;
use super::Graph;

/// Resolved, satisfiable label-id filter borrowed from `InternedLabels`.
///
/// [`LabelRequest::resolve`] returns `None` when the request is statically
/// unsatisfiable (any `required` label is uninterned, or a non-empty `any_of`
/// has no interned label), so batch and per-node callers share one preflight
/// without duplicating the unsatisfiable check or unwrapping label ids.
#[derive(Clone, Copy)]
pub(crate) struct LabelRequest<'a> {
    required: &'a [(&'a SmallName, Option<LabelId>)],
    any_of: &'a [(&'a SmallName, Option<LabelId>)],
}

impl<'a> LabelRequest<'a> {
    #[inline]
    pub(crate) fn resolve(
        required: &'a [(&'a SmallName, Option<LabelId>)],
        any_of: &'a [(&'a SmallName, Option<LabelId>)],
    ) -> Option<Self> {
        if required.iter().any(|&(_, id)| id.is_none())
            || (!any_of.is_empty() && any_of.iter().all(|&(_, id)| id.is_none()))
        {
            return None;
        }
        Some(Self { required, any_of })
    }
}

/// Per-morsel read guard over `Graph::rels`.
pub(crate) struct RelReadGuard<'a>(IdReadGuard<'a, Chain<LiveRel>>);

impl RelReadGuard<'_> {
    #[inline]
    pub(crate) fn rel_ends_at(&self, id: RelId, ts: u64) -> Option<(NodeId, NodeId)> {
        self.0
            .get(&id)
            .and_then(|vers| visible_version(vers, ts).map(|v| (v.live.start, v.live.end)))
    }
}

/// Compact bitmap over interned [`relate_names::LabelSetId`]s satisfying a
/// static label requirement (`required` AND `any_of`). Sets `0..64` live
/// inline in one `u64` register; any set past `covered` (interned concurrently
/// after compilation) falls back to checking `required`/`any_of` via the
/// interner.
#[derive(Clone, Debug)]
pub(crate) struct LabelSetBitmap {
    inline: u64,
    overflow: Vec<u64>,
    covered: usize,
    required: Vec<LabelId>,
    any_of_groups: Vec<Vec<LabelId>>,
    impossible: bool,
}

impl LabelSetBitmap {
    /// Compile a bitmap over all currently-interned label sets for the static
    /// requirement `required` (every label present) and `any_of` (at least one
    /// present when non-empty). `impossible` marks a requirement containing an
    /// uninterned required label (or a non-empty `any_of` with no interned id).
    pub(crate) fn compile(
        interner: &crate::store::Interner,
        required: &[LabelId],
        any_of: &[LabelId],
        impossible: bool,
    ) -> Self {
        if impossible {
            return Self {
                inline: 0,
                overflow: Vec::new(),
                covered: 0,
                required: Vec::new(),
                any_of_groups: Vec::new(),
                impossible: true,
            };
        }
        let upper = interner.label_set_count();
        let mut covered = 0usize;
        let mut inline = 0u64;
        let overflow_words = upper.saturating_sub(64).div_ceil(64);
        let mut overflow = vec![0u64; overflow_words];
        for raw in 0..upper {
            let set = relate_names::LabelSetId::from_raw(raw as u32);
            // Stop at the first contiguous unpublished slot so concurrent
            // `intern` calls never panic and fall back to exact MVCC checks.
            let Some(ids) = interner.try_label_set_ids(set) else {
                break;
            };
            covered = raw + 1;
            let ok = required.iter().all(|lid| ids.binary_search(lid).is_ok())
                && (any_of.is_empty() || any_of.iter().any(|lid| ids.binary_search(lid).is_ok()));
            if ok {
                if raw < 64 {
                    inline |= 1u64 << raw;
                } else {
                    let off = raw - 64;
                    overflow[off >> 6] |= 1u64 << (off & 63);
                }
            }
        }
        overflow.truncate(covered.saturating_sub(64).div_ceil(64));
        Self {
            inline,
            overflow,
            covered,
            required: required.to_vec(),
            any_of_groups: if any_of.is_empty() {
                Vec::new()
            } else {
                vec![any_of.to_vec()]
            },
            impossible: false,
        }
    }

    /// Compile a stack-only 64-set bitmap (`(inline_bits, covered)`) with zero
    /// heap allocations for bounded morsel label probes.
    pub(crate) fn compile_inline(
        interner: &crate::store::Interner,
        req: LabelRequest<'_>,
    ) -> (u64, usize) {
        let upper = interner.label_set_count().min(64);
        let mut covered = 0usize;
        let mut inline = 0u64;
        for raw in 0..upper {
            let Some(ids) =
                interner.try_label_set_ids(relate_names::LabelSetId::from_raw(raw as u32))
            else {
                break;
            };
            covered = raw + 1;
            let ok = req
                .required
                .iter()
                .all(|&(_, lid)| lid.is_some_and(|l| ids.binary_search(&l).is_ok()))
                && (req.any_of.is_empty()
                    || req
                        .any_of
                        .iter()
                        .any(|&(_, lid)| lid.is_some_and(|l| ids.binary_search(&l).is_ok())));
            if ok {
                inline |= 1u64 << raw;
            }
        }
        (inline, covered)
    }

    /// Compile a bitmap from a resolved [`LabelRequest`].
    pub(crate) fn from_request(interner: &crate::store::Interner, req: LabelRequest<'_>) -> Self {
        let mut required = Vec::with_capacity(req.required.len());
        for &(_, lid) in req.required {
            let Some(id) = lid else {
                return Self::compile(interner, &[], &[], true);
            };
            required.push(id);
        }
        let mut any_of = Vec::with_capacity(req.any_of.len());
        if !req.any_of.is_empty() {
            for &(_, lid) in req.any_of {
                if let Some(id) = lid {
                    any_of.push(id);
                }
            }
            if any_of.is_empty() {
                return Self::compile(interner, &[], &[], true);
            }
        }
        Self::compile(interner, &required, &any_of, false)
    }

    /// Combine two bitmaps by intersection (a node must satisfy both).
    pub(crate) fn intersect(&self, other: &Self, interner: &crate::store::Interner) -> Self {
        if self.impossible || other.impossible {
            return Self::compile(interner, &[], &[], true);
        }
        let mut required = self.required.clone();
        for &lid in &other.required {
            if !required.contains(&lid) {
                required.push(lid);
            }
        }
        let covered = self.covered.min(other.covered);
        let inline = self.inline & other.inline;
        let overflow_words = covered.saturating_sub(64).div_ceil(64);
        let mut overflow = Vec::with_capacity(overflow_words);
        for w in 0..overflow_words {
            overflow.push(self.overflow[w] & other.overflow[w]);
        }
        let mut any_of_groups =
            Vec::with_capacity(self.any_of_groups.len() + other.any_of_groups.len());
        any_of_groups.extend(self.any_of_groups.iter().cloned());
        any_of_groups.extend(other.any_of_groups.iter().cloned());
        Self {
            inline,
            overflow,
            covered,
            required,
            any_of_groups,
            impossible: false,
        }
    }

    /// O(1) bit test for `set`, or `None` when `set` was interned concurrently
    /// after this bitmap was compiled.
    #[inline]
    pub(crate) fn admits_set(&self, set: relate_names::LabelSetId) -> Option<bool> {
        let idx = set.raw() as usize;
        if idx >= self.covered {
            return None;
        }
        if idx < 64 {
            Some((self.inline >> idx) & 1 != 0)
        } else {
            let off = idx - 64;
            Some((self.overflow[off >> 6] >> (off & 63)) & 1 != 0)
        }
    }
}

/// Per-morsel read guard over `Graph::nodes`.
///
/// Acquired after adjacency and relationship guards in canonical lock order:
/// `out_delta -> out_sealed -> in_delta -> in_sealed -> rels -> nodes`.
pub(crate) struct NodeReadGuard<'a> {
    nodes: IdReadGuard<'a, Chain<LiveNode>>,
    /// The set table a live record's label ids resolve through
    /// (ADR-0900 decision 7).
    interner: &'a crate::store::Interner,
}

impl NodeReadGuard<'_> {
    /// Whether `id`'s version visible at `ts` exists and carries interned label
    /// `lid`.
    #[inline]
    pub(crate) fn has_label_at(&self, id: NodeId, lid: LabelId, ts: u64) -> bool {
        self.nodes
            .get(&id)
            .and_then(|vers| visible_version(vers, ts))
            .is_some_and(|v| v.live.has_label(self.interner, lid))
    }

    /// Whether `id`'s version visible at `ts` exists and satisfies `req`.
    #[inline]
    pub(crate) fn admits_labels_at(&self, id: NodeId, ts: u64, req: LabelRequest<'_>) -> bool {
        let Some(v) = self
            .nodes
            .get(&id)
            .and_then(|vers| visible_version(vers, ts))
        else {
            return false;
        };
        if !req
            .required
            .iter()
            .all(|&(_, lid)| lid.is_some_and(|l| v.live.has_label(self.interner, l)))
        {
            return false;
        }
        req.any_of.is_empty()
            || req
                .any_of
                .iter()
                .any(|&(_, lid)| lid.is_some_and(|l| v.live.has_label(self.interner, l)))
    }

    /// Whether `id`'s version visible at `ts` exists and satisfies `bitmap`
    /// (O(1) bit test on `LiveNode::label_set_id()`, with MVCC fallback for
    /// sets interned concurrently after `bitmap` was compiled).
    #[inline]
    pub(crate) fn admits_bitmap_at(&self, id: NodeId, ts: u64, bitmap: &LabelSetBitmap) -> bool {
        if bitmap.impossible {
            return false;
        }
        let Some(v) = self
            .nodes
            .get(&id)
            .and_then(|vers| visible_version(vers, ts))
        else {
            return false;
        };
        if let Some(hit) = bitmap.admits_set(v.live.label_set_id()) {
            return hit;
        }
        bitmap
            .required
            .iter()
            .all(|&l| v.live.has_label(self.interner, l))
            && bitmap
                .any_of_groups
                .iter()
                .all(|grp| grp.iter().any(|&l| v.live.has_label(self.interner, l)))
    }

    /// Zero-allocation stack-bitmap check for sets `0..covered` (`covered <= 64`),
    /// falling back to `req` for sets `>= covered`.
    #[inline]
    pub(crate) fn admits_inline_bitmap_at(
        &self,
        id: NodeId,
        ts: u64,
        inline: u64,
        covered: usize,
        req: LabelRequest<'_>,
    ) -> bool {
        let Some(v) = self
            .nodes
            .get(&id)
            .and_then(|vers| visible_version(vers, ts))
        else {
            return false;
        };
        let idx = v.live.label_set_id().raw() as usize;
        if idx < covered {
            return (inline >> idx) & 1 != 0;
        }
        req.required
            .iter()
            .all(|&(_, lid)| lid.is_some_and(|l| v.live.has_label(self.interner, l)))
            && (req.any_of.is_empty()
                || req
                    .any_of
                    .iter()
                    .any(|&(_, lid)| lid.is_some_and(|l| v.live.has_label(self.interner, l))))
    }

    /// Fill `block` with the values of `kid` on `ids` (at most
    /// [`crate::store::STR_BLOCK`]) at `ts`, borrowed from the records under
    /// this guard. A node, version or key that is missing reads as the
    /// absent slot.
    pub(crate) fn fill_str_block<'g>(
        &'g self,
        block: &mut crate::store::StrBlock<'g>,
        ids: &[NodeId],
        kid: PropKeyId,
        ts: u64,
    ) {
        let mut hint = 0;
        block.fill(
            ids.iter()
                .map(|&id| super::prop_store::slot_of(&self.nodes, id, ts, kid, &mut hint)),
        );
    }

    /// [`Self::prop_at_hinted`] borrowed: the value read in place from the
    /// record, nothing allocated. `None` when the node, version or key is missing.
    #[inline]
    pub(crate) fn value_at_hinted(
        &self,
        id: NodeId,
        kid: PropKeyId,
        ts: u64,
        hint: &mut usize,
    ) -> Option<crate::store::ValueRef<'_>> {
        self.nodes
            .get(&id)
            .and_then(|vers| visible_version(vers, ts))
            .and_then(|v| v.live.props.view().slot_hinted(kid, hint))
            .map(|slot| slot.value())
    }

    /// A property read trying record position `*hint` first and leaving
    /// the position it found there: a morsel's records mostly lay their
    /// keys out alike, so the key is searched once and then confirmed per
    /// node.
    #[inline]
    pub(crate) fn prop_at_hinted(
        &self,
        id: NodeId,
        kid: PropKeyId,
        ts: u64,
        hint: &mut usize,
    ) -> Option<relate_core::Value> {
        self.nodes
            .get(&id)
            .and_then(|vers| visible_version(vers, ts))
            .and_then(|v| v.live.props.view().get_owned_hinted(kid, hint))
    }
}

/// Per-morsel read guards over both directions' delta (`IdVec<TypedAdj>`) and
/// sealed (`SealedArena`) adjacency stores.
///
/// Acquired once per bounded morsel (released between morsels so writers are
/// never starved) in canonical lock order:
/// `out_delta -> out_sealed -> in_delta -> in_sealed -> {rels, nodes}`.
/// Callers must drop all guards before any callback or recursive stage that
/// could re-enter store locks.
pub(crate) struct AdjReadGuards<'a> {
    out_delta: IdReadGuard<'a, TypedAdj>,
    out_sealed: ArenaReadGuard<'a>,
    in_delta: IdReadGuard<'a, TypedAdj>,
    in_sealed: ArenaReadGuard<'a>,
}

impl AdjReadGuards<'_> {
    #[inline]
    fn side_typed_len(
        delta: &IdReadGuard<'_, TypedAdj>,
        sealed: &ArenaReadGuard<'_>,
        id: NodeId,
        type_ids: impl Iterator<Item = RelTypeId>,
    ) -> usize {
        let adj = delta.get(&id).unwrap_or(&crate::adjacency::EMPTY_TYPED_ADJ);
        type_ids
            .map(|tid| adj.total_len_with_arena(sealed, id, tid))
            .sum()
    }

    #[inline]
    fn side_len(
        delta: &IdReadGuard<'_, TypedAdj>,
        sealed: &ArenaReadGuard<'_>,
        id: NodeId,
    ) -> usize {
        delta
            .get(&id)
            .unwrap_or(&crate::adjacency::EMPTY_TYPED_ADJ)
            .all_chunks_len_with_arena(sealed, id)
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn visit_side_hops(
        delta: &IdReadGuard<'_, TypedAdj>,
        sealed: &ArenaReadGuard<'_>,
        rels: &RelReadGuard<'_>,
        id: NodeId,
        dir: Direction,
        ts: u64,
        types: &RelTypes,
        mut emit: impl FnMut(RelId, NodeId),
    ) {
        let by_type = delta.get(&id).unwrap_or(&crate::adjacency::EMPTY_TYPED_ADJ);
        let mut on_id = |rid: RelId| {
            if let Some((start, end)) = rels.rel_ends_at(rid, ts) {
                if let Some(peer) = crate::store::hop_other(id, start, end, dir) {
                    emit(rid, peer);
                }
            }
        };
        match types.ids() {
            None => by_type.for_each_hop_id_with_arena(sealed, id, ts, &mut on_id),
            Some(type_ids) => {
                for tid in type_ids {
                    by_type.for_each_hop_id_of_with_arena(sealed, id, tid, ts, &mut on_id);
                }
            }
        }
    }

    /// Typed adjacency length over an explicit deduplicated slice of interned
    /// type ids under the held morsel read guards.
    #[inline]
    pub(crate) fn typed_adj_len_ids(
        &self,
        id: NodeId,
        dir: Direction,
        type_ids: &[RelTypeId],
    ) -> usize {
        if type_ids.is_empty() {
            return 0;
        }
        match dir {
            Direction::Outgoing => Self::side_typed_len(
                &self.out_delta,
                &self.out_sealed,
                id,
                type_ids.iter().copied(),
            ),
            Direction::Incoming => Self::side_typed_len(
                &self.in_delta,
                &self.in_sealed,
                id,
                type_ids.iter().copied(),
            ),
            Direction::Both => {
                Self::side_typed_len(
                    &self.out_delta,
                    &self.out_sealed,
                    id,
                    type_ids.iter().copied(),
                ) + Self::side_typed_len(
                    &self.in_delta,
                    &self.in_sealed,
                    id,
                    type_ids.iter().copied(),
                )
            }
        }
    }

    /// Adjacency length without type filtering under the held morsel read guards.
    #[inline]
    pub(crate) fn adj_len(&self, id: NodeId, dir: Direction) -> usize {
        match dir {
            Direction::Outgoing => Self::side_len(&self.out_delta, &self.out_sealed, id),
            Direction::Incoming => Self::side_len(&self.in_delta, &self.in_sealed, id),
            Direction::Both => {
                Self::side_len(&self.out_delta, &self.out_sealed, id)
                    + Self::side_len(&self.in_delta, &self.in_sealed, id)
            }
        }
    }

    /// Typed adjacency length over resolved [`RelTypes`] under the held morsel
    /// read guards.
    #[inline]
    pub(crate) fn typed_adj_len(&self, id: NodeId, dir: Direction, types: &RelTypes) -> usize {
        let Some(ids) = types.ids() else {
            return self.adj_len(id, dir);
        };
        match dir {
            Direction::Outgoing => Self::side_typed_len(&self.out_delta, &self.out_sealed, id, ids),
            Direction::Incoming => Self::side_typed_len(&self.in_delta, &self.in_sealed, id, ids),
            Direction::Both => {
                Self::side_typed_len(&self.out_delta, &self.out_sealed, id, ids.clone())
                    + Self::side_typed_len(&self.in_delta, &self.in_sealed, id, ids)
            }
        }
    }

    /// Visit every visible `(rid, peer)` hop of `id` at `ts` under the already
    /// held adjacency and relationship read guards, reusing `seen_scratch` for
    /// `Direction::Both` deduplication. Callers must NOT re-enter graph locks
    /// from `f`.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub(crate) fn for_each_hop_at(
        &self,
        rels: &RelReadGuard<'_>,
        id: NodeId,
        dir: Direction,
        ts: u64,
        types: &RelTypes,
        seen_scratch: &mut crate::UsedSet,
        mut f: impl FnMut(RelId, NodeId),
    ) {
        match dir {
            Direction::Outgoing => {
                Self::visit_side_hops(
                    &self.out_delta,
                    &self.out_sealed,
                    rels,
                    id,
                    dir,
                    ts,
                    types,
                    &mut f,
                );
            }
            Direction::Incoming => {
                Self::visit_side_hops(
                    &self.in_delta,
                    &self.in_sealed,
                    rels,
                    id,
                    dir,
                    ts,
                    types,
                    &mut f,
                );
            }
            Direction::Both => {
                seen_scratch.clear();
                let mut dedup = |rid: RelId, peer: NodeId| {
                    if seen_scratch.insert(rid) {
                        f(rid, peer);
                    }
                };
                Self::visit_side_hops(
                    &self.out_delta,
                    &self.out_sealed,
                    rels,
                    id,
                    dir,
                    ts,
                    types,
                    &mut dedup,
                );
                Self::visit_side_hops(
                    &self.in_delta,
                    &self.in_sealed,
                    rels,
                    id,
                    dir,
                    ts,
                    types,
                    &mut dedup,
                );
            }
        }
    }
}

/// Combined per-morsel read guards acquired in canonical lock order
/// (`out_delta -> out_sealed -> in_delta -> in_sealed -> rels -> nodes`).
///
/// Shared by parallel WCOJ and batched `morsel_cross_filter` so the lock
/// acquisition order is enforced in one place and dropped between morsels.
pub(crate) struct MorselReadGuards<'a> {
    pub(crate) adj: AdjReadGuards<'a>,
    pub(crate) rels: RelReadGuard<'a>,
    pub(crate) nodes: NodeReadGuard<'a>,
}

impl Graph {
    /// Acquire per-morsel read guards over both directions' delta and sealed
    /// adjacency stores in canonical lock order.
    pub(crate) fn adj_read_guards(&self) -> AdjReadGuards<'_> {
        AdjReadGuards {
            out_delta: self.out_adj.read_guard(),
            out_sealed: self.sealed_out.read_guard(),
            in_delta: self.in_adj.read_guard(),
            in_sealed: self.sealed_in.read_guard(),
        }
    }

    /// Acquire a per-morsel read guard over the relationship version store.
    pub(crate) fn rels_read_guard(&self) -> RelReadGuard<'_> {
        RelReadGuard(self.rels.read_guard())
    }

    /// Acquire a per-morsel read guard over the node version store.
    pub(crate) fn nodes_read_guard(&self) -> NodeReadGuard<'_> {
        NodeReadGuard {
            nodes: self.nodes.read_guard(),
            interner: &self.interner,
        }
    }

    /// Acquire the full adjacency, relationship, and node read guards in
    /// canonical lock order (`out_delta -> out_sealed -> in_delta ->
    /// in_sealed -> rels -> nodes`).
    pub(crate) fn morsel_read_guards(&self) -> MorselReadGuards<'_> {
        let adj = self.adj_read_guards();
        let rels = self.rels_read_guard();
        let nodes = self.nodes_read_guard();
        MorselReadGuards { adj, rels, nodes }
    }
}

#[cfg(test)]
mod tests;
