//! Logical workspace charging. The logical workspace is the owned resident
//! memory a query holds, measured in logical bytes. The pool reserves that
//! memory in [`CHARGE_QUANTUM_BYTES`] steps, so every reservation and every
//! receipt peak is a multiple of the quantum. Receipts report that peak and
//! carry no schedule name. With no ledger installed, every charge is a
//! no-op so admission can stay off.

use std::cell::Cell;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::{Error, Result};

/// The reservation quantum. Owned workspace is charged in whole quanta, so
/// one quantum is the smallest non-zero reservation.
pub const CHARGE_QUANTUM_BYTES: u64 = 4096;
/// Every admitted statement reserves at least this many logical bytes.
pub const PEAK_ADMISSION_FLOOR: u64 = CHARGE_QUANTUM_BYTES;
/// New admissions leave this fraction of the pool for queries already
/// running. `capacity / ADMISSION_TAIL_DIVISOR` is the tail.
pub const ADMISSION_TAIL_DIVISOR: u64 = 8;

/// Why a receipt was closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenOutcome {
    Success,
    CapacityExceeded,
}

impl TokenOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::CapacityExceeded => "capacity-exceeded",
        }
    }
}

/// Peak logical workspace recorded for a plan. `PROFILE` fills this from
/// the receipt. Admission does not estimate it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenEstimate {
    /// High-water mark of the owned resident workspace, in logical bytes.
    pub peak_logical_bytes: u64,
}

/// Logical workspace bytes a statement actually held at its high-water mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionReceipt {
    /// High-water mark of the owned resident workspace, in logical bytes.
    pub peak_logical_bytes: u64,
    pub outcome: TokenOutcome,
}

impl ExecutionReceipt {
    pub fn empty(outcome: TokenOutcome) -> Self {
        Self {
            peak_logical_bytes: 0,
            outcome,
        }
    }
}

/// Reserved logical bytes for `bytes` of owned workspace. Zero bytes is zero.
/// Any positive size rounds up to the next whole quantum, at least one.
pub fn rounded_logical_bytes(bytes: u64) -> u64 {
    if bytes == 0 {
        0
    } else {
        bytes
            .div_ceil(CHARGE_QUANTUM_BYTES)
            .saturating_mul(CHARGE_QUANTUM_BYTES)
    }
}

/// Tokens a new admission must leave free. Running growth may spend them.
pub fn admission_tail(capacity: u64) -> u64 {
    capacity / ADMISSION_TAIL_DIVISOR
}

/// Grows and releases the process-wide peak reservation.
pub trait PeakPool: Send + Sync {
    fn try_grow(&self, extra: u64) -> bool;
    fn release(&self, amount: u64);
}

/// Outcome of [`TokenLedger::reaccount_inner`] before the caller decides
/// whether a capacity refusal latches the ledger's sticky error.
enum ReaccountFailure {
    Sticky(Error),
    CapacityExceeded,
}

/// Zero-overhead unbounded pool used by [`TokenLedger::unbounded`] when
/// `PROFILE` tracks working-set peaks without an admission limit (ADR-0871).
struct UnboundedPool;

impl PeakPool for UnboundedPool {
    fn try_grow(&self, _extra: u64) -> bool {
        true
    }

    fn release(&self, _amount: u64) {}
}

/// One active clause's working-set peak frame (ADR-0871): tracks the high-water
/// mark of `current_bytes` above `entry_bytes` while the clause executes, so an
/// upstream breaker's live output is not attributed to a downstream streamed
/// operator. Keyed by monotonic `id` so scoped parallel workers sharing one
/// ledger can never close another thread's frame.
struct ClausePeakScope {
    id: u64,
    entry_bytes: u64,
    peak_delta: u64,
}

/// Mutable accounting state guarded by [`TokenLedger::state`] so scoped
/// parallel workers can share the coordinator's ledger safely.
struct LedgerState {
    /// Owned workspace still retained.
    current_bytes: u64,
    /// Highest `current_bytes` reached. A shrink does not lower it.
    peak_bytes: u64,
    /// `peak_bytes` rounded to the quantum. The receipt reports this.
    peak_reserved: u64,
    /// Logical bytes reserved in the pool. The admission cost is a floor
    /// until the live workspace passes it. After that this follows the live
    /// workspace.
    held: u64,
    sticky: Option<Error>,
    /// The processing-memory calibration hook pauses at most once per
    /// statement. It is inert unless RELATE_PEAK_HOLD_MS is set.
    peak_hold_done: bool,
    /// Monotonic id allocator for [`ClausePeakScope`] frames.
    next_scope_id: u64,
    /// Active profiled-clause scopes (empty when PROFILE is off).
    clause_scopes: Vec<ClausePeakScope>,
}

