//! Exact nearest over the POINT index (ADR-0991): `ORDER BY point.distance(..)
//! LIMIT k` served by a best-first walk of the R-tree as a candidate source
//! for the ordered window. Every shape compares its rows with the `:Plain`
//! twin (the same nodes, no POINT index), and plan-shape assertions count the
//! node reads a served or declined plan makes.

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::plan;
use common::rows::{run, run_with_params};
use relate::Value;

const NEAREST: &str = "MATCH (p:Place) RETURN p.i AS id, \
    point.distance(p.p,point({x:0.0,y:0.0})) AS d ORDER BY d, id LIMIT 3";
/// The unindexed twin of a query: the same nodes carry `:Plain` too.
fn twin(query: &str) -> String {
    query.replace(":Place", ":Plain")
}

const PLACES: &str = "CREATE POINT INDEX places FOR (p:Place) ON (p.p)";

fn check_nearest(conn: &mut relate::Connection, query: &str, reads: u64) -> relate::QueryResult {
    check_nearest_within(conn, query, reads..=reads)
}

/// Rows equal the `:Plain` scan twin's, and the plan read a node count in
/// `reads` (a served walk reads its page plus any stale leaf it skipped).
fn check_nearest_within(
    conn: &mut relate::Connection,
    query: &str,
    reads: std::ops::RangeInclusive<u64>,
) -> relate::QueryResult {
    let scan = twin(query);
    let expected = run(conn, &scan).rows;
    assert_eq!(run(conn, query).rows, expected, "{query}");
    let profiled = run(conn, &format!("PROFILE {query}"));
    assert_eq!(profiled.rows, expected, "{query}");
    let tree = plan(&profiled);
    let seen = common::plan::tree_metric(tree, |m| m.reads.node_reads);
    assert!(reads.contains(&seen), "{seen} not in {reads:?}: {tree:?}");
    profiled
}

/// [`check_nearest_within`] with parameters: the twin, the profiled rows and
/// the node-read count, for a query whose origin is `$o`.
fn check_nearest_with_params(
    conn: &mut relate::Connection,
    query: &str,
    params: BTreeMap<String, Value>,
    reads: std::ops::RangeInclusive<u64>,
) -> relate::QueryResult {
    let scan = twin(query);
    let expected = run_with_params(conn, &scan, params.clone()).rows;
    let profiled = run_with_params(conn, &format!("PROFILE {query}"), params);
    assert_eq!(profiled.rows, expected, "{query}");
    let tree = plan(&profiled);
    let seen = common::plan::tree_metric(tree, |m| m.reads.node_reads);
    assert!(reads.contains(&seen), "{seen} not in {reads:?}: {tree:?}");
    profiled
}

#[test]
fn nearest_point_window_reads_only_the_page_without_a_radius() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,1000) AS i CREATE (:Place:Plain {i:i, p:point({x:toFloat(i), y:0.0})})",
    );
    check_nearest(&mut conn, NEAREST, 1000);
    run(&mut conn, PLACES);
    for query in [
        NEAREST.to_owned(),
        NEAREST.replace("p.p,point({x:0.0,y:0.0})", "point({x:0.0,y:0.0}),p.p"),
    ] {
        let result = check_nearest(&mut conn, &query, 3);
        let node =
            common::plan::served(plan(&result)).expect("the ordered source runs in the walker");
        assert_eq!(common::plan::rung(node), Some(relate::KernelRung::Walker));
        let metrics = common::plan::metrics(node).unwrap();
        assert_eq!(metrics.rows, Some(3));
        assert_eq!(metrics.db_hits, 3);
    }
}

