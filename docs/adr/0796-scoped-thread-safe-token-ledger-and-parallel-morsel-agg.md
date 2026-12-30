---
type: adr
area: engine
claim: 53d722ab622cbf8f0f193592df53ba3e689689b1
date: 2026-12-06
deciders: Relate maintainers
name: 0796-scoped-thread-safe-token-ledger-and-parallel-morsel-agg
status: accepted
tags:
  - executor
  - memory
  - concurrency
  - perf
title: Scoped Thread-Safe TokenLedger and Parallel MorselAgg Execution
REFERENCES:
  - "[[adr/0463-expression-allocation-budget]]"
  - "[[adr/0555-operators-stream-rows-never-accumulate]]"
  - "[[adr/0791-parallel-morsel-driven-execution]]"
---

# 0796: Scoped Thread-Safe TokenLedger and Parallel MorselAgg Execution

## Context

[[adr/0791-parallel-morsel-driven-execution]] introduced parallel morsel-driven
execution for read-only MVCC count, star-degree, and MS-BFS distinct-fold
queries, leaving grouped and ungrouped `MorselAgg` (`AggregateSink`) serial
because `TokenLedger` was `!Sync` and could not track dynamic per-worker
hash-table growth across `std::thread::scope` workers. Upfront speculative
`try_retain` probing in `reserve_workers` also risked either double-charging
workers that retain their own `WorkspaceCharge` or spuriously inflating
`ExecutionReceipt.peak_logical_bytes` when a parallel candidate declined.

## Decision

Extend `relate_core::tokens` and `relate_executor::exec` with a thread-safe
scoped `TokenLedger` and parallel `MorselAgg` execution:

1. **Thread-Safe Scoped `TokenLedger` (`relate-core::tokens`)**:
   - Move `TokenLedger`'s mutable accounting state (`current_bytes`,
     `peak_bytes`, `peak_reserved`, `held`, `sticky`, `peak_hold_done`) into
     `Mutex<LedgerState>`, keeping immutable `admitted`, `capacity`, and `pool`
     outside the lock so `TokenLedger: Send + Sync`.
   - Retain the thread-local `BORROWED` reentrancy guard *before* acquiring the
     mutex so same-thread reentrant `PeakPool` callbacks panic cleanly instead
     of deadlocking.
   - Expose `WorkerLedgerRef<'a>`, `pub unsafe fn with_active_ledger_scope`
     (requiring the caller to guarantee the active `LedgerGuard` outlives the
     closure and panicking if `BORROWED` is set), and closure-scoped
     `with_worker_ledger(ledger, f)` backed by a private drop guard so
     `mem::forget` cannot leak a dangling pointer into worker TLS.

2. **Side-Effect-Free Worker Sizing and Per-Worker Live `WorkspaceCharge`**:
   - Add side-effect-free `tokens::available_headroom() -> Option<u64>`, which
     reads remaining capacity without mutating `peak_bytes`, `peak_reserved`,
     or the backing `PeakPool`.
   - Size parallel worker counts in `exec::parallel::reserve_workers` from
     `available_headroom()` (halving down to serial fallback under tight pools)
     and require every parallel worker (`MorselPipeline`, `MorselAgg`, `WCOJ`,
     `StarDegreePlan`, and `MS-BFS`) to retain its own live `WorkspaceCharge`
     against the shared `TokenLedger`.

3. **Parallel Grouped & Ungrouped `MorselAgg`**:
   - Track dynamic group-table memory in `AggregateSink` via a `group_charge:
     WorkspaceCharge` synced with `group_retained` through one canonical
     `sync_group_charge` helper.
   - Restrict parallel `MorselAgg` to single entering rows whose aggregates are
     all `AggSpec::is_parallel_mergeable()` (non-`DISTINCT`, non-`collect`).
   - Prove pure-count degree shortcuts once into `MorselAggDegreePlan`
     (`OneHop`, `TwoHop`, `Terminal`) and execute both serial and parallel runs
     through one `run_morsel_agg_degree_plan` driver, alongside
     `try_run_morsel_agg_general_parallel` for general `PipelineRunner` +
     `AggregateSink` queries.
   - Each worker returns an owned `PartialSink` carrying its `SinkStorage` and
     `group_charge`; the coordinator merges each `PartialSink` sequentially via
     `AggAccum::merge_from` and drops it immediately so worker memory releases
     before the next merge.
   - Batch `nodes.read_guard()` once per chunk in `Graph::point_batch_through`
     and `adj_read_guards()` once per morsel in `TwoHopDegreePlan` to avoid
     per-node `RwLock` reader-count contention across workers.

## Consequences

- Grouped and ungrouped `MorselAgg` queries scale across cores on read-only
  MVCC snapshots while enforcing process-wide workspace budgets dynamically
  per worker without 2x over-charging or spurious peak inflation.
- `WorkerLedgerRef` cannot outlive the coordinator's `LedgerGuard` or leak via
  `mem::forget` on worker threads, and worker panics release held
  `WorkspaceCharge` reservations cleanly on unwind.
- `DISTINCT` and `collect(...)` aggregations remain serial and deterministic.

## Later references

- The coordinator-side guard this decision names, `LedgerGuard`, is replaced
  by the closure-scoped `with_installed_ledger` (and `with_optional_ledger`)
  in `relate-core`: the guard value could be forgotten or dropped out of
  order in safe code and leave the thread-local slot pointing at a freed
  ledger. The requirement on `with_active_ledger_scope` is unchanged: the
  installed scope must outlive the closure. `WorkerLedgerRef`,
  `with_active_ledger_scope` and `with_worker_ledger` are as decided.
