# WASM package — spec

Package: `relate-wasm` (`surfaces/relate-wasm`), published as
`@relate/relate-wasm` on npm (ADR-0278), built by a
`cargo build --profile release-wasm` + `wasm-bindgen --target web` +
`wasm-opt -Oz` pipeline (ADR-0084 reinstates the surface, ADR-0100
defines the size-tuned build). Reinstatement of the browser surface
first defined in ADR-0051.

## Install

```sh
npm install @relate/relate-wasm
```

```js
import init, { RelateDb } from "@relate/relate-wasm";

await init();

const db = new RelateDb();
const result = JSON.parse(db.execute("RETURN 1 AS n", null));
// JSON.parse rounds integers past 2^53 - 1: use parseEnvelope (below) when a
// result can hold ids, counters or other large INTEGERs.
// result.columns: ["n"]
// result.columnTypes: ["INTEGER"]
// result.rows: [{ n: 1 }]
// result.stats: { nodes_created: 0, ... }
// result.plan: null                     // the relate.plan/v1 document (ADR-0381)
// result.notifications: []              // always present; plan-time list on EXPLAIN/PROFILE
// result.elapsed_ms: number
// result.error: null
```

The published package is the `pkg/` bundle the Build section below
produces; building from source is only needed for development.

Constraints (ADR-0085, ADR-0145):

- **`:memory:` by default.** `new RelateDb()` opens an in-memory
  database. Filesystem paths and IndexedDB are not accepted.
  `opfs://<name>` is the durable browser store (ADR-0145): a dedicated
  worker only, via `FileSystemSyncAccessHandle`. `Database::open` on
  the engine still rejects that scheme.
- **`.rl` bundle bytes open without a pool.** `RelateDb.openBundle(bytes)`
  (ADR-0835, ADR-0836) loads a fetched bundle's bytes as an ephemeral
  read-only view; `await RelateDb.cloneBundle(bytes, "opfs://name")`
  materializes them into a writable OPFS store. The host owns the
  `fetch()` — the engine has no network stack. `RelateDb.cloneBundleToMemory(bytes)`
  (ADR-0952) is the synchronous, worker-free sibling: a writable
  **in-memory** store seeded from the bytes, with the bundle's constraints
  and indexes live. `exportBundle()` (ADR-0935) is the reverse: the
  handle's store as the same container's bytes.
- **Browser-openable bundles carry a JSON or Markdown checkpoint.** The
  wasm32 build has no Parquet codec (ADR-0085, ADR-0105): both the
  in-memory database and an OPFS store use `SnapshotCodecKind::Json`, a
  Markdown vault's bundle opens too (the built-in codec, ADR-0877), and
  a bundle whose checkpoint is Parquet refuses on `openBundle`,
  `cloneBundle` and `cloneBundleToMemory` with the exact error
  `storage error: parquet snapshot codec is not compiled into this
  build (the browser (wasm32) build reads JSON or Markdown checkpoints
  only — republish the bundle with `relate clone
  --to-snapshot-format json SOURCE DEST.rl`)`. A Parquet source is
  republished with `relate clone --to-snapshot-format json`; a store
  already on the JSON codec exports a browser-openable image directly,
  because `exportBundle` keeps the handle's codec (ADR-0935). A bundle
  with no checkpoint yet opens too. Check a bundle's codec first with
  `relate info BUNDLE.rl` (the `snapshot` line names it).
- **Single-threaded.** No background checkpoint timer. `:memory:` calls
  may run on the page thread. OPFS calls run in a dedicated worker.

## Query input limits (ADR-0257)

Every statement passed to `execute`, `executeScript` (each statement) and `classify` is subject to two hard input limits, enforced in the engine's parser before planning or execution:

