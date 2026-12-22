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

use std::collections::{BTreeMap, HashMap, HashSet};

use relate_core::{NodeId, PointValue, Value};
use relate_names::{LabelId, PropKeyId};
use rstar::{ParentNode, RTreeNode};

use super::{PointIndex, PointLeaf};
use crate::spatial::{distance_between, finite_cartesian_2d, pythagoras};

/// Leaves whose revalidation may fail (stale entries) before the walk
/// gives up and declines.
const REVALIDATION_ROUNDS: usize = 8;
/// Walks one lookup may run: the first, plus ADR-0991's one retry once dead
/// leaves are remembered.
const RETRY_WALKS: usize = 2;
/// Largest `k` (skip + limit) the walk serves.
pub(crate) const MAX_K: usize = 8192;
/// Tree entries one walk may enqueue: a floor for tiny `k`, then a
/// multiple of `k` (a branch of `k` leaves enqueues its siblings too).
const MIN_VISITS: usize = 1024;
const VISITS_PER_K: usize = 16;
/// Remembered dead leaves that trigger unposting them.
const PURGE_AT: usize = 256;
/// Parent bounds shrink by this factor: the engine's scaled norm is not
/// exactly monotone in the last bit, a lower bound must never exceed it.
const BOUND_SLACK: f64 = 1.0 - 1e-12;

/// One nearest lookup: the pair, the snapshot it is read at, the origin, and
/// the page size. One value threads through the walk instead of a positional
/// argument clump.
struct PointWalk<'a> {
    lid: LabelId,
    kid: PropKeyId,
    ts: u64,
    origin: &'a PointValue,
    k: usize,
    epoch: u64,
}

/// Why a leaf cannot serve this page: dead (unpostable once remembered) or
/// live but not orderable at its posted position.
#[derive(Clone, Copy)]
enum Skipped {
    Dead,
    NotComparable,
}

/// One walk's outcome: a served page; a page the rounds could not fill; a
/// pair that is not there; or a malformed Cartesian-2D point (or a leaf whose
/// distance raises), where the ordinary scan must run to raise.
enum PageOutcome {
    Served(Vec<NodeId>),
    Short,
    Gone,
    Raises,
}

