### Changed

- `relate.yaml` now defaults its `version` field to `1` when omitted, so
  minimal store configs (such as `preview: [ontology, ontology-tools]`) open
  without requiring `version: 1` (ADR-1079). Explicit unsupported or
  non-integer `version` values still fail closed.
