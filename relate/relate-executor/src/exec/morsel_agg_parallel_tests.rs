//! Differential parity, PROFILE parity, token-ledger capacity, cancellation,
//! uncommitted-overlay, and tombstone tests for Wave 6B-2 parallel `morsel_agg`.

use std::collections::BTreeMap;

use relate_core::tokens::{
    with_installed_ledger, workspace_meter, TokenLedger, CHARGE_QUANTUM_BYTES,
};
use relate_core::{with_query_threads, CancelToken, Error, Value};
use relate_front::parse_and_lower;
use relate_planner::plan;

use crate::exec::agg_fold::take_path_fold_bindings;
use crate::exec::parallel_budget::with_min_parallel_work_units;
use crate::exec::test_support::{
    commit_scratch, exec_cypher, exec_write, profiled, write_scratch, Builder, TestPool,
};
use crate::exec::{execute, ExecRequest};
use crate::graph::Graph;
use crate::metrics::ClauseMetricsRecord;
use crate::overlay::ExecGraph;

/// 4,600+ message nodes wired to Person and Tag pools so 1-hop degree count,
/// 2-hop degree product, terminal-hop short-circuit, and general
/// `PipelineRunner` + `AggregateSink` all engage under `threads = 4`.
fn morsel_agg_parallel_fixture() -> Graph {
    let b = Builder::new();

    let persons: Vec<_> = (0..32_i64)
        .map(|i| {
            b.prop_node(
                &format!("p{i}"),
                &["Person"],
                &[
                    ("id", Value::Int(i)),
                    ("bucket", Value::Int(i % 8)),
                    ("score", Value::Int(i * 10)),
                ],
            )
        })
        .collect();

    let tags: Vec<_> = (0..16_i64)
        .map(|i| {
            b.prop_node(
                &format!("t{i}"),
                &["Tag"],
                &[
                    ("id", Value::Int(i)),
                    ("bucket", Value::Int(i % 4)),
                    ("score", Value::Int(i * 5)),
                ],
            )
        })
        .collect();

    let mut posts = Vec::with_capacity(4600);
    for i in 0..4600_i64 {
        let labels: &[&str] = match i % 5 {
            0 => &["Post", "Comment"],
            1 | 2 => &["Post"],
            _ => &["Comment"],
        };
        let props: Vec<(&str, Value)> = if i % 5 == 0 {
            // Omit `weight` on every 5th node to exercise NULL handling in sum/avg/min/max
            vec![
                ("id", Value::Int(i)),
                ("bucket", Value::Int(i % 16)),
                ("score", Value::Int((i * 7) % 100)),
            ]
        } else {
            vec![
                ("id", Value::Int(i)),
                ("bucket", Value::Int(i % 16)),
                ("score", Value::Int((i * 7) % 100)),
                ("weight", Value::Int((i % 25) + 1)),
            ]
        };
        posts.push(b.prop_node(&format!("m{i}"), labels, &props));
    }

    for (idx, &m) in posts.iter().enumerate() {
        let p = persons[idx % persons.len()];
        let t = tags[idx % tags.len()];
        b.rel(m, p, "HAS_CREATOR", &[]);
        b.rel(m, t, "HAS_TAG", &[]);
        if idx % 3 == 0 {
            let t2 = tags[(idx + 5) % tags.len()];
            b.rel(m, t2, "HAS_TAG", &[]);
        }
        // Mixed-endpoint rel type prevents homogeneity proof -> exercises general PipelineRunner
        if idx % 2 == 0 {
            b.rel(m, p, "MENTIONS", &[]);
        } else {
            b.rel(m, t, "MENTIONS", &[]);
        }
    }

    b.done()
}

