### Changed

- A full-text `SEARCH` over a relationship index restricted to known ids — an
  inner `WHERE id(r) IN $ids` or a pre-bound relationship — now reads only
  those relationships' postings instead of every posting of the query's
  terms, when the corpus lists its documents in ascending id order (unordered
  corpora enumerate as before). Answers, order and scores are unchanged.
