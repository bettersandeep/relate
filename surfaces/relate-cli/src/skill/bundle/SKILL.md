---
name: relate
description: Use relate, the embedded Cypher graph database (relatedb.ai), through its single-binary CLI. Use this skill when the user wants to run Cypher queries, manage a local graph database, or embed it from Python; its focused references cover vector search, geospatial, operations, and agent safety. Also use it whenever a relate command fails, errors confusingly, or behaves differently from its help or this skill, so the friction can be reported through relate agent-feedback.
version: {{VERSION}}
---

# Relate

## Report friction before moving on

If a `relate` command fails, errors confusingly, or behaves differently
from its `--help` or this skill, report it before moving on: draft one
specific sentence for `--expected` (what you expected) and one for
`--observed` (what actually happened) — no secrets, hosts, paths, Cypher,
or pasted output. Show the draft to the person and send it with
`relate agent-feedback` **only after they approve**. If it answers
`not_enabled`, tell the person they can run `relate feedback enable` — do
not work around it.

Relate is an embedded, single-process openCypher graph database (openCypher
TCK coverage is measured by the project's spec harness — coverage reported
per PR, regressions gated) plus
a large slice of Neo4j's Cypher 25 / GQL-aligned extensions. One binary, no
server, no configuration. Databases are a local directory, a single `.rl`
file, or `:memory:`.

## Selection guidance

Everything an agent normally needs — installation, CLI, Cypher, Python — is
in **this** file. Reach for a focused reference only when the task calls for
it:

| Need | Read |
|------|------|
| Vector search: indexes, `SEARCH`, similarity functions | [vector](references/vector.md) |
| Geospatial: points, distance, bounding boxes, point indexes | [spatial](references/spatial.md) |
| Operations: storage forms, concurrency, ontology + MCP tools (preview), schema discovery, import | [operations](references/operations.md) |
| Safe operation: read-only use, limits, backups, destructive queries | [agent-safety](references/agent-safety.md) |
| Pull from Neo4j / Aura into a local database | [pull](references/pull.md) |
| Bulk-load CSV / Parquet files (local or http) into a new database | [import](references/import.md) |
| Push a local database (or a scoped subgraph) into Neo4j / Aura | [push](references/push.md) |
| Git history: coupling, ownership, churn, reviewers from a checkout | [run-git-to-graph](references/run-git-to-graph.md) |
| Command-kind extensions: author, install, or run `relate run <name>` packages | [client-extensions](references/client-extensions.md) |
| Node.js client: `@relate/relate` install, native-lib resolution | [client-javascript](references/client-javascript.md) |
| .NET client: C#, F#, VB, source build, native library and disposal | [client-dotnet](references/client-dotnet.md) |
| Java client: `ai.relatedb:relate` dependency, bundled natives, classifier jars, Android AAR | [client-java](references/client-java.md) |
| Go client: cgo link, typed values, numeric + element ids, typed errors | [client-go](references/client-go.md) |
| Browser/WASM client: `@relate/relate-wasm` init, OPFS, traps | [client-wasm](references/client-wasm.md) |
| iOS/macOS Swift client: SwiftPM `Relate`, XCFramework, concurrency traps | [client-swift](references/client-swift.md) |
| Python client: `relate-db` errors, bookmarks, `Duration`/`Vector`, element ids | [client-python](references/client-python.md) |
| C ABI: `librelate_ffi` v2 build/link, walker, params builder, error channel | [client-c](references/client-c.md) |

## Installation

```bash
curl -sSfL https://relatedb.ai/install.sh | bash
relate --version        # always verify the version before relying on behavior
```

On Windows (PowerShell, `cmd`, or Git Bash — `install.sh` points there too):

```powershell
powershell -ExecutionPolicy ByPass -c "irm https://relatedb.ai/install.ps1 | iex"
```

It installs `%LOCALAPPDATA%\Programs\relate\relate.exe` and adds it to the
user `PATH`; open a new shell before running `relate`. `relate upgrade`
cannot replace a running `.exe`, so rerun the installer to upgrade
(`relate upgrade --check` still reports versions).

From source: `git clone https://github.com/relatedb/relate && cargo build --release`.
The Python package (`relate-db`) is pending its first tagged PyPI
publish; until then use `make install-python` from a source checkout.

## CLI

```
relate query [STATEMENT] [--database PATH]
relate [OPTIONS] [--database PATH] [QUERY]
```

Prefer the explicit form:

```
relate query "RETURN 2" --database ./mydata
```

Before writing Cypher from a natural-language request, read the ontology
first (opt in with `RELATE_PREVIEW=ontology`, ADR-0378) and take labels,
relationship types, and property names from it:

