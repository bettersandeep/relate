//! The range-index integration tests: numeric ordering plus the eq-only
//! lookup, the aggregate shortcut's trust-mark protocol, and the
//! out-of-window temporal that falls back to the scan — the concern
//! module the 1k-line boundary moved out of `mod.rs` (its
//! `point`/`chain` siblings' precedent).

use super::*;
use crate::graph::test_support::out_of_window_local_datetime;
use crate::graph::WalkOutcome;

#[test]
fn range_index_orders_numbers() {
    let g = Graph::default();
    g.begin_write().unwrap();
    let node = |v: i64| {
        g.create_node(
            vec!["N".into()],
            BTreeMap::from([("x".into(), Value::Int(v))]),
        )
        .unwrap()
    };
    let low = node(1);
    let high = node(5);
    g.commit_write();
    let labels = vec!["N".into()];
    let seek = RangeSeek::cmp(relate_ir::BinaryOp::Gt, Value::Int(1)).unwrap();
    let seek_ids = || g.lookup_range_seek(&labels, "x", &seek, g.commit_ts());
    assert!(seek_ids().is_none());
    g.materialize_range_index("N", "x");
    assert_eq!(seek_ids().unwrap(), vec![high]);
    let ids = g
        .lookup_nodes(&labels, &BTreeMap::from([("x".into(), Value::Int(1))]))
        .unwrap();
    assert_eq!(ids, vec![low]);
}

#[test]
fn the_pair_answers_again_once_an_unpostable_value_is_superseded() {
    // rust-review (PR #611): the range index's `unposted` trust mark must
    // follow the LIVE value — a NaN property that a later write replaces
    // must stop declining the pair, or the aggregate shortcut would fall
    // back to the scan forever. The aggregate reads are the mark's one
    // consumer (a comparison seek answers from `unbounded`, a different
    // gate); the drain runs through the next read.
    let g = Graph::default();
    g.begin_write().unwrap();
    let node = g
        .create_node(
            vec!["N".into()],
            BTreeMap::from([("x".into(), Value::Float(f64::NAN))]),
        )
        .unwrap();
    g.commit_write();
    g.materialize_range_index("N", "x");
    assert!(
        g.range_extremum_at("N", "x", Extremum::Min, g.commit_ts())
            .is_none(),
        "the NaN value declines the aggregate"
    );
    // Supersede it: the next read drains the dirty mark and the live value
    // alone decides the trust mark — the aggregate answers again.
    g.begin_write().unwrap();
    g.set_property_node(node, "x", Value::Int(5)).unwrap();
    g.commit_write();
    assert_eq!(
        g.range_extremum_at("N", "x", Extremum::Min, g.commit_ts()),
        Some(Value::Int(5)),
        "the live value restores the pair"
    );
}

#[test]
fn range_seek_scans_when_a_datetime_does_not_fit_the_order_key() {
    let g = Graph::default();
    g.begin_write().unwrap();
    g.create_node(
        vec!["N".into()],
        BTreeMap::from([("t".into(), out_of_window_local_datetime())]),
    )
    .unwrap();
    g.commit_write();
    g.materialize_range_index("N", "t");
    assert!(g
        .lookup_range_seek(
            &["N".into()],
            "t",
            &RangeSeek::cmp(relate_ir::BinaryOp::Gt, Value::Int(0)).unwrap(),
            g.commit_ts(),
        )
        .is_none());
}

/// Every bucket the walk hands out, in order.
fn walked(g: &Graph, descending: bool) -> Option<Vec<Vec<NodeId>>> {
    let mut walk = g.ordered_posted_walk_at(
        "N",
        "x",
        if descending {
            Extremum::Max
        } else {
            Extremum::Min
        },
        g.commit_ts(),
    )?;
    let mut out = Vec::new();
    loop {
        match g.next_ordered_bucket_at(&mut walk) {
            WalkOutcome::Found(bucket) => out.push(bucket),
            WalkOutcome::Exhausted => break,
            WalkOutcome::Gone => panic!("the pair vanished"),
        }
    }
    Some(out)
}