<!-- limits:begin -->
- **[`query-text-bytes`](../../reference/limits.md#query-text-bytes): 4 MiB (4 194 304 bytes).** Largest query text the parser reads, checked before lexing. The count is exact: 4 194 304 bytes are accepted, 4 194 305 bytes are refused.
- **[`nesting-depth`](../../reference/limits.md#nesting-depth): 500 levels.** Deepest expression or statement nesting the parser and the front accept.
<!-- limits:end -->

The enclosing clause occupies levels of the nesting limit, so the deepest nesting that is accepted depends on the construct and on the clauses around it (at the default, between 497 and 501 levels of the construct itself, for example 499 nested parentheses in `RETURN`), and one level more is refused. The front-end lowering boundary enforces the same limit again.

**On the wasm build the nesting cap is a joint host-stack budget (ADR-0982).** The browser build has no worker thread, so a nested statement recurses on the host's call stack (about 984 KB in V8), and a level of a statement body costs several times a level of an expression. The budget is calibrated for a host stack of 480 KB, the smallest this surface documents (half of V8's default, which also covers a worker or an embedder that runs the module deeper in its own stack); the shipped bundle is checked at 440 KB (a 40 KB margin) by `host-stack.test.mjs`, so a host with a smaller stack is outside the contract. Instead of overflowing, the parser charges each nesting level a weight in half-kilobyte units against one budget of 960 units (half of the measured host stack), and refuses the statement once the total would pass it. The weights are 5 per expression level (parenthesis, function argument, `CASE`, map and list literal, `NOT` and unary-minus chain, label `!` and parentheses, `LIST<…>`, and similar), 13 per statement-body level (`CALL { }`, `EXISTS { }`, `COUNT { }`, `COLLECT { }`, `WHEN … THEN { }`, `FOREACH` and braced single-query bodies, `DEFINE PROCEDURE` bodies), plus 1 for the right operand of `IN` and of the string predicates and 3 for a pattern comprehension. A pure nest is therefore accepted to about 188 levels for the expression constructs (188 parentheses, function calls, `CASE`, maps, lists, `NOT` and minus chains; 187 list comprehensions, `reduce` and quantifiers; 189 label `!` chains, label and subpath parentheses; 187 `LIST<…>`; 186 `COMBINE` sources), 157 `IN` or string-predicate right operands, 117 pattern comprehensions, 94 subscript indexes, 93 list-comprehension predicates, 72 body levels (`CALL`, `WHEN`, `FOREACH`, braced query, `DEFINE PROCEDURE`; and 72 pattern-comprehension predicates) and 52 `EXISTS`, `COUNT` or `COLLECT` levels (each also pays its own expression level); a mix is limited by the sum. The clause around a nest occupies a few levels, so the exact figure moves by one or two with the statement. Only constructs that cost almost no stack (flat label and type chains `:A:B:C`, `UNION` and `NEXT` stages, property chains) keep the 500 of the parser cap. Every construct that nests inside itself is listed in the parser's recursion inventory and its cap is pinned by a test; the shipped bundle runs every one at its cap without overflowing a 440 KB host stack. The refusal is the same `syntax error: …` envelope as the 500-level cap, with the text `maximum nesting depth exceeded: this statement's nesting spends the host stack budget of this build`. The envelope carries no separate code or kind field for either refusal: the engine's syntax error reaches the wire as text, so the budget refusal is told from the depth-500 one (`maximum nesting depth of 500 exceeded`) by that text, which is not a stable contract until the cap refusals are typed on the engine's error. Native, Python, C, Bolt and HTTP are unaffected and keep 500.

A refused statement is not a thrown exception: the call returns the wire envelope with `error` set to `syntax error: …` naming the exceeded limit (and, where the engine can locate it, `line`, `column` and `offset`); the handle stays usable.

## Statement deadline (ADR-0692, ADR-0815)

The browser build has no timer thread, so the engine's timer-driven
statement deadline (`Connection::set_statement_timeout`, the `--timeout` /
`tx_timeout` / `maxExecutionTime` family on the other surfaces) cannot fire
on its own. The package instead polls a clock: `setStatementTimeout(ms)`
bounds each following statement, and the executor checks the deadline as
it works. A statement past its budget ends with the `TimedOut` error and
the database stays usable, so a console's Stop control does not have to
terminate the worker. The check is cooperative: a statement ends at its
next poll, not mid-instruction.

### Cancel from outside the thread (ADR-0870)

A statement runs synchronously inside the worker, so a `postMessage` to
that worker is not delivered until the statement returns. The package takes
a host flag in shared memory instead:

```js
const flag = new Int32Array(new SharedArrayBuffer(4)); // post it to the worker
db.setCancelSignal(flag);                              // in the worker
// ...from any other thread, while a statement runs:
Atomics.store(flag, 0, 1);
// ...once execute has settled, in the worker:
Atomics.store(flag, 0, 0);
```

- `setCancelSignal(signal)` takes an `Int32Array` over a
  `SharedArrayBuffer` of at least one element; element `0` is the flag.
  `null` or `undefined` clears it. Any other value is refused with an error
  naming `SharedArrayBuffer`. The signal belongs to the handle and survives
  `reset`.
- Any non-zero value in the flag ends the running statement with the
  `query cancelled` error (distinct from `query timed out`); the database
  stays usable and an open explicit transaction fails as after any
  cancellation. With a statement timeout also armed, an external cancel
  keeps its own error.
- The flag is level-triggered and the engine only reads it, once every 256
  checks. The host clears it after `execute` has settled; a flag raised
  while no statement runs ends the next statement at its first check, and a
  flag raised after a statement's last check is not honored.
- A browser page can construct a `SharedArrayBuffer` only when it is
  cross-origin isolated (`Cross-Origin-Opener-Policy: same-origin` and
  `Cross-Origin-Embedder-Policy: require-corp`); Node, Deno and Bun need no
  headers. Without one, `setStatementTimeout` is the stop that needs no
  isolation. The `RelateDb` must live in a worker for a page to cancel it:
  a handle on the page thread blocks the page's own event loop while it
  executes.

## Build

```sh
# repo-root, ships-to-users pipeline (release):
make build-wasm
bash scripts/build-wasm.sh --mode release  # same thing

# size-bound hosts (playground, demos; ADR-0100 pipeline, wasm-opt -Oz):
bash scripts/build-wasm.sh --mode size

# `--mode dev` is an accepted spelling of `--mode release`
```

Both entry points call `scripts/build-wasm.sh`. In `--mode release`
(default) it runs `cargo build --release --target wasm32-unknown-unknown`
on `surfaces/relate-wasm`, then `wasm-bindgen --target web`, then
`wasm-opt -O2`, and writes the bundle to `surfaces/relate-wasm/pkg/`
(ADR-0888): about 15 MB raw, scans about twice as fast as the size build.
In `--mode size` it uses `--profile release-wasm` and `wasm-opt -Oz`
(about 9.5 MB raw), for hosts bound by transfer size. A host that serves the bundle
itself copies `relate.js`, `relate.d.ts`, `relate_bg.wasm`,
`relate_bg.wasm.d.ts`, every file in `js/` (`trap.js`, `trap.d.ts`,
`envelope.js`, `envelope.d.ts`, `opfs.js`, `opfs.d.ts` — the `.d.ts` files
keep the `@relate/relate-wasm/trap.js`, `/envelope.js` and `/opfs.js` subpath exports typed for
TypeScript consumers), and the `snippets/` directory the glue imports
into `pkg/`, plus the stamped `package.json`, the package README and the
library skill (`.agents/skills/relate/SKILL.md`, library-skills.io — `npx
library-skills` installs it for AI agents, version-synced with the
package; source `surfaces/relate-wasm/npm/.agents/skills/relate/SKILL.md`).
The npm manifest's `files` list, its `exports` map and the files the
build emits cannot drift: `cargo xtask check-boundaries` runs a
wasm-package guard (REL8-1234) that fails when a file the build emits
is missing from the template's `files` array, a `files` entry names no
file the build produces, or an `exports` subpath points at a file
outside `files`.

Local prerequisites (CI installs these automatically):

- `wasm-bindgen-cli` matching the crate version in `Cargo.lock`
  (currently 0.2.130): `cargo install wasm-bindgen-cli --version 0.2.130 --locked`
- `binaryen` 110 or newer (provides `wasm-opt`): `brew install binaryen`
  (macOS) or `bash scripts/install-binaryen.sh DIR` (Linux x86_64 and aarch64; unpacks
  the release CI pins into `DIR`, then add `DIR/bin` to `PATH`). Ubuntu
  24.04's apt package is binaryen 108, whose `wasm-opt` breaks the dev
  bundle's externref table (it fails at init with
  `WebAssembly.Table.grow(): failed to grow table by 4`), so the script
  refuses anything older than 110.

## JavaScript API

```js
import init, { RelateDb, renderResult } from "./relate.js";
import { isWasmTrap } from "./trap.js";
await init();

const db = new RelateDb();
const wireJson = db.execute("RETURN 1 AS n", null);
const result = JSON.parse(wireJson);
// result.columns: string[]
// result.columnTypes: string[]             // engine-stamped per-column type names (ADR-0224)
// result.rows: Array<Record<string, unknown>>   // e.g. [{ n: 1 }] — objects keyed by column, in the columns order (ADR-0634); read `columns` for the authoritative order
// result.stats: { nodes_created, ... }
// result.plan: Record<string, unknown> | null // ADR-0381; null on a plain run
// result.notifications: Array<Record<string, unknown>> // ADR-0363; [] on a plain run (a skipped schema DDL carries its note, ADR-0876)
// result.elapsed_ms: number                // engine-reported statement ms (ADR-0221)
// result.error: string | null              // null on success
// result.line / result.column / result.offset: number // ADR-0824; present only on a located error
// (classify's envelope adds result.queryType: "r" | "w" | "rw" | "s" and result.writeRouted: boolean — ADR-0773, ADR-0937)
```

`new RelateDb(readOnly?, preview?, options?)` — opens `:memory:` and takes one
`Connection`. `readOnly` true loads once and refuses writes (ADR-0136);
omitting it, or passing false, stays writable, so `new RelateDb()` is
unchanged. A read-only handle is a frozen snapshot: it loads once and does not see commits a writer makes afterwards, and this client has no live (follow) mode — only the Rust engine and the CLI do. A long-lived reader reopens for a fresh view, or queries a `relate serve --read-only=live` process, which tails the writer's WAL. `preview` is the typed preview opt-in (ADR-0719, ADR-0931) — a
comma-separated feature-name list, the same grammar as the CLI's
`--preview`; wasm has no process environment, so this parameter and the
store's own `relate.yaml` are the only preview sources a page has,
unioned once at the open. An unknown preview feature name logs a warning via
`console.warn` and is ignored while valid names still take effect. The opt-in survives
`reset()`. Throws a JS `Error` if the underlying open fails.

`options` (both entry points) is a plain object of the engine knobs that
are environment variables on other surfaces — a wasm host has no process
environment, so this object is the only source. Every key is optional and
keeps the meaning, range and validation of the matching `OpenOptions`
field; an unknown key, a wrong type, or a value the engine refuses
(e.g. `maxTraversalDepth: 0`) throws at the open. The object survives
`reset()`.

| Key | Environment equivalent | Meaning |
| --- | --- | --- |
| `maxTraversalDepth` | `RELATE_MAX_TRAVERSAL_DEPTH` | Largest explicit hop bound (`*1..N`) a general enumeration statement may ask for; 1–10000, default 500; trail-or-stricter shortest-path queries are exempt (ADR-0466, ADR-0843) |
| `expressionMemoryLimit` | `RELATE_EXPRESSION_MEMORY_LIMIT` | Per-allocation expression cap in bytes; 0 = no cap (ADR-0463) |
| `expressionMemoBudget` | `RELATE_EXPRESSION_MEMO_BUDGET` | Memo-table budget in MiB; 0 = off (ADR-0657) |
| `logicalGraphSizeLimit` | `RELATE_LOGICAL_GRAPH_SIZE_LIMIT` | Live graph + index cap in bytes; 0 = unlimited (ADR-0042) |
| `concurrentLogicalWorkspaceLimit` | `RELATE_CONCURRENT_LOGICAL_WORKSPACE_LIMIT` | Concurrent workspace pool in bytes (ADR-0452); on wasm32, also bounds per-statement live allocation delta (ADR-0975) |
| `safeMode` | — | Refuse agent-typical dangerous statement shapes (ADR-0477) |

```js
const db = new RelateDb(false, "ontology", { maxTraversalDepth: 1200 });
```

**Fixed footprint (ADR-1069).** A fresh instance's linear memory is about 10 MiB: an 8 MiB link
stack reservation plus the module's static data. Pages that open several instances pay it once per
instance, before any query runs. The nesting budget, the traversal-depth limit and the memory
backstop below do not depend on the reservation.

**Physical memory backstop and result memory (ADR-0950, ADR-0975).** WebAssembly linear memory
never shrinks (`memory.grow` is monotonic) and is capped at 4 GiB, so allocation failure aborts
the runtime with `WebAssembly.RuntimeError: unreachable`, permanently poisoning the instance.
To prevent unrecoverable traps, the `wasm32` build enforces a cooperative two-layer physical
memory backstop polled every 1,024 executor ticks:

1. **Per-statement live allocation delta ceiling:** When `concurrentLogicalWorkspaceLimit` is
   unset, unconfigured handles default to a **512 MiB** (`536_870_912` bytes) live-allocation delta
   ceiling, aborting with a typed `resource limit exceeded: wasm-default-memory-limit` error in the
   envelope's `error` field. The 512 MiB default counts live allocation delta since statement start
   (writes included), so a single large write/`CREATE` adding > 512 MiB of live data in one statement
   on an unconfigured handle is refused unless raised via `options.concurrentLogicalWorkspaceLimit`
   (e.g., `{ concurrentLogicalWorkspaceLimit: 1024 * 1024 * 1024 }`) or split into smaller statements.
   When `concurrentLogicalWorkspaceLimit` is set, that limit is enforced against real physical
   allocated bytes tracked by the `wasm32` counting allocator, aborting with
   `resource limit exceeded: concurrent-logical-workspace-limit`. In both cases, the database handle
   remains usable.
2. **Hard linear-memory ceiling:** Independent of logical limits or statement deltas, linear
   memory is checked against a hard backstop of **1.5 GiB** (`1_610_612_736` bytes), gated on growth
   during the statement (`current_linear > linear_limit && current_linear > baseline_linear`). If
   linear memory grows past 1.5 GiB—catching allocator slack, doubling, and fragmentation well before
   browser `memory.grow` limits trap—the statement aborts with
   `resource limit exceeded: wasm-linear-memory-limit` (`retryable: false`), keeping the handle intact.
   After a `wasm-linear-memory-limit` refusal, subsequent statements that reuse freed heap pages
   without growing linear memory further continue to succeed cleanly.
3. **Result memory:** The engine's retained rows and JSON wire text (`execute`/`executeScript`)
   remain charged to the logical workspace pool. For `executeScript`, the texts of all statements
   count together. Without `concurrentLogicalWorkspaceLimit`, the 512 MiB default physical delta
   and 1.5 GiB linear ceiling protect the instance from runaway memory growth while leaving the
   envelope's bytes and one-string hand-over unchanged.
4. **Parameters decode in one pass.** `paramsJson` is deserialized straight into the bound
   value, so a large list costs the text plus one value tree (about 32 bytes per element); it is
   no longer parsed into a second and third intermediate tree. A parameter whose decoded form
   exceeds the live-allocation ceiling above is refused with the same typed
   `resource limit exceeded: wasm-default-memory-limit` error and the handle stays usable (a
   10M-integer, 79 MB `paramsJson` is refused this way). The decode itself is not polled: text
   large enough to exhaust the 4 GiB address space before the first poll still aborts the
   instance, so keep `paramsJson` well under 1 GiB.

`await RelateDb.open(uri, readOnly?, preview?, options?)` — opens a durable OPFS
database
(ADR-0145). `readOnly` true loads once and refuses writes; omit it to stay
writable. `preview` is the typed preview opt-in (ADR-0719), as the
constructor's — a store opened from many pages resolves the same
surface when its OPFS root carries a `relate.yaml` declaring it. `uri`
is `opfs://<name>` with `<name>` one segment of 1–64
characters from `[A-Za-z0-9_-]`. The call must run in a dedicated
worker: on the page thread it throws an error that says OPFS needs a
dedicated worker. The worker prepares a catalog file and 64 slot files
under the origin's private directory (`relate/<name>/`) and then
opens them through `Database::open_vfs`. Each acknowledged commit uses
`Full` durability, so a reload replays the WAL even though terminating
the worker skips Rust destructors. A second agent that still holds the
catalog handle fails with `storage locked: opfs://<name>`. An exhausted
slot pool throws a storage error. Any other `uri` throws. The wasm surface
has no folder codec provider: a store whose `relate.yaml` names a folder
codec (`folder.codec`) other than the built-in `markdown`, or whose sidecar
records one, throws at the open naming the codec and the surface —
`folder codec 'lines' is not available: the wasm surface has no folder codec
provider and resolves the built-in codecs only`.

`RelateDb.openBundle(bytes: Uint8Array, preview?, options?)` — opens the
store a `.rl` bundle's bytes carry, as an ephemeral read-only view
(ADR-0835, ADR-0836): `bytes` are the exact contents of a `.rl`
single-file bundle — the host owns the `fetch()` that produced them —
parsed in memory with no OPFS pool, no lock, and no filesystem touch.
The snapshot loads and any in-bundle WAL past the checkpoint replays
exactly as a `.rl` path open does, and the bytes are released once the
load completes. The handle is read-only by construction: `execute` of a
writing statement is refused in the envelope and `reset()` throws, both
with the read-only refusal — there is no `readOnly` argument because the
open has no other mode. `preview` and `options` are the constructor's,
with the same grammar and validation. A wasm32 build decodes bundles
whose checkpoint is JSON or Markdown, or none yet; a Parquet-checkpoint
bundle — the native default codec — refuses with the exact message the
refusals table below carries, whose hint names the republish command a
page can act on. Malformed bytes throw a JS
`Error` carrying the engine's typed
storage refusal — never an empty database. It is
`Database::open_bundle_bytes`.

```js
const response = await fetch(new URL("./tracked.rl", import.meta.url));
const db = RelateDb.openBundle(new Uint8Array(await response.arrayBuffer()));
const found = JSON.parse(db.execute("MATCH (n:Tracked) RETURN count(n) AS c", null));
// found.rows: [{ c: 1 }]
```

`await RelateDb.cloneBundle(bytes: Uint8Array, uri: string, preview?, options?)` —
the durable grammar (ADR-0836): clones the bundle's bytes into a
writable OPFS store at `uri` (`opfs://<name>`, the same one-segment name
grammar as `open`) and returns its opened writable handle — the host
fetches the bundle once and gets a materialized store, with no second
prepare. The bytes are validated before anything is created, and the
destination pool must be empty: a name that already holds a store (or
any entry) refuses with `clone destination already exists` and is left
untouched — wipe the name first (`reset()` on a handle there) to
re-materialize. A failure after the publish started, or after the
clone's own open failed, empties the pool
back, so the name stays reusable. `preview` and `options` are the
constructor's and ride the returned handle, which is an OPFS handle for
every other method (`reset`, the Full-durability `commit`), opened in
the codec the clone published. The
bundle's checkpoint codec is kept (JSON and Markdown decode on wasm32;
a Parquet checkpoint refuses as above). Runs in a dedicated worker like
`open`. It is `Database::clone_from_bytes_into_vfs` over the prepared
pool.

