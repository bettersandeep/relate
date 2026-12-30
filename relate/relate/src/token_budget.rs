//! Opt-in concurrent logical-workspace admission. Off, `reserve` does not
//! count and does not refuse. On, a statement reserves its cached peak, or
//! one quantum when the cache has no cost, against the process pool in
//! logical bytes. That reservation cannot spend the tail left for queries
//! already running. The ledger holds it until drop.

use relate_core::atomic64::AtomicU64;
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU64;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use relate_core::tokens::{
    admission_tail, rounded_logical_bytes, PeakPool, TokenLedger, PEAK_ADMISSION_FLOOR,
};
use relate_core::{Error, Result, TokenOutcome, Value};
// std's Instant panics on wasm32 ("time not implemented on this platform").
use web_time::Instant;

/// Limits resolved at open. `None` leaves admission off. `Some` is the
/// non-zero pool capacity in logical bytes; the off state allocates neither a
/// pool nor a peak cache.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TokenLimits {
    pub capacity: Option<NonZeroU64>,
}

/// How long an observed peak stays usable.
const PEAK_CACHE_TTL: Duration = Duration::from_secs(60);
/// Bound on remembered statements. The oldest expiry is dropped past this.
const PEAK_CACHE_CAP: usize = 1024;

/// Identity of one statement against one committed graph.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct PeakKey {
    commit_ts: u64,
    statement_hash: u64,
    params: u64,
}

impl PeakKey {
    pub(crate) fn new(commit_ts: u64, cypher: &str, params: &BTreeMap<String, Value>) -> Self {
        Self {
            commit_ts,
            statement_hash: hash_statement(cypher),
            params: hash_params(params),
        }
    }
}

pub(crate) struct PeakCache {
    entries: Mutex<HashMap<PeakKey, (u64, Instant)>>,
}

impl PeakCache {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// The remembered peak, if it is still inside the TTL. An admissible hit
    /// refreshes the expiry. A peak above the door ceiling does not: retrying
    /// an impossible reservation must not keep its cache entry alive.
    fn peak(&self, key: &PeakKey, admission_ceiling: u64) -> Option<u64> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        match entries.get(key) {
            Some((peak, expiry)) if *expiry > now => {
                let peak = *peak;
                if peak <= admission_ceiling {
                    entries.insert(key.clone(), (peak, now + PEAK_CACHE_TTL));
                }
                Some(peak)
            }
            Some(_) => {
                entries.remove(key);
                None
            }
            None => None,
        }
    }

    /// Raise the remembered peak. A zero observation and a lower number
    /// leave a live entry alone.
    fn observe(&self, key: PeakKey, peak: u64) {
        if peak == 0 {
            return;
        }
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        entries.retain(|_, (_, expiry)| *expiry > now);
        let next = match entries.get(&key) {
            Some((old, expiry)) if *expiry > now => (*old).max(peak),
            _ => peak,
        };
        if entries.len() >= PEAK_CACHE_CAP && !entries.contains_key(&key) {
            if let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, (_, expiry))| *expiry)
                .map(|(key, _)| key.clone())
            {
                entries.remove(&oldest);
            }
        }
        entries.insert(key, (next, now + PEAK_CACHE_TTL));
    }
}

/// Tokens held in the process pool. `reserved` is the live sum; `capacity`
/// is the configured concurrent peak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenPoolSnapshot {
    pub reserved: u64,
    pub capacity: u64,
}

/// Notified when `reserved` crosses from the admission ceiling into the tail.
type CeilingHook = Arc<dyn Fn(TokenPoolSnapshot) + Send + Sync>;

pub(crate) struct Pool {
    capacity: NonZeroU64,
    reserved: AtomicU64,
    /// The common path does not lock this.
    ceiling_hook: Mutex<Option<CeilingHook>>,
}

impl Pool {
    fn capacity(&self) -> u64 {
        self.capacity.get()
    }

    fn admission_ceiling(&self) -> u64 {
        let cap = self.capacity();
        cap.saturating_sub(admission_tail(cap))
    }

    fn plan_refusal(&self) -> PlanRefusal {
        PlanRefusal {
            capacity: self.capacity,
            admission_ceiling: self.admission_ceiling(),
        }
    }

