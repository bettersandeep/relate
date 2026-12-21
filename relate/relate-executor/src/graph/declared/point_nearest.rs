//! Exact nearest-neighbour walk over the POINT index's R*-tree: a
//! best-first queue with a lower bound per branch and the engine's own
//! distance per leaf (REL8-3564). It serves only finite Cartesian-2D
//! origins and declines to the ordinary scan otherwise.
//!
//! Staleness model: the tree is maintained by the pair's dirty drain, which
//! runs before every walk, so it holds each live node's live position.
//! The only entries it can hold wrongly are those of nodes that died without
//! dirty-marking the pair (a delete, a label or property removal); the walk
//! revalidates every leaf it returns against the snapshot and walks again
//! without any leaf that fails. No edit disables the walk.

use std::collections::{BTreeMap, HashSet};

use relate_core::{NodeId, PointValue, Value};
use relate_names::{LabelId, PropKeyId};
use rstar::RTreeNode;

use super::{PointIndex, PointLeaf};
use crate::spatial::{cartesian_2d_norm, distance_between, finite_cartesian_2d};

/// Leaves whose revalidation may fail (stale entries) before the walk
/// gives up and declines.
const REVALIDATION_ROUNDS: usize = 8;
/// Largest `k` (skip + limit) the walk serves.
const MAX_K: usize = 8192;
/// Tree entries one walk may enqueue: a floor for tiny `k`, then a
/// multiple of `k` (a branch of `k` leaves enqueues its siblings too).
const MIN_VISITS: usize = 1024;
const VISITS_PER_K: usize = 16;
/// Remembered dead leaves that trigger unposting them.
const PURGE_AT: usize = 256;
/// Parent bounds shrink by this factor: the engine's scaled norm is not
/// exactly monotone in the last bit, a lower bound must never exceed it.
const BOUND_SLACK: f64 = 1.0 - 1e-12;

impl crate::graph::Graph {
    /// The key id when the pair can order by distance: a POINT index over
    /// `(lid, key)`, drained and built. A value of another type, or none,
    /// gives a null distance (sorted last, and a full page of real distances
    /// never reaches it), so no totality proof over the label is needed.
    pub(crate) fn nearest_point_pair(&self, lid: LabelId, key: &str) -> Option<PropKeyId> {
        let kid = self.prop_key_id(key)?;
        if !self.drain_pair(&self.indexes.point_pairs, lid, kid) {
            return None;
        }
        self.indexes.point_pairs.get(&(lid, kid))?.tree.as_built()?;
        Some(kid)
    }

    /// The ids of the `k` nearest live points to `origin`, plus every point
    /// tied with the `k`-th, ascending by id. `None` declines. `epoch` is the
    /// write epoch the caller read before the drain: dead leaves are only
    /// remembered while no write has run since.
    pub(crate) fn nearest_point_ids(
        &self,
        lid: LabelId,
        kid: PropKeyId,
        ts: u64,
        origin: &PointValue,
        k: usize,
        epoch: u64,
    ) -> Option<Vec<NodeId>> {
        if !finite_cartesian_2d(origin) {
            return None;
        }
        let mut found_stale: HashSet<NodeId> = HashSet::new();
        let mut ask = k;
        for _ in 0..REVALIDATION_ROUNDS {
            let leaves = {
                let st = self.indexes.point_pairs.get(&(lid, kid))?;
                let walked = st.nearest(origin, ask, &found_stale);
                drop(st);
                match walked {
                    Some(leaves) => leaves,
                    None => {
                        self.remember_stale(lid, kid, found_stale, epoch);
                        return None;
                    }
                }
            };
            let before = found_stale.len();
            let mut ids = Vec::with_capacity(leaves.len());
            for leaf in leaves {
                crate::ctx::count_node_reads(1);
                let holds = self.raw_node_matches(
                    leaf.id,
                    &[lid],
                    kid,
                    ts,
                    &|v| matches!(v, Value::Point(p) if finite_cartesian_2d(p) && [p.x, p.y] == leaf.pos),
                );
                if holds {
                    ids.push(leaf.id);
                } else {
                    found_stale.insert(leaf.id);
                }
            }
            if found_stale.len() == before {
                self.remember_stale(lid, kid, found_stale, epoch);
                ids.sort_unstable();
                return Some(ids);
            }
            // Dead leaves hid some of the page: fetch past them, growing.
            ask = (ask * 4).max(k + 2 * found_stale.len());
        }
        self.remember_stale(lid, kid, found_stale, epoch);
        None
    }

