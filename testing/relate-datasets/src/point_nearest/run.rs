//! Load, index, measure, and oracle-check each dataset.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use relate::{Connection, Database, PlanNode, QueryResult, Value};
use relate_core::PointValue;
use relate_test_support::sampling::{process_peak_rss_bytes, process_rss_bytes};

use super::generate::{DatasetSpec, Distribution, Srid};
use super::queries::{matrix, Expect, QuerySpec, DEFAULT_KS};
use super::report::*;
use super::strategy::Strategy;
use crate::report::{LatencyNs, Rank};

/// Rows per `UNWIND $rows` load statement.
const LOAD_BATCH: usize = 10_000;
/// Hub nodes the `:NEAR` pattern targets; every 100th place links to one.
const HUBS: i64 = 100;
const NEAR_EVERY: u64 = 100;

#[derive(Debug, Clone)]
pub struct RunConfig {
    pub sizes: Vec<u64>,
    pub distributions: Vec<Distribution>,
    pub srids: Vec<Srid>,
    pub ks: Vec<u32>,
    pub strategy: Strategy,
    pub seed: u64,
    /// Create the POINT index (the default; `false` = no index at all).
    pub point_index: bool,
    pub min_time_ms: u64,
    pub min_iters: usize,
    pub max_iters: usize,
    pub warmup: usize,
    /// Keep only queries whose name contains this.
    pub only: Option<String>,
    /// Edits of each kind to time after the queries (0 = none).
    pub edits: usize,
    pub out: Option<PathBuf>,
    pub repro_command: String,
}

impl RunConfig {
    pub fn new(sizes: Vec<u64>) -> RunConfig {
        RunConfig {
            sizes,
            distributions: Distribution::ALL.to_vec(),
            srids: vec![Srid::Cartesian2d],
            ks: DEFAULT_KS.to_vec(),
            strategy: Strategy::Scan,
            seed: 0x3564,
            point_index: true,
            min_time_ms: 1000,
            min_iters: 3,
            max_iters: 200,
            warmup: 1,
            only: None,
            edits: 200,
            out: None,
            repro_command: String::new(),
        }
    }
}

fn ms(ns: u64) -> f64 {
    ns as f64 / 1_000_000.0
}

fn exec(
    conn: &mut Connection,
    cypher: &str,
    params: &BTreeMap<String, Value>,
) -> Result<QueryResult, String> {
    conn.query_with_params(cypher, params.clone())
        .map_err(|e| format!("{cypher}: {e}"))
}

/// Load `spec`'s points as `(:Place {i, p})`, plus the `:Hub` targets of the
/// `:NEAR` pattern shape.
fn load(conn: &mut Connection, spec: &DatasetSpec) -> Result<(), String> {
    let none = BTreeMap::new();
    exec(conn, "CREATE RANGE INDEX hub_h FOR (h:Hub) ON (h.h)", &none)?;
    exec(
        conn,
        &format!("UNWIND range(0, {}) AS h CREATE (:Hub {{h: h}})", HUBS - 1),
        &none,
    )?;
    let cypher = "UNWIND $rows AS r CREATE (p:Place {i: r.i, p: r.p}) \
                  WITH p, r WHERE r.h >= 0 MATCH (q:Hub {h: r.h}) CREATE (p)-[:NEAR]->(q)";
    let mut rows = Vec::with_capacity(LOAD_BATCH);
    let mut flush = |rows: &mut Vec<Value>| -> Result<(), String> {
        if rows.is_empty() {
            return Ok(());
        }
        let params =
            BTreeMap::from([("rows".to_string(), Value::List(std::mem::take(rows).into()))]);
        exec(conn, cypher, &params).map(|_| ())
    };
    for (i, pt) in spec.points().enumerate() {
        let i = i as u64;
        let hub = if i.is_multiple_of(NEAR_EVERY) {
            ((i / NEAR_EVERY) as i64) % HUBS
        } else {
            -1
        };
        rows.push(Value::map(BTreeMap::from([
            ("i".to_string(), Value::Int(i as i64)),
            (
                "p".to_string(),
                Value::point(PointValue {
                    srid: spec.srid.code(),
                    x: pt.x,
                    y: pt.y,
                    z: pt.z,
                }),
            ),
            ("h".to_string(), Value::Int(hub)),
        ])));
        if rows.len() == LOAD_BATCH {
            flush(&mut rows)?;
        }
    }
    flush(&mut rows)
}