```js
const response = await fetch("./graph.rl");
const db = await RelateDb.cloneBundle(
  new Uint8Array(await response.arrayBuffer()),
  "opfs://graph",
);
db.execute("CREATE (:Landed)", null); // the cloned store is writable
```

`RelateDb.cloneBundleToMemory(bytes: Uint8Array, preview?, options?)` —
the in-memory counterpart of `cloneBundle` (ADR-0952): clones the
bundle's bytes into a writable **in-memory** store and returns its
handle **synchronously** (not a promise): there is no OPFS pool to
prepare and no worker to cross, so it runs on the page thread. It is
`Database::clone_from_bytes_into_vfs` over a `MemoryVfs`. The bytes are
validated before anything is created and are only read: any number of
handles can be cloned from one buffer, each has its own state, a write
on one is invisible to the others, and the buffer is never written. The
bundle's constraints and indexes are live on the handle (a uniqueness
constraint the bundle carries refuses a duplicate), and the handle then
behaves as `new RelateDb()`: writes, `begin`/`commit`/`rollback`,
`setStatementTimeout`, `setCancelSignal`, per-call options and
`exportBundle` all work; `reset()` leaves an **empty** store (it does not
reload the bundle); nothing durable is created and `free()` releases
everything. `preview` and `options` are the constructor's. The input
rules are `openBundle`'s: a JSON or Markdown checkpoint (or none yet)
decodes, a Parquet checkpoint and bytes that are not a bundle refuse
with the same messages. The loaded graph counts toward
`logicalGraphSizeLimit`: the load is not refused, and a write that would
take the graph past the limit is refused with the typed `capacity
exceeded` error, as for a handle that built the same graph with
statements. Cost: a full writable open, so more than the read-only view
(a 2,074-node bundle: 14 ms against 9 ms for `openBundle` and 20 ms
seeded by batched statements, median on the release bundle under Node).

