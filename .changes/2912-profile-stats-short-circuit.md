### Fixed

- `PROFILE` now shares the `stats_short_circuit` decision with plain execution instead of bypassing it, reporting real O(1) stats-counter (`db_hits = 0`) and range-index aggregate metrics rather than falling back to a full scan (REL8-4290).
