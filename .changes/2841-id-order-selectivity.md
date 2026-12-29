### Fixed

- Cost selective `id()` / `elementId()` and declared property-index seeks (`=`, `IN`, `<`, `<=`, `>`, `>=`, `STARTS WITH`) with a bounded posting-count probe before choosing the ID-ordered node walk, so selective `ORDER BY id(n) LIMIT k` queries seek directly while dense ranges keep early-stopping on the ID walk.
