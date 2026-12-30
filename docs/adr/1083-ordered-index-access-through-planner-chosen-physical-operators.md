---
type: adr
area: engine
claim: e08ad8140cda6edc80111ee337d1d375eb1a3451
date: 2026-12-30
deciders: Relate maintainers
name: 1083-ordered-index-access-through-planner-chosen-physical-operators
status: accepted
tags:
  - executor
  - index
  - memory
  - perf
  - planner
title: Ordered index access through planner-chosen physical operators
REFERENCES:
  - "[[adr/0018-concurrent-snapshot-reads]]"
  - "[[adr/0499-o1-per-row-agg-fold-charge]]"
  - "[[adr/0519-diagnostic-pattern-engine-switch]]"
  - "[[adr/0555-operators-stream-rows-never-accumulate]]"
  - "[[adr/0589-label-set-counts-for-grouped-label-aggregates]]"
  - "[[adr/0611-index-backed-aggregates]]"
  - "[[adr/0720-flat-bytecode-node-predicate-evaluator]]"
  - "[[adr/0853-index-ordered-scan-stops-an-order-by-limit-window]]"
  - "[[adr/0914-cached-physical-execution-plan]]"
  - "[[adr/0956-ordered-distinct-facet-reads-one-node-per-key]]"
  - "[[adr/1010-specialisations-are-declared-switchable-and-differentially-tested]]"
  - "[[adr/1019-range-index-extrema-null-guards-and-distinct-counts]]"
  - "[[adr/1020-a-nullable-ascending-first-page-is-served-from-complete-range-buckets]]"
---

# 1083: Ordered index access through planner-chosen physical operators

## Context

Ordered index reads are served by executor rungs that pick their access path at run time: the ordered index arm
([ADR-0853](./0853-index-ordered-scan-stops-an-order-by-limit-window.md)), the nullable first page
([ADR-1020](./1020-a-nullable-ascending-first-page-is-served-from-complete-range-buckets.md)), the facet read
([ADR-0956](./0956-ordered-distinct-facet-reads-one-node-per-key.md)), the distinct-count and extremum shapes
([ADR-1019](./1019-range-index-extrema-null-guards-and-distinct-counts.md), [ADR-0611](./0611-index-backed-aggregates.md)) and the small `IN` list
crossover. Each carries its own gates and constants (a 32-member `IN` crossover, a walk chunk, a one-in-four distinct-key ratio, a prefix proof with a
read cap), and `USING SCAN` is re-checked at seven executor sites; one that forgot it was a correctness bug.

The composable operator tree is the physical layer of [ADR-0914](./0914-cached-physical-execution-plan.md) behind the `physical-plan` preview row:
scan, single-equality index seek, `Filter` over `NodeBytecode`, project and a literal-bound `Limit`. It has no ordered index scan, union, aggregate or
top-k; `PROFILE` narrates through its operators (S1, merged). Its compile step yields an immutable plan held in the plan cache that never reads the graph, so parameter values and
live posting counts are unknown when it runs.

## Decision

Ordered index access becomes composable operators on the ADR-0914 plan; the access path belongs to the operator tree, not an executor arm. Rungs stay
until their slice retires them.

### 1. Where the access path is chosen

