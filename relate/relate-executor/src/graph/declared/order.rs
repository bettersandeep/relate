//! RANGE index order keys and postings.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::{Bound, ControlFlow};
use std::sync::Arc;

use chrono::{Datelike, NaiveDateTime, NaiveTime, Timelike};
use relate_core::{NodeId, Temporal, Value};
use relate_ir::BinaryOp;
use relate_model::canonical_key::f64_exact_i64;

use crate::group_key::GroupKey;

use super::DrainState;
use crate::graph::unposted::UnpostedMark;

/// Node ids posted under one key. A unique value stays a single id; a
/// second distinct id promotes the arm to a sorted vec.
#[derive(Clone, Debug)]
pub(super) enum Postings {
    One(NodeId),
    Many(Vec<NodeId>),
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Postings>() <= 32);

impl Postings {
    fn insert(&mut self, id: NodeId) {
        match self {
            Postings::One(existing) if *existing == id => {}
            Postings::One(existing) => {
                let first = *existing;
                let ids = if first < id {
                    vec![first, id]
                } else {
                    vec![id, first]
                };
                *self = Postings::Many(ids);
            }
            Postings::Many(ids) => {
                if let Err(pos) = ids.binary_search(&id) {
                    ids.insert(pos, id);
                }
            }
        }
    }

    /// `true` when the posting is now empty and the caller should drop the key.
    fn remove(&mut self, id: NodeId) -> bool {
        let demote = match self {
            Postings::One(existing) if *existing == id => return true,
            Postings::One(_) => return false,
            Postings::Many(ids) => {
                if let Ok(pos) = ids.binary_search(&id) {
                    ids.remove(pos);
                }
                match ids.len() {
                    0 => return true,
                    1 => Some(ids[0]),
                    _ => None,
                }
            }
        };
        if let Some(only) = demote {
            *self = Postings::One(only);
        }
        false
    }

    pub(super) fn contains(&self, id: NodeId) -> bool {
        match self {
            Postings::One(existing) => *existing == id,
            Postings::Many(ids) => ids.binary_search(&id).is_ok(),
        }
    }

    fn len(&self) -> usize {
        match self {
            Postings::One(_) => 1,
            Postings::Many(ids) => ids.len(),
        }
    }

    /// The bucket's ids copied out in ascending id order: the one way a
    /// walker takes the postings without the pair's guard. The copy is
    /// made under the guard and the walk runs outside it, so no
    /// `Postings` clone and no guard across node reads.
    pub(super) fn copy_ids(&self) -> Vec<NodeId> {
        match self {
            Postings::One(id) => vec![*id],
            Postings::Many(ids) => ids.clone(),
        }
    }

    /// The lowest id of the bucket, `None` for an empty one: the member an
    /// id-ordered scan meets first, found without copying the rest. The facet
    /// read offers it so that a key shared by an `Int` and an integral `Float`
    /// (one order key) shows the value the scan shows.
    pub(super) fn lowest(&self) -> Option<NodeId> {
        match self {
            Postings::One(id) => Some(*id),
            Postings::Many(ids) => ids.first().copied(),
        }
    }

    /// The one posting walk: each id in turn until `visit` breaks. A
    /// consumer that needs only some of the postings stops pulling and the
    /// rest are never read. A walker that must carry an answer out without
    /// holding the pair's guard copies the ids ([`Self::copy_ids`]) and
    /// walks the copy itself.
    pub(super) fn each<B>(
        &self,
        mut visit: impl FnMut(NodeId) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        match self {
            Postings::One(id) => visit(*id),
            Postings::Many(ids) => {
                for &id in ids {
                    visit(id)?;
                }
                ControlFlow::Continue(())
            }
        }
    }

    fn extend_into(&self, out: &mut HashSet<NodeId>) {
        match self {
            Postings::One(id) => {
                out.insert(*id);
            }
            Postings::Many(ids) => out.extend(ids.iter().copied()),
        }
    }
}

/// Keys one node was posted under. One key stays inline; a second version
/// of the property promotes the arm to a vec.
#[derive(Clone, Debug)]
pub(super) enum RevKeys<T> {
    One(T),
    Many(Vec<T>),
}

