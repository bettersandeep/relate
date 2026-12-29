//! Open-time resolved configuration knobs and birth-state bundle for `Shared`.

use std::sync::Arc;
use std::time::Duration;

use crate::{token_budget, DurabilityMode};

/// The knobs resolved once at open and never mutated afterwards: the
/// open mode, the durability mode, the memory limit, the bulk-write
/// batching thresholds (ADR-0209), and the peak-token admission budget.
/// One named cluster, so the open path states each knob once and a reader
/// finds them together instead of loose across `Shared`.
pub(crate) struct OpenResolved {
    /// The open mode this handle was *opened* with (ADR-0136, ADR-0137,
    /// ADR-0440). Fixed for life: it names what the handle may ever become,
    /// not what it is right now. [`crate::Shared::writable`] is the live,
    /// mutable fact — `mode` stays [`crate::OpenMode::Follow`] across a later
    /// `promote`/`demote` cycle, because only a `Follow`-opened handle is
    /// allowed to promote, and a `ReadOnly` or `Ephemeral` one never is.
    pub(crate) mode: crate::OpenMode,
    pub(crate) durability_mode: DurabilityMode,
    /// 0 = unlimited (ADR-0042).
    pub(crate) logical_graph_size_limit: u64,
    /// The largest explicit traversal hop bound a statement may ask for
    /// (LABS-610, ADR-0466), resolved once at open like every knob here.
    pub(crate) max_traversal_depth: u32,
    /// Opt-in safe mode (LABS-680, ADR-0477), fixed for the life of the
    /// handle. The shape rules read it at admission; tightening the unset
    /// limit defaults is deferred to the PR-B follow-up.
    pub(crate) safe_mode: bool,
    /// ADR-0703's resolved vortex-store opt-in, carried so the follower's
    /// reload — which builds a fresh graph — re-attaches the store instead
    /// of silently dropping it while the banner still claims it. The
    /// feature fork lives in `open::attach_resolved_store`, the one reader.
    pub(crate) vortex_store: bool,
    pub(crate) preview: relate_core::ResolvedPreview,
    /// Peak-token admission (ADR-0452). On when a positive concurrent
    /// logical-workspace limit was set. Off, reservations do not refuse.
    pub(crate) budget: Arc<token_budget::TokenBudget>,
    /// ADR-0209 bulk-write batching knobs, resolved once at open from
    /// `RELATE_BULK_BATCH_THRESHOLD` / `RELATE_BULK_BATCH_BUDGET`.
    pub(crate) bulk_batch_threshold: u64,
    pub(crate) bulk_batch_budget: u64,
    /// The per-commit WAL payload cap (ADR-0650), resolved once at open —
    /// the value the commit pipeline's encode and the explicit
    /// transaction's tally check read, and the one the opened `Wal` itself
    /// carries for the storage layer (both set from the same resolution;
    /// never mutated after).
    pub(crate) wal_payload_limit: u64,
    /// The checkpoint timer period this handle was opened with (ADR-0041).
    /// Resolved once, like every other field here, so `promote` (ADR-0440)
    /// can start the same timer a bootstrap writable open would have
    /// started, instead of re-reading the environment.
    pub(crate) checkpoint_interval: Duration,
    /// Gap recovery for a follower (ADR-0441). Fixed for the life of the
    /// handle, like the open mode.
    pub(crate) follow_gap: crate::FollowGapPolicy,
    /// The load thread count (ADR-0664), resolved once at open; a follower's
    /// gap reload loads on the same cap.
    pub(crate) load_threads: relate_core::LoadThreads,
    /// Whether `relate.yaml` enables MCP live store-info exposure
    /// (`mcp.store_info`, ADR-1078), resolved once at open.
    pub(crate) mcp_store_info: bool,
}

/// The resolved open-time values `Shared` cannot derive from the loaded
/// graph/WAL pair. Resolution (env, VFS capability, timer policy) stays in
/// the open path; the type owns how those values become its initial state.
pub(crate) struct SharedOpenState {
    /// The resolved open-time knob cluster, built once by the open path —
    /// the knob vocabulary is stated there, not re-spelled here.
    pub(crate) resolved: OpenResolved,
    pub(crate) ontology: Option<String>,
    pub(crate) commit_timing: bool,
    /// The peak transient bytes the open's load charged.
    pub(crate) open_peak_transient_bytes: u64,
    /// The store's commit gate, built over the store the open loaded —
    /// before an ephemeral open releases it (ADR-0837).
    pub(crate) commit_gate: crate::commit::CommitGate,
}
