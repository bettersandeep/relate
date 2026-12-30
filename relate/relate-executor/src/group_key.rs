//! Canonical equivalence key for `DISTINCT`, `GROUP BY`, `UNION`
//! deduplication, aggregate `DISTINCT` (`count(DISTINCT x)`, ...),
//! `coll.distinct`, and (in its equality reading) the property index, the
//! uniqueness probe and `MERGE`/`MATCH` equality buckets.
//!
//! Cypher's *equivalence* relation is deliberately **not** the same relation
//! as `=` equality (see `Value::eq_non_null` / `Value::cypher_eq`): `null` is
//! reflexive here (`null ≡ null`) while `null = null` is `null`, and every
//! NaN is its own equivalence class while `NaN = NaN` is false. This module is
//! the executor's single source of truth for both relations: one typed
//! [`GroupKey`] keys the five dedup/grouping sites, and its equality reading
//! keys every equality bucket, so `RETURN DISTINCT`, `GROUP BY`, `UNION`,
//! `count(DISTINCT ...)`, `coll.distinct(...)`, an indexed `{prop: value}`
//! seek, a uniqueness constraint and `MERGE` derive their verdicts from one
//! normalization -- the divergence the old `Value::to_cypher_literal()` string
//! keys had (they rendered `Int(1)` as `"1"` and `Float(1.0)` as `"1.0"`,
//! splitting groups and missing index seeks, while rendering every NaN as
//! `"NaN"`, merging groups).
//!
//! The Int/Float half of the numeric normalization is the one exact rule
//! owned by [`relate_model::canonical_key`] (ground-truthed against live
//! Neo4j) — `norm_f64` normalizes through its [`f64_exact_i64`], the same
//! primitive `=`/`<` evaluation (`Value::eq_non_null`/`compare`) routes
//! through, so an indexed `{prop: value}` seek, a `WHERE` residual, and a
//! `DISTINCT` bucket can never disagree:
//!
//! * numbers compare by **mathematical value**, ignoring the Int/Float
//!   distinction, recursively inside lists, maps, and vectors:
//!   `1 ≡ 1.0`, `0.0 ≡ -0.0`, `{a:[1]} ≡ {a:[1.0]}`.
//! * **every NaN is its own distinct key** -- never equivalent, even to
//!   itself (`UNWIND [0.0/0.0, 0.0/0.0] AS x RETURN DISTINCT x` yields two
//!   rows). This holds for a NaN nested arbitrarily deep inside a
//!   list/map/point too.
//! * strings are byte-identical only; a string never collides with a list
//!   (`'a,b' ≢ ['a','b']`).
//! * nodes/relationships compare by element id; two structurally identical
//!   nodes with different ids stay distinct. Paths key on their node/rel ids.
//! * temporals key on their value identity, not on a bare instant:
//!   `time('12:00+01:00') ≢ time('13:00+02:00')` (same instant, different
//!   local time/offset) while `time('12:00Z') ≡ time('12:00+00:00')`, and a
//!   zoned DateTime keys on its UTC instant **plus** its [`ZoneId`], so the
//!   two halves of a DST fall-back overlap stay distinct even though `=`
//!   holds between them.
//! * the **first-seen** occurrence's representation is what a dedup caller
//!   emits -- the key only decides set membership (`[1, 1.0]` → `1`;
//!   `[1.0, 1]` → `1.0`; `RETURN 1 UNION RETURN 1.0` → a single row `1`).
//!
//! The same tree keys both grouping and the property index. An index bucket
//! is the value's identity, not its `=` class: Neo4j's range index and
//! uniqueness constraint keep the two halves of a zoned-DateTime DST
//! fall-back overlap apart even though `=` holds between them (and an
//! indexed equality seek therefore does not find the `=`-equal partner,
//! exactly like a scan-free Neo4j plan). ADR-0446 originally coarsened the
//! index key to `=`, which made an indexed seek disagree with Neo4j's; the
//! measured suite corrected it.
//!
//! The key is a fully-owned, normalized tree (`Norm`) whose `Hash`/`Eq` are
//! derived, so the two can never fall out of sync -- the classic hazard of a
//! hand-written `Hash` paired with a hand-written `Eq`.