```js
const bytes = new Uint8Array(await (await fetch("./persona.rl")).arrayBuffer());
const mind = RelateDb.cloneBundleToMemory(bytes); // writable, in memory, no worker
mind.execute("MATCH (b:Belief {key: 'ice'}) SET b.conf = 0.9", null);
```

`exportBundle(): Uint8Array` — the reverse of `openBundle` (ADR-0935):
the handle's store as the exact bytes of a `.rl` single-file bundle, a
container the host can download, upload or write to a file. The cut is
the one `clone` takes, so the bytes are the same container
`relate clone … dest.rl` writes and any surface opens. Export reads
and never writes, so every handle exports: a `:memory:` store, a live
OPFS store, and the ephemeral read-only `openBundle` view. Commits
after the last checkpoint are in the image — the cut checkpoints the
live graph, not the last on-disk snapshot — and the image carries no
WAL tail, so the store it opens starts at the exported cut's next
commit. An open explicit transaction is excluded and does not refuse:
its writes stay staged, so the image is the last committed state. The
bytes carry the handle's own checkpoint codec, the one `clone` keeps
(ADR-0163) — a JSON store exports JSON, a Markdown vault exports
Markdown, and both are codecs this build decodes — so the exporting
build's `openBundle` reads what it exported. Throws a JS `Error`
carrying the engine's typed storage refusal when the store is poisoned
or unhealthy, when its committed `relate.yaml` does not read and parse
(ADR-0719), or when a markdown vault's recorded body-property
configuration does not read (ADR-0460); a handle parked by a failed
`reset()` throws the shared read-only refusal
(`database is read-only`) instead of an empty image that looks like the
caller's store. It is `Database::export_bundle`.

