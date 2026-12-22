---
type: adr
area: engine
claim: b36b9e03d1e1ce8beb15efe1cb44bd3dcdf5dbe2
date: 2026-12-23
deciders: Relate maintainers
name: 1033-filtered-nearest-over-the-point-index
status: accepted
tags:
  - executor
  - index
  - perf
title: Filtered exact nearest over the POINT index, one boolean equality on the same node
REFERENCES:
  - "[[adr/0957-index-read-counters-and-profile-attribution]]"
  - "[[adr/0991-exact-nearest-over-the-point-index]]"
  - "[[adr/1010-specialisations-are-declared-switchable-and-differentially-tested]]"
---

# 1033: Filtered exact nearest over the POINT index, one boolean equality on the same node

## Context

[ADR-0991](./0991-exact-nearest-over-the-point-index.md) serves the
unfiltered nearest window from the POINT index's R\*-tree walk. A page that
also asks one equality — `MATCH (n:Place {ok: true}) RETURN
point.distance(n.p, $o) AS d ORDER BY d LIMIT k` — keeps the ordinary plan:
the label scan reads every node and the window sorts, although the equality
is the page's only residual and the walk already delivers distance order.
The equality may be spelled inline or as a clause `WHERE`; the planner
folds one `n.key = value` conjunct into the pattern's property map, so both
spellings reach the executor as the same pattern.

A filtered page cannot be filled by distances alone: a prefix holding k real
distances may hold no matching node. Serving k answers needs a prefix long
enough to contain k matches, and an argument that the k-th match is the k-th
nearest match.

## Decision

- **Shape.** One `MATCH` over one labelled node pattern whose only residual
  is one equality between a property of that node and a boolean literal or
  parameter, carried in the pattern's property map (the folded clause
  `WHERE`): no other predicate, no inline `WHERE`, the distance alias
  ascending as the first order key, optionally one projected alias
  ascending second, a constant `SKIP`, a positive constant `LIMIT`, no
  `DISTINCT` or grouping. `skip + limit` is the page size `k`.
- **Serve.** Walk a prefix of the tree in distance order with all ties at
  the prefix's outer distance ([ADR-0991](./0991-exact-nearest-over-the-point-index.md)'s
  `k + skip` rule), keep the nodes whose equality holds at the snapshot,
  and stop when the page holds `k` matches. The prefix starts at `4k` and
  grows fourfold while matches are short. Exactness: if at least `k`
  matches lie among the first `4k` points, the `k`-th nearest match is
  within those `4k`, and the walk's tie completion at the boundary keeps
  every point tied with the page's last distance, so ties order exactly as
  the scan. A prefix that cannot fill the page within the budget declines
  to the ordinary plan.
- **Budget and constants.** The budget is `min(equality-bucket estimate /
  2, 512)`, and the arm admits a filtered page only when `4k` fits it. The
  estimate prices the walk; it never promises that matches exist. Pages up
  to 128 (the `512 / 4` admission bound) are served; larger pages keep the
  scan.
- **Counter.** One served filtered page is one read
  ([ADR-0957](./0957-index-read-counters-and-profile-attribution.md)),
  however many prefixes it took: the page is the arm's outcome and the
  prefixes are its internals. The counting seam sits in the arm, where the
  page exists.
- **Switch.** `RELATE_POINT_FILTERED_NEAREST=off` runs the ordinary plan
  ([ADR-1010](./1010-specialisations-are-declared-switchable-and-differentially-tested.md)):
  a diagnostic, read per admission so one session can compare both plans,
  and it dies with the arm.
- **Composable operators.** `Scan` + `Filter` + the top-k window express
  the answer but read the whole label: the scan has no key order, so it
  cannot stop before its last node. A radius seek needs the radius the
  query does not have, and the unfiltered walk cannot see the residual.
  This is not a new rung: it widens ADR-0991's candidate source to one
  folded boolean equality, consumes the general evaluator (the property
  equality read) rather than a new predicate subset, subsumes and retires
  nothing, and leaves the walk, the window and the decline rules in place.
- **Declines.** A non-boolean equality; more than one residual, `OR`,
  `NOT`, arithmetic or any computed predicate; a second order key that is
  not a projected alias; `force_scan`; pending writes or a pinned older
  snapshot; `skip + limit` above the walk's bound; a budget below `4k`;
  matches sparser than the budget; a malformed or raising distance value.
- **Test.** Differential: every filtered page equals its unindexed twin's
  rows and order, on and off, over generated schemas that vary the label,
  the key name, the boolean density from 0 to 100 %, and row counts across
  the prefix-boundary sizes, including nodes with missing or null points.
  `PROFILE` shape: the base query and the syntactic perturbations — inline
  versus clause `WHERE`, `$param` versus literal, reversed distance
  operands, ties at the page boundary — land on the same walker rung, and
  arithmetic predicates keep the scan.

## Alternatives considered

- **Filter after the page.** Rejected: this engine filters before it pages,
  and filtering a page of `k` distances can return fewer than `k` rows.
- **A fixed over-fetch factor with no budget.** Rejected: sparse matches
  would read the tree through repeated prefixes with no bound, and no
  decline would ever fire.
- **A general filtered ordered walk for any predicate.** Rejected: only an
  equality has a candidate estimate to price the prefix; `OR`, `NOT` and
  arithmetic have none, and each widening round would degrade into a scan.
- **A new operator or rung.** Rejected: the existing walk, window and
  predicate seam express the shape; a new rung would need the class-wide
  speedup argument AGENTS.md requires and would subsume nothing.

## Consequences

- A filtered nearest page reads only its prefixes; `PROFILE` reports the
  same walker rung and `SHOW INDEXES` counts one read per served page.
- The equality estimate can be wrong. An underestimate declines and the
  scan runs; an overestimate spends prefixes up to the budget and then
  declines. Answers never change.
- The admissible projection list is wider than ADR-0991's two aliased
  items: the page may project the distance alone, or the distance beside
  direct properties of the same node, and those items cannot change which
  nodes the walk returns.
- ADR-0991's "any `WHERE` declines" narrows to "any `WHERE` beyond the one
  folded boolean equality", recorded as a Later references note there.
- The switch dies with the arm when a general ordered-filter operator
  supersedes it.
