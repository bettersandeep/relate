//! Exact nearest over the POINT index's Hilbert keys (REL8-3564, T50).
//!
//! [`NearestKeys`] keeps one ordered set `(curve key, node id)` beside the
//! R-tree, maintained by the same insert / remove hooks. [`NearestWalk`] is
//! a best-first refinement of the curve's cube hierarchy: a cube is a
//! contiguous key interval, its lower-bound distance comes from its real
//! span ([`Extent2::lower_bound`]), and the walk
//!
//! 1. pops the cube with the smallest bound;
//! 2. scans its interval when it holds few keys (or is one cell), exact-
//!    verifying every point against the statement's snapshot, else splits
//!    it into its `2^D` children and pushes the non-empty ones;
//! 3. emits the group of verified points at the smallest exact distance
//!    once every cube still queued is strictly farther.
//!
//! So the output is non-decreasing in exact distance, every group is a
//! whole tie group (ids ascending, the order a scan's stable sort gives),
//! and a window that is full after a group can stop: nothing later is
//! nearer or ties it. Exact by construction: pruning uses only a sound
//! lower bound; the emitted distance is the engine's own `distance_between`
//! over the snapshot's value.
//!
//! The walk answers only against a snapshot the index mirrors exactly: it
//! carries the write epoch it began under, and a changed epoch (a write
//! began, committed or aborted) or a verified value that differs from the
//! posted one makes it *degrade* — [`NearestWalk::step`] then emits every
//! label node farther than the last emitted group, in one unordered chunk
//! computed from the snapshot alone, and the consumer's window handles
//! them with no early stop.

use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, HashMap, HashSet};

use relate_core::{NodeId, PointValue, Result, Value};
use relate_names::{LabelId, PropKeyId};

use super::hilbert::{Cube, Extent2, CURVE_2D};
use super::point::PointIndex;
use crate::graph::{Extremum, Graph, LabelIdRange};

use crate::spatial::SRID_CARTESIAN_2D;
/// Diagnostic switch (experiment): `RELATE_POINT_NEAREST=off` builds no keys
/// and serves no nearest walk, leaving the pre-T50 path — the scan baseline
/// the harness measures against. Read once.
fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("RELATE_POINT_NEAREST").map_or(true, |v| v != "off"))
}

/// A cube holding at most this many keys is scanned, not split.
const LEAF_KEYS: usize = 16;
/// Out-of-extent posts that trigger a rebuild, as one per this many keys.
const REBUILD_ONE_IN: usize = 100;
/// ... and never below this many.
const REBUILD_FLOOR: usize = 64;

/// Whether a post of `(srid, x, y, z)` carries a curve key: finite,
/// Cartesian 2D, no height.
pub(super) fn keyable_post(srid: i32, x: f64, y: f64, z: Option<f64>) -> bool {
    keyable(srid, x, y, z)
}

fn keyable(srid: i32, x: f64, y: f64, z: Option<f64>) -> bool {
    srid == SRID_CARTESIAN_2D && x.is_finite() && y.is_finite() && z.is_none()
}

/// The curve keys of the posted points (see the module doc). `Unbuilt`
/// until the first seal or nearest query; edits then maintain `Built`.
#[derive(Debug, Default)]
pub(super) enum NearestKeys {
    #[default]
    Unbuilt,
    Built(Keys),
}

#[derive(Debug)]
pub(super) struct Keys {
    extent: Extent2,
    set: BTreeSet<(u64, NodeId)>,
    /// Posted points clamped to an edge cell (they lie outside the extent).
    out_of_extent: usize,
}

/// What the index posted that carries no key, kept always (also before
/// the keys are built) so servability is a counter test.
#[derive(Debug, Default)]
pub(super) struct KeyCensus {
    /// Posted points that are not [`keyable`].
    unkeyed: usize,
    /// The ones that are Cartesian-2D and finite but carry a height: their
    /// removal cannot recompute that from `pts`, so they are listed.
    height_conflicts: HashSet<NodeId>,
    /// Posted ids whose live version carries no point: deleted nodes, or
    /// nodes that lost the label or the value. Postings are a superset of
    /// the truth (every version, ADR-0018), so these linger until a GC;
    /// the walk skips them, and servability discounts them.
    ghosts: HashSet<NodeId>,
}

