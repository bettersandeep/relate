---
type: adr
area: engine
claim: d5d47ab749f475df6f9cf2606450643818dd3303
date: 2026-12-21
deciders: Relate maintainers
name: 0973-fulltext-delta-ranking-over-the-edit-journal
status: accepted
tags:
  - executor
  - index
  - perf
  - search
title: Rank exact-term hits after a few edits from the stale corpus plus an overlay of the edited documents
REFERENCES:
  - "[[adr/0463-expression-allocation-budget]]"
  - "[[adr/0778-fulltext-inverted-corpus-posting-scans]]"
  - "[[adr/0781-fulltext-corpus-graph-cache]]"
  - "[[adr/0930-fulltext-profile-corpus-outcomes-and-build-time]]"
  - "[[adr/0938-fulltext-position-overflow-is-a-capacity-refusal]]"
  - "[[adr/0954-fulltext-corpus-edit-journal]]"
---

# 0973: Rank exact-term hits after a few edits from the stale corpus plus an overlay of the edited documents

## Context

[ADR-0954](./0954-fulltext-corpus-edit-journal.md) journals the nodes whose
property edits are pending beside a corpus slot's dirty span and proves an
exact *miss* from it. A search that *hits* still rebuilds the whole corpus
after any edit: the BM25 statistics of every term the edited documents touch
changed, so the stale corpus cannot score it. A rebuild costs roughly 80 ms at
300 000 documents and 330 ms at 1 000 000; the work that actually differs is a
handful of documents.

ADR-0954 left delta ranking undecided and named what it needs: a bound on
the retokenization work, an observable PROFILE fact, a choice between a
second scoring loop and corrected statistics fed to the existing ranked
merge, and a refresh policy.

## Decision

1. **The overlay.** When the journal names at most its cap of edited nodes,
   a query reads the stale corpus through an overlay of those documents. The
   overlay holds the edited documents' statistics as a rebuild would post
   them — the corpus builder's own tokenization and counting, run over just
   those documents — and corrected per-field figures: the document count
   and total token count with each edited document's stale contribution
   swapped for its fresh one. Document order is unchanged, because the
   journal guarantees the population did not change, so ties and result
   order are a rebuild's.
2. **One scoring path.** The overlay reaches scoring only as a
   source in the existing posting-stream merge
   ([ADR-0778](./0778-fulltext-inverted-corpus-posting-scans.md)): an exact
   term's stale posting list with every edited document's entry skipped and
   its fresh entry merged in at its document position, scored by the one
   BM25 function with the corrected document frequency, document count and
   average length. The boolean tree, boosts, property qualifiers, inner
   filters, windows and tie-breaking are the merge's own. No second scoring
   loop exists, and the answer is bit-identical to a rebuild's in ids and
   score bits.
3. **Which queries.** A query qualifies when every leaf of its boolean tree
   is an exact term. Fuzzy leaves expand over a vocabulary, wildcards scan
   one, and phrases read positions; the overlay corrects none of them, so
   those queries rebuild as before. The delta source is not seekable, so a
   delta serve takes the sequential merge rather than the leapfrog join.
4. **Where it applies.** Exactly where ADR-0954's journal read applies, with
   the same bracket: a reader on exact committed base state before and after
   reading the journal. A reader with uncommitted writes, an older pinned
   snapshot, a journal that overflowed, a cold slot, or a corpus built past
   the reader's snapshot takes the existing path.
5. **Budget.** The retokenized overlay is charged under the expression
   allocation budget ([ADR-0463](./0463-expression-allocation-budget.md)) at
   its retained size. A document whose indexed text exceeds 256 KiB, or an
   overlay the budget refuses, makes the query take the full rebuild: a
   per-document refusal that falls back, never an error. The cap bounds the
   per-query work at the journal cap times that size. A position-overflow
   refusal of a value
   ([ADR-0938](./0938-fulltext-position-overflow-is-a-capacity-refusal.md))
   refuses the statement, as the rebuild would.
6. **Refresh policy.** A dirt counts the delta serves it has fed. After 32,
   the next hit rebuilds and the rebuild consumes the journal. The bound
   limits how long a stale corpus and the per-query retokenization are
   held; a rebuild amortizes over the 32 hits it follows. A new write after
   the rebuild starts a fresh journal and allowance.
   [ADR-0954](./0954-fulltext-corpus-edit-journal.md)'s exact-miss proof is
   subsumed: an absent term's corrected document frequency is zero, so the
   overlay has no source for it and the answer is empty with no rebuild, for
   the same shapes the proof covered. A proven miss is one delta serve and
   reports `corpus_delta` like any other.
7. **Observability.** [ADR-0930](./0930-fulltext-profile-corpus-outcomes-and-build-time.md)'s
   group gains one fact, `corpus_delta`: corpus resolves served from the
   stale corpus plus the overlay. A delta serve is not warm and not built;
   the other outcome facts read zero, and the group is present because a scan
   ran. The fact rides the plan arguments (`FulltextScanCorpusDelta`), the
   `relate.plan/v1` document (`actual.fulltext_scan.corpus_delta`), a
   `COMBINE` fulltext source's record and every surface that documents the
   group.

## Alternatives considered

- **A parallel scoring loop over the journal.** Measured and simple, but a
  second BM25 path held identical to the merge only by tests, and blind to
  boosts, groups and filters. Rejected for the corrected-source design.
- **Count a delta serve as warm.** Hides that a stale corpus served the
  answer and that the allowance is running down. Rejected.
- **No refresh allowance.** The delta serve costs about what a warm
  serve costs per hit, but it retokenizes up to the cap's worth of text per
  query and keeps the stale corpus; unbounded, a long-lived dirt would do
  that forever. Rejected.
- **In-place incremental posting updates** — still deferred
  ([ADR-0781](./0781-fulltext-corpus-graph-cache.md)).

## Consequences

- The first hit after up to 16 edits costs a posting walk plus the edited
  documents' tokenization instead of a rebuild; repeated hits stay about as
  cheap as warm ones until the allowance is spent.
- A hit, phrase, prefix or fuzzy query after more than 16 edited nodes, a
  population write, an oversized document, or the allowance's end rebuilds
  exactly as before.
- No ranking, score, ordering, API or flag change; PROFILE and the plan
  document gain one key, documented on every surface that lists the group.

## Later references

- [ADR-1032](./1032-fulltext-delta-source-seeks.md): the corrected (delta)
  source is seekable, so a delta serve may take the leapfrog join. It
  replaces this ADR's item 3 sentence "The delta source is not seekable, so
  a delta serve takes the sequential merge rather than the leapfrog join";
  the rest of this ADR stands.
