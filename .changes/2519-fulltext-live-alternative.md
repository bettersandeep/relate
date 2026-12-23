### Changed

- A mandatory full-text group whose alternatives shrink to one live term
  (`common AND (needle OR absent)`) now drives the `AND` intersection from
  that term (ADR-1031), so the reported repro reads 2 postings instead of
  4,097. Results, order and score bits are unchanged; groups with two or
  more live alternatives, and a lone alternative that cannot seek, read as
  before.
