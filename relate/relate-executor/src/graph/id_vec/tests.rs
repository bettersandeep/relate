use super::*;

#[test]
fn insert_reads_back_and_a_removed_id_is_a_hole() {
    let ids = IdVec::new();
    assert!(ids.is_empty());
    ids.insert(0, "a");
    ids.insert(2, "c");
    assert_eq!(ids.span(), 3);
    assert_eq!(ids.len(), 2);
    assert_eq!(*ids.get(&0).unwrap(), "a");
    assert!(ids.get(&1).is_none());
    assert_eq!(ids.remove(&0), Some("a"));
    assert!(!ids.contains_key(&0));
    assert_eq!(ids.span(), 3, "a hole does not shrink the logical span");
    assert_eq!(ids.len(), 1);
    assert_eq!(ids.keys(), vec![2]);
}

#[test]
fn growth_reserves_the_dense_ladder() {
    let ids = IdVec::new();
    for id in 0..3 {
        ids.insert(id, id);
    }
    let store = ids.slots.read().unwrap();
    assert_eq!(store.pages.len(), 1);
    assert_eq!(store.pages[0].slots.len(), 3);
    assert_eq!(
        store.pages[0].slots.capacity(),
        crate::memory::dense_reserved(3).unwrap()
    );
}

#[test]
fn a_span_just_past_a_power_of_two_stays_under_the_ladder() {
    let ids = IdVec::new();
    for id in 0..33 {
        ids.insert(id, id);
    }
    let reserved = ids.slots.read().unwrap().pages[0].slots.capacity();
    assert_eq!(reserved, 40);
    assert!(reserved * 2 < 33 * 3, "the ladder stays under 1.5x");
    let slot = size_of::<Option<i64>>() as u64;
    assert_eq!(
        ids.array_bytes(),
        crate::memory::dense_span_bytes(1, page_dir_stride::<i64>()).unwrap()
            + crate::memory::dense_span_bytes(33, slot).unwrap()
    );
}

#[test]
fn empty_pages_are_freed_immediately_on_remove() {
    let ids = IdVec::new();
    for id in 0..(3 * ID_PAGE_SIZE as i64) {
        ids.insert(id, id);
    }
    let full_bytes = ids.array_bytes();
    for id in 0..(2 * ID_PAGE_SIZE as i64) {
        assert_eq!(ids.remove(&id), Some(id));
    }
    {
        let store = ids.slots.read().unwrap();
        assert_eq!(store.pages[0].live, 0);
        assert_eq!(store.pages[0].slots.capacity(), 0);
        assert_eq!(store.pages[1].live, 0);
        assert_eq!(store.pages[1].slots.capacity(), 0);
        assert_eq!(store.pages[2].live, ID_PAGE_SIZE as u16);
    }
    let after_bytes = ids.array_bytes();
    assert!(
        after_bytes < full_bytes / 2,
        "freed pages must release slot memory: full={full_bytes}, after={after_bytes}"
    );
    assert_eq!(ids.insert(5, 50), None);
    assert_eq!(*ids.get(&5).unwrap(), 50);
    assert!(ids.array_bytes() > after_bytes);
}

#[test]
fn sparse_high_ids_allocate_only_occupied_pages() {
    let ids: IdVec<u64> = IdVec::new();
    for id in 1_093_489i64..1_101_435i64 {
        ids.insert(id, id as u64);
    }
    let bytes = ids.array_bytes();
    assert!(
        bytes < 512 * 1024,
        "sparse high IDs must allocate only occupied pages, got {bytes} B"
    );
    assert_eq!(ids.len(), 7_946);
}