impl KeyCensus {
    pub(super) fn post(&mut self, id: NodeId, srid: i32, x: f64, y: f64, z: Option<f64>) {
        if keyable(srid, x, y, z) {
            return;
        }
        self.unkeyed += 1;
        if srid == SRID_CARTESIAN_2D && x.is_finite() && y.is_finite() {
            self.height_conflicts.insert(id);
        }
    }

    /// Account a removal; returns whether the removed point was keyed.
    pub(super) fn unpost(&mut self, id: NodeId, srid: i32, x: f64, y: f64) -> bool {
        if self.height_conflicts.remove(&id) {
            self.unkeyed -= 1;
            return false;
        }
        if !(srid == SRID_CARTESIAN_2D && x.is_finite() && y.is_finite()) {
            self.unkeyed -= 1;
            return false;
        }
        true
    }
}

impl NearestKeys {
    /// Build from the posted points: the extent from the keyable ones,
    /// every keyable one keyed. Idempotent rebuild; an index with no
    /// keyable point stays `Unbuilt`.
    pub(super) fn build(&mut self, pts: &HashMap<NodeId, (i32, f64, f64)>, census: &KeyCensus) {
        let keyed = |(id, (srid, x, y)): (&NodeId, &(i32, f64, f64))| {
            (keyable(*srid, *x, *y, None) && !census.height_conflicts.contains(id))
                .then_some((*id, [*x, *y]))
        };
        let Some(extent) = Extent2::around(pts.iter().filter_map(keyed).map(|(_, p)| p)) else {
            *self = NearestKeys::Unbuilt;
            return;
        };
        let mut out_of_extent = 0;
        let mut entries: Vec<(u64, NodeId)> = pts
            .iter()
            .filter_map(keyed)
            .map(|(id, p)| {
                let (key, clamped) = extent.key_of(p);
                out_of_extent += usize::from(clamped);
                (key, id)
            })
            .collect();
        entries.sort_unstable();
        *self = NearestKeys::Built(Keys {
            extent,
            set: entries.into_iter().collect(),
            out_of_extent,
        });
    }

    /// Key one more posted point (a no-op until built).
    pub(super) fn post(&mut self, id: NodeId, x: f64, y: f64) {
        if let NearestKeys::Built(keys) = self {
            let (key, clamped) = keys.extent.key_of([x, y]);
            keys.set.insert((key, id));
            keys.out_of_extent += usize::from(clamped);
        }
    }

    /// Unkey a point that [`KeyCensus::unpost`] reported keyed.
    pub(super) fn unpost(&mut self, id: NodeId, x: f64, y: f64) {
        if let NearestKeys::Built(keys) = self {
            let (key, clamped) = keys.extent.key_of([x, y]);
            if keys.set.remove(&(key, id)) {
                keys.out_of_extent -= usize::from(clamped);
            }
        }
    }

    fn built(&self) -> Option<&Keys> {
        match self {
            NearestKeys::Built(keys) => Some(keys),
            NearestKeys::Unbuilt => None,
        }
    }

    /// The extent policy's rebuild rule: too many posts clamped to an edge
    /// cell means the data outgrew the extent the keys were cut for.
    fn wants_rebuild(&self) -> bool {
        self.built().is_some_and(|k| {
            k.out_of_extent > REBUILD_FLOOR && k.out_of_extent * REBUILD_ONE_IN > k.set.len()
        })
    }

    #[cfg(test)]
    fn stats(&self) -> Option<(usize, usize)> {
        self.built().map(|k| (k.set.len(), k.out_of_extent))
    }
}

/// The counters the tests read.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct NearestStats {
    pub(crate) keys: usize,
    pub(crate) clamped: usize,
    pub(crate) posted: usize,
    pub(crate) ghosts: usize,
    pub(crate) unkeyed: usize,
}

/// A distance as an ordering key: distances are non-negative, so the bit
/// pattern orders like the number (`+inf` last).
fn order_bits(d: f64) -> u64 {
    d.to_bits()
}