#[test]
fn nearest_point_window_finds_the_distance_among_direct_properties() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,40) AS i CREATE (:Place:Plain {i:41-i, ok:i%2=0, p:point({x:i/2,y:0})})",
    );
    run(&mut conn, PLACES);
    let distance = NEAREST.replace("p.i AS id, ", "").replace("d, id", "d");
    let extra = NEAREST.replace("AS d ORDER", "AS d, p.ok AS ok ORDER");
    // The third distance is tied with the second; the property breaks the tie.
    for query in [
        distance,
        extra.clone(),
        NEAREST
            .replace("p.i AS id, ", "")
            .replace("AS d ORDER", "AS d, p.ok AS ok, p.i AS id ORDER"),
    ] {
        check_nearest(&mut conn, &query, 3);
    }
    for query in [
        extra.replace("p.ok AS ok", "p.i + 1 AS ok"),
        extra.replace("d, id", "d, id DESC"),
        extra.replace("d, id", "d DESC, id"),
    ] {
        check_nearest(&mut conn, &query, 40);
    }
    // The extra direct properties do not change what the shape admits: a
    // reversed distance's operands and a parameter origin stay served.
    check_nearest(
        &mut conn,
        &extra.replace("p.p,point({x:0.0,y:0.0})", "point({x:0.0,y:0.0}),p.p"),
        3,
    );
    let params = BTreeMap::from([(
        "o".to_string(),
        relate::Value::point(relate_core::PointValue::cartesian_2d(0.0, 0.0)),
    )]);
    let parameterized = extra.replace("point({x:0.0,y:0.0})", "$o");
    check_nearest_with_params(&mut conn, &parameterized, params, 3..=3);
}

/// The reported page: 2048 rows, the distance alone or with direct
/// properties of the same node. Reads are the assertion that separates the
/// walk from the label scan — 2048 rows make the two plans' read counts
/// differ by three orders of magnitude.
#[test]
fn nearest_point_window_serves_a_page_that_projects_only_the_distance() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,2048) AS i CREATE (:Place:Plain {i:i, ok:i%4=0, p:point({x:toFloat(i),y:0.0})})",
    );
    run(&mut conn, PLACES);
    for query in [
        "MATCH (p:Place) RETURN point.distance(p.p,point({x:0.0,y:0.0})) AS d ORDER BY d LIMIT 3",
        &NEAREST.replace("AS d ORDER", "AS d, p.ok AS ok ORDER"),
        &NEAREST.replace("AS d ORDER", "AS d, p.ok AS ok, p.i AS i ORDER"),
    ] {
        check_nearest_within(&mut conn, query, 3..=3);
    }
    // A computed tie-break is not a property read, so the page still scans:
    // the assertions above cannot pass without the admission.
    check_nearest_within(
        &mut conn,
        "MATCH (p:Place) RETURN point.distance(p.p,point({x:0.0,y:0.0})) AS d, \
         p.i + 1 AS ok ORDER BY d, ok LIMIT 3",
        2048..=2048,
    );
}

#[test]
fn nearest_point_window_finishes_all_ties_before_ordering_ids() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,64) AS i CREATE (:Place:Plain {i:65-i, p:point({x:3,y:4})})",
    );
    run(
        &mut conn,
        "CREATE (:Place:Plain {i:0, p:point({x:0,y:5})}), \
        (:Place:Plain {i:99, p:point({x:1,y:1})}), (:Place:Plain {i:100, p:point({x:4,y:4})})",
    );
    run(&mut conn, PLACES);
    check_nearest(&mut conn, NEAREST, 66);
    assert_eq!(
        common::rows::first_column_ints(&run(&mut conn, NEAREST)),
        [99, 0, 1]
    );
}

#[test]
fn nearest_point_window_rebinds_the_origin_and_limit() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,5000) AS i CREATE (:Place:Plain {i:i, p:point({x:i%100,y:i/100})})",
    );
    run(&mut conn, PLACES);
    let query = NEAREST
        .replace("0.0,y:0.0", "$x,y:17.25")
        .replace("LIMIT 3", "LIMIT $k");
    for (x, k) in [(2.1, 1), (71.0, 11), (98.5, 4)] {
        let params = BTreeMap::from([("x".into(), Value::Float(x)), ("k".into(), Value::Int(k))]);
        let expected = run_with_params(&mut conn, &twin(&query), params.clone()).rows;
        let result = run_with_params(&mut conn, &format!("PROFILE {query}"), params);
        assert_eq!(result.rows, expected);
        let reads = common::plan::tree_metric(plan(&result), |m| m.reads.node_reads);
        assert!((k as u64..=24).contains(&reads), "{x}: {reads}");
    }
}

#[test]
fn nearest_point_window_pages_real_distances_over_null_ones() {
    // A missing, foreign-type or foreign-CRS value has a null distance that
    // sorts last, so a full page of real distances is exact; asking for more
    // rows than real distances exist makes the null rows part of the
    // answer, and the scan answers.
    for props in [
        "",
        ", p:'bad'",
        ", p:point({x:0,y:0,z:0})",
        ", p:point({latitude:0,longitude:0})",
    ] {
        let mut conn = connection();
        run(
            &mut conn,
            "UNWIND range(1,20) AS i CREATE (:Place:Plain {i:i,p:point({x:i,y:i})})",
        );
        run(&mut conn, &format!("CREATE (:Place:Plain {{i:0{props}}})"));
        run(&mut conn, PLACES);
        check_nearest_within(&mut conn, NEAREST, 3..=20);
        check_nearest(&mut conn, &NEAREST.replace("LIMIT 3", "LIMIT 22"), 21);
    }
}

