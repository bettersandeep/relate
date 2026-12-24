//! One predicate-filtered trail walk of a partition — the sub-search
//! `Route::feasible_partition` walks over (route.rs). Split out at the
//! guard.rs precedent: a self-contained walker with its own state and
//! one entry point, so route.rs stays under the repo's 1k-line ceiling.
//! The walk is an explicit-stack machine (the class walk's `each_trail`
//! idiom, ADR-0758): one frame per level, so the native stack stays flat
//! over any trail length, and one unwind spelling — pop every level,
//! leave each non-root's opening hop — serves every exit.

use relate_core::{NodeId, RelId, Result};

use crate::row::Row;
use crate::UsedSet;

use super::super::sink::MatchedSink;
use super::route::Route;

/// One frame per level of the trail walk — the level's candidate hops and
/// the cursor into them. The trail and the used-set stay on the walk
/// (`enter`/`leave`); the frame's hop list is node-degree-bounded.
struct Level {
    hops: Vec<(NodeId, RelId)>,
    next: usize,
}

/// One predicate-filtered trail walk of a partition: the search frames it
/// walks over (the trail and the relationships it consumed) beside the
/// partition's endpoints, row and predicate. Bundled so the walk carries
/// the frame it extends and its buffers are allocated once per partition.
pub(super) struct TrailWalk<'r, 'a> {
    route: &'r Route<'a>,
    start: NodeId,
    end: NodeId,
    srow: &'r Row,
    trail: Vec<RelId>,
    used: UsedSet,
    /// Outgoing hops of `start`, read lazily once and shared between the
    /// self-pair closed-trail floor lookup and every positive length step.
    start_hops: Option<Vec<(NodeId, RelId)>>,
}

impl<'r, 'a> TrailWalk<'r, 'a> {
    /// The walk's one construction: the partition's endpoints, start row and
    /// predicate, with the trail and used-set buffers empty.
    pub(super) fn new(route: &'r Route<'a>, start: NodeId, end: NodeId, srow: &'r Row) -> Self {
        Self {
            route,
            start,
            end,
            srow,
            trail: Vec::new(),
            used: UsedSet::default(),
            start_hops: None,
        }
    }

    fn start_hops(&mut self) -> Result<&[(NodeId, RelId)]> {
        if self.start_hops.is_none() {
            self.start_hops = Some(self.route.search.hops(self.start)?);
        }
        Ok(self.start_hops.as_deref().expect("just initialized"))
    }

    /// Length of the shortest closed trail through `start`, reusing the cached
    /// root hop list so a self-loop floor check pays no second expansion.
    pub(super) fn closed_min_length(&mut self) -> Result<Option<u32>> {
        if self.route.search.max == 0 {
            return Ok(None);
        }
        let _ = self.start_hops()?;
        let firsts = self.start_hops.as_deref().expect("just initialized");
        self.route.search.closed_min_length_from(self.start, firsts)
    }

    /// Enumerate the trails of exactly `length` relationships from the
    /// partition's start to its end under the search's direction, types,
    /// and relationship uniqueness, deciding the predicate at each completed
    /// trail. A satisfying trail is bound and pushed where it is found —
    /// no candidate is copied out of the walk, and with a single-path
    /// selector the walk stops at the first one. Returns whether any trail
    /// satisfied the predicate.
    ///
    /// Every level ticks the statement's cancellation window (ADR-0111),
    /// so a dense graph stays interruptible *inside* one length's
    /// enumeration instead of only at the next length's boundary.
    pub(super) fn any_of_length(
        &mut self,
        length: u32,
        out: &mut MatchedSink<'_, '_>,
    ) -> Result<bool> {
        let length = length as usize;
        // The root activation's entry: the cancellation window, then the
        // zero-length verdict through the one completion policy. The
        // root's node is the partition's start — the walk's own stored
        // endpoint, no parameter.
        self.route.ctx.graph.cancel_tick()?;
        if self.trail.len() == length {
            return self.offer_if_end(self.start, length, out);
        }
        let mut levels = vec![Level {
            hops: self.start_hops()?.to_vec(),
            next: 0,
        }];
        // The whole walk's one aggregate: whether any completed trail
        // satisfied — every exit answers it, so no per-level fold exists.
        let mut any_satisfied = false;
        loop {
            if self.route.halted() {
                break;
            }
            // The live level, borrowed once: its candidate read, its
            // exhausted retract, and its cursor advance all happen under
            // this one borrow — no second lookup for an invariant the
            // first already proved.
            let candidate = {
                let Some(level) = levels.last_mut() else {
                    break;
                };
                match level.hops.get(level.next).copied() {
                    Some(hop) => {
                        level.next += 1;
                        hop
                    }
                    // The level's candidates are exhausted.
                    None => {
                        self.retract(&mut levels);
                        continue;
                    }
                }
            };
            let (next, rid) = candidate;
            if !self.enter(rid) {
                continue;
            }
            // The child activation's entry: the cancellation window, then
            // either the completed-trail verdict or the deeper
            // enumeration.
            self.route.ctx.graph.cancel_tick()?;
            if self.trail.len() == length {
                let satisfied = self.offer_if_end(next, length, out)?;
                self.leave();
                any_satisfied |= satisfied;
                if satisfied && !self.route.shape.selection.all() {
                    // The recursive early return: the shared unwind below
                    // serves both exits.
                    break;
                }
                continue;
            }
            if !self.route.search.admits_interior(next)? {
                self.leave();
                continue;
            }
            let hops = self.route.search.hops(next)?;
            levels.push(Level { hops, next: 0 });
        }
        // The shared exit, serving every exit — a halt's break and the
        // single-path early return alike: the trail and the used-set hold
        // exactly the hops the levels opened, so clearing both is the
        // unwind's whole effect, taken without walking it hop by hop (the
        // mid-loop exhaustion pop keeps `retract`, where popping one level
        // and leaving one hop genuinely pair).
        self.trail.clear();
        self.used.clear();
        Ok(any_satisfied)
    }

    /// One level's exit rule, the one spelling every exit reads: pop the
    /// level, and leave the hop that opened it — the root opened none.
    fn retract(&mut self, levels: &mut Vec<Level>) {
        levels.pop();
        if !levels.is_empty() {
            self.leave();
        }
    }

    /// The completion policy, the one spelling both base cases read: a
    /// trail is answered only when it is exactly `length` long and its
    /// current node is the partition's end; anything else is no answer.
    fn offer_if_end(
        &mut self,
        at: NodeId,
        length: usize,
        out: &mut MatchedSink<'_, '_>,
    ) -> Result<bool> {
        if self.trail.len() == length && at == self.end {
            self.route
                .offer_trail(self.start, self.end, &self.trail, self.srow, out)
        } else {
            Ok(false)
        }
    }

    /// Extend the walk by one hop — the trail's order and the uniqueness set
    /// move together, in one place, so the walk has no second spot to
    /// keep in sync. `false` when the relationship is already consumed.
    fn enter(&mut self, rid: RelId) -> bool {
        if !self.used.insert(rid) {
            return false;
        }
        self.trail.push(rid);
        true
    }

    /// Undo one hop's extension — the hop most recently entered, which is
    /// the one every pop above leaves.
    fn leave(&mut self) {
        let rid = self.trail.pop().expect("a leave pairs an enter");
        self.used.remove(&rid);
    }
}
