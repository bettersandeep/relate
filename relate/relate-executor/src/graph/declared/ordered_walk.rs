//! A range index's postings in key order, one bucket at a time: the source
//! behind an `ORDER BY n.p … LIMIT` window that stops reading once it is
//! full (ADR-0853). A cursor, not a collection — each step copies one
//! bucket's ids under the pair's guard and releases it before any node
//! read, so transient memory is one bucket (ADR-0555).
//!
//! Postings are a superset of the truth (every version of every candidate,
//! deleted ids included), so each id is checked against the statement's
//! snapshot before it is offered: the node carries the label at `ts` and
//! its property still hashes to the bucket's key. A node posted under two
//! keys passes under exactly one — its snapshot value's — so no id is
//! offered twice. The walk answers only when the order map is complete and
//! both its ends are the same `Int` or `String` key variant
//! ([`RangeIndex::answers_extremum`]), the one condition under which the
//! key order is the `ORDER BY` order.

use std::cmp::Ordering;

use relate_core::{NodeId, Value};

use super::order::{order_key, Extremum, OrderKey, Postings};
use crate::graph::*;

/// Optional starting cursor for an [`OrderedPostedWalk`].
///
/// Only `Int` and `String` values that match the index's single-variant key
/// family seed the walk; any other value falls back to [`Self::Open`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum OrderedWalkStart {
    /// Start at the index's `extremum` end (first key for `Min`, last for `Max`).
    Open,
    /// Start strictly past the given key (`>` for `Min`, `<` for `Max`).
    Exclusive(Value),
    /// Start at or past the given key (`>=` for `Min`, `<=` for `Max`).
    Inclusive(Value),
}

impl OrderedWalkStart {
    /// Build a cursor from a comparison bound when `value` belongs to a
    /// single-variant key family (`Int` or `String`) an extremum-capable range
    /// index can seek from.
    pub(crate) fn from_bound(value: Value, inclusive: bool) -> Option<Self> {
        match value {
            Value::Int(_) | Value::String(_) => Some(if inclusive {
                Self::Inclusive(value)
            } else {
                Self::Exclusive(value)
            }),
            _ => None,
        }
    }

    /// The bound's `(value, inclusive)` parts, or `None` when [`Self::Open`].
    fn parts(&self) -> Option<(&Value, bool)> {
        match self {
            Self::Open => None,
            Self::Exclusive(v) => Some((v, false)),
            Self::Inclusive(v) => Some((v, true)),
        }
    }

    /// Whether `self` and `other` agree on their single-variant extremum key
    /// family (`Int` or `String`), or at least one end is [`Self::Open`].
    pub(crate) fn same_family(&self, other: &Self) -> bool {
        match (self.parts(), other.parts()) {
            (Some((a, _)), Some((b, _))) => match (order_key(a), order_key(b)) {
                (Some(ak), Some(bk)) => ak.same_extremum_family(&bk),
                _ => false,
            },
            _ => true,
        }
    }

    /// Resolve this bound into a [`WalkCursor`], or `None` if its value has no
    /// order key.
    fn to_cursor(&self) -> Option<WalkCursor> {
        match self.parts() {
            None => Some(WalkCursor::Open),
            Some((v, false)) => Some(WalkCursor::Exclusive(order_key(v)?)),
            Some((v, true)) => Some(WalkCursor::Inclusive(order_key(v)?)),
        }
    }

