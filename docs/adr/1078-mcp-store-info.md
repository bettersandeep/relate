---
type: adr
area: surface
claim: 134129a6b0e8d0772b0bff807da67e594495f641
date: 2026-12-29
deciders: Relate maintainers
name: 1078-mcp-store-info
status: accepted
tags:
  - mcp
  - storage
title: Expose live store metadata over MCP via `get_info` and `relate://info`
REFERENCES:
  - "[[adr/0165-info-command]]"
  - "[[adr/0232-network-surfaces-charter]]"
  - "[[adr/0260-trust-boundary-error-sanitization]]"
  - "[[adr/0447-extension-single-wire]]"
  - "[[adr/0634-wire-object-key-order]]"
  - "[[adr/0692-statement-timeout]]"
  - "[[adr/0719-store-committed-config-file]]"
  - "[[adr/0880-one-default-result-cap-for-agent-facing-surfaces]]"
  - "[[adr/0912-ontology-tools-catalog-and-mcp-exposure]]"
---

# ADR-1078: Expose live store metadata over MCP via `get_info` and `relate://info`

## Context

The CLI exposes cold store metadata through `relate info --json` and live
session metadata through `.info` ([ADR-0165](./0165-info-command.md)). Over the
product MCP server ([ADR-0232](./0232-network-surfaces-charter.md)), clients
previously had only `get_schema` (sampled property-type inference) and
preview-gated `get_ontology`
([ADR-0912](./0912-ontology-tools-catalog-and-mcp-exposure.md)). Inspecting
container layout, snapshot codec, exact live node/relationship counts, index
and constraint coverage, active preview features, or server bounds (`read_only`,
`safe_mode`, `max_rows`, `max_output_bytes`, statement timeout policy) required
ad-hoc Cypher round-trips or out-of-band CLI calls, and on-disk metadata
(`layout`, `codec`, `checkpoint_lsn`, `wal_segments`, `total_bytes`) and server
bounds were unreachable over MCP altogether.

At the same time, store metadata (codec, disk byte totals, WAL segments, active
preview flags, server bounds) is operational telemetry that stores may choose
not to expose by default to untrusted MCP callers.

## Decision

