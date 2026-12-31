//! The property-store seam at the executor's read boundary (ADR-0665): the
//! live reads a property representation answers for the executor. The
//! default implementation is the in-memory store's compact live records
//! (ADR-0033); a columnar store implements the same trait, and the engine
//! adapter maps interned key ids at the boundary (ADR-0541).
//!
//! [`Graph::node_prop_id_at`](super::Graph::node_prop_id_at) reads through
//! [`PropStore::point`], so every point read has one implementation. The
//! equality lookup shape routes through the same attached store
//! (ADR-0665 A/B): a store installed with
//! [`Graph::attach_prop_store`](super::Graph::attach_prop_store) answers
//! it, and with none attached the index routes answer as before. The
//! label scan never routes to the store — the measured ordering
//! (ADR-0665 point 7) keeps it on the canonical label route.

use std::sync::{Arc, OnceLock};

use relate_core::{NodeId, Value};
use relate_ir::BinaryOp;
use relate_names::{LabelId, PropKeyId};

use crate::store::{gather, Fixed, Gathered, PropsView, Slot, StrBlock, STR_BLOCK};

use super::*;

/// The slot of `kid` on node `id` visible at `ts`, [`Slot::ABSENT`] when
/// the node, version or key is missing. `hint` carries the key's position
/// from the previous record.
pub(super) fn slot_of<'g>(
    nodes: &'g id_vec::IdReadGuard<'_, Chain<LiveNode>>,
    id: NodeId,
    ts: u64,
    kid: PropKeyId,
    hint: &mut usize,
) -> Slot<'g> {
    live_at(nodes, id, ts)
        .and_then(|live| live.props.view().slot_hinted(kid, hint))
        .unwrap_or(Slot::ABSENT)
}

/// The live record of node `id` visible at `ts`: the one resolution every
/// record read below starts from.
#[inline]
fn live_at<'g>(
    nodes: &'g id_vec::IdReadGuard<'_, Chain<LiveNode>>,
    id: NodeId,
    ts: u64,
) -> Option<&'g LiveNode> {
    nodes
        .get(&id)
        .and_then(|vers| visible_version(vers, ts))
        .map(|v| v.live)
}

/// Whether the compact records, not the attached store, serve `kid`: the
/// one decline check of the record-only reads.
fn record_serves(store: Option<&dyn PropStore>, kid: PropKeyId) -> bool {
    !store.is_some_and(|s| s.carries(kid))
}

/// One [`slot_of`] per row of `ids`, the key-position hint carried from
/// row to row; the single scan the gather and the visit both run.
fn slots_of<'g>(
    nodes: &'g id_vec::IdReadGuard<'_, Chain<LiveNode>>,
    ids: &'g [NodeId],
    ts: u64,
    kid: PropKeyId,
) -> impl ExactSizeIterator<Item = Slot<'g>> {
    let mut hint = 0;
    ids.iter()
        .map(move |&id| slot_of(nodes, id, ts, kid, &mut hint))
}

#[inline]
fn prop_row_of(
    nodes: &id_vec::IdReadGuard<'_, Chain<LiveNode>>,
    id: NodeId,
    ts: u64,
    kid: PropKeyId,
) -> Option<Value> {
    live_at(nodes, id, ts).and_then(|live| live.prop_by_id(kid))
}

/// [`prop_row_of`] with the key's record position carried from the
/// previous row in `hint`: records of one label mostly lay their keys out
/// alike, so a batch searches once and then confirms the position per row.
#[inline]
fn prop_row_hinted(
    nodes: &id_vec::IdReadGuard<'_, Chain<LiveNode>>,
    id: NodeId,
    ts: u64,
    kid: PropKeyId,
    hint: &mut usize,
) -> Option<Value> {
    live_at(nodes, id, ts).and_then(|live| live.props.view().get_owned_hinted(kid, hint))
}