    /// Record dead leaves, only when no write has run since `epoch` and
    /// the node has no pending dirty mark (either could revive it).
    fn remember_stale(&self, lid: LabelId, kid: PropKeyId, found: HashSet<NodeId>, epoch: u64) {
        if found.is_empty() {
            return;
        }
        let Some(mut st) = self.indexes.point_pairs.get_mut(&(lid, kid)) else {
            return;
        };
        if self.write_epoch_snapshot() != epoch {
            return;
        }
        for id in found {
            if !st.dirty.contains(&id) {
                st.nearest_stale.insert(id);
            }
        }
        st.purge_stale_leaves();
    }
}

impl PointIndex {
    /// The refresh: once enough dead leaves are remembered, unpost them from
    /// the tree for good, so a delete-heavy workload costs a bounded number
    /// of walks, not every walk after it. A dead node that is dirty again may
    /// be live; it stays until its drain decides.
    fn purge_stale_leaves(&mut self) {
        if self.nearest_stale.len() < PURGE_AT {
            return;
        }
        let dead: Vec<NodeId> = self
            .nearest_stale
            .iter()
            .copied()
            .filter(|id| !self.dirty.contains(id))
            .collect();
        for id in dead {
            self.nearest_stale.remove(&id);
            super::point_remove_node(self, id);
        }
    }

    /// Best-first walk. A branch's bound is the engine's norm over the gap
    /// to its box, a leaf's is the engine's distance, so a popped entry is
    /// never beaten by anything still queued. Entries in `skip` are ignored.
    /// Returns the `k` nearest leaves and every leaf tied with the last,
    /// or `None` when fewer than `k` exist or the walk outgrew its budget.
    fn nearest(
        &self,
        origin: &PointValue,
        k: usize,
        skip: &HashSet<NodeId>,
    ) -> Option<Vec<PointLeaf>> {
        let tree = self.tree.as_built()?;
        if k == 0 || k > MAX_K || k > tree.size() {
            return None;
        }
        let max_visits = MIN_VISITS.max(VISITS_PER_K * k);
        let pos = [origin.x, origin.y];
        let mut queue = BTreeMap::new();
        let mut hits = Vec::with_capacity(k);
        let mut cutoff = f64::INFINITY;
        let mut visited = 0;
        let mut parent = tree.root();
        loop {
            for child in parent.children() {
                // A remembered dead leaf costs the loop, not the budget.
                if matches!(child, RTreeNode::Leaf(leaf) if skip.contains(&leaf.id) || self.nearest_stale.contains(&leaf.id))
                {
                    continue;
                }
                visited += 1;
                if visited > max_visits {
                    return None;
                }
                let bound = match child {
                    RTreeNode::Parent(p) => {
                        let gap = p.envelope().min_point(&pos);
                        let axis = (gap[0] - pos[0]).abs().max((gap[1] - pos[1]).abs());
                        // Both are lower bounds; the norm is the tighter.
                        axis.max(cartesian_2d_norm(&gap, &pos) * BOUND_SLACK)
                    }
                    RTreeNode::Leaf(leaf) => {
                        let point = PointValue::cartesian_2d(leaf.pos[0], leaf.pos[1]);
                        distance_between(&point, origin).ok()??
                    }
                };
                // Nonnegative distances sort in bit order. The sequence
                // number keeps equal bounds separate, including duplicates.
                queue.insert((bound.to_bits(), visited), child);
            }
            loop {
                let Some(((bits, _), node)) = queue.pop_first() else {
                    return (hits.len() >= k).then_some(hits);
                };
                let distance = f64::from_bits(bits);
                if distance > cutoff {
                    return Some(hits);
                }
                match node {
                    RTreeNode::Parent(next) => {
                        parent = next;
                        break;
                    }
                    RTreeNode::Leaf(leaf) => {
                        hits.push(leaf.clone());
                        if hits.len() == k {
                            cutoff = distance;
                        }
                    }
                }
            }
        }
    }
}
