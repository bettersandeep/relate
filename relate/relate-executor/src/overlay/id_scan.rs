//! Id-ordered chunk streaming over [`ExecGraph`] (ascending and descending,
//! nodes and relationships), plus exactness-window dense-span proofs for O(1)
//! `SKIP` jumps (REL8-3014).

use std::collections::HashSet;
use std::ops::ControlFlow;

use relate_core::{NodeId, RelId, Result};
use relate_names::LabelId;

use crate::graph::{CountProbe, NodeScanRange};

use super::ExecGraph;

impl ExecGraph<'_> {
    fn exact_dense_span(
        &self,
        has_overflow: bool,
        probe: CountProbe,
        span: usize,
    ) -> Option<usize> {
        if !self.sees_exact_base_stats() || has_overflow {
            return None;
        }
        let count = self
            .base
            .windowed_stats_count(|| self.sees_exact_base_stats(), probe)?;
        (u64::try_from(span).ok() == Some(count)).then_some(span)
    }

    /// Exact dense slot span `0..span` of the node store when every slot in
    /// `0..span` is guaranteed live at this snapshot with no holes, no overflow
    /// entries, and no pending scratch writes (ADR-0589 / ADR-0611 exactness
    /// window). Returns `None` whenever any hole, overflow id, pending write,
    /// or older pinned snapshot prevents an O(1) `SKIP` offset jump.
    pub(crate) fn exact_dense_node_span(&self) -> Option<usize> {
        self.exact_dense_span(
            self.base.nodes_have_overflow(),
            CountProbe::AllNodes,
            self.base.node_scan_span(),
        )
    }

    /// Relationship twin of [`Self::exact_dense_node_span`]: exact dense slot
    /// span `0..span` when every slot in `0..span` is a live relationship at
    /// this snapshot with no holes, no overflow entries, and no pending writes.
    pub(crate) fn exact_dense_rel_span(&self) -> Option<usize> {
        self.exact_dense_span(
            self.base.rels_have_overflow(),
            CountProbe::AllRels,
            self.base.rel_scan_span(),
        )
    }

    /// Exact live node count of label `lid` at this view when it reads the
    /// base's latest published state unchanged (the stats are then exact,
    /// tombstones and all); `None` for any other view. Unlike
    /// [`Self::exact_clean_label_count`] it does not require the label
    /// bucket itself to be free of stale postings.
    pub(crate) fn exact_live_label_count(&self, lid: LabelId) -> Option<usize> {
        if !self.sees_exact_base_stats() {
            return None;
        }
        let label_name = self.base.label_name(lid).to_string();
        let exact = self.base.windowed_stats_count(
            || self.sees_exact_base_stats(),
            CountProbe::Label(label_name),
        )?;
        usize::try_from(exact).ok()
    }

    /// Exact live member count of interned label `lid` when every entry in
    /// `label_index[lid]` is guaranteed live at this snapshot (no unreclaimed
    /// tombstones or relabels, no active write scratch, and exact base stats
    /// per ADR-0589 / ADR-0611 / ADR-0898). Returns `None` whenever any stale
    /// posting or scratch write prevents an O(1)/word-popcnt `SKIP` jump.
    pub(crate) fn exact_clean_label_count(&self, lid: LabelId) -> Option<usize> {
        if !self.sees_exact_base_stats() {
            return None;
        }
        let label_name = self.base.label_name(lid).to_string();
        let exact = self.base.windowed_stats_count(
            || self.sees_exact_base_stats(),
            CountProbe::Label(label_name),
        )?;
        let bucket_len = self.base.label_count_by_id(lid);
        if bucket_len != exact {
            return None;
        }
        usize::try_from(exact).ok()
    }

    /// Fill `out` with the next bounded chunk of visible node ids carrying
    /// interned label `lid` within `range` in `range.direction` `NodeId` order
    /// (for committed-snapshot [`NodeIdWalk`] under `sees_exact_base_stats`,
    /// ADR-0898).
    pub(crate) fn next_label_chunk_ordered(
        &self,
        lid: LabelId,
        cursor: &mut Option<NodeId>,
        range: crate::graph::LabelIdRange,
        chunk_size: usize,
        out: &mut Vec<NodeId>,
    ) -> Result<()> {
        self.cancel_tick()?;
        self.base.next_label_chunk_in_bounds_at(
            lid,
            cursor,
            range,
            self.pinned_ts,
            chunk_size,
            out,
        );
        Ok(())
    }

    /// Stream live node ids carrying `label` (with pre-resolved committed id
    /// `lid`) within `range` in `range.direction` order in bounded chunks of at
    /// most `chunk_size`, merging uncommitted scratch writes through the shared
    /// [`Self::stream_id_chunks_with_overlay`] driver.
    pub(crate) fn for_each_label_chunk_in_bounds(
        &self,
        lid: Option<LabelId>,
        label: &str,
        range: crate::graph::LabelIdRange,
        chunk_size: usize,
        f: impl FnMut(&[NodeId]) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        let descending = matches!(range.direction, crate::graph::Extremum::Max);
        self.stream_id_chunks_with_overlay(
            chunk_size,
            descending,
            |s, skip, created| {
                skip.extend(s.batch.deleted_nodes.iter().copied());
                skip.extend(s.batch.nodes.keys().copied());
                for (&id, node) in &s.batch.nodes {
                    if !s.batch.deleted_nodes.contains(&id)
                        && range.contains(id)
                        && node.labels().iter().any(|l| l == label)
                    {
                        created.push(id);
                    }
                }
            },
            |ts, step, on_chunk| {
                let Some(lid) = lid else {
                    return Ok(ControlFlow::Continue(()));
                };
                let mut cursor = None;
                let mut buf = Vec::with_capacity(step);
                loop {
                    self.cancel_tick()?;
                    self.base.next_label_chunk_in_bounds_at(
                        lid,
                        &mut cursor,
                        range,
                        ts,
                        step,
                        &mut buf,
                    );
                    if buf.is_empty() {
                        break;
                    }
                    if let ControlFlow::Break(res) = on_chunk(&buf) {
                        res?;
                        return Ok(ControlFlow::Break(()));
                    }
                }
                Ok(ControlFlow::Continue(()))
            },
            f,
        )
    }

    /// Stream live node ids in `range` in ascending id order in bounded chunks
    /// of at most `chunk_size`, optionally filtered to `label_id`. Neither the
    /// `IdVec` read lock nor the write-scratch `RefCell` borrow is held across
    /// `f`.
    pub(crate) fn for_each_node_chunk_in_range(
        &self,
        range: NodeScanRange,
        chunk_size: usize,
        label_id: Option<LabelId>,
        f: impl FnMut(&[NodeId]) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        self.for_each_node_chunk_in_range_ordered(range, chunk_size, label_id, false, f)
    }

    /// Stream every live node id across the full store in chunks of at most
    /// `chunk_size`, stopping early on `ControlFlow::Break(())`.
    pub(crate) fn for_each_node_chunk(
        &self,
        chunk_size: usize,
        f: impl FnMut(&[NodeId]) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        self.for_each_node_chunk_in_range(
            NodeScanRange {
                start: 0,
                end: self.base.node_scan_span(),
                include_overflow: true,
            },
            chunk_size,
            None,
            f,
        )
    }

    /// Collect visible base overflow side-map node ids in ascending or
    /// descending id order (used by [`NodeIdWalk`] under `sees_exact_base_stats`).
    pub(crate) fn collect_node_overflow_ordered(&self, descending: bool) -> Vec<NodeId> {
        self.base
            .collect_node_overflow_ordered_at(self.pinned_ts, descending)
    }

    /// Stream live node ids in `range` in ascending or descending id order.
    pub(crate) fn for_each_node_chunk_in_range_ordered(
        &self,
        range: NodeScanRange,
        chunk_size: usize,
        label_id: Option<LabelId>,
        descending: bool,
        f: impl FnMut(&[NodeId]) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        let span = self.base.node_scan_span();
        self.stream_id_chunks_with_overlay(
            chunk_size,
            descending,
            |s, skip, overlay| {
                skip.extend(s.batch.deleted_nodes.iter().copied());
                skip.extend(s.batch.nodes.keys().copied());
                let label_name = label_id.map(|lid| self.base.label_name(lid));
                for (&id, node) in &s.batch.nodes {
                    if !s.batch.deleted_nodes.contains(&id)
                        && id_in_scan_range(id, range, span)
                        && label_name.is_none_or(|name| node.labels().iter().any(|l| l == name))
                    {
                        overlay.push(id);
                    }
                }
            },
            |ts, step, on_chunk| {
                self.base.for_each_node_chunk_in_range_ordered_at(
                    range, ts, step, label_id, descending, on_chunk,
                )
            },
            f,
        )
    }

    /// Stream live relationship ids in `range` in ascending (or descending
    /// when `descending` is true) id order in bounded chunks of at most
    /// `chunk_size`, optionally filtered to `type_id`.
    pub(crate) fn for_each_rel_chunk_in_range(
        &self,
        range: NodeScanRange,
        chunk_size: usize,
        type_id: Option<relate_names::RelTypeId>,
        descending: bool,
        f: impl FnMut(&[RelId]) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        let span = self.base.rel_scan_span();
        self.stream_id_chunks_with_overlay(
            chunk_size,
            descending,
            |s, skip, overlay| {
                skip.extend(s.batch.deleted_rels.iter().copied());
                skip.extend(s.batch.rels.keys().copied());
                let type_name = type_id.map(|tid| self.base.rel_type_name(tid));
                for (&id, rel) in &s.batch.rels {
                    if !s.batch.deleted_rels.contains(&id)
                        && id_in_scan_range(id, range, span)
                        && type_name
                            .as_deref()
                            .is_none_or(|name| rel.rel_type() == name)
                    {
                        overlay.push(id);
                    }
                }
            },
            |ts, step, on_chunk| {
                self.base
                    .for_each_rel_chunk_in_range_at(range, ts, step, type_id, descending, on_chunk)
            },
            f,
        )
    }

    /// One shared overlay-merging chunk driver for ascending/descending node
    /// and relationship `IdVec` scans.
    fn stream_id_chunks_with_overlay(
        &self,
        chunk_size: usize,
        descending: bool,
        collect_scratch: impl FnOnce(&crate::WriteScratch, &mut HashSet<i64>, &mut Vec<i64>),
        run_base: impl FnOnce(
            u64,
            usize,
            &mut dyn FnMut(&[i64]) -> ControlFlow<Result<()>>,
        ) -> Result<ControlFlow<()>>,
        mut f: impl FnMut(&[i64]) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        let step = chunk_size.max(1);
        let Some(cell) = self.scratch else {
            let mut on_chunk = |chunk: &[i64]| match f(chunk) {
                Ok(ControlFlow::Continue(())) => ControlFlow::Continue(()),
                Ok(ControlFlow::Break(())) => ControlFlow::Break(Ok(())),
                Err(e) => ControlFlow::Break(Err(e)),
            };
            let _ = run_base(self.pinned_ts, step, &mut on_chunk)?;
            return Ok(());
        };

        let (ts, skip_in_dense, mut overlay_ids) = {
            let s = cell.borrow();
            let mut skip = HashSet::new();
            let mut overlay = Vec::new();
            collect_scratch(&s, &mut skip, &mut overlay);
            (s.snapshot_ts(), skip, overlay)
        };
        if descending {
            overlay_ids.sort_unstable_by(|a, b| b.cmp(a));
        } else {
            overlay_ids.sort_unstable();
        }
        overlay_ids.dedup();

        let emit_overlay =
            |f: &mut dyn FnMut(&[i64]) -> Result<ControlFlow<()>>| -> Result<ControlFlow<()>> {
                for slice in overlay_ids.chunks(step) {
                    self.cancel_tick()?;
                    if f(slice)?.is_break() {
                        return Ok(ControlFlow::Break(()));
                    }
                }
                Ok(ControlFlow::Continue(()))
            };

        if descending && emit_overlay(&mut f)?.is_break() {
            return Ok(());
        }

        let mut buf = Vec::with_capacity(step);
        let mut on_chunk = |chunk: &[i64]| {
            if let Err(e) = self.cancel_tick() {
                return ControlFlow::Break(Err(e));
            }
            buf.clear();
            buf.extend_from_slice(chunk);
            if !skip_in_dense.is_empty() {
                buf.retain(|id| !skip_in_dense.contains(id));
            }
            if buf.is_empty() {
                return ControlFlow::Continue(());
            }
            match f(&buf) {
                Ok(ControlFlow::Continue(())) => ControlFlow::Continue(()),
                Ok(ControlFlow::Break(())) => ControlFlow::Break(Ok(())),
                Err(e) => ControlFlow::Break(Err(e)),
            }
        };
        if run_base(ts, step, &mut on_chunk)?.is_break() {
            return Ok(());
        }

        if !descending {
            let _ = emit_overlay(&mut f)?;
        }
        Ok(())
    }
}

/// Whether a scratch-overlay entity `id` belongs to `range`: dense-slot ids
/// (`0..span`) belong to the partition covering their slot so bounded range
/// scans never drop entities updated in the current write batch; overflow and
/// newly created ids belong to the `include_overflow` partition.
fn id_in_scan_range(id: i64, range: NodeScanRange, span: usize) -> bool {
    match usize::try_from(id) {
        Ok(idx) if idx < span => idx >= range.start && idx < range.end,
        _ => range.include_overflow,
    }
}
