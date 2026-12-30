# CLI — spec

Binary: `relate` (package `relate-cli`).

```
cargo run -p relate-cli -- [OPTIONS] [--database PATH] [QUERY]
cargo run -p relate-cli -- --logical-graph-size-limit 1gib ./graph
cargo run -p relate-cli -- --help
```

## Platform requirements

Release binaries ship for Linux (x86-64 and arm64), macOS (amd64 and
arm64) and Windows (x86-64).

`relate-linux-amd64` runs on any x86-64 Linux with glibc 2.34 or newer
(Debian 12+, Ubuntu 22.04+, Fedora 35+, RHEL 9+, Amazon Linux 2023) and kernel 3.2 or newer — the glibc
floor is whatever the artifact's symbol versions require, never above the
`GLIBC_2.34` cap, and the kernel its ELF ABI tag names. It is built in the
pinned `rust:1.99-bookworm`
container (Debian 12 with glibc 2.36) for the x86-64 baseline ISA — the
build pins `-C target-cpu=x86-64` in `.cargo/config.toml` (reviewed
beside the vouch), and the pinned container's
link declares no `x86 ISA needed` GNU property note at all (only link
inputs that ask for more than baseline produce one), so it needs no
x86-64-v2/v3 CPU feature.
`scripts/check-linux-isa.sh --pinned-toolchain relate-linux-amd64`
gates the release artifact on that promise — the lane's vouch accepts the
container's note-less link (or a note listing baseline only), while a
note listing x86-64-v2/v3/v4 fails the release with or without it — and
`scripts/check-glibc-floor.sh relate-linux-amd64` derives the artifact's
floor from its `readelf --version-info` symbol versions, fails the release
when it exceeds `GLIBC_2.34`, and hands the derived value to the APT and
RPM builders.

`relate-linux-arm64` runs on any arm64 Linux with glibc 2.34 or newer
(Debian 12+, Ubuntu 22.04+, Fedora 35+, RHEL 9+, Amazon Linux 2023): it is cross-compiled in the same
pinned `rust:1.99-bookworm` container — a Linux leg built on a moving
runner links against that runner's glibc and ships above the floor, which
is exactly what the arm64 binary once did — and the same
`scripts/check-glibc-floor.sh relate-linux-arm64` gate fails the release
above `GLIBC_2.34`, handing the arm64 APT lane its own derived floor,
never the x86-64 leg's value.

The shipped Linux natives carry the same floor: `librelate_ffi.so` —
staged into `@relate/relate-linux-x64`/`@relate/relate-linux-arm64`, the
Java natives and the NuGet RIDs — is built in that same pinned container
and gated by the same script, so every glibc-linked Linux artifact the
release ships, not only the CLI binaries, honors the floor. The Python
wheel builds separately under manylinux (its own, older floor), and the
Android natives link bionic, not glibc.

The installers carry the same requirement: on a Linux whose glibc is below
that floor — or that is not glibc-based (musl, where no glibc version can
be determined) — `install.sh` refuses before downloading anything, printing
the floor with the build-from-source and Python-wheel (`pip install
relate-db`) alternatives, instead of installing a binary the dynamic loader
refuses to start. The floor value is one literal in the installer, the
release gate, and this section — held together by the installer harness's
drift guard.

The Debian/Ubuntu package declares the derived floor of its own
architecture's binary — `Depends: libc6
(>= <the derived floor>)` — and is served from the signed APT repository at
<https://relatedb.ai/apt> ([ADR-0659](../../adr/0659-package-manager-distribution-channels.md),
install steps in the README).

### macOS, Windows, CPU features and virtual machines

- **macOS.** `relate-darwin-arm64` (Apple silicon) needs macOS 11.0 or newer
  (the binary's Mach-O minimum OS version, `LC_BUILD_VERSION minos 11.0`);
  `relate-darwin-amd64` (Intel) is built on the toolchain's default
  deployment target for `x86_64-apple-darwin`, macOS 10.12. The release
  workflow sets no `MACOSX_DEPLOYMENT_TARGET` for either. The Swift package
  and XCFramework target macOS 13 and iOS 16.
- **Windows.** `relate-windows-amd64.exe` links the C runtime statically, so
  it needs no Visual C++ redistributable and starts on a clean Windows
  Sandbox or Server Core host. It is a Rust MSVC-target binary, so the
  operating-system floor is the toolchain's, Windows 10 or newer.
- **CPU, x86-64.** The Linux x86-64 binary is compiled for the baseline
  x86-64 instruction set (no SSE4.2, AVX or other x86-64-v2/v3 requirement;
  the release gate fails the build otherwise). Faster kernels are chosen at
  run time from CPUID — `popcnt` for the vector-index popcount, `avx` +
  `f16c` for half-precision widening — and fall back to portable code when
  the CPU or the hypervisor does not report the feature. A virtual machine
  that masks CPU features therefore changes speed, not whether `relate`
  starts. A startup failure on such a guest should not come from a
  missing CPU feature on the baseline binary; check the glibc floor above
  first (`ldd --version`), and include the CPU flags (`/proc/cpuinfo`) in a
  bug report.
- **CPU, arm64.** arm64 builds target the baseline ARMv8-A with NEON;
  half-precision kernels are enabled at run time when the CPU reports them.
- **Building from source.** Rust 1.99 or newer (`rust-version = "1.99"`; CI
  pins 1.99.1). Release binaries are built with the pinned toolchain, so a
  source build with a different compiler version is not the shipped binary.
- **Python wheel.** `relate-db` ships `abi3` wheels for CPython 3.9 or newer:
  Linux x86-64 and arm64 (`manylinux_2_17` wheels, which carry an older glibc
  floor than the CLI binary's), macOS 10.12+ on Intel and 11.0+ on Apple
  silicon, and Windows x86-64.
- **Browser (WASM).** The WebAssembly build needs a browser with WebAssembly
  and, for the durable `opfs://` store, the Origin Private File System; see
  the [WASM spec](../wasm/spec.md).

## Installation channels

