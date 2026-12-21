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

/// One edit phase of the edit-then-query probe (T40).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditProbe {
    pub phase: String,
    pub edit_ms: f64,
    /// The first nearest query after the edit (pays any drain/refresh).
    pub first_query_ms: f64,
    pub steady_p50_ms: f64,
    pub node_reads: u64,
    pub served: bool,
    pub oracle_ok: bool,
    pub mismatch: Option<String>,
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
    /// Edit-then-query phases; empty unless `--edits` ran them.
    #[serde(default)]
    pub edit_probes: Vec<EditProbe>,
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