/// Installed on the query worker for one admitted statement.
pub struct TokenLedger {
    /// Logical bytes reserved at admission. A floor only until the live
    /// workspace passes it.
    admitted: u64,
    capacity: u64,
    pool: Arc<dyn PeakPool>,
    state: Mutex<LedgerState>,
}

impl fmt::Debug for TokenLedger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.lock_state();
        f.debug_struct("TokenLedger")
            .field("current_bytes", &state.current_bytes)
            .field("peak_bytes", &state.peak_bytes)
            .field("peak_reserved", &state.peak_reserved)
            .field("held", &state.held)
            .field("admitted", &self.admitted)
            .field("capacity", &self.capacity)
            .field("sticky", &state.sticky)
            .field("peak_hold_done", &state.peak_hold_done)
            .finish_non_exhaustive()
    }
}

impl TokenLedger {
    pub fn new(capacity: u64, reserved: u64, pool: Arc<dyn PeakPool>) -> Self {
        Self {
            admitted: reserved,
            capacity,
            pool,
            state: Mutex::new(LedgerState {
                current_bytes: 0,
                peak_bytes: 0,
                peak_reserved: 0,
                held: reserved,
                sticky: None,
                peak_hold_done: false,
                next_scope_id: 0,
                clause_scopes: Vec::new(),
            }),
        }
    }

    /// Tracking-only unbounded ledger installed for `PROFILE` statements when
    /// no admission pool is active (ADR-0871). Never refuses growth.
    pub fn unbounded() -> Self {
        Self::new(u64::MAX, 0, Arc::new(UnboundedPool))
    }

    /// Exact unrounded high-water mark of `current_bytes` across the statement
    /// (ADR-0871).
    fn peak_working_set_bytes(&self) -> u64 {
        self.lock_state().peak_bytes
    }

