//! One routed pattern against one input row: the row's endpoint anchoring,
//! resolved once, picks the searches; each (start, end) partition binds
//! its selected trails the way the GPM walker does.

use std::cell::{Cell, OnceCell};
use std::rc::Rc;

use relate_core::{NodeId, RelId, Result, Value};
use relate_ir::{NodePattern, PathPattern};

use crate::ctx::ExecCtx;
use crate::exec::candidates::node_ok;
use crate::exec::gpm::{gpm_bind_node, unbounded_dfs_cap};
use crate::pattern_walk::{bind_path_names, bind_rel_stub_list, memoized_path_rung};
use crate::row::{Row, RowRung};
use crate::shortest::{path_from_trail, Search};

use super::super::sink::MatchedSink;
use super::anchor::Anchor;
use super::fan_drivers::FanSource;
use super::filters::{PathFilter, RouteFilters};
use super::guard::{Keep, Shape};
use super::k_select;
use super::ladder::LadderGate;
use super::qpp_filter::{bind_qpp_inner, QppFilters};
use super::rel_admission;
use super::trail_walk;
use super::RouteCaches;

/// How a (start, end) partition selects its trails, decided once per route
/// in [`Route::try_new`].
#[derive(Clone, Copy)]
pub(super) enum PartitionArm {
    /// An inline predicate filters the search: walk trails in ascending
    /// length and answer the first satisfying length.
    Filtered,
    /// A count selector: the length-class walk picks its `k`.
    Counted(Keep),
    /// The search's own trails.
    Plain,
}

/// One routed pattern evaluated against one input row.
pub(super) struct Route<'a> {
    pub(super) ctx: ExecCtx<'a>,
    path: &'a PathPattern,
    pub(super) row: &'a Row,
    pub(super) shape: Shape<'a>,
    pub(super) search: Search<'a, 'a>,
    /// The `WHERE` conjuncts, split by what they read. `path` is `Some`
    /// when a predicate filters the *search*: the route then walks trails
    /// in ascending length and answers the first length at which a trail
    /// satisfies it, instead of the one shortest trail. `pair` drops a
    /// same-node pair before 51N23 can reject it.
    pub(super) filters: RouteFilters<'a>,
    /// The partition's selection arm, from the selector and the filters.
    pub(super) arm: PartitionArm,
    /// The unbounded DFS cap memo — the route-granularity spelling of the
    /// walk memo `GpmCtx::unbounded_dfs_cap` takes: filled on the first
    /// unbounded filtered partition, read by every later one, so the rel
    /// table is enumerated once per route instead of once per partition.
    /// A bounded pattern never fills it.
    unbounded_cap: OnceCell<u32>,
    /// The trail rows' path-name rung memo — built from the first bound
    /// trail's row (every trail binds the same names against the one
    /// input row), one per route, stamped by every later trail.
    path_rung: Cell<Option<RowRung>>,
    /// The rows this route offered, whatever the sink did with them: the
    /// fan drivers' "did this layer produce a row" fact, read as a
    /// before/after around a layer.
    emitted: Cell<usize>,
    /// The consumer's halt cell — a probe's verdict, or the collecting
    /// sink's cap-full cell: raised once it needs no more rows, read only
    /// through [`Self::halted`]. Every sink has one, so it is not optional.
    pub(super) halt: &'a Cell<bool>,
    /// The pattern-tier route caches (see [`RouteCaches`]): the last
    /// start's reach set and the filtered endpoint sides, one carrier the
    /// route reads both through.
    pub(super) caches: &'a RouteCaches,
    /// Prepared boundary node filters for 1-hop QPPs, shared between the BFS
    /// interior predicate and endpoint admission checks.
    qpp_filters: Option<Rc<QppFilters<'a>>>,
}

impl Drop for Route<'_> {
    fn drop(&mut self) {
        let (walks, hops) = self.caches.tallies.take();
        crate::exec::count_neighbor_walks(walks);
        crate::exec::count_hop_expands(hops);
    }
}

