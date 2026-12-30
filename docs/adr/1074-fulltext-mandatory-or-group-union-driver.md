---
type: adr
area: engine
claim: 556cb334540d9d8b641d8d1defdbe0ca178272f8
date: 2026-12-29
deciders: Relate maintainers
name: 1074-fulltext-mandatory-or-group-union-driver
status: accepted
tags:
  - executor
  - index
  - perf
  - search
title: A mandatory full-text OR group drives the intersection from its live alternatives' union
REFERENCES:
  - "[[adr/0951-fulltext-and-leapfrog-from-rarest-required-list]]"
  - "[[adr/1010-specialisations-are-declared-switchable-and-differentially-tested]]"
  - "[[adr/1031-fulltext-mandatory-group-live-alternative]]"
---

# 1074: A mandatory full-text OR group drives the intersection from its live alternatives' union

## Context

[ADR-0951](./0951-fulltext-and-leapfrog-from-rarest-required-list.md) chooses
the full-text merge's candidate documents by leapfrogging its required leaves,
rarest first; a required leaf is the `Must` spine.
[ADR-1031](./1031-fulltext-mandatory-group-live-alternative.md) adds one rule:
a mandatory group whose `Should` alternatives shrink to one live term
contributes that term. A group with two or more live alternatives contributes
nothing, because it requires no *particular* leaf — yet it does require
membership in the union of its alternatives. `(needle OR rare) AND common` over
4,096 documents carrying `common`, one carrying `common needle` and one
`common rare`, admits two documents, but with only `common` on the spine the
merge reads all 4,099 entries. Both alternatives are live, so the single-live
rule cannot drive it. The leapfrog's list already unions one leaf's cursors
(its fields, a fuzzy expansion); the alternatives are that shape one level up.

## Decision

A group with no `Must` of its own and two or more live `Should` alternatives
contributes **one** required unit — the union of the live leaves its
alternatives can match through — beside the `Must` spine and the one-live rule.
Every admitted document comes through one alternative, so the union is
necessary; no particular leaf is required. A required unit is now a *set* of
leaves, a single leaf the set of one.

- **Eligibility.** A unit joins the spine only when every leaf in it can seek;
  a non-seekable alternative (a wildcard or phrase) leaves the union off the
  spine, so the stated `Must` spine keeps the leapfrog it earns — the policy
  the one-live rule applies to a lone alternative. A `Must` leaf's
  seekability stays the whole-query eligibility decision it was.
- **The leapfrog and its ranking are otherwise unchanged.** Units rank by
  summed document frequency, rarest first; the rarest proposes, every other
  unit seeks to it, and the driver's cursors advance rather than seek. A unit
  of several leaves proposes a document any one carries.
- **The cost comparison, no cutoff constant.** Leapfrog is chosen when
  `df_driver * (1 + sum over other seekable cursors of log2 df) < sum of every
  seekable df`, the driver's own cursors excluded. A union no smaller than the
  rarest single leaf is not the driver, and the gate charges its cursors like
  any other non-driver; a dense union reads through.
- **Same operator, same scores.** The `(cursor, addend)` pairs, their order,
  the fold, the evaluation, the top window and the filter gate stay the
  sequential merge's own, so ids, order and score bits are unchanged. No new
  executor rung and no new predicate compiler.

## Alternatives considered

- **Leave it.** Reading 4,099 postings to score two documents is a cliff on
  the ordinary required-alias query. Rejected.
- **Restrict the union to a flat disjunction of exact terms.** A
  specialisation firing for one shape
  ([ADR-1010](./1010-specialisations-are-declared-switchable-and-differentially-tested.md)):
  the union is sound for any live alternative whose leaves seek, fuzzy ones
  included, and the cost comparison keeps a large union sequential. Rejected.
- **Treat the alternatives as separate required leaves.** Wrong: a document
  need match only one, so requiring all would empty the scan.

## Consequences

- The reported shape reads the alternatives' entries plus one `common` seek
  per surviving candidate: four postings instead of 4,099, the same two
  documents with the same score bits.
- `EvalGroup::required_leaves` becomes `required_units` (a unit a leaf set);
  the leapfrog names a unit where it named a leaf.
- PROFILE `postings_read` drops for mandatory multi-alternative groups; no
  public surface, result or wire shape changes.
- The battery gains mandatory multi-alternative shapes; the generated-data
  differential still pins both streams to the document walk's answers.

## Acceptance

- The differential suite, over generated data after seeded writes, requires
  identical ids, order and score bits through the sequential stream and the
  leapfrog pinned on.
- PROFILE work pins cover the reported shape and its perturbations (clause
  order, `+` modifiers, `$param` vs literal, boosts), overlapping documents,
  repeated terms, exclusions, multiple fields, the OR-only control staying
  sequential, and the cost crossover.
