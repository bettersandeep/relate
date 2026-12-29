---
type: adr
area: engine
claim: 7021c6d00a4d9f1b2d3009acf588a94d18072f62
date: 2026-12-23
deciders: Relate maintainers
name: 1030-start-selection-for-id-and-anonymous-nodes
status: accepted
tags:
  - pattern-matching
  - planner
title: Start selection for id-known and anonymous indexed nodes
REFERENCES:
  - "[[adr/0350-bound-node-pivot-for-pattern-expansion]]"
  - "[[adr/0351-cheapest-element-start-for-unbound-patterns]]"
---

# ADR-1030: Start selection for id-known and anonymous indexed nodes

## Context

[ADR-0351](./0351-cheapest-element-start-for-unbound-patterns.md) chooses the
cheapest element of an unbound path pattern as the walk's start, walking the
prefix backward ([ADR-0350](./0350-bound-node-pivot-for-pattern-expansion.md))
and the suffix forward. Two common spellings of "expand from a node I already
know" still fell back to scanning the far side on every input row:

1. **Identity comparisons (`id(n)`, `elementId(n)`, or `n` under `=` or `IN`).**
   The candidate funnel (`pattern_walk/candidates/seek.rs`) already seeks these
   directly, but `endpoint_estimate` did not price them. An unlabeled node with
   `WHERE elementId(p) = x` was priced as an unmeasured full-graph scan, and a
   labeled node was priced by its label cardinality. Inline `WHERE` on an
   unlabeled node, `(p WHERE elementId(p) = x)`, was also not hoisted into the
   enclosing `MATCH` clause's `WHERE`, preventing both pricing and seeking.
2. **Anonymous elements with selective predicates (`(:Post {ID: x})`).**
   Start selection restricted pivot eligibility to `node.variable.is_some()`
   because `backward_continue` resumed `match_node(pm, pivot, ..., None, ...)`
   and relied on the pivot's variable binding in `row` to recover the start
   node — disqualifying anonymous indexed nodes and causing a redundant graph
   read even for named starts.

## Decision

Extend start selection across `relate-ir`, `relate-planner`, and
`relate-executor` with zero added storage or memory overhead:

1. **Canonical identity-comparison recognizer in `relate-ir`.**
   Add `IdentityForm` (`Entity`, `Id`, `ElementId`), `identity_form`, and
   `identity_comparison` (oriented via `orient()` so `=` reads from either
   operand while `IN` reads only from the left) in `relate-ir/src/recognize.rs`.
   Both `ids_seek_expr` and start-selection pricing share this single
   recognizer.
2. **Identity level in `PatternStats` and `endpoint_estimate`.**
   Add `PatternStats::id_rows(&self, var, conjunct) -> Option<u64>` (with a
   default `None`), delegated through `StatsMemo` and `GraphPatternStats` to
   `GraphStats::id_rows` → `ids_seek_rows` (reusing `ids_seek_expr`).
   `endpoint_estimate` checks `id_hits` immediately after `endpoint_bound` and
   before index levels, requiring no label and respecting `USING SCAN`. Under
   `=` with a `NULL` bound, `ids_seek_expr` returns `Some(Vec::new())` (0 rows)
   instead of declining to a scan.
3. **Anonymous starts via `WalkPivot`.**
   Carry `WalkPivot { idx, id }` through `match_backward` / `backward_continue`
   and resume the forward suffix walk via `match_node(pm, pivot.idx, row2,
   used2, Some(pivot.id), pivot.idx as u32, sink)`. Remove the
   `variable.is_some()` filter from `select_start_plan` and
   `has_row_dependent_node_predicate`.
4. **Hoist id-naming inline `WHERE` on unlabeled nodes.**
   Extend `hoist_match_inline_where` in `relate-planner/src/rewrite.rs` to
   hoist a self-contained inline `WHERE` when any conjunct matches
   `identity_comparison` on the node's variable, even when `node.labels` is
   empty.

## Alternatives considered

- **Synthesize an internal variable name for anonymous nodes during rewrite.**
  Rejected: pollutes row schemas, variable sets, and explain output when the
  backward walk only needs the already-selected `NodeId` to resume at the
  pivot.
- **Duplicate `id()`/`elementId()` parsing in the planner.**
  Rejected: violates the single-recognizer rule; delegating `id_rows` through
  `PatternStats` to `ids_seek_rows` guarantees the priced count matches the
  seek the funnel executes.

## Consequences

- Expanding from an `id()`/`elementId()`-known node (labeled or unlabeled,
  mirrored `=`, `IN`, `$param`, literal, or inline `WHERE`) or from an
  anonymous indexed node starts at that node instead of scanning the opposite
  label.
- Named starts also avoid a redundant graph read when resuming the forward
  suffix walk after the backward prefix completes.
- Patterns served by the variable-length frontier engine keep their existing
  start selection.
- Result order without `ORDER BY` may differ for affected queries.

## Later references

- [ADR-1073](./1073-gpm-fixed-prefix-start-selection-and-null-equality-pricing.md)
  extends start selection to nodes behind a fixed prefix in the GPM engine and
  prices null equalities as zero rows in `GraphStats::equality_rows`.
