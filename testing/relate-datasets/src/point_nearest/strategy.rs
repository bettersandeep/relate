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
    /// The batched, parallel top-k distance pass narrowing the scan's
    /// candidates ahead of the unchanged window (T30). It is engine
    /// behavior, always on in this build: the strategy names what the report
    /// is measured as, and decides how a plan is judged served.
    ParTopk,
}

impl Strategy {
    pub fn name(self) -> &'static str {
        match self {
            Strategy::Scan => "scan",
            Strategy::ParTopk => "par-topk",
        }
    }

    /// Whether the profiled plan shows this strategy answered the query.
    /// The scan strategy never serves a query by definition. The par-topk
    /// pass reads every candidate's point and then the narrowed stream's
    /// nodes on the walker, so a served plan reads more than the `size`
    /// nodes a plain scan reads.
    pub fn served(self, plan: &PlanFacts, size: u64) -> bool {
        match self {
            Strategy::Scan => false,
            Strategy::ParTopk => plan.node_reads > size,
        }
    }
}
