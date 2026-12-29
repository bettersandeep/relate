# Operations: storage forms, safety, schema, and APIs

## Storage forms

| Form | Open as | Notes |
|------|---------|-------|
| Directory | `relate --database ./mydata` | WAL + snapshot (Parquet by default in builds with that codec, else JSON; `--help` lists what is compiled in). `--snapshot-format` on an **empty** directory or unbootstrapped markdown vault (values as `--help` lists); never mix codecs in one database. Parquet checkpoints are wide-column parts (ADR-0553). Unbootstrapped markdown vaults open directly into memory with zero disk mutations under `--read-only`, `--load`, `clone`, and `serve --read-only` — auto-detected from `.md` files or committed ontology (`ontology.yaml`/`ontology.json`/`relate.yaml`), or on any existing directory with `--snapshot-format markdown`; `--read-only=live` is refused without a WAL (ADR-0807). A folder store's `relate.yaml` `folder.exclude` list (alias `markdown.exclude`) keeps paths out of the walk; editing `relate.yaml` or the committed ontology while uncheckpointed writes are pending refuses the next open, and two identical parallel relationships refuse the checkpoint (`folder codec 'markdown': unsupported: …`, ADR-0877). |
| Markdown vault | `relate --database ./notes --snapshot-format markdown` | A folder of `<Label>/<name>.md` notes (YAML frontmatter, `[[wikilinks]]` as relationships) is the store; a hidden `.relate/` sidecar holds the WAL and manifest, and `index.md`/`log.md` views are regenerated. A writable open needs the flag (a plain folder never auto-detects); `--read-only`/`--load` auto-detect. `--markdown-body-properties` (or `RELATE_MARKDOWN_BODY_PROPERTIES`) picks which properties render as the note body. Guide: `docs/guides/obsidian-vault.md`; example: `relate/relate-storage/tests/fixtures/odyssey-vault/`. |
| Single file | `relate --database ./mydata.rl` | `.rl` bundle: WAL + snapshot inside one host file (ADR-0074). Same semantics as the directory form — copy the one file to back it up. |
| Ephemeral | `relate` | Gone when the process exits. Default when no path is given. |

A `.db` file is **not** a Relate database; legacy `graph.json` data is
imported by copying it to `<dir>/graph.json` before opening.

## Backup and snapshot safety

- Durability model: `full` (default) barriers the WAL before acknowledgement;
  `everysecond` barriers in the background; `snapshot` relies on completed
  checkpoints. A checkpoint rewrites the snapshot (Parquet shards or
  `graph.json`). Force one on demand with the `.checkpoint` dot command, or,
  over a served surface (HTTP, Bolt, MCP), the standalone statement
  `CALL db.checkpoint()` (yields `success, message`; ADR-0839).
  A checkpoint also collects superseded versions of updated data, so in a
  long update workload run one between phases to keep memory near the live
  graph size.
- Directory backup: `relate clone ./db ./db-clone`. The source stays
  read-only, including beside a writer, and the clone is a new directory at
  the LSN visible on open. It does not follow later commits. Refused for
  `:memory:`. `clone` copies Relate stores only: a Neo4j `.dump` is refused
  with a named error — restore it into a temporary Neo4j and `relate pull` it
  (see the pull reference).
- Directory ↔ bundle moves: `relate clone ./db ./backup.rl` exports a
  directory to a single-file bundle; `relate clone ./backup.rl
  ./restored` imports a bundle into a fresh directory (ADR-0282). Each
  side's format is inferred from the `.rl` suffix. The source opens
  read-only (a writer-held `.rl` fails locked), the destination must not
  exist, and the codec is preserved in every direction unless
  `--to-snapshot-format json|parquet` transcodes the destination checkpoint
  (ADR-0163) — e.g. `relate clone --to-snapshot-format parquet ./db
  ./backup.rl` for a compact bundle from a JSON working directory.
- `.rl` backup: run `.checkpoint` (or one-shot `relate -d ./db.rl ".checkpoint"`),
  wait for it to finish, then copy the file. A bundle cannot be read beside
  its writer. Never copy mid-write: the WAL plus snapshot are one unit.
- Restoring = copy the backup back and open it. Treat the WAL as part of the
  backup set — do not copy a snapshot without its WAL.

## Concurrency and write conflicts

- One writer process per database at a time. Relate is a single-process
  embedded engine: there is no multi-writer coordination between processes
  opening the same directory/`.rl` file.
- If a second process must access the same data, serve the Bolt surface
  (`relate serve --bolt PORT --database PATH`, ADR-0368) and connect
  clients to it — it serializes access.