```js
const bytes = db.exportBundle();                  // Uint8Array
const reopened = RelateDb.openBundle(bytes);      // the same graph, read-only
```

### Bundle-bytes refusals

Open, clone and export throw a JS `Error` carrying the engine's typed
storage refusal (never an empty database, never a silent fallback). The
bytes-reading grammars, `openBundle`, `cloneBundle` and
`cloneBundleToMemory`, refuse on:

| Trigger | Exact message | Remedy |
| --- | --- | --- |
| The bundle's checkpoint is Parquet (the native default codec) | `storage error: parquet snapshot codec is not compiled into this build (the browser (wasm32) build reads JSON or Markdown checkpoints only — republish the bundle with \`relate clone --to-snapshot-format json SOURCE DEST.rl\`)` | Republish the bundle with `relate clone --to-snapshot-format json data.rl web.rl` |
| The bytes are not a `.rl` container | `storage error: not a Relate .rl bundle …` | Fetch the bundle file itself, not an HTML error page |
| The clone's `opfs://` name already holds a store | `storage error: clone destination already exists` | Wipe the name first (`reset()` on a handle there) |

`exportBundle` refuses on its own triggers — a poisoned or unhealthy
store, an unreadable committed `relate.yaml`, a handle parked by a failed
`reset()` (the shared read-only refusal) — named in its section above; a
store that exports cleanly yields bytes its own build's `openBundle`
reads back.