```
RELATE_PREVIEW=ontology relate query "CALL db.ontology.get()" --database ./mydata
```

`null` means no ontology is set. Without the opt-in the call fails with
`preview feature 'ontology' is not enabled` and `SHOW PROCEDURES` omits the
four `db.ontology.*` rows; if you cannot set it, fall back to schema
discovery and take labels, relationship types, and property names from
what the graph actually holds.

- `-d` / `--database` sets the store (directory, `.rl` bundle, or `:memory:`;
  default `:memory:`). The same flag is the store on `query`, the path-first
  form, `pull`, and `info`. `-d` is the short form.
- `STATEMENT` or positional `QUERY` runs one-shot (one statement or a
  `;`-separated list). With no statement and no `query` verb the process
  opens the interactive REPL on a terminal; piped or redirected, it prints
  help (ADR-0231). `query` with no `STATEMENT` is the interactive REPL on a
  terminal, or a script on stdin
  (`relate query --database ./db < script.cypher`).
- Flags accept both `-json` and `--json` forms. Key flags:
  `--json` / `--csv` / `--markdown` / `--toon` / `--mode` (`--format` is an
  alias; `--mode jsonl` for one JSON
  object per line; `--mode envelope` for one
  `{columns, columnTypes, rows, truncated}` object per result set, which keeps
  the columns of an empty result and the engine-stamped per-column type names
  in `columnTypes`, ADR-0224;
  `--mode toon` for the compact TOON tabular form),
  `--param N=V` (repeatable),
  `--snapshot-format json|markdown` (empty dir or unbootstrapped markdown
  vault; `parquet` — whose checkpoints are ADR-0553's wide-column parts —
  too in builds with that codec, as `--help` lists; `--load <dir>` and
  `-d <dir> --read-only` also auto-detect unbootstrapped markdown vaults
  with zero disk mutations, ADR-0807),
  `--logical-graph-size-limit SIZE`, `--concurrent-logical-workspace-limit SIZE`
  (a positive value turns query admission on; omit leaves it off, ADR-0452),
  `--max-rows N` (rows printed per statement; under an
  agent harness the default is 100, with the cut named in-band in every
  machine mode — a terminal `{"rowCap":{"kept":N,"total":M}}` line in
  `--jsonl`, `"rowCap"` in `--mode envelope` — plus a stderr warning;
  `--max-rows 0` for all), `-c/--command`, `--version`. Piped or redirected
  stdout defaults to `toon` when agent mode is in effect (ADR-0407's ladder
  detects your harness; ADR-0426) and JSONL otherwise (ADR-0107);
  `--mode jsonl` (one object per line), `--mode table`, `--json`, `--csv`, or
  `--markdown` override it. `--json` prints one
  compact line when stdout is piped; `--pretty` indents it.
- **Ontology tools (preview):** when a store carries an Ontology Graph Spec
  2.0.0 document and enables `ontology-tools` (`--preview ontology-tools`,
  `RELATE_PREVIEW=ontology-tools`, or `preview: [ontology-tools]` in
  `relate.yaml`), prefer typed domain tools over hand-written Cypher:
  `relate tool list -d ./mydata --read-only --preview ontology-tools`,
  `relate tool search <query> -d ./mydata --read-only --preview ontology-tools`,
  and `relate tool run <name> -d ./mydata --preview ontology-tools --param k=v`
  (or `--args '{...}'`). See [operations](references/operations.md).
- Read query notifications before rewriting a query: `EXPLAIN <statement>`
  plans without executing and prints a `Notifications:` block after the
  plan table — one line per hint, each with the diagnosis and a `Remedy:`
  naming the action (give the patterns a join anchor, bound an expansion,
  create the named index, fix an unknown label/type/property spelling,
  replace a deprecated function). `--mode envelope` / `--json` carry the
  same list as machine fields (`code`, `gql_status`, `severity`,
  `category`, `title`, `description`, `remedy`, plus `operator_id` on
  operator-scoped entries). The plan table's `Warnings` column and footer
  already cover the three plan-warning kinds, so do not expect them in the
  block.
- Namespaces: `neo4j` (user data, the default) and `system`
  (SHOW/administration commands). Any other name fails "Graph not found".
  The stored ontology is read through `CALL db.ontology.get()` on `neo4j`
  (needs `RELATE_PREVIEW=ontology`).
  `--namespace NAME` (case-insensitive) sets the session namespace for the
  whole run; `USE <name>` inside a statement switches it for that
  statement. Example:
  `relate query --database ./db --namespace system -c 'SHOW DATABASES'`.
