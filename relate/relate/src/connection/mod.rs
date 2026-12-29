//! Connection-scoped query path and explicit transactions (ADR-0016,
//! ADR-0028, ADR-0259). Extracted from the crate root to keep `lib.rs` under
//! the repository's file-size budget; the query-worker cluster lives in
//! [`worker`] and the transaction cluster in [`txn`], both under the budget.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use relate_core::{ce_messages, ListedNamespace, Namespace};

use crate::query_worker::Heartbeat;
use crate::{CancelToken, PullKind, QueryResult, Result, Shared, Value};

mod admission;
mod attempt;
mod cache;
mod cancel_handle;
mod columns;
mod outcome;
mod plan;
#[cfg(test)]
mod plan_tests;
mod render;
mod reservation;
#[cfg(not(target_arch = "wasm32"))]
mod stack;
mod staged;
mod stats_pump;
mod stream;
#[cfg(test)]
mod test_seams;
mod txn;
mod worker;

pub use cancel_handle::CancelHandle;
pub use outcome::{Executed, ExecutionFailure};
pub use stream::StreamEvent;
pub(crate) use txn::TxnSlot;
#[cfg(test)]
pub(crate) use txn::{BatchCommitAction, Terminates, TxnHealth, TxnKind, TxnMode};

/// Test hook for the processing-memory load test (ADR-0333). Unset in
/// production, so admission does not sleep. A positive value holds the
/// active-query slot before the statement runs, long enough for a second
/// session to overlap it.
fn admit_hold() {
    crate::token_budget::query_admit_hold();
}

/// Test hook for the processing-memory load test. Unset in production.
/// After a successful statement the process logs `logical-bytes <n>`, the
/// live graph meter ([`crate::Database::memory_usage`]).
fn log_logical_bytes_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("RELATE_LOG_LOGICAL_BYTES").ok().as_deref() == Some("1"))
}

fn log_logical_bytes(shared: &Shared) {
    if !log_logical_bytes_enabled() {
        return;
    }
    // A diagnostic hook: a handle that refuses a read guard says why on
    // stderr instead of logging the meter.
    let read = match shared.read_guard() {
        Ok(read) => read,
        Err(error) => {
            eprintln!("logical-bytes unavailable: {error}");
            return;
        }
    };
    eprintln!("logical-bytes {}", shared.total_used_bytes(&read));
}

/// A connection's access mode (ADR-0742): what the plan gate refuses.
/// `Read` refuses a write, read-write or schema statement — before any
/// work is done — with `Neo.ClientError.Statement.AccessMode`;
/// `Write` (the default) refuses nothing. A surface resolves the
/// effective mode per request, the way a statement budget is resolved
/// (ADR-0692), and hands it to [`Connection::set_access_mode`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AccessMode {
    /// The plan gate refuses every statement that would change the graph
    /// or the catalog — a data-write or schema clause anywhere in the
    /// plan (a writing `CALL { … }` body included), or a call to a
    /// writes-flagged built-in — before any work is done (ADR-0742).
    /// Reads run unchanged, including a read-only `CALL { … }` (whatever
    /// its metadata `type` says) and a store-registered procedure call.
    Read,
    /// No statement is refused by the access mode (the default).
    #[default]
    Write,
}