fn graph_of(values: &[Value]) -> (Graph, Vec<NodeId>) {
    let g = Graph::default();
    g.begin_write().unwrap();
    let ids = values
        .iter()
        .map(|v| {
            g.create_node(vec!["N".into()], BTreeMap::from([("x".into(), v.clone())]))
                .unwrap()
        })
        .collect();
    g.commit_write();
    g.materialize_range_index("N", "x");
    (g, ids)
}

#[test]
fn the_ordered_walk_hands_out_buckets_in_key_order_ties_by_id() {
    let (g, ids) = graph_of(&[Value::Int(5), Value::Int(1), Value::Int(5), Value::Int(3)]);
    assert_eq!(
        walked(&g, false).unwrap(),
        vec![vec![ids[1]], vec![ids[3]], vec![ids[0], ids[2]]]
    );
    assert_eq!(
        walked(&g, true).unwrap(),
        vec![vec![ids[0], ids[2]], vec![ids[3]], vec![ids[1]]]
    );
}

#[test]
fn the_ordered_walk_orders_strings_bytewise() {
    let (g, ids) = graph_of(&[
        Value::String("b".into()),
        Value::String("a".into()),
        Value::String("c".into()),
    ]);
    assert_eq!(
        walked(&g, false).unwrap(),
        vec![vec![ids[1]], vec![ids[0]], vec![ids[2]]]
    );
}

#[test]
fn the_ordered_walk_skips_a_superseded_posting_and_a_dead_node() {
    let (g, ids) = graph_of(&[Value::Int(1), Value::Int(2), Value::Int(3)]);
    g.begin_write().unwrap();
    g.set_property_node(ids[0], "x", Value::Int(9)).unwrap();
    g.delete_node(ids[1], false).unwrap();
    g.commit_write();
    // The key-1 posting is stale (the node now holds 9), the key-2 node is
    // gone: neither bucket is offered, and the moved node appears once.
    assert_eq!(walked(&g, false).unwrap(), vec![vec![ids[2]], vec![ids[0]]]);
}

#[test]
fn the_ordered_walk_declines_what_the_key_order_cannot_serve() {
    // Int and non-integral Float keys are separate variants: the walk of the
    // map is not numeric order, so there is no ordered walk.
    let (mixed, _) = graph_of(&[Value::Int(5), Value::Float(2.5)]);
    assert!(walked(&mixed, false).is_none());
    let (nan, _) = graph_of(&[Value::Int(5), Value::Float(f64::NAN)]);
    assert!(walked(&nan, false).is_none());
    // No declared index: no walk, and none is built.
    let g = Graph::default();
    assert!(g
        .ordered_posted_walk_at("N", "x", Extremum::Min, 0)
        .is_none());
}

#[test]
fn ordered_walk_declines_older_snapshot_after_nan_is_overwritten() {
    // At ts1, ids[1] holds NaN (unpostable). At ts2, ids[1] is overwritten
    // with Int(30), which reconciles `unposted` to empty for the live state.
    // A walk pinned at ts1 must decline so ids[1] is never silently dropped.
    let (g, ids) = graph_of(&[Value::Int(10), Value::Float(f64::NAN), Value::Int(20)]);
    let ts1 = g.commit_ts();
    assert!(g
        .ordered_posted_walk_at("N", "x", Extremum::Min, ts1)
        .is_none());

    g.begin_write().unwrap();
    g.set_property_node(ids[1], "x", Value::Int(30)).unwrap();
    g.commit_write();
    let ts2 = g.commit_ts();
    assert!(ts2 > ts1);

    // At the live snapshot ts2, the walk is exact and includes all three nodes.
    assert_eq!(
        walked(&g, false).unwrap(),
        vec![vec![ids[0]], vec![ids[2]], vec![ids[1]]]
    );

    // At the pinned older snapshot ts1, both walk constructors must decline.
    assert!(g
        .ordered_posted_walk_at("N", "x", Extremum::Min, ts1)
        .is_none());
    assert!(g
        .ordered_posted_walk_in_window(
            "N",
            "x",
            Extremum::Min,
            ts1,
            &OrderedWalkStart::Open,
            &OrderedWalkStart::Open,
        )
        .is_none());

    // An open write window also declines until committed.
    g.begin_write().unwrap();
    assert!(g
        .ordered_posted_walk_at("N", "x", Extremum::Min, ts2)
        .is_none());
    g.commit_write();
    assert!(g
        .ordered_posted_walk_at("N", "x", Extremum::Min, g.commit_ts())
        .is_some());
}