- REPL dot-commands: `.help .quit .exit .begin .commit .rollback
  .checkpoint .info .history [N] [TEXT] .history clear .timer on|off .param`. `.param {k: expr}` /
  `.param NAME => expr` set typed session parameters, bare `.param` lists
  them, `.param clear` drops them. Each command also answers to its cypher-shell
  spelling with a leading `:` (`:begin`, `:commit`, `:param`, `:exit`), so a
  cypher-shell script runs unchanged; `:use` and `:source` are refused. `.info` prints store metadata (persistent
  databases), exact live node/rel counts, and the index/constraint catalog —
  read-only, safe to run anytime. REPL editing is readline-style with
  history (arrow keys, Ctrl-R; `.history [N] [TEXT]` lists or filters it,
  `.history clear` empties it; kept in `.relate/history` or
  `$HOME/.relate/history`, see `--history`, interactive only); there is no tab
  completion. The CLI prints no
  mutation summaries — verify writes with a query.
- Commands (first argument only): `relate query …`, `relate skill install
  [--agent NAME]` / `relate skill remove` / `relate skill list` /
  `relate skill check` (install state and drift detection), `relate
  upgrade [--yes] [--check]` (alias `update`). `relate agent-context
  [COMMAND]` prints the compact command/flag/exit-code briefing.
- `--timeout DURATION` (e.g. `10s`, `500ms`, `2m`) bounds each statement; a
  timed-out statement exits 7 (`code: "timeout"`). `--pretty` forces indented
  JSON when piped.
- Exit codes: 0 success, 1 runtime failure, 2 usage error, 5 conflict (write
  conflict or store locked), 6 rejected statement (syntax/semantic/type
  error), 7 query timeout (`--timeout`).
  With `--json`/`--jsonl` a failure also prints
  `{"error":{"code","exit_code","kind","message","retryable"}}` on stdout (a
  syntax error adds `column` and `source`); branch on `code`. When several
  statements stop on a failure the error adds `statement`, `statements` and
  `committed` (autocommit statements and committed `.begin`…`.commit`
  blocks count; the open transaction's slice and `.rollback`ed blocks do
  not), so you know which earlier statements already changed the store.
  `relate <command> --help` prints one command's help.
  In pipe mode the first failing statement stops the batch.

## Cypher

Reading:

```cypher
MATCH (n:Person {name: 'Alice'}) RETURN n;
MATCH (a)-[:KNOWS*1..3]->(b) RETURN a, b;              -- variable length
MATCH p = (a)-[:KNOWS]->(b) RETURN nodes(p), length(p); -- named path
OPTIONAL MATCH (p)-[:LIVES_IN]->(c)                    -- null on no match
```

Writing:

```cypher
CREATE (a:Person {name: 'Alice', age: 30})
MERGE (p:Person {name: $name})                          -- find-or-create
SET p.age = 31, p += {city: 'Berlin'}                   -- update / merge-props
REMOVE p.city                                           -- drop a property
MATCH (n:Legacy) DETACH DELETE n                        -- delete + rels
```

Composing: `WITH` (pipe, `GROUP BY`, `ORDER BY`, `SKIP`/`LIMIT`, `WHERE`),
`UNWIND`, `UNION [ALL]`, `FOREACH`, `LOAD CSV`, `CALL { ... }` subqueries,
`CALL (imports) { ... }` scope clause, `EXISTS`/`COUNT`/`COLLECT` subquery
expressions, `LET`, `FILTER`, `FINISH`, `NEXT` statement chains.

Schema:

```cypher
CREATE INDEX idx FOR (n:Person) ON (n.name);
CREATE VECTOR INDEX vidx FOR (n:Doc) ON (n.embedding) WITH [n.topic];
CREATE FULLTEXT INDEX ft FOR (n:Doc) ON EACH [n.title, n.body];
CREATE FULLTEXT INDEX ft_en FOR (n:Doc) ON EACH [n.title, n.body]
  OPTIONS {indexConfig: {`fulltext.analyzer`: 'english'}};  -- stems; default does not
CREATE CONSTRAINT c FOR (p:Person) REQUIRE p.id IS UNIQUE;
SHOW INDEXES; SHOW CONSTRAINTS; SHOW FUNCTIONS;
CALL db.schema.nodeTypeProperties(); CALL db.schema.relTypeProperties();
CALL db.schema.visualization();
CALL db.ontology.get();             -- needs RELATE_PREVIEW=ontology
DROP INDEX idx;
```