    /// The tighter of two non-open cursors toward `direction`:
    /// - `Extremum::Min` keeps the larger lower bound (`Exclusive` beats
    ///   `Inclusive` on equal keys).
    /// - `Extremum::Max` keeps the smaller upper bound (`Exclusive` beats
    ///   `Inclusive` on equal keys).
    ///
    /// Returns `None` when the two bounds belong to different value families
    /// (e.g. `Int` vs `String`), signaling the caller to fall back to `Open`.
    pub(crate) fn tighter(self, other: Self, direction: Extremum) -> Option<Self> {
        let Some((a_val, a_inc)) = self.parts() else {
            return Some(other);
        };
        let Some((b_val, b_inc)) = other.parts() else {
            return Some(self);
        };
        let cmp = match (a_val, b_val) {
            (Value::Int(a), Value::Int(b)) => a.cmp(b),
            (Value::String(a), Value::String(b)) => a.cmp(b),
            _ => return None,
        };
        let prefer_other = match (direction, cmp) {
            (Extremum::Min, Ordering::Less) | (Extremum::Max, Ordering::Greater) => true,
            (Extremum::Min, Ordering::Greater) | (Extremum::Max, Ordering::Less) => false,
            (_, Ordering::Equal) => a_inc && !b_inc,
        };
        Some(if prefer_other { other } else { self })
    }
}

/// Internal cursor position or stop bound in a range index's key order.
enum WalkCursor {
    Open,
    Exclusive(OrderKey),
    Inclusive(OrderKey),
}

impl WalkCursor {
    fn step_parts(&self) -> (Option<&OrderKey>, bool) {
        match self {
            WalkCursor::Open => (None, false),
            WalkCursor::Exclusive(k) => (Some(k), false),
            WalkCursor::Inclusive(k) => (Some(k), true),
        }
    }

    fn key(&self) -> Option<&OrderKey> {
        self.step_parts().0
    }

    /// Whether `key` has not yet crossed this opposite-end stop bound when
    /// stepping in `direction`.
    fn admits_opposite(&self, key: &OrderKey, direction: Extremum) -> bool {
        let (Some(bound), inclusive) = self.step_parts() else {
            return true;
        };
        let ord = match direction {
            Extremum::Min => key.cmp(bound),
            Extremum::Max => bound.cmp(key),
        };
        match ord {
            Ordering::Less => true,
            Ordering::Equal => inclusive,
            Ordering::Greater => false,
        }
    }
}

/// One explicit position of an [`OrderedPostedWalk`]: either between key
/// buckets (`Between`) or paused mid-bucket after `after` (`MidBucket`).
enum WalkPosition {
    Between(WalkCursor),
    MidBucket { key: OrderKey, after: NodeId },
}

/// A position in one range index's key order at a snapshot.
pub(crate) struct OrderedPostedWalk {
    pair: (relate_names::LabelId, relate_names::PropKeyId),
    ts: u64,
    direction: Extremum,
    /// Where the next step begins.
    position: WalkPosition,
    /// Opposite-end bound where the walk stops (`WalkCursor::Open` for unbounded).
    stop: WalkCursor,
}

impl OrderedPostedWalk {
    /// Resume strictly past `key`.
    fn advance_past(&mut self, key: OrderKey) {
        self.position = WalkPosition::Between(WalkCursor::Exclusive(key));
    }

    /// Park inside `key`'s bucket right after `after` so the next chunk
    /// continues in ascending id order without re-copying earlier postings.
    fn park_in_bucket(&mut self, key: OrderKey, after: NodeId) {
        self.position = WalkPosition::MidBucket { key, after };
    }

    pub(super) fn pair(&self) -> (relate_names::LabelId, relate_names::PropKeyId) {
        self.pair
    }
}

/// What one step of an [`OrderedPostedWalk`] found.
pub(crate) enum WalkOutcome<T> {
    /// The next non-empty bucket's extracted value (live ids ascending by id
    /// for [`Graph::next_ordered_bucket_at`], or an extremum answer).
    Found(T),
    /// The key order (or bounded window) is exhausted.
    Exhausted,
    /// The index pair no longer exists (dropped mid-walk): the walk cannot
    /// say what it still owes, so it is neither exhausted nor resumable.
    Gone,
}

impl<T> WalkOutcome<T> {
    /// The walk's end policy, stated once: a found value is `Some`, an
    /// exhausted walk is `None`, a vanished index is the internal error.
    pub(crate) fn into_next(self) -> relate_core::Result<Option<T>> {
        match self {
            WalkOutcome::Found(value) => Ok(Some(value)),
            WalkOutcome::Exhausted => Ok(None),
            WalkOutcome::Gone => Err(gone_walk_error()),
        }
    }
}