    fn lock_state(&self) -> MutexGuard<'_, LedgerState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn receipt_locked(state: &LedgerState, outcome: TokenOutcome) -> ExecutionReceipt {
        ExecutionReceipt {
            peak_logical_bytes: state.peak_reserved,
            outcome,
        }
    }

    /// The peak logical bytes reserved so far: the quantum-rounded peak a
    /// receipt reports, asked of the ledger directly.
    pub fn peak_logical_bytes(&self) -> u64 {
        self.lock_state().peak_reserved
    }

    pub fn receipt(&self, outcome: TokenOutcome) -> ExecutionReceipt {
        let state = self.lock_state();
        Self::receipt_locked(&state, outcome)
    }

    fn refuse_locked(
        state: &mut LedgerState,
        name: &'static str,
        limit: u64,
        retryable: bool,
        outcome: TokenOutcome,
    ) -> Error {
        let receipt = Self::receipt_locked(state, outcome);
        let error = Error::resource_limit_with_receipt(name, limit, retryable, receipt);
        if state.sticky.is_none() {
            state.sticky = Some(error.clone());
        }
        error
    }

    /// Logical bytes the pool should hold for `bytes` of current workspace.
    ///
    /// The admission cost stays reserved until the live workspace passes
    /// it. After a successful measurement above that cost, the pool
    /// follows the live workspace, including below the original
    /// reservation. The receipt peak does not follow it down.
    fn reservation_for(&self, peak_reserved: u64, bytes: u64) -> u64 {
        let live = rounded_logical_bytes(bytes);
        if peak_reserved > self.admitted {
            live
        } else {
            live.max(self.admitted)
        }
    }

    /// Move the current workspace from `from` bytes to `to` bytes.
    ///
    /// Growth checks the extra tokens against the shared pool. A refusal
    /// leaves the ledger untouched. A shrink releases tokens down to the
    /// admission reservation until the live workspace has passed it, and
    /// does not lower the receipt, including after a sticky error.
    fn reaccount(&self, from: u64, to: u64) -> Result<()> {
        let mut state = self.lock_state();
        match self.reaccount_inner(&mut state, from, to) {
            Ok(()) => Ok(()),
            Err(ReaccountFailure::Sticky(error)) => Err(error),
            Err(ReaccountFailure::CapacityExceeded) => Err(Self::refuse_locked(
                &mut state,
                Error::CONCURRENT_LOGICAL_WORKSPACE_LIMIT,
                self.capacity,
                true,
                TokenOutcome::CapacityExceeded,
            )),
        }
    }

    /// Speculatively move the current workspace from `from` bytes to `to`
    /// bytes without latching a sticky refusal error when the pool cannot
    /// grow. Returns `true` if the reservation succeeded, or `false` (leaving
    /// the ledger untouched) if the ledger is already sticky or the pool
    /// refused growth.
    fn try_reaccount(&self, from: u64, to: u64) -> bool {
        let mut state = self.lock_state();
        if state.sticky.is_some() && to > from {
            return false;
        }
        self.reaccount_inner(&mut state, from, to).is_ok()
    }

    fn reaccount_inner(
        &self,
        state: &mut LedgerState,
        from: u64,
        to: u64,
    ) -> std::result::Result<(), ReaccountFailure> {
        let current = state.current_bytes.saturating_sub(from).saturating_add(to);
        let peak = state.peak_bytes.max(current);
        let peak_reserved = rounded_logical_bytes(peak);
        let needed = self.reservation_for(state.peak_reserved, current);
        let raises_peak = peak_reserved > state.peak_reserved;
        let raises_hold = needed > state.held;
        if raises_peak || raises_hold {
            if let Some(error) = state.sticky.clone() {
                return Err(ReaccountFailure::Sticky(error));
            }
            if raises_hold && !self.pool.try_grow(needed - state.held) {
                return Err(ReaccountFailure::CapacityExceeded);
            }
        }
        if needed < state.held {
            self.pool.release(state.held - needed);
        }
        state.current_bytes = current;
        state.peak_bytes = peak;
        state.peak_reserved = state.peak_reserved.max(peak_reserved);
        state.held = needed;
        for scope in &mut state.clause_scopes {
            let delta = current.saturating_sub(scope.entry_bytes);
            if delta > scope.peak_delta {
                scope.peak_delta = delta;
            }
        }
        Ok(())
    }

    fn meter(&self) -> (u64, u64, u64) {
        let state = self.lock_state();
        (state.current_bytes, state.peak_bytes, state.held)
    }

    fn poll(&self) -> Result<()> {
        let state = self.lock_state();
        match state.sticky.clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn claim_peak_hold(&self, target: u64) -> Option<(u64, u64, u64)> {
        let mut state = self.lock_state();
        if state.peak_hold_done || state.held < target {
            return None;
        }
        state.peak_hold_done = true;
        Some((state.peak_reserved, state.held, state.peak_bytes))
    }
}

impl Drop for TokenLedger {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        if state.held > 0 {
            self.pool.release(state.held);
            state.held = 0;
        }
    }
}

thread_local! {
    static ACTIVE: Cell<*const TokenLedger> = const { Cell::new(std::ptr::null()) };
    /// True while [`with_ledger`] is active on this thread. A `PeakPool`
    /// callback that reenters the token API sees this and panics before
    /// attempting to re-lock [`TokenLedger::state`].
    static BORROWED: Cell<bool> = const { Cell::new(false) };
}

/// Clears [`BORROWED`] when `with_ledger` returns or unwinds, so a panic
/// inside `try_grow` or `release` does not stick the thread.
struct BorrowGuard;

impl Drop for BorrowGuard {
    fn drop(&mut self) {
        BORROWED.with(|borrowed| borrowed.set(false));
    }
}

