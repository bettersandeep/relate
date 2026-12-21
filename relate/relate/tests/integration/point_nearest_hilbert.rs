//! `ORDER BY point.distance(n.p, origin) [, id] LIMIT k` over a labelled
//! scan whose POINT index carries Hilbert keys reads the index nearest
//! first and stops once the window is full (REL8-3564, T50): the answer is
//! what the unindexed sort gives — ids, distances, ties — the node reads
//! are a window's worth, every perturbation of the shape lands on the same
//! source, and the shapes that must decline stay on the scan.

use std::collections::BTreeMap;

use crate::common;

use common::plan::{plan, tree_metric};
use common::rows::{run, run_with_params};
use common::values::params;
use relate::Value;

/// Grid-snapped lattice plus duplicate and symmetric points, so equal
/// distances span many ids.
const LATTICE: i64 = 3000;
const DUPLICATES: i64 = 60;

fn load(c: &mut relate::Connection, label: &str) {
    run(
        c,
        &format!(
            "UNWIND range(1, {LATTICE}) AS i CREATE (:{label} \
             {{i: i, p: point({{x: toFloat((i * 7919) % 1000) / 10.0, \
             y: toFloat((i * 104729) % 997) / 10.0}})}})"
        ),
    );
    // Many nodes on one coordinate: a tie group far larger than a window.
    run(
        c,
        &format!(
            "UNWIND range(1, {DUPLICATES}) AS i CREATE (:{label} \
             {{i: 100000 + i, p: point({{x: 50.0, y: 50.0}})}})"
        ),
    );
    // Mirror pairs around (50, 50): equal distances, different coordinates.
    run(
        c,
        &format!(
            "UNWIND [[40.0, 50.0], [60.0, 50.0], [50.0, 40.0], [50.0, 60.0]] AS q \
             CREATE (:{label} {{i: 200000 + toInteger(q[0] + q[1]), p: point({{x: q[0], y: q[1]}})}})"
        ),
    );
}

/// `Near` carries the POINT index; `Plain` holds identical nodes without
/// one, the differential oracle.
fn seeded() -> relate::Connection {
    let mut c = common::fixtures::connection();
    run(&mut c, "CREATE POINT INDEX near_p FOR (n:Near) ON (n.p)");
    load(&mut c, "Near");
    load(&mut c, "Plain");
    c
}

fn node_count() -> u64 {
    (LATTICE + DUPLICATES + 4) as u64
}

#[derive(Clone, Copy, Debug)]
enum Reads {
    /// The nearest source served: at most this many node reads.
    AtMost(u64),
    /// The label scan answered: every node of the label at least.
    Scan,
    /// Either may answer; only the rows are checked.
    Any,
}

fn pair(template: &str) -> (String, String) {
    (
        template.replace("LABEL", "Near"),
        template.replace("LABEL", "Plain"),
    )
}

fn node_reads(c: &mut relate::Connection, q: &str, p: &BTreeMap<String, Value>) -> u64 {
    let r = run_with_params(c, &format!("PROFILE {q}"), p.clone());
    tree_metric(plan(&r), |m| m.reads.node_reads)
}

fn check_with(
    c: &mut relate::Connection,
    template: &str,
    args: BTreeMap<String, Value>,
    wanted: Reads,
) {
    let (indexed, plain) = pair(template);
    let got = run_with_params(c, &indexed, args.clone());
    let want = run_with_params(c, &plain, args.clone());
    assert_eq!(got.rows, want.rows, "{template}");
    match wanted {
        Reads::AtMost(max) => {
            let reads = node_reads(c, &indexed, &args);
            assert!(reads <= max, "{template}: {reads} reads > {max}");
        }
        Reads::Scan => {
            let reads = node_reads(c, &indexed, &args);
            assert!(reads >= node_count(), "{template}: {reads} reads < scan");
        }
        Reads::Any => {}
    }
}

fn check(c: &mut relate::Connection, template: &str, wanted: Reads) {
    check_with(c, template, params(&[]), wanted);
}

fn point_param(x: f64, y: f64) -> Value {
    Value::point(relate_core::PointValue {
        srid: 7203,
        x,
        y,
        z: None,
    })
}

const SERVED: Reads = Reads::AtMost(400);

#[test]
fn the_served_shape_equals_the_scan_at_every_origin_and_k() {
    let mut c = seeded();
    for (x, y) in [
        (50.0, 50.0),
        (3.5, 97.25),
        (-500.0, 7.0),
        (1e6, 1e6),
        (0.0, 0.0),
    ] {
        for k in [1, 10, 100] {
            check(
                &mut c,
                &format!(
                    "MATCH (n:LABEL) RETURN n.i AS id, point.distance(n.p, point({{x: {x:?}, y: {y:?}}})) \
                     AS d ORDER BY d, id LIMIT {k}"
                ),
                if k <= 10 { SERVED } else { Reads::Any },
            );
        }
    }
}

