//! Checkpoint-facing graph API: restoring checkpoint rows into a graph
//! being loaded, and the payload sizes and dirty ids a checkpoint reads.

use relate_engine_api::CheckpointDirty;
use relate_model::EntityKind;

use super::id_vec::IdVec;
use super::property_counts::KindCounts;
use super::*;
use crate::store::NameCache;

/// Every checkpoint row is restored as a version born at ts 1.
const RESTORED_XMIN: u64 = 1;

/// Install a slice's checkpoint rows as each id's only version, inline,
/// under one store lock. Before any write a slot holds at most an earlier
/// row for the same id — overlapping legacy parts (ADR-0183) can hold an id
/// twice — and the later row replaces it rather than stacking a second
/// live version a delete would leave visible. One lock for the slice, not
/// one per row: concurrent load workers would otherwise convoy on the
/// store's lock and land slower than the serial load. The slice's rows are
/// admitted whole before the first write: a slice with a committed write in
/// it refuses without restoring a single row.
///
/// `note_surviving` sees each row that survives the slice (the later row when
/// a slice holds an id twice). `replaced` sees each earlier row a slot held,
/// before it is replaced (ADR-0864's counts take its values out again) - once
/// per id, however many rows of that id the slice holds.
fn restore_slice<Live>(
    map: &IdVec<Chain<Live>>,
    rows: Vec<(i64, Live)>,
    mut note_surviving: impl FnMut(&Live),
    mut replaced: impl FnMut(&Live),
) -> Result<()> {
    let strictly_ascending = rows.windows(2).all(|w| w[0].0 < w[1].0);
    if strictly_ascending {
        for (_, live) in &rows {
            note_surviving(live);
        }
        return map.install_batch(
            rows,
            |_id, previous| match previous {
                None => Ok(()),
                Some(Chain::Inline { live, .. }) => {
                    replaced(live);
                    Ok(())
                }
                Some(Chain::Spilled(_)) => Err(relate_core::Error::storage(
                    "checkpoint restore into a graph with committed writes",
                )),
            },
            |live| Chain::inline(RESTORED_XMIN, live),
        );
    }

    for live in surviving_rows(&rows) {
        note_surviving(live);
    }
    let mut reported = HashSet::new();
    map.install_batch(
        rows,
        |id, previous| match previous {
            None => Ok(()),
            Some(Chain::Inline { live, .. }) => {
                if reported.insert(id) {
                    replaced(live);
                }
                Ok(())
            }
            Some(Chain::Spilled(_)) => Err(relate_core::Error::storage(
                "checkpoint restore into a graph with committed writes",
            )),
        },
        |live| Chain::inline(RESTORED_XMIN, live),
    )
}

/// The rows of a slice that survive it: an id held twice in one slice keeps
/// its later row (the same rule `restore_slice` installs by), so only that
/// row is counted.
fn surviving_rows<Live>(rows: &[(i64, Live)]) -> impl Iterator<Item = &Live> {
    let mut seen = HashSet::new();
    rows.iter()
        .rev()
        .filter(move |(id, _)| seen.insert(*id))
        .map(|(_, live)| live)
}

/// Checkpoint payload of `id`'s version visible at `ts`, measured by
/// `bytes`; `None` when no version is visible.
fn visible_checkpoint_bytes<Live>(
    map: &IdVec<Chain<Live>>,
    id: i64,
    ts: u64,
    bytes: impl FnOnce(&Live) -> Result<u64>,
) -> Result<Option<u64>> {
    let Some(vers) = map.get(&id) else {
        return Ok(None);
    };
    visible_version(&vers, ts)
        .map(|v| bytes(v.live))
        .transpose()
}

impl Graph {
    /// Node ids changed since the previous take (ADR-0022).
    pub fn dirty_node_ids(&self) -> HashSet<NodeId> {
        self.dirty_nodes.lock().unwrap().clone()
    }

