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
}

impl Strategy {
    pub fn name(self) -> &'static str {
        match self {
            Strategy::Scan => "scan",
        }
    }

    /// Whether the profiled plan shows this strategy answered the query.
    /// The scan strategy never serves a query by definition.
    pub fn served(self, _plan: &PlanFacts) -> bool {
        match self {
            Strategy::Scan => false,
        }
    }
}