/// Reusable storage for one batch's record views, held by the stage that
/// reads the batch and handed to [`BatchViews::open`]; empty between
/// batches, so a batch allocates nothing once the first has grown it.
#[derive(Default)]
pub(crate) struct ViewScratch(Vec<Option<PropsView<'static>>>);

impl ViewScratch {
    /// The views the scratch can hold without growing.
    #[cfg(test)]
    pub(crate) fn capacity(&self) -> usize {
        self.0.capacity()
    }
}

/// The record views of one batch of node ids, each decoded once (header
/// widths, count, section offsets) and read by any number of keys. A view
/// borrows the node read guard it was opened under and dies with the
/// batch, handing its storage back to the [`ViewScratch`]; nothing is
/// cached by node id across batches.
struct BatchViews<'g, 's> {
    views: Vec<Option<PropsView<'g>>>,
    home: &'s mut ViewScratch,
}

impl<'g, 's> BatchViews<'g, 's> {
    fn open(
        home: &'s mut ViewScratch,
        nodes: &'g id_vec::IdReadGuard<'_, Chain<LiveNode>>,
        ids: &[NodeId],
        ts: u64,
    ) -> Self {
        // `Vec` is covariant: the scratch's `'static` views narrow to `'g`.
        let mut views: Vec<Option<PropsView<'g>>> = std::mem::take(&mut home.0);
        views.extend(ids.iter().map(|id| {
            nodes
                .get(id)
                .and_then(|vers| visible_version(vers, ts))
                .map(|v| v.live.props.view())
        }));
        Self { views, home }
    }

    /// The value of `kid` on row `row`, its record position carried in `hint`.
    #[inline]
    fn get_owned(&self, row: usize, kid: PropKeyId, hint: &mut usize) -> Option<Value> {
        self.views[row].and_then(|view| view.get_owned_hinted(kid, hint))
    }
}

impl Drop for BatchViews<'_, '_> {
    fn drop(&mut self) {
        let mut views = std::mem::take(&mut self.views);
        views.clear();
        // The vector is empty, so the in-place collect keeps the allocation
        // and only the (erased) lifetime changes.
        self.home.0 = views.into_iter().map(|_| None).collect();
    }
}

/// One aggregate a fold read asks of one column — the aggregate ladder's
/// `min`/`max`/`count` asks and [`PropStore::folds`]'s wire, spelled once
/// (the ladder's items and the store's answer share it; the extremum
/// direction is `Extremum`'s, not a third vocabulary).
#[derive(Clone, Copy, Debug)]
pub enum PropFold {
    Count,
    Min,
    Max,
}

impl PropFold {
    /// The extremum direction for `Min`/`Max`, or `None` for `Count`.
    pub(crate) fn extremum(self) -> Option<super::Extremum> {
        match self {
            PropFold::Min => Some(super::Extremum::Min),
            PropFold::Max => Some(super::Extremum::Max),
            PropFold::Count => None,
        }
    }
}

/// The property-read contract the executor's read boundary dispatches to.
pub trait PropStore: Send + Sync + std::fmt::Debug {
    /// Point read: the value of `kid` on `id`, visible at `ts`. `None` is
    /// a miss, not a final answer: the compact records answer every
    /// store miss (the store is additive — its worst case is the default
    /// engine's every case).
    fn point(&self, ts: u64, id: NodeId, kid: PropKeyId) -> Option<Value>;

    /// Borrowed read: runs `read` over the property view of `id` visible
    /// at `ts`, `None` when the node is not visible. The view borrows the
    /// record for the call, so nothing is cloned. The default declines.
    fn with_props(&self, _ts: u64, _id: NodeId, read: &mut dyn FnMut(Option<PropsView<'_>>)) {
        read(None);
    }

    /// Batched point read: the values of `kid` on `ids`, visible at `ts`,
    /// written position-wise into `out`.
    ///
    /// The default implementation loops [`Self::point`] into `out`.
    fn point_batch(&self, ts: u64, ids: &[NodeId], kid: PropKeyId, out: &mut [Option<Value>]) {
        relate_core::invariant_eq!(
            ids.len(),
            out.len(),
            "ids and out lengths must match for point_batch"
        );
        for (i, &id) in ids.iter().enumerate() {
            out[i] = self.point(ts, id, kid);
        }
    }

    /// Evaluates a binary comparison predicate `column op lit` on `ids` carrying
    /// property `kid` at `ts`, clearing non-matching bits in `mask`.
    ///
    /// Bit `i` in `mask` corresponds to `ids[i]`. Only active bits (already set)
    /// need to be checked. For any non-matching (or null/incomparable, following
    /// Cypher 3VL) candidate, its bit in `mask` is cleared.
    ///
    /// Returns `Some(())` if the filter was applied, or `None` if the store
    /// declines (e.g. delta overlay present, unsupported type or op, incomparable
    /// or NaN case), in which case the caller falls back to `point_batch` or
    /// scalar evaluation.
    fn filter_range(
        &self,
        _ts: u64,
        _ids: &[NodeId],
        _kid: PropKeyId,
        _op: BinaryOp,
        _lit: &Value,
        _mask: &mut [u64],
    ) -> Option<()> {
        None
    }

    /// Evaluates aggregations (`wants`: Count, Min, Max) over the subset of `ids`
    /// where `mask` has the corresponding bit set at `ts`.
    ///
    /// Returns `Some(Vec<Value>)` aligned with `wants` (one value per ask), or
    /// `None` to decline.
    fn folds_masked(
        &self,
        _ts: u64,
        _ids: &[NodeId],
        _mask: &[u64],
        _kid: PropKeyId,
        _wants: &[PropFold],
    ) -> Option<Vec<Value>> {
        None
    }

    /// Computes grouped counts `(value, count)` for distinct non-null values of `kid`
    /// over the subset of `ids` where `mask` has the corresponding bit set at `ts`.
    ///
    /// Returns `Some(Vec<(Value, u64)>)` or `None` to decline.
    fn grouped_counts_masked(
        &self,
        _ts: u64,
        _ids: &[NodeId],
        _mask: &[u64],
        _kid: PropKeyId,
    ) -> Option<Vec<(Value, u64)>> {
        None
    }

    /// Whether the store carries a column for interned key `kid`. A store
    /// that promotes only some types answers the keys it carries. Required,
    /// with no permissive default: a store that forgot to declare it would
    /// answer `point` for a key it has no column for, reporting null where
    /// the compact records hold the value.
    fn carries(&self, kid: PropKeyId) -> bool;

    /// Whether the store answers reads at `ts`; a store built from one
    /// snapshot declines every other timestamp, and the compact records
    /// answer. Required for the same reason as [`Self::carries`].
    fn serves_at(&self, ts: u64) -> bool;

    /// `=` / `IN` rows over the store's lookup structure, filtered to
    /// `labels` and capped at `cap + 1`, **ascending and deduplicated**
    /// — the shape the engine's candidate merge consumes (a two-pointer
    /// union with no duplicate guard and no closing re-sort, LABS-803),
    /// so an answer in row order or with repeats is not a slow answer
    /// but a corrupting one. `None` leaves the lookup to the index
    /// route.
    fn equality(
        &self,
        _labels: &[LabelId],
        _kid: PropKeyId,
        _values: &[Value],
        _cap: Option<usize>,
    ) -> Option<Vec<NodeId>> {
        None
    }

    /// The extremum/count folds over one column — the aggregate shapes
    /// ADR-0611's ladder recognizes. The answer aligns position-wise with
    /// `wants`, one entry per ask; `None` for the whole call — a fold
    /// that cannot be answered included — leaves the shape to the
    /// postings path and the scan.
    fn folds(
        &self,
        _labels: &[LabelId],
        _kid: PropKeyId,
        _wants: &[PropFold],
    ) -> Option<Vec<Value>> {
        None
    }

    /// One `(value, count)` pair per distinct non-null value of `kid`
    /// over the rows carrying `labels` — the shape ADR-0611's grouped
    /// rung folds into its charged table. The absent-value group is the
    /// engine's own (`null_group` reads the label's live count in the
    /// exactness window) — the store never carries it. `None` leaves the
    /// shape to the postings path and the scan.
    fn grouped_counts(&self, _labels: &[LabelId], _kid: PropKeyId) -> Option<Vec<(Value, u64)>> {
        None
    }

    /// The publication feed (ADR-0665's versioning step 1): every row a
    /// commit changed arrives here once, inside the publication's write
    /// window and BEFORE the commit's ts becomes visible to readers
    /// (`end_write` feeds the store, then stores `published_ts`) — a
    /// reader that resolves the new ts must find the delta already
    /// holding the publication, never the pre-commit columns. A store that keeps a delta overlay appends these as its
    /// versioned entries; one that serves a single immutable snapshot
    /// (the round-1/3 shape) can decline future reads instead, with an
    /// empty arm stating that choice. Required, with no permissive
    /// default, for the same reason as [`Self::carries`]: a store that
    /// forgot to declare its feed policy would silently drop every
    /// publication. `ts` is monotonic across calls; an aborted write
    /// never reaches here.
    fn on_publication(&self, ts: u64, rows: &[PublishedRow]);
}

/// One changed row a publication hands the attached store — the
/// delta-overlay feed (ADR-0665's versioning step 1): the row's committed
/// state at the publication's `ts`. `Live` carries the row's full property
/// state by interned key and its interned label ids; `Deleted` is the
/// tombstone for a row the commit removed.
#[derive(Debug, Clone, PartialEq)]
pub enum PublishedRow {
    Live {
        id: NodeId,
        labels: Vec<LabelId>,
        props: Vec<(PropKeyId, Value)>,
    },
    Deleted {
        id: NodeId,
    },
}

impl PublishedRow {
    /// The node id this published row describes.
    pub fn id(&self) -> NodeId {
        match self {
            Self::Live { id, .. } | Self::Deleted { id } => *id,
        }
    }
}

/// The seam's one point-read resolution, stated once beside the trait it
/// governs (ADR-0665 A/B): a store that carries `kid` answers first; a
/// miss — a key it does not carry, or the store's own `None` — falls to
/// the compact records. A store miss is not a final answer: the store is
/// additive, so the attached engine's worst case is the default engine's
/// every case (a broken column, a delta the base tier cannot see, or a
/// genuinely absent property all resolve through the fallback, one
/// version-chain probe). Both read boundaries — the graph's own `point`
/// and the statement-resolved overlay — resolve through this one shape,
/// so a miss can only ever mean the fallback.
impl Graph {
    pub(crate) fn point_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        id: NodeId,
        kid: PropKeyId,
    ) -> Option<Value> {
        store
            .filter(|store| store.carries(kid))
            .and_then(|store| store.point(ts, id, kid))
            .or_else(|| self.node_prop_row(id, ts, kid))
    }

    pub(crate) fn point_batch_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        kid: PropKeyId,
        out: &mut [Option<Value>],
    ) {
        relate_core::invariant_eq!(
            ids.len(),
            out.len(),
            "ids and out lengths must match for point_batch_through"
        );
        if let Some(store) = store.filter(|_| !record_serves(store, kid)) {
            store.point_batch(ts, ids, kid, out);
            if out.iter().any(Option::is_none) {
                let nodes = self.nodes.read_guard();
                for (i, &id) in ids.iter().enumerate() {
                    if out[i].is_none() {
                        out[i] = prop_row_of(&nodes, id, ts, kid);
                    }
                }
            }
        } else {
            let nodes = self.nodes.read_guard();
            let mut hint = 0;
            for (i, &id) in ids.iter().enumerate() {
                out[i] = prop_row_hinted(&nodes, id, ts, kid, &mut hint);
            }
        }
    }

    /// [`Self::point_batch_through`] for several keys of one batch: the
    /// records of `ids` that the compact records answer are opened as views
    /// once and read by every such key, so the record header is decoded
    /// once per node and not once per key. `kids[i]` is `None` for a key
    /// no record holds; `outs[i]` receives key `i`'s values.
    pub(crate) fn point_batches_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        kids: &[Option<PropKeyId>],
        outs: &mut [Vec<Option<Value>>],
        home: &mut ViewScratch,
    ) {
        relate_core::invariant_eq!(kids.len(), outs.len(), "one out buffer per key");
        relate_core::invariant!(
            outs.iter().all(|out| out.len() == ids.len()),
            "every out buffer holds one slot per id"
        );
        let record_read =
            |kid: &Option<PropKeyId>| kid.is_some_and(|kid| record_serves(store, kid));
        if kids.iter().filter(|kid| record_read(kid)).count() < 2 {
            for (kid, out) in kids.iter().zip(outs.iter_mut()) {
                match kid {
                    Some(kid) => self.point_batch_through(store, ts, ids, *kid, out),
                    None => out.fill(None),
                }
            }
            return;
        }
        let nodes = self.nodes.read_guard();
        let views = BatchViews::open(home, &nodes, ids, ts);
        for (kid, out) in kids.iter().zip(outs.iter_mut()) {
            match kid {
                Some(kid) if record_serves(store, *kid) => {
                    let mut hint = 0;
                    for (row, slot) in out.iter_mut().enumerate() {
                        *slot = views.get_owned(row, *kid, &mut hint);
                    }
                }
                // The store carries this key: its answer first, the records
                // (already open as views) for the rows it misses. Never a
                // second `nodes` guard — the lock is not re-entrant.
                Some(kid) => {
                    if let Some(store) = store {
                        store.point_batch(ts, ids, *kid, out);
                    }
                    let mut hint = 0;
                    for (row, slot) in out.iter_mut().enumerate() {
                        if slot.is_none() {
                            *slot = views.get_owned(row, *kid, &mut hint);
                        }
                    }
                }
                None => out.fill(None),
            }
        }
    }

    /// The values of `kid` on `ids` at `ts` as one typed column, read
    /// straight from the compact records. `None` when the attached store
    /// carries `kid` (its values are not in the records).
    pub(crate) fn gather_through<T: Fixed>(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        kid: PropKeyId,
    ) -> Option<Gathered<T>> {
        if !record_serves(store, kid) {
            return None;
        }
        let nodes = self.nodes.read_guard();
        Some(gather(slots_of(&nodes, ids, ts, kid)))
    }

    /// The values of `kid` on `ids` at `ts` as string blocks of
    /// [`STR_BLOCK`] rows borrowed from the compact records: `read(base,
    /// block)` runs for each, `base` the index of the block's first row,
    /// while the read guard is held. `None` when the attached store carries
    /// `kid`.
    pub(crate) fn visit_str_blocks_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        kid: PropKeyId,
        mut read: impl FnMut(usize, &StrBlock<'_>),
    ) -> Option<()> {
        if !record_serves(store, kid) {
            return None;
        }
        let nodes = self.nodes.read_guard();
        let mut block = StrBlock::new();
        for (n, chunk) in ids.chunks(STR_BLOCK).enumerate() {
            block.fill(slots_of(&nodes, chunk, ts, kid));
            read(n * STR_BLOCK, &block);
        }
        Some(())
    }

    /// Call `visit(row, slot)` for every row of `ids` with the undecoded
    /// value of `kid` at `ts`, allocating nothing per row. `None` when the
    /// attached store carries `kid`.
    pub(crate) fn visit_slots_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        kid: PropKeyId,
        mut visit: impl FnMut(usize, Slot<'_>),
    ) -> Option<()> {
        if !record_serves(store, kid) {
            return None;
        }
        let nodes = self.nodes.read_guard();
        for (row, slot) in slots_of(&nodes, ids, ts, kid).enumerate() {
            visit(row, slot);
        }
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn filter_range_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        kid: PropKeyId,
        op: BinaryOp,
        lit: &Value,
        mask: &mut [u64],
    ) -> Option<()> {
        let store = store.filter(|s| s.carries(kid))?;
        store.filter_range(ts, ids, kid, op, lit, mask)
    }

    #[allow(dead_code)]
    pub(crate) fn folds_masked_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        mask: &[u64],
        kid: PropKeyId,
        wants: &[PropFold],
    ) -> Option<Vec<Value>> {
        let store = store.filter(|s| s.carries(kid))?;
        let served = store.folds_masked(ts, ids, mask, kid, wants)?;
        (served.len() == wants.len()).then_some(served)
    }

    /// True when every node active in `mask` carries a non-null value for `kid`
    /// at `ts`. Uses the attached columnar `PropStore` when it carries `kid`,
    /// otherwise checks compact live records under a single `nodes.read_guard()`.
    pub(crate) fn all_masked_prop_non_null_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        mask: &crate::eval::bytecode::SelectionMask,
        kid: PropKeyId,
    ) -> bool {
        let active = mask.count_ones(ids.len());
        if active == 0 {
            return true;
        }
        if let Some(vals) =
            self.folds_masked_through(store, ts, ids, mask.as_slice(), kid, &[PropFold::Count])
        {
            if let Some(Value::Int(n)) = vals.first() {
                return usize::try_from(*n).ok() == Some(active);
            }
        }
        let nodes = self.nodes.read_guard();
        mask.iter_set(ids.len()).all(|idx| {
            prop_row_of(&nodes, ids[idx], ts, kid).is_some_and(|v| !matches!(v, Value::Null))
        })
    }

    #[allow(dead_code)]
    pub(crate) fn grouped_counts_masked_through(
        &self,
        store: Option<&dyn PropStore>,
        ts: u64,
        ids: &[NodeId],
        mask: &[u64],
        kid: PropKeyId,
    ) -> Option<Vec<(Value, u64)>> {
        let store = store.filter(|s| s.carries(kid))?;
        store.grouped_counts_masked(ts, ids, mask, kid)
    }
}