    fn admit(self: &Arc<Self>, cost: u64) -> Result<TokenLedger> {
        let cost = cost.max(PEAK_ADMISSION_FLOOR);
        if !self.try_admit(cost) {
            return Err(self.plan_refusal().capacity_exceeded(cost));
        }
        Ok(TokenLedger::new(
            self.capacity(),
            cost,
            Arc::clone(self) as Arc<dyn PeakPool>,
        ))
    }

    /// Atomically add `amount` to `reserved` if the sum stays within `bound`,
    /// returning `(previous, next)` on success. Shared by `try_admit` and
    /// `try_grow` so one CAS loop owns bounded reservation growth.
    fn reserve_bounded(&self, amount: u64, bound: u64) -> Option<(u64, u64)> {
        let mut current = self.reserved.load(Ordering::Relaxed);
        loop {
            let next = current.checked_add(amount).filter(|&n| n <= bound)?;
            match self.reserved.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some((current, next)),
                Err(now) => current = now,
            }
        }
    }

    /// New work leaves the tail free. Running growth uses [`PeakPool::try_grow`].
    fn try_admit(&self, cost: u64) -> bool {
        cost == 0
            || self
                .reserve_bounded(cost, self.admission_ceiling())
                .is_some()
    }

    /// One notification per crossing into the tail. Growth that stays above
    /// the ceiling does not notify again until `reserved` drops to the
    /// ceiling or below and crosses once more.
    fn note_ceiling(&self, previous: u64, reserved: u64) {
        let ceiling = self.admission_ceiling();
        if previous > ceiling || reserved <= ceiling {
            return;
        }
        let hook = self
            .ceiling_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(TokenPoolSnapshot {
                reserved,
                capacity: self.capacity(),
            });
        }
    }
}

impl PeakPool for Pool {
    fn try_grow(&self, extra: u64) -> bool {
        if extra == 0 {
            return true;
        }
        let Some((previous, next)) = self.reserve_bounded(extra, self.capacity()) else {
            return false;
        };
        self.note_ceiling(previous, next);
        true
    }

    fn release(&self, amount: u64) {
        if amount > 0 {
            self.reserved.fetch_sub(amount, Ordering::AcqRel);
        }
    }
}

/// Active-pool parameters carried by [`HoldAttempt::Refused`] so callers can
/// build the typed refusal without querying a possibly-disabled budget.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlanRefusal {
    capacity: NonZeroU64,
    admission_ceiling: u64,
}

impl PlanRefusal {
    /// The one workspace-limit error constructor shared by statement admission
    /// (`Pool::admit`) and plan-hold refusal (`Self::into_error`).
    fn capacity_exceeded(self, cost: u64) -> Error {
        let cost = cost.max(PEAK_ADMISSION_FLOOR);
        let retryable = cost <= self.admission_ceiling;
        Error::resource_limit_with_receipt(
            Error::CONCURRENT_LOGICAL_WORKSPACE_LIMIT,
            self.capacity.get(),
            retryable,
            relate_core::ExecutionReceipt {
                peak_logical_bytes: cost,
                outcome: TokenOutcome::CapacityExceeded,
            },
        )
    }

    /// The workspace-limit error for a plan reservation that did not fit.
    /// A plan larger than the ceiling is not retryable; a plan blocked by
    /// other reservations is.
    pub(crate) fn into_error(self, logical: u64) -> Error {
        self.capacity_exceeded(rounded_logical_bytes(logical))
    }
}

/// What a plan reservation against the shared pool resolved to.
pub(crate) enum HoldAttempt {
    /// Admission is off. Nothing was reserved.
    Off,
    /// The bytes are reserved. Drop releases them.
    Held(PlanHold),
    /// The pool could not take the bytes. Nothing was reserved.
    Refused(PlanRefusal),
}

/// Logical bytes reserved in the workspace pool for one plan. The cache
/// entry owns the hold for as long as the entry is retained. A statement
/// that runs an uncached plan owns the hold until the statement drops.
pub(crate) struct PlanHold {
    bytes: u64,
    pool: Arc<Pool>,
}

impl PlanHold {
    /// Grow this hold to `logical`'s rounded size when the pool can take it,
    /// and skip when it cannot: `false` means the previous reservation stands
    /// and the caller's optional memory is simply not retained — the plan
    /// cache's raw-text bound.
    pub(crate) fn grow_or_skip(&mut self, logical: u64) -> bool {
        self.raise(logical)
    }

