---
type: adr
area: engine
claim: d9d6e5bd48dd19612820d2d651355dfb3e9c98c7
date: 2026-12-22
deciders: Relate maintainers
name: 1020-a-nullable-ascending-first-page-is-served-from-complete-range-buckets
status: accepted
tags:
  - indexes
  - perf
title: A nullable ascending first page is served from complete range buckets
REFERENCES:
  - "[[adr/0555-operators-stream-rows-never-accumulate]]"
  - "[[adr/0956-ordered-distinct-facet-reads-one-node-per-key]]"
  - "[[adr/1010-specialisations-are-declared-switchable-and-differentially-tested]]"
---

# 1020: A nullable ascending first page is served from complete range buckets

## Context

`MATCH (n:L) RETURN n.k ORDER BY n.k LIMIT 10` is an ascending top-k query without
an explicit `IS NOT NULL` guard. Under the index-ordered scan contract
([ADR-0853](./0853-index-ordered-scan-stops-an-order-by-limit-window.md)),
an ordered range index walk is only engaged when conjuncts prove that null values
are rejected. Because range indexes do not index null property values, a query
without `IS NOT NULL` previously declined to a full label scan followed by a
top-k sort, reading all nodes in label `L` even when `L` carries millions of
non-null values and a declared range index on `(L, k)`.

Under openCypher and Cypher 25 ordering semantics, `null` values sort **last**
in ascending order (`ASC`) and **first** in descending order (`DESC`). In an
ascending ordering, if at least `N` live non-null nodes exist in the index,
every one of those `N` smallest non-null nodes strictly precedes all null-valued
nodes. Any node whose property `k` is null cannot appear in the first `N` rows.
However, if fewer than `N` live non-null nodes exist in the entire graph, the
true first page of `N` rows must include trailing null nodes, which the range
index cannot supply on its own.

Per [ADR-1010](./1010-specialisations-are-declared-switchable-and-differentially-tested.md),
any execution path shortcutting the general scan must be formally declared,
independently switchable, and differentially verified.

## Decision

An ascending `ORDER BY n.k LIMIT N` query over a labelled node scan `(n:L)`
without `IS NOT NULL` is served directly by walking the range index on `(L, k)`
from its lowest key, subject to the following rules:

1. **Prefix proof and early decline**:
   The executor attempts to collect `N` live node IDs from the range index
   walk. If at least `N` live nodes are obtained from complete index buckets,
   those IDs form the exact first page and are emitted directly. If the index
   walk is exhausted before reaching `N` live node IDs (i.e. fewer than `N`
   non-null nodes exist in label `L`), the fast path declines and returns
   `None`, leaving the clause to the general scan, which scans all candidates
   and emits the correct trailing nulls.

2. **Bounded buffer adhering to ADR-0555**:
   The optimization is restricted to small first pages where `N <= 256`.
   In `nullable_prefix`, the buffered ID vector is strictly capped at `N`.
   When advancing through a bucket of tied keys, the prefix read takes at most
   `need = N - ids.len()` entries (`bucket.len().min(need)`). Because `n.k`
   is the sole `ORDER BY` key, every node in that bucket shares the exact same
   key value; taking the first `need` live nodes from the bucket satisfies
   the ordering contract while guaranteeing that buffer memory never exceeds
   `256 * size_of::<NodeId>() = 2 KB`. Memory usage remains strictly bounded
   and independent of graph or bucket size ([ADR-0555](./0555-operators-stream-rows-never-accumulate.md)),
   even when a single key holds 100,000 tied nodes.

3. **Exclusions**:
   - Secondary `ORDER BY` keys: Single-key `ORDER BY` (`order_items.len() == 1`)
     is strictly required. When secondary sort keys are present, tied nodes
     within a primary key bucket must be ordered according to those secondary
     keys; truncating a tied bucket at `N` would drop nodes that win on
     subsequent keys, so multi-key orderings stay on the general scan.
   - `DESC`: In descending order, nulls sort first. Since the range index
     does not index nulls, the prefix cannot prove the initial rows without
     scanning.
   - `SKIP`: Any non-zero skip requires proving both the skipped prefix and
     the page, and is excluded (`skip.is_none()`).
   - `DISTINCT`: An unguarded `DISTINCT` can project `null` as one of the
     distinct values; handled separately by facet reads
     ([ADR-0956](./0956-ordered-distinct-facet-reads-one-node-per-key.md)).
   - Filters (`WHERE`): Any residual filter on node properties or variables
     excludes this fast path (`np.where_clause.is_none()` and `fields.where_clause.is_none()`).
   - Property defaults: A declared property default could replace nulls with
     a non-null default value, altering sort positions (`!graph.has_property_defaults()`).

4. **Diagnostic off-switch and test hook (ADR-1010)**:
   The optimization is governed by `RELATE_NULLABLE_FIRST_PAGE`. Setting it to
   `off`, `0`, `false`, or `no` (case-insensitive) disables the fast path,
   forcing execution back to the general scan. A thread-local test override
   allows integration and differential tests to toggle the fast path on and off
   within a single process. Both `nullable_prefix` and `is_ordered_node_scan`
   consult this switch so that execution and `EXPLAIN`/`PROFILE` plan shapes
   remain consistent.

5. **Differential testing**:
   A dedicated randomized differential suite runs queries over datasets
   varying in null ratios, key tie counts, deletions, data types, and page
   limits, asserting identical result rows whether the optimization is enabled
   or disabled.

## Consequences

- Small ascending first-page queries (`LIMIT <= 256`) over range-indexed
  properties without `WHERE n.k IS NOT NULL` read at most `N` nodes instead of
  scanning the entire label.
- When fewer than `N` non-null nodes exist, the clean decline guarantees exact
  Cypher null-sort semantics with zero risk of dropped trailing nulls.
- Memory consumption is strictly bounded by 2 KB (at most 256 `NodeId`s).
- The diagnostic switch `RELATE_NULLABLE_FIRST_PAGE` provides an immediate
  operational escape hatch and bisection tool.