    /// Relationship ids changed since the previous take.
    pub fn dirty_rel_ids(&self) -> HashSet<RelId> {
        self.dirty_rels.lock().unwrap().clone()
    }

    /// Take the ids changed since the previous take and clear them. One
    /// swap per set, so a commit that lands right after re-marks its ids
    /// instead of having its mark cleared by this checkpoint.
    pub fn take_checkpoint_dirty(&self) -> CheckpointDirty {
        CheckpointDirty {
            nodes: std::mem::take(&mut *self.dirty_nodes.lock().unwrap()),
            rels: std::mem::take(&mut *self.dirty_rels.lock().unwrap()),
        }
    }

    /// Hand a failed dump's marks back: a dump that did not publish must
    /// leave the next checkpoint covering the same ids.
    pub fn merge_checkpoint_dirty(&self, dirty: &CheckpointDirty) {
        self.dirty_nodes
            .lock()
            .unwrap()
            .extend(dirty.nodes.iter().copied());
        self.dirty_rels
            .lock()
            .unwrap()
            .extend(dirty.rels.iter().copied());
    }

    /// Clear incremental-checkpoint dirty marks (used on non-durable
    /// recycle-only checkpoints that have no published snapshot to update).
    pub fn clear_dirty_ids(&self) {
        self.dirty_nodes.lock().unwrap().clear();
        self.dirty_rels.lock().unwrap().clear();
    }

    /// Variable checkpoint payload of the node visible at `ts`: label bytes
    /// plus tagged property JSON. The Parquet codec adds its Int64 column
    /// width. Borrows compact properties; does not build the property map.
    pub fn node_checkpoint_bytes(&self, id: NodeId, ts: u64) -> Result<Option<u64>> {
        visible_checkpoint_bytes(&self.nodes, id, ts, |live| {
            live.checkpoint_bytes(&self.interner)
        })
    }

    /// Variable checkpoint payload of the relationship visible at `ts`:
    /// type-name bytes plus tagged property JSON. The Parquet codec adds
    /// its Int64 column width.
    pub fn rel_checkpoint_bytes(&self, id: RelId, ts: u64) -> Result<Option<u64>> {
        visible_checkpoint_bytes(&self.rels, id, ts, |live| {
            live.checkpoint_bytes(&self.interner)
        })
    }

    /// Restore a node from a checkpoint (visible at commit_ts). Loading an
    /// id again replaces its row; the later row wins. Only valid in the
    /// graph's restore phase, before any write and before
    /// `Graph::finish_restore` closes it: either is `Error::Storage`. The
    /// label index is built by `Graph::finish_restore` after the load.
    pub fn load_checkpoint_node(&self, node: Node) -> Result<()> {
        self.load_checkpoint_nodes(&[node])
    }

    /// Restore a relationship from a checkpoint. Loading an id again
    /// replaces its row, endpoints and type included; the later row wins.
    /// Only valid in the graph's restore phase, before any write and before
    /// `Graph::finish_restore` closes it: either is `Error::Storage`.
    /// Adjacency is built from the restored rows by `Graph::finish_restore`
    /// after the load.
    pub fn load_checkpoint_rel(&self, rel: Relationship) -> Result<()> {
        self.load_checkpoint_rels(&[rel])
    }