    /// Grow this hold to `logical`'s rounded size, best effort: a refusal
    /// leaves the previous reservation, because the caller's growth must land
    /// anyway — a re-plan serves the fresh plan whatever the pool says.
    pub(crate) fn grow_best_effort(&mut self, logical: u64) {
        let _ = self.raise(logical);
    }

    /// Move this hold to the rounded size of `logical`. Growth uses the
    /// admission ceiling. A refusal leaves the previous reservation. Private:
    /// the two policies above are the call sites' vocabulary, so no future
    /// mutator can drop the refusal answer by accident.
    fn raise(&mut self, logical: u64) -> bool {
        let next = rounded_logical_bytes(logical);
        if next == self.bytes {
            return true;
        }
        if next < self.bytes {
            self.pool.release(self.bytes - next);
            self.bytes = next;
            return true;
        }
        let extra = next - self.bytes;
        if self.pool.try_admit(extra) {
            self.bytes = next;
            true
        } else {
            false
        }
    }
}

impl Drop for PlanHold {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.pool.release(self.bytes);
            self.bytes = 0;
        }
    }
}

pub(crate) enum TokenBudget {
    Off,
    Active { pool: Arc<Pool>, peaks: PeakCache },
}

impl TokenBudget {
    pub(crate) fn new(limits: TokenLimits) -> Arc<Self> {
        Arc::new(match limits.capacity {
            None => Self::Off,
            Some(capacity) => Self::Active {
                pool: Arc::new(Pool {
                    capacity,
                    reserved: AtomicU64::new(0),
                    ceiling_hook: Mutex::new(None),
                }),
                peaks: PeakCache::new(),
            },
        })
    }

    /// Live reservation. `None` when admission is off: a disabled budget
    /// reserves nothing, so it has no pool state to report.
    pub(crate) fn snapshot(&self) -> Option<TokenPoolSnapshot> {
        match self {
            Self::Off => None,
            Self::Active { pool, .. } => Some(TokenPoolSnapshot {
                reserved: pool.reserved.load(Ordering::Relaxed),
                capacity: pool.capacity(),
            }),
        }
    }

