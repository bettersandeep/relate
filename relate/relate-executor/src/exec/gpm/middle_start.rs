//! Start selection for the GPM walk: a pattern whose cheapest known node
//! sits behind a fixed prefix starts there instead of at its first element
//! (the classic walker's ADR-0350/ADR-0351/ADR-1030 policy, priced by the
//! same estimator).
//!
//! The prefix — every relationship before the first variable-length or
//! quantified element — is found backward from the chosen node, as ids
//! only. Each candidate prefix is then replayed forward through the walk's
//! own accept pipeline, in pattern order, and the machine continues past
//! the chosen node. So bindings, relationship uniqueness, inline and
//! early predicates and deferred errors are decided by the code that
//! decides them for a walk from the first element; the backward pass only
//! proposes.

use std::collections::{BTreeMap, HashSet};

use relate_core::{NodeId, RelId, Result, Value};
use relate_ir::{NodePattern, PathPattern, RelPattern};

use crate::exec::candidates::node_ok_before_bind;
use crate::exec::graph_stats::GraphStats;
use crate::exec::pivot::walk_start;
use crate::exec::record_walk_start;
use crate::exec::rel_seek::RelSeek;
use crate::graph::PeerHop;
use crate::overlay::ExecGraph;
use crate::pattern_walk::{bound_node, node_candidates, RelFilter, Selection, WalkPivot};
use crate::row::{row_bound, Row};
use crate::UsedSet;

use super::rel::rel_admission_ok;
use super::walk::Seq;
use super::{
    gpm_accept_node, gpm_bind_rel, GpmCtx, GpmFilters, GpmState, Residual, Slot, StartAdmission,
};

/// One fixed hop of the prefix: the node it leaves and the relationship,
/// in pattern order.
struct PrefixHop<'a> {
    from: &'a NodePattern,
    rel: &'a RelPattern,
    filter: &'a RelFilter,
    /// The node the hop reaches.
    to: &'a NodePattern,
}

/// The chosen start: a node element behind a non-empty fixed prefix.
pub(super) struct MiddleStart<'a> {
    prefix: Vec<PrefixHop<'a>>,
    node: &'a NodePattern,
}

impl<'a> MiddleStart<'a> {
    /// The cheapest node behind a fixed prefix, when it is strictly cheaper
    /// than the first element. `None` keeps the first element: no later
    /// node is reachable over single hops alone, none is cheaper, or a
    /// selector is present (which paths tie, and so which one it keeps,
    /// depends on the enumeration order).
    pub(super) fn choose(
        graph: &ExecGraph<'_>,
        path: &PathPattern,
        filters: &'a GpmFilters<'a>,
        row: &Row,
        params: &BTreeMap<String, Value>,
        residual: &Residual<'_>,
    ) -> Option<Self> {
        if path.selector.is_some() || path.is_shortest_path_function {
            return None;
        }
        let hops = fixed_prefix(&filters.slots);
        let first = hops.first()?;
        let stats = GraphStats::with_row(graph, row, params);
        let bound = row_bound(row);
        let price = |node: &'a NodePattern, rel: &RelPattern, reversed: bool| {
            stats.estimate(node, &bound, residual.conjuncts.iter(), Some(rel), reversed)
        };
        let from_first = price(first.from, first.rel, false);
        let (at, _) = hops
            .iter()
            .enumerate()
            .filter(|(_, hop)| reads_only_bound_names(hop.to, &bound))
            .map(|(at, hop)| (at, price(hop.to, hop.rel, true)))
            .filter(|(_, estimate)| estimate.rows < from_first.rows)
            .min_by_key(|&(at, estimate)| (estimate.key(), at))?;
        let mut prefix = hops;
        prefix.truncate(at + 1);
        let node = prefix.last().expect("the chosen hop is in the prefix").to;
        Some(MiddleStart { prefix, node })
    }

    /// The index of the element after the chosen node: where the machine
    /// takes over.
    pub(super) fn continue_at(&self) -> usize {
        2 * self.prefix.len() + 1
    }

    /// Hand `walk` every state in which the prefix up to and including the
    /// chosen node has matched, one at a time.
    pub(super) fn for_each_state(
        &self,
        gctx: &GpmCtx<'_>,
        residual: &Residual<'_>,
        row: &Row,
        used: &UsedSet,
        walk: &mut dyn FnMut(GpmState) -> Result<()>,
    ) -> Result<()> {
        let GpmCtx { graph, params, .. } = *gctx;
        let idx = self.prefix.len();
        let selection = match bound_node(self.node, row) {
            Some(id) => Selection::Pivot(WalkPivot { idx, id }),
            None => Selection::Cheapest(idx),
        };
        record_walk_start(walk_start(Some(&selection), &RelSeek::Decline));
        let mut search = PrefixSearch {
            gctx,
            prefix: &self.prefix,
            start: StartAdmission::new(graph, self.prefix[0].from, row, params, residual, false),
            row,
            used,
            hops: Vec::with_capacity(self.prefix.len()),
            walk,
        };
        for id in node_candidates(graph, self.node, row, params, residual.conjuncts)? {
            graph.cancel_tick()?;
            if gctx.halted() {
                break;
            }
            search.backward(id)?;
        }
        Ok(())
    }
}