/// The default store: the compact live records in the MVCC version chains.
impl PropStore for Graph {
    fn point(&self, ts: u64, id: NodeId, kid: PropKeyId) -> Option<Value> {
        self.point_through(
            self.serving_store(ts).map(|store| store.as_ref()),
            ts,
            id,
            kid,
        )
    }

    fn with_props(&self, ts: u64, id: NodeId, read: &mut dyn FnMut(Option<PropsView<'_>>)) {
        let nodes = self.nodes.read_guard();
        let view = nodes
            .get(&id)
            .and_then(|vers| visible_version(vers, ts))
            .map(|v| v.live.props.view());
        read(view);
    }

    fn point_batch(&self, ts: u64, ids: &[NodeId], kid: PropKeyId, out: &mut [Option<Value>]) {
        self.point_batch_through(
            self.serving_store(ts).map(|store| store.as_ref()),
            ts,
            ids,
            kid,
            out,
        );
    }

    fn filter_range(
        &self,
        ts: u64,
        ids: &[NodeId],
        kid: PropKeyId,
        op: BinaryOp,
        lit: &Value,
        mask: &mut [u64],
    ) -> Option<()> {
        self.filter_range_through(
            self.serving_store(ts).map(|store| store.as_ref()),
            ts,
            ids,
            kid,
            op,
            lit,
            mask,
        )
    }

    fn folds_masked(
        &self,
        ts: u64,
        ids: &[NodeId],
        mask: &[u64],
        kid: PropKeyId,
        wants: &[PropFold],
    ) -> Option<Vec<Value>> {
        self.folds_masked_through(
            self.serving_store(ts).map(|store| store.as_ref()),
            ts,
            ids,
            mask,
            kid,
            wants,
        )
    }

    fn grouped_counts_masked(
        &self,
        ts: u64,
        ids: &[NodeId],
        mask: &[u64],
        kid: PropKeyId,
    ) -> Option<Vec<(Value, u64)>> {
        self.grouped_counts_masked_through(
            self.serving_store(ts).map(|store| store.as_ref()),
            ts,
            ids,
            mask,
            kid,
        )
    }

    // The compact records carry every interned key and answer every
    // timestamp (visibility is resolved in `point`).
    fn carries(&self, _kid: PropKeyId) -> bool {
        true
    }

    fn serves_at(&self, _ts: u64) -> bool {
        true
    }

    // The compact records ARE the live store: a publication changes them
    // directly, so there is nothing to feed a second representation.
    fn on_publication(&self, _ts: u64, _rows: &[PublishedRow]) {}
}

/// The attached experimental store's whole state (ADR-0665 A/B) — the
/// shared cell, the publication feed's pending rows, and the
/// write-lifecycle hooks that keep them — one bundle beside its contract
/// in this module, so the graph's central state file carries one field.
#[derive(Debug, Default)]
pub(crate) struct AttachedStore {
    /// The installed store; empty until [`Self::attach`] publishes one.
    cell: OnceLock<Arc<dyn PropStore>>,
    /// Rows a write window marked for the store's publication feed
    /// (ADR-0665 versioning step 1) — taken and handed to the store at
    /// the commit's publication close, cleared on abort. Beside the
    /// checkpoint's own dirty sets, not part of them: the checkpoint's
    /// take-and-clear must never starve the feed.
    pending: std::sync::Mutex<std::collections::HashSet<NodeId>>,
}

impl AttachedStore {
    /// Install a store: first attach wins, a second call leaves the
    /// published store untouched, drops the argument, and returns
    /// `false`. The graph must be quiescent — the store is built from
    /// its state at attach time.
    pub(crate) fn attach(&self, store: Arc<dyn PropStore>) -> bool {
        self.cell.set(store).is_ok()
    }