impl<T: PartialEq + Clone> RevKeys<T> {
    fn insert(&mut self, key: T) {
        match self {
            RevKeys::One(existing) if existing == &key => {}
            RevKeys::One(existing) => {
                let first = existing.clone();
                *self = RevKeys::Many(vec![first, key]);
            }
            RevKeys::Many(keys) => {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
    }

    fn into_vec(self) -> Vec<T> {
        match self {
            RevKeys::One(key) => vec![key],
            RevKeys::Many(keys) => keys,
        }
    }
}

/// Which end of an ordered index a read walks toward — the one
/// vocabulary for the extremum direction, from the aggregate's
/// `min`/`max` ask to the step's end choice; the bool it used to be is
/// gone, not derived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Extremum {
    Min,
    Max,
}

#[derive(Debug, Default)]
pub(crate) struct RangeIndex {
    /// Lookups this index served (ADR-0957).
    reads: super::super::index_reads::IndexReads,
    pub(super) order: BTreeMap<OrderKey, Postings>,
    /// Order keys this node was posted under, so a drain removes it without
    /// scanning every key in the index.
    pub(super) by_node: HashMap<NodeId, RevKeys<OrderKey>>,
    /// Equality postings for values whose [`OrderKey`] cannot answer `=`
    /// (lists, maps, points, uuids, temporals outside the order window, and
    /// every zoned datetime — see [`order_key_finer_than_equality`]).
    eq_only: HashMap<GroupKey, Postings>,
    pub(super) eq_by_node: HashMap<NodeId, RevKeys<GroupKey>>,
    /// Nodes whose temporal value does not fit an `OrderKey`. A comparison
    /// seek must scan while this is non-empty: serving the index would miss
    /// them.
    pub(super) unbounded: HashSet<NodeId>,
    /// Nodes whose value reaches neither `order` nor `eq_only` (a NaN, alone
    /// or inside a list or map): they are posted nowhere, so a walk of the
    /// postings does not see them. Comparison seeks are unaffected (a NaN
    /// satisfies no comparison); only the aggregate reads consult it.
    pub(super) unposted: UnpostedMark,
    pub(super) dirty: HashSet<NodeId>,
}

impl RangeIndex {
    /// Drop write-side reverse lookup maps on a fixed read-only open.
    /// Read-only graphs never mutate or drain declared indexes, so these
    /// reverse maps are never consulted after startup.
    pub(crate) fn drop_reverse_maps(&mut self) {
        self.by_node = HashMap::new();
        self.eq_by_node = HashMap::new();
    }

    /// Every posting sits in the order map: no equality-only side map, no
    /// unbounded temporals and no unposted NaN values, so each posted value's
    /// order key is its own `=` identity and a walk of the map sees every
    /// node holding a value.
    pub(super) fn order_is_complete(&self) -> bool {
        self.serves_comparison() && self.eq_only.is_empty() && self.unposted.is_empty()
    }

    /// Whether a comparison seek (`<`, `<=`, `>`, `>=`) can be served from the
    /// order map: requires no unbounded temporal postings that sit outside the
    /// order-key window.
    pub(super) fn serves_comparison(&self) -> bool {
        self.unbounded.is_empty()
    }

    /// Whether the first and last keys can answer a min/max read: every
    /// posted value sorts by an order key that is its own `=` identity (no
    /// side-map or unbounded postings), and both ends are the same Int or
    /// String variant, so no other type's keys sit between them. An empty
    /// index qualifies (its answer is no value).
    pub(super) fn answers_extremum(&self) -> bool {
        let one_variant = match (self.order.first_key_value(), self.order.last_key_value()) {
            (Some((lo, _)), Some((hi, _))) => lo.same_extremum_family(hi),
            // Both ends come from the one map, so an index has either
            // both or neither; the mixed arms are unreachable but named,
            // not silently permissive.
            (None, None) => true,
            (None, Some(_)) | (Some(_), None) => {
                debug_assert!(false, "one end of a one-map index cannot exist alone");
                false
            }
        };
        self.order_is_complete() && one_variant
    }

