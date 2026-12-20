### Added

- `db.index.fulltext.snippetNode(indexName, query, node [, options])` returns
  a marked excerpt and the highlighted byte ranges of one node's indexed text,
  one row per matching field (`field`, `snippet`, `spans`). Matches follow the
  index analyzer, so a stemmed or folded match marks the word as written.
  Options: `fragmentSize`, `maxFragments`, `preTag`, `postTag`, `analyzer`.
  Exact terms under any boolean shape; phrases, fuzzy terms and wildcards are
  an argument error (ADR-0955).