/// What a returned leaf is at the query snapshot.
enum LeafState {
    /// Live, at the posted position, ordered by the engine's distance core.
    Matches,
    /// Live but not orderable at the posted position (another CRS, a 3D
    /// point, a non-point, or a value moved since the drain posted it):
    /// skipped for this query, never remembered, still posted for the seeks.
    NotComparable,
    /// No longer a member with a value: unpostable.
    Dead,
    /// The engine's distance raises on it: the scan's error must surface, so
    /// the walk declines.
    Raises,
}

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
    /// write epoch the caller read before the drain that made the pair
    /// current; a write since then means the page cannot be trusted, so the
    /// walk declines and the ordinary plan serves the statement.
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
        // The walk reads the tree the pair's drain maintains: establish that
        // precondition here, not in the caller.
        if !self.drain_pair(&self.indexes.point_pairs, lid, kid) {
            return None;
        }
        // A write since the caller's epoch may have moved a posted position;
        // the page cannot be trusted, so the ordinary plan serves.
        if self.write_epoch_snapshot() != epoch {
            return None;
        }
        let walk = PointWalk {
            lid,
            kid,
            ts,
            origin,
            k,
            epoch,
        };
        let ids = self.nearest_page(&walk)?;
        // The retries are one lookup; a pair that vanished meanwhile serves no
        // page and is not counted, as at every other serve site (ADR-0957).
        self.record_point_read(lid, kid);
        Some(ids)
    }

    /// Classify one returned leaf from the one snapshot read of its node. A
    /// point is comparable exactly when the engine's own distance core orders
    /// it against the origin.
    fn leaf_state(&self, leaf: &PointLeaf, walk: &PointWalk<'_>) -> LeafState {
        match self.raw_node_value(leaf.id, &[walk.lid], walk.kid, walk.ts) {
            None => LeafState::Dead,
            Some(Value::Point(p)) if [p.x, p.y] != leaf.pos => LeafState::NotComparable,
            Some(Value::Point(p)) => match distance_between(&p, walk.origin) {
                Ok(Some(_)) => LeafState::Matches,
                Ok(None) => LeafState::NotComparable,
                Err(_) => LeafState::Raises,
            },
            Some(_) => LeafState::NotComparable,
        }
    }

    fn nearest_page(&self, walk: &PointWalk<'_>) -> Option<Vec<NodeId>> {
        // Every leaf this lookup cannot use, by why: one set for the rounds and
        // the retry, so a leaf is classified (and its node read charged) once.
        let mut unusable: HashMap<NodeId, Skipped> = HashMap::new();
        // A walk that ran out of budget among dead leaves is retried once,
        // after they are remembered (ADR-0991); a walk that still cannot
        // serve declines to the ordinary plan.
        for _pass in 0..RETRY_WALKS {
            match self.walk_page(walk, &mut unusable) {
                // The scan must run to raise, and it must not reflect a
                // remembered leaf first.
                PageOutcome::Raises | PageOutcome::Gone => return None,
                PageOutcome::Served(ids) => {
                    self.refresh_dead_leaves(walk, &unusable);
                    return Some(ids);
                }
                PageOutcome::Short => {
                    if !self.refresh_dead_leaves(walk, &unusable) {
                        return None;
                    }
                }
            }
        }
        None
    }

    /// One walk, widened past leaves the page cannot use until a round adds
    /// none or the revalidation rounds run out. `unusable` carries every leaf
    /// the lookup must skip, across the rounds and the retry.
    fn walk_page(
        &self,
        walk: &PointWalk<'_>,
        unusable: &mut HashMap<NodeId, Skipped>,
    ) -> PageOutcome {
        let Some(st) = self.indexes.point_pairs.get(&(walk.lid, walk.kid)) else {
            return PageOutcome::Gone;
        };
        // A malformed Cartesian-2D point makes a scan raise: the scan must run
        // to raise it, wherever the walk would have looked.
        if st.has_malformed_cartesian_2d {
            return PageOutcome::Raises;
        }
        let mut ask = walk.k;
        for _ in 0..REVALIDATION_ROUNDS {
            let Some(leaves) = st.nearest(walk.origin, ask, unusable) else {
                return PageOutcome::Short;
            };
            let mut recorded = false;
            let mut ids = Vec::with_capacity(leaves.len());
            for leaf in leaves {
                crate::ctx::count_node_reads(1);
                match self.leaf_state(&leaf, walk) {
                    LeafState::Matches => ids.push(leaf.id),
                    LeafState::Raises => return PageOutcome::Raises,
                    LeafState::Dead => {
                        recorded |= unusable.insert(leaf.id, Skipped::Dead).is_none();
                    }
                    LeafState::NotComparable => {
                        recorded |= unusable.insert(leaf.id, Skipped::NotComparable).is_none();
                    }
                }
            }
            if !recorded {
                ids.sort_unstable();
                return PageOutcome::Served(ids);
            }
            // Leaves the page cannot use hid some of it: fetch past them.
            ask = (ask * 4).max(walk.k + 2 * unusable.len()).min(MAX_K);
        }
        PageOutcome::Short
    }

    /// Remember and unpost the dead leaves this page found. Either changes
    /// what the next walk sees — a remembered leaf is skipped, an unposted one
    /// is gone — so the return says whether the index changed and another walk
    /// can see more.
    fn refresh_dead_leaves(
        &self,
        walk: &PointWalk<'_>,
        unusable: &HashMap<NodeId, Skipped>,
    ) -> bool {
        let dead = unusable
            .iter()
            .filter_map(|(&id, why)| matches!(why, Skipped::Dead).then_some(id))
            .collect();
        let remembered = self.remember_stale(walk, dead);
        self.unpost_dead_leaves(walk) || remembered
    }

    /// Record dead leaves, only when no write has run since the walk's epoch.
    /// Reports whether anything new was recorded.
    fn remember_stale(&self, walk: &PointWalk<'_>, found: HashSet<NodeId>) -> bool {
        // A dead verdict is "not visible at `ts`": it is a fact about the
        // index only when `ts` is the latest state and no write ran since.
        if found.is_empty()
            || walk.ts != self.commit_ts()
            || self.write_epoch_snapshot() != walk.epoch
        {
            return false;
        }
        self.indexes
            .point_pairs
            .get_mut(&(walk.lid, walk.kid))
            .is_some_and(|mut st| st.mark_stale(found))
    }

    /// Unpost the remembered dead leaves once enough are remembered, unless a
    /// reader pinned to an older snapshot may still see them (unposting is
    /// final; it is retried by the next walk once none is). Whether any leaf
    /// was unposted.
    fn unpost_dead_leaves(&self, walk: &PointWalk<'_>) -> bool {
        let due = self
            .indexes
            .point_pairs
            .get(&(walk.lid, walk.kid))
            .is_some_and(|st| st.unposting_due());
        if !due || self.gc_horizon() < self.commit_ts() {
            return false;
        }
        self.indexes
            .point_pairs
            .get_mut(&(walk.lid, walk.kid))
            .is_some_and(|mut st| st.purge_stale_leaves())
    }
}

impl PointIndex {
    /// Remember `found` as dead, except nodes with a pending dirty mark (a
    /// re-post could revive them). Whether any new id was recorded.
    fn mark_stale(&mut self, found: HashSet<NodeId>) -> bool {
        let before = self.nearest_stale.len();
        for id in found {
            if !self.dirty.contains(&id) {
                self.nearest_stale.insert(id);
            }
        }
        self.nearest_stale.len() > before
    }

