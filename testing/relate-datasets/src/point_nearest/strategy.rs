//! The nearest-strategy seam. Each experiment option plugs in here: it may
//! prepare the loaded store (build a structure) and says whether a
//! profiled plan was served by it. The harness never changes per option.

use clap::ValueEnum;

use super::report::PlanFacts;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    /// Today's behavior: the label scan with the bounded top-k window.
    Scan,
    /// Best-first R*-tree nearest walk over the POINT index (REL8-3564, T40).
    Rtree,
}

impl Strategy {
    pub fn name(self) -> &'static str {
        match self {
            Strategy::Scan => "scan",
            Strategy::Rtree => "rtree",
        }
    }

    /// Whether the profiled plan shows this strategy answered the query.
    /// The scan strategy never serves a query by definition; the R-tree walk
    /// serves one when the plan read far fewer nodes than the label holds.
    pub fn served(self, plan: &PlanFacts, label_size: u64) -> bool {
        match self {
            Strategy::Scan => false,
            Strategy::Rtree => plan.node_reads.saturating_mul(4) < label_size,
        }
    }
}