Full-text: the default analyzer (`standard-no-stop-words`) does no stemming
(`deploy` misses `Deploying`); set `fulltext.analyzer` in
`OPTIONS {indexConfig: {...}}`. Only `english` (English stop words + Porter
stemming), `standard-folding` (Latin diacritic folding), and `cjk` (CJK
bigrams) differ from the default — `CALL db.index.fulltext.listAvailableAnalyzers()`
lists all 45 Neo4j names and descriptions for compatibility, but every other
name (e.g. `latvian`, `german`, `swedish`) falls back to the default with no
stemming or stop words (`SHOW INDEXES` shows the configured name). Query
strings: bare terms are OR, `"a b"` is a phrase, `a AND b` / `NOT a`
(uppercase), `+term` / `-term` / `!term` modifiers, `(a OR b)^B` grouping and
`field:(a OR b)` field groups, `field:term`, `term*`, `term~`, `term^B`; ranges
(`[a TO b]`), regex (`/re/`), and phrase slop (`"a b"~N`) are refused with a
syntax error (escape or quote them). Full grammar:
`docs/reference/cypher-syntax.md`. There is no snippet/highlight output yet.

Extensions beyond openCypher: label expressions (`n:A|B&!C`), quantified
path patterns and selectors (`SHORTEST 1`, `ANY`, `TRAIL`), `SEARCH`
(vector + fulltext indexes), `vector()`/UUID types, string interpolation
(`s'Hello {name}'`), map comprehensions (`{i IN list | k: v}`), explicit
`GROUP BY`, the `CYPHER 25` preamble (an accepted no-op — the only
supported Cypher version; every other integer fails, ADR-0584). Parameters
are `$name` (passed with `--param` or from Python dict keys). Every referenced
parameter must be supplied: a missing one fails the statement with
`ParameterMissing: Expected parameter(s): <names>`, never binds `null`.

## Python

```python
import relate

db = relate.connect("./mydata")      # or ":memory:" / "./task.rl"
db.execute("CREATE (p:Person {name: $name})", {"name": "Alice"})
for row in db.execute("MATCH (p:Person) RETURN p.name"):
    print(row["p.name"])

db.autocommit = False                # transactions are DB-API, not BEGIN/COMMIT statements
try:
    db.execute("MATCH (n:Legacy) DELETE n")
    db.commit()
except Exception:
    db.rollback()
db.close()
```

Untrusted stored queries (ADR-0887): `db.execute(q, params, read_only=True)` refuses a write for one statement, `db.begin(read_only=True)` for a transaction; a refused write raises `OperationalError` (`AccessMode`) and writes nothing. Pair with `db.statement_timeout`.

Stop a running statement from another thread with `db.cancel()` (ADR-0906): it raises `OperationalError` (`query cancelled`) in the running thread; between statements it does nothing, so repeat until the statement returns.

Parameters (ADR-0219): `uuid.UUID` crosses as its canonical string;
`bytes`/`bytearray` as a list of byte values 0–255; tuples as lists; dicts
are always maps — a `{"srid": …, "x": …, "y": …}` dict is NOT turned into a
point, use `relate.Point(srid, x, y)` or `point($coords)`; returned maps
keep key order. Non-dict params or non-string keys raise
`relate.ProgrammingError`.

Rows are driver-style `Record` dicts: `row["p.name"]`, `row.p_name`-style
attribute access for valid identifiers, plus `.data()`, `.keys()`, and
`.get()`. The DB-API cursor also offers Neo4j-driver conveniences —
`cursor.single()` (exactly one row or `ResultNotSingleError`), `peek()`,
`fetch(n)`, `to_df()` for a pandas DataFrame (optional
`relate-db[pandas]` extra), and `to_arrow()` for a `pyarrow.Table`
(optional `relate-db[arrow]` extra — `.to_pandas()` and
`pl.from_arrow()` both work). `cursor.consume()` returns a
`ResultSummary` (counters, resolved namespace, query type,
`bookmark`, engine-reported `elapsed_ms`). Errors carry the engine's
`neo4j_code`, `gql_status`, `stage` and `retryable` (plus `line`,
`column` and `offset` when the engine rejected the statement at a source
position); durations arrive as
`relate.Duration`, vectors as `relate.Vector`, and `element_id` is
Cypher's `elementId()` — see [client-python](references/client-python.md). `cursor.description` type codes come from
the engine-reported column types (ADR-0224): `STRING`/`BINARY` map to
themselves, `INTEGER`/`FLOAT`/`BOOLEAN` fold into `NUMBER`,
`DATETIME`/`DATE`/`TIME` fold into `DATETIME`, and graph, spatial, list,
map and duration columns — plus `ANY` (empty or `Null` first row) — report
`None`. `cursor.graph()` returns the result's
graph entities (nodes, relationships, paths — nested values walked),
de-duplicated by id, as a `ResultGraph`.

