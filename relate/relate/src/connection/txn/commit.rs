//! The explicit transaction's commit pipeline (ADR-0028, ADR-0797,
//! ADR-0837): the drain — the preconditions, the deferred existence
//! re-check and the redo, under the statement deadline armed once — then
//! the commit gate's admit, then the WAL flush.

use std::sync::Arc;

use std::cell::RefCell;

use relate_core::tokens::{LedgerGuard, TokenLedger};
use relate_core::{Error, Result};
use relate_executor::{RedoOp, SnapshotPin, WriteScratch};

use super::{OpenTxn, TxnMode};
use crate::commit::try_wal_commit;
use crate::commit_timing::CommitTiming;
use crate::connection::is_retryable_refusal;
use crate::{CancelToken, Connection, Shared};

/// The outcome of the commit-time existence re-check (ADR-0797) and the one
/// home of how each outcome treats the transaction. A retryable resource
/// refusal ([`is_retryable_refusal`], ADR-0333) — of the reservation ahead
/// of the scan or of the workspace mid-scan; the scan only reads the overlay
/// — is `Refused`: the transaction is untouched and the commit retryable.
/// Every other outcome is `Ran`: a violation, a cancellation, a timeout or
/// success, and any error besides success ends the transaction.
enum Recheck {
    Refused(Error),
    Ran(Result<()>),
}

impl Recheck {
    /// Sort a failure of the check's setup or scan: a retryable refusal
    /// keeps the transaction, anything else ends it.
    fn failed(error: Error) -> Self {
        if is_retryable_refusal(&error) {
            Self::Refused(error)
        } else {
            Self::Ran(Err(error))
        }
    }
}

/// A transaction taken for its commit — the `Some` payload of
/// [`Connection::drain_commit`]'s `Option`: `None` is the no-op commit
/// (nothing to flush, nothing that needs a wait shape); `Some` carries
/// the work whose gate and flush may be long enough to need the worker
/// wait (ADR-0504). The routing keys on the option once — the standard
/// vocabulary, no bespoke variant to re-match at the flush boundary, so
/// flushing nothing is not expressible. It holds the transaction's
/// snapshot pin, reattached, until the gate has read the transaction's
/// view over it, and the statement deadline (ADR-0692), armed once over
/// the commit's re-check and its gate.
pub(in crate::connection) struct DrainedTxn<'s> {
    txn_id: u64,
    scratch: RefCell<WriteScratch>,
    ops: Vec<RedoOp>,
    /// The floor workspace reservation (ADR-0463) the gate's check charges
    /// — reserved only when the store's gate checks commits, and before
    /// the transaction was taken, so its refusal leaves the transaction
    /// open and the commit retryable.
    ledger: Option<TokenLedger>,
    pin: SnapshotPin<'s>,
    _polled: crate::connection::cancel_handle::PolledSources,
}

impl Connection {
    /// Publish the transaction's redo as one WAL commit and return its
    /// commit bookmark (ADR-0502 §7): the ADR-0310 string form
    /// `relate:<n>` of the commit timestamp the WAL boundary assigned,
    /// `n` being the store's commit sequence — monotonically increasing
    /// across every connection and surface, so a later commit carries a
    /// greater `n` (compare the parsed `n`, not the strings — `relate:10`
    /// sorts before `relate:9` lexicographically). A transaction that
    /// committed nothing (empty redo — no write ran, or every write was a
    /// no-op) returns `Ok(None)`: no bookmark is fabricated for a commit
    /// that crossed no WAL boundary. The prepared half
    /// ([`Self::drain_commit`]), the gate, then the flush
    /// ([`Self::admit_and_flush`]).
    ///
    /// ```
    /// use relate::Database;
    ///
    /// let db = Database::open(":memory:")?;
    /// let mut conn = db.connect()?;
    ///
    /// // A write transaction commits: its bookmark is the commit position.
    /// conn.begin()?;
    /// conn.query("CREATE (:Kept)")?;
    /// let bookmark = conn.commit()?.expect("the transaction wrote");
    /// assert!(bookmark.starts_with("relate:"));
    ///
    /// // An empty transaction commits nothing: no bookmark.
    /// conn.begin()?;
    /// assert!(conn.commit()?.is_none());
    /// # Ok::<(), relate::Error>(())
    /// ```
    pub fn commit(&mut self) -> Result<Option<String>> {
        self.commit_mode(TxnMode::Explicit, &CancelToken::new())
    }

