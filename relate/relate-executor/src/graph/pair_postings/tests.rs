use super::*;
use relate_core::Value;

fn key(v: Value) -> GroupKey {
    GroupKey::for_property_index(&v).expect("indexable value")
}

/// A table holding the first [`PRESIZE_PREFIX`] ids, id `i` posted under
/// `value(i)`: the state a build presizes from.
fn prefix_filled(value: impl Fn(i64) -> Value) -> PairPostings {
    let mut p = PairPostings::default();
    for id in 0..PRESIZE_PREFIX as i64 {
        p.post(&key(value(id)), id);
    }
    p
}

#[test]
fn a_bucket_is_one_inline_id_until_a_second_arrives() {
    let mut p = PairPostings::default();
    let k = key(Value::Int(7));
    assert_eq!(p.bucket(&k), None);
    p.post(&k, 42);
    assert_eq!(p.ids(&k), &[42]);
    p.post(&k, 42);
    assert_eq!(p.ids(&k), &[42], "a repeated post is idempotent");
    p.post(&k, 5);
    assert_eq!(p.ids(&k), &[5, 42], "Many is ascending");
}

#[test]
fn many_stays_sorted_and_deduplicated_under_any_post_order() {
    let mut p = PairPostings::default();
    let k = key(Value::String("x".into()));
    for id in [9, 3, 7, 3, 1, 9, 5] {
        p.post(&k, id);
    }
    assert_eq!(p.ids(&k), &[1, 3, 5, 7, 9]);
}

#[test]
fn removal_demotes_to_one_and_an_emptied_bucket_leaves_the_table() {
    let mut p = PairPostings::default();
    let k = key(Value::Int(1));
    for id in [4, 8, 6] {
        p.post(&k, id);
    }
    p.unpost(&k, 6);
    assert_eq!(p.ids(&k), &[4, 8]);
    p.unpost(&k, 4);
    assert_eq!(p.ids(&k), &[8], "one id left is the inline form again");
    p.unpost(&k, 99);
    assert_eq!(p.ids(&k), &[8], "an absent id is a no-op");
    p.unpost(&k, 8);
    assert_eq!(p.bucket(&k), None);
    assert_eq!(p.len(), 0, "the empty bucket's entry is gone");
    p.unpost(&k, 8);
}

#[test]
fn an_integral_float_shares_the_integer_bucket() {
    let mut p = PairPostings::default();
    p.post(&key(Value::Int(3)), 10);
    p.post(&key(Value::Float(3.0)), 11);
    assert_eq!(p.ids(&key(Value::Int(3))), &[10, 11]);
    assert_eq!(p.ids(&key(Value::Float(3.0))), &[10, 11]);
    assert_eq!(p.len(), 1, "one equivalence class, one bucket");
    // A non-integral float is its own class, off the integer table.
    p.post(&key(Value::Float(3.5)), 12);
    assert_eq!(p.ids(&key(Value::Float(3.5))), &[12]);
    assert_eq!(p.ids(&key(Value::Int(3))), &[10, 11]);
}

#[test]
fn keys_come_back_in_the_canonical_group_key_order_across_both_tables() {
    let mut p = PairPostings::default();
    let values = [
        Value::String("b".into()),
        Value::Int(30),
        Value::Float(1.5),
        Value::Bool(true),
        Value::Int(-4),
        Value::String("a".into()),
    ];
    for (n, v) in values.iter().enumerate() {
        p.post(&key(v.clone()), n as i64);
    }
    let mut want: Vec<GroupKey> = values.iter().cloned().map(key).collect();
    want.sort();
    assert_eq!(p.keys_sorted(), want);
}

