//! The transaction cluster: two residents on the same [`OpenTxn`] state — the
//! user's explicit transaction (ADR-0028: pinned snapshot and write overlay,
//! `BEGIN`/`COMMIT`/`ROLLBACK`, the failure epilogue `run_query` shares) and
//! the Bolt session's pipelined write batch (ADR-0642, [`TxnMode::Batch`]:
//! consecutive eligible CREATE-only auto-commit statements sharing one WAL
//! commit at the framed batch's end).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use relate_core::{Error, Result, TransactionClock};
use relate_executor::{
    DetachedPin, QueryResult as ExecResult, SchemaSnapshot, StatementMark, TxMetadata, WriteScratch,
};
use relate_planner::LogicalPlan;
use relate_storage::PayloadTally;

use crate::gate::MixClass;
use crate::{CancelToken, Connection, Value};

mod commit;
#[cfg(test)]
mod tests;

/// Selector naming which owner (`Explicit` user transaction vs `Batch`
/// pipelined write batch) is asking to commit or drain `Connection::txn`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum TxnMode {
    Explicit,
    Batch,
}

impl TxnMode {
    fn defers_existence(self) -> bool {
        match self {
            Self::Explicit => true,
            Self::Batch => false,
        }
    }
}

/// Exclusive transaction and pipelined write-batch slot on [`Connection`]:
/// keeps `Idle`, `Explicit`, `BatchArmed`, `BatchOpen`, and `BatchFailed`
/// mutually exclusive.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum TxnSlot<T = Box<OpenTxn>, E = Error> {
    Idle,
    Explicit(T),
    BatchArmed,
    BatchOpen(T),
    BatchFailed(E),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BatchCommitAction<E> {
    Noop,
    ReportFailed(E),
    CommitOpen,
}

/// Exclusive reservation proving `Connection::txn` is eligible to install a
/// `mode` transaction; consumes itself infallibly via [`Self::install`].
pub(crate) struct ReservedSlot<'a, T, E> {
    slot: &'a mut TxnSlot<T, E>,
    mode: TxnMode,
}

impl<T, E> ReservedSlot<'_, T, E> {
    pub(crate) fn install(self, txn: T) {
        *self.slot = match self.mode {
            TxnMode::Explicit => TxnSlot::Explicit(txn),
            TxnMode::Batch => TxnSlot::BatchOpen(txn),
        };
    }
}

impl<T, E> TxnSlot<T, E> {
    pub(crate) fn mode(&self) -> Option<TxnMode> {
        match self {
            Self::Explicit(_) => Some(TxnMode::Explicit),
            Self::BatchOpen(_) => Some(TxnMode::Batch),
            Self::Idle | Self::BatchArmed | Self::BatchFailed(_) => None,
        }
    }

    pub(crate) fn open(&self) -> Option<&T> {
        match self {
            Self::Explicit(txn) | Self::BatchOpen(txn) => Some(txn),
            Self::Idle | Self::BatchArmed | Self::BatchFailed(_) => None,
        }
    }

    pub(crate) fn is_open(&self) -> bool {
        self.open().is_some()
    }

    pub(crate) fn is_explicit(&self) -> bool {
        self.mode() == Some(TxnMode::Explicit)
    }

    pub(crate) fn is_batch_armed_or_open(&self) -> bool {
        matches!(self, Self::BatchArmed | Self::BatchOpen(_))
    }

    #[cfg(test)]
    pub(crate) fn has_batch_error(&self) -> bool {
        matches!(self, Self::BatchFailed(_))
    }

    pub(crate) fn ref_for_mode(&self, mode: TxnMode) -> Option<&T> {
        self.open().filter(|_| self.mode() == Some(mode))
    }

    fn take_if(&mut self, keep: impl FnOnce(&Self) -> bool) -> Option<T> {
        if !keep(self) {
            return None;
        }
        match std::mem::replace(self, Self::Idle) {
            Self::Explicit(txn) | Self::BatchOpen(txn) => Some(txn),
            other @ (Self::Idle | Self::BatchArmed | Self::BatchFailed(_)) => {
                *self = other;
                None
            }
        }
    }

