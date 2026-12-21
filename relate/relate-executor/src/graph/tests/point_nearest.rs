//! The Hilbert nearest walk at graph level (REL8-3564, T50): exact order
//! against a brute-force oracle, tie groups, edits across the extent, and
//! the degrade path when a write lands mid-walk.

use std::collections::BTreeMap;

use relate_core::{NodeId, PointValue, Value};
use relate_test_support::rng::Rng;
use relate_test_support::values::point;

use super::super::{Graph, SpatialSeek};
use crate::graph::NearestWalk;

fn pv(x: f64, y: f64) -> PointValue {
    PointValue {
        srid: 7203,
        x,
        y,
        z: None,
    }
}

fn dist(a: (f64, f64), o: &PointValue) -> f64 {
    crate::spatial::distance_between(&pv(a.0, a.1), o)
        .unwrap()
        .unwrap()
}

fn add(g: &Graph, x: f64, y: f64) -> NodeId {
    g.begin_write().unwrap();
    let id = g
        .create_node(
            vec!["P".into()],
            BTreeMap::from([("loc".into(), point(7203, x, y))]),
        )
        .unwrap();
    g.commit_write();
    id
}

type Placed = Vec<(NodeId, (f64, f64))>;

fn seeded(n: usize, seed: u64) -> (Graph, Placed) {
    let g = Graph::default();
    let mut rng = Rng(seed);
    let mut pts = Vec::new();
    for i in 0..n {
        // A coarse lattice so equal distances are common.
        let (x, y) = if i % 7 == 0 {
            (25.0, 25.0)
        } else {
            (
                (rng.unit() * 200.0).round() / 2.0,
                (rng.unit() * 200.0).round() / 2.0,
            )
        };
        pts.push((add(&g, x, y), (x, y)));
    }
    g.materialize_point_index("P", "loc");
    (g, pts)
}

fn begin(g: &Graph, origin: &PointValue, expected: usize) -> NearestWalk {
    let Some(pair) = g.nearest_pair("P", "loc", expected) else {
        let pair = g.string_pair_id("P", "loc").unwrap();
        let stats = g.indexes.point_pairs.get(&pair).unwrap().nearest_stats();
        panic!("not servable for {expected} nodes: {stats:?}");
    };
    g.nearest_walk(pair, origin, g.commit_ts(), g.write_epoch_snapshot())
        .expect("walk")
}

/// Drain a walk: the chunks, each with its distance.
fn drain(g: &Graph, walk: &mut NearestWalk) -> Vec<Vec<NodeId>> {
    let mut out = Vec::new();
    while let Some(chunk) = g.next_nearest_chunk(walk).unwrap() {
        out.push(chunk.ids);
    }
    out
}

fn oracle(pts: &[(NodeId, (f64, f64))], origin: &PointValue) -> Vec<(u64, NodeId)> {
    let mut all: Vec<(u64, NodeId)> = pts
        .iter()
        .map(|&(id, p)| (dist(p, origin).to_bits(), id))
        .collect();
    all.sort();
    all
}

#[test]
fn the_walk_yields_the_scan_order_with_whole_tie_groups() {
    let (g, pts) = seeded(1500, 0x71_50);
    let mut rng = Rng(9);
    for _ in 0..25 {
        let origin = if rng.below(4) == 0 {
            pv((rng.unit() - 0.5) * 5000.0, (rng.unit() - 0.5) * 5000.0)
        } else {
            pv(rng.unit() * 100.0, rng.unit() * 100.0)
        };
        let mut walk = begin(&g, &origin, pts.len());
        let chunks = drain(&g, &mut walk);
        let want = oracle(&pts, &origin);
        let flat: Vec<(u64, NodeId)> = chunks
            .iter()
            .flat_map(|ids| {
                let d = dist(pts.iter().find(|p| p.0 == ids[0]).unwrap().1, &origin);
                ids.iter().map(move |&id| (d.to_bits(), id))
            })
            .collect();
        assert_eq!(flat, want, "origin {origin:?}");
        // Whole groups: distances strictly increase across chunks.
        let firsts: Vec<u64> = chunks
            .iter()
            .map(|ids| dist(pts.iter().find(|p| p.0 == ids[0]).unwrap().1, &origin).to_bits())
            .collect();
        assert!(firsts.windows(2).all(|w| w[0] < w[1]));
    }
}

#[test]
fn a_prefix_of_the_walk_reads_a_fraction_of_the_points() {
    let (g, pts) = seeded(20_000, 0xabc);
    let origin = pv(70.0, 30.0);
    let mut walk = begin(&g, &origin, pts.len());
    let before = crate::ctx::node_reads();
    let first = g.next_nearest_chunk(&mut walk).unwrap().unwrap();
    let read = crate::ctx::node_reads() - before;
    assert!(!first.ids.is_empty());
    assert!(read < 400, "first group read {read} of {} nodes", pts.len());
}

