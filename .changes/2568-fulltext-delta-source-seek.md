### Changed

- A full-text AND after a few property edits now seeks its corrected posting
  lists from the rarest required term instead of reading every common term's
  postings through, when the query is served from the stale corpus plus the
  edit journal. Answers, order and scores are unchanged.