#[test]
fn every_perturbation_of_the_shape_lands_on_the_same_source() {
    let mut c = seeded();
    let o = "point({x: 33.3, y: 66.6})";
    let shapes = [
        // $param origin
        "MATCH (n:LABEL) RETURN n.i AS id, point.distance(n.p, $o) AS d ORDER BY d, id LIMIT 10",
        // mirrored distance arguments
        "MATCH (n:LABEL) RETURN n.i AS id, point.distance($o, n.p) AS d ORDER BY d, id LIMIT 10",
        // no id tiebreak
        "MATCH (n:LABEL) RETURN n.i AS id, point.distance(n.p, $o) AS d ORDER BY d LIMIT 10",
        // SKIP + LIMIT
        "MATCH (n:LABEL) RETURN n.i AS id, point.distance(n.p, $o) AS d ORDER BY d, id SKIP 5 LIMIT 10",
        // the order key spelled inline, not through the alias
        "MATCH (n:LABEL) RETURN n.i AS id, point.distance(n.p, $o) AS d \
         ORDER BY point.distance(n.p, $o), id LIMIT 10",
        // clause WHERE
        "MATCH (n:LABEL) WHERE n.i < 500 RETURN n.i AS id, point.distance(n.p, $o) AS d \
         ORDER BY d, id LIMIT 10",
        // inline WHERE
        "MATCH (n:LABEL WHERE n.i < 500) RETURN n.i AS id, point.distance(n.p, $o) AS d \
         ORDER BY d, id LIMIT 10",
        // unselective filter
        "MATCH (n:LABEL) WHERE n.i >= 0 RETURN n.i AS id, point.distance(n.p, $o) AS d \
         ORDER BY d, id LIMIT 10",
    ];
    let args = params(&[("o", point_param(33.3, 66.6))]);
    for template in shapes {
        let wanted = if template.contains("< 500") {
            Reads::AtMost(node_count() / 2)
        } else {
            SERVED
        };
        check_with(&mut c, template, args.clone(), wanted);
    }
    // the literal-origin spelling of the same shape
    check(
        &mut c,
        &format!(
            "MATCH (n:LABEL) RETURN n.i AS id, point.distance({o}, n.p) AS d ORDER BY d, id LIMIT 10"
        ),
        SERVED,
    );
}

#[test]
fn a_tie_group_wider_than_the_window_orders_by_id_like_the_scan() {
    let mut c = seeded();
    // 61 nodes sit on (50, 50) (60 duplicates plus the lattice's own): the
    // window of 5 is inside the tie group.
    check(
        &mut c,
        "MATCH (n:LABEL) RETURN n.i AS id, point.distance(n.p, point({x: 50.0, y: 50.0})) AS d \
         ORDER BY d, id LIMIT 5",
        Reads::Any,
    );
    // Equal distances from different coordinates, window ends inside them.
    check(
        &mut c,
        "MATCH (n:LABEL) RETURN n.i AS id, point.distance(n.p, point({x: 50.0, y: 50.0})) AS d \
         ORDER BY d, id SKIP 60 LIMIT 3",
        Reads::Any,
    );
}

#[test]
fn shapes_that_must_decline_stay_on_the_scan_and_stay_correct() {
    let mut c = seeded();
    let o = "point({x: 33.3, y: 66.6})";
    for template in [
        format!("MATCH (n:LABEL) RETURN n.i AS id, point.distance(n.p, {o}) AS d ORDER BY d DESC, id LIMIT 10"),
        format!("MATCH (n:LABEL) RETURN n.i AS id, point.distance(n.p, {o}) + 0 AS d ORDER BY d, id LIMIT 10"),
        // a geographic origin: every distance is null
        "MATCH (n:LABEL) RETURN n.i AS id, point.distance(n.p, point({longitude: 1.0, latitude: 2.0})) AS d \
         ORDER BY d, id LIMIT 10"
            .to_string(),
        // a 3D origin
        "MATCH (n:LABEL) RETURN n.i AS id, point.distance(n.p, point({x: 1.0, y: 2.0, z: 3.0})) AS d \
         ORDER BY d, id LIMIT 10"
            .to_string(),
        // a row-dependent origin
        "MATCH (n:LABEL) RETURN n.i AS id, point.distance(n.p, n.p) AS d ORDER BY d, id LIMIT 10"
            .to_string(),
    ] {
        check(&mut c, &template, Reads::Scan);
    }
}

