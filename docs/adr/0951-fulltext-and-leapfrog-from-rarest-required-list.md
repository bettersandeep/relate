---
type: adr
area: engine
claim: 70fe4ae9a3fe69a5dfd65da7cbbf884a09aeaa50
date: 2026-12-19
deciders: Relate maintainers
name: 0951-fulltext-and-leapfrog-from-rarest-required-list
status: accepted
tags:
  - index
  - perf
  - search
title: A fulltext AND intersection leapfrogs from its rarest required posting list
REFERENCES:
  - "[[adr/0463-expression-allocation-budget]]"
  - "[[adr/0555-operators-stream-rows-never-accumulate]]"
  - "[[adr/0778-fulltext-inverted-corpus-posting-scans]]"
  - "[[adr/0805-fulltext-phrase-terms-and-query-escaping]]"
  - "[[adr/0897-parallel-and-batched-hybrid-combine]]"
  - "[[adr/0927-fulltext-grouping-parentheses-and-clause-modifiers]]"
  - "[[adr/0942-complete-composite-key-equality-seek]]"
---

# 0951: A fulltext AND intersection leapfrogs from its rarest required posting list

## Context

The fulltext rank is one k-way merge over the query's posting lists
([ADR-0778](./0778-fulltext-inverted-corpus-posting-scans.md)): every list is
read through, document by document, whatever the boolean algebra will admit. A
public issue report measured the cost on `common AND needle` over 24,000
documents, `common` in every document and `needle` in one: PROFILE reported
24,001 postings read to score one document. The same shape, a required term in
every document beside a rare required term, is the ordinary conjunctive query
of a corpus with a stop-word-like term.

The merge already holds what a smarter plan needs. Posting lists are sorted by
document, a list can seek to the first entry at or past a document
(`DocTfIter::seek_ge`, driving `Source::next_ge`), and a posting list's
document frequency is known when its cursor opens. Boolean admission
([ADR-0927](./0927-fulltext-grouping-parentheses-and-clause-modifiers.md))
already distinguishes required from optional clauses, and the required-group
early exit walks the same required spine.

The reporter's patch added a second intersection path for exactly two required
exact-term clauses on one field when one list is at least eight times longer
than the other. That works for the report and nothing wider: it bypasses the
fold and evaluation the merge shares, covers no third term, nested required
group, fuzzy leaf or second field, and carries a ratio constant.

## Decision

The merge chooses its candidate documents from the required leaves when that
reads less, and otherwise keeps the sequential frontier. Nothing else about the
scan changes.

- **Required leaves.** The `Must` spine of the compiled boolean tree: a `Must`
  leaf, and the `Must` leaves of a `Must` group, recursively. `Should` and
  `MustNot` clauses, and a `Must` group with no `Must` of its own, require no
  particular leaf.
- **Leapfrog.** The required leaves are ordered rarest first (document
  frequency summed over the leaf's cursors, ties to the lowest leaf index).
  The rarest proposes a document; each other required leaf seeks to it; a leaf
  that lands past it raises the proposal and the round restarts. The documents
  that survive are exactly those every required leaf carries. Every other
  cursor is read, by seek, at surviving documents only.
- **Same operator, same scores.** At a surviving document the `(cursor,
  addend)` pairs and their order are the ones the sequential frontier yields
  there; the per-document fold, the boolean evaluation, the top window and the
  lazy filter gate are shared code. Ids, order and score bits are unchanged.
- **A cost comparison, no cutoff constant.** Leapfrog is chosen when
  `df_driver * (1 + sum over other seekable cursors of log2 df) < sum of every
  seekable df`, the entries touched by seeking against reading through.
  Cursors that cannot seek (wildcard unions, phrases) read through either way
  and cancel out. The crossover falls out of the list sizes; two half-dense
  lists read through, a one-entry list against 24,000 seeks.
- **Eligibility.** Every cursor of every required leaf is a seekable posting
  list (an exact or fuzzy term, with or without an identity allowlist). A
  query with no required leaf, or a required wildcard or phrase, keeps the
  sequential frontier.
- **Cancellation.** The leapfrog polls the statement's cancellation window once
  per proposal round (the engine's sampled hot-loop cadence, one token read per
  1024 rounds), because a scan whose lists never meet offers no document to the
  window, which was the only place the merge polled.
- **`postings_read` counts yielded entries.** A PROFILE `postings_read` is the
  number of entries the streams yielded; entries a seek skips are never read
  and are not counted. A source that cannot seek (a wildcard union, a phrase)
  is read up to each target, and every entry it yields on the way counts.
  Sequential scans count as before (every entry is yielded), so only the
  shapes that now seek report fewer.

No new executor rung and no new predicate compiler: the change picks a better
candidate stream inside the existing merge operator, the pattern of
[ADR-0942](./0942-complete-composite-key-equality-seek.md) for composite keys.
It adds a candidate-stream choice, deletes nothing on main, and the reporter's
two-term path is not added.

## Alternatives

- **The reporter's bespoke two-term rung.** A second intersection path beside
  the merge, scoped to two clauses, one field, and a magic ratio, duplicating
  the fold and evaluation. Rejected for the reasons in the Context.
- **Leave it.** Reading 24,001 postings to return one document is a cliff on a
  common workload. Rejected.
- **Block-max indexes, WAND or MaxScore.** Top-k early termination that skips
  documents by score bound. Orthogonal and larger (per-block score metadata in
  every posting list); the leapfrog is its prerequisite, not a competitor.
  Future work.
- **A minimum document-frequency floor.** The cost comparison already keeps
  small and dense lists sequential; a floor would be a second constant guarding
  the same decision.

## Consequences

- A skewed required intersection reads about `df_rare * (number of required
  leaves)` entries; the reported repro reads two postings.
- `postings_read` for shapes that now seek drops, and the work pins in the
  merge tests are re-pinned for exactly those shapes. The semantics change is
  stated here: seek-skipped entries are not read.
- `Source::Weighted` carries its document frequency, `Source::next_ge` is
  visible to the merge, and the required-leaf walk sits beside the existing
  required-group check in the boolean tree.
- Dense pairs, OR-only queries and queries with a required wildcard or phrase
  run the sequential frontier unchanged.
- Not a breaking change: no public surface, result or wire shape changes; only
  the PROFILE work counters for the affected shapes read lower.

## Acceptance

- A differential suite runs the query battery through the per-document walk,
  the sequential frontier and the leapfrog pinned on, and requires identical
  ids, order and score bits.
- PROFILE work pins cover the reported shape, term-order and modifier
  perturbations, three-way and nested required groups, `Should` and `MustNot`
  followers, a fuzzy required leaf, the cost crossover to the document, a tie,
  and shapes that must stay sequential.
- A scan whose lists never meet observes cancellation within a sampling window.

## Later references

- [ADR-1031](./1031-fulltext-mandatory-group-live-alternative.md) widens the
  required-leaf definition by one rule: a mandatory group with exactly one live
  `Should` alternative contributes that alternative's leaves to the required
  spine. The leapfrog, the cost comparison, the eligibility and the accounting
  above stand unchanged.
- [ADR-1074](./1074-fulltext-mandatory-or-group-union-driver.md) widens it
  again: a mandatory group with two or more live `Should` alternatives
  contributes the union of their live leaves as one required unit. The
  leapfrog, the cost comparison, the eligibility and the accounting above
  stand unchanged.
