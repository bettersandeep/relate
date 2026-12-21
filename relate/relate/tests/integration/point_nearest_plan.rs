//! REL8-3564: an `ORDER BY point.distance(n.p, origin) [, key] LIMIT k` over a
//! bare label scan narrows its candidates with one batched distance pass
//! ahead of the unchanged top-k window. The answer is the scan's answer —
//! ids, distances, ties — so the oracle is the same statement with the order
//! key spelled `distance * 1.0`, which no nearest basis recognizes. The
//! `test-hooks` serve count and the PROFILE rung (always the walker) prove
//! which shapes the pass served and which declined to the plain scan.

use std::collections::BTreeMap;

use relate::{KernelRung, Value};
use relate_executor::{take_nearest_pool_passes, take_nearest_serves};

use crate::common;

use common::plan::{plan, rung, served, tree_metric};
use common::rows::{rows, run_with_params};

/// Places in the main store: above the pool's 50,000-work-unit gate at 8
/// units each, so a multi-core machine runs the pass on workers.
const N: usize = 30_000;
const ORIGIN: &str = "point({x: 5003.5, y: 4999.5})";

fn pseudo_uniform_store(prop: &str, n: usize) -> relate::Connection {
    let mut c = common::fixtures::connection();
    common::rows::run(
        &mut c,
        &format!(
            "UNWIND range(0, {}) AS i CREATE (:Place {{i: i, {prop}: point({{\
             x: toFloat((i * 7919) % 10007), y: toFloat((i * 104729) % 10009)}})}})",
            n - 1
        ),
    );
    c
}

/// 15 duplicates per cell of a 20 x 20 grid: every distance ties many times.
fn ties_store(prop: &str, n: usize) -> relate::Connection {
    let mut c = common::fixtures::connection();
    common::rows::run(
        &mut c,
        &format!(
            "UNWIND range(0, {}) AS i CREATE (:Place {{i: i, {prop}: point({{\
             x: toFloat(i % 20), y: toFloat((i / 20) % 20)}})}})",
            n - 1
        ),
    );
    c
}

fn nearest(prop: &str, origin: &str, tail: &str) -> String {
    format!("MATCH (p:Place) RETURN p.i AS id, point.distance(p.{prop}, {origin}) AS d {tail}")
}

/// The same statement with the first order key multiplied by `1.0`: the plain
/// scan, whatever the nearest pass does.
fn reference(statement: &str) -> String {
    let reference = statement.replacen(" ORDER BY ", " ORDER BY 1.0 * ", 1);
    assert_ne!(reference, statement, "the statement has an ORDER BY");
    reference
}

fn node_reads(result: &relate::QueryResult) -> u64 {
    tree_metric(plan(result), |m| m.reads.node_reads)
}

/// Run `statement` and its reference; the rows must be equal. Returns the
/// PROFILE of the statement, the serve count it caused and its rows.
fn checked(
    c: &mut relate::Connection,
    prop: &str,
    statement: &str,
    params: &BTreeMap<String, Value>,
) -> (relate::QueryResult, u64) {
    let _ = take_nearest_serves(prop);
    let profiled = run_with_params(c, &format!("PROFILE {statement}"), params.clone());
    let serves = take_nearest_serves(prop);
    let oracle = run_with_params(c, &reference(statement), params.clone());
    assert_eq!(
        profiled.rows, oracle.rows,
        "ids, distances and tie order equal the scan's: {statement}"
    );
    (profiled, serves)
}

fn origin_param() -> BTreeMap<String, Value> {
    BTreeMap::from([(
        "o".to_string(),
        Value::point(relate_core::PointValue {
            srid: 7203,
            x: 5003.5,
            y: 4999.5,
            z: None,
        }),
    )])
}