#[test]
fn nearest_point_window_serves_through_edits_and_sees_transactions() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,20) AS i CREATE (:Place:Plain {i:i,p:point({x:i,y:i})})",
    );
    run(&mut conn, PLACES);
    check_nearest(&mut conn, NEAREST, 3);
    conn.begin().unwrap();
    run(
        &mut conn,
        "MATCH (p:Place {i:20}) SET p.p = point({x:0,y:0})",
    );
    assert_eq!(
        common::rows::first_column_ints(&run(&mut conn, NEAREST)),
        [20, 1, 2]
    );
    conn.rollback().unwrap();
    check_nearest(&mut conn, NEAREST, 3);
    // Writes elsewhere, then every edit kind: the walk keeps serving and
    // keeps matching the scan twin.
    run(&mut conn, "CREATE (:Other {n:1})");
    check_nearest(&mut conn, NEAREST, 3);
    run(
        &mut conn,
        "MATCH (p:Place {i:20}) SET p.p = point({x:0,y:0})",
    );
    check_nearest_within(&mut conn, NEAREST, 3..=3);
    run(&mut conn, "MATCH (p:Place {i:1}) REMOVE p.p");
    check_nearest_within(&mut conn, NEAREST, 3..=20);
    run(&mut conn, "MATCH (p:Place {i:2}) DELETE p");
    check_nearest_within(&mut conn, NEAREST, 3..=20);
    run(
        &mut conn,
        "CREATE (:Place:Plain {i:99, p:point({x:0.5,y:0.0})})",
    );
    check_nearest_within(&mut conn, NEAREST, 3..=20);
    run(&mut conn, "MATCH (p:Place {i:3}) REMOVE p:Place:Plain");
    check_nearest_within(&mut conn, NEAREST, 3..=20);
}

#[test]
fn nearest_point_window_serves_past_many_dead_leaves() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,2000) AS i CREATE (:Place:Plain {i:i,p:point({x:i,y:i})})",
    );
    run(&mut conn, PLACES);
    check_nearest(&mut conn, NEAREST, 3);
    // The 1500 nearest die without a dirty mark: one walk finds them (or
    // declines to the scan and remembers them), the refresh unposts them,
    // and from then on the walk reads the page alone.
    run(
        &mut conn,
        "MATCH (p:Place) WHERE p.i <= 1500 DETACH DELETE p",
    );
    check_nearest_within(&mut conn, NEAREST, 3..=2000);
    check_nearest(&mut conn, NEAREST, 3);
    run(
        &mut conn,
        "CREATE (:Place:Plain {i:5000, p:point({x:0.0,y:0.5})})",
    );
    check_nearest_within(&mut conn, NEAREST, 3..=3);
    // A smaller dead set stays remembered, below the unposting threshold.
    run(
        &mut conn,
        "MATCH (p:Place) WHERE p.i <= 1520 DETACH DELETE p",
    );
    check_nearest_within(&mut conn, NEAREST, 3..=100);
    check_nearest(&mut conn, NEAREST, 3);
}