/// A connection sharing the database graph.
///
/// Reads pin `commit_ts` and capture schema under a short publication guard (ADR-0094). Writes execute on a
/// private overlay (ADR-0016); `commit_ts` is assigned at WAL append (ADR-0015).
/// Independent waiters share one `sync_all` (ADR-0019). Explicit transactions
/// (ADR-0028) pin one snapshot and hold the overlay until `commit` / `rollback`.
///
/// Each connection has a session namespace (ADR-0117 §2): the namespace its
/// statements run in when they carry no `USE` clause (ADR-0116 §3).
pub struct Connection {
    pub(crate) inner: Arc<Shared>,
    /// The connection's exclusive transaction / pipelined write-batch slot
    /// (ADR-0028, ADR-0642): idle, explicit transaction, armed batch, open
    /// batch, or unreported batch commit failure.
    pub(crate) txn: TxnSlot,
    /// ADR-0273: the authenticated principal a surface verified for this
    /// connection (the Bolt server sets it after a validated HELLO).
    /// Display-only: read by `dbms.showCurrentUser`; it confers no
    /// authorization. `None` on every surface with no notion of identity.
    pub(crate) principal: Option<String>,
    /// The session namespace — listed by type (ADR-0830), so a hidden one
    /// can never be the session's.
    pub(crate) namespace: ListedNamespace,
    /// ADR-0259: one 64 MiB worker for every query on this connection.
    /// `None` until the first query. Dropped (and joined) with the connection.
    #[cfg(not(target_arch = "wasm32"))]
    query_worker: Option<crate::query_worker::QueryWorker>,
    /// ADR-0504: the caller asserted this connection's calling thread
    /// carries the query worker's own stack budget
    /// ([`Self::assume_worker_stack_on_caller_thread`]), so statements take
    /// the connection-thread fast path: bounded-work plans run inline on
    /// the calling thread, and everything else escalates to the worker.
    /// wasm32 has no worker to bypass — every statement already runs on
    /// the caller's thread there — so the field does not exist there and
    /// the assertion method records nothing.
    #[cfg(not(target_arch = "wasm32"))]
    caller_stack_asserted: bool,
    /// The wall-clock budget of each statement on this connection
    /// (ADR-0692); `None` (the default) is no bound. The surfaces set it
    /// per statement from their policy and the request.
    statement_timeout: Option<relate_core::deadline::Limit>,
    /// The slot the running statement's token sits in, shared with every
    /// [`CancelHandle`] this connection handed out (ADR-0906). Created lazily
    /// when [`Self::cancel_handle`] is called.
    cancel_slot: std::sync::OnceLock<cancel_handle::CancelSlot>,
    /// Connection-owned cancel token reused when neither a cancel handle nor
    /// a timeout is active, avoiding per-statement `CancelToken` allocations.
    idle_cancel_token: CancelToken,
    /// The host's cancel flag, handed to every statement's token
    /// (ADR-0870). wasm32 only: a native caller holds the statement's
    /// `CancelToken` itself.
    #[cfg(target_arch = "wasm32")]
    cancel_signal: Option<relate_core::CancelSignal>,
    /// The connection's access mode (ADR-0742): while it is `Read`, the
    /// plan gate refuses every statement that would change the graph or
    /// the catalog — the write-attempt key, stated once in
    /// `gate::access_mode_gate_error`. A surface resolves the effective
    /// mode per request, like the statement budget; the default `Write`
    /// refuses nothing, so a surface that never sets it is unaffected.
    pub(crate) access_mode: AccessMode,
    /// Per-statement engine row cap (ADR-1044). `None` (the default) is
    /// uncapped.
    max_rows: Option<usize>,
    /// How many times this connection has spawned its worker. One across
    /// every later statement, including after a caught worker panic.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    worker_spawns: u32,
    /// How many statements the cache-hit inline route (ADR-0663) served
    /// on the calling thread — the route's own observable, so tests pin
    /// which statements it takes and which it leaves the worker.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    hit_inline_statements: u32,
}

mod dispatch;

use outcome::QueryOutcome;

/// A connection with no open transaction and no query worker yet.
pub(crate) fn fresh(inner: Arc<Shared>, namespace: ListedNamespace) -> Connection {
    Connection {
        inner,
        txn: TxnSlot::Idle,
        principal: None,
        namespace,
        #[cfg(not(target_arch = "wasm32"))]
        query_worker: None,
        #[cfg(not(target_arch = "wasm32"))]
        caller_stack_asserted: false,
        statement_timeout: None,
        cancel_slot: std::sync::OnceLock::new(),
        idle_cancel_token: CancelToken::new(),
        #[cfg(target_arch = "wasm32")]
        cancel_signal: None,
        access_mode: AccessMode::Write,
        max_rows: None,
        #[cfg(all(test, not(target_arch = "wasm32")))]
        worker_spawns: 0,
        #[cfg(all(test, not(target_arch = "wasm32")))]
        hit_inline_statements: 0,
    }
}

/// Parse a session namespace name (ADR-0117 §2). Names match
/// case-insensitively; an unknown or hidden (ADR-0830) name fails with
/// `DatabaseNotFound` and CE's live text `Graph not found: <name>`
/// (ADR-0146) — the one path both `Database::connect_namespace` and
/// `Connection::set_namespace` use.
pub(crate) fn parse_session_namespace(name: &str) -> Result<ListedNamespace> {
    Namespace::resolve(name).ok_or_else(|| ce_messages::database_does_not_exist(name))
}

