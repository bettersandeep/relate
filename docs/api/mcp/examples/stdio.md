# Example: an MCP host session over stdio

MCP hosts (Claude Desktop, Claude Code) spawn the server as a child
process and speak newline-delimited JSON-RPC 2.0 over its stdin/stdout.
No auth is needed on stdio — the parent spawned the server, so there is no
trust boundary to cross.

An MCP host configuration entry looks like:

```json
{
  "mcpServers": {
    "relate": {
      "command": "relate",
      "args": ["serve", "--mcp", "stdio", "--database", "/tmp/graph.db"]
    }
  }
}
```

The session itself is one JSON-RPC message per line. From a shell you can
reproduce exactly what a host does (the assertions below are what the
crate's `tests/stdio_tools.rs` integration test checks against the same
stdio transport, and the CLI's e2e suite spawns
`relate serve --mcp stdio` as a child — the product path a host
spawns):

```bash
{
  echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"demo","version":"0"}}}'
  echo '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  echo '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"write_cypher","arguments":{"statement":"CREATE (:Person {name: '"'"'Ada'"'"'})"}}}'
  echo '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_cypher","arguments":{"statement":"MATCH (p:Person) RETURN p.name AS name"}}}'
  echo '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_schema","arguments":{}}}'
} | cargo run -p relate-cli -- serve --mcp stdio --database :memory: 2>/dev/null
```

Expected output, one response per request (the notification gets none):

```json
{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{"listChanged":false}},"serverInfo":{"name":"relate-mcp","version":"…"}}}
{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"{\"columns\":[],\"columnTypes\":[],\"rows\":[],\"stats\":{\"nodes_created\":1,…},\"notifications\":[],\"elapsed_ms\":0.12,\"parse_ms\":0.03,\"plan_ms\":0.05,\"execute_ms\":0.04,\"error\":null}"}],"isError":false}}
{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"{\"columns\":[\"name\"],\"columnTypes\":[\"STRING\"],\"rows\":[{\"name\":\"Ada\"}],\"stats\":{…},\"notifications\":[],\"elapsed_ms\":0.08,\"parse_ms\":0.02,\"plan_ms\":0.03,\"execute_ms\":0.03,\"error\":null}"}],"isError":false}}
{"jsonrpc":"2.0","id":4,"result":{"content":[{"type":"text","text":"{\"Person\":{\"type\":\"node\",\"count\":1,…}}"}],"isError":false}}
```

## Opt-in store metadata (`relate.yaml` `mcp.store_info: true`, ADR-1078)

To expose `get_info` and the `relate://info` MCP resource, commit `mcp.store_info: true` in the store's `relate.yaml`:

```yaml
version: 1
mcp:
  store_info: true
```

Then `initialize` advertises `capabilities.resources: {}` and both `tools/call` (`get_info`) and `resources/read` (`relate://info`) return the live store-info JSON:

```bash
{
  echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"demo","version":"0"}}}'
  echo '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  echo '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_info","arguments":{}}}'
  echo '{"jsonrpc":"2.0","id":3,"method":"resources/read","params":{"uri":"relate://info"}}'
} | cargo run -p relate-cli -- serve --mcp stdio --database /tmp/graph.db 2>/dev/null
```

The write's `notifications` is the classification's list (ADR-0773), and a
write's own target names are not read-side evidence (ADR-0363 decision
13): `CREATE (:Person {name: 'Ada'})` brings `Person` and `name` into
existence, so the fresh store raises no 01N50/01N52 for them and the array
stays `[]`. The read that follows finds both names known, so it carries
`[]` too, and so does a read in the same statement of a name it wrote
earlier (ADR-1059: `CREATE (n:Person {name: 'Ada'}) RETURN n.name`); a typo
in a read clause of the same write still reports.

A write sent to `read_cypher` is rejected as a tool error, not a protocol
error:

```json
{"jsonrpc":"2.0","id":5,"result":{"content":[{"type":"text","text":"Only MATCH queries are allowed for read-query"}],"isError":true}}
```

## UUID values (ADR-0747)

A UUID result crosses as its canonical lowercase hyphenated string, with
the `columnTypes` row stamping its kind (`UUID`), and JSON parameters are
plain JSON maps: a UUID-shaped string parameter stays `STRING` — use
`uuid($p)` in the statement to build the UUID kind (ADR-0747):

```sh
{
  echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"demo","version":"0"}}}'
  echo '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  echo '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_cypher","arguments":{"statement":"RETURN uuid('"'"'550e8400-e29b-41d4-a716-446655440000'"'"') AS id, valueType(uuid()) AS kind"}}}'
} | cargo run -p relate-cli -- serve --mcp stdio --database :memory: 2>/dev/null
```

Response 2's envelope text contains
`"columns":["id","kind"],"columnTypes":["UUID","STRING"]` and a row whose
`id` is `550e8400-e29b-41d4-a716-446655440000` and `kind` is
`"UUID NOT NULL"`.

## Capping a result

The server caps every result at 100 rows or 64 KiB (ADR-0880). Lower it with
`--max-rows`; the cut is marked in the envelope, while an aggregate over the
same rows is unaffected:

```sh
{
  echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"demo","version":"0"}}}'
  echo '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  echo '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"write_cypher","arguments":{"statement":"UNWIND range(1,5) AS i CREATE (:N {i: i})"}}}'
  echo '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_cypher","arguments":{"statement":"MATCH (n:N) RETURN n.i AS i ORDER BY i"}}}'
  echo '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read_cypher","arguments":{"statement":"MATCH (n:N) RETURN count(n) AS c","max_rows":1}}}'
} | cargo run -p relate-cli -- serve --mcp stdio --max-rows 3 --database :memory: 2>/dev/null
```

Response 3's envelope text ends `…"rows":[{"i":1},{"i":2},{"i":3}],…,"truncated":true,"rowCap":{"kept":3,"total":5}`;
response 4 returns `"rows":[{"c":5}]` with no marker — the one row fits the
per-call bound, and the count was computed over all five nodes.

## Submitting feedback (ADR-1080)

After drafting one concise sentence each for `expected` and `observed` and
getting explicit user approval, call `submit_feedback` (requires a live
30-day grant from `relate feedback enable`):

```sh
{
  echo '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"Claude Code","version":"1.0"}}}'
  echo '{"jsonrpc":"2.0","method":"notifications/initialized"}'
  echo '{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"submit_feedback","arguments":{"category":"unclear_error","expected":"syntax error to name missing closing parenthesis","observed":"the message omitted the expected token"}}}'
} | cargo run -p relate-cli -- serve --mcp stdio --database :memory: 2>/dev/null
```

With a live grant, the response has `isError: false` and `{"outcome":"sent","reason":"sent",…,"payload":{"surface":"mcp",…},"receipt_path":null}`. Without an active grant, `submit_feedback` is omitted from `tools/list` and refused by `tools/call` with `isError: true` and `unknown tool 'submit_feedback'`.