#[test]
fn nearest_point_window_plan_shape_is_one_walk_across_perturbations() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,500) AS i CREATE (:Place:Plain {i:i,p:point({x:i%25,y:i/25})})",
    );
    run(
        &mut conn,
        "MATCH (p:Place) WHERE p.i % 5 = 0 CREATE (p)-[:NEAR]->(:Hub)",
    );
    run(&mut conn, PLACES);
    let origin = relate::Value::point(relate_core::PointValue::cartesian_2d(3.0, 3.0));
    let params = BTreeMap::from([
        ("o".to_string(), origin),
        ("k".to_string(), relate::Value::Int(3)),
    ]);
    // (query, served): served ones read about a page, declined ones the label.
    let cases = [
        (NEAREST.to_string(), true),
        (
            NEAREST.replace("p.p,point({x:0.0,y:0.0})", "point({x:0.0,y:0.0}),p.p"),
            true,
        ),
        (NEAREST.replace("point({x:0.0,y:0.0})", "$o"), true),
        (NEAREST.replace("p.p,point({x:0.0,y:0.0})", "$o,p.p"), true),
        (NEAREST.replace("d, id", "d"), true),
        (NEAREST.replace("LIMIT 3", "SKIP 4 LIMIT 3"), true),
        (NEAREST.replace("LIMIT 3", "LIMIT $k"), true),
        (NEAREST.replace("d, id", "d DESC, id"), false),
        (NEAREST.replace("d, id", "d, id DESC"), false),
        (NEAREST.replace("ORDER BY d", "ORDER BY d + 0"), false),
        (NEAREST.replace(" RETURN", " WHERE p.i > 10 RETURN"), false),
        (NEAREST.replace(":Place)", ":Place WHERE p.i > 10)"), false),
        (
            NEAREST.replace("(p:Place)", "(p:Place)-[:NEAR]->(:Hub)"),
            false,
        ),
        (NEAREST.replace("RETURN", "RETURN DISTINCT"), false),
    ];
    for (query, served) in cases {
        let scan = twin(&query);
        let expected = run_with_params(&mut conn, &scan, params.clone()).rows;
        let profiled = run_with_params(&mut conn, &format!("PROFILE {query}"), params.clone());
        assert_eq!(profiled.rows, expected, "{query}");
        let reads = common::plan::tree_metric(plan(&profiled), |m| m.reads.node_reads);
        if served {
            assert!(reads <= 40, "{query}: {reads}");
        } else {
            assert!(reads >= 100, "{query}: {reads}");
        }
    }
}

#[test]
fn nearest_point_window_matches_the_scan_for_every_foreign_value_type() {
    for value in [
        "'bad'",
        "7",
        "7.5",
        "true",
        "[1,2]",
        "datetime()",
        "duration('P1D')",
        "date()",
    ] {
        let mut conn = connection();
        run(
            &mut conn,
            "UNWIND range(1,20) AS i CREATE (:Place:Plain {i:i,p:point({x:i,y:i})})",
        );
        run(
            &mut conn,
            &format!("CREATE (:Place:Plain {{i:0, p:{value}}})"),
        );
        run(&mut conn, PLACES);
        let scan = conn.query(&twin(NEAREST));
        let nearest = conn.query(NEAREST);
        assert_eq!(scan.is_ok(), nearest.is_ok(), "{value}");
        if let (Ok(scan), Ok(nearest)) = (scan, nearest) {
            assert_eq!(scan.rows, nearest.rows, "{value}");
        }
    }
}

#[test]
fn nearest_point_window_serves_skip_and_a_single_distance_key() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,200) AS i CREATE (:Place:Plain {i:i,p:point({x:i%10,y:i%7})})",
    );
    run(&mut conn, PLACES);
    for query in [
        NEAREST.replace("LIMIT 3", "SKIP 2 LIMIT 3"),
        NEAREST.replace("d, id", "d"),
        NEAREST.replace("LIMIT 3", "SKIP 0 LIMIT 3"),
    ] {
        check_nearest_within(&mut conn, &query, 3..=40);
    }
}

#[test]
fn nearest_point_window_matches_the_scan_over_random_edit_sequences() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,300) AS i CREATE (:Place:Plain {i:i,p:point({x:i%17,y:i%13})})",
    );
    run(&mut conn, PLACES);
    let mut next = 0x9e3779b97f4a7c15u64;
    let mut roll = |n: u64| {
        next ^= next << 13;
        next ^= next >> 7;
        next ^= next << 17;
        next % n
    };
    let mut fresh = 1000;
    for step in 0..120 {
        let i = 1 + roll(300);
        let (x, y) = (roll(17), roll(13));
        let edit = match roll(6) {
            0 | 1 => format!("MATCH (p:Place {{i:{i}}}) SET p.p = point({{x:{x},y:{y}}})"),
            2 => {
                fresh += 1;
                format!("CREATE (:Place:Plain {{i:{fresh}, p:point({{x:{x},y:{y}}})}})")
            }
            3 => format!("MATCH (p:Place {{i:{i}}}) DETACH DELETE p"),
            4 => format!("MATCH (p:Place {{i:{i}}}) REMOVE p.p"),
            _ => "CREATE (:Other)".to_string(),
        };
        run(&mut conn, &edit);
        let k = 1 + roll(12);
        let skip = roll(3);
        let query = format!(
            "MATCH (p:Place) RETURN p.i AS id, point.distance(p.p,point({{x:{},y:{}}})) AS d \
             ORDER BY d, id SKIP {skip} LIMIT {k}",
            roll(17),
            roll(13)
        );
        let scan = twin(&query);
        let expected = run(&mut conn, &scan).rows;
        assert_eq!(
            run(&mut conn, &query).rows,
            expected,
            "step {step}: {edit} / {query}"
        );
    }
}