fn flatten(node: &PlanNode, out: &mut Vec<String>, facts: &mut PlanFacts) {
    out.push(node.operator.clone());
    if let Some(m) = node.metrics.as_ref() {
        facts.node_reads += m.reads.node_reads;
        facts.db_hits += m.db_hits;
        if facts.rung.is_none() {
            facts.rung = m.kernel.map(|r| format!("{r:?}"));
        }
    }
    for c in &node.children {
        flatten(c, out, facts);
    }
}

fn plan_facts(profiled: &QueryResult) -> PlanFacts {
    let mut facts = PlanFacts {
        rows: profiled.rows.len() as u64,
        ..PlanFacts::default()
    };
    let mut ops = Vec::new();
    if let Some(root) = profiled.plan_root() {
        flatten(root, &mut ops, &mut facts);
    }
    facts.operators = ops;
    facts
}

/// The first difference between the measured rows and the reference rows.
fn diff_rows(got: &[Vec<Value>], want: &[Vec<Value>]) -> Option<String> {
    if got.len() != want.len() {
        return Some(format!(
            "row count {} != reference {}",
            got.len(),
            want.len()
        ));
    }
    got.iter()
        .zip(want)
        .enumerate()
        .find_map(|(i, (g, w))| (g != w).then(|| format!("row {i}: {g:?} != reference {w:?}")))
}

struct Timing {
    samples: Vec<u64>,
    rows: Vec<Vec<Value>>,
}

fn time_query(conn: &mut Connection, q: &QuerySpec, cfg: &RunConfig) -> Result<Timing, String> {
    for _ in 0..cfg.warmup {
        exec(conn, &q.text, &q.params)?;
    }
    let mut samples = Vec::new();
    let mut rows = Vec::new();
    let begin = Instant::now();
    loop {
        let t = Instant::now();
        let r = exec(conn, &q.text, &q.params)?;
        samples.push(t.elapsed().as_nanos() as u64);
        if rows.is_empty() {
            rows = r.rows;
        }
        let enough_time = begin.elapsed().as_millis() as u64 >= cfg.min_time_ms;
        if samples.len() >= cfg.max_iters || (samples.len() >= cfg.min_iters && enough_time) {
            break;
        }
    }
    Ok(Timing { samples, rows })
}

fn measure(
    conn: &mut Connection,
    q: &QuerySpec,
    cfg: &RunConfig,
    size: u64,
) -> Result<QueryReport, String> {
    let timing = time_query(conn, q, cfg)?;
    let profiled = exec(conn, &format!("PROFILE {}", q.text), &q.params)?;
    let plan = plan_facts(&profiled);
    let t = Instant::now();
    let reference = exec(conn, &q.reference, &q.params)?;
    let reference_ms = ms(t.elapsed().as_nanos() as u64);
    let mut mismatch = diff_rows(&timing.rows, &reference.rows);
    if mismatch.is_none() {
        mismatch = diff_rows(&profiled.rows, &reference.rows).map(|m| format!("PROFILE run: {m}"));
    }
    let lat = LatencyNs::from_samples(&timing.samples, Rank::Canonical)
        .ok_or_else(|| format!("{}: no samples", q.name))?;
    Ok(QueryReport {
        name: q.name.clone(),
        group: q.group.to_string(),
        k: q.k,
        expect: q.expect,
        cypher: q.text.clone(),
        iterations: timing.samples.len(),
        min_ms: ms(lat.min),
        p50_ms: ms(lat.p50),
        p95_ms: ms(lat.p95),
        max_ms: ms(lat.max),
        rows: timing.rows.len(),
        served: cfg.strategy.served(&plan, size),
        plan,
        oracle: OracleOutcome {
            ok: mismatch.is_none(),
            reference_ms,
            mismatch,
        },
    })
}

