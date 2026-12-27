//! Exact two-hop (Markov-2) middle-node path counts, computed from the sealed
//! adjacency spans at seal/compaction (`compact_adjacency_at_watermark`) and
//! wholesale rebuild (`rebuild_degree_stats`).
//!
//! For every live middle node `m` with incoming per-type degrees `d_in(m, t1)`
//! and outgoing per-type degrees `d_out(m, t2)`, the exact two-hop counts are:
//! - [`TwoHopShape::InOut`]: `∑_m d_in(m, t1) * d_out(m, t2)`
//! - [`TwoHopShape::OutOut`]: `∑_m d_out(m, t1) * d_out(m, t2)`
//! - [`TwoHopShape::InIn`]: `∑_m d_in(m, t1) * d_in(m, t2)`
//!
//! Each shape is accumulated both unlabeled (`mid_label: None`, all live nodes)
//! and per label carried by `m` (`mid_label: Some(label_id)`).
//!
//! Table size is strictly bounded by [`MAX_TWO_HOP_ENTRIES`] so pathological
//! schemas with thousands of labels or relationship types cannot grow memory
//! without bound. When the cap is reached, `truncated` is set and lookups for
//! keys absent from the table return `None` rather than falsely claiming `0`.

use std::collections::HashMap;
use std::ops::ControlFlow;

use relate_names::RelTypeId;
use relate_planner::TwoHopShape;

use super::{live_version, Graph};

/// Hard upper bound on entries retained in [`TwoHopTable`]. Covers realistic
/// schemas (e.g. LDBC SNB has ~100–300 non-zero entries) with ample margin
/// while bounding worst-case memory to ~200 KiB.
pub(super) const MAX_TWO_HOP_ENTRIES: usize = 4096;

/// Per-node cap on distinct incident relationship types (`in_degs.len() +
/// out_degs.len()`). A node exceeding this aborts accumulation immediately
/// rather than executing an `O(T^2)` inner loop.
pub(super) const MAX_TWO_HOP_NODE_TYPES: usize = 64;

/// Per-node cap on labels carried by a single middle node. A node exceeding
/// this aborts accumulation immediately rather than multiplying inner-loop
/// work by `O(L)`.
pub(super) const MAX_TWO_HOP_NODE_LABELS: usize = 32;

/// Canonical lookup key in [`TwoHopTable`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct TwoHopKey {
    shape: TwoHopShape,
    mid_label: Option<relate_names::LabelId>,
    first_type: RelTypeId,
    second_type: RelTypeId,
}

impl TwoHopKey {
    /// Canonicalize symmetric shapes ([`TwoHopShape::OutOut`] and
    /// [`TwoHopShape::InIn`]) so `(t1, t2)` and `(t2, t1)` share one slot.
    fn new(
        shape: TwoHopShape,
        mid_label: Option<relate_names::LabelId>,
        first_type: RelTypeId,
        second_type: RelTypeId,
    ) -> Self {
        let (first_type, second_type) = match shape {
            TwoHopShape::InOut => (first_type, second_type),
            TwoHopShape::OutOut | TwoHopShape::InIn => {
                if first_type <= second_type {
                    (first_type, second_type)
                } else {
                    (second_type, first_type)
                }
            }
        };
        Self {
            shape,
            mid_label,
            first_type,
            second_type,
        }
    }
}

/// Bounded exact two-hop (Markov-2) middle-node count table.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) enum TwoHopTable {
    #[default]
    Unbuilt,
    Built(HashMap<TwoHopKey, u128>),
    Truncated,
}

impl TwoHopTable {
    /// Construct an empty, marked-built table ready to accumulate node counts.
    pub(super) fn new_built() -> Self {
        Self::Built(HashMap::new())
    }

    /// Whether the table has been populated by a seal or wholesale rebuild.
    pub(super) fn is_built(&self) -> bool {
        !matches!(self, Self::Unbuilt)
    }

    /// Whether the entry or per-node work cap was hit during build.
    #[cfg(test)]
    pub(super) fn is_truncated(&self) -> bool {
        matches!(self, Self::Truncated)
    }