#[test]
fn nearest_point_window_keeps_filters_other_orders_and_short_labels_on_the_scan() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,20) AS i CREATE (:Place:Plain {i:i,p:point({x:i,y:i})})",
    );
    run(&mut conn, PLACES);
    for query in [
        NEAREST.replace("LIMIT 3", "LIMIT 21"),
        NEAREST.replace("d, id", "d DESC, id"),
        NEAREST.replace(" RETURN", " WHERE p.i > 10 RETURN"),
        NEAREST.replace(":Place)", ":Place WHERE p.i > 10)"),
        NEAREST.replace("x:0.0", "x:p.i"),
        NEAREST.replace("x:0.0,y:0.0", "longitude:0.0,latitude:0.0"),
    ] {
        check_nearest(&mut conn, &query, 20);
    }
}

#[test]
fn nearest_point_window_falls_back_instead_of_cutting_a_large_tie() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,1500) AS i CREATE (:Place:Plain {i:1501-i,p:point({x:1,y:1})})",
    );
    run(&mut conn, PLACES);
    check_nearest(&mut conn, NEAREST, 1500);
}

#[test]
fn nearest_point_window_uses_cypher_distances_at_extreme_scales() {
    for scale in ["1.0e-200", "1.0e200"] {
        let mut conn = connection();
        run(
            &mut conn,
            &format!(
                "UNWIND range(1,200) AS i CREATE (:Place:Plain {{i:201-i, \
             p:point({{x:i*{scale}, y:i*{scale}}})}})"
            ),
        );
        run(&mut conn, PLACES);
        check_nearest(&mut conn, NEAREST, 3);
    }
}

#[test]
fn nearest_point_window_declines_for_a_pinned_older_snapshot() {
    let db = common::env_seam::open(":memory:", relate::OpenOptions::default());
    let mut reader = db.connect().unwrap();
    let mut writer = db.connect().unwrap();
    run(
        &mut writer,
        "UNWIND range(1,50) AS i CREATE (:Place:Plain {i:i,p:point({x:i,y:i})})",
    );
    run(&mut writer, PLACES);
    check_nearest(&mut writer, NEAREST, 3);
    // The reader pins its snapshot, then a commit moves the nearest point:
    // the reader must keep answering from its own snapshot, which the tree
    // (always the latest state) cannot, so the walk declines for it.
    reader.begin().unwrap();
    let pinned = run(&mut reader, NEAREST).rows;
    run(
        &mut writer,
        "MATCH (p:Place {i:50}) SET p.p = point({x:0,y:0})",
    );
    let after = run(&mut reader, NEAREST);
    assert_eq!(after.rows, pinned);
    assert_eq!(after.rows, run(&mut reader, &twin(NEAREST)).rows);
    let reads = common::plan::tree_metric(
        plan(&run(&mut reader, &format!("PROFILE {NEAREST}"))),
        |m| m.reads.node_reads,
    );
    assert!(reads >= 50, "{reads}");
    reader.rollback().unwrap();
    check_nearest(&mut writer, NEAREST, 3);
}

#[test]
fn nearest_point_window_bounds_k() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,9000) AS i CREATE (:Place:Plain {i:i,p:point({x:i%100,y:i/100})})",
    );
    run(&mut conn, PLACES);
    let served = NEAREST.replace("LIMIT 3", "LIMIT 8192");
    check_nearest_within(&mut conn, &served, 8192..=8200);
    let beyond = NEAREST.replace("LIMIT 3", "LIMIT 8193");
    check_nearest(&mut conn, &beyond, 9000);
}

