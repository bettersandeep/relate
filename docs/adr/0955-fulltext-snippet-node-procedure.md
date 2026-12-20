---
type: adr
area: engine
claim: 26daaf5c34c1bc0900df7ac0e0b7bccbf4b3239f
date: 2026-12-20
deciders: Relate maintainers
name: 0955-fulltext-snippet-node-procedure
status: accepted
tags:
  - index
  - procedures
  - search
title: "db.index.fulltext.snippetNode returns marked excerpts and match spans for one node"
REFERENCES:
  - "[[adr/0463-expression-allocation-budget]]"
  - "[[adr/0778-fulltext-inverted-corpus-posting-scans]]"
  - "[[adr/0805-fulltext-phrase-terms-and-query-escaping]]"
  - "[[adr/0927-fulltext-grouping-parentheses-and-clause-modifiers]]"
  - "[[adr/0949-fulltext-explain-node-procedure]]"
---

# 0955: db.index.fulltext.snippetNode returns marked excerpts and match spans for one node

## Context

A full-text `SEARCH` returns a node and a score. An application that shows
results as a list, such as a documentation search replacing a SQLite FTS5
`snippet()` call, needs an excerpt of the matched text with the matched
words marked, and the marking must follow the index analyzer so that a
stemmed or folded match marks the word the reader sees. Client-side
highlighting re-implements the tokenizer and drifts from it.

The index cannot answer this alone. Its postings keep token ordinals, never
character offsets ([ADR-0805](./0805-fulltext-phrase-terms-and-query-escaping.md)),
and the analyzer's transforms (case expansion, folding, stemming, CJK bigrams)
change token length, so an offset in the lowercased analysis text does not map
back to the stored text. [ADR-0949](./0949-fulltext-explain-node-procedure.md)
named this consumer and left room for a sibling procedure over the same
per-hit record.

## Decision

1. **A read-only procedure, `db.index.fulltext.snippetNode(indexName,
   query, node [, options])`**, in the `db.index.fulltext.*` family. It reads
   the same corpus view `SEARCH` ranks (committed state plus the caller's
   overlay) and composes with `SEARCH ... SCORE` through a `CALL` on the bound
   node. It decides nothing about ranking and never re-scores.
2. **One row per matching text**, in index property order: `field` (the
   property), `snippet` (the excerpt) and `spans` (a list of `[start, end)`
   UTF-8 byte ranges into the stored text). A string-list property yields one
   row per matching element, in list order, with spans relative to that
   element's string.
3. **Offsets come from re-analysis at call time.** The node's stored text is
   analyzed again with the index analyzer by a span-tracking form of the one
   analysis the index build uses: it yields the same terms and positions and
   widens each token's span back to whole characters of the original text, so a
   character that lowercases into several is covered whole. A token is marked
   when its analyzed term is one the query named and the node's posting list
   for that field carries. The index stores nothing new.
4. **Supported shapes: exact terms under any boolean structure** (groups,
   `AND`, `OR`, `+`, field qualifiers, boosts). The marked terms are those of
   the clauses that may match; a prohibited clause marks nothing. The
   procedure highlights text; it does not decide whether the node is a hit.
   Phrases, fuzzy terms and wildcards are an argument error raised before the
   node is looked up, never approximated.
5. **Options**, one map with a closed vocabulary: `fragmentSize` (characters,
   default 150), `maxFragments` (default 3), `preTag` and `postTag` (default
   `<mark>` and `</mark>`, empty allowed) and `analyzer` (the query-side
   override, read as `queryNodes` reads it). An unknown key or a bad value is a
   typed argument error.
6. **Excerpt shape.** Fragments are disjoint, earliest match first, each at
   most `fragmentSize` characters opening a quarter of that before its first
   match and holding every match that starts inside it. Matches that overlap
   or touch mark one run. A run crossing the fragment end is cut there. Cuts
   fall on character boundaries, not grapheme clusters, so no new dependency.
   Source text is HTML-escaped; the two markers are the only markup emitted. A
   cut edge shows as an ellipsis and fragments are joined by one space.
   `spans` lists the marked runs of the fragments shown.
7. **No preview gate**: an additive procedure name, as in ADR-0949.
8. **Memory.** The output is bounded by `maxFragments` times `fragmentSize`
   characters per text, whatever the text length. Spans, snippet text and
   result cells are charged against the expression allocation budget
   ([ADR-0463](./0463-expression-allocation-budget.md)) before they are
   built. Re-analysis is transient and proportional to one property's text,
   as the index build's own per-document analysis is. The corpus resolves
   through the statement memo ([ADR-0778](./0778-fulltext-inverted-corpus-posting-scans.md)).
9. **Zero cost when unused.** A dispatch arm, one function and one analysis
   entry point. No change to the index layout, the build, the scan, the merge
   or PROFILE facts.

## Alternatives considered

- **Character offsets in the index.** Roughly doubles per-posting memory and
  slows the build for a feature most scans never use. Rejected.
- **A third column on `queryNodes` or a `SNIPPET` form on `SEARCH`.** Changes
  the signature of a procedure already deprecated in favour of `SEARCH`, and
  the clause form is new syntax. Deferred to a separate decision.
- **More columns on `explainNode`.** That procedure reproduces score bits
  under a narrow shape contract; a highlight has a wider shape contract and
  display output. Rejected.
- **Client-side highlighting.** The status quo this removes.

## Consequences

- Additive: one new procedure row in `SHOW PROCEDURES` and on every surface
  that runs Cypher; no existing signature, output or wire shape changes, so
  there is no breaking change.
- A cold call can build the index corpus, as the first `SEARCH` does.
- Not covered, each its own decision: phrases, fuzzy terms and wildcards,
  relationship indexes, and a snippet column on the query procedures or the
  `SEARCH` clause.