1. **Gate MCP store-info exposure behind `relate.yaml` `mcp.store_info` (default `false`).**
   `relate.yaml` ([ADR-0719](./0719-store-committed-config-file.md),
   `relate/relate-storage/schema/relate-yaml-1.schema.json`) gains an optional
   closed `mcp` object carrying `store_info: boolean` (default `false`; unknown
   keys under `mcp` or non-boolean values refuse the open naming the file).
   `StoreConfig::mcp_store_info()` and `Database::mcp_store_info_enabled()`
   expose the open-time resolved flag; `McpServerConfig::store_info: Option<bool>`
   defaults to `None` (following the opened database's `relate.yaml`) and allows
   embedders to override it explicitly.
   - When disabled (the default): `get_info` is hidden from `tools/list` and
     refused on `tools/call` as an unknown tool; `initialize` omits
     `capabilities.resources`; `resources/list` returns `{"resources": []}`;
     and `resources/read` refuses `relate://info` with JSON-RPC `-32002`.
   - When enabled: `get_info` is listed and callable (including under
     `--read-only`), `initialize` advertises `capabilities.resources: {}`, and
     `relate://info` is listed and readable.
2. **Share one structured store-info model across CLI and MCP.**
   `relate-storage` defines `StoreInfoReport`, `StoreIndexInfo`, and
   `StoreConstraintInfo` (re-exported by `relate` on native targets) with the
   fixed 12-key JSON sequence pinned by `relate info --json`
   ([ADR-0165](./0165-info-command.md),
   [ADR-0634](./0634-wire-object-key-order.md)): `layout`,
   `superblock_version`, `codec`, `format_version`, `checkpoint_lsn`,
   `commit_ts`, `total_bytes`, `wal_segments`, `node_count`, `rel_count`,
   `indexes`, and `constraints`. Both `relate info --json`
   (`store_info_render::store_info_json`) and `Database::live_store_info()`
   serialize through `StoreInfoReport::from_cold` so the two surfaces cannot
   drift.
3. **Read open-store metadata without re-opening, scanning, or holding the publication guard across disk I/O.**
   `relate_storage::store_info_target` reads container and snapshot metadata
   directly through an open `StoreTarget` and returns a typed `TargetStoreInfo`
   distinguishing on-disk containers (native directories and `.rl` bundles,
   read without acquiring additional OS locks), engine-private `:memory:`
   stores (`layout: "memory"`, `codec: null`), and caller-supplied VFS stores
   (`layout: "vfs"`, with their resolved snapshot codec). On live open native
   directories, the byte walk (`dir_bytes_live`) tolerates `ErrorKind::NotFound`
   on descendant entries removed concurrently by checkpoint or compaction while
   still failing on a missing store root or other I/O errors.
   `Database::live_store_info()` takes the publication read guard only for the
   in-memory O(1) live counts and live index/constraint catalog, drops the
   guard before performing filesystem/bundle I/O in `store_info_target`, and
   overlays the live facts onto the container base report.
4. **Expose `get_info` in the shared MCP tool table.**
   `get_info` joins `relate_model::mcp_tools::RESERVED_PRODUCT_MCP_TOOL_NAMES`
   and `relate_wire::mcp::TOOL_TABLE`
   ([ADR-0447](./0447-extension-single-wire.md),
   [ADR-0912](./0912-ontology-tools-catalog-and-mcp-exposure.md)) as a
   product-only, read-only, idempotent zero-argument tool (`ProductTool::GetInfo`,
   `ToolHints::READ_ONLY`). When enabled, it honors `<namespace>-` prefixing
   and returns the 12-key `StoreInfoReport` flattened alongside:
   - `preview_features`: active listed kebab-case preview feature names
     (hidden preview rows are never advertised), and
   - `bounds`: `{read_only, safe_mode, max_rows, max_output_bytes,
     statement_timeout_secs, statement_timeout_max_secs}` reflecting the
     server's configured
     [ADR-0880](./0880-one-default-result-cap-for-agent-facing-surfaces.md)
     result cap and [ADR-0692](./0692-statement-timeout.md) timeout policy.
   No host filesystem path is included in the payload, and engine failures
   cross the [ADR-0260](./0260-trust-boundary-error-sanitization.md) trust
   boundary.
5. **Mirror `get_info` as the `relate://info` MCP Resource.**
   When `mcp.store_info` is enabled, the product MCP server advertises
   `capabilities.resources: {}` during `initialize` and serves `relate://info`
   (`mimeType: "application/json"`) via `resources/list` and `resources/read`,
   delegating to the same `get_info` collector so the tool and resource
   payloads cannot drift. Missing/invalid `uri` parameters return JSON-RPC
   `-32602`, unknown or disabled URIs return `-32002`, and engine failures
   return `-32603` with the sanitized message.

## Alternatives considered

- **Expose `get_info` and `relate://info` unconditionally by default.**
  Rejected: keeps the default MCP tool/capability surface unchanged unless a
  store explicitly opts in via `relate.yaml` (`mcp.store_info: true`) or an
  embedder overrides `McpServerConfig::store_info`.
- **Expose `get_info` only (no MCP Resource) or `relate://info` only (no tool).**
  Rejected: tool-only agents require `tools/call`, while resource-aware MCP
  hosts attach context via `resources/list` / `resources/read`; backing both
  surfaces with one collector costs minimal code and avoids drift.
- **Re-open the store path with `store_info_uri` from `relate-mcp`.** Rejected:
  `McpServer` owns a `Database` handle (not a path), re-opening a `.rl` bundle
  conflicts with mandatory Windows file locks, and reading through the open
  `StoreTarget` works uniformly across native directories, `.rl` bundles,
  `:memory:`, and custom VFS stores.

## Consequences

- Default MCP servers keep their exact prior tool list and `initialize`
  capabilities until `mcp.store_info: true` is declared in `relate.yaml` (or
  set via `McpServerConfig::store_info`).
- Stores opting in via `relate.yaml` give agents and MCP hosts one read-only
  round-trip (`get_info` or `relate://info`) for live store health, snapshot
  codec, exact counts, indexes, constraints, active preview features, and
  configured bounds.
- `get_info` is reserved in `RESERVED_PRODUCT_MCP_TOOL_NAMES`, so ontology
  tools cannot collide with it.
- `relate info --json` and MCP `get_info` / `relate://info` share one
  `StoreInfoReport` / `StoreIndexInfo` / `StoreConstraintInfo` representation
  and fixed JSON key sequence.
