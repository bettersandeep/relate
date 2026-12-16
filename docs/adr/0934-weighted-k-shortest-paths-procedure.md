---
type: adr
area: engine
claim: d81b14291ab944e5eeff92bdbae8cab21bf220b0
date: 2026-12-16
deciders: MemoryDB maintainers
name: 0934-weighted-k-shortest-paths-procedure
status: accepted
tags:
  - executor
  - pattern-matching
  - procedures
title: Native weighted k-shortest loopless paths procedure apoc.algo.kShortestPaths
REFERENCES:
  - "[[adr/0463-expression-allocation-budget]]"
  - "[[adr/0823-weighted-shortest-path-dijkstra-procedure]]"
---

# 0934: Native weighted k-shortest loopless paths procedure apoc.algo.kShortestPaths

## Context

[ADR-0823](./0823-weighted-shortest-path-dijkstra-procedure.md) introduced `apoc.algo.dijkstra` to compute the single minimum-weight path over numeric relationship properties, explicitly deferring k-shortest weighted paths (Yen's algorithm) to a separate procedure and ADR.

Routing, fallback-path, and sensitivity workloads often need the top `k` lowest-cost loopless paths between two nodes (for example, alternative routes when the cheapest path is unavailable). Cypher's `SHORTEST k` ranks by hop count rather than numeric edge weights, while ranking variable-length `MATCH` paths in Cypher requires enumerating and sorting all candidate paths.

## Decision

Register and implement `apoc.algo.kShortestPaths` as a built-in read procedure backed by `RowProducer::ApocAlgoKShortestPaths` in the executor:

```cypher
CALL apoc.algo.kShortestPaths(
  startNode,
  endNode,
  relTypesAndDirections,
  weightPropertyName,
  k
  [, defaultWeight]
) YIELD path, weight
```

- **Inputs and validation:** `startNode`, `endNode`, `relTypesAndDirections`, `weightPropertyName`, and optional `defaultWeight` share the exact grammar, snapshot-visibility, and non-negative finite weight validation of `apoc.algo.dijkstra` ([ADR-0823](./0823-weighted-shortest-path-dijkstra-procedure.md)). `k` is a positive `INTEGER` bounded to `1..=64`; non-integer, zero, negative, or out-of-range values fail with a typed argument error. `null` or missing endpoints yield zero rows; `startNode = endNode` yields a single zero-hop path with `weight = 0.0`.
- **Execution contract (Yen's algorithm):** Runs Yen's k-shortest loopless path algorithm directly over `ExecGraph` adjacency slices using the shared binary-heap Dijkstra search parameterized by excluded prefix nodes and excluded `(spurNode, RelId)` continuations (no graph mutation).
- **Path identity and ties:** Parallel relationships between the same pair of nodes are distinguished by `RelId`; candidate paths are deduplicated by their relationship-id sequence, and equal-weight ties are ordered deterministically by discovery order.
- **Resource and cancellation bounds:** Checks `graph.cancel_tick()` on every spur iteration and popped Dijkstra node, and accounts for accepted paths, candidate heap storage, and spur Dijkstra state through `WorkspaceCharge` ([ADR-0463](./0463-expression-allocation-budget.md)).

## Alternatives considered

- **Adding an optional `k` parameter to `apoc.algo.dijkstra`:** Breaks compatibility with the established 4/5-argument `apoc.algo.dijkstra` signature where the 5th argument is `defaultWeight`. Rejected in favor of a separate procedure.
- **Unbounded `k`:** Allows a single call to retain arbitrarily many candidate paths before exhausting the pool. Bounding `k` to `1..=64` matches practical fallback-routing use cases while `WorkspaceCharge` remains the hard memory ceiling.

## Consequences

- Callers can retrieve up to 64 cheapest loopless weighted routes natively across all client surfaces without enumerating all variable-length paths.
- `SHOW PROCEDURES` lists `apoc.algo.kShortestPaths` alongside `apoc.algo.dijkstra`, sharing the same filter parser, weight validation, MVCC snapshot semantics, cancellation ticks, and memory accounting.
