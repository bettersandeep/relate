---
type: adr
area: cli
claim: de21674d891045634fb9995f2940d30eb757023f
date: 2026-12-29
deciders: Relate maintainers
name: 1077-cli-ontology-tools
status: accepted
tags:
  - agents
  - commands
  - ontology
  - search
title: Expose Ontology Graph Spec 2.0.0 tools on the CLI via relate tool list, search, and run
REFERENCES:
  - "[[adr/0069-cli-lifecycle-commands]]"
  - "[[adr/0104-cargo-feature-bundles]]"
  - "[[adr/0371-preview-feature-gating]]"
  - "[[adr/0719-store-committed-config-file]]"
  - "[[adr/0773-classify-statement-as-sent-for-access-gates]]"
  - "[[adr/0912-ontology-tools-catalog-and-mcp-exposure]]"
---

# ADR-1077: Expose Ontology Graph Spec 2.0.0 tools on the CLI via `relate tool list`, `search`, and `run`

## Context

[ADR-0912](./0912-ontology-tools-catalog-and-mcp-exposure.md) introduced the
shared `OntologyToolCatalog` on `relate::Database` and exposed Ontology Graph
Spec 2.0.0 `CANONICAL_READ_QUERY` and `CANONICAL_WRITE_QUERY` tools over MCP
(`relate serve --mcp --tools list|search`). CLI users and shell-driven agents
had no equivalent surface: they had to dump `CALL db.ontology.get()` and
manually assemble parameterized Cypher instead of invoking the typed domain
tools already defined in the store's ontology.

## Decision

1. **CLI verb and actions.** Add a reserved first-positional lifecycle command
   `relate tool` ([ADR-0069](./0069-cli-lifecycle-commands.md)) with three
   actions:
   - `relate tool list [--scope model|node|relationship] [--type CANONICAL_READ_QUERY|CANONICAL_WRITE_QUERY] [--limit N]`
   - `relate tool search <query> [--scope ...] [--type ...] [--limit N]`
   - `relate tool run <name> [--param N=V]... [--args JSON|-] [--timeout DURATION]`

   Every action is backed directly by `relate::Database::ontology_tool_catalog()`
   without adding a hard dependency from `relate-cli` on `relate-mcp`.

2. **Cargo feature and bundle placement.** Gate the implementation behind a
   zero-dependency `tool` Cargo feature included in the `full` and `agent`
   bundles ([ADR-0104](./0104-cargo-feature-bundles.md)). `"tool"` remains a
   reserved command word in every build so `minimal` and bare `serve` builds
   fail closed with the standard not-included error (exit 2) rather than
   opening a database named `tool`.

3. **Preview gating.** `relate tool` gates behind the existing
   `ontology-tools` preview feature
   ([ADR-0371](./0371-preview-feature-gating.md),
   [ADR-0719](./0719-store-committed-config-file.md),
   [ADR-0912](./0912-ontology-tools-catalog-and-mcp-exposure.md)), resolved
   from the union of `RELATE_PREVIEW`, `--preview`, and store-committed
   `relate.yaml`. Preflight resolution fails closed with exit 2 before
   creating or mutating a directory store when `ontology-tools` is off; `.rl`
   bundles and remote `--load` sources verify post-open and roll back any
   newly created durable target on refusal.

4. **Read-only admission, closed-schema binding, and plan-time gates.**
   - Under `--read-only[=snapshot|live]` (or ephemeral `--load`), `list` and
     `search` hide `CANONICAL_WRITE_QUERY` tools and `run` refuses them with
     exit 6 (`validation_error`).
   - `run` merges `--args` (inline JSON object or `-` for bounded stdin) with
     repeatable `--param N=V` overlays (last wins) and validates/binds them
     strictly through `ResolvedTool::validate_and_bind_args`, enforcing the
     closed JSON Schema (`additionalProperties: false`, all declared
     parameters required).
   - Before executing, `run` classifies the statement as sent via
     `Connection::classify`
     ([ADR-0773](./0773-classify-statement-as-sent-for-access-gates.md)) and
     enforces `CANONICAL_READ_QUERY` (pure read, not write-routed, executed
     under `Connection::with_read_only`) and `CANONICAL_WRITE_QUERY`
     (write-routed or write/read-write/schema). Gate mismatches, unknown
     tools, and invalid arguments exit 6 and emit the standard JSON error
     envelope in JSON-family modes; timeouts exit 7.
   - Persistent writable stores run `final_checkpoint` before exit so writes
     from `CANONICAL_WRITE_QUERY` tools are durably checkpointed.

5. **Output parity.** `list` and `search` project each `ResolvedTool` as a
   tabular row with the same fields as MCP `search_tools` (`name`, `title`,
   `scope`, `scopeId`, `type`, `description`, `inputSchema`), rendered through
   the shared `relate-formatter` (`--json`, `--jsonl`, `--toon`, `--mode`,
   `--pretty`, `--noheader`, `--width`, `--max-rows`, and agent-mode
   defaults). `run` renders query results through the shared query-execution
   formatter pipeline.

## Alternatives considered

- **Depend on `relate-mcp` from `relate-cli` for tool execution.** Rejected:
  `relate-mcp` is optional (excluded from the `agent` bundle without `mcp`
  and `extensions`), whereas `relate::Database::ontology_tool_catalog()` and
  `Connection::classify` already expose the full catalog and gating primitives
  directly from `relate`.
- **Add `relate tool` only as flags on `relate query`.** Rejected:
  lifecycle/resource verbs use `<resource> <action>` positionals
  ([ADR-0069](./0069-cli-lifecycle-commands.md)), keeping query-session flags
  separate from catalog discovery and typed tool execution.
- **Skip plan-time write gating on CLI and rely only on `--read-only`.**
  Rejected: a `CANONICAL_READ_QUERY` tool on a writable store could silently
  mutate data if its Cypher statement contained a write clause; plan-time
  classification plus `with_read_only` keeps CLI safety identical to MCP.

## Consequences

- Any Relate store paired with an Ontology Graph Spec 2.0.0 `ontology.yaml`
  (and `relate.yaml` opting into `ontology-tools`) serves as both a typed
  domain CLI (`relate tool list|search|run`) and a typed MCP server from one
  definition.
- Agents running in shell environments (including `agent`-bundle builds
  without MCP) get closed-schema parameter validation, lexical search, and
  read/write safety parity with MCP without constructing raw Cypher.
