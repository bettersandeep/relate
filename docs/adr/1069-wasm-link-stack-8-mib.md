---
type: adr
area: wasm
claim: 69aa7818bb3832c699195d5219141307b1ea2f12
date: 2026-12-28
deciders: the maintainers
name: 1069-wasm-link-stack-8-mib
status: accepted
tags:
  - wasm
  - limits
  - stack
  - footprint
title: The wasm bundle reserves an 8 MiB link stack, not 16 MiB
REFERENCES:
  - "[[adr/0085-wasm32-build-split]]"
  - "[[adr/0466-traversal-depth-admission-limit]]"
  - "[[adr/0758-gpm-walk-explicit-stack-machine]]"
  - "[[adr/0843-engine-aware-traversal-depth-limit]]"
  - "[[adr/0888-wasm-speed-default-build-profile]]"
  - "[[adr/0975-wasm-physical-memory-backstop]]"
  - "[[adr/0982-wasm-host-stack-budget]]"
  - "[[adr/0990-wasm-budget-weights-per-construct]]"
---

# ADR-1069: The wasm bundle reserves an 8 MiB link stack, not 16 MiB

## Context

[ADR-0085](./0085-wasm32-build-split.md) set the wasm32 linker stack to
16 MiB (`-zstack-size=16777216` in `.cargo/config.toml`) as a middle ground
between the 1 MiB default and the 64 MiB native worker stack
([ADR-0259](./0259-query-execution-stack-provisioning.md)). The reason was
recursion: the variable-length walkers spent about 35 KB of link stack per
hop, and [ADR-0466](./0466-traversal-depth-admission-limit.md) sized its
admission limit against what that stack could hold.

Two things changed since. Every traversal walker is an explicit heap-stack
machine ([ADR-0758](./0758-gpm-walk-explicit-stack-machine.md),
[ADR-0843](./0843-engine-aware-traversal-depth-limit.md)), and the nesting of
statements is bounded by the joint host-stack budget
([ADR-0982](./0982-wasm-host-stack-budget.md),
[ADR-0990](./0990-wasm-budget-weights-per-construct.md)), which is a limit on
the embedder's call stack, not on the link stack.

The link stack is linear memory the instance owns from the first byte. A fresh
instance of the shipped bundle has an 18.1 MiB linear memory: 16 MiB of that
is the reserved stack and 2.1 MiB is data. Every page and worker that loads
the bundle pays it, before any query runs, and the speed build
([ADR-0888](./0888-wasm-speed-default-build-profile.md)) made the bundle
itself larger, so the fixed cost matters more.

## Decision

1. **The link stack is 8 MiB** (`-zstack-size=8388608`). A fresh instance's
   linear memory drops from 18.1 MiB to 10.1 MiB. Native and every other
   target are unaffected.
2. **The size is chosen from a measured floor, with margin.** The same release
   bundle was built with each reservation and run through the wasm tests that
   exercise the stack: the host-stack budget test (every construct at its cap
   and at 499), the nesting-cap rows, the dead-module latch, the workspace
   limit and the large-parameter test.

   | link stack | fresh linear memory | host-stack (42) | nesting caps (24) |
   | --- | ---: | ---: | ---: |
   | 1 MiB | 3.1 MiB | 18 pass | 14 pass |
   | 2 MiB | 4.1 MiB | 38 pass | 23 pass |
   | 4 MiB | 6.1 MiB | 42 pass | 24 pass |
   | 8 MiB (chosen) | 10.1 MiB | 42 pass | 24 pass |
   | 16 MiB (before) | 18.1 MiB | 42 pass | 24 pass |

   Dead-module (3), workspace-limit (7) and large-parameter (2) pass at 4 MiB
   and 8 MiB. 4 MiB is the smallest size that passes everything and 2 MiB
   fails, so 8 MiB is twice the smallest passing size and four times the
   largest failing one. Choosing 4 MiB would pass today with no margin for a
   deeper compiled frame.
3. **A footprint guard keeps it from creeping back.** A Node test instantiates
   the built bundle and fails when a fresh instance's linear memory is above
   12 MiB. It bounds the reservation plus the static data together: the old
   16 MiB reservation or a few MiB of new static data fails it, a rise inside
   the 2 MiB of slack does not.
4. **Overflow of the link stack stays a trap, handled as before.** A statement
   that does run past the reservation traps out of bounds, and the dead-module
   latch ([ADR-0982](./0982-wasm-host-stack-budget.md)) refuses every later call
   with the typed poisoned-module message. No new refusal path is added.
5. **Other sizes are a new decision.** Raising the reservation, or lowering it
   toward the measured floor, restates the table above on the bundle that
   ships and is its own ADR.

## Alternatives considered

- **Keep 16 MiB.** Costs 8 MiB of linear memory per instance for headroom
  the tests show is not used. Rejected.
- **4 MiB.** Smallest passing size, 6.1 MiB baseline. Rejected: it leaves no
  margin above the measured floor.
- **A smaller bundle through the size build.** A separate lever
  ([ADR-0888](./0888-wasm-speed-default-build-profile.md)); it does not change
  the reservation and is not decided here.

## Consequences

- A fresh wasm instance uses 8 MiB less linear memory (10.1 MiB against
  18.1 MiB), which counts for every page that opens several instances.
- The documented wasm limits are unchanged: the nesting budget, the
  traversal-depth limit and the memory backstop
  ([ADR-0975](./0975-wasm-physical-memory-backstop.md)) do not depend on the
  link stack size. The memory backstop's baseline is measured at statement
  start, so it is not shifted by the smaller reservation.
- The 16 MiB figures in the earlier decisions are a record of what was
  measured then; this ADR is the current value.

This ADR replaces the 16 MiB stack figure of
[ADR-0085](./0085-wasm32-build-split.md) (decision 5) and the 16 MiB premise
of [ADR-0466](./0466-traversal-depth-admission-limit.md); each carries a note
pointing here.