    /// Whether `key` belongs to the same single-variant family (`Int` or
    /// `String`) that this index's order map holds (or the map is empty).
    pub(super) fn cursor_matches_variant(&self, key: &OrderKey) -> bool {
        match self.order.first_key_value() {
            None => true,
            Some((first, _)) => first.same_extremum_family(key),
        }
    }

    /// The posting at or past `from` toward `extremum` (`inclusive` includes
    /// an exact match on `from`; `None` starts at the index's `extremum` end).
    pub(super) fn step_from_bound(
        &self,
        from: Option<&OrderKey>,
        inclusive: bool,
        extremum: Extremum,
    ) -> Option<(&OrderKey, &Postings)> {
        match (from, inclusive, extremum) {
            (None, _, Extremum::Max) => self.order.last_key_value(),
            (None, _, Extremum::Min) => self.order.first_key_value(),
            (Some(k), false, Extremum::Max) => self.order.range(..k.clone()).next_back(),
            (Some(k), false, Extremum::Min) => self
                .order
                .range((Bound::Excluded(k.clone()), Bound::Unbounded))
                .next(),
            (Some(k), true, Extremum::Max) => self.order.range(..=k.clone()).next_back(),
            (Some(k), true, Extremum::Min) => self
                .order
                .range((Bound::Included(k.clone()), Bound::Unbounded))
                .next(),
        }
    }
}

impl DrainState for RangeIndex {
    fn dirty_mut(&mut self) -> &mut HashSet<NodeId> {
        &mut self.dirty
    }
    fn insert(&mut self, id: NodeId, value: &Value) {
        insert_order(self, value, id);
    }
    fn remove_node(&mut self, id: NodeId) {
        order_remove_node(self, id);
    }
    fn reconcile_live(&mut self, id: NodeId, live: Option<&Value>) {
        // `unposted` is the aggregate reads' trust mark, and those run
        // in the exactness window — the latest committed state — so it
        // reflects the LIVE value alone: a superseded NaN must not
        // over-decline, a superseded posting must not under-decline, and
        // a node whose live version carries no value for the pair is
        // marked by nothing. `unbounded` is NOT reconciled: it is the
        // comparison seeks' any-snapshot gate (a seek whose statement
        // snapshot still sees a superseded out-of-window temporal must
        // scan, or it would miss a node the order map never holds), so
        // it keeps the per-version superset `insert_order` posts — and
        // the aggregate decline that stale mark costs is the safe
        // direction.
        let unpostable = live.is_some_and(|v| !Destinations::of(v).reaches_a_map());
        self.unposted.restate(id, unpostable);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::graph) enum OrderKey {
    Bool(bool),
    Int(i64),
    Float(u64),
    String(Arc<str>),
    Date(i32),
    LocalTime(i64),
    Time(i64),
    LocalDateTime(i64),
    DateTime(i64),
    Duration(Box<(i64, i64, i128)>),
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<OrderKey>() <= 24);

impl OrderKey {
    /// Whether `self` and `other` belong to the same single-variant
    /// extremum-capable key family (`Int` or `String`).
    pub(super) fn same_extremum_family(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (OrderKey::Int(_), OrderKey::Int(_)) | (OrderKey::String(_), OrderKey::String(_))
        )
    }
}

#[cfg(test)]
impl RevKeys<OrderKey> {
    pub(super) fn first(&self) -> Option<&OrderKey> {
        match self {
            RevKeys::One(key) => Some(key),
            RevKeys::Many(keys) => keys.first(),
        }
    }
}

#[derive(Clone)]
pub(crate) enum StringSeek {
    Contains(String),
    /// `ENDS WITH`: served by the same TEXT-index trigram intersection as
    /// [`Contains`](Self::Contains) (every suffix is contained), kept apart
    /// so the one recognizer's answer names the predicate.
    EndsWith(String),
    Prefix(String),
}

/// The index kind that serves a priced string start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StringIndex {
    /// The RANGE index's ordered postings.
    Range,
    /// The TEXT index's trigram postings.
    Text,
}