fn assert_agg_parity(graph: &Graph, cypher: &str) {
    take_path_fold_bindings();
    let serial = with_query_threads(1, || exec_cypher(graph, cypher));
    let b1 = take_path_fold_bindings();

    let parallel =
        with_min_parallel_work_units(1, || with_query_threads(4, || exec_cypher(graph, cypher)));
    let b4 = take_path_fold_bindings();

    assert_eq!(
        serial.rows, parallel.rows,
        "threads=1 vs threads=4 rows mismatch for: {cypher}"
    );
    assert_eq!(
        b1, b4,
        "threads=1 vs threads=4 PATH_FOLD_BINDINGS mismatch for: {cypher}"
    );
}

fn assert_agg_profile_parity(graph: &Graph, cypher: &str) {
    let rec1 = with_query_threads(1, || profiled(graph, cypher));
    let rec4 =
        with_min_parallel_work_units(1, || with_query_threads(4, || profiled(graph, cypher)));

    let ops = |recs: &[ClauseMetricsRecord]| -> Vec<_> {
        recs.iter()
            .map(|r| (r.stage, r.part, r.clause, r.kernel, r.rows))
            .collect()
    };
    assert_eq!(
        ops(&rec1),
        ops(&rec4),
        "PROFILE operator shape mismatch for: {cypher}"
    );

    let totals = |recs: &[ClauseMetricsRecord]| {
        recs.iter().fold((0u64, 0u64, 0u64), |mut acc, r| {
            acc.0 += r.reads.node_reads;
            acc.1 += r.reads.hops;
            acc.2 += r.reads.neighbor_walks;
            acc
        })
    };
    assert_eq!(
        totals(&rec1),
        totals(&rec4),
        "PROFILE store-read counter mismatch for: {cypher}"
    );
}

#[test]
fn parallel_morsel_agg_ungrouped_and_empty_parity() {
    let graph = morsel_agg_parallel_fixture();
    let queries = [
        // General ungrouped: count(*), count(n), count(prop), sum, avg, min, max
        "MATCH (m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN count(*), count(m), count(m.weight), sum(m.weight), avg(m.weight), min(m.score), max(m.score)",
        // AllNodes scan ungrouped
        "MATCH (m)-[:HAS_CREATOR]->(p:Person) RETURN count(*), sum(m.score), min(p.score), max(p.score)",
        // Zero-match empty result (count=0, sum=0, avg/min/max=null)
        "MATCH (m:Post|Comment)-[:HAS_CREATOR]->(p:Person) WHERE m.score > 9999 RETURN count(*), count(m), sum(m.weight), avg(m.weight), min(m.score), max(m.score)",
        // Missing label zero-match
        "MATCH (m:NoSuchLabel)-[:HAS_CREATOR]->(p:Person) RETURN count(*), sum(m.score), avg(m.score), min(m.score), max(m.score)",
    ];
    for q in queries {
        assert_agg_parity(&graph, q);
        assert_agg_profile_parity(&graph, q);
    }
}

#[test]
fn parallel_morsel_agg_single_node_and_general_grouping_parity() {
    let graph = morsel_agg_parallel_fixture();
    let queries = [
        // SingleNode(0) by node property (needs_post_merge=true, disjoint start nodes merged by bucket)
        "MATCH (m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN m.bucket, count(*), sum(m.score), avg(m.weight), min(p.score), max(p.score) ORDER BY m.bucket",
        // SingleNode(1) by hop target node (colliding worker keys merged via merge_from)
        "MATCH (m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN p, count(*), sum(m.score), avg(m.score), min(m.score), max(m.score) ORDER BY p.id",
        // SingleNode(1) by hop target property
        "MATCH (m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN p.bucket, count(*), sum(m.weight), min(m.score), max(m.score) ORDER BY p.bucket",
        // General multi-key grouping with ORDER BY + LIMIT
        "MATCH (m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN m.bucket, p.bucket, count(*) AS c, sum(m.score) AS s, min(m.score) AS lo, max(m.score) AS hi ORDER BY c DESC, m.bucket ASC, p.bucket ASC LIMIT 10",
        // Non-homogeneous rel type forcing general PipelineRunner for count(*)
        "MATCH (m:Post|Comment)-[:MENTIONS]->(x) RETURN x.bucket, count(*) AS c ORDER BY x.bucket",
    ];
    for q in queries {
        assert_agg_parity(&graph, q);
        assert_agg_profile_parity(&graph, q);
    }
}