fn walked_chunks(g: &Graph, descending: bool, cap: usize) -> Vec<Vec<NodeId>> {
    let mut walk = g
        .ordered_posted_walk_at(
            "N",
            "x",
            if descending {
                Extremum::Max
            } else {
                Extremum::Min
            },
            g.commit_ts(),
        )
        .expect("ordered walk");
    let mut chunks = Vec::new();
    loop {
        match g.next_ordered_chunk_at(&mut walk, cap) {
            WalkOutcome::Found(chunk) => chunks.push(chunk),
            WalkOutcome::Exhausted => break,
            WalkOutcome::Gone => panic!("the pair vanished"),
        }
    }
    chunks
}

#[test]
fn resumable_ordered_chunk_streams_large_tied_buckets_in_exact_id_order() {
    let values = [
        Value::Int(2),
        Value::Int(1),
        Value::Int(2),
        Value::Int(2),
        Value::Int(2),
        Value::Int(3),
        Value::Int(2),
        Value::Int(2),
        Value::Int(2),
    ];
    let (g, ids) = graph_of(&values);
    let tied = vec![ids[0], ids[2], ids[3], ids[4], ids[6], ids[7], ids[8]];

    // Ascending with cap = 3 splits the 7-node tied bucket into [3, 3, 1].
    let asc = walked_chunks(&g, false, 3);
    assert_eq!(
        asc,
        vec![
            vec![ids[1]],
            tied[0..3].to_vec(),
            tied[3..6].to_vec(),
            tied[6..7].to_vec(),
            vec![ids[5]],
        ]
    );

    // Descending reverses keys while preserving ascending id order inside ties.
    let desc = walked_chunks(&g, true, 3);
    assert_eq!(
        desc,
        vec![
            vec![ids[5]],
            tied[0..3].to_vec(),
            tied[3..6].to_vec(),
            tied[6..7].to_vec(),
            vec![ids[1]],
        ]
    );

    // Exact-multiple cap (cap = 2 on a 2-node tie after deleting one) emits no empty chunk.
    let exact = walked_chunks(&g, false, 1);
    let flat: Vec<NodeId> = exact.iter().flatten().copied().collect();
    assert!(exact.iter().all(|c| c.len() == 1));
    assert_eq!(flat, [vec![ids[1]], tied, vec![ids[5]]].concat());
}

#[test]
fn resumable_ordered_chunk_skips_stale_postings_across_chunk_boundaries() {
    let values = vec![Value::Int(10); 8];
    let (g, ids) = graph_of(&values);
    g.begin_write().unwrap();
    // Stale/deleted postings scattered across chunk boundaries.
    g.delete_node(ids[1], false).unwrap();
    g.set_property_node(ids[2], "x", Value::Int(20)).unwrap();
    g.delete_node(ids[4], false).unwrap();
    g.delete_node(ids[6], false).unwrap();
    g.delete_node(ids[7], false).unwrap();
    g.commit_write();

    let chunks = walked_chunks(&g, false, 2);
    assert_eq!(
        chunks,
        vec![vec![ids[0], ids[3]], vec![ids[5]], vec![ids[2]]]
    );
}
