//! Admission-to-pin plan coherence (ADR-0687): pairs an admitted logical plan
//! with the store stamps it was resolved against so execution verifies
//! freshness under the same publication read guard that pins the snapshot.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use relate_planner::LogicalPlan;

use crate::shared::ReadGuard;
use crate::Shared;

/// Result of an operation that checks plan coherence under a publication read
/// guard: either the coherent value or a signal to re-admit and retry.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Coherent<T> {
    Ready(T),
    StalePlan,
}

/// Result of comparing a [`PlanStamps`] captured at admission against the
/// store's current stamps under the execution publication read guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StampDiff {
    /// Neither generation nor epoch moved (lock-free fast path).
    Unchanged,
    /// A publish advanced `stats_generation`, but the full-invalidation epoch
    /// stayed the same.
    GenerationOnly,
    /// Full-invalidation epoch moved (schema DDL or graph replacement).
    EpochChanged,
}

/// A plan's two freshness stamps, read and carried as one value (ADR-0687):
/// the stats generation it was compiled at and the full-invalidation epoch.
/// One value so no call site can pair a generation with another read's
/// epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlanStamps {
    /// The stats generation the plan was compiled at.
    pub(crate) generation: u64,
    /// The full-invalidation epoch it was compiled at (ADR-0687 decision 4).
    pub(crate) epoch: u64,
}

impl PlanStamps {
    /// Read the store's generation and full-invalidation epoch together under
    /// the caller's publication read guard so both belong to one coherent state.
    /// The epoch is read lock-free via `shared.token_epoch`.
    pub(crate) fn read_under_guard(shared: &Shared, _guard: &ReadGuard<'_>) -> Self {
        Self {
            generation: shared.stats_generation.current(),
            epoch: shared.token_epoch.load(Ordering::Acquire),
        }
    }

    /// Compare this stamp against the store under the caller's publication
    /// read guard: fast-path lock-free atomic generation check when no
    /// publish landed, falling back to [`Self::read_under_guard`] only after
    /// a concurrent publish.
    pub(crate) fn diff_under_guard(self, shared: &Shared, guard: &ReadGuard<'_>) -> StampDiff {
        if shared.stats_generation.current() == self.generation {
            return StampDiff::Unchanged;
        }
        if Self::read_under_guard(shared, guard).epoch != self.epoch {
            StampDiff::EpochChanged
        } else {
            StampDiff::GenerationOnly
        }
    }
}

/// A cache entry's one freshness stamp: the [`PlanStamps`] its plan was
/// compiled at plus the per-key statistics epoch it was priced at (ADR-0700
/// decision 2), carried as one value so a re-plan installs both together.
/// Kept apart from [`PlanStamps`] itself because that value is also read
/// per statement (a store reading has no plan to have priced) and rides
/// every [`PlanCoherence`]; only a cache entry carries the statistics half.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EntryStamp {
    /// The generation and full-invalidation epoch the plan was compiled at
    /// (ADR-0687): a footprint token stamped after the generation makes the
    /// entry re-check drift, and an epoch mismatch re-plans whatever the
    /// footprint says.
    pub(crate) plan: PlanStamps,
    /// The per-key statistics epoch the plan was priced at, `None` when
    /// planning never consulted the statistics — such an entry is never
    /// compared, so another label's statistics publishing is no reason to
    /// replan it. A separate fact from the plan stamps: the statistics move
    /// without a commit.
    pub(crate) key_stats_epoch: Option<u64>,
}

impl EntryStamp {
    pub(crate) fn new(plan: PlanStamps, key_stats_epoch: Option<u64>) -> Self {
        Self {
            plan,
            key_stats_epoch,
        }
    }

    /// Whether the per-key statistics this plan was priced from still
    /// stand (ADR-0700 decision 3): none published, aged out or cleared
    /// since the stamp. A plan that never consulted them carries `None`
    /// and is never compared, so another label's statistics changing never
    /// re-plans it. The current epoch is read under the publication read
    /// guard, the same guard the stamp was taken under. ADR-0687's
    /// footprint check owns the commit half of freshness; this is the one
    /// statistics half.
    pub(crate) fn key_stats_fresh(&self, key_stats_epoch: u64) -> bool {
        self.key_stats_epoch.is_none_or(|e| e == key_stats_epoch)
    }
}

/// The coherence facts captured beside an admitted plan under its admission
/// read guard and re-checked under the execution read guard before pinning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlanCoherence {
    /// The generation and full-invalidation epoch read under the admission
    /// publication guard.
    pub(crate) stamps: PlanStamps,
    /// Admission-time precomputation of whether the plan carries any uninterned
    /// token, avoiding a plan walk on concurrent commits when every token is
    /// already resolved to a store id.
    pub(crate) has_absent_tokens: bool,
}

/// An admitted logical plan paired with the coherence stamps it was resolved
/// against, so pin-time staleness checks always judge the plan they guard.
pub(crate) struct AdmittedPlan {
    pub(crate) logical: Arc<LogicalPlan>,
    pub(crate) coherence: PlanCoherence,
    /// ADR-0914: the opt-in cached physical execution plan; `None` when
    /// feature is disabled or when the plan shape is not physically lowered.
    pub(crate) physical: Option<Arc<relate_executor::PhysicalPlan>>,
}

impl AdmittedPlan {
    pub(crate) fn new(logical: Arc<LogicalPlan>, coherence: PlanCoherence) -> Self {
        Self {
            logical,
            coherence,
            physical: None,
        }
    }

    pub(crate) fn with_physical(
        logical: Arc<LogicalPlan>,
        coherence: PlanCoherence,
        physical: Option<Arc<relate_executor::PhysicalPlan>>,
    ) -> Self {
        Self {
            logical,
            coherence,
            physical,
        }
    }

    /// Whether this plan can no longer execute safely on the store state under
    /// the caller's publication read guard: false on the fast path when no
    /// publish advanced `stats_generation`; otherwise true if the epoch moved
    /// (graph replacement or schema DDL) or a previously `Token::Absent` name
    /// has since been interned.
    pub(crate) fn is_stale_under_guard(&self, shared: &Shared, guard: &ReadGuard<'_>) -> bool {
        match self.coherence.stamps.diff_under_guard(shared, guard) {
            StampDiff::Unchanged => false,
            StampDiff::EpochChanged => true,
            StampDiff::GenerationOnly => {
                // `guard` proves the publication read lock is held, making
                // the `GraphCell` read sound.
                let graph: &relate_executor::Graph = shared.graph.get(guard);
                self.coherence.has_absent_tokens
                    && crate::plan_footprint::any_absent_token_now_interned(&self.logical, graph)
            }
        }
    }
}
