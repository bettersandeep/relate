use std::collections::BTreeMap;

use relate_core::NodeId;

use super::LabelSetBitmap;
use crate::graph::Graph;

fn node(g: &Graph, labels: &[&str]) -> NodeId {
    g.create_node(
        labels.iter().map(|l| (*l).to_string()).collect(),
        BTreeMap::new(),
    )
    .unwrap()
}

fn admits(g: &Graph, id: NodeId, bitmap: &LabelSetBitmap) -> bool {
    let ts = g.commit_ts();
    g.morsel_read_guards()
        .nodes
        .admits_bitmap_at(id, ts, bitmap)
}

#[test]
fn compile_admits_required_and_any_of() {
    let g = Graph::default();
    let ab = node(&g, &["A", "B"]);
    let a = node(&g, &["A"]);
    let c = node(&g, &["C"]);
    let (la, lb, lc) = (
        g.label_id("A").unwrap(),
        g.label_id("B").unwrap(),
        g.label_id("C").unwrap(),
    );

    let required = LabelSetBitmap::compile(g.interner(), &[la, lb], &[], false);
    assert!(admits(&g, ab, &required));
    assert!(!admits(&g, a, &required), "A alone lacks B");
    assert!(!admits(&g, c, &required));

    let any_of = LabelSetBitmap::compile(g.interner(), &[], &[lb, lc], false);
    assert!(admits(&g, ab, &any_of));
    assert!(admits(&g, c, &any_of));
    assert!(!admits(&g, a, &any_of), "A alone has neither B nor C");
}

#[test]
fn an_impossible_requirement_admits_nothing() {
    let g = Graph::default();
    let a = node(&g, &["A"]);
    let bitmap = LabelSetBitmap::compile(g.interner(), &[], &[], true);
    assert!(!admits(&g, a, &bitmap));
}

#[test]
fn intersect_admits_only_nodes_both_sides_admit() {
    let g = Graph::default();
    let ab = node(&g, &["A", "B"]);
    let a = node(&g, &["A"]);
    let b = node(&g, &["B"]);
    let (la, lb) = (g.label_id("A").unwrap(), g.label_id("B").unwrap());

    let has_a = LabelSetBitmap::compile(g.interner(), &[la], &[], false);
    let has_b = LabelSetBitmap::compile(g.interner(), &[lb], &[], false);
    let both = has_a.intersect(&has_b, g.interner());
    assert!(admits(&g, ab, &both));
    assert!(!admits(&g, a, &both));
    assert!(!admits(&g, b, &both));

    let impossible = LabelSetBitmap::compile(g.interner(), &[], &[], true);
    let none = has_a.intersect(&impossible, g.interner());
    assert!(!admits(&g, ab, &none), "an impossible side admits nothing");
}

#[test]
fn label_sets_past_the_inline_word_are_covered_by_the_overflow_words() {
    let g = Graph::default();
    // 70 single-label sets put label set ids past the 64-bit inline word.
    let nodes: Vec<NodeId> = (0..70).map(|i| node(&g, &[&format!("L{i}")])).collect();
    let late = g.label_id("L67").unwrap();
    let early = g.label_id("L3").unwrap();

    let bitmap = LabelSetBitmap::compile(g.interner(), &[late], &[], false);
    assert!(
        admits(&g, nodes[67], &bitmap),
        "a set in the overflow words"
    );
    assert!(!admits(&g, nodes[3], &bitmap));
    assert!(!admits(&g, nodes[66], &bitmap));

    let bitmap = LabelSetBitmap::compile(g.interner(), &[early], &[], false);
    assert!(admits(&g, nodes[3], &bitmap), "a set in the inline word");
    assert!(!admits(&g, nodes[67], &bitmap));
}

#[test]
fn a_set_interned_after_compilation_falls_back_to_the_exact_label_check() {
    let g = Graph::default();
    node(&g, &["A"]);
    let la = g.label_id("A").unwrap();
    let bitmap = LabelSetBitmap::compile(g.interner(), &[la], &[], false);

    // Interned after `bitmap` was compiled: past its `covered` range.
    let late_hit = node(&g, &["A", "Late"]);
    let late_miss = node(&g, &["Other"]);
    assert!(admits(&g, late_hit, &bitmap), "fallback finds the label");
    assert!(!admits(&g, late_miss, &bitmap));
}

