### Fixed

- Stream `COUNT { ... }` and `EXISTS { ... }` subqueries with flat `MATCH` / `UNWIND` / `WITH` pipelines and explicit non-aggregating `RETURN` clauses instead of materializing all matched rows in memory.