    /// The installed store, if any.
    pub(crate) fn get(&self) -> Option<&Arc<dyn PropStore>> {
        self.cell.get()
    }

    /// Mark `id` for the publication feed — gated on a store being
    /// attached, so the default write path pays one acquire load, not a
    /// second mutex for a set nobody drains.
    pub(crate) fn mark_dirty(&self, id: NodeId) {
        if self.cell.get().is_some() {
            self.pending.lock().unwrap().insert(id);
        }
    }

    /// The write window's marked rows, taken: the commit's publication
    /// close materializes and hands them to the store.
    pub(crate) fn take_pending(&self) -> Vec<NodeId> {
        std::mem::take(&mut *self.pending.lock().unwrap())
            .into_iter()
            .collect()
    }

    /// An aborted write never reaches the feed.
    pub(crate) fn clear(&self) {
        self.pending.lock().unwrap().clear();
    }
}

/// Whether a candidate resolution consults the attached store: the
/// ordinary path consults ([`StoreConsult::Consult`]); the equality
/// serve's per-value fallback rides [`StoreConsult::Bypass`] because its
/// one whole-list consult already asked and was declined — a typed
/// policy, not a caller's bare bool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::graph) enum StoreConsult {
    Consult,
    Bypass,
}

/// The store answer's acceptance protocol: the engine's candidate
/// merge is a two-pointer union over ascending, deduplicated sides,
/// so an out-of-crate answer that is unsorted or repeats ids would
/// silently corrupt the merge — decline to the index route.
fn store_answer(ids: Vec<NodeId>) -> Option<Vec<NodeId>> {
    let ascending_dedup = ids.windows(2).all(|pair| pair[0] < pair[1]);
    ascending_dedup.then_some(ids)
}