fn run_dataset(spec: &DatasetSpec, cfg: &RunConfig) -> Result<DatasetReport, String> {
    let db = Database::open(":memory:").map_err(|e| e.to_string())?;
    let mut conn = db.connect().map_err(|e| e.to_string())?;
    let usage = |db: &Database| db.memory_usage().map(|(b, _)| b).map_err(|e| e.to_string());
    let t = Instant::now();
    load(&mut conn, spec)?;
    let load_ms = t.elapsed().as_secs_f64() * 1000.0;
    let rss_after_load = process_rss_bytes();
    let counted = exec(
        &mut conn,
        "MATCH (p:Place) RETURN count(p) AS n",
        &BTreeMap::new(),
    )?;
    if counted.rows.first().and_then(|r| r.first()) != Some(&Value::Int(spec.size as i64)) {
        return Err(format!("{}: loaded count != {}", spec.name(), spec.size));
    }
    let bytes_before = usage(&db)?;
    let (mut index_build_ms, mut index_logical_bytes) = (None, None);
    if cfg.point_index {
        let t = Instant::now();
        exec(
            &mut conn,
            "CREATE POINT INDEX place_p FOR (p:Place) ON (p.p)",
            &BTreeMap::new(),
        )?;
        index_build_ms = Some(t.elapsed().as_secs_f64() * 1000.0);
        index_logical_bytes = Some(usage(&db)?.saturating_sub(bytes_before));
    }
    let rss_after_index = process_rss_bytes();
    let load_stamp = super::load_stamp();
    let mut queries = Vec::new();
    for q in matrix(spec, &cfg.ks, cfg.only.as_deref()) {
        let r = measure(&mut conn, &q, cfg, spec.size)?;
        eprintln!(
            "  {:<34} p50 {:>9.3} ms  p95 {:>9.3} ms  reads {:>9}  oracle {}",
            r.name,
            r.p50_ms,
            r.p95_ms,
            r.plan.node_reads,
            if r.oracle.ok { "ok" } else { "MISMATCH" }
        );
        queries.push(r);
    }
    let edits = if cfg.edits > 0 && cfg.point_index {
        Some(measure_edits(&mut conn, spec, cfg)?)
    } else {
        None
    };
    Ok(DatasetReport {
        name: spec.name(),
        srid: spec.srid.code(),
        distribution: spec.distribution.name().to_string(),
        size: spec.size,
        load_ms,
        point_index: cfg.point_index,
        index_build_ms,
        index_logical_bytes,
        index_bytes_per_point: index_logical_bytes.map(|b| b as f64 / spec.size as f64),
        logical_bytes_total: usage(&db)?,
        rss_after_load,
        rss_after_index,
        peak_rss_bytes: process_peak_rss_bytes(),
        load_stamp,
        queries,
        edits,
    })
}

/// Run every dataset of `cfg`. The report is written (when `cfg.out` is
/// set) even on an oracle or decline-contract failure, which then returns
/// as `Err` after the file is on disk.
pub fn run(cfg: &RunConfig) -> Result<Report, String> {
    if let Some(out) = &cfg.out {
        if out.components().any(|c| c.as_os_str() == "baselines") {
            return Err("refusing to write a report under baselines/ (CI-owned, ADR-0071)".into());
        }
    }
    cfg.strategy.configure();
    let started = super::load_stamp();
    let mut datasets = Vec::new();
    for &srid in &cfg.srids {
        for &distribution in &cfg.distributions {
            for &size in &cfg.sizes {
                let spec = DatasetSpec {
                    srid,
                    distribution,
                    size,
                    seed: cfg.seed,
                };
                eprintln!("dataset {}", spec.name());
                datasets.push(run_dataset(&spec, cfg)?);
            }
        }
    }
    let all = || datasets.iter().flat_map(|d| d.queries.iter());
    let oracle_failures = all().filter(|q| !q.oracle.ok).count();
    let declined_violations = all()
        .filter(|q| q.expect == Expect::Decline && q.served)
        .count();
    let report = Report {
        schema: SCHEMA.into(),
        strategy: cfg.strategy,
        seed: cfg.seed,
        repro_command: cfg.repro_command.clone(),
        host: super::host_info(),
        started,
        finished: super::load_stamp(),
        oracle_failures,
        declined_violations,
        datasets,
    };
    if let Some(out) = &cfg.out {
        crate::report::write_report(out, &report)?;
        println!("wrote {}", out.display());
    }
    if oracle_failures + declined_violations > 0 {
        return Err(format!(
            "{oracle_failures} oracle mismatches, {declined_violations} served queries that must decline"
        ));
    }
    Ok(report)
}