#[test]
fn parallel_morsel_agg_degree_count_paths_parity_and_profile() {
    let graph = morsel_agg_parallel_fixture();
    let queries = [
        // 1-hop degree count: Ungrouped
        "MATCH (m:Post|Comment)-[:HAS_TAG]->(t:Tag) RETURN count(*)",
        // 1-hop degree count: SingleNode(0) (anchor = start)
        "MATCH (m:Post|Comment)-[:HAS_TAG]->(t:Tag) RETURN m.bucket, count(*) AS c ORDER BY m.bucket",
        // 1-hop degree count: SingleNode(1) (anchor = target)
        "MATCH (m:Post|Comment)-[:HAS_TAG]->(t:Tag) RETURN t.id, count(*) AS c ORDER BY t.id",
        // 2-hop degree product: Ungrouped
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN count(*)",
        // 2-hop degree product: SingleNode(1) (middle node)
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN m.bucket, count(*) AS c ORDER BY m.bucket",
        // Terminal-hop degree short-circuit: 2-hop grouped by start slot 0
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN t.id, count(*) AS c ORDER BY t.id",
        // Terminal-hop degree short-circuit: 2-hop general multi-key on prefix slots (0, 1)
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN t.bucket, m.bucket, count(*) AS c ORDER BY t.bucket, m.bucket LIMIT 15",
    ];
    for q in queries {
        assert_agg_parity(&graph, q);
        assert_agg_profile_parity(&graph, q);
    }
}

#[test]
fn parallel_morsel_agg_distinct_and_collect_stay_serial_and_exact() {
    let graph = morsel_agg_parallel_fixture();
    let queries = [
        "MATCH (m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN p.bucket, count(DISTINCT m.bucket), sum(DISTINCT m.bucket) ORDER BY p.bucket",
        "MATCH (m:Post|Comment)-[:HAS_TAG]->(t:Tag) WHERE m.score < 10 RETURN t.id, collect(m.id) ORDER BY t.id",
    ];
    for q in queries {
        let serial = with_query_threads(1, || exec_cypher(&graph, q));
        assert!(!serial.rows.is_empty(), "expected non-empty rows for: {q}");
        assert_agg_parity(&graph, q);
        assert_agg_profile_parity(&graph, q);
    }
}

#[test]
#[expect(
    clippy::clone_on_ref_ptr,
    reason = "unsizing coercion blocks Arc::clone"
)]
fn parallel_morsel_agg_tight_token_ledger_halves_or_refuses_without_leaking() {
    let graph = morsel_agg_parallel_fixture();
    let q = "MATCH (m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN m.bucket, p.bucket, count(*) AS c, sum(m.score) AS s ORDER BY m.bucket, p.bucket";
    let expected = with_query_threads(1, || exec_cypher(&graph, q));

    let ir = parse_and_lower(q).unwrap();
    let logical = plan(ir, &mut |_| false).unwrap();
    let params = BTreeMap::new();
    let req = ExecRequest::new(&logical, &params, q);

    // 1. Moderately tight pool: enough for 1-2 workers, too tight for 4 ->
    //    graceful halving or serial fallback succeeds with exact results and 0 leaked bytes.
    let mid_cap = 256 * CHARGE_QUANTUM_BYTES;
    let mid_pool = TestPool::new(mid_cap);
    let mut mid_ledger = TokenLedger::new(mid_cap, 0, mid_pool.clone());
    {
        with_installed_ledger(&mut mid_ledger, || {
            let view = ExecGraph::read(&graph);
            let res =
                with_min_parallel_work_units(1, || with_query_threads(4, || execute(&view, &req)))
                    .unwrap();
            assert_eq!(res.rows, expected.rows);
            assert_eq!(workspace_meter().unwrap().0, 0);
        });
    }
    drop(mid_ledger);
    assert_eq!(mid_pool.reserved(), 0);

    // 2. Ultra-tight pool (2 quanta = 8 KiB): cannot fit even PipelineRunner
    //    stage buffers -> clean resource-limit refusal with 0 leaked bytes.
    let tiny_cap = 2 * CHARGE_QUANTUM_BYTES;
    let tiny_pool = TestPool::new(tiny_cap);
    let mut tiny_ledger = TokenLedger::new(tiny_cap, 0, tiny_pool.clone());
    {
        with_installed_ledger(&mut tiny_ledger, || {
            let view = ExecGraph::read(&graph);
            let Err(err) =
                with_min_parallel_work_units(1, || with_query_threads(4, || execute(&view, &req)))
            else {
                panic!("expected capacity refusal under tiny pool");
            };
            assert!(
                err.to_string()
                    .contains("concurrent-logical-workspace-limit"),
                "unexpected error under tiny pool: {err}"
            );
            assert_eq!(workspace_meter().unwrap().0, 0);
        });
    }
    drop(tiny_ledger);
    assert_eq!(tiny_pool.reserved(), 0);
}

