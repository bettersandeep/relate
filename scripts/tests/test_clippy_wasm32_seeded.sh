#!/bin/sh
# Seeded-failure proof for the "Lint (wasm32 target)" gate (ADR-0988): the
# wasm stage's own clippy command, read out of .sonic/ci.yml (the stage is
# inline, so the test runs the text CI runs, not a copy), run in a scratch
# workspace whose members carry the crate names the command selects and
# whose only lint sits behind `cfg(target_arch = "wasm32")`.
#
#   control   the HOST clippy of that workspace is clean: the lint is invisible
#             to the host gate, which is the wasm gate's whole point
#   red       the stage command exits non-zero, names the lint and the file,
#             and prints its remediation block
#   green     with the lint removed the same command exits 0
#
# Needs the wasm32-unknown-unknown target. Without it the suite skips and says
# why, unless RELATE_REQUIRE_TOOLS=1 (the CI `wasm` stage sets it: that lane
# installs the target, so a missing target there is a failure, never a skip).
# Assertions use the shared TAP harness (scripts/tests/lib/tap.sh).

set -u

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)

. "$ROOT/scripts/tests/lib/tap.sh"

tap_sandbox relate-clippy-wasm32-test

ws="$sandbox/ws"
mkdir -p "$ws"
cp "$ROOT/rust-toolchain.toml" "$ws/rust-toolchain.toml"

# The wasm stage's command: the `- |` block under `  wasm:` in .sonic/ci.yml.
python3 - "$ROOT/.sonic/ci.yml" >"$sandbox/stage.sh" <<'PY'
import re, sys

text = open(sys.argv[1]).read()
stage = re.search(r"(?ms)^  wasm:\n(.*?)^  \S", text)  # up to the next stage
block = re.search(r"(?m)^      - \|\n((?:        .*\n)+)", stage.group(1)) if stage else None
if not block:
    sys.exit("the wasm stage's command block was not found in .sonic/ci.yml")
sys.stdout.write("".join(line[8:] for line in block.group(1).splitlines(True)))
PY
extracted=$?
tap_check "the wasm stage's clippy command is read out of .sonic/ci.yml" "$extracted"
if ! grep -q 'cargo clippy -p relate-wasm --lib --tests --target wasm32-unknown-unknown' "$sandbox/stage.sh"; then
	tap_not_ok "the extracted command is the wasm clippy command"
	tap_done
	exit
fi

have_target=1
(cd "$ws" && [ -d "$(rustc --print target-libdir --target wasm32-unknown-unknown 2>/dev/null)" ]) || have_target=0
if [ "$have_target" -eq 0 ]; then
	if [ "${RELATE_REQUIRE_TOOLS:-}" = 1 ]; then
		tap_not_ok "lint (wasm32 target) seeded proof: the wasm32-unknown-unknown target is not installed (RELATE_REQUIRE_TOOLS=1)"
	else
		tap_skip "lint (wasm32 target) seeded proof" "the wasm32-unknown-unknown target is not installed (rustup target add wasm32-unknown-unknown)"
	fi
	tap_done
	exit
fi

cat >"$ws/Cargo.toml" <<'TOML'
[workspace]
resolver = "2"
members = ["relate", "relate-executor", "relate-core", "relate-parser", "relate-storage", "relate-wasm"]
TOML
for crate in relate relate-executor relate-core relate-parser relate-storage relate-wasm; do
	mkdir -p "$ws/$crate/src"
	printf '[package]\nname = "%s"\nversion = "0.0.0"\nedition = "2021"\npublish = false\n' "$crate" >"$ws/$crate/Cargo.toml"
	printf 'pub fn host() -> u32 {\n    1\n}\n' >"$ws/$crate/src/lib.rs"
done
write_core() { # $1 = body of the wasm32-only function
	cat >"$ws/relate-core/src/lib.rs" <<RS
pub fn host() -> u32 {
    1
}

#[cfg(target_arch = "wasm32")]
pub fn wasm_only() -> u32 {
    $1
}
RS
}

target="$sandbox/target"
run_stage() {
	(cd "$ws" && CARGO_TARGET_DIR="$target" bash "$sandbox/stage.sh") >"$sandbox/out" 2>"$sandbox/err"
	status=$?
}

write_core "return 1;"
(cd "$ws" && CARGO_TARGET_DIR="$target" cargo clippy --workspace --all-targets -- -D warnings) >/dev/null 2>&1
tap_check "control: the host clippy of the seeded workspace is clean" $?

run_stage
tap_check_refusal "the wasm stage command exits non-zero on a wasm32-only lint (status $status)" "$status"
assert_present "the stage names the lint" "needless_return" "$sandbox/err"
assert_present "the stage names the file" "relate-core/src/lib.rs" "$sandbox/err"
assert_present "the stage prints its remediation block" "lint (wasm32 target) failed" "$sandbox/err"

write_core "1"
run_stage
tap_check "the same stage command is green once the lint is removed (status $status)" "$status"

tap_done
