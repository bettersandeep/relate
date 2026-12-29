---
type: adr
area: engine
claim: 86da5d2db3e5bc7e5bd01f3d8278eaa6b267546a
date: 2026-12-12
deciders: Relate maintainers
name: 0912-ontology-tools-catalog-and-mcp-exposure
status: accepted
tags:
  - mcp
  - ontology
  - procedures
title: Expose Ontology Graph Spec 2.0.0 tools via shared catalog, Cypher discovery, and MCP
REFERENCES:
  - "[[adr/0227-ontology-document-format]]"
  - "[[adr/0363-query-notifications]]"
  - "[[adr/0371-preview-feature-gating]]"
  - "[[adr/0378-ontology-procedures-preview-gate]]"
  - "[[adr/0447-extension-single-wire]]"
  - "[[adr/0667-ontology-procedure-parity]]"
  - "[[adr/0773-classify-statement-as-sent-for-access-gates]]"
  - "[[adr/0874-ontology-graph-spec-2-0-0-bump]]"
---

# ADR-0912: Expose Ontology Graph Spec 2.0.0 tools via shared catalog, Cypher discovery, and MCP

## Context

[ADR-0874](./0874-ontology-graph-spec-2-0-0-bump.md) raised Relate's ontology
document gate to Ontology Graph Spec 2.0.0, which introduces named `tools`
(`CANONICAL_READ_QUERY` and `CANONICAL_WRITE_QUERY`) under `extensions.tools`
at model, node, and relationship scopes. Until now, those entries were stored
verbatim without validation, catalog resolution, or surface exposure.

Agents and Cypher clients need one consistent contract for tool naming,
parameter typing, safety enforcement, and discovery across the engine, Cypher
procedures, and MCP, without duplicating naming rules or risking silent
collisions with built-in MCP tools.

## Decision

1. **Preview gating.** Ontology storage and retrieval (`db.ontology.set`,
   `db.ontology.get`, `db.ontology.drop`, `db.ontology.apply` — including
   set-time validation and notifications for `extensions.tools` — and MCP
   `get_ontology`) remain gated behind the existing `ontology` preview opt-in
   ([ADR-0371](./0371-preview-feature-gating.md),
   [ADR-0378](./0378-ontology-procedures-preview-gate.md)). Ontology tool
   exposure (Cypher `db.ontology.tools()` and MCP `--tools list|search`
   catalog and progressive-discovery meta-tools) gates behind a separate,
   independent `ontology-tools` preview opt-in (`PreviewFeature::OntologyTools`)
   so tool exposure stays opt-in once `ontology` graduates. When
   `ontology-tools` is off, MCP exposes no catalog or discovery meta-tools and
   passing `--tools list|search` (or `--tools` without `--mcp`) fails closed
   at startup; when `ontology` is off, `get_ontology` is hidden.
2. **Shared `OntologyToolCatalog`.** `relate-ontology` extracts tools in
   deterministic traversal order: model tools, then node tools, then
   relationship tools. Model tools keep bare `<tool_id>`; node and
   relationship tools use `<entity_id>__<tool_id>`. Resolved names sanitize
   characters outside `[a-zA-Z0-9_-]` to `_` and truncate to at most 64
   characters to satisfy the MCP tool-name contract. Collisions across scopes
   or after sanitization/truncation keep the first tool deterministically,
   skip the second, and record a warning. Collisions with reserved built-in
   product MCP tool names (`get_schema`, `get_ontology`, `read_cypher`,
   `write_cypher`, `search_tools`, `run_read_tool`, `run_write_tool` — single-sourced
   in `relate-model` alongside [ADR-0447](./0447-extension-single-wire.md))
   are excluded fail-closed and rejected at set time. The catalog maps all
   eight spec parameter types to closed JSON Schema (`additionalProperties:
   false`, all declared parameters required), validates and binds JSON
   arguments strictly, and provides in-memory lexical search over resolved
   name, title, description, entity id, entity aliases, and parameter names.
   `relate::Database` caches the resolved catalog beside the stored document
   and tracks a monotonic ontology revision counter bumped whenever a committed
   set, drop, or follower reload changes the stored document.
3. **Set-time validation and notifications.** `db.ontology.set`
   ([ADR-0667](./0667-ontology-procedure-parity.md)) and direct facade sets
   hard-reject any tool colliding with a reserved built-in MCP tool name
   before commit. Without rejecting valid spec documents, `db.ontology.set`
   emits `WARNING` / `SCHEMA` query notifications
   ([ADR-0363](./0363-query-notifications.md)) on plain and profiled runs for
   unparseable or unplannable tool Cypher, `CANONICAL_READ_QUERY` statements
   not classifying as read, undeclared or unused `$parameters`, skipped name
   collisions, and sanitized or truncated names.
4. **Cypher discovery.** `CALL db.ontology.tools()` (gated behind
   `ontology-tools`, `neo4j` namespace only) exposes discovery metadata from
   the shared catalog without an invocation procedure; Cypher and Bolt clients
   execute returned queries directly with parameters.
5. **MCP surface.** When `ontology` preview is on, MCP exposes
   `get_ontology(format?)` (returning `null` when no ontology is stored)
   across all `--tools` modes. Independently, when `ontology-tools` preview is
   on, MCP selects ontology tool exposure via `--tools off|list|search`
   (default `list` when `ontology-tools` is on; `off` when off, with explicit
   `list`/`search` failing closed when `ontology-tools` is off): `off` hides
   catalog and discovery meta-tools; `list` projects catalog tools directly
   into `tools/list` and `tools/call` (with stdio
   `notifications/tools/list_changed` driven by the ontology revision);
   `search` exposes progressive discovery meta-tools (`search_tools`,
   `run_read_tool`, and `run_write_tool`, the last hidden under `--read-only`).
   Every invocation validates parameters through the catalog, classifies via
   [ADR-0773](./0773-classify-statement-as-sent-for-access-gates.md), enforces
   read-only gating for `CANONICAL_READ_QUERY` and `--read-only`, and returns
   the canonical MCP envelope.

## Alternatives considered

- **Reject ontologies with lint issues at `db.ontology.set`.** Rejected:
  valid Ontology Graph Spec 2.0.0 documents with forward-looking queries or
  unused parameters must remain storable; only reserved MCP tool-name
  collisions hard-fail.
- **Expose separate `--no-tools` / `--tools-only` flags or an HTTP/CLI tool
  invocation surface.** Rejected: a single `--tools off|list|search` enum
  avoids flag-combination drift, and Cypher/MCP already cover agent and
  client workflows.
- **Add `db.ontology.call(...)` in Cypher.** Rejected: clients already
  execute parameterized Cypher directly, so discovery-only keeps the Cypher
  surface minimal and avoids nested execution semantics.

## Consequences

- Naming, sanitization, collision policy, JSON Schema generation, parameter
  validation, and lexical search live in one engine catalog shared by Cypher
  and MCP.
- Built-in product MCP tool names have one canonical source shared across
  `relate-model`, `relate-ontology`, and `relate-wire`.
- `db.ontology.set` surfaces actionable warnings as standard query
  notifications across Rust, CLI, Bolt, HTTP, and MCP without breaking valid
  spec ingestion.

## Later references

- [ADR-1077](./1077-cli-ontology-tools.md) extends the shared
  `OntologyToolCatalog` surface to the CLI via `relate tool list|search|run`
  under the same `ontology-tools` preview gate, closed JSON Schema binding,
  and plan-time read/write enforcement.