    /// The refresh: once enough dead leaves are remembered, unpost them from
    /// the tree for good, so a delete-heavy workload costs a bounded number
    /// of walks, not every walk after it. A dead node that is dirty again may
    /// be live; it stays until its drain decides.
    fn purge_stale_leaves(&mut self) -> bool {
        if !self.unposting_due() {
            return false;
        }
        let dead: Vec<NodeId> = self
            .nearest_stale
            .iter()
            .copied()
            .filter(|id| !self.dirty.contains(id))
            .collect();
        let unposted = !dead.is_empty();
        for id in dead {
            super::point_remove_node(self, id);
        }
        unposted
    }

    /// Whether enough dead leaves are remembered to unpost them.
    fn unposting_due(&self) -> bool {
        self.nearest_stale.len() >= PURGE_AT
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
        skip: &HashMap<NodeId, Skipped>,
    ) -> Option<Vec<PointLeaf>> {
        let tree = self.tree.as_built()?;
        if k > tree.size() {
            return None;
        }
        let mut walk = Walk {
            pos: [origin.x, origin.y],
            max_visits: MIN_VISITS.max(VISITS_PER_K * k),
            visited: 0,
            queue: BTreeMap::new(),
        };
        let mut hits = Vec::with_capacity(k);
        let mut cutoff = f64::INFINITY;
        self.enqueue_children(&mut walk, tree.root(), skip)?;
        while let Some(((bits, _), node)) = walk.queue.pop_first() {
            let distance = f64::from_bits(bits);
            if distance > cutoff {
                break;
            }
            match node {
                RTreeNode::Parent(next) => self.enqueue_children(&mut walk, next, skip)?,
                RTreeNode::Leaf(leaf) => {
                    hits.push(leaf.clone());
                    if hits.len() == k {
                        cutoff = distance;
                    }
                }
            }
        }
        (hits.len() >= k).then_some(hits)
    }

    /// Queue `parent`'s children under their bounds; `None` once the walk's
    /// budget is spent.
    fn enqueue_children<'t>(
        &self,
        walk: &mut Walk<'t>,
        parent: &'t ParentNode<PointLeaf>,
        skip: &HashMap<NodeId, Skipped>,
    ) -> Option<()> {
        for child in parent.children() {
            // A dead leaf costs the loop, not the budget.
            if matches!(child, RTreeNode::Leaf(leaf)
                if skip.contains_key(&leaf.id) || self.nearest_stale.contains(&leaf.id))
            {
                continue;
            }
            walk.visited += 1;
            if walk.visited > walk.max_visits {
                return None;
            }
            let bound = match child {
                RTreeNode::Parent(p) => {
                    let gap = p.envelope().min_point(&walk.pos);
                    let axis = (gap[0] - walk.pos[0])
                        .abs()
                        .max((gap[1] - walk.pos[1]).abs());
                    // Both are lower bounds; the norm is the tighter.
                    axis.max(pythagoras(&gap, &walk.pos) * BOUND_SLACK)
                }
                RTreeNode::Leaf(leaf) => pythagoras(&leaf.pos, &walk.pos),
            };
            // Nonnegative distances sort in bit order. The sequence number
            // keeps equal bounds separate, including duplicates.
            walk.queue.insert((bound.to_bits(), walk.visited), child);
        }
        Some(())
    }
}

/// One best-first walk's state: the origin, the budget, and the queue.
struct Walk<'t> {
    pos: [f64; 2],
    max_visits: usize,
    visited: usize,
    queue: BTreeMap<(u64, usize), &'t RTreeNode<PointLeaf>>,
}

#[cfg(test)]
mod tests {
    use super::super::point_insert;
    use super::*;
    use crate::graph::declared::DrainState;

    #[test]
    fn a_malformed_cartesian_point_is_flagged_for_the_walk_to_decline_on() {
        let mut st = PointIndex::default();
        point_insert(&mut st, 1, 7203, 1.0, 0.0, None);
        assert!(!st.has_malformed_cartesian_2d);
        point_insert(&mut st, 99, 7203, 500.0, 0.0, Some(1.0));
        assert!(st.has_malformed_cartesian_2d);
    }

    #[test]
    fn dead_leaves_are_skipped_without_spending_the_visit_budget() {
        let origin = PointValue::cartesian_2d(0.0, 0.0);
        let mut st = PointIndex::default();
        for i in 0..5_000 {
            point_insert(&mut st, i, 7203, i as f64, 0.0, None);
        }
        st.seal();
        let skip: HashMap<NodeId, Skipped> =
            (0..2_000).map(|id| (id as NodeId, Skipped::Dead)).collect();
        let hits = st.nearest(&origin, 3, &skip).expect("the walk serves");
        let mut ids: Vec<_> = hits.iter().map(|l| l.id).collect();
        ids.sort_unstable();
        assert_eq!(ids, [2_000, 2_001, 2_002]);
    }
}