/// Atomic states of one store, flipped by a writer thread while readers
/// run: every answer a reader sees must be one of the answers precomputed
/// (by the unindexed twin) for the states.
#[test]
fn nearest_point_window_is_exact_under_a_concurrent_writer() {
    const ORIGINS: [(i64, i64); 3] = [(0, 0), (150, 7), (400, 400)];
    let make = "UNWIND range(1,600) AS i CREATE (:Place:Plain \
                {i:i,p:point({x:toFloat(i%40)*10.0,y:toFloat(i/40)*10.0})})";
    let kill = "MATCH (p:Place) WHERE p.i <= 450 DETACH DELETE p";
    let remake = "UNWIND range(1,450) AS i CREATE (:Place:Plain \
                  {i:i,p:point({x:toFloat(i%40)*10.0,y:toFloat(i/40)*10.0})})";
    let queries: Vec<String> = ORIGINS
        .iter()
        .flat_map(|(x, y)| {
            [1, 10, 40].map(|k| {
                format!(
                    "MATCH (p:Place) RETURN p.i AS id, point.distance(p.p,\
                     point({{x:{x}.0,y:{y}.0}})) AS d ORDER BY d, id LIMIT {k}"
                )
            })
        })
        .collect();
    // Precompute both states on indexless twins.
    let answers = |states: &[&str]| -> Vec<Vec<relate::QueryResult>> {
        let mut conn = connection();
        run(&mut conn, make);
        let mut out = Vec::new();
        for state in states {
            if !state.is_empty() {
                run(&mut conn, state);
            }
            out.push(queries.iter().map(|q| run(&mut conn, &twin(q))).collect());
        }
        out
    };
    let states = answers(&["", kill, remake]);
    let (full, thin) = (&states[0], &states[1]);
    // Re-making the killed nodes restores the first answers exactly.
    for (a, b) in states[2].iter().zip(full) {
        assert_eq!(a.rows, b.rows);
    }
    let db = common::env_seam::open(":memory:", relate::OpenOptions::default());
    let mut setup = db.connect().unwrap();
    run(&mut setup, make);
    run(&mut setup, PLACES);
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let readers: Vec<_> = (0..3)
            .map(|r| {
                let db = &db;
                let queries = &queries;
                let done = &done;
                scope.spawn(move || {
                    let mut conn = db.connect().unwrap();
                    let mut seen = 0usize;
                    while !done.load(std::sync::atomic::Ordering::Acquire) || seen < 20 {
                        for (n, q) in queries.iter().enumerate() {
                            let rows = run(&mut conn, q).rows;
                            assert!(
                                rows == full[n].rows || rows == thin[n].rows,
                                "reader {r} query {n}: {rows:?}"
                            );
                        }
                        seen += 1;
                    }
                })
            })
            .collect();
        // However the writer ends (a panicking statement included), the
        // readers are released so the failure is reported, not a hang.
        struct Release<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for Release<'_> {
            fn drop(&mut self) {
                self.0.store(true, std::sync::atomic::Ordering::Release);
            }
        }
        let release = Release(&done);
        let mut writer = db.connect().unwrap();
        for _ in 0..12 {
            run(&mut writer, kill);
            run(&mut writer, remake);
        }
        drop(release);
        for reader in readers {
            reader.join().unwrap();
        }
    });
    // Quiescent again: served and equal to the twin.
    let mut conn = db.connect().unwrap();
    let rows = run(&mut conn, &queries[1]).rows;
    assert_eq!(rows, full[1].rows);
}

#[test]
fn nearest_point_window_never_unposts_live_points_it_cannot_order() {
    let mut conn = connection();
    // 300 live 3D points sit nearest the 2D origin: the walk meets them,
    // cannot order them, and must leave them posted for the seeks.
    run(
        &mut conn,
        "UNWIND range(1,300) AS i CREATE (:Place:Plain {i:i,p:point({x:i/100.0,y:0.0,z:0.0})})",
    );
    run(
        &mut conn,
        "UNWIND range(1000,1040) AS i CREATE (:Place:Plain {i:i,p:point({x:i,y:i})})",
    );
    run(&mut conn, PLACES);
    for _ in 0..3 {
        check_nearest_within(&mut conn, NEAREST, 3..=1000);
    }
    let radius = "MATCH (p:Place) WHERE point.distance(p.p, point({x:0.0,y:0.0,z:0.0})) < 5.0 \
                  RETURN count(p) AS n";
    let expected = run(&mut conn, &twin(radius)).rows;
    assert_eq!(run(&mut conn, radius).rows, expected);
    assert_eq!(expected[0][0], relate::Value::Int(300));
}

