//! The LABS-161 first-hop relationship seek (extracted from `expand.rs`,
//! LABS-805's round-2 split): the `RelSeek` vocabulary and the
//! [`first_rel_seek`] policy — how an `elementId(r)`/`id(r)` equality (or
//! a row-bound `r`) on the first rel's variable narrows the walk's first
//! step. The walk itself stays in [`super::expand`]; this module is the
//! seek's self-contained decode, beside its twin's home (the node id
//! seek's decode core lives in `exec/candidates`).

use std::collections::BTreeMap;

use relate_core::{NodeId, RelId, Value};
use relate_ir::{Direction, PathPattern, RelPattern};

use crate::overlay::ExecGraph;
use crate::pattern_walk::{binding, Binding};
use crate::row::Row;
use crate::store::RelTypes;

use super::candidates::{resolve_rel_seek, SeekedRel};
use super::pushdown::Residual;

/// Oriented `(from, to)` endpoint pair(s) for a single physical relationship
/// under `direction`. Directed hops and undirected self-loops yield one pair;
/// undirected non-loops yield both orientations. Shared by [`oriented_starts`]
/// and `exec::rel_id_scan`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OrientedPairs {
    One((NodeId, NodeId)),
    Two((NodeId, NodeId), (NodeId, NodeId)),
}

impl OrientedPairs {
    pub(crate) fn iter(self) -> impl Iterator<Item = (NodeId, NodeId)> {
        let (buf, len) = match self {
            Self::One(a) => ([a, a], 1),
            Self::Two(a, b) => ([a, b], 2),
        };
        buf.into_iter().take(len)
    }
}

pub(crate) fn oriented_pairs(direction: Direction, start: NodeId, end: NodeId) -> OrientedPairs {
    match direction {
        Direction::Outgoing => OrientedPairs::One((start, end)),
        Direction::Incoming => OrientedPairs::One((end, start)),
        Direction::Both if start != end => OrientedPairs::Two((start, end), (end, start)),
        Direction::Both => OrientedPairs::One((start, end)),
    }
}

/// Start-node anchor(s) for a resolved relationship seek. Directed hops and
/// undirected self-loops seed one endpoint; an undirected non-loop hop seeds
/// both endpoints so both valid orientations are emitted from one lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelAnchors {
    One(NodeId),
    Two(NodeId, NodeId),
}

impl RelAnchors {
    pub(crate) fn to_vec(self) -> Vec<NodeId> {
        self.filter_to_vec(|_| true)
    }

    /// Filter anchors into an exact-capacity `Vec` (zero allocation when empty,
    /// capacity 1 for a single survivor).
    pub(crate) fn filter_to_vec(self, mut keep: impl FnMut(NodeId) -> bool) -> Vec<NodeId> {
        match self {
            Self::One(a) => {
                if keep(a) {
                    vec![a]
                } else {
                    Vec::new()
                }
            }
            Self::Two(a, b) => match (keep(a), keep(b)) {
                (true, true) => vec![a, b],
                (true, false) => vec![a],
                (false, true) => vec![b],
                (false, false) => Vec::new(),
            },
        }
    }
}

/// The direction-oriented start anchor(s) of a resolved seek rel, derived from
/// [`oriented_pairs`] so the orientation policy lives in one place.
pub(crate) fn oriented_starts(rp: &RelPattern, start: NodeId, end: NodeId) -> RelAnchors {
    match oriented_pairs(rp.direction, start, end) {
        OrientedPairs::One((from, _)) => RelAnchors::One(from),
        OrientedPairs::Two((from1, _), (from2, _)) => RelAnchors::Two(from1, from2),
    }
}

/// The outcome of the LABS-161 first-hop relationship seek: how an
/// `elementId(r) = …` / `id(r) = …` equality (or a row-bound `r`) on the
/// first rel's variable narrows the walk's first step. The walk anchors
/// through [`first_rel_seek`]; the one-hop aggregate fold decodes the
/// shared [`SeekedRel`] into the same vocabulary, so each caller's
/// gone-conditions are explicit at its own boundary. The four outcomes
/// are one flat vocabulary — the fold's `FoldSeek` shape — so no
/// consumer nests a `Some`/`None` decode over the variant match.
pub(crate) enum RelSeek {
    /// No seek applies: no first rel, the decode declined, or the first
    /// node's binding mismatched (the walk answers zero rows without
    /// the seek). The adjacency scan runs.
    Decline,
    /// Seed `match_node` at the rel's oriented endpoint(s) (the first node
    /// pattern is free) and force the first hop to the rel.
    Anchored(RelAnchors, RelId),
    /// The first node keeps its own candidacy (it is row-bound); only
    /// the first hop is forced to the rel.
    Forced(RelId),
    /// The resolved rel cannot match: not visible (deleted or never
    /// existed), rejected by the pattern's static type filter, or —
    /// through the fold's decode — not incident to the row-bound start
    /// node. The pattern matches nothing.
    Gone,
}

/// LABS-161, the rel twin of the node id seek: relate element ids are
/// transparent (`5:rl-id:r<id>` self-encodes the RelId), so
/// `elementId(r) = <expr>` / `id(r) = <expr>` on the first rel's variable
/// — or `r` already bound in the row — resolves the RelId with a parse,
/// no lookup structure and nothing to invalidate. The walk then seeds
/// from that rel's oriented endpoint(s) ([`RelSeek::Anchored`]) instead of
/// scanning every node and walking each adjacency per row. The decode itself
/// is [`resolve_rel_seek`]; the walk's own policy is the first-node binding:
/// a row-bound node keeps its candidacy and only the hop is forced, and a
/// free first node seeds from [`oriented_starts`] (one endpoint for directed
/// hops and undirected self-loops, both endpoints for undirected non-loops).
pub(crate) fn first_rel_seek(
    graph: &ExecGraph<'_>,
    path: &PathPattern,
    types: &RelTypes,
    row: &Row,
    params: &BTreeMap<String, Value>,
    residual: &Residual<'_>,
) -> RelSeek {
    let Some(rp) = path.rels.first() else {
        return RelSeek::Decline;
    };
    let (start, end, rid) =
        match resolve_rel_seek(graph, rp, types, residual.conjuncts, row, params) {
            SeekedRel::Decline => return RelSeek::Decline,
            SeekedRel::Gone => return RelSeek::Gone,
            SeekedRel::Resolved { start, end, rid } => (start, end, rid),
        };
    match binding(&path.nodes[0], row) {
        Binding::Bound(_) => RelSeek::Forced(rid),
        // A mismatching binding matches nothing either way; the walk
        // answers zero rows without the seek.
        Binding::Mismatch => RelSeek::Decline,
        Binding::Unbound(_) | Binding::Anonymous => {
            RelSeek::Anchored(oriented_starts(rp, start, end), rid)
        }
    }
}
