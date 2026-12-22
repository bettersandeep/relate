### Fixed

- `SHOW INDEXES` now counts a nearest-neighbour page served by a `POINT`
  index: `readCount` and `lastRead` no longer stay at zero after a query
  the index answered, while `EXPLAIN` and a page the walk declines to the
  ordinary scan add nothing.