impl Graph {
    /// Install an experimental property store (ADR-0665 A/B): point reads
    /// and the equality/aggregate lookups then route to it.
    #[doc(hidden)]
    pub fn attach_prop_store(&self, store: Arc<dyn PropStore>) -> bool {
        self.attached_store.attach(store)
    }

    /// The interned id of `name`, if a property or label of that name has
    /// been interned. The A/B harnesses map their name-keyed lookups through
    /// this boundary.
    #[doc(hidden)]
    pub fn interned_id(&self, name: &str) -> Option<PropKeyId> {
        self.interner.key_id(name)
    }

    /// Whether a store is attached — the CLI's experimental store-info note
    /// reads this without reaching the store.
    #[doc(hidden)]
    pub fn has_attached_prop_store(&self) -> bool {
        self.attached_prop_store().is_some()
    }

    /// The store attached to this graph, if any.
    pub(crate) fn attached_prop_store(&self) -> Option<&Arc<dyn PropStore>> {
        self.attached_store.get()
    }

    /// The attached store when it answers reads at `ts` — the one
    /// attached-store gate every read shape consults.
    pub(crate) fn serving_store(&self, ts: u64) -> Option<&Arc<dyn PropStore>> {
        self.attached_prop_store()
            .filter(|store| store.serves_at(ts))
    }

