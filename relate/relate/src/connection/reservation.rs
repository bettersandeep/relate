//! The statement's token-budget reservation, workspace ledger, ambient
//! accounting helpers, and plan charge policies (ADR-0452, ADR-0503,
//! ADR-0871).

use std::collections::BTreeMap;
use std::sync::Arc;

use super::cache::PendingCache;
use super::outcome::{Executed, QueryOutcome};
use super::Connection;
use crate::token_budget::{HoldAttempt, PlanHold, TokenBudget};
use crate::{Result, Value};

/// Where an admitted plan came from and how its bytes are charged against the
/// workspace pool.
pub(super) enum PlanOrigin {
    /// A cache hit: already charged on the cache ledger; carries its template
    /// and resolved hop-bound key so execution can grade the entry (ADR-0687
    /// decision 6, REL8-3435).
    Hit {
        template: Arc<str>,
        hop_bounds: Arc<[relate_parser::parser::ResolvedHopParam]>,
    },
    /// An original compile: `bytes` is reserved on the statement under the
    /// admission ceiling before execution.
    Statement(u64),
    /// A parameterized plan: after the statement reservation succeeds, the
    /// cache ledger takes `pending.bytes` when the ceiling has room.
    Cacheable(Box<PendingCache>),
}

/// Result of charging an admitted plan: either served from the plan cache
/// (carrying the template key to grade, ADR-0687 decision 6) or freshly
/// charged with an optional statement-scoped hold.
pub(super) enum ChargedPlan {
    Served {
        template: Arc<str>,
        hop_bounds: Arc<[relate_parser::parser::ResolvedHopParam]>,
    },
    Charged(Option<PlanHold>),
}

/// Copyable three-state summary of [`StatementLedger`] used by the post-run
/// settlement step after the thread-local guard is installed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LedgerState {
    Admitted,
    Tracking,
    None,
}

/// The statement's token-budget reservation as one owner: the reserved
/// ledger, its observation key, and the budget that key was minted under,
/// plus the consuming half of its lifecycle, `settle`. Constructed by
/// [`Connection::reserve_statement`].
pub(super) struct StatementReservation {
    pub(super) ledger: relate_core::tokens::TokenLedger,
    key: crate::token_budget::PeakKey,
    budget: Arc<TokenBudget>,
}

impl StatementReservation {
    pub(super) fn settle(self, outcome: &mut QueryOutcome) {
        self.budget
            .observe(self.key, self.ledger.peak_logical_bytes());
        if let Ok(Executed::Rows(result)) = outcome.result.as_mut() {
            result._retained_ledger = Some(Box::new(self.ledger));
        }
    }
}

/// The statement's active workspace ledger: either an admission-capped
/// [`StatementReservation`], a tracking-only unbounded ledger for `PROFILE`
/// statements without a configured pool (ADR-0871), or none.
pub(super) enum StatementLedger {
    Admitted(StatementReservation),
    ProfileTracking(relate_core::tokens::TokenLedger),
    None,
}

impl StatementLedger {
    pub(super) fn open(reservation: Option<StatementReservation>, profiled: bool) -> Self {
        match reservation {
            Some(res) => Self::Admitted(res),
            None if profiled => {
                Self::ProfileTracking(relate_core::tokens::TokenLedger::unbounded())
            }
            None => Self::None,
        }
    }

    pub(super) fn state(&self) -> LedgerState {
        match self {
            Self::Admitted(_) => LedgerState::Admitted,
            Self::ProfileTracking(_) => LedgerState::Tracking,
            Self::None => LedgerState::None,
        }
    }

    /// Run `f` with this statement's ledger installed on the thread, if it
    /// owns one; the install ends when `f` returns or unwinds.
    pub(super) fn run_installed<R>(&mut self, f: impl FnOnce() -> R) -> R {
        let ledger = match self {
            Self::Admitted(res) => Some(&mut res.ledger),
            Self::ProfileTracking(ledger) => Some(ledger),
            Self::None => None,
        };
        relate_core::tokens::with_optional_ledger(ledger, f)
    }

    pub(super) fn settle(self, outcome: &mut QueryOutcome) {
        if let Self::Admitted(res) = self {
            res.settle(outcome);
        }
    }
}