/// Every served shape: the walker rung answers it, the pass narrowed it
/// exactly once, the rows are the scan's, and the clause reads the label
/// once for the pass plus the survivors on the walker (more than the scan's
/// `N`). Whether the pass ran on workers is separately pinned below.
#[test]
fn the_served_shapes_narrow_and_answer_as_the_scan() {
    let prop = "ps";
    let mut c = pseudo_uniform_store(prop, N);
    let none = BTreeMap::new();
    let statements: Vec<(String, BTreeMap<String, Value>)> = vec![
        (
            nearest(prop, ORIGIN, "ORDER BY d, id LIMIT 10"),
            none.clone(),
        ),
        (nearest(prop, ORIGIN, "ORDER BY d LIMIT 10"), none.clone()),
        (
            nearest(prop, ORIGIN, "ORDER BY d, id LIMIT 1"),
            none.clone(),
        ),
        (
            nearest(prop, ORIGIN, "ORDER BY d, id LIMIT 1000"),
            none.clone(),
        ),
        (
            nearest(prop, ORIGIN, "ORDER BY d, id SKIP 5 LIMIT 10"),
            none.clone(),
        ),
        (
            nearest(prop, ORIGIN, "ORDER BY d, id DESC LIMIT 10"),
            none.clone(),
        ),
        (
            nearest(prop, "$o", "ORDER BY d, id LIMIT 10"),
            origin_param(),
        ),
        (
            format!(
                "MATCH (p:Place) RETURN p.i AS id, point.distance(p.{prop}, {ORIGIN}) AS d \
                 ORDER BY point.distance(p.{prop}, {ORIGIN}), id LIMIT 10"
            ),
            none.clone(),
        ),
        (
            format!(
                "MATCH (p:Place) RETURN p.i AS id, point.distance({ORIGIN}, p.{prop}) AS d \
                 ORDER BY d, id LIMIT 10"
            ),
            none.clone(),
        ),
    ];
    for (statement, params) in &statements {
        let (profiled, serves) = checked(&mut c, prop, statement, params);
        assert_eq!(serves, 1, "the pass narrows the scan once: {statement}");
        let clause = served(plan(&profiled)).unwrap_or_else(|| panic!("a rung: {statement}"));
        assert_eq!(rung(clause), Some(KernelRung::Walker), "{statement}");
        assert!(
            node_reads(&profiled) > N as u64,
            "the pass reads the label, the walker reads the survivors: {statement}: {}",
            node_reads(&profiled)
        );
    }
}

/// Every shape the pass must leave to the plain scan: the answer is still the
/// scan's, no serve is counted, and the label is read exactly once.
#[test]
fn every_other_shape_declines_to_the_plain_scan() {
    let prop = "pd";
    let mut c = pseudo_uniform_store(prop, N);
    let d = format!("point.distance(p.{prop}, {ORIGIN})");
    let none = BTreeMap::new();
    let statements: Vec<String> = vec![
        nearest(prop, ORIGIN, "ORDER BY d DESC, id LIMIT 10"),
        format!("MATCH (p:Place) RETURN p.i AS id, {d} AS d ORDER BY {d} + 0, id LIMIT 10"),
        format!("MATCH (p:Place) WHERE p.i % 1000 = 0 RETURN p.i AS id, {d} AS d ORDER BY d, id LIMIT 10"),
        format!("MATCH (p:Place WHERE p.i >= 0) RETURN p.i AS id, {d} AS d ORDER BY d, id LIMIT 10"),
        format!("MATCH (p:Place {{i: 7}}) RETURN p.i AS id, {d} AS d ORDER BY d, id LIMIT 10"),
        // The origin reads the row: not row-invariant.
        format!(
            "MATCH (p:Place) RETURN p.i AS id, point.distance(p.{prop}, p.{prop}) AS d \
             ORDER BY d, id LIMIT 10"
        ),
        // A window larger than the candidates leaves nothing to narrow.
        nearest(prop, ORIGIN, "ORDER BY d, id LIMIT 100000"),
        // An expression that could raise keeps the full scan.
        format!("MATCH (p:Place) RETURN toInteger(p.i) AS q, {d} AS d ORDER BY d LIMIT 10"),
    ];
    for statement in &statements {
        let (profiled, serves) = checked(&mut c, prop, statement, &none);
        assert_eq!(serves, 0, "declines to the plain scan: {statement}");
        let clause = served(plan(&profiled));
        if let Some(clause) = clause {
            assert_eq!(rung(clause), Some(KernelRung::Walker), "{statement}");
        }
        // An inline property seek reads the one node it finds, not the label.
        if !statement.contains("{i: 7}") {
            assert_eq!(
                node_reads(&profiled),
                N as u64,
                "the plain scan reads the label once: {statement}"
            );
        }
    }
    // A 1-hop pattern with the window on `p`: the walker answers it.
    let hop = format!(
        "MATCH (p:Place)-[:NEAR]->(:Place) RETURN p.i AS id, {d} AS d ORDER BY d, id LIMIT 10"
    );
    let (_, serves) = checked(&mut c, prop, &hop, &none);
    assert_eq!(serves, 0, "a relationship pattern is not a bare node scan");
}

