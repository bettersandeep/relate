//! `point-nearest-loadtest` (REL8-3564): the shared harness for comparing
//! exact-nearest strategies on the POINT index. Seeded generators
//! ([`generate`]), the query matrix ([`queries`]), the strategy seam
//! ([`strategy`]), and the runner with its full-scan oracle ([`run`]).
//! Reports go to a file the caller names (default under `target/`), never
//! to `baselines/`.

mod edits;
pub mod generate;
pub mod queries;
pub mod report;
mod run;
pub mod strategy;

pub use run::{run, RunConfig};

use std::time::{SystemTime, UNIX_EPOCH};

use report::{HostInfo, LoadStamp};

/// Env var naming the host class recorded in the report.
pub const HOST_CLASS_ENV: &str = "RELATE_HOST_CLASS";

/// Parse `uptime`'s load averages (`load average: 0.5, 0.6, 0.7` or
/// `load averages: 5.98 6.17 6.76`).
fn parse_loads(line: &str) -> [Option<f64>; 3] {
    let mut out = [None; 3];
    if let Some((_, tail)) = line.split_once("load average") {
        let tail = tail.trim_start_matches('s').trim_start_matches(':');
        let vals: Vec<f64> = tail
            .split([' ', ','])
            .filter(|t| !t.is_empty())
            .filter_map(|t| t.parse().ok())
            .collect();
        for (slot, v) in out.iter_mut().zip(vals) {
            *slot = Some(v);
        }
    }
    out
}

/// One load stamp of the host, now.
pub fn load_stamp() -> LoadStamp {
    let uptime = std::process::Command::new("uptime")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let [load_1m, load_5m, load_15m] = parse_loads(&uptime);
    LoadStamp {
        unix_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis()),
        uptime,
        load_1m,
        load_5m,
        load_15m,
    }
}

pub fn host_info() -> HostInfo {
    HostInfo {
        class: std::env::var(HOST_CLASS_ENV)
            .ok()
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| "unspecified".into()),
        hardware: crate::harness::hardware_note(),
        cpus: std::thread::available_parallelism().map_or(1, |n| n.get()),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
    }
}

#[cfg(test)]
mod tests;
