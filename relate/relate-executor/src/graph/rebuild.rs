//! The wholesale rebuild — one home for the family ADR-0387 Decision 1
//! spreads across the graph module: the orchestration
//! ([`Graph::rebuild_adj`]), the one materialized row buffer it feeds
//! every consumer, and the folds' shared label cache. The consumers
//! stay in their family files — `adjacency.rs` installs,
//! `degree_stats.rs` and `count_state.rs` fold — and the sharding they
//! all share sits in its own leaf, `shard.rs`.
//!
//! [`Graph::rebuild_adj`] computes the start-keyed partition once and
//! hands it to every start-keyed consumer (the start-side build, both
//! folds); the end-side build keys on the other endpoint and partitions
//! inside `adjacency::adj_build`. Each temporary buffer is charged to the
//! open's transient tracker for exactly as long as it lives: the label
//! cache is built only after the adjacency build has returned, so it
//! never coexists with the end partition or the build's shard parts, and
//! everything is dropped before the closing `recompute_used`.

use std::collections::HashMap;

use relate_core::{record_transient_lease, NodeId, RelId};
use relate_names::{LabelId, LabelSetId, RelTypeId};

use super::adjacency::adj_build;
#[cfg(test)]
use super::build_counter::BuildCounter;
use super::shard::shard_rows;
use super::{live_version, Graph};
use crate::store::Interner;

/// One live rel row of a wholesale adjacency build - the seam
/// `rebuild_adj` materializes once and hands to `adjacency::adj_build`
/// and `rebuild_count_stats`. Named fields rather than a positional
/// tuple: `start` and `end` share a type, so a swapped pair would compile
/// and only the adjacency tests would catch it.
pub(in crate::graph) struct RelRow {
    pub(in crate::graph) id: RelId,
    pub(in crate::graph) start: NodeId,
    pub(in crate::graph) type_id: RelTypeId,
    pub(in crate::graph) end: NodeId,
    pub(in crate::graph) ts: Option<i64>,
}

/// Shared label cache backed by a dense `Vec<LabelSetId>` (4 bytes per node
/// for dense IDs) plus a small overflow map for non-dense IDs or sparse
/// incremental callers (`apply_incident_pair_counts`).
#[derive(Default)]
pub(in crate::graph) struct LabelCache {
    dense: Vec<LabelSetId>,
    overflow: HashMap<NodeId, LabelSetId>,
}

/// The one label-cache fill the admission estimate's mutable label map rides:
/// `node`'s live labels read once into `map`, then the entry borrowed so an
/// `AddLabels` step can extend it and the pair phase reads the extended set.
pub(in crate::graph) fn fill_labels<'m>(
    map: &'m mut HashMap<NodeId, Vec<LabelId>>,
    graph: &Graph,
    node: NodeId,
) -> &'m mut Vec<LabelId> {
    map.entry(node)
        .or_insert_with(|| graph.live_label_ids(node))
}

impl LabelCache {
    /// Read `node`'s live label-set id into the cache once (used by sparse
    /// incremental callers whose `dense` table is empty).
    pub(in crate::graph) fn ensure(&mut self, graph: &Graph, node: NodeId) {
        if let Ok(idx) = usize::try_from(node) {
            if idx < self.dense.len() {
                return;
            }
        }
        self.overflow
            .entry(node)
            .or_insert_with(|| graph.live_label_set_id(node));
    }

    /// Resolve `node`'s cached label ids through `interner` without allocation.
    pub(in crate::graph) fn get<'a>(&self, interner: &'a Interner, node: NodeId) -> &'a [LabelId] {
        let set_id = match usize::try_from(node) {
            Ok(idx) if idx < self.dense.len() => self.dense[idx],
            _ => self
                .overflow
                .get(&node)
                .copied()
                .unwrap_or(LabelSetId::from_raw(0)),
        };
        interner.label_set_ids(set_id)
    }

    /// The bytes the cache holds: its dense `LabelSetId` table and overflow slots.
    pub(in crate::graph) fn bytes(&self) -> u64 {
        let dense_bytes = self.dense.capacity() * std::mem::size_of::<LabelSetId>();
        let overflow_bytes = self.overflow.capacity() * std::mem::size_of::<(NodeId, LabelSetId)>();
        (dense_bytes + overflow_bytes) as u64
    }
}