    /// Whether the attached property store preempts a cold lazy pair: when
    /// store consultation is permitted, the pair has not been built yet, and
    /// an attached store is actively serving at `ts`.
    pub(in crate::graph) fn store_preempts_cold_pair(
        &self,
        consult: StoreConsult,
        pair: (LabelId, PropKeyId),
        ts: u64,
    ) -> bool {
        consult == StoreConsult::Consult
            && !self.prop_pair_built(pair)
            && self.serving_store(ts).is_some()
    }

    /// [`Self::serving_store`] as an owned handle — the per-statement
    /// resolution's one-time call (ADR-0665 A/B): a statement's read guard
    /// pins the publication epoch, so this answer cannot move while the
    /// statement runs (ADR-0508's placement argument), and every read
    /// below the overlay dispatches through the one handle instead of
    /// re-resolving per read.
    pub(crate) fn serving_store_handle(&self, ts: u64) -> Option<Arc<dyn PropStore>> {
        self.serving_store(ts).cloned()
    }

    /// The compact records' own point read — the default arm of
    /// [`PropStore::point`] and the per-statement resolution's fallback
    /// when the resolved store declines a key.
    pub(crate) fn node_prop_row(&self, id: NodeId, ts: u64, kid: PropKeyId) -> Option<Value> {
        let nodes = self.nodes.read_guard();
        prop_row_of(&nodes, id, ts, kid)
    }