/// Attach the admission receipt to a finished result, refusing the outcome
/// when the token ledger poll fails, and stamp the plan root's peak-workspace
/// estimate from the same receipt. Stays a free function (with
/// [`retain_result_rows`]) because both act on the thread-local ledger while
/// [`StatementLedger::run_installed`] holds an exclusive borrow on the
/// [`StatementLedger`] owner.
pub(super) fn attach_receipt(outcome: &mut QueryOutcome) {
    if let Err(error) = relate_core::tokens::poll() {
        outcome.result = Err(error);
        return;
    }
    let Some(receipt) = relate_core::tokens::current_receipt(relate_core::TokenOutcome::Success)
    else {
        return;
    };
    let Ok(Executed::Rows(result)) = outcome.result.as_mut() else {
        return;
    };
    result.receipt = Some(receipt);
    if let Some(plan) = result.plan.as_mut() {
        plan.root.token_estimate = Some(crate::TokenEstimate {
            peak_logical_bytes: receipt.peak_logical_bytes,
        });
    }
}

/// Charge a finished statement's retained rows for the workspace they hold.
/// Auto-commit writes are exempt because they reserve before the WAL boundary.
pub(super) fn retain_result_rows(outcome: &QueryOutcome) -> Result<()> {
    let Ok(Executed::Rows(result)) = &outcome.result else {
        return Ok(());
    };
    crate::token_budget::reserve_result_rows(&result.rows)?.transfer_to_ledger();
    Ok(())
}

impl Connection {
    /// Reserve the statement's token budget: `None` when the budget is off,
    /// the reserved ledger and its observation key otherwise.
    pub(super) fn reserve_statement(
        &self,
        cypher: &str,
        params: &BTreeMap<String, Value>,
    ) -> Result<Option<StatementReservation>> {
        let Some(reserved) =
            self.inner
                .resolved
                .budget
                .reserve_keyed(|| self.inner.commit_ts(), cypher, params)
        else {
            return Ok(None);
        };
        let (ledger, key) = reserved?;
        Ok(Some(StatementReservation {
            ledger,
            key,
            budget: Arc::clone(&self.inner.resolved.budget),
        }))
    }

    /// The floor reservation for work that runs outside any statement but
    /// owns workspace while it does — a commit's existence re-check
    /// (ADR-0797) and a wire script's accumulated result texts (ADR-0950):
    /// `None` when the budget is off, growth past the floor charging the
    /// pool like a statement's, released when the ledger drops. The one
    /// spelling of that policy for every such caller.
    pub(crate) fn reserve_floor_ledger(&self) -> Result<Option<relate_core::tokens::TokenLedger>> {
        self.inner.resolved.budget.reserve_floor().transpose()
    }

    /// Charge the plan that is about to run and return either the cache
    /// template key to grade or an optional statement-scoped hold.
    pub(super) fn charge_plan(&self, origin: PlanOrigin) -> Result<ChargedPlan> {
        let budget = &self.inner.resolved.budget;
        match origin {
            PlanOrigin::Hit {
                template,
                hop_bounds,
            } => Ok(ChargedPlan::Served {
                template,
                hop_bounds,
            }),
            PlanOrigin::Statement(bytes) => {
                let hold = match budget.try_hold_admitted(bytes) {
                    HoldAttempt::Off => None,
                    HoldAttempt::Held(hold) => Some(hold),
                    HoldAttempt::Refused(refusal) => return Err(refusal.into_error(bytes)),
                };
                Ok(ChargedPlan::Charged(hold))
            }
            PlanOrigin::Cacheable(pending) => {
                let pending = *pending;
                let bytes = pending.bytes;
                let hold = match budget.try_hold_admitted(bytes) {
                    HoldAttempt::Off => None,
                    HoldAttempt::Held(hold) => Some(hold),
                    // The cache ceiling refused the entry: the plan is not
                    // published, and the statement carries it with
                    // running-query growth when the pool allows; a refused
                    // grow leaves the plan uncharged by design because the
                    // statement already holds its own reservation.
                    HoldAttempt::Refused(_) => {
                        return Ok(ChargedPlan::Charged(budget.try_hold_grow(bytes)))
                    }
                };
                self.publish_cache_entry(pending, hold);
                Ok(ChargedPlan::Charged(None))
            }
        }
    }
}