/// Run `f` with `ledger` installed as this thread's active token ledger, then
/// restore the previously active ledger (or none), on return and on unwind.
///
/// The install is scoped to the closure: the restoring drop guard is private,
/// so it can neither be forgotten nor dropped out of order, and the `&mut`
/// borrow of `ledger` lasts exactly as long as `f` runs. The thread-local
/// slot therefore never holds a pointer to a ledger that has been dropped.
///
/// ```
/// use relate_core::tokens::{with_installed_ledger, workspace_accounting, TokenLedger};
///
/// let mut ledger = TokenLedger::unbounded();
/// assert!(!workspace_accounting());
/// let seen = with_installed_ledger(&mut ledger, workspace_accounting);
/// assert!(seen);
/// assert!(!workspace_accounting());
/// ```
///
/// The ledger cannot be dropped while the closure runs:
///
/// ```compile_fail,E0505
/// use relate_core::tokens::{with_installed_ledger, TokenLedger};
///
/// let mut ledger = TokenLedger::unbounded();
/// with_installed_ledger(&mut ledger, || drop(ledger));
/// ```
///
/// Nor can it be used through its own handle while it is installed, which
/// would alias the pointer parked in the thread-local slot:
///
/// ```compile_fail,E0502
/// use relate_core::tokens::{with_installed_ledger, TokenLedger};
///
/// let mut ledger = TokenLedger::unbounded();
/// with_installed_ledger(&mut ledger, || {
///     let _ = ledger.peak_logical_bytes();
/// });
/// ```
pub fn with_installed_ledger<R>(ledger: &mut TokenLedger, f: impl FnOnce() -> R) -> R {
    let _restore = ResetActive(ACTIVE.with(|slot| slot.replace(std::ptr::from_ref(ledger))));
    f()
}

/// [`with_installed_ledger`] for a statement that may own no ledger: with
/// `None` the thread's active ledger is left as it is.
pub fn with_optional_ledger<R>(ledger: Option<&mut TokenLedger>, f: impl FnOnce() -> R) -> R {
    match ledger {
        Some(ledger) => with_installed_ledger(ledger, f),
        None => f(),
    }
}

/// Borrowed handle to the coordinator's active [`TokenLedger`], safe to pass
/// into `std::thread::scope` workers so worker-local [`WorkspaceCharge`]
/// reservations charge the same ledger concurrently.
#[derive(Clone, Copy)]
pub struct WorkerLedgerRef<'a>(&'a TokenLedger);