#[test]
fn an_id_whose_slot_array_does_not_fit_is_a_side_entry() {
    let ids = IdVec::new();
    ids.insert(0, "low");
    let high = i64::MAX - 1;
    assert_eq!(ids.insert(high, "high"), None);
    assert_eq!(ids.span(), 1, "the side entry does not extend the span");
    assert_eq!(*ids.get(&high).unwrap(), "high");
    assert!(ids.contains_key(&high));
    assert_eq!(ids.len(), 2);
    let mut keys = ids.keys();
    keys.sort();
    assert_eq!(keys, vec![0, high]);
    assert_eq!(ids.remove(&high), Some("high"));
    assert!(ids.get(&high).is_none());
    assert_eq!(*ids.get(&0).unwrap(), "low");
    assert_eq!(ids.span(), 1);
}

#[test]
fn a_reader_and_a_writer_on_different_ids_stay_consistent() {
    use std::sync::Arc;
    let ids = Arc::new(IdVec::new());
    ids.insert(0, 1u64);
    let reader = Arc::clone(&ids);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            assert_eq!(*reader.get(&0).unwrap(), 1);
        }
    });
    for id in 1..64 {
        ids.insert(id, id as u64);
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    handle.join().unwrap();
    assert_eq!(*ids.get(&63).unwrap(), 63);
    assert_eq!(*ids.get(&0).unwrap(), 1);
}

#[test]
fn a_large_id_stays_in_the_side_map() {
    let ids = IdVec::new();
    let id = 100_000_000;
    assert_eq!(ids.insert(id, 1u64), None);
    assert_eq!(ids.span(), 0, "the id is past the page directory cap");
    assert_eq!(*ids.get(&id).unwrap(), 1);
    assert!(ids.contains_key(&id));
    assert_eq!(ids.remove(&id), Some(1));
    assert!(ids.get(&id).is_none());
}

#[test]
fn a_side_entry_stays_visible_when_the_dense_vector_grows_past_it() {
    let ids = IdVec::new();
    {
        let mut store = ids.slots.write().unwrap();
        store.overflow.insert(1, "side");
        store.pages.push(Page {
            slots: vec![None; 4],
            live: 0,
        });
        store.span = 4;
    }
    assert_eq!(*ids.get(&1).unwrap(), "side");
    assert!(ids.contains_key(&1));
    assert_eq!(ids.insert(1, "replaced"), Some("side"));
    assert!(ids.slots.read().unwrap().pages[0].slots[1].is_none());
    assert_eq!(ids.remove(&1), Some("replaced"));
    assert!(ids.get(&1).is_none());
}

#[test]
fn remove_if_drops_only_when_the_predicate_holds() {
    let ids = IdVec::new();
    ids.insert(1, 7u64);
    assert_eq!(ids.remove_if(&1, |v| *v == 0), None, "predicate false");
    assert_eq!(*ids.get(&1).unwrap(), 7, "the value stays");
    assert_eq!(ids.remove_if(&9, |_| true), None, "an absent id");
    assert_eq!(ids.remove_if(&1, |v| *v == 7), Some(7));
    assert!(ids.get(&1).is_none());
    assert_eq!(ids.span(), 2, "the logical span stays");
    assert_eq!(
        ids.slots.read().unwrap().pages[0].slots.capacity(),
        0,
        "the emptied page frees its slot buffer"
    );

    let high = i64::MAX - 1;
    ids.insert(high, 5u64);
    assert_eq!(ids.remove_if(&high, |v| *v == 0), None);
    assert_eq!(*ids.get(&high).unwrap(), 5);
    assert_eq!(ids.remove_if(&high, |v| *v == 5), Some(5));
    assert!(ids.get(&high).is_none(), "the side entry goes too");
}

#[test]
fn a_refused_batch_leaves_the_store_untouched() {
    let ids = IdVec::new();
    ids.insert(0, "warm");
    let refused = ids.install_batch(
        vec![(1, "a"), (2, "b"), (0, "refused")],
        |_id, previous| match previous {
            Some(value) if *value == "warm" => Err(relate_core::Error::storage("refused")),
            _ => Ok(()),
        },
        |value| value,
    );
    assert!(refused.is_err());
    assert_eq!(*ids.get(&0).unwrap(), "warm");
    assert!(ids.get(&1).is_none() && ids.get(&2).is_none());
    assert_eq!(ids.span(), 1, "no row was planted, no slot was grown");

    assert!(
        ids.install_batch(
            Vec::new(),
            |_, _| Err(relate_core::Error::storage("never run")),
            |value| value,
        )
        .is_ok(),
        "an empty batch is not a refusal"
    );
}

