---
type: adr
area: engine
claim: b567b61dd80c63ca7fee6fcdcbfd86ba55ddec6c
date: 2026-12-31
deciders: Relate maintainers
name: 1088-open-churn-rss-gate-pins-the-purge-delay
status: accepted
tags:
  - memory
  - open
  - perf
title: The open churn peak RSS gate pins mimalloc's purge delay
REFERENCES:
  - "[[adr/0664-load-threads-and-open-peak-memory]]"
---

# 1088: The open churn peak RSS gate pins mimalloc's purge delay

## Context

[ADR-0664](./0664-load-threads-and-open-peak-memory.md) gates the process high-water RSS of many stores opened and
closed on four threads (12 stores of 187,429,632 bytes held in total, 4 test threads, 4 load threads) at twice the
held steady state, under mimalloc's default settings. On Linux x86_64 CI the lane failed about one night in three: 25
dispatches of the lane alone gave a ratio of 1.767 to 2.139, median 1.961, 10 above the bound, with the held state
identical in every run.

A root-cause run on CI Linux x86_64 (two dispatches, 14 configurations, 5 fresh processes each; peaks in MiB, the held
state being 178.7 MiB) found:

- **The variable part of the peak is allocator purge timing, not retention.** With mimalloc's default purge delay (10
  ms) the peak was 299 to 372 MiB (ratio 1.67 to 2.08, 4 of 10 runs above 2.0). With the delay at 0 or 1 ms it was 244
  to 258 MiB (ratio 1.37 to 1.44, spread 7 to 14 MiB, 10 of 10 well inside the bound). Delays of 100 and 1000 ms gave
  305 and 331 MiB, lower than the default and with a wide spread: the peak is a race between the allocator returning
  freed pages and the next open reusing them.
- **Nothing is retained.** Over 8 churn rounds the high-water mark is set in round 1 and never rises, and the RSS after
  each round's `mi_collect` stays at 220 to 227 MiB, the held state plus the idle process.
- **The load threads are not the cause.** The load pool is one shared process-wide pool
  ([ADR-0664](./0664-load-threads-and-open-peak-memory.md)); 16 slots add about 110 MiB at the default delay and
  about 20 MiB at delay 0, and 1 slot leaves the default spread at 64 MiB. With one open at a time and one load
  thread the peak is 237 MiB with a spread of 5 MiB, the engine's own floor.
- The system allocator also peaks above the held state (334 MiB, tight spread): the excess is allocator retention
  under concurrent open and close in general.

So a bound at 2.0 sat inside the default-delay distribution and judged the allocator's timing, not the engine.

## Decision

The gate pins the purge delay and tightens its bound on the CI platform; the default delay is reported, not judged.

- `open_peak_rss_churn` re-executes itself twice, each a fresh process with its own high-water mark. The **pinned**
  child runs under `MIMALLOC_PURGE_DELAY=0` and asserts the variable is `0` before it measures, so the pin cannot
  silently drop. The **default** child runs with the variable removed, prints its ratio and never fails on it, which
  keeps the host exposure of an embedder that uses mimalloc's default visible.
- The pinned ratio is held to **1.6**, down from 2.0. Ten CI runs of the lane on Linux x86_64 under the pin gave
  1.323 to 1.420 (spread 0.10); the bound leaves 0.18 (about 34 MiB) above the worst run. The bound only goes down: raising it, or dropping the
  pin, is a change that needs the human driver.
- The bound is **1.6 on the CI platform (Linux x86_64) and 2.0 elsewhere (unchanged)**. On macOS arm64 the pin does not
  narrow the peak (1.57 to 1.82 pinned, against 1.57 to 1.78 at the default), so 1.6 would judge that host's allocator,
  not the engine; its pinned readings sit under the old 2.0, which keeps every other host's gate as strong as it was and
  adds no flake. No host goes unjudged and neither bound is ever raised.
- The failure message names the rule, the fix (find what the open or close path retains) and the escalation (never
  raise the bound, never drop the pin), and a planted retention proves the gate goes red (below).

The unit of the gate stays the process high-water mark read from `VmHWM`; the re-executed child does not inherit its
launcher's high-water mark.

### Proof it can fail

A throwaway branch (never merged) retained memory in the churn loop. 4 MiB per reopen (48 MiB over the 12 reopens) raised
the pinned ratio to 1.56 and 1.58 and stayed under the bound (runs 52974576877 and 52974567616). 8 MiB per reopen (96 MiB)
turned the pinned run red at 1.680 and 1.799 (jobs 164021783856 and 164021749841, runs 52975547114 and 52975536674), with
the failure message naming the rule, the fix and the escalation. The gate therefore sees a retention of about 5 MiB per
reopen (60 MiB over the churn) or more; a smaller one hides in the margin, which is why the bound is not tightened further
without more runs.

## Alternatives rejected

- **Subtracting the idle process baseline from the peak.** It removes 26 to 40 MiB from a number whose default-delay
  spread is 70 MiB, so the gate would be as unreproducible relative to its bound.
- **Fewer load slots.** The shared pool already bounds them; one slot lowers the median by about 45 MiB and leaves the
  spread.
- **The system allocator.** It is deterministic here (spread 5 MiB) but hides the open's transient memory behind
  glibc's arena retention, the reason the gate used mimalloc to begin with.
- **Setting the delay at runtime.** The sys crate exports no purge-delay option constant, and the environment route is
  the one the measurements covered.

## Consequences

- The nightly lane stops failing on allocator timing; a red run is a repeatable retention of about 60 MiB or more.
- A host that embeds mimalloc with the default delay sees a peak of 1.67 to 2.08 times its held state during
  concurrent opens; the report-only run keeps that number in every nightly log, and a host that needs less can set
  `MIMALLOC_PURGE_DELAY`.
- The gate no longer measures the default-delay peak as a pass/fail property of the engine.
