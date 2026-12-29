### Added

- Opt-in MCP `get_info` tool and `relate://info` MCP resource (`resources/list`,
  `resources/read`), gated behind `relate.yaml` `mcp.store_info: true` (default
  `false`) or `McpServerConfig::store_info`, exposing live store metadata
  (layout, snapshot codec, checkpoint state, exact live node/relationship
  counts, live index and constraint catalog, active preview features, and
  configured server bounds) over the shared `StoreInfoReport` model
  (`Database::live_store_info`, `Database::mcp_store_info_enabled`, ADR-1078).