#[test]
fn parallel_morsel_agg_cancellation_overlay_and_tombstones() {
    let graph = morsel_agg_parallel_fixture();
    let q = "MATCH (m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN p.bucket, count(*) AS c, sum(m.score) AS s ORDER BY p.bucket";
    let ir = parse_and_lower(q).unwrap();
    let logical = plan(ir, &mut |_| false).unwrap();
    let params = BTreeMap::new();
    let req = ExecRequest::new(&logical, &params, q);

    // 1. Cancellation under threads=4
    let token = CancelToken::new();
    token.cancel();
    let cancel_view = ExecGraph::read(&graph).with_cancel(Some(&token));
    let outcome =
        with_min_parallel_work_units(1, || with_query_threads(4, || execute(&cancel_view, &req)));
    assert!(matches!(outcome, Err(Error::Cancelled)));

    // 2. Uncommitted write overlay stays serial and exact
    let scratch = write_scratch(&graph);
    exec_write(
        &graph,
        &scratch,
        "MATCH (p:Person {id: 'p0'}) CREATE (:Post {id: 'm_new', bucket: 0, score: 500})-[:HAS_CREATOR]->(p)",
    )
    .unwrap();
    let write_view = ExecGraph::write(&graph, &scratch);
    let serial_w = with_query_threads(1, || execute(&write_view, &req)).unwrap();
    let parallel_w = with_query_threads(4, || execute(&write_view, &req)).unwrap();
    assert_eq!(serial_w.rows, parallel_w.rows);
    let committed = with_query_threads(1, || exec_cypher(&graph, q));
    assert_ne!(committed.rows, parallel_w.rows);

    // 3. Committed DELETE / DETACH DELETE tombstones
    let del_scratch = write_scratch(&graph);
    exec_write(
        &graph,
        &del_scratch,
        "MATCH (m:Post) WHERE m.bucket = 0 DETACH DELETE m",
    )
    .unwrap();
    commit_scratch(&graph, del_scratch);

    let del_rel_scratch = write_scratch(&graph);
    exec_write(
        &graph,
        &del_rel_scratch,
        "MATCH (m:Comment)-[r:HAS_TAG]->(t:Tag) WHERE t.bucket = 1 DELETE r",
    )
    .unwrap();
    commit_scratch(&graph, del_rel_scratch);

    for post_del_q in [
        q,
        "MATCH (m:Post|Comment)-[:HAS_TAG]->(t:Tag) RETURN t.id, count(*) AS c ORDER BY t.id",
        "MATCH (t:Tag)<-[:HAS_TAG]-(m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN m.bucket, count(*) AS c ORDER BY m.bucket",
    ] {
        assert_agg_parity(&graph, post_del_q);
    }
}