/// Distance or bbox probe against one point property.
#[derive(Clone, Debug)]
pub(crate) enum SpatialSeek {
    Distance {
        origin: Value,
        max: f64,
        inclusive: bool,
    },
    BBox {
        lo: Value,
        hi: Value,
    },
}

pub(super) fn ord_f64(f: f64) -> u64 {
    let bits = f.to_bits();
    if bits & (1u64 << 63) == 0 {
        bits | (1u64 << 63)
    } else {
        !bits
    }
}

pub(super) fn time_nanos(t: NaiveTime) -> i64 {
    t.num_seconds_from_midnight() as i64 * 1_000_000_000 + t.nanosecond() as i64
}

pub(super) fn dt_nanos(dt: NaiveDateTime) -> Option<i64> {
    dt.and_utc().timestamp_nanos_opt()
}

/// A value's order key, or `None` when it has none — a NaN, an entity, and
/// a temporal outside the order window ([`Temporal::CivilDate`] /
/// [`Temporal::CivilDateTime`], whose calendar lies outside chrono's range).
/// A civil date could be keyed by its calendar parts, but that widens every
/// DATE key in the index for a value class no store can hold: the storage
/// codecs refuse to persist a civil date, so only an in-memory store has
/// one. Declining the key instead makes its presence mark the node
/// `unbounded`, and a comparison seek scans rather than answering the Date
/// variant alone.
pub(in crate::graph) fn order_key(v: &Value) -> Option<OrderKey> {
    match v {
        Value::Bool(b) => Some(OrderKey::Bool(*b)),
        Value::Int(i) => Some(OrderKey::Int(*i)),
        // An exact integral float shares the integer key, so `1` and `1.0`
        // (and `0.0` / `-0.0`) are one point lookup. Non-integral floats
        // stay in the float variant.
        Value::Float(f) if !f.is_nan() => Some(match f64_exact_i64(*f) {
            Some(i) => OrderKey::Int(i),
            None => OrderKey::Float(ord_f64(*f)),
        }),
        Value::String(s) => Some(OrderKey::String(Arc::clone(s))),
        Value::Temporal(t) => match &**t {
            Temporal::Date(d) => Some(OrderKey::Date(d.num_days_from_ce())),
            Temporal::LocalTime(t) => Some(OrderKey::LocalTime(time_nanos(*t))),
            Temporal::Time { time, offset } => Some(OrderKey::Time(
                time_nanos(*time) - i64::from(*offset) * 1_000_000_000,
            )),
            Temporal::LocalDateTime(dt) => dt_nanos(*dt).map(OrderKey::LocalDateTime),
            Temporal::DateTime { utc, .. } => dt_nanos(*utc).map(OrderKey::DateTime),
            Temporal::Duration {
                months,
                days,
                nanos,
            } => Some(OrderKey::Duration(Box::new((*months, *days, *nanos)))),
            // The civil out-of-range forms carry no order key (the wide
            // day arithmetic is out of the key window); named so a new
            // `Temporal` variant is a compile error here.
            Temporal::CivilDate { .. }
            | Temporal::CivilDateTime { .. }
            | Temporal::CivilZoned(_) => None,
        },
        _ => None,
    }
}

// Payload-free lower-bound constructor per `OrderKey` variant: the single
// definition of each variant boundary sentinel. `variant_lower`,
// `variant_upper` and the range scans below all build on these, so no call
// site re-states a sentinel inline.
fn bool_lower() -> OrderKey {
    OrderKey::Bool(false)
}

fn int_lower() -> OrderKey {
    OrderKey::Int(i64::MIN)
}

fn float_lower() -> OrderKey {
    OrderKey::Float(ord_f64(f64::NEG_INFINITY))
}

fn string_lower() -> OrderKey {
    OrderKey::String(Arc::from(""))
}

fn date_lower() -> OrderKey {
    OrderKey::Date(i32::MIN)
}

fn local_time_lower() -> OrderKey {
    OrderKey::LocalTime(i64::MIN)
}