    /// Install the tail-crossing callback. A later call replaces it.
    /// Admission off keeps the hook unset because that pool is never charged.
    pub(crate) fn on_ceiling(&self, hook: impl Fn(TokenPoolSnapshot) + Send + Sync + 'static) {
        if let Self::Active { pool, .. } = self {
            *pool.ceiling_hook.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(hook));
        }
    }

    /// Cached peak for this statement, or one token when nothing is remembered.
    pub(crate) fn admission_cost(&self, key: &PeakKey) -> u64 {
        match self {
            Self::Off => PEAK_ADMISSION_FLOOR,
            Self::Active { pool, peaks } => peaks
                .peak(key, pool.admission_ceiling())
                .unwrap_or(PEAK_ADMISSION_FLOOR)
                .max(PEAK_ADMISSION_FLOOR),
        }
    }

    /// Reserve `cost` against the pool, leaving the tail for running
    /// queries. `None` when the budget is off — the off state's one
    /// representation (mirroring [`Self::snapshot`]), so no caller
    /// re-derives `enabled()` to build its own no-op ledger. The returned
    /// ledger releases that reservation on drop.
    pub(crate) fn reserve(&self, cost: u64) -> Option<Result<TokenLedger>> {
        match self {
            Self::Off => None,
            Self::Active { pool, .. } => Some(pool.admit(cost)),
        }
    }

    /// Reserve the floor for work that runs outside any statement but owns
    /// workspace while it does — the commit-time existence re-check
    /// (ADR-0797). `None` when the budget is off; growth past the floor
    /// charges the pool like a statement's does, and the ledger releases
    /// on drop.
    pub(crate) fn reserve_floor(&self) -> Option<Result<TokenLedger>> {
        self.reserve(PEAK_ADMISSION_FLOOR)
    }

    /// Reserve a statement's admission, constructing its key only when
    /// the budget is on: `None` when off — the off state's one
    /// representation — so the off path pays neither the commit-timestamp
    /// read, the query-text hashing of `PeakKey::new`, the admission
    /// cost nor the peak-cache lock. `Some(Ok((ledger, key)))` when the
    /// reservation succeeded.
    pub(crate) fn reserve_keyed(
        &self,
        commit_ts: impl FnOnce() -> Result<u64>,
        cypher: &str,
        params: &BTreeMap<String, Value>,
    ) -> Option<Result<(TokenLedger, PeakKey)>> {
        let Self::Active { pool, .. } = self else {
            return None;
        };
        let key = match commit_ts() {
            Ok(commit_ts) => PeakKey::new(commit_ts, cypher, params),
            Err(e) => return Some(Err(e)),
        };
        let cost = self.admission_cost(&key);
        Some(pool.admit(cost).map(|ledger| (ledger, key)))
    }

    /// Reserve `logical` bytes for a retained plan under the admission
    /// ceiling. `Off` when admission is off. `Refused` leaves the pool
    /// unchanged.
    pub(crate) fn try_hold_admitted(&self, logical: u64) -> HoldAttempt {
        self.try_hold(logical, true)
    }

    /// Reserve `logical` bytes with running-query growth, which may spend
    /// the tail. Returns `None` when the budget is off, zero-sized, or
    /// refuses the growth (the caller already holds its own reservation).
    pub(crate) fn try_hold_grow(&self, logical: u64) -> Option<PlanHold> {
        match self.try_hold(logical, false) {
            HoldAttempt::Held(hold) => Some(hold),
            HoldAttempt::Off | HoldAttempt::Refused(_) => None,
        }
    }

    fn try_hold(&self, logical: u64, ceiling: bool) -> HoldAttempt {
        let Self::Active { pool, .. } = self else {
            return HoldAttempt::Off;
        };
        let bytes = rounded_logical_bytes(logical);
        if bytes == 0 {
            return HoldAttempt::Off;
        }
        let admitted = if ceiling {
            pool.try_admit(bytes)
        } else {
            pool.try_grow(bytes)
        };
        if admitted {
            HoldAttempt::Held(PlanHold {
                bytes,
                pool: Arc::clone(pool),
            })
        } else {
            HoldAttempt::Refused(pool.plan_refusal())
        }
    }

    /// Fill the admission ceiling except `leave` bytes. Tests use this to
    /// pin the pool without running a second statement.
    #[cfg(test)]
    pub(crate) fn occupy_leaving(&self, leave: u64) -> Option<PlanHold> {
        let Self::Active { pool, .. } = self else {
            return None;
        };
        let reserved = pool.reserved.load(Ordering::Relaxed);
        let slack = pool
            .admission_ceiling()
            .saturating_sub(reserved)
            .saturating_sub(leave);
        if slack == 0 || !pool.try_admit(slack) {
            return None;
        }
        Some(PlanHold {
            bytes: slack,
            pool: Arc::clone(pool),
        })
    }

    /// Remember a peak this statement actually reached. A door rejection
    /// must not call this.
    pub(crate) fn observe(&self, key: PeakKey, peak: u64) {
        if let Self::Active { peaks, .. } = self {
            peaks.observe(key, peak);
        }
    }
}

/// Hash the whitespace-normalized statement without retaining client text.
fn hash_statement(cypher: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    let mut pending_space = false;
    let mut started = false;
    for ch in cypher.chars() {
        if ch.is_whitespace() {
            pending_space = started;
            continue;
        }
        if pending_space {
            mix_bytes(&mut hash, b" ");
            pending_space = false;
        }
        let mut encoded = [0; 4];
        mix_bytes(&mut hash, ch.encode_utf8(&mut encoded).as_bytes());
        started = true;
    }
    finish_mix(&mut hash);
    hash
}

fn hash_params(params: &BTreeMap<String, Value>) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for (name, value) in params {
        mix(&mut hash, name.as_bytes());
        mix_value(&mut hash, value);
    }
    hash
}

fn mix(hash: &mut u64, bytes: &[u8]) {
    mix_bytes(hash, bytes);
    finish_mix(hash);
}

fn mix_bytes(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(0x100000001b3);
    }
}

fn finish_mix(hash: &mut u64) {
    *hash ^= 0xff;
    *hash = hash.wrapping_mul(0x100000001b3);
}