    /// [`Value::eq_non_null`] of the value of `kid` on `id` at `ts` against
    /// `want`, read in place from the compact record: a missing node or key
    /// is `false`. `None` when the attached store carries `kid` (its values
    /// are not in the records), so the caller reads through the store.
    pub(crate) fn node_prop_eq_row(
        &self,
        store: Option<&dyn PropStore>,
        id: NodeId,
        ts: u64,
        kid: PropKeyId,
        want: &Value,
    ) -> Option<bool> {
        if !record_serves(store, kid) {
            return None;
        }
        let nodes = self.nodes.read_guard();
        let mut hint = 0;
        let slot = slot_of(&nodes, id, ts, kid, &mut hint);
        Some(!slot.is_null() && slot.value().eq_non_null(want))
    }

    /// The store's `=` / `IN` arm for the executor's equality serves. `cap`
    /// is the capped serve's stop (`cap + 1`); `None` answers in full. `None`
    /// leaves the lookup to the index route.
    pub(crate) fn prop_store_equality(
        &self,
        labels: &[impl AsRef<str>],
        key: &str,
        values: &[Value],
        ts: u64,
        cap: Option<usize>,
    ) -> Option<Vec<NodeId>> {
        let store = self.serving_store(ts)?;
        let (kid, lids) = self.resolved_serving(store, labels, key)?;
        let ids = store.equality(&lids, kid, values, cap)?;
        store_answer(ids)
    }

