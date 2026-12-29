# Cap-boundary tables

Every declared resource cap is pinned at exactly `N` (accepted) and `N + 1`
(refused with the cap's typed error), one table per layer. A cap that is only
tested far over its limit, or only at the limit, can drift by one without a
test noticing.

| Layer | Where | Runs in |
| --- | --- | --- |
| Query text size and every nesting construct (ADR-0257) | `relate/relate/src/tests/stack_caps.rs` over the shared table `testing/relate-test-support/src/input_caps.rs` | `test` (debug) and `stack-release` (the lane runs `cargo test -p relate --release --lib tests::stack`, which matches the module) |
| The same table through the C ABI: the accepted statement returns its value through the value accessors, the refusal is the error result's typed shape | `surfaces/relate-ffi/src/tests/input_caps.rs` | `relate-ffi` |
| MCP: request JSON depth, tool statement bytes, `write_cypher` rows, `batch_cypher` statements, `search_tools` query bytes, HTTP body | `surfaces/relate-mcp/src/cap_boundary_tests.rs` | `relate-mcp` |
| Traversal depth, value depth, WAL payload, graph size, expression allocation, fulltext wildcard term parts | `relate/relate/tests/integration/cap_boundary.rs` | `test` |
| Bolt: query size, PackStream depth, message size | `surfaces/relate-bolt/src/cap_boundary_tests.rs` | `relate-bolt` |
| HTTP: body, head, header count, request JSON depth | `surfaces/relate-http/src/cap_boundary_tests.rs` | `test` |
| Wire shape of the four text-payload refusals (value depth, traversal depth, query size, nesting depth): message, Neo4j code, GQLSTATUS, stage, binding kind | `relate/relate/tests/integration/cap_wire_golden.rs`, `surfaces/relate-bolt/src/cap_wire_golden_tests.rs`, `surfaces/relate-http/src/cap_wire_golden_tests.rs` | `test`, `relate-bolt` |
| CLI limit flags: `--load-csv-max-bytes` (range and file size), `--max-traversal-depth` (range and hop bound), `--concurrent-logical-workspace-limit`, `--logical-graph-size-limit`, `--expression-memory-limit`, `--max-rows` | `surfaces/relate-cli/tests/integration/e2e_cap_boundary.rs` | `relate-cli` (the `full`, `agent`, `minimal` and `serve` lanes: no flag-gated rows) |
| CLI `serve --max-connections`: N held connections admitted, the N+1th closed | `surfaces/relate-cli/tests/integration/e2e_cap_boundary_serve.rs` | `relate-cli` (`full`; needs both `http` and `mcp`) |
| Extension mount (host side): rows per call, statements per call, request record cap | `surfaces/relate-cli/src/extensions/mcp/tests/tools.rs` (the accepted-at-N tests beside the existing refused-at-N+1 ones) | `relate-cli` |
| wasm: the query-text row and the open `options` caps through `RelateDb` | `surfaces/relate-wasm/src/bindings/tests/caps.rs` | the wasm lib tests under the wasm-bindgen Node runner (`cargo test -p relate-wasm --target wasm32-unknown-unknown --lib`, runner set through `CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER`) |
| wasm: the nesting rows, budget caps per inventory construct, fresh process per probe (ADR-0982, ADR-0990) | `surfaces/relate-wasm/tests/input-caps.test.mjs` | the `wasm-full` lane (`node --test`), against the built bundle |

Not yet covered, tracked as follow-ups: the nested-evaluation
budget and the `LOAD CSV` byte cap (REL8-3923); typed (not text-prefixed) refusals for value depth, traversal
depth and the size and nesting `Syntax` errors (REL8-3928, parked).

Every nesting row executes the statement at `N` through `Database` and the
`EXISTS`, `COUNT`, `COLLECT`, `DEFINE PROCEDURE` and `COMBINE` rows also check
the returned value (a nested `EXISTS` returns `true`, a nested `COUNT` returns
`1`, a nested `COLLECT` returns the list wrapped once per level, the `DEFINE`
statement returns the query that follows its definitions, the `COMBINE` search
finds its one node). The table opens its store with the `hybrid-search` and
`local-callables` preview features through the typed `OpenOptions.preview`
field, never through the process environment.

The MCP table runs the request line cap-by-cap through `McpServer::handle_message`
(the JSON-RPC code), the tool bodies through `Tools::call` (the `ToolError`
variant, with the statement cap run at a small `Limits` so the accepted
statement executes; the shipped 8 MiB figure is pinned by
`the_shipped_limits_are_the_kit_numbers`), and the HTTP body cap over a
loopback socket (the status). The stdio transport has no request-size cap (a
line is read to its newline), so it has no row: REL8-3964.

The CLI table reads each row's outcome as the exit code plus, for a refused
statement, the `kind` of the `--jsonl` error envelope (the closed vocabulary
of the CLI spec's query-run errors table): a refused flag value is exit 2, a
capacity refusal exit 1 kind `capacity`, an admission rejection exit 6 kind
`syntax`. A floor row reads the other way (`N` is the smallest accepted value,
the refused one is below it). The `LOAD CSV` byte cap is a known gap
(REL8-3923): it answers kind `execution`, not a capacity kind. The graph-size
and expression rows price the statement with the engine first (the method
above) and run the CLI at exactly that limit and one byte below. `--timeout`,
`--checkpoint-interval-secs` and the serve deadlines are durations, not
size caps, and have no row.

## The wasm rows

The statements and `N` of the ADR-0257 rows are the shared table
`testing/relate-test-support/src/input_caps.rs`. The query-text row runs
in-instance (`surfaces/relate-wasm/src/bindings/tests/caps.rs`, through
`execute`, `classify` and `executeScript`) together with the caps of the open
`options` object: `maxTraversalDepth` (the default 500, a raised 700, the
ceiling 10000, the lower edge 1 and 0), `expressionMemoBudget` (the largest
MiB), `logicalGraphSizeLimit` and `expressionMemoryLimit` (priced by the
engine on the same target, then exact at `N` and `N + 1`), the positive-only
`concurrentLogicalWorkspaceLimit`, and the values that mean off.

The nesting rows run in `surfaces/relate-wasm/tests/input-caps.test.mjs`
against the built bundle, each statement in a fresh process on a fresh
instance. On wasm there is no worker thread: the engine's frames run on the
embedder's native call stack (about 1 MB in Node and on a page), not on the
8 MiB link stack (ADR-1069), and a near-cap statement spends a large share of it, so its
outcome depends on the harness's own stack depth and the engine's tier. A
fresh process makes the outcome a function of the build alone. The statements
are not copied into JavaScript and not committed: the native test
`tests/input_cap_statements.rs` renders the shared table to JSON under the
cargo target directory (`relate-wasm-tests/input-cap-statements.json`, or the
path in `RELATE_INPUT_CAP_STATEMENTS`) and the Node test reads it, so the
`wasm-full` lane runs `cargo test -p relate-wasm --test input_cap_statements`
first.

**The wasm error is a string.** A statement refusal is the envelope's `error`
text and an open refusal a thrown error's message: there is no typed code on
the wire. Matching the documented head (`syntax error: `, `semantic error: `,
`capacity exceeded: `, and for the expression cap its authored wording) is the
contract until the wasm envelope is typed (REL8-3928); a row never matches
the body of a message.

**The host-stack budget (ADR-0982, ADR-0990).** On wasm the nesting cap of
every construct of the parser's recursion inventory
(`relate/relate-parser/tests/recursion-inventory.tsv`) is a joint budget of the
host call stack, not the depth 500. The Node test maps each table row to its
inventory construct (plus `in_list` and `pattern_comprehension`, which the table
has no row for) and, through the shared `tests/probe-runner.mjs`, asserts the
statement accepted at the construct's measured cap (`budgetCap`), and refused
one level past it and at the table's `N`, each probe on a fresh process and
instance, under the node default stack and under `--stack-size=480`. No floor
is hard-coded. Only the UNION, NEXT and property chains stay at the depth 500
(accepted at `N`, refused at `N + 1` with the `syntax error: ` head). The
budget's refusal is told by the shared runner's `budget` verdict; which cap
fired is untyped on the wire until the budget-typing work lands (REL8-3928).

The two helpers every table shares live in
`testing/relate-test-support/src/cap_table.rs`: `judge` (the verdict of one
row) and `assert_table_well_formed` (unique row keys, ticket ids of the form
`REL8-<digits>`).

## Reading a row

A row names the cap, its `N`, a probe that runs the cap at a size, and the
typed refusal expected at `N + 1`. The refusal is matched by variant and
classification (`relate::error_info`: Neo4j code and stage, the `Capacity`
kind, the Bolt FAILURE code, the HTTP status and GQLSTATUS) and never by
message text.

`N` is the largest accepted count of the cap's own unit. For a nesting cap it
is the cap minus the levels the enclosing clauses occupy, so it differs by
construct (499 nested parentheses, 500 `!` label negations); each row pins its
own. For a cap priced in estimated bytes (graph size, expression allocation,
WAL payload) the row reads the price from the refusal of a first run, sets the
cap to exactly that figure on a fresh store, and then asserts that the
priced size fits and one more unit crosses.

## Known gaps shrink only

A row whose behaviour is not the target one (an off-by-one cap, an untyped
refusal, a wire status that is a contract question) carries a `KnownGap`
with a filed ticket id and a reason (one ticket may cover several rows; the
`REL8-0000` placeholder is refused). The row then asserts the **current**
behaviour and fails with `remove the known-gap row, ticket REL8-N` as soon
as the behaviour reaches the target, so closing the ticket forces the row out
of the list. A row without a gap fails when it does not meet its target.
File the ticket first: the placeholder `REL8-0000` fails the well-formedness test.

## Adding a row

1. Find the cap's constant and its enforcement point; decide `N`.
2. Add a `Row` to the layer's `rows()` with a probe for the size. Build the
   probe on the layer's existing harness (`Database` for the Rust API,
   `testutil::connected_client` for Bolt, the loopback server for HTTP,
   `McpServer::handle_message` and `Tools::call` for MCP, `support::Session`
   for the C ABI); do not write a second one. A new ADR-0257 nesting
   construct is one row of `input_caps::rows` and every layer that runs the
   table picks it up.
3. State the typed refusal. If the real behaviour differs from the target,
   add a `KnownGap` and describe the current behaviour as the row's
   `current`.
4. Keep the probe deterministic: no sleeps, no wall-clock, ephemeral ports.
5. Keep the file under 1000 lines; split the table when it grows.

A new cap row in a new file of the `relate` integration binary also needs the
generator re-run (`scripts/merge-test-binaries.py relate/relate`, see
[test-binaries.md](test-binaries.md)).
