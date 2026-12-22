### Fixed

- `PROFILE` no longer undercounts a full-text search whose identity
  restriction reads a wildcard or phrase list through: the sequential merge
  now reports the entries it consumed inside the restriction, the count the
  seeking path already gave, so both spellings of one query report the same
  `FulltextScanPostingsRead`. Results, order and score bits are unchanged.