#[test]
fn parallel_morsel_agg_two_hop_self_loop_overlap_parity() {
    // 4,500 :Node vertices with same-direction :LINK edges and self-loops on
    // every 5th node to exercise `TwoHopDegreePlan::finish_self_loop_overlap`
    // in parallel (threads=4) vs serial (threads=1).
    let b = Builder::new();
    let nodes: Vec<_> = (0..4500_i64)
        .map(|i| {
            b.prop_node(
                &format!("n{i}"),
                &["Node"],
                &[("bucket", Value::Int(i % 10))],
            )
        })
        .collect();
    for i in 0..nodes.len() {
        b.rel(nodes[i], nodes[(i + 1) % nodes.len()], "LINK", &[]);
        if i % 5 == 0 {
            b.rel(nodes[i], nodes[i], "LINK", &[]);
        }
    }
    let graph = b.done();

    for q in [
        "MATCH (a:Node)-[:LINK]->(b:Node)-[:LINK]->(c:Node) RETURN count(*)",
        "MATCH (a:Node)-[:LINK]->(b:Node)-[:LINK]->(c:Node) RETURN b.bucket, count(*) AS c ORDER BY b.bucket",
    ] {
        assert_agg_parity(&graph, q);
        assert_agg_profile_parity(&graph, q);
    }
}

#[test]
fn parallel_morsel_agg_string_extremes_and_float_nan_duration_merges() {
    use relate_core::Temporal;

    let b = Builder::new();
    let hubs: Vec<_> = (0..16_i64)
        .map(|i| b.prop_node(&format!("h{i}"), &["Hub"], &[("bucket", Value::Int(i % 4))]))
        .collect();
    for i in 0..4500_i64 {
        let f = if i % 101 == 0 {
            f64::NAN
        } else {
            (i as f64) * 0.25
        };
        let dur = Temporal::Duration {
            months: 0,
            days: i % 7,
            nanos: i128::from(i % 60) * 1_000_000_000,
        };
        let item = b.prop_node(
            &format!("x{i}"),
            &["Item"],
            &[
                (
                    "tag",
                    Value::String(format!("payload-{:05}-{}", i % 97, i % 13).into()),
                ),
                ("fval", Value::Float(f)),
                ("fclean", Value::Float((i % 50) as f64 + 0.5)),
                ("dur", Value::temporal(dur)),
            ],
        );
        b.rel(item, hubs[(i as usize) % hubs.len()], "IN_HUB", &[]);
    }
    let graph = b.done();

    // Heap-owned String min/max + exact Float/Duration sum parity.
    assert_agg_parity(
        &graph,
        "MATCH (x:Item)-[:IN_HUB]->(h:Hub) RETURN min(x.tag), max(x.tag), sum(x.fclean), sum(x.dur)",
    );

    // Grouped String min/max + Float/Duration sum/avg across colliding Hub buckets.
    // Pairwise `combine_means` vs running Welford mean can differ by ~1–2 IEEE-754
    // ULPs / 1 ns on `avg`, while `min`, `max`, and `sum` are bit-for-bit identical.
    let grp_q = "MATCH (x:Item)-[:IN_HUB]->(h:Hub) RETURN h.bucket, min(x.tag), max(x.tag), sum(x.fclean), avg(x.fclean), sum(x.dur), avg(x.dur) ORDER BY h.bucket";
    let gs = with_query_threads(1, || exec_cypher(&graph, grp_q));
    let gp =
        with_min_parallel_work_units(1, || with_query_threads(4, || exec_cypher(&graph, grp_q)));
    assert_eq!(gs.rows.len(), gp.rows.len());
    for (sr, pr) in gs.rows.iter().zip(gp.rows.iter()) {
        assert_eq!(sr[0], pr[0]);
        assert_eq!(sr[1], pr[1]);
        assert_eq!(sr[2], pr[2]);
        assert_eq!(sr[3], pr[3]);
        match (&sr[4], &pr[4]) {
            (Value::Float(a), Value::Float(b)) => {
                assert!((a - b).abs() < 1e-11, "avg float drift: {a} vs {b}");
            }
            other => panic!("expected Float avg, got {other:?}"),
        }
        assert_eq!(sr[5], pr[5]);
        match (&sr[6], &pr[6]) {
            (Value::Temporal(a), Value::Temporal(b)) => {
                let (
                    relate_core::Temporal::Duration {
                        months: ma,
                        days: da,
                        nanos: na,
                    },
                    relate_core::Temporal::Duration {
                        months: mb,
                        days: db,
                        nanos: nb,
                    },
                ) = (&**a, &**b)
                else {
                    panic!("expected Duration avg, got {a:?} vs {b:?}")
                };
                assert_eq!(ma, mb);
                assert_eq!(da, db);
                assert!((na - nb).abs() <= 2, "avg duration drift: {na} vs {nb}");
            }
            other => panic!("expected Duration avg, got {other:?}"),
        }
    }

    // Float NaN propagation parity (compare via Debug/is_nan since NaN != NaN).
    let nan_q = "MATCH (x:Item)-[:IN_HUB]->(h:Hub) RETURN h.bucket, sum(x.fval), avg(x.fval) ORDER BY h.bucket";
    let s = with_query_threads(1, || exec_cypher(&graph, nan_q));
    let p =
        with_min_parallel_work_units(1, || with_query_threads(4, || exec_cypher(&graph, nan_q)));
    assert_eq!(s.rows.len(), p.rows.len());
    for (sr, pr) in s.rows.iter().zip(p.rows.iter()) {
        assert_eq!(sr[0], pr[0]);
        for col in [1, 2] {
            match (&sr[col], &pr[col]) {
                (Value::Float(a), Value::Float(b)) => assert!(a.is_nan() && b.is_nan()),
                other => panic!("expected NaN floats, got {other:?}"),
            }
        }
    }
}