/// Capture a [`WorkerLedgerRef`] for the currently active ledger (if any) and
/// pass it to `f`. Because the reference's lifetime is scoped to `f`,
/// `std::thread::scope` workers spawned inside `f` cannot outlive `f`.
///
/// # Safety
/// The caller must guarantee that the [`with_installed_ledger`] scope that
/// installed the active ledger on the current thread does not end before `f`
/// returns (for example, `f` does not own or drop that ledger).
pub unsafe fn with_active_ledger_scope<R>(f: impl FnOnce(Option<WorkerLedgerRef<'_>>) -> R) -> R {
    if BORROWED.with(Cell::get) {
        panic!("token ledger reentered during active PeakPool callback");
    }
    let ptr = ACTIVE.with(Cell::get);
    if ptr.is_null() {
        return f(None);
    }
    // SAFETY: Caller guarantees the `with_installed_ledger` scope that
    // installed `ptr` outlives `f`; `TokenLedger` is `Sync`, `BORROWED` is false on this
    // thread, and `WorkerLedgerRef<'_>` cannot escape `f`.
    let ledger = unsafe { &*ptr };
    f(Some(WorkerLedgerRef(ledger)))
}

/// Private drop guard ensuring [`with_worker_ledger`] and [`with_installed_ledger`] always restores the
/// worker thread's prior `ACTIVE` pointer, even on unwind. Because this type
/// is never exposed publicly, callers cannot `mem::forget` it to leak a
/// dangling pointer into TLS.
struct ResetActive(*const TokenLedger);

impl Drop for ResetActive {
    fn drop(&mut self) {
        ACTIVE.with(|slot| slot.set(self.0));
    }
}

/// Install a coordinator's [`WorkerLedgerRef`] on this worker thread for the
/// duration of `f`, unconditionally restoring the prior TLS slot on return or
/// unwind.
pub fn with_worker_ledger<R>(ledger: Option<WorkerLedgerRef<'_>>, f: impl FnOnce() -> R) -> R {
    let ptr = ledger.map_or(std::ptr::null(), |r| std::ptr::from_ref(r.0));
    let _reset = ResetActive(ACTIVE.with(|slot| slot.replace(ptr)));
    f()
}

fn with_ledger<T>(f: impl FnOnce(&TokenLedger) -> T) -> Option<T> {
    ACTIVE.with(|slot| {
        let ptr = slot.get();
        if ptr.is_null() {
            return None;
        }
        if BORROWED.with(|borrowed| borrowed.replace(true)) {
            panic!("token ledger reentered while its exclusive borrow is live");
        }
        let _guard = BorrowGuard;
        // SAFETY: `with_installed_ledger` (or `with_worker_ledger` inside
        // `with_active_ledger_scope`) holds the ledger borrowed for the whole
        // scope, and its private guard restores the previous pointer before
        // that borrow can end, so `ptr` is non-dangling. `TokenLedger`
        // synchronizes all mutable fields behind its internal `Mutex`, and
        // `BORROWED` catches same-thread reentrant `PeakPool` callbacks before
        // locking.
        Some(f(unsafe { &*ptr }))
    })
}

fn reaccount(from: u64, to: u64) -> Result<()> {
    match with_ledger(|ledger| ledger.reaccount(from, to)) {
        Some(result) => result,
        None => Ok(()),
    }
}

/// True while this thread has a token ledger installed. Workspace walks are
/// skipped when this is false, so admission-off execution does not pay for
/// a reservation it will not keep.
pub fn workspace_accounting() -> bool {
    ACTIVE.with(|slot| !slot.get().is_null())
}

/// Whether the active ledger enforces a finite workspace capacity cap (an
/// admission-capped ledger, not PROFILE's tracking-only unbounded ledger).
pub fn workspace_budget_enforced() -> bool {
    with_ledger(|ledger| ledger.capacity < u64::MAX).unwrap_or(false)
}

/// Owning handle for one clause-scoped working-set peak window on the active
/// ledger (ADR-0871). Thread-affine (`!Send`, `!Sync`): must be closed on the
/// thread whose active ledger opened it. Call [`Self::finish`] to close the
/// window and read its high-water mark above entry baseline in logical bytes;
/// dropping without calling `finish` (for example on error or unwind) closes
/// the window cleanly. No-op when no ledger is installed.
#[must_use = "hold the handle or call finish; dropping it discards the window's peak"]
pub struct WorkingSetScope {
    id: Option<u64>,
    _thread_affine: std::marker::PhantomData<*const ()>,
}

impl WorkingSetScope {
    /// Close `id` on the active ledger. Returns `None` when no ledger is
    /// installed, `Some(Some(delta))` when the frame was found and popped, and
    /// `Some(None)` when a ledger is installed but the frame is missing.
    fn close_id(id: u64) -> Option<Option<u64>> {
        with_ledger(|ledger| {
            let mut state = ledger.lock_state();
            state
                .clause_scopes
                .iter()
                .rposition(|s| s.id == id)
                .map(|idx| state.clause_scopes.remove(idx).peak_delta)
        })
    }

    /// Close this window and return its peak working-set delta above entry
    /// baseline in logical bytes.
    pub fn finish(mut self) -> u64 {
        let Some(id) = self.id.take() else {
            return 0;
        };
        match Self::close_id(id) {
            None => 0,
            Some(Some(delta)) => delta,
            Some(None) => panic!("unbalanced WorkingSetScope::finish for id {id}"),
        }
    }
}

impl Drop for WorkingSetScope {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let closed = Self::close_id(id);
            debug_assert!(
                closed != Some(None) || std::thread::panicking(),
                "unbalanced WorkingSetScope drop for id {id}"
            );
        }
    }
}

/// Begin a clause-scoped working-set peak window on the active ledger
/// (ADR-0871). Returns an owning [`WorkingSetScope`] handle; no-op when no
/// ledger is installed.
pub fn enter_working_set_scope() -> WorkingSetScope {
    let id = with_ledger(|ledger| {
        let mut state = ledger.lock_state();
        state.next_scope_id = state.next_scope_id.wrapping_add(1);
        let id = state.next_scope_id;
        let entry_bytes = state.current_bytes;
        state.clause_scopes.push(ClausePeakScope {
            id,
            entry_bytes,
            peak_delta: 0,
        });
        id
    });
    WorkingSetScope {
        id,
        _thread_affine: std::marker::PhantomData,
    }
}

/// Read the active ledger's exact unrounded statement-wide peak working-set
/// bytes (ADR-0871). Returns `0` when no ledger is installed.
pub fn current_statement_peak_working_set_bytes() -> u64 {
    with_ledger(TokenLedger::peak_working_set_bytes).unwrap_or(0)
}

/// Reservation for one owned workspace structure. Drop releases it.
/// A no-op when token admission is off.
#[derive(Debug)]
pub struct WorkspaceCharge {
    bytes: u64,
}

/// The smallest step of a charged buffer growth, in bytes.
const CHARGED_FIRST_STEP_BYTES: usize = 1024;

