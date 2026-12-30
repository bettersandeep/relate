//! A statement-scoped lookup for `x IN <the same list>` over a long list.
//!
//! `x IN $ids` binds one `Arc<Vec<Value>>` per statement, so the bound `Arc`
//! is the same allocation on every row. While a [`MembershipIndexGuard`] is
//! active on this thread, this module remembers the last long list it saw
//! (holding a `Weak`) and, from the second sighting on, answers an exact
//! `Int`-in-all-`Int` or `String`-in-all-`String` probe by binary search,
//! charging the table allocation speculatively through `WorkspaceCharge`.
//! Dropping the guard clears the slot so nothing stays retained after the
//! statement or worker finishes.
//!
//! Three-valued logic decides what is left to the scan. The index is built
//! only for a list whose every member is an `Int` (or every member a
//! `String`) — no null, no float, no mixed types — and answers only a probe
//! of the same type: the answer is then exactly `true`/`false`, never null.
//! A null probe, a float probe (`1.0 IN [1]` is true, NaN never), a probe of
//! another type, a short list and a list with any null or mixed member all
//! take the unchanged linear scan, so the result is identical by
//! construction.

use std::cell::RefCell;
use std::marker::PhantomData;
use std::mem::size_of;
use std::sync::{Arc, Weak};

use relate_core::tokens::WorkspaceCharge;
use relate_core::{NodeId, RelId, Value};

use super::fold::membership;

const MIN_INDEXED_LEN: usize = 9;
/// Per-thread table byte ceiling when workspace token accounting is disabled
/// (no active admission pool); accounted runs bound the table via
/// [`WorkspaceCharge::try_retain_with`] instead.
const MAX_UNACCOUNTED_INDEX_BYTES: u64 = 16 << 20;

enum Index {
    Ints {
        table: Vec<i64>,
        _charge: WorkspaceCharge,
    },
    /// Sorted clones of the list's own `Arc<str>` entries: each slot holds a
    /// fat pointer (`size_of::<Arc<str>>()`) without duplicating string bytes.
    Strings {
        table: Vec<Arc<str>>,
        _charge: WorkspaceCharge,
    },
    /// Sorted deduplicated node ids for all-`Node` lists (e.g. `b IN ns`
    /// where `ns = collect(DISTINCT a)`).
    Nodes {
        table: Vec<NodeId>,
        _charge: WorkspaceCharge,
    },
    /// Sorted deduplicated relationship ids for all-`Relationship` lists.
    Relationships {
        table: Vec<RelId>,
        _charge: WorkspaceCharge,
    },
    Unindexable,
}

struct Slot {
    list: Weak<Vec<Value>>,
    index: Option<Index>,
}

enum Scope {
    Inactive,
    Active { last: Option<Slot> },
}

thread_local! {
    static SCOPE: RefCell<Scope> = const { RefCell::new(Scope::Inactive) };
}

/// Statement/worker scope guard for the thread-local membership index.
/// `!Send`: `Drop` restores and clears this thread's `SCOPE`, so the guard
/// must drop on the thread that entered it.
#[must_use = "bind the guard for the statement/worker scope; dropping it immediately clears and disables the membership index"]
pub(crate) struct MembershipIndexGuard {
    restore: Scope,
    _thread_affine: PhantomData<*const ()>,
}

impl MembershipIndexGuard {
    pub(crate) fn enter() -> Self {
        let restore = SCOPE.with(|cell| {
            let mut scope = cell.borrow_mut();
            match *scope {
                Scope::Active { .. } => Scope::Active { last: None },
                Scope::Inactive => {
                    *scope = Scope::Active { last: None };
                    Scope::Inactive
                }
            }
        });
        Self {
            restore,
            _thread_affine: PhantomData,
        }
    }
}

impl Drop for MembershipIndexGuard {
    fn drop(&mut self) {
        SCOPE.with(|cell| {
            *cell.borrow_mut() = std::mem::replace(&mut self.restore, Scope::Inactive);
        });
    }
}

fn table<T: Ord>(items: impl Iterator<Item = Option<T>>) -> Option<Vec<T>> {
    let mut table: Vec<T> = items.collect::<Option<_>>()?;
    table.sort_unstable();
    table.dedup();
    Some(table)
}

fn admit_table_bytes(bytes: u64) -> Option<WorkspaceCharge> {
    if !relate_core::tokens::workspace_budget_enforced() && bytes > MAX_UNACCOUNTED_INDEX_BYTES {
        return None;
    }
    WorkspaceCharge::try_retain_with(|| bytes)
}