- Served statements run under a 30 s budget by default
  (`--query-timeout-secs N`, `0` disables; `--query-timeout-max-secs N`
  caps every request, ADR-0692). Long loads or computes pass a larger
  per-request value (Bolt `tx_timeout`, HTTP `maxExecutionTime`) — or run
  embedded, where no default applies.
- To serve a store while another process writes it, run
  `relate serve --read-only` (or `--read-only=live` to keep showing the
  writer's commits) on the same directory (ADR-0306): the serve takes no writer lease,
  so the writer keeps writing, and every write through the served surfaces
  fails.
- Inside one process, use transactions (`.begin` / `.commit` /
  `.rollback`) to make a group of writes atomic; `.rollback` discards them.

## Large writes in one go: the two memory knobs

A bulk load can hit two different memory bounds, and they are set by two
independent knobs — size both when you want one big commit:

- **How large each commit may be** — the per-commit WAL record cap
  (ADR-0650). Default **256 MiB**. One commit whose serialized record
  crosses it is refused with the message that names the remedy:

  ```sh
  RELATE_WAL_PAYLOAD_LIMIT=512mb relate --database ./mydata
  ```

  The alternative to raising it is the statement-level form the refusal
  names: `LOAD CSV … CALL (r) { … } IN TRANSACTIONS OF n ROWS`, which
  commits every n rows as its own record — usually the better choice for
  very large loads.
- **How many large commits may run at once** — the concurrent
  logical-workspace pool (ADR-0452). Off by default; a big single commit
  needs headroom in it once enabled:

  ```sh
  RELATE_CONCURRENT_LOGICAL_WORKSPACE_LIMIT=2g relate --database ./mydata
  ```

Both read the same `SIZE` grammar (bytes, or `mb`/`mib`/`gb`/`gib`); a
zero or unparseable value fails the open naming the variable, never a
silent default. Embedded callers set the same knobs as
`OpenOptions::wal_payload_limit` and
`OpenOptions::concurrent_logical_workspace_limit`.

## Opening a large store: the load thread count

Opening a checkpointed store decodes the snapshot and rebuilds the
adjacency structures on a shared pool of load threads, and the temporary
memory of that load scales with the thread count. `RELATE_LOAD_THREADS`
caps the threads (default: the machine's available parallelism):

```sh
RELATE_LOAD_THREADS=2 relate --database ./mydata
```

A zero, non-integer, or non-UTF-8 value fails the open naming the variable,
before the store is leased; a still-set pre-rename spelling of the variable
fails the open naming `RELATE_LOAD_THREADS` (ADR-0517, ADR-0664). Embedded callers set
`OpenOptions::load_threads` and read what the open actually used from
`Database::open_peak_transient_bytes()` — the peak temporary bytes of the
latest load (`0` for an empty `:memory:` store; a follower's gap reload
refreshes it). It is a measurement, not a limit.

## Memo budget (advanced)

The executor memoises repeated pure checks within one statement under a shared
budget, default **16 MiB** (ADR-0657). Lower it on a tight host, or set `0` for a
no-memo control run; results never change, only speed and memory:

```sh
RELATE_EXPRESSION_MEMO_BUDGET=4 relate --database ./mydata
```

A plain whole-MiB integer; a negative or unparsable value fails the open naming
the variable. Embedded callers set `OpenOptions::expression_memo_budget`. No CLI
flag.

## Ontology as a query-steering source

Before generating Cypher from a natural-language request, load the ontology
first: `relate query --preview ontology "CALL db.ontology.get()"
--database ./mydata` (or `RELATE_PREVIEW=ontology` ahead of the run, or a
`relate.yaml` with `version: 1` and `preview: [ontology]` committed at the
store's root — ADR-0719; `version` defaults to `1` when omitted, ADR-1079;
the three sources are additive. For a `.rl` bundle, put that
`relate.yaml` next to the `.rl` file: the next writable open stores it
in the bundle and renames it `relate.loaded.yaml`; an empty one clears
the bundle's contract). The four `db.ontology.*`
procedures are gated
(ADR-0378): without the `ontology` opt-in every call fails with
`semantic error: SemanticError: preview feature 'ontology' is not enabled:
set RELATE_PREVIEW=ontology`, and `SHOW PROCEDURES` does not list them.
With the opt-in, `CALL db.ontology.get()` returns the stored ontology
document as YAML (labels, relationship types, property names with types);
`get('json')` returns it as JSON. Steer the generated Cypher's labels,
relationship types, and property names from it. The procedures' contracts
are revised (ADR-0667); the accepted document
is the published Ontology Graph Spec shape, accepted from any
released version's canonical URI and re-stamped to the latest at `set`
(ADR-0744), and `null` from `get`
means none is set — a document exists only after `CALL
db.ontology.set($ontology)` stored one. The document engine is the
published spec library (ADR-0744 §4): a refused document's validation
messages are the library's own texts. Under the same opt-in,
`CALL dbms.listCapabilities() YIELD name, value WHERE name =
'ontology.supported_version' RETURN value` answers the highest spec
version the engine accepts (today `2.0.0`, as
`{"value":"2.0.0"}`, ADR-0741) — the
same pin `set` validates against, so check it before writing a document
against a newer spec.
The procedures act on the session database and only `neo4j` holds the
ontology, so stay on the default session. If `get` returns `null`, the call
errors, or you cannot set the opt-in, fall back to the schema discovery
recipes below. The full surface (`set`, `get`, `drop`, `apply`) is in
`docs/reference/ontology-procedures.md`.

### Defining and serving ontology tools over MCP (preview)

> **Preview opt-in required:** MCP `get_ontology` gates behind the `ontology`
> preview feature (alongside `db.ontology.*`), while MCP ontology tool
> exposure (`--tools list|search`) gates behind the separate `ontology-tools`
> preview feature (`--preview ontology-tools`, `RELATE_PREVIEW=ontology-tools`,
> or `version: 1` + `preview: [ontology-tools]` in `relate.yaml`, ADR-0912;
> `version` defaults to `1` when omitted, ADR-1079) so tool exposure
> stays opt-in independently. Without `ontology-tools`, MCP hides all catalog
> and discovery tools and passing `--tools list` or `--tools search` fails
> closed at startup.

Define parameterized `CANONICAL_READ_QUERY` (or `CANONICAL_WRITE_QUERY`)
tools in an Ontology Graph Spec **2.0.0** document (committed as
`ontology.yaml` in a markdown/folder vault or stored via
`CALL db.ontology.set($doc)`). Tools can live at three scopes:

- **Model** (`extensions.tools.<tool_id>`) → MCP name `<tool_id>`
- **Node** (`nodes.<node_id>.extensions.tools.<tool_id>`) → MCP name `<node_id>__<tool_id>` (description prefixed `[Node: <node_id>]`)
- **Relationship** (`relationships.<rel_id>.extensions.tools.<tool_id>`) → MCP name `<rel_id>__<tool_id>` (description prefixed `[Relationship: <rel_id>]`)

```yaml
schema: https://neo4j.com/docs/ontology-graph-spec/2.0.0/schema.json
id: my-vault-schema
version: "1"
extensions:
  tools:
    search_notes:
      type: CANONICAL_READ_QUERY
      name: Search notes by title
      description: Fulltext search notes by title.
      query: |
        CALL db.index.fulltext.queryNodes('note_title', $query) YIELD node, score
        RETURN node.name AS name, score ORDER BY score DESC LIMIT $limit
      parameters:
        query: { type: STRING, description: Search terms }
        limit: { type: INTEGER, description: Max rows }
nodes:
  Note:
    label: Note
    properties:
      name: { type: STRING, key: true }
      tags: { type: LIST<STRING> }
    extensions:
      tools:
        by_tag:
          type: CANONICAL_READ_QUERY
          name: Find notes by tag
          description: List notes carrying a tag.
          query: MATCH (n:Note) WHERE $tag IN n.tags RETURN n.name AS name ORDER BY n.name
          parameters:
            tag: { type: STRING, description: Tag name }
```

Names are sanitized to `[A-Za-z0-9_-]` (max 64 chars); built-in MCP tool
names (`read_cypher`, `write_cypher`, `get_schema`, `get_info`, `get_ontology`,
`search_tools`, `run_read_tool`, `run_write_tool`, `submit_feedback`) are
reserved and rejected at `db.ontology.set`. Parameter types (`STRING`, `INTEGER`,
`FLOAT`, `BOOLEAN`, and `LIST<…>`) are validated strictly against the
generated closed JSON Schema (`additionalProperties: false`).

Serve the store over MCP (`stdio` or streamable HTTP port) with `--preview
ontology-tools` (add `ontology` as well if you also want `get_ontology` and
`db.ontology.*`) and pick the `--tools` mode:

```bash
# Default (--tools list): project every ontology tool directly into tools/list
relate serve -d ./mydata --read-only --preview ontology-tools --mcp stdio

# Both get_ontology and progressive discovery (--tools search): expose
# search_tools + run_read_tool (and run_write_tool when writable)
relate serve -d ./mydata --read-only --preview ontology,ontology-tools --mcp stdio --tools search

# Built-ins only (--tools off): expose get_ontology (with ontology preview),
# hide catalog & meta-tools
relate serve -d ./mydata --read-only --preview ontology --mcp 8000 --tools off
```

- Under `--tools search`, call `search_tools` (`query`, optional `scope`:
  `model|node|relationship`, optional `type`, optional `limit`) to retrieve
  matching tool names and full `inputSchema`s, then execute with
  `run_read_tool` (`{name, arguments, max_rows?, timeout_seconds?}`) or
  `run_write_tool`.
- Under `--read-only`, `CANONICAL_WRITE_QUERY` tools and `run_write_tool`
  are hidden and refused; `CANONICAL_READ_QUERY` tools are always
  runtime-gated against mutations.
- On stdio with `--tools list`, the server advertises
  `capabilities.tools.listChanged: true` and emits
  `notifications/tools/list_changed` after any committed `db.ontology.set`
  or `db.ontology.drop` (HTTP reads the live catalog statelessly per
  request and sets `listChanged: false`).

### Running ontology tools from the CLI (preview)

The CLI exposes the same `OntologyToolCatalog` directly via `relate tool`
under the same `ontology-tools` preview opt-in (ADR-1077) — no server needed:

```bash
# List tools (hiding CANONICAL_WRITE_QUERY under --read-only)
relate tool list -d ./mydata --read-only --preview ontology-tools --json

# Lexical search over names, titles, descriptions, aliases, and parameters
relate tool search "tag" -d ./mydata --read-only --preview ontology-tools --limit 5

# Run a tool with --param and/or --args JSON (or --args - for stdin)
relate tool run Note__by_tag -d ./mydata --read-only --preview ontology-tools \
  --param tag=security --max-rows 50 --timeout 10s
```

- `--read-only[=snapshot|live]` (and ephemeral `--load`) hides
  `CANONICAL_WRITE_QUERY` tools in `list`/`search` and refuses them in `run`
  (exit `6`).
- `run` validates arguments strictly against the tool's closed JSON Schema,
  enforces plan-time read/write gating (preventing a `CANONICAL_READ_QUERY`
  from mutating even on a writable store), and honors `--json`, `--toon`,
  `--mode`, `--max-rows`, and `--timeout`.
- When a folder/markdown vault commits `relate.yaml` with
  `preview: [ontology-tools]` beside `ontology.yaml`, `--preview` can be
  omitted and `--read-only` opens the vault with zero disk mutations.

## Schema discovery recipes

```cypher
SHOW INDEXES;             -- name, type, entityType, labelsOrTypes, properties
SHOW INDEXES YIELD name, readCount, lastRead WHERE readCount = 0;  -- RANGE/TEXT/POINT/FULLTEXT indexes no lookup has used since the store opened
SHOW CONSTRAINTS;         -- property/type constraints incl. owning index
SHOW FUNCTIONS;           -- every built-in the binder accepts
CALL db.schema.nodeTypeProperties();  -- inferred node property types + mandatory
CALL db.schema.relTypeProperties();   -- inferred rel property types + mandatory
CALL db.schema.visualization();       -- virtual schema graph (nodes per label, rels per triple)
CALL db.stats.retrieve('GRAPH COUNTS');  -- data.nodes/data.relationships: exact live counts (a bare {count} total entry, then one entry per label/type) in one call
                                          -- data.keyStatistics: distinct counts, min/max, heavy values of the keys the engine has measured (built lazily; a read never builds)
-- labels and relationship types in the data:
MATCH (n) UNWIND labels(n) AS l RETURN DISTINCT l ORDER BY l;
MATCH ()-[r]->() RETURN DISTINCT type(r) AS relType ORDER BY relType;
-- property keys of a label:
MATCH (n:Person) UNWIND keys(n) AS k RETURN DISTINCT k ORDER BY k;
```

## Python and embedding APIs

The same engine embeds directly — no subprocess, no server:

```python
import relate

db = relate.connect("./mydata")          # or ":memory:"
db.execute("CREATE (p:Person {name: $name})", {"name": "Alice"})
for row in db.execute("MATCH (p:Person) RETURN p.name"):
    print(row["p.name"])
db.close()
```

Rust uses `relate::Database::open(...)`, and other languages wrap the C
ABI (`relate.h`). See the docs: Python library, Rust API, and C API
reference pages.