#[test]
fn an_ascending_bulk_post_appends_and_matches_a_shuffled_one() {
    let mut asc = PairPostings::default();
    let mut shuffled = PairPostings::default();
    let k = key(Value::Int(0));
    let ids: Vec<i64> = (0..2000).collect();
    for id in &ids {
        asc.post(&k, *id);
    }
    // A deterministic permutation of the same ids.
    for step in 0..ids.len() as i64 {
        shuffled.post(&k, (step * 7919) % ids.len() as i64);
    }
    assert_eq!(asc.ids(&k), shuffled.ids(&k));
    assert_eq!(asc.ids(&k).len(), 2000);
}

#[test]
fn a_bucket_entry_is_a_key_word_and_a_slot_word() {
    // The point of the slot: a unique key pays no `Vec` header.
    assert_eq!(std::mem::size_of::<Slot>(), 8);
    assert_eq!(std::mem::size_of::<(i64, Slot)>(), 16);
    let slab = Slab::default();
    assert_eq!(Slot::one(1).ids(&slab), &[1]);
}

#[test]
fn shrinking_after_a_build_keeps_every_bucket_and_leaves_no_slack() {
    let mut p = PairPostings::default();
    let many = key(Value::Int(1));
    let one = key(Value::String("solo".into()));
    for id in 0..100 {
        p.post(&many, id);
    }
    p.post(&one, 7);
    p.shrink_to_fit();
    assert_eq!(p.ids(&many).len(), 100);
    assert_eq!(p.ids(&one), &[7]);
    let Some(SlotKind::Many(index)) = p.ints.map.get(&1).map(|s| s.kind()) else {
        panic!("expected a Many bucket");
    };
    let list = &p.ints.slab.lists[index];
    assert_eq!(list.capacity(), list.len());
}

#[test]
fn a_demoted_bucket_returns_its_slab_slot_for_the_next_many_bucket() {
    let mut p = PairPostings::default();
    let (a, b) = (key(Value::Int(1)), key(Value::Int(2)));
    for id in [4, 8] {
        p.post(&a, id);
    }
    assert_eq!(p.ints.slab.lists.len(), 1);
    p.unpost(&a, 4);
    assert_eq!(p.ints.slab.free, vec![0], "the singleton freed its list");
    for id in [1, 2] {
        p.post(&b, id);
    }
    assert_eq!(p.ints.slab.lists.len(), 1, "the freed slot is reused");
    assert!(p.ints.slab.free.is_empty());
    assert_eq!(p.ids(&a), &[8]);
    assert_eq!(p.ids(&b), &[1, 2]);
}

#[test]
fn id_zero_and_a_large_id_stay_inline() {
    let mut p = PairPostings::default();
    let (z, big) = (key(Value::Int(0)), key(Value::Int(1)));
    p.post(&z, 0);
    p.post(&big, i64::MAX - 1);
    assert_eq!(p.ids(&z), &[0]);
    assert_eq!(p.ids(&big), &[i64::MAX - 1]);
    assert!(
        p.ints.slab.lists.is_empty(),
        "singletons never touch the slab"
    );
}

#[test]
#[should_panic(expected = "non-negative")]
fn a_virtual_negative_id_is_never_posted() {
    PairPostings::default().post(&key(Value::Int(1)), -3);
}

#[test]
#[should_panic(expected = "non-negative")]
fn a_negative_id_is_refused_into_an_existing_many_bucket() {
    let mut p = PairPostings::default();
    let k = key(Value::Int(1));
    p.post(&k, 4);
    p.post(&k, 9);
    p.post(&k, -3);
}

#[test]
fn a_nearly_unique_prefix_reserves_for_the_rest_of_the_build() {
    let mut p = prefix_filled(Value::Int);
    let (before, _) = p.capacities();
    p.presize(PRESIZE_PREFIX, 100_000, None);
    let (ints, others) = p.capacities();
    assert!(
        ints >= 100_000,
        "a unique key reserves the remaining candidates: {before} -> {ints}"
    );
    assert_eq!(others, 0, "the other table is untouched");
}