/// Whether `error` is a retryable resource refusal (ADR-0333): the work
/// never ran or only read, so an explicit transaction that met it stays
/// open and the statement or commit may be retried. The one home of the
/// classification — the statement epilogue and the commit's re-check both
/// decode it here.
pub(super) fn is_retryable_refusal(error: &crate::Error) -> bool {
    matches!(
        error,
        crate::Error::ResourceLimit {
            retryable: true,
            ..
        }
    )
}

impl Connection {
    /// Set (or clear, with `None`) the authenticated principal for this
    /// connection (ADR-0273).
    ///
    /// The principal is **display-only**: it is reported as the `username`
    /// column of `dbms.showCurrentUser()` and confers no authorization —
    /// Relate has no engine-level access control. A surface should set
    /// it only with an identity it has itself verified (the Bolt server
    /// sets it after a validated HELLO); surfaces with no notion of
    /// identity never call it, and `dbms.showCurrentUser()` then reports
    /// the documented placeholder `'relate'`.
    ///
    /// ```
    /// use relate::{Database, Value};
    ///
    /// let db = Database::open(":memory:").unwrap();
    /// let mut conn = db.connect().unwrap();
    /// // No principal: the documented placeholder.
    /// let result = conn.query("CALL dbms.showCurrentUser()").unwrap();
    /// assert_eq!(result.rows[0][0], Value::String("relate".into()));
    /// // A verified principal is reported as `username`.
    /// conn.set_principal(Some("alice"));
    /// assert_eq!(conn.principal(), Some("alice"));
    /// let result = conn.query("CALL dbms.showCurrentUser()").unwrap();
    /// assert_eq!(result.rows[0][0], Value::String("alice".into()));
    /// // Clearing restores the placeholder.
    /// conn.set_principal(None);
    /// let result = conn.query("CALL dbms.showCurrentUser()").unwrap();
    /// assert_eq!(result.rows[0][0], Value::String("relate".into()));
    /// ```
    pub fn set_principal(&mut self, principal: Option<&str>) {
        self.principal = principal.map(str::to_string);
    }

    /// The principal set on this connection, if any (ADR-0273). See
    /// [`Self::set_principal`].
    pub fn principal(&self) -> Option<&str> {
        self.principal.as_deref()
    }