fn mix_value(hash: &mut u64, value: &Value) {
    match value {
        Value::Null => mix(hash, b"null"),
        Value::Bool(v) => mix(hash, if *v { b"true" } else { b"false" }),
        Value::Int(v) => mix(hash, &v.to_le_bytes()),
        Value::Float(v) => mix(hash, &v.to_le_bytes()),
        Value::String(v) => mix(hash, v.as_bytes()),
        Value::Bytes(v) => mix(hash, v),
        Value::Uuid(v) => mix(hash, &v.to_le_bytes()),
        Value::List(values) => {
            mix(hash, b"list");
            for value in values.iter() {
                mix_value(hash, value);
            }
        }
        Value::Map(entries) => {
            mix(hash, b"map");
            for (name, value) in entries.iter() {
                mix(hash, name.as_bytes());
                mix_value(hash, value);
            }
        }
        Value::Node(node) => {
            mix(hash, b"node");
            mix(hash, &node.id.to_le_bytes());
        }
        Value::Relationship(rel) => {
            mix(hash, b"rel");
            mix(hash, &rel.id.to_le_bytes());
        }
        Value::Path(path) => {
            mix(hash, b"path");
            mix(hash, &(path.nodes.len() as u64).to_le_bytes());
            mix(hash, &(path.rels.len() as u64).to_le_bytes());
        }
        Value::Temporal(temporal) => mix(hash, temporal.to_string().as_bytes()),
        Value::Point(point) => mix(hash, &format!("{point:?}").into_bytes()),
        Value::Vector { coord, coords } => {
            mix(hash, b"vector");
            mix(hash, &format!("{coord:?}").into_bytes());
            // The packed read (ADR-0706) mixes each coordinate exactly as
            // the per-`Value` walk did — `Int` and `Float` share the
            // little-endian byte mix, so the hash is unchanged.
            for c in coords.iter() {
                // `Int` and `Float` share the little-endian byte mix —
                // the accessor spells the erase once.
                mix(hash, &c.to_le_bytes());
            }
        }
    }
}

/// Upper bound on the load-test admit hold. A leaked environment variable
/// cannot stall a query for longer than a minute.
const ADMIT_HOLD_CAP_MS: u64 = 60_000;

fn admit_hold_ms() -> u64 {
    static HOLD: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *HOLD.get_or_init(|| {
        let Ok(raw) = std::env::var("RELATE_QUERY_ADMIT_HOLD_MS") else {
            return 0;
        };
        let Ok(ms) = raw.trim().parse::<u64>() else {
            return 0;
        };
        ms.min(ADMIT_HOLD_CAP_MS)
    })
}

/// Test hook for the processing-memory load test. Unset in production, so
/// admission does not sleep. A positive value holds the peak reservation
/// long enough for a second session to overlap it.
pub(crate) fn query_admit_hold() {
    let ms = admit_hold_ms();
    if ms == 0 {
        return;
    }
    eprintln!("query admit hold: RELATE_QUERY_ADMIT_HOLD_MS={ms}");
    std::thread::sleep(std::time::Duration::from_millis(ms));
}

