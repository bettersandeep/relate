//! A POINT-index start in the plan tree (ADR-0838): a `point.distance` /
//! `point.withinBBox` window the label's POINT index serves narrates as a
//! `NodeIndexSeekByRange` naming the index, priced at the window's own
//! candidate count — so the eager-aggregation and estimation-miss notices,
//! which read the estimate, no longer fire from the label's size.

use std::collections::BTreeMap;

use crate::common;

use common::fixtures::connection;
use common::plan::{find_node, plan};
use common::rows::{has_notification, run, run_with_params};
use relate::Value;
use relate_model::wire::NotificationKind;

/// Label rows: above the 100000-row eager threshold, so a whole-label
/// estimate would raise `EagerAggregation` on a counting aggregation.
const LABEL_ROWS: i64 = 110_000;

/// A store of `LABEL_ROWS` southern-hemisphere cities plus three near New
/// York; the POINT index is created when `indexed`.
fn city_store(indexed: bool) -> relate::Connection {
    let mut conn = connection();
    run(
        &mut conn,
        &format!(
            "UNWIND range(0, {}) AS i CREATE (:City {{id: i, \
             location: point({{latitude: -60.0 + (i % 100), longitude: 100.0 + (i % 70)}})}})",
            LABEL_ROWS - 4
        ),
    );
    run(
        &mut conn,
        "UNWIND [0.0, 0.1, 0.2] AS d CREATE (:City {id: -1, \
         location: point({latitude: 40.7 + d, longitude: -74.0})})",
    );
    if indexed {
        run(
            &mut conn,
            "CREATE POINT INDEX city_loc FOR (c:City) ON (c.location)",
        );
    }
    conn
}

const NYC: &str = "point({latitude: 40.7128, longitude: -74.0060})";

/// The windows the POINT index serves, each a syntactic perturbation of
/// the same start: `<`, `<=`, the mirrored operand order, a `$param`
/// bound, a swapped `point.distance` argument order, a clause `WHERE` and
/// the node pattern's inline `WHERE`, and the bounding box.
fn served_windows() -> Vec<(String, BTreeMap<String, Value>)> {
    let count = "RETURN count(c) AS n";
    let none = BTreeMap::new;
    vec![
        (
            format!("MATCH (c:City) WHERE point.distance(c.location, {NYC}) < 100000 {count}"),
            none(),
        ),
        (
            format!("MATCH (c:City) WHERE point.distance(c.location, {NYC}) <= 100000 {count}"),
            none(),
        ),
        (
            format!("MATCH (c:City) WHERE 100000 > point.distance(c.location, {NYC}) {count}"),
            none(),
        ),
        (
            format!("MATCH (c:City) WHERE point.distance({NYC}, c.location) < 100000 {count}"),
            none(),
        ),
        (
            format!("MATCH (c:City) WHERE point.distance(c.location, {NYC}) < $max {count}"),
            BTreeMap::from([("max".to_string(), Value::Int(100_000))]),
        ),
        (
            format!("MATCH (c:City WHERE point.distance(c.location, {NYC}) < 100000) {count}"),
            none(),
        ),
        (
            "MATCH (c:City) WHERE point.withinBBox(c.location, \
             point({latitude: 40.0, longitude: -75.0}), \
             point({latitude: 41.5, longitude: -73.0})) RETURN count(c) AS n"
                .to_string(),
            none(),
        ),
    ]
}

/// Every window plans on the POINT index seek: the operator, the index in
/// the details, the window's own estimate, and neither notice.
#[test]
fn a_point_index_window_narrates_an_index_seek_priced_at_its_window() {
    let mut conn = city_store(true);
    for (query, params) in served_windows() {
        let explained = run_with_params(&mut conn, &format!("EXPLAIN {query}"), params.clone());
        let tree = plan(&explained);
        let seek = find_node(tree, "NodeIndexSeekByRange")
            .unwrap_or_else(|| panic!("{query}: the POINT index seeks: {tree:?}"));
        assert!(
            seek.details.contains("POINT INDEX c:City(location) WHERE "),
            "{query}: the details name the index: {:?}",
            seek.details
        );
        let estimate = seek
            .estimated_rows()
            .unwrap_or_else(|| panic!("{query}: the seek is priced"));
        assert!(
            (3..1_000).contains(&estimate),
            "{query}: priced at the window, not the {LABEL_ROWS}-row label: {estimate}"
        );
        assert!(
            find_node(tree, "NodeByLabelScan").is_none(),
            "{query}: no label scan beside the seek: {tree:?}"
        );
        assert!(
            !has_notification(&explained, NotificationKind::EagerAggregation),
            "{query}: no eager notice from the label size: {:?}",
            explained.notifications()
        );

        let profiled = run_with_params(&mut conn, &format!("PROFILE {query}"), params);
        assert!(
            !has_notification(&profiled, NotificationKind::EstimationMiss),
            "{query}: no estimation miss: {:?}",
            profiled.notifications()
        );
        assert!(
            find_node(plan(&profiled), "NodeIndexSeekByRange").is_some(),
            "{query}: PROFILE narrates the same seek: {:?}",
            plan(&profiled)
        );
    }
}

