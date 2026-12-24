//! Layered predecessor-DAG BFS: single-source layered walk, shortest closed
//! trails through one node (ADR-0186, ADR-0189), and bidirectional
//! all-shortest pair search (ADR-0601) that grows two DAGs with the same
//! layer step and streams their join lazily where they meet.

use relate_core::tokens::WorkspaceCharge;
use relate_core::{NodeId, RelId, Result};

use crate::hash_seed::IdMap;

use super::dag::{CountOutcome, Dag, Layer, ShortestCount, TrailOrder};
use super::{FrontierEdges, Search};

#[cfg(test)]
std::thread_local! {
    static STREAMED_TRAILS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn take_streamed_trails() -> u64 {
    STREAMED_TRAILS.with(|c| c.replace(0))
}

#[cfg(test)]
fn note_streamed_trail() {
    STREAMED_TRAILS.with(|c| c.set(c.get().saturating_add(1)));
}

#[cfg(not(test))]
fn note_streamed_trail() {}

/// A layered search in progress: its DAG so far, the last layer it
/// completed (the next to expand) and that layer's depth.
struct Grown {
    dag: Dag,
    frontier: Vec<NodeId>,
    depth: u32,
    frontier_edges: FrontierEdges,
}

impl Grown {
    fn new(origin: NodeId, all: bool) -> Self {
        Self {
            dag: Dag::new(origin, all),
            frontier: vec![origin],
            depth: 0,
            frontier_edges: FrontierEdges::default(),
        }
    }

    /// Total edge degree of the current frontier layer, cached until the next
    /// `grow` replaces it.
    fn layer_edges(&mut self, search: &Search<'_, '_>) -> usize {
        self.frontier_edges
            .get(|| search.frontier_edges(self.frontier.iter().copied()))
    }
}

impl Search<'_, '_> {
    /// Layered BFS from `origin`, at most `max` relationships deep and never
    /// over `skip`. Each node is expanded once, at its first depth; with
    /// `all`, later arrivals at that same depth are kept as extra
    /// predecessors. Arrivals back at `origin` are ignored, so every
    /// predecessor chain is a shortest path and hence a trail.
    ///
    /// `stop(node, depth)` sees each node as it is reached, the origin first
    /// at depth 0. After the first layer in which it returns true the search
    /// stops; one that keeps only first predecessors stops at once. A
    /// fallible stop (the end-pattern admission, whose property-map
    /// evaluation errors, LABS-668) aborts the search with its error.
    #[cfg(test)]
    pub(crate) fn dag(
        &self,
        origin: NodeId,
        stop: impl FnMut(NodeId, u32) -> Result<bool>,
    ) -> Result<Dag> {
        self.walk(origin, None, stop, |_| Ok(false))
    }

    /// [`Self::dag`] reporting each layer as it completes (ADR-0555): after
    /// the origin (depth 0, alone) and after every layer of newly reached
    /// nodes, `on_layer` gets that layer as a [`Layer`]. A node's
    /// predecessors are final once its layer completes (later arrivals are
    /// one layer deeper), so the layer's trails can be read and emitted at
    /// once; the deeper layers are never expanded when `on_layer` returns
    /// true, which is how a halted consumer stops the search itself. An
    /// empty layer is never reported: a search whose frontier empties simply
    /// ends.
    pub(crate) fn dag_layers(
        &self,
        origin: NodeId,
        on_layer: impl FnMut(Layer<'_>) -> Result<bool>,
    ) -> Result<Dag> {
        self.walk(origin, None, |_, _| Ok(false), on_layer)
    }

    /// The layered search's one body. [`Self::dag`] passes its per-node
    /// `stop` and a no-op layer channel; [`Self::dag_layers`] passes a no-op
    /// `stop` and its layer channel — each entry point carries exactly one
    /// stopping protocol.
    fn walk(
        &self,
        origin: NodeId,
        target: Option<NodeId>,
        mut stop: impl FnMut(NodeId, u32) -> Result<bool>,
        mut on_layer: impl FnMut(Layer<'_>) -> Result<bool>,
    ) -> Result<Dag> {
        let mut grown = Grown::new(origin, self.all);
        let mut stopped = stop(origin, 0)?;
        let mut halted = on_layer(grown.dag.layer(&[origin]))?;
        while !stopped && !halted && grown.depth < self.max {
            stopped = self.grow(&mut grown, target, &mut stop)?;
            // The layer is complete (or, for a first-predecessor search
            // stopped inside it, final for every node it reached).
            // An empty layer reports nothing: the search simply ends.
            if grown.frontier.is_empty() {
                break;
            }
            halted = on_layer(grown.dag.layer(&grown.frontier))?;
        }
        Ok(grown.dag)
    }

    /// Expand `grown`'s frontier by one layer: each frontier node once,
    /// the layer it reaches becoming the new frontier. Returns whether
    /// `stop` fired on a node of the new layer; a first-predecessor search
    /// (`all` unset) ends the layer at that node. The one layer step,
    /// shared by [`Self::walk`] and the bidirectional
    /// [`Self::for_each_all_shortest_trail`].
    fn grow(
        &self,
        grown: &mut Grown,
        target: Option<NodeId>,
        stop: &mut impl FnMut(NodeId, u32) -> Result<bool>,
    ) -> Result<bool> {
        let next_depth = grown.depth + 1;
        let mut next = Vec::new();
        let mut stopped = false;
        for &cur in &grown.frontier {
            // A non-origin frontier node reached during an open fan
            // (`target == None`) is reported in its layer as a potential
            // endpoint, but may only expand further if it is admitted as
            // an interior node.
            if grown.depth > 0 && !self.admits_interior(cur)? {
                continue;
            }
            self.each_hop(cur, |n, rid| {
                if Some(rid) == self.skip {
                    return Ok(());
                }
                let discovered = grown.dag.record_arrival(cur, n, rid, next_depth, || {
                    Ok(target.is_none_or(|t| n == t) || self.admits_interior(n)?)
                })?;
                if discovered {
                    next.push(n);
                    stopped |= stop(n, next_depth)?;
                }
                Ok(())
            })?;
            if stopped && !self.all {
                break;
            }
        }
        grown.frontier = next;
        grown.depth = next_depth;
        grown.frontier_edges.clear();
        Ok(stopped)
    }

    /// Stream every shortest trail from `start` to `end` (distinct nodes) of
    /// at most `max` relationships lazily from the bidirectional layered DAGs
    /// without materializing `heads`, `tails`, or their product
    /// `Vec<Vec<RelId>>` (ADR-0555, ADR-0601). Order is unspecified; stops
    /// immediately when `on_trail` returns `Ok(true)`.
    ///
    /// Precondition: `start` ≠ `end`, `min` ≤ 1, `all` set, no `skip`; a
    /// violating caller gets an internal error.
    pub(crate) fn for_each_all_shortest_trail(
        &self,
        start: NodeId,
        end: NodeId,
        on_trail: impl FnMut(&[RelId]) -> Result<bool>,
    ) -> Result<bool> {
        let Some((from_start, from_end, meets)) = self.all_shortest_meet(start, end)? else {
            return Ok(false);
        };
        self.stream_join_at(&from_start, &from_end, &meets, on_trail)
    }

    /// Test helper collecting [`Self::for_each_all_shortest_trail`] into a
    /// `Vec<Vec<RelId>>`.
    #[cfg(test)]
    pub(crate) fn all_shortest_trails(
        &self,
        start: NodeId,
        end: NodeId,
    ) -> Result<Vec<Vec<RelId>>> {
        let mut out = Vec::new();
        self.for_each_all_shortest_trail(start, end, |trail| {
            out.push(trail.to_vec());
            Ok(false)
        })?;
        Ok(out)
    }

    /// Count every shortest trail from `start` to `end` (distinct nodes) of at
    /// most `max` relationships without enumerating a single trail: runs the
    /// same bidirectional layered BFS as [`Self::all_shortest_trails`] and
    /// sums `ways_start[at] * ways_end[at]` across the meeting nodes in
    /// `O(|V_dag| + |E_dag|)`.
    pub(crate) fn all_shortest_count(&self, start: NodeId, end: NodeId) -> Result<CountOutcome> {
        let Some((from_start, from_end, meets)) = self.all_shortest_meet(start, end)? else {
            return Ok(CountOutcome::None);
        };
        let depth = from_start.depth + from_end.depth;
        let mut start_memo = IdMap::default();
        let mut end_memo = IdMap::default();
        let mut start_charge = WorkspaceCharge::empty();
        let mut end_charge = WorkspaceCharge::empty();
        let mut total: u128 = 0;
        for &at in &meets {
            debug_assert_eq!(
                from_start.dag.depth(at).unwrap_or(0) + from_end.dag.depth(at).unwrap_or(0),
                depth
            );
            let Some(heads) =
                from_start
                    .dag
                    .count_ways(self.graph, at, &mut start_memo, &mut start_charge)?
            else {
                return Ok(CountOutcome::Overflow);
            };
            let Some(tails) =
                from_end
                    .dag
                    .count_ways(self.graph, at, &mut end_memo, &mut end_charge)?
            else {
                return Ok(CountOutcome::Overflow);
            };
            let Some(prod) = heads.checked_mul(tails) else {
                return Ok(CountOutcome::Overflow);
            };
            let Some(sum) = total.checked_add(prod) else {
                return Ok(CountOutcome::Overflow);
            };
            total = sum;
        }
        if total == 0 {
            Ok(CountOutcome::None)
        } else {
            Ok(CountOutcome::Some(ShortestCount {
                depth,
                count: total,
            }))
        }
    }

    /// Shared bidirectional layered BFS meet for [`Self::all_shortest_trails`]
    /// and [`Self::all_shortest_count`].
    fn all_shortest_meet(
        &self,
        start: NodeId,
        end: NodeId,
    ) -> Result<Option<(Grown, Grown, Vec<NodeId>)>> {
        if start == end || self.min > 1 || !self.all || self.skip.is_some() {
            // A caller bug, not a data condition: past these the trails
            // would be silently wrong, so the precondition fails loudly in
            // release too.
            return Err(relate_core::Error::internal(
                "all_shortest_trails needs distinct ends, min_hops <= 1 and an all-path search",
            ));
        }
        let back = self.reversed();
        let mut from_start = Grown::new(start, true);
        let mut from_end = Grown::new(end, true);
        loop {
            if from_start.frontier.is_empty() || from_end.frontier.is_empty() {
                return Ok(None);
            }
            // The next layer's meet would make a trail this long.
            let next = u64::from(from_start.depth) + u64::from(from_end.depth) + 1;
            if next > u64::from(self.max) {
                return Ok(None);
            }
            let start_first = self.growth.prefers_front(|| {
                super::cheaper_frontier(
                    (
                        from_start.layer_edges(self),
                        from_start.frontier.len(),
                        from_start.depth,
                    ),
                    (
                        from_end.layer_edges(&back),
                        from_end.frontier.len(),
                        from_end.depth,
                    ),
                )
            });
            let meets = if start_first {
                self.grow_to_meets(&mut from_start, &from_end)?
            } else {
                back.grow_to_meets(&mut from_end, &from_start)?
            };
            if !meets.is_empty() {
                return Ok(Some((from_start, from_end, meets)));
            }
        }
    }

    /// Grow `side` one all-path layer and return the new layer's nodes the
    /// `other` side already holds.
    fn grow_to_meets(&self, side: &mut Grown, other: &Grown) -> Result<Vec<NodeId>> {
        self.grow(side, Some(other.dag.origin()), &mut |_, _| Ok(false))?;
        Ok(side
            .frontier
            .iter()
            .copied()
            .filter(|&n| other.dag.holds(n))
            .collect())
    }

    /// Stream the start-to-end trails through `meets` lazily: per node,
    /// every start-side chain (`start -> at`) joined with every end-side
    /// chain (`at -> end`) in one reusable `Vec<RelId>` buffer, stopping
    /// immediately when `on_trail` returns `Ok(true)` (ADR-0555).
    fn stream_join_at(
        &self,
        from_start: &Grown,
        from_end: &Grown,
        meets: &[NodeId],
        mut on_trail: impl FnMut(&[RelId]) -> Result<bool>,
    ) -> Result<bool> {
        let mut trail = Vec::with_capacity((from_start.depth + from_end.depth) as usize);
        for &at in meets {
            let halted = from_start.dag.for_each_trail_ordered(
                self.graph,
                at,
                TrailOrder::OriginFirst,
                |head| {
                    trail.clear();
                    trail.extend_from_slice(head);
                    let head_len = trail.len();
                    from_end.dag.for_each_trail_ordered(
                        self.graph,
                        at,
                        TrailOrder::TargetFirst,
                        |tail| {
                            trail.truncate(head_len);
                            trail.extend_from_slice(tail);
                            note_streamed_trail();
                            on_trail(&trail)
                        },
                    )
                },
            )?;
            if halted {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The shortest closed trails through `s`, of length 1 to `max`: a first
    /// relationship `r` out of `s`, then a shortest way back to `s` that
    /// avoids `r`. A single first-arrival BFS from `s` would miss an
    /// undirected cycle that closes between two first-hop branches (a
    /// triangle) and could return over the relationship it left by
    /// (ADR-0186 Consequences). Once a length is found, later searches are
    /// capped at it (ties, with `self.all`) or below it.
    pub(crate) fn closed(&self, s: NodeId) -> Result<Vec<Vec<RelId>>> {
        let mut firsts = self.hops(s)?;
        // Self-loops first: no closed trail is shorter.
        firsts.sort_by_key(|&(x, _)| x != s);
        // The longest closed trail still wanted.
        let mut cap = self.max;
        let mut out: Vec<Vec<RelId>> = Vec::new();
        for (x, first) in firsts {
            if cap == 0 {
                break;
            }
            if x != s && !self.admits_interior(x)? {
                continue;
            }
            let back = Search {
                max: cap - 1,
                skip: Some(first),
                ..self.clone()
            };
            let rests = back
                .walk(x, Some(s), |n, _| Ok(n == s), |_| Ok(false))?
                .trails(self.graph, s)?;
            let Some(len) = rests.first().map(|rest| rest.len() + 1) else {
                continue;
            };
            if out.first().is_some_and(|t| t.len() > len) {
                out.clear();
            }
            out.extend(
                rests
                    .into_iter()
                    .map(|rest| std::iter::once(first).chain(rest).collect::<Vec<_>>()),
            );
            cap = if self.all { len as u32 } else { len as u32 - 1 };
        }
        Ok(out)
    }

    /// Count the shortest closed trails through `s` of length 1 to `max`
    /// without reconstructing any trail: mirrors [`Self::closed`], summing
    /// DAG ways back to `s` for each first hop at the minimum closed length.
    pub(crate) fn closed_count(&self, s: NodeId) -> Result<CountOutcome> {
        let mut firsts = self.hops(s)?;
        firsts.sort_by_key(|&(x, _)| x != s);
        let mut cap = self.max;
        let mut best_depth: Option<u32> = None;
        let mut total: u128 = 0;
        let mut memo = IdMap::default();
        let mut charge = WorkspaceCharge::empty();
        for (x, first) in firsts {
            if cap == 0 {
                break;
            }
            if x != s && !self.admits_interior(x)? {
                continue;
            }
            let back = Search {
                max: cap - 1,
                skip: Some(first),
                ..self.clone()
            };
            let dag = back.walk(x, Some(s), |n, _| Ok(n == s), |_| Ok(false))?;
            let Some(rest_depth) = dag.depth(s) else {
                continue;
            };
            let len = rest_depth + 1;
            let ways = if self.all {
                memo.clear();
                match dag.count_ways(self.graph, s, &mut memo, &mut charge)? {
                    Some(w) => w,
                    None => return Ok(CountOutcome::Overflow),
                }
            } else {
                1
            };
            if best_depth.is_some_and(|d| d > len) {
                best_depth = Some(len);
                total = 0;
            }
            if best_depth.is_none() || best_depth == Some(len) {
                best_depth = Some(len);
                match total.checked_add(ways) {
                    Some(sum) => total = sum,
                    None => return Ok(CountOutcome::Overflow),
                }
            }
            cap = if self.all { len } else { len - 1 };
        }
        match best_depth {
            Some(depth) if total > 0 => Ok(CountOutcome::Some(ShortestCount {
                depth,
                count: if self.all { total } else { 1 },
            })),
            _ => Ok(CountOutcome::None),
        }
    }

    /// Length of the shortest closed trail through `s` within `1..=self.max`,
    /// given `s`'s already-read outgoing hops `firsts`. Stops immediately at
    /// length 1 when any self-loop is present (no back-search) and tightens
    /// the depth cap after each shorter closed trail is found.
    pub(crate) fn closed_min_length_from(
        &self,
        s: NodeId,
        firsts: &[(NodeId, RelId)],
    ) -> Result<Option<u32>> {
        if self.max == 0 {
            return Ok(None);
        }
        if firsts.iter().any(|&(x, _)| x == s) {
            return Ok(Some(1));
        }
        let mut cap = self.max;
        let mut best_depth: Option<u32> = None;
        for &(x, first) in firsts {
            // No non-loop closed trail can be shorter than 2 relationships.
            if cap < 2 {
                break;
            }
            if !self.admits_interior(x)? {
                continue;
            }
            let back = Search {
                max: cap - 1,
                skip: Some(first),
                all: false,
                ..self.clone()
            };
            let dag = back.walk(x, Some(s), |n, _| Ok(n == s), |_| Ok(false))?;
            let Some(rest_depth) = dag.depth(s) else {
                continue;
            };
            let len = rest_depth + 1;
            best_depth = Some(len);
            cap = len - 1;
        }
        Ok(best_depth)
    }

    /// Length of the shortest closed trail through `s` within `1..=self.max`,
    /// reading `s`'s outgoing hops once.
    pub(crate) fn closed_min_length(&self, s: NodeId) -> Result<Option<u32>> {
        if self.max == 0 {
            return Ok(None);
        }
        let firsts = self.hops(s)?;
        self.closed_min_length_from(s, &firsts)
    }
}