#[test]
fn a_low_cardinality_prefix_reserves_nothing() {
    let mut p = prefix_filled(|id| Value::Int(id % 5));
    let (before, _) = p.capacities();
    p.presize(PRESIZE_PREFIX, 10_000_000, None);
    assert_eq!(p.capacities().0, before);
}

#[test]
fn a_string_keyed_prefix_reserves_the_general_table_only() {
    let mut p = prefix_filled(|id| Value::String(format!("u{id}").into()));
    p.presize(PRESIZE_PREFIX, 50_000, None);
    let (ints, others) = p.capacities();
    assert!(others >= 50_000);
    assert_eq!(ints, 0);
}

#[test]
fn removing_an_absent_id_from_a_many_bucket_changes_nothing() {
    let mut p = PairPostings::default();
    let k = key(Value::Int(2));
    for id in [1, 2, 3] {
        p.post(&k, id);
    }
    p.unpost(&k, 99);
    assert_eq!(p.ids(&k), &[1, 2, 3]);
}

#[test]
fn published_distinct_sizes_the_table_whatever_the_prefix_looked_like() {
    // The prefix is ONE value: the sample would call the key low-cardinality
    // and reserve nothing; the statistics know the label has 100k values.
    let mut p = prefix_filled(|_| Value::Int(7));
    p.presize(PRESIZE_PREFIX, 200_000, Some(100_000));
    let (ints, others) = p.capacities();
    assert!(ints >= 105_000, "distinct plus the 5% margin: {ints}");
    assert!(ints < 200_000, "and not the whole candidate count: {ints}");
    assert_eq!(others, 0, "the general table is untouched");
}

#[test]
fn published_distinct_reserves_next_to_nothing_for_a_low_cardinality_key() {
    let mut p = prefix_filled(|id| Value::Int(id % 5));
    let before = p.capacities();
    p.presize(PRESIZE_PREFIX, 10_000_000, Some(5));
    assert_eq!(p.capacities(), before, "five values need no more room");
}

#[test]
fn published_distinct_is_capped_at_the_candidate_count_and_discounts_held_buckets() {
    let mut p = prefix_filled(Value::Int);
    // An estimate far above the candidates reserves the candidates, not more.
    p.presize(PRESIZE_PREFIX, 3_000, Some(u64::MAX));
    let (ints, _) = p.capacities();
    assert!((3_000..6_000).contains(&ints), "capped at total: {ints}");
}

#[test]
fn published_distinct_reserves_in_the_table_that_took_most_keys() {
    let mut p = prefix_filled(|id| Value::String(format!("s{id}").into()));
    p.presize(PRESIZE_PREFIX, 50_000, Some(40_000));
    let (ints, others) = p.capacities();
    assert!(others >= 42_000);
    assert_eq!(ints, 0);
}

#[test]
#[should_panic(expected = "a posted node id is a persisted, non-negative id, got -1")]
fn posting_a_negative_node_id_panics() {
    Slot::one(-1);
}

