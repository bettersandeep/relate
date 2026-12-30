---
type: adr
area: engine
claim: 899f2b729722e0f04350685acf82a0b3d2d5d903
date: 2026-12-23
deciders: Relate maintainers
name: 1031-fulltext-mandatory-group-live-alternative
status: accepted
tags:
  - executor
  - search
title: A mandatory fulltext group's only live alternative joins the required spine
REFERENCES:
  - "[[adr/0927-fulltext-grouping-parentheses-and-clause-modifiers]]"
  - "[[adr/0951-fulltext-and-leapfrog-from-rarest-required-list]]"
---

# 1031: A mandatory fulltext group's only live alternative joins the required spine

## Context

[ADR-0951](./0951-fulltext-and-leapfrog-from-rarest-required-list.md) gives the
fulltext merge a candidate stream driven by the query's required leaves, and
defines them as the `Must` spine: a group with no `Must` of its own requires no
particular leaf, only that some `Should` alternative matches. The rule is exact
for admission and already ends a scan when every alternative of a mandatory
group is dead; it stops one step short of the alternatives narrowing to one
live term, and that shortfall costs the seek. With `common` in every document
and a group of aliases of which only `needle` exists in the index,
`common AND (needle OR absent)` returns exactly what `common AND needle`
returns, yet the group keeps `needle` off the spine: the scan reads every
`common` posting (4,097 on the reported fixture) where the plain intersection
reads two.

## Decision

A group with no `Must` clause of its own contributes the leaves of its single
live `Should` alternative to the required set, recursively through a nested
group. A leaf is live when a cursor opened for it -- a fact the compiled query
already holds. Every other part of
[ADR-0951](./0951-fulltext-and-leapfrog-from-rarest-required-list.md) stands:
the same leapfrog, cost comparison, eligibility for seekable lists and
accounting. A group with two or more live alternatives still requires no
particular leaf. A lone live alternative contributes only when every one of
its leaves can seek; a non-seekable one (a wildcard union or a phrase) is left
off the spine, so the stated required leaves keep the leapfrog they earn.

Scoring is untouched: the required set chooses which documents the merge
visits, and at a surviving document every addend, the fold, the boolean
evaluation, the top window and the filter gate are the sequential merge's own,
so ids, order and score bits are unchanged and no operator or rung is added.

The change follows from the admission rule -- a group with no `Must` admits on
any `Should` matching, so with one live alternative that alternative is
necessary -- yet ADR-0951 states the required set as the `Must` spine alone.
That sentence is the rule the operator implements, so this record amends it
rather than reading it away.

## Alternatives

- **Leave the required set as it is.** Rejected: it reads every posting of the
  dense term to return the document the live alternative already indexes.
- **A second, bespoke intersection path for the shape.** Rejected: it would
  duplicate the fold and evaluation the merge shares; the required-leaf walk is
  the one place the operator decides its candidates.

## Consequences

- A mandatory group with one live alternative reads about `df_driver * (number
  of required leaves)` entries; the reported repro reads two postings instead
  of 4,097, with the same answer and score bits.
- The required-leaf definition widens by one rule; ADR-0951's leapfrog, cost
  comparison, eligibility and accounting bullets stand unchanged.
- PROFILE `postings_read` and first-search latency read lower for the affected
  shape; no public surface, result or wire shape changes.
- The executor work pins cover the new spine and its perturbations (boosted,
  nested and wildcard-dead single-live groups) and the two-live and
  non-seekable cases; the integration work pins for the one-live group are
  re-pinned, answers unchanged.

## Later references

- [ADR-1074](./1074-fulltext-mandatory-or-group-union-driver.md) generalises
  the one-live rule to two or more live alternatives: they contribute the
  union of their live leaves as one required unit. What a two-live group does
  on the spine therefore changes from this record's Consequences; everything
  else above stands.