#[test]
fn a_hop_pattern_keeps_the_scan() {
    let mut c = seeded();
    run(
        &mut c,
        "MATCH (n:Near) WITH n LIMIT 50 CREATE (n)-[:E]->(:Hub)",
    );
    run(
        &mut c,
        "MATCH (n:Plain) WITH n LIMIT 50 CREATE (n)-[:E]->(:Hub)",
    );
    let t = "MATCH (n:LABEL)-[:E]->(:Hub) RETURN n.i AS id, \
             point.distance(n.p, point({x: 10.0, y: 10.0})) AS d ORDER BY d, id LIMIT 5";
    let (indexed, plain) = pair(t);
    assert_eq!(run(&mut c, &indexed).rows, run(&mut c, &plain).rows);
}

#[test]
fn a_node_without_a_point_keeps_the_scan_and_sorts_last() {
    let mut c = seeded();
    for label in ["Near", "Plain"] {
        run(&mut c, &format!("CREATE (:{label} {{i: -1}})"));
        run(
            &mut c,
            &format!("CREATE (:{label} {{i: -2, p: 'not a point'}})"),
        );
    }
    // Fewer rows than the window need the null-distance nodes too.
    for k in [3, 5000] {
        check(
            &mut c,
            &format!(
                "MATCH (n:LABEL) RETURN n.i AS id, point.distance(n.p, point({{x: 1.0, y: 1.0}})) AS d \
                 ORDER BY d, id LIMIT {k}"
            ),
            Reads::Scan,
        );
    }
}

/// The statement every edit test compares.
const NEAREST_TO_CENTRE: &str = "MATCH (n:LABEL) RETURN n.i AS id, \
    point.distance(n.p, point({x: 20.0, y: 20.0})) AS d ORDER BY d, id LIMIT 12";

fn edit_both(c: &mut relate::Connection, template: &str) {
    let (a, b) = pair(template);
    run(c, &a);
    run(c, &b);
}

#[test]
fn edits_keep_the_walk_served_and_exact() {
    let mut c = seeded();
    eprintln!("step 1");
    check(&mut c, NEAREST_TO_CENTRE, SERVED);
    // insert near the origin, in range
    eprintln!("step 2");
    edit_both(
        &mut c,
        "CREATE (:LABEL {i: 900001, p: point({x: 20.0, y: 20.0})})",
    );
    eprintln!("step 3");
    check(&mut c, NEAREST_TO_CENTRE, SERVED);
    // insert far outside the extent (clamped to an edge cell)
    eprintln!("step 4");
    edit_both(
        &mut c,
        "CREATE (:LABEL {i: 900002, p: point({x: -1.0e7, y: 1.0e7})})",
    );
    eprintln!("step 5");
    edit_both(
        &mut c,
        "CREATE (:LABEL {i: 900003, p: point({x: 19.5, y: 20.5})})",
    );
    eprintln!("step 6");
    check(&mut c, NEAREST_TO_CENTRE, SERVED);
    // move a node (set-prop) next to the origin, and one away from it
    eprintln!("step 7");
    edit_both(
        &mut c,
        "MATCH (n:LABEL {i: 1500}) SET n.p = point({x: 20.1, y: 20.1})",
    );
    eprintln!("step 8");
    edit_both(
        &mut c,
        "MATCH (n:LABEL {i: 100000 + 1}) SET n.p = point({x: 0.0, y: 0.0})",
    );
    eprintln!("step 9");
    check(&mut c, NEAREST_TO_CENTRE, SERVED);
    // delete the current nearest ones
    eprintln!("step 10");
    edit_both(
        &mut c,
        "MATCH (n:LABEL) WHERE n.i IN [900001, 900003, 1500] DETACH DELETE n",
    );
    eprintln!("step 11");
    check(&mut c, NEAREST_TO_CENTRE, SERVED);
    // a query from the clamped corner
    eprintln!("step 12");
    check(
        &mut c,
        "MATCH (n:LABEL) RETURN n.i AS id, point.distance(n.p, point({x: -1.0e7, y: 1.0e7})) AS d \
         ORDER BY d, id LIMIT 3",
        SERVED,
    );
    // making one point unkeyable (a geographic value) declines, still exact
    eprintln!("step 13");
    edit_both(
        &mut c,
        "MATCH (n:LABEL {i: 77}) SET n.p = point({longitude: 1.0, latitude: 2.0})",
    );
    eprintln!("step 14");
    check(&mut c, NEAREST_TO_CENTRE, Reads::Scan);
    // and putting it back serves again
    eprintln!("step 15");
    edit_both(
        &mut c,
        "MATCH (n:LABEL {i: 77}) SET n.p = point({x: 21.0, y: 21.0})",
    );
    eprintln!("step 16");
    check(&mut c, NEAREST_TO_CENTRE, SERVED);
}