    pub(crate) fn take_open(&mut self) -> Option<T> {
        self.take_if(|_| true)
    }

    pub(crate) fn take_explicit(&mut self) -> Option<T> {
        self.take_for_mode(TxnMode::Explicit)
    }

    pub(crate) fn take_for_mode(&mut self, mode: TxnMode) -> Option<T> {
        self.take_if(|slot| slot.mode() == Some(mode))
    }

    pub(crate) fn arm_write_batch(&mut self) {
        match self {
            Self::Idle | Self::BatchFailed(_) | Self::BatchArmed => *self = Self::BatchArmed,
            Self::Explicit(_) | Self::BatchOpen(_) => {}
        }
    }

    pub(crate) fn reserve_install(&mut self, mode: TxnMode) -> Option<ReservedSlot<'_, T, E>> {
        let allowed = match (mode, &*self) {
            (TxnMode::Explicit, Self::Idle) | (TxnMode::Batch, Self::BatchArmed) => true,
            (
                TxnMode::Explicit,
                Self::Explicit(_) | Self::BatchArmed | Self::BatchOpen(_) | Self::BatchFailed(_),
            )
            | (
                TxnMode::Batch,
                Self::Idle | Self::Explicit(_) | Self::BatchOpen(_) | Self::BatchFailed(_),
            ) => false,
        };
        allowed.then_some(ReservedSlot { slot: self, mode })
    }

    pub(crate) fn disarm_or_take_batch_error(&mut self) -> BatchCommitAction<E> {
        match std::mem::replace(self, Self::Idle) {
            Self::Idle | Self::BatchArmed => BatchCommitAction::Noop,
            Self::Explicit(txn) => {
                *self = Self::Explicit(txn);
                BatchCommitAction::Noop
            }
            Self::BatchFailed(error) => BatchCommitAction::ReportFailed(error),
            Self::BatchOpen(txn) => {
                *self = Self::BatchOpen(txn);
                BatchCommitAction::CommitOpen
            }
        }
    }

    pub(crate) fn fail_batch(&mut self, error: E) -> Option<T> {
        match std::mem::replace(self, Self::BatchFailed(error)) {
            Self::BatchOpen(txn) => Some(txn),
            Self::Explicit(txn) => {
                *self = Self::Explicit(txn);
                None
            }
            Self::Idle | Self::BatchArmed | Self::BatchFailed(_) => None,
        }
    }
}

/// Phase-specific transaction kind data: `Explicit` carries its read-only
/// flag, mixing history, and registry handle; `Batch` carries only its active statement rollback
/// pre-state (never `read_only` or `mix_class`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum TxnKind<Pre = Box<BatchPreState>, Reg = crate::tx_registry::ExplicitTxnRegistration>
{
    Explicit {
        read_only: bool,
        mix_class: MixClass,
        registration: Reg,
    },
    Batch {
        pre_state: Option<Pre>,
    },
}

impl<Pre, Reg> TxnKind<Pre, Reg> {
    pub(crate) fn explicit(read_only: bool, registration: Reg) -> Self {
        Self::Explicit {
            read_only,
            mix_class: MixClass::None,
            registration,
        }
    }

    pub(crate) fn batch() -> Self {
        Self::Batch { pre_state: None }
    }
}

pub(crate) trait Terminates {
    fn is_terminated(&self) -> bool;
    fn registry_id(&self) -> u64 {
        0
    }
}

impl Terminates for crate::tx_registry::ExplicitTxnRegistration {
    fn is_terminated(&self) -> bool {
        self.is_terminated()
    }

    fn registry_id(&self) -> u64 {
        self.registry_id()
    }
}

/// Health of an open transaction: either `Active` with its kind-specific state,
/// or terminally `Failed { error: E, registration: Option<Reg> }` with no active statement pre-state.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum TxnHealth<
    Pre = Box<BatchPreState>,
    E = Error,
    Reg = crate::tx_registry::ExplicitTxnRegistration,
> {
    Active(TxnKind<Pre, Reg>),
    Failed { error: E, registration: Option<Reg> },
}

