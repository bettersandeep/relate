---
type: adr
area: engine
claim: 3010eab60574c68629f982c7addce338e5db3454
date: 2026-12-23
deciders: the maintainers
name: 1038-esp-idf-builds-carry-their-own-host-stack-budget-sized-from-device-measurements
status: accepted
tags:
  - parser
  - security
  - portability
title: ESP-IDF builds carry their own host-stack budget, in ADR-0982's units, sized from device measurements
REFERENCES:
  - "[[adr/0982-wasm-host-stack-budget]]"
  - "[[adr/0259-query-execution-stack-provisioning]]"
---

# ADR-1038: ESP-IDF builds carry their own host-stack budget

## Context

The engine bounds nesting with the ADR-0257 cap of 500 levels, safe
because native hosts run statements on a 64 MiB worker
([ADR-0259](./0259-query-execution-stack-provisioning.md)).
[ADR-0982](./0982-wasm-host-stack-budget.md) added a joint stack
budget for wasm, where the host stack is about 984 KB: each nesting level
charges a weight in 0.5 KB units, and a statement is refused with the
typed nesting error once its total would pass the budget.

An ESP-IDF host cannot provide 64 MiB: an ESP32-S3 has 8 MiB of PSRAM in
all (ADR-1037, the ESP-IDF embedding-target record). On the
device, with a 1 MiB worker and no budget, nested statements crashed the
board (a stack overflow, then a reboot) far below 500: 50 nested `CALL`
bodies, 200 parentheses, maps or `CASE` levels. The query worker stack is
not something a host can enlarge freely, and a crashed device loses its
connections and any unflushed state, so this is a denial-of-service on any
input path that reaches the engine.

Xtensa frames cost far more than wasm frames, and not in a fixed ratio.
Each construct of the parser's recursion inventory was run on an ESP32-S3
(ESP32-S3-WROOM-1 N16R8, ESP-IDF v5.5.3, release, size-optimised) with a
2 MiB worker and no budget, to the deepest level that survives (bisected to
within 5 percent; full table in
`relate/relate-parser/tests/espidf-stack-measurements.tsv`):

| construct | deepest that ran | wasm cap (960 units) | largest budget keeping half of it |
| --- | --- | --- | --- |
| pattern comprehension | 52 | 117 | 213 |
| pattern comprehension predicate | 58 | 72 | 387 |
| CALL body | 80 | 72 | 533 |
| COUNT, COLLECT body | 70 | 52 | 646 |
| list comprehension predicate | 136 | 93 | 702 |
| EXISTS body | 80 | 52 | 738 |
| map literal, reduce | 347 | 187 to 188 | about 890 |
| parenthesis, function call, CASE, list, trim | 362 to 393 | 187 to 188 | about 920 to 1,000 |
| WHEN, FOREACH body | 184, 278 | 72 | 1,227, 1,853 |

The other inventory constructs never overflowed: the 500 cap refused them
first, or 500 ran. Seven are refused at depth 2 by later checks (nested
aggregation, a type error) or need a fixture, so the device could not reach
their deep forms; under a budget the parser refuses those forms first.

## Decision

1. **ESP-IDF builds default to a budget of 210 units**, through the same
   `ParseOptions::stack_budget` and the same weights as wasm. The weights
   stay one table: only the budget differs, so no construct gets an
   ESP-specific weight.
2. **The budget is sized from the device, not from bytes.** 210 is the
   largest round budget that admits every construct to at most half the
   depth it ran at on the device, the margin ADR-0982 keeps for wasm. The
   binding construct is the pattern comprehension (about 40 KB of Xtensa
   stack a level, most of it in execution). It admits 38 expression levels
   (parentheses, function calls, `CASE`, maps, lists, `NOT` chains), 24
   pattern comprehensions, 14 to 15 statement-body levels (`CALL`, `WHEN`,
   `FOREACH`, braced query) and 10 `EXISTS`, `COUNT` or `COLLECT` levels;
   a mix is limited by the sum.
3. **The ESP-IDF query worker is 2 MiB**
   (`relate::QUERY_WORKER_STACK_BYTES`), the stack the budget was measured
   against. A host that runs the engine on a smaller worker is outside the
   contract.
4. **The measurements are committed and tested.** The device table sits
   beside the recursion inventory, and a parser test bisects every
   construct under the ESP-IDF budget and fails if one is admitted past
   half its measured depth, or if an inventory construct has no
   measurement row. A new recursive construct therefore needs a device
   measurement before the test passes.
5. **The refusal is the existing one:** the budget's typed nesting error,
   `maximum nesting depth exceeded: this statement's nesting spends the
   host stack budget of this build`.

## Alternatives considered

- **A flat ESP-IDF depth cap** (500 scaled by the stack ratio: 7 for 1 MiB,
  15 for 2 MiB). Rejected: it duplicates the budget mechanism, and a cap
  low enough for statement bodies needlessly refuses expressions, which
  the device runs to 350 levels.
- **ESP-specific weights.** Rejected: two weight tables drift, and the
  shared weights already order the constructs correctly; the budget alone
  absorbs the platform's frame size.
- **A 4 MiB worker** (budget about 420). Rejected for now: it takes half
  the PSRAM a graph would use, and 38 expression levels serve the device's
  workloads.
- **No budget, relying on the host's stack size.** Rejected: an overflow
  on ESP-IDF corrupts memory next to the stack before the stack canary
  notices, so a crafted statement could do more than crash.

## Consequences

- Nested statements beyond the admitted depths are refused with a typed
  error on ESP-IDF instead of crashing the device; native and wasm builds
  are unchanged.
- **Not covered: long flat chains.** `true AND true AND ...` and
  `1 + 1 + ...` build left-deep trees that later stages walk recursively,
  but the parser counts them as one level, so no budget charges them. On
  the device they crash at about 250 terms with a 1 MiB worker and about
  450 with 2 MiB. Native hosts would need tens of thousands; wasm is
  untested. A fix belongs in the engine (charge chain length, or walk
  those trees iteratively) and is out of scope here.
- **Not covered: resource exhaustion that is not stack.** 1,000 `WITH`
  clauses in sequence aborted the device (`abort()`), most likely an
  allocation failure; 500 ran.
- A change of the worker stack, the weights or the budget needs a new
  device measurement.
