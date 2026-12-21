//! Exact nearest-neighbour walk over the POINT index's R*-tree: a
//! best-first queue with a lower bound per branch and the engine's own
//! distance per leaf (REL8-3564). Serves only a complete, finite,
//! Cartesian-2D index at its build snapshot; everything else declines to the
//! ordinary scan.

use std::collections::BTreeMap;

use relate_core::{NodeId, PointValue, Value};
use relate_names::{LabelId, PropKeyId};
use rstar::RTreeNode;

use super::{PointIndex, PointLeaf};
use crate::spatial::finite_cartesian_2d;

impl crate::graph::Graph {
    pub(crate) fn nearest_point_pair(
        &self,
        lid: LabelId,
        key: &str,
        ts: u64,
        count: usize,
    ) -> Option<PropKeyId> {
        let kid = self.prop_key_id(key)?;
        let st = self.indexes.point_pairs.get(&(lid, kid))?;
        (st.nearest_snapshot == Some(ts) && st.dirty.is_empty() && st.tree.size() == count)
            .then_some(kid)
    }

    pub(crate) fn nearest_point_ids(
        &self,
        lid: LabelId,
        kid: PropKeyId,
        ts: u64,
        origin: &PointValue,
        k: usize,
    ) -> Option<Vec<NodeId>> {
        if !finite_cartesian_2d(origin) {
            return None;
        }
        let st = self.indexes.point_pairs.get(&(lid, kid))?;
        if st.nearest_snapshot != Some(ts) || !st.dirty.is_empty() {
            return None;
        }
        let leaves = st.nearest(origin, k)?;
        let mut ids = Vec::with_capacity(leaves.len());
        for leaf in leaves {
            crate::ctx::count_node_reads(1);
            if !self.raw_node_matches(
            leaf.id,
            &[lid],
            kid,
            ts,
            &|v| matches!(v, Value::Point(p) if finite_cartesian_2d(p) && [p.x, p.y] == leaf.pos),
        ) {
            return None;
        }
            ids.push(leaf.id);
        }
        ids.sort_unstable();
        Some(ids)
    }
}

impl PointIndex {
    /// Parents use the largest axis gap, a lower bound even for Cypher's
    /// scaled norm. Squared distances could overflow, underflow or split ties.
    fn nearest(&self, origin: &PointValue, k: usize) -> Option<Vec<PointLeaf>> {
        const MAX_VISITS: usize = 1024;
        let tree = self.tree.as_built()?;
        if k == 0 || k > MAX_VISITS || k > tree.size() {
            return None;
        }
        let pos = [origin.x, origin.y];
        let mut queue = BTreeMap::new();
        let mut hits = Vec::with_capacity(k);
        let mut cutoff = f64::INFINITY;
        let mut visited = 0;
        let mut parent = tree.root();
        loop {
            for child in parent.children() {
                visited += 1;
                if visited > MAX_VISITS {
                    return None;
                }
                let bound = match child {
                    RTreeNode::Parent(p) => {
                        let [x, y] = p.envelope().min_point(&pos);
                        (x - pos[0]).abs().max((y - pos[1]).abs())
                    }
                    RTreeNode::Leaf(leaf) => {
                        let point = PointValue::cartesian_2d(leaf.pos[0], leaf.pos[1]);
                        crate::spatial::distance_between(&point, origin).ok()??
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