    /// Install a slice of checkpoint nodes — one decoded batch, a
    /// window-disjoint run of ids from one part. The installer validates
    /// every row id in the slice, so a caller does not repeat the check;
    /// the next-id bump, the catalog update and the store lock are one per
    /// slice instead of one per row, so concurrent load workers install
    /// without contending on a per-row lock.
    pub fn load_checkpoint_nodes(&self, nodes: &[Node]) -> Result<()> {
        self.begin_restoring()?;
        let mut next = 0;
        for node in nodes {
            next = next.max(checked_persisted_id(node.id, "node")?);
            crate::props::ensure_survives_stored_form(
                format_args!("node {}", node.id),
                node.properties().iter(),
            )?;
        }
        self.next_node_id.fetch_max(next, Ordering::Relaxed);
        self.catalog
            .lock()
            .unwrap()
            .record_labels(nodes.iter().flat_map(|node| node.labels().iter().cloned()));
        self.invalidate_schema_snapshot();
        let mut names = NameCache::default();
        let rows = nodes
            .iter()
            .map(|node| {
                let live = LiveNode::from_parts_cached(
                    &self.interner,
                    &mut names,
                    node.labels(),
                    node.properties(),
                );
                (node.id, live)
            })
            .collect::<Vec<_>>();
        // ADR-0864: the slice's rows are counted as they install, less the
        // earlier rows they replace; the counts merge once the slice is in.
        let mut part = KindCounts::default();
        let mut replaced = KindCounts::default();
        restore_slice(
            &self.nodes,
            rows,
            |live| part.note_node(live),
            |old| replaced.note_node(old),
        )?;
        self.counts_loaded(EntityKind::Node, &part, &replaced);
        Ok(())
    }

    /// Relationship sibling of [`Self::load_checkpoint_nodes`]: it
    /// validates each row's id and both endpoints, and the later row wins
    /// by id, endpoints and type included.
    pub fn load_checkpoint_rels(&self, rels: &[Relationship]) -> Result<()> {
        self.begin_restoring()?;
        let mut next = 0;
        for rel in rels {
            next = next.max(checked_persisted_id(rel.id, "relationship")?);
            checked_persisted_id(rel.start, "relationship start")?;
            checked_persisted_id(rel.end, "relationship end")?;
            crate::props::ensure_survives_stored_form(
                format_args!("relationship {}", rel.id),
                rel.properties().iter(),
            )?;
        }
        self.next_rel_id.fetch_max(next, Ordering::Relaxed);
        {
            let mut catalog = self.catalog.lock().unwrap();
            for rel in rels {
                catalog.record_rel_type(rel.rel_type().to_string());
            }
        }
        self.invalidate_schema_snapshot();
        let mut names = NameCache::default();
        let rows = rels
            .iter()
            .map(|rel| {
                let live = LiveRel::from_parts_cached(
                    &self.interner,
                    &mut names,
                    rel.start,
                    rel.end,
                    rel.rel_type(),
                    rel.properties(),
                );
                (rel.id, live)
            })
            .collect::<Vec<_>>();
        let mut part = KindCounts::default();
        let mut replaced = KindCounts::default();
        restore_slice(
            &self.rels,
            rows,
            |live| part.note_rel(live),
            |old| replaced.note_rel(old),
        )?;
        self.counts_loaded(EntityKind::Relationship, &part, &replaced);
        Ok(())
    }

    /// End a checkpoint load, after its last row: close the restore phase
    /// first — "the load is over" is true from the first step of
    /// finalization, so no slice is admitted while the tail runs — then
    /// build adjacency (the build itself emits the durable shape, the
    /// chunks at or above the seal floor straight into their folded form,
    /// ADR-0608) and clear the dirty ids, which the checkpoint already
    /// holds. Called once per load. The index rebuild is deliberately NOT
    /// here: the open flow's single post-replay site runs it exactly once
    /// per open, after the graph is final (snapshot plus replayed tail) — a
    /// snapshot+tail reopen must not pay the whole-graph rebuild twice
    /// (LABS-1112).
    #[doc(hidden)]
    pub fn finish_restore(&self) {
        self.close_restoring();
        self.rebuild_adj();
        // The snapshot already holds every restored row: drop their marks and
        // pin the ID reuse floor above restored IDs so sidecar key maps cannot
        // alias a deleted pre-snapshot ID before the next checkpoint.
        self.note_checkpoint_id_floor();
        self.clear_dirty_ids();
        self.invalidate_schema_snapshot();
    }

    fn begin_restoring(&self) -> Result<()> {
        self.write_window.check_restoring()
    }

    pub(super) fn close_restoring(&self) {
        self.write_window.close_restoring();
    }
}