`execute(query: string, paramsJson: string | null, options?: { readOnly?: boolean }): string` — runs one
Cypher statement and returns the `relate_model::wire` JSON
envelope as a string (same envelope as every other Relate
surface); it is `relate::execute_wire`, the statement step of
`executeScript`. `paramsJson` is a JSON object string, or `null` or blank
for none, decoded as every binding decodes parameters
(`relate::params_from_json`): each
nested object, even one with a `__type` key, is an ordinary map; build
typed values in Cypher (`point($p)`, `date($d)`). Engine errors (parse,
planning, execution, invalid params) flow through `error` in the
envelope. A Rust **panic** on wasm32 traps the module (`panic = abort`
is the wasm target default), which JS observes as a
`WebAssembly.RuntimeError`; the instance is unusable after that and
must be replaced (a new worker, or a page reload). Test for it with
`isWasmTrap` below. The module then refuses every later call (ADR-0982):
`execute`, `classify` and `executeScript` return the error envelope, and every
other method, every constructor and the free function `renderResult` throws, with the text `engine poisoned: this
module stopped after a Rust panic (or a trap …) and cannot run again; reload
the module and reopen the database`. The refusal does not touch the dead
instance's state, so it holds on the handle that trapped, on every other
handle, and on a new `RelateDb`. The stable discriminator is the string
`"ENGINE_POISONED"`, never the text: a thrown refusal is an `Error` with an
own `code` property of that value, and an envelope refusal carries a top-level
`code` member beside `error` (additive; no other envelope has one). A call
made from host code that runs inside a call (a re-entrant call from a
callback) is refused the same way and latches the module dead, since a call
still on the stack is indistinguishable from one that never returned. Re-entry is reachable only by replacing a global the engine calls
mid-statement (`performance.now`, `Date.now`); no export takes a JS callback.
If a future export ever does, revisit the latch (a distinct `ENGINE_BUSY`
refusal that does not kill the module).

`options` (ADR-0816) is `undefined`, `null`, or an object with one key,
`readOnly` (boolean). `{ readOnly: true }` runs **this statement** under
the engine's read access mode (ADR-0742) on a writable handle: a statement
that would change the graph or the catalog (a data or schema clause, a
writing `CALL { … }` body, a writes-flagged built-in procedure — however
the statement was built, parameters included) is refused before any work
is done, as an `error` in the envelope (`AccessMode: Writing in read access
mode not allowed. Attempted write to neo4j`) with empty `stats` and no
rows, and the data is untouched. Reads run, a read-only `CALL { … }`
included. The handle's previous access mode is back afterwards whatever
the outcome. Inside an explicit transaction a refusal fails the
transaction like any statement error (`transaction failed; rollback
required`, ADR-0028): `rollback()` before the next statement. `readOnly: false` or absence leaves the handle as
it is; the option narrows a call and never widens a handle opened read-only.
The key set is closed: an unknown key or a wrong type is an `error`
envelope and the statement does not run. It is `relate::execute_wire_with_options`.
Scope is `execute`; `executeScript` and `classify` take no options.