fn build_typed<T: Ord>(
    list: &[Value],
    extract: impl Fn(&Value) -> Option<T>,
    wrap: impl FnOnce(Vec<T>, WorkspaceCharge) -> Index,
) -> Index {
    let Some(bytes) = u64::try_from(list.len())
        .ok()
        .and_then(|n| n.checked_mul(size_of::<T>() as u64))
    else {
        return Index::Unindexable;
    };
    let Some(charge) = admit_table_bytes(bytes) else {
        return Index::Unindexable;
    };
    let Some(table) = table(list.iter().map(extract)) else {
        return Index::Unindexable;
    };
    wrap(table, charge)
}

fn build(list: &[Value]) -> Index {
    match list.first() {
        Some(Value::Int(_)) => build_typed(
            list,
            |v| match v {
                Value::Int(i) => Some(*i),
                _ => None,
            },
            |table, _charge| Index::Ints { table, _charge },
        ),
        Some(Value::String(_)) => build_typed(
            list,
            |v| match v {
                Value::String(s) => Some(Arc::clone(s)),
                _ => None,
            },
            |table, _charge| Index::Strings { table, _charge },
        ),
        Some(Value::Node(_)) => build_typed(
            list,
            |v| match v {
                Value::Node(n) => Some(n.id),
                _ => None,
            },
            |table, _charge| Index::Nodes { table, _charge },
        ),
        Some(Value::Relationship(_)) => build_typed(
            list,
            |v| match v {
                Value::Relationship(r) => Some(r.id),
                _ => None,
            },
            |table, _charge| Index::Relationships { table, _charge },
        ),
        _ => Index::Unindexable,
    }
}

/// Sole production entry for `x IN list`: uses the statement-scoped binary
/// search index when built, otherwise falls back to [`membership`]. Callers
/// outside this module must not invoke [`membership`] directly.
pub(crate) fn member_of(x: &Value, list: &Arc<Vec<Value>>) -> Value {
    indexed_membership(x, list).map_or_else(|| membership(x, list), Value::Bool)
}