impl<Pre, E, Reg> TxnHealth<Pre, E, Reg> {
    #[cfg(test)]
    pub(crate) fn explicit(read_only: bool) -> Self
    where
        Reg: Default,
    {
        Self::Active(TxnKind::explicit(read_only, Reg::default()))
    }

    #[cfg(test)]
    pub(crate) fn batch() -> Self {
        Self::Active(TxnKind::batch())
    }

    pub(crate) fn is_read_only(&self) -> bool {
        matches!(
            self,
            Self::Active(TxnKind::Explicit {
                read_only: true,
                ..
            })
        )
    }

    pub(crate) fn is_explicit(&self) -> bool {
        matches!(self, Self::Active(TxnKind::Explicit { .. }))
    }

    pub(crate) fn mix_class(&self) -> MixClass {
        match self {
            Self::Active(TxnKind::Explicit { mix_class, .. }) => *mix_class,
            Self::Active(TxnKind::Batch { .. }) | Self::Failed { .. } => MixClass::None,
        }
    }

    pub(crate) fn record_mix_class(&mut self, class: MixClass) {
        if matches!(class, MixClass::None) {
            return;
        }
        if let Self::Active(TxnKind::Explicit { mix_class, .. }) = self {
            *mix_class = class;
        }
    }

    pub(crate) fn refuse_if_failed(&self) -> std::result::Result<(), &E> {
        match self {
            Self::Active(_) => Ok(()),
            Self::Failed { error, .. } => Err(error),
        }
    }

    pub(crate) fn begin_batch_statement(&mut self, capture: impl FnOnce() -> Pre) {
        if let Self::Active(TxnKind::Batch { pre_state }) = self {
            *pre_state = Some(capture());
        }
    }

    pub(crate) fn finish_statement_ok(&mut self, class: MixClass) {
        match self {
            Self::Active(TxnKind::Explicit { .. }) => self.record_mix_class(class),
            Self::Active(TxnKind::Batch { pre_state }) => {
                *pre_state = None;
            }
            Self::Failed { .. } => {}
        }
    }

    pub(crate) fn abort_statement(
        &mut self,
        explicit_err: impl FnOnce(bool) -> E,
        rollback_batch: impl FnOnce(Pre) -> std::result::Result<(), E>,
    ) where
        Reg: Terminates,
    {
        match std::mem::replace(self, Self::Active(TxnKind::batch())) {
            Self::Active(TxnKind::Explicit { registration, .. }) => {
                let is_term = registration.is_terminated();
                *self = Self::Failed {
                    error: explicit_err(is_term),
                    registration: Some(registration),
                };
            }
            Self::Active(TxnKind::Batch { pre_state }) => {
                if let Some(pre) = pre_state {
                    if let Err(error) = rollback_batch(pre) {
                        *self = Self::Failed {
                            error,
                            registration: None,
                        };
                        return;
                    }
                }
                *self = Self::Active(TxnKind::batch());
            }
            failed @ Self::Failed { .. } => {
                *self = failed;
            }
        }
    }
}

impl<Pre, E, Reg: Terminates> TxnHealth<Pre, E, Reg> {
    pub(crate) fn registry_id(&self) -> Option<u64> {
        match self {
            Self::Active(TxnKind::Explicit { registration, .. }) => {
                Some(registration.registry_id())
            }
            Self::Failed {
                registration: Some(registration),
                ..
            } => Some(registration.registry_id()),
            Self::Active(TxnKind::Batch { .. })
            | Self::Failed {
                registration: None, ..
            } => None,
        }
    }

    pub(crate) fn is_terminated(&self) -> bool {
        match self {
            Self::Active(TxnKind::Explicit { registration, .. }) => registration.is_terminated(),
            Self::Failed {
                registration: Some(registration),
                ..
            } => registration.is_terminated(),
            Self::Active(TxnKind::Batch { .. })
            | Self::Failed {
                registration: None, ..
            } => false,
        }
    }
}

