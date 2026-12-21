//! Edit-then-query probe (REL8-3564, T40): what an edit costs a nearest
//! strategy. After each edit phase the core nearest query runs once cold
//! (it pays any drain or refresh), then a few steady runs, each compared
//! to the full-scan reference.

use std::collections::BTreeMap;
use std::time::Instant;

use relate::{Connection, Value};
use relate_core::PointValue;

use super::generate::{DatasetSpec, Origins, Srid};
use super::queries::{matrix, QuerySpec};
use super::report::EditProbe;
use super::run::{diff_rows, exec, ms};
use super::strategy::Strategy;

/// Steady-state runs after the cold one.
const STEADY_RUNS: usize = 5;

struct Phase {
    name: &'static str,
    /// Statements run (timed together) before the query.
    edits: Vec<(String, BTreeMap<String, Value>)>,
}

fn pt(x: f64, y: f64) -> Value {
    Value::point(PointValue {
        srid: Srid::Cartesian2d.code(),
        x,
        y,
        z: None,
    })
}

fn phases(spec: &DatasetSpec) -> Vec<Phase> {
    let o = Origins::of(spec).dense;
    let n = spec.size as i64;
    let none = BTreeMap::new;
    let move_to = |i: i64, dx: f64| {
        (
            "MATCH (p:Place) WHERE p.i = $i SET p.p = $p".to_string(),
            BTreeMap::from([
                ("i".to_string(), Value::Int(i)),
                ("p".to_string(), pt(o.x + dx, o.y + 0.25)),
            ]),
        )
    };
    let bulk = |count: i64, name: &'static str| {
        let step = (n / count).max(1);
        Phase {
            name,
            edits: vec![(
                "UNWIND range(0, $c - 1) AS j MATCH (p:Place) WHERE p.i = j * $step \
                 SET p.p = point({x: $x + toFloat(j), y: $y + toFloat(j % 7)})"
                    .to_string(),
                BTreeMap::from([
                    ("c".to_string(), Value::Int(count)),
                    ("step".to_string(), Value::Int(step)),
                    ("x".to_string(), Value::Float(o.x)),
                    ("y".to_string(), Value::Float(o.y)),
                ]),
            )],
        }
    };
    vec![
        Phase {
            name: "baseline",
            edits: vec![],
        },
        Phase {
            name: "unrelated-write",
            edits: vec![("CREATE (:Other {n: 1})".to_string(), none())],
        },
        Phase {
            name: "move-1",
            edits: vec![move_to(n / 2, 0.5)],
        },
        bulk(100, "move-100"),
        Phase {
            name: "create-1",
            edits: vec![(
                "CREATE (:Place {i: $i, p: $p})".to_string(),
                BTreeMap::from([
                    ("i".to_string(), Value::Int(n + 1)),
                    ("p".to_string(), pt(o.x + 0.125, o.y)),
                ]),
            )],
        },
        Phase {
            name: "delete-1",
            edits: vec![(
                "MATCH (p:Place) WHERE p.i = $i DETACH DELETE p".to_string(),
                BTreeMap::from([("i".to_string(), Value::Int(n + 1))]),
            )],
        },
        bulk((n / 100).max(1), "move-1pct"),
        // Delete the nodes the previous phase moved next to the origin: dead
        // leaves exactly where the walk looks.
        Phase {
            name: "delete-1pct-nearest",
            edits: vec![(
                "UNWIND range(0, $c - 1) AS j MATCH (p:Place) WHERE p.i = j * $step \
                 DETACH DELETE p"
                    .to_string(),
                BTreeMap::from([
                    ("c".to_string(), Value::Int((n / 100).max(1))),
                    (
                        "step".to_string(),
                        Value::Int((n / (n / 100).max(1)).max(1)),
                    ),
                ]),
            )],
        },
    ]
}

fn core_query(spec: &DatasetSpec) -> Option<QuerySpec> {
    matrix(spec, &[10], Some("core/k10/literal/dense"))
        .into_iter()
        .next()
}

pub(super) fn probe(
    conn: &mut Connection,
    spec: &DatasetSpec,
    strategy: Strategy,
) -> Result<Vec<EditProbe>, String> {
    if spec.srid != Srid::Cartesian2d {
        return Ok(Vec::new());
    }
    let q = core_query(spec).ok_or("edit probe: core query missing")?;
    let none = BTreeMap::new();
    exec(
        conn,
        "CREATE RANGE INDEX place_i FOR (p:Place) ON (p.i)",
        &none,
    )?;
    let mut out = Vec::new();
    for phase in phases(spec) {
        let t = Instant::now();
        for (cypher, params) in &phase.edits {
            exec(conn, cypher, params)?;
        }
        let edit_ms = ms(t.elapsed().as_nanos() as u64);
        let t = Instant::now();
        let first = exec(conn, &q.text, &q.params)?;
        let first_ms = ms(t.elapsed().as_nanos() as u64);
        let reference = exec(conn, &q.reference, &q.params)?;
        let mut mismatch = diff_rows(&first.rows, &reference.rows);
        let mut steady = Vec::new();
        for _ in 0..STEADY_RUNS {
            let t = Instant::now();
            let r = exec(conn, &q.text, &q.params)?;
            steady.push(ms(t.elapsed().as_nanos() as u64));
            mismatch = mismatch.or_else(|| diff_rows(&r.rows, &reference.rows));
        }
        steady.sort_by(f64::total_cmp);
        let profiled = exec(conn, &format!("PROFILE {}", q.text), &q.params)?;
        let plan = super::run::plan_facts(&profiled);
        let served = strategy.served(&plan, spec.size);
        eprintln!(
            "  edit/{:<16} edit {:>9.3} ms  first {:>9.3} ms  steady p50 {:>9.3} ms  reads {:>8}  served {}  oracle {}",
            phase.name,
            edit_ms,
            first_ms,
            steady[steady.len() / 2],
            plan.node_reads,
            served,
            if mismatch.is_none() { "ok" } else { "MISMATCH" }
        );
        out.push(EditProbe {
            phase: phase.name.to_string(),
            edit_ms,
            first_query_ms: first_ms,
            steady_p50_ms: steady[steady.len() / 2],
            node_reads: plan.node_reads,
            served,
            oracle_ok: mismatch.is_none(),
            mismatch,
        });
    }
    Ok(out)
}