    /// Run this connection's statements on the calling thread when their
    /// plan is bounded work (ADR-0504, the follow-up to ADR-0233's
    /// connection-thread-waits-on-the-worker shape).
    ///
    /// **Precondition — the caller owns this guarantee:** every later call
    /// into this connection must happen on a thread whose stack carries
    /// the engine's own query-worker provision (64 MiB, ADR-0259), for the
    /// connection's remaining lifetime. Parse, lowering, planning and
    /// execution recurse proportionally to input nesting; on an asserted
    /// thread that recursion is exactly as safe as on the worker because
    /// it is the same stack budget with the same ADR-0257 depth-500
    /// margin. A caller that asserts from a smaller stack reintroduces the
    /// pre-ADR-0259 exposure for its own process — the engine cannot check
    /// a thread's stack size. A server spawning its connection threads
    /// with an explicit 64 MiB stack (the Bolt surface, ADR-0233) asserts
    /// once per session at connect; hosts that cannot promise the budget
    /// simply do not assert, and every statement runs on the worker as
    /// before.
    ///
    /// With the assertion set, a statement whose plan is bounded READ
    /// work — point and joined reads, catalog/admin commands, plain
    /// projections (the planner's `plan_is_bounded_work` classification,
    /// ADR-0504) — runs
    /// inline: no worker handoff, no context switches. Anything with
    /// data-proportional or unbounded-row potential (variable-length and
    /// quantified paths, `UNWIND`, `CALL {}`, procedures, `LOAD CSV`,
    /// pattern expressions) escalates to the worker, whose wait keeps a
    /// [`Heartbeat`](crate::Heartbeat) ticking for the statements that can
    /// outlive its interval (ADR-0312). A panicking statement is contained
    /// to a typed internal error on both paths, and cancellation behaves
    /// identically (ADR-0259's guarantees hold unchanged).
    ///
    /// On wasm32 there is no worker — statements already run on the
    /// caller's thread — so the assertion changes nothing there.
    ///
    /// ```
    /// use relate::{Database, Value};
    ///
    /// // The assertion is made from a thread that honestly carries the
    /// // budget — a spawned thread stacked with the engine's exported
    /// // constant, exactly how a serving connection thread is stacked.
    /// let db = Database::open(":memory:").unwrap();
    /// let out = std::thread::Builder::new()
    ///     .stack_size(relate::QUERY_WORKER_STACK_BYTES)
    ///     .spawn(move || {
    ///         let mut conn = db.connect().unwrap();
    ///         conn.assume_worker_stack_on_caller_thread();
    ///         // A bounded read runs on this very thread and answers
    ///         // exactly as it does on the worker.
    ///         let result = conn.query("RETURN 1 AS one").unwrap();
    ///         assert_eq!(result.rows[0][0], Value::Int(1));
    ///         // Escalating statements still answer — on the worker: the
    ///         // unbounded-row UNWIND, and every write.
    ///         let result = conn.query("UNWIND [1, 2] AS x RETURN x").unwrap();
    ///         assert_eq!(result.rows.len(), 2);
    ///         conn.query("CREATE (:N)").unwrap();
    ///     })
    ///     .unwrap();
    /// out.join().unwrap();
    /// ```
    pub fn assume_worker_stack_on_caller_thread(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.caller_stack_asserted = true;
        }
        // wasm32: no worker exists to bypass — every statement already
        // runs on the caller's thread, so nothing is recorded.
    }

    /// Bound each following statement on this connection to `limit`
    /// (ADR-0692): past it the statement is cancelled and fails with
    /// [`crate::Error::TimedOut`]. `None` (the default) is no bound.
    /// The caller chose the value, so a timeout reports the
    /// client-configuration code; a server policy's resolved answer goes
    /// through [`Self::set_statement_limit`].
    ///
    /// ```
    /// use std::time::Duration;
    /// let db = relate::Database::open(":memory:").unwrap();
    /// let mut conn = db.connect().unwrap();
    /// conn.set_statement_timeout(Some(Duration::from_secs(5)));
    /// assert!(conn.query("RETURN 1 AS n").is_ok());
    /// ```
    pub fn set_statement_timeout(&mut self, limit: Option<Duration>) {
        self.statement_timeout =
            limit
                .filter(|budget| !budget.is_zero())
                .map(|budget| relate_core::deadline::Limit {
                    budget,
                    requested: true,
                });
    }

    /// Bound each following statement on this connection to at most `limit`
    /// result rows (ADR-1044). `None` (the default) is uncapped; `Some(n)`
    /// stops streaming reads once `n` rows have been kept and a further row
    /// arrives, bounding result memory and setting
    /// [`QueryResult::truncated`] to `true` (`Some(0)` keeps zero rows and
    /// sets `truncated()` when at least one row is produced). Non-streaming
    /// statements (writes, breakers, explicit-transaction statements) still
    /// finish so writes never commit partially, and trim their delivered rows
    /// to `n`.
    ///
    /// ```
    /// let db = relate::Database::open(":memory:").unwrap();
    /// let mut conn = db.connect().unwrap();
    /// conn.set_max_rows(Some(2));
    /// assert_eq!(conn.max_rows(), Some(2));
    /// let r = conn.query("UNWIND range(1, 100) AS i RETURN i").unwrap();
    /// assert_eq!(r.rows.len(), 2);
    /// assert!(r.truncated());
    /// conn.set_max_rows(None);
    /// assert_eq!(conn.max_rows(), None);
    /// ```
    pub fn set_max_rows(&mut self, limit: Option<usize>) {
        self.max_rows = limit;
    }

    /// The per-statement row cap active on this connection (ADR-1044), or
    /// `None` when uncapped.
    pub fn max_rows(&self) -> Option<usize> {
        self.max_rows
    }

    /// Register (or, with `None`, clear) the host's cancel flag for every
    /// following statement on this connection (ADR-0870): a non-zero value
    /// in the shared flag ends the running statement with the ordinary
    /// cancellation error at its next poll. wasm32 only.
    #[cfg(target_arch = "wasm32")]
    pub fn set_cancel_signal(&mut self, signal: Option<relate_core::CancelSignal>) {
        self.cancel_signal = signal;
    }

    /// Snapshot of every cancellation source active on this connection — the
    /// one enumeration shared by [`Self::arm_polled_sources`] and
    /// [`Self::query_with_params`]'s idle-token reuse, so a new source lands
    /// in one place.
    fn polled_sources(&self) -> cancel_handle::PolledSourceSpec<'_> {
        cancel_handle::PolledSourceSpec {
            timeout: self.statement_timeout.map(|l| l.budget),
            cancel_slot: self.cancel_slot.get(),
            #[cfg(target_arch = "wasm32")]
            cancel_signal: self.cancel_signal.as_ref(),
        }
    }

    /// Arm everything that can end a statement from outside its poll: the
    /// host's cancel flag (ADR-0870), the statement deadline (ADR-0692) and the
    /// cancel handle's slot (ADR-0906).
    /// The one spelling every statement path calls — a query and a
    /// commit's deferred re-check alike — so a new source lands in one place.
    /// Hold the guard for the statement.
    pub(super) fn arm_polled_sources(&self, token: &CancelToken) -> cancel_handle::PolledSources {
        self.polled_sources().arm(token)
    }

    /// A handle that ends the statement running on this connection from
    /// any thread (ADR-0906). It shares a slot with the connection, so
    /// cancelling never takes the connection; clone it freely. See
    /// [`CancelHandle::cancel`] for what a cancel does and when it does
    /// nothing.
    pub fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::new(
            self.cancel_slot
                .get_or_init(cancel_handle::CancelSlot::default)
                .clone(),
        )
    }

    /// The flag set by [`Self::set_cancel_signal`].
    #[cfg(target_arch = "wasm32")]
    pub fn cancel_signal(&self) -> Option<&relate_core::CancelSignal> {
        self.cancel_signal.as_ref()
    }

    /// The statement-timeout error when `token`'s cancellation came from
    /// the connection's statement deadline (ADR-0692), `None` for a plain
    /// cancellation or no deadline: the one place a cancelled statement
    /// or commit becomes [`crate::Error::TimedOut`].
    pub(super) fn deadline_cause(&self, token: &CancelToken) -> Option<crate::Error> {
        match (token.timed_out(), self.statement_timeout) {
            (true, Some(limit)) => Some(crate::Error::timed_out(limit.budget, limit.requested)),
            _ => None,
        }
    }

    /// Rewrite `error`, when it is a cancellation the statement deadline
    /// caused, as the statement's own timeout ([`Self::deadline_cause`]).
    fn rewrite_deadline(&self, token: &CancelToken, error: &mut crate::Error) {
        if matches!(error, crate::Error::Cancelled) {
            if let Some(cause) = self.deadline_cause(token) {
                *error = cause;
            }
        }
    }

    /// Run `f` — a commit's own step, the statement deadline armed on
    /// `token` by the caller — with its cancellation rewritten as the
    /// statement's timeout, exactly as a query's is.
    pub(super) fn rewriting_deadline<T>(
        &self,
        token: &CancelToken,
        f: impl FnOnce() -> crate::Result<T>,
    ) -> crate::Result<T> {
        f().map_err(|mut error| {
            self.rewrite_deadline(token, &mut error);
            error
        })
    }

    /// [`Self::set_statement_timeout`] from a resolved
    /// [`relate_core::deadline::Limit`] (a surface's `TimeoutPolicy::resolve`
    /// answer): the one place the budget/requested split is owned.
    pub fn set_statement_limit(&mut self, limit: Option<relate_core::deadline::Limit>) {
        self.statement_timeout = limit.filter(|limit| !limit.budget.is_zero());
    }

    /// Refuse writes on this connection (ADR-0742): under
    /// [`AccessMode::Read`] the plan gate refuses a statement that would
    /// change the graph or the catalog — a data-write or schema clause
    /// anywhere in the plan (a writing `CALL { … }` body included,
    /// `EXPLAIN`/`PROFILE`-wrapped included) or a call to a
    /// writes-flagged built-in — before any work is done, with
    /// `Neo.ClientError.Statement.AccessMode`. A read-only subquery and a
    /// store-registered procedure call run: the gate keys on the mutation
    /// fact, never the result metadata's `type`.
    /// [`AccessMode::Write`] (the default) refuses nothing.
    ///
    /// A surface resolves the effective mode per request — the mode a
    /// transaction's `BEGIN` carried while the transaction is open, the
    /// request's own otherwise — and hands the answer here, the same
    /// per-request resolution as the statement budget (ADR-0692). A
    /// caller that never sets it keeps the default.
    ///
    /// ```
    /// # use relate::{AccessMode, Database};
    /// let db = Database::open(":memory:").unwrap();
    /// let mut conn = db.connect().unwrap();
    /// conn.set_access_mode(AccessMode::Read);
    /// let refused = conn.query("CREATE (:N)").unwrap_err();
    /// assert!(refused.to_string().contains("read access mode"));
    /// assert_eq!(conn.query("RETURN 1 AS n").unwrap().rows.len(), 1);
    /// ```
    pub fn set_access_mode(&mut self, mode: AccessMode) {
        self.access_mode = mode;
    }

    /// The connection's access mode (ADR-0742) as armed by
    /// [`Self::set_access_mode`] or a scoped arm — not including a
    /// read-only transaction's narrowing ([`Self::begin_read_only`]).
    pub fn access_mode(&self) -> AccessMode {
        self.access_mode
    }

    /// Run `f` with this connection armed [`AccessMode::Read`] for the scope
    /// alone (ADR-0887): every statement `f` runs is refused at admission,
    /// before any work, with the AccessMode error if it would change the
    /// graph or the catalog. The previous mode is put back on every exit,
    /// an unwind included. It narrows and never widens — a connection already
    /// armed read stays read inside and after the scope.
    ///
    /// ```
    /// # use relate::{AccessMode, Database};
    /// let db = Database::open(":memory:").unwrap();
    /// let mut conn = db.connect().unwrap();
    /// let refused = conn.with_read_only(|c| c.query("CREATE (:N)").unwrap_err());
    /// assert!(refused.to_string().contains("read access mode"));
    /// assert_eq!(conn.access_mode(), AccessMode::Write);
    /// conn.query("CREATE (:N)").unwrap();
    /// ```
    pub fn with_read_only<T>(&mut self, f: impl FnOnce(&mut Connection) -> T) -> T {
        self.with_access_mode(Some(AccessMode::Read), f)
    }

    /// The mode a statement's admission gate reads: the connection's own,
    /// narrowed to read while a read-only transaction is open (ADR-0887).
    pub(crate) fn effective_access_mode(&self) -> AccessMode {
        if self.txn_is_read_only() {
            AccessMode::Read
        } else {
            self.access_mode
        }
    }

    /// Run `f` with `mode` armed (`None` arms nothing), then put the previous mode back whatever
    /// `f` returned — the one home of the per-call arm-and-restore (the
    /// state it overrides lives here), so no caller restores by hand.
    pub(crate) fn with_access_mode<T>(
        &mut self,
        mode: Option<AccessMode>,
        f: impl FnOnce(&mut Connection) -> T,
    ) -> T {
        let Some(mode) = mode else {
            return f(self);
        };
        /// Puts the previous mode back on every exit, an unwind included.
        struct Restore<'a> {
            conn: &'a mut Connection,
            previous: AccessMode,
        }
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                self.conn.access_mode = self.previous;
            }
        }
        let previous = std::mem::replace(&mut self.access_mode, mode);
        let guard = Restore {
            conn: self,
            previous,
        };
        f(&mut *guard.conn)
    }

    /// The statement budget set by [`Self::set_statement_timeout`].
    pub fn statement_timeout(&self) -> Option<Duration> {
        self.statement_timeout.map(|l| l.budget)
    }

    pub fn query(&mut self, cypher: &str) -> Result<QueryResult> {
        self.query_with_params(cypher, BTreeMap::new())
    }

    pub fn execute(&mut self, cypher: &str) -> Result<QueryResult> {
        self.query(cypher)
    }

    /// The session namespace this connection's statements run in when they
    /// carry no `USE` clause (ADR-0117 §2), typed (ADR-0147):
    /// `Namespace::Neo4j` or `Namespace::System` — never a hidden
    /// namespace (ADR-0830).
    pub fn namespace(&self) -> Namespace {
        self.namespace.namespace()
    }

    /// Change the session namespace (ADR-0117 §2). Names match
    /// case-insensitively; an unknown name fails with `DatabaseNotFound`
    /// (`Graph not found: <name>`, ADR-0146), and a hidden namespace
    /// (ADR-0830: `system_ontologies`) fails the same way. A session
    /// namespace changes only between transactions (ADR-0116 §5): while an
    /// explicit transaction is open this fails with `Cannot change the
    /// namespace while a transaction is open.`
    ///
    /// ```
    /// # use relate::{Database, Namespace};
    /// let db = Database::open(":memory:").unwrap();
    /// let mut conn = db.connect().unwrap();
    /// assert_eq!(conn.namespace(), Namespace::Neo4j);
    /// conn.set_namespace("SYSTEM").unwrap();
    /// assert_eq!(conn.namespace(), Namespace::System);
    /// conn.begin().unwrap();
    /// assert!(conn.set_namespace("neo4j").is_err());
    /// conn.rollback().unwrap();
    /// conn.set_namespace("neo4j").unwrap();
    /// ```
    pub fn set_namespace(&mut self, name: &str) -> Result<()> {
        if self.in_transaction() {
            return Err(ce_messages::namespace_change_in_transaction());
        }
        let namespace = parse_session_namespace(name)?;
        self.inner.check_healthy()?;
        self.namespace = namespace;
        Ok(())
    }

    /// Local id for a pulled remote element if it still exists (ADR-0080).
    ///
    /// A poisoned/fenced handle is a typed error, distinct from a missing
    /// mapping (ADR-0099).
    pub fn pull_lookup(
        &self,
        source: &str,
        kind: PullKind,
        remote_id: &str,
    ) -> Result<Option<i64>> {
        let read = self.inner.read_guard()?;
        let graph = self.inner.graph.get(&read);
        let Some(local) = graph.pull_identity_get(source, kind, remote_id) else {
            return Ok(None);
        };
        Ok(self.pull_local_alive(graph, kind, local).then_some(local))
    }

    pub(super) fn overlay_scratch(
        &self,
    ) -> Option<&std::cell::RefCell<relate_executor::WriteScratch>> {
        self.txn.open().map(|txn| &txn.scratch)
    }

    fn pull_local_alive(&self, graph: &crate::engines::LiveQuery, kind: PullKind, id: i64) -> bool {
        let view = self.statement_view(graph, self.overlay_scratch());
        match kind {
            PullKind::Node => view.node_exists(id),
            PullKind::Rel => view.rel_exists(id),
        }
    }

    /// Record a pull identity mapping in the in-memory index — load-scoped
    /// state, never persisted (ADR-0158).
    pub fn pull_bind(
        &mut self,
        source: String,
        kind: PullKind,
        remote_id: String,
        local_id: i64,
    ) -> Result<()> {
        // Every read of the cell takes a witness: the read guard keeps a
        // Follow-mode reload's `replace` from swapping the graph out from
        // under this access.
        let read = self.inner.read_guard()?;
        // Writes the shared in-memory index outside any transaction: the
        // map is load-scoped metadata (ADR-0158), and pull_lookup filters
        // dead local ids on read (pull_local_alive), so a rolled-back
        // transaction can never be aliased through it.
        self.inner
            .graph
            .get(&read)
            .pull_identity_put(source, kind, remote_id, local_id);
        Ok(())
    }

    /// wasm32 has no worker to dispatch to: the statement runs on this
    /// thread through the one `run_query` body, so there is nothing to
    /// wait for and a heartbeat can never be due (ADR-0312) — the twin of
    /// `dispatch_plan_only`'s wasm arm (plan.rs), and the target the
    /// mode-free
    /// `run_cancellable` calls on every architecture.
    #[cfg(target_arch = "wasm32")]
    fn dispatch_query(
        &mut self,
        cypher: &str,
        params: BTreeMap<String, Value>,
        token: &CancelToken,
        _heartbeat: Option<Heartbeat<'_>>,
        stream: Option<&mut stream::ConsumerStream<'_>>,
    ) -> QueryOutcome {
        self.run_query(cypher, params, token, stream)
    }

    pub fn query_with_params(
        &mut self,
        cypher: &str,
        params: BTreeMap<String, Value>,
    ) -> Result<QueryResult> {
        let token = if self.polled_sources().is_empty() {
            self.idle_cancel_token.clone()
        } else {
            CancelToken::new()
        };
        let result = self.query_collecting(cypher, params, &token);
        if self.idle_cancel_token.is_cancelled() {
            self.idle_cancel_token = CancelToken::new();
        }
        result
    }

    /// Like [`Self::query_with_params`], but the query can be stopped by
    /// another thread through `token` (ADR-0111).
    ///
    /// The token is checked at row-production points and inside the
    /// executor's long loops. Once cancelled the query returns
    /// `Error::Cancelled`, whose message is `"query cancelled"`, and the
    /// connection remains usable: a later query on it runs normally. `query`
    /// and `query_with_params` keep their signatures and run with a token
    /// that is never cancelled.
    ///
    /// ```
    /// use std::collections::BTreeMap;
    /// use relate::{CancelToken, Database};
    ///
    /// let db = Database::open(":memory:").unwrap();
    /// let mut conn = db.connect().unwrap();
    /// let token = CancelToken::new();
    /// // An uncancelled token lets the query run to completion.
    /// let result = conn
    ///     .query_with_params_cancellable("RETURN 1 AS one", BTreeMap::new(), token.clone())
    ///     .unwrap();
    /// assert_eq!(result.rows[0][0], relate::Value::Int(1));
    /// // `cancel()` flips the flag shared by every clone.
    /// token.cancel();
    /// assert!(token.is_cancelled());
    /// ```
    pub fn query_with_params_cancellable(
        &mut self,
        cypher: &str,
        params: BTreeMap<String, Value>,
        token: CancelToken,
    ) -> Result<QueryResult> {
        self.query_collecting(cypher, params, &token)
    }

    /// Shared worker-thread wrapper for every query entry point: the
    /// cancellable and non-cancellable ones, and the staged one
    /// (`Connection::query_staged`, ADR-0319) that also takes the waiting
    /// caller's heartbeat (ADR-0312).
    pub(crate) fn run_cancellable(
        &mut self,
        cypher: &str,
        params: BTreeMap<String, Value>,
        token: &CancelToken,
        heartbeat: Option<Heartbeat<'_>>,
        stream: Option<&mut stream::ConsumerStream<'_>>,
    ) -> Result<Executed> {
        // ADR-0259: parse, front-end lowering/validation, planning, and
        // execution all recurse proportionally to input nesting, so the
        // whole query runs on this connection's 64 MiB worker. The worker
        // is spawned on the first query and reused after that. The calling
        // thread's stack size is irrelevant; a worker panic or a spawn
        // failure surfaces as a typed internal error — never an abort,
        // never a fallback to the caller's stack.
        //
        // ADR-0504: the dispatch entry (`dispatch_query`) picks the path —
        // the fast path for a connection whose caller asserted the
        // worker's own stack budget, the worker body for every other — so
        // this shared epilogue stays mode-free.
        let _armed = self.arm_polled_sources(token);
        let mut outcome = self.dispatch_query(cypher, params, token, heartbeat, stream);
        // The deadline's cause rewrites the cancellation, whether the
        // statement failed outright or as a staged execution failure.
        if let Some(error) = outcome.error_mut() {
            self.rewrite_deadline(token, error);
        }
        if outcome.produced_rows() {
            log_logical_bytes(&self.inner);
        }
        // An outcome that produced rows, or a retryable admission refusal
        // that never ran the statement (ADR-0333), leaves an explicit
        // transaction usable. Every other outcome fails it, including
        // a worker panic that may have left the scratch unknown, so a
        // rollback is required. Ordinary query errors already failed it
        // inside `run_query`; this is then a no-op.
        if !outcome.produced_rows() && !outcome.is_retryable_refusal() {
            self.fail_txn();
        }
        // An already admitted read owns a pin to the last safe snapshot and
        // may finish even if a later physical publication poisons the handle.
        if !outcome.admitted {
            self.inner.check_healthy()?;
        }
        outcome.into_positioned(cypher)
    }
}