fn time_lower() -> OrderKey {
    OrderKey::Time(i64::MIN)
}

fn local_date_time_lower() -> OrderKey {
    OrderKey::LocalDateTime(i64::MIN)
}

fn date_time_lower() -> OrderKey {
    OrderKey::DateTime(i64::MIN)
}

fn duration_lower() -> OrderKey {
    OrderKey::Duration(Box::new((i64::MIN, i64::MIN, i128::MIN)))
}

/// `k`'s variant lower bound: the payload-free sentinel of its own variant.
pub(super) fn variant_lower(k: &OrderKey) -> OrderKey {
    match k {
        OrderKey::Bool(_) => bool_lower(),
        OrderKey::Int(_) => int_lower(),
        OrderKey::Float(_) => float_lower(),
        OrderKey::String(_) => string_lower(),
        OrderKey::Date(_) => date_lower(),
        OrderKey::LocalTime(_) => local_time_lower(),
        OrderKey::Time(_) => time_lower(),
        OrderKey::LocalDateTime(_) => local_date_time_lower(),
        OrderKey::DateTime(_) => date_time_lower(),
        OrderKey::Duration(_) => duration_lower(),
    }
}

/// The variant ladder, stated once: each variant's successor in the
/// cross-type order, or `None` past the last one (a duration). Every arm
/// returns the successor variant's **lower-bound sentinel** — the first key
/// past `k`'s variant. The `OrderKey` declaration order is the same
/// sequence (the `Ord` derive is the contract), and [`variant_upper`] reads
/// this ladder, so a variant inserted or reordered needs its arm here and
/// its sentinel in [`variant_lower`], never a hand-shifted second copy.
fn successor(k: &OrderKey) -> Option<OrderKey> {
    Some(match k {
        OrderKey::Bool(_) => int_lower(),
        OrderKey::Int(_) => float_lower(),
        OrderKey::Float(_) => string_lower(),
        OrderKey::String(_) => date_lower(),
        OrderKey::Date(_) => local_time_lower(),
        OrderKey::LocalTime(_) => time_lower(),
        OrderKey::Time(_) => local_date_time_lower(),
        OrderKey::LocalDateTime(_) => date_time_lower(),
        OrderKey::DateTime(_) => duration_lower(),
        OrderKey::Duration(_) => return None,
    })
}

/// The exclusive upper bound of `k`'s variant: the successor's lower bound,
/// or unbounded past the last variant.
pub(super) fn variant_upper(k: &OrderKey) -> Bound<OrderKey> {
    successor(k).map_or(Bound::Unbounded, Bound::Excluded)
}