#[test]
fn streaming_hop_id_walk_matches_for_each_hop_with_delta_and_tombstones() {
    use relate_core::Value;

    let g = Graph::default();
    let (a, b) = crate::graph::test_support::endpoints(&g);
    let floor = crate::adjacency::COMPACTION_DELTA_FLOOR as i64;
    let mut sealed_ids = Vec::new();
    g.begin_write().unwrap();
    for i in 0..floor {
        let props = if i % 5 == 0 {
            BTreeMap::new()
        } else {
            BTreeMap::from([("ts".into(), Value::Int(i * 10))])
        };
        sealed_ids.push(g.create_rel(a, b, "T".into(), props).unwrap());
    }
    g.commit_write();
    g.gc_versions();
    let ts_before_delete = g.commit_ts();

    // Tombstone one sealed hop and insert live delta hops (with and without ts).
    g.begin_write().unwrap();
    g.delete_rel(sealed_ids[3]);
    g.create_rel(
        a,
        b,
        "T".into(),
        BTreeMap::from([("ts".into(), Value::Int(55))]),
    )
    .unwrap();
    g.create_rel(a, b, "T".into(), BTreeMap::new()).unwrap();
    g.create_rel(a, b, "OTHER".into(), BTreeMap::new()).unwrap();
    g.commit_write();
    let ts_after = g.commit_ts();

    let t_id = g.interner.rel_type_id("T").unwrap();
    let delta_guard = g.out_adj.read_guard();
    let adj = delta_guard
        .get(&a)
        .unwrap_or(&crate::adjacency::EMPTY_TYPED_ADJ);

    for ts in [ts_before_delete, ts_after] {
        let arena_guard = g.sealed_out.read_guard();
        let mut streamed_all = Vec::new();
        adj.for_each_hop_id_with_arena(&arena_guard, a, ts, |id| streamed_all.push(id));
        let mut streamed_t = Vec::new();
        adj.for_each_hop_id_of_with_arena(&arena_guard, a, t_id, ts, |id| streamed_t.push(id));
        drop(arena_guard);

        let sealed_region = g.sealed_out.region(a);
        let mut ref_all = Vec::new();
        adj.for_each_hop(sealed_region, ts, |h| ref_all.push(h.id));
        let mut ref_t = Vec::new();
        adj.for_each_hop_of(sealed_region, t_id, ts, |h| ref_t.push(h.id));

        assert_eq!(streamed_all, ref_all, "untyped mismatch at ts={ts}");
        assert_eq!(streamed_t, ref_t, "typed mismatch at ts={ts}");
    }
}

