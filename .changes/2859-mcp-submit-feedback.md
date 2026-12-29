### Added

- MCP `submit_feedback` tool (`relate serve --mcp PORT|stdio`, ADR-1080) backed
  by `relate-feedback`, exposed live only while a standing 30-day terminal
  consent grant (`relate feedback enable`) is active (hidden from `tools/list`
  and refused as unknown otherwise), enforcing the local redaction/rejection
  policy, local JSONL receipts without disclosing host paths, and closed-set
  MCP tool, error-code, and client-harness enrichment (`surface: "mcp"`).
