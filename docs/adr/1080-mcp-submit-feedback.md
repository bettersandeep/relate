---
type: adr
area: surface
claim: efe3ca34364ececeecba0d611d0b6942b8c245c6
date: 2026-12-29
deciders: Relate maintainers
name: 1080-mcp-submit-feedback
status: accepted
tags:
  - mcp
  - telemetry
title: Expose person-consented agent feedback over MCP via `submit_feedback`
REFERENCES:
  - "[[adr/0232-network-surfaces-charter]]"
  - "[[adr/0260-trust-boundary-error-sanitization]]"
  - "[[adr/0447-extension-single-wire]]"
  - "[[adr/0588-feedback-crate-owns-mixpanel-and-consent]]"
  - "[[adr/0728-feedback-send-is-gated-by-its-grant-not-the-telemetry-ladder]]"
  - "[[adr/0912-ontology-tools-catalog-and-mcp-exposure]]"
  - "[[adr/1078-mcp-store-info]]"
---

# ADR-1080: Expose person-consented agent feedback over MCP via `submit_feedback`

## Context

`relate agent-feedback` ([ADR-0588](./0588-feedback-crate-owns-mixpanel-and-consent.md),
[ADR-0728](./0728-feedback-send-is-gated-by-its-grant-not-the-telemetry-ladder.md))
gives CLI-driven agents a structured, person-consented channel to report friction,
unclear errors, unexpected behavior, and missing capabilities: a 30-day terminal
consent grant (`relate feedback enable`), strict local validation and redaction
before any byte leaves the machine, local JSONL receipts, and one synchronous
Mixpanel `/track` POST.

[ADR-0588](./0588-feedback-crate-owns-mixpanel-and-consent.md) §4 rejected a
standalone feedback-only MCP server because no host launched it. Since then,
the product MCP server (`relate serve --mcp PORT|stdio`,
[ADR-0232](./0232-network-surfaces-charter.md)) has become a primary agent integration
surface alongside `get_schema`, `get_info` ([ADR-1078](./1078-mcp-store-info.md)),
`read_cypher`, `write_cypher`, and ontology tools
([ADR-0912](./0912-ontology-tools-catalog-and-mcp-exposure.md)). Agents driving
Relate solely over MCP had no feedback tool, and `relate-feedback` hardcoded
`surface: "cli"` on every payload.

## Decision

1. **Generalize `relate-feedback`'s reporting surface and host-path redaction.**
   `relate-feedback` introduces a typed `report::Surface` (`Cli` → `"cli"`,
   `Mcp` → `"mcp"`) carried on `report::Context` so CLI reports keep
   `surface: "cli"` while MCP reports emit `surface: "mcp"` inside the same
   `RELATE-CLI_AGENT_FEEDBACK` event schema (`schema_version: "1"`).
   `relate-feedback` also owns the canonical `os_word` / `arch_word` host-label
   mapping shared by CLI and MCP, plus `OutcomeDoc::without_receipt_path()` so
   network surfaces never disclose local host filesystem paths
   ([ADR-0260](./0260-trust-boundary-error-sanitization.md)) while still writing
   `feedback-receipts.jsonl` locally.
2. **Expose `submit_feedback` in the shared MCP tool table.**
   `submit_feedback` joins `relate_model::mcp_tools::RESERVED_PRODUCT_MCP_TOOL_NAMES`
   and `relate_wire::mcp::TOOL_TABLE`
   ([ADR-0447](./0447-extension-single-wire.md),
   [ADR-0912](./0912-ontology-tools-catalog-and-mcp-exposure.md)) as a
   product-only tool (`ProductTool::SubmitFeedback`) carrying
   `ToolHints::EXTERNAL_ACTION`:
   - `readOnlyHint: false` (MCP hosts must not auto-approve off-machine sends),
   - `destructiveHint: false`,
   - `idempotentHint: false`,
   - `openWorldHint: true` (the tool contacts an external feedback ingest endpoint).

   Its description states the draft → user approval → send contract and names
   `relate feedback enable`. Its input schema takes required `expected` and
   `observed`, plus optional `category` (default `"friction"`), `tool`,
   `error_code`, `model`, and `request_id`.