use relate_core::atomic64::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use chrono::{NaiveDate, NaiveDateTime, NaiveTime, Timelike};

use relate_core::temporal::ZoneId;
use relate_core::{Temporal, Value, VectorCoordKind};
use relate_model::canonical_key::f64_exact_i64;
use relate_model::Coord;

use crate::store::ValueRef;

/// Process-global monotonically increasing nonce source for NaN keys. Every
/// NaN encountered while a key is built claims a fresh nonce, so two NaNs
/// never collide -- including NaNs nested inside lists/maps/points. The
/// counter's actual values are irrelevant (equal values never reach this
/// path); only the guaranteed uniqueness matters, so `Relaxed` ordering is
/// sufficient.
static NAN_NONCE: AtomicU64 = AtomicU64::new(0);

fn next_nan_nonce() -> u64 {
    NAN_NONCE.fetch_add(1, Ordering::Relaxed)
}

/// A number normalized so that Int/Float and `+0.0`/`-0.0` collapse while
/// every NaN stays unique. The Int/Float collapse is the one exact rule from
/// [`relate_model::canonical_key`]; the NaN nonce is GroupKey-specific.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum NormNum {
    /// An exact integer value -- integral floats within `i64` range land here
    /// too, so `Int(1)` and `Float(1.0)` share one key.
    Int(i64),
    /// A non-integral (or out-of-`i64`-range) finite float, or an infinity,
    /// keyed by its IEEE-754 bit pattern. `-0.0`/`+0.0` never reach this arm
    /// (they normalize to `Int(0)`), so distinct bit patterns here always mean
    /// distinct mathematical values.
    Bits(u64),
    /// A NaN, tagged with a per-occurrence nonce so it is equivalent to
    /// nothing, not even another NaN.
    Nan(u64),
}

fn norm_f64(f: f64) -> NormNum {
    if f.is_nan() {
        return NormNum::Nan(next_nan_nonce());
    }
    // The exact Int/Float rule, shared with `=`/`<` evaluation: `-0.0` and
    // `+0.0` are both integral and in range, so both land in `Int(0)` --
    // giving `0.0 ≡ -0.0` for free. Anything without an exact `i64`
    // (non-integral, or at/beyond ±2^63) keys by bit pattern and therefore
    // never spuriously collides with the genuine integer
    // `i64::MAX`/`i64::MIN`.
    match f64_exact_i64(f) {
        Some(i) => NormNum::Int(i),
        None => NormNum::Bits(f.to_bits()),
    }
}

/// Normalized temporal. `Time` keys on its (UTC nanos-of-day, offset) pair —
/// `Temporal::equals`'s local-time-and-offset identity — and a zoned
/// `DateTime` on its UTC instant plus [`ZoneId`], so a named zone stays
/// apart from the offset it denotes while `Z` shares `+00:00`'s key, and
/// the two halves of a DST fall-back overlap (same wall clock and zone,
/// different instants) stay apart.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum NormTemporal {
    Date(NaiveDate),
    CivilDate {
        year: i64,
        month: u32,
        day: u32,
    },
    LocalTime(NaiveTime),
    Time {
        /// Nanoseconds since midnight UTC (`local time - offset`).
        utc_nanos: i64,
        offset: i32,
    },
    LocalDateTime(NaiveDateTime),
    CivilDateTime {
        year: i64,
        month: u32,
        day: u32,
        time: NaiveTime,
    },
    /// A zoned datetime — either representation (ADR-0683): the wide UTC
    /// instant in epoch nanoseconds plus zone identity, keyed from the one
    /// derivation the ordering relations read
    /// ([`Temporal::zoned_instant_identity`]), so a representation added
    /// to the zoned partition can never fork the equivalence.
    Zoned {
        instant: i128,
        zone: ZoneId,
    },
    Duration {
        months: i64,
        days: i64,
        nanos: i128,
    },
}

/// Nanoseconds since midnight, mirroring core's temporal-internal
/// `time_to_nanos` (whose signed UTC form, `utc_time_nanos`, is what the
/// temporal relations rank by); the copy exists for crate visibility.
fn time_to_nanos(t: NaiveTime) -> i64 {
    t.num_seconds_from_midnight() as i64 * 1_000_000_000 + t.nanosecond() as i64
}