/// The internal error a consumer raises for [`WalkOutcome::Gone`]: the one
/// spelling of a walk whose index vanished mid-read.
fn gone_walk_error() -> relate_core::Error {
    relate_core::Error::internal("the range index an ordered walk was reading no longer exists")
}

impl Graph {
    /// `(label, key)`'s declared range index pair when it can answer in key
    /// order (see the module doc) — the whole eligibility question of an
    /// [`OrderedPostedWalk`], so a caller that only asks it builds no walk.
    pub(crate) fn ordered_posted_pair(
        &self,
        label: &str,
        key: &str,
    ) -> Option<(relate_names::LabelId, relate_names::PropKeyId)> {
        let pair = self.string_pair_id(label, key)?;
        if !self.drain_range_pair(pair.0, pair.1) {
            return None;
        }
        self.indexes
            .range_pairs
            .get(&pair)?
            .answers_extremum()
            .then_some(pair)
    }

    /// A key walk for low-cardinality counts. Check the live label size,
    /// not posting counts: a mass deletion may leave many stale keys.
    pub(crate) fn repeated_key_walk(
        &self,
        label: &str,
        key: &str,
        ts: u64,
        total: u64,
    ) -> Option<OrderedPostedWalk> {
        let pair = self.ordered_posted_pair(label, key)?;
        let keys = self.indexes.range_pairs.get(&pair)?.order.len() as u64;
        if keys > total / 4 {
            return None;
        }
        self.ordered_posted_walk_from(label, key, Extremum::Min, ts, OrderedWalkStart::Open)
    }

    /// A walk over `(label, key)`'s declared range index in ascending (or
    /// `Max`-first) key order at `ts`. `None` when the store has no such
    /// index or it cannot answer in key order (see the module doc); never
    /// builds a pair.
    #[cfg(test)]
    pub(crate) fn ordered_posted_walk_at(
        &self,
        label: &str,
        key: &str,
        direction: Extremum,
        ts: u64,
    ) -> Option<OrderedPostedWalk> {
        self.ordered_posted_walk_from(label, key, direction, ts, OrderedWalkStart::Open)
    }

    /// [`Self::ordered_posted_pair`] gated to the latest committed snapshot
    /// (`ts`): `RangeIndex::reconcile_live` restates the `unposted` (`NaN` /
    /// unpostable value) trust mark from the live version only, so an ordered
    /// walk is only exact when `ts == self.commit_ts()` and no write window is
    /// open — checked both before and after draining the dirty set to close
    /// the concurrent-commit race (REL8-4655).
    fn ordered_posted_pair_at(
        &self,
        label: &str,
        key: &str,
        ts: u64,
    ) -> Option<(relate_names::LabelId, relate_names::PropKeyId)> {
        if self.in_write_window() || ts != self.commit_ts() {
            return None;
        }
        let pair = self.ordered_posted_pair(label, key)?;
        if self.in_write_window() || ts != self.commit_ts() {
            return None;
        }
        Some(pair)
    }

    /// A walk over `(label, key)`'s declared range index starting from `start`
    /// (falling back to [`OrderedWalkStart::Open`] if `start`'s key variant
    /// does not match the index's single-variant key family).
    pub(crate) fn ordered_posted_walk_from(
        &self,
        label: &str,
        key: &str,
        direction: Extremum,
        ts: u64,
        start: OrderedWalkStart,
    ) -> Option<OrderedPostedWalk> {
        let walk = self.ordered_posted_walk_unrecorded(label, key, direction, ts, start)?;
        self.record_walk_read(&walk);
        Some(walk)
    }

    /// Charge `walk`'s index as read: the read [`Self::ordered_posted_walk_from`]
    /// records at construction, for a walk built by
    /// [`Self::ordered_posted_walk_unrecorded`] whose first read comes later.
    pub(crate) fn record_walk_read(&self, walk: &OrderedPostedWalk) {
        self.record_range_read(walk.pair.0, walk.pair.1);
    }

