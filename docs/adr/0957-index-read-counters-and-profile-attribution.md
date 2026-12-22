---
type: adr
area: engine
claim: 721e1bf7a0c86abe0286ea232912d8ad756e9606
date: 2026-12-20
deciders: Relate maintainers
name: 0957-index-read-counters-and-profile-attribution
status: accepted
tags:
  - indexes
  - observability
  - profile
title: Declared indexes count the reads they serve, and PROFILE names the index that served an operator
REFERENCES:
  - "[[adr/0040-create-drop-index]]"
  - "[[adr/0497-catalogue-corpus-alignment]]"
---

# Declared indexes count the reads they serve, and PROFILE names the index that served an operator

## Context

`SHOW INDEXES` has `readCount`, `lastRead` and `trackedSince` columns, as Neo4j
does. Relate answers `readCount` as a constant 0, `lastRead` as null, and
`trackedSince` as the time of the `SHOW` minus one minute. A person cannot tell
from them whether an index is used, and `PROFILE` does not say which index
served an operator, so "no index served this" has to be inferred from timing.

## Decision

1. **What a read is.** One read is one index lookup that an executing
   statement makes against one declared index: an equality or `IN` seek, a range
   seek, a text prefix or contains seek, a fulltext query, or a point index
   spatial seek (a bounding-box probe counts once per seek, however many
   envelopes it expands to). A read is counted once per lookup call, never per
   row returned and never per posting visited.
2. **What is not a read.** Planner cardinality probes and `EXPLAIN` (which
   executes nothing). Postings the engine builds lazily without a declared
   index serve equality too, but they are not an index the person declared, so
   they are not counted. A vector index answers by scanning and has no
   per-lookup read to count here; it keeps `readCount` 0 until a later decision
   says otherwise. A token lookup index is counted only when a label or type
   scan is served by it.
3. **Cost.** Each declared index carries two atomics, a count and a last-read
   time, shared by every snapshot of the graph so a write transaction's new
   snapshot keeps counting. A lookup reads the wall clock once, stores the
   time, and adds one to the count, with release ordering so a reader that
   sees a nonzero count also sees a last-read time. Nothing is added per row
   and nothing is allocated. Measured on the query-latency suite at scale
   factor 0.1, the geometric mean of the 30 p50s moves by 2%: the queries
   over 0.05 ms are unchanged and the few under 0.02 ms move by one to two
   microseconds.
4. **Lifetime.** Counters are in memory. A restart zeroes them, and dropping and
   recreating an index starts it again from zero. There is no reset command.
   `trackedSince` becomes the time the counter started (index creation or
   store open), replacing the fabricated "a minute ago". An index with no
   counter reports the time this process began tracking, so the column is
   never null, as in Neo4j. `lastRead` is null until the first read.
5. **SHOW INDEXES** renders the counter and the last read as they stand when the
   statement runs. The counters are synchronous: a read is counted as the index
   serves it, so a statement sees its own earlier reads, and a `SHOW INDEXES`
   later in the same batch reports them. This is a deliberate difference from
   Neo4j, whose usage statistics lag a read and may not show it in the same
   batch. Matching that lag would need a per-statement tally published at
   statement end, an extra cost on every read path for a figure no user needs
   to be stale; the synchronous counter is one atomic add on the read path and
   no more. The columns and their types do not change. A `SHOW INDEXES` is not
   itself a read.
6. **PROFILE attribution.** The `Details` text of an operator an index served
   names it, as `served by :Person(name)` (`:KNOWS(since)` for a relationship
   index, the index name for a fulltext or point index). No new column: the
   operator table's shape is the same for every consumer, and an operator
   no index served shows no such text. Attribution is the same for the
   inline-`WHERE` and clause-`WHERE` spellings, for `$param` and literal
   values, and for a reversed pattern direction, because it comes from the
   chosen access path and not from the query text.
7. **One counter per posting structure.** An index and an index-backed
   constraint over the same label and property share one posting structure,
   so their `SHOW INDEXES` rows report the same counter.
8. **Delivery.** The counters and `SHOW INDEXES` land first. The fulltext
   counter and the `PROFILE` attribution of decision 6 follow in later
   changes under this decision; until then `PROFILE` keeps narrating the
   planned index start and a fulltext index reports 0.
9. **Surfaces.** The Rust, Python, Bolt and every client see the new values as
   ordinary rows of the existing columns. Client references that document the
   `SHOW INDEXES` output are updated.

## Consequences

- A person can find unused indexes with `SHOW INDEXES YIELD name, readCount
  WHERE readCount = 0`, and see in `PROFILE` that a predicate used no index.
- Counts are per process, not durable, and not summed across processes.
  Concurrent readers may see a count that lags a running statement by one
  lookup.
- The per-lookup cost is two relaxed atomic operations on a cache line that
  the lookup already touches for the index state.

## Alternatives considered

- **Count per row or per posting.** Exact work, but a hot-path cost per row,
  and Neo4j's counter is per lookup too.
- **A dedicated PROFILE column.** Visible, but changes the column set for every
  consumer; the Details text is additive.
- **Persist the counters.** Survives a restart, but adds a write on the read
  path or a periodic flush, against the engine's read-only open modes.
- **Count lazy equality postings.** Not a declared index; the number would
  not match any row of `SHOW INDEXES`.

## Later references

The fulltext counter of decision 8 is delivered. One read of a fulltext index
is one query call: each `SEARCH` evaluation per input row and each
`db.index.fulltext.query*` call counts once, whatever it matches, returns or
scores, and however many postings it reads. The widening rounds of one
`SEARCH` re-run the same query at a greater depth and are not further
reads. A query that does not parse never
reached the index and counts nothing. The counter is kept by index name, since a
fulltext index may cover several labels or types and a cached corpus is shared
by shape, not by index. The corpus counters of the `PROFILE` fulltext group
(ADR-0930, ADR-0973) are per statement and keep their meaning; the index
counter is the lifetime tally of the same scans, taken at the one place
they are counted.

The nearest-page counter of a POINT index (ADR-0991) follows the same rule.
One served page counts once, after the walk's revalidation rounds and its
one dead-leaf retry, whatever the page's `skip` and `limit`; a page that
declines to the ordinary plan, and an `EXPLAIN`, count nothing.