    /// [`Self::commit`] that a clone of `token` can stop from another
    /// thread (ADR-0111, ADR-0797): the commit-time property-existence
    /// re-check — the one commit step that scales with the data, run only
    /// by a transaction that wrote a violation it later may have repaired —
    /// polls the token per entity and answers [`Error::Cancelled`]. A
    /// cancelled commit has decided nothing durable: the transaction
    /// rolls back, exactly as a failed re-check does, and the connection
    /// is usable again. Cancellation reaches only that scan: once the
    /// redo is drained, the WAL flush is the commit's point of no return
    /// and is not interruptible. [`Self::set_statement_timeout`] bounds the
    /// scan the same way for [`Self::commit`], answering
    /// [`Error::TimedOut`].
    ///
    /// ```
    /// use relate::{CancelToken, Database};
    ///
    /// let db = Database::open(":memory:")?;
    /// let mut conn = db.connect()?;
    /// conn.begin()?;
    /// conn.query("CREATE (:Kept)")?;
    /// let token = CancelToken::new();
    /// assert!(conn.commit_cancellable(&token)?.is_some());
    /// # Ok::<(), relate::Error>(())
    /// ```
    pub fn commit_cancellable(&mut self, token: &CancelToken) -> Result<Option<String>> {
        self.commit_mode(TxnMode::Explicit, token)
    }

    /// The prepare-then-flush tail [`Self::commit`] and
    /// [`Self::commit_write_batch`] share: prepare `mode`'s transaction, then
    /// flush the redo it drained, fabricating no bookmark for a no-op drain.
    /// Each caller states its own precondition and delegates here.
    pub(super) fn commit_mode(
        &mut self,
        mode: TxnMode,
        token: &CancelToken,
    ) -> Result<Option<String>> {
        let shared = Arc::clone(&self.inner);
        let Some(drained) = self.drain_commit(&shared, mode, token)? else {
            return Ok(None);
        };
        self.admit_and_flush(drained, token).map(Some)
    }