#[test]
fn nearest_point_window_keeps_dead_leaves_posted_while_an_older_snapshot_is_pinned() {
    let db = common::env_seam::open(":memory:", relate::OpenOptions::default());
    let mut reader = db.connect().unwrap();
    let mut writer = db.connect().unwrap();
    run(
        &mut writer,
        "UNWIND range(1,600) AS i CREATE (:Place:Plain {i:i,p:point({x:i/100.0,y:0.0})})",
    );
    run(&mut writer, PLACES);
    let radius = "MATCH (p:Place) WHERE point.distance(p.p, point({x:0.0,y:0.0})) < 100.0 \
                  RETURN count(p) AS n";
    reader.begin().unwrap();
    assert_eq!(run(&mut reader, radius).rows[0][0], Value::Int(600));
    // 400 nearest nodes die (past the unposting threshold) and nearest runs
    // until it has seen them; the pinned reader still counts all 600.
    run(
        &mut writer,
        "MATCH (p:Place) WHERE p.i <= 400 DETACH DELETE p",
    );
    for _ in 0..3 {
        check_nearest_within(&mut writer, NEAREST, 3..=2000);
    }
    assert_eq!(run(&mut reader, radius).rows[0][0], Value::Int(600));
    reader.rollback().unwrap();
    assert_eq!(run(&mut reader, radius).rows[0][0], Value::Int(200));
}

#[test]
fn nearest_point_window_counts_only_matching_points_and_finishes_ties() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,1024) AS i CREATE (:Place:Plain \
        {i:i, ok:i%4=0, rare:i%8=0, p:point({x:i,y:0})})",
    );
    run(&mut conn, PLACES);
    let filtered = NEAREST.replace(" RETURN", " WHERE p.ok=true RETURN");
    for query in [
        filtered.clone(),
        filtered.replace("p.ok=true", "true=p.ok"),
        NEAREST.replace(":Place)", ":Place WHERE p.ok=true)"),
        NEAREST.replace(":Place)", ":Place {ok:true})"),
    ] {
        let result = check_nearest_within(&mut conn, &query, 12..=48);
        assert_eq!(common::rows::first_column_ints(&result), [4, 8, 12]);
    }
    // The first prefix has only one match; widening it finds the full page.
    let query = filtered.replace("p.ok=true", "p.rare=$flag");
    let params = BTreeMap::from([("flag".to_string(), Value::Bool(true))]);
    let expected = run_with_params(&mut conn, &twin(&query), params.clone());
    let result = run_with_params(&mut conn, &format!("PROFILE {query}"), params);
    assert_eq!(result.rows, expected.rows);
    assert_eq!(common::rows::first_column_ints(&result), [8, 16, 24]);
    let reads = common::plan::tree_metric(plan(&result), |m| m.reads.node_reads);
    assert!((24..128).contains(&reads), "{reads}");
    run(
        &mut conn,
        "CREATE (:Place:Plain {i:0,ok:true,p:point({x:0,y:12})})",
    );
    let tied = check_nearest_within(&mut conn, &filtered, 13..=48);
    assert_eq!(common::rows::first_column_ints(&tied), [4, 8, 0]);
    check_nearest_within(
        &mut conn,
        &filtered.replace("LIMIT 3", "SKIP 2 LIMIT 3"),
        16..=80,
    );
}

#[test]
fn nearest_point_window_declines_an_incomplete_filtered_prefix() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,1024) AS i CREATE (:Place:Plain \
        {i:i, ok:i=1 OR i>800, p:point({x:i,y:0})})",
    );
    run(&mut conn, PLACES);
    let filtered = NEAREST.replace(" RETURN", " WHERE p.ok=true RETURN");
    let result = check_nearest_within(&mut conn, &filtered, 225..=1500);
    assert_eq!(common::rows::first_column_ints(&result), [1, 801, 802]);
    check_nearest(&mut conn, &filtered.replace("p.ok=true", "p.i=1024"), 1);
    check_nearest(&mut conn, &filtered.replace("p.ok=true", "p.i=1025"), 0);
    run(&mut conn, "MATCH (p:Place) WHERE p.i > 1 REMOVE p.p");
    let result = check_nearest_within(&mut conn, &filtered, 225..=1500);
    assert_eq!(common::rows::first_column_ints(&result), [1, 801, 802]);
}