/// Measurement, not a gate: `cargo test --release -p relate-executor
/// string_pair_postings_per_node_footprint -- --ignored --nocapture`.
/// Posts one unique string per node into `PairPostings::others`, measuring
/// RSS delta, build time, and 1M lookup latency.
#[test]
#[ignore = "measurement"]
fn string_pair_postings_per_node_footprint() {
    const N: i64 = 1_000_000;
    println!(
        "size_of GroupKey={} align={} (GroupKey, Slot)={} Box<[GroupKey]>={}",
        std::mem::size_of::<GroupKey>(),
        std::mem::align_of::<GroupKey>(),
        std::mem::size_of::<(GroupKey, Slot)>(),
        std::mem::size_of::<Box<[GroupKey]>>(),
    );
    let before =
        relate_test_support::sampling::process_rss_bytes().expect("the platform reports RSS");
    let build_start = std::time::Instant::now();
    let mut p = PairPostings::default();
    for id in 0..N {
        let k = key(Value::String(format!("u{id:08}").into()));
        p.post(&k, id);
        if id + 1 == PRESIZE_PREFIX as i64 {
            p.presize(PRESIZE_PREFIX, N as usize, Some(N as u64));
        }
    }
    let build_ms = build_start.elapsed().as_secs_f64() * 1000.0;
    let after =
        relate_test_support::sampling::process_rss_bytes().expect("the platform reports RSS");
    assert_eq!(p.len(), N as usize);
    let delta = after.saturating_sub(before);
    println!(
        "PairPostings::others (1M unique strings): RSS delta {:.2} MiB ({} B/node), build {:.1} ms",
        delta as f64 / (1024.0 * 1024.0),
        delta / N as u64,
        build_ms,
    );

    // Pre-build 100k probe keys after measuring RSS so lookup timing excludes format!.
    const PROBES: usize = 100_000;
    let probe_keys: Vec<GroupKey> = (0..PROBES)
        .map(|i| key(Value::String(format!("u{:08}", i * 10).into())))
        .collect();
    let lookup_start = std::time::Instant::now();
    let mut hits: usize = 0;
    for _ in 0..10 {
        for k in &probe_keys {
            hits += std::hint::black_box(p.ids(k)).len();
        }
    }
    let lookup_elapsed = lookup_start.elapsed();
    assert_eq!(hits, 1_000_000);
    println!(
        "PairPostings::others (1M lookups): {:.1} ms ({:.1} ns/lookup)",
        lookup_elapsed.as_secs_f64() * 1000.0,
        lookup_elapsed.as_nanos() as f64 / 1_000_000.0,
    );
}

/// Measurement, not a gate: `cargo test --release -p relate-executor
/// unique_constraint_tuple_per_node_footprint -- --ignored --nocapture`.
/// Models 1M single-property UNIQUE constraint entries (`Box<[GroupKey]>`).
#[test]
#[ignore = "measurement"]
fn unique_constraint_tuple_per_node_footprint() {
    const N: i64 = 1_000_000;
    let before =
        relate_test_support::sampling::process_rss_bytes().expect("the platform reports RSS");
    let build_start = std::time::Instant::now();
    let mut map: std::collections::HashMap<Box<[GroupKey]>, i64> =
        std::collections::HashMap::with_capacity(N as usize);
    for id in 0..N {
        let tuple: Box<[GroupKey]> = Box::new([key(Value::String(format!("u{id:08}").into()))]);
        map.insert(tuple, id);
    }
    let build_ms = build_start.elapsed().as_secs_f64() * 1000.0;
    let after =
        relate_test_support::sampling::process_rss_bytes().expect("the platform reports RSS");
    assert_eq!(map.len(), N as usize);
    let delta = after.saturating_sub(before);
    println!(
        "UNIQUE constraint tuples (1M unique strings): RSS delta {:.2} MiB ({} B/node), build {:.1} ms",
        delta as f64 / (1024.0 * 1024.0),
        delta / N as u64,
        build_ms,
    );

    const PROBES: usize = 100_000;
    let probe_keys: Vec<Box<[GroupKey]>> = (0..PROBES)
        .map(|i| {
            Box::new([key(Value::String(format!("u{:08}", i * 10).into()))]) as Box<[GroupKey]>
        })
        .collect();
    let lookup_start = std::time::Instant::now();
    let mut hits: usize = 0;
    for _ in 0..10 {
        for k in &probe_keys {
            if std::hint::black_box(map.get(k)).is_some() {
                hits += 1;
            }
        }
    }
    let lookup_elapsed = lookup_start.elapsed();
    assert_eq!(hits, 1_000_000);
    println!(
        "UNIQUE constraint tuples (1M lookups): {:.1} ms ({:.1} ns/lookup)",
        lookup_elapsed.as_secs_f64() * 1000.0,
        lookup_elapsed.as_nanos() as f64 / 1_000_000.0,
    );
}
