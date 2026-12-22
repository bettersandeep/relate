---
type: adr
area: engine
claim: 7fc2da3cd4bf65efd424a8a04c116424b2f900c3
date: 2026-12-21
deciders: Relate maintainers
name: 0991-exact-nearest-over-the-point-index
status: accepted
tags:
  - executor
  - index
  - perf
title: Exact nearest over the POINT index, served as an ordered start source
REFERENCES:
  - "[[adr/0018-concurrent-snapshot-reads]]"
  - "[[adr/0549-point-index-rtree-via-rstar]]"
  - "[[adr/0853-index-ordered-scan-stops-an-order-by-limit-window]]"
---

# 0991: Exact nearest over the POINT index, served as an ordered start source

## Context

`MATCH (p:Place) RETURN p.i AS id, point.distance(p.p, $origin) AS d
ORDER BY d, id LIMIT k` reads every `:Place` node: the POINT index only
answers a radius, and no radius is known for "the k nearest". At one million
points the scan costs 1.3 to 2.6 s whatever `k` is. The R\*-tree behind the
index ([ADR-0549](./0549-point-index-rtree-via-rstar.md)) can answer it in
distance order. A community patch showed the shape; its staleness rule
(serve only an index frozen at its build snapshot, never again after any
commit in the store) disabled the walk for good after the first write.

## Decision

Serve the query above from a best-first walk of the POINT index's tree, as a
candidate source for the existing top-k window.

- **Shape.** One `MATCH` over one labelled node pattern with no `WHERE`; two
  aliased items (the key property and `point.distance(n.key, origin)` with
  the origin a literal, parameter or constant `point({x, y})`, either
  argument order); order by the distance alias ascending, optionally then
  the property alias ascending; an optional constant `SKIP`; a positive
  constant `LIMIT`. Anything else keeps its plan.
- **Why a candidate source, not a new rung.** This is the
  [ADR-0853](./0853-index-ordered-scan-stops-an-order-by-limit-window.md)
  shape: the walk produces candidate ids in an order only the index knows,
  and the existing window and its saturation rule do the rest. No new
  executor rung, no new predicate or expression compiler: a leaf's distance
  is the engine's own `point.distance` core, and a branch's bound is the
  same core over the gap to the branch's box, shrunk by a rounding slack so
  it never exceeds a leaf distance below it. Composable operators cannot
  express it: `Scan` with `Filter` and the window reads the whole label,
  and the radius seek needs a radius up front. It subsumes no existing rung
  and deletes none.
- **Exactness.** The walk returns the `k + skip` nearest leaves and every
  leaf tied with the last, so the window orders ties exactly as a scan
  would. A node with no value, or a value that is not a finite Cartesian-2D
  point, has a null or non-finite distance and sorts after every real one;
  a full page of real distances is therefore exact. A page the index cannot
  fill with real distances declines.
- **Staleness.** The pair is drained first, like every declared seek, so
  the tree holds each live node's live position. Deletes and label or
  property removals do not dirty-mark the pair and can leave dead leaves:
  every leaf the walk returns is revalidated at the query snapshot, dead
  ones are skipped and the walk restarts past them. Dead leaves are
  remembered only while no write has run since the query began and the node
  is not dirty; once 256 are remembered they are unposted from the index. A
  walk that ran out of budget among dead leaves is retried once after they
  are remembered. A write that overlaps the walk discards its result.
- **Declines to the ordinary plan.** Any `WHERE`, descending order, an
  expression key, `DISTINCT`, grouping, an origin that is not a finite
  Cartesian-2D point, a store view with pending writes or a pinned older
  snapshot (the tree is always the latest state), `skip + limit` above 8192
  (the walk is bounded at `max(1024, 16 × (skip + limit))` queued entries),
  and a tie group that outgrows that bound.
- No new syntax, procedure, setting or wire field. Results are identical to
  the scan's; only the node reads differ.

## Alternatives considered

- **Freeze the index at its build snapshot** (the patch's rule) — rejected:
  one commit anywhere, even to another label, disables nearest permanently,
  and no rebuild path exists.
- **Rebuild the tree when it goes stale** — rejected: a rebuild costs
  seconds at a million points, and the drain already keeps the tree current;
  only dead leaves need handling.
- **Hilbert-key range, grid rings, centroid clusters, parallel top-k scan** —
  not taken for this slice: the tree already exists and answers the shape
  exactly; the scan form stays the fallback.

## Consequences

- Measured on one machine at moderate, uneven load (1-minute load 6 to 21),
  uniform and metro-skewed points, scan and walk back to back: at one
  million points `k` = 1 and 10 run in 12 to 73 microseconds against 1.3 to
  3.9 s for the scan, and `k` = 1000 in 2.2 to 3.9 ms against about 1.3 s.
  Every answer equals the scan's, ties included, before and after edits.
- The index costs what it did (about 62 logical bytes per point); the walk
  adds no structure. An edit costs the existing dirty-mark; the next walk
  pays the drain.
- A delete burst of any size costs one walk that finds the dead leaves (5 ms
  after deleting the 10 000 nearest of a million), then none.
- Out of scope, follow-ups: filtered nearest (a residual filter above the
  walk), WGS-84 (needs a sound great-circle lower bound per branch), 3D, and
  other order keys.

## Later references

The filtered nearest follow-up named in Consequences is delivered by
[ADR-1033](./1033-filtered-nearest-over-the-point-index.md): one boolean
equality on the same node, carried in the pattern's property map (the
planner folds a clause `WHERE` conjunct into it), served by growing a
tie-complete distance prefix within a budget. "Any `WHERE` declines"
here narrows to any `WHERE` beyond that one folded equality. The counter
of [ADR-0957](./0957-index-read-counters-and-profile-attribution.md)
applies to it as one read per served page; every other clause of this
ADR stands unchanged.