#[derive(Debug)]
struct Frontier {
    /// Cubes by lower bound, nearest first: `(bound bits, level, start)`.
    cubes: BinaryHeap<Reverse<(u64, u32, u64)>>,
    /// Verified points by exact distance, then id.
    ready: BinaryHeap<Reverse<(u64, NodeId)>>,
    /// The distance (bits) of the last group emitted.
    last: Option<u64>,
}

#[derive(Debug)]
enum WalkState {
    Walking(Frontier),
    /// The index stopped mirroring the snapshot: one unordered chunk of
    /// every label node farther than `after` is still owed.
    Degraded {
        after: Option<u64>,
    },
    Done,
}

/// One ordered walk of a POINT index's nearest points at a snapshot.
#[derive(Debug)]
pub(crate) struct NearestWalk {
    pair: (LabelId, PropKeyId),
    ts: u64,
    epoch: u64,
    origin: PointValue,
    state: WalkState,
}

/// What one [`Graph::next_nearest_chunk`] step produced.
pub(crate) struct NearestChunk {
    pub(crate) ids: Vec<NodeId>,
}

impl NearestWalk {
    /// Whether a full window may stop after the chunk just taken: only a
    /// walk still in index order is sorted by distance.
    pub(crate) fn is_ordered(&self) -> bool {
        matches!(self.state, WalkState::Walking(_))
    }
}

impl Graph {
    /// The POINT index pair `(label, key)` when it can serve a nearest walk
    /// over `expected` label nodes: built keys, every posted point keyed,
    /// and the posted count equal to the label's node count (so no node of
    /// the label has a null or foreign `key` the walk would never meet).
    /// Rebuilds the keys first when the extent policy says so.
    pub(crate) fn nearest_pair(
        &self,
        label: &str,
        key: &str,
        expected: usize,
    ) -> Option<(LabelId, PropKeyId)> {
        if !enabled() {
            return None;
        }
        let pair = self.string_pair_id(label, key)?;
        if !self.drain_pair(&self.indexes.point_pairs, pair.0, pair.1) {
            return None;
        }
        let mut st = self.indexes.point_pairs.get_mut(&pair)?;
        st.refresh_nearest();
        st.nearest_servable(expected).then_some(pair)
    }

    /// Begin a nearest walk from `origin` (see [`Self::nearest_pair`]).
    /// `epoch` is the write epoch the caller read *before* checking that
    /// its view mirrors the base.
    pub(crate) fn nearest_walk(
        &self,
        pair: (LabelId, PropKeyId),
        origin: &PointValue,
        ts: u64,
        epoch: u64,
    ) -> Option<NearestWalk> {
        let st = self.indexes.point_pairs.get(&pair)?;
        st.record_nearest_read();
        let keys = st.nearest_keys()?;
        let root = CURVE_2D.root();
        let mut cubes = BinaryHeap::new();
        cubes.push(Reverse((
            order_bits(keys.extent.lower_bound(root, [origin.x, origin.y])),
            root.level,
            root.start,
        )));
        Some(NearestWalk {
            pair,
            ts,
            epoch,
            origin: origin.clone(),
            state: WalkState::Walking(Frontier {
                cubes,
                ready: BinaryHeap::new(),
                last: None,
            }),
        })
    }

    /// The next chunk of `walk`: the next tie group in exact distance
    /// order, or (degraded) the remainder; `None` once it is exhausted.
    pub(crate) fn next_nearest_chunk(
        &self,
        walk: &mut NearestWalk,
    ) -> Result<Option<NearestChunk>> {
        loop {
            match &mut walk.state {
                WalkState::Done => return Ok(None),
                WalkState::Degraded { after } => {
                    let after = *after;
                    walk.state = WalkState::Done;
                    let ids = self.degraded_remainder(walk, after);
                    return Ok((!ids.is_empty()).then_some(NearestChunk { ids }));
                }
                WalkState::Walking(_) => {}
            }
            let step = self.advance_frontier(walk)?;
            let WalkState::Walking(frontier) = &mut walk.state else {
                continue;
            };
            match step {
                Step::Group(bits, ids) => {
                    // A group read across a write is not trusted.
                    if self.write_epoch_snapshot() != walk.epoch {
                        let after = frontier.last;
                        walk.state = WalkState::Degraded { after };
                        continue;
                    }
                    frontier.last = Some(bits);
                    return Ok(Some(NearestChunk { ids }));
                }
                Step::Exhausted => {
                    walk.state = WalkState::Done;
                    return Ok(None);
                }
                Step::Stale => {
                    let after = frontier.last;
                    walk.state = WalkState::Degraded { after };
                }
            }
        }
    }

