# xtask

Workspace maintenance tasks for Relate, run through the
`cargo xtask` alias defined in [`.cargo/config.toml`](../../.cargo/config.toml)
(`xtask = "run -p xtask --"`). Depends only on `std`, `serde`,
`serde_json`, `syn` (the `shape` gate's parser) and `tempfile`.

## Usage

```sh
cargo xtask check-boundaries
cargo xtask check-package
cargo xtask shape
cargo xtask check-unsafe
cargo xtask lint-baseline
```

```text
Usage: cargo xtask <COMMAND> [OPTIONS]
```

| Command | Description |
| --- | --- |
| `check-boundaries` | Check workspace dependency edges against ADR-0103 rules R1-R5 |
| `check-unsafe` | Check the unsafe-code policy (ADR-0959): `forbid(unsafe_code)` on unsafe-free crates, the workspace lint seam |
| `check-package` | Package the `relate` facade and build the extracted crate against the workspace |
| `shape` | Code-shape gate: file-length ratchet and double public path (ADR-0958) |
| `lint-baseline` | Lint-waiver gate: the `#[expect]` count per crate and lint only shrinks (ADR-0963) |

| Flag | Default | Description |
| --- | --- | --- |
| `-h`, `--help` | off | Print help (top level or after either command) and exit 0 |

No positionals beyond the command. Missing or unknown commands and unexpected
arguments print an error plus the help text and exit 2. Neither command takes
any other option.

## `check-boundaries`

```text
Usage: cargo xtask check-boundaries [OPTIONS]
```

Reads `cargo metadata --format-version 1 --no-deps`, classifies every
workspace member by its directory (`relate/<pkg>`, `surfaces/<pkg>`,
`testing/<pkg>`) and checks every workspace-internal dependency edge by kind
(`normal`, `dev`, `build`) against
[ADR-0103](../../docs/adr/0103-engine-surfaces-testing-layout.md):

| Rule | Check |
| --- | --- |
| R1 | Normal and build deps of `relate/*` target only `relate/*` |
| R2 | Dev deps of `relate/*` target `relate/*` or `testing/relate-test-support` |
| R3 | Normal and build deps of `surfaces/*` target `relate/*` or `surfaces/*`; dev deps may also target `testing/relate-test-support` |
| R4 | `testing/*` may depend on any workspace package |
| R5 | Every workspace member lives directly under `relate/`, `surfaces/` or `testing/` |
| R9 | Normal and build deps of a built-in folder codec crate (`relate/relate-codec-markdown`) target only `relate/relate-core`, `relate/relate-model` and `relate/relate-markdown` |

Each check reports one line: its opening, then the outcome — `: clean` on
stdout when it found nothing, or the violations and `: <n> violations` on
stderr when it did. The dependency-edge check's opening carries the counts
it read; every guard's opening names the guard. On success:

```text
check-boundaries: 27 packages, 76 edges checked: clean
check-boundaries: executor Vec<Row> guard: clean
```

On failure:

```text
relate-storage -> relate-formatter (normal): R1
relate-old (legacy/relate-old): R5
check-boundaries: 28 packages, 77 edges checked: 2 violations
```

| Exit status | Meaning |
| --- | --- |
| 0 | No violations |
| 1 | One or more violations, each printed as `<from-pkg> -> <to-pkg> (<dep-kind>): <rule id>`, `<pkg> (<dir>): R5`, or `<subject>: <reason>` |
| 2 | Usage error, `cargo metadata` failure, or unreadable/malformed guard input |

### Executor `Vec<Row>` guard (ADR-0555)

`check-boundaries` also fails when a non-test fn under
`relate/relate-executor/src` returns `Vec<Row>` or `Result<Vec<Row>>` and is
not listed in [`row_vec_allowlist.txt`](row_vec_allowlist.txt) (one
`<file>::<fn> # <reason>` per line), or when a listed fn no longer exists, so
the list only shrinks. Violations print as `<file>::<fn>: <reason>`, exit 1.

### Fixture copy guard (LABS-1414)

`check-boundaries` also fails when the facade crate's fixture copy at
`relate/relate/tests/fixtures/pre_adr0084_default_wal/` is not byte-identical,
file for file, to the tree `relate-storage` owns at
`relate/relate-storage/tests/fixtures/pre_adr0084_default_wal/`. A file
missing, extra, or drifted on either side prints as
`<tree>/<rel-path>: <reason>`, exit 1; an unreadable tree exits 2.

### WASM package guard (REL8-1234)

`check-boundaries` also fails when the wasm bundle's npm manifest and the
files its build produces disagree — in either direction. Every file the
build emits (the `js/` directory the build script copies wholesale into
`pkg/`, the wasm-bindgen output, `snippets/`, and the package README stamped
from `npm/README.md`) must be listed in
`surfaces/relate-wasm/npm/package.json.template`'s `files` array, and every
`files` entry must name something the build produces. Every `exports`
subpath must point at a `files` entry too. A disagreement prints as
`<path>: <reason>`, exit 1; an unreadable or unparsable template or `js/`
tree, or a missing `npm/README.md` the build copies, exits 2.

### Publish closure guard (REL8-3628)

`check-boundaries` also fails when the `relate` facade's transitive
normal+build workspace closure from `cargo metadata` disagrees with the
committed list of crates.io-bootstrapped crates in
[`publish_closure.txt`](publish_closure.txt) (one crate name per line;
blank lines and `#` comments ignored). Adding a crate to the closure
without bootstrapping it on crates.io and configuring Trusted Publishing
(per `docs/PUBLISHING.md`), or leaving a removed crate in the list, prints
as `<crate>: <reason>`, exit 1; an unreadable or malformed list, duplicate
entry, missing `relate` package, or unresolved local path dependency exits 2.

## `check-package`

```text
Usage: cargo xtask check-package [OPTIONS]
```

Checks that the `relate` facade's packaged crate builds against the *current*
workspace — the package drift window check. `cargo package` verifies against
the crates.io registry and fails for as long as workspace members carry
unpublished changes (the published versions lag the workspace); this check
runs the same verification against the workspace:

1. `cargo package --no-verify` the facade into a scratch directory under the
   system temp dir (nothing is written inside the repository);
2. extract the `.crate` tarball with `tar`;
3. append a `[patch.crates-io]` table to the extracted manifest mapping every
   member of the facade's transitive workspace closure — normal and build
   edges over the workspace manifests, never a hardcoded list — to its
   workspace path;
4. `cargo build --lib --examples --message-format=json` the extracted crate
   under the patch, and read the verdict from the typed build records:
   every closure member — and the extracted facade itself — must have
   produced a compiler artifact whose manifest is the workspace one. A
   `[patch]` entry cargo did not apply compiles its crate from the
   registry cache instead (or not at all), so a registry fallback fails
   the check instead of greening it; the summary's example count comes
   from the same records.

Dev-dependency edges are outside the closure: packaging drops path-only
dev-deps (`relate-test-support`), and patching a crate the build never
references makes cargo warn on every run. For the same reason the extracted
tests are not built — the packaged tests need the dev-deps packaging drops.
The scratch directory is a `tempfile` `TempDir`, removed on every exit path —
failure and panic included.

On success it prints one summary line to stdout:

```text
check-package: relate 1.0.0 packaged, 16 workspace crates patched, lib and 24 examples built against the workspace
```

| Exit status | Meaning |
| --- | --- |
| 0 | The packaged lib and every packaged example built under the patch |
| 1 | Packaging, extraction or the patched build failed (error on stderr) |
| 2 | Usage error, or the check could not run: a `cargo metadata` failure or a workspace without the `relate` facade, an unresolvable workspace root, or an unusable scratch directory (error on stderr) |

## Environment

| Variable | Description |
| --- | --- |
| `CARGO` | Cargo binary used for `cargo metadata`, `cargo package` and the patched build; set automatically by `cargo run`. Falls back to `cargo` |

`check-package` also needs `tar` on `PATH` to extract the `.crate` tarball
(present on the CI runners and both dev platforms).

## CI

The `lint` job in [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml)
runs `cargo test -p xtask` and `cargo xtask check-boundaries`.

## `shape`

```text
Usage: cargo xtask shape [OPTIONS]
```

| Flag | Default | Description |
| --- | --- | --- |
| `--base <REF>` | `origin/main` | Ref whose merge base the allowlist ratchet compares against; a ref that does not resolve exits 2 |
| `-h`, `--help` | off | Print help and exit 0 |

Runs two checks over every `.rs` file git tracks (ADR-0958):

- **file-length**: no file over 1000 lines unless
  `testing/xtask/shape-allowlist.txt` records it
  (`file-length <path> <max-lines> -- <reason>`); a recorded file may shrink
  but not grow, and one back within 1000 lines must drop its entry.
- **double-path**: a `pub mod x` whose items the same module re-exports
  (`pub use x::…`, `pub use self::x::…`, `crate::x` in a crate root) must be
  baselined (`double-path <file>::<module> -- <reason>`).

The allowlist only shrinks: against the file at the merge base, a new entry
or a raised line count fails. Output is one `<path>: <reason>` line per
violation, then a summary line carrying the file count, the files over 1000
lines, and the files at 990-999 lines. Exit 0 clean, 1 violations, 2 usage or
read/parse error.

```sh
cargo xtask shape
cargo xtask shape --base origin/main
```

## `lint-baseline`

```text
Usage: cargo xtask lint-baseline [OPTIONS]
```

| Flag | Default | Description |
| --- | --- | --- |
| `--base <REF>` | `origin/main` | Ref whose merge base the baseline ratchet compares against; a ref that does not resolve exits 2 |
| `--update` | off | Rewrite `testing/xtask/lint-baseline.txt` from the tree; the ratchet still fails a new or raised entry |
| `-h`, `--help` | off | Print help and exit 0 |

Counts every `#[expect(..)]` in a tracked `.rs` file on the parsed syntax
tree (ADR-0963), keyed by crate directory and lint, including `#![expect]`
and `cfg_attr(.., expect(..))`, and compares the counts with the committed
`testing/xtask/lint-baseline.txt` (`<crate-dir> <lint> <count>`). A waiver
the file does not record fails; a recorded count the tree no longer reaches
fails until the file is lowered; against the file at the merge base, a new
entry or a raised count fails. `testing/relate-vortex-lab/` is outside the
scan. Output is one `<crate> <lint>: <reason>` line per violation, then a
summary line. Exit 0 clean, 1 violations, 2 usage or read/parse error.

```sh
cargo xtask lint-baseline
cargo xtask lint-baseline --update
```