/// Distances that tie at the cutoff: the pass recovers every tied node, and
/// a key with or without an id tiebreak (either direction) orders them as the
/// scan does.
#[test]
fn ties_at_the_cutoff_are_exact() {
    let prop = "pt";
    let mut c = ties_store(prop, 6_000);
    // Equidistant from four cells of 15 duplicates each, and on a cell.
    for origin in ["point({x: 9.5, y: 9.5})", "point({x: 3.0, y: 4.0})"] {
        for tail in [
            "ORDER BY d, id LIMIT 1",
            "ORDER BY d, id LIMIT 10",
            "ORDER BY d, id LIMIT 100",
            "ORDER BY d, id DESC LIMIT 10",
            "ORDER BY d LIMIT 10",
            "ORDER BY d LIMIT 61",
            "ORDER BY d, id SKIP 3 LIMIT 20",
        ] {
            let statement = nearest(prop, origin, tail);
            let (_, serves) = checked(&mut c, prop, &statement, &BTreeMap::new());
            assert_eq!(serves, 1, "a tie set within the cap is served: {statement}");
        }
    }
}

/// Nulls that cannot matter are skipped; a window the non-null distances do
/// not fill declines (the nulls then sort in id order after them).
#[test]
fn null_distances_never_change_the_answer() {
    let prop = "pn";
    let mut c = pseudo_uniform_store(prop, 2_000);
    for extra in [
        "UNWIND range(5000, 5049) AS i CREATE (:Place {i: i})",
        "UNWIND range(6000, 6049) AS i CREATE (:Place {i: i, pn: 'text'})",
        "UNWIND range(7000, 7049) AS i CREATE (:Place {i: i, pn: point({longitude: 1.0, latitude: 2.0})})",
    ] {
        common::rows::run(&mut c, extra);
    }
    let statement = nearest(prop, ORIGIN, "ORDER BY d, id LIMIT 10");
    let (_, serves) = checked(&mut c, prop, &statement, &BTreeMap::new());
    assert_eq!(serves, 1);

    let few = "few";
    let mut c = common::fixtures::connection();
    common::rows::run(&mut c, "UNWIND range(0, 29) AS i CREATE (:Place {i: i})");
    common::rows::run(
        &mut c,
        "UNWIND range(100, 104) AS i CREATE (:Place {i: i, few: point({x: toFloat(i), y: 0.0})})",
    );
    let statement = nearest(few, "point({x: 100.0, y: 0.0})", "ORDER BY d, id LIMIT 10");
    let (profiled, serves) = checked(&mut c, few, &statement, &BTreeMap::new());
    assert_eq!(serves, 0, "five distances cannot fill a window of ten");
    assert_eq!(profiled.rows.len(), 10);
}

/// An origin that is not a point, and a store of points in two CRS families,
/// answer as the scan does.
#[test]
fn an_origin_that_is_not_a_point_declines() {
    let prop = "po";
    let mut c = pseudo_uniform_store(prop, 2_000);
    let params = BTreeMap::from([("o".to_string(), Value::String("nowhere".into()))]);
    let statement = nearest(prop, "$o", "ORDER BY d, id LIMIT 10");
    let (_, serves) = checked(&mut c, prop, &statement, &params);
    assert_eq!(serves, 0);
    let geographic = "point({longitude: 1.0, latitude: 2.0})";
    let statement = nearest(prop, geographic, "ORDER BY d, id LIMIT 10");
    let (_, serves) = checked(&mut c, prop, &statement, &BTreeMap::new());
    assert_eq!(serves, 0, "every distance is null across CRS families");
}

