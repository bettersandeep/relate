### Changed

- A full-text boolean group that requires and prohibits the same term (for
  example `common AND NOT common`) now matches nothing without reading any
  postings, and a contradictory branch under an `OR` no longer blocks its
  siblings. Answers, order and scores are unchanged.
