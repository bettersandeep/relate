//! The nearest-strategy seam. Each experiment option plugs in here: it may
//! prepare the loaded store (build a structure) and says whether a
//! profiled plan was served by it. The harness never changes per option.

use clap::ValueEnum;

use super::report::PlanFacts;

/// The env switch the engine reads once: `off` stands the Hilbert nearest
/// source down (no keys built, no arm), leaving today's scan path.
pub const NEAREST_SWITCH_ENV: &str = "RELATE_POINT_NEAREST";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    /// Today's behavior: the label scan with the bounded top-k window.
    Scan,
    /// Hilbert-curve keys beside the R-tree; best-first nearest walk
    /// plugged into the ordered start-source arm (T50).
    Hilbert,
}

impl Strategy {
    pub fn name(self) -> &'static str {
        match self {
            Strategy::Scan => "scan",
            Strategy::Hilbert => "hilbert",
        }
    }

    /// Set the process up for this strategy; call before the first store
    /// opens (the engine reads its switch once).
    pub fn configure(self) {
        match self {
            Strategy::Scan => std::env::set_var(NEAREST_SWITCH_ENV, "off"),
            Strategy::Hilbert => std::env::remove_var(NEAREST_SWITCH_ENV),
        }
    }

    /// Whether the profiled plan shows this strategy answered the query,
    /// over a label of `size` nodes. The scan strategy never serves a
    /// query by definition; the Hilbert source serves when the plan read
    /// markedly fewer nodes than the label holds (a scan reads them all).
    pub fn served(self, plan: &PlanFacts, size: u64) -> bool {
        match self {
            Strategy::Scan => false,
            Strategy::Hilbert => plan.node_reads.saturating_mul(10) < size.saturating_mul(9),
        }
    }
}