    /// Expand cubes until a group is ready, the walk is exhausted, or the
    /// snapshot no longer mirrors the index.
    fn advance_frontier(&self, walk: &mut NearestWalk) -> Result<Step> {
        let (pair, ts, epoch) = (walk.pair, walk.ts, walk.epoch);
        let origin = walk.origin.clone();
        let origin_xy = [origin.x, origin.y];
        let WalkState::Walking(frontier) = &mut walk.state else {
            return Ok(Step::Exhausted);
        };
        loop {
            if self.write_epoch_snapshot() != epoch {
                return Ok(Step::Stale);
            }
            let bound = frontier.cubes.peek().map_or(u64::MAX, |Reverse(c)| c.0);
            if let Some(&Reverse((d, _))) = frontier.ready.peek() {
                if d < bound || frontier.cubes.is_empty() {
                    let mut ids = Vec::new();
                    while let Some(&Reverse((next, id))) = frontier.ready.peek() {
                        if next != d {
                            break;
                        }
                        frontier.ready.pop();
                        ids.push(id);
                    }
                    return Ok(Step::Group(d, ids));
                }
            }
            let Some(Reverse((_, level, start))) = frontier.cubes.pop() else {
                return Ok(Step::Exhausted);
            };
            relate_core::tokens::poll()?;
            let mut raw: Vec<(NodeId, f64, f64)> = Vec::new();
            {
                let Some(st) = self.indexes.point_pairs.get(&pair) else {
                    return Ok(Step::Stale);
                };
                let Some(keys) = st.nearest_keys() else {
                    return Ok(Step::Stale);
                };
                let cube = Cube { level, start };
                let end = cube.end::<2>();
                let range = |a: u64, b: u64| keys.set.range((a, NodeId::MIN)..=(b, NodeId::MAX));
                let few = range(start, end).take(LEAF_KEYS + 1).count() <= LEAF_KEYS;
                if few || level == 0 {
                    raw.extend(
                        range(start, end)
                            .filter_map(|&(_, id)| st.posted_xy(id).map(|(x, y)| (id, x, y))),
                    );
                } else {
                    for child in CURVE_2D.children(cube) {
                        if range(child.start, child.end::<2>()).next().is_some() {
                            frontier.cubes.push(Reverse((
                                order_bits(keys.extent.lower_bound(child, origin_xy)),
                                child.level,
                                child.start,
                            )));
                        }
                    }
                }
            }
            crate::ctx::count_node_reads(raw.len() as u64);
            for (id, x, y) in raw {
                match self.verified_distance(pair, ts, id, (x, y), &origin) {
                    Verified::Distance(d) => frontier.ready.push(Reverse((order_bits(d), id))),
                    Verified::NotVisible => {}
                    Verified::Stale => return Ok(Step::Stale),
                }
            }
        }
    }

    /// `id`'s exact distance to `origin` over the value the snapshot holds.
    fn verified_distance(
        &self,
        pair: (LabelId, PropKeyId),
        ts: u64,
        id: NodeId,
        posted: (f64, f64),
        origin: &PointValue,
    ) -> Verified {
        let Some(Value::Point(p)) = self.labeled_prop_at(id, pair, ts, |_| true) else {
            // Not live with the label at `ts`, or no longer a point there.
            // A live node whose value is not a point would have a null
            // distance — the servability count rules those out, and a
            // race that creates one is caught by the epoch.
            return Verified::NotVisible;
        };
        if p.srid != SRID_CARTESIAN_2D
            || p.z.is_some()
            || p.x.to_bits() != posted.0.to_bits()
            || p.y.to_bits() != posted.1.to_bits()
        {
            return Verified::Stale;
        }
        match crate::spatial::distance_between(&p, origin) {
            Ok(Some(d)) if !d.is_nan() => Verified::Distance(d),
            _ => Verified::Stale,
        }
    }