/// The capacity a charged buffer of capacity `old` grows to so it can hold
/// `needed` bytes: a doubling, or the next power of two that holds one large
/// write, never below [`CHARGED_FIRST_STEP_BYTES`]. A caller with its own
/// bound clamps the result to it.
pub fn charged_growth_target(old: usize, needed: usize) -> usize {
    old.saturating_mul(2)
        .max(CHARGED_FIRST_STEP_BYTES)
        // Past the address space no allocation exists: saturate, and the
        // allocator's refusal is the caller's `Allocation`.
        .max(needed.checked_next_power_of_two().unwrap_or(usize::MAX))
}

/// Why a charged buffer could not grow ([`WorkspaceCharge::grow_buffer`]):
/// the charge was refused (the ledger's own typed error, carried verbatim)
/// or the allocator declined the granted bytes. Neutral facts: the caller
/// renders its own text.
#[derive(Debug)]
pub enum GrowthRefused {
    Charge(Error),
    Allocation { bytes: usize },
}

impl WorkspaceCharge {
    pub fn empty() -> Self {
        Self { bytes: 0 }
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Reserve `bytes`. Zero does not touch the ledger, so an empty
    /// structure does not replace the pre-execution estimate.
    pub fn retain(bytes: u64) -> Result<Self> {
        if bytes == 0 {
            return Ok(Self::empty());
        }
        reaccount(0, bytes)?;
        Ok(Self { bytes })
    }

    /// Move this charge to `bytes`. A refusal leaves the previous size.
    pub fn resize(&mut self, bytes: u64) -> Result<()> {
        if bytes == self.bytes {
            return Ok(());
        }
        reaccount(self.bytes, bytes)?;
        self.bytes = bytes;
        Ok(())
    }

    /// Reserve `bytes()` only while a ledger is installed. The closure is
    /// not called when admission is off.
    pub fn retain_with(bytes: impl FnOnce() -> u64) -> Result<Self> {
        if !workspace_accounting() {
            return Ok(Self::empty());
        }
        Self::retain(bytes())
    }

    /// Speculatively reserve `bytes()` only while a ledger is installed.
    /// Returns `None` without latching a sticky refusal on the ledger when
    /// the pool cannot accommodate the growth, allowing optional
    /// optimizations to fall back to a smaller representation.
    pub fn try_retain_with(bytes: impl FnOnce() -> u64) -> Option<Self> {
        if !workspace_accounting() {
            return Some(Self::empty());
        }
        let bytes = bytes();
        if bytes == 0 {
            return Some(Self::empty());
        }
        let ok = with_ledger(|ledger| ledger.try_reaccount(0, bytes)).unwrap_or(true);
        ok.then_some(Self { bytes })
    }

    /// Grow this charge by `by` bytes only while a ledger is installed —
    /// the running total of a structure read piece by piece, each piece
    /// reserved as it is read.
    pub fn grow(&mut self, by: u64) -> Result<()> {
        if !workspace_accounting() {
            return Ok(());
        }
        self.resize(self.bytes.saturating_add(by))
    }

    /// Grow a buffer's allocation from `old` to `target` bytes, accounting
    /// before the memory is taken — the one charged-growth policy. The copy's
    /// transient (the old and the new buffer coexist) is charged in full for
    /// the reallocation, then the charge settles at the capacity `reserve`
    /// reports it was granted; an allocation `reserve` declines rolls the
    /// charge back to `old`. `base` is what the charge held before the buffer
    /// (the buffer's own share is charged on top of it).
    ///
    /// `reserve` performs the allocation and answers the granted capacity,
    /// or `None` when the allocator declined. Pick `target` with
    /// [`charged_growth_target`].
    pub fn grow_buffer(
        &mut self,
        base: u64,
        old: usize,
        target: usize,
        reserve: impl FnOnce() -> Option<usize>,
    ) -> std::result::Result<(), GrowthRefused> {
        let mut settle = |bytes: usize| {
            self.resize(base.saturating_add(bytes as u64))
                .map_err(GrowthRefused::Charge)
        };
        settle(old.saturating_add(target))?;
        let Some(granted) = reserve() else {
            settle(old)?;
            return Err(GrowthRefused::Allocation { bytes: target });
        };
        settle(granted)
    }

    /// Move this charge to `bytes()` only while a ledger is installed.
    pub fn resize_with(&mut self, bytes: impl FnOnce() -> u64) -> Result<()> {
        if !workspace_accounting() {
            return Ok(());
        }
        self.resize(bytes())
    }

    /// Leave this charge accounted in the active ledger. The ledger then
    /// owns the reservation and releases it when the ledger itself drops.
    pub fn transfer_to_ledger(mut self) {
        self.bytes = 0;
    }
}

impl Drop for WorkspaceCharge {
    fn drop(&mut self) {
        if self.bytes > 0 {
            let _ = reaccount(self.bytes, 0);
            self.bytes = 0;
        }
    }
}

/// Current workspace bytes, high-water bytes, and pool tokens held.
pub fn workspace_meter() -> Option<(u64, u64, u64)> {
    with_ledger(TokenLedger::meter)
}

/// Remaining logical bytes available under the active ledger's capacity
/// without mutating `peak_bytes`, `peak_reserved`, or the backing `PeakPool`.
/// Returns `None` when no ledger is installed, or `Some(0)` if the ledger has
/// already latched a sticky refusal error.
pub fn available_headroom() -> Option<u64> {
    with_ledger(|ledger| {
        let state = ledger.lock_state();
        if state.sticky.is_some() {
            0
        } else {
            ledger.capacity.saturating_sub(state.current_bytes)
        }
    })
}

/// Surface a budget already crossed on this thread.
pub fn poll() -> Result<()> {
    match with_ledger(|ledger| ledger.poll()) {
        Some(result) => result,
        None => Ok(()),
    }
}

/// The receipt of the active ledger, when one is installed.
pub fn current_receipt(outcome: TokenOutcome) -> Option<ExecutionReceipt> {
    with_ledger(|ledger| ledger.receipt(outcome))
}

/// The workspace families [`peak_hold`] is called with, and the values
/// `RELATE_PEAK_HOLD_FAMILY` selects between — one named set, so a call
/// site and the load-test harness cannot drift on a spelling.
pub mod peak_families {
    /// Aggregation group state.
    pub const AGGREGATION: &str = "aggregation";
    /// Pattern expansion row buffers.
    pub const EXPAND: &str = "expand";
    /// Sort buffers.
    pub const SORT: &str = "sort";
    /// Write-side scratch for `CREATE`.
    pub const CREATE: &str = "create";
}

/// Test hook for the processing-memory load test. Unset in production.
/// After a named workspace family reaches RELATE_PEAK_HOLD_LOGICAL_BYTES,
/// the process logs its live reservation and sleeps so a sampler can read
/// RSS while that reservation and its owning structure are alive.
/// `peak_bytes` is the high-water mark. `held` follows the workspace
/// currently reserved.
pub fn peak_hold(family: &'static str) {
    let ms = peak_hold_ms();
    if ms == 0 {
        return;
    }
    if peak_hold_family().is_some_and(|configured| configured != family) {
        return;
    }
    let target = peak_hold_logical_bytes();
    let Some(snapshot) = with_ledger(|ledger| ledger.claim_peak_hold(target)) else {
        return;
    };
    let Some((peak_logical_bytes, held, peak_bytes)) = snapshot else {
        return;
    };
    eprintln!(
        "peak hold: family={family} peak_logical_bytes={peak_logical_bytes} held={held} peak_bytes={peak_bytes}"
    );
    std::thread::sleep(std::time::Duration::from_millis(ms));
}

/// Upper bound on the load-test peak hold. A leaked environment variable
/// cannot stall a sort for longer than a minute.
const PEAK_HOLD_CAP_MS: u64 = 60_000;

fn peak_hold_ms() -> u64 {
    static HOLD: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *HOLD.get_or_init(|| {
        let Ok(raw) = std::env::var("RELATE_PEAK_HOLD_MS") else {
            return 0;
        };
        let Ok(ms) = raw.trim().parse::<u64>() else {
            return 0;
        };
        ms.min(PEAK_HOLD_CAP_MS)
    })
}

fn peak_hold_logical_bytes() -> u64 {
    static BYTES: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("RELATE_PEAK_HOLD_LOGICAL_BYTES")
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .unwrap_or(1)
            .max(1)
    })
}

fn peak_hold_family() -> Option<&'static str> {
    static FAMILY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    FAMILY
        .get_or_init(|| {
            std::env::var("RELATE_PEAK_HOLD_FAMILY")
                .ok()
                .map(|raw| raw.trim().to_string())
                .filter(|raw| !raw.is_empty())
        })
        .as_deref()
}

#[cfg(test)]
#[path = "tokens_tests.rs"]
mod tests;