pub(super) fn prefix_successor(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(c) = chars.pop() {
        if let Some(next) = char::from_u32(u32::from(c).saturating_add(1)) {
            chars.push(next);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

fn remember<T: PartialEq + Clone>(map: &mut HashMap<NodeId, RevKeys<T>>, id: NodeId, key: T) {
    match map.entry(id) {
        std::collections::hash_map::Entry::Occupied(mut entry) => entry.get_mut().insert(key),
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(RevKeys::One(key));
        }
    }
}

trait ForwardPostings {
    type Key;
    fn unpost(&mut self, key: &Self::Key, id: NodeId);
    /// Post `id` under `key` — the forward half of the shared [`post`],
    /// the fresh bucket seeded with the posting itself (no sentinel).
    fn post(&mut self, key: Self::Key, id: NodeId);
}

impl<K: Ord> ForwardPostings for BTreeMap<K, Postings> {
    type Key = K;
    fn unpost(&mut self, key: &K, id: NodeId) {
        let empty = self
            .get_mut(key)
            .is_some_and(|postings| postings.remove(id));
        if empty {
            self.remove(key);
        }
    }
    fn post(&mut self, key: K, id: NodeId) {
        self.entry(key).or_insert(Postings::One(id)).insert(id);
    }
}

impl<K: Eq + std::hash::Hash> ForwardPostings for HashMap<K, Postings> {
    type Key = K;
    fn unpost(&mut self, key: &K, id: NodeId) {
        let empty = self
            .get_mut(key)
            .is_some_and(|postings| postings.remove(id));
        if empty {
            self.remove(key);
        }
    }
    fn post(&mut self, key: K, id: NodeId) {
        self.entry(key).or_insert(Postings::One(id)).insert(id);
    }
}

fn forget<K, M>(reverse: &mut HashMap<NodeId, RevKeys<K>>, forward: &mut M, id: NodeId)
where
    K: PartialEq + Clone,
    M: ForwardPostings<Key = K>,
{
    if let Some(keys) = reverse.remove(&id) {
        for key in keys.into_vec() {
            forward.unpost(&key, id);
        }
    }
}

/// [`forget`]'s posting counterpart — the one forward-and-reverse pair
/// write every [`insert_order`] arm takes: remember the key on the node's
/// reverse side, then post the id under it forward.
fn post<K, M>(reverse: &mut HashMap<NodeId, RevKeys<K>>, forward: &mut M, id: NodeId, key: K)
where
    K: PartialEq + Clone,
    M: ForwardPostings<Key = K>,
{
    remember(reverse, id, key.clone());
    forward.post(key, id);
}

pub(super) fn insert_order(st: &mut RangeIndex, value: &Value, id: NodeId) {
    let d = Destinations::of(value);
    match d.range {
        RangeTarget::Ordered(k) => post(&mut st.by_node, &mut st.order, id, k),
        RangeTarget::Unbounded => {
            st.unbounded.insert(id);
        }
        RangeTarget::None => {}
    }
    if let Some(gk) = d.eq_side {
        post(&mut st.eq_by_node, &mut st.eq_only, id, gk);
    }
}

/// How a value participates in the ordered range map.
enum RangeTarget {
    /// A temporal outside the order-key window: posts nothing in `order`, marks
    /// `unbounded` so comparison seeks decline, and still uses `eq_only` for `=`.
    Unbounded,
    /// A sortable value keyed in `order`; answers `=` directly unless its order
    /// key is finer than the index identity (zoned `DateTime`).
    Ordered(OrderKey),
    /// Carries no order key and is not an out-of-window temporal.
    None,
}

/// Which map answers `=` for a value — shared by posting (`Destinations::of`)
/// and lookup (`equality_postings`).
enum EqualityTarget {
    /// Served directly from `RangeIndex::order` under the value's `OrderKey`.
    Order(OrderKey),
    /// Served from `RangeIndex::eq_only` under the value's `GroupKey`.
    SideMap(GroupKey),
    /// Unpostable (e.g. NaN alone or nested).
    None,
}

/// Where one value lands across `RangeIndex`'s maps: computed once per value
/// for both `insert_order` and `RangeIndex::reconcile_live`. A zoned `DateTime`
/// posts to both `order` and `eq_only`; an out-of-window temporal marks
/// `unbounded` and posts to `eq_only`; a NaN reaches no map.
struct Destinations {
    range: RangeTarget,
    eq_side: Option<GroupKey>,
}

impl Destinations {
    fn classify_equality(value: &Value, order: Option<OrderKey>) -> EqualityTarget {
        if !order_key_finer_than_equality(value) {
            if let Some(key) = order {
                return EqualityTarget::Order(key);
            }
        }
        match GroupKey::for_property_index(value) {
            Some(gk) => EqualityTarget::SideMap(gk),
            None => EqualityTarget::None,
        }
    }

    fn equality_target(value: &Value) -> EqualityTarget {
        Self::classify_equality(value, order_key(value))
    }

    fn of(value: &Value) -> Self {
        let order = order_key(value);
        let range = match order.clone() {
            Some(key) => RangeTarget::Ordered(key),
            None if matches!(value, Value::Temporal(_)) => RangeTarget::Unbounded,
            None => RangeTarget::None,
        };
        let eq_side = match Self::classify_equality(value, order) {
            EqualityTarget::SideMap(gk) => Some(gk),
            EqualityTarget::Order(_) | EqualityTarget::None => None,
        };
        Destinations { range, eq_side }
    }

    fn reaches_a_map(&self) -> bool {
        !matches!(self.range, RangeTarget::None) || self.eq_side.is_some()
    }
}

pub(super) fn order_remove_node(st: &mut RangeIndex, id: NodeId) {
    st.unbounded.remove(&id);
    st.unposted.clear(id);
    forget(&mut st.by_node, &mut st.order, id);
    forget(&mut st.eq_by_node, &mut st.eq_only, id);
}

/// Ids equal to `value` under the range index: one order-key probe for
/// values that sort, otherwise the side map. Exact integral floats share
/// the integer key, so this is a point lookup for `1` and `1.0`.
pub(super) fn equality_ids(st: &RangeIndex, value: &Value) -> HashSet<NodeId> {
    let mut out = HashSet::new();
    equality_each(st, value, |id| {
        out.insert(id);
        ControlFlow::Continue(())
    });
    out
}

/// The equality postings of `value` as a stream: `visit` is called per id
/// until it breaks, so a consumer that needs only the first few (the capped
/// funnel) stops without the id set ever being built. [`equality_ids`] is
/// this stream collected — the one equality read.
pub(super) fn equality_each(
    st: &RangeIndex,
    value: &Value,
    visit: impl FnMut(NodeId) -> ControlFlow<()>,
) {
    if let Some(postings) = equality_postings(st, value) {
        let _ = postings.each(visit);
    }
}

/// Posting length for one equality value. Zero when the value is not posted.
/// This does not allocate the id set.
pub(super) fn equality_count(st: &RangeIndex, value: &Value) -> usize {
    equality_postings(st, value).map(Postings::len).unwrap_or(0)
}

/// Whether an equality probe cannot read the `order` map for this value. A
/// zoned `DateTime` orders by its UTC instant while its index identity also
/// carries the zone ([`GroupKey::for_property_index`]): an instant-keyed
/// bucket is coarser than that identity (two zones can share an instant), so
/// it cannot answer an indexed seek or a uniqueness probe, and the value
/// gets an `eq_only` entry keyed by the identity instead.
fn order_key_finer_than_equality(value: &Value) -> bool {
    matches!(value, Value::Temporal(t) if matches!(&**t, Temporal::DateTime { .. }))
}

/// The postings one equality value keys, or `None` when it keys none.
pub(super) fn equality_postings<'a>(st: &'a RangeIndex, value: &Value) -> Option<&'a Postings> {
    match Destinations::equality_target(value) {
        EqualityTarget::Order(key) => st.order.get(&key),
        EqualityTarget::SideMap(gk) => st.eq_only.get(&gk),
        EqualityTarget::None => None,
    }
}

