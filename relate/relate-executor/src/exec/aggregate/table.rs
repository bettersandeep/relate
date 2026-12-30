//! The group table: the index from a group's key to its slot, the groups'
//! seeds, and the groups' accumulators — all flat, all indexed by group.
//!
//! A group is one entry in the index (its fixed-size [`KeyTuple`]), one
//! slot of the seed store (only the first-row columns the finish reads,
//! [`SeedStore`]) and one slot in each accumulator column
//! ([`AccTable`]). Groups are appended in landing order and never removed,
//! so the index order is the observable emission order.
//!
//! # What a group costs
//!
//! The aggregation's [`GroupBill`] (`bill`) charges each landing once,
//! from the real layout, and that one figure feeds both the expression
//! budget's running total and the statement's workspace ledger. Per group:
//!
//! * the index entry: the key tuple (24 bytes), its 8-byte hash and the
//!   8-byte table slot, under the reservation model's doubling;
//! * the key's heap: nothing for a word key (null, integer, node id, …),
//!   one 24-byte tree plus its payload for a string/list/map/NaN part, and
//!   16 bytes a part for a multi-part key's slice;
//! * the seed: the first-seen key values the items read and the kept
//!   first-row columns, 24 bytes each plus any payload the group solely
//!   owns — or, in the whole-row mode, the row;
//! * the accumulators: eight bytes for `count(*)`, a streaming fold and
//!   the bytes it holds for `sum`/`avg`/`min`/`max`/`count(x)`, and the
//!   retained operands of `collect`/percentiles as they settle.
//!
//! So `WITH v, count(*) AS n` over node keys costs 88 bytes a group before
//! the reservation model's doubling (the key's 16, the kept node's 24, the
//! counter's 8, the entry's 40), however many other columns the input rows
//! carry.

use indexmap::IndexMap;
use relate_core::Result;

use crate::overlay::ExecGraph;
use crate::row::Row;
use crate::workspace::buffer_growth;

use super::bill::GroupBill;
use super::columns::AccTable;
use super::growth::{stepped_buffer_growth, stepped_cap, STEPPED_INDEX_THRESHOLD};
use super::key::{KeyTuple, KeyValues};
use super::seed::SeedStore;

/// Bytes of one `IndexMap` bucket (`entries` vec: key tuple + cached hash).
const INDEX_BUCKET_BYTES: u64 = (size_of::<KeyTuple>() + size_of::<usize>()) as u64;

/// Bytes of one `IndexMap` hash-table slot (`indices` table).
const INDEX_SLOT_BYTES: u64 = size_of::<usize>() as u64;

/// Every group of one aggregation.
pub(super) struct GroupTable<'e> {
    pub(super) index: IndexMap<KeyTuple, ()>,
    pub(super) seeds: SeedStore,
    pub(super) accs: AccTable<'e>,
    /// How rows find their group: `new` starts the table keyed and
    /// [`GroupTable::open_keyless`] switches an aggregation with no grouping
    /// key to its one group, before the first landing.
    grouping: Grouping,
}

/// The grouping mode of one aggregation, written once by `new` or
/// [`GroupTable::open_keyless`].
enum Grouping {
    /// Rows are grouped by their key through the index.
    Keyed,
    /// No grouping key: one group, at the index `open_keyless` inserted it,
    /// so a landing needs no key lookup. The group is opened before any row
    /// arrives (the ADR-0453 phantom group of an empty input); its seed is
    /// the first row's kept columns, taken when that row lands
    /// (`seed_pending` until then).
    Keyless { group: usize, seed_pending: bool },
}

/// How an offered row's key met the table.
pub(super) enum Landing {
    /// An existing group (its index) and whether this row becomes its
    /// seed (only the keyless group's first row does).
    Existing { group: usize, as_seed: bool },
    /// A new group's index.
    New { group: usize },
}

impl<'e> GroupTable<'e> {
    pub(super) fn new(seeds: SeedStore, accs: AccTable<'e>) -> Self {
        Self {
            index: IndexMap::new(),
            seeds,
            accs,
            grouping: Grouping::Keyed,
        }
    }

    /// Bytes of the index entry the next group adds: `entries` grows by
    /// sub-linear stepped increments above 64K groups, while the hash-table
    /// slot array remains power-of-two.
    fn entry_bytes(&self) -> u64 {
        let n = self.index.len();
        stepped_buffer_growth(n, n + 1, INDEX_BUCKET_BYTES).saturating_add(buffer_growth(
            n,
            n + 1,
            INDEX_SLOT_BYTES,
        ))
    }