impl PartitionArm {
    /// Choose the partition driver arm for `shape`, post-lowering path filter,
    /// and trail feed, or `None` when the route must decline to the walker.
    ///
    /// Declines:
    /// - any QPP shape carrying an unlowered whole-path filter;
    /// - a trail-free count selector under an unlowered whole-path filter
    ///   (trail-free counting cannot evaluate per-trail predicates);
    /// - a trail-materializing count selector under `Growth::Forward`
    ///   (`SHORTEST 1` / `ANY 1` normalized to `Count(Paths(1))`, which would
    ///   otherwise enter `ClassWalk`'s reversed end ball; `k > 1` is already
    ///   declined by `guard::route_shape`, while trail-free `counted.rs` /
    ///   `fold.rs` serve `Paths(1)` via forward BFS).
    fn decide(shape: &Shape<'_>, has_path_filter: bool, feed: TrailFeed) -> Option<Self> {
        if shape.qpp_inner.is_some() && has_path_filter {
            return None;
        }
        match (shape.selection.counted(), has_path_filter) {
            (Some(_), true) if feed == TrailFeed::TrailFree => None,
            (Some(_), _)
                if feed == TrailFeed::Materialized && !shape.growth().allows_backward() =>
            {
                None
            }
            (Some(keep), _) => Some(Self::Counted(keep)),
            (None, true) => Some(Self::Filtered),
            (None, false) => Some(Self::Plain),
        }
    }
}

/// Whether a route entry materializes individual trails (`try_new`) or only
/// consumes trail-free counts/lengths (`counted.rs`, `fold.rs`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TrailFeed {
    Materialized,
    TrailFree,
}

impl<'a> Route<'a> {
    /// The fallible constructor: `None` is the route declining the pattern
    /// — the decision happens here, before the sink exists in the caller's
    /// hands, so a declined pattern can never have had a row pushed into
    /// it. A pattern whose predicate the search cannot decide against the
    /// rows it binds enumerates instead.
    pub(super) fn try_new(
        ctx: ExecCtx<'a>,
        path: &'a PathPattern,
        row: &'a Row,
        shape: Shape<'a>,
        sink: &MatchedSink<'a, '_>,
        caches: &'a RouteCaches,
    ) -> Option<Self> {
        Self::try_new_with(
            ctx,
            path,
            row,
            shape,
            sink.residual(),
            sink.halt_cell(),
            caches,
            TrailFeed::Materialized,
        )
    }

