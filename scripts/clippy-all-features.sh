#!/usr/bin/env bash
# Workspace clippy with every non-Vortex feature on (ADR-0963). A script, not
# a stage command line, because the feature list is a command substitution
# and the stage runner does no shell expansion. Run as `bash` from the
# workspace root.
#
# CLIPPY_WORKSPACE_ROOT (optional, unset in CI): lint the workspace in that
# directory instead of the current one. The seeded test
# (scripts/tests/test_clippy_all_features_seeded.sh) points it at a scratch
# workspace to prove the gate goes red on a lint behind a non-default
# feature; every CI call leaves it unset and runs exactly as before.
set -euo pipefail

features_tool=scripts/non_vortex_features.py
if [ -n "${CLIPPY_WORKSPACE_ROOT:-}" ]; then
    features_tool="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/non_vortex_features.py"
    cd "$CLIPPY_WORKSPACE_ROOT"
fi

features="$(python3 "$features_tool")"
rc=0
cargo clippy --workspace --all-targets --exclude relate-python \
    --features "$features" -- -D warnings || rc=$?
if [ "$rc" -ne 0 ]; then
    {
        echo
        echo "---- lint (all features) failed ----"
        echo "Why it is a rule: ADR-0963: code behind a non-default feature is linted too; the default run never compiles it."
        echo "How to fix: fix the lint at the file named above (build it locally with this script: bash scripts/clippy-all-features.sh); do not allow the lint or gate the code out."
        echo "Escalate when: a lint that cannot be fixed is escalated to the human driver; never add an allow to pass."
        echo "All gates: docs/testing/verification-gates.md"
    } >&2
fi
exit "$rc"
