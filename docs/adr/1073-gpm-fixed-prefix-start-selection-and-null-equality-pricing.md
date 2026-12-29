---
type: adr
area: engine
claim: 347c35f385ff5eba5501da062dcd83f18d3f8228
date: 2026-12-29
deciders: Relate maintainers
name: 1073-gpm-fixed-prefix-start-selection-and-null-equality-pricing
status: accepted
tags:
  - pattern-matching
  - planner
title: GPM fixed-prefix start selection and null equality pricing
REFERENCES:
  - "[[adr/0350-bound-node-pivot-for-pattern-expansion]]"
  - "[[adr/0351-cheapest-element-start-for-unbound-patterns]]"
  - "[[adr/1030-start-selection-for-id-and-anonymous-nodes]]"
---

# ADR-1073: GPM fixed-prefix start selection and null equality pricing

## Context

[ADR-1030](./1030-start-selection-for-id-and-anonymous-nodes.md) extended start
selection to identity-known and anonymous indexed nodes on the classic
fixed-length walker, leaving two gaps:

1. **Variable-length and quantified patterns (GPM engine).** A pattern with a
   variable-length or quantified hop (`-[:R*1..2]-` or `-[:R]-{1,2}`) routed to
   the GPM walk (`exec/gpm/mod.rs`), which always started at its first element.
   When a selective or bound node sat behind one or more leading fixed hops
   (e.g. `MATCH (c:Chunk)-[:MENTIONS]->(e:Entity {id: 7})-[:MENTIONS*1..2]-(y)`),
   the walk scanned the entire first label instead of seeking `e`.
2. **Null equality pricing in `GraphStats`.** `GraphStats::resolve_seek_value`
   filtered out `Value::Null`, so `GraphStats::equality_rows` returned `None`
   ("unmeasured") for a null equality instead of `Some(0)`. On an anonymous
   indexed node (`(:Entity {id: k})` with `k = null`), where the far-node probe
   does not run, start selection fell back to scanning the opposite label.

## Decision

1. **Fixed-prefix start selection in GPM (`exec/gpm/middle_start.rs`).**
   - Before starting at element 0, price every node reachable over the pattern's
     leading single fixed hops using the same `GraphStats::estimate` that the
     classic walker uses.
   - When a later prefix node is strictly cheaper than element 0 — and no path
     selector or shortest-path function is present (whose tie-breaking depends
     on enumeration order), and the candidate node's own predicates read only
     already-bound names — start from that node.
   - Search the fixed prefix backward as `(NodeId, RelId)` ids only, then
     replay each matched prefix forward through GPM's existing node-admission,
     relationship-binding, uniqueness, inline/early-predicate, and
     deferred-error pipeline before continuing the walk machine past the chosen
     node. One set of semantic rules governs both start paths.
   - Parallel `count(*)` (`exec/gpm/parallel_count.rs`) shares matched prefix
     states across workers in bounded batches.
2. **Price null equalities as zero rows (`exec/graph_stats.rs`).**
   - Keep `Value::Null` when resolving values for `PatternStats::equality_rows`
     so a declared RANGE index prices `= null` (and any other unmatchable value)
     as `Some(0)`, while comparison and text seeks keep filtering out nulls.

## Alternatives considered

- **Reverse the entire GPM pattern including variable-length/QPP hops.**
  Rejected for now: reversing quantified group variables, interior filters, and
  path-mode uniqueness requires a full bidirectional GPM walk; starting inside
  the fixed prefix and replaying forward covers the common selective-middle-node
  case with zero semantic duplication.
- **Filter backward hops by all property predicates instead of replaying forward.**
  Rejected: duplicating inline/early predicate evaluation and deferred error
  handling in the backward pass risks semantic drift.

## Consequences

- Variable-length and quantified patterns with a bound or selective node behind
  a fixed prefix seek that node instead of scanning the first label, in both
  row-returning and parallel `count(*)` modes.
- Anonymous indexed nodes with `null` equalities price as zero rows and no
  longer scan the opposite label.
- Known nodes *behind* a variable-length or quantified hop still start at
  element 0.
- Result order without `ORDER BY` (and which rows a bare `LIMIT` keeps) may
  differ for affected queries.
- No public API, storage format, or memory-overhead change.
