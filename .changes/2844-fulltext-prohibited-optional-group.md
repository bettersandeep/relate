### Fixed

- Full-text `SEARCH` no longer opens a boolean group whose every optional term
  is prohibited in the same field (`needle OR (other -other)`): the group can
  never admit a document, so only the surviving sibling's postings read
  (8,191 → 1 on the reported fixture). Rows and scores are unchanged.
