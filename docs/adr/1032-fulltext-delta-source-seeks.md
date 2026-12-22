---
type: adr
area: engine
claim: c561e3b29e54b913814a4b56335d8c926b9ed1ec
date: 2026-12-23
deciders: Relate maintainers
name: 1032-fulltext-delta-source-seeks
status: accepted
tags:
  - executor
  - index
  - perf
  - search
title: The corrected full-text source seeks, so a delta serve can leapfrog
REFERENCES:
  - "[[adr/0463-expression-allocation-budget]]"
  - "[[adr/0778-fulltext-inverted-corpus-posting-scans]]"
  - "[[adr/0930-fulltext-profile-corpus-outcomes-and-build-time]]"
  - "[[adr/0951-fulltext-and-leapfrog-from-rarest-required-list]]"
  - "[[adr/0954-fulltext-corpus-edit-journal]]"
  - "[[adr/0973-fulltext-delta-ranking-over-the-edit-journal]]"
  - "[[adr/1010-specialisations-are-declared-switchable-and-differentially-tested]]"
---

# 1032: The corrected full-text source seeks, so a delta serve can leapfrog

## Context

[ADR-0973](./0973-fulltext-delta-ranking-over-the-edit-journal.md) ranks
exact-term hits after a few committed edits from the stale corpus plus an
overlay of the edited documents, feeding corrected sources into the one
ranked merge ([ADR-0778](./0778-fulltext-inverted-corpus-posting-scans.md)).
It records that the delta source is not seekable, so a delta serve takes the
sequential merge rather than the leapfrog join
([ADR-0951](./0951-fulltext-and-leapfrog-from-rarest-required-list.md)). A
corrected source is still a posting list: the stale list with edited
documents skipped, their fresh entries merged in, and a corrected document
frequency. A sparse AND whose rare term is corrected thus reads every common
term's postings through, where the rare list could drive the leapfrog.

## Decision

1. **The corrected source is seekable.** It carries its corrected document
   frequency — stale length less the edited entries it drops plus the fresh
   entries — and advances both heads to a target: the stale iterator seeks
   past it, the sorted fresh additions bisect to it.
2. **It joins the existing seek decision.** `seekable_df` reports the
   corrected frequency as a weighted or restricted source does, and `next_ge`
   seeks the corrected stream, so the cost comparison and the rarest-first
   driver price it by the documents a rebuild would carry.
3. **ADR-0951's eligibility and cost comparison are otherwise unchanged.** A
   required leaf whose cursors are all seekable can still drive the
   rarest-first leapfrog; a lazily merged source still reads to the target
   and cancels out of the comparison.
4. **The answer is a rebuild's.** The seek reaches the documents the
   sequential merge would; the stream, scores and order are unchanged, bit
   for bit. An untouched term keeps its stale list and seeks it identically.
5. **Only delta serves move.** The seek applies to the corrected sources of
   a serve [ADR-0973](./0973-fulltext-delta-ranking-over-the-edit-journal.md)
   already admits — an all-exact-term tree over a stale corpus and a bounded
   journal ([ADR-0954](./0954-fulltext-corpus-edit-journal.md)). Every
   non-exact shape, overflow, cold slot, pinned reader and budget refusal
   ([ADR-0463](./0463-expression-allocation-budget.md)) still rebuilds.

The seek is the general posting-list seek, not a data-shape specialisation:
it fires for every corrected source of a delta serve, whatever the corpus,
schema or query text. [ADR-1010](./1010-specialisations-are-declared-switchable-and-differentially-tested.md)
owes it no switch or on/off corpus; the differential is the existing rebuild
oracle, compared on ids and score bits through the PROFILE-visible ranking
([ADR-0930](./0930-fulltext-profile-corpus-outcomes-and-build-time.md)).

## Alternatives considered

- **Keep the delta source sequential.** A sparse AND reads the common list
  through; the corrected list is often smaller, so the leapfrog is cheaper.
- **Report seekability without the corrected frequency.** The cost gate would
  price the source by the stale list's length and pick the common term as
  driver after edits removed most of the rare list.

## Consequences

- A delta serve's AND seeks from its rarest corrected term; an untouched term
  keeps its ordinary seek. The PROFILE postings-read fact of a post-edit
  sparse AND drops from the common list's length to the intersection's size.
- No answer, ordering, score, API or flag change; no new operator or rung.
- [ADR-0973]'s remaining decisions stand; this replaces only its "not
  seekable" clause.