/// A connection-scoped explicit transaction (ADR-0028), or the pipelined
/// write batch (ADR-0642) that runs on the same overlay state.
pub(crate) struct OpenTxn {
    health: RefCell<TxnHealth>,
    pub(crate) txn_id: u64,
    /// The transaction's write overlay; `pull_local_alive` and `dispatch`
    /// in the parent module read it too.
    pub(super) scratch: RefCell<WriteScratch>,
    /// The transaction's snapshot pin: the connection's `Drop` releases
    /// it after joining the worker, a rollback or a commit on its way out.
    pub(super) pin: DetachedPin,
    /// The store's ontology document captured at `BEGIN` (ADR-0121 §3):
    /// the document is store-level state, not graph-snapshot state, so the
    /// transaction's consistent read of it is pinned here — the committed
    /// fallback `db.ontology.get` / `db.ontology.apply` in this
    /// transaction read through the overlay's pending-op override
    /// (ADR-0667). A shared handle (pointer clone), never a
    /// document-sized copy.
    ontology_document: Option<Arc<str>>,
    /// The metadata `tx.setMetaData` attaches: the transaction's own slot,
    /// read by `tx.getMetaData` in every later statement and dropped with
    /// the transaction, so a commit or rollback ends it.
    metadata: TxMetadata,
    /// The running tally of the transaction's prospective commit record
    /// (LABS-858). An explicit transaction commits as one WAL record, so
    /// its size is bounded by the store's resolved payload cap (ADR-0650,
    /// `OpenResolved::wal_payload_limit`) from its first statement on
    /// — the tally is what lets a statement that crosses the cap be
    /// refused there, instead of leaving every later statement to run and
    /// the commit to fail. It also owns the redo-log position it has
    /// counted to (its op count), so no second cursor field exists to
    /// drift out of step with it.
    cap_tally: RefCell<PayloadTally>,
    /// The instant the transaction began at, captured once at `BEGIN`: every
    /// statement's clock pin carries it, so `<kind>.transaction()` is one
    /// instant for the whole transaction.
    clock: TransactionClock,
}

impl OpenTxn {
    pub(crate) fn is_read_only(&self) -> bool {
        self.health.borrow().is_read_only()
    }

    pub(crate) fn is_explicit(&self) -> bool {
        self.health.borrow().is_explicit()
    }

    pub(crate) fn registry_id(&self) -> Option<u64> {
        self.health.borrow().registry_id()
    }

    /// The mixing class a successful statement of this transaction
    /// performed (ADR-0667) — the history half of the mixing gate.
    pub(crate) fn mix_class_performed(&self) -> MixClass {
        self.health.borrow().mix_class()
    }

    /// Record a successful statement's transaction-mixing class into the
    /// history (ADR-0667).
    #[cfg(test)]
    pub(crate) fn record_statement_class(&self, class: MixClass) {
        self.health.borrow_mut().record_mix_class(class);
    }

    /// Refuse the statement that takes the transaction's prospective commit
    /// record over `payload_cap` (the store's resolved cap, ADR-0650), with
    /// the same refusal the commit would have produced (ADR-0494).
    fn check_commit_cap(&self, payload_cap: u64) -> Result<()> {
        let scratch = self.scratch.borrow();
        let cursor = self.cap_tally.borrow().ops_count();
        let delta = scratch.redo_since(cursor).ok_or_else(|| {
            Error::storage(format!(
                "redo log shrank under the commit-cap cursor (position {cursor})"
            ))
        })?;
        let mut tally = self.cap_tally.borrow_mut();
        tally.add(&delta)?;
        let bytes = tally.bytes();
        if bytes > payload_cap {
            return Err(Error::capacity_wal_payload(bytes, payload_cap));
        }
        Ok(())
    }

    /// The failed-transaction gate: the one spelling of the refusal
    /// every statement path raises before touching a failed transaction.
    pub(super) fn refuse_if_failed(&self) -> Result<()> {
        let health = self.health.borrow();
        if health.is_terminated() {
            return Err(Error::cancelled());
        }
        health.refuse_if_failed().map_err(Clone::clone)
    }

    /// ADR-0642: capture the batch statement's pre-state before it runs, so
    /// any failure — including a worker panic — can restore it.
    fn begin_statement(&self) {
        self.health.borrow_mut().begin_batch_statement(|| {
            Box::new(BatchPreState {
                mark: self.scratch.borrow_mut().mark_statement(),
                tally: self.cap_tally.borrow().clone(),
            })
        });
    }

