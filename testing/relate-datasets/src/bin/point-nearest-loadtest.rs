use std::path::PathBuf;

use clap::Parser;
use relate_datasets::point_nearest::generate::{Distribution, Srid};
use relate_datasets::point_nearest::queries::DEFAULT_KS;
use relate_datasets::point_nearest::strategy::Strategy;
use relate_datasets::point_nearest::{run, RunConfig};

/// `10k`, `1m`, `10m` (decimal multiples) or a plain integer.
fn parse_size(raw: &str) -> Result<u64, String> {
    let lower = raw.to_ascii_lowercase();
    let (digits, mult) = match lower.strip_suffix('k') {
        Some(d) => (d, 1_000),
        None => match lower.strip_suffix('m') {
            Some(d) => (d, 1_000_000),
            None => (lower.as_str(), 1),
        },
    };
    let n: u64 = digits.parse().map_err(|_| format!("bad size {raw:?}"))?;
    n.checked_mul(mult)
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("bad size {raw:?}"))
}

fn parse_distribution(raw: &str) -> Result<Distribution, String> {
    Distribution::from_name(raw).ok_or_else(|| format!("expected uniform, metro or ties: {raw:?}"))
}

fn parse_srid(raw: &str) -> Result<Srid, String> {
    raw.parse()
        .ok()
        .and_then(Srid::from_code)
        .ok_or_else(|| format!("expected 7203, 9157, 4326 or 4979: {raw:?}"))
}

#[derive(Parser, Debug)]
#[command(
    name = "point-nearest-loadtest",
    about = "Compare exact-nearest strategies on the POINT index: ORDER BY point.distance(...) LIMIT k, \
             checked against the full-scan plan row for row"
)]
struct Args {
    /// Dataset sizes (`10k`, `1m`, `10m` or an integer), comma-separated.
    #[arg(long, env = "POINT_NEAREST_SIZES", value_delimiter = ',', value_parser = parse_size, default_value = "10k")]
    sizes: Vec<u64>,
    /// Point distributions: uniform, metro (90% in a small box), ties
    /// (grid-snapped duplicates).
    #[arg(long, env = "POINT_NEAREST_DISTRIBUTIONS", value_delimiter = ',', value_parser = parse_distribution, default_value = "uniform,metro,ties")]
    distributions: Vec<Distribution>,
    /// Point SRIDs: 7203 (Cartesian 2D), 9157 (Cartesian 3D), 4326 (WGS-84),
    /// 4979 (WGS-84 3D). The first experiment slice is 7203 only.
    #[arg(long, env = "POINT_NEAREST_SRIDS", value_delimiter = ',', value_parser = parse_srid, default_value = "7203")]
    srids: Vec<Srid>,
    /// Nearest strategy under test.
    #[arg(
        long,
        env = "POINT_NEAREST_STRATEGY",
        value_enum,
        default_value = "scan"
    )]
    strategy: Strategy,
    /// The LIMIT values of the core matrix, comma-separated.
    #[arg(long, env = "POINT_NEAREST_KS", value_delimiter = ',', default_values_t = DEFAULT_KS)]
    k: Vec<u32>,
    /// Generator seed; the same seed gives the same points.
    #[arg(long, env = "POINT_NEAREST_SEED", default_value_t = 0x3564)]
    seed: u64,
    /// Keep only queries whose name contains this text (e.g. `core/k10/`).
    #[arg(long)]
    only: Option<String>,
    /// After the matrix, run the edit-then-query probe (Cartesian 2D only):
    /// moves, a create, a delete and a 1% bulk move, each followed by the
    /// core nearest query checked against the scan reference.
    #[arg(long)]
    edits: bool,
    /// Skip CREATE POINT INDEX (measure the unindexed store).
    #[arg(long)]
    no_point_index: bool,
    /// Keep timing a query until this many milliseconds have passed (and
    /// `--min-iters` runs are done).
    #[arg(long, env = "POINT_NEAREST_MIN_TIME_MS", default_value_t = 1000)]
    min_time_ms: u64,
    /// Fewest timed runs per query.
    #[arg(long, default_value_t = 3)]
    min_iters: usize,
    /// Most timed runs per query.
    #[arg(long, default_value_t = 200)]
    max_iters: usize,
    /// Untimed runs before timing.
    #[arg(long, default_value_t = 1)]
    warmup: usize,
    /// Report JSON path. Refuses any path under a `baselines` directory.
    #[arg(
        long,
        env = "POINT_NEAREST_OUT",
        default_value = "target/point-nearest-loadtest.json"
    )]
    out: PathBuf,
}

fn main() {
    let args = Args::parse();
    let mut cfg = RunConfig::new(args.sizes);
    cfg.distributions = args.distributions;
    cfg.srids = args.srids;
    cfg.strategy = args.strategy;
    cfg.ks = args.k;
    cfg.seed = args.seed;
    cfg.only = args.only;
    cfg.edits = args.edits;
    cfg.point_index = !args.no_point_index;
    cfg.min_time_ms = args.min_time_ms;
    cfg.min_iters = args.min_iters.max(1);
    cfg.max_iters = args.max_iters.max(cfg.min_iters);
    cfg.warmup = args.warmup;
    cfg.out = Some(args.out);
    cfg.repro_command = relate_datasets::report::repro_command();
    if let Err(err) = run(&cfg) {
        eprintln!("{err}");
        std::process::exit(1);
    }
}
