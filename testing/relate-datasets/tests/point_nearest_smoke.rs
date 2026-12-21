//! Whole-matrix smoke for `point-nearest-loadtest` at 10k points, k = 10:
//! every query runs, the oracle compares each answer with the full-scan
//! reference, and the report lands where the caller asked.

use relate_datasets::point_nearest::generate::{Distribution, Srid};
use relate_datasets::point_nearest::report::{Report, SCHEMA};
use relate_datasets::point_nearest::{run, RunConfig};

fn quick(sizes: Vec<u64>) -> RunConfig {
    let mut cfg = RunConfig::new(sizes);
    cfg.ks = vec![10];
    cfg.min_time_ms = 0;
    cfg.min_iters = 1;
    cfg.max_iters = 1;
    cfg.warmup = 0;
    cfg
}

#[test]
fn the_whole_2d_matrix_passes_the_oracle_at_10k() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = quick(vec![10_000]);
    cfg.out = Some(dir.path().join("report.json"));
    let report = run(&cfg).expect("oracle passes on every query");
    assert_eq!(report.oracle_failures, 0);
    assert_eq!(report.datasets.len(), 3, "uniform, metro, ties");
    for d in &report.datasets {
        // 6 core (k=10) + 5 filter + 4 perturb + 3 decline.
        assert_eq!(d.queries.len(), 18, "{}", d.name);
        assert!(d.index_build_ms.is_some() && d.index_bytes_per_point.is_some());
        assert!(d.queries.iter().all(|q| q.rows > 0 && q.oracle.ok));
        assert!(d.queries.iter().all(|q| !q.plan.operators.is_empty()));
    }
    let written: Report =
        serde_json::from_str(&std::fs::read_to_string(cfg.out.unwrap()).unwrap()).unwrap();
    assert_eq!(written.schema, SCHEMA);
    assert!(written.started.unix_ms <= written.finished.unix_ms);
}

#[test]
fn every_srid_runs_the_matrix_on_a_small_store() {
    let mut cfg = quick(vec![1_000]);
    cfg.srids = vec![Srid::Cartesian3d, Srid::Wgs84, Srid::Wgs84Height];
    cfg.distributions = vec![Distribution::Metro, Distribution::Ties];
    let report = run(&cfg).expect("oracle passes for every SRID");
    assert_eq!(report.datasets.len(), 6);
}

#[test]
fn a_report_under_baselines_is_refused() {
    let mut cfg = quick(vec![100]);
    cfg.out = Some("baselines/point-nearest.json".into());
    assert!(run(&cfg).unwrap_err().contains("baselines"));
}