/// A deterministic point near `spec`'s domain: every tenth is far outside it
/// (the clamping path), the rest inside.
fn edit_point(spec: &DatasetSpec, n: u64) -> Value {
    let mix = |salt: u64| {
        let mut z = (n ^ salt).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        z ^= z >> 29;
        z = z.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        (z >> 11) as f64 / (1u64 << 53) as f64
    };
    let d = spec.srid.domain();
    let at = |(lo, hi): (f64, f64), f: f64| {
        if n.is_multiple_of(10) {
            hi + (hi - lo) * (1.0 + f)
        } else {
            lo + (hi - lo) * f
        }
    };
    Value::point(PointValue {
        srid: spec.srid.code(),
        x: at(d.x, mix(1)),
        y: at(d.y, mix(2)),
        z: d.z.map(|r| r.0 + (r.1 - r.0) * mix(3)),
    })
}

fn timed_per_op(
    ops: usize,
    mut each: impl FnMut(usize) -> Result<(), String>,
) -> Result<f64, String> {
    let t = Instant::now();
    for i in 0..ops {
        each(i)?;
    }
    Ok(t.elapsed().as_secs_f64() * 1e6 / ops as f64)
}

/// Time inserts, point updates and deletes after the seal, then re-check
/// the dense-origin nearest query against its scan reference.
fn measure_edits(
    conn: &mut Connection,
    spec: &DatasetSpec,
    cfg: &RunConfig,
) -> Result<EditReport, String> {
    let ops = cfg.edits;
    let none = BTreeMap::new();
    let ids = exec(
        conn,
        &format!(
            "MATCH (p:Place) RETURN id(p) AS id ORDER BY id LIMIT {}",
            3 * ops
        ),
        &none,
    )?;
    let ids: Vec<i64> = ids
        .rows
        .iter()
        .filter_map(|r| match r.first() {
            Some(Value::Int(i)) => Some(*i),
            _ => None,
        })
        .collect();
    if ids.len() < 3 * ops {
        return Err(format!(
            "{}: too few nodes to time {ops} edits",
            spec.name()
        ));
    }
    let bind = |pairs: Vec<(&str, Value)>| {
        pairs
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect::<BTreeMap<_, _>>()
    };
    let insert_us = timed_per_op(ops, |i| {
        let n = spec.size + i as u64;
        let params = bind(vec![
            ("i", Value::Int(n as i64)),
            ("p", edit_point(spec, n)),
        ]);
        exec(conn, "CREATE (:Place {i: $i, p: $p})", &params).map(|_| ())
    })?;
    let set_prop_us = timed_per_op(ops, |i| {
        let params = bind(vec![
            ("id", Value::Int(ids[i])),
            ("p", edit_point(spec, 10_000_000 + i as u64)),
        ]);
        exec(
            conn,
            "MATCH (p:Place) WHERE id(p) = $id SET p.p = $p",
            &params,
        )
        .map(|_| ())
    })?;
    let delete_us = timed_per_op(ops, |i| {
        let params = bind(vec![("id", Value::Int(ids[ops + i]))]);
        exec(
            conn,
            "MATCH (p:Place) WHERE id(p) = $id DETACH DELETE p",
            &params,
        )
        .map(|_| ())
    })?;
    let probe = matrix(spec, &[10], Some("core/k10/literal/dense"))
        .into_iter()
        .next()
        .ok_or("no dense k10 query to re-check after the edits")?;
    let after = measure(conn, &probe, cfg, spec.size)?;
    Ok(EditReport {
        ops,
        insert_us,
        set_prop_us,
        delete_us,
        served_after: after.served,
        oracle_ok_after: after.oracle.ok,
        node_reads_after: after.plan.node_reads,
    })
}