/// Reserve workspace for a finished result's retained rows against the
/// thread-local ledger. Shared by the auto-commit write pre-WAL boundary and
/// the connection's post-dispatch row-retention step.
pub(crate) fn reserve_result_rows(
    rows: &[Vec<crate::Value>],
) -> crate::Result<relate_core::tokens::WorkspaceCharge> {
    relate_core::tokens::WorkspaceCharge::retain_with(|| relate_executor::result_rows_bytes(rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use relate_core::tokens::{with_installed_ledger, WorkspaceCharge, CHARGE_QUANTUM_BYTES};

    /// One reservation quantum. Pool sizes in these tests are quanta times Q.
    const Q: u64 = CHARGE_QUANTUM_BYTES;

    fn limits(enabled: bool, capacity: u64) -> Arc<TokenBudget> {
        TokenBudget::new(TokenLimits {
            capacity: enabled
                .then(|| NonZeroU64::new(capacity).expect("test capacity must be non-zero")),
        })
    }

    fn key(commit_ts: u64, cypher: &str, max: i64) -> PeakKey {
        let mut params = BTreeMap::new();
        params.insert("max".into(), Value::Int(max));
        PeakKey::new(commit_ts, cypher, &params)
    }

    fn active_peaks(budget: &TokenBudget) -> &PeakCache {
        match budget {
            TokenBudget::Active { peaks, .. } => peaks,
            TokenBudget::Off => panic!("expected active token budget"),
        }
    }

    #[test]
    fn disabled_budget_reserves_nothing() {
        // The off state's one representation: `reserve` answers `None`, so
        // no ledger exists to refuse, count, or release.
        let budget = limits(false, 1);
        assert!(matches!(&*budget, TokenBudget::Off));
        assert!(budget.snapshot().is_none());
        assert!(budget.reserve(10).is_none());
        assert!(budget.reserve_floor().is_none());
        assert!(matches!(budget.try_hold_admitted(Q), HoldAttempt::Off));
        assert!(budget.try_hold_grow(Q).is_none());
    }

    #[test]
    fn capacity_refusal_is_retryable_and_releases() {
        // Two quanta of pool: one quantum plus its tail fits, a second does not.
        let capacity = 2 * Q;
        let budget = limits(true, capacity);
        let first = budget.reserve(Q).unwrap().unwrap();
        let err = match budget.reserve(Q) {
            Some(Err(err)) => err,
            Some(Ok(_)) => panic!("second reservation should be refused"),
            None => panic!("the budget is on"),
        };
        assert!(matches!(
            err,
            Error::ResourceLimit {
                name: "concurrent-logical-workspace-limit",
                limit,
                retryable: true,
                ..
            } if limit == capacity
        ));
        drop(first);
        assert!(budget.reserve(Q).unwrap().is_ok());
    }

    #[test]
    fn a_cost_at_the_door_is_retryable_under_contention_and_admits_when_empty() {
        let capacity = 16 * Q;
        let ceiling = capacity - admission_tail(capacity);
        let budget = limits(true, capacity);
        let running = budget.reserve(Q).unwrap().unwrap();
        let err = budget.reserve(ceiling).unwrap().unwrap_err();
        assert!(matches!(
            err,
            Error::ResourceLimit {
                name: "concurrent-logical-workspace-limit",
                limit: 65536,
                retryable: true,
                ..
            }
        ));
        drop(running);
        assert!(budget.reserve(ceiling).unwrap().is_ok());
    }

    #[test]
    fn a_cost_above_the_door_is_non_retryable_when_the_pool_is_empty() {
        let capacity = 16 * Q;
        let ceiling = capacity - admission_tail(capacity);
        let budget = limits(true, capacity);
        let err = budget.reserve(ceiling + 1).unwrap().unwrap_err();
        assert!(matches!(
            err,
            Error::ResourceLimit {
                name: "concurrent-logical-workspace-limit",
                limit: 65536,
                retryable: false,
                ..
            }
        ));
        assert_eq!(budget.snapshot().unwrap().reserved, 0);
    }

    #[test]
    fn only_an_admissible_cache_hit_refreshes_its_expiry() {
        let capacity = 80 * Q;
        let ceiling = capacity - admission_tail(capacity);
        let budget = limits(true, capacity);
        let admissible = key(1, "RETURN $max", 1);
        let oversized = key(1, "RETURN $max", 2);
        budget.observe(admissible.clone(), ceiling);
        budget.observe(oversized.clone(), ceiling + 1);

        let old_expiry = Instant::now() + Duration::from_secs(1);
        {
            let mut entries = active_peaks(&budget)
                .entries
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            entries.get_mut(&admissible).unwrap().1 = old_expiry;
            entries.get_mut(&oversized).unwrap().1 = old_expiry;
        }

        assert_eq!(budget.admission_cost(&admissible), ceiling);
        assert_eq!(budget.admission_cost(&oversized), ceiling + 1);
        let entries = active_peaks(&budget)
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!(entries[&admissible].1 > old_expiry);
        assert_eq!(entries[&oversized].1, old_expiry);
    }

    #[test]
    fn tail_blocks_a_start_when_only_the_tail_is_free() {
        let capacity = 16 * Q;
        let tail = admission_tail(capacity);
        assert_eq!(tail, 2 * Q);
        let budget = limits(true, capacity);
        let running = budget.reserve(capacity - tail).unwrap().unwrap();
        let err = match budget.reserve(Q) {
            Some(Err(err)) => err,
            Some(Ok(_)) => panic!("a start in the tail should be refused"),
            None => panic!("the budget is on"),
        };
        assert!(err
            .to_string()
            .contains("concurrent-logical-workspace-limit"));
        drop(running);
        assert!(budget.reserve(Q).unwrap().is_ok());
    }

    #[test]
    fn cached_cost_is_reserved_and_a_door_rejection_does_not_lower_it() {
        let budget = limits(true, 80 * Q);
        let statement = key(1, "MATCH (n) RETURN n", 800);
        budget.observe(statement.clone(), 40 * Q);
        assert_eq!(budget.admission_cost(&statement), 40 * Q);
        let held = budget
            .reserve(budget.admission_cost(&statement))
            .unwrap()
            .unwrap();
        assert_eq!(budget.snapshot().unwrap().reserved, 40 * Q);
        let other = key(1, "MATCH (n) RETURN n", 1);
        assert_eq!(budget.admission_cost(&other), Q);
        let err = match budget.reserve(40 * Q) {
            Some(Err(err)) => err,
            Some(Ok(_)) => panic!("the second reservation should be refused"),
            None => panic!("the budget is on"),
        };
        assert!(err
            .to_string()
            .contains("concurrent-logical-workspace-limit"));
        assert_eq!(budget.admission_cost(&statement), 40 * Q);
        drop(held);
    }

    #[test]
    fn a_higher_peak_raises_the_cache_and_a_commit_misses() {
        let budget = limits(true, 100 * Q);
        let statement = key(1, "MATCH (n) RETURN n", 800);
        budget.observe(statement.clone(), 14 * Q);
        budget.observe(statement.clone(), 22 * Q);
        budget.observe(statement.clone(), 10 * Q);
        assert_eq!(budget.admission_cost(&statement), 22 * Q);
        let later = key(2, "MATCH (n) RETURN n", 800);
        assert_eq!(budget.admission_cost(&later), Q);
        let spaced = key(1, "  MATCH   (n)   RETURN n  ", 800);
        assert_eq!(budget.admission_cost(&spaced), 22 * Q);
    }

    #[test]
    fn a_higher_mid_query_refusal_raises_the_cached_peak() {
        let budget = limits(true, 16 * Q);
        let statement = key(1, "MATCH (n) RETURN n", 800);
        let mut ledger = budget.reserve(Q).unwrap().unwrap();
        with_installed_ledger(&mut ledger, || {
            let held = WorkspaceCharge::retain(3 * Q).unwrap();
            let err = WorkspaceCharge::retain(20 * Q).unwrap_err();
            assert!(err
                .to_string()
                .contains("concurrent-logical-workspace-limit"));
            drop(held);
        });
        let peak = ledger
            .receipt(TokenOutcome::CapacityExceeded)
            .peak_logical_bytes;
        assert!(peak >= 3 * Q, "{peak}");
        budget.observe(statement.clone(), peak);
        drop(ledger);
        assert_eq!(budget.admission_cost(&statement), peak);

        let mut further = budget.reserve(peak).unwrap().unwrap();
        with_installed_ledger(&mut further, || {
            let held = WorkspaceCharge::retain(3 * Q).unwrap();
            let grown = WorkspaceCharge::retain(2 * Q).unwrap();
            let err = WorkspaceCharge::retain(20 * Q).unwrap_err();
            assert!(err
                .to_string()
                .contains("concurrent-logical-workspace-limit"));
            drop(grown);
            drop(held);
        });
        let higher = further
            .receipt(TokenOutcome::CapacityExceeded)
            .peak_logical_bytes;
        assert!(higher > peak, "raised {peak} further {higher}");
        budget.observe(statement.clone(), higher);
        drop(further);
        assert_eq!(budget.admission_cost(&statement), higher);
    }

    #[test]
    fn growing_into_the_tail_notifies_once_until_it_drops_back() {
        let capacity = 16 * Q;
        let ceiling = capacity - admission_tail(capacity);
        let budget = limits(true, capacity);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        budget.on_ceiling(move |pool| {
            record.lock().unwrap().push(pool.reserved);
        });
        let mut ledger = budget.reserve(Q).unwrap().unwrap();
        with_installed_ledger(&mut ledger, || {
            let mut held = WorkspaceCharge::retain(ceiling).unwrap();
            assert!(
                seen.lock().unwrap().is_empty(),
                "the ceiling itself is not the tail"
            );
            held.resize(ceiling + Q).unwrap();
            assert_eq!(seen.lock().unwrap().as_slice(), &[ceiling + Q]);
            held.resize(capacity).unwrap();
            assert_eq!(
                seen.lock().unwrap().len(),
                1,
                "staying in the tail is one crossing"
            );
            drop(held);
        });
        drop(ledger);
        assert_eq!(budget.snapshot().unwrap().reserved, 0);

        let mut again = budget.reserve(Q).unwrap().unwrap();
        with_installed_ledger(&mut again, || {
            let mut held = WorkspaceCharge::retain(ceiling).unwrap();
            held.resize(ceiling + Q).unwrap();
            assert_eq!(seen.lock().unwrap().len(), 2);
        });
    }
}