    /// The one statement-failure epilogue (ADR-0642, ADR-0028).
    fn abort_statement(&self) {
        self.health.borrow_mut().abort_statement(
            |is_terminated| {
                if is_terminated {
                    Error::cancelled()
                } else {
                    Error::semantic("transaction failed; rollback required")
                }
            },
            |pre| {
                let BatchPreState { mark, tally } = *pre;
                self.scratch.borrow_mut().rollback_statement(mark)?;
                *self.cap_tally.borrow_mut() = tally;
                Ok(())
            },
        );
    }

    /// The statement epilogue: failure hands over to [`Self::abort_statement`];
    /// success clears a batch's pre-state or records an explicit transaction's
    /// mixing class (ADR-0667).
    fn settle_statement(&self, result: Result<ExecResult>, class: MixClass) -> Result<ExecResult> {
        match &result {
            Err(_) => self.abort_statement(),
            Ok(_) => self.health.borrow_mut().finish_statement_ok(class),
        }
        result
    }
}

/// What a batched statement's failure restores: the scratch mark and the
/// commit-cap tally as they stood before the statement ran.
pub(crate) struct BatchPreState {
    mark: StatementMark,
    tally: PayloadTally,
}

/// The open transaction plus the dispatch decisions already made from it,
/// bundled so `Connection::query_in_txn` stays under
/// `clippy::too_many_arguments` (same trick as `ResultStamp` in `dispatch`):
/// the `begin`-pinned `txn` (the open-transaction invariant, threaded by
/// value instead of re-fetched), the target graph `dispatch_target` derived
/// from it, and the schema snapshot taken under the read guard.
pub(super) struct TxnRun<'a> {
    pub(super) txn: &'a OpenTxn,
    pub(super) target: &'a crate::engines::LiveQuery,
    pub(super) schema: &'a SchemaSnapshot,
    /// The statement's admission-derived mixing class (ADR-0667) —
    /// the fact `settle_statement` records into the explicit
    /// transaction's history after the statement succeeds.
    pub(super) mix_class: MixClass,

    /// The statement's PROFILE sink (ADR-0344 phase 2) — the same fact
    /// `DispatchCtx` holds for the dispatch epilogue, already coerced to
    /// the sink trait in `run_query` (the one coercion site).
    pub(super) profile_metrics: Option<&'a dyn relate_executor::PlanMetricsSink>,
    pub(super) query_progress: Option<&'a Arc<relate_engine_api::LiveQueryProgress>>,
}

impl Connection {
    /// Start an explicit transaction (ADR-0028). Nested `begin` is an error;
    /// an armed pipelined batch (ADR-0642) ends first, so its statements are
    /// committed before the user's transaction starts.
    pub fn begin(&mut self) -> Result<()> {
        self.begin_explicit(false)
    }

    /// Start an explicit transaction whose statements all run under the read
    /// access mode (ADR-0887, ADR-0742): a write is refused at admission with
    /// the AccessMode error, which fails the transaction like any statement
    /// error (ADR-0028), so the caller rolls back. The mode holds until the
    /// transaction ends and narrows only — a connection already armed read
    /// stays read afterwards, and a writable one is writable again.
    ///
    /// ```
    /// # use relate::Database;
    /// let db = Database::open(":memory:").unwrap();
    /// let mut conn = db.connect().unwrap();
    /// conn.begin_read_only().unwrap();
    /// assert!(conn.query("CREATE (:N)").unwrap_err().to_string().contains("read access mode"));
    /// conn.rollback().unwrap();
    /// conn.query("CREATE (:N)").unwrap(); // the mode ended with the transaction
    /// ```
    pub fn begin_read_only(&mut self) -> Result<()> {
        self.begin_explicit(true)
    }

    fn begin_explicit(&mut self, read_only: bool) -> Result<()> {
        self.commit_write_batch()?;
        self.begin_mode(TxnMode::Explicit, read_only)
    }

    /// Whether the open transaction was started read-only
    /// ([`Self::begin_read_only`]).
    pub(crate) fn txn_is_read_only(&self) -> bool {
        self.txn.open().is_some_and(|txn| txn.is_read_only())
    }