#[cfg(test)]
thread_local! {
    /// Whole-graph adjacency builds (`rebuild_adj`) on this thread.
    static ADJ_BUILDS: BuildCounter = const { BuildCounter::new() };
}

/// Take this thread's whole-graph adjacency-build count, resetting it.
#[cfg(test)]
pub(super) fn take_adj_builds() -> u64 {
    ADJ_BUILDS.with(BuildCounter::take)
}

impl Graph {
    /// Derive adjacency from each relationship's live version. Each map is
    /// built group-and-sort - one sort per (node, type) run instead of a
    /// binary-search insert per hop - and a node's type chunks follow their
    /// first rel id, as an id-ordered load leaves them, not the map's hash
    /// order: `TypedAdj::from_runs` derives that order from each run's
    /// hops. The rebuild's other halves live behind their family seams:
    /// the (label, rel-type) histograms and two-hop table in
    /// [`Graph::rebuild_degree_stats`], the count bundle's rel-side and
    /// node fields in [`Graph::rebuild_count_stats`].
    pub(super) fn rebuild_adj(&self) {
        self.rebuild_adj_inner(true);
    }

    /// Wholesale adjacency + stats rebuild. `recompute_used` is `false` only
    /// when the caller immediately runs [`Graph::rebuild_indexes`] (such as
    /// `abort_write_at`) so the full-graph byte walk runs once instead of twice.
    pub(super) fn rebuild_adj_inner(&self, recompute_used: bool) {
        #[cfg(test)]
        ADJ_BUILDS.with(BuildCounter::bump);
        let rows = self.materialize_rel_rows();
        let rows_lease =
            record_transient_lease((rows.capacity() * std::mem::size_of::<RelRow>()) as u64);
        // The one start-keyed partition: every row of a node lands in one
        // shard, so the start-side build and the count fold read whole nodes
        // and their outputs merge without coordination.
        let mut start_shards = shard_rows(&rows, |row| row.start);
        let start_lease = start_shards.lease();
        adj_build(self, &rows, &mut start_shards);
        // Only now, with the end partition and the build's buffers gone,
        // does the count fold's dense label cache come into being.
        let labels = self.endpoint_labels(&rows);
        let labels_lease = record_transient_lease(labels.bytes());
        self.rebuild_degree_stats();
        self.rebuild_count_stats(&rows, &labels, &mut start_shards);
        drop((labels, labels_lease));
        drop((start_shards, start_lease));
        drop((rows, rows_lease));
        if recompute_used {
            // The wholesale rebuild replaces the histogram and count maps:
            // recompute incremental `used_bytes` so it tracks the new entries.
            self.recompute_used();
        }
    }

    /// The rebuild's one materialization of the live rel rows - the seam
    /// `adj_build` and `rebuild_count_stats` consume, so they read one pass
    /// over the rel store rather than two.
    pub(super) fn materialize_rel_rows(&self) -> Vec<RelRow> {
        // Count the live rows first so the buffer is allocated once, at its
        // final size, instead of doubling past it.
        let mut live_rows = 0;
        self.rels
            .for_each(|_, vers| live_rows += usize::from(live_version(vers).is_some()));
        let mut rows: Vec<RelRow> = Vec::with_capacity(live_rows);
        self.rels.for_each(|id, vers| {
            let Some(ver) = live_version(vers) else {
                return;
            };
            let live = &ver.live;
            let ts = live.props.ts(&self.interner);
            rows.push(RelRow {
                id,
                start: live.start,
                type_id: live.type_id,
                end: live.end,
                ts,
            });
        });
        rows
    }

    /// Compact dense `node_id -> LabelSetId` table for the count fold:
    /// 4 bytes per dense node slot, filled in one pass over `self.nodes`
    /// with zero per-node `Vec<LabelId>` allocations.
    pub(super) fn endpoint_labels(&self, rows: &[RelRow]) -> LabelCache {
        if rows.is_empty() {
            return LabelCache::default();
        }
        let span = self.nodes.span();
        let mut dense = vec![LabelSetId::from_raw(0); span];
        let mut overflow = HashMap::new();
        self.nodes.for_each_dense(0..span, |id, vers| {
            if let Some(v) = live_version(vers) {
                dense[id as usize] = v.live.labels;
            }
        });
        self.nodes.for_each_overflow(|id, vers| {
            if let Some(v) = live_version(vers) {
                overflow.insert(id, v.live.labels);
            }
        });
        LabelCache { dense, overflow }
    }
}