pub(super) fn collect_range(
    order: &BTreeMap<OrderKey, Postings>,
    start: Bound<OrderKey>,
    end: Bound<OrderKey>,
    out: &mut HashSet<NodeId>,
) {
    scan::visit_range(order, start, end, |ids| ids.extend_into(out));
}

/// Superset of values on the far side of a bound, covering both ints and
/// floats and, for a zoned temporal, its key-tie group. Residual comparison
/// drops the extra ids.
pub(super) fn range_ids(
    order: &BTreeMap<OrderKey, Postings>,
    op: BinaryOp,
    bound: &Value,
) -> HashSet<NodeId> {
    let mut out = HashSet::new();
    scan::visit_range_postings(order, op, bound, |ids| ids.extend_into(&mut out));
    out
}

/// Visit candidate ids in the range superset without allocating an intermediate
/// collection; stops on the first `Err` from `visit`.
///
/// Precondition: the caller has already verified `order_key(bound).is_some()`
/// (via `ComparisonSeek`), so `seek_ranges` never declines silently.
pub(super) fn try_each_range_id(
    order: &BTreeMap<OrderKey, Postings>,
    op: BinaryOp,
    bound: &Value,
    mut visit: impl FnMut(NodeId) -> relate_core::Result<()>,
) -> relate_core::Result<()> {
    debug_assert!(order_key(bound).is_some());
    match scan::try_visit_range_postings(order, op, bound, |ids| {
        ids.each(|id| match visit(id) {
            Ok(()) => ControlFlow::Continue(()),
            Err(e) => ControlFlow::Break(e),
        })
    }) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(e) => Err(e),
    }
}