    /// Open the connection's one transaction state: the explicit-transaction
    /// `begin` and the pipelined batch's lazy open (ADR-0642) share every step
    /// except their initial [`TxnKind`] and [`TxnSlot`] target variant.
    fn begin_mode(&mut self, mode: TxnMode, read_only: bool) -> Result<()> {
        let _read = self.inner.read_guard()?;
        let reserved = self
            .txn
            .reserve_install(mode)
            .ok_or_else(|| Error::semantic("already in a transaction"))?;
        let pin = self.inner.graph.pin_now(&_read)?;
        let snapshot_ts = pin.ts();
        let pin = pin.detach();
        let txn_id = self.inner.next_txn_id.fetch_add(1, Ordering::SeqCst);
        let mut scratch = WriteScratch::new(
            snapshot_ts,
            Arc::clone(&self.inner.next_node_id),
            Arc::clone(&self.inner.next_rel_id),
        );
        // ADR-0797: the user's transaction checks property existence at its
        // commit; the pipelined batch's statements are each auto-commit.
        if mode.defers_existence() {
            scratch.defer_existence_to_commit();
        }
        let clock = TransactionClock::begin();
        let metadata = TxMetadata::default();
        let kind = match mode {
            TxnMode::Explicit => {
                let registration = self.inner.tx_registry.register_explicit(
                    self.namespace.as_str(),
                    self.principal.as_deref(),
                    clock.epoch_nanos(),
                    metadata.clone(),
                );
                TxnKind::explicit(read_only, registration)
            }
            TxnMode::Batch => TxnKind::batch(),
        };
        reserved.install(Box::new(OpenTxn {
            health: RefCell::new(TxnHealth::Active(kind)),
            txn_id,
            scratch: RefCell::new(scratch),
            pin,
            ontology_document: self.inner.ontology.get(),
            metadata,
            cap_tally: RefCell::new(PayloadTally::default()),
            clock,
        }));
        Ok(())
    }

    /// Arm the pipelined write batch (ADR-0642) for one framed message
    /// batch: the eligible CREATE-only auto-commit statements the caller runs
    /// from here until [`Self::commit_write_batch`] share one WAL commit
    /// instead of committing one per statement. Infallible and inert — a
    /// batch opens only on the first eligible statement, and a surface that
    /// never calls this keeps per-statement commits.
    ///
    /// Arming also drops any unreported failure of the batch before it: an
    /// error belongs to the batch that produced it, so a caller that ignored
    /// it does not meet it again on an unrelated batch.
    pub fn begin_write_batch(&mut self) {
        self.txn.arm_write_batch();
    }

    /// End the armed pipelined write batch (ADR-0642): commit its statements'
    /// accumulated redo as one WAL commit and disarm. `Ok(None)` when nothing
    /// joined the batch — no bookmark is fabricated. An explicit transaction
    /// is untouched.
    ///
    /// A failure here is re-reported on the next call when it happened
    /// mid-batch: the statements it covered already answered SUCCESS on the
    /// wire, so the batch's end must not read as clean — the session answers
    /// the re-reported error by closing the connection.
    pub fn commit_write_batch(&mut self) -> Result<Option<String>> {
        match self.txn.disarm_or_take_batch_error() {
            BatchCommitAction::Noop => Ok(None),
            BatchCommitAction::ReportFailed(error) => Err(error),
            BatchCommitAction::CommitOpen => {
                let result = self.commit_mode(TxnMode::Batch, &CancelToken::new());
                if let Err(error) = &result {
                    if let Some(txn) = self.txn.fail_batch(error.clone()) {
                        self.inner.graph.release_pin(txn.pin);
                    }
                }
                result
            }
        }
    }

    /// Apply the pipelined write batch policy (ADR-0642) to `logical`: an
    /// armed batch opens on the first eligible CREATE-only auto-commit
    /// statement, and any other statement ends it (committing what it holds)
    /// so the statement runs on the committed state it expects.
    pub(super) fn write_batch_policy(&mut self, logical: &LogicalPlan) -> Result<()> {
        if !self.txn.is_batch_armed_or_open() {
            return Ok(());
        }
        if relate_planner::plan_is_create_only(logical) {
            self.open_write_batch()?;
        } else {
            self.commit_write_batch()?;
        }
        Ok(())
    }