#[test]
fn edits_across_and_beyond_the_extent_keep_the_walk_exact() {
    let (g, mut pts) = seeded(800, 0x51);
    let mut rng = Rng(77);
    for round in 0..40 {
        match rng.below(3) {
            0 => {
                // far outside the extent the keys were cut for
                let far = round % 5 == 0;
                let (x, y) = if far {
                    ((rng.unit() - 0.5) * 1.0e7, (rng.unit() - 0.5) * 1.0e7)
                } else {
                    ((rng.unit() * 100.0).round(), (rng.unit() * 100.0).round())
                };
                pts.push((add(&g, x, y), (x, y)));
            }
            1 if pts.len() > 10 => {
                let at = rng.below(pts.len() as u64) as usize;
                let (id, _) = pts[at];
                eprintln!("move {id}");
                g.begin_write().unwrap();
                let (x, y) = ((rng.unit() * 100.0).round(), (rng.unit() * 100.0).round());
                g.set_property_node(id, "loc", point(7203, x, y)).unwrap();
                g.commit_write();
                pts[at].1 = (x, y);
            }
            _ if pts.len() > 10 => {
                let at = rng.below(pts.len() as u64) as usize;
                let (id, _) = pts.swap_remove(at);
                eprintln!("delete {id}");
                g.begin_write().unwrap();
                g.delete_node(id, true).unwrap();
                g.commit_write();
            }
            _ => {}
        }
        eprintln!("round {round} n={}", pts.len());
        let origin = pv(rng.unit() * 100.0, rng.unit() * 100.0);
        let mut walk = begin(&g, &origin, pts.len());
        let got: Vec<NodeId> = drain(&g, &mut walk).into_iter().flatten().collect();
        let want: Vec<NodeId> = oracle(&pts, &origin)
            .into_iter()
            .map(|(_, id)| id)
            .collect();
        assert_eq!(got, want, "round {round}");
    }
}

#[test]
fn a_clamped_flood_rebuilds_the_keys_for_the_new_extent() {
    let (g, mut pts) = seeded(500, 0x99);
    let pair = g.nearest_pair("P", "loc", pts.len()).unwrap();
    let clamped = |g: &Graph| {
        g.indexes
            .point_pairs
            .get(&pair)
            .unwrap()
            .nearest_stats()
            .unwrap()
            .clamped
    };
    assert_eq!(clamped(&g), 0);
    for i in 0..400 {
        let (x, y) = (5000.0 + i as f64, -3000.0 - (i % 17) as f64);
        pts.push((add(&g, x, y), (x, y)));
    }
    // Any lookup drains the dirty posts into the keys.
    let all = SpatialSeek::BBox {
        lo: point(7203, -1.0e9, -1.0e9),
        hi: point(7203, 1.0e9, 1.0e9),
    };
    g.lookup_spatial_seek(&["P".into()], "loc", &all, g.commit_ts())
        .unwrap();
    assert!(clamped(&g) > 64, "the posts clamped to an edge cell");
    // The next nearest request sees the policy trip and rebuilds.
    let _ = g.nearest_pair("P", "loc", pts.len()).unwrap();
    assert_eq!(
        clamped(&g),
        0,
        "rebuilt with an extent that covers the data"
    );
    let origin = pv(5100.0, -3010.0);
    let mut walk = begin(&g, &origin, pts.len());
    let got: Vec<NodeId> = drain(&g, &mut walk).into_iter().flatten().collect();
    let want: Vec<NodeId> = oracle(&pts, &origin)
        .into_iter()
        .map(|(_, id)| id)
        .collect();
    assert_eq!(got, want);
}

#[test]
fn a_write_mid_walk_degrades_to_the_snapshot_remainder() {
    let (g, pts) = seeded(600, 0x1234);
    let origin = pv(40.0, 60.0);
    let ts = g.commit_ts();
    let mut walk = begin(&g, &origin, pts.len());
    let first = g.next_nearest_chunk(&mut walk).unwrap().unwrap();
    assert!(walk.is_ordered());
    // A concurrent writer commits a node nearer than anything left, and
    // moves one that is still to come.
    add(&g, 40.0, 60.0);
    let later = pts.last().unwrap().0;
    g.begin_write().unwrap();
    g.set_property_node(later, "loc", point(7203, 40.0, 60.5))
        .unwrap();
    g.commit_write();
    let mut rest = Vec::new();
    while let Some(chunk) = g.next_nearest_chunk(&mut walk).unwrap() {
        rest.extend(chunk.ids);
    }
    assert!(!walk.is_ordered(), "the walk degraded");
    // The snapshot is `ts`: the committed-later node is invisible, the
    // moved node answers with its old coordinates, in no particular order.
    let mut got: Vec<NodeId> = first.ids.iter().copied().chain(rest).collect();
    got.sort_unstable();
    let mut want: Vec<NodeId> = pts.iter().map(|p| p.0).collect();
    want.sort_unstable();
    assert_eq!(got, want);
    let _ = ts;
}

#[test]
fn unkeyable_posts_decline_and_recover() {
    let g = Graph::default();
    let a = add(&g, 1.0, 1.0);
    add(&g, 2.0, 2.0);
    g.materialize_point_index("P", "loc");
    assert!(g.nearest_pair("P", "loc", 2).is_some());
    g.begin_write().unwrap();
    g.set_property_node(a, "loc", point(4326, 1.0, 1.0))
        .unwrap();
    g.commit_write();
    assert!(g.nearest_pair("P", "loc", 2).is_none(), "a geographic post");
    g.begin_write().unwrap();
    g.set_property_node(a, "loc", Value::Null).unwrap();
    g.commit_write();
    assert!(g.nearest_pair("P", "loc", 2).is_none(), "count mismatch");
    g.begin_write().unwrap();
    g.set_property_node(a, "loc", point(7203, 3.0, 3.0))
        .unwrap();
    g.commit_write();
    assert!(g.nearest_pair("P", "loc", 2).is_some());
    assert!(
        g.nearest_pair("P", "loc", 3).is_none(),
        "label has a node more"
    );
}