Release binaries install through six package-manager channels besides the
GitHub release assets and the two installers; each package writes
`.relate-package-managed` beside the real binary, so `relate upgrade` never
replaces a package-managed install and points at the manager's upgrade
command instead ([ADR-0659](../../adr/0659-package-manager-distribution-channels.md);
the refusal text and the marker contract are under
[Lifecycle commands](#lifecycle-commands)).

**Homebrew — macOS and Linux.** Tap:
<https://github.com/relatedb/homebrew-tap>.

```bash
brew install relatedb/tap/relate
```

Upgrade: `brew upgrade relate`.

**APT — Debian and Ubuntu.** Repository: <https://relatedb.ai/apt>.

```bash
sudo install -d -m 0755 /etc/apt/keyrings
curl -fsSL https://relatedb.ai/apt/repo-signing-key.asc | sudo tee /etc/apt/keyrings/relate.asc >/dev/null
echo "deb [signed-by=/etc/apt/keyrings/relate.asc] https://relatedb.ai/apt stable main" | sudo tee /etc/apt/sources.list.d/relate.list >/dev/null
sudo apt-get update
sudo apt-get install relate
```

Upgrade: `sudo apt-get update && sudo apt-get install --only-upgrade relate`.

**RPM — Fedora, RHEL and openSUSE.** Repository: <https://relatedb.ai/rpm>.

```bash
sudo curl -fsSL https://relatedb.ai/rpm/relate.repo -o /etc/yum.repos.d/relate.repo && sudo dnf install relate
```

Upgrade: `sudo dnf upgrade relate`.

**winget — Windows.** Repository:
[microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs).

```powershell
winget install --id Relatedb.Relate -e
```

Upgrade: `winget upgrade --id Relatedb.Relate -e`.

**Scoop — Windows.** Bucket: <https://github.com/relatedb/scoop-bucket>.

```powershell
scoop bucket add relatedb https://github.com/relatedb/scoop-bucket && scoop install relate
```

Upgrade: `scoop update relate`.

**Chocolatey — Windows.** Repository:
[community.chocolatey.org](https://community.chocolatey.org/packages/relate).

```powershell
choco install relate
```

Upgrade: `choco upgrade relate`.

## Synopsis

```
relate [OPTIONS] [--database PATH] [QUERY]
relate <COMMAND> [ARGS]
relate query [STATEMENT] [--database PATH]
relate clone [--wal-dir DIR] [--to-snapshot-format F] SOURCE DEST
relate info --database PATH [--json]
relate skill install|remove|list|check [--agent NAME] [--force]
relate upgrade [--yes] [--check]
relate update  [--yes] [--check]  (alias of upgrade)
relate telemetry on|off|status
relate feedback [TEXT | enable | disable] [--category NAME] [--expected TEXT] [--observed TEXT]
relate agent-feedback [--category NAME] --expected TEXT --observed TEXT [--command PATH] [--error-code CODE] [--model MODEL] [--request-id UUID]
relate pull [--from FILE] --query Q [--param N=V] [--allow-plaintext] --database PATH  # Q: statement, `;`-list, file, or `-`
relate push --to CREDS --database PATH [--query Q | --labels L1,L2 | --types T1,T2] [--batch-size N] [--nodes-update POLICY] [--rels-update POLICY] [--updated-at NAME[,NAME]] [--rel-mode MODE] [--merge-key LABEL:PROP[,PROP]] [--rel-key TYPE:PROP[,PROP]] [--unkeyed-labels ACTION] [--dry-run] [--json] [--allow-plaintext]
relate import --database PATH --nodes TAG=FILE[,FILE...] [--relationships TYPE=FILE[,FILE...]] [--on-error fail|skip] [--id-type string|int] [--null TEXT] [--graph-type] [--check] [--json] [--pretty] [--max-rows N]
relate run <name> [flags]
relate extension init <name> [--lang sh|py|ts|rust]
relate extension install <name> [--github REPO@TAG|@SHA] [--url URL | --from DIR|URL] [--version V] [--force] [--re-approve | --approve SHA]
relate extension list [--available | --trust]
relate extension remove <name> [--forget-pin]
relate extension check <dir>
relate agent-context [COMMAND]
```

This is the synopsis of the default (`full`) build. Top-level `--help` lists
only the commands compiled into the binary; see [Build bundles](#build-bundles)
and [Help and usage errors](#help-and-usage-errors).

## `query` command

`relate query [STATEMENT] [--database PATH]` is the explicit statement
session (ADR-0200). It is built into every bundle. It is not an exit-after
lifecycle command: after parse it runs the same oneshot / stdin / shell
session as the path-first form.

| Input | When |
| --- | --- |
| Positional `STATEMENT`, or `-c` / `--command` | One Cypher statement, or a `;`-separated list. The two spellings cannot be combined |
| `-d`, `--database PATH` | The store **target**: a store directory, `.rl` bundle (legacy `.cl` bundles still open, ADR-0517 §5), or `:memory:` (default `:memory:`) — never a URL (a remote store is a [`--load SOURCE`](#loading-a-store-from-a-source----load-adr-0500) source). Same flag on the path-first form, `pull`, and `info` — those verbs keep local paths. `-d` is the short form |
| Stdin | No `STATEMENT`, and stdin is not a terminal |
| Interactive shell | No `STATEMENT`, and stdin is a terminal |

```bash
relate query "RETURN 2" --database /tmp/triha/my-db
relate query --database ./friends "MATCH (p:Person) RETURN p.name"
relate query "RETURN 1 AS n"
relate --database ./friends "MATCH (p:Person) RETURN p.name"
```

A directory named `query` is `--database query` or `--database ./query`. The
word `query` as the first positional is the command.

Script input — the positional `STATEMENT`, piped stdin, or a script file fed
to `pull`/`push` `--query` — is split into statements by the shared scanner,
which strips a single leading UTF-8 byte-order mark (U+FEFF) before parsing:
PowerShell prepends one when piping a script, and Windows editors write
`.cypher` files with one. A U+FEFF anywhere else is still a syntax error
(`InvalidUnicodeCharacter`).

The bare form is the same session (ADR-0231): `relate` with no statement
and no command word opens the interactive shell when stdin is a terminal —
`--database PATH` still selects the store — and prints the top-level help
with exit code 0 when stdin is piped or redirected.

### Classifying a statement without running it — `--classify` (ADR-0773)

`--classify` is a `query`-verb flag (the bare path-first form rejects it as
an unknown flag, exit **2**). With it, every statement of the session is
classified through `Connection::classify` instead of executed: the
plan-derived query type (`r` / `w` / `rw` / `s`, ADR-0162/ADR-0332), the
structured plan tree and the plan-time notifications of the statement **as
typed** — the `EXPLAIN` run's result shape with no `EXPLAIN` keyword wrapped
around it, so a `PROFILE`-prefixed statement classifies as what it wraps
(`relate query --classify "PROFILE CREATE (n)"` reports `w`) and a planned
write leaves the graph untouched. A statement that cannot be planned fails
with the same text and exit code a plain run reports — the statement as
typed, the caret at the caller's column.

The result renders exactly like an `EXPLAIN` statement's ([EXPLAIN and
PROFILE output](#explain-and-profile-output-adr-03440345)): the plan table
in `table` mode, and the plan object carrying the classification under
`queryType` in the `json` / `jsonl` / `envelope` / `toon` modes.

The type follows Neo4j's: a `LOAD CSV` is a read (`LOAD CSV … RETURN row` is
`r`; `LOAD CSV … CREATE …` stays `w` / `rw`), and a `CREATE` / `SET` /
`REMOVE` / `DELETE` whose input is provably empty after a constant-false
filter is no write (`MATCH (n) WHERE false CREATE (:Z)` is `r`, ADR-0937).
`WITH n LIMIT 0 CREATE`, `UNWIND [] AS i CREATE`, `MERGE`, `FOREACH` and an
`OPTIONAL MATCH … WHERE false CREATE` stay `w`. Running such a statement
still takes the write route, and a READ-mode connection still refuses it.

```bash
relate query --classify "RETURN 2"
relate query --classify --mode envelope "PROFILE CREATE (n)"
```

### Loading a store from a source — `--load` (ADR-0500)

`--database` names the store **target** — a local path or `:memory:`
(the default) — and never a URL. `--load SOURCE` names the store
**source** — a local `.rl` bundle, a native directory store, or an
`http(s)` URL to a `.rl` single-file bundle (LABS-872, LABS-903) — loaded
into the target. A `.cl` bundle from v0.16 and earlier is accepted on both
paths as the legacy extension (ADR-0517 §5). The two flags are the two axes:
`--database` decides where the store lives, `--load` decides where its
content comes from.

```bash
relate --load https://github.com/relatedb/relate/blob/main/test.rl \
  "MATCH (n) RETURN count(n)"          # into :memory: — nothing kept on disk
relate -d ./friends.rl --load https://…/test.rl \
  "MATCH (n) RETURN count(n)"          # into a durable store you named
```

- **A `:memory:` target (the default) is the ephemeral open** (LABS-903,
  ADR-0500): the source — a `.rl` bundle, a native directory store, or a
  never-bootstrapped markdown vault (ADR-0807) — is loaded and then
  **released**. Nothing is held open or locked, the source can be deleted or
  opened writable underneath, and writes refuse exactly like
  `--read-only`'s (`WriteOnReadOnlyAccessDatabase`, exit **6**). A remote
  source's scratch copy is removed right after the load — nothing is left on
  disk at all — and the run reports `memory` storage. An unbootstrapped
  markdown vault (no `.relate/`, lock, or legacy markers and no classic
  snapshot files) loads directly into memory with zero disk mutations —
  auto-detected from non-hidden, non-reserved `.md` files or a committed
  ontology (`ontology.yaml`, `ontology.json`, or `relate.yaml` declaring
  `folder.ontology` or `markdown.ontology`), or on any existing directory (even empty) with
  explicit `--snapshot-format markdown`; bootstrapped and legacy vaults keep
  their existing WAL, sidecar, and refusal behavior (ADR-0807).
- **A durable target (`-d PATH --load SOURCE`) creates the store**: the
  target path must not exist yet (exit **2** if it does), the source is
  cloned into it (the `clone` verb's own machinery, the full
  dir/`.rl` matrix), and the run then opens the created store with the
  flags' normal mode — writable by default. `--read-only` cannot govern a
  load that creates a store (exit **2**); `--read-only=live` with any
  `--load` is a parse-time usage error (exit **2**) — the source is loaded
  once and released, there is no WAL left to follow.
- **A URL in `--database` is a usage error** (exit **2**): the target is a
  local path or `:memory:`; a remote store is a `--load` source.
- A **GitHub file link** is rewritten to its `raw.githubusercontent.com`
  form — both the shareable **blob** page URL
  (`github.com/<owner>/<repo>/blob/<ref>/<path>`) and GitHub's own **raw**
  verb (`github.com/<owner>/<repo>/raw/<ref>/<path>`, which 302s to the
  bytes), so one request fetches the bytes instead of a redirect hop. A raw
  URL, a loopback test server, and any other host are fetched unchanged.
- **Redirects are followed** (ureq's default chain, up to its limit), so a
  GitHub release-asset URL or any other 302/301 that lands on the bundle
  bytes works; an `https://` fetch refuses a hop that would downgrade to
  plain `http://` (the pin below).
- **`https://` for any host; plain `http://` only for a loopback host**
  (`localhost`, `127.0.0.0/8`, `::1`) — the e2e fixtures and a local dev
  server. Any other `http://` exits **2** with `plain http:// is only
  allowed for a loopback host; use https://…`; there is no opt-in flag,
  since a database fetched over plaintext arrives unverified on a transport
  anyone on the path can rewrite. Every `https://` fetch also pins
  `https_only` on its client (the LABS-470 pin), so a redirect cannot
  downgrade the transport to plaintext either.
- The URL must name a **`.rl` file** (or a legacy `.cl` bundle, ADR-0517
  §5). A repository, `tree`, or other-verb GitHub URL, a blob URL with no
  file path, and any URL whose last path segment is not a bundle file exit
  **2** with `Error: invalid --load: …` naming the form that works. A remote
  **native directory** store is not supported: a `.rl` bundle is the one
  self-contained artifact.
- The fetch is capped at **1 GiB** and **300 s** (its own knobs, independent
  of `--fetch-params`'s 64 MiB/60 s) and **streams the body straight to the
  staged file**, so a bundle at the cap never lives in RAM; the download is
  announced on stderr (`--load <url>: downloaded to <path>, turning into the
  in-memory store (the copy is released after the load)` for a memory
  target, `--load <source>: loaded into <path>` for a durable one), and a
  non-2xx status is a runtime error (exit **1**) reporting
  `HTTP <status>`.
- **Every fetched copy is scratch.** A memory-target load's copy is removed
  right after the load (the source was released); a durable-target load's
  copy is removed the moment the clone into the target finishes; a failed
  fetch removes its own partial file. No download is ever kept on disk.
- **`--safe` refuses a remote `--load` source** (exit **2**, before any
  network I/O; ADR-0477): a downloaded store is untrusted input, so safe
  mode introduces none. (The refusal is the store's: `--fetch-params`
  sources bind a parameter, not a store, and are unaffected.)
- Without the `remote-database` feature (`full` and `agent` carry it), the
  URL still parses and the fetch fails closed (exit **1**) with
  `<url>: the remote bundle fetch is not compiled into this build (enable
  the "remote-database" feature)`.
- The fetched database has the same trust as a downloaded file: no
  signature check, no host allowlist (the ADR-0267 posture for
  `--fetch-params`), and the bundle's own open path validates it.

### Zero-effect write notes (ADR-0402)

A **batch** statement (the one-shot `STATEMENT` / `-c` form, or piped stdin —
never the interactive shell) that runs a mutation operator but applies no
change says so on **stderr**, once per statement, after the statement's own
output. The wording is pinned byte-for-byte:

```text
note: write statement changed nothing; the graph is unchanged
```

In a batch holding more than one statement the line names its position with
the same numbering as the [failed-run report](#progress-of-a-multi-statement-run)
below — a `.`-command counts as typed; empty fragments and a trailing `;` do
not:

```text
note: write statement 2 of 3 changed nothing; the graph is unchanged
```

A `.commit` that closes a transaction whose statements attempted a write and
applied nothing adds one summary line:

```text
note: .commit changed nothing; the transaction applied no changes
```

Every statement the transaction executed joins the summary's merged effect, a
plan-producing `PROFILE` included: it executed, so its applied write silences
the summary even though its own plan table replaced its note.

The criterion is the engine's own effect record (`QueryResult::effect`,
ADR-0402 Decision 2): a mutation operator reached execution **and** the engine
applied no change. It is not the plan's query type and not the mutation
counters — both are wrong for real statements:

- a **catalog change** persists while every mutation counter stays zero, so
  `ALTER DATABASE … SET DEFAULT LANGUAGE …`, `CREATE GRAPH TYPE …` and the
  preview-gated `CALL db.ontology.set(…)` / `CALL db.ontology.drop()` are
  writes that applied a change and print nothing;
- a **read-only statement the write route still takes** —
  a `CALL { … } IN TRANSACTIONS` with a read-only body, a bare `LOAD CSV …
  RETURN`, or a write after a constant-false filter (`MATCH (n) WHERE false
  CREATE (:Z)`) — ran no mutation operator, so it prints nothing too (and a
  transaction holding only such statements prints no summary).

The positive case is the row pipeline feeding a write nothing: `MATCH
(m:NoSuchLabel) DELETE m CREATE (n:Label {id: 1})` attempts and applies
nothing, so it reports. Rows cannot tell a no-op from a `CREATE` either — a
write without `RETURN` returns no rows whatever it wrote. The attempt fact
reaches nested bodies: a write inside a `CALL { … }` body or an untaken `WHEN`
branch counts even when that body never runs. The applied fact counts only
changes the engine kept — a failed statement restores its state and a
rolled-back batch un-counts what it truncated, so neither is reported as
applied. The rerun cases follow from the same fact: an idempotent `MERGE` that
matched and wrote nothing reports, while an idempotent `SET` that re-writes the
same value applied a property write and does not.

An empty or read-only transaction, a failed statement and the interactive
shell print nothing. A failed statement takes no note even when it executed
first: a render failure reports the failure (exit 1) and the change the engine
already applied still joins the `.commit` summary, so a persisted write is
never described as a no-op. `.rollback` prints no **summary** (the discard was
asked for), but the per-statement notes of a rolled-back transaction's
zero-effect writes have already been printed and stay on stderr. A plan
artifact takes the **note** out of scope, not the effect: `EXPLAIN` does not
execute and carries no effect, while `PROFILE` executes — its effect counts in
the transaction's commit summary, so an applied write silences it and an
attempted no-op makes it report — and prints its plan table instead of a note. Silence after a
successful batch statement therefore means it read only, it applied a change,
or it was a plan-producing run. A note is a report, never a failure: the run
keeps the exit code it earned (0 for a successful zero-effect write) and
stdout bytes are unchanged in every output mode but one: `--mode envelope`
also reports the same fact in-band as its `effect` key (`attempted` is the
note's condition), so a client reading only stdout can reproduce it; every
other mode's stdout is byte for byte what it was. The wording is an observable contract — grep stderr for the
**anchored prefix**, `note: write statement` for the per-statement line or
`note: .commit` for the summary; `changed nothing` alone is common to both.
See [ADR-0402](../../adr/0402-zero-effect-write-notes.md).

## Build bundles

The CLI's optional capabilities are Cargo features on `relate-cli`, grouped
into named bundles (ADR-0104). Every feature only adds capability. The
query-engine run — every flag under [Query-engine flags](#query-engine-flags),
one-shot, piped stdin, and interactive input, in-memory and persistent — is
in every bundle, and every flag parses in every build. A flag value can still
require a compiled-in capability: `--snapshot-format parquet` needs the
`parquet` feature and fails at open without it (ADR-0105).

| Feature | Provides | Optional dependencies | Without it |
| --- | --- | --- | --- |
| `repl` | rustyline line editor for the interactive shell (history, editing) | `rustyline` | Interactive mode reads plain stdin lines (same prompts, no cursor-key editing or history); `--help` omits the readline note |
| `pull` | `relate pull` | `relate-load` | `pull` is a not-included command |
| `push` | `relate push` (ADR-0401): pull's mirror — push a scoped subgraph of `--database` into a Neo4j/Aura remote over the same Query API v2 client | `relate-load` | `push` is a not-included command |
| `import` | `relate import` (ADR-0724): build a new store from CSV or Parquet files in one streaming pass | `relate-import` (`ureq`, `parquet`) | `import` is a not-included command |
| `skill` | `relate skill install\|remove\|list\|check` and the embedded skill bundle | none | `skill` is a not-included command |
| `upgrade` | `relate upgrade` and its `update` alias | `ureq`, `sha2`, `ssh-key` | `upgrade` / `update` are not-included commands |
| `telemetry` | `relate telemetry on\|off\|status` and all usage-metrics emission | none | `telemetry` is a not-included command; no events are recorded or sent, no first-run notice, no config/state files, no network |
| `fetch-params` | the `--fetch-params NAME=SOURCE` fetch (http(s) URL or file, parse JSON, bind as the parameter `NAME`; ADR-0267) | `ureq` | The flag still parses in every build (ADR-0270); a `--fetch-params` value fails closed at resolution (exit 1) with `--fetch-params is not compiled into this build (enable the "fetch-params" feature)`; `--help` omits the flag |
| `load-csv-remote` | the `--load-csv-remote` fetch for `LOAD CSV` (http(s) sources, ADR-0723) | `ureq` | The flag still parses in every build (ADR-0270); passing it exits 1 with `--load-csv-remote is not compiled into this build (enable the "load-csv-remote" feature)`; `--help` omits it |
| `remote-database` | the remote `--load SOURCE` fetch (LABS-872): an `http(s)` URL naming a `.rl` bundle is downloaded to a scratch copy and loaded into `--database` (ADR-0500) | `ureq` | A URL source still parses in every build (ADR-0104) and every policy refusal still applies (safe mode, `--read-only=live`, unsupported URL shapes); the fetch fails closed (exit 1) with `<url>: the remote bundle fetch is not compiled into this build (enable the "remote-database" feature)`, and `--help` omits the URL lines |
| `parquet` | Parquet snapshot codec (`relate/parquet`, ADR-0105) | `arrow`, `parquet` (through `relate`) | New directories and `.rl` bundles default to JSON; `--snapshot-format parquet`, `RELATE_SNAPSHOT_FORMAT=parquet`, or opening an existing Parquet store fails at open (exit 1) with `parquet snapshot codec is not compiled into this build (enable the "parquet" feature)`; `--help` lists `(json, markdown)` only |
| `vortex-store` | EXPERIMENTAL, default off (ADR-0703): the `--vortex-store` flag (query and serve) and the `RELATE_PREVIEW=vortex-store` row attach the Vortex columnar property store (ADR-0665) at open | `vortex` (through `relate`) | No bundle enables it: `--vortex-store` is an unknown flag and `--help` omits it; `RELATE_PREVIEW=vortex-store` fails the open (exit 1) with `vortex property store is not compiled into this build (enable the "vortex-store" cargo feature)` |
| `info` | `relate info` (ADR-0165) | none | `info` is a not-included command |
| `tool` | `relate tool list\|search\|run` (ADR-1077): discover and execute Ontology Graph Spec 2.0.0 tools backed by `OntologyToolCatalog` | none | `tool` is a not-included command |
| `serve` | `relate serve` with no surface compiled in (ADR-0232) | `relate-auth`, `ctrlc` | implied by `http`, `mcp`, and `bolt`; enabled alone, `serve` parses but every surface flag is an unknown flag, so the run is a usage error |
| `http` | `relate serve --http PORT` (ADR-0232) | `relate-http`, `relate-auth`, `ctrlc` | `--http` is an unknown flag; with `mcp` also absent, `serve` is a not-included command |
| `mcp` | `relate serve --mcp PORT|stdio` (ADR-0232, ADR-0375) | `relate-mcp`, `relate-auth`, `ctrlc` | `--mcp` is an unknown flag; with `http` also absent, `serve` is a not-included command |
| `bolt` | `relate serve --bolt PORT` (ADR-0232; LABS-298) | `relate-bolt`, `relate-auth`, `ctrlc` | `--bolt` is an unknown flag; with `http`/`mcp` also absent, `serve` is a not-included command |
| `agent-context` | `relate agent-context [COMMAND]` (ADR-0242) | none | `agent-context` is a not-included command |
| `eggs` | Hidden client-side REPL dot commands, the Archie first-run banner and the opt-in `RELATE_PROMPT=archie` prompt glyph ([Hidden commands](#hidden-repl-commands)) | `relate-eggs` | The hidden command names are unknown commands; no banner art, and `RELATE_BANNER` / `RELATE_PROMPT` have no effect |
| `extensions` | `relate run <name> [flags]` (ADR-0429): dispatch an installed command-kind extension — the wire host (ADR-0430), the XDG registry, the `run` mount — and the dependency-free lifecycle half, `relate extension init` (the language scaffolds), `relate extension list`, `relate extension remove` and `relate extension check <dir>`, with the provenance marker (ADR-0431), and the `kind: codec` folder codecs `--snapshot-format FORMAT` — or a store's `relate.yaml` `folder.codec` — resolves (ADR-0834; the `relate-codec-host` crate, the installed codecs registered as the process's codec provider at start). The first-party importers `fs-to-graph` and `git-to-graph` are extension packages now (ADR-0431 §11); the `lab` command retired with them (ADR-0431 §12: no stub, nothing recognizes `lab` after) | `relate-wire` (the extension group's shared kit, ADR-0431 §11) | `run` and `extension` are not-included commands |
| `extension-install` | `relate extension install <name> [--github REPO@TAG\|@SHA] [--url URL] [--from DIR\|URL] [--version V] [--force] [--re-approve \| --approve SHA]` and `extension list --available` — the signed channel index fetch and SSHSIG verification (the one release signing root `upgrade` verifies against), the GitHub pin resolution (ADR-0449), the tarball SHA256 check, the probe-then-fallback download route (ADR-0358), the closed-contract tarball unpacker (ADR-0431), and the remote `--from URL` loose-files fetch (ADR-0431 §5). Implies `extensions` | `ureq`, `sha2`, `ssh-key`, `flate2` | `extension install` and `extension list --available` parse in every build (ADR-0137) and answer with the not-included error, exit 2, in this one; `init`, `list`, `remove` and `check` keep working (the network dependencies gate the install verbs only) |

| Bundle | Features | Intended use |
| --- | --- | --- |
| `full` (**default**) | `repl`, `pull`, `push`, `skill`, `upgrade`, `telemetry`, `fetch-params`, `load-csv-remote`, `remote-database`, `parquet`, `extensions`, `extension-install`, `info`, `tool`, `http`, `mcp`, `bolt`, `agent-context`, `eggs` | Release binary (GitHub releases, install script, Homebrew); developer workstations |
| `agent` | `skill`, `pull`, `push`, `fetch-params`, `load-csv-remote`, `remote-database`, `info`, `tool`, `agent-context`, `extensions`, `extension-install` | Sandbox/Docker images for AI agents: one-shot/stdin queries, JSON output, remote/file JSON sources via `--fetch-params`, a database loaded from a URL via `--load` (ADR-0500), the `run` extension mount, no self-update, no telemetry; JSON snapshots only; the extension channel and install verbs ride along (ADR-0431 §3: `full` and `agent` carry both) |
| `minimal` | *(none)* | Smallest query-only shell: one-shot, stdin, and plain interactive input; JSON snapshots only |
| `serve` | `serve` | The bare compile gate (ADR-0232): `serve` with every surface flag an unknown flag — a usage error at run, the smallest serve-shaped build; the empty-`SURFACE_FLAGS` shape is a CI-tested lane (LABS-628) |

Release artifacts are `full` only. Build another bundle from source by
disabling default features:

```bash
cargo build -p relate-cli --no-default-features --features agent
cargo build -p relate-cli --no-default-features --features minimal
cargo build -p relate-cli --no-default-features --features serve
```

Add single features on top of a bundle, e.g. `--features minimal,parquet`
for a query-only shell that keeps the Parquet codec.

**Base dependencies.** `relate-catalog` is non-optional in every bundle:
the ungated `.info` store block renders the manifest's index/constraint
catalog types through the same store-info projection as `relate info`
(ADR-0165), so the `info` feature gates no optional crates.

**Moving databases between builds.** A database created by a build with
`parquet` (every release binary) uses the Parquet codec by default; once it
has a Parquet checkpoint, a build without `parquet` cannot open it. The open
fails closed (exit 1) with the error above instead of converting the store. To share a database across builds, create it
with `--snapshot-format json`, which every build reads and writes.

**Measured size.** Unique crates in
`cargo tree -p relate-cli --no-default-features --features <F> -e normal --prefix none`
(`(*)` markers stripped, deduplicated on name + version) and the size of
`target/release/relate` from `cargo build --release -p relate-cli`.
Measured on Darwin arm64 (macOS, Rust 1.88.0) with the workspace
`[profile.release]` recipe (`opt-level = 3`, `lto = "thin"`,
`codegen-units = 1`, `strip = "debuginfo"`). The table's bytes were
measured under `strip = "symbols"`, which additionally drops the symbol
table; current binaries keep it (symbol-level stripping broke macOS dylibs
until the toolchain carries the LLVM 23 fix) and run slightly larger than
this table:

| Features | Normal crates | Release binary (bytes) |
| --- | --- | --- |
| `full` (default) | 204 | 23,375,312 |
| `agent,parquet` (`agent` before ADR-0106) | 176 | 21,791,552 |
| `agent` | 176 | 21,791,552 |
| `minimal,parquet` (`minimal` before ADR-0105) | 125 | 18,597,264 |
| `minimal` | 77 | 12,294,064 |

`agent` and `agent,parquet` resolve identically: the `agent` bundle's
`pull` command links the engine with its default `parquet` feature through
the load surface, so the explicit `parquet` feature adds nothing. Only
`minimal` truly compiles without Parquet/Arrow (LABS-864 tracks gating
that weight in the other bundles and the FFI cdylib).

**Compiled-out commands.** Every command word (`query`, `skill`, `upgrade`,
`update`, `telemetry`, `feedback`, `agent-feedback`, `pull`, `push`, `run`,
`info`, `serve`, `agent-context`, `extension`) is recognized
as a command in
every build, under the same first-positional rule as
[Lifecycle commands](#lifecycle-commands). `query` is built into every bundle
(ADR-0200). When a feature-gated command's feature is not compiled in, the
command ignores its arguments, prints

```
Error: the '<command>' command is not included in this build of relate
```

to stderr (`<command>` is the word as typed, e.g. `update`), and exits **2**
without opening a database. So `relate pull ...` never silently opens a
database named `pull` in a smaller build. A store of that name is
`relate --database pull` or `relate --database ./pull`. The one
action-level case: a build with `extensions` but without `extension-install`
answers `relate extension install ...` with

```
Error: the 'extension install' action is not included in this build of relate (enable the "extension-install" feature)
```

and exit 2, while `extension init`, `extension list`, `extension remove` and
`extension check` keep working (ADR-0431 §3).

### Trying the experimental Vortex store (ADR-0665/0703)

A five-minute walkthrough. The store is an **experimental alternative
storage representation** for properties: with it attached, point reads and
the equality/aggregate lookups route to a columnar store and writes publish
through its delta overlay — answers, the Cypher dialect and the durable
checkpoint format are unchanged, and an attached run says so (the note
below) so it never reads as a default one.

1. **Build from source with the feature.** No released binary, wheel or
   bundle carries it — every default build leaves it out. Build the CLI
   with the feature on:

   ```
   cargo build --release -p relate-cli --features vortex-store
   ```

2. **Opt in at open** — one of the two runtime spellings (both need the
   feature build; both fail the open closed, exit 1, on any other build):

   ```
   RELATE_PREVIEW=vortex-store ./target/release/relate query \
       "MATCH (p:Person) RETURN count(p)" -d mydb
   # or, on this build only:
   ./target/release/relate query --vortex-store "MATCH (p:Person) RETURN count(p)" -d mydb
   ```

   `RELATE_PREVIEW` is process-global (read once — every open in the
   process attaches the store); `--vortex-store` sets the typed field for
   its one open. `serve` takes the same flag: every served surface reads
   through the store.

3. **Confirm it attached.** An attached `query` prints on stderr:

   ```
   note: the experimental Vortex property store is attached (--vortex-store / RELATE_PREVIEW=vortex-store); answers and the Cypher dialect are unchanged
   ```

   and `serve` adds the same text as a banner line.

What to expect: nothing changes in the answers or the dialect — the store
is a speed/memory experiment, and a wrong answer is a bug worth reporting
(the [Rust](../rust/spec.md) and [Python](../python/spec.md) specs carry
the same opt-in for embedding; the Python and JavaScript spellings are the
environment row only, on the same feature build).

## Lifecycle commands

Exit-after lifecycle verbs are **positional commands**, recognized only as the
first argument (ADR-0069). `clone` is built into every bundle.
The others are provided by the Cargo feature in the **Feature** column
([Build bundles](#build-bundles)). The statement-session verb `query` is
documented under [`query` command](#query-command); it is listed in
`Commands:` beside these verbs but runs the engine instead of exiting.

| Command | Feature | Default | Meaning |
| --- | --- | --- | --- |
| `query [STATEMENT] [--database PATH]` | built-in | `:memory:` | Run a statement session (ADR-0200). Present in every bundle |
| `clone [--wal-dir DIR] [--to-snapshot-format F] SOURCE DEST` | built-in | source codec | Copy a database into a new store and exit (ADR-0156, ADR-0282). Each side is a native directory, or a `.rl` single-file bundle when its path ends in `.rl` — the full dir/`.rl` matrix. The clone uses the source snapshot codec unless `--to-snapshot-format` transcodes it (ADR-0163). A source that is an existing regular file but no bundle is a typed refusal before the directory open (REL8-1745): a `.dump` suffix names the Neo4j dump format and the import path (`relate pull` / `LOAD CSV`; Relate does not read dump files — [Import a Neo4j dump](../../guides/neo4j-dump-import.md) restores one into a temporary Neo4j and copies it with `pull` or `import`), any other regular file the format rule. Present in every bundle, including `minimal` |
| `skill install [--agent NAME] [--force]` | `skill` | all detected agents | Install the agent-skill bundle |
| `skill remove [--agent NAME] [--force]` | `skill` | all detected agents | Remove the agent-skill bundle |
| `skill list [--agent NAME]` | `skill` | all detected agents | Print each target agent's install state and path (ADR-0242) |
| `skill check [--agent NAME]` | `skill` | all detected agents | Verify installed bundles match this binary's bundle; exit 1 on drift, 0 when clean (ADR-0242) |
| `agent-context [COMMAND]` | `agent-context` | | Print the compact agent briefing: command index, query-run flags, exit codes; per-command detail with a word (ADR-0242). `update` resolves to `upgrade` |
| `upgrade [--yes] [--check]` | `upgrade` | | Self-update to the latest release listed by the website's `releases.json` (ADR-0250); the download probes the direct release route and falls back to the authenticated GitHub API asset route on a 404 with `GITHUB_TOKEN` set (ADR-0358) |
| `update [--yes] [--check]` | `upgrade` | | Alias of `upgrade` |
| `telemetry on\|off\|status` | `telemetry` | enabled | Manage anonymous usage metrics (ADR-0079) |
| `feedback [TEXT \| enable \| disable] [--category NAME] [--expected TEXT] [--observed TEXT]` | built-in | | The person's feedback channel (ADR-0588 §3): file a prefilled public GitHub issue about CLI friction, grant the agent channel for 30 days (`enable`), or revoke it (`disable`). Bare, it prints the standing state. Only a person's run has this surface |
| `agent-feedback [--category NAME] --expected TEXT --observed TEXT [--command PATH] [--error-code CODE] [--model MODEL] [--request-id UUID]` | built-in | | The agent's feedback channel (ADR-0588 §3): send one consented report under the person's standing grant. Only an agent-mode run has this surface; without a grant it refuses `not_enabled` |
| `pull [--from FILE] --query Q [--param N=V] [--allow-plaintext] --database PATH` | `pull` | | Pull a Neo4j/Aura subgraph over HTTP Query API v2 into `--database` (ADR-0080, ADR-0200). `Q` is a Cypher statement, a `;`-separated statement list, a file path, or `-` (stdin); all statements run streamed in one process with one checkpoint (ADR-0158) |
| `push --to CREDS --database PATH [--query Q \| --labels L1,L2 \| --types T1,T2] [--batch-size N] [--nodes-update POLICY] [--rels-update POLICY] [--updated-at NAME[,NAME]] [--rel-mode MODE] [--merge-key LABEL:PROP[,PROP]] [--rel-key TYPE:PROP[,PROP]] [--unkeyed-labels ACTION] [--dry-run] [--json] [--allow-plaintext]` | `push` | `5000`, `add`, `add`, none, `keyed`, none, none, `skip` | Push a scoped subgraph of `--database` into a Neo4j/Aura remote over HTTP Query API v2 (ADR-0401, ADR-0200) — `pull`'s mirror, over the same client and the same credentials file. Merge keys come from the store's uniqueness/node-key constraints; see the flag table below |
| `run <name> [flags]` | `extensions` | `:memory:` | Dispatch an installed command-kind extension (ADR-0429, LABS-552): the host parses the action's argv from its manifest flag table, drives the child's wire batches (ADR-0430) into a host-owned store through the `run_import` lifecycle, prints the child's summary, and REPL-handoffs on a TTY `:memory:` run. See [the `run` command](#run-command) |
| `extension init <name> [--lang sh|py|ts|rust]` | `extensions` | `py` | Scaffold a command-kind extension package into a new directory `<name>/` (ADR-0431 §3): the manifest (mount name, this host's MCP revision, a one-flag table — the sample's `--name` — and the `per-batch` commit policy), the language's minimal MCP client generated inline (the [Transport contract](../extensions/spec.md#the-transport-contract); no published client dependency), a TODO-marked `walk()`, and a README quickstart — installable as it is with `extension install <name> --from <name>/`. An existing directory is a refusal (exit 1); a bad name, a reserved command word, an unknown `--lang` or a missing name is a usage error (exit 2). No store, no network. See the [author guide](../extensions/authoring.md) |
| `info --database PATH [--json]` | `info` | | Print store metadata gathered by a cold read (no open, no lock, no WAL replay; ADR-0165, ADR-0200) and exit |
| `tool list\|search\|run [ARGS] [--database PATH]` | `tool` | | Discover and execute Ontology Graph Spec 2.0.0 tools backed by `OntologyToolCatalog` under the `ontology-tools` preview gate (ADR-1077). See [`tool` command](#tool-command) |
| `serve [--database PATH] [--load SOURCE] [--host HOST] [--http PORT] [--mcp PORT|stdio] [--bolt PORT [--bolt-identity STRING]] [--read-only[=FRESHNESS]] [--auth USER:PASSWORD] [--concurrent-logical-workspace-limit SIZE] [--max-traversal-depth N] [--expression-memory-limit SIZE] [--safe | --no-safe] [--vortex-store] [--logical-graph-size-limit SIZE] [--durability-mode MODE] [--snapshot-format F]` | `http`, `mcp`, `bolt` | loopback `127.0.0.1`, no default ports | Host the network surfaces on one open store until SIGINT/SIGTERM (ADR-0232): `--http PORT` serves the HTTP Query API v2 statement endpoint ([HTTP](../http/spec.md)), `--mcp PORT` the MCP server on its streamable-HTTP transport and `--mcp stdio` its stdio transport ([MCP](../mcp/spec.md); ADR-0375), `--bolt PORT` the Bolt server ([Bolt](../bolt/spec.md); LABS-298) whose HELLO agent string `--bolt-identity` overrides (ADR-0293). `--host HOST` sets the bind host for every surface (ADR-0248; default loopback, a non-loopback host warns loudly — plaintext). `--load SOURCE` (ADR-0500) is the query path's two-axis grammar on the serve open: with the `:memory:` target it serves the ephemeral open — the store loaded into memory, the source released (no bundle lock held while serving, writes refuse, the banner's access-mode line names the mode) — and with a durable `-d PATH` target it creates the store there (refuse-if-exists, clone) before serving it. `--read-only[=FRESHNESS]` (ADR-0306, the ADR-0480 spelling) sets the open's access mode — `snapshot` (the default) serves the state the store had at open beside the process writing it, `live` keeps showing its commits. `--safe | --no-safe` (LABS-680, ADR-0477) turns on the safe-mode shape policy for every served statement. `--max-traversal-depth N` (LABS-610, ADR-0466) is the served store's traversal-depth admission limit with the query session's resolution. `--logical-graph-size-limit SIZE` (ADR-0390, the ADR-0368 follow-up) caps the served store's live graph + index bytes with the query session's flag and its shared resolution (`--logical-graph-size-limit` > `RELATE_LOGICAL_GRAPH_SIZE_LIMIT` > unlimited). `--durability-mode MODE` (ADR-0470) is the served store's commit durability policy (ADR-0077) with the query session's resolution (`--durability-mode` > `RELATE_DURABILITY_MODE` > `full`). `--snapshot-format F` (ADR-0163) is the served store's snapshot format with the query session's grammar — a codec name, the one open every served surface shares; the Parquet codec's checkpoints are wide-column parts (ADR-0553); `None` defers to `RELATE_SNAPSHOT_FORMAT`, then the build default; with the `extensions` feature `F` may also name an installed codec extension's format, and a folder store serves with its recorded codec without it (ADR-0834). Every surface flag off is a usage error. The command is compiled with the `serve` feature, which each of the three surface features implies; a flag whose feature is off is an unknown flag |
| `extension install <name> [--github REPO@TAG\|@SHA] [--url URL] [--from DIR\|URL] [--version V] [--force] [--re-approve \| --approve SHA]` | `extension-install` | newest listed | Install an extension package — command-kind (`relate run <name>`) or folder codec (`--snapshot-format <format>`, ADR-0834) (ADR-0431 §3-§7, ADR-0449). Default source: the signed first-party channel (the `extensions.json` index at the website root beside `releases.json`, SSHSIG-verified against the pinned release signing key, the tarball's SHA256 checked against the signed row). `--github` installs a GitHub release pinned to a commit: an untagged `owner/repo` is a usage error, resolution records the tag's commit and the platform asset's SHA256, and a per-user trust store makes a moved tag or changed asset refuse before any fetch unless `--re-approve`/`--approve SHA` says otherwise (see the [extensions spec](../extensions/spec.md#the-github-pin-tier---github)). `--url` is the explicit third-party trust act (https, or plain http to the loopback interface — no signature exists to check, so the transport is the act's one leg of integrity; any other URL is a usage error before any fetch); `--from DIR` the local-directory one (offline, CI, air-gapped: the directory is the trust act, the posture of `pull --from`; the executable must resolve inside it, an intermediate-directory symlink is a refusal), and `--from URL` the remote loose-files one (https, or plain http to the loopback interface, refused before any fetch: the URL names the manifest — a last path segment ending in `.json` — or a path `extension.json` is appended to, and the executable is fetched from the manifest's own folder or a relative subfolder of it, never above it — the escaping-executable refusal fires before the executable fetch; a pasted `github.com/.../blob/...` or `/tree/...` URL is rewritten to its `raw.githubusercontent.com` form first; third-party tier, the URL recorded as named). Install = verify, unpack into a staged sibling (the decompressed stream capped at 512 MiB at the read itself — a compressed bomb refuses before any member parses), run every load refusal (manifest decode, an empty or escaping executable, protocol, name collision), write the provenance marker, then rename into place — never a silent fetch, and a failed install leaves no residue |
| `extension list [--available \| --trust]` | `extensions` (`--available`: `extension-install`) | | Print the installed set — name, version, tier, source, for command and codec packages alike — from the local registry and provenance markers: offline, dependency-free, never a fetch (ADR-0431 §9). An unmarked package (copied in, no marker) lists `unmarked`. `--available` prints the channel's catalog instead — one row per non-hidden package: name, newest version, protocol, installed; offline it fails closed with exit 1 naming the index URL and the network cause. `--trust` (ADR-0449) prints the recorded GitHub pins instead — name, repo, tag, commit, asset SHA256 — from `$XDG_CONFIG_HOME/relate/extensions-trust.json`; the two flags are mutually exclusive |
| `extension remove <name> [--forget-pin]` | `extensions` | | Remove the installed package (ADR-0431 §3). The provenance marker is required: a foreign or unknown directory is a refusal naming what it found. `--forget-pin` (ADR-0449) also clears the name's recorded GitHub pin; without it the pin outlives the package, so a reinstall is still compared against it. There is no `--force` |
| `extension check <dir>` | `extensions` | none | Run the package directory `<dir>` through the mount's six stages (ADR-0429 §6, ADR-0447) — `manifest`, `executable`, `spawn`, `initialize`, `notifications/initialized`, `tools/list` — (a `kind: codec` package runs `manifest`, `executable` and its `relate-codec/1` `initialize` handshake, ADR-0834) printing one line per stage and stopping at the first failure, then one advisory line on the package's recorded GitHub pin: `approved`, `drifted`, or `not from a GitHub source` (ADR-0449; the pin line never changes the exit code). It **starts the package's own executable** (stages 3-6) as the calling user, with no sandbox, so check only a package you would run. It opens no store (no `--database`; the verb takes no flags), writes nothing, runs no tool and fetches nothing, so it is the pre-install contract gate. Exit **2** for the package's declaration and contents (stages 1-2), **1** for what it does when run (stages 3-6), **0** when it would mount. See [the extension verbs](../extensions/spec.md#verbs-and-lifecycle) |
Both `skill` actions also accept:

| Flag | Default | Meaning |
| --- | --- | --- |
| `--agent NAME` | all detected agents | Scope the action to one agent (case-insensitive) |
| `--force` | `refuse` | Clobber `<skills dir>/relate` even when the command would otherwise refuse it (install: an unmarked, unrecognizable dir; remove: any unmarked dir) |

Every agent's detect and skills directory is home-relative (`~/.claude`,
`~/.claude/skills`, …; OpenCode's sits under `$XDG_CONFIG_HOME` when it is
absolute, falling back to `<home>/.config`), on Windows as on macOS and Linux. The home directory is
`$HOME` when set, non-empty and absolute (a relative value names no base, so no
path depends on the working directory; on Windows a driveless value such as
`/c/Users/u` names no base either, since it resolves against the current
drive), else an absolute `%USERPROFILE%`. A
value holding a `..` component names no base either, in every tier (CWE-22:
no home-relative write is steered outside the directory the variable appears
to name). A base that is itself a symlink is resolved to its target, which
must pass the same rules; a dangling link names no base. Links earlier in the
path, such as macOS `/var`, are left as written. Stock
PowerShell and `cmd` on Windows set no `$HOME`, so there `relate skill install
--agent claude-code` writes under `%USERPROFILE%\.claude\skills\relate`. A
POSIX-style shell (Git Bash, MSYS2, Cygwin) sets `$HOME`, which keeps
priority. With neither set, no agent resolves.

`skill install` writes `<skills dir>/relate/.relate-installed`, the
ownership marker that proves the directory was created by relate. The
marker check does not follow symlinks: only a real regular file counts, so a
symlinked marker is never trusted. A destination is replaceable **without**
`--force` when it is any of:

- **missing** — the destination does not exist (`NotFound`), so it is safe to
  create fresh. An unreadable or otherwise-uninspectable destination is **not**
  missing: any metadata error other than `NotFound` is refused without
  `--force` (fail closed, matching ADR-0261's `Foreign` classification);
- **marker-owned** — `<dest>/.relate-installed` is a real regular file; or
- **a recognizable relate bundle** — no marker, but `<dest>/SKILL.md` is a
  regular file whose YAML frontmatter declares `name: relate` **and**
  contains a `version:` line. The version value may be a concrete version or
  the `{{VERSION}}` placeholder; either counts as a machine-written bundle.

Any other existing destination — a user-authored or third-party directory, a
`SKILL.md` declaring `name: relate` with no `version:` line, or a symlinked
`<skills dir>/relate` — is refused: `skill install` exits 1, leaves the
directory untouched, and prints
`Error: skill: refusing to touch <dest>: no .relate-installed marker present (directory was not created by relate); pass --force to override`
to stderr.

`skill list` and `skill check` (ADR-0242) are read-only: `--force` is a usage
error on them. `skill list` prints one line per target agent —
`<name>: <installed|installed (legacy bundle)|not installed|foreign (not
managed by relate)> (<path>)`. `skill check` compares every installed
bundle (Owned or Legacy) against the bundle embedded in the running binary,
`SKILL.md` against its version-stamped form: a missing, differing, or extra
file prints a `missing:`/`differs:`/`extra:` line under a `<name>: drifted`
heading and the command exits 1; a clean bundle prints `<name>: up to date`
and a not-installed or foreign destination is reported but is not drift.
Both accept `--agent NAME` (unknown name exits 2).

`agent-context [COMMAND]` (ADR-0242) prints the compact discovery readout for
agent harnesses, rendered from the same command-descriptor table as `--help`,
so the two cannot drift. With no argument: the binary version, one line per
compiled-in command, the query-run flag names, and the exit-code table. With
a command word (`update` resolves to `upgrade`): that command's synopsis,
flags, and examples. Output is always compact text. An unknown word or extra
argument exits 2 with the `agent-context` usage line and a `--help` hint.

In a build with the `bolt` feature, `agent-context serve` lists the Bolt example
(`--bolt 7687 --bolt-identity Neo4j/5.26.0`) with the one-line note that the
official Java and Python drivers reject a server agent not starting with `Neo4j/`;
the note and the example are the same source as the `serve --help`
`--bolt-identity` entry.

```bash
relate agent-context
relate agent-context query
```

`skill remove` is stricter: with no replacement bundle to fall back on, it
removes only a marker-owned directory, and refuses any unmarked destination with
the same exit 1, untouched directory, and error. `--force` explicitly clobbers
any destination on either command. `--agent NAME` and `--force` may appear in
either order.

`skill install` writes the bundle into a sibling `.relate-stage-*` temp
dir inside the skills dir and then atomically renames it into place, so a
concurrent reader never sees a half-written bundle. Stale `.relate-stage-*`
dirs left by a crashed install are swept at the start of the next install.

`upgrade` (and its `update` alias) takes two flags:

| Flag | Default | Meaning |
| --- | --- | --- |
| `--yes` | off | First-install consent: with no detected agent carrying the skill, install it without asking; installed bundles update regardless, and a mixed set's missing agents are never touched by it (ADR-0261, ADR-0632) |
| `--check` | off | Report current-vs-latest only; download and modify nothing — the skill step never runs |

`upgrade` reads the latest release from the static `releases.json` published
on the project website
(`https://relatedb.ai/releases.json`, ADR-0250 §1) — the
metadata request never touches the GitHub REST API — then downloads the
platform binary together with the `SHA256SUMS` manifest and its detached
`SHA256SUMS.sig` signature. The `SHA256SUMS` request doubles as the route
probe (ADR-0358): it first tries the direct release-download route
`https://github.com/relatedb/relate/releases/download/{tag}/{asset}`
(`{tag}` is the document's exact tag, leading `v` included; `{asset}` is an
exact name from the release's `assets` list, which must carry the platform
binary, `SHA256SUMS`, and `SHA256SUMS.sig` or the command fails closed). A 2xx
probe serves all three assets from that route and makes no GitHub API request
at all — the tokenless path once the repository is public. A **404** on the
probe with `GITHUB_TOKEN` set prints one `note: …` stderr line and falls back
to the authenticated GitHub API asset route: the release-tag lookup
`GET https://api.github.com/repos/relatedb/relate/releases/tags/{tag}`
resolves the three asset ids, then each asset is downloaded from
`GET https://api.github.com/repos/relatedb/relate/releases/assets/{id}`
with `Accept: application/octet-stream` and the bearer token. A 404 on the
probe **without** a token aborts with one `Error: upgrade: …` line that keeps
the `GET {url}: http status: 404` text and names `GITHUB_TOKEN` plus the
documented reinstall one-liner
(exit 1, nothing downloaded, nothing modified); any other probe failure —
403, 5xx, a network or read error — aborts exactly as the direct route always
did, because only the typed 404 status triggers the fallback. Both route bases
are overridable through the dev/test seams `RELATE_RELEASE_DOWNLOAD_URL`
and `RELATE_GITHUB_API_URL` ([Environment](#environment)). `upgrade`
authenticates the manifest, then checksum-verifies the binary against it and
atomically replaces the running binary (macOS/Linux only). On Windows a
running `.exe` cannot replace itself, so `upgrade` exits 1 before any network
request with one `Error: upgrade: self-upgrade is not supported on Windows …`
line naming the PowerShell installer one-liner,
`powershell -ExecutionPolicy ByPass -c "irm https://relatedb.ai/install.ps1 | iex"`
(ADR-0586). On a Windows build, every other reinstall pointer `upgrade` prints
names that one-liner too, instead of `install.sh`'s. `upgrade --check`
downloads and replaces nothing, so it runs on every platform. It prints
`current version:` and `latest release:`, then either
`relate is up to date` or the advice. The advice is
``upgrade available: run `relate upgrade` to install X.Y.Z`` where the replace
is supported, and `upgrade available: X.Y.Z; <the platform's refusal>`
elsewhere, so it never advises a command that would refuse.

A **package-managed install** is never replaced. A package manager that
ships relate writes `.relate-package-managed` beside the real binary — a
regular file holding JSON `{"manager": "<kebab-case id>", "upgrade": "<the
command the user runs>"}`, both required non-empty strings; unknown fields
are ignored, so a new package manager needs no relate release — and exposes
that binary on `PATH` by symlink (Homebrew's keg `bin/relate`, deb/rpm's
`/usr/lib/relate/relate`). `upgrade` resolves `current_exe()`, canonicalizes
it (macOS returns the invoked `PATH` symlink; Linux already resolves), takes
its parent directory, and tests `<dir>/.relate-package-managed`: only
`NotFound` is an unmanaged install — a regular file, a symlink, a directory,
or an uninspectable entry is package-managed (fail closed, symlinks never
followed, only a regular file's content is read). The gate runs first in both
modes, before the platform gate, the `GITHUB_TOKEN` read, and any request: a
plain `relate upgrade` on such an install exits 1 with one line `Error:
upgrade: relate was installed by <manager>; upgrade it with: <upgrade>` (a
malformed marker: `Error: upgrade: relate is package-managed; marker <path>
is unreadable/invalid: <e>`), replaces nothing, and runs no skill refresh;
`upgrade --check` still reads `releases.json` and reports current-vs-latest,
but its advice line is `upgrade available: X.Y.Z; relate was installed by
<manager>; upgrade it with: <upgrade>`. Writing the marker is the only
cooperation a package manager owes — relate only reads it, and it is a
convention, not a security control (whoever can write the binary's directory
can replace the binary anyway). Unmanaged installs write no marker: the curl
installers' `$HOME/.local/bin/relate` and
`%LOCALAPPDATA%\Programs\relate`, and a manual copy, are all unmanaged and
self-replace exactly as before; copying a package's binary without its
sibling marker also yields an unmanaged install. `distribution/install.sh`
and `distribution/install.ps1` apply the same rule to their own target —
resolving the target's symlinks first — and refuse with the same sentence,
so neither overwrites a package-managed binary.

The signature is an OpenSSH SSHSIG
(`ssh-keygen -Y sign`) over the exact `SHA256SUMS` bytes, in the namespace
`relate-release`, made with the Ed25519 release key whose public half is
pinned in the binary; it is never fetched from the release (ADR-0115). The
verification runs **before** the manifest is parsed or any checksum is
compared, and it **fails closed**: a missing `SHA256SUMS.sig` asset, a
malformed or invalid signature, a signature made by the wrong key, a namespace
mismatch, or a tampered `SHA256SUMS` all abort with an `UpgradeError` and exit
1 before the running binary is touched — there is no warning-only or
"signature optional" path. The `ssh-key` crate performs the verification.

The signed bytes carry the release version (ADR-0457): the first line of
`SHA256SUMS` is `# relate-release-version: vX.Y.Z`. After the signature
verifies and **before** the binary download, `upgrade` requires that value to
equal the tag `releases.json` named. A mismatch — including a validly signed
older manifest replayed for a newer release — aborts with an `UpgradeError`
naming both versions (exit 1, nothing downloaded past the manifest, the
running binary untouched). A manifest with no header predates the field; it
is accepted with one `warning: …` stderr line only when the requested version
is at or below **v0.14.0** (the last headerless release), and rejected above
that. The legacy window is fixed, never extended. `install.sh` applies the
same rule against the tag resolved from `releases.json` (ADR-0571), whose
three assets it downloads over the direct release route — no GitHub API
request, no token (ADR-0585).

The four success sites are the `--check` upgrade-available report
(``upgrade available: run `relate upgrade` to install <latest>``), the
`--check` up-to-date report, the plain `upgrade` up-to-date report
(`relate <current> is up to date (latest release: <latest>)`), and the
completed replace. No success site prints anything after its status line,
and no failure path prints a status line.

After a successful replace, `upgrade` refreshes the installed skill
bundle (ADR-0261, scoped by ADR-0632). It pre-flights each detected agent's
`<skills dir>/relate` and classifies it:

- **Missing** — the directory is absent (`NotFound`). An unreadable directory
  is **not** Missing: any metadata error other than `NotFound` classifies it
  as Foreign (fail closed).
- **Owned** — `<dir>/.relate-installed` exists as a regular file;
  symlinks are not followed, so a symlinked marker does not count.
- **Legacy** — no marker, but `<dir>/SKILL.md` is a regular file whose YAML
  frontmatter declares `name: relate` **and** contains a `version:` line
  (a v0.7.0-era or hand-copied relate skill). The version value may be a
  concrete version or the `{{VERSION}}` placeholder from a pre-injection build.
- **Foreign** — the directory exists but is neither Owned nor Legacy; this
  includes a symlinked destination, a directory carrying only a symlinked
  marker, and a `SKILL.md` that declares `name: relate` with no `version:`
  line.

**Installed = Owned ∪ Legacy.** The refresh then behaves as follows
(ADR-0632: the installed set is the user's curation — `upgrade` maintains
it, never expands it):

- **Installed (Owned or Legacy)** — auto-updates with **no prompt**: one
  plain `skill install` spawn (no `--force`) when **every** non-foreign
  target is installed; the child adopts a recognized Legacy bundle on its
  own, re-validating ownership in the process that replaces the directory.
- **Missing targets in a mixed set are left untouched** — when at least
  one detected target is installed, the refresh spawns
  `relate skill install --agent <name>` per installed target and prints
  nothing about the missing ones: no prompt, no install, no hint, `--yes`
  included.
- **Nothing installed anywhere (all targets Missing)** — the first-install
  consent matrix: an interactive run asks
  `Install the relate skill? [Y/n] ` (empty input means yes) before
  installing; `--yes` installs without asking; a non-interactive run
  without `--yes` prints `run: relate skill install` and installs
  nothing.
- **Foreign is never overwritten** — each Foreign target is reported with
  `note: {path} is not a recognizable relate skill (no .relate-installed marker, and SKILL.md does not declare name: relate with a version line); leaving it untouched`
  followed by
  `to replace it with the relate skill bundle, run: relate skill install --force`.
- **Per-agent spawns whenever scoping requires it** — a Foreign target
  coexisting, or a mixed installed/missing set, falls back to one
  `relate skill install --agent <name>` spawn per target of its partition
  (no `--force`), so an install never reaches a Foreign dir or a missing
  agent the plan did not decide.

The upgrade exit code stays **0** on every post-replace path: a failed or
skipped skill install warns but never undoes the binary upgrade.
`skill install` adopts a recognizable relate bundle on its own, so the
refresh spawns no `--force` and the user-invoked command shares the same
recognizer; `skill remove` keeps the strict marker refusal above. `--check` is
read-only — it reports the current version against the latest release and
changes nothing on disk:

```bash
relate upgrade --check
```

The document must carry `schema_version` 1 and a `latest` release object whose
`tag` is `v` plus an `X.Y.Z` numeric triple; unknown keys are ignored at every
level, so the website schema can grow without breaking older CLIs. Three
outcomes are defined (ADR-0250 §4):

- **Missing** — any non-2xx response (including 404) or a network failure
  fetching the URL aborts with one `Error: upgrade: …` line on stderr naming
  the URL and pointing at the documented reinstall one-liner, and exit 1.
- **Malformed** — invalid JSON, a missing or mistyped required key, a
  `schema_version` other than 1, a `latest.tag` that is not `vX.Y.Z`, or
  `latest: null` (no stable release published) aborts the same way, before any
  asset request.
- **Stale** — a `latest` that is not newer than the running binary is not an
  error: it prints
  `relate <current> is up to date (latest release: <latest>)` and exits 0.
  There is no downgrade path.

In all three cases nothing is downloaded or modified, and there is no retry,
no on-disk cache, and no API fallback for the metadata request itself — not
even when `GITHUB_TOKEN` is set; the asset-route fallback above applies only
to the asset download, after a valid document was read. The metadata request
never carries an `Authorization` header (ADR-0250 §5).

`extension install`'s flags (ADR-0431 §3, ADR-0449):

| Flag | Default | Meaning |
| --- | --- | --- |
| `--github REPO@TAG\|@SHA` | (none) | The commit-pinned GitHub tier: `REPO` is `owner/repo`, then `@` a release tag or a full 40-hex commit SHA. An untagged repository is a usage error (a moving target), as is any other shape. Resolution (the REST API's commit and release-tag lookups) records the tag's commit and the platform asset's SHA256; the first install approves that pin (also recorded in the per-user trust store), and a moved tag or changed asset refuses before any fetch unless re-approved. Mutually exclusive with `--url` and `--from` |
| `--re-approve` | `false` | With `--github`: re-approve whatever the pin resolves to now, replacing a recorded pin that moved. The new asset must verify against its resolved SHA256 first. Mutually exclusive with `--approve` |
| `--approve SHA` | (none) | With `--github`: re-approve only a resolution whose commit is exactly `SHA` (a full 40-hex commit); any other resolution refuses. Requires `--github` |
| `--url URL` | (none) | The third-party trust act: install the tarball at `URL` — https, or plain http to the loopback interface (no signature exists to check, so the transport is the act's one leg of integrity; any other URL is a usage error before any fetch). Mutually exclusive with `--from` (a usage error names both) |
| `--from DIR\|URL` | (none) | The local-directory trust act (`DIR`): install the unpacked package directory (`extension.json` plus the executable) — no network, no signature, the posture of `pull --from`. The executable must *resolve* inside `DIR` (an intermediate-directory symlink is a refusal, canonicalize + containment). The source directory is left untouched. The remote form (`URL`, https or plain-http loopback, a usage error otherwise before any fetch): the URL names the manifest itself (a last path segment ending in `.json`) or a path `extension.json` is appended to; the executable is resolved against the manifest's own folder — the same folder or a relative subfolder, an escaping path (`..`, absolute) is a refusal before the executable fetch. A `github.com` `blob`/`tree` URL is rewritten to its raw-content form before any fetch; a GitHub page that names no content (a bare repository URL, a blob/tree URL stopped at the verb) is a usage refusal before any fetch, naming the form that works. Third-party tier; provenance records the URL as named |
| `--version V` | newest listed | Select channel version `V` exactly (an unlisted version refuses naming the listed ones). A usage error beside `--github`/`--url`/`--from`: the named source already determines the version |
| `--force` | `refuse` | Clobber a foreign target directory — one without the provenance marker — only. Never a name collision, never another tier's marked install |

`extension init`'s flag:

| Flag | Default | Meaning |
| --- | --- | --- |
| `--lang L` | `py` | The template language, a closed vocabulary: `sh`, `py`, `ts` or `rust`. An unknown value is a usage error naming the value and the vocabulary. `sh` inlines the canonical bash kit, `py` and `ts` generate the transport and a minimal client as source, `rust` writes a crate whose `main` is the wire kit's `serve` — none of them needs a published client dependency |

`extension check <dir>` takes **no flags**: the directory is the whole
invocation, and there is no store flag — the verb opens no store, so
`-d`/`--database` is an unexpected argument (exit 2), never a target. A
clean run's closing pin line reads the package's provenance marker and the
per-user trust store, all local: it is a report, not a stage, and it leaves
the exit code alone.

`-h`/`--help` in the tail prints the `extension` page, the pre-scan every
compiled-in command's tail gets.

Every install writes `<package>/.relate-provenance.json` beside the
manifest — the tier (`first-party` / `github-pin` / `third-party` / `local`)
and the source reference (the channel tag, `repo@tag`, the URL, or the
directory path); a `github-pin` marker also carries the resolved pin
(`repo`, `tag`, `commit`, `assetSha256`).
`extension list` reads it; `extension remove` requires it. The trust ladder
(ADR-0431 §7, ADR-0449): a first-party package verifies automatically
against the same signing root `upgrade` verifies (the one pinned Ed25519
SSHSIG key, namespace `relate-release`, never fetched); a `--github`
install records the tag's commit and the platform asset's SHA256 in the
per-user trust store (`$XDG_CONFIG_HOME/relate/extensions-trust.json`,
keyed by extension name) — the first install is the approval, `extension
list --trust` inspects the records, and a moved tag or changed asset refuses
before any fetch unless `--re-approve`/`--approve SHA` re-approves it
(`remove --forget-pin` clears a record; a plain `remove` keeps it); a
`--url` install is the explicit third-party act — the one loud install line
names the package, its version, and the URL it came from, and `extension
list` shows the tier, so a third-party install is never mistaken for a
first-party one; a `--from DIR` install is the explicit local act (a `--from URL` install is the third-party one: same transport gate, the URL recorded as named). Third-party can never shadow a reserved
word or an installed package of any provenance: the name checks refuse
before anything is unpacked into place, naming both sides, and a marked
install of the same name replaces cleanly only within its own tier (reinstall
or version change — there is no `extension upgrade` verb); across tiers an
explicit `remove` is required. The channel index and signature are read from
`https://relatedb.ai/extensions.json` (+ `.sig`, the
same website origin as `releases.json`, no `Authorization` header), overridable
through `RELATE_EXTENSIONS_JSON_URL` ([Environment](#environment));
tarball downloads ride the same probe-then-fallback routes as `upgrade`
(`RELATE_RELEASE_DOWNLOAD_URL`, `RELATE_GITHUB_API_URL`,
`GITHUB_TOKEN`). Exit codes (ADR-0431 §3): flag problems and manifest
problems — a reserved-word package name, an unknown kind, a protocol the host
does not speak, an escaping executable — exit **2**; name-resolution,
environment, network, verification and unpack failures (unknown package,
unlisted version, missing platform row, signature failure, checksum
mismatch, a contract-violating tarball member, a collision with an installed
name, a foreign directory, offline catalog) exit **1**.

The unpack contract (ADR-0431 §2): the tarball is a gzip'd ustar archive
holding exactly the package directory — `extension.json` and the executable,
regular files only, the executable landing with its exec bit from the member
mode (every member's mode masked to `0755`: no setuid, setgid or sticky bit,
and no group or other write bit, lands). No symlinks, no hardlinks, no device nodes, no pax or GNU extension
members, no duplicate members, no paths that escape the package directory,
and no members the manifest does not account for — each is a loud refusal
naming the member. A failed install leaves no residue: the package is staged
into a `.relate-stage-*` sibling and renamed into place only after every
check passes, and the registry's discovery skips (the next install sweeps)
staged siblings a crash left behind.

```bash
# offline, CI, and air-gapped: a package directory is the trust act
relate extension install git-to-graph --from /pkgs/git-to-graph
# the signed first-party channel (fetch, verify, unpack, check)
relate extension install git-to-graph
# what the channel offers, and what is installed
relate extension list --available
```

`telemetry on|off` persists the `telemetry` key in
`<config>/relate/config.json` (`$XDG_CONFIG_HOME/relate/` when
`$XDG_CONFIG_HOME` is set, non-empty and absolute — a relative or empty
value, or one holding a `..` component, is treated as unset, as for every
base — otherwise
`~/.config/relate/`, otherwise `%APPDATA%\relate\`, finally
`%USERPROFILE%\.config\relate\` — the Windows bases ADR-0545 §6 adds)
and prints a confirmation with the config path. `telemetry off` is one
ordered transition: the run disarms its own telemetry pipeline before
persisting, so it neither transmits nor records anything of its own,
and it removes any pending spooled events (see
[Usage metrics](#usage-metrics)) — turning telemetry off means no
further transmissions, the pending ones included. `telemetry status`
prints
`<enabled|disabled> (<layer>)` where the layer that decided the effective
state is `default`, `config file`, `RELATE_TELEMETRY`, or
`DO_NOT_TRACK`. Exit codes: 0 on success, 1 when no config directory
resolves or the write fails, and 2 for a bare verb, an unknown action, or
extra arguments — printing the `telemetry` usage line and a `--help` hint, the
hand-rolled parser's usage-error convention
([Help and usage errors](#help-and-usage-errors)):

```bash
relate telemetry status
```

### Feedback reports

Feedback has two surfaces (ADR-0588 §3), one per mode, and each mode's
top-level help lists only its own. The mode is the CLI's agent-mode
resolution (ADR-0407): a person's run has the human surface, an agent-mode
run has the agent surface. The absent surface's word is an unknown command —
`Error: unknown command: <word>` on stderr, exit 2 — whose one-line hint
names the other surface and that the grant is managed by a person at a
terminal.

`relate feedback` is the person's channel. It files a public GitHub issue
through the repository's prefilled new-issue form
(`https://github.com/relatedb/relate/issues/new`): the command prints the
URL and opens it in the default browser (exit 0). No request is made from
the command and nothing is sent; nothing leaves the machine until the person
submits the form, where they can still edit everything.

The issue text is the positional `TEXT` (multi-line allowed) or its explicit
`--observed` spelling; giving both is a usage error. The title is derived:

- more than one line: the first line is the title and the remainder the
  body;
- one continuous line: the title is the first 80 characters cut back to the
  previous whitespace boundary (a single word longer than 80 characters is
  cut at 80), and the body carries the **full** text, so a cut title never
  loses content.

`--category NAME` prefixes the title and defaults to `friction`;
`--expected TEXT` when given is appended to the body. The surface has no
byte caps and no redaction: GitHub's own limits govern and the person edits
the form before submitting. A body large enough to push the URL past a
browser's practical length is still printed and opened whole; the browser or
GitHub may refuse the length.

The action words are always actions: `relate feedback enable` grants the
agent channel and `relate feedback disable` revokes it. To file an issue
whose text is literally `enable` or `disable`, pass it with `--observed`. A
bare `relate feedback` prints the standing state — `feedback enabled until
<RFC3339> (<destination>)`, or `feedback disabled (<reason>)` where the
reason is `not enabled`, `declined`, or `authorization expired` — then the
synopsis. The telemetry ladder (`DO_NOT_TRACK`, `RELATE_TELEMETRY`, the
config key) governs automatic usage metrics only and never appears here.

`enable` needs a terminal: on a piped stdin it refuses (exit 1), because the
grant is a person's act, not a script's. It resolves the destination the
reports would use, prints one line naming that destination and the 30-day
window, then records the grant in the `feedback` object of
`<config>/relate/config.json`. A `RELATE_FEEDBACK_ENDPOINT` the endpoint
policy refuses, or a run that resolves no destination at all, is reported on
stderr and records nothing (exit 1). The grant ask (ADR-0588 §3, revised) is
one line at a person's terminal, default **yes**, naming the destination
family (`Mixpanel`) and the 30-day renewal, in two shapes: the first bare
`relate feedback` that finds no grant and no recorded decline asks once per
install (the first-run-notice claim pattern); the `skill install` and
`relate upgrade` surfaces ask once per 30-day window — a decline or a lapsed
grant is asked about again once the last ask is older than the window — so
the question resurfaces near a grant's end rather than never. An opted-out
telemetry ladder suppresses every ask. The answer is fail-closed: an empty
answer or an explicit `y`/`yes` grants, and any other answer (`n`, `no`,
anything unrecognized) is recorded as the decline. A run that resolves no
destination asks nothing, so the question is not spent; an answer that
cannot be written is reported on stderr (exit 1), leaving the ask for the
next run. `disable` clears the record and later agent reports refuse.

`relate agent-feedback` is the agent's channel: one structured report under
the person's standing grant. It never prompts; without a live grant it
refuses with `not_enabled` (exit 1): one `Not sent: …` verdict, then the single
next step, naming `relate feedback enable` (30 days per grant) and the
install/upgrade ask. With a
grant it sends through the pipeline and prints one compact JSON outcome
document on stdout: `outcome` (`sent`, `skipped`, `rejected`, `failed`,
`unknown`), `reason`, `message` (one plain sentence: whether the report went
out and the next step; also printed to stderr), `request_id`, `report_id`,
`elapsed_ms`, `violations`, `dropped_fields`, `payload` (only when sent), and
`receipt_path`. `sent` means the sink confirmed the event at ingest; it can
take a few minutes to show in the maintainers' dashboard. Its flags:

| Flag | Default | Meaning |
| --- | --- | --- |
| `--category NAME` | `friction` | `friction`, `unclear_error`, `unexpected_behavior`, or `missing_capability`; an unknown value is a local `invalid_input` rejection |
| `--expected TEXT` | required | What you expected; non-blank, at most 255 bytes (a longer value is rejected, never truncated) |
| `--observed TEXT` | required | What actually happened; the same rules as `--expected` |
| `--command PATH` | unset | The CLI command path; kept only when it names a visible command, else dropped and named in `dropped_fields` |
| `--error-code CODE` | unset | The CLI error code; kept only when it names a nonzero row of the [query-run exit-code table](#query-run-errors) (`fatal_error`, `usage_error`, `conflict`, `validation_error`, `timeout`), else dropped and named in `dropped_fields` |
| `--model MODEL` | unset | The agent model label: lowercase, at most 40 characters, a provider prefix or an `o<digit>` family name; else dropped and named in `dropped_fields` |
| `--request-id UUID` | generated | A lowercase UUIDv4 request id; an invalid value is a violation and a fresh id is used. The same id can be resent after `failed` or `unknown` |

A report is free text; only the validated, redacted payload leaves the
machine, and a locally rejected report never records its text. URLs, emails,
host names, IP addresses, file paths, data filenames, secrets, Cypher and
pasted output are rejected whole — a port-less token in a known procedure
namespace (`apoc.…`, `gds.…`, `db.ontology.…`) is an identifier, not a host
name, while a token carrying an explicit port is always assessed as a host
(`gds.prod.internal:7687` is a host); the one exception is a documentation link
to this project's own docs or repository, by path (`relatedb.ai/<path>`,
`github.com/relatedb/relate/<path>`), or to the Neo4j Cypher manual
(`neo4j.com/docs/`). A bare host URL with no path (`relatedb.ai`,
`github.com/relatedb/relate`) is refused. `DO_NOT_TRACK` and the telemetry
opt-out ladder do not gate the send: the person's grant alone does
(ADR-0728). The report's sender-owned fields — `schema_version`,
`surface`, `cli_version`, `os`, `os_arch`, `invoker` (`agent`, `script`, or
`human`) and the agent harness label — are never taken from the flags. The
agent surface exits **0** for `sent` only, **1** for `skipped`, `rejected`,
`failed`, `unknown`, and the `not_enabled` refusal, and **2** for a usage
error (a missing required flag or an unknown flag). The person's surface
exits **0** for a filed issue or a printed state, **1** when `enable`
refuses, and **2** for a usage error. Every rejection and send attempt the
agent surface reaches appends one line to `feedback-receipts.jsonl` in the
config directory. Both commands are built into every bundle (ADR-0588 §5).

```bash
relate feedback enable
relate feedback "the info command printed help instead of the version"
relate feedback --category unclear_error --observed "it printed help instead" \
  --expected "the version"
relate feedback disable

# In agent mode, after the person's grant:
relate agent-feedback --category unclear_error \
  --expected "the info command to print the version" \
  --observed "it printed help instead" --command info
```

### The agent-mode error hint

An agent-mode run's diagnostics carry the feedback pointer: one line on
stderr, exactly once per process, after the first failing diagnostic (a
success or notice announcement never spends it). The line is prefilled and
grant-aware (ADR-0588 §3, revised):

- **a live grant**: the report-first instruction — draft one sentence each
  for `--expected` and `--observed` (no secrets, hosts, paths, Cypher, or
  pasted output), show the person, send only after their approval — with the
  prefilled command `relate agent-feedback --category unclear_error
  --command <word> [--error-code <code>] --expected "..." --observed "..."`,
  where `<word>` is the failing run's command and `<code>` its classified
  error code (both closed-set values the CLI itself owns; a value outside
  `visible_commands()` or the nonzero exit-code table is dropped, never
  echoed);
- **no grant, an expired one, or a recorded decline**: the pointer names the
  person's `relate feedback enable` and never tells the agent to draft a
  report it cannot send.

The same pointer shape rides `relate agent-context` (its `Feedback:` block
carries the synopsis and the report-first instruction) and the agent-mode
top-level `--help` (one footer line; a person's run has neither).

See the [executable feedback example](examples/feedback.md).

`pull` runs a shape query against Neo4j or Aura over HTTP Query API v2 and
streams the returned nodes and relationships into `DATABASE` in batched
UNWIND materialization (ADR-0155), with one checkpoint at the end
(ADR-0158). `--query` is required: inline Cypher, a `;`-separated statement
list, a file path, or `-` (stdin); every statement must `RETURN` graph
elements, and all statements share one load (a later statement's rel
endpoints resolve through nodes an earlier statement created). `pull`
refuses a non-empty destination (ADR-0158): the identity map is load-scoped
memory, so a re-pull is never a merge. `--from` is a `KEY=VALUE`
env file (`NEO4J_URI`, `NEO4J_USERNAME`, `NEO4J_PASSWORD`, optional
`NEO4J_DATABASE`); omit it to use those process environment variables
(`NEO4J_USER` is an alias of `NEO4J_USERNAME`). `--param` binds source-query
parameters. `NEO4J_URI` must name a Query API origin, never a Bolt endpoint:
`http://` / `https://` URIs are used as-is
(`http://host:7474`, `https://host:7473`). A Bolt URI resolves through
ordered candidate origins (ADR-0633) — the request layer tries each
until one answers: a Bolt `neo4j://host:7687` / `bolt://host:7687` URI
tries `http://host:7474` then `http://host` (port 80), and a TLS Bolt
`neo4j+s://host:7687` URI (also `neo4j+ssc`, `bolt+s`, `bolt+ssc`; the
7687 port may be omitted) tries `https://host:7473` then `https://host`
(port 443) — the server's own port first, the generic web port as the
proxied fallback. Any HTTP answer selects an origin (a `401` proves it
is the Query API); a failure that proves the request never left the
client (a refused or unreachable connection, an unresolved host, a
connect timeout) advances; every other failure — a timeout, a reset
connection, a TLS or protocol error — may mean the server applied the
request, so it fails the pull instead of being retried, never
duplicating a non-idempotent write; every candidate failing undelivered
is one error naming each origin tried. An Aura
`neo4j+s://<id>.databases.neo4j.io` URI resolves as
`https://<id>.databases.neo4j.io` (any bolt port stripped). A Bolt URI
naming an explicit non-default port does not map on any other host (an
Aura host strips it), and neither does a
plaintext Bolt URI for an HTTPS-only Query API such as the hosted
demo's `https://demo.neo4jlabs.com:7473` — its TLS Bolt form
`neo4j+s://demo.neo4jlabs.com:7687` does map — so pass the `http(s)`
Query API origin instead.

Plaintext Basic auth is refused off-loopback: when the resolved Query API URL
is `http://` to a non-loopback host, `pull` fails before any network call with
an error naming `--allow-plaintext` (ADR-0122). Loopback origins (`localhost`,
`127.0.0.0/8`, `::1`) are allowed silently, and `https://` origins are never
refused. `--allow-plaintext` (default off) opts in and instead prints a
prominent warning naming the plaintext host; the spelling matches
`relate-bolt` (ADR-0109). The flag is also summarized in the
[lifecycle command table](#lifecycle-commands).

`--database` must be a directory or `.rl` bundle — `:memory:` is
rejected. `pull` works with either snapshot codec and does not need the
`parquet` feature; a new store gets the build's default codec (Parquet
with the feature, else JSON). No pull-identity map is persisted (ADR-0158):
the map is load-scoped memory for the pull, Parquet checkpoints write no
`pull-identity/` object and no `pull_identity_path` manifest key — a legacy
key in an old manifest is ignored on read and dropped on the next write —
and JSON checkpoints write no inline `graph.json` `pull_identity` field.
Identity WAL operations replay with their graph commits.

After the data stream completes, `pull` carries the source schema into the
pulled store (ADR-0201): it fetches `SHOW CONSTRAINTS` and `SHOW INDEXES`
from the source and replays each row as a standalone
`CREATE … IF NOT EXISTS` statement. Uniqueness, existence, node/relationship
key, and property-type constraints map to their `REQUIRE … IS UNIQUE` /
`IS NOT NULL` / `IS NODE KEY` / `IS RELATIONSHIP KEY` / `IS TYPED` forms;
`RANGE`, `TEXT`, and `POINT` indexes map to `CREATE [TEXT|POINT] INDEX`.
Constraint-backing indexes (non-null `owningConstraint`), non-`ONLINE`
indexes, and `LOOKUP` indexes are filtered out; `FULLTEXT` and `VECTOR`
indexes and unrecognized constraint kinds are skipped with a stderr note and
counted — schema replay never fails a pull. On success it prints
`pulled N new / M reused nodes, P new / Q reused rels (+ C constraints, I indexes; S schema skipped) to PATH`. Exit codes:
0 on success, 1 on runtime/network/engine failure, 2 for missing
`--query` / `--database`, `:memory:`, unknown flags, or a pre-verb rider
— an access flag or a query takes the shared refusal (a read-only fence
must not silently vanish on a command that writes), and a store flag
gets the redirect naming the post-verb spelling — printing the `pull`
usage line and a `--help` hint
([Help and usage errors](#help-and-usage-errors)). `NEO4J_URI` errors never
echo the raw URI: a URI carrying userinfo — an `@` anywhere after the scheme,
including a password containing `/` such as `http://user:p/ss@host:7687` — is
rejected outright with `NEO4J_URI must not contain userinfo; pass credentials
via NEO4J_USERNAME/NEO4J_PASSWORD` (pull credentials come from
`NEO4J_USERNAME`/`NEO4J_PASSWORD`; userinfo is never legitimate). The
missing-scheme, missing-host, and unsupported-scheme
errors are fixed text (the scheme token is never echoed either — everything
before the first `://` parses as the scheme, so a `user:pw@host://x` URI
would carry credentials there), a parsed host outside the
DNS/IP-literal charset (a real hostname never
contains `%` or `@`, so percent-encoded userinfo such as
`http://user%3Asecretpw%40host` lands in the host slot) is rejected with
`NEO4J_URI has an invalid host`, and a port that is present but not a
number (`neo4j://host:abc`) with `NEO4J_URI has an invalid port` — never
silently remapped to a default port (ADR-0122,
validate-don't-sanitize):

```bash
relate pull --from neo4j.env --query "MATCH (n) RETURN n" --database ./mirror
```

A Neo4j dump (`.dump`) is not a `pull` source: restore it into a temporary Neo4j server and pull from that — [Import a Neo4j dump](../../guides/neo4j-dump-import.md) has the copy-paste recipe, and the CSV route to `relate import`.

Pulled values keep their Cypher type (ADR-0181): `pull` asks the source for
the typed Query API v2 JSON media type, so every value arrives as a
`{"$type": …, "_value": …}` envelope and is stored as the engine type its
tag names:

| Source Cypher type | `$type` tag | Stored as |
| --- | --- | --- |
| `BOOLEAN` | `Boolean` | `BOOLEAN` |
| `INTEGER` | `Integer` | `INTEGER` (`i64`, parsed from the decimal `_value`) |
| `FLOAT` | `Float` | `FLOAT` (`f64`, including `NaN`, `Infinity`, `-Infinity`, and scientific forms) |
| `STRING` | `String` | `STRING` |
| `DATE` | `Date` | `DATE` |
| `TIME` | `Time` | `TIME` (offset kept) |
| `LOCAL TIME` | `LocalTime` | `LOCAL TIME` |
| `LOCAL DATETIME` | `LocalDateTime` | `LOCAL DATETIME` |
| `DATETIME` | `OffsetDateTime` | `DATETIME` (fixed offset, no named zone) |
| `ZONED DATETIME` | `ZonedDateTime` | `ZONED DATETIME` (named zone kept) |
| `DURATION` | `Duration` | `DURATION` |
| `POINT` | `Point` | `POINT` (2D or 3D, SRID kept) |
| `UUID` | `UUID` | `UUID` |
| `VECTOR` | `Vector` | `VECTOR` (declared coordinate kind kept) |
| `LIST<…>` | `List` | `LIST<…>`, each element decoded recursively |
| `MAP` | `Map` | `MAP`, each value decoded recursively (defensive) |
| `NULL` | `Null` | `NULL` (defensive) |
| `NODE` | `Node` | a local node: labels plus a property map decoded by this table |
| `RELATIONSHIP` | `Relationship` | a local relationship: type, endpoints, and a property map decoded by this table |
| `PATH` | `Path` | walked: each node/relationship decoded as above |
| `BYTE ARRAY` | `Base64` | the engine's byte array, decoded from strict standard padded base64 (ADR-0915) |
| (server could not serialize the value) | `Unsupported` | **pull fails** (exit 1) |
| (unknown tag) | any other | **pull fails** (exit 1) |

`Node`, `Relationship`, and `Path` are cell tags — a `--query` must `RETURN`
graph elements, and a property value carrying one is unsupported. `NULL` and
`MAP` are defensive: a Neo4j property cannot carry them, but the decoder maps
them. A value the
server could not serialize (`Unsupported`), an unknown tag, an `_value` the
engine cannot parse, or an untagged cell fails the pull with exit 1 and an
error of the form:

```text
typed wire decode failed: property "blob" on element 4:x:0: unsupported typed value "Unsupported"
```

The error names the owning element id and property key (ADR-0181); there is
no silent fallback.

A `--fetch-params` example — fetch a JSON API response and bind it as `$value`:

```bash
relate -d ./so.rl \
  --fetch-params 'value=https://api.stackexchange.com/2.3/questions?tagged=neo4j&site=stackoverflow' \
  -c 'UNWIND $value.items AS q MERGE (:Question {id: q.question_id})'
```

The hosted demo database exposes its Query API at
`https://demo.neo4jlabs.com:7473` (database `companies`), so a try-it pull
needs no Aura instance: set `NEO4J_URI=https://demo.neo4jlabs.com:7473` and
supply the demo credentials in the env file.

## `tool` command

```
relate tool list|search|run [ARGS] [--database PATH]
```

Discover and execute Ontology Graph Spec 2.0.0 `CANONICAL_READ_QUERY` and
`CANONICAL_WRITE_QUERY` tools defined in a store's committed or stored ontology
via the shared `OntologyToolCatalog` (ADR-0912, ADR-1077). Compiled with the
`tool` feature (`full` and `agent` bundles; reserved command word in every
build, exiting 2 with the not-included error when compiled out).

**Preview opt-in.** Requires the `ontology-tools` preview feature
(`--preview ontology-tools`, `RELATE_PREVIEW=ontology-tools`, or
`preview: [ontology-tools]` in `relate.yaml`). Without it, `relate tool` fails
closed with exit `2` before creating or mutating any store (and rolls back a
newly created durable `--load` target if post-open resolution finds it off).

**Actions:**

- `list` — list resolved tools in deterministic order (model → node →
  relationship). Emits columns `name`, `title`, `scope`, `scopeId`, `type`,
  `description`, `inputSchema`.
- `search <query>` — lexical search over tool names, titles, descriptions,
  scope ids, entity aliases, and parameter names (max 4096 bytes). Emits the
  same columns as `list`.
- `run <name>` — look up `<name>`, validate and bind arguments strictly against
  its closed JSON Schema (`additionalProperties: false`, all declared
  parameters required), enforce its plan-time read/write gate (`Connection::classify`,
  ADR-0773; `CANONICAL_READ_QUERY` also executes under `with_read_only`), and
  render rows through the shared query-execution formatter. Persistent writable
  stores run a final checkpoint before exit.

**Read-only admission.** Under `--read-only[=snapshot|live]` (or ephemeral
`--load`), `list` and `search` hide `CANONICAL_WRITE_QUERY` tools and `run`
refuses them with exit `6` (`validation_error`).

| Flag | Actions | Default | Meaning |
| --- | --- | --- | --- |
| `-d`, `--database PATH` | all | required unless `--load` (`:memory:` with `--load`) | Store path (directory, `.rl` bundle, or `:memory:`) |
| `--load SOURCE` | all | unset | Load a store from a `.rl` bundle, directory, or URL (ADR-0500) |
| `--snapshot-format F` | all | build default | Snapshot codec for an empty dir or unbootstrapped vault |
| `--read-only[=snapshot\|live]` | all | writable | Open read-only (`snapshot` or `live`); hides and refuses `CANONICAL_WRITE_QUERY` |
| `--preview NAME[,NAME]` | all | unset | Enable preview features (e.g. `ontology-tools`; repeatable) |
| `--scope model\|node\|relationship` | `list`, `search` | all | Filter tools by scope |
| `--type CANONICAL_READ_QUERY\|CANONICAL_WRITE_QUERY` | `list`, `search` | all | Filter tools by type |
| `--limit N` | `list`, `search` | unlimited | Maximum number of matching tools to return (`N >= 1`) |
| `--param N=V` | `run` | none | Bind a parameter (repeatable; JSON value or bare string; overrides keys from `--args`) |
| `--args JSON` | `run` | `{}` | JSON object of tool arguments (once-only; `-` reads up to 16 MiB from stdin) |
| `--timeout DURATION` | `run` | unbounded | Per-statement execution timeout (e.g. `500ms`, `10s`, `2m`; `0` = unbounded) |
| `--mode MODE`, `--format MODE` | all | TTY `table`, piped agent `toon`, piped `jsonl` | Output format (`table`, `csv`, `json`, `jsonl`, `envelope`, `markdown`, `cypher`, `toon`, `speedscope`) |
| `--json`, `--csv`, `--markdown`, `--jsonl`, `--toon` | all | | Output-mode shortcuts |
| `--pretty` | all | TTY only | Indent JSON output even when stdout is piped |
| `--noheader` | all | off | Omit header row in table/csv/markdown output |
| `--width N` | all | terminal / natural | Wrap table output to `N` display columns |
| `--max-rows N` | all | `100` in agent mode, else unlimited | Cap output rows (`0` = unlimited; respects `RELATE_MAX_ROWS`) |

Exit codes: `0` success (including empty catalog or zero matches), `2` usage
error or disabled `ontology-tools` preview feature, `6` unknown tool / read-only
refusal / invalid or missing parameter / plan-time gate mismatch / rejected
Cypher statement (with JSON error envelope in JSON-family modes), `5` locked
store or write conflict, `7` statement exceeded `--timeout`, `1` store open or
other runtime error. See [examples/tool.md](examples/tool.md).

```bash
relate tool list -d ./mydata --read-only --preview ontology-tools --json
relate tool search "person" -d ./mydata --read-only --preview ontology-tools --limit 5 --toon
relate tool run Person__find_by_name -d ./mydata --read-only --preview ontology-tools --param name=Ada --json
```

## `run` command

`relate run <name> [flags]` (ADR-0429 §1, LABS-552) dispatches an
installed command-kind extension: the host resolves `<name>` through the
extensions registry (`$XDG_CONFIG_HOME/relate/extensions/`, falling back
to `~/.config/relate/extensions/` — a relative or empty
`$XDG_CONFIG_HOME` is treated as unset, so the walk is never resolved
against the working directory and cloning a checkout can never add
commands to the grammar), parses the
action's argv from its manifest flag table, and drives the child's wire
batches (ADR-0430) into a store the host alone owns through the same
import lifecycle — the `:memory:` default, the summary,
the REPL handoff, the final checkpoint. A build without the `extensions`
feature keeps the not-included error.

```bash
relate run greet ./src -d ./graph
```

The action's own flags come from its `extension.json` flag table —
`relate run <name> --help` prints them with their kinds and defaults;
the verb's grammar is the store pair every action shares:

| Input | When |
| --- | --- |
| Positional `<name>` | Required: the installed action's mount name |
| `-d`, `--database PATH` | Store to import into (default `:memory:`). An explicit `--database` exits after the import; without it, a TTY opens the shell on the in-memory graph |
| `--<flag> VALUE` | One per the action's manifest flag table — `string`, `integer`, `boolean` (bare), or `repeatable` (one value per occurrence); each flag's default comes from the table |
| `-h`, `--help` | `run --help` prints the verb's page with the installed-actions listing; `run <name> --help` prints the action's own page |

Every `run` invocation resolves the registry first, and a load refusal
(a malformed manifest, a name collision — ADR-0429 §6) fails the verb
closed: exit 2 with the refusal, the run synopsis, and the help hint —
help pages included, never a partial listing.

An uninstalled `<name>` — any name the registry does not resolve — fails
closed with
the pinned discovery error; discovery lists what is installed, it never
fetches and never claims the channel carries the name (ADR-0429 §7,
ADR-0840):

```text
Error: no installed action 'git-to-graph' — 'relate extension list --available' lists the channel's packages; 'relate extension install git-to-graph' installs one
Usage: relate run <name> [flags]
Run 'relate run --help' for more information.
```

A bare `run` is the missing-name usage error naming what is installed —
`run requires an action name (installed: alpha, beta)` — or, in the
shipped zero-installed state, the wording that names the same install
path. Exit codes: **2** usage (an uninstalled name, an unknown flag, a
manifest problem, a pre-verb store or access flag, or a query combined
with the command), **1** runtime (a wire or child failure — the typed
host errors of ADR-0430 §5), **0** success. An unknown flag near-miss
suggests from the action's own flag table, and the action-scope synopsis
and hint name the action — all manifest data, rendered sanitized so a
package author cannot forge structure into the host's output.

The riders a command line can carry before the verb are not part of
`run` (exit 2 with the `run` usage line and a `--help` hint;
[Help and usage errors](#help-and-usage-errors)):

- a pre-verb store flag (`-d`/`--database` before the verb) is refused
  with `run takes --database after the verb, not before it (relate run
  <name> --database PATH)` — the verb's store flag is post-verb-only,
  the host-owned store (ADR-0383);
- a pre-verb access flag (`--read-only`, ADR-0306/ADR-0480) or a query
  is refused with the shared `run cannot be combined with a query or an
  access flag (--read-only)` — the mount offers no read-only mode: its
  host owns the store and opens it writable, so a read-only fence is a
  loud refusal, never a silently-dropped suggestion. When the fence and
  the store flag ride the same line, the fence's refusal is the one
  that answers — the same ordered walk every refusing verb applies.

Both refusals fire at parse, before the store is opened — a pre-verb
`--read-only run <name> -d PATH` creates no store and writes nothing.

The same rider rule covers every lifecycle verb whose own grammar takes
`--database` after the verb — `serve`, `info`, `import`, `pull`, `push`
alike: a pre-verb store sighting on any of them is the redirect naming
that verb's post-verb spelling (never a silently-dropped path), and on
the pulling/pushing verbs a pre-verb `--read-only` or query is the
shared refusal (their targets open writable). A pre-verb
`--snapshot-format` configures the statement session's open of an empty
store (REL8-1207), so every one of these verbs refuses it too, after the
access and store flags and before a query: `serve` and `clone` name their
own spelling (`serve does not take --snapshot-format before the verb (try:
relate serve --database PATH --snapshot-format F)`; `clone … (try: relate
clone --to-snapshot-format F SOURCE DEST)`) and the rest state the refusal
(`info does not take --snapshot-format`) — exit 2 at parse, never a
silently-dropped flag that left a clone at the source codec. The store-less verbs
(`clone`, `extension`, `agent-context`) take no store flag in any
position: a pre-verb `-d`/`--database` on one of them is a usage error
(`clone takes no --database flag`, exit 2 at parse, nothing runs), never
a silently-dropped path. And the verbs that run no store and no statement (`skill`,
`upgrade`, `telemetry`, `feedback`, `agent-feedback`) accept a rider as
inert — the accepted-and-inert class the `--namespace` row states for
the same commands.

Telemetry reports command `run` with action `extension` — never the
installed action's name (ADR-0429 §9, ADR-0079's anonymity rule).

The extension lifecycle — `relate extension init | install | list |
remove | check` — is the program's other reserved word (ADR-0431, ADR-0449,
LABS-469): `init` scaffolds a package from a language template (the generated
glue and a TODO-marked `walk()`, the [author guide](../extensions/authoring.md)),
the signed first-party channel over the release machinery, `--github` installs
pinned to a commit with a per-user trust store, `--from DIR` offline installs and `--from URL` remote loose-files installs,
and `--url` as the explicit third-party trust act (the
[install guide](../extensions/install.md) covers the tiers). `init`, `list`,
`remove` and `check` ride the `extensions` feature; `install` and `list --available`
the `extension-install` feature (`full` and `agent`, never `minimal` —
the network dependencies gate the install verbs only). A build without
a feature answers the word with the not-included error (ADR-0104), and a
query run still never fetches (ADR-0429 §7): the network is touched only
by the explicit install verb. The manifest schema, the
wire records and caps, the host execution lifecycle, and the verbs have
their own surface documentation: [extensions](../extensions/spec.md).

## `import` command

`relate import --database PATH --nodes TAG=FILE[,FILE...] [--relationships TYPE=FILE[,FILE...]]`
(ADR-0724) builds a **new** store from CSV or Parquet files in one streaming
pass and exits. It is the fast path for loading a benchmark or
performance-test dataset: rows stream into append-only spill files and the
checkpoint codec writes the store directly, without a write transaction or
WAL replay. The store opens with a clean checkpoint and an empty WAL, so it
is immediately writable. The target must not exist: it is created
exclusively, and a failed run removes what it created, so the command never
leaves a half-written store.

Input headers follow `neo4j-admin database import`:

| Header cell | Meaning |
| --- | --- |
| `name:ID(Group)` | The node id column. `name` becomes a property; `Group` scopes id resolution (omit `(Group)` for the default group). Each named id property also gets a uniqueness constraint on each label of the group, its range index the constraint's owned index (ADR-0940); an id shared by several id groups keeps a plain range index |
| `name:ID(Group){id-type:T}`, `name:ID(Group):T` | The same id column with a declared type (ADR-1045; `{id-type:T}` is neo4j-admin's spelling, the `:T` suffix a Relate extension that means the same, and writing both with different types is a header error): `string` keeps the text as written (`007` stays `007`), `int` (or `long`) stores an integer. Without a declaration or `--id-type` the type is detected like any untyped column's, so an id column of digits is stored as integers and `007` becomes `7`. A declared type holds for the whole group: a node file of the group whose ids settle to the other type is an error (exit 6), so declare it on each file that needs it. An unknown option or type is a header error (exit 6; exit 2 in an inline mapping). A role cell with braces that are not the `id-type` option and no `(Group)` is not recognised as a header cell, so a file with no other header cell is read as headerless. In an inline Parquet mapping, quote the header cell: it holds a `}` |
| `:START_ID(Group)`, `:END_ID(Group)` | Relationship endpoints, resolved against the node files that declare `Group` and read as the type of that group's ids; when the group's node files hold ids of both types and none declares one, the type is detected from the endpoint column. They take no `{id-type:T}` and no `:T` suffix (a header error). A cell that is not an id of that type rejects its row (`--on-error`). A group no node file declares fails the run once, before rows are rejected one by one |
| `:LABEL` | Extra labels, `;`-separated, added to the `TAG` label |
| `:TYPE` | Per-row relationship type; overrides `TYPE` |
| `name:type` | A typed property: `string`, `int`, `float`, `boolean`, `date`, `localdatetime`, `datetime` (ISO-8601 text; `datetime` needs an offset or `Z`); append `[]` for an array whose elements are `;`-separated. `duration` is not a header type: a column declared with it is rejected (exit 6) with the supported list, so set durations after the import. An untyped column of point text imports as a string (no inference) |
| `name:point`, `name:point{crs:C}`, `name:point[]` | A point (ADR-0972). Each cell is the Cypher map literal `point()` accepts — `{x: 1.5, y: 2.0}`, `{longitude: 12.5, latitude: 55.5, height: 3.0}`, optionally with `crs: 'wgs-84'` or `srid: 4326` (quote the cell, it holds commas) — read by the one construction core `point()` uses, so key families, srid, 2D/3D and range rules are identical. `{crs:C}` (bare or single-quoted, case-insensitive; `wgs-84`, `wgs-84-3d`, `cartesian`, `cartesian-3d`) is a default for cells naming neither `crs` nor `srid`: a cell `crs` wins, a cell `srid` beside a default is an error (`cannot specify both CRS and SRID`), and a default whose dimension disagrees with the cell's coordinates is an error. An unknown option or CRS name is a header error (exit 6). `point[]` elements are `;`-separated maps (commas inside a map are not delimiters). An empty cell is a missing property; a `null` coordinate, WKT (`POINT(1 2)`) or any `point()` rejection fails the row with the column, file line, cell text and the core message (`--on-error skip` records it). Import creates no index: `CREATE POINT INDEX` afterwards seeks the imported values. `--graph-type` maps `point` to `POINT` and `point[]` to `LIST<POINT NOT NULL>`. Example: `loc:point{crs:wgs-84}` with the cell `"{longitude: 12.5, latitude: 55.5}"` |
| `name:vector{dimensions:N}` | A fixed-size numeric vector (Neo4j's header spelling; quote the header cell, it holds a comma). `dimensions` is required, `N` is 1 to 4096. `coordinateType` is optional: `T` is `byte`, `short`, `int`, `long`, `float` (32-bit) or `double` and keeps that kind exactly; **omitted, the vector is stored as FLOAT16** (ADR-0772, ADR-0821) — two bytes per coordinate, each coordinate rounded to the nearest binary16, and a non-finite or out-of-FLOAT16-range coordinate is a rejected row, never clamped or widened. A CSV cell holds the coordinates `;`-separated (`0.5;0.25;1.0`); a Parquet list or fixed-size-list column of numbers is read directly. A wrong length, a non-number, a non-finite value or an integer outside the type's width is a rejected row; a float is rounded to the type's precision; an integer coordinate the f64 form cannot denote exactly (an `i64` past 2^53) is a rejected row under a float `coordinateType` too, never stored rounded; an empty cell is an absent property. No vector index is created: run `CREATE VECTOR INDEX` afterwards |
| `:IGNORE` | The column is skipped |

Whitespace around the `:` is not part of the name: `name : string` names the
property `name`, and `tags:string []` is the array `tags:string[]`. Spaces inside a
name stay as written.

An untyped column takes its type from the first 1000 rows (`int`, else
`float`, `boolean`, or `string`). The delimiter (`,` `|` tab `;`) is
detected from the header line. A file with no header row is accepted when it
has one column (a node file: the id) or two (a relationship file: start,
end). A header-only first file heads the files after it, and a repeated
header line in a later file is skipped; a later file whose header differs from
the group's is a validation error (exit 6), not data.

### Remote files

An `http(s)` URL is read as one file. Object stores are reached through their
`https` URLs: a public object (`https://BUCKET.s3.REGION.amazonaws.com/KEY`) or
a **presigned URL** (for example from `aws s3 presign s3://BUCKET/KEY
--expires-in 3600`), whose query string (`?X-Amz-Signature=...&...`) is part of
the URL and kept as given; the format comes from the key's extension (the query
is ignored for detection) or the `PAR1` magic. Quote the argument in the shell
(`?`, `&`). Presigned links expire, so a long import needs one that outlives
it. The URL scheme is case-insensitive (`HTTPS://` is https and keeps the
plaintext-redirect refusal). A remote Parquet object is spooled whole to a
temporary file, and a download larger than 64 GiB is refused (exit 6; download
it and import the local file). A native `s3://` URL, a bucket listing or a glob over a remote prefix is
not supported: list each object, or presign each.

```bash
relate import -d ./g \
  --nodes 'Person=https://my-bucket.s3.eu-west-1.amazonaws.com/p.parquet?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Signature=...'
```

### Parquet column mapping

The import reads Parquet files compressed with any of: uncompressed, snappy
(pyarrow, DuckDB, pandas), zstd (polars), gzip and lz4 (ADR-0868). Brotli and
LZO files are refused at the first read. The codec does not affect the
imported store.

A Parquet file carries its own column types, which the import uses as they are
(`int`, `float`, `boolean`, `string`; a Parquet date is a `date`, a timestamp with a
time zone is a `datetime` (the UTC instant), one without is a `localdatetime`; a
header type such as `created:string=CreationDate` reads it as ISO-8601 text; any
an embedding column (a Parquet list of numbers) is declared with a `vector{...}` header and an undeclared list column is an error; any
other column type is an error that names the column). A file list tolerates
spaces around its commas (`TAG={...}, a.parquet, b.parquet`). A column already named with header spellings
(`id:ID(Person)`) is used as written. A file with plain column names (`Id`,
`TagName`) is mapped with a **mapping**: the header cell to use, and the
Parquet column it reads. Only mapped columns are imported, in mapping order. A
type in the header cell overrides the file's type (`count:string` reads an int
column as text). It works the same for node and relationship files, with the
same header spellings (`:START_ID(Tag)=src`).

A mapping is a **file** (neo4j-admin's name-mapping header: two rows, the header
cells, then the Parquet column each reads) listed first in the group, or
**inline**, braces before the files:

```bash
# inline: header=COLUMN entries separated by ';'
relate import -d ./so --nodes 'Tag={tagId:ID(Tag)=Id; name=TagName; uses=Count},tags.parquet'
# file: tags_map.csv holds two rows
#   tagId:ID(Tag),name,uses:int
#   Id,TagName,Count
relate import -d ./so --nodes Tag=tags_map.csv,tags.parquet
```

- A bare entry (`uses:int`) reads the column named like its property.
- Quote a name that holds spaces or `; , = }` with double quotes (`"the id"`,
  `"a;b"`); write `""` for a literal quote. Quote the whole argument for the shell.
- The mapping applies to every Parquet file of its group. A leading `.csv` file
  followed only by `.parquet` files is read as a mapping file; combining a
  file and an inline mapping, a mapping that names a column the file lacks, or
  a mapping over a CSV data file is an error.

| Flag | Default | Meaning |
| --- | --- | --- |
| `-d`, `--database PATH` | required | New directory or `.rl` bundle. An existing path exits 5 |
| `--nodes TAG=FILE[,FILE...]` | | Node files for label `TAG` (`A:B` assigns two labels). Repeatable. `FILE` is a path (a `*` or `?` glob in the file name expands to its sorted matches) or an `http(s)` URL (never a glob; presigned S3 URLs work, `s3://` is not read, see [Remote files](#remote-files)). CSV streams from a URL; Parquet is spooled to a temporary file first. An optional leading `{...}` or `MAPPING.csv` maps plain Parquet columns ([Parquet column mapping](#parquet-column-mapping)) The format comes from the extension (`.parquet`) or the `PAR1` magic bytes. Omit `TAG=` when the file's header carries `:LABEL` |
| `--relationships TYPE=FILE[,FILE...]` | | Relationship files for type `TYPE`. Same file forms. Repeatable |
| `--on-error fail\|skip` | `fail` | `fail` stops at the first bad row (duplicate id, unresolved endpoint, unparsable value); `skip` records it in the report and continues |
| `--id-type string\|int` | detected | The id type of every id group whose header names none (`integer` and `long` also read as `int`; `actual` is refused: an import has no internal ids). A header declaration (`{id-type:T}` or `:T`) wins for its group; unset, the type is detected from the sample. `:START_ID`/`:END_ID` follow their group. A group declared on one file and covered by the flag on another with the other type is an error (exit 6) |
| `--null TEXT` | none | A CSV cell equal to `TEXT` (for example `null`) is a null: the property is omitted, and an `:int` column accepts it. An empty cell is always null. Parquet nulls are always nulls |
| `--graph-type` | off | Install a graph type derived from the headers as the store's current graph type ([Graph type](#graph-type)); under `--check`, report it and write nothing |
| `--check` | off | Run the whole pass and print the report (counts and resolved schema) without creating a store |
| `--json` | on when stdout is not a terminal | One JSON object on stdout |
| `--pretty` | off | Indent the JSON |
| `--max-rows N` | `100` under a detected agent harness with stdout not a terminal, otherwise every kept row (the report keeps at most 1000) | List at most `N` rejected rows (`0` lists every row the report kept, at most 1000); the report sets `truncated: true` when it cut the list. `RELATE_MAX_ROWS` sets the default ([Row cap](#row-cap)) |

The JSON report has the fields `check`, `store`, `nodes`, `relationships`,
`nodes_by_label`, `relationships_by_type`, `indexes`, `constraints` (the id indexes that are the owned index of a uniqueness constraint, `:Label(property)`), `schema` (per group:
`kind`, `tag`, `files`, `columns` with the header cell as written, such as
`id:ID(Person)`, and its resolved `type`; the stored property is the name before the colon),
`rejected` (`total`, `rows` with `file`/`line`/`reason`, `truncated`),
`graph_type` (only with `--graph-type`: the specification text installed),
`elapsed_ms` and `peak_rss_bytes`. An `https://` source refuses a redirect to
plaintext. On a terminal without `--json` the
command prints a one-line human summary. Progress, one JSON object per
million rows, goes to stderr.

Exit codes follow the shared envelope (ADR-0194):

| Exit | `error.code` | `error.kind` | Cause |
| --- | --- | --- | --- |
| `2` | `usage_error` | `argument` | Bad flags or environment values, a path or glob that matches no file, or a pre-verb rider on the command line (an access flag or a query takes the shared refusal; a store flag gets the redirect naming `import`'s own post-verb `--database`) |
| `5` | `conflict` | `conflict` | The target already exists |
| `6` | `validation_error` | `argument` | Rejected input under `--on-error fail`, an undeclared id group, a malformed, unreadable or reordered file, or a non-success HTTP status (the message carries `file:line`) |
| `1` | `fatal_error` | `io` | Read, write or network failure |

In machine mode the failure envelope is the one JSON object on stdout; on a
terminal the same text is a human line on stderr.

Memory is bounded except for two declared breakers: the id map (one entry
per node, used to resolve relationship endpoints) and the id list the
checkpoint codec takes (8 bytes per row); property bytes live in the spill
files, not in memory. Environment: `RELATE_MAX_ROWS` (the `--max-rows`
default) and the agent-harness detection of [Agent mode](#agent-mode-adr-0407).

```bash
relate import -d ./store \
  --nodes 'Person=people.csv' \
  --relationships 'KNOWS=knows.csv'
```

See [the import example](examples/import.md).

### Graph type

`--graph-type` (ADR-0751) installs a graph type derived from the headers, so
the imported store declares the same model a notebook-built one does. It is
derived from the headers and the counts the run keeps, so it costs no time
per row, and it is installed without checking the rows again: the import has
already coerced every value, resolved every endpoint and refused every
duplicate or null id.

- **Node types.** One per node group, identified by the group's first label
  (further labels stay on the nodes and are not typed). A named `ID` column is
  the key (`INTEGER` or `STRING`, `NOT NULL IS KEY`); its backing index
  replaces the id range index and uniqueness constraint of that label. Every other property is declared with its type
  and no `NOT NULL`: a present value must have the type, an absent one (an
  empty or null cell) is allowed.
- **Types.** `int`, `float`, `string`, `boolean`, `date`, `localdatetime`,
  `datetime` become `INTEGER`, `FLOAT`, `STRING`, `BOOLEAN`, `DATE`,
  `LOCAL DATETIME`, `ZONED DATETIME`; an array column `LIST<T NOT NULL>`; a
  vector column `VECTOR<T>(N)`.
- **Relationship patterns.** One per relationship type (each `:TYPE` value
  seen). An endpoint carries a label when the groups using the type agree on
  one label for that end's id group; otherwise it is left unlabeled.
- **Refused (exit 6, naming the files).** A label declared by two groups
  with different id groups, id columns or property types; a typed label that
  more nodes carry than its own groups loaded (an extra label of another group
  or a `:LABEL` value).

Afterwards `SHOW CURRENT GRAPH TYPE` lists the types, and a mistyped value or
a duplicate key is refused. Names are not supported: the type is the store's
current graph type.

## `push` command

`relate push --to CREDS --database PATH …` (ADR-0401) is `pull`'s mirror:
it reads a scoped subgraph of `--database` and pushes it into a
Neo4j/Aura remote over the same HTTP Query API v2 client and the same
credentials file (the "one connection string", LABS-9). Merge keys come from
the local store's uniqueness and node/relationship key constraints
(composite keys included); nodes and relationships are grouped by entity
and sent as batched, parameterized UNWIND statements —
`UNWIND $rows AS row MERGE (n:`Movie` {`title`: row.key.`title`}) SET n += row.props`
— with every value a typed parameter envelope, so a pushed property keeps
its Cypher type (`DATE`, `POINT`, `UUID`, …) on the remote. Each batch's
request `Content-Type` is the lowest typed-JSON dialect that carries its
values (ADR-0401 §2): base types travel as
`application/vnd.neo4j.query.v1.0`, a batch carrying a `VECTOR` property
as `.v1.1` (Neo4j 2025.11+), a `UUID` as `.v1.2` (Neo4j 2026.07+) — so a
push into a server that predates a dialect (Neo4j 2026.04 rejects `.v1.2`
with HTTP 415) still lands every batch it can represent, and a batch the
server cannot read fails naming the dialect and the values that gated it.
A label with no
merge key fails closed by default: it is reported and skipped, never
guessed; `--merge-key` supplies one, `--unkeyed-labels create` switches to
one-shot `CREATE` rows (non-idempotent). Nothing in V1 deletes remote
data. The same `NEO4J_URI` validation, plaintext policy, and fixed-text
credential errors as `pull` apply (`--to` accepts the same env file, or a
Query API URI whose `NEO4J_USERNAME`/`NEO4J_PASSWORD`/`NEO4J_DATABASE`
come from the process environment).

Before every write the push pre-reads the remote's current keyed rows for
each entity (one SELECT per label/type, using the same merge keys), so the
run report can say what was created, what was updated, and what was skipped
— and so `--updated-at` can compare timestamps. A pre-read failure fails
the push closed with the remote's own error; a failing write batch fails
the push naming the entity, batch, and row range, and the report lists
exactly which batches landed (exit 1; the partial report still prints).

| Flag | Default | Meaning |
| --- | --- | --- |
| `--to CREDS` | required | Credentials env file (`NEO4J_URI`, `NEO4J_USERNAME`, `NEO4J_PASSWORD`, optional `NEO4J_DATABASE`), or a Query API URI (username/password then from the process environment) |
| `-d`, `--database PATH` | required | Source store directory or `.rl` bundle. `:memory:` is rejected |
| `--query Q` | whole store | Only what the statements `RETURN` (nodes, rels, or paths — the same shape check `pull` applies; a `;`-list, file path, or `-` for stdin). Exactly one of `--query`/`--labels`/`--types`; none pushes the whole store |
| `--labels L1,L2` | whole store | Only nodes with these labels, and the relationships between two in-scope nodes (repeatable; out-of-scope endpoints are counted `dangling`, not written) |
| `--types T1,T2` | whole store | Only relationships of these types, with both their endpoints (repeatable) |
| `--batch-size N` | `5000` | Rows per batched statement |
| `--nodes-update POLICY` | `add` | Node update policy: `add` (`SET +=`; remote-only properties survive), `replace` (`SET =`; they are removed), or `skip` (only missing entities are created). Global form (`add`) or per-label form (`Movie=replace,Person=skip`); a bare global is the default for every label not named |
| `--rels-update POLICY` | `add` | The same policy vocabulary, per relationship type or global |
| `--updated-at NAME[,NAME]` | off | Candidate timestamp properties. When both the local entity and the remote row carry one (first present wins, per entity), a strictly newer remote row is skipped and counted `remote-newer`; a newer-or-equal local row applies (equal applies — idempotent re-push); incomparable pairs apply the scoped policy and increment a warning count. Temporals and numbers compare; everything else is incomparable. Without the flag the scoped update policy decides everything |
| `--rel-mode MODE` | `keyed` | Relationship merge mode: `keyed` (the default — merge on the type's resolved key: a `--rel-key` override, else the type's relationship uniqueness/key constraint properties, falling back to `structural` when neither exists), `structural` (`MERGE (a)-[:T]->(b)` — one relationship of a type between two nodes, forced even when a key exists; legitimate parallel rels of the same type between the same two nodes collapse into one), or `create` (the non-idempotent escape hatch) |
| `--merge-key LABEL:PROP[,PROP]` | constraint-derived | Merge key for one label, overriding the constraint-derived key (repeatable, one label each) |
| `--rel-key TYPE:PROP[,PROP]` | constraint-derived | Merge key for one relationship type, overriding its constraint-derived key or supplying one where no relationship constraint exists (repeatable, one type each; composite keys included) |
| `--unkeyed-labels ACTION` | `skip` | What happens to a label with no merge key: `skip` (reported and counted) or `create` (`CREATE` rows; non-idempotent. Relationship endpoints on such nodes are not key-addressable, so their rels are counted `unkeyed` and skipped) |
| `--dry-run` | off | Print the plan — per-label/type counts, merge keys, statement shapes, batch counts, policies — without touching the remote |
| `--json` | off | Print the run report as one JSON object (`entities` with `created`/`updated`/`skipped` by reason, `mergeKey`, `policy`, `statement`, `batches`, plus `statementsSent`/`rowsSent`/`bytesSent`/`elapsedMs`) instead of the table. `policy` is `null` for a counted bucket (an unkeyed-skip label, an unkeyed-endpoint rel, the dangling bucket), which writes nothing and so has no policy |
| `--allow-plaintext` | off | The same plaintext Basic-auth opt-in as `pull` (ADR-0122): permit `http://` to a non-loopback host, with a warning |

The report (table by default, `--json` for agents) counts per entity:
created, updated, skipped (`unkeyed` / `policy` / `remote-newer` /
`dangling`) and `--updated-at` warning counts, plus the batch/byte totals.
The policy column names the entity's scoped update policy; a counted bucket
that writes nothing (unkeyed-skip, unkeyed-endpoint rel, dangling) shows
`-` (table) / `null` (`--json`) instead of a policy it never applies.
Idempotent re-push is the contract: running the same push twice lands the
same remote state (under `add`/`skip`, `structural` rels, and `--updated-at`
where applicable). Known limitation, stated by ADR-0401: the report does
not audit remote constraint drift — a local merge key the remote does not
enforce can still merge correctly but permits pre-existing remote
duplicates. Exit codes: 0 success (including a dry run), 1
runtime/remote/engine failure, 2 usage (missing `--to`/`--database`,
`:memory:`, more than one scope selector, unknown flags, or a pre-verb
rider — an access flag or a query takes the shared refusal, a store
flag the redirect naming the post-verb spelling) — printing the
`push` usage line and a `--help` hint. A `--namespace` flag is rejected in
both positions (push always reads the `neo4j` namespace).

```bash
relate push --to neo4j.env --database ./movies --dry-run
relate push --to neo4j.env --database ./movies
```

A byte-array property is pushed as a `Base64` value (standard padded
base64, ADR-0915); graph elements in property position fail with
`push failed: …`. A `VECTOR` property whose coordinate
type the Query API's `coordinatesType` vocabulary does not carry
(`FLOAT16`, `BFLOAT16`) and a non-finite vector coordinate fail the same
way, before any request. There is no silent STRING fallback.

A `--from` env file that is group- or world-readable (Unix mode `& 0o077 != 0`)
triggers a non-fatal warning naming the file and suggesting `chmod 600`, but
its credentials still load (ADR-0122). A pipe or descriptor path never warns.

The credentials file is read as any readable path, so an app that runs `pull` or
`push` as a subprocess can hand over the password without a file on disk or in
the environment: `--from /dev/stdin` (or `--to /dev/stdin`) with the env-file text
piped in, `--from /dev/fd/N` for an inherited descriptor, or shell process
substitution `--from <(printf ...)`. With `--query -` reading stdin, pass the
credentials on `/dev/fd/N` or process substitution instead. These paths exist on
Unix hosts only; Windows has no descriptor path, so there the credentials come
from a file or the environment.

`clone` copies a database into a new store and exits, covering the full
native-directory / `.rl` bundle matrix (ADR-0156, ADR-0282). The format of
`SOURCE` and `DEST` is inferred from each path: a `.rl` suffix names a
single-file bundle, anything else a native directory — the same
classification `DATABASE` gets — so `clone ./db ./db-copy`,
`clone ./db ./backup.rl`, `clone ./backup.rl ./restored`, and
`clone ./a.rl ./b.rl` all work with no direction or format flag. It opens
the source read-only (the ADR-0136 safe path: stable-cut manifest retry,
bounded reads, fail-closed on corruption — a directory source is never
written or exclusively locked, so it can run beside a writer; a
writer-held `.rl` source fails with a lock error; a never-bootstrapped
markdown vault directory also opens directly with zero mutations to
`SOURCE` when auto-detected from `.md` files or committed ontology
`ontology.yaml`/`ontology.json`/`relate.yaml` `folder.ontology` (or `markdown.ontology`), while
bootstrapped and legacy vaults keep their existing WAL/sidecar/refusal
path, ADR-0807) and publishes the loaded
cut into the destination. The destination must not already exist — a failed
run removes a partially created one — and keeps the source's snapshot codec
in every direction unless `--to-snapshot-format F` names another (ADR-0163):
the destination checkpoint is then transcoded to `F`, and a codec the build
does not include fails (exit 1) before the destination is created.
`--wal-dir DIR` names the source WAL of a directory
source (default `<SOURCE>/wal`); a bundle embeds its WAL, so `--wal-dir`
with a `.rl` source fails (exit 1) with `wal_dir is not supported for .rl
single-file databases (ADR-0074)`. `:memory:` is refused on
both sides. On success clone prints nothing. Exit codes: 0 on success,
1 on runtime/engine failure (including an existing destination), 2 for missing
`SOURCE`/`DEST`, an extra positional, unknown flags, or
an invalid `--to-snapshot-format` (a repeated one is last-wins, like every
other CLI value flag) — printing the `clone` usage line and a `--help` hint
([Help and usage errors](#help-and-usage-errors)).
A query or a pre-verb access flag (`--read-only` before the
verb, ADR-0306/ADR-0480 — a read-only fence must not silently vanish on a command
that writes) is not part of the command, and neither is a pre-verb
`--snapshot-format`, which names the statement session's codec: the
destination codec is `--to-snapshot-format` (exit 2 with the `clone`
usage line and a `--help` hint, the snapshot-format refusal naming
`relate clone --to-snapshot-format F SOURCE DEST`;
[Help and usage errors](#help-and-usage-errors)):

| Flag | Default | Meaning |
| --- | --- | --- |
| `--wal-dir DIR` | `<SOURCE>/wal` | Source WAL of a directory source; a `.rl` bundle embeds its WAL, so this fails with a bundle source |
| `--to-snapshot-format F` | the source codec | Destination snapshot codec (`json` or `parquet`, when compiled in); transcodes the published checkpoint (ADR-0163) |

```bash
relate clone ./mydata ./my-clone
relate clone ./mydata ./backup.rl
relate clone ./backup.rl ./restored
```

`info` answers "what is in this store?" without opening it (ADR-0165): a
cold, bounded read of the store's metadata through
`relate_storage::store_info_uri` — no `Wal::open`, no shard load, no WAL
replay, no lock acquisition, so it can run beside a live writer. `DATABASE`
is a native directory or a `.rl` bundle; a `file://` URI is accepted and
stripped to its path, exactly as at session open; `:memory:` is rejected.
The default
output is a human key/value table on stdout; `--json` emits one JSON object
on stdout instead. Either way `info` prints the layout (`native directory`
or `.rl bundle`, with the bundle superblock version), the snapshot codec,
the snapshot format version, the checkpoint LSN and commit timestamp, the
total size on disk in bytes, the number of WAL segments past the checkpoint
(a staleness hint: each may hold commits newer than the checkpoint), the
checkpoint-time node/rel counts, and the index/constraint catalog. Counts
are the sum of the manifest's shard row counts — checkpoint-time, never
exact on the cold path — so the human table labels them with the checkpoint
LSN (`nodes (at checkpoint LSN 42): 123`). Indexes print as
`name: :Label(property)`; constraints as
`name: kind node|relationship :Label(prop, …) [:: TYPE] [=> :EnforcedLabel]`
with the parser's lowercase kind strings (`unique`, `exists`, `key`,
`propertyType`, `labelExistence`, `nodeLabelExistence`, `sourceLabel`,
`sourceLabelExistence`, `targetLabel`, `targetLabelExistence`).

| Argument / flag | Default | Meaning |
| --- | --- | --- |
| `--database PATH` | required | Store to inspect: a native directory or a `.rl` bundle (a `file://` URI is accepted); `:memory:` is rejected |
| `--json` | off | Emit one JSON object instead of the key/value table; may be given only once |

The JSON object carries the same fields with snake_case names: `layout`
(`"native_dir"` or `"bundle"`), `superblock_version` (number for a bundle,
`null` for a native directory), `codec`, `format_version`, `checkpoint_lsn`,
`commit_ts`, `total_bytes`, `wal_segments`, `node_count`, `rel_count`,
`indexes` (`[{name, label, property, type}]` — `property` is the bare
property name (comma-joined for a composite index row) and `type` the
index kind's `SHOW INDEXES` spelling (`RANGE`,
`POINT`, `TEXT`, `FULLTEXT`, `LOOKUP`, `VECTOR`), both decoded from the
manifest row, never the legacy `{property}#{KIND}#{name}` storage encoding
a constraint-backed index row carries), and `constraints` (`[{name, kind,
label, relationship, properties, property_type, enforced_label}]`; a
constraint kind that carries no enforced label emits `null`). A JSON-codec store keeps
only the codec envelope in `manifest.json` — counts and the catalog live in
`graph.json`, which a cold info read never parses (ADR-0165 Decision 5) — so
for JSON-codec stores `format_version`, `node_count`, `rel_count`,
`indexes`, and `constraints` are `null` in the JSON object and print as the
literal word `unavailable` in the human table (followed by a `note:` line
explaining why). A fresh store before its first checkpoint
(`StoreSnapshot::None`) is a state, not an error: the table prints
`snapshot: none yet (no checkpoint since creation)` and the JSON object
emits `null` for every snapshot-derived field (`codec`, `format_version`,
`checkpoint_lsn`, `commit_ts`, `node_count`, `rel_count`, `indexes`,
`constraints`), while layout, total size and WAL segments still report. No
environment variables affect the command. Exit codes: 0 on success, 1 on
runtime failure (missing database, corrupt `manifest.json`, an unreadable
format version, or a writer-held `.rl` bundle on Windows — mandatory
`LockFileEx` byte-range locks admit no reader but the lock owner, so the
cold bundle read fails there with `storage locked: <path>`, the same typed
lock error a read-only open returns (ADR-0136); Unix locks are advisory, so
the read beside a live writer works there), 2 for a missing or
an extra positional, a missing `--database`, a
duplicated `--json`, an unknown flag, `:memory:`, or a query or pre-verb
access flag (`--read-only`, ADR-0306/ADR-0480) combined with the
command — and a pre-verb store flag is the redirect naming the
post-verb spelling, `info takes --database after the verb, not before
it (relate info --database PATH)`, never a silently-dropped path —
printing the `info` usage line and a `--help`
hint ([Help and usage errors](#help-and-usage-errors)):

```bash
relate info --database ./mydata
relate info --database ./backup.rl --json
```

`run <name>` dispatches an installed first-party importer as an extension
package (ADR-0431 §11): `fs-to-graph` (a directory tree) and `git-to-graph`
(a checkout's history) mount as `relate run fs-to-graph` /
`relate run git-to-graph`, speak MCP stdio (ADR-0447) to a
store the host owns, and ship from the first-party channel
(`relate extension install <name>`, ADR-0431 — the install verbs ship
with this release; the channel lists a package only after its first release
dispatch). Their full flag tables, storage rules, bounds
and graph schemas are the extension surface's contract:
[docs/api/extensions/spec.md](../extensions/spec.md), and the question
catalog for the git graph is
[`references/run-git-to-graph.md`](../../../surfaces/relate-cli/src/skill/bundle/references/run-git-to-graph.md)
in the CLI skill bundle (`relate skill install`).

```bash
relate run fs-to-graph ./src --database ./code-graph --ignore-patterns target/
relate run git-to-graph . --database ./code-graph --max-commits 500 --since 2026-01-01
relate run git-to-graph . --database ./code-graph --since 2018-01-01 --until 2020-01-01
```

The `lab` command these importers rode is retired (ADR-0431 §12, the
2026-10-28 user direction): no stub, no compat — `lab` is not a command word
in any build, a bare `relate lab` falls into the path-first form and
fails as a Cypher syntax error, and `relate lab <action> …` fails as the
unexpected-argument usage error, the standard failures of a word the CLI
does not know.

`serve` hosts Relate's network surfaces in-process on one open store
(ADR-0232). It is the inverse of an exit-after verb: it runs until
SIGINT/SIGTERM, then shuts both listeners down with the process and takes
the final checkpoint a persistent, writable store is due (the same policy a
query session applies on exit). At least one surface flag is required —
with every flag off there is nothing to serve, a usage error. Ports carry
no defaults (the flag value is the port), and a taken port (`EADDRINUSE`
and friends) is a loud startup error before any banner prints. Every
surface binds `--host` (default `127.0.0.1`, loopback only — the
DNS-rebinding-safe posture). A non-loopback `--host` is deliberate
plaintext exposure (ADR-0248): `serve` has no TLS, so the server prints a
loud `WARNING` at startup stating that anyone who can reach the ports can
present credentials — front it with TLS or keep the loopback default.

`--read-only[=FRESHNESS]` (ADR-0306, the ADR-0480 spelling) sets the
open's access mode — the same opens as `relate query` (ADR-0136,
ADR-0137). One flag, one freshness value, attached-form only:
`--read-only` and `--read-only=snapshot` open the frozen snapshot the
store had at open; `--read-only=live` (the former `--follow`) tails the
WAL and keeps showing the writer's commits. A space-separated value
(`--read-only live`) is a loud usage error naming the attached spelling —
it never silently becomes the database path — and the flag is once-only
(a repeat, including a second value, is a usage error). A read-only or
live serve holds no writer lease, so on a native directory another
process can write the store while it is served — a live serve keeps
showing the writer's commits as it tails the WAL; a snapshot serve keeps
the state it opened at (a `.rl` bundle is the exception: its shared lock
still blocks a writer). Neither creates a missing store — that open is a
startup failure — and neither takes the final checkpoint on shutdown.
Under `--read-only` / `--read-only=snapshot` (or `--load <dir>` into
`:memory:`), a never-bootstrapped markdown vault directory opens directly
into memory with zero disk mutations — auto-detected from `.md` files or
committed ontology (`ontology.yaml`, `ontology.json`, or `relate.yaml`
`folder.ontology` or `markdown.ontology`), or on any existing directory with explicit
`--snapshot-format markdown` — while bootstrapped and legacy vaults keep
their existing WAL/sidecar/refusal behavior (ADR-0807).
The startup banner names the mode, and the MCP surface does not list
`write_cypher`. `--read-only=live` is refused for `.rl` bundles,
`:memory:`, and unbootstrapped markdown vaults (no WAL exists to tail,
ADR-0807; a startup failure), and a pre-verb `--read-only` — before
the `serve` verb — is a loud usage error naming the post-verb spelling:
it is never silently ignored, because a silently-writable server is the
exact hazard the user meant to fence.

| Argument / flag | Default | Meaning |
| --- | --- | --- |
| `-d`, `--database PATH` | required unless `--load` is given (`:memory:` with `--load`) | The store to serve: a directory, a `.rl` bundle, or `:memory:` |
| `--host HOST` | `127.0.0.1` | Bind host for every served surface (ADR-0248). Any non-loopback value exposes the **plaintext** surfaces to the network and triggers a loud startup `WARNING`; `serve` has no TLS, so this is deliberate risk-taking in the ADR-0109 posture |
| `--http PORT` | unset | HTTP Query API v2 statement endpoint (`POST /db/{databaseName}/query/v2`, plus the public `GET /` discovery document; [HTTP spec](../http/spec.md)) on `HOST:PORT`; compiled in with the `http` feature |
| `--origin ORIGIN` | loopback + `https://browser.neo4j.io` and `https://console.neo4j.io` | Allow a browser Origin on the HTTP surface: an exact origin URL or `*` for any; repeatable, and an explicit list **replaces** the default. The browser guard (403 on every state-changing method — `POST` and the `DELETE` rollback alike, ADR-0455) and the CORS echo/preflight follow it. The hosted pages are https-only and connect over `bolt+s://`, `neo4j+s://` or `https://`; `serve` has no TLS, so allowing their Origin only admits the page — reaching a `serve` instance from them needs a TLS-terminating proxy in front of it (a local or self-hosted Browser, a desktop client or a driver connects directly). Compiled in with the `http` feature |
| `--query-timeout-secs N` | `RELATE_QUERY_TIMEOUT_SECS`, else `30` | The default statement budget of every served surface (ADR-0692): used when a request names none. A statement running longer is cancelled and fails with a timeout — Bolt `FAILURE` `Neo.ClientError.Transaction.TransactionTimedOut`, HTTP **408**, an MCP tool error. A request's own value (Bolt `tx_timeout`, HTTP `maxExecutionTime`, MCP `timeout_seconds`) replaces it, shorter or longer. `0` disables the default. Resolution is flag → environment → default (a blank variable is omitted); a malformed value is a loud startup error. Accepted for every serve run |
| `--query-timeout-max-secs N` | `RELATE_QUERY_TIMEOUT_MAX_SECS`, else `0` (no ceiling) | The operator's ceiling over every statement budget, a request's included and its "no bound" (ADR-0692). Same resolution |
| `--tx-idle-timeout-secs N` | `RELATE_TX_IDLE_TIMEOUT_SECS`, else `60` | Seconds an HTTP managed transaction may sit idle before the next registry operation expires it (ADR-0435): the operation answers 404/`42N90` and releases the transaction's snapshot pin. `0` disables expiry. Resolution is flag → environment → default (a blank variable is omitted); a malformed value, or one beyond the range the HTTP surface can render as an expiry deadline, is a loud startup error; compiled in with the `http` feature |
| `--max-open-transactions N` | `RELATE_MAX_OPEN_TRANSACTIONS`, else `128` | Cap on open HTTP managed transactions (ADR-0435): a begin over the cap answers 429/`42N91` before taking a snapshot pin. `0` is unlimited, and setting both it and `--tx-idle-timeout-secs` to `0` on a non-loopback bind warns at startup. Same resolution; compiled in with the `http` feature |
| `--max-connections N` | `RELATE_MAX_CONNECTIONS`, else `128` | Process-wide session cap shared by every listener (ADR-0333, ADR-0451). Over cap is accept-then-close; `0` is the explicit unlimited spelling and warns on a non-loopback bind. Resolution is flag → environment → default; a malformed value is a loud startup error |
| `--ws-max-connections N` | unset (`RELATE_WS_MAX_CONNECTIONS`; omit is unlimited) | Opt-in cap on concurrent Bolt-over-WebSocket sessions (ADR-0459), separate from and additional to `--max-connections`: the permit is taken before the upgrade read and held for the session, and an over-cap upgrade is accepted then closed with no HTTP response. `0`, omit, or an unset/blank variable is unlimited — the default, because bulk data-transfer workloads legitimately run many parallel sessions. Resolution is flag → environment → default; a malformed value is a loud startup error. Compiled in with the `bolt` feature, and rejected as unbound on a run that does not bind `--bolt` |
| `--ws-allow-origin ORIGIN` | unset (loopback plus `https://browser.neo4j.io` and `https://console.neo4j.io` with auth on; loopback only with `--auth none`) | Allow this Origin on Bolt-over-WebSocket upgrades (repeatable; an exact origin URL or `*` for any). An explicit list replaces the auth-dependent default, so a self-hosted Browser served from a non-loopback origin names it here. The hosted pages are https-only and connect over `bolt+s://`, `neo4j+s://` or `https://`; `serve` has no TLS, so allowing their Origin only admits the page — reaching a `serve` instance from them needs a TLS-terminating proxy in front of it (a local or self-hosted Browser, a desktop client or a driver connects directly). Values use the shared origin grammar and are stored canonically (ADR-0266, ADR-0459). Compiled in with the `bolt` feature, and rejected as unbound on a run that does not bind `--bolt` |
| `--header-deadline-secs N` | `RELATE_HEADER_DEADLINE_SECS`, else `10` | Absolute deadline for a complete HTTP/MCP request header block (ADR-0451), measured from the connection handler's start. A peer that has not finished its headers by then is dropped, however slowly it trickles; every header read re-arms the socket timeout to the remaining time. `0` disables the deadline; a value above 86400 seconds (one day) is a loud startup error. A run that binds neither `--http` nor an MCP listener (`--mcp stdio`, or a bolt-only serve) rejects the flag as unbound rather than silently discarding it. Same resolution and error policy; compiled in with the `http` or `mcp` feature |
| `--body-deadline-secs N` | `RELATE_BODY_DEADLINE_SECS`, else `60` | Absolute deadline for a complete HTTP/MCP request body (ADR-0451), measured from the body read. Every body read re-arms the socket timeout to the remaining time, so a declared `Content-Length` trickled one byte at a time is dropped at the deadline instead of holding a worker. Applies to public and authenticated bodies alike; `0` disables it, and a value above 86400 seconds is a loud startup error. A run that binds neither `--http` nor an MCP listener rejects it as unbound. Compiled in with the `http` or `mcp` feature |
| `--max-rows N` | `RELATE_MAX_ROWS`, else `100` | Row cap for the MCP tools (ADR-0880): `read_cypher` and `write_cypher` return at most N rows per statement, marked `truncated: true` with a `rowCap` record (`{"kept":N,"total":M}`). The cap bounds the returned rows only: aggregates, ordering and a write's effect are computed in full. `0` lifts the bound; a per-call `max_rows` tool argument can only lower it. A run that does not serve MCP rejects it as unbound. Distinct from the query run's [`--max-rows`](#row-cap). Compiled in with the `mcp` feature |
| `--max-output-bytes N` | `RELATE_MAX_OUTPUT_BYTES`, else `65536` | Byte budget over the rendered rows of one MCP tool result (ADR-0880); whichever of the row cap and this budget binds first cuts the result, and a byte cut adds `"by":"bytes"` to the `rowCap` record. At least one row is always returned. `0` lifts the bound. A run that does not serve MCP rejects it as unbound. Compiled in with the `mcp` feature |
| `--mcp PORT\|stdio` | unset | MCP transport (typed union, ADR-0375): `PORT` serves the MCP server on its streamable-HTTP transport (`POST /` of complete JSON-RPC messages, [MCP spec](../mcp/spec.md)) on `HOST:PORT`; `stdio` runs the stdio transport in the foreground — newline-delimited JSON-RPC on stdin/stdout until the host closes stdin, then the final checkpoint and a clean exit 0 (after every listener surface is spawned). Stdio skips the listener surfaces' stories entirely: no challenge and no token file, and a listener-only flag (`--auth`, `--origin`, `--bolt-identity`, `--ws-allow-origin`, `--ws-max-connections`) on a stdio-only run is a usage error (the serve-posture flags `--host`/`--max-connections` stay accepted). A stdio-only run binds no listener, so the listener warnings never print either — the non-loopback `--host` plaintext WARNING included. The transport choice is once-only — combining the two is a usage error; compiled in with the `mcp` feature |
| `--tools off\|list\|search` | `list` when `ontology-tools` preview is enabled, else `off` | How Ontology Graph Spec 2.0.0 tools are exposed on the MCP surface (ADR-0912): `off` hides ontology tools; `list` projects every catalog tool directly into `tools/list` and `tools/call` (with stdio `notifications/tools/list_changed`); `search` exposes progressive discovery via `search_tools`, `run_read_tool`, and `run_write_tool`. Passing `--tools list\|search` without the `ontology-tools` preview opt-in fails closed at startup (exit 2); passing `--tools` without `--mcp` is rejected as unbound. Separate from `ontology` (which gates `db.ontology.*` and MCP `get_ontology`) so MCP tool exposure stays opt-in after `ontology` graduates. Compiled in with the `mcp` feature |
| `--bolt PORT` | unset | Bolt server (Bolt + Bolt-over-WebSocket, [Bolt spec](../bolt/spec.md)) speaking Bolt 4.4, 5.4 and 6.0 (ADR-0484, ADR-1018: 5.x and 6.x drivers negotiate their version, 6.x through the manifest handshake, no flag) on `HOST:PORT`; compiled in with the `bolt` feature. Shares the resolved `--auth` credential with the other surfaces; the HTTP discovery document advertises it as `bolt_direct`. WebSocket Origins default to loopback (any port) plus `https://browser.neo4j.io` and `https://console.neo4j.io` with auth on, and loopback only with `--auth none`; a wider Origin needs `--ws-allow-origin` (ADR-0266, ADR-0459) |
| `--bolt-identity STRING` | `RELATE_IDENTITY`, else `Relate/<version>` | HELLO SUCCESS `server` agent string for the Bolt surface (ADR-0293), sent verbatim; compiled in with the `bolt` feature. Set a Neo4j-shaped value (e.g. `Neo4j/5.26.0`) for tooling like cypher-shell that hard-checks the identity — a compatibility shim, not a Neo4j feature-parity claim. The official Java and Python drivers (verified: Java 5.28.5 and 6.5.0, Python 5.28.8 and 6.4.1) reject a server agent not starting with `Neo4j/` (the default `Relate/<version>` is refused), so a deployment serving them sets it |
| `--read-only[=FRESHNESS]` | unset | Open the existing store read-only (ADR-0306, the ADR-0480 spelling): no writer lease, never creates it; every write fails. FRESHNESS is `snapshot` (the default: the frozen state at open) or `live` (tail the WAL and follow the writer's commits; refuses `.rl`, `:memory:`, and unbootstrapped markdown vaults because no WAL exists). Under `snapshot`, a never-bootstrapped markdown vault opens directly into memory with zero disk mutations (auto-detected from `.md` files or committed ontology `ontology.yaml`/`ontology.json`/`relate.yaml` `folder.ontology` (or `markdown.ontology`), or on any existing directory with `--snapshot-format markdown`; bootstrapped and legacy vaults keep their existing WAL/sidecar/refusal path, ADR-0807). The value is attached-form only, and the flag is once-only |
| `--load SOURCE` | unset | **Load a store from a source into `--database`** (LABS-872, LABS-903, ADR-0500): SOURCE is a local `.rl` bundle, a native directory (including a never-bootstrapped markdown vault, auto-detected from `.md` files or committed ontology, or any existing directory with `--snapshot-format markdown`, ADR-0807), or an `http(s)` URL to a `.rl` bundle. With the default `:memory:` target it is the **ephemeral open** — a read-only open that loads the snapshot (and replays the WAL, if any) with zero source mutations, then releases the source: nothing is held open or locked, the source can be deleted or opened writable underneath, writes refuse exactly like `--read-only`'s, the run reports `memory` storage, and a remote source's scratch copy is removed right after the load. With a durable `-d PATH` target it **creates** the store (the path must not exist; the source is cloned into it, then the target opens writable by default). `serve` takes the same grammar on its open. `--read-only=live` with any `--load` is a usage error (nothing is followed); `--read-only` cannot govern a creating load. A URL in `--database` is refused — the target is a local path or `:memory:` |
| `--auth USER:PASSWORD` | `RELATE_AUTH`, else a generated token | One basic-auth credential shared by every served surface (ADR-0232 §1); `none` disables authentication. A present-but-malformed value is a loud startup error |
| `--concurrent-logical-workspace-limit SIZE` | unset (`RELATE_CONCURRENT_LOGICAL_WORKSPACE_LIMIT`; omit leaves admission off) | Shared logical-workspace pool for executing queries (bytes or mb/mib/gb/gib; ADR-0452). A positive value turns admission on. `0` is rejected. Same resolution as the query session's flag: the flag, then the environment variable, then off |
| `--max-traversal-depth N` | unset (`RELATE_MAX_TRAVERSAL_DEPTH`, else 500) | Largest explicit traversal hop bound a served general enumeration statement may ask for (ADR-0466, ADR-0843). Values 1 through 10000; an `*1..N` / `{1,N}` bound above it fails at admission with the syntax error `TraversalDepthExceeded` (Bolt `Neo.ClientError.Statement.SyntaxError`, HTTP 400/`42N06`); trail-or-stricter shortest-path queries are exempt. Same resolution as the query session's flag |
| `--safe` / `--no-safe` | off (`RELATE_SAFE_MODE=1/0`) | Opt-in safe mode for the served store (LABS-680, ADR-0477): the query session's shape rules (a new named node without a label, an unbounded read, and a whole-store `DELETE`, `SET`, or `REMOVE` whose target derives from an un-narrowed scan or unknown source, ADR-0849, ADR-1009; an `EXPLAIN` is never refused, `PROFILE` stays checked), applied at the serve open. A refused statement is a semantic error (`SafeModeViolation`; Bolt `Neo.ClientError.Statement.SemanticError`, HTTP 400/`42000`). `--no-safe` negates an enabled environment default. A statement that writes, on a session that may not write (a read-only store, or the READ access mode), is refused with the access-mode error instead, whatever its shape; a read shape safe mode refuses stays the `SafeModeViolation`. |
| `--vortex-store` | off (`RELATE_PREVIEW=vortex-store` turns it on for every open in the process) | Attach the experimental Vortex columnar property store at the serve open: every served surface reads through it, answers and the Cypher dialect unchanged. Value-less, no negation; needs the `vortex-store` feature, and is an unknown flag without it. Any opt-in (this flag or the row) on a feature-less build fails the open (exit 1) with `vortex property store is not compiled into this build (enable the "vortex-store" cargo feature)`. The startup banner gains `serve: the experimental Vortex property store is attached (--vortex-store / RELATE_PREVIEW=vortex-store); answers and the Cypher dialect are unchanged` |
| `--logical-graph-size-limit SIZE` | `RELATE_LOGICAL_GRAPH_SIZE_LIMIT`, else unlimited | Live graph + index cap for the served store (bytes or mb/mib/gb/gib; ADR-0390) — the query session's storage flag with its shared resolution, applied to the serve open exactly as `relate query` applies it to its own |
| `--expression-memory-limit SIZE` | `256 MiB` (`RELATE_EXPRESSION_MEMORY_LIMIT`) | Per-allocation expression cap for the served store (bytes, mb/mib/gb/gib, or `none`; ADR-0463), the query session's flag with the same resolution |
| `--durability-mode MODE` | `RELATE_DURABILITY_MODE`, else `full` | Commit durability policy for the served store (ADR-0077): `full` barriers the WAL before acknowledging each group commit — except a statement in a pipelined write batch (ADR-0642), whose `SUCCESS` is answered as it runs while the batch's single barrier lands at the framed batch's end, so its acknowledgement does not imply durability — `everysecond` acknowledges after apply and barriers about once per second, `snapshot` acknowledges after apply with only completed checkpoints durable. Same resolution as the query session's flag (ADR-0470): the flag, then the environment variable, then `full`. A bad value (flag or variable) is a loud usage/startup error (exit 2), never a silent default |
| `--snapshot-format F` | `RELATE_SNAPSHOT_FORMAT` (a codec name), else the build default | Snapshot format for the served store (ADR-0163), the query session's grammar: a codec name, the one open every served surface shares. The Parquet codec's checkpoints are wide-column parts (ADR-0553) — one typed column per promoted property key beside a residual tagged-JSON tail. Needs the `parquet` feature; a bad value is a loud usage error (exit 2). With the `extensions` feature, any other `F` names an installed `kind: codec` extension's `format` (ADR-0834), resolved exactly as the query session resolves it: the folder's files (those the codec selects) serve as a live store, and with no `F` a folder store serves with the codec its `relate.yaml` names (`folder.codec`, under its pin), else the one its `.relate/` sidecar records. The served store keeps one codec child for its life; every commit from any surface (Bolt, HTTP, MCP) passes the folder commit gate one at a time (ADR-0837), an edit the codec cannot write back fails that statement with the codec's refusal (`folder codec 'F': …`) while the server keeps serving, and each checkpoint (shutdown included) writes back only the files whose bytes changed. A format no installed codec declares, or a store recorded by a codec that is not installed, fails startup with exit 2; a codec handshake failure is exit 1; a codec format beside `--load` is exit 2 (a load never creates a folder store) |
| `--preview NAME[,NAME]` | none (the `RELATE_PREVIEW` variable and the store's `relate.yaml` `preview:` list are the other sources) | The typed preview opt-in for the served store's clients (ADR-0719, ADR-0931): a comma-separated list of kebab-case feature names, the same grammar as the query session's flag (unknown names warn on stderr and are ignored while valid names still take effect; a missing value is a usage error, exit 2), additive with the variable and the store-committed list on the one open every served surface shares. A repeat accumulates — the one `serve` flag that is not once-only, since its value is a set. `SHOW SETTINGS` reports the resolved rows (`relate.preview.<name>`) |

Both surfaces enforce the one resolved credential identically — the
RFC 7617 `Authorization: Basic` header on every request, a missing or
wrong credential answered `401` with a `WWW-Authenticate: Basic` challenge.
The startup banner (stderr) tells the token story once for the server: the
preset source (`--auth` / `RELATE_AUTH`), or the generated token plus
its persisted `<dir>.auth-token` sibling (mode 0600, fresh per start for
`:memory:`) — the same story as the Bolt surface (ADR-0126).

The per-surface startup lines match the Neo4j server's log format
(REL8-1762): `Bolt enabled on 0.0.0.0:7687.` and `HTTP enabled on
0.0.0.0:7474.` for a `--host 0.0.0.0` run — bare, no `serve:` prefix, no
auth label, trailing period, the **bound** port — so log-waiting tooling
built for the Neo4j image (testcontainers and friends) works against the
Relate image as a drop-in replacement; the auth story stays on the banner
line above, and the MCP surface keeps the `serve: MCP (streamable HTTP)
listening on …` notice (no Neo4j counterpart to match). Exit codes:
0 on a clean signal shutdown, 1 on startup failures (auth, open, bind),
2 for usage errors (no surface flag, missing `--database` when `--load` is not given, an unknown
flag, a bad port, a repeated or pre-verb `--read-only`, a pre-verb
`-d`/`--database` or a pre-verb `--snapshot-format` — the access, store
and snapshot-format flags are post-verb-only (the access flag also
once-only), and a pre-verb error names the post-verb spelling
(ADR-0306 §6, REL8-1207) — and a query combined with the command):

```bash
relate serve --database ./mydata --http 7474 --mcp 8000
relate serve --load ./snapshot.rl --mcp stdio
# all three surfaces on all interfaces — the container posture (ADR-0249);
# expect the loud plaintext WARNING of ADR-0248 on stderr
relate serve --database /data/graph --host 0.0.0.0 --bolt 7687 --http 7474 --mcp 7475
# Bolt with a Neo4j-shaped HELLO identity, admitting cypher-shell and the
# official Java and Python drivers, which reject a server agent not starting
# with `Neo4j/` (default `Relate/<version>`) (ADR-0293)
relate serve --database ./mydata --bolt 7687 --bolt-identity Neo4j/5.26.0
relate serve --database ./mydata --read-only=live --http 7474
# serve a store another process is writing (ADR-0306/ADR-0480): no writer
# lease, following the writer's commits as they land
relate serve --database ./mydata --http 7474 --tx-idle-timeout-secs 120 --max-open-transactions 64
# bound the HTTP managed-transaction registry (ADR-0435): expire a transaction
# after 120 s idle; a begin beyond the 64-transaction cap is refused with 429/42N91
```

The runnable example is the end-to-end suite
`surfaces/relate-cli/tests/integration/e2e_serve.rs`: it spawns the built binary
with both surfaces on one store, drives a statement through each (raw HTTP
to the query endpoint, an MCP `tools/call` over its HTTP transport),
asserts the shared credential behavior (401 without, success with) on both,
and SIGINTs the server to check the clean shutdown.

A database directory literally named `clone`, `skill`, `upgrade`,
`update`, `telemetry`, `feedback`, `agent-feedback`, `pull`, `info`, or `serve` stays reachable
via `--database` (`relate --database skill`); after `--` the word is a
statement, not a path.

## EXPLAIN and PROFILE output (ADR-0344/0345)

`EXPLAIN <statement>` prints the plan table — and nothing else: the
statement has **no columns and no rows** (ADR-0359; the old single `plan`
column of rendered string lines is gone), so the plan table is the whole
output. The plan text is rendered at this boundary through
`relate-formatter` (`plan_text_lines`), never in the engine.

The `Query:` echo and `Plan:` marker print raw — a statement can be
arbitrarily large, and a box stretched to its width would bury the table —
and every line from the column header onward is the operator table, boxed
with per-column alignment (each `|` lines up) and borders between rows, so
on larger plans the eye cannot slip into the next operator's line:

```
Query: MATCH (p:Person)-[k:KNOWS]->(f:Person) RETURN p.name AS who
Plan:
+------------------+----+----------------------------------+
| Operator         | Id | Details                          |
+------------------+----+----------------------------------+
| + ProduceResults | 0  | 1 item(s)                        |
+------------------+----+----------------------------------+
| | + Expand       | 1  | (p:Person)-[k:KNOWS]->(f:Person) |
+------------------+----+----------------------------------+
```

On a PROFILE tree an operator an index served names it in `Details`: `served by :Person(name)` for a RANGE or TEXT index, `served by <index name>` for a POINT, FULLTEXT or VECTOR index, the same for every spelling of the predicate; an operator no index served carries no such text (ADR-0957).

Each operator names its subject in the `Details` column: a `MATCH` pattern
renders its text (variables, labels, relationship types, quantifier
bounds — `MATCH (:Person)-[:KNOWS*1..2]->(:Person)` shows exactly that),
a node-only pattern is a `NodeByLabelScan` that names its labels
(`AllNodesScan` when it has none), an aggregation (`EagerAggregation`)
names its grouping keys, a `Create`/`Merge` carries its pattern text.
An index-backed start narrates the seek instead (ADR-0486):
`NodeIndexSeek` for an anchored-equality point read on a range-indexed
`(label, property)` pair, `NodeIndexSeekByRange` for a `<`/`<=`/`>`/`>=`
comparison window, the details reading
`RANGE INDEX <var>:<Label>(<prop>) WHERE <prop> <op> <bound>` (a POINT-indexed
`point.distance`/`point.withinBBox` window narrates `NodeIndexSeekByRange` the
same way, the details reading `POINT INDEX <var>:<Label>(<prop>) WHERE
<predicate>` and the estimate the window's candidate count, ADR-0838; A `STARTS WITH` on a range- or TEXT-indexed property narrates `NodeIndexSeekByRange` too (details `RANGE INDEX` or `TEXT INDEX <var>:<Label>(<prop>) WHERE <predicate>`; a TEXT-only pair serves the prefix from its trigrams); a `CONTAINS` or `ENDS WITH` on a TEXT-indexed property narrates `NodeIndexContainsScan` or `NodeIndexEndsWithScan` (details `TEXT INDEX <var>:<Label>(<prop>) WHERE <predicate>`), each with the index's candidate count as the estimate and the scan's strategy and batch facts kept ADR-0902. The bound
as spelled — `$param` or the literal's text), a multi-element pattern's
text after the seek line (the hops the fused operator still walks); the
`Estimated Rows` column carries the seek's own count (the hit count for
the point read, the posting-length window for the range), and a start no
index serves keeps the fused `NodeByLabelScan`/`Expand` narration with
the label-count estimate. A `SEARCH` start keeps the fused `NodeByLabelScan` and names its index source in the details after the `, SEARCH` suffix — `, SEARCH VECTOR INDEX <name>`, `, SEARCH FULLTEXT INDEX <name>`, or `, SEARCH COMBINE (<source>, …)` — so the line shows the candidates come from the index, not a label scan. A per-row keyed lookup — an equality predicate
on a range-indexed pair whose bound is a row expression (`m.id = n.id`),
or a label disjunction served as the per-arm union of keyed postings
(`p:Model OR p:Source`, LABS-1083) — narrates `NodeByLabelSeek`, the
details reading `RANGE INDEX <var>:<Label>(<prop>)` (one target per arm,
comma-joined, no `WHERE` clause: the bound is per row) with no count of
its own, the label-count estimate staying. A lookup on several keys names every index it reads: one `(<prop>, <prop>)` target for a composite index the keys cover, or one target per index joined by ` INTERSECT ` when separate single-property indexes serve them (ADR-0942); a `MERGE` carries the same line in its details.

A seek-started `MATCH` also breaks down in the tree (ADR-0622): the fused
operator carries **display-only child steps** — the seek step itself, then
one `Expand` step per hop of the pattern, in pattern order —

```
NodeIndexSeek  RANGE INDEX p:Person(name) WHERE name = 'Alice'
  NodeIndexSeek  RANGE INDEX p:Person(name) WHERE name = 'Alice'
  Expand         (p:Person)-[:ACTED_IN]->(m:Movie)
  Expand         (m:Movie)<-[:ACTED_IN]-(co:Person)
```

Each step carries its own `Estimated Rows` (chained off the seek count
through the planner's degree ladder); the seek step alone carries
measured values on a `PROFILE` tree (its seek-phase time and node reads —
no per-hop counter exists, and the hop steps carry none rather than copy
the parent's). Execution is unchanged — the clause stays the executed
unit (ADR-0344) — and every step is flagged fused on the wire with its
parent operator id, never carrying the operator metric block, so a
consumer that requires per-operator metrics skips them (the speedscope
export does; the timeline is the executed operators).

In the machine modes, an `EXPLAIN` statement emits the **structured plan**
— the tree itself, in Neo4j's structured-plan field shape, the
agent-native form — and nothing else: no columns, no rows. The root's
`args` additionally carry the Neo4j-facing args (ADR-0357):
`string-representation` — the plan text this boundary rendered through
`relate-formatter` (ADR-0359), headed by the
`Cypher`/`Planner`/`Runtime` lines tooling parses and showing the same
boxed operator table as `-mode table` — `version`, the `planner*`/`runtime*`
identity args (named honestly `relate`) and — on a `PROFILE` tree —
`Memory`; child nodes keep the engine's own args.

`-mode json` emits the object form: one `{"plan": ..., "queryType": ...,
"notifications": [...]}` object for an `EXPLAIN` statement, `{"data": [...],
"plan": ..., "queryType": ..., "notifications": [...]}` for a `PROFILE`
statement (the wrapped statement's own rows beside the plan). `queryType` is
the plan-derived query type (`r` / `w` / `rw` / `s`, ADR-0162/ADR-0332) — the
classification a `relate query --classify` run reports (ADR-0773). `-mode
jsonl` emits one line per data row, then
one final plan line (`{"plan": ..., "queryType": ..., "notifications": [...]}`; an `EXPLAIN`
statement has no rows, so the plan line is the whole output). `-mode
envelope` carries the same `"plan"`, `"queryType"` and `"notifications"` keys beside
`columns`, `columnTypes`, `rows` and `truncated` — an `EXPLAIN` envelope
has empty `columns`/`rows`. The `notifications` list is the complete
engine-native notification shape (ADR-0363 decision 9; see
[Query notifications](#query-notifications-adr-0363)), unfiltered — the
text modes' plan-warning exclusion is a rendering rule, not a transport
rule. Key order is not significant, but it is deliberate: the binary
serializes through `serde_json` with member order preserved (ADR-0634),
so objects appear in the encoder's construction order (`"plan"` before
`"notifications"`), and consumers match by key name, never by position:

```
$ relate --database demo.cypherl -mode json "EXPLAIN MATCH (p:Person)-[k:KNOWS]->(f:Person) RETURN p.name AS who"
{"plan":{"args":{"Details":"1 item(s)","Id":0,"planner":"relate","planner-impl":"relate","planner-version":"1.2.1","runtime":"relate","runtime-impl":"relate","runtime-version":"1.2.1","string-representation":"Cypher 25\n\nPlanner relate\n\nRuntime relate\n\nRuntime version 1.2.1\n\nQuery: MATCH (p:Person)-[k:KNOWS]->(f:Person) RETURN p.name AS who\nPlan:\n+------------------+----+----------------------------------+\n| Operator         | Id | Details                          |\n+------------------+----+----------------------------------+\n| + ProduceResults | 0  | 1 item(s)                        |\n+------------------+----+----------------------------------+\n| | + Expand       | 1  | (p:Person)-[k:KNOWS]->(f:Person) |\n+------------------+----+----------------------------------+","version":"25"},"children":[{"args":{"Details":"(p:Person)-[k:KNOWS]->(f:Person)","Id":1,"PatternEngine":"auto"},"identifiers":[],"operatorType":"Expand"}],"identifiers":[],"operatorType":"ProduceResults"},"queryType":"r","notifications":[],"timings":{"elapsed_ms":1.313,"parse_ms":0.971,"plan_ms":0.0095,"execute_ms":0.331333,"lex_parse_ms":0.010125,"rewrite_ms":0.001291,"lower_ms":0.01275,"result_generation_ms":0.0},"planCache":"miss"}
```

```
$ relate --database demo.cypherl -mode envelope "EXPLAIN MATCH (p:Person)-[k:KNOWS]->(f:Person) RETURN p.name AS who"
{"columns":[],"columnTypes":[],"rows":[],"truncated":false,"plan":{"args":{"Details":"1 item(s)","Id":0,"planner":"relate","planner-impl":"relate","planner-version":"1.2.1","runtime":"relate","runtime-impl":"relate","runtime-version":"1.2.1","string-representation":"Cypher 25\n\nPlanner relate\n\nRuntime relate\n\nRuntime version 1.2.1\n\nQuery: MATCH (p:Person)-[k:KNOWS]->(f:Person) RETURN p.name AS who\nPlan:\n+------------------+----+----------------------------------+\n| Operator         | Id | Details                          |\n+------------------+----+----------------------------------+\n| + ProduceResults | 0  | 1 item(s)                        |\n+------------------+----+----------------------------------+\n| | + Expand       | 1  | (p:Person)-[k:KNOWS]->(f:Person) |\n+------------------+----+----------------------------------+","version":"25"},"children":[{"args":{"Details":"(p:Person)-[k:KNOWS]->(f:Person)","Id":1,"PatternEngine":"auto"},"identifiers":[],"operatorType":"Expand"}],"identifiers":[],"operatorType":"ProduceResults"},"queryType":"r","notifications":[],"timings":{"elapsed_ms":0.341,"parse_ms":0.272,"plan_ms":0.0087,"execute_ms":0.059,"lex_parse_ms":0.0078,"rewrite_ms":0.0006,"lower_ms":0.0093,"result_generation_ms":0.0},"planCache":"miss"}
```

`-mode toon` emits the terse structural form — one `plan:` entry with the
tree beneath it, then one `notifications:` entry with the complete
notification list, then one `queryType:` entry with the plan-derived query
type as a bare token (`r` / `w` / `rw` / `s`), then the `timings:` and
`planCache:` entries, all
rendered by toon's nested-value rule (inline compact JSON); a `PROFILE`
statement emits its `rows[...]` block first, then those blocks:

```
$ relate --database demo.cypherl -mode toon "EXPLAIN MATCH (p:Person)-[k:KNOWS]->(f:Person) RETURN p.name AS who"
plan:
  {"args":{"Details":"1 item(s)","Id":0,"planner":"relate","planner-impl":"relate","planner-version":"1.2.1","runtime":"relate","runtime-impl":"relate","runtime-version":"1.2.1","string-representation":"Cypher 25\n\nPlanner relate\n\nRuntime relate\n\nRuntime version 1.2.1\n\nQuery: MATCH (p:Person)-[k:KNOWS]->(f:Person) RETURN p.name AS who\nPlan:\n+------------------+----+----------------------------------+\n| Operator         | Id | Details                          |\n+------------------+----+----------------------------------+\n| + ProduceResults | 0  | 1 item(s)                        |\n+------------------+----+----------------------------------+\n| | + Expand       | 1  | (p:Person)-[k:KNOWS]->(f:Person) |\n+------------------+----+----------------------------------+","version":"25"},"children":[{"args":{"Details":"(p:Person)-[k:KNOWS]->(f:Person)","Id":1,"PatternEngine":"auto"},"identifiers":[],"operatorType":"Expand"}],"identifiers":[],"operatorType":"ProduceResults"}
notifications:
  []
queryType:
  r
timings:
  {"elapsed_ms":0.544,"parse_ms":0.437,"plan_ms":0.016,"execute_ms":0.09,"lex_parse_ms":0.016,"rewrite_ms":0.0015,"lower_ms":0.024,"result_generation_ms":0.0}
planCache:
  miss
```

In `-mode table`, the human-readable presentation, the data table (a
`PROFILE` statement's own rows) stays on **stdout** — pipeable, `jq`-clean —
and the plan table prints on **stderr**, where the terminal shows it and a
pipe does not; `EXPLAIN` has no data table, so its plan table is the whole
stderr output. The notification block follows the plan table on stderr
(ADR-0363 decision 8). `-mode markdown` prints the data rows on stdout and
the complete notification list after them (it has no plan table);
`-mode csv` and `-mode cypher` print the rows only. `-mode cypher` writes
one replayable `CREATE ({…})` per row; a column, or a key of a map inside a
value, whose name holds a control or format character is **not written**: a
backticked identifier decodes no escape, so no spelling of that name replays
as the same key. The row's `CREATE` omits the pair and a `// column … NOT
WRITTEN, skipped` comment names the column and the reason (as it does for a
value with no Cypher literal form), so a replay never stores a different key
and a reader cannot take the `CREATE` for complete. The machine modes carry
the plan and the notifications inside their own payload.


The `EXPLAIN`/`PROFILE` preamble is stripped from the `Query:` echo; a
`CYPHER 25` preamble stays — the one accepted spelling, a no-op; every
other `CYPHER <n>` integer fails at parse with
`UnsupportedCypherVersion: <n> is not a valid option for cypher version. Valid options are: 25`
(ADR-0584). `| +` glyphs nest each clause beneath
the one it feeds (`ProduceResults` outermost); `Union`/`UnionAll` carry
multi-part pipelines as children, `Next` carries chained `NEXT` stages.
The `Estimated Rows` column appears on `EXPLAIN` and `PROFILE` alike
whenever any operator carries an estimate — filled at tree construction
from the store's cardinality hints (ADR-0218): a single-label scan's
label row count, a single typed relationship's type count; a node
without a covering signal renders the shared unavailable spelling `-`,
never a fabricated number. Actual-metric columns appear only on `PROFILE`
trees: `Rows`, `Time (ms)`, `Total (ms)`, `Db Hits`, the gated
`Nodes`/`Rels`/`Degree` kind columns, `Memory (Bytes)`, and
`Expression Built (Bytes)`.
A plan where some operator never ran (the starved-operator shape: a scan
that yields no row, so the expansion over it is skipped) also gains an
`Executed` column right after the operator's own cells (LABS-343): `✓`
for an operator that ran, `x` for one that never did — one at-a-glance
run state **alongside** the `(never executed)` marker the metric cells keep: the two
serve different readers and both are deliberate — the per-cell marker is the
signal (a starved operator's cells would otherwise show bare zeros, which read
as real data), while the column summarizes the whole tree in one place. Both
derive from the one `never_executed_node` predicate, never two policies.
An all-executed plan gains no such column.
`Db Hits` is the operator's store-access count: the hop expansions and
neighbor walks its clause performed **plus the node-store reads a scan or
index seek made** — every node a scan examines and every index posting
read counts, not only those that match (ADR-0567; LABS-375 — before the node
reads were counted, `MATCH (n)` reported 0); The kinds behind that total render as their own columns in plain words
(ADR-0397): **`Nodes`** (node-record reads — a scan, label-match or
index-seek candidate each), **`Rels`** (relationships followed to their
other endpoint), **`Degree`** (adjacency entries enumerated — "who is
this node connected to?", one per neighbor a walk read), between
`Db Hits` and `Memory (Bytes)`. A kind column renders only when some
operator in the tree reported a nonzero count of that kind (a plan with
no pattern walk gains no `Rels`/`Degree` columns), and a zero renders
**empty** —
a measured absence as visual absence, so the nonzero counts stand out
vertically; the shared `-` spelling stays reserved for "not produced".
The machine modes keep the three named fields in full
(`Hops`/`NeighborWalks`/`NodeReads` in the wire args, `hops`/`walks`/
`node_reads` in the plan document). On a walk the operator's
`Details` cell also names the chosen start: `[start #k, backward|forward,
bound-pivot|cheapest|seek-anchored|index-0]` (LABS-369) — a displaced
start (an index seek that became a backward traversal) names itself
instead of showing up only as a large `Db Hits`; a clause whose interior
ran the ADR-0468 batch scan/filter/project chain marks itself
`[batched]` (LABS-359) the same way, and its filter's zone skips —
conjunct-batch evaluations the chunk's derived per-column min/max zone
provably replaced with the correct empty survivor set (LABS-645) — mark
themselves `[zone-skips N]` when nonzero; a clause the frontier-NFA QPP
kernel served (ADR-0478 — a quantified-path shape with a pair-shaped
answer contract) marks itself
`[frontier edges=N levels=L endpoints=P]`, its BFS run counters;
`Total (ms)` is the cumulative form of `Time (ms)` (cumulative vs
self): the operator's own elapsed time **plus every descendant's** — the
cost of the sub-pipeline it heads, the way Postgres' `EXPLAIN ANALYZE`
reports a node's subtree total. A leaf operator's total equals its own
time; the root's total is the whole pipeline's cost. It renders on every
metrics-carrying node, derived at the table layout through the one
subtree fold in the model's plan vocabulary — the engine's producer does
not stamp it, exactly like the `Est/Actual` ratio.
`Memory (Bytes)` is the row-materialization bytes, the summed logical size
(ADR-0042) of the rows the operator produced — a streaming operator that
materializes no rows (a node scan feeding a sink) reports 0, which is the
metric's meaning, not a missing stamp; stateful operators' non-row state
(aggregation tables, sort buffers) is a follow-up.
`Expression Built (Bytes)` is **construction-work telemetry**, not memory
usage (ADR-0463): the total size of the values the operator's clause built
(`range`, concatenation, a comprehension output, a reducer accumulator,
`collect`, `UNWIND`). It is a cumulative per-clause figure — values are
dropped as the statement runs, so peak live memory is lower — and it is
never an enforcement total. The enforcement itself is per allocation: one
built value over the `--expression-memory-limit` cap (default 256 MiB) is
refused; a list slot is 32 bytes, so `range` and `coll.flatten` (which
allocate exactly their element count) fit up to about 8.39 million elements
under the default cap. It is reported separately from `Memory (Bytes)` so a
reader can tell a row-materializing operator from one that built values.
`Memo` (ADR-0654) reports the expression memos (ADR-0640) the operator's
stage ran, as `hits/probes` — `90/100` is ninety answers served from a memo
table out of a hundred lookups — suffixed `*` when any of the operator's
memos gave up at its hit-rate review (`1/2000000*`), and empty on an
operator that ran none. It sits after `Expression Built (Bytes)` and
renders **only when the statement used a memo** (some operator, or the
root, carries the group): a plan whose statement probed no memo has no
`Memo` column, never an always-empty one. The constructor memos
(`datetime(<string>)`) serve any expression in the statement, so their
counts appear on the root row, added to the root's own. The memo tables'
bytes, refusals and inserts are in the machine modes (`MemoBytes`,
`MemoRefused`, `MemoInserts`) — never folded into `Memory (Bytes)`, which
counts result rows. Neither page-cache columns nor other Neo4j cache columns
exist: the engine is in-memory (ADR-0344). On `PROFILE` trees that carry
estimates, an `Est/Actual` column renders the estimated-vs-actual ratio
per operator (`25.0x`), flagged with `!` when the estimate overshoots the
actual rows by 10x or more; an operator without both facts renders `-`.
An operator whose rows the engine did not count (a fold with no tally, such as
the multi-source reachability fold or the existence probe, ADR-0866) renders
`-` in its `Rows` cell and carries no ratio and no `EstimationMiss`; its time,
reads and memory stay measured.
An operator whose input clause produced no rows and that produced none
itself (never executed) renders `(never executed)` in its metric cells —
never zeros; the tree's root always renders its actual numbers.

A `Warnings` column appears when any operator carries a typed plan
warning, and a `Warnings:` footer line after the table summarizes every
one of them by the affected operator's id. Three warnings exist, each
detected at plan-tree construction (`EXPLAIN` and `PROFILE` alike unless
noted):

| Warning | Fires on | Message |
| --- | --- | --- |
| `CartesianProduct` | a multi-pattern `MATCH` whose patterns share no join anchor (no node variable appears in more than one pattern) | `the MATCH patterns share no join anchor` |
| `AllNodesScan` | a label-less scan (`MATCH (n)`) while the store carries a property index and no `SEARCH` supplies the node's binding — the message advises a label and names no index, since no index serves an unlabeled pattern; a `SEARCH` that binds the node reads its index, not the node store, so the warning would be false and does not fire | `the scan matches every node; add a label to narrow it` |
| `LabelDisjunctionScan` | a folded label disjunction no seek serves (LABS-1083) — the scan answers per disjunct label, never every node; the message names the predicate's own per-label `:Label(property)` pairs as the suggestion, never an unrelated store index | `the disjunction scan answers per label; consider the property index (:Model(id), :Source(id))` |
| `EstimationMiss` | `PROFILE` only: an operator whose estimate overshoots its actual rows by 10x or more — the same policy that flags the `Est/Actual` cell with `!` | `estimated rows 10x or more above the actual rows` |

The warning rides beside the affected operator's row (a node without one
renders `-` in the column) and, in the machine modes, the structured
plan's nodes carry a `warnings` list — `EstimationMiss`,
`CartesianProduct`, `AllNodesScan`, `LabelDisjunctionScan` — present only on the nodes that carry
one. Each entry is `{"name": …, "severity": …}` plus the `index` payload when
the warning has one (ADR-0916). `warnings` means the findings attached to an
operator, of any severity: `severity` (`INFORMATION` or `WARNING`) is the
severity of the matching notification, read from the same row, so the plan
and the notifications agree (all four kinds are `INFORMATION`, as in
ADR-0363). The text table carries the message only.

### Query notifications (ADR-0363)

`EXPLAIN` and `PROFILE` also derive one flat notification list beside the
plan (`QueryResult::notifications()`): the three plan-warning kinds above plus
every statement- and operator-scoped diagnostic — an unbounded
variable-length pattern, a missing range index, a label/relationship
type/property key the catalog does not know, a deprecated function or
procedure, a scope-less `CALL { … }`. Each entry carries a stable `code`, a
GQLSTATUS (`gql_status`), a severity (`INFORMATION` or `WARNING`), a
category (`PERFORMANCE`, `UNRECOGNIZED`, `DEPRECATION`, `SCHEMA` or `HINT`), a title, the
instance `description` (the diagnosis) and a runnable `remedy` (the
action). A plain run derives no list, with one exception (ADR-0876): a schema
statement that applied nothing — `CREATE … IF NOT EXISTS` over an existing
index or constraint that holds the name or schema, `DROP … IF EXISTS` of a
missing one — carries its `00NA0`/`00NA1` notification, the same entry its
`EXPLAIN` derives, in every mode below.

Rendering per mode:

| Mode | Notifications |
| --- | --- |
| `table` | one `Notifications:` block after the plan table (both on stderr, keeping stdout the pipeable data), one line per entry — `<SEVERITY> <gql_status> <code>: <description> Remedy: <remedy>`, prefixed `Id <id>: ` on an operator-scoped entry. The three plan-warning kinds are excluded: the plan table's `Warnings` column and footer are their only rendering, so a kind is never printed twice (ADR-0363 decision 8). The block is absent when the filtered list is empty. |
| `markdown` | the same block after the rendered rows (markdown never renders the structured plan table), carrying the complete list — the three plan-warning kinds included, because no plan table prints them in this mode. |
| `envelope` | `"notifications": [...]` on every result envelope — always present, an empty array on a plain run except a skipped schema statement — carrying the complete native shape below. |
| `json` | on an `EXPLAIN`/`PROFILE` result, one `{"plan": ..., "notifications": [...]}` object; a plain result stays a bare row array with no list wrapper, except that a skipped schema statement renders `{"data": [], "notifications": [...]}`. |
| `jsonl` | the same plan object as one line for `EXPLAIN`/`PROFILE`; plain results stay one row object per line, plus one `{"notifications": [...]}` line after a skipped schema statement. |
| `toon` | one `notifications:` entry beside `plan:`, the complete list as inline compact JSON (also after a skipped schema statement). |
| `csv`, `cypher` | rows only — no notification rendering. |

Each native entry's keys are `code`, `gql_status`, `severity`, `category`,
`title`, `description`, `remedy`, plus `operator_id` on operator-scoped
kinds (the plan node's `Id` column value). Example over a store holding a
`:Person` and a `:City` node:

```
$ relate --database demo.cypherl --mode table "EXPLAIN MATCH (a:Person), (b:City) RETURN a, b"
Query: MATCH (a:Person), (b:City) RETURN a, b
Plan:
...
Warnings: Id 1: the MATCH patterns share no join anchor
```

That plan-warning kind stays in the plan table (column and footer); the
`Notifications:` block appears only for the other kinds, for example:

```
Notifications:
WARNING 01N50 Neo.ClientNotification.Statement.UnknownLabelWarning: The label `Persn` does not exist in this database. Remedy: Check the spelling; the label exists after the first write that creates it, and no index or constraint uses the unknown name.
Id 3: INFORMATION 03C91 Relate.Notification.Statement.MissingIndex: the equality predicate on email filters :Person without a range index on (:Person {email}) Remedy: CREATE INDEX relate_Person__email FOR (n:Person) ON (n.email)
```

The same list in the envelope's native shape:

```json
{"code":"Neo.ClientNotification.Statement.CartesianProduct","gql_status":"03N90","severity":"INFORMATION","category":"PERFORMANCE","title":"Cartesian product","description":"the MATCH patterns share no join anchor","remedy":"Give the patterns a join anchor: reuse a node variable across them, or add a pattern that relates their endpoints; otherwise run them as separate queries.","operator_id":1}
```

`PROFILE <statement>` executes through the normal dispatch and returns
the wrapped statement's own columns and rows unchanged, with the
structured plan tree (`Rows`, `Time (ms)`, `Total (ms)`, `Db Hits`,
the gated `Nodes`/`Rels`/`Degree` kind columns, `Memory (Bytes)` and
`Expression Built (Bytes)` per operator, plus the walk's
`[start …]` on a walking operator's details) stamped beside them
(ADR-0344 phase 2, ADR-0375). The plan
**accompanies** the data, never replacing it: `-mode table` prints the
data table on stdout, then the plan table on stderr — exactly EXPLAIN's
plan table plus the metric columns (and the `Est/Actual` column when any
operator carries an estimate):

```
$ relate --database demo.cypherl -mode table "PROFILE MATCH (p:Person)-[k:KNOWS]->(f:Person) RETURN p.name AS who"
+-------+
| who   |
+-------+
| "Ada" |
+-------+

Query: MATCH (p:Person)-[k:KNOWS]->(f:Person) RETURN p.name AS who
Plan:
+------------------+----+----------------------------------+------+-----------+---------+----------------+
| Operator         | Id | Details                          | Rows | Time (ms) | Total (ms) | Db Hits | Nodes | Rels | Degree | Memory (Bytes) | Expression Built (Bytes) |
+------------------+----+----------------------------------+------+-----------+------------+---------+-------+---------+-----------+----------------+--------------------+
| + ProduceResults | 0  | 1 item(s)                        | 1    | 0.043     | 0.314      | 0       |       |         |           | 39             | 0                  |
+------------------+----+----------------------------------+------+-----------+------------+---------+-------+---------+-----------+----------------+--------------------+
| | + Expand       | 1  | (p:Person)-[k:KNOWS]->(f:Person) | 1    | 0.271     | 0.271      | 3       | 2     | 1       |           | 116            | 0                  |
+------------------+----+----------------------------------+------+-----------+------------+---------+-------+---------+-----------+----------------+--------------------+
```

The `Peak Working Set (Bytes)` column appears when any profiled operator
retained a nonzero working set (ADR-0871). The `Memo` column appears when the
statement used an expression memo; see the [executable memo example](examples/profile_memo.md).

In the machine modes the structured plan's `args` carry `Rows`, `TimeNs`,
`DbHits`, `MemoryBytes`, `ExpressionBuiltBytes`, `Hops`, `NeighborWalks`,
`NodeReads`, `SeekTimeNs` and `WalkTimeNs` together on every profiled
operator, plus `PeakWorkingSetBytes` when nonzero (and
`StatementPeakWorkingSetBytes` on the root when nonzero, ADR-0871), plus `StartElement`/`StartBackward`/`StartReason` when the
operator walked and `Batched` when it ran the ADR-0468 batch
scan/filter/project chain (LABS-359; the wire `plan`/`profile` value,
ADR-0345, ADR-0375) — and `ZoneSkips` when that chain's filter
zone-skipped, its count of conjunct-batch evaluations the chunk's derived
per-column min/max provably replaced with the correct empty survivor set
(LABS-645; only when nonzero), and the frontier-NFA QPP kernel's run
set when it served the clause (ADR-0478, ADR-0516 — the
`FrontierEdges`/`FrontierLevels`/`FrontierEndpoints` trio plus
`FrontierCells` (the (node, state) pairs the runs created) and the NFA
rung's own facts: `FrontierMemoHits`/`FrontierMemoMisses` (the
re-arrival rule's verdict-table asks), the admission asks by verdict
`FrontierRepresentativeProofs`/`FrontierSearchProven`/
`FrontierSearchDisproven`/`FrontierDeclinedExhausted`, and the
`FrontierBudgetFraction` float — the rule's spent work over its budget
constant, `1.0` a run the budget cut; only when engaged, the set
together) — and the
expression-memo group when a memo was probed on the operator (ADR-0654;
presence-only, the set together): `MemoProbes`, `MemoHits`, `MemoInserts`,
`MemoRefused`, `MemoBytes` (the memo tables' allocation, never part of
`MemoryBytes`) and `MemoDisabledCount`, with the root's `MemoKinds` — a list
of the memo type names (`node-label`, `datetime`) behind its sums — and the
`CALL { … } IN TRANSACTIONS` batch facts on the `CallSubquery` operator
(ADR-0681; presence-only when the arm ran batches, the seven integers
together): `InTxBatches`, `InTxCommitted`, `InTxRolledBack` and the
per-batch maxima `InTxPeakInputRowsBytes`/`InTxPeakOutputRowsBytes`
(the largest input batch's and installed output's retained row bytes),
`InTxPeakScratchBytes` (the most scratch one batch created, redo
excluded) and `InTxPeakWalBytes` (the most redo-log bytes at a commit —
the WAL payload), the `Details` cell marking the operator
`[in-tx batches=N committed=M rolled-back=K]` and `[in-tx-peak …]`; the
same operator's plan children are the body's operators, EXPLAIN and
PROFILE both, behind the pipeline's data-flow child — and `FrontierDeclineReason` (ADR-0516, ADR-0582) when the rung did
not serve the clause: the typed reason's stable name. A run-time decline
(`rearrival-budget`, ADR-0516, `table-budget`, the sparse tables'
allocation ceiling, ADR-0521, or `short-cap`, a capped run whose BFS ended
before the cap filled — its pair-level witnesses cannot answer the
full-enumeration question the cap admitted) sits beside the counters of the run that
declined; a plan-time gate's reason (`conjunct`, `nfa-shape`, `cost`,
`full-enumeration`, `path-count`, `ordered-cap`, `path-consumer`, `mode`,
`carrying-row`, `pinned-binding`, `nested-spine`, `all-reduce-group`,
`guarded-group`, `multiple-patterns`) names the first gate that kept a
single-quantified-pattern clause off the rung, with no counters (it never
ran). `SeekTimeNs`/
`WalkTimeNs` are the phase times (LABS-448): the elapsed time the
candidate resolution (`NodeReads`) and the relationship traversal
(`Hops`/`NeighborWalks`) each spent, inclusive of a multi-element
pattern's nested phases — zero for a clause that does no pattern work.

`KernelRung` (LABS-1117) names the traversal rung that actually served
a `MATCH` clause: `chain` (the unrolled fixed-k kernel), `hub-star`
(the hub candidate intersection), `frontier-nfa` (the frontier-NFA
rung), `shortest-route` (the layered shortest-path search answered at
least one of the clause's `SHORTEST` evaluations), or `walker` (the
per-row walker, every gate's decline). The
chain rung emits `KernelHops` beside it; no other rung carries a hop
count, and a non-`MATCH` clause, a `MATCH` a fold answered, or a `MATCH`
the batch scan/filter chain answered (`Batched`) emits no `KernelRung`; a
`SEARCH` `MATCH` emits `walker` (it walks the pattern per row). On every
`MATCH`
operator, EXPLAIN and PROFILE alike also emit `PatternEngine` — the
store's `RELATE_PATTERN_ENGINE` mode (`auto`, `nfa`, or `walk`), the
one static rung fact the plan can state: the rungs themselves are
runtime choices inside an operator, so EXPLAIN names the mode that
governs the gates and PROFILE's `KernelRung` names the executed rung.
The plan table's `Details` cell marks the executed rung
`[kernel chain hops=3]`, `[kernel hub-star]`, `[kernel frontier-nfa]`,
`[kernel shortest-route]`, or `[kernel walker]`.

`VectorScanValue`, `VectorScanCompanion` and `VectorScanFilterFirst`
(ADR-0424, ADR-0894) count the vector similarity scans a clause ran, by the
path that served each: the binary companion's prune and exact rerank, or the
exact `Value` sweep it declines to (a view with uncommitted writes, a
relationship or multi-label index, a vector the companion cannot code; the
packed `f32` matrix was deleted, ADR-0786) — and, beside the sweep, the
scans the filter-first pre-filter served (ADR-0892), a `0` there being the
score-first decline. The three keys are emitted together, with the metric
set, on an operator that ran at least one scan — a zero names a path that
did not serve — and are absent otherwise. EXPLAIN states the static half:
an eligible filtered search's MATCH operator carries `filter-first:
eligible` in its `Details` (a single-label node vector index with at least
one property filter and the engine switch on), never a claim about the run. The companion returns exact scores, but
its id set is approximate (ADR-0801): the scan keeps the best
`expansion x limit` rows by estimated score and reranks those exactly,
nothing after, so recall is set by `vector.default_search_expansion_factor`
(floored at 24). On real embeddings (Cohere Embed v3, 200 held-out
queries) recall@10 measured 1.000 at both 100,000 x 1024 and 1,000,000 x
1024, and recall@20 1.000 at 100,000 and 0.9997 at 1,000,000 (per-query
minimum 0.95); unstructured and degenerate data recall is
lower. Raise the factor for more recall. This is the one place the serving
path is visible.

A `COMBINE` (ADR-0897) adds three PROFILE facts and one EXPLAIN marker.
EXPLAIN's `Details` renders each source inside `SEARCH COMBINE (…)` and marks
every vector source the filter-first gate accepts `(filter-first: eligible)`
— nested sources included, a fulltext source never. PROFILE carries
`FulltextScanPostingsRead`, `FulltextScanDocsScored`, `FulltextScanCorpusWarm`,
`FulltextScanCorpusBuilt` (derived: the sum of the three build outcomes),
`FulltextScanCorpusCold`, `FulltextScanCorpusRebuilt`,
`FulltextScanCorpusStatementBuilt`, `FulltextScanCorpusDelta`,
`FulltextScanCorpusDocuments`, `FulltextScanBuildEnumerateNs`, `FulltextScanBuildReadTokenizeNs` and
`FulltextScanBuildAssembleNs` (ADR-0930, ADR-0973; together, on an operator that ran a
fulltext scan: posting entries read, documents scored, corpus resolves served
warm, built cold in the shared cache, rebuilt there after a write, built by
the statement because the shared cache could not serve its snapshot, or (an
exact-term hit after a few edits) ranked from the stale cached corpus plus the
edited documents with no build, the
documents those builds processed and the nanoseconds they spent enumerating,
reading and tokenizing, and assembling — `0` is "no build ran", a build that
ran never reports `0`), and on the `COMBINE` operator `CombineFusedEntries` and
`CombineFusedBytes` (the fused set's size and the workspace bytes the fused
maps charged, summed over input rows) with a `CombineSources` list: one map
per source in first-seen order carrying `Source` (the 0-based ordinal path,
`"1.0"` for the first source of the nested `COMBINE` that is the outer one's
second), `Kind` (`vector`, `fulltext`, `combine`), `Index` (absent on a
nested combine), `Candidates` (the fetched list's length summed over input
rows) and the group of its kind spelled as above — `VectorScanValue`,
`VectorScanCompanion`, `VectorScanFilterFirst` for a vector source (the path
that served that source), the twelve `FulltextScan*` keys for a fulltext source,
neither for a nested combine (its inner sources carry the scans). The
operator's own `VectorScan*` group stays the sum over its sources. None of it
changes rows, order, scores or errors.

The deprecated `_profile_plan`/`_profile_time`/`_profile_rows`/
`_profile_mutations` columns are **removed** (ADR-0345's sanctioned
phase-2 removal — a breaking change recorded in the CHANGELOG): the
tree strictly exceeds what they approximated, and the mutation
counters remain available on `QueryResult::stats`.

## Speedscope export

`--mode speedscope` (`-mode speedscope`, ADR-0349) exports a **`PROFILE`** statement's
plan tree as one speedscope evented-profile JSON document, loadable at
<https://www.speedscope.app> — one frame per operator (`"{operator} {id}"`,
pre-order) and one `O` (open) plus one `C` (close) event per operator, `at`
values in nanoseconds:

```
$ relate --database demo.cypherl -mode speedscope "PROFILE MATCH (p:Person) RETURN p.name AS who"
{"$schema":"https://www.speedscope.app/file-format-schema.json","exporter":"relate@0.12.4","profiles":[{"endValue":256000,"events":[{"at":0,"frame":0,"type":"O"},{"at":256000,"frame":0,"type":"C"}],"name":"relate PROFILE","startValue":0,"type":"evented","unit":"nanoseconds"}],"shared":{"frames":[{"name":"ProduceResults 0"}]}}
```

The document is the upstream file-format shape
(`$schema` = `https://www.speedscope.app/file-format-schema.json`,
`shared.frames`, one `evented` profile with `startValue`/`endValue` and a
balanced, non-decreasing `events` list, `unit: nanoseconds`).

The event timeline is an approximation, not a recording: the PROFILE tree
carries per-operator **inclusive** times only — no offsets — so each parent's
interval is its own inclusive time and its children are laid out sequentially
within it. When the children's inclusive times sum past the parent's (whole-arm
measurement can double-count shared work), the children's intervals are scaled
down proportionally to fit, so every parent's interval contains its children's
and the event order stays balanced — the property speedscope's importer
requires.

So the outer span (`endValue`) is the root operator's **inclusive** `TimeNs`,
not its own time, and a child can show a shorter interval than its `TimeNs`
after scaling; the interval widths are proportional shares, not measurements.
When the children's times sum to less than the parent's, the remainder is the
parent's own time and appears as the gap after the last child. An operator
whose own `TimeNs` is `0` (for example one folded into its child) takes the sum
of its executed children's spans instead, so the flame graph wraps the child's
work rather than collapsing the operator to zero width. Fused display-only
steps carry no operator metrics and are not exported.

The mode is honest about what it cannot export: a plain query (no plan tree)
or an `EXPLAIN` statement (a tree without PROFILE metrics) is an error —
`speedscope mode requires a PROFILE statement: per-operator times are what it
exports (...)` — on stderr, exit code 1. There is no empty profile.
## Query-run errors

A failing statement, a failed open, or a failed session connect in a query run
(one-shot, piped stdin) prints the same human line on stderr as before and
exits with a code from the closed map below (ADR-0194). The map is shared with
`neo4j-cli`; the codes this CLI does not produce yet are reserved.

| Exit | `code` | When |
| --- | --- | --- |
| `0` | | success, including an empty result |
| `1` | `fatal_error` | runtime failure: store open or I/O error, capacity limit, query execution failure, internal error, failed final checkpoint |
| `2` | `usage_error` | unknown flag, bad or missing value, extra positional ([Help and usage errors](#help-and-usage-errors)) |
| `3` | `not_found` | reserved |
| `4` | `auth_error` | reserved |
| `5` | `conflict` | write-write conflict, or the store is locked by another opener |
| `6` | `validation_error` | the statement is rejected: syntax, semantic, argument or type error (including a write on a `--read-only` database, and a commit a folder codec refuses as `unsupported`, ADR-0837) |
| `7` | `timeout` | a statement exceeded `--timeout` (ADR-0241); the stderr line reads `Error: query timed out after <duration>` |
| `8` | `upstream_error` | reserved |

A label, relationship type or property key that is empty or contains a null
byte is a `validation_error` (exit 6, ADR-1027): `relate "CREATE (:``)"` fails
with `42I11: '' is not a valid token name. Token names cannot be empty or
contain any null-bytes.` pointing at the name, and the same text refuses an
empty key in a bound map (`SET n += $m`). Map-literal keys, aliases and
`n[$k]` stay accepted. A script or dump that named an empty token ran before
and now fails.

In `json`, `jsonl` and `envelope` output modes a failure also prints one compact JSON object
on stdout, after any rows already written, so `... | jq` sees the cause:

```json
{"error":{"code":"validation_error","exit_code":6,"kind":"syntax","message":"syntax error: …","retryable":false}}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `code` | string | the stable class name from the table; branch on this |
| `exit_code` | number | the process exit code, equal to the table row |
| `kind` | string | the engine error variant: `syntax`, `semantic`, `argument`, `type`, `execution`, `conflict`, `capacity`, `storage`, `locked`, `io`, `internal` |
| `message` | string | the sanitized text also printed on stderr |
| `retryable` | boolean | `true` only for a write-write `conflict`; a locked store is not retryable until its other opener exits |
| `statement` | number | present only for a multi-statement run: the 1-based index of the failed statement |
| `statements` | number | present with `statement`: how many statements the input held |
| `committed` | number | present with `statement`: how many earlier statements are durable — autocommit statements and the whole of committed `.begin`…`.commit` blocks; a block closed by `.rollback` counts none of its statements, and while an explicit `.begin` transaction is open, its statements (from the `.begin` on) are not durable either |
| `column` | number, optional | syntax errors only (ADR-0290): the 1-based character column the error points at, within `source` |
| `source` | string, optional | syntax errors only: the line of the statement the parser echoed, sanitized to one line |
| `line` | number, optional | syntax errors: the 1-based line within the statement (with `offset`, see "Where a rejected statement points") |

Position fields are absent, never `null` or `0`, when the position is unknown
and for every other `kind`. A syntax error at the end of the statement points
just past its last token. They are
relative to the statement the parser was given, not to the script it came from:
a script is split into statements first, so for the second statement of a
script `source` is that statement's text. `message` is unchanged.

On stderr a syntax error that echoed its source prints the first line as it
always was, then the source and a caret under the offending token on their own
lines, indented two spaces. The source is sanitized like any engine text
(control characters removed), and the caret is placed against the sanitized
text:

```text
syntax error: parse error: unexpected token "RETRN"
  RETRN 1
  ^
```

New fields may be added; existing fields and `code` values are never renamed or
repurposed. Table, CSV, Markdown and Cypher modes print nothing extra on
stdout. A one-shot (`-c`) or piped run stops at its first failing statement and
exits with that statement's code.

The `capacity` kind is the one memory/capacity-limit family: the
`--logical-graph-size-limit` cap, the per-allocation expression cap
(ADR-0463), and the per-record WAL payload cap (256 MiB by default, `RELATE_WAL_PAYLOAD_LIMIT`, ADR-0650) — a single commit
whose record is too large to journal, its message naming the record and
the cap (ADR-0494). All are `fatal_error`, exit 1, `retryable: false`.

### Query input limits (ADR-0257)

Each statement of a query run is subject to two hard input limits, enforced in the engine's parser before planning or execution (a script is split into statements first, so the size cap applies to each statement's text):

<!-- limits:begin -->
- **[`query-text-bytes`](../../reference/limits.md#query-text-bytes): 4 MiB (4 194 304 bytes).** Largest query text the parser reads, checked before lexing. The count is exact: 4 194 304 bytes are accepted, 4 194 305 bytes are refused.
- **[`nesting-depth`](../../reference/limits.md#nesting-depth): 500 levels.** Deepest expression or statement nesting the parser and the front accept.
<!-- limits:end -->

The enclosing clause occupies levels of the nesting limit, so the deepest nesting that is accepted depends on the construct and on the clauses around it (at the default, between 497 and 501 levels of the construct itself, for example 499 nested parentheses in `RETURN`), and one level more is refused. The front-end lowering boundary enforces the same limit again.

A refused statement is a syntax error like any other in the table above: exit **6** (`validation_error`), a stderr line `Error: syntax error: …` that names the exceeded limit, and, in the JSON-family output modes, an envelope with `"kind":"syntax"`.

### Did-you-mean command suggestions

When a statement fails to parse and its first word is plausibly a mistyped
command word (ADR-0230) — within a small edit distance of, or a prefix of, a
compiled-in command or its alias — the unchanged parse error stays the
headline and stderr gains a blank line plus one suggestion naming the
canonical command and its one-line synopsis:

```text
syntax error: parse error: unexpected token "qu"
  qu
  ^

did you mean "query"?  -- run a statement session (oneshot, stdin, or shell)
```

The check is strictly a fallback after the failed parse: a statement that
parses runs untouched, however command-like its first token. Syntax errors
only; the JSON error envelope gains no field, and the exit code is unchanged
(**6**). The candidate set is the compiled-in command set (the same table
`--help` renders), including the `update` alias, which reports as `upgrade`.

A usage error raised **after** the misspelled word carries the same line
(ADR-0518): `relate service --bolt 7687` exits on the unknown flag
before the statement ever reaches the engine, so the exit itself appends the
blank line and the `serve` suggestion after `Error: unknown flag: --bolt`
(exit code stays **2**). The same applies to the unexpected-argument exit
(`relate service extra`). When the misspelled word matches a command,
the command suggestion replaces the flag did-you-mean on that exit — the
flag candidate list belongs to the query run, the wrong scope for the
command the user meant. A usage error raised **before** any statement is
pending (`relate --bolt 7687 service`), or a pending statement whose
first word is not a plausible command typo (`relate "RETURN 1" --bolt`),
prints exactly the pre-ADR-0518 output.

### Where a rejected statement points (ADR-0824)

An error the engine raises at a source position — a semantic rejection of a
pattern, a clause or one of its items, or an expression (ADR-0867), such as a
non-boolean `AND` operand, a redeclared variable or a `CREATE` relationship
without a type — adds the Neo4j position suffix to its stderr line,
then the sanitized source line and a caret under the offending text. The
envelope's error object gains `line`, `column` (both 1-based, the column in
characters) and `offset` (the byte offset), statement-relative; they are
absent, never null, on an error with no position. The `message` field stays
the error's own text.

A syntax error is located the same way (the token the parser stopped at, or
the point just past the last token when the statement ends early), so its
envelope carries `line`, `column` and `offset` and also keeps the `source` line
its text echoes; `column` then counts characters within that sanitized
`source`. The excerpt and caret print once, under the headline.

```text
semantic error: …expected a boolean, got an integer (line 1, column 8 (offset: 7))
  RETURN 1 AND 2
         ^
{"error":{"code":"validation_error","column":8,"exit_code":6,"kind":"syntax","line":1,"message":"…","offset":7,"retryable":false}}
```

### Progress of a multi-statement run

A run of several statements that stops on a failure says how far it got
(ADR-0199), because the statements before it may already have changed the
store. One line follows the unchanged error line on stderr, and the three
fields above join the error object:

```text
syntax error: parse error: unexpected token "RETRN"
  RETRN 2
  ^
statement 2 of 3 failed; 1 completed and committed; 1 not run
{"error":{"code":"validation_error","column":9,"committed":1,"exit_code":6,"kind":"syntax","message":"…","retryable":false,"source":"RETRN 2","statement":2,"statements":3}}
```

Inside an open `.begin` transaction the statements from its `.begin` on are
not durable, and the line says so: `statement 3 of 4 failed; 2 completed (0
committed, 2 in the open transaction, not committed); 1 not run`, with
`"committed":0`. Statements before the `.begin` are durable however the run
ends — an autocommit statement or an earlier committed `.begin`…`.commit`
block — so the same failure after them reads `statement 4 of 5 failed; 3
completed (1 committed, 2 in the open transaction, not committed); 1 not run`,
with `"committed":1`. A block closed by `.rollback` is durable none of
itself: after one, the middle clause gains its slice — `statement 6 of 7
failed; 5 completed (0 committed, 2 in the open transaction, not committed,
3 rolled back); 1 not run` — and the same holds outside any transaction
(`4 completed (1 committed, 3 rolled back)`). A `.`-command such as `.begin`
or `.timer on` counts toward the numbering, as typed; empty fragments and a
trailing `;` do not. Only a failed Cypher statement reports: a failed
`.`-command (say `.commit` with no open transaction) stops the run with its
usual error and exit code and no progress line or error object.
A single statement, a run that succeeds, and an interactive session print
nothing extra. The report changes nothing about execution: there is still no
`--atomic` or `--continue-on-error`. Usage errors, the lifecycle commands
(`clone`, `pull`, `info`, `skill`, `upgrade`, `telemetry`, `feedback`,
`agent-feedback`, `run`, `extension`) and the interactive shell keep their existing output and 0/1/2
codes.

## Row cap

`--width N` wraps the human `table` output to N display columns (LABS-399):
the widest columns give up width first and their cells wrap over several
lines, so a wide result fits the terminal instead of scrolling sideways.
An explicit `--width` wins; otherwise the terminal is asked (a `TIOCGWINSZ`
probe on stdout), then an exported `COLUMNS` (both floored at 20), and a run
with no answer — a pipe with no `COLUMNS` — keeps the natural width, so its
output stays stable. `markdown` ignores it — a GFM table has no wrapped
cells.

A `table` or `markdown` cell longer than 4096 characters is cut to its head
and a trailing `…` (ADR-0691); `json`, `jsonl` and the other data formats
keep the whole value.

`--max-rows N` limits the rows printed per statement (ADR-0196); `0` is
unlimited. Without the flag or `RELATE_MAX_ROWS`, the cap is **100 rows
when an agent harness is detected and stdout is not a terminal**, and unlimited
otherwise, so terminals, interactive shells and scripts outside a harness see no
change. An explicit value is honored everywhere, including on a terminal.

The cap belongs to the query run (and `relate import`'s rejected-row list). It
is not a store or engine limit: Bolt and HTTP take no cap, and `relate serve
--mcp` has its own `--max-rows` (the [MCP server](../mcp/spec.md) is always
capped, ADR-0880).

Under the agent mode the run also carries a **64 KiB byte budget** over the
rendered rows (ADR-0880): the cut lands at whichever of the row cap and the
budget binds first, at least one row is always printed, and a byte cut adds
`"by": "bytes"` to the `rowCap` record. `RELATE_MAX_OUTPUT_BYTES` sets the
budget (`0` = unlimited; it applies outside agent mode too when set), and
`--max-rows 0` / `RELATE_MAX_ROWS=0` lift it with the row cap. Outside agent
mode with no variable set there is no budget, as before.

An agent harness is detected by a non-empty value of any of the
cross-harness generic markers `AI_AGENT`, `AGENT`, the harness variables
`CLAUDECODE`, `CLAUDE_CODE`, `COPILOT_AGENT`, `COPILOT_CLI`,
`COPILOT_AGENT_SESSION_ID`, `REPL_ID`, `GEMINI_CLI`, `CODEX_SANDBOX`,
`CODEX_THREAD_ID`, `OPENCODE`, `AUGMENT_AGENT`, `GOOSE_PROVIDER`,
`CURSOR_AGENT`, or a case-insensitive match of `devin` in `EDITOR`, `kiro`
in `TERM_PROGRAM`, or `.pi/agent` in `PATH` (the list `neo4j-cli` uses).

A statement whose result is cut prints its first `N` rows, then writes one
line to stderr and still exits `0` — truncation is not a failure:

```text
warning: result truncated to 100 rows (the statement returned 250); pass --max-rows 0 for all rows, or page with SKIP/LIMIT
```

The cut also rides **in-band** (ADR-0403) in every mode that can carry it,
naming both counts, so a capped result never reads as a complete one:

| Mode | The record |
| --- | --- |
| `jsonl` | one keyed terminal line after the rows: `{"rowCap":{"kept":100,"total":250}}` — keyed like the plan line, never confusable with a data row |
| `envelope` | `"truncated": true` plus `"rowCap": {"kept": 100, "total": 250}` ([Result envelope](#result-envelope)) |
| `json` | the rows are wrapped: `{"data": [...], "rowCap": {...}}` (the `PROFILE` wrapper's shape, with the always-present `timings`/`planCache` riders beside it — LABS-1120) |
| `toon` | a terminal `rowCap:` entry with the counts as one inline compact JSON value |
| `markdown` | one footer line after the table: `> truncated: 100 of 250 rows shown` (counts only — the `--max-rows` opt-out stays in the stderr warning, the channel the CLI owns) |
| `csv`, `cypher`, `table` | no in-band record — the strict formats' streams stay pure and the human table keeps stderr; the warning above is their only channel |

Page past the cap in the query itself with `SKIP`/`LIMIT` (a stable
`ORDER BY` keeps the pages disjoint). A pipeline such as `relate query … |
head` reports the last command's exit status unless the shell sets
`pipefail`; read the exit code or the [JSON error envelope](#query-run-errors),
not the tail of the output, to decide whether a run failed.

Each statement of a multi-statement run is capped and reported on its own.
`.info` catalog output is never capped.

The cap limits what is printed, not what the engine computes: the engine
materializes a statement's full result first. Bound the work with a Cypher
`LIMIT`; bound the output with `--max-rows`.

## Agent mode (ADR-0407)

Agent ergonomics (today: the [row cap](#row-cap)'s default, and the piped
output default — `toon` instead of `jsonl`, ADR-0426) resolve through
one ladder — the explicit `--agent-mode`/`--no-agent-mode` flag, then
`RELATE_AGENT_MODE=1/0`, then detection gated on stdout not being a
terminal. A terminal always keeps the human table; the toon default
applies to piped runs only, and an explicit `--mode jsonl` pins the
machine-line default for any agent pipeline that wants objects. An explicit act is unconditional: `--agent-mode` applies the cap
even on a terminal, and both explicit on-states print one stderr line
naming the trigger (`relate agent mode on: --agent-mode
(--no-agent-mode to turn off)`);
detection never announces — a per-command CLI would repeat a banner on
every one-shot run. Agent-mode error output carries one extra hint line
exactly once per run, after the mode has resolved — prefilled with the
failing run's command and error code and worded by the grant (see
[The agent-mode error hint](#the-agent-mode-error-hint)) — the flag-parse
diagnostics that precede the resolution never carry it.
An invalid `RELATE_AGENT_MODE` exits 2 before any
statement runs.

## Hidden REPL commands

Builds with the `eggs` feature (`full` only, ADR-0543) carry a small set of
client-side REPL dot commands that are deliberately **not documented
individually**: they appear in no `.help` and no `--help`, and this spec does
not enumerate them. They exist only in the interactive human REPL on a
terminal; in agent mode, a one-shot or piped run, or a build without the
feature, their names are ordinary unknown commands. They never touch the
store's contents unless a command says so on screen. Everything an operator
can configure about them is the environment variables `RELATE_BANNER` and
`RELATE_PROMPT` in [Environment](#environment).

## Result envelope

`--mode envelope` (ADR-0195) prints one compact JSON object per result set, on
one line, so a multi-statement run is JSON Lines of envelopes:

```json
{"columns":["a","l"],"columnTypes":["INTEGER","LIST"],"rows":[{"a":1,"l":[1,2]}],"truncated":false,"notifications":[],"queryType":"r","counters":{"nodes_created":0,"nodes_deleted":0,"relationships_created":0,"relationships_deleted":0,"properties_set":0,"labels_added":0,"labels_removed":0,"indexes_added":0,"indexes_removed":0,"constraints_added":0,"constraints_removed":0},"effect":"none","timings":{"elapsed_ms":0.5,"parse_ms":0.25,"plan_ms":0.19,"execute_ms":0.06,"lex_parse_ms":0.13,"rewrite_ms":0.06,"lower_ms":0.06,"result_generation_ms":0.03},"planCache":"miss"}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `columns` | array of strings | the result columns in order, present even when there are no rows |
| `columnTypes` | array of strings | the engine-stamped per-column type names (ADR-0224), one per `columns` entry in column order, from the 18-name set (`STRING`, `INTEGER`, `FLOAT`, `BOOLEAN`, `NODE`, `RELATIONSHIP`, `PATH`, `LIST`, `MAP`, `POINT`, `DATETIME`, `DATE`, `TIME`, `DURATION`, `VECTOR`, `UUID`, `BINARY`, `ANY`); a column whose first-row value is `Null`, or a result with no rows, stamps `ANY` — the type describes the first row only. `BINARY` marks the engine's byte array (ADR-0915), which the CLI cannot receive through `--param` (JSON) and renders as its standard padded base64 string in JSON output |
| `rows` | array of objects | one object per row, rendered exactly as `--json` renders it: values as in `--json`, keys in the query's column order (ADR-0634) — `columns` remains the authoritative column order to read |
| `truncated` | boolean | `true` when the [row cap](#row-cap) cut the rows, else `false` |
| `rowCap` | object | present only when the [row cap](#row-cap) cut the rows (ADR-0403): `{"kept": N, "total": M}` — the rows printed and the rows the statement returned; a cut made by the byte budget adds `"by": "bytes"` ([Row cap](#row-cap)) |
| `notifications` | array of objects | the complete query notification list (ADR-0363 decision 9), always present and `[]` on a plain run; entries carry `code`, `gql_status`, `severity`, `category`, `title`, `description`, `remedy` and `operator_id` on operator-scoped kinds. See [Query notifications](#query-notifications-adr-0363) |
| `plan` | object | present only on an `EXPLAIN`/`PROFILE` result: the structured plan tree ([EXPLAIN and PROFILE output](#explain-and-profile-output-adr-03440345)) |
| `queryType` | string | always present: the plan-derived query type `r` / `w` / `rw` / `s` (ADR-0162/ADR-0332) — the classification a `relate query --classify` run reports (ADR-0773). On an `EXPLAIN`/`PROFILE` result it rides beside `plan` as before; every other result now carries it too. It is the planner's conservative classification, not proof the statement wrote: read [`effect`](#zero-effect-write-notes-adr-0402) for that |
| `counters` | object | always present: the 11 canonical mutation counters (snake_case, zeros included; the HTTP Query API's `counters` object, ADR-0309). A catalog change (`ALTER DATABASE`, `CREATE GRAPH TYPE`, `db.ontology.set`) moves none of them |
| `effect` | string | always present: the engine's effect record for the statement (ADR-0402): `none` (the plan holds no mutation operator: a read, or an `EXPLAIN`), `attempted` (a mutation operator ran and the engine applied nothing — the statement the zero-effect note reports) or `applied` (at least one change, a catalog change included, reached the write redo). A client reproduces the note as `effect == "attempted"`; `queryType` plus `counters` cannot, since a catalog change is a write with all counters zero and a write-routed read has a `w` type with none |
| `timings` | object | the statement's timing block (LABS-1120), always present: `elapsed_ms` (the ADR-0221 wall-clock total) with its always-on `parse_ms` / `plan_ms` / `execute_ms` split (ADR-0491) and the fine sub-split — `lex_parse_ms` (lexing + AST build), `rewrite_ms` (the CIP-231 resolver pass), `lower_ms` (validation + lowering, fused), all sub-windows of `parse_ms`, and `result_generation_ms` (the result build), a sub-window of `execute_ms`. All non-negative milliseconds; every fine window never exceeds its coarse phase. On a plan-cache hit the fine parse windows are `0` — nothing was parsed — which `planCache` explains |
| `planCache` | string | the plan-cache outcome (LABS-1120, ADR-0687, ADR-0700): `miss` (no cached plan served — the first run of a template, or a hit whose cached plan was rejected for literal-shape safety), `hit-raw-fastpath` (stage 1: the raw statement text matched), `hit-template` (stage 2: the auto-parameterized template matched), `replan` (a hit whose cached lowered AST was rebuilt into a fresh plan before serving — the store-wide epoch moved on schema DDL or graph replacement, the per-key value statistics the plan read changed (ADR-0700; a plan that read none is never compared), an entry that recorded an absent name saw a commit, or the plan's own grade degraded past its re-plan threshold), `bypassed` (the cache was not consulted — a caller parameter map carrying the reserved `__AUTO_*__` prefix, or a statement the normalizer refuses). Invalidation is per token footprint, not per commit (ADR-0687): a cached plan survives commits outside the labels, relationship types and property keys it reads; drift within 2x re-stamps the entry and serves a clean hit; at or past 2x the entry is marked dirty and still serves, re-planning only once the plan's own grade degrades |

An empty result is `{"columns":["n"],"columnTypes":["ANY"],"rows":[],...,"truncated":false,"timings":{...},"planCache":"miss"}`,
so "no rows" is distinguishable from "no output". `--json` and `--jsonl`
carry the same timing block for every plain result (LABS-1120): `--json`
wraps the rows as `{"data": [...], "timings": {...}, "planCache": "..."}`
(the `PROFILE` wrapper's shape — a plain run with its result behind it no
longer renders the bare array), and `--jsonl` closes every statement's
stream with one keyed terminal line `{"timings": {...}, "planCache": "..."}`
after any plan and `rowCap` lines — a zero-row statement emits exactly that
line, nothing else — only under the `--timings` opt-in (ADR-0581); without
the flag the jsonl stream is pure rows, so a zero-row statement prints an
empty stdout and an N-row statement exactly N lines. `-mode toon` renders
terminal `timings:` and
`planCache:` entries after the rows (the timing object inline, the outcome
as a bare token). The strict text formats (`csv`, `cypher`) and the human
`table` mode carry none of it — the interactive session's `.timer` line
remains the human rendering. An `EXPLAIN`/`PROFILE` result is one
`{"plan": ..., "queryType": ..., "notifications": [...]}` object in
`--json`/`--jsonl`, with
the complete list. A failure prints the [error
envelope](#query-run-errors) as in the other JSON modes. New fields may be
added; existing ones are never renamed.

## Help and usage errors

Top-level `relate --help` (or `-h`) prints usage to stdout and exits 0.
Its layout is:

- the two usage lines `Usage: relate [OPTIONS] [--database PATH] [QUERY]` and
  `       relate <COMMAND> [ARGS]`;
- a `Commands:` section indexing every command compiled into this binary, one
  line each — `query`, `clone`, `info`, `pull`, `push`, `skill`, `upgrade`
  (its line names the `update` alias), `telemetry`, the run's own feedback
  surface (`feedback` in a person's run, `agent-feedback` in agent mode),
  `run` (whose own page
  carries the dynamic installed-actions listing; the top-level page stays
  byte-stable across installs, ADR-0429 §1), `serve`, `agent-context`, and
  `extension`;
- the full query-run option list (every flag under
  [Query-engine flags](#query-engine-flags)); lifecycle-command flags
  (`--agent`, `--to-snapshot-format`, `--allow-plaintext`,
  `--max-content-bytes`, `--include-hidden`, `--from FILE`) do not appear in
  the top-level help — they appear in each command's own help;
- an `Examples:` section with two invocations, each a `# comment` above a
  `relate ...` command line (a plain read as JSON, and a `--read-only`
  exploration with `--mode envelope`; ADR-0200);
- as its last line,
  `Run 'relate <COMMAND> --help' for details on a command.`

`relate <command> --help` (or `-h`, e.g. `relate clone --help`,
`relate skill install -h`) prints that command's synopsis, actions, and
flags to stdout and exits 0, followed by an `Examples:` section with one
invocation of the command (ADR-0200). `relate update --help` prints the
`upgrade` help. A command compiled out of the build is not a help target: it still
prints the not-included error and exits 2
([Build bundles](#build-bundles)).

A parser usage error exits **2** with exactly three logical lines on stderr:
the `Error: <msg>` line, the relevant command's synopsis as a
`Usage: relate …` line, and a hint pointing at that command's help:

```text
Error: clone requires SOURCE and DEST
Usage: relate clone [--wal-dir DIR] [--to-snapshot-format F] SOURCE DEST
Run 'relate clone --help' for more information.
```

A query-run usage error uses the top-level synopsis and the top-level help
hint:

```text
Error: unknown flag: --bogus
Usage: relate [OPTIONS] [--database PATH] [QUERY]
Run 'relate --help' for more information.
```

When an unknown flag is a close match for a real one of the same scope — the
query run or the command (dashes, underscores and case ignored, small edit
distance; ADR-0192) — a `Did you mean '<flag>'?` line follows the `Error:`
line. No close match, no line; a rejected positional or subcommand word never
gets one; and a flag spelled exactly like the rejected one never does either
— the suggestion must differ from what was typed, so a flag that belongs to
a sibling action of the same command does not come back as its own fix
(`skill list --force`: only `install` and `remove` take `--force`):

```text
Error: unknown flag: --readonly
Did you mean '--read-only'?
Usage: relate [OPTIONS] [--database PATH] [QUERY]
Run 'relate --help' for more information.
```

```text
Error: unexpected argument to clone: --wal-dri
Did you mean '--wal-dir'?
Usage: relate clone [--wal-dir DIR] [--to-snapshot-format F] SOURCE DEST
Run 'relate clone --help' for more information.
```

```text
Error: unexpected argument to skill: --force
Usage: relate skill install|remove|list|check [--agent NAME] [--force]
Run 'relate skill --help' for more information.
```

Errors that already print no usage are unchanged: an invalid `--mode`,
`--param`, or `--fetch-params` value, `--command` combined with a positional
query, a missing value on a query-run flag, and `skill`'s unknown-agent error
(two stderr lines — `Error: skill: unknown agent: '<name>'` and
`valid agents: …` — with no usage line or `--help` hint, though it also
exits 2).

Per-command help emits the same usage metrics as top-level help:
`RELATE-CLI_STARTUP` with kind `help` plus `RELATE-CLI_HELP`, with no
schema change ([Usage metrics](#usage-metrics)).

See the [executable help example](examples/help.md).

## Environment

| Variable | Used by | Meaning |
| --- | --- | --- |
| `GITHUB_TOKEN` | `upgrade`, `extension install` | Optional bearer token for the release-asset downloads (ADR-0068/0069): sent as `Authorization: Bearer $GITHUB_TOKEN` on the direct release-asset requests, and — when the direct probe answers 404 — it is what selects the authenticated GitHub API asset route (ADR-0358 §3). Never sent on the `releases.json` metadata request, nor on the `extensions.json` channel-index or signature requests. While the repository is internal the direct route 404s, so the token is required; once the repository is public the direct route serves tokenless upgrades and the token is unnecessary |
| `RELATE_RELEASES_JSON_URL` | `upgrade`, `install.sh`, `install.ps1` | Override the release-metadata URL (dev/test); the default is the canonical website URL `https://relatedb.ai/releases.json` (ADR-0250 §1). An empty value means the default, and the named URL is the only source consulted — there is no fallback. `install.sh` reads the same seam at install time to resolve the release it installs (ADR-0571); `install.ps1` reads it the same way (ADR-0586). Both installers accept only an `https://` override, before any request, and pin the fetch to https across redirects (ADR-0586) |
| `RELATE_EXTENSIONS_JSON_URL` | `extension install`, `extension list --available` | Override the extension channel-index URL (dev/test; ADR-0431's consequences — the ADR-0250 §1 pattern); the default is `https://relatedb.ai/extensions.json`, and the signature URL derives from it (`<index>.sig`). An empty value means the default; the named URL is the only source consulted — there is no fallback, and no token is ever sent |
| `RELATE_RELEASE_DOWNLOAD_URL` | `upgrade`, `extension install`, `install.sh`, `install.ps1` | Override the base of the direct release-download route (dev/test seam only); the default is the canonical `https://github.com/relatedb/relate/releases/download` (ADR-0250 §3, ADR-0358 §8). An empty value means the default, and the named base is the only direct-route base consulted — there is no fallback. The extension tarball download rides the same route (ADR-0431 §1). `install.sh` reads the same seam at install time for all three of its asset downloads and consults no GitHub API endpoint at all (ADR-0585); so does `install.ps1`, with the same `https://`-only gate (ADR-0586) |
| `RELATE_GITHUB_API_URL` | `upgrade`, `extension install` | Override the base of the GitHub API asset route (dev/test seam only); the default is the canonical `https://api.github.com` (ADR-0358 §8). An empty value means the default, and the named base is the only API base consulted — there is no fallback. The extension tarball's API fallback rides the same route (ADR-0431 §1) |
| `RELATE_SNAPSHOT_FORMAT` | `--snapshot-format` | Default snapshot codec for empty URIs |
| `RELATE_CHECKPOINT_INTERVAL_SECS` | `--checkpoint-interval-secs` | Default timed checkpoint period in whole seconds; `0` disables the timer, unset or blank keeps 300. A value that is not a non-negative integer fails the open with `invalid RELATE_CHECKPOINT_INTERVAL_SECS: …` naming the value, never a silent default |
| `RELATE_DURABILITY_MODE` | `--durability-mode` | Default commit durability policy (ADR-0077, ADR-0470): `full`, `everysecond`, or `snapshot`; unset or blank is `full`. A value that is not one of the three exits 2 with `Error: invalid RELATE_DURABILITY_MODE: …` (no usage dump) — never a silent default. The flag overrides it. Honored by every open: the query session, `serve`, and library embeddings through `OpenOptions::durability_mode: None`. `--help` and `--version` still win |
| `RELATE_HELP_EXAMPLES` | (none) | `0`, `false`, `off` or `no` (case-insensitive) drops the `Examples:` section from every `--help` page; any other value, or unset, keeps it. Only the examples change: the synopsis, flags, stdout and exit code do not (ADR-0200) |
| `RELATE_MAX_OUTPUT_BYTES` | — | Byte budget over a statement's rendered rows (ADR-0880); `0` is unlimited. Unset, the budget is 64 KiB under the agent mode and none otherwise; `--max-rows 0` lifts it. A non-integer value exits 2 with `Error: invalid RELATE_MAX_OUTPUT_BYTES: …` before any statement runs ([Row cap](#row-cap)) |
| `RELATE_MAX_ROWS` | `--max-rows` | Default row cap per statement; `0` is unlimited. A value that is not a non-negative integer exits 2 with `Error: invalid RELATE_MAX_ROWS: …` before any statement runs. The flag overrides it ([Row cap](#row-cap)) |
| `RELATE_AGENT_MODE` | `--agent-mode` / `--no-agent-mode` | The agent-mode override (ADR-0407): `1` turns agent ergonomics on unconditionally, `0` turns them off; anything else exits 2 with `Error: invalid RELATE_AGENT_MODE: …` before any statement runs. The flags override it ([Agent mode](#agent-mode-adr-0407)) |
| `RELATE_BANNER` | (none) | `eggs` builds, interactive REPL only: `1` always prints the Archie banner art, `0` never does; unset or empty prints it once per install, on the first interactive start, tracked by the `archie-banner-seen` marker file in the config directory. Any other value is reported on stderr and ignored. Needs a UTF-8 locale; never printed in agent mode, on a non-terminal stdout, or by a one-shot or piped run. Without `COLORTERM=truecolor`/`24bit`, or under `NO_COLOR` or `TERM=dumb`, the art is plain shade characters |
| `RELATE_PROMPT` | (none) | `eggs` builds, interactive REPL only: `archie` turns the primary prompt into the `∩ ` glyph (the continuation prompt is unchanged). Falls back to `cypher> ` on a non-UTF-8 locale, under `NO_COLOR`, in agent mode, or on a non-terminal stdout. Any other value is reported on stderr and ignored |
| `MALLOC_MMAP_THRESHOLD_` | `serve` (glibc builds) | glibc's own mmap-threshold variable, honored as the operator's value. Unset, `serve` pins the threshold at 128 KiB before the store opens, so large transient query buffers are `mmap` allocations returned to the OS on free and resident memory follows load instead of staying at its high-water mark (REL8-2067). Set to an integer (glibc's own grammar: decimal, `0x` hex, leading `0` octal), the value stands and `serve` leaves it alone; blank counts as unset; any other value (glibc ignores it) is reported on stderr as `relate serve: MALLOC_MMAP_THRESHOLD_=… is not an integer` and nothing is pinned. No effect on musl builds (the container image) or other platforms |
| `RELATE_LOGICAL_GRAPH_SIZE_LIMIT` | `--logical-graph-size-limit` | Default live graph + index cap; `0` or unset is unlimited. A value that does not parse exits 2 with `Error: invalid RELATE_LOGICAL_GRAPH_SIZE_LIMIT: …`, the same rejection as a bad `--logical-graph-size-limit` (no usage dump). `--help` and `--version` still win |
| `RELATE_EXPRESSION_MEMORY_LIMIT` | `--expression-memory-limit` | Default per-allocation expression cap (ADR-0463); unset keeps 256 MiB, `none`/`0` disables it. A value that does not parse exits 2 with `Error: invalid RELATE_EXPRESSION_MEMORY_LIMIT: …` |
| `RELATE_EXPRESSION_MEMO_BUDGET` | (none) | Shared live-bytes budget of the executor's memo tables for one statement, in whole MiB (ADR-0657): a plain non-negative integer, no sign or unit. Unset or blank keeps 16; each table's ceiling is half the budget. `0` allocates no budgeted table, so pure checks run as without a memo (the regex cache and the `IN`-list index stay on; the node-label memo is a budgeted table and is off at zero). A value that does not parse, or is too large for bytes, fails the open (exit 1) with `Failed to open Relate: semantic error: invalid RELATE_EXPRESSION_MEMO_BUDGET …` before the store lease. Speed and memory only, never results. No flag; library embeddings use `OpenOptions::expression_memo_budget` |
| `RELATE_WAL_PAYLOAD_LIMIT` | (none) | Default per-commit WAL record cap (ADR-0650). Unset or blank keeps the 256 MiB default. A positive `SIZE` (bytes or mb/mib/gb/gib) raises or lowers it — one commit whose serialized record crosses it is refused with the message naming the `CALL { … } IN TRANSACTIONS` alternative. `0` and a value that does not parse fail the open naming the variable. Independent of `RELATE_CONCURRENT_LOGICAL_WORKSPACE_LIMIT`, which bounds how many large commits may be in flight |
| `RELATE_LOAD_THREADS` | (none) | The most threads an open's load phase (snapshot decode, adjacency rebuild) may use (ADR-0664). Unset or blank uses the machine's `available_parallelism()`. A positive integer sets the count. `0` or a value that is not a positive integer fails the open with `Error::Semantic` naming the variable, exit 2, before the store is leased, so no store directory is left behind. A still-set pre-rename spelling of the variable is rejected the same way as every retired name (ADR-0517), naming `RELATE_LOAD_THREADS` |
| `RELATE_QUERY_THREADS` | (none) | Maximum worker threads for parallel morsel-driven query execution over read-only MVCC snapshots. Unset, blank, or `0` uses `available_parallelism()` (capped at `64`); a positive integer sets the worker count (capped at `64`; `1` forces serial execution). Unparseable values fall back to serial execution (`1`). Always `1` on `wasm32` |
| `RELATE_CONCURRENT_LOGICAL_WORKSPACE_LIMIT` | `--concurrent-logical-workspace-limit` | Default concurrent logical-workspace pool (ADR-0452). Unset or blank leaves admission off. A positive `SIZE` (bytes or mb/mib/gb/gib) turns admission on. `0` exits 2 with `Error: invalid RELATE_CONCURRENT_LOGICAL_WORKSPACE_LIMIT: must be positive`; a value that does not parse exits 2 with `Error: invalid RELATE_CONCURRENT_LOGICAL_WORKSPACE_LIMIT: …` (no usage dump). The flag overrides it. `--help` and `--version` still win. A set `RELATE_TOKEN_ADMISSION` fails open: that variable is ignored; set this one |
| `RELATE_MAX_TRAVERSAL_DEPTH` | `--max-traversal-depth` | Default traversal-depth admission limit (ADR-0466, ADR-0843). Unset or blank uses 500. Values are 1 through 10000; `0`, a value over the ceiling, and a non-integer exit 2 with `Error: invalid RELATE_MAX_TRAVERSAL_DEPTH: …` (no usage dump). The flag overrides it. `--help` and `--version` still win |
| `RELATE_SAFE_MODE` | `--safe` / `--no-safe` | Default safe mode (LABS-680, ADR-0477): `1` turns it on, `0` off; unset or blank is off. Any other value exits 2 with `Error: invalid RELATE_SAFE_MODE: '<v>' is neither 1 nor 0` (no usage dump). The flags override it, and `--no-safe` beats an enabled environment default. `--help` and `--version` still win |
| `RELATE_LOAD_CSV_DIR` | `--load-csv-dir` | Explicit fallback CSV directory when the flag is absent; unset or blank (like every other value variable) and no flag means local files are denied (ADR-0081) |
| `RELATE_LOAD_CSV_MAX_BYTES` | `--load-csv-max-bytes` | Default per-file byte cap for a `LOAD CSV` source, local or remote (ADR-0081): a `SIZE` (bytes or mb/mib/gb/gib), `1` through 64 MiB; unset or blank keeps 8 MiB. `0`, an over-ceiling value, and a value that does not parse fail the open (exit 1) with `Failed to open Relate: semantic error: invalid RELATE_LOAD_CSV_MAX_BYTES: …` before the store lease. The flag overrides it, and a decided flag never reads the variable. Read once at open by every surface — `query`, `serve`, and library embeddings — so a served store shares the CLI's cap |
| `RELATE_TELEMETRY` | usage metrics | `0`/`false`/`off` disable, `1`/`true`/`on` enable anonymous usage metrics (ADR-0079); unrecognized values fall through to the config file |
| `DO_NOT_TRACK` | usage metrics | `1`/`true` disable anonymous usage metrics; beats every other layer (ADR-0079) |
| `NEO4J_URI` | `pull` | Source Query API URI when `--from` is omitted (ADR-0080); see the `pull` notes above for accepted schemes |
| `NEO4J_USERNAME` / `NEO4J_USER` | `pull` | Source username when `--from` is omitted |
| `NEO4J_PASSWORD` | `pull` | Source password when `--from` is omitted |
| `NEO4J_DATABASE` | `pull` | Source database name when `--from` is omitted (default `neo4j`) |
| `RELATE_AUTH` | `serve` | Basic-auth credential (`user:password`, or `none`) for every served network surface; `--auth` overrides it, and with neither set a token is generated and persisted (ADR-0232 §1). A present-but-malformed value is a loud startup error |
| `RELATE_MIXPANEL_ENDPOINT` | usage metrics | Override the Mixpanel `/track` POST URL (dev/test); `https://` required for any host, `http://` allowed only for loopback hosts (`localhost`, `127.0.0.1`, `::1`); a rejected value disables telemetry for the run with one stderr warning (ADR-0263) |
| `RELATE_MIXPANEL_TOKEN` | usage metrics | Override the compiled-in Mixpanel project token (dev/test) |
| `RELATE_FEEDBACK_ENDPOINT` | agent feedback | Override the feedback `/track` POST URL (dev/test), resolved when `relate feedback enable` records the destination: `https://` for the Mixpanel hosts (`api.mixpanel.com`, `api-eu.mixpanel.com`, `api-in.mixpanel.com`) only, `http://` only for loopback hosts; any other value is refused and records no destination, so a report ends `failed`/`not_configured` instead of being sent elsewhere. A later change to the variable cannot divert a recorded consent (ADR-0588 §3) |
| `RELATE_FEEDBACK_TOKEN` | agent feedback | Override the compiled-in Mixpanel project token (dev/test) — the one shared Labs project usage metrics also reports into (ADR-0588 §3, revised); the endpoint is resolved at `relate feedback enable`, while the token itself is read at send time. An explicitly empty value means no default destination; reports then go only to a loopback `RELATE_FEEDBACK_ENDPOINT` — also the migration path to a dedicated feedback project |
| `RELATE_BULK_BATCH_THRESHOLD` | query engine | Estimated touched-entity count at which an eligible global bulk write (`MATCH (n) DETACH DELETE n`, cross-product `CREATE`, global `SET`/`REMOVE`) switches to batched commits; default `10000` (ADR-0209). Unset defaults; a set value that does not parse as a positive integer fails `Database::open` with a semantic error (same contract as `RELATE_LOGICAL_GRAPH_SIZE_LIMIT`); read once at open |
| `RELATE_BULK_BATCH_BUDGET` | query engine | Estimated touched-entity budget per batch commit of an eligible global bulk write; default `25000` (ADR-0209). Unset defaults; a set value that does not parse as a positive integer fails `Database::open` with a semantic error (same contract as `RELATE_LOGICAL_GRAPH_SIZE_LIMIT`); read once at open |
| `RELATE_PREVIEW` | query engine | One of three additive preview sources (ADR-0371, ADR-0719), resolved once at `Database::open` as their union — this variable, the typed `--preview` flag (the same grammar), and the store-committed `relate.yaml` `preview:` list (any directory store, or in-band inside a `.rl` bundle — a writable open imports a `relate.yaml` beside the bundle into it and renames the host file `relate.loaded.yaml`, an empty one clearing the bundle's copy; a read-only open ignores it. The engine never edits the file; `version` defaults to `1` when omitted (ADR-1079), an unknown key, format version, or wrong value type fails the open naming the file, while an unknown preview feature name warns on stderr and is ignored (ADR-0931); `SHOW SETTINGS` reports the resolved rows as `relate.preview.<name>`, enabled features only, as a database-administration command from any namespace). The variable is a comma-separated list of kebab-case feature names, whitespace tolerated. Unset or empty enables nothing. An unknown name emits `warning: unknown preview feature '<name>' in RELATE_PREVIEW; ignoring (known features: …)` on stderr and is ignored while valid names in the list still take effect (ADR-0931; non-UTF-8 values still fail open). Eleven features are gated live: `hybrid-search` (hybrid search `COMBINE (...) USING WRRF` in `SEARCH`, ADR-0379, with optional per-source `SCORE AS alias` result columns, ADR-0953), `local-callables` (`DEFINE PROCEDURE`/`DEFINE FUNCTION`, ADR-0382), `ontology` (the `db.ontology.*` procedure family and MCP `get_ontology`, ADR-0378, ADR-0912), `ontology-tools` (Ontology Graph Spec 2.0.0 tool exposure via `relate serve --mcp --tools list|search`, `relate tool list|search|run` (ADR-1077), and future `db.ontology.tools()`, ADR-0912 — independent of `ontology` so tool exposure remains opt-in after `ontology` graduates), `mixed-label-syntax` (Neo4j's mixed-label-syntax allowance: colon-conjunction, GQL label symbols and `IS` may mix across one clause's label expressions — ADR-0456), `path-construction` (the `PATH [n1, r1, n2, ...]` path constructor — builds a path value from an odd list of at least three alternating node and relationship expressions, ADR-0637, ADR-0872), `path-concatenation` (`p1 || p2` path concatenation joining two paths at a shared boundary node, ADR-0637: gated at evaluation — while off, `||` on paths keeps the existing `||` operand type error), `vortex-store` (the experimental Vortex columnar property store, ADR-0665: an alternative storage representation behind the executor's store seam — point reads and the equality and aggregate lookups route to it, writes publish through its delta overlay — the registry's first storage-representation row, ADR-0703, gated at `Database::open` rather than at a parse or dispatch site; it attaches the store for every open in the process, and a build without the `vortex-store` cargo feature fails the open closed naming the feature), `gql-value` (GQL `VALUE` definitions: `VALUE x = 1, y = 2` constant bindings at the head of a statement block — readable across their scope's rows without grouping by them, never expanded by `RETURN *`/`WITH *`, ADR-0811), `simple-path-mode` (the GQL `SIMPLE` path mode, `MATCH SIMPLE (a)-->+(b)` — `WALK`, `TRAIL` and `ACYCLIC` stay ungated, ADR-0857), and `varlen-param-bounds` (a parameter as a variable-length bound, `MATCH (a)-[:R*1..$n]->(b)`, `*$n`, `*$lo..$hi` — an extension, since Neo4j rejects every parameter-bound form; each bound resolves once per statement from the bound parameters, NULL, negative and non-integer values are typed errors, a bound above the traversal-depth limit fails like the equal literal, and such a statement is never plan-cached; off, the parameter keeps its floor refusal, ADR-0869). A registry row may also be hidden (ADR-0756): its gated construct fails closed with its own authored not-supported error, its gated function names answer as the ordinary unknown-function rejection (`UnknownFunction: <name>`, 42N48) with no `SHOW FUNCTIONS` row, its lexer-gated syntax keeps the parser's own syntax error, and no preview source names it — the known-features listing is the complete set of togglable scopes. With `ontology` off, every `db.ontology.*` call fails with the authored `semantic error: SemanticError: preview feature 'ontology' is not enabled: set RELATE_PREVIEW=ontology`, and `SHOW PROCEDURES` omits the four rows; with it on, the four rows are listed and every call runs (their contracts are revised, ADR-0667). Enabling it on a served store — `relate serve` with Bolt, HTTP or MCP — exposes the four procedures, including the store-level writers `db.ontology.set` and `db.ontology.drop`, to every connected client: the gate is the server process's environment, read once at open, not a per-caller check. A gated feature invoked while disabled fails with `Error: …: preview feature '<name>' is not enabled: set RELATE_PREVIEW=<name>`; the storage-representation row is the one exception with no authored disabled form — while `vortex-store` is off nothing changes and no statement can ask for the store |
| `RELATE_PATTERN_ENGINE` | query engine | Diagnostic pattern-engine switch (ADR-0519): `auto`, `nfa`, or `walk`, read once at open by every session (`query`, `serve`, and library embeddings — there is no flag, the variable is the whole surface). Unset, blank, or `auto` routes exactly as today; `nfa` forces the frontier NFA rung (ADR-0478) onto every frontier-compilable clause (its cost gate is bypassed; every structural, answer-shape and budget proof stands, declines still fail through); `walk` stands the traversal kernels (ADR-0473, ADR-0478) down, so the batch scan-filter chain and the per-row walker serve every clause. A value that is not one of the three fails the open with `Error: …: invalid RELATE_PATTERN_ENGINE: invalid pattern engine "…"; expected auto, nfa, or walk` — never a silent default. Diagnostic-only — a measurement instrument for the pattern-engine spike, not a supported tuning knob — and never Cypher syntax: a statement cannot select its engine. It dies with the old engines it switches between |
| `RELATE_KEEP_READONLY_REVERSE_MAPS` | query engine | Diagnostic off-switch for fixed read-only declared-index reverse-map omission (ADR-1061, ADR-1010): read once at open. Unset, blank, `0`, or `false` skips building `RangeIndex` (`by_node`, `eq_by_node`) and `GramIndex` (`by_node`) reverse maps on fixed read-only opens (`OpenMode::ReadOnly`, `OpenMode::Ephemeral`); `1` or `true` keeps the general reverse-map build path. Any other value fails open with a typed error |
| `RELATE_PLAN_SAMPLE_BUDGET` | query engine | Opt-in fixed-seed budgeted walk-sampling lookup budget for high-uncertainty pattern orientation (ADR-0889): default `0` (disabled, zero plan-time probes). When set to a positive integer, clamped to `1000`..=`100000` index/adjacency lookups and consulted only when a pattern's peak hop-degree skew (`max_degree / avg_degree`) is `>= 10.0`. Unset, `0`, or unparseable values keep sampling disabled; read per plan, never Cypher syntax, no CLI flag |
| `RELATE_VECTOR_COMPANION` | query engine | The binary companion's escape hatch (ADR-0424, ADR-0780): a BINARY-quantized vector index (the DDL default) is served by the RaBitQ prune plus an exactly rescored rerank, and `off`, `0`, `false` or `no` (case-insensitive) sends every index back to the exact paths. Unset, empty and every other value keep it on (the default); read per search, never Cypher syntax, no flag. `vector.quantization.type` `'NONE'`/`'SCALAR'` are never companion-served. Every returned score is exact; the returned ids are approximate (ADR-0801): the scan reranks the best `expansion x limit` rows by estimated score and stops, so recall is set by the stored `vector.default_search_expansion_factor`, floored at 24 (a value above 1000 is rejected by the DDL). On real embeddings (Cohere Embed v3, 200 held-out queries) recall@10 measured 1.000 at both 100,000 x 1024 and 1,000,000 x 1024, and recall@20 1.000 at 100,000 and 0.9997 at 1,000,000 (per-query minimum 0.95); unstructured and degenerate data recall is lower, and raising the factor trades scan work for recall. `PROFILE` and `relate.plan/v1` name the serving path (`companion`, `value_scan`) |
| `RELATE_VECTOR_FILTER_FIRST` | query engine | The filter-first vector scan's escape hatch (ADR-0892, ADR-0893): a filtered `SEARCH` (the inner `WHERE` over the index's `WITH [...]` properties) pre-filters the candidate scan on those properties and scores only the surviving rows — the exact scan scores only survivors, and the binary companion's popcount sweep skips every non-surviving row behind a one-bit-per-id survivor mask; the answer is identical to scoring the whole population first, and the cost follows the survivors. `off`, `0`, `false` or `no` (case-insensitive) sends every filtered search back to score-first; unset, empty and every other value keep it on (the default — the same off-spelling vocabulary as `RELATE_VECTOR_COMPANION`; read per search, never Cypher syntax, no flag) |

## Query-engine flags

| Argument / flag | Default | Meaning |
| --- | --- | --- |
| `-d`, `--database PATH` | `:memory:` | Directory (WAL + snapshot), a `.rl` single-file bundle, or `:memory:` (ADR-0200). `-d` is the short form |
| `QUERY` | unset | One-shot Cypher on the path-first form. Omit it on a terminal and the interactive shell opens (ADR-0231); piped or redirected, the process prints help. A stdin script is `query` with no `STATEMENT` |
| `-c, --command <CYPHER>` | unset | Same as positional `QUERY` (cannot combine with both) |
| `--classify` | off | `query` verb only (the bare path-first form rejects it as an unknown flag, exit 2): classify each statement instead of executing it (ADR-0773) — the plan-derived query type, plan tree and plan-time notifications of the statement as typed, rendered like an `EXPLAIN` result (`queryType` in the machine modes). See [`--classify`](#classifying-a-statement-without-running-it----classify-adr-0773) |
| `--json` / `--csv` / `--jsonl` / `--markdown` / `--toon` | auto: `table` on a terminal, `jsonl` otherwise (ADR-0107), `toon` when agent mode is in effect ([ADR-0426](#agent-mode-adr-0407)) | Output format shortcuts; an explicit shortcut always overrides the default. `json` renders indented on a terminal and compact (one line) when stdout is piped or redirected (ADR-0240) |
| `--pretty` | off | Force indented `json` output even when stdout is not a terminal (ADR-0240); ignored by the other modes |
| `--timings` | off | Append the per-statement terminal timing line to `--jsonl` output (ADR-0581): one keyed `{"timings": {...}, "planCache": "..."}` line after any plan and `rowCap` lines — a zero-row statement emits exactly that line. Without it the jsonl stream is pure rows. Ignored by the other modes: `--json` and `--mode envelope` always carry the timing rider, `--toon` its terminal entries |
| `--mode MODE` | auto: `table` on a terminal, `jsonl` otherwise (ADR-0107), `toon` when agent mode is in effect ([ADR-0426](#agent-mode-adr-0407)) | `table`, `csv`, `json`, `jsonl`, `envelope`, `markdown`, `cypher`, `toon`, `speedscope`; an explicit `--mode` always overrides the default. `envelope` is [the result envelope](#result-envelope); `toon` is the compact TOON tabular form (one `rows[N]{cols}:` header plus one line per row, nested values inline JSON; ADR-0239); `speedscope` exports a `PROFILE` plan tree as one speedscope evented-profile JSON document ([Speedscope export](#speedscope-export), below) |
| `--format MODE` | as `--mode` | Documented alias of `--mode` (the neo4j-cli spelling, ADR-0239). `--output`/`-o` stay errors whose did-you-mean names `--format` |
| `--noheader` | off | Suppress column headers |
| `--fetch-params N=SRC` | unset | Fetch an `http(s)` URL or read a file, parse it as JSON, and bind it as the parameter `N` (repeatable; 64 MiB cap, 60 s timeout). A CLI-process fetch, not an engine capability — no URL allowlist, same trust as piping through `--param` (ADR-0267). Parses in every build; the fetch needs the `fetch-params` feature (in `full` and `agent`, not `minimal`) and fails closed at resolution without it ([Build bundles](#build-bundles); ADR-0270) |
| `--param N=V` | unset | Bind a Cypher parameter (repeatable); `V` is a JSON scalar, array, or map, or a bare word string. A statement that references a parameter no `--param`/`--fetch-params` binds fails with `ParameterMissing: Expected parameter(s): <names>` (exit 6, ADR-0308) |
| `--snapshot-format parquet\|json\|markdown` | parquet with the `parquet` feature, else json (`RELATE_SNAPSHOT_FORMAT`, codec names) | Snapshot codec for an **empty** directory (ADR-0050). `parquet` needs the `parquet` feature (in `full`, not `agent` or `minimal`); without it `--help` lists `(json, markdown)` and `parquet` fails at open ([Build bundles](#build-bundles)). The Parquet codec's checkpoints are wide-column parts (ADR-0553, ADR-0818) — one typed column per promoted scalar or fixed-size vector property key beside a residual tagged-JSON tail, a `format_version` 9 manifest (10 with an ontology); a legacy-encoded store upgrades at its next checkpoint, never the reverse. `markdown` (ADR-0406) makes the directory an Obsidian-compatible vault: the `.md` files with YAML frontmatter are the storage, the engine's state lives in the hidden `.relate/` sidecar; a writable open of an existing unbootstrapped vault requires the opt-in (a `.relate/manifest.json` naming the markdown codec also selects it). On `--read-only` / `--read-only=snapshot` or `--load` (ADR-0807), an unbootstrapped markdown vault auto-detects from `.md` files or a committed ontology (`ontology.yaml`, `ontology.json`, or `relate.yaml` `folder.ontology` (or `markdown.ontology`)) without the flag, and explicit `--snapshot-format markdown` opens any existing unbootstrapped directory (even empty) with zero disk mutations. A vault file whose frontmatter block is present but does not parse fails the open naming the file and the offending line (ADR-0746). A vault is read and written by the built-in markdown folder codec (ADR-0877): `relate.yaml`'s `folder.exclude` list (alias `markdown.exclude`; both declaring different lists refuses the open) keeps paths out of the walk, a vault's `relate.yaml` and committed ontology are guarded files (editing either while uncheckpointed writes are pending refuses the open), and its refusals read `folder codec 'markdown': <malformed|unsupported>: …` — a graph the vault cannot hold refuses the checkpoint `unsupported` (exit 6: no label, a missing or colliding key, a reserved file name), a vault file it cannot read refuses the open `malformed` (exit 1) — and two identical parallel relationships refuse the checkpoint rather than collapse into one link. With the `extensions` feature (`full`, `agent`), any other `F` names an installed `kind: codec` extension's `format` (ADR-0834): the directory's files (those the codec's `select` answer picks from the walk, hidden files such as `.env` included, hidden directories never — ADR-0863) decode into a live writable store through the codec child, each checkpoint writes back only the files whose bytes changed, and the `.relate/` sidecar records the format as `codec_name` — so the folder reopens with that codec without the flag. A format no installed codec declares, or a store recorded by a codec that is not installed, fails the open with exit 2 (`unknown snapshot format 'F' (expected <codecs>, or an installed codec format: <formats>)`); a codec handshake failure (the child must answer the manifest's `name` and `version`) is exit 1; a codec format beside `--load` is exit 2 (a load never creates a folder store; the format is looked up first, so one no installed codec declares is the unknown-format refusal). Opening a folder store with no flag launches the installed codec its sidecar records (see the extensions spec's trust note). A store whose `relate.yaml` names its codec (`folder.codec: lines`, or `{name: lines, version: '^1.2', sha256: '<64 hex digits>'}`) opens with the installed codec declaring that format without the flag — an unbootstrapped folder included — and with the flag naming it, under the store's pin: a named codec no installed package declares is exit 2 (`the store at DIR names folder codec 'F' in its relate.yaml, and no installed codec extension declares that format …`); an installed package outside the pin — its version misses the requirement, or its executable's SHA-256 (checked before every spawn of the child) is another — is exit 1 (`folder codec 'F' does not match the store's pin: …`), nothing written. The codec lookup reads only the installed `kind: codec` packages, so a broken extension of another kind never blocks an open. Every commit to a folder store — autocommit, explicit transaction, each `IN TRANSACTIONS` or bulk batch — is encoded by the codec before its WAL append (ADR-0837): an edit the codec cannot write back fails the statement with exit 6 (`validation_error`, `folder codec 'F': unsupported: …`; a file it cannot read, `malformed`, is the store's own refusal, exit 1), nothing reaches the WAL, no file changes, and the store reopens as it was. A codec that asks for it receives the store's committed ontology: `relate.yaml`'s `folder.ontology` locator (a store-root-relative path; `markdown.ontology` is its alias, and both naming different files refuses the open), else the root `ontology.yaml` or `ontology.json` (both present refuses); the document and `relate.yaml` are never codec files, and an edit to either while the store is open refuses the next commit. First-party codecs ship separately as installable packages. See [codec extensions](../extensions/spec.md#codec-extensions). A lifecycle verb refuses the flag before the verb (exit 2): the statement session and `--load` are the flag's consumers, and `serve` and `clone` take their own spelling after the verb (`serve --snapshot-format`, `clone --to-snapshot-format`). |
| `--wal-dir PATH` | `<DATABASE>/wal` | Local WAL directory (Native URIs). Rejected for `.rl` bundles |
| `--checkpoint-interval-secs N` | `300` (`RELATE_CHECKPOINT_INTERVAL_SECS`) | Timed checkpoint period; `0` disables. Persistent URIs only |
| `--durability-mode full\|everysecond\|snapshot` | `full` (`RELATE_DURABILITY_MODE`) | Commit durability policy (ADR-0077, ADR-0470). Relaxed modes acknowledge before a WAL barrier; no effect on `:memory:`, which has no durable WAL |
| `--logical-graph-size-limit SIZE` | unset (`RELATE_LOGICAL_GRAPH_SIZE_LIMIT`; `0` or omit is unlimited) | Live graph + index cap (ADR-0042) |
| `--expression-memory-limit SIZE` | `256 MiB` (`RELATE_EXPRESSION_MEMORY_LIMIT`) | Per-**allocation** expression cap (bytes or mb/mib/gb/gib, or `none`; ADR-0463). One value an expression builds may not exceed it; a long streaming statement with many small builds is not charged a running total. Explicit `none`/`0` disables the cap for known bulk pipelines. The refusal is the plain-language `Error::Capacity` line naming the attempt, the safety intent, and this knob |
| `--concurrent-logical-workspace-limit SIZE` | unset (`RELATE_CONCURRENT_LOGICAL_WORKSPACE_LIMIT`; omit leaves admission off) | Shared logical-workspace pool (bytes or mb/mib/gb/gib; ADR-0452). A positive value turns admission on. `0` is rejected |
| `--max-traversal-depth N` | `500` (`RELATE_MAX_TRAVERSAL_DEPTH`) | Largest explicit traversal hop bound for general enumeration (ADR-0466, ADR-0843). Values 1 through 10000; an `*1..N` / `{1,N}` bound above it fails at admission with `TraversalDepthExceeded` (syntax error); trail-or-stricter shortest-path queries are exempt. A safety limit, not a database limit |
| `--safe` / `--no-safe` | off (`RELATE_SAFE_MODE=1/0`) | Opt-in safe mode (LABS-680, ADR-0477): refuse a new named node without a label, and a `MATCH` read whose final `RETURN`/`WITH` has no `LIMIT` and no reducing aggregate (every projected item must reduce: a grouping key beside an aggregate is one row per distinct key and is refused), and a whole-store `DELETE`, `DETACH DELETE`, `SET`, or `REMOVE` whose target can derive, through any chain of clauses or expressions, from an un-narrowed scan or unknown source (ADR-0849, ADR-1009; a positive static label or relationship type, property map or property/identity-equality `WHERE` filter, or `LIMIT` narrows it), as `SafeModeViolation` (semantic error, exit 6). Policy, not a database limit. `EXPLAIN` is never refused (it executes nothing); `PROFILE` runs the statement and stays checked. A statement that writes, on a session that may not write (a read-only store, or the READ access mode), is refused with the access-mode error instead, whatever its shape; a read shape safe mode refuses stays the `SafeModeViolation`. |
| `--vortex-store` | off (`RELATE_PREVIEW=vortex-store` turns it on for every open in the process) | Attach the experimental Vortex columnar property store at open: point reads and the equality and aggregate lookups route to it, writes publish through its delta overlay; answers and the Cypher dialect are unchanged. Value-less, no negation. Needs the `vortex-store` feature; without it the flag is an unknown flag and `--help` omits it, and any opt-in (this flag or the row) fails the open (exit 1) with `vortex property store is not compiled into this build (enable the "vortex-store" cargo feature)`. An attached open prints `note: the experimental Vortex property store is attached (--vortex-store / RELATE_PREVIEW=vortex-store); answers and the Cypher dialect are unchanged` on stderr |
| `--preview NAME[,NAME]` | none (the `RELATE_PREVIEW` variable and the store's `relate.yaml` `preview:` list are the other sources) | The typed preview opt-in (ADR-0719, ADR-0931): a comma-separated list of kebab-case feature names, the same grammar as `RELATE_PREVIEW` — an unknown name emits `warning: unknown preview feature '<name>' in --preview; ignoring (known features: …)` on stderr and is ignored while valid names still take effect (a missing value exits 2). Additive with the variable and the store-committed list (the open resolves the union, read once; no runtime surface mutates it). A repeat accumulates (`--preview ontology --preview local-callables` enables both); see `SHOW SETTINGS` for the resolved rows (`relate.preview.<name>`, enabled features only) |
| `--timeout DURATION` | unset (no bound) | Per-statement wall-clock bound (ADR-0241, enforced by the engine's statement deadline, ADR-0692; the same value the session's `.timeout` dot command sets): bare number = seconds, `ms`/`s`/`m` suffixes, fractions allowed (`1.5s`); The bound covers parsing and planning as well as execution (ADR-0979). `0` disables. A timed-out statement prints `Error: query timed out after <duration>`, exits 7, and carries `code: "timeout"` in the JSON error envelope |
| `--history VALUE` | `.relate/history` in a working directory that holds a `.relate/` folder, else `$HOME/.relate/history` (`RELATE_HISTORY`) | Where the interactive shell keeps its statement history (ADR-0945): a file path, `in-memory` (a session list, no file) or `disable` (record nothing). Interactive only: a piped or `-c` run records nothing and writes no file, whatever the value. The file is created owner-only (`0600`, its `$HOME/.relate` directory `0700`) and reads back as the 1000 most recent distinct entries; it is only appended to during a session, so entries from concurrently running sessions are kept, and is compacted at exit only when it has grown past twice that bound (ADR-1034). An unreadable or unwritable file warns once and the session carries on in memory. The flag wins over the variable |
| `--max-rows N` | `100` under a detected agent harness with stdout not a terminal, otherwise unlimited (`RELATE_MAX_ROWS`) | Rows printed per statement; `0` is unlimited. A bad value exits 2 ([Row cap](#row-cap)) |
| `--width N` | the terminal width, else an exported `COLUMNS` (both floored at 20), else the natural width | Wrap the human `table` output to N columns: the widest columns shrink and their cells wrap over several lines (LABS-399). `markdown` ignores it; a run with no terminal answer (a pipe, no `COLUMNS`) keeps the natural width. A bad value or a width under 20 exits 2 |
| `--read-only[=FRESHNESS]` | off | Open an existing database without writing, checkpointing, or migrating (ADR-0136; the ADR-0480 spelling). Every statement that would write is refused with `WriteOnReadOnlyAccessDatabase` (exit 6), a direct writes-flagged built-in such as `CALL db.createLabel(…)` included. A native directory can be open beside a writer. A `.rl` file opens only while no writer holds it. `:memory:` rejects writes and creates nothing. Under `snapshot`, a never-bootstrapped markdown vault (no `.relate/`, lock, or legacy markers and no classic snapshot files) loads directly into memory with zero disk mutations — auto-detected from `.md` files or a committed ontology (`ontology.yaml`, `ontology.json`, or `relate.yaml` `folder.ontology` (or `markdown.ontology`)), or on any existing directory with explicit `--snapshot-format markdown`; bootstrapped and legacy vaults keep their existing WAL, sidecar, and refusal behavior (ADR-0807). FRESHNESS is `snapshot` (the default: the frozen state at open) or `live` (tail a native-directory WAL and reload across a checkpoint gap, the former `--follow`, ADR-0137; refused for `.rl`, `:memory:`, and unbootstrapped markdown vaults because no WAL exists). The value is attached-form only (`--read-only live` is a usage error naming the attached spelling, never a swallowed path or query), and the flag is once-only |
| `--load-csv-dir PATH` | denied (`RELATE_LOAD_CSV_DIR` fallback) | Allow local `LOAD CSV` only for regular files under this canonical directory; flag overrides env (ADR-0081) |
| `--load-csv-max-bytes SIZE` | `8 MiB` (`RELATE_LOAD_CSV_MAX_BYTES` fallback) | Per-file byte cap for a `LOAD CSV` source, local or remote (ADR-0081): bytes or mb/mib/gb/gib, `1` through 64 MiB (the ceiling; the default is 8 MiB). A source over the cap fails with `LOAD CSV file exceeds byte limit: the per-file cap is <cap>; split the file, raise it with --load-csv-max-bytes or RELATE_LOAD_CSV_MAX_BYTES (up to 64 MiB), or build a new store with relate import` — the configured cap named, never the source's path. `0`, an over-ceiling value, and a bad SIZE exit 2 naming the flag |
| `--load-csv-remote` | off (no environment fallback) | Allow `LOAD CSV` to read `http://` and `https://` URLs through the CLI's fetcher (ADR-0723). Redirects are followed up to 10 hops, and an `https` URL is pinned to `https` on every hop, so a redirect to plaintext is refused; one 60 s timeout covers the request. The per-source byte limit is the local file's (`--load-csv-max-bytes`, default 8 MiB). A URL carrying credentials is refused. Needs the `load-csv-remote` feature (`full`, `agent`): the flag parses in every build, and a build without it exits 1 with `--load-csv-remote is not compiled into this build (enable the "load-csv-remote" feature)`; `--help` lists it only when compiled in. Not accepted by `relate serve`. It enables no local file access, and `--load-csv-dir` enables no URL. See [Remote sources](#load-csv-remote-sources) |
| `--namespace neo4j\|system` | `neo4j` | Session namespace for the run (ADR-0118): every statement without `USE` targets it, in one-shot, piped and interactive use. Names match case-insensitively; any other value exits 2 with `unknown namespace`, the top-level usage line and the `--help` hint before the store opens ([Help and usage errors](#help-and-usage-errors)). No short form, env var or dot-command; not accepted by `pull`, in either flag position (exit 2). `skill`/`upgrade`/`telemetry` never open a store, so a pre-verb `--namespace` is accepted and inert there. |
| `--` | | Treat all following arguments as positional |
| `-h, --help` / `--version` | | Usage / version. `--version` prints two lines — `Relate v<version>` then `License: Apache 2.0 (binary)` — in every mode but `json` (`--csv` and `--jsonl` included, ADR-0432); `--version --json` prints one compact JSON object on one line with the members `arch`, `license`, `name`, `os`, `version` — `arch` and `os` name the machine the binary runs on, `name` is `relate`, `version` is the release, and `license` is the one contract-bearing value, `Apache 2.0 (binary)`, by name only, never the license text (ADR-0193, ADR-0432); the concrete recordings stay in [`docs/reference/cli-flags.md`](../../reference/cli-flags.md) and [`examples/agents.md`](examples/agents.md). After a command word, `relate <command> --help` prints that command's help ([Help and usage errors](#help-and-usage-errors)) |

The hand-rolled parser also accepts legacy `-json`, `-csv`, `-jsonl`,
`-markdown`, `-noheader`, `-mode`, `-param`, and `-version`/`-v` spellings and
`-c` as shown above. There is no single-dash `-load-csv-dir` alias; the newer
`--format` and `--toon` spellings (ADR-0239), `--pretty` (ADR-0240) and
`--timings` (ADR-0581) are
double-dash only. An unknown
flag exits 2 with the command usage line and a `--help` hint; a missing
query-run flag value exits 2 without usage. `--help` exits 0. Legacy output
spellings
select the same formats as their double-dash forms; when no output flag is
given, the default is still auto — `table` on a terminal, `jsonl` otherwise
(`toon` when agent mode is in effect, ADR-0426)
(ADR-0107).

In `json`, `jsonl`, `envelope`, and `toon` modes, non-finite floats render as
the JSON strings `"NaN"`, `"Infinity"`, and `"-Infinity"` — the same spellings
`table`/`markdown`/`csv` print — never `null`, so a non-finite float is never
indistinguishable from a genuine null (ADR-0280, updated by ADR-0858).

`inf`, `infinity`, and `nan` are CIP-55 float-literal keywords: in expression
position they always read as the `Infinity`/`NaN` literals, even when a
variable of that name is in scope (`WITH 0 AS nan RETURN nan` yields `NaN`).
Binding such a name (a pattern variable `(inf:N)`, an alias `AS nan`) is
legal but every expression-position use reads the literal — backtick-escape
(`` `inf` ``) to reference the variable (ADR-0280).

`everysecond` can lose the latest approximately one second of acknowledged
writes in a crash; delayed or failed barriers can extend the window.
`snapshot` can lose all acknowledged writes since the latest completed
checkpoint. Its timed checkpoint defaults to 300 seconds and is tuned with
`--checkpoint-interval-secs`; `0` disables only the timed checkpoint.

`--param` splits at the first `=` and trims the parameter name. JSON arrays
and objects decode recursively; **every** JSON object is an ordinary map,
including `{"__type":"point","x":1}` and even a complete point-looking
object. `__type` does not convert parameters to typed values (ADR-0087). Pass
`--param 'coords={"x":1.5,"y":2.5}' --param 'iso="2024-03-14"'` and use
`point($coords)` or `date($iso)` in Cypher to construct typed values. A bare
word such as `name=Alice` is a string; a date starting with digits must be
JSON-quoted as above. Bad JSON for a value that looks like JSON, non-finite
JSON numbers such as `1e400`, and an integer above `i64::MAX` still parsed as
a JSON integer (such as `18446744073709551615`) report
`Error: invalid --param value: parameter N: ...` on stderr and exit **2**
before opening the database or executing the query. Very large decimal
literals parsed as finite JSON floats bind as floats instead of integers. See the
[executable parameter example](examples/params.md).

UUIDs (ADR-0747) keep their kind in CLI output: a `uuid()` / `randomUUID()`
result or a stored UUID property renders as its canonical lowercase
hyphenated text — bare in `table`, `markdown` and `csv`, a JSON string in
`json`, `jsonl` and `envelope`, and the `uuid('…')` literal in `cypher`
mode — and its column stamps `UUID` in `columnTypes`. JSON parameters carry
no UUID kind, so a UUID-shaped `--param` string binds `STRING`; construct
the UUID kind with `uuid($p)` (or `uuid('…')`) — see the
[UUID parameter snippet](examples/params.md).

`--namespace` selects the session namespace — one of the store's fixed
namespaces `neo4j` (user data, the default) and `system`
(SHOW/administration commands) — matched case-insensitively
(ADR-0116/ADR-0118, ADR-0830). Any other name prints
`Error: invalid --namespace: unknown namespace '<name>' (expected neo4j or system)`
plus the top-level usage line and the `--help` hint to stderr and exits **2**
before the store is opened ([Help and usage errors](#help-and-usage-errors)).
`pull` does
not accept the flag (it always writes `neo4j`): after the verb it is
reported as an unknown argument, and a valid `--namespace` placed **before**
the `pull` verb exits **2** with
`Error: --namespace is not valid with pull (pull always writes the neo4j namespace)`
plus the `pull` usage line and a `--help` hint, rather than being silently
ignored. Example:

```sh
relate -d ./store.rl --namespace system -c 'SHOW DATABASES'
```

> **INFO — argv visibility.** The positional `QUERY` argument and `--param`
> values travel on the command line, so they are visible to other processes in
> `ps` output and are captured by shell history. This is standard DB-shell
> behavior. When a literal is sensitive, source the `--param` value from a
> shell-only place (e.g. an environment variable) or feed the query through
> piped stdin instead of the `QUERY` positional; piped stdin is not exposed in
> `ps`.

Opening a persistent `DATABASE` takes nonblocking exclusive ownership of its
Native root and WAL directory (including `--wal-dir`), or its `.rl` host file
(ADR-0097). If already owned by another opener, the CLI prints
`Failed to open Relate: storage locked: <path>` to stderr and exits 5
(`conflict`, [Query-run errors](#query-run-errors)) before starting the REPL
or executing a query. Invalid storage/permissions
produce their respective storage or I/O open error, not a lock-contention
message. No lock flag is required.

**Choosing a store form (ADR-0136).** The two persistent forms differ in who
may share the store:

| Form | Writer | Read-only readers beside a live writer |
| --- | --- | --- |
| native directory (`-d ./store`) | one | any number (`--read-only`) |
| `.rl` bundle (`-d ./store.rl`) | one | **none** — one process at a time |

A `.rl` bundle rewrites pages inside one host file in place, so a reader
cannot share it with a writer; `relate -d store.rl --read-only …` while
`relate serve -d store.rl` is running fails with `storage locked: <path>`
(exit 5). Pick a directory store when a reader (an inspection command, a
second tool) must run beside a long-lived writer; pick a `.rl` bundle for a
single-owner, copy-and-ship artifact. The same rule holds on every client
surface (Rust `Error::Locked`, Python, JavaScript, C).

A file (local or remote) is read as UTF-8 text, and each malformed byte
sequence is replaced with U+FFFD (the same way Neo4j reads it) instead of
failing the statement; valid UTF-8 is unchanged.

A UTF-8 byte-order mark at the very start of a file (local or remote) is
dropped before the first record is read, so a header or first field never
carries `\u{FEFF}`; only that one leading mark goes — a second one, or one
anywhere else, is data.

A record ends at a `\r\n`, a `\n` or a lone `\r` outside quotes — each one
break, so a CRLF pair never yields an empty record and a CR-only file (`id,name\r1,a`)
loads one row per record; the final record needs no break. A `\r` inside a
quoted field is field data. With `FIELDTERMINATOR '\r'` a lone `\r` ends a
field and only `\n` or `\r\n` ends a record.

Fields follow Neo4j's default double-quoting (`db.import.csv.legacy_quote_escaping = true`):
a field wrapped in `"` may contain the delimiter and newlines (a quoted record
can span physical lines), and inside a quoted field both `""` and `\"` yield
one `"`, `\\` yields one `\`, and any other backslash sequence (such as `\n`
or `\a`) is literal data — outside quotes backslashes are always literal — for
the header row and data rows alike, with any `FIELDTERMINATOR`. A quoted field
that is still open when the file
ends (with `FIELDTERMINATOR '\n'`, when its line ends) fails the statement
(`Missing end quote at position <n>`, `<n>` the character position of the
opening quote; Neo4j's `22NAD`) instead of reading the rest of the file as
one field; rows before it have already been produced, and a write statement
rolls back like any other failing statement. After a quoted field's closing
`"` only the field terminator, a record break or the end of the file may
follow: any other character — a letter, a space, a second quote that does not
double the first — fails the statement (`Characters after an ending quote in a
CSV field are not supported at position <n>`, `<n>` the character position of
the offending character), for the header row and data rows alike, the way Neo4j
rejects it; with `FIELDTERMINATOR ' '` a space after the closing quote is the
terminator and is valid. An
empty unquoted field (`7,,9`) is null, in list rows and `WITH HEADERS` map
rows alike, while a quoted empty field (`""`) is the empty string (Neo4j's
semantics); an empty header cell still names the `''` key. A
data row with fewer fields than the `WITH HEADERS` header maps the missing
keys to null (Neo4j's `LOAD CSV WITH HEADERS` semantics); extra fields past
the header width are dropped, so the row map is keyed by exactly the header
names. The header is always
the file's first record; blank records after it produce no data rows.

`linenumber()` and `file()` report the position of the row a `LOAD CSV`
clause is building. `linenumber()` is the 1-based record number in the
source: under `WITH HEADERS` the header record is line 1 and the first data
row is line 2, without headers the first row is line 1, and a blank record
counts as a line. `file()` is the source as the query spelled it, never the resolved host
path, with the `file:` scheme of a local URL dropped: `people.csv` reads
`people.csv`, `file:///people.csv` reads `///people.csv` (Neo4j's answer for
a local URL); a remote `http(s)` URL is returned as written. Both are `null` outside a `LOAD CSV`. A non-aggregating `WITH` (plain, `*`, or one that drops the record variable)
carries them forward, so `WITH row RETURN linenumber()` answers; an aggregating
`WITH` ends the per-record context and they are `null` afterwards. A
nested body run per row — `CALL { … }` in every import form, and the
`COLLECT { … }`, `COUNT { … }` and `EXISTS { … }` subqueries — sees the
enclosing row's position, so `RETURN COLLECT { RETURN linenumber() }`
answers each record's own line.

For enabled `LOAD CSV`, relative paths resolve within the configured root;
absolute paths require local `file:///` and must remain under it. Traversal,
symlink escapes and special files fail as `LOAD CSV file unavailable`, with no
path or OS error leaked. With no root configured, a local source instead fails
with `LOAD CSV file unavailable: local files are not enabled; set a directory
with --load-csv-dir DIR or RELATE_LOAD_CSV_DIR`. A file over the per-file cap (8,388,608 bytes by
default; `--load-csv-max-bytes` / `RELATE_LOAD_CSV_MAX_BYTES`, 1 byte through
64 MiB) fails with `LOAD CSV file exceeds byte limit: the per-file cap is
<cap>; split the file, raise it with --load-csv-max-bytes or
RELATE_LOAD_CSV_MAX_BYTES (up to 64 MiB), or build a new store with relate
import` — the configured cap named, never the source's path; repeated
references to a file in one statement reuse
the bounded source bytes. See the [executable CLI example](examples/load_csv.md).

<a id="load-csv-remote-sources"></a>**Remote sources (`--load-csv-remote`,
ADR-0723).** Without the flag, an `http://` or `https://` source fails with
`LOAD CSV remote sources are not enabled` (every other scheme stays
`LOAD CSV file unavailable`). With it, the CLI fetches the URL once per
statement and reads the body like a local file: the same per-file cap
(`--load-csv-max-bytes`, default 8 MiB) and the same extended
`LOAD CSV file exceeds byte limit: …` refusal, and the same lossy UTF-8 decoding. A
fragment (`#…`) is dropped, the scheme and host are case-insensitive (spellings
of one URL are one source), and a query string is kept, so presigned links
work. Failures are generic and never name the URL or host: `LOAD CSV remote
source returned HTTP <status>`, `… timed out`, `LOAD CSV remote redirect
refused` (too many hops, or a hop that would downgrade an `https` URL to
plaintext), `… unreachable`, `LOAD CSV remote URL must not carry credentials`
and `LOAD CSV remote URL is not valid` (a space or control character; both
refused before any request). No credentials
or cookies are sent, and the fetch honours the process's proxy environment.
The statement text is trusted like any typed path — there is no host
allowlist and no per-statement request budget, so do not enable the flag for
statements you did not write (an agent harness driving the CLI included): a
URL can name an internal address, and a statement that iterates over many
distinct URLs makes that many requests. The byte limit applies to the decoded
body, so a compressed response cannot expand past it. `relate serve` never fetches on a client's behalf: it rejects the
flag, and its engine carries no fetcher. The fixture URL
`https://data.neo4j.com/bands/artists.csv` is still answered from memory.

REPL prompt `cypher>` (continuation `   ...> `). On a TTY the prompt uses
rustyline for GNU readline-style editing (arrow keys, Home/End, emacs
bindings), with the up and down keys and Ctrl-R recalling the session history
(ADR-0073, ADR-0945). There is no tab completion. Ctrl-C cancels the pending buffer; Ctrl-D / EOF executes
any non-empty pending input and exits 0 (1 if the final checkpoint below
fails). `TERM=dumb` is treated as
unsupported (cooked stdin, no cursor-key editing). Statements end with `;`.
`.begin` / `.commit` / `.rollback` / `.checkpoint` / `.info` /
`.timer on|off` / `.timeout [DURATION|off]` / `.param` / `.params` / `.history [N] [TEXT]` /
`.history clear` / `.quit`.
Each of these also answers to its `cypher-shell` spelling, a statement-initial
`:` in place of the `.` (ADR-0946, [dot commands](../../reference/dot-commands.md#the--spelling)):
a colon line is the dot command of the same name, with its arguments, output
and exit codes, and an optional trailing `;`, so a `cypher-shell` script runs
unchanged. A `:begin` … `:commit` block is one transaction: in a piped or
`--file`-style run a failing statement stops the run, the open transaction is
rolled back as a unit, and running the same file again is safe. There is no
`--atomic` option. The `cypher-shell` commands map as follows:

| `cypher-shell` | Relate |
| --- | --- |
| `:begin` `:commit` `:rollback` | alias of `.begin` `.commit` `.rollback` |
| `:exit` | alias of `.exit` |
| `:help` | alias of `.help` |
| `:param` | alias of `.param` (`:params` likewise) |
| `:history` | alias of `.history` |
| `:use` `:source` `:connect` `:disconnect` `:impersonate` `:access-mode` `:sysinfo` | gap: an error naming the command, exit 1, the run stops |

`.param {map}`, `.param NAME => expr`, bare `.param` (or `.param list`,
`.params`) and `.param clear` set, list and clear the session's query
parameters (ADR-0944, [dot commands](../../reference/dot-commands.md#param--params)):
the expression is evaluated once by the engine under the read access mode with
the current parameters in scope, so values are typed and frozen; every entry
is evaluated before any is merged, a failure exits 1 and changes nothing, and
a value with no Cypher literal form (node, relationship, path, vector, byte array) is refused. `--param` and `--fetch-params` seed
the same set. The listing is one sorted Cypher map on one line in constructor
form (`date('2024-03-14')`), independent of `--mode`; a malformed command
prints its usage line on stderr and exits 1.

`.history` prints the last 5 history entries
oldest first, numbered by their place in the whole history; `.history N`
prints the last `N`, and `.history [N] TEXT` the last 5 (or `N`) entries that
contain `TEXT` (a case-sensitive substring; `N` counts only as the first
word). `.history clear` drops every entry and truncates the history file. The
`.history` command itself is never recorded, and re-entering an entry moves
it to the end instead of duplicating it. `N` of zero, or too large, prints
`Usage: .history [N] [TEXT] | .history clear` and fails with exit 1 (the shell
carries on). Only the interactive shell keeps a history: in a piped or `-c`
run `.history` prints nothing. The history persists across sessions in
`.relate/history` or `$HOME/.relate/history` (see `--history`); a project that
commits its `.relate/` folder should ignore `history`, as statements can carry
secrets. `.timeout 30s`
sets the session's per-statement budget (the `--timeout` grammar: bare
seconds, `ms`/`s`/`m`, fractions; `0` or `off` clears it) and bare
`.timeout` prints it (`Timeout: 30s` or `Timeout: off`); a statement past
its budget fails with `query timed out after <duration>` and the session
continues (ADR-0692). `.timer on` prints one `Time:` line per
statement after its result — the engine-reported ADR-0221 total beside its
ADR-0491 PARSE / PLAN / EXECUTE phase split, every number one-decimal
milliseconds: `Time: 12.3ms (parse 0.4 / plan 1.1 / execute 10.8)`. `.info`
prints a read-only diagnostic
(ADR-0165): for a persistent `DATABASE`, cold store metadata — the same
store block, with the same wording, that `relate info` prints (layout,
codec, manifest format version, checkpoint LSN, commit timestamp, total
size in bytes, WAL segments past the checkpoint; `snapshot: none yet`
before the first checkpoint) — plus exact
live node/relationship counts and the `SHOW INDEXES` / `SHOW CONSTRAINTS`
catalog through the open connection; on `:memory:` the store metadata is
marked not applicable and only the live counts and catalog print. Piped
stdin runs the batch and stops on the first error (the failing statement's
exit code, [Query-run errors](#query-run-errors)). A
read error on piped stdin — including invalid UTF-8 — is fatal: the CLI prints
`Error: could not read query input from stdin: <reason>` to stderr, executes
nothing, and exits 1. There is no size cap on piped stdin.

The output default follows **stdout**, not stdin: when stdout is piped or
redirected the run emits JSONL unless an output flag (`--json`, `--csv`,
`--jsonl`, `--markdown`, or `--mode`) is given — or agent mode is in effect
(ADR-0407's ladder, detected or explicit), which defaults the piped run to
`toon` (ADR-0426), so `relate db -c '...' |
jq` works with no flag; a piped-stdin run still writing to a terminal keeps
the table default (ADR-0107).

Every exit after a successful open — one-shot `QUERY`, end of piped stdin,
a piped-stdin read error, Ctrl-D / EOF, and `.quit` / `.exit` — closes a
persistent `DATABASE` cleanly: the CLI discards any open explicit
transaction (`.begin` without `.commit`) and runs a final checkpoint. That
checkpoint pins the `--snapshot-format` codec into `manifest.json`, so a
store created with `--snapshot-format json` reopens as JSON without the flag.
`:memory:` skips it. The final checkpoint is the close shape
(`Database::checkpoint_if_pending`, ADR-0646): a session that committed —
or replayed a pending WAL tail — publishes on exit exactly as before, but
a session whose WAL is clean over the store's published snapshot writes
nothing at all. On a markdown vault that is the difference between exiting
and re-walking and re-rendering every file; on every codec a clean exit
leaves the durable bytes untouched. A store with no published snapshot yet
(a fresh directory whose session wrote nothing) still takes its first dump,
so the codec pinning above holds. If the final checkpoint fails, the CLI
prints `Error: final checkpoint failed: <reason>` to stderr and exits 1
when the exit code would otherwise be 0; a non-zero statement exit code is
kept. A session that does publish rewrites the snapshot on exit: this
costs time on large stores, and a full disk then yields exit 1.

The discard of an open transaction is never silent (ADR-0164). When a
transaction is still open at exit, every exit path prints

```
Warning: exiting with an open transaction; rolling back uncommitted changes. Use .commit before exiting to persist them.
```

to stderr, before the final checkpoint. The wording is byte-for-byte stable:
wrapper scripts grep stderr for `rolling back`. One-shot and piped-stdin
runs then exit **1** (a higher code already earned by a failed statement is
kept), so batch callers can detect a forgotten `.commit` via the exit code;
interactive exit (`.quit` / EOF, including a bare `relate`) prints the
same warning but keeps exit **0** — implicit rollback on connection drop is
the ADR-0028 contract, not an error. `.commit` before exiting remains the
only way to persist the transaction's writes.

On a TTY, `--help` also notes that the interactive shell supports
readline-style editing. Builds without the `repl` feature
([Build bundles](#build-bundles)) use a plain stdin line loop with the same
prompts, `;`-terminated statements, dot-commands, and EOF behavior, but no
cursor-key editing or history, and `--help` omits the readline note.

## Output safety

Human-facing output is hardened against control-character injection and
spreadsheet-formula injection **by default**: there is no opt-out flag, and the
behavior does not depend on whether stdout is a terminal. JSON and JSONL are
the byte-exact exception — serde already escapes controls, so those modes are
unchanged.

| Mode | Hardening |
| --- | --- |
| `table`, `markdown` | Every cell **and header** escapes C0/C1/DEL control characters before layout: a literal backslash becomes `\\`, newline/tab/CR become `\n` / `\t` / `\r`, and every other control becomes `\u{XXXX}` with uppercase hex (e.g. `\u{1B}`), so an ESC/OSC-52 sequence can never reach the terminal. `markdown` additionally escapes `|` as `\|` so a value cannot inject table columns. Escaping runs before width math, so a raw control char (display width 0) still counts against a `.width` cap. |
| `csv` | Every field (header or value) is hardened in three ordered steps: **escape** controls, **guard** spreadsheet formulas, then **quote** per RFC 4180. Escaping first turns a tab (`0x09`) into the two characters `\t` and every other unsafe character (C0/C1/DEL, `Cf` formats) into braced uppercase `\u{XXXX}` (e.g. `\u{1B}`); LF and CR stay raw so the quoting step keeps multi-line values byte-intact, and a literal backslash is left untouched. The formula guard then prefixes a single `'` to a field whose first character is `=`, `+`, `-`, `@`, or a raw CR (`0x0D`) — a leading tab has already become `\t`, so it no longer triggers the guard, while a field that is exactly CR still becomes `"'\r"`. |
| `cypher` | String literals escape controls the lexer understands: `\n`, `\t`, `\r` becomes `\u000D`, and every other control becomes `\uXXXX` (uppercase). The `// column <name> (<TYPE>) NOT WRITTEN, skipped: …` comment sanitizes the name's controls first, so a newline in an alias cannot break out of the comment or split the statement; a property key holding a control or format character is never written (it has no faithful backticked spelling). |

**stderr diagnostics** are sanitized too: every interpolated error or warning
message routes through one printer that removes unsafe characters (Cc
controls, `Cf` formats) before they reach the terminal. Whitespace control
characters (LF, CR, tab, …) become a single space instead of vanishing, so a
multi-line error text renders legibly on one line (`a.\nb` prints as
`a. b`, not `a.b`); every other unsafe character (ESC, bidi overrides,
zero-width marks) is stripped. No raw control byte ever reaches stderr.

The CSV formula guard has a deliberate consequence: a negative numeric cell
such as `-5` is emitted as the text `'-5`, so machine consumers that parse CSV
output should account for the leading `'`. Because control escaping runs first,
only `=`, `+`, `-`, `@`, and a raw leading CR reach the guard; a leading tab is
already the text `\t`. There is no flag to disable the guard. A JSON or JSONL
serialization failure now returns an error from the formatter instead of
silently emitting `[]` / `{}`. See the
[executable output-safety example](examples/output_safety.md).

## Usage metrics

The CLI binary collects anonymous usage metrics and sends them to Mixpanel
(ADR-0079). The embedded library, the C ABI, and the Bolt server never
phone home. Builds without the `telemetry` feature (the `agent` and
`minimal` bundles, [Build bundles](#build-bundles)) record and send
nothing: nothing below applies to them.

Events and properties (this listing is the privacy disclosure):

| Event | Event-specific properties |
| --- | --- |
| `RELATE-CLI_STARTUP` | `kind`: `oneshot` \| `stdin` \| `repl` \| `version` \| `help` |
| `RELATE-CLI_QUERY` | `success` (bool), `source`: `oneshot` \| `stdin` \| `repl`, `storage`: `memory` \| `persistent`, `output_mode`: `table` \| `csv` \| `json` \| `jsonl` \| `toon` \| `markdown` \| `cypher` — the mode actually used, so a piped default run reports `jsonl` (ADR-0107) or `toon` under agent mode (ADR-0426); `--mode envelope` reports `json` (ADR-0195) |
| `RELATE-CLI_COMMAND` | `command` (lifecycle command name, e.g. `skill`, `upgrade`, `telemetry`, `pull`, `run`), `action` (e.g. `install`; `extension` for `run` — never the installed action's name, ADR-0429 §9; omitted for action-less commands), `success` (bool) |
| `RELATE-CLI_HELP` | base dimensions only |

Every event also carries the Mixpanel envelope and base dimensions:

| Property | Meaning |
| --- | --- |
| `token` | Mixpanel project token |
| `time` | Event time, ms since epoch |
| `distinct_id` | Random install ID (see below) |
| `$insert_id` | Random UUID per event (dedup) |
| `$os` | Operating system |
| `arch` | CPU architecture |
| `version` | CLI version |
| `uptime` | Seconds since CLI start |
| `invoker` | `human` \| `agent` \| `ci` — `agent` when a known agent env var is set, else `ci` when `CI` is truthy, else `human` |

**Identity.** The install ID is a random UUID generated once and persisted
in `state.json` under `<config>/relate/`. It is not a hardware or OS
machine identifier — none is ever read. `state.json` also records the
last-run CLI version (the once-per-version delivery drain's claim) and
the delivery backoff window's end after a failed delivery attempt —
nothing about the machine's user or its hardware.

**Never collected.** Query text, database paths, and parameter values are
structurally excluded: the event-builder types have no fields for them, so
capturing them is a compile error, not a policy violation (ADR-0079 §4).

**Delivery.** A run's exit writes its pending events to a local spool
file under `<config>/relate/` — one fresh JSONL file per run, mode 0600
on unix, never touching a file that already existed — and that is the
whole exit cost wherever no exit join applies: no network wait, ever
(ADR-0079 §5, ADR-0545 §1). The drain thread starts when the pipeline
arms it — at the first recorded event, or when a non-query exit
(`--version`, help, a lifecycle command) opens its delivery window
before the work begins — and only when the spool holds files to
deliver: a clean machine spawns no thread and holds no delivery stack.
It claims the spool files (spooled files and
any claims a killed drain left behind; regular files only, never
symbolic links — a planted link is neither claimed, read, nor
followed), oldest first, POSTing them in batches of at most 50 with a
2-second HTTP timeout — at most 8 files per sweep, the rest waiting for
the next run — deleting each claim only after every batch is confirmed;
an undelivered claim waits for the next enabled run, and a claim whose
content cannot be read is removed on the spot — attempt-once, like a
corrupt line — so undeliverable content never starves a sweep. A
query-session exit keeps the pure local write — its backlog and its own
events ride the next enabled run; a run's own events always do (the
drain's pass covers only the backlog). A non-query exit joins the
drain, bounded by a 1-second budget — the thread had the whole run as
a head start, so the join pays the POST tail, not the POST — and the
first run of a new CLI version joins with an elevated, pending-scaled
budget (1 s plus 150 ms per pending file, at most 10 s) whatever its
shape, draining the whole accumulated backlog once per version; the
run records its version in `state.json` whether or not delivery
succeeded. A join that fails or runs out stamps a 15-minute backoff
window in `state.json`; exits inside the window skip the wait, so a
machine with a pending backlog and an unreachable sink does not stall
every exit. Each file is bounded by the run's in-memory backlog cap,
and the spool holds at most 64 pending files — past that a sweep drops
the newest overflow, keeping the oldest pending events. Delivery is
at-least-once — the sink dedups on
`$insert_id`, making it effectively-once — and event `time` is stamped
at emit, so late delivery does not skew time-based reports. A run with
no resolvable config directory records nothing — the same degraded
mode as its ephemeral install ID. All telemetry errors are swallowed —
nothing on stdout or stderr, exit codes unaffected.

**Opt-out.** Telemetry defaults to ON. First match wins (ADR-0079 §6):

1. `DO_NOT_TRACK=1` (or `true`)
2. `RELATE_TELEMETRY` (`0`/`false`/`off` disables)
3. `telemetry: false` in `<config>/relate/config.json` (written by
   `relate telemetry off`)
4. enabled

The first enabled run prints a one-time notice to **stderr** pointing at the
opt-out, regardless of whether stdin is a terminal (the notice is claimed once
and is suppressed entirely when telemetry is opted out). A `notice_shown` flag
in `state.json` suppresses repeats.

`state.json`, `config.json`, and the per-run spool files
(`telemetry-spool-<uuid>.jsonl`, `telemetry-claim-<uuid>.jsonl`) are
written under `<config>/relate/` — the state and config files via unique
`create_new` staging files renamed into place, the spool by a direct
0600-creating append — and all of them are mode **0600** on unix: the
install UUID, the opt-out choice, and the spooled event envelopes are
private.
