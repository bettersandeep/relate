---
type: adr
area: engine
claim: 5227a0e3266fba3c2f86d640997b979290680f87
date: 2026-12-29
deciders: the maintainers
name: 1079-relate-yaml-default-version
status: accepted
tags:
  - cli
  - dialect
  - storage
title: Default relate.yaml format version to 1 when omitted
REFERENCES:
  - "[[adr/0719-store-committed-config-file]]"
  - "[[adr/0931-warn-on-unknown-preview-features]]"
---

# 1079: Default relate.yaml format version to 1 when omitted

## Context

[ADR-0719](./0719-store-committed-config-file.md) decision 2 required
`version: 1` as a mandatory top-level key in `relate.yaml` for format
forward compatibility. In practice, users and agents authoring minimal
`relate.yaml` files (such as `preview: [ontology, ontology-tools]`)
routinely omit `version: 1` — including when following documentation
snippets showing only `preview:` or `folder:` keys — and hit an
unexpected `missing field \`version\`` open refusal.

## Decision

1. **Default `version` to `1` when omitted.** `RawConfig::version` in
   `relate-storage` defaults to `FORMAT_VERSION` (`1`) when the key is
   absent from the YAML mapping. A `relate.yaml` declaring only
   `preview:`, `folder:`, `markdown:`, or an empty mapping `{}` opens
   under format version `1`.
2. **Preserve fail-closed checks on explicit values and structure.** An
   explicit `version` value other than `1` (for example `version: 2` or
   `version: 0`) still refuses the open naming the file and supported
   version; a non-integer or `null` `version` (`version: one`,
   `version: null`) still refuses as a type error; unknown YAML keys at
   any level (`deny_unknown_fields`), invalid locators, exclude
   patterns, and codec declarations remain fail-closed. Empty, blank,
   or comment-only files keep their existing no-content meaning
   (default contract at a store root; clears the in-band copy as a `.rl`
   sidecar).
3. **Published schema and documentation stay aligned.**
   `relate/relate-storage/schema/relate-yaml-1.schema.json` drops
   `version` from root `required` and declares `"default": 1` on
   `properties.version`, mirrored by the schema drift-guard test in
   `relate-storage`. Skill and API documentation document `version: 1`
   explicitly while noting it defaults to `1` when omitted.

## Alternatives considered

- **Keep `version: 1` required and fix documentation only.** Rejected:
  hand-authored `relate.yaml` files containing only `preview:` or
  `folder:` would still fail on open whenever the boilerplate line is
  omitted, while `deny_unknown_fields` already rejects typos and
  unrecognized future keys.
- **Remove the `version` field altogether.** Rejected: an explicit
  `version` key remains the forward-compatibility hook for any future
  breaking config schema (`version: 2` must still fail closed on older
  engines).

## Consequences

- Existing `relate.yaml` files carrying `version: 1` behave
  identically; omitting `version` now opens as format version `1`
  across every surface (CLI, Rust, Python, C ABI, WASM) and `.rl`
  sidecar import.
- A future format version can still enforce fail-closed rejection on
  older engines by requiring `version: 2` in v2 files.
- [ADR-0719](./0719-store-committed-config-file.md) gains a **Later
  references** note recording this revision to decision 2.
