---
type: adr
area: engine
claim: 0a780f13955595553962e88aafbefc269566d626
date: 2026-12-30
deciders: Relate maintainers
name: 1082-token-ledger-install-is-closure-scoped
status: accepted
tags:
  - executor
  - memory
  - concurrency
  - api
title: The Token Ledger Is Installed Through a Closure, Not a Guard Value
REFERENCES:
  - "[[adr/0796-scoped-thread-safe-token-ledger-and-parallel-morsel-agg]]"
  - "[[adr/0960-public-api-stability-gate]]"
---

# 1082: The Token Ledger Is Installed Through a Closure, Not a Guard Value

## Context

`relate_core::tokens::LedgerGuard::install(&mut TokenLedger)` was a safe `pub fn`
returning a guard value. It stored a raw pointer to the ledger in a thread-local
slot and restored the previous pointer when the guard dropped. Safe code could
break that pairing: dropping two guards out of order, or `mem::forget` of the
guard followed by dropping the ledger, left the slot pointing at freed memory,
and the next ledger access read it (use after free). ADR-0796 already closed the
same hole for the worker-side install by keeping its drop guard private.

## Decision

1. Remove `LedgerGuard` and `LedgerGuard::install` from `relate-core`.
2. Install a ledger only through `with_installed_ledger(&mut ledger, f)` (and
   `with_optional_ledger` for a statement that may own none). The slot is
   restored by a private drop guard on return and on unwind; the `&mut` borrow
   of the ledger lasts exactly as long as `f` runs, so the ledger cannot be
   dropped or forgotten while installed.
3. `with_active_ledger_scope` keeps its `unsafe` contract (the installed scope
   outlives the closure) and `WorkerLedgerRef` / `with_worker_ledger` are as
   decided in ADR-0796.

## Breaking change

This is a breaking change to a public Rust API of the published `relate-core`
crate (ADR-0960): `relate_core::tokens::LedgerGuard` and
`LedgerGuard::install` no longer exist. Replacement: `with_installed_ledger`.
There is no compatible form: a safe, publicly constructible guard value is the
unsoundness itself, and an `unsafe fn install` would also be a break. No
surface (C ABI, Python, CLI, Bolt, HTTP, MCP) exposes the type, and the
`relate` crate does not re-export `tokens`. The break is approved by the maintainers; the pull request carries the
`api-break-approved` label once applied.

## Consequences

- No safe code can leave the ledger slot dangling.
- Callers that held a guard across a larger scope restructure into a closure.
- A scoped call costs one closure invocation per statement; the pair and
  perf-det runs on the implementing change measure it.