#[test]
fn a_growing_dataset_outside_its_extent_rebuilds_and_stays_exact() {
    let mut c = seeded();
    check(&mut c, NEAREST_TO_CENTRE, SERVED);
    // Triple the data far outside the sealed extent: clamped posts pass the
    // rebuild threshold, the next nearest rebuilds the keys for the new extent.
    edit_both(
        &mut c,
        "UNWIND range(1, 2000) AS i CREATE (:LABEL {i: 500000 + i, \
         p: point({x: 1000.0 + toFloat(i % 50), y: -2000.0 + toFloat(i % 37)})})",
    );
    check(&mut c, NEAREST_TO_CENTRE, Reads::Any);
    check(
        &mut c,
        "MATCH (n:LABEL) RETURN n.i AS id, point.distance(n.p, point({x: 1010.0, y: -1990.0})) AS d \
         ORDER BY d, id LIMIT 10",
        Reads::AtMost(1500),
    );
}

#[test]
fn an_explicit_transaction_sees_its_own_writes() {
    let mut c = seeded();
    // The view is not the committed base inside a write scratch: the arm
    // declines and the scan reads the transaction's own writes.
    c.begin().expect("begin");
    run(
        &mut c,
        "CREATE (:Near {i: 777001, p: point({x: 20.0, y: 20.0})})",
    );
    let t = NEAREST_TO_CENTRE.replace("LABEL", "Near");
    let got = run(&mut c, &t);
    assert_eq!(got.rows[0][0], Value::Int(777001));
    c.rollback().expect("rollback");
}

/// A tiny deterministic generator, so the randomized rounds replay.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 11
    }

    fn unit(&mut self) -> f64 {
        self.next() as f64 / (1u64 << 53) as f64
    }

    /// A coordinate mostly inside the loaded 0..100 box, sometimes far out.
    fn coord(&mut self) -> f64 {
        match self.next() % 10 {
            0 => (self.unit() - 0.5) * 2.0e6,
            1 => (self.unit() * 2.0 - 0.5) * 100.0,
            _ => (self.unit() * 1000.0).round() / 10.0,
        }
    }
}

#[test]
fn random_origins_and_edits_match_the_scan() {
    let mut c = seeded();
    let mut rng = Lcg(0x3564_7150);
    let mut next_i = 800_000;
    for round in 0..60 {
        match rng.next() % 4 {
            0 => {
                next_i += 1;
                let (x, y) = (rng.coord(), rng.coord());
                edit_both(
                    &mut c,
                    &format!("CREATE (:LABEL {{i: {next_i}, p: point({{x: {x:?}, y: {y:?}}})}})"),
                );
            }
            1 => {
                let i = 1 + (rng.next() % LATTICE as u64);
                let (x, y) = (rng.coord(), rng.coord());
                edit_both(
                    &mut c,
                    &format!("MATCH (n:LABEL {{i: {i}}}) SET n.p = point({{x: {x:?}, y: {y:?}}})"),
                );
            }
            2 => {
                let i = 1 + (rng.next() % LATTICE as u64);
                edit_both(
                    &mut c,
                    &format!("MATCH (n:LABEL {{i: {i}}}) DETACH DELETE n"),
                );
            }
            _ => {}
        }
        let (x, y) = (rng.coord(), rng.coord());
        let k = [1, 2, 5, 10, 50][(rng.next() % 5) as usize];
        let tail = if rng.next().is_multiple_of(2) {
            ", id"
        } else {
            ""
        };
        let skip = if rng.next().is_multiple_of(4) {
            "SKIP 3 "
        } else {
            ""
        };
        let filter = if rng.next().is_multiple_of(3) {
            "WHERE n.i < 1500 "
        } else {
            ""
        };
        let q = format!(
            "MATCH (n:LABEL) {filter}RETURN n.i AS id, point.distance(n.p, point({{x: {x:?}, y: {y:?}}})) \
             AS d ORDER BY d{tail} {skip}LIMIT {k}"
        );
        let (indexed, plain) = pair(&q);
        let got = run(&mut c, &indexed);
        let want = run(&mut c, &plain);
        assert_eq!(got.rows, want.rows, "round {round}: {q}");
    }
}