fn indexed_membership(x: &Value, list: &Arc<Vec<Value>>) -> Option<bool> {
    if list.len() < MIN_INDEXED_LEN
        || !matches!(
            x,
            Value::Int(_) | Value::String(_) | Value::Node(_) | Value::Relationship(_)
        )
    {
        return None;
    }
    SCOPE.with(|cell| {
        let mut scope = cell.borrow_mut();
        let Scope::Active { last } = &mut *scope else {
            return None;
        };
        let seen = match last.as_mut() {
            Some(slot) if std::ptr::eq(slot.list.as_ptr(), Arc::as_ptr(list)) => slot,
            _ => {
                *last = Some(Slot {
                    list: Arc::downgrade(list),
                    index: None,
                });
                return None;
            }
        };
        match (x, seen.index.get_or_insert_with(|| build(list))) {
            (Value::Int(i), Index::Ints { table, .. }) => Some(table.binary_search(i).is_ok()),
            (Value::String(s), Index::Strings { table, .. }) => {
                Some(table.binary_search_by(|m| (**m).cmp(&**s)).is_ok())
            }
            (Value::Node(n), Index::Nodes { table, .. }) => {
                Some(table.binary_search(&n.id).is_ok())
            }
            (Value::Relationship(r), Index::Relationships { table, .. }) => {
                Some(table.binary_search(&r.id).is_ok())
            }
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::super::fold::membership;
    use super::*;

    fn ints(xs: &[i64]) -> Arc<Vec<Value>> {
        Arc::new(xs.iter().map(|i| Value::Int(*i)).collect())
    }

    /// The differential: the one production entry (called repeatedly so
    /// the index builds) against the linear `membership` scan, null
    /// outcomes included.
    fn agrees(probe: &Value, list: &Arc<Vec<Value>>) {
        let scan = membership(probe, list);
        for _ in 0..3 {
            assert_eq!(
                member_of(probe, list),
                scan,
                "probe {probe:?} over {list:?}"
            );
        }
    }

    fn probes() -> Vec<Value> {
        vec![
            Value::Null,
            Value::Int(0),
            Value::Int(5),
            Value::Int(-3),
            Value::Int(i64::MAX),
            Value::Float(5.0),
            Value::Float(5.5),
            Value::Float(f64::NAN),
            Value::Bool(true),
            Value::String("a".into()),
            Value::String("".into()),
            Value::String("zz".into()),
            Value::List(Arc::new(vec![Value::Int(1)])),
        ]
    }

    #[test]
    fn matches_the_scan_over_adversarial_lists() {
        let _guard = MembershipIndexGuard::enter();
        let strings = |xs: &[&str]| {
            Arc::new(
                xs.iter()
                    .map(|s| Value::String((*s).into()))
                    .collect::<Vec<_>>(),
            )
        };
        let mut lists = vec![
            ints(&[]),
            ints(&[1, 2, 3]),
            ints(&[9, 5, 5, 1, 0, -3, 7, 7, 2, 4, 6, i64::MAX]),
            strings(&["a", "b", "a", "c", "d", "e", "f", "g", "h", "i", ""]),
        ];
        let mut with_null = (0..12).map(Value::Int).collect::<Vec<_>>();
        with_null.push(Value::Null);
        lists.push(Arc::new(with_null));
        let mut with_float = (0..12).map(Value::Int).collect::<Vec<_>>();
        with_float.push(Value::Float(5.0));
        lists.push(Arc::new(with_float));
        let mut with_nan = (0..12).map(Value::Int).collect::<Vec<_>>();
        with_nan.push(Value::Float(f64::NAN));
        lists.push(Arc::new(with_nan));
        let mut mixed = (0..6).map(Value::Int).collect::<Vec<_>>();
        mixed.extend((0..6).map(|i| Value::String(format!("s{i}").into())));
        lists.push(Arc::new(mixed));
        for list in &lists {
            for probe in probes() {
                agrees(&probe, list);
            }
        }
    }

    #[test]
    fn builds_only_on_the_second_sighting_of_one_allocation() {
        let _guard = MembershipIndexGuard::enter();
        let list = ints(&(0..20).collect::<Vec<_>>());
        assert_eq!(indexed_membership(&Value::Int(3), &list), None);
        assert_eq!(indexed_membership(&Value::Int(3), &list), Some(true));
        assert_eq!(indexed_membership(&Value::Int(99), &list), Some(false));
        let other = ints(&(0..20).collect::<Vec<_>>());
        assert_eq!(indexed_membership(&Value::Int(3), &other), None);
        assert_eq!(indexed_membership(&Value::Int(3), &other), Some(true));
        assert_eq!(indexed_membership(&Value::Null, &other), None);
        assert_eq!(indexed_membership(&Value::Int(99), &other), Some(false));
    }

    #[test]
    fn short_lists_are_never_indexed() {
        let _guard = MembershipIndexGuard::enter();
        let list = ints(&[1, 2, 3]);
        for _ in 0..3 {
            assert_eq!(indexed_membership(&Value::Int(1), &list), None);
        }
    }

    #[test]
    fn indexes_lists_past_former_length_and_string_byte_ceilings() {
        let _guard = MembershipIndexGuard::enter();
        let large_ints = ints(&(0..70_000_i64).collect::<Vec<_>>());
        assert_eq!(indexed_membership(&Value::Int(65_536), &large_ints), None);
        assert_eq!(
            indexed_membership(&Value::Int(65_536), &large_ints),
            Some(true)
        );
        assert_eq!(
            indexed_membership(&Value::Int(70_000), &large_ints),
            Some(false)
        );

        let large_strings: Arc<Vec<Value>> = Arc::new(
            (0..53_000)
                .map(|i| Value::String(format!("Item:{i:015}").into()))
                .collect(),
        );
        let hit = Value::String("Item:000000000052999".into());
        let miss = Value::String("Item:000000000099999".into());
        assert_eq!(indexed_membership(&hit, &large_strings), None);
        assert_eq!(indexed_membership(&hit, &large_strings), Some(true));
        assert_eq!(indexed_membership(&miss, &large_strings), Some(false));
    }

    #[test]
    fn guard_drop_clears_slot_and_releases_pinned_strings() {
        let first: Arc<str> = Arc::from("Item:0000000");
        let list: Arc<Vec<Value>> = Arc::new(
            std::iter::once(Value::String(Arc::clone(&first)))
                .chain((1..20).map(|i| Value::String(format!("Item:{i:07}").into())))
                .collect(),
        );
        let probe = Value::String(Arc::from("Item:0000000"));
        assert_eq!(Arc::strong_count(&first), 2);
        {
            let _guard = MembershipIndexGuard::enter();
            assert_eq!(indexed_membership(&probe, &list), None);
            assert_eq!(indexed_membership(&probe, &list), Some(true));
            assert_eq!(Arc::strong_count(&first), 3);
        }
        assert_eq!(Arc::strong_count(&first), 2);
        assert!(SCOPE.with(|c| matches!(*c.borrow(), Scope::Inactive)));
    }

    #[test]
    fn unaccounted_path_caps_table_bytes() {
        assert!(admit_table_bytes(MAX_UNACCOUNTED_INDEX_BYTES).is_some());
        assert!(admit_table_bytes(MAX_UNACCOUNTED_INDEX_BYTES + 1).is_none());
    }

    #[test]
    fn tight_workspace_pool_declines_without_sticky_error() {
        let mut ledger = crate::test_support::capped_ledger(8192);
        relate_core::tokens::with_installed_ledger(&mut ledger, || {
            let _guard = MembershipIndexGuard::enter();
            let list = ints(&(0..10_000_i64).collect::<Vec<_>>());
            for _ in 0..3 {
                assert_eq!(indexed_membership(&Value::Int(42), &list), None);
            }
            assert_eq!(member_of(&Value::Int(42), &list), Value::Bool(true));
            assert!(relate_core::tokens::poll().is_ok());
        });
    }

    #[test]
    fn outside_guard_never_retains_index() {
        let list = ints(&(0..20).collect::<Vec<_>>());
        for _ in 0..3 {
            assert_eq!(indexed_membership(&Value::Int(3), &list), None);
        }
        assert!(SCOPE.with(|c| matches!(*c.borrow(), Scope::Inactive)));
        assert_eq!(member_of(&Value::Int(3), &list), Value::Bool(true));
    }

    #[test]
    fn nested_guards_clear_on_inner_drop_and_keep_indexing_outer() {
        let outer = ints(&(0..20).collect::<Vec<_>>());
        let inner = ints(&(100..120).collect::<Vec<_>>());
        {
            let _outer_guard = MembershipIndexGuard::enter();
            assert_eq!(indexed_membership(&Value::Int(1), &outer), None);
            assert_eq!(indexed_membership(&Value::Int(1), &outer), Some(true));
            {
                let _inner_guard = MembershipIndexGuard::enter();
                assert_eq!(indexed_membership(&Value::Int(101), &inner), None);
                assert_eq!(indexed_membership(&Value::Int(101), &inner), Some(true));
            }
            assert!(SCOPE.with(|c| matches!(*c.borrow(), Scope::Active { last: None })));
            assert_eq!(indexed_membership(&Value::Int(2), &outer), None);
            assert_eq!(indexed_membership(&Value::Int(2), &outer), Some(true));
        }
        assert!(SCOPE.with(|c| matches!(*c.borrow(), Scope::Inactive)));
    }

    #[test]
    fn dead_weak_entry_misses_and_rebuilds_for_fresh_list() {
        let _guard = MembershipIndexGuard::enter();
        {
            let first = ints(&(0..20).collect::<Vec<_>>());
            assert_eq!(indexed_membership(&Value::Int(1), &first), None);
            assert_eq!(indexed_membership(&Value::Int(1), &first), Some(true));
        }
        let fresh = ints(&(100..120).collect::<Vec<_>>());
        assert_eq!(indexed_membership(&Value::Int(101), &fresh), None);
        assert_eq!(indexed_membership(&Value::Int(101), &fresh), Some(true));
    }

    #[test]
    fn node_and_relationship_lists_index_and_match_linear_scan() {
        let _guard = MembershipIndexGuard::enter();

        let make_node = |id: NodeId| {
            Value::Node(Arc::new(relate_core::Node::new(
                id,
                Arc::new(Vec::new()),
                Arc::new(relate_core::PropertyMap::default()),
            )))
        };
        let make_rel = |id: RelId| {
            Value::Relationship(Arc::new(relate_core::Relationship::new(
                id,
                1,
                2,
                "E".into(),
                Arc::new(relate_core::PropertyMap::default()),
            )))
        };

        let node_list = Arc::new((0..20i64).map(make_node).collect::<Vec<_>>());
        assert_eq!(indexed_membership(&make_node(5), &node_list), None);
        assert_eq!(indexed_membership(&make_node(5), &node_list), Some(true));
        assert_eq!(indexed_membership(&make_node(99), &node_list), Some(false));
        for probe in [
            make_node(0),
            make_node(19),
            make_node(42),
            Value::Int(5),
            Value::Null,
            make_rel(5),
        ] {
            assert_eq!(
                member_of(&probe, &node_list),
                membership(&probe, &node_list)
            );
        }

        // Mixed list with Null must decline indexing and preserve 3VL Null.
        let mut with_null = (0..15i64).map(make_node).collect::<Vec<_>>();
        with_null.push(Value::Null);
        let with_null = Arc::new(with_null);
        assert_eq!(indexed_membership(&make_node(99), &with_null), None);
        assert_eq!(indexed_membership(&make_node(99), &with_null), None);
        assert_eq!(member_of(&make_node(99), &with_null), Value::Null);
        assert_eq!(member_of(&make_node(3), &with_null), Value::Bool(true));

        let rel_list = Arc::new((10..30i64).map(make_rel).collect::<Vec<_>>());
        assert_eq!(indexed_membership(&make_rel(15), &rel_list), None);
        assert_eq!(indexed_membership(&make_rel(15), &rel_list), Some(true));
        assert_eq!(indexed_membership(&make_rel(99), &rel_list), Some(false));
        for probe in [
            make_rel(10),
            make_rel(29),
            make_rel(50),
            make_node(15),
            Value::Null,
        ] {
            assert_eq!(member_of(&probe, &rel_list), membership(&probe, &rel_list));
        }
    }
}