    /// Number of distinct entries stored in the table.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Built(entries) => entries.len(),
            Self::Unbuilt | Self::Truncated => 0,
        }
    }

    fn mark_truncated(&mut self) {
        *self = Self::Truncated;
    }

    /// Look up one two-hop count.
    /// - Returns `None` if the table has not been built yet, or if the table
    ///   was truncated.
    /// - Returns `Some(0)` if the table is complete (`Built`) and the key has
    ///   no matching two-hop paths.
    pub(super) fn get(
        &self,
        shape: TwoHopShape,
        mid_label: Option<relate_names::LabelId>,
        first_type: RelTypeId,
        second_type: RelTypeId,
    ) -> Option<u128> {
        match self {
            Self::Unbuilt | Self::Truncated => None,
            Self::Built(entries) => {
                let key = TwoHopKey::new(shape, mid_label, first_type, second_type);
                Some(entries.get(&key).copied().unwrap_or(0))
            }
        }
    }

    fn add_entry(&mut self, key: TwoHopKey, delta: u128) -> ControlFlow<()> {
        if delta == 0 {
            return ControlFlow::Continue(());
        }
        let Self::Built(entries) = self else {
            return ControlFlow::Break(());
        };
        if let Some(slot) = entries.get_mut(&key) {
            *slot = slot.saturating_add(delta);
            return ControlFlow::Continue(());
        }
        if entries.len() >= MAX_TWO_HOP_ENTRIES {
            self.mark_truncated();
            return ControlFlow::Break(());
        }
        entries.insert(key, delta);
        ControlFlow::Continue(())
    }

    fn add_for_labels(
        &mut self,
        shape: TwoHopShape,
        labels: &[relate_names::LabelId],
        first_type: RelTypeId,
        second_type: RelTypeId,
        delta: u128,
    ) -> ControlFlow<()> {
        self.add_entry(TwoHopKey::new(shape, None, first_type, second_type), delta)?;
        for &label in labels {
            self.add_entry(
                TwoHopKey::new(shape, Some(label), first_type, second_type),
                delta,
            )?;
        }
        ControlFlow::Continue(())
    }

    fn accumulate(
        &mut self,
        shape: TwoHopShape,
        labels: &[relate_names::LabelId],
        pairs: impl Iterator<Item = ((RelTypeId, u64), (RelTypeId, u64))>,
    ) -> ControlFlow<()> {
        for ((t1, d1), (t2, d2)) in pairs {
            if d1 == 0 || d2 == 0 {
                continue;
            }
            let prod = u128::from(d1).saturating_mul(u128::from(d2));
            self.add_for_labels(shape, labels, t1, t2, prod)?;
        }
        ControlFlow::Continue(())
    }

    /// Accumulate one middle node's contributions across all three two-hop
    /// shapes. `in_degs` and `out_degs` must each contain at most one entry per
    /// distinct `type_id` for this node. Returns `ControlFlow::Break(())` if
    /// the table is not built or becomes truncated.
    pub(super) fn record_node(
        &mut self,
        labels: &[relate_names::LabelId],
        in_degs: &[(RelTypeId, u64)],
        out_degs: &[(RelTypeId, u64)],
    ) -> ControlFlow<()> {
        if !matches!(self, Self::Built(_)) {
            return ControlFlow::Break(());
        }
        if labels.len() > MAX_TWO_HOP_NODE_LABELS
            || in_degs.len().saturating_add(out_degs.len()) > MAX_TWO_HOP_NODE_TYPES
        {
            self.mark_truncated();
            return ControlFlow::Break(());
        }
        let in_out = in_degs
            .iter()
            .copied()
            .flat_map(|a| out_degs.iter().copied().map(move |b| (a, b)));
        self.accumulate(TwoHopShape::InOut, labels, in_out)?;
        let out_out = out_degs
            .iter()
            .enumerate()
            .flat_map(|(i, &a)| out_degs[i..].iter().copied().map(move |b| (a, b)));
        self.accumulate(TwoHopShape::OutOut, labels, out_out)?;
        let in_in = in_degs
            .iter()
            .enumerate()
            .flat_map(|(i, &a)| in_degs[i..].iter().copied().map(move |b| (a, b)));
        self.accumulate(TwoHopShape::InIn, labels, in_in)
    }

    /// Merge a worker's partial two-hop table into `self`. Truncation is
    /// sticky in either operand and enforced if the merged key count exceeds
    /// [`MAX_TWO_HOP_ENTRIES`].
    pub(super) fn merge(&mut self, part: Self) {
        match (&*self, part) {
            (Self::Truncated, _) | (_, Self::Unbuilt) => {}
            (_, Self::Truncated) => self.mark_truncated(),
            (Self::Unbuilt, other) => *self = other,
            (Self::Built(_), Self::Built(entries)) => {
                for (key, count) in entries {
                    if self.add_entry(key, count).is_break() {
                        break;
                    }
                }
            }
        }
    }
}

impl Graph {
    /// Recompute the exact two-hop (Markov-2) table from each live node's
    /// adjacency chunk lengths (sealed spans + delta). Called at seal /
    /// compaction (`compact_adjacency_at_watermark`).
    pub fn refresh_two_hop_stats(&self) {
        let mut table = TwoHopTable::new_built();
        let node_ids = self.nodes.keys();
        for node in node_ids {
            let live_labels = {
                let Some(vers) = self.nodes.get(&node) else {
                    continue;
                };
                let Some(ver) = live_version(&vers) else {
                    continue;
                };
                ver.live.label_ids(&self.interner).to_vec()
            };
            let in_degs = self.in_chunks(node);
            let out_degs = self.out_chunks(node);
            if in_degs.is_empty() && out_degs.is_empty() {
                continue;
            }
            if table
                .record_node(&live_labels, &in_degs, &out_degs)
                .is_break()
            {
                break;
            }
        }
        *self.two_hop_stats.lock().unwrap() = table;
    }

    /// Whether the two-hop (Markov-2) table has been built by a seal or
    /// wholesale rebuild.
    pub(crate) fn two_hop_stats_ready(&self) -> bool {
        self.two_hop_stats.lock().unwrap().is_built()
    }

    /// Exact two-hop (Markov-2) path count for `(shape, mid_label, first_type,
    /// second_type)`. Returns `None` if unbuilt or truncated for an absent key.
    pub fn pattern_two_hop_count(
        &self,
        shape: TwoHopShape,
        mid_label: Option<relate_names::LabelId>,
        first_type: RelTypeId,
        second_type: RelTypeId,
    ) -> Option<u128> {
        self.two_hop_stats
            .lock()
            .unwrap()
            .get(shape, mid_label, first_type, second_type)
    }
}