/// The leading node/relationship pairs whose relationship is one fixed hop.
fn fixed_prefix<'a>(slots: &'a [Slot<'a>]) -> Vec<PrefixHop<'a>> {
    let mut hops = Vec::new();
    let mut rest = slots;
    while let [Slot::Node(from), Slot::Rel(rel, filter), Slot::Node(to), ..] = rest {
        if !rel.quantification.is_plain_single() {
            break;
        }
        hops.push(PrefixHop {
            from,
            rel,
            filter,
            to,
        });
        rest = &rest[2..];
    }
    hops
}

/// Whether the node's own predicates read nothing the entry row does not
/// bind, besides the node itself. A node that reads an earlier element can
/// only be found once that element is bound.
fn reads_only_bound_names(node: &NodePattern, bound: &impl Fn(&str) -> bool) -> bool {
    let mut names = HashSet::new();
    for expr in [node.properties.as_ref(), node.where_clause.as_ref()]
        .into_iter()
        .flatten()
    {
        crate::eval::expr_vars(expr, &mut names);
    }
    if let Some(labels) = node.label_expr.as_ref() {
        crate::eval::label_expr_vars(labels, &mut names);
    }
    names.iter().all(|name| {
        bound(name)
            || node
                .variable
                .as_ref()
                .is_some_and(|own| own.with_str(|own| own == name))
    })
}

/// The backward search over one entry row's prefix.
struct PrefixSearch<'s, 'g> {
    gctx: &'s GpmCtx<'g>,
    prefix: &'s [PrefixHop<'s>],
    start: StartAdmission<'s>,
    row: &'s Row,
    used: &'s UsedSet,
    /// The hops taken so far, last pattern hop first: the relationship and
    /// the node it reaches in pattern order.
    hops: Vec<(RelId, NodeId)>,
    walk: &'s mut dyn FnMut(GpmState) -> Result<()>,
}

impl PrefixSearch<'_, '_> {
    /// Extend the search from `start_id` at element `self.prefix.len()` back
    /// toward element 0 using an explicit frame stack so deep fixed prefixes
    /// never recurse on the native stack.
    fn backward(&mut self, start_id: NodeId) -> Result<()> {
        let GpmCtx { graph, params, .. } = *self.gctx;
        let Some(first_rel_at) = self.prefix.len().checked_sub(1) else {
            return self.replay(start_id);
        };
        let first_hop = &self.prefix[first_rel_at];
        let mut stack = Vec::with_capacity(self.prefix.len());
        stack.push((
            first_rel_at,
            start_id,
            graph.hop_cursor(
                start_id,
                first_hop.rel.direction.flip(),
                &first_hop.filter.types,
            ),
        ));
        while let Some((rel_at, current, cursor)) = stack.last_mut() {
            let rel_at = *rel_at;
            let current = *current;
            let hop = &self.prefix[rel_at];
            let Some(PeerHop { peer, rid }) = cursor.next_hop(graph)? else {
                stack.pop();
                if !stack.is_empty() {
                    self.hops.pop();
                }
                continue;
            };
            graph.cancel_tick()?;
            if self.gctx.halted() {
                break;
            }
            // The label half alone, to cut the search early; the replay
            // decides the node in full.
            if node_ok_before_bind(graph, peer, hop.from, self.row, params)? == Some(false) {
                continue;
            }
            self.hops.push((rid, current));
            if let Some(prev_rel_at) = rel_at.checked_sub(1) {
                let prev_hop = &self.prefix[prev_rel_at];
                stack.push((
                    prev_rel_at,
                    peer,
                    graph.hop_cursor(peer, prev_hop.rel.direction.flip(), &prev_hop.filter.types),
                ));
            } else {
                let replayed = self.replay(peer);
                self.hops.pop();
                replayed?;
            }
        }
        self.hops.clear();
        Ok(())
    }

    /// Match the found prefix forward from `first`, as the machine's step
    /// and relationship arms would, and hand on the state if it holds.
    fn replay(&mut self, first: NodeId) -> Result<()> {
        debug_assert_eq!(self.hops.len(), self.prefix.len());
        let gctx = self.gctx;
        let GpmCtx { graph, params, .. } = *gctx;
        let Some(mut state) = self.start.admit(first, self.used)? else {
            return Ok(());
        };
        for (at, (hop, &(rid, to))) in self.prefix.iter().zip(self.hops.iter().rev()).enumerate() {
            // The relationship's element index, and the one after its node.
            let rel_element = 2 * at + 1;
            if gctx.walk.enforce_unique && state.used.contains(&rid) {
                return Ok(());
            }
            let completion = gctx.completion_at(Seq::Top, rel_element + 1);
            if !rel_admission_ok(gctx, &mut state, hop.rel, hop.filter, completion, rid)? {
                return Ok(());
            }
            gctx.walk.tallies.walk();
            state.push_hop(graph, rid, to);
            if !gpm_bind_rel(graph, &mut state.row, hop.rel, &[rid])
                || !gctx.walk.early.holds_at(
                    graph,
                    &state.row,
                    hop.rel.variable.as_ref(),
                    params,
                )?
            {
                return Ok(());
            }
            let completion = gctx.completion_at(Seq::Top, rel_element + 2);
            if !gpm_accept_node(gctx, hop.to, &mut state, completion)? {
                return Ok(());
            }
        }
        (self.walk)(state)
    }
}
