//! The JSON report schema of `point-nearest-loadtest`.

use serde::{Deserialize, Serialize};

use super::queries::Expect;
use super::strategy::Strategy;

pub const SCHEMA: &str = "point-nearest-loadtest/1";

/// Host load at one instant, from `uptime`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadStamp {
    pub unix_ms: u128,
    /// The raw `uptime` line (empty when the command is unavailable).
    pub uptime: String,
    pub load_1m: Option<f64>,
    pub load_5m: Option<f64>,
    pub load_15m: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostInfo {
    /// `RELATE_HOST_CLASS` when set (a CI runner label), else `unspecified`.
    pub class: String,
    pub hardware: String,
    pub cpus: usize,
    pub os: String,
    pub arch: String,
}

/// What PROFILE showed for one query.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlanFacts {
    /// Plan operators, pre-order.
    pub operators: Vec<String>,
    /// The first rung a `MATCH` operator recorded, if any.
    pub rung: Option<String>,
    pub node_reads: u64,
    pub db_hits: u64,
    pub rows: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OracleOutcome {
    pub ok: bool,
    pub reference_ms: f64,
    /// The first difference, when not `ok`.
    pub mismatch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryReport {
    pub name: String,
    pub group: String,
    pub k: u32,
    pub expect: Expect,
    pub cypher: String,
    pub iterations: usize,
    pub min_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub rows: usize,
    pub plan: PlanFacts,
    /// The strategy answered this query (PROFILE evidence).
    pub served: bool,
    pub oracle: OracleOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetReport {
    pub name: String,
    pub srid: i32,
    pub distribution: String,
    pub size: u64,
    pub load_ms: f64,
    pub point_index: bool,
    /// Wall time of `CREATE POINT INDEX` over the loaded data.
    pub index_build_ms: Option<f64>,
    /// Engine logical bytes the index added (`Database::memory_usage`).
    pub index_logical_bytes: Option<u64>,
    pub index_bytes_per_point: Option<f64>,
    pub logical_bytes_total: u64,
    pub rss_after_load: Option<u64>,
    pub rss_after_index: Option<u64>,
    /// Process high-water RSS after this dataset's queries; it is
    /// cumulative across datasets of one process.
    pub peak_rss_bytes: Option<u64>,
    pub load_stamp: LoadStamp,
    pub queries: Vec<QueryReport>,
    /// Per-statement cost of edits after the seal, and the nearest query
    /// re-checked afterwards.
    pub edits: Option<EditReport>,
}

/// What timed edits cost, and whether the nearest query still serves and
/// still equals the scan afterwards.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditReport {
    /// Statements of each kind.
    pub ops: usize,
    pub insert_us: f64,
    pub set_prop_us: f64,
    pub delete_us: f64,
    /// The inserts' coordinates: a tenth lie outside the loaded domain.
    pub served_after: bool,
    pub oracle_ok_after: bool,
    pub node_reads_after: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub schema: String,
    pub strategy: Strategy,
    pub seed: u64,
    pub repro_command: String,
    pub host: HostInfo,
    pub started: LoadStamp,
    pub finished: LoadStamp,
    pub oracle_failures: usize,
    pub declined_violations: usize,
    pub datasets: Vec<DatasetReport>,
}