    /// The store's aggregate arm for ADR-0611's ladder — the folds rung.
    /// Serves behind the declared postings (the caller checks), gated by
    /// the same attach/snapshot/carry rules as the set arms; `None`
    /// leaves the shape to the postings path and the scan.
    pub(crate) fn prop_store_folds(
        &self,
        labels: &[String],
        key: &str,
        wants: &[PropFold],
        ts: u64,
    ) -> Option<Vec<Value>> {
        let store = self.serving_store(ts)?;
        let (kid, lids) = self.resolved_serving(store, labels, key)?;
        // The store answer's ONE acceptance protocol, owned at the seam:
        // the answer aligns position-wise with `wants`, one entry per
        // ask — a store answering any other length is broken and the
        // whole arm declines to the postings path, never a partial row
        // (the ladder's rungs consume validated answers only; the
        // grouped arm's twin guard is `null_group`'s checked
        // subtraction, which declines a broken count the same way).
        let served = store.folds(&lids, kid, wants)?;
        (served.len() == wants.len()).then_some(served)
    }

    /// The store's aggregate arm for ADR-0611's ladder — the grouped
    /// rung's feed. Same gates; `None` leaves it to the postings path.
    pub(crate) fn prop_store_grouped_counts(
        &self,
        labels: &[String],
        key: &str,
        ts: u64,
    ) -> Option<Vec<(Value, u64)>> {
        let store = self.serving_store(ts)?;
        let (kid, lids) = self.resolved_serving(store, labels, key)?;
        store.grouped_counts(&lids, kid)
    }

    /// Hand the attached store the rows this commit changed — the
    /// delta-overlay feed (ADR-0665's versioning step 1). Runs inside the
    /// publication close, after `commit_ts` advanced and before the write
    /// window ends: every pending row's committed state materializes once
    /// (labels by id, properties by id from the compact record), the
    /// tombstone for a row the commit removed. A store with a delta
    /// overlay appends these as its versioned entries; the round-1/3
    /// single-snapshot stores ignore them with an empty arm. Aborted
    /// writes never reach here — `abort_write` clears the pending set
    /// without publishing.
    pub(in crate::graph) fn publish_to_prop_store(&self, ts: u64) {
        let ids = self.attached_store.take_pending();
        let Some(store) = self.attached_prop_store() else {
            // Nothing is attached: the pending set drained above, so a
            // later attach never receives a stale backlog.
            return;
        };
        if ids.is_empty() {
            return;
        }
        let mut rows = Vec::with_capacity(ids.len());
        for id in ids {
            let vers = self.nodes.get(&id);
            match vers.as_ref().and_then(|vers| visible_version(vers, ts)) {
                Some(v) => rows.push(PublishedRow::Live {
                    id,
                    labels: v.live.label_ids(&self.interner).to_vec(),
                    props: v
                        .live
                        .props
                        .iter()
                        .map(|(kid, value)| (kid, value.to_owned()))
                        .collect(),
                }),
                None => rows.push(PublishedRow::Deleted { id }),
            }
        }
        store.on_publication(ts, &rows);
    }

    /// The one carry/label gate every key-shaped store arm consults: the
    /// interned id of `key` the store carries, and the interned label ids.
    /// `None` — the key or a label was never interned, or the store carries
    /// no column for the key — leaves the read to the index route, the
    /// postings path and the scan.
    fn resolved_serving(
        &self,
        store: &Arc<dyn PropStore>,
        labels: &[impl AsRef<str>],
        key: &str,
    ) -> Option<(PropKeyId, Vec<LabelId>)> {
        // A key no node carries, or one whose values the store does not
        // promote, falls through: a promoted column answers every value.
        let kid = self.interned_id(key)?;
        if !store.carries(kid) {
            return None;
        }
        let lids = self.intern_labels(labels)?;
        Some((kid, lids))
    }
}
