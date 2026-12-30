---
type: adr
area: engine
claim: ae9f74c83e212b2a1faad4a9cf9ae22da6e41d32
date: 2026-12-29
deciders: Relate maintainers
name: 1072-fulltext-prohibited-optional-group
status: accepted
tags:
  - executor
  - index
  - perf
  - search
title: A fulltext group whose every optional term is prohibited admits no document
REFERENCES:
  - "[[adr/0927-fulltext-grouping-parentheses-and-clause-modifiers]]"
  - "[[adr/0951-fulltext-and-leapfrog-from-rarest-required-list]]"
  - "[[adr/1031-fulltext-mandatory-group-live-alternative]]"
---

# 1072: A fulltext group whose every optional term is prohibited admits no document

## Context

The fulltext scan opens a posting-list cursor for every leaf of the parsed
group tree before the merge admits a document
([ADR-0927](./0927-fulltext-grouping-parentheses-and-clause-modifiers.md)
decision 5). A subgroup whose optional ways to match are all excluded by its
own `MustNot` clauses can never admit a document, yet its cursors are opened
and read. On the reported fixture — 4,096 documents carrying `common`, the
last also `needle`, the rest `other` — `needle OR (other -other)` reads 8,191
postings (one `needle`, 4,095 `other` for the `Should`, 4,095 `other` for the
`MustNot`) to return the single `needle` document.

The tree already detects one unsatisfiable shape: a `Must` exact term that is
also an exact `MustNot` term of the same field. It stops there, because
without a `Must` a group admits on any matching `Should`. But when every
`Should` is an exact term that the group's own `MustNot` clauses prohibit in
the same field, admission is impossible for the same algebra: some `Should`
must match, and any document matching one is excluded by the `MustNot` that
prohibits it.

## Decision

`Group::has_contradictory_terms` proves a second unsatisfiable shape beside
the existing `Must` contradiction. A group with no `Must` clause admits no
document when it has at least one `Should` and every `Should` is an exact term
that is also an exact `MustNot` term of the same field (the same property,
after analysis and `field:(...)` inheritance, boosts ignored). Such a group
compiles to an empty evaluation group, opening no cursor, exactly as the
existing `Must`/`MustNot` contradiction does.

The proof is deliberately narrow. A `Should` that is a nested group, a
phrase, a wildcard or a fuzzy term is not an exact term and blocks it, as does
a `MustNot` that is not an exact term of the same field. Under-proving only
leaves postings to be read; it never changes an answer. Scoring is untouched:
the empty group contributes nothing, and a surviving optional or required
sibling keeps its original addends, order and score bits.

## Alternatives

- **Specialise on the reported query shape.** Rejected: the rule is the
  general boolean-admission algebra, not a fixture.
- **Also prune phrase, wildcard and fuzzy `Should`s.** Rejected here: a
  multi-term or multi-valued target needs its own containment proof (a
  wildcard may match terms a prohibited exact term does not name), the subject
  of separate work; those shapes block the proof and read as before.
- **Leave it.** Reading a dense term's postings twice to return a document the
  surviving sibling already names is a cliff on a common workload.

## Consequences

- `needle OR (other -other)` reads one posting instead of 8,191; the reported
  repro drops from 8,191 to 1.
- The unsatisfiable-group rule widens by one shape; the existing `Must`
  contradiction, [ADR-0951](./0951-fulltext-and-leapfrog-from-rarest-required-list.md)'s
  required spine and
  [ADR-1031](./1031-fulltext-mandatory-group-live-alternative.md)'s live
  alternative stand unchanged. An emptied group has no live alternative and
  contributes nothing to the spine.
- PROFILE `postings_read` reads lower for the affected shape; no public
  surface, result or wire shape changes.
- Integration work pins cover the repro, the perturbations (clause order,
  boosts, nested groups, `$param` vs literal), the surviving-sibling score
  bits, and the field, group, phrase and wildcard boundaries that must keep
  reading.