`query` and `paramsJson` must be well-formed UTF-16. The boundary's
string encoding (a `TextEncoder` inside wasm-bindgen's glue) silently
replaces a lone — unpaired — surrogate with U+FFFD, so the strings are
checked before that substitution, where the true code units are still
visible, and refused instead: `query must be well-formed UTF-16: it
contains a lone surrogate, which would be silently replaced with U+FFFD
at the WebAssembly boundary; nothing was run`. `paramsJson` built with
`JSON.stringify` never trips the rule — `JSON.stringify` escapes a lone
surrogate, and the engine's own decode rejects the escape
(`invalid params JSON: lone leading surrogate in hex escape …`) — the
boundary rule only fires for text assembled by hand around a raw code
unit. A
`query`/`paramsJson` that is not a string value at all is refused the
same way (`query must be a string, got 'number'`), never a trap.
Surrogate pairs — an emoji, any supplementary-plane character — are
well-formed and cross untouched. The rule is about the JS string
itself: a `\uD800` escape *inside a Cypher string literal* is plain
ASCII at this boundary and keeps the engine's own literal rule
(ADR-0865, U+FFFD).

`reset(): void` — drops the current database and connection. An
in-memory handle opens a fresh `:memory:` database. An OPFS handle
wipes that `opfs://` name and reopens it, so a later reload stays
empty. An open transaction is discarded with the connection (connection
drop is the implicit rollback, ADR-0028 §5). Throws on open or wipe
failure; if an OPFS reset fails after dropping the live store, the
handle is closed and subsequent calls refuse with a failed-reset error.

`setStatementTimeout(ms: number | undefined): void` — bounds each following
statement on this handle to `ms` milliseconds (ADR-0815); `0` or
`undefined` clears the bound, the default. A statement past the budget
returns the wire envelope's `error` with the `query timed out after …`
text and the `TimedOut` code of ADR-0692; an open transaction fails as it
does after any cancelled statement. Throws on a negative, NaN or unrepresentable
`ms`. The deadline is polled, and the clock is read once every 256 polls,
so a statement can overrun by the time those polls take. The budget covers parsing and planning as well as execution (ADR-0979).

`classify(query: string, paramsJson: string | null): string` — classifies
one Cypher statement **without executing it** (ADR-0773) and returns its
wire envelope as a string; it is `relate::classify_wire`. The envelope is
`execute`'s shape — no columns or rows, the structured `plan` and the
plan-time `notifications` populated — plus one key only classification
carries: `queryType`, the plan-derived type (`"r"` / `"w"` / `"rw"` /
`"s"`). The statement is classified **as sent**: no `EXPLAIN` keyword is
wrapped around the caller's text, so a syntax error's `error` echoes the
caller's own statement with the caret at the caller's own column, the same
text `execute` reports for it. `paramsJson` decodes exactly as
`execute`'s, so the plan is the run's. `query` and `paramsJson` follow
`execute`'s well-formedness rule (the same `error` envelope refusal).
Nothing executes under any
preamble: `classify("PROFILE CREATE (n)", null)` answers `"w"` and leaves
the graph untouched. The envelope renders through `renderResult` like any
other (`renderResult` reads no `queryType`).

`executeScript(script: string, paramsJson: string | null): string[]` —
runs a script of one or more statements (ADR-0131) and returns one wire
envelope (JSON text) per statement run, in order. It is
`relate::run_script_wire`: statements come from the canonical scanner
the CLI shell and the TCK runner use, so a `;` inside a `'…'`/`"…"`
string, a `` `…` `` identifier, or a `//` / `/* */` comment is not a
terminator, and comment-only pieces are skipped. Every statement gets the
same `paramsJson`. The run stops after the first envelope whose `error`
is not null; outside a transaction each statement auto-commits, so the
ones before it stay applied, while inside an open `begin()` the
statements run in that transaction and nothing is durable until its
`commit()`. A blank or comment-only script returns `[]`; parameters that do
not decode return one error envelope and run nothing — and a `script` or
`paramsJson` that breaks `execute`'s well-formedness rule is the same
shape: one `error` envelope, nothing run. A CLI dot-command
line (`.begin`) is a statement of its own and fails as a syntax error.

```js
const envelopes = db.executeScript("CREATE (:A); CREATE (:B)", null).map((e) => JSON.parse(e));
const last = envelopes[envelopes.length - 1];
if (last.error) throw new Error(last.error);
```

`begin(): void` — start an explicit transaction (ADR-0028, ADR-0775) on
the handle's one connection. Every `execute` / `executeScript` statement
until the transaction ends runs inside it: reads see the pinned snapshot
plus the transaction's own writes, per-statement stats are unchanged,
and nothing is durable until `commit`. `BEGIN` / `COMMIT` / `ROLLBACK`
as Cypher are parse errors (ADR-0028 §8) — the methods are the surface,
the same trio the Python package and the C ABI expose. Throws `already
in a transaction` on a nested `begin`; a read-only handle's first write
fails closed with the engine's read-only refusal.

`commit(): string | undefined` — durably commit the transaction and
return its bookmark (ADR-0502 §7): the engine's commit sequence spelled
`relate:<n>` (ADR-0310), monotonically increasing across every
connection and surface of the store — compare the parsed `n`, not the
strings — or `undefined` when the transaction committed nothing (no
write ran, or every write was a no-op): no bookmark is fabricated for a
commit that crossed no WAL boundary. Throws `no transaction` when none
is open, and `transaction failed; rollback required` when a statement
error failed the transaction — only `rollback()` (or `reset()`) clears
that state. On an OPFS handle this is the Full-durability WAL commit.

`rollback(): void` — discard the transaction's writes; nothing is
appended to the WAL. Throws `no transaction` when none is open.
Connection drop — including `reset()` — is the implicit rollback
(ADR-0028 §5): an open transaction is never checkpointed, and a page
that simply closes discards it.

```js
db.begin();
db.execute("MATCH (i:I) SET i.closed = true", null);
const seen = JSON.parse(db.execute("MATCH (i:I) RETURN i.closed AS closed", null));
// seen.rows: [{ closed: true }] — the transaction's own write is visible
db.rollback();
const after = JSON.parse(db.execute("MATCH (i:I) RETURN i.closed AS closed", null));
// after.rows: [{ closed: false }] — the rollback discarded it
```

`renderResult(envelopes: string[]): string` — a free function
(ADR-0131, ADR-0132) that renders a script's envelopes, as
`executeScript` returns them, as a **recording**: JSON text
`{kind, text, table, graph, stats}`.

- `kind` is `"table"` or `"gram"` (gram when a row holds a node,
  relationship, or path).
- `text` is the canonical text form of the result (what the cookbook
  records under each step): the last statement's result, with the counters
  summed over the script.
- `table` is `{columns, rows, numeric, summary}` for a table with rows
  (each cell a Cypher literal, `numeric` true for columns of numbers and
  nulls), and `null` for gram or a result without rows.
- `graph` is `{nodes, rels}` for gram: every node and relationship in the
  rows (inside paths, lists, and maps too), each once, in the order met, as
  the wire has them; `null` for a table.
- `stats` holds all eleven counters, summed over the script (zero when
  unchanged), with Neo4j's counting (ADR-0309): labels per node, one
  `properties_set` per property write, schema DDL in the index and
  constraint counters.

No envelopes render as `(no rows)`. It is `relate_formatter::recording`.
Throws on an envelope that is not wire JSON.

`parseEnvelope(text: string): any` — exported by `envelope.js`, shipped
next to `relate.js`. Parses an envelope's text without losing 64-bit
integers. The envelope encodes a Cypher INTEGER as the exact JSON integer,
and `JSON.parse` rounds one beyond ±(2^53 − 1) to a double. `parseEnvelope`
returns an integer token as a `number` when it is exactly representable and
as a `bigint` otherwise — the JavaScript client's policy, deterministic by
value. Floats (a token with `.` or an exponent) stay `number`, and digits
inside strings are untouched. Text with no 16-digit run goes straight to
`JSON.parse`. Malformed text throws `SyntaxError`. The envelope itself is
unchanged, so any other JSON reader still sees the lossy view. This is the
read direction only: parameters are still passed as JSON text.

`isWasmTrap(err: unknown): boolean` — exported by `trap.js`, which
`scripts/build-wasm.sh` ships next to `relate.js`. True when `err`,
thrown by a call into the bundle, means the instance trapped and must be
replaced; false for any other error, after which the instance is still
usable. A Rust panic arrives as a `WebAssembly.RuntimeError`; stack
exhaustion arrives as each engine words it (Chromium/WebKit `Maximum
call stack size exceeded`, Firefox `too much recursion`), and an
dead instance answers every later call with the `engine poisoned` refusal
(an instance from before ADR-0982 threw `recursive use of an object
detected…`; that text still classifies, and `free()` on a trapped instance throws `attempted to take ownership of Rust value while it was borrowed`, which classifies too) — that instance is just as dead.
A thrown error whose `code` is `"ENGINE_POISONED"` classifies as a trap; a
refusal cloned out of a worker loses its own `code`, so `isWasmTrap` also
accepts the `engine poisoned: ` message prefix for that case only. Only Error values are
classified: a trap always crosses the boundary as a `WebAssembly.RuntimeError`
or a plain Error carrying its message (a RuntimeError cannot be
structured-cloned out of a worker), and anything that is not an Error never
came from the bundle. The relate-web playground and
cookbook pages use it.

## Examples

Runnable examples live in [`examples/`](examples/): `return_one.js`
(one round-trip), `classify.js` (classification without execution,
ADR-0773), `execute_script.js` (a multi-statement script and a
failing one), `transactions.js` (begin, the in-transaction read,
rollback, and a committed bookmark, ADR-0775), `statement_timeout.js` (a deadline ending a
long statement, ADR-0815), `render_result.js`
(a recording), `is_wasm_trap.js`
(trap classification, per-engine wording), `open_options.js` (engine knobs), `read_only_call.js` (one statement read-only on a writable handle, ADR-0816),
`parse_envelope.js` (exact 64-bit integers), `lone_surrogate.js`
(a lone surrogate refused at the boundary, surrogate pairs crossing
untouched, REL8-3302), `uuid_value.js` (a UUID as its canonical lowercase
string with column type `UUID`; a parameter string stays `STRING`,
ADR-0747), and `open_bundle.js` (a
fetched `.rl` bundle opened read-only, ADR-0836 — the runner stages
the committed `tracked.rl` and `tracked-parquet.rl` fixtures from
`testdata/bundles/` beside it), and `export_bundle.js` (a store
exported as `.rl` bytes and reopened, ADR-0935), and `clone_bundle_memory.js`
(independent writable in-memory copies cloned from one buffer, the bundle's
constraint live, the bytes untouched, ADR-0952). CI runs them against
the release bundle (the `wasm` job):

```sh
bash scripts/build-wasm.sh --mode dev
node surfaces/relate-wasm/tests/examples.mjs [PKG_DIR]   # default: surfaces/relate-wasm/pkg
```

## Wire envelope

**Byte arrays (ADR-0915).** A byte array in a result is a standard padded base64 string in the wire envelope and its column stamps `BINARY`; it can be stored as a node or relationship property (a list holding one is refused). There is no byte-array parameter spelling in the JSON parameters.

**UUIDs (ADR-0747).** A UUID value — built by `uuid('…')` or read back from a stored UUID property — renders as its canonical lowercase hyphenated string (`"550e8400-e29b-41d4-a716-446655440000"`) and its column type in `columnTypes` is `UUID`. JSON has no UUID type, so the kind rides the column type and the JSON text is the string. A parameter in `paramsJson` is ordinary JSON: its string stays `STRING`, and `uuid($p)` in the statement builds the UUID kind from that text (canonical lowercase out). `randomUUID()` returns a plain `STRING`.

Every result is the standard JSON envelope. Rows are column-keyed objects
(same shape as the C ABI / language clients), and the engine-stamped
per-column type names ride beside `columns` (`columnTypes`, ADR-0224).
Success:

```json
{
  "columns": ["n"],
  "columnTypes": ["INTEGER"],
  "rows": [{"n": 1}],
  "stats": { "nodes_created": 0, "labels_added": 0, "properties_set": 0,
             "relationships_created": 0, "nodes_deleted": 0,
             "relationships_deleted": 0 },
  "notifications": [],
  "elapsed_ms": 0.041,
  "parse_ms": 0.012, "plan_ms": 0.008, "execute_ms": 0.021,
  "lex_parse_ms": 0.006, "rewrite_ms": 0.001, "lower_ms": 0.005,
  "result_generation_ms": 0.0002, "plan_cache": "miss",
  "error": null
}
```

`notifications` is always present and follows the ADR-0363 native shape:
each entry carries `code`, `gql_status`, `severity`, `category`, `title`,
`description` and `remedy`, plus `operator_id` on operator-scoped kinds. It
is empty on a plain run (the engine derives notifications only where an
`EXPLAIN`/`PROFILE` plan tree is built) except after a schema statement that
applied nothing, which carries its `00NA0`/`00NA1` entry (ADR-0876); an `EXPLAIN` envelope carries the
plan-time list, e.g. the `Neo.ClientNotification.Statement.CartesianProduct`
entry. `elapsed_ms` is the engine-reported statement elapsed (ADR-0221),
with its ADR-0491 phase split (`parse_ms`/`plan_ms`/`execute_ms`) and the
LABS-1120 fine sub-split (`lex_parse_ms`/`rewrite_ms`/`lower_ms`,
`result_generation_ms`) beside it, plus the `plan_cache` outcome string
(all `0` fine parse windows on a cache hit, which the outcome explains).
The renderer in the previous section (`renderResult`) ignores the extra
envelope keys; it classifies rows from `columns` and `rows`.

Error:

```json
{ "columns": [], "rows": [], "stats": {}, "error": "Syntax error at line 1: ..." }
```