3. **Hide `submit_feedback` unless an active consent grant exists; admit it under `--read-only` when granted.**
   `submit_feedback` is gated live per request against the standing consent
   record (`FeedbackConsent::load(&dir).authorization(Utc::now()).is_authorized()`)
   in the shared per-user config directory (`relate-codec-host::config_dir`,
   overridable via `McpServerConfig::feedback_config_dir` for embedders and
   tests).
   - When no active, unexpired grant exists (missing config dir, missing or
     corrupt `config.json`, `Unset`, `Declined`, `Expired`, or expiry past
     `MAX_AUTHORIZATION_DAYS`), `submit_feedback` is omitted from `tools/list`
     and refused by `tools/call` as `unknown tool 'submit_feedback'` (matching
     disabled `get_ontology` and `get_info`).
   - Because consent is checked live per request (and evaluated only for
     `tools/list` and `tools/call("submit_feedback")` so query calls never read
     `config.json`), running `relate feedback enable` or `relate feedback
     disable` takes effect immediately without restarting `relate serve`.
   - `ProductTool::writes_graph()` separates graph mutation admission
     (`--read-only`) from MCP host auto-approval (`readOnlyHint`). When a live
     grant exists, `submit_feedback` is listed and callable even under
     `--read-only` and `--load` (honoring `<namespace>-` prefixing), because it
     never mutates the graph store.
   - `submit::submit` still re-verifies the standing grant, runs the full local
     redaction/validation policy, and writes `feedback-receipts.jsonl` locally.
     Only `outcome: "sent"` returns `isError: false`; `skipped`, `rejected`,
     `failed`, and `unknown` return the structured `OutcomeDoc` JSON (with
     `receipt_path: null`) and `isError: true`, mirroring
     [ADR-0728](./0728-feedback-send-is-gated-by-its-grant-not-the-telemetry-ladder.md)'s
     nonzero exit rule.
4. **Auto-enrich with closed-set MCP metadata only, respecting transport statelessness.**
   On `Transport::Stdio` (one client per process), `McpServer` retains a
   fixed-size, zero-heap-allocation `FeedbackSession` slot recording:
   - the last failing non-feedback MCP tool (built-in product tool name or the
     closed-set `"ontology_tool"` sentinel for dynamic catalog tools) and its
     closed-set `McpErrorCode` (`fatal_error`, `usage_error`, `conflict`,
     `validation_error`, `timeout`, `read_only`, `write_only`, `schema_only`,
     `limit_exceeded`), and
   - the recognized client harness slug from `initialize` `params.clientInfo.name`,
     matched strictly against a closed-set table of known agent harnesses so
     private or internal client names are never transmitted.

   On `Transport::Http`, session semantics remain strictly stateless per request
   (no cross-client state is retained): `agent_harness` is derived per request
   from the HTTP `User-Agent` product token against the same closed-set table,
   and `tool` / `error_code` come from explicit call arguments.

   Explicit `tool` / `error_code` arguments take precedence (with any server
   `<namespace>-` prefix stripped from `tool`) and are validated against the
   closed allow-lists (`submit_feedback` itself is excluded from `command_id`);
   unrecognized optional values are dropped and listed in `dropped_fields`.
   When no config directory resolves, `submit_feedback` returns an explicit
   tool error naming the config-directory environment variables instead of
   reporting `not_enabled`.

## Alternatives considered

- **Always list `submit_feedback` even without a consent grant.** Rejected:
  advertising an ungranted tool adds noise to every MCP session's tool list
  and invites agents to draft reports they cannot send; checking the standing
  consent grant live per request keeps default tool listings clean while
  letting `relate feedback enable` / `disable` take effect without restarting
  `relate serve`.
- **Mark `submit_feedback` as `readOnlyHint: true`.** Rejected: MCP hosts
  auto-approve `readOnlyHint: true` tools without prompting the user, which
  would violate the draft → explicit user approval boundary and misstate the
  tool's off-machine network side effect.
- **Hide `submit_feedback` under `--read-only`.** Rejected: read-only and
  `--load` MCP sessions do not mutate the graph and are major sources of query
  and schema friction; consent is already enforced by the standing terminal
  grant (`relate feedback enable`), which is stronger and purpose-built.
- **Forward raw `clientInfo.name` or `User-Agent` strings to Mixpanel.**
  Rejected: arbitrary host names or internal company tool identifiers could
  leak private information; closed-set normalization preserves harness
  analytics while dropping unrecognized values.
- **Return `receipt_path` verbatim in MCP responses.** Rejected: over HTTP (and
  in shared host tool logs), local paths reveal the server host's filesystem
  layout and OS username ([ADR-0260](./0260-trust-boundary-error-sanitization.md)).

## Consequences

- Agents using `relate serve --mcp PORT|stdio` can submit consented feedback
  through `submit_feedback` under the exact same terminal grant, redaction
  policy, and local receipt log as `relate agent-feedback`.
- `submit_feedback` is reserved in `RESERVED_PRODUCT_MCP_TOOL_NAMES`, so
  ontology tools cannot collide with it.
- Mixpanel reports carry `surface: "mcp"` alongside closed-set `command_id`,
  `error_code`, and `agent_harness` properties within the existing
  `RELATE-CLI_AGENT_FEEDBACK` event stream.
- `ToolHints` is an explicit four-variant enum (`ReadOnly`,
  `NonDestructiveWrite`, `Destructive`, `ExternalAction`) exposing
  `openWorldHint: true` for `submit_feedback` and `false` for every local
  graph tool.
