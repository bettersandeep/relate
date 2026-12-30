#!/bin/sh
# Seeded-failure proof for the "Lint (all features)" gate (ADR-0963):
# scripts/clippy-all-features.sh, pointed by CLIPPY_WORKSPACE_ROOT at a
# scratch one-crate workspace whose only lint sits behind a NON-default
# feature.
#
#   control   the default-feature clippy of that workspace is clean: the lint
#             is invisible to the default gate, which is the gate's whole point
#   red       the gate exits non-zero, names the lint and the file, and prints
#             its own remediation block
#   green     with the lint removed the same gate exits 0
#
# Skips loudly when cargo or clippy is missing, unless RELATE_REQUIRE_TOOLS=1
# (the CI `lint-features` stage sets it: that lane owns the gate and has both,
# so absence there is a failure). Assertions use the shared TAP
# harness (scripts/tests/lib/tap.sh).

set -u

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)

. "$ROOT/scripts/tests/lib/tap.sh"

tap_sandbox relate-clippy-features-test

if ! command -v cargo >/dev/null 2>&1 || ! cargo clippy --version >/dev/null 2>&1; then
	if [ "${RELATE_REQUIRE_TOOLS:-}" = 1 ]; then
		tap_not_ok "lint (all features) seeded proof: cargo clippy is not available (RELATE_REQUIRE_TOOLS=1)"
	else
		tap_skip "lint (all features) seeded proof" "cargo clippy is not available"
	fi
	tap_done
	exit
fi

ws="$sandbox/ws"
mkdir -p "$ws/src"
cp "$ROOT/rust-toolchain.toml" "$ws/rust-toolchain.toml"
cat >"$ws/Cargo.toml" <<'TOML'
[workspace]
resolver = "2"
members = ["lintfx"]
TOML
mkdir -p "$ws/lintfx/src"
cat >"$ws/lintfx/Cargo.toml" <<'TOML'
[package]
name = "lintfx"
version = "0.0.0"
edition = "2021"
publish = false

[features]
extra = []
TOML
write_lib() { # $1 = body of the feature-gated function
	cat >"$ws/lintfx/src/lib.rs" <<RS
pub fn always() -> u32 {
    1
}

#[cfg(feature = "extra")]
pub fn gated() -> u32 {
    $1
}
RS
}

target="$sandbox/target"
run_gate() {
	CARGO_TARGET_DIR="$target" CLIPPY_WORKSPACE_ROOT="$ws" bash "$ROOT/scripts/clippy-all-features.sh" \
		>"$sandbox/out" 2>"$sandbox/err"
	status=$?
}

write_lib "return 1;"
(cd "$ws" && CARGO_TARGET_DIR="$target" cargo clippy --workspace --all-targets -- -D warnings) >/dev/null 2>&1
tap_check "control: the default-feature clippy of the seeded workspace is clean" $?

run_gate
tap_check_refusal "the gate exits non-zero on a lint behind a non-default feature (status $status)" "$status"
assert_present "the gate names the lint" "needless_return" "$sandbox/err"
assert_present "the gate names the file" "lintfx/src/lib.rs" "$sandbox/err"
assert_present "the gate prints its remediation block" "lint (all features) failed" "$sandbox/err"

write_lib "1"
run_gate
tap_check "the same gate is green once the lint is removed (status $status)" "$status"

tap_done