/// Without a POINT index the same statements keep the fused label scan,
/// priced at the label — the plan never claims a seek that is not there.
#[test]
fn without_a_point_index_the_start_stays_a_label_scan() {
    let mut conn = city_store(false);
    for (query, params) in served_windows() {
        let explained = run_with_params(&mut conn, &format!("EXPLAIN {query}"), params);
        let tree = plan(&explained);
        assert!(
            find_node(tree, "NodeIndexSeekByRange").is_none(),
            "{query}: no index, no seek: {tree:?}"
        );
        let scan = find_node(tree, "NodeByLabelScan")
            .unwrap_or_else(|| panic!("{query}: the label scan stays: {tree:?}"));
        assert_eq!(
            scan.estimated_rows(),
            Some(LABEL_ROWS as u64),
            "{query}: priced at the label: {scan:?}"
        );
    }
}

/// A predicate outside the served set — a distance lower bound, a
/// row-bound origin — keeps the fused label scan even with the index.
#[test]
fn an_unserved_spatial_predicate_keeps_the_label_scan() {
    let mut conn = city_store(true);
    for query in [
        format!("MATCH (c:City) WHERE point.distance(c.location, {NYC}) > 100000 RETURN count(c)"),
        "MATCH (c:City) WHERE point.distance(c.location, c.location) < 1 RETURN count(c)"
            .to_string(),
    ] {
        let explained = run(&mut conn, &format!("EXPLAIN {query}"));
        let tree = plan(&explained);
        assert!(
            find_node(tree, "NodeIndexSeekByRange").is_none(),
            "{query}: not a window the index serves: {tree:?}"
        );
        let scan = find_node(tree, "NodeByLabelScan")
            .unwrap_or_else(|| panic!("{query}: the label scan stays: {tree:?}"));
        assert_eq!(
            scan.estimated_rows(),
            Some(LABEL_ROWS as u64),
            "{query}: priced at the label: {scan:?}"
        );
    }
}

/// When a RANGE seek and a POINT window both apply, the RANGE seek names
/// the start — the order the executor funnel serves.
#[test]
fn a_range_seek_outranks_a_point_window() {
    let mut conn = city_store(true);
    run(
        &mut conn,
        "CREATE RANGE INDEX city_id FOR (c:City) ON (c.id)",
    );
    let explained = run(
        &mut conn,
        &format!(
            "EXPLAIN MATCH (c:City) WHERE c.id < 0 \
             AND point.distance(c.location, {NYC}) < 100000 RETURN count(c)"
        ),
    );
    let tree = plan(&explained);
    let seek = find_node(tree, "NodeIndexSeekByRange").expect("the RANGE seek names the start");
    assert!(
        seek.details.contains("RANGE INDEX c:City(id)") && !seek.details.contains("POINT INDEX"),
        "{:?}",
        seek.details
    );
}

const NEAREST: &str = "MATCH (p:Place) RETURN p.i AS id, \
    point.distance(p.p,point({x:0.0,y:0.0})) AS d ORDER BY d, id LIMIT 3";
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
    let scan = query.replace(":Place", ":Plain");
    let expected = run(conn, &scan).rows;
    assert_eq!(run(conn, query).rows, expected, "{query}");
    let profiled = run(conn, &format!("PROFILE {query}"));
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
        let expected = run_with_params(
            &mut conn,
            &query.replace(":Place", ":Plain"),
            params.clone(),
        )
        .rows;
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
        check_nearest_within(&mut conn, NEAREST, 3..=8);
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
    check_nearest_within(&mut conn, NEAREST, 3..=8);
    run(&mut conn, "MATCH (p:Place {i:2}) DELETE p");
    check_nearest_within(&mut conn, NEAREST, 3..=9);
    run(
        &mut conn,
        "CREATE (:Place:Plain {i:99, p:point({x:0.5,y:0.0})})",
    );
    check_nearest_within(&mut conn, NEAREST, 3..=9);
    run(&mut conn, "MATCH (p:Place {i:3}) REMOVE p:Place:Plain");
    check_nearest_within(&mut conn, NEAREST, 3..=12);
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
        let scan = query.replace(":Place", ":Plain");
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
        let scan = conn.query(&NEAREST.replace(":Place", ":Plain"));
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
        let scan = query.replace(":Place", ":Plain");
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