    /// Construct a route from an explicit residual and halt cell, shared by
    /// the trail-emitting sink entry ([`Self::try_new`]) and the trail-free
    /// consumer-aware entry ([`super::counted`]).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn try_new_with(
        ctx: ExecCtx<'a>,
        path: &'a PathPattern,
        row: &'a Row,
        shape: Shape<'a>,
        residual: &'a crate::exec::pushdown::Residual<'a>,
        halt: &'a Cell<bool>,
        caches: &'a RouteCaches,
        feed: TrailFeed,
    ) -> Option<Self> {
        let mut filters = RouteFilters::split(path, &shape, residual);
        // The route's per-relationship admission (ADR-0776): the
        // pattern's own rel predicates plus the lowerable clause folds,
        // compiled once with one memo. The lowered conjuncts leave the
        // re-formed path filter — the admission answers them per
        // relationship during the search, and the sink's residual still
        // re-applies every clause conjunct to each emitted row — so a
        // filter that lowers entirely serves a plain partition instead
        // of the filtered trail walk.
        let prepared = rel_admission::prepare(ctx, path, &shape, row, caches, filters.path.take());
        filters.path = prepared.filter;
        let arm = PartitionArm::decide(&shape, filters.path.is_some(), feed)?;
        // A predicate the search cannot decide against the rows it binds
        // enumerates instead (see `predicates_decidable`). Check before
        // building the search or QPP closures so we never discard a built route.
        if let Some(filter) = filters.path.as_ref() {
            if !Self::predicates_decidable(path, &shape, row, filter) {
                return None;
            }
        }
        let growth = shape.growth();
        let (qpp_filters, interior, edges) = match shape.qpp_inner.as_ref() {
            Some(inner) => {
                let prepared =
                    super::qpp_filter::QppSearch::prepare(ctx, inner, shape.rel, row, caches);
                (Some(prepared.filters), prepared.interior, prepared.edges)
            }
            None => (None, None, None),
        };
        let rel = shape.rel;
        let search = Search {
            graph: ctx.graph,
            // LABS-801: the filter arrives resolved from the pattern-level
            // table; the clone shares its Arc, never re-resolves.
            types: shape.filter.types.clone(),
            dir: rel.direction,
            min: shape.min,
            max: shape.max.unwrap_or(u32::MAX),
            all: shape.selection.all(),
            skip: None,
            scratch: Default::default(),
            bfs: Some(&caches.bfs),
            interior,
            rels: prepared.admission,
            edges,
            is_reversed: false,
            growth,
            tallies: Some(&caches.tallies),
        };
        Some(Self {
            ctx,
            path,
            row,
            shape,
            search,
            filters,
            arm,
            halt,
            caches,
            qpp_filters,
            unbounded_cap: OnceCell::new(),
            path_rung: Cell::new(None),
            emitted: Cell::new(0),
        })
    }

    /// The route's unbounded DFS cap, resolved once — the
    /// [`unbounded_dfs_cap`] value this route's filtered partitions read
    /// when the pattern is unbounded, under the match mode the guard
    /// admitted ([`Shape::match_mode`], the admission fact's one home,
    /// `route_shape`): the live rel count for DIFFERENT RELATIONSHIPS, the
    /// sound bound of a trail that never revisits a relationship.
    fn memoized_unbounded_cap(&self) -> u32 {
        *self
            .unbounded_cap
            .get_or_init(|| unbounded_dfs_cap(self.ctx.graph, self.shape.match_mode))
    }

    /// Whether an inline predicate filters this route's search — the
    /// Whether this route evaluates an unlowered whole-path filter (either
    /// [`PartitionArm::Filtered`] or a filtered [`PartitionArm::Counted`]).
    /// Fan drivers read this so filtered routes never retire far nodes early
    /// on the first-layer spelling or enter the unfiltered batched sweep.
    pub(super) fn filtered(&self) -> bool {
        self.filters.path.is_some()
    }

    /// The fan drivers' productivity fact, the one home of the rule
    /// [`retires`](super::far_set::retires) reads: a level produced a row
    /// (`emitted` grew past `before`) and may end a first-layer spelling —
    /// never the origins' own level (`own_level`: its depth-0 layer carries
    /// the origin's closed trails or zero-length path, which a shorter open
    /// trail still beats), and never a filtered route, whose shortest
    /// *satisfying* trail can be longer than the layer's depth.
    pub(super) fn productive(&self, own_level: bool, before: usize) -> bool {
        !own_level && !self.filtered() && self.emitted() > before
    }

    /// The deepest length a trail walk explores: the one GPM bound policy
    /// — a bounded pattern keeps its written bound, an unbounded one takes
    /// the engine's unbounded DFS cap (`unbounded_dfs_cap`), the same
    /// ceiling the GPM walk's two spellings read (`pattern_walk::
    /// hop_bounds_with` for the var-length rel, the quantifier's
    /// `unwrap_or_else` for the quantified element), so a walk explores to
    /// the same depth the enumeration fallback would. The cap arm runs only
    /// for an unbounded pattern, so a bounded one never pays the rel-table
    /// enumeration behind the memo.
    pub(super) fn walk_max(&self) -> u32 {
        self.shape
            .max
            .unwrap_or_else(|| self.memoized_unbounded_cap())
    }

    /// Push every selected row into `out` as it is bound: the row's
    /// anchoring, resolved once, picks the searches. A pattern whose
    /// minimum exceeds its maximum matches nothing. Declining is the
    /// constructor's job ([`Route::try_new`]), never the run's: once a
    /// route exists, every row it binds is pushed. The run stops early
    /// once the sink is halted.
    pub(super) fn run(&self, out: &mut MatchedSink<'_, '_>) -> Result<()> {
        if self.search.min > self.search.max {
            return Ok(());
        }
        let anchor = self.anchor()?;
        #[cfg(test)]
        super::anchor::note_anchor(anchor.arm());
        match anchor {
            Anchor::Pair { starts, ends } => {
                self.each_of(starts.ids(), |s| {
                    self.each_of(ends.ids(), |e| self.pair_partition(s, e, out))
                })?;
            }
            Anchor::Fan { origins, way, far } => {
                self.fan_origins(&origins, way, far.as_ref(), out)?;
            }
            Anchor::Loop { starts } => {
                self.each_of(&starts, |s| self.pair_partition(s, s, out))?;
            }
        };
        Ok(())
    }

    /// Whether the search can decide every predicate it must evaluate, against
    /// the rows it binds: the input row plus the pattern's own variables (the
    /// start, the relationship, the end and the path).
    ///
    /// A predicate that also reads a variable a *later* pattern in the same
    /// `MATCH` binds is not decidable while the search runs. The route would
    /// pick the trail it cannot check and the caller's later predicate pass
    /// would then reject that already-chosen answer, hiding a longer trail
    /// that satisfies it — so [`Self::run`] declines such a pattern to
    /// enumeration, which applies the predicate to the complete row instead of
    /// guessing at a partial one.
    fn predicates_decidable(
        path: &PathPattern,
        shape: &Shape<'_>,
        row: &Row,
        filter: &PathFilter<'_>,
    ) -> bool {
        let mut probe = row.clone();
        // Text render: the probe row's names are String.
        let element_names: Vec<String> = [
            shape.start.variable.as_ref(),
            shape.rel.variable.as_ref(),
            shape.end.variable.as_ref(),
        ]
        .into_iter()
        .flatten()
        .map(|name| name.to_string())
        .collect();
        for name in element_names
            .into_iter()
            .chain(path.path_names().map(|name| name.to_string()))
        {
            if !probe.contains_key(&name) {
                probe.insert(name, Value::Null);
            }
        }
        filter.decidable_on(&probe)
    }

    pub(super) fn node_ok(&self, id: NodeId, np: &NodePattern, row: &Row) -> Result<bool> {
        let ExecCtx { graph, params, .. } = self.ctx;
        node_ok(graph, id, np, row, params)
    }

    /// The route's one per-candidate loop: tick the statement's
    /// cancellation window, then drive the candidate. The loop
    /// anchor, the fan arms and the pair product all ride it.
    pub(super) fn each_of(
        &self,
        ids: &[NodeId],
        mut f: impl FnMut(NodeId) -> Result<()>,
    ) -> Result<()> {
        for &id in ids {
            if self.halted() {
                break;
            }
            self.ctx.graph.cancel_tick()?;
            f(id)?;
        }
        Ok(())
    }

    /// Whether the consumer needs no more rows — the one reader of the
    /// halt cell, consulted at the loop heads that fan out.
    pub(super) fn halted(&self) -> bool {
        self.halt.get()
    }

    /// The input row with the start node bound, or `None` when `id` fails
    /// the start pattern.
    pub(super) fn bind_start(&self, id: NodeId) -> Result<Option<Row>> {
        self.bind_candidate(id, self.shape.start)
    }

    /// The input row with `id` bound as the endpoint `np`, or `None` when
    /// `id` fails the pattern or its binding — the one admission-then-bind
    /// spelling the start partition and the endpoint listing share.
    pub(super) fn bind_candidate(&self, id: NodeId, np: &NodePattern) -> Result<Option<Row>> {
        if !self.node_ok(id, np, self.row)? {
            return Ok(None);
        }
        let mut row = self.row.clone();
        Ok(gpm_bind_node(self.ctx.graph, np, id, &mut row).then_some(row))
    }

    /// Emit one `(s, e)` endpoint-pair partition (`s == e` self-pairs included).
    /// Distinct pairs check the last-start reachability cache before running the
    /// pair search; self-pairs skip the reach cache.
    fn pair_partition(&self, s: NodeId, e: NodeId, out: &mut MatchedSink<'_, '_>) -> Result<()> {
        let Some(srow) = self.bind_start(s)? else {
            return Ok(());
        };
        if s == e {
            return self.self_partition(s, &srow, out);
        }
        // A reachable end still takes the search below.
        if self.caches.reach.unreachable(&self.search, s, e)? {
            return Ok(());
        }
        self.distinct_partition(s, e, &srow, out, |offer| {
            self.search.for_each_pair_trail(s, e, offer)?;
            Ok(())
        })
    }

    /// Emit one `(s, e)` partition supplied by the shared fan driver.
    pub(super) fn fan_partition(
        &self,
        s: NodeId,
        e: NodeId,
        srow: &Row,
        out: &mut MatchedSink<'_, '_>,
        source: FanSource<'_>,
    ) -> Result<()> {
        match source {
            FanSource::SelfPair => self.self_partition(s, srow, out),
            FanSource::Layered { layer, far, way } => {
                self.distinct_partition(s, e, srow, out, |offer| {
                    layer.for_each_trail(self.ctx.graph, far, way.trail_order(), offer)?;
                    Ok(())
                })
            }
            FanSource::Swept { depth } => self.distinct_partition(s, e, srow, out, |offer| {
                let bounded = Search {
                    max: depth,
                    ..self.search.clone()
                };
                bounded.for_each_pair_trail(s, e, offer)?;
                Ok(())
            }),
        }
    }

    /// Emit one self-pair (`s == e`) partition through the route's arm.
    fn self_partition(&self, s: NodeId, srow: &Row, out: &mut MatchedSink<'_, '_>) -> Result<()> {
        self.dispatch_partition(s, s, srow, out, |out| {
            self.plain_self_partition(s, srow, out)
        })
    }

    /// Emit one distinct-pair (`s != e`) partition through the route's arm,
    /// streaming `Plain` trails from `stream_trails`.
    fn distinct_partition(
        &self,
        s: NodeId,
        e: NodeId,
        srow: &Row,
        out: &mut MatchedSink<'_, '_>,
        stream_trails: impl FnOnce(&mut dyn FnMut(&[RelId]) -> Result<bool>) -> Result<()>,
    ) -> Result<()> {
        self.dispatch_partition(s, e, srow, out, |out| {
            self.plain_distinct_partition(s, e, srow, out, stream_trails)
        })
    }

    /// Admit `(s, e)` against the end pattern and 51N23, then dispatch to
    /// `Filtered`, `Counted`, or the caller's `Plain` trail emitter.
    fn dispatch_partition(
        &self,
        s: NodeId,
        e: NodeId,
        srow: &Row,
        out: &mut MatchedSink<'_, '_>,
        emit_plain: impl FnOnce(&mut MatchedSink<'_, '_>) -> Result<()>,
    ) -> Result<()> {
        if !self.node_ok(e, self.shape.end, srow)? {
            return Ok(());
        }
        if self.common_end_dropped(s, e, srow)? {
            return Ok(());
        }
        match self.arm {
            PartitionArm::Filtered => self.feasible_partition(s, e, srow, out),
            PartitionArm::Counted(keep) => k_select::select_k(self, (s, e), srow, keep, out),
            PartitionArm::Plain => emit_plain(out),
        }
    }

    /// Whether the QPP's head and tail inner filters admit the pair — the
    /// pair's own fact, independent of any length. Ladders ask it through
    /// [`LadderGate`](super::ladder::LadderGate); the plain partition asks once.
    pub(super) fn qpp_endpoints_admitted(&self, head_at: NodeId, tail_at: NodeId) -> Result<bool> {
        let Some(filters) = self.qpp_filters.as_ref() else {
            return Ok(true);
        };
        filters.admits_pair(self.ctx, head_at, tail_at, self.row)
    }

    /// The unselected self-pair (`s == e`) partition: the zero-length path
    /// when `min == 0`, else every shortest closed trail through `s`.
    fn plain_self_partition(
        &self,
        s: NodeId,
        srow: &Row,
        out: &mut MatchedSink<'_, '_>,
    ) -> Result<()> {
        if self.search.min == 0 {
            self.offer_trail(s, s, &[], srow, out)?;
            return Ok(());
        }
        if !self.qpp_endpoints_admitted(s, s)? {
            return Ok(());
        }
        for trail in self.search.closed(s)? {
            if self.halted() {
                break;
            }
            self.offer_trail(s, s, &trail, srow, out)?;
        }
        Ok(())
    }

    /// The unselected distinct-pair (`s != e`) partition: admit the QPP
    /// endpoints once, then stream trails through `stream_trails` until
    /// exhausted or halted.
    fn plain_distinct_partition(
        &self,
        s: NodeId,
        e: NodeId,
        srow: &Row,
        out: &mut MatchedSink<'_, '_>,
        stream_trails: impl FnOnce(&mut dyn FnMut(&[RelId]) -> Result<bool>) -> Result<()>,
    ) -> Result<()> {
        if !self.qpp_endpoints_admitted(s, e)? {
            return Ok(());
        }
        let mut offer = |trail: &[RelId]| -> Result<bool> {
            if self.halted() {
                return Ok(true);
            }
            self.offer_trail(s, e, trail, srow, out)?;
            Ok(self.halted())
        };
        stream_trails(&mut offer)
    }

    /// 51N23 for the (s, e) partition: the spelling's runtime policy (a
    /// positive lower bound rejects a pair that resolves to one node; the
    /// zero-length path answers it when the bound is 0). `Ok(true)` when
    /// the policy would reject the pair but the MATCH's own WHERE drops it
    /// first, as live plans it ahead of the search — the partition emits
    /// nothing; the rejection itself is the `Err`.
    pub(super) fn common_end_dropped(&self, s: NodeId, e: NodeId, srow: &Row) -> Result<bool> {
        let policy = self.shape.spelling.common_end_nodes();
        let Err(rejection) = policy.reject(s, e, self.search.min) else {
            return Ok(false);
        };
        if let Some(pair) = &self.filters.pair {
            if pair.drops(self.ctx, self.shape.end, e, srow)? {
                return Ok(true);
            }
        }
        Err(rejection)
    }

    /// The predicate-filtered partition: walk trails from `s` in ascending
    /// length and answer the first length at which one satisfies the
    /// filter. A `shortestPath` answers the first such trail; an
    /// all-shortest selector answers every satisfying trail of that
    /// length. This is the only place a shortest path is *chosen* against
    /// a predicate, so `WHERE NONE(n IN nodes(p) …)` no longer hides the
    /// longer path that satisfies it.
    fn feasible_partition(
        &self,
        s: NodeId,
        e: NodeId,
        srow: &Row,
        out: &mut MatchedSink<'_, '_>,
    ) -> Result<()> {
        let max = self.walk_max();
        let mut walk = trail_walk::TrailWalk::new(self, s, e, srow);
        let mut gate = LadderGate::skipping_to_closed((s, e), self.shape.min, max);
        while let Some(length) = gate.next_with_closed(self, || walk.closed_min_length())? {
            if walk.any_of_length(length, out)? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Bind one trail the way `match_gpm_path` does: start node,
    /// relationship list, end node, then the path. `None` when the end
    /// node's binding refuses the pattern.
    pub(super) fn bind_trail(
        &self,
        s: NodeId,
        e: NodeId,
        trail: &[RelId],
        srow: &Row,
    ) -> Option<Row> {
        let graph = self.ctx.graph;
        let mut row = srow.clone();
        if let Some(name) = &self.shape.rel.variable {
            // the one trail-to-list binding spelling
            // (`bind_rel_stub_list`) — the walk's var-length arm and the
            // classic walker's `bind_trail` read the same
            row.insert(name.to_string(), bind_rel_stub_list(graph, trail));
        }
        if let Some(inner) = &self.shape.qpp_inner {
            bind_qpp_inner(&mut row, graph, inner, s, trail);
        }
        if !gpm_bind_node(graph, self.shape.end, e, &mut row) {
            return None;
        }
        // the one path-name binding spelling — the path is built inside
        // the lazy value builder, so an anonymous pattern (no path
        // name) pays nothing for the materialization. The append
        // stamps the route's memoized rung (pattern_walk's
        // `memoized_path_rung`): every trail binds the same names
        // against the one input row.
        let rung = memoized_path_rung(&self.path_rung, &row, self.path);
        bind_path_names(&mut row, self.path, &rung, || {
            Value::from_path(path_from_trail(graph, s, trail))
        });
        Some(row)
    }

    /// Whether `trail` passes this route's whole-path filter (`Ok(true)` when
    /// the route carries no whole-path filter). Used by [`super::k_select`]
    /// so counted selectors filter candidates before top-`k` retention.
    pub(super) fn passes_path_filter(
        &self,
        s: NodeId,
        e: NodeId,
        trail: &[RelId],
        srow: &Row,
    ) -> Result<bool> {
        let Some(filter) = &self.filters.path else {
            return Ok(true);
        };
        self.ctx.graph.cancel_tick()?;
        let Some(row) = self.bind_trail(s, e, trail, srow) else {
            return Ok(false);
        };
        filter.holds(self.ctx, &row)
    }

    /// Bind and push a trail whose whole-path filter has already been checked
    /// (for [`super::k_select`]'s retained heap winners, avoiding a second
    /// filter evaluation).
    pub(super) fn offer_verified_trail(
        &self,
        s: NodeId,
        e: NodeId,
        trail: &[RelId],
        srow: &Row,
        out: &mut MatchedSink<'_, '_>,
    ) -> Result<bool> {
        self.ctx.graph.cancel_tick()?;
        let Some(row) = self.bind_trail(s, e, trail, srow) else {
            return Ok(false);
        };
        out.offer(self.ctx, row, || trail.iter().copied().collect())?;
        self.note_emitted();
        Ok(true)
    }

    /// Bind one selected trail and push it onto the result — the one
    /// "offer this trail" spelling, shared by the unfiltered partition walk
    /// and the predicate-filtered trail walk
    /// ([`super::trail_walk::TrailWalk`]): the cancellation tick, the
    /// binding, the route's own predicate gate when it has one (a filtered
    /// route accepts only a trail that satisfies it), and the push. Returns
    /// whether a row was offered.
    ///
    /// The gate reads `self.filters.path` rather than taking it as an argument:
    /// the route stores the one filter its search runs under, and a caller
    /// passing its own would be a second spelling of that fact.
    pub(super) fn offer_trail(
        &self,
        s: NodeId,
        e: NodeId,
        trail: &[RelId],
        srow: &Row,
        out: &mut MatchedSink<'_, '_>,
    ) -> Result<bool> {
        self.ctx.graph.cancel_tick()?;
        let Some(row) = self.bind_trail(s, e, trail, srow) else {
            return Ok(false);
        };
        if let Some(filter) = &self.filters.path {
            if !filter.holds(self.ctx, &row)? {
                return Ok(false);
            }
        }
        out.offer(self.ctx, row, || trail.iter().copied().collect())?;
        self.note_emitted();
        Ok(true)
    }

    /// The rows this route has offered so far — the fan drivers' emission
    /// fact (see the `emitted` field).
    pub(super) fn emitted(&self) -> usize {
        self.emitted.get()
    }

    /// Record one emitted partition for fan-productivity tracking.
    pub(super) fn note_emitted(&self) {
        self.emitted.set(self.emitted.get() + 1);
    }
}