/// The pass reads the committed snapshot and an open transaction's own
/// writes: an uncommitted move of a far node next to the origin is the
/// nearest row inside the transaction and gone after the rollback; the pool
/// declines under the overlay and the serial pass answers.
#[test]
fn an_edit_in_view_is_the_nearest_and_a_rollback_forgets_it() {
    let prop = "pe";
    let mut c = pseudo_uniform_store(prop, N);
    let statement = nearest(prop, ORIGIN, "ORDER BY d, id LIMIT 3");
    let before = rows(&mut c, &statement);

    c.begin().unwrap();
    common::rows::run(
        &mut c,
        &format!("MATCH (p:Place {{i: 12345}}) SET p.{prop} = point({{x: 5003.5, y: 4999.5}})"),
    );
    common::rows::run(
        &mut c,
        &format!("CREATE (:Place {{i: 999999, {prop}: point({{x: 5003.5, y: 5000.0}})}})"),
    );
    let (inside, serves) = checked(&mut c, prop, &statement, &BTreeMap::new());
    assert_eq!(serves, 1, "the serial pass serves under an open overlay");
    assert_eq!(inside.rows[0][0], Value::Int(12345));
    assert_eq!(inside.rows[1][0], Value::Int(999999));
    c.rollback().unwrap();

    assert_eq!(
        rows(&mut c, &statement),
        before,
        "the rollback is forgotten"
    );
    // A committed edit is visible to the very next query: no derived state.
    common::rows::run(
        &mut c,
        &format!("MATCH (p:Place {{i: 777}}) SET p.{prop} = point({{x: 5003.5, y: 4999.5}})"),
    );
    let (after, serves) = checked(&mut c, prop, &statement, &BTreeMap::new());
    assert_eq!(serves, 1);
    assert_eq!(after.rows[0][0], Value::Int(777));
    common::rows::run(&mut c, &format!("MATCH (p:Place {{i: 777}}) DELETE p"));
    let (gone, _) = checked(&mut c, prop, &statement, &BTreeMap::new());
    assert!(gone.rows.iter().all(|r| r[0] != Value::Int(777)));
}

/// The pass on the morsel pool answers what the serial pass answers.
#[test]
fn the_pool_and_the_serial_pass_agree() {
    let prop = "pp";
    let mut c = pseudo_uniform_store(prop, N);
    for tail in [
        "ORDER BY d, id LIMIT 10",
        "ORDER BY d LIMIT 1000",
        "ORDER BY d, id SKIP 9 LIMIT 25",
    ] {
        let statement = nearest(prop, ORIGIN, tail);
        let _ = take_nearest_pool_passes(prop);
        let pooled = rows(&mut c, &statement);
        if relate_core::resolve_query_threads() > 1 {
            assert!(
                take_nearest_pool_passes(prop) > 0,
                "{N} candidates take the morsel pool: {statement}"
            );
        }
        // An unrelated uncommitted write makes the pool decline.
        c.begin().unwrap();
        common::rows::run(&mut c, "CREATE (:Scratch)");
        let serial = rows(&mut c, &statement);
        c.rollback().unwrap();
        assert_eq!(
            take_nearest_pool_passes(prop),
            0,
            "an uncommitted write leaves no shared read view: the pass is serial"
        );
        assert_eq!(pooled, serial, "{statement}");
    }
}

/// ADR-0555: the pass keeps `skip + limit` entries per worker, never a
/// distance per candidate. 60k points answer under a 2 MiB pool that cannot
/// hold their distances beside their ids, and the answer is the scan's.
#[test]
fn the_pass_holds_only_its_window() {
    let prop = "pm";
    let (_dir, mut c) = common::fixtures::reopened_under(
        2 << 20,
        &[&format!(
            "UNWIND range(0, 59999) AS i CREATE (:Place {{i: i, {prop}: point({{\
             x: toFloat((i * 7919) % 10007), y: toFloat((i * 104729) % 10009)}})}})"
        )],
    );
    let statement = nearest(prop, ORIGIN, "ORDER BY d, id LIMIT 10");
    let (_, serves) = checked(&mut c, prop, &statement, &BTreeMap::new());
    assert_eq!(serves, 1, "served within the bounded pool");
}
