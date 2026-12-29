# MCP surface — what it is for

The MCP surface lets LLM agents run Cypher against a Relate store
through the Model Context Protocol, the way the reference
`mcp-neo4j-cypher` server does against Neo4j (ADR-0232 §4). It is the
second network surface after Bolt (ADR-0057): where Bolt speaks to
drivers, MCP speaks to agent hosts — Claude Desktop, Claude Code, and
other MCP clients — as either a spawned child process (stdio) or a network
listener (streamable HTTP, the `relate serve --mcp PORT` shape).

The surface exposes the reference server's three tools under Relate names —
the explicit correspondence to the reference's `get_neo4j_schema` /
`read_neo4j_cypher` / `write_neo4j_cypher` is in the spec's Tool-name mapping
section — `get_schema` (the store's labels, relationship types, and sampled
property types), `read_cypher` (read-only statements; writes are rejected),
and `write_cypher` (writes, answered with the mutation counters and the rows
of any `RETURN`), plus optional `get_info` (also readable as the `relate://info`
MCP resource) when a store opts in via `relate.yaml` (`mcp.store_info: true`,
default `false`; ADR-1078) for live store metadata, snapshot codec, exact
counts, indexes, constraints, active preview features, and configured server
bounds, and optional `submit_feedback` (ADR-1080) when an active 30-day
terminal consent grant (`relate feedback enable`) exists for person-consented
agent feedback backed by `relate-feedback` (sharing the CLI's local
redaction/rejection policy and local JSONL receipts, enriched with closed-set
MCP tool, error-code, and client-harness metadata). An agent discovers the
graph with `get_schema`, inspects store health and bounds with `get_info` when
enabled, explores or edits the graph with the two cypher tools, and reports
friction with `submit_feedback` when granted after drafting and receiving
explicit user approval.

An agent's context is the scarce resource, so the cypher tools are capped
by default (ADR-0880): 100 rows or 64 KiB of rendered rows per result, with
an in-band `truncated` / `rowCap` marker so a short result is never mistaken
for a complete one. Aggregates and writes are computed in full; only the
returned rows are cut, and an operator or a single call can tighten the bound.

The protocol is hand-rolled JSON-RPC 2.0 over `serde_json` — the tool
surface is small enough that an external MCP SDK would only add dependency
weight (ADR-0232 §4). Auth is the shared generated-token basic-auth story
(ADR-0232 §1): skipped on stdio (no trust boundary), enforced as RFC 7617
`Authorization: Basic` on the HTTP transport, with one credential story
shared across Bolt, HTTP, and MCP.

Session semantics on HTTP are stateless per request — the reference server
runs the same way — so any HTTP client that can POST JSON can drive the
server; no session handshake bookkeeping is required.

Plan trees an agent reads through this surface describe a seek-started `MATCH` with display-only fused children (ADR-0622); they are narration, never executed operators, and carry no per-step rows, time or memory.

UUIDs (ADR-0747) cross the tool results as their canonical lowercase
hyphenated string in the ADR-0223 wire JSON, with `columnTypes` naming the
kind (`UUID`) and `get_schema` reporting the sampled property type as `UUID`.
Tool parameters are plain JSON maps with no typed envelope, so a UUID-shaped
string parameter stays `STRING`; use `uuid($v)` in the statement to build
the UUID kind.
