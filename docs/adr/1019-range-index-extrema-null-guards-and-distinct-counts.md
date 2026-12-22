---
type: adr
area: engine
claim: 96c90eb42d6cbda4582e313c16d3cc85ce9366c8
date: 2026-12-22
deciders: Relate maintainers
name: 1019-range-index-extrema-null-guards-and-distinct-counts
status: accepted
tags:
  - perf
  - indexes
title: Range index extrema null guards and low-cardinality distinct counts
REFERENCES:
  - "[[adr/0611-index-backed-aggregates]]"
  - "[[adr/1010-specialisations-are-declared-switchable-and-differentially-tested]]"
---

# ADR-1019: Range index extrema null guards and low-cardinality distinct counts

## Context

[ADR-0611](./0611-index-backed-aggregates.md) introduced index-backed grouped and extremum aggregates over a labeled property, answering `MATCH (n:L) RETURN min(n.p), max(n.p)` and bounded range extrema from range index endpoints rather than scanning all labeled nodes.

Two common query patterns were previously declined to the general label scan:

1. **Redundant `IS NOT NULL` guards on extrema and distinct counts.** Queries frequently guard against missing values explicitly: `MATCH (n:L) WHERE n.p IS NOT NULL RETURN min(n.p), max(n.p)` or `MATCH (n:L WHERE n.p IS NOT NULL) RETURN min(n.p), max(n.p)`. In openCypher semantics, `min()`, `max()`, and `count(DISTINCT)` ignore null values by construction. When all returned folds are extrema or `count(DISTINCT)` on the guarded property `(var, key)`, filtering out nulls does not change the aggregate answer. Yet previously, the presence of any predicate in `WHERE` prevented recognition of unfiltered folds or bounded extrema intervals.

2. **Low-cardinality distinct count.** Queries like `MATCH (n:L) RETURN count(DISTINCT n.p)` or `MATCH (n:L) WHERE n.p IS NOT NULL RETURN count(DISTINCT n.p)` compute the number of distinct non-null values of property `p` across all nodes with label `L`. The general execution path scans every node with label `L` ($O(N)$ operations), projects property `p`, and feeds each value into a hash set or deduplicating table. When a range index exists on `(L, p)`, the distinct non-null property values are stored as the ordered keys of the index. If the number of distinct values $K$ is small relative to $N$, scanning $N$ rows and hashing $N$ entries wastes time and memory compared to stepping through the $K$ live keys of the range index ($O(K)$).

Per [ADR-1010](./1010-specialisations-are-declared-switchable-and-differentially-tested.md), any specialization over a general mechanism must be declared with its shortcut justification, provide a diagnostic off-switch, and be verified by differential testing.

## Decision

### 1. Stripping Redundant `IS NOT NULL` Guards

In `recognize()`, before deciding `Shape::Folds`, `Shape::BoundedExtrema`, or `Shape::DistinctCount`:
- When all return items are extrema (`min`/`max`) or `count(DISTINCT)` on `(var, key)`, inspect the conjunction of clause `WHERE` and inline node pattern `WHERE` predicates.
- Strip any conjunct matching `is_not_null_guard(c, var, key)`.
- If no other conjuncts remain, the statement is admitted as `Shape::Folds` or `Shape::DistinctCount`.
- If other conjuncts remain (for example, `n.p >= 10`), they form the interval for `Shape::BoundedExtrema`.
- Never strip `is_not_null_guard` if `count(*)` or folds over any other property are present, as `count(*)` counts rows regardless of property nullability.

### 2. Distinct Counts from Live Range Index Keys (`Shape::DistinctCount`)

Add a recognized shape `Shape::DistinctCount` for `MATCH (n:L) [WHERE n.p IS NOT NULL] RETURN count(DISTINCT n.p)`:
- The statement has no `ORDER BY`, `SKIP`, or `LIMIT`, no additional filters, and no property defaults.
- The graph checks that the declared range index pair for `(L, p)` exists and answers extrema (`RangeIndex::answers_extremum`, ensuring single-variant key family and complete order without mixed types or floats).
- **Threshold specialization**: The walk is admitted only when `stored_keys <= live_label_size / 4`. This threshold ensures that low-cardinality keys yield an $O(K)$ traversal. The comparison uses the exact live label count (`total`), not index posting counts, so that mass deletions leaving many stale keys decline cleanly to the scan ($O(N)$) rather than walking stale index entries.
- The executor steps through live keys using `Graph::next_live_key_at`, counting distinct keys that have at least one live node at the query snapshot timestamp.
- The single-row result is returned with the count under the projection item's output column name.

### 3. Diagnostic Off-Switch

Following the pattern in `vector_config.rs`, the distinct count specialization honors the diagnostic environment switch `RELATE_INDEX_DISTINCT_COUNT`:
- Values `off`, `0`, `false`, or `no` (case-insensitive) disable `Shape::DistinctCount`, falling back to the general scan and hash-distinct path.
- In test builds, an in-process thread-local override guard allows differential tests to toggle the specialization deterministically without process environment mutations.

### 4. Differential Testing

Differential tests generate random datasets with varying cardinalities, null ratios, deletions, and property types, asserting that `count(DISTINCT n.p)` produces identical answers with the specialization enabled versus disabled.

## Consequences

- Queries containing `WHERE n.p IS NOT NULL` on `min`/`max` and `count(DISTINCT)` now execute via the index aggregate fast paths instead of scanning all labeled nodes.
- Low-cardinality `count(DISTINCT n.p)` over indexed properties completes in time proportional to the number of distinct values rather than total labeled nodes.
- High-cardinality datasets (`keys > total / 4`), mixed property types, floats, and views with in-flight transactions or property defaults decline cleanly to the general scan path with zero wrong answers.
- The diagnostic switch `RELATE_INDEX_DISTINCT_COUNT` allows instant rollback to the general path in production if needed.