    /// Every label node at `walk.ts` strictly farther than `after` (null
    /// distances included), ascending by id: the degraded remainder.
    fn degraded_remainder(&self, walk: &NearestWalk, after: Option<u64>) -> Vec<NodeId> {
        let (lid, kid) = walk.pair;
        let mut out = Vec::new();
        let mut cursor = None;
        let mut chunk = Vec::new();
        loop {
            self.next_label_chunk_in_bounds_at(
                lid,
                &mut cursor,
                LabelIdRange {
                    min: None,
                    max: None,
                    direction: Extremum::Min,
                },
                walk.ts,
                1024,
                &mut chunk,
            );
            if chunk.is_empty() {
                return out;
            }
            for &id in &chunk {
                let distance = match self.node_prop_id_at(id, walk.ts, kid) {
                    Some(Value::Point(p)) => crate::spatial::distance_between(&p, &walk.origin)
                        .ok()
                        .flatten(),
                    _ => None,
                };
                let farther = match (distance, after) {
                    (Some(d), Some(bits)) => order_bits(d) > bits,
                    _ => true,
                };
                if farther {
                    out.push(id);
                }
            }
        }
    }
}

enum Step {
    Group(u64, Vec<NodeId>),
    Exhausted,
    Stale,
}

enum Verified {
    Distance(f64),
    NotVisible,
    Stale,
}

impl PointIndex {
    /// Rebuild the keys when never built or when the extent policy says
    /// the data outgrew them.
    pub(super) fn refresh_nearest(&mut self) {
        if !enabled() {
            return;
        }
        if matches!(self.nearest, NearestKeys::Unbuilt) || self.nearest.wants_rebuild() {
            self.nearest.build(&self.pts, &self.census);
        }
    }

    /// Every posted point is keyed, and the live ones are exactly the
    /// label's nodes (so none holds a null or foreign value the walk
    /// would never meet).
    fn nearest_servable(&self, expected: usize) -> bool {
        self.census.unkeyed == 0
            && self.nearest.built().is_some_and(|k| {
                k.set.len() == self.pts.len()
                    && self.pts.len().checked_sub(self.census.ghosts.len()) == Some(expected)
            })
    }

    /// `id`'s live version holds no point (see [`KeyCensus::ghosts`]).
    pub(super) fn note_live(&mut self, id: NodeId, live: Option<&Value>) {
        if !matches!(live, Some(Value::Point(_))) && self.pts.contains_key(&id) {
            self.census.ghosts.insert(id);
        }
    }

    /// `id`'s postings were dropped: it is no longer a ghost.
    pub(super) fn note_removed(&mut self, id: NodeId) {
        self.census.ghosts.remove(&id);
    }

    #[cfg(test)]
    pub(crate) fn nearest_stats(&self) -> Option<NearestStats> {
        self.nearest.stats().map(|(keys, clamped)| NearestStats {
            keys,
            clamped,
            posted: self.pts.len(),
            ghosts: self.census.ghosts.len(),
            unkeyed: self.census.unkeyed,
        })
    }

    fn nearest_keys(&self) -> Option<&Keys> {
        self.nearest.built()
    }

    fn posted_xy(&self, id: NodeId) -> Option<(f64, f64)> {
        self.pts.get(&id).map(|&(_, x, y)| (x, y))
    }