#[test]
#[expect(
    clippy::clone_on_ref_ptr,
    reason = "unsizing coercion blocks Arc::clone"
)]
fn parallel_decline_does_not_spuriously_inflate_receipt_peak() {
    use relate_core::tokens::{current_receipt, TokenOutcome};

    let graph = morsel_agg_parallel_fixture();
    let q = "MATCH (m:Post|Comment)-[:HAS_CREATOR]->(p:Person) RETURN p.bucket, count(*) AS c ORDER BY p.bucket";
    let ir = parse_and_lower(q).unwrap();
    let logical = plan(ir, &mut |_| false).unwrap();
    let params = BTreeMap::new();
    let req = ExecRequest::new(&logical, &params, q);

    // Measure serial receipt peak under threads=1.
    let cap = 1024 * CHARGE_QUANTUM_BYTES;
    let pool1 = TestPool::new(cap);
    let mut ledger1 = TokenLedger::new(cap, 0, pool1);
    let serial_peak = {
        with_installed_ledger(&mut ledger1, || {
            let view = ExecGraph::read(&graph);
            let _ = with_query_threads(1, || execute(&view, &req)).unwrap();
            current_receipt(TokenOutcome::Success)
                .unwrap()
                .peak_logical_bytes
        })
    };

    // Under a tight pool that fits 1 worker cleanly (serial_peak + 1 quantum)
    // but forces `reserve_workers` to decline parallel fan-out, the receipt
    // peak must match `serial_peak` with no spurious probe inflation.
    let tight_cap = serial_peak.max(CHARGE_QUANTUM_BYTES);
    let pool4 = TestPool::new(tight_cap);
    let mut ledger4 = TokenLedger::new(tight_cap, 0, pool4.clone());
    {
        with_installed_ledger(&mut ledger4, || {
            let view = ExecGraph::read(&graph);
            let _ =
                with_min_parallel_work_units(1, || with_query_threads(4, || execute(&view, &req)))
                    .unwrap();
            let parallel_declined_peak = current_receipt(TokenOutcome::Success)
                .unwrap()
                .peak_logical_bytes;
            assert!(
                parallel_declined_peak <= tight_cap,
                "peak {parallel_declined_peak} exceeded tight cap {tight_cap}"
            );
            assert_eq!(workspace_meter().unwrap().0, 0);
        });
    }
    drop(ledger4);
    assert_eq!(pool4.reserved(), 0);
}