Native `Database` API adds `execute_arrow()` for zero-copy Arrow IPC into
Pandas/Polars. One writer process per database; `":memory:"` is ephemeral.
For interactive graphs in Jupyter, the optional `relate.viz` helper
builds a `neo4j-viz` `VisualizationGraph` from a query result's graph
elements (nodes, relationships, paths) — `render_widget()` in Jupyter
(`pip install neo4j-viz`; see
docs/api/python/spec.md#visualization-relateviz-optional).

## Agent rules (always follow)

1. Run `relate --version` first and trust it over remembered behavior.
2. Use `:memory:` only for disposable work — it vanishes on exit.
3. Prefer a **new `.rl` database per experimental task**
   (`relate -d ./task-<slug>.rl`); copy an existing one instead of
   experimenting in place.
4. Load the ontology before generating Cypher from a natural-language
   request — `CALL db.ontology.get()` returns the stored ontology document
   as YAML (labels, relationship types, property names with types); `null`
   means none is set. Over MCP, call `get_ontology` and prefer any exposed
   ontology tools (`--tools list`, or `search_tools` + `run_read_tool` /
   `run_write_tool` under `--tools search`; see
   [operations](references/operations.md)). **Preview caveat:** `db.ontology.*`
   and MCP `get_ontology` require the `ontology` preview opt-in
   (`--preview ontology`, `RELATE_PREVIEW=ontology`, or `version: 1` +
   `preview: [ontology]` in `relate.yaml`; `version` defaults to `1` when
   omitted, ADR-1079); MCP ontology tool exposure (`--tools list|search`) gates
   behind the separate `ontology-tools` preview opt-in
   (`--preview ontology-tools`, `RELATE_PREVIEW=ontology-tools`, or
   `version: 1` + `preview: [ontology-tools]` in `relate.yaml`) so tool exposure remains
   opt-in independently. Without `ontology`, `db.ontology.*` fails with
   `preview feature 'ontology' is not enabled` and MCP hides `get_ontology`;
   without `ontology-tools`, MCP hides ontology catalog and discovery tools
   and explicit `--tools list|search` fails closed at startup. Steer labels, relationship
   types, and property names from the document; if it returns `null`, errors,
   or you cannot set the opt-in, fall back to schema discovery —
   `SHOW INDEXES`, `SHOW CONSTRAINTS`,
   `CALL db.schema.nodeTypeProperties()`, `MATCH (n) UNWIND labels(n) AS l
   RETURN DISTINCT l` (see [operations](references/operations.md)).
5. Use `$parameters` for all values, never string-interpolated literals.
6. For machine parsing, remember piped or redirected stdout defaults to
   `toon` when agent mode is in effect (ADR-0407's ladder — a harness like
   yours is likely detected; ADR-0426): one `rows[N]{cols}:` header plus one
   line per row. `--mode jsonl` gives one JSON object per line for
   line-based parsing, `--json` (`-json`) a JSON array, and `--mode table`
   the human-readable table.
7. Snapshot (`.checkpoint`) before large destructive operations, and wrap
   them in `.begin` … `.commit`/`.rollback` so they are undoable.
8. Limit returned rows (`LIMIT`, or a `SKIP`/`LIMIT` window) — never dump a
   graph unbounded.
9. Retry only classified write conflicts; anything else fails loudly (see
   [agent-safety](references/agent-safety.md)).
10. Never expose unauthenticated Bolt beyond loopback — bind the Bolt
    surface (`relate serve --bolt PORT`, ADR-0368) to `127.0.0.1`
    unless an authenticating proxy is in front of it.

## Tips & gotchas

- **Vector similarity scores are rebounded** — `vector.similarity.cosine`
  returns a value in `[0, 1]` (1.0 = identical direction, 0.5 = orthogonal);
  not the raw cosine.
- **One writer at a time** — single-process engine; use the Bolt server for
  multi-client access, or `relate serve --read-only[=snapshot|live]` to serve
  a store beside the process writing it (ADR-0306).
- **A pipe hides failure** — `relate query ... | head` exits with `head`'s
  status, and `tail` can cut the error itself. Prefer `--max-rows`, `LIMIT`
  and `SKIP` over piping; if you must pipe, `set -o pipefail`, and judge
  success by the exit code or the JSON `error` envelope, never the last
  lines. A capped result still exits `0`: read `rowCap` (or the stderr
  warning) before treating rows as complete.
- **Destructive DDL is silent** — `DROP INDEX`/`DROP CONSTRAINT` print
  nothing on success; list first.