    /// [`Self::ordered_posted_walk_from`] without the index-read record: a
    /// caller that builds the walk at statement open and reads from it only
    /// if the arm opens records the read itself ([`Self::record_walk_read`]).
    pub(crate) fn ordered_posted_walk_unrecorded(
        &self,
        label: &str,
        key: &str,
        direction: Extremum,
        ts: u64,
        start: OrderedWalkStart,
    ) -> Option<OrderedPostedWalk> {
        let pair = self.ordered_posted_pair_at(label, key, ts)?;
        let cursor = start
            .to_cursor()
            .filter(|c| match c.key() {
                None => true,
                Some(k) => self
                    .indexes
                    .range_pairs
                    .get(&pair)
                    .is_some_and(|st| st.cursor_matches_variant(k)),
            })
            .unwrap_or(WalkCursor::Open);
        Some(OrderedPostedWalk {
            pair,
            ts,
            direction,
            position: WalkPosition::Between(cursor),
            stop: WalkCursor::Open,
        })
    }

    /// Strict bounded twin of [`Self::ordered_posted_walk_from`]: walks
    /// `[lower, upper]` from the `direction` end and stops at the opposite end.
    /// Declines (`None`) when either bound cannot convert to an [`OrderKey`] or
    /// either bound's variant does not match the index's single-variant key
    /// family.
    pub(crate) fn ordered_posted_walk_in_window(
        &self,
        label: &str,
        key: &str,
        direction: Extremum,
        ts: u64,
        lower: &OrderedWalkStart,
        upper: &OrderedWalkStart,
    ) -> Option<OrderedPostedWalk> {
        let walk =
            self.ordered_posted_walk_in_window_unrecorded(label, key, direction, ts, lower, upper)?;
        self.record_walk_read(&walk);
        Some(walk)
    }

    /// [`Self::ordered_posted_walk_in_window`] without recording the index read
    /// until the arm actually opens ([`Self::record_walk_read`]).
    pub(crate) fn ordered_posted_walk_in_window_unrecorded(
        &self,
        label: &str,
        key: &str,
        direction: Extremum,
        ts: u64,
        lower: &OrderedWalkStart,
        upper: &OrderedWalkStart,
    ) -> Option<OrderedPostedWalk> {
        let lower_cursor = lower.to_cursor()?;
        let upper_cursor = upper.to_cursor()?;
        let pair = self.ordered_posted_pair_at(label, key, ts)?;
        {
            let st = self.indexes.range_pairs.get(&pair)?;
            for bound in [&lower_cursor, &upper_cursor] {
                if let Some(k) = bound.key() {
                    if !st.cursor_matches_variant(k) {
                        return None;
                    }
                }
            }
        }
        let (cursor, stop) = match direction {
            Extremum::Min => (lower_cursor, upper_cursor),
            Extremum::Max => (upper_cursor, lower_cursor),
        };
        Some(OrderedPostedWalk {
            pair,
            ts,
            direction,
            position: WalkPosition::Between(cursor),
            stop,
        })
    }

    /// One step of `walk`: the next key inside its stop bound and what `read`
    /// takes of that key's postings. The pair's guard is held for the step
    /// only, never across node reads: the key and the read value are copied
    /// out under it. The one stepper both walk shapes ([`Self::advance_ordered_walk`]
    /// and [`Self::next_live_key_at`]) share; it does not move the cursor.
    fn step_key<R>(
        &self,
        walk: &OrderedPostedWalk,
        read: impl FnOnce(&Postings) -> R,
    ) -> WalkOutcome<(OrderKey, R)> {
        let Some(st) = self.indexes.range_pairs.get(&walk.pair) else {
            return WalkOutcome::Gone;
        };
        let (from, inclusive) = match &walk.position {
            WalkPosition::Between(cursor) => cursor.step_parts(),
            WalkPosition::MidBucket { key, .. } => (Some(key), false),
        };
        let Some((key, postings)) = st.step_from_bound(from, inclusive, walk.direction) else {
            return WalkOutcome::Exhausted;
        };
        if !walk.stop.admits_opposite(key, walk.direction) {
            return WalkOutcome::Exhausted;
        }
        WalkOutcome::Found((key.clone(), read(postings)))
    }