    /// Above [`STEPPED_INDEX_THRESHOLD`], reserve the next stepped entry
    /// capacity via `reserve_exact` so `IndexMap::entries` grows in sub-linear
    /// increments rather than doubling `2^20 -> 2^21`.
    fn grow_index_stepped_if_full(&mut self) {
        let n = self.index.len();
        if n >= STEPPED_INDEX_THRESHOLD && n >= self.index.capacity() {
            let target = stepped_cap(n + 1);
            let additional = target.checked_sub(n).expect("stepped_cap(n + 1) exceeds n");
            self.index.reserve_exact(additional);
        }
    }

    /// Seed the keyless group before any row arrives: one empty-keyed
    /// entry and its accumulator slots, billed through the same sequence
    /// a row landing pays.
    pub(super) fn open_keyless(
        &mut self,
        graph: &ExecGraph<'_>,
        bill: &mut GroupBill,
    ) -> Result<()> {
        bill.add(graph, self.entry_bytes() + self.accs.landing_bytes())?;
        self.accs.open_group();
        let (group, _) = self.index.insert_full(KeyTuple::keyless(), ());
        self.grouping = Grouping::Keyless {
            group,
            seed_pending: true,
        };
        Ok(())
    }

    /// Look `key` up and bill what `row` adds: a new group's entry, key,
    /// seed and accumulator slots, or — for the keyless group's first row —
    /// its seed. A row joining an occupied group adds nothing: the group
    /// keeps constant-size accumulators, never its rows.
    pub(super) fn land(
        &mut self,
        graph: &ExecGraph<'_>,
        bill: &mut GroupBill,
        key: KeyTuple,
        keys: &KeyValues,
        row: &Row,
    ) -> Result<Landing> {
        if let Grouping::Keyless {
            group,
            seed_pending,
        } = &mut self.grouping
        {
            // One group: hashing the empty key per row finds nothing the
            // table does not already know. A row joining it adds nothing
            // but the seed of the group's first row.
            debug_assert!(
                key.is_keyless(),
                "a keyless table is offered only the keyless key"
            );
            let group = *group;
            let as_seed = *seed_pending;
            if as_seed {
                bill.add(graph, self.seeds.landing_bytes(group, keys, row)?)?;
                // Cleared where it is owned: a failed bill above leaves it
                // pending, a landed seed never bills again.
                *seed_pending = false;
            }
            return Ok(Landing::Existing { group, as_seed });
        }
        if let Some(group) = self.index.get_index_of(&key) {
            return Ok(Landing::Existing {
                group,
                as_seed: false,
            });
        }
        let group = self.index.len();
        let entry_bytes = self.entry_bytes();
        let bytes = entry_bytes
            .saturating_add(key.heap_bytes())
            .saturating_add(self.seeds.landing_bytes(group, keys, row)?)
            .saturating_add(self.accs.landing_bytes());
        bill.add(graph, bytes)?;
        self.grow_index_stepped_if_full();
        let (inserted, _) = self.index.insert_full(key, ());
        debug_assert_eq!(inserted, group);
        self.accs.open_group();
        Ok(Landing::New { group })
    }
}

#[cfg(test)]
mod tests {
    use relate_core::Value;

    use crate::exec::test_support::group_with_vals;
    use crate::graph::Graph;
    use crate::overlay::ExecGraph;
    use crate::row::Row;

    use super::*;

    fn offered_row(value: i64) -> Row {
        group_with_vals(&[Value::Int(value)]).remove(0)
    }

    /// The keyless group is seeded by its first row only: that landing is the
    /// seed and bills it; every later row joins the same group, is not a seed
    /// and bills nothing. A seed flag that never cleared would bill every row's
    /// seed again and land each as one.
    #[test]
    fn a_keyless_table_seeds_its_group_with_the_first_row_only() {
        let g = Graph::default();
        let graph = ExecGraph::read(&g);
        let mut bill = GroupBill::open(&graph).unwrap();
        let mut table = GroupTable::new(SeedStore::Whole(Vec::new()), AccTable::new(Vec::new()));
        table.open_keyless(&graph, &mut bill).unwrap();
        let empty_key = KeyTuple::keyless;

        let first = offered_row(1);
        let before_first = bill.total();
        let landing = table
            .land(
                &graph,
                &mut bill,
                empty_key(),
                &KeyValues::Many(Vec::new()),
                &first,
            )
            .unwrap();
        assert!(matches!(
            landing,
            Landing::Existing {
                group: 0,
                as_seed: true
            }
        ));
        assert!(bill.total() > before_first, "the first row bills its seed");

        let second = offered_row(2);
        let before_second = bill.total();
        let landing = table
            .land(
                &graph,
                &mut bill,
                empty_key(),
                &KeyValues::Many(Vec::new()),
                &second,
            )
            .unwrap();
        assert!(matches!(
            landing,
            Landing::Existing {
                group: 0,
                as_seed: false
            }
        ));
        assert_eq!(bill.total(), before_second, "a later row bills nothing");
    }
}