- **Structural alternatives, at compile time.** The compile step reads the cached statement and the schema snapshot only. It decides which
  alternatives exist: a declared index covers the key, the label has no property defaults, the predicates are expressible. `USING SCAN` (the node
  pattern's scan hint, which the physical compile step does not read today) removes every index alternative here, so the hint wins by construction and
  no executor arm re-checks it. The plan keeps the survivors under one choice node.
- **Cost and eligibility choice, at open time.** Whether an ordered index can answer in key order is a property of live data, not of the schema
  snapshot: one complete order map over a single key family, so mixed `Int`/`Float` keys, `NaN` and unbounded temporals are excluded, and the check
  drains the index's dirty set. The choice node therefore checks it at open, after parameters resolve and before the first row; an ineligible index
  opens the general alternative. The view must be the latest committed state (`sees_exact_base_stats`: no pending writes, no write window, the
  statement's snapshot is the committed one): order-map completeness is a statement about the latest committed state, because the unpostable mark
  (`NaN`, an unorderable value) is live-reconciled and a pinned older snapshot can hold a version whose value is in no bucket. Until a `TopK`
  operator exists (S2) the general alternative is the interpreter: S0 declines at open, before any column or row flows, with no error variant and no
  cloned plan. The costed form then prices the eligible alternatives once with the bounded probes the executor owns (`Seek::cardinality_capped`
  over posting lists, `PatternStats`) and opens exactly one, borrowing the cached operator arms: no plan is cloned or rebuilt, so the hot path
  allocates nothing the cached plan did not. The choice is never per row and never stored in the plan. It replaces the constants above. A view the
  probes cannot price exactly (pending writes, a pinned older snapshot) opens the general alternative. Pricing is S4: `Seek::cardinality_capped` takes
  `&[String]` labels and `range_pair_cost` drains the range pair on top of the eligibility drain, and the only graph `PatternStats` implementation
  lives in the `relate` crate, unreachable from the executor, so S0 prices nothing and has one alternative plus the decline.

### 2. Operators and contracts

- **`OrderedIndexScan { label, key, direction, start, window }`** yields node ids in key order, ties by ascending id (the order a stable sort over the
  id-ordered scan gives), and is an order-providing marker on `(key, direction)`. Each id is re-checked at the statement snapshot against the posted
  key before it is offered, so every offered id is exact at any snapshot ([ADR-0018](./0018-concurrent-snapshot-reads.md)); eligibility is checked in
  the committed-state window, and outside it the general alternative runs. Tied buckets stream in bounded chunks: the walk resumes inside a bucket
  past the last id offered, so a bucket of millions of ties costs one chunk of memory and a page that stops early probes one chunk, never the bucket.
- **`Concat { arms }`, lazy.** Opens arm i+1 only after arm i is exhausted; an unopened arm reads nothing, and `PROFILE`'s clause record carries exactly the
  reads of the arms that opened (the opened-arm sum at clause granularity; the record has no per-arm split).
- **`Limit { skip, limit }`, resolved at open.** Each bound is a literal or a parameter (a page bound, not the raw `LookupKey` value: a lookup key skips the bound validation), so `SKIP $s LIMIT $l` needs no special
  case. Bounds resolve at open, skip first and then limit, through the interpreter's validation (`skip_limit_count`: every float, negative and
  missing or null parameter is rejected), both before the `LIMIT 0` short-circuit, so parameter and literal errors match the interpreter's. It stops
  its input through the existing batch stop.
- **`Filter`.** `NodeBytecode` already compiles `IS NULL` / `IS NOT NULL` over a property (a two-op null test read off the record's tag), so the null
  arm adds no predicate compiler. A residual the bytecode cannot compile (an `OR` across keys, a multi-variable predicate, a null test over a
  non-property operand) lowers to a general-expression `Filter` on the existing evaluator instead of declining the plan to the interpreter.
- **Nullable ordered top-k.** `ORDER BY n.k ASC SKIP s LIMIT l` over `(n:L)` with no non-null guard is `Limit` over `Concat[OrderedIndexScan ASC, null
  remainder]` (nulls sort last); `DESC` swaps the arms (nulls first). The null remainder is `Filter(LabelScan, n.k IS NULL)`, not an operator; it
  opens only when the ordered arm is exhausted, so a page the index fills reads no null node. No prefix proof, read cap or first-page flag. The sort
  is elided when the stream is order-providing on the complete `ORDER BY` list; with further keys a top-k remains.
- All operators stream in bounded batches and charge retained state ([ADR-0555](./0555-operators-stream-rows-never-accumulate.md)).

### 3. Later operators, retirement and the off switch

Named here, outside S0: `NodeIndexMultiSeek` (an `IN` list as deduplicated per-value probes), `DistinctKeyScan` (one live representative per key,
order-providing), a streaming `Aggregate` ([ADR-0499](./0499-o1-per-row-agg-fold-charge.md)), `IndexGroupCount` (per-bucket live counts), a
prefix-order `TopK`, and a planner-owned access path with `USING SCAN` pruning. Each slice's ADR supersedes the listed decisions as its deletion lands:

- **S3** (lazy `Concat`, nullable top-k) retires the nullable first-page proof, its read cap and override switch, and the `first_page` flag (ADR-1020).
- **S4** (`NodeIndexMultiSeek`, open-time pricing) retires the `IN` crossover constant and the walk-chunk decline heuristic.
- **S5** (`DistinctKeyScan`, `Aggregate`) retires the facet read, the distinct-count shape, its ratio and switch (ADR-0956, ADR-1019), and the
  folded-equality un-folding shim (`restore_folded_equality`); inline property maps are normalized once at compile time, not per arm.
- **S6** (`IndexGroupCount`) retires the index-aggregate recognizer ladder (ADR-0611) and the `min`/`max` over `id(n)` escape hatch
  (`single_id_extremum`, `yields_to_node_id_extremum`, the morsel-aggregation call site, the order-saturated stop in the match fold), replaced by an
  id-ordered `NodeScan` (forward or reverse, order-providing on id) feeding `Aggregate` or `Limit(1)`.
- **S7** (planner-owned access path) retires the per-arm `USING SCAN` re-checks.

The `physical-plan` preview row is the [ADR-1010](./1010-specialisations-are-declared-switchable-and-differentially-tested.md) off switch for every
slice: off, the interpreter runs. Each slice ships a differential test over generated data whose schema varies (names, null density, key types, ties,
label and index presence, direction, `SKIP`/`LIMIT` as literals and parameters) requiring identical answers on and off, after WAL and checkpoint
reopen. As with [ADR-0519](./0519-diagnostic-pattern-engine-switch.md), the switch ends with the rungs.

### 4. What stays a declared specialisation

Fast-path gate (a): the operators express every class here except these, which stay ADR-1010 specialisations selected at open time by the estimator,
never recognised as rungs:

- **Cross-type ordering and expression keys.** A column mixing `Int` and `Float`, or holding durations, zoned temporals or `NaN`, has an index order
  that is not the `ORDER BY` order, and `ORDER BY n.p + 0` has none; no operator restores either without reading every value. The single-key-family
  gate stays; the alternative is scan plus top-k.
- **The O(1) null-group count.** A grouped count's null group is the label's maintained live count less the counted ids, a figure that exists only on
  the committed-state window of [ADR-0589](./0589-label-set-counts-for-grouped-label-aggregates.md); no streaming operator yields it without reading
  the null nodes. It stays inside `IndexGroupCount` as a costed alternative to `Scan` plus `Aggregate`; a view outside the window opens the scan
  alternative.

(b) The operators subsume the rungs in section 3 and add no fast-path rung. (c) Predicates are `NodeBytecode`
([ADR-0720](./0720-flat-bytecode-node-predicate-evaluator.md)) or the general evaluator. (d) Each slice asserts that the target query and its
perturbations (inline against clause `WHERE`, `OR`/`NOT`, mirrored and two-property predicates, `$param` against literal, `ASC` against `DESC`) land
on the same operators.

### 5. Gates for every slice

- Perf-det exact counts (allocations, allocation bytes, `db_hits`), 30-query suite, before and after on the pinned stock toolchain: no rise (fixed in code); a drop goes through the freeze flow.
- Memory: memory-shape, memory-controls, index-memory and peak RSS before and after; no baseline or budget rises.
- Plan-shape assertions with the perturbations above; no benchmark vocabulary in engine code (ADR-1010).

### 6. Slice order and ownership

- **S0**: this ADR plus a measurement prototype (`OrderedIndexScan`, lazy `Concat`, open-resolved `Limit` behind the preview row, with the open-time committed-state eligibility gate and a typed decline to the interpreter), deleting nothing: does laziness
  hold, what is the hot-page overhead.
- **S1** (merged): `PROFILE` narrates the operators actually run with their real reads; the bypass of the physical path under plan metrics is gone.
  S0 asserts its reads through the same counters.
- **S2**: `OrderedIndexScan` with sort elision for the non-null class of ADR-0853, with the live eligibility check and scan-plus-top-k fallback. **S3
  to S7**: section 3. S2 to S6 are independent after S1; S7 goes last, when the arms are thin.

## Alternatives considered

- **Add or widen interpreter rungs.** Rejected: rungs are clause arms with no operator tree to grow into; each class adds its own constants.
- **Per-issue shortcuts** (a threshold rung for bounded distinct counts, a wider `IN` crossover). Rejected: each is deleted within the slice order.
- **Choose every alternative at compile time.** Rejected: the cached plan sees neither parameters nor posting counts, so it would be a frozen guess.

## Consequences

- Nullable and `DESC` ordered pages are exact in the committed-state window without a proof window or read cap; the interpreter and the operator
  layer coexist until S7.
- Operator overhead on the hot two-row page is the main risk; S0 measures it first.