#[test]
#[ignore = "empirical release benchmark for R2-G1 sealed arena streaming"]
fn bench_sealed_arena_streaming_traversal() {
    use std::hint::black_box;
    use std::time::Instant;

    use relate_core::Value;
    use relate_ir::Direction;
    use relate_names::RelTypeId;

    use crate::adjacency::{Hop, SealedArena, SealedStream, EMPTY_TYPED_ADJ};
    use crate::store::RelTypes;
    use crate::UsedSet;

    // Part 1: 100k nodes / 1M edges sealed arena direct traversal (10 edges/node, 1 type).
    const ARENA_NODES: usize = 100_000;
    const ARENA_DEG: usize = 10;
    let tid0 = RelTypeId::from_raw(0);
    let arena = SealedArena::default();
    let mut stream = SealedStream::default();
    let mut rel_id = 1i64;
    for n in 0..ARENA_NODES {
        let mut hops = Vec::with_capacity(ARENA_DEG);
        for d in 0..ARENA_DEG {
            hops.push(Hop {
                ts: Some(1_000_000 - (d as i64 * 17)),
                id: rel_id,
            });
            rel_id += 1;
        }
        assert!(stream.seal_chunk(n as NodeId, tid0, &hops));
        stream.end_node();
    }
    arena.install(vec![stream]);
    arena.fit();

    let guard = arena.read_guard();
    let rounds = 5usize;

    // Warmup
    let mut warm_sum = 0i64;
    for n in 0..ARENA_NODES {
        EMPTY_TYPED_ADJ.for_each_hop_id_with_arena(&guard, n as NodeId, 1, |id| {
            warm_sum = warm_sum.wrapping_add(id);
        });
    }
    black_box(warm_sum);

    let mut untyped_ms = Vec::with_capacity(rounds);
    let mut typed_ms = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let t0 = Instant::now();
        let mut sum = 0i64;
        for n in 0..ARENA_NODES {
            EMPTY_TYPED_ADJ.for_each_hop_id_with_arena(&guard, n as NodeId, 1, |id| {
                sum = sum.wrapping_add(id);
            });
        }
        black_box(sum);
        untyped_ms.push(t0.elapsed().as_secs_f64() * 1_000.0);

        let t1 = Instant::now();
        let mut sum2 = 0i64;
        for n in 0..ARENA_NODES {
            EMPTY_TYPED_ADJ.for_each_hop_id_of_with_arena(&guard, n as NodeId, tid0, 1, |id| {
                sum2 = sum2.wrapping_add(id);
            });
        }
        black_box(sum2);
        typed_ms.push(t1.elapsed().as_secs_f64() * 1_000.0);
    }
    untyped_ms.sort_by(f64::total_cmp);
    typed_ms.sort_by(f64::total_cmp);
    let u_med = untyped_ms[rounds / 2];
    let t_med = typed_ms[rounds / 2];
    println!(
        "[ARENA 100k nodes / 1M edges] untyped for_each_hop_id_with_arena: median={u_med:.3} ms ({:.1} ns/visit, {:.1} ns/edge)",
        u_med * 1_000_000.0 / ARENA_NODES as f64,
        u_med * 1_000_000.0 / (ARENA_NODES * ARENA_DEG) as f64,
    );
    println!(
        "[ARENA 100k nodes / 1M edges] typed   for_each_hop_id_of_with_arena: median={t_med:.3} ms ({:.1} ns/visit, {:.1} ns/edge)",
        t_med * 1_000_000.0 / ARENA_NODES as f64,
        t_med * 1_000_000.0 / (ARENA_NODES * ARENA_DEG) as f64,
    );
    drop(guard);

    // Part 2: End-to-end Graph + AdjReadGuards::for_each_hop_at (10k restore-sealed nodes,
    // 100k edges; 1-hop x 10 passes = 100k visits / 1M edge hops, plus 2-hop and 3-hop expand).
    const GRAPH_NODES: usize = 10_000;
    const GRAPH_DEG: usize = 10;
    let g = Graph::default();
    let mut nodes = Vec::with_capacity(GRAPH_NODES);
    g.begin_write().unwrap();
    for _ in 0..GRAPH_NODES {
        nodes.push(g.create_node(vec!["N".into()], BTreeMap::new()).unwrap());
    }
    for i in 0..GRAPH_NODES {
        let src = nodes[i];
        for d in 0..GRAPH_DEG {
            let dst = nodes[(i * 7 + d * 13 + 1) % GRAPH_NODES];
            g.create_rel(
                src,
                dst,
                "KNOWS".into(),
                BTreeMap::from([("ts".into(), Value::Int((i * GRAPH_DEG + d) as i64))]),
            )
            .unwrap();
        }
    }
    g.commit_write();
    g.rebuild_adj();
    assert!(
        g.out_side().delta().is_empty(),
        "all nodes should be restore-sealed"
    );

    let ts = g.commit_ts();
    let guards = g.morsel_read_guards();
    let untyped = RelTypes::resolve(g.interner(), &[] as &[&str]);
    let typed = RelTypes::resolve(g.interner(), &["KNOWS"]);
    let mut seen = UsedSet::default();
    let mut seen2 = UsedSet::default();
    let mut seen3 = UsedSet::default();

    // Warmup
    let mut w = 0i64;
    for &id in &nodes {
        guards.adj.for_each_hop_at(
            &guards.rels,
            id,
            Direction::Outgoing,
            ts,
            &untyped,
            &mut seen,
            |rid, peer| w = w.wrapping_add(rid ^ peer),
        );
    }
    black_box(w);

    let mut hop1_untyped = Vec::with_capacity(rounds);
    let mut hop1_typed = Vec::with_capacity(rounds);
    let mut hop2_ms = Vec::with_capacity(rounds);
    let mut hop3_ms = Vec::with_capacity(rounds);

    for _ in 0..rounds {
        // 1-hop untyped: 10 passes x 10k nodes = 100k sealed visits (1M hops)
        let t0 = Instant::now();
        let mut acc = 0i64;
        for _ in 0..10 {
            for &id in &nodes {
                guards.adj.for_each_hop_at(
                    &guards.rels,
                    id,
                    Direction::Outgoing,
                    ts,
                    &untyped,
                    &mut seen,
                    |rid, peer| acc = acc.wrapping_add(rid ^ peer),
                );
            }
        }
        black_box(acc);
        hop1_untyped.push(t0.elapsed().as_secs_f64() * 1_000.0);

        // 1-hop typed: 10 passes x 10k nodes = 100k sealed visits (1M hops)
        let t1 = Instant::now();
        let mut acc2 = 0i64;
        for _ in 0..10 {
            for &id in &nodes {
                guards.adj.for_each_hop_at(
                    &guards.rels,
                    id,
                    Direction::Outgoing,
                    ts,
                    &typed,
                    &mut seen,
                    |rid, peer| acc2 = acc2.wrapping_add(rid ^ peer),
                );
            }
        }
        black_box(acc2);
        hop1_typed.push(t1.elapsed().as_secs_f64() * 1_000.0);

        // 2-hop expand: 1,000 seeds -> 10k 1-hop -> 100k 2-hop edges (11,000 sealed visits)
        let t2 = Instant::now();
        let mut acc3 = 0i64;
        for &seed in &nodes[..1_000] {
            guards.adj.for_each_hop_at(
                &guards.rels,
                seed,
                Direction::Outgoing,
                ts,
                &typed,
                &mut seen,
                |_, p1| {
                    guards.adj.for_each_hop_at(
                        &guards.rels,
                        p1,
                        Direction::Outgoing,
                        ts,
                        &typed,
                        &mut seen2,
                        |rid2, p2| acc3 = acc3.wrapping_add(rid2 ^ p2),
                    );
                },
            );
        }
        black_box(acc3);
        hop2_ms.push(t2.elapsed().as_secs_f64() * 1_000.0);

        // 3-hop expand: 100 seeds -> 1k -> 10k -> 100k 3-hop edges (11,100 sealed visits)
        let t3 = Instant::now();
        let mut acc4 = 0i64;
        for &seed in &nodes[..100] {
            guards.adj.for_each_hop_at(
                &guards.rels,
                seed,
                Direction::Outgoing,
                ts,
                &typed,
                &mut seen,
                |_, p1| {
                    guards.adj.for_each_hop_at(
                        &guards.rels,
                        p1,
                        Direction::Outgoing,
                        ts,
                        &typed,
                        &mut seen2,
                        |_, p2| {
                            guards.adj.for_each_hop_at(
                                &guards.rels,
                                p2,
                                Direction::Outgoing,
                                ts,
                                &typed,
                                &mut seen3,
                                |rid3, p3| acc4 = acc4.wrapping_add(rid3 ^ p3),
                            );
                        },
                    );
                },
            );
        }
        black_box(acc4);
        hop3_ms.push(t3.elapsed().as_secs_f64() * 1_000.0);
    }

    hop1_untyped.sort_by(f64::total_cmp);
    hop1_typed.sort_by(f64::total_cmp);
    hop2_ms.sort_by(f64::total_cmp);
    hop3_ms.sort_by(f64::total_cmp);

    let h1u = hop1_untyped[rounds / 2];
    let h1t = hop1_typed[rounds / 2];
    let h2 = hop2_ms[rounds / 2];
    let h3 = hop3_ms[rounds / 2];

    println!(
        "[GRAPH 1-hop untyped 100k visits / 1M edges] median={h1u:.3} ms ({:.1} ns/visit)",
        h1u * 1_000_000.0 / 100_000.0
    );
    println!(
        "[GRAPH 1-hop typed   100k visits / 1M edges] median={h1t:.3} ms ({:.1} ns/visit)",
        h1t * 1_000_000.0 / 100_000.0
    );
    println!(
        "[GRAPH 2-hop typed   11k  visits / 100k edges] median={h2:.3} ms ({:.1} ns/visit)",
        h2 * 1_000_000.0 / 11_000.0
    );
    println!(
        "[GRAPH 3-hop typed   11.1k visits / 100k edges] median={h3:.3} ms ({:.1} ns/visit)",
        h3 * 1_000_000.0 / 11_100.0
    );
}
