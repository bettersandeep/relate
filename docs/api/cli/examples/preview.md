# Example: the preview opt-in and its report

Run from the repository root:

```bash
# The typed flag opts one run in (ADR-0719): the ontology procedures
# are callable, and SHOW SETTINGS — an administration command — reports
# the resolved row.
cargo run -q -p relate-cli --bin relate -- --preview ontology \
  "SHOW SETTINGS YIELD name, value WHERE name = 'relate.preview.ontology' RETURN name, value"

# Without any source the same statement answers nothing — an off
# feature is named by no row — and the gated family refuses:
if output=$(cargo run -q -p relate-cli --bin relate -- \
  "CALL db.ontology.get()" 2>&1); then
  echo 'expected the preview gate' >&2
  exit 1
fi
case "$output" in
  *"preview feature 'ontology' is not enabled"*) ;;
  *) printf '%s\n' "$output" >&2; exit 1 ;;
esac
```

The three sources are additive (ADR-0719, ADR-0931): the `RELATE_PREVIEW`
variable (the machine's local extra), this `--preview NAME[,NAME]`
flag (the same grammar — an unknown name warns on stderr and is ignored
while valid names still take effect), and a `relate.yaml` with a
`preview:` list committed at the store's root (the store's declared
client contract — every run against that store resolves it, no
environment or flag involved; the engine never edits the file; `version`
defaults to `1` when omitted (ADR-1079), an unknown key or format version
fails the open naming the file, while an
unknown preview feature name warns on stderr and is ignored; its
`folder.ontology` key, alias `markdown.ontology`, locates
the committed ontology a markdown vault or folder store reads, ADR-0837).
The open resolves the union once; no runtime surface
reads or writes it afterwards, and `serve` carries the same flag for
its served store. `SHOW SETTINGS` answers *why* a feature is on —
each `relate.preview.<name>` row's description names the sources that
enabled it (`RELATE_PREVIEW`, the store's `relate.yaml`, the typed
opt-in). A `.rl` bundle carries the config in-band: every
`clone`/publish writes the source file's exact bytes into the
destination it creates, so the portable artifact opens with its
contract anywhere — no environment, no flag. A clone into a markdown
vault also brings the source's committed ontology file (the
`folder.ontology` locator's target — `markdown.ontology` is its alias — or
`ontology.yaml`) to the same
path. An empty or comment-only `relate.yaml` at a store root declares
nothing, the same as no file. To change a bundle's
contract, put a `relate.yaml` beside the `.rl` file and open it
writable: the open validates it (an invalid file refuses the open and
changes nothing), stores it in the bundle, and renames the file to
`relate.loaded.yaml` so the next open does not import it again. An
empty `relate.yaml` clears the bundle's contract. A read-only open
ignores a pending file.

```bash
# Change a bundle's contract in place, then confirm it persisted.
dir=$(mktemp -d)
printf 'version: 1\npreview:\n  - ontology\n' > "$dir/relate.yaml"
cargo run -q -p relate-cli --bin relate -- -d "$dir/portable.rl" "RETURN 1"
test -f "$dir/relate.loaded.yaml" && test ! -f "$dir/relate.yaml"
cargo run -q -p relate-cli --bin relate -- --read-only -d "$dir/portable.rl" \
  "SHOW SETTINGS YIELD name WHERE name = 'relate.preview.ontology' RETURN name"
```

The [CLI integration test](../../../../surfaces/relate-cli/tests/integration/e2e_ontology_preview.rs)
exercises the flag form, the store-committed form, the `.rl` sidecar
import, the `SHOW SETTINGS` report, and the gated-off refusals in CI.