    /// Open the pipelined batch's transaction (ADR-0642).
    pub(super) fn open_write_batch(&mut self) -> Result<()> {
        if !matches!(self.txn, TxnSlot::BatchArmed) || self.inner.commit_gate.checks() {
            return Ok(());
        }
        self.begin_mode(TxnMode::Batch, false)
    }

    /// Whether this statement runs as an auto-commit write — the routing
    /// fact's one home: a write route with no transaction open.
    pub(super) fn auto_commit_write(&self, write_route: bool) -> bool {
        write_route && !self.txn.is_open()
    }

    /// Discard uncommitted writes. Connection drop is implicit rollback.
    ///
    /// A pipelined write batch is not the user's transaction (ADR-0642): its
    /// statements already answered SUCCESS on the wire, so it commits first —
    /// the same order [`Self::begin`] uses — and the rollback finds no
    /// transaction to discard.
    pub fn rollback(&mut self) -> Result<()> {
        self.commit_write_batch()?;
        let Some(txn) = self.txn.take_explicit() else {
            return Err(Error::semantic("no transaction"));
        };
        self.inner.graph.release_pin(txn.pin);
        Ok(())
    }

    /// Whether the user's explicit transaction is open. The pipelined write
    /// batch (ADR-0642) is not one: it is the session's own coalescing, so
    /// `in_transaction` stays false for it and no protocol state (the RUN
    /// `qid`, the transaction breach checks, the `db` selection) sees it.
    pub fn in_transaction(&self) -> bool {
        self.txn.is_explicit()
    }

    /// The failure epilogue for the statement paths a statement error never
    /// reaches — a panicking or unspawnable worker (ADR-0028).
    pub(super) fn fail_txn(&mut self) {
        if let Some(txn) = self.txn.open() {
            txn.abort_statement();
        }
    }

    pub(super) fn query_in_txn(
        &self,
        run: TxnRun<'_>,
        logical: &LogicalPlan,
        params: &BTreeMap<String, Value>,
        cypher: &str,
        token: &CancelToken,
    ) -> Result<ExecResult> {
        let txn = run.txn;
        txn.refuse_if_failed()?;
        // ADR-0642: a batch captures the statement's pre-state so a failed
        // statement can restore it; `settle_statement` owns the epilogue.
        txn.begin_statement();
        let result = {
            // The transaction's write overlay applies to the writable
            // namespace (`neo4j`, the only one; ADR-0116 §5); a
            // read-only namespace (`system`) keeps a plain read view,
            // ADR-0229 §1. `Connection::statement_view` owns that choice
            // for this path and the notification derivation alike.
            // ADR-0121 §3: the begin-time ontology-document capture is
            // pinned on the view as the committed fallback — the
            // ontology readers override it with the overlay's pending
            // op (read-own-writes, ADR-0667), so a `set` or `drop` this
            // transaction pushed is what they serve.
            let view = self
                .statement_view(run.target, Some(&txn.scratch))
                .with_schema(run.schema)
                .with_cancel(Some(token))
                .with_ontology_document(txn.ontology_document.as_deref())
                .with_transaction_clock(txn.clock)
                .with_transaction_metadata(&txn.metadata);
            let request = self.exec_request(
                logical,
                params,
                cypher,
                run.profile_metrics,
                run.query_progress,
            );
            run.target.execute(&view, &request)
        };
        // The statement's redo is the transaction's, and the transaction
        // commits as one WAL record: a transaction already over the cap can
        // only fail at COMMIT, after every statement still to come has run.
        // Refuse it here, at the statement that crossed (LABS-858) — the
        // check folded into the statement's own result, so the one
        // statement-failure epilogue ([`OpenTxn::abort_statement`]: batch
        // restores the statement and keeps the batch, explicit fails for
        // good) settles every outcome.
        let checked = result.and_then(|r| {
            txn.check_commit_cap(self.inner.resolved.wal_payload_limit)
                .map(|()| r)
        });
        txn.settle_statement(checked, run.mix_class)
    }
}