/// Upper bound on [`range_ids`], summed from posting lengths. A node posted
/// under more than one visited key is counted once per key. No id set is built.
pub(super) fn range_count(
    order: &BTreeMap<OrderKey, Postings>,
    op: BinaryOp,
    bound: &Value,
) -> usize {
    let mut count = 0usize;
    scan::visit_range_postings(order, op, bound, |ids| {
        count = count.saturating_add(ids.len());
    });
    count
}

/// The key window `prefix` spans in the ordered postings: from the prefix
/// itself to its successor, or to the end of the String variant when no
/// successor exists.
fn prefix_window(prefix: &str) -> (Bound<OrderKey>, Bound<OrderKey>) {
    let start = OrderKey::String(Arc::from(prefix));
    let end = match prefix_successor(prefix) {
        Some(s) => Bound::Excluded(OrderKey::String(Arc::from(s))),
        // No successor prefix: scan to the end of the String variant.
        None => variant_upper(&start),
    };
    (Bound::Included(start), end)
}

pub(super) fn prefix_ids(order: &BTreeMap<OrderKey, Postings>, prefix: &str) -> HashSet<NodeId> {
    let mut out = HashSet::new();
    let (start, end) = prefix_window(prefix);
    collect_range(order, start, end, &mut out);
    out
}

/// The size of [`prefix_ids`]'s answer, summed from posting lengths — no
/// id set is built (a node posted under more than one visited key counts
/// once per key, the [`range_count`] upper bound).
pub(super) fn prefix_count(order: &BTreeMap<OrderKey, Postings>, prefix: &str) -> usize {
    let (start, end) = prefix_window(prefix);
    let mut count = 0usize;
    scan::visit_range(order, start, end, |ids| {
        count = count.saturating_add(ids.len());
    });
    count
}

impl crate::graph::index_reads::CountedIndex for RangeIndex {
    const KIND: crate::redo::IndexKindSpec = crate::redo::IndexKindSpec::Range;

    fn reads(&self) -> &crate::graph::index_reads::IndexReads {
        &self.reads
    }
}

#[cfg(test)]
mod tests;

mod scan;

impl crate::graph::Graph {
    /// `id`'s value of `kid` at `ts`, when its visible version carries label
    /// `lid` and `still_keyed` holds for it (the value still hashes to the
    /// key it is posted under — postings are a superset of the truth): the
    /// one liveness check every range-posting read makes per posted id.
    pub(super) fn labeled_prop_at(
        &self,
        id: NodeId,
        (lid, kid): (relate_names::LabelId, relate_names::PropKeyId),
        ts: u64,
        still_keyed: impl FnOnce(&Value) -> bool,
    ) -> Option<Value> {
        if !self.node_carries_label_at(id, lid, ts) {
            return None;
        }
        self.node_prop_id_at(id, ts, kid).filter(still_keyed)
    }

    /// Whether `id` still holds `key` for `pair` at `ts` — the boolean form
    /// of [`Self::labeled_prop_at`] the ordered walks ask of a posted id.
    pub(super) fn holds_key_at(
        &self,
        id: NodeId,
        pair: (relate_names::LabelId, relate_names::PropKeyId),
        ts: u64,
        key: &OrderKey,
    ) -> bool {
        self.labeled_prop_at(id, pair, ts, |v| order_key(v).as_ref() == Some(key))
            .is_some()
    }

    /// Whether `(lid, kid)` has a declared range index; when it does its
    /// dirty postings are drained, so the caller reads current postings.
    /// The answer is [`Graph::drain_pair`]'s own presence check — no
    /// second `contains_key` beside it.
    pub(super) fn drain_range_pair(
        &self,
        lid: relate_names::LabelId,
        kid: relate_names::PropKeyId,
    ) -> bool {
        self.drain_pair(&self.indexes.range_pairs, lid, kid)
    }
}