/// PROFILE shape for the filtered page (ADR-1033): the base query and its
/// syntactic perturbations land on the walker; an arithmetic residual keeps
/// the scan; the switch off runs the scan with the same rows.
#[test]
fn filtered_nearest_page_keeps_the_walker_across_perturbations() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,512) AS i CREATE (:Place:Plain \
        {i:i, ok:i%4=0, p:point({x:toFloat(i),y:0.0})})",
    );
    run(&mut conn, PLACES);
    let base = "MATCH (p:Place) WHERE p.ok = true RETURN p.i AS id, \
        point.distance(p.p,point({x:0.0,y:0.0})) AS d ORDER BY d, id LIMIT 3";
    let inline = base.replace("(p:Place) WHERE p.ok = true", "(p:Place {ok: true})");
    let param = base.replace("p.ok = true", "p.ok = $flag");
    let reversed = base.replace("p.p,point({x:0.0,y:0.0})", "point({x:0.0,y:0.0}),p.p");
    let mirrored = base.replace("p.ok = true", "true = p.ok");
    let params = BTreeMap::from([("flag".to_string(), Value::Bool(true))]);
    for query in [base, &inline, &param, &reversed, &mirrored] {
        let expected = run_with_params(&mut conn, &twin(query), params.clone()).rows;
        let profiled = run_with_params(&mut conn, &format!("PROFILE {query}"), params.clone());
        assert_eq!(profiled.rows, expected, "{query}");
        // The page reads its prefix; the label scan reads all 512 rows.
        let reads = common::plan::tree_metric(plan(&profiled), |m| m.reads.node_reads);
        assert!(reads <= 48, "{query}: {reads} node reads");
    }
    // Ties at the page boundary stay in the walk: the extra node sits at the
    // third match's distance.
    run(
        &mut conn,
        "CREATE (:Place:Plain {i:0, ok:true, p:point({x:12.0,y:0.0})})",
    );
    let tied = run_with_params(&mut conn, &format!("PROFILE {base}"), params.clone());
    assert_eq!(common::rows::first_column_ints(&tied), [4, 8, 0]);
    let reads = common::plan::tree_metric(plan(&tied), |m| m.reads.node_reads);
    assert!(reads <= 48, "the tie page is a walk: {reads}");
    // An arithmetic residual is not a boolean equality: the scan serves it.
    let arithmetic = base.replace("p.ok = true", "p.i % 4 = 0");
    let expected = run_with_params(&mut conn, &twin(&arithmetic), params.clone()).rows;
    let profiled = run_with_params(&mut conn, &format!("PROFILE {arithmetic}"), params.clone());
    assert_eq!(profiled.rows, expected);
    let reads = common::plan::tree_metric(plan(&profiled), |m| m.reads.node_reads);
    assert!(reads >= 300, "an arithmetic residual scans: {reads}");
    // The switch off runs the ordinary plan with the same rows.
    let on = run_with_params(&mut conn, base, params.clone());
    std::env::set_var("RELATE_POINT_FILTERED_NEAREST", "off");
    let off = run_with_params(&mut conn, &format!("PROFILE {base}"), params.clone());
    std::env::remove_var("RELATE_POINT_FILTERED_NEAREST");
    assert_eq!(off.rows, on.rows);
    // Off, the equality seek plus a sort serves: more rows than the page.
    let reads = common::plan::tree_metric(plan(&off), |m| m.reads.node_reads);
    assert!(
        reads > 48,
        "the switch off serves the general plan: {reads}"
    );
}

/// One served filtered page is one read however many prefixes it took
/// (ADR-0957, ADR-1033): a hole at the front forces one widening.
#[test]
fn filtered_nearest_page_counts_one_read_across_widening() {
    let mut conn = connection();
    run(
        &mut conn,
        "UNWIND range(1,1024) AS i CREATE (:Place \
        {i:i, ok:i > 24, p:point({x:toFloat(i),y:0.0})})",
    );
    run(&mut conn, PLACES);
    let reads = |conn: &mut relate::Connection| {
        common::rows::rows(
            conn,
            "SHOW INDEXES YIELD name, readCount WHERE name='places' RETURN readCount",
        )
    };
    assert_eq!(reads(&mut conn), vec![vec![Value::Int(0)]]);
    let query = "MATCH (p:Place) WHERE p.ok = true RETURN p.i AS id, \
        point.distance(p.p,point({x:0.0,y:0.0})) AS d ORDER BY d, id LIMIT 3";
    let profiled = run(&mut conn, &format!("PROFILE {query}"));
    assert_eq!(common::rows::first_column_ints(&profiled), [25, 26, 27]);
    assert_eq!(reads(&mut conn), vec![vec![Value::Int(1)]]);
    run(&mut conn, query);
    assert_eq!(reads(&mut conn), vec![vec![Value::Int(2)]]);
}
