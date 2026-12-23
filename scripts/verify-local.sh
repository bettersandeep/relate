#!/bin/sh
# Run the verification gates that are live on main and runnable on one
# machine, cheapest first, each under `timeout`. One PASS/FAIL line per
# gate; exit non-zero if any gate fails. The table of every gate, live or
# pending, is docs/testing/verification-gates.md - update it with this
# script when a gate lands.
#
#   scripts/verify-local.sh [--with-clippy]
#
# --with-clippy adds the workspace lint (minutes on a cold target dir).
# Env: BASE (default origin/main) is the ref the ratchets compare against;
# GATE_TIMEOUT (default 900) is the per-gate budget in seconds. A budget
# that fires (exit 124) is a red result, never something to wait out.
set -u

cd "$(dirname "$0")/.." || exit 2
BASE=${BASE:-origin/main}
GATE_TIMEOUT=${GATE_TIMEOUT:-900}
with_clippy=0
case "${1:-}" in
	'') ;;
	--with-clippy) with_clippy=1 ;;
	*) echo "usage: scripts/verify-local.sh [--with-clippy]" >&2; exit 2 ;;
esac
if ! command -v timeout >/dev/null 2>&1; then
	echo "verify-local: 'timeout' not found (macOS: brew install coreutils)" >&2
	exit 2
fi
git rev-parse --verify --quiet "$BASE" >/dev/null || {
	echo "verify-local: base ref $BASE does not resolve; run 'git fetch origin'" >&2
	exit 2
}

fails=0
log=$(mktemp)
trap 'rm -f "$log"' EXIT

gate() { # $1 = name, rest = command
	name=$1
	shift
	start=$(date +%s)
	if timeout "$GATE_TIMEOUT" "$@" >"$log" 2>&1; then
		printf 'PASS  %-24s %ss\n' "$name" "$(($(date +%s) - start))"
	else
		rc=$?
		printf 'FAIL  %-24s exit %s%s\n' "$name" "$rc" "$([ "$rc" = 124 ] && echo ' (timeout)')"
		sed 's/^/      /' "$log" | tail -n 30
		fails=$((fails + 1))
	fi
}

skip() { # $1 = name, $2 = reason
	printf 'SKIP  %-24s %s\n' "$1" "$2"
}

gate adr-numbers python3 scripts/check_adr_numbers.py --base "$BASE"
gate cache-save-main-only python3 scripts/check_cache_save_main_only.py
gate atomic64-seam python3 scripts/check_atomic64_seam.py
gate fmt cargo fmt --all --check
# Every repository guard (boundaries, shape, unsafe, invariants, gate-change,
# dup, lint-baseline) from the one table CI's Lint job runs.
gate guards cargo xtask check-guards --base "$BASE"
# The cheap ratchets that exist only once their PR is on main, or that need a
# tool on PATH, run when they can and say so when they cannot.
if [ -f scripts/zizmor_ratchet.py ]; then
	if [ -n "${ZIZMOR:-}" ]; then
		gate zizmor-ratchet python3 scripts/zizmor_ratchet.py check
	elif command -v pipx >/dev/null 2>&1; then
		gate zizmor-ratchet env ZIZMOR="pipx run zizmor==1.33.1" python3 scripts/zizmor_ratchet.py check
	else
		skip zizmor-ratchet "needs pipx or ZIZMOR=<zizmor command> (pinned 1.33.1)"
	fi
fi
if [ -f scripts/gitleaks-scan.sh ]; then
	if command -v gitleaks >/dev/null 2>&1; then
		gate gitleaks bash scripts/gitleaks-scan.sh "$BASE" HEAD
	else
		skip gitleaks "run scripts/install-gitleaks.sh first"
	fi
fi
gate check-c-abi python3 scripts/check_c_abi.py --base "$BASE"
if command -v cargo-semver-checks >/dev/null 2>&1; then
	gate semver bash scripts/check-api-stability.sh "$BASE"
else
	skip semver "run scripts/install-cargo-semver-checks.sh first"
fi
[ "$with_clippy" = 1 ] && gate clippy cargo clippy --workspace --all-targets --exclude relate-python -- -D warnings

if [ "$fails" -ne 0 ]; then
	echo "verify-local: $fails gate(s) red; see docs/testing/verification-gates.md (When a gate is red)"
	exit 1
fi
echo "verify-local: all gates green"