    /// Advance `walk` one key at a time until `on_step` produces `Some(v)` or
    /// the walk reaches its end/opposite stop. `read` takes what the walk
    /// needs of each key's postings under the pair's guard; `on_step` judges
    /// it outside the guard, so node reads never run under it.
    fn advance_ordered_walk_by<R, T>(
        &self,
        walk: &mut OrderedPostedWalk,
        read: impl Fn(&Postings) -> R,
        mut on_step: impl FnMut(&OrderKey, R) -> Option<T>,
    ) -> WalkOutcome<T> {
        loop {
            let (key, taken) = match self.step_key(walk, &read) {
                WalkOutcome::Found(step) => step,
                WalkOutcome::Exhausted => return WalkOutcome::Exhausted,
                WalkOutcome::Gone => return WalkOutcome::Gone,
            };
            let found = on_step(&key, taken);
            walk.advance_past(key);
            if let Some(value) = found {
                return WalkOutcome::Found(value);
            }
        }
    }

    /// [`Self::advance_ordered_walk_by`] over each bucket's ids copied out
    /// ascending: holds the pair's guard only to step and copy the ids.
    pub(super) fn advance_ordered_walk<T>(
        &self,
        walk: &mut OrderedPostedWalk,
        on_bucket: impl FnMut(&OrderKey, Vec<NodeId>) -> Option<T>,
    ) -> WalkOutcome<T> {
        self.advance_ordered_walk_by(walk, Postings::copy_ids, on_bucket)
    }

    /// The next key that has a live member at the walk's snapshot, and one
    /// such member, the lowest-id one (the member an id-ordered scan meets
    /// first); the walk moves past that key. A key's lowest posting is offered
    /// and only a stale one makes the walk recheck that key's other members in
    /// ascending id order. A key whose every posting is stale steps to its neighbor. Every posting
    /// inspected is charged as a node read, whichever way the call ends.
    pub(crate) fn next_live_key_at(&self, walk: &mut OrderedPostedWalk) -> WalkOutcome<NodeId> {
        let (pair, ts) = (walk.pair, walk.ts);
        let mut read = 0u64;
        // `Err(())`: the key's postings vanished between the step and the
        // recheck, which only a dropped index does — the walk's `Gone`.
        let stepped = self.advance_ordered_walk_by(walk, Postings::lowest, |key, lowest| {
            let mut live = |id: NodeId| {
                read += 1;
                self.holds_key_at(id, pair, ts, key)
            };
            if let Some(id) = lowest.filter(|&id| live(id)) {
                return Some(Ok(id));
            }
            // A stale lowest posting: this key's other members, copied under
            // the guard and probed after it is released.
            let ids = self
                .indexes
                .range_pairs
                .get(&pair)
                .and_then(|st| st.order.get(key).map(Postings::copy_ids));
            let Some(ids) = ids else {
                return Some(Err(()));
            };
            ids.into_iter()
                .find(|&id| Some(id) != lowest && live(id))
                .map(Ok)
        });
        crate::ctx::count_node_reads(read);
        match stepped {
            WalkOutcome::Found(Ok(id)) => WalkOutcome::Found(id),
            WalkOutcome::Found(Err(())) | WalkOutcome::Gone => WalkOutcome::Gone,
            WalkOutcome::Exhausted => WalkOutcome::Exhausted,
        }
    }

    /// The next non-empty bucket, its live ids ascending by id — the order a
    /// stable sort over the id-ordered scan gives ties — and the walk moved
    /// past it. A bucket whose every id is stale at `ts` steps to its
    /// neighbor.
    pub(crate) fn next_ordered_bucket_at(
        &self,
        walk: &mut OrderedPostedWalk,
    ) -> WalkOutcome<Vec<NodeId>> {
        let pair = walk.pair;
        let ts = walk.ts;
        self.advance_ordered_walk(walk, |key, ids| {
            let mut live: Vec<NodeId> = ids
                .into_iter()
                .filter(|id| self.holds_key_at(*id, pair, ts, key))
                .collect();
            if live.is_empty() {
                None
            } else {
                live.sort_unstable();
                Some(live)
            }
        })
    }

