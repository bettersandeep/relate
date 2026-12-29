### Added

- CLI `relate tool list|search|run` commands backed by `OntologyToolCatalog`
  under the `ontology-tools` preview feature, supporting closed JSON Schema
  argument validation (`--param` / `--args`), `--read-only` hiding/refusal of
  `CANONICAL_WRITE_QUERY` tools, plan-time read/write gate enforcement,
  `--json`/`--toon`/`--mode`, `--max-rows`, and `--timeout` (ADR-1077).