fn norm_temporal(t: &Temporal) -> NormTemporal {
    match t {
        // The zoned pair — either representation (ADR-0683) — keys on the
        // one derivation the ordering relations read, in one arm, so the
        // two halves of the partition can never fork the equivalence.
        // The identity answers for exactly these variants (its doc states
        // the invariant), so the expect states it, never fabricates.
        Temporal::DateTime { .. } | Temporal::CivilZoned(_) => {
            let (instant, zone) = t
                .zoned_instant_identity()
                .expect("the identity answers for exactly the zoned variants");
            NormTemporal::Zoned { instant, zone }
        }
        Temporal::Date(d) => NormTemporal::Date(*d),
        Temporal::CivilDate { year, month, day } => NormTemporal::CivilDate {
            year: *year,
            month: *month,
            day: *day,
        },
        Temporal::LocalTime(tm) => NormTemporal::LocalTime(*tm),
        Temporal::Time { time, offset } => NormTemporal::Time {
            utc_nanos: time_to_nanos(*time) - i64::from(*offset) * 1_000_000_000,
            offset: *offset,
        },
        Temporal::LocalDateTime(dt) => NormTemporal::LocalDateTime(*dt),
        Temporal::CivilDateTime {
            year,
            month,
            day,
            time,
        } => NormTemporal::CivilDateTime {
            year: *year,
            month: *month,
            day: *day,
            time: *time,
        },
        Temporal::Duration {
            months,
            days,
            nanos,
        } => NormTemporal::Duration {
            months: *months,
            days: *days,
            nanos: *nanos,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct NormPath {
    nodes: Box<[i64]>,
    rels: Box<[i64]>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct NormPoint {
    srid: i32,
    coords: Box<[NormNum]>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct NormVector {
    coord: VectorCoordKind,
    /// Every element is a number — the scalar `NormNum`, mirroring
    /// `NormPoint.coords` (no wrapper layer that cannot vary).
    values: Box<[NormNum]>,
}

/// The normalized equivalence tree. Distinct enum variants carry an implicit
/// type tag, so cross-type collisions (a string vs a list, a bool vs an int)
/// are impossible.
///
/// Rare / wide variants (`Temporal`, `Path`, `Point`, `Vector`) are boxed and
/// `List`/`Map` store boxed slices so `size_of::<GroupKey>()` stays 24 bytes
/// (align 8) rather than 64 bytes (align 16). `Uuid` stores big-endian bytes
/// (align 1) to preserve exact `u128` ordering without raising enum alignment.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Norm {
    /// All nulls share this one key (reflexive), the sole divergence from `=`.
    Null,
    Bool(bool),
    Num(NormNum),
    Str(Arc<str>),
    /// A byte array keys byte-wise (ADR-0327): its own variant, so bytes
    /// never collide with a list of the same integers.
    Bytes(Arc<[u8]>),
    List(Box<[Norm]>),
    /// Map entries sorted by key so insertion order does not affect the key;
    /// values keyed recursively, so `{a:1} ≡ {a:1.0}`.
    Map(Box<[(String, Norm)]>),
    Node(i64),
    Rel(i64),
    Path(Box<NormPath>),
    Temporal(Box<NormTemporal>),
    Point(Box<NormPoint>),
    Uuid([u8; 16]),
    Vector(Box<NormVector>),
}

const _: () = {
    assert!(size_of::<GroupKey>() <= 24);
    assert!(align_of::<GroupKey>() <= 8);
};

fn norm(v: &Value) -> Norm {
    match v {
        Value::Null => Norm::Null,
        Value::Bool(b) => Norm::Bool(*b),
        Value::Int(i) => Norm::Num(NormNum::Int(*i)),
        Value::Float(f) => Norm::Num(norm_f64(*f)),
        Value::String(s) => Norm::Str(Arc::clone(s)),
        Value::Bytes(b) => Norm::Bytes(Arc::clone(b)),
        Value::Uuid(u) => Norm::Uuid(u.to_be_bytes()),
        Value::List(items) => Norm::List(items.iter().map(norm).collect()),
        Value::Map(m) => {
            let mut entries: Vec<(String, Norm)> =
                m.iter().map(|(k, val)| (k.clone(), norm(val))).collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Norm::Map(entries.into_boxed_slice())
        }
        Value::Node(n) => Norm::Node(n.id),
        Value::Relationship(r) => Norm::Rel(r.id),
        Value::Path(p) => Norm::Path(Box::new(NormPath {
            nodes: p.nodes.iter().map(|n| n.id).collect(),
            rels: p.rels.iter().map(|r| r.id).collect(),
        })),
        Value::Temporal(t) => Norm::Temporal(Box::new(norm_temporal(t))),
        Value::Point(p) => {
            let mut coords = Vec::with_capacity(if p.z.is_some() { 3 } else { 2 });
            coords.push(norm_f64(p.x));
            coords.push(norm_f64(p.y));
            if let Some(z) = p.z {
                coords.push(norm_f64(z));
            }
            Norm::Point(Box::new(NormPoint {
                srid: p.srid,
                coords: coords.into_boxed_slice(),
            }))
        }
        Value::Vector { coord, coords } => Norm::Vector(Box::new(NormVector {
            // The coordinate kind tag keeps an INT8 vector distinct from a
            // FLOAT32 vector even when their element values coincide
            // numerically (matching `Value::eq_non_null`'s vector arm, which
            // compares `coord`). Elements are normalized numerically, so
            // `vector([1], ...)` ≡ `vector([1.0], ...)` — the same
            // elementwise-exact rule `eq_non_null` applies. The packed read
            // (ADR-0706) maps each coordinate to the number Norm the
            // per-`Value` walk produced.
            coord: *coord,
            values: coords
                .map_coords(|c| match c {
                    Coord::I(n) => NormNum::Int(n),
                    Coord::F(f) => norm_f64(f),
                })
                .into_boxed_slice(),
        })),
    }
}

/// A canonical equivalence key for a single `Value`, per the module-level
/// contract. `Hash + Eq` implement Cypher's *equivalence* relation, the one
/// both [`GroupKey::new`] and [`GroupKey::for_property_index`] encode.
///
/// The encoding is **injective** over the equivalence classes: two values map
/// to equal keys **iff** they are Cypher-equivalent (with the deliberate NaN
/// exception, where every occurrence is its own class). This is precisely the
/// property the old `to_cypher_literal`-string key lacked -- there
/// `Int(1)`/`Float(1.0)` collided-wrong-way while `"1,2"`/`[1,2]` and
/// quote-bearing strings aliased.
/// The derived [`Ord`] is the canonical total order over the key space
/// (variant order, then payload) — the order any deterministic walk of
/// group keys states, never a printed form of the key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct GroupKey(Norm);

impl GroupKey {
    /// Build the equivalence key for a value. A NaN anywhere inside `value`
    /// claims a fresh nonce at this call, so the resulting key is unique and
    /// two separately-built keys over NaN-containing values never compare
    /// equal.
    pub(crate) fn new(value: &Value) -> Self {
        GroupKey(norm(value))
    }

    /// Key for the property index — the buckets of an indexed seek, the
    /// uniqueness probe and the scan re-check: the value's equivalence
    /// identity, except that a value containing a NaN anywhere is unindexable
    /// (`None`). A NaN never satisfies an equality seek (`NaN = NaN` is false),
    /// so indexing it could only create a bucket no seek key can ever address
    /// -- and, because every NaN key claims a fresh nonce, one the GC drop path
    /// could never recompute to remove.
    pub(crate) fn for_property_index(value: &Value) -> Option<Self> {
        if value_has_nan(value) {
            return None;
        }
        Some(GroupKey(norm(value)))
    }

    /// Seek-side narrowing of [`Self::for_property_index`]: also yields `None`
    /// for values that equal nothing under Cypher equality (`null` or any
    /// container nested with `null`/`NaN`), so equality probes answer empty
    /// without a second guard.
    pub(crate) fn for_equality_probe(value: &Value) -> Option<Self> {
        Self::for_property_index(value).filter(|_| value.eq_non_null(value))
    }

    /// [`Self::for_property_index`]'s [`Self::logical_bytes`] over a packed
    /// read, without building the key: a scalar or a temporal is priced
    /// from its tag and length (no allocation, no JSON parse — every
    /// temporal keys to the one fixed figure); a nested or tagged value
    /// is decoded and priced through the key itself.
    pub(crate) fn property_index_bytes(value: &ValueRef) -> Option<u64> {
        match value {
            ValueRef::Null | ValueRef::Bool(_) => Some(TAG + 1),
            ValueRef::Int(_) => Some(NORM_NUM_BYTES),
            ValueRef::Float(f) => (!f.is_nan()).then_some(NORM_NUM_BYTES),
            ValueRef::Str(s) => Some(TAG + HDR + s.as_bytes().len() as u64),
            ValueRef::Temporal(_) => Some(TEMPORAL_BYTES),
            // A byte array keys by its bytes (`Norm::Bytes`), priced like a
            // string of the same length.
            ValueRef::Bytes(b) => Some(TAG + HDR + b.len() as u64),
            ValueRef::Borrowed(v) => Self::for_property_index(v).map(|k| k.logical_bytes()),
            ValueRef::List(_) | ValueRef::Map(_) | ValueRef::Json(_) => {
                Self::for_property_index(&value.to_owned()).map(|k| k.logical_bytes())
            }
        }
    }

    /// The integer this key stands for: an `Int`, or a `Float` that is an
    /// exact `i64` (both normalize to the same key). `None` for every other
    /// value. The lazy equality pairs key their dominant integer buckets by
    /// this word.
    pub(crate) fn as_int(&self) -> Option<i64> {
        match &self.0 {
            Norm::Num(NormNum::Int(i)) => Some(*i),
            _ => None,
        }
    }

    /// The key [`Self::as_int`] reads back: the same key `GroupKey::new` gives
    /// `Value::Int(i)`.
    pub(crate) fn from_int(i: i64) -> Self {
        GroupKey::new(&Value::Int(i))
    }

    /// Estimated heap footprint of the key, for the ADR-0042 logical index
    /// accounting in `memory.rs` (which charges per index map entry).
    pub(crate) fn logical_bytes(&self) -> u64 {
        norm_bytes(&self.0)
    }

    /// The class of a value whose word needs no tree: an integer or a node
    /// (the dominant keys), by the same encodings [`Self::class`] gives
    /// them. `None` for every other value, which goes through
    /// [`Self::new`] and [`Self::class`].
    pub(crate) fn class_of(value: &Value) -> Option<KeyClass> {
        match value {
            Value::Int(i) => Some(KeyClass::int(*i)),
            Value::Node(node) => Some(KeyClass::node(node.id)),
            _ => None,
        }
    }

    /// The key's cheap projection for the distinct set's tiers: the one
    /// canonical derivation, so no site re-derives it. One exhaustive
    /// `match` over `Norm` with every variant spelled — a new variant
    /// breaks the build until it is classified.
    ///
    /// Exact by construction: each word payload is a bijection of its
    /// variant's field (`i64` reinterpreted, IEEE bits as-is, `bool` as
    /// 0/1), `Norm` has already applied every equivalence rule (`1 ≡ 1.0`,
    /// `±0.0 → Int(0)`), and the tag keeps variants apart, so
    /// `a.class() == b.class()` exactly when `a == b` for word keys. A NaN
    /// stays [`KeyClass::General`]: its nonce lives only in `GroupKey`
    /// equality. There is no inverse (word → key).
    pub(crate) fn class(&self) -> KeyClass {
        match &self.0 {
            Norm::Null => KeyClass::Null,
            Norm::Bool(b) => KeyClass::Word(WordTag::Bool, u64::from(*b)),
            Norm::Num(NormNum::Int(i)) => KeyClass::int(*i),
            Norm::Num(NormNum::Bits(bits)) => KeyClass::Word(WordTag::FloatBits, *bits),
            Norm::Num(NormNum::Nan(_)) => KeyClass::General,
            Norm::Node(id) => KeyClass::node(*id),
            Norm::Rel(id) => KeyClass::Word(WordTag::Rel, *id as u64),
            Norm::Str(_)
            | Norm::Bytes(_)
            | Norm::List(_)
            | Norm::Map(_)
            | Norm::Path(_)
            | Norm::Temporal(_)
            | Norm::Point(_)
            | Norm::Uuid(_)
            | Norm::Vector(_) => KeyClass::General,
        }
    }
}

/// [`GroupKey::class`]'s result: the reflexive null, a 64-bit word under its
/// type tag, or a key only the full [`GroupKey`] can represent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyClass {
    Null,
    Word(WordTag, u64),
    General,
}

impl KeyClass {
    /// The one encoding of an integer word.
    fn int(i: i64) -> Self {
        Self::Word(WordTag::Int, i as u64)
    }

    /// The one encoding of a node-id word.
    fn node(id: i64) -> Self {
        Self::Word(WordTag::Node, id as u64)
    }
}

/// The type tag of a word key. Words of different tags never meet: each
/// tag holds a disjoint set of `Norm` variants. The tag→table map is
/// `Spill::word_table` in `distinct_set` — one exhaustive `match`, so a
/// new tag is a compile error there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum WordTag {
    Bool,
    Int,
    FloatBits,
    Node,
    Rel,
}

impl WordTag {
    /// This tag's position in [`Self::ALL`]: an exhaustive match, so a new
    /// variant is a compile error here (a unit test holds the list to it).
    pub(crate) const fn index(self) -> usize {
        match self {
            WordTag::Bool => 0,
            WordTag::Int => 1,
            WordTag::FloatBits => 2,
            WordTag::Node => 3,
            WordTag::Rel => 4,
        }
    }

    /// Every tag: the one vocabulary the distinct set sizes its parked
    /// tiers from.
    pub(crate) const ALL: [WordTag; 5] = [
        WordTag::Bool,
        WordTag::Int,
        WordTag::FloatBits,
        WordTag::Node,
        WordTag::Rel,
    ];
}

/// Whether `leaf` holds anywhere in `value`'s tree — at the value
/// itself or inside any list, map or vector — the one recursion the
/// NaN and zoned-datetime predicates share. The leaves answer only for
/// scalar variants and the recursion covers only the containers, so
/// each policy keeps its leaf and the walk lives once; every other
/// variant is spelled, so a new `Value` variant is a compile error
/// here, exactly as `norm`'s match makes it one there.
fn value_any(value: &Value, leaf: &impl Fn(&Value) -> bool) -> bool {
    leaf(value)
        || match value {
            Value::List(items) => items.iter().any(|item| value_any(item, leaf)),
            Value::Map(m) => m.values().any(|item| value_any(item, leaf)),
            // A packed Vector (ADR-0706) holds no child Values and its
            // coordinates are finite by construction, so no leaf over
            // children can match — it walks as a scalar.
            Value::Null
            | Value::Bool(_)
            | Value::Int(_)
            | Value::Float(_)
            | Value::String(_)
            | Value::Vector { .. }
            | Value::Node(_)
            | Value::Relationship(_)
            | Value::Path(_)
            | Value::Temporal(_)
            | Value::Point(_)
            | Value::Uuid(_)
            | Value::Bytes(_) => false,
        }
}

/// True if a NaN occurs anywhere inside `v` (recursively, mirroring `norm`).
fn value_has_nan(v: &Value) -> bool {
    value_any(v, &|v| match v {
        Value::Float(f) => f.is_nan(),
        Value::Point(p) => p.x.is_nan() || p.y.is_nan() || p.z.is_some_and(|z| z.is_nan()),
        _ => false,
    })
}

/// True when `value`'s equivalence identity is narrower than its `=`
/// class: a **named-zone** `DateTime` (an IANA region) occurs anywhere
/// in it — bare, or nested inside a list, map or vector. The two halves
/// of a DST fall-back overlap are `=`-equal (one wall clock and zone)
/// but key apart ([`NormTemporal::Zoned`] carries the instant plus
/// the zone), so an identity-keyed bucket — the property index's —
/// cannot answer a `=` lookup for such a value: it would miss the
/// partner a scan finds (the declared range index answers identity for
/// the same reason, Neo4j's recorded behaviour). An offset-only
/// datetime — `Z`, a bare offset, no zone — resolves to
/// [`ZoneId::Offset`], whose (instant, offset) identity is a bijection
/// of its `=` class (wall clock, offset): it serves exactly and never
/// declines. Every other value's identity is exactly its `=` class —
/// the numeric and structural normalizations are the same rules `=`
/// evaluation applies. The lazy equality postings' MATCH serve
/// (ADR-0614) and the overlay's scratch-mode decision read this as
/// their decline.
pub(crate) fn identity_narrower_than_eq(value: &Value) -> bool {
    // The zone identity is the value's own `=` identity
    // (`datetime_eq_identity`, either zoned representation) — never a
    // re-derivation from one variant's fields, so a representation added
    // to the identity follows here unchanged.
    value_any(value, &|v| {
        matches!(
            v.as_temporal().and_then(Temporal::datetime_eq_identity),
            Some((_, ZoneId::Named(_)))
        )
    })
}

/// Rough heap size of a normalized key tree: an 8-byte enum tag plus payload.
const TAG: u64 = 8;
const PTR: u64 = 8;
const HDR: u64 = 16; // String / Box<[T]> fat-pointer header.
/// One boxed `Norm` variant's encoded figure: inline tag + pointer + boxed payload.
const fn boxed_payload_bytes(payload: u64) -> u64 {
    TAG + PTR + payload
}
/// A temporal key's encoded figure, whatever its kind: inline tag + pointer
/// plus the boxed [`NormTemporal`] allocation.
const TEMPORAL_BYTES: u64 = boxed_payload_bytes(size_of::<NormTemporal>() as u64);
/// One `NormNum`'s encoded figure (the `Norm::Num` arm's TAG + 16) — the
/// shared figure for every `Box<[NormNum]>` (`NormPoint.coords`,
/// `NormVector.values`) and the scalar arm itself.
const NORM_NUM_BYTES: u64 = TAG + 16;

/// One boxed `Box<[NormNum]>` payload's encoded figure — the shared shape for
/// `Norm::Point` and `Norm::Vector` (box struct size apart), so a third arm
/// cannot pick a different spelling.
fn boxed_norm_num_slice_bytes(box_size: usize, len: usize) -> u64 {
    boxed_payload_bytes(box_size as u64 + NORM_NUM_BYTES * len as u64)
}

fn norm_bytes(n: &Norm) -> u64 {
    match n {
        Norm::Null | Norm::Bool(_) => TAG + 1,
        Norm::Num(_) => NORM_NUM_BYTES,
        Norm::Str(s) => TAG + HDR + s.len() as u64,
        Norm::Bytes(b) => TAG + HDR + b.len() as u64,
        Norm::List(items) => TAG + HDR + items.iter().map(norm_bytes).sum::<u64>(),
        Norm::Map(entries) => {
            TAG + HDR
                + entries
                    .iter()
                    .map(|(k, v)| HDR + k.len() as u64 + norm_bytes(v))
                    .sum::<u64>()
        }
        Norm::Node(_) | Norm::Rel(_) => TAG + 8,
        Norm::Path(p) => boxed_payload_bytes(
            size_of::<NormPath>() as u64 + (p.nodes.len() + p.rels.len()) as u64 * 8,
        ),
        Norm::Temporal(_) => TEMPORAL_BYTES,
        Norm::Uuid(_) => TAG + 16,
        Norm::Point(p) => boxed_norm_num_slice_bytes(size_of::<NormPoint>(), p.coords.len()),
        Norm::Vector(v) => boxed_norm_num_slice_bytes(size_of::<NormVector>(), v.values.len()),
    }
}

/// Build the equivalence key for a whole row: its column values in column
/// order. Used by RETURN/WITH `DISTINCT` and `UNION` deduplication, where two
/// rows are the same iff every corresponding column value is equivalent.
pub(crate) fn row_key(vals: &[Value]) -> Vec<GroupKey> {
    vals.iter().map(GroupKey::new).collect()
}

#[cfg(test)]
mod tests;