    /// Copy up to `cap` postings of `key` strictly after `after`, releasing
    /// the pair's guard before returning.
    fn copy_key_chunk(
        &self,
        pair: (relate_names::LabelId, relate_names::PropKeyId),
        key: &OrderKey,
        after: Option<NodeId>,
        cap: usize,
    ) -> WalkOutcome<(Vec<NodeId>, bool)> {
        let Some(st) = self.indexes.range_pairs.get(&pair) else {
            return WalkOutcome::Gone;
        };
        match st.order.get(key) {
            Some(p) => WalkOutcome::Found(p.copy_lowest_after(after, cap)),
            None => WalkOutcome::Exhausted,
        }
    }

    /// Up to `cap` live ids from the current or next non-empty bucket,
    /// ascending by id, without copying or probing the full tied bucket when
    /// `cap` is smaller.
    ///
    /// Resumable: when a tied bucket has more postings past the returned chunk,
    /// `walk` records the intra-bucket cursor and the next call continues from
    /// the next id of the same bucket before advancing to the next key. Keeps
    /// transient memory O(`cap`) (ADR-0555) even when a bucket holds millions
    /// of tied ids.
    pub(crate) fn next_ordered_chunk_at(
        &self,
        walk: &mut OrderedPostedWalk,
        cap: usize,
    ) -> WalkOutcome<Vec<NodeId>> {
        if cap == 0 {
            return WalkOutcome::Found(Vec::new());
        }
        let (pair, ts) = (walk.pair, walk.ts);
        loop {
            let (key, mut chunk, mut has_more) = match std::mem::replace(
                &mut walk.position,
                WalkPosition::Between(WalkCursor::Open),
            ) {
                WalkPosition::MidBucket { key, after } => {
                    match self.copy_key_chunk(pair, &key, Some(after), cap) {
                        WalkOutcome::Found((c, m)) => (key, c, m),
                        WalkOutcome::Exhausted => {
                            walk.advance_past(key);
                            continue;
                        }
                        WalkOutcome::Gone => return WalkOutcome::Gone,
                    }
                }
                WalkPosition::Between(cursor) => {
                    walk.position = WalkPosition::Between(cursor);
                    match self.step_key(walk, |p| p.copy_lowest_after(None, cap)) {
                        WalkOutcome::Found((key, (c, m))) => (key, c, m),
                        WalkOutcome::Exhausted => return WalkOutcome::Exhausted,
                        WalkOutcome::Gone => return WalkOutcome::Gone,
                    }
                }
            };

            let mut live = Vec::with_capacity(cap.min(chunk.len()));
            loop {
                let mut last = None;
                let mut iter = chunk.into_iter().peekable();
                while let Some(id) = iter.next() {
                    last = Some(id);
                    if self.holds_key_at(id, pair, ts, &key) {
                        live.push(id);
                        if live.len() >= cap {
                            let more = iter.peek().is_some() || has_more;
                            if more {
                                walk.park_in_bucket(key, id);
                            } else {
                                walk.advance_past(key);
                            }
                            return WalkOutcome::Found(live);
                        }
                    }
                }
                if !has_more {
                    walk.advance_past(key);
                    if !live.is_empty() {
                        return WalkOutcome::Found(live);
                    }
                    break;
                }
                let need = cap - live.len();
                match self.copy_key_chunk(pair, &key, last, need) {
                    WalkOutcome::Found((next_chunk, next_more)) if !next_chunk.is_empty() => {
                        chunk = next_chunk;
                        has_more = next_more;
                    }
                    WalkOutcome::Found(_) | WalkOutcome::Exhausted => {
                        walk.advance_past(key);
                        if !live.is_empty() {
                            return WalkOutcome::Found(live);
                        }
                        break;
                    }
                    WalkOutcome::Gone => return WalkOutcome::Gone,
                }
            }
        }
    }
}