#[test]
fn clear_drops_the_reservation() {
    let ids = IdVec::new();
    ids.insert(3, 1u64);
    assert!(ids.array_bytes() > 0);
    ids.clear();
    assert_eq!(ids.span(), 0);
    assert_eq!(ids.len(), 0);
    assert_eq!(ids.array_bytes(), 0);
    assert_eq!(ids.slots.read().unwrap().pages.capacity(), 0);
}

#[test]
fn fill_chunk_in_range_handles_empty_holes_and_boundaries() {
    let empty: IdVec<u64> = IdVec::new();
    let mut cursor = 0;
    let mut out = Vec::new();
    empty.fill_chunk_in_range_dir(&mut cursor, empty.span(), 1024, false, |_| true, &mut out);
    assert!(out.is_empty());
    assert_eq!(cursor, 0);
    empty.collect_overflow(|_| true, &mut out);
    assert!(out.is_empty());

    for count in [1023usize, 1024, 1025] {
        let ids = IdVec::new();
        for i in 0..count {
            ids.insert(i as i64, i as u64);
        }
        let mut expected = Vec::new();
        for i in 0..count {
            if i % 10 == 0 {
                ids.remove(&(i as i64));
            } else if i % 2 == 1 {
                expected.push(i as i64);
            }
        }
        let span = ids.span();
        let mut cursor = 0;
        let mut seen = Vec::new();
        let mut buf = Vec::with_capacity(1024);
        while cursor < span {
            ids.fill_chunk_in_range_dir(&mut cursor, span, 1024, false, |v| *v % 2 == 1, &mut buf);
            assert!(buf.len() <= 1024);
            seen.extend_from_slice(&buf);
        }
        assert_eq!(seen, expected, "boundary count={count}");

        let mut rev_cursor = span;
        let mut rev_seen = Vec::new();
        while rev_cursor > 0 {
            ids.fill_chunk_in_range_dir(&mut rev_cursor, 0, 256, true, |v| *v % 2 == 1, &mut buf);
            rev_seen.extend_from_slice(&buf);
        }
        expected.reverse();
        assert_eq!(rev_seen, expected, "descending boundary count={count}");
    }
}

#[test]
fn collect_overflow_sorts_and_filters_side_map_entries() {
    let ids = IdVec::new();
    ids.insert(0, 10u64);
    let hi_a = i64::MAX - 2;
    let hi_b = 100_000_000i64;
    let hi_c = 100_000_001i64;
    ids.insert(hi_a, 3);
    ids.insert(hi_b, 2);
    ids.insert(hi_c, 5);
    assert_eq!(ids.span(), 1);

    let mut out = Vec::new();
    ids.collect_overflow(|_| true, &mut out);
    assert_eq!(out, vec![hi_b, hi_c, hi_a]);

    ids.collect_overflow(|v| *v % 2 == 1, &mut out);
    assert_eq!(out, vec![hi_c, hi_a]);
}

#[test]
fn dense_ranges_and_overflow_partition_the_occupied_slots() {
    let ids = IdVec::new();
    for id in [0, 1, 3, 4, 9] {
        ids.insert(id, id * 10);
    }
    assert_eq!(ids.span(), 10);
    let mut seen = Vec::new();
    for range in [0..4, 4..5, 5..100] {
        ids.for_each_dense(range, |id, v| seen.push((id, *v)));
    }
    seen.sort();
    assert_eq!(seen, vec![(0, 0), (1, 10), (3, 30), (4, 40), (9, 90)]);
    let mut all = Vec::new();
    ids.for_each(|id, v| all.push((id, *v)));
    all.sort();
    assert_eq!(seen, all);
    ids.for_each_dense(7..7, |_, _| panic!("an empty range visits nothing"));
}