    /// The commit's precondition-and-drain half: the health gate, the
    /// open and unfailed transaction (a failed one is restored for the
    /// rollback, ADR-0028), the statement deadline armed, the deferred
    /// re-check, and the redo drained with the transaction's pin held over
    /// `shared`'s graph for the gate. Split from the gate and the flush so
    /// the heartbeat form ([`Self::commit_with_heartbeat`], ADR-0504)
    /// routes on the commit's own drained work — `None` for the no-op
    /// drain — instead of a second derivation of the fact, with the
    /// preconditions running before any worker is spawned for a doomed
    /// commit, and the gate's wait under the heartbeat.
    pub(in crate::connection) fn drain_commit<'s>(
        &mut self,
        shared: &'s Shared,
        mode: TxnMode,
        token: &CancelToken,
    ) -> Result<Option<DrainedTxn<'s>>> {
        self.inner.check_healthy()?;
        // The caller commits its own state only: `commit` never consumes the
        // pipelined write batch, and the batch's commit never consumes the
        // user's transaction (ADR-0642). Both refusals run before the take,
        // so the transaction stays in place for its owner.
        let txn = self
            .txn
            .ref_for_mode(mode)
            .ok_or_else(|| Error::semantic("no transaction"))?;
        txn.refuse_if_failed()?;
        // The statement deadline, armed once for the commit's own steps —
        // the re-check here and the gate ([`Self::admit_and_flush`]) — so a
        // commit never takes more than one budget before its flush.
        let deadline = self.arm_polled_sources(token);
        // ADR-0797: the deferred property-existence check runs over the
        // transaction's own overlay before anything is drained; a failed
        // check rolls the transaction back, as a failed commit does,
        // unless it was a retryable refusal ([`Recheck`] is the one home of
        // the table).
        let scan = match self.recheck_deferred_existence(txn, token) {
            Recheck::Refused(error) => return Err(error),
            Recheck::Ran(scan) => scan,
        };
        // ADR-0837 §1: the gate's check reads the pending writes, charged
        // to a floor reservation taken here — while the transaction is
        // still in place, so a refusal leaves it open and the commit
        // retryable, as the re-check's own reservation does. An inert gate
        // reads nothing and reserves nothing.
        let ledger = if self.inner.commit_gate.checks() {
            self.reserve_floor_ledger()?
        } else {
            None
        };
        let OpenTxn {
            txn_id,
            scratch,
            pin,
            ..
        } = *self.txn.take_for_mode(mode).expect("checked present above");
        // The transaction's pin, released when the drained commit ends on
        // every path — the gate still reads its snapshot.
        let pin = shared.graph.reattach_pin(pin);
        scan?;
        let ops = scratch.borrow_mut().take_redo();
        Ok((!ops.is_empty()).then_some(DrainedTxn {
            txn_id,
            scratch,
            ops,
            ledger,
            pin,
            _polled: deadline,
        }))
    }

    /// The drained commit's gate and flush (ADR-0837 §1): the commit gate
    /// entered under the commit's token and the statement deadline the
    /// drain armed — a commit queued behind another's turn stops with the
    /// statement's own error — the transaction's redo admitted over its
    /// view under the workspace reservation (ADR-0463) the drain took for
    /// the check, then the single WAL commit of the admitted redo while the
    /// ticket still holds the turn. `Result<String>`, the bookmark: a
    /// `None` drain never reaches here, so flushing nothing is not
    /// expressible. `&mut self` for the same reason every worker-job
    /// closure takes it: `Connection` is `!Sync`, so a shared borrow cannot
    /// cross to the worker (`&mut` can — the type is `Send`).
    pub(in crate::connection) fn admit_and_flush(
        &mut self,
        drained: DrainedTxn<'_>,
        token: &CancelToken,
    ) -> Result<String> {
        let DrainedTxn {
            txn_id,
            scratch,
            ops,
            mut ledger,
            pin,
            _polled,
        } = drained;
        let snapshot_ts = scratch.borrow().snapshot_ts();
        let ticket = self.rewriting_deadline(token, || self.inner.commit_gate.enter(token))?;
        let redo = {
            let _installed = ledger.as_mut().map(LedgerGuard::install);
            self.rewriting_deadline(token, || {
                let view = self.statement_view(self.inner.graph.get(&pin), Some(&scratch));
                ticket.admit(&self.inner, &pin, &view, snapshot_ts, ops)
            })?
        };
        // The pin, the reservation and the polled sources (deadline, cancel slot) cover the check only:
        // the flush is the commit's point of no return.
        drop((pin, ledger, _polled));
        // The assigned commit timestamp is the commit's bookmark (ADR-0502
        // §7), threaded out instead of dropped. `CommitTiming::default()`
        // attributes no PROFILE phases and `None` advances no pin.
        let commit_ts = try_wal_commit(
            &self.inner,
            snapshot_ts,
            txn_id,
            redo,
            CommitTiming::default(),
            None,
        )?;
        Ok(crate::commit::bookmark_string(commit_ts))
    }

    /// The commit-time property-existence re-check (ADR-0797) under the
    /// commit's cancellation token — the statement deadline armed on it by
    /// the caller, its cancellation rewritten as the statement's timeout
    /// ([`Self::rewriting_deadline`]) — and a workspace reservation
    /// (ADR-0463). A transaction that owes no check returns before either
    /// is set up. What each outcome does to the transaction is
    /// [`Recheck`]'s: a cancellation or timeout is not a retryable
    /// refusal, so it ends the transaction.
    fn recheck_deferred_existence(&self, txn: &OpenTxn, token: &CancelToken) -> Recheck {
        let graph = self
            .statement_view(self.inner.graph.get(&txn.pin), Some(&txn.scratch))
            .with_cancel(Some(token));
        if !relate_executor::deferred_existence_owed(&graph) {
            return Recheck::Ran(Ok(()));
        }
        let scanned = self.rewriting_deadline(token, || {
            let mut ledger = self.reserve_floor_ledger()?;
            let _installed = ledger.as_mut().map(LedgerGuard::install);
            relate_executor::validate_deferred_existence(&graph)
        });
        match scanned {
            Ok(()) => Recheck::Ran(Ok(())),
            Err(error) => Recheck::failed(error),
        }
    }
}