    fn record_nearest_read(&self) {
        crate::graph::index_reads::CountedIndex::record_read(self);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use relate_test_support::rng::Rng;

    use super::*;

    fn index_of(n: usize, rng: &mut Rng) -> PointIndex {
        let mut st = PointIndex::default();
        for i in 0..n {
            super::super::point::point_insert(
                &mut st,
                i as NodeId,
                SRID_CARTESIAN_2D,
                rng.unit() * 1.0e6,
                rng.unit() * 1.0e6,
                None,
            );
        }
        super::super::DrainState::seal(&mut st);
        st
    }

    #[test]
    fn keys_follow_inserts_and_removals() {
        let mut rng = Rng(5);
        let mut st = index_of(500, &mut rng);
        assert_eq!(st.nearest_stats().unwrap().keys, 500);
        let stats = st.nearest_stats().unwrap();
        assert_eq!((stats.posted, stats.ghosts), (500, 0));
        super::super::point::point_insert(&mut st, 7, SRID_CARTESIAN_2D, 1.0, 2.0, None);
        assert_eq!(st.nearest_stats().unwrap().keys, 500, "a re-post replaces");
        super::super::point::point_insert(&mut st, 9_000, SRID_CARTESIAN_2D, 1.0e12, 2.0, None);
        let stats = st.nearest_stats().unwrap();
        assert_eq!((stats.keys, stats.clamped), (501, 1));
        super::super::DrainState::remove_node(&mut st, 9_000);
        let stats = st.nearest_stats().unwrap();
        assert_eq!((stats.keys, stats.clamped), (500, 0));
        // A geographic post is unkeyed and blocks serving until it leaves.
        super::super::point::point_insert(&mut st, 8, 4326, 1.0, 2.0, None);
        assert_eq!(st.nearest_stats().unwrap().unkeyed, 1);
        super::super::point::point_insert(&mut st, 8, SRID_CARTESIAN_2D, 1.0, 2.0, None);
        assert_eq!(st.nearest_stats().unwrap().unkeyed, 0);
        // A height on a 2D SRID is a conflict that survives a re-post of
        // other ids and clears when its own id is re-posted.
        super::super::point::point_insert(&mut st, 6, SRID_CARTESIAN_2D, 1.0, 2.0, Some(3.0));
        assert_eq!(st.nearest_stats().unwrap().unkeyed, 1);
        super::super::DrainState::remove_node(&mut st, 6);
        assert_eq!(st.nearest_stats().unwrap().unkeyed, 0);
    }

    /// Key maintenance cost against index size: the O(log n) claim.
    ///
    /// ```text
    /// cargo test -p relate-executor --release --lib profile_key_maintenance -- \
    ///     --ignored --nocapture --test-threads=1
    /// ```
    #[test]
    #[ignore = "profile: run explicitly with --ignored --nocapture"]
    fn profile_key_maintenance() {
        for n in [10_000usize, 100_000, 1_000_000] {
            let mut rng = Rng(11);
            let t = Instant::now();
            let mut st = index_of(n, &mut rng);
            let build = t.elapsed();
            let edits = 200_000usize;
            let mut with = std::time::Duration::ZERO;
            let t = Instant::now();
            for i in 0..edits {
                let id = (rng.below(n as u64)) as NodeId;
                super::super::point::point_insert(
                    &mut st,
                    id,
                    SRID_CARTESIAN_2D,
                    rng.unit() * 1.0e6,
                    rng.unit() * 1.0e6,
                    None,
                );
                let _ = i;
            }
            with += t.elapsed();
            // The same edits with the keys switched off (no Hilbert state):
            // the R-tree + map cost alone.
            let mut base = index_of(n, &mut Rng(11));
            base.nearest = NearestKeys::Unbuilt;
            let t = Instant::now();
            for _ in 0..edits {
                let id = (rng.below(n as u64)) as NodeId;
                super::super::point::point_insert(
                    &mut base,
                    id,
                    SRID_CARTESIAN_2D,
                    rng.unit() * 1.0e6,
                    rng.unit() * 1.0e6,
                    None,
                );
            }
            let without = t.elapsed();
            println!(
                "n={n:>8} build(keys+tree) {:>8.1} ms  re-post with keys {:>7.0} ns  without {:>7.0} ns  keys-only {:>6.0} ns",
                build.as_secs_f64() * 1e3,
                with.as_secs_f64() * 1e9 / edits as f64,
                without.as_secs_f64() * 1e9 / edits as f64,
                (with.as_secs_f64() - without.as_secs_f64()).max(0.0) * 1e9 / edits as f64,
            );
        }
    }
}
