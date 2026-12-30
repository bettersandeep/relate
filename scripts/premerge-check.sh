#!/usr/bin/env bash
# The pre-merge gate: compile the MERGED tree, not the pull request's head.
#
# CI on a pull request builds the head commit. The commit that lands is the
# merge result — head applied on top of whatever `main` is at merge time —
# and the two are not the same tree whenever the branch and `main` have both
# touched the same file. A rename is the sharp case: the branch's hunks
# rename every occurrence it forked with, `main`'s newer copy of the file
# keeps mentions in regions the hunks never reach, the merge is textually
# clean, and the definition the branch deleted is gone. Nothing conflicts;
# nothing compiles.
#
# Then the tests that can see the conflict run on that tree (see "test
# round" below): a semantic conflict compiles, passes every guard, and
# fails only a test one side wrote against the other's old behaviour.
#
# So: build the merge before making it. `merge-tree` decides the merge in
# object space, the result is materialized in a scratch export, and the
# workspace is type-checked there — then the repo guards CI's Lint job runs
# (`cargo xtask check-guards`, every guard in the table) run on that same tree. A conflict is
# reported as a conflict; a tree that merges, compiles, and still breaks a
# guard is the case this exists for.
#
# Usage:
#   scripts/premerge-check.sh --pr <number> [<base>]
#   scripts/premerge-check.sh <rev> [<base>]
#
#   --pr <number> a GitHub pull request: its head is taken from `gh`, and
#                 its base is `<base>` when given, else the PR's own base
#                 branch. Without the flag the first positional is always
#                 a rev — an all-digit argument is a (short) commit id,
#                 never a PR number.
#   <rev>         any commit-ish to merge.
#   <base>        the base to merge onto: a branch name (default `main`),
#                 fetched from the remote into a private ref of this run
#                 (refs/premerge/base-<pid>, removed on exit) and answered
#                 through it — never a stale local branch, and never the
#                 shared origin/<branch> ref, which another process on the
#                 clone may be fetching at the same moment; or a full 40- or
#                 64-character commit id, used as it stands (an
#                 after-the-fact check against a pinned base; it must be
#                 a local commit, else exit 2). A shorter
#                 hex spelling is a name like any other: it is fetched.
#
# Env (all optional):
#   PREMERGE_TESTS        default 1; 0 skips the merged-tree test round
#                         (below).
#   PREMERGE_CRATE_TESTS  default 1; 0 drops the unit tests of the crates the
#                         pull request changes (the selection's third part).
#   PREMERGE_WORKTREE     default: a scratch checkout removed on exit. When
#                         set, a persistent directory for the merged-tree
#                         checkout, created on first use and moved to each
#                         merge commit after (kept). Dedicated: never edited
#                         by hand and never shared with a feature worktree.
#                         With a warm PREMERGE_TARGET_DIR it is what makes
#                         a run take seconds: see the test round below.
#   PREMERGE_TARGET_DIR   cargo target dir (default: a scratch dir removed
#                         with the export; cold, minutes). Give it a warm,
#                         dedicated directory no feature worktree builds
#                         into: a shared one poisons incremental artifacts.
#                         A relative value is resolved
#                         against the CALLER's cwd, not the export's.
#   PREMERGE_KEEP=1       keep the scratch export and print its path, for
#                         inspecting a failure by hand.
#
# Exit: 0 the merged tree type-checks, passes the repo guards and the test
#       round; 1 the merge conflicts, the merged tree does not compile, it
#       fails a repo guard, or a selected test fails on it — either way, do
#       not merge; 2 usage or environment error
#       (nothing was concluded about the merge).

set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

# The usage text is the leading comment block itself; scripts/lib/usage.sh
# owns the one printer.
usage() {
    usage_text "${BASH_SOURCE[0]}" >&2
    exit 2
}

# Every environment/usage failure reads the same way and exits the same
# code, so the script's prefix, stream and exit contract are stated once
# rather than at each of the guards that enforce it. The conflict, compile
# and repo-guard verdicts do not come through here: they exit 1, a different
# fact.
# `fail <message> [log]`: the message, then the head of the producer's own
# log when one was captured. The conflict report is not a producer log — it
# is merge-tree's own output, sliced where it is printed.
fail() {
    echo "premerge-check: $1" >&2
    if [ $# -ge 2 ] && [ -f "$2" ]; then
        sed -n '1,10p' "$2" >&2
    fi
    exit 2
}

# The verdict reporter, `fail`'s counterpart: the blank line, the
# `premerge-check:` prefix on every line, the stderr stream and the exit
# status (1 — "do not merge") are stated here, never at each arm that
# concludes one. Only the lines that explain the verdict stay at the site.
STATUS_DO_NOT_MERGE=1
# The one remediation block a "do not merge" verdict ends with, printed by
# scripts/remediation.sh (the shared shape every gate uses).
merged_tree_remediation() {
    remediation "premerge-check (the merged tree)" \
        "the merge bar is the merged tree, not the head (AGENTS.md)." \
        "rebase onto current main, fix the code or the test on the branch, re-run scripts/premerge-check.sh --pr <PR>." \
        ""
}
do_not_merge() {
    echo >&2
    printf 'premerge-check: %s\n' "$@" >&2
    merged_tree_remediation
    exit "$STATUS_DO_NOT_MERGE"
}

# The raw-block form of the same verdict, for a report that is a producer's
# own output rather than prefixed lines: `do_not_merge_block <header> <file>`
# prints the prefixed header, then lines 2-40 of the file as they stand, on
# the same stream and with the same status as `do_not_merge`.
do_not_merge_block() {
    echo "premerge-check: $1" >&2
    sed -n '2,40p' "$2" >&2
    merged_tree_remediation
    exit "$STATUS_DO_NOT_MERGE"
}

# The status-to-verdict mapping, one home. A command this gate runs has
# three outcomes, and this is the table they are read through: it passed
# (0), it concluded "do not merge" (1), or it never concluded at all (any
# other status — an environment fault, never a finding).
#   <cmd> || verdict $? <label> <log> <verdict line>...
# `<log>` is the producer's captured stderr, or an empty string when it
# wrote none; `fail` prints its head so an environment fault shows why the
# command could not run.
verdict() {
    local status=$1 label=$2 log=$3
    shift 3
    case $status in
        0) return 0 ;;
        "$STATUS_DO_NOT_MERGE") do_not_merge "$@" ;;
        *) fail "$label could not run (status $status)" "$log" ;;
    esac
}

# Loaded after `fail`, per the loading contract stated once in
# scripts/lib/usage.sh's header (existence check included). `fail` reports a
# missing helper through the environment status (2) — never 1, which this
# gate reserves for "do not merge".
usage_lib="$REPO/scripts/lib/usage.sh"
[ -f "$usage_lib" ] && [ -r "$usage_lib" ] || fail "cannot load scripts/lib/usage.sh (incomplete checkout?)"
# shellcheck source=lib/usage.sh
source "$usage_lib"
remediation_lib="$REPO/scripts/remediation.sh"
[ -f "$remediation_lib" ] && [ -r "$remediation_lib" ] || fail "cannot load scripts/remediation.sh (incomplete checkout?)"
# shellcheck source=remediation.sh
source "$remediation_lib"

# The scratch export is the first thing acquired and the first thing
# released: the trap is installed with it, above every path that can exit.
# Guarded like every other environment fault: an unguarded failure under
# `set -e` would exit 1, the status this gate reserves for "do not merge".
scratch=$(mktemp -d "${TMPDIR:-/tmp}/premerge-check.XXXXXX") \
    || fail "cannot create a scratch directory under ${TMPDIR:-/tmp}"
# The private base ref of this run (set by resolve_base), deleted on every exit.
private_ref=
cleanup() {
    if [ -n "$private_ref" ]; then
        git -C "$REPO" update-ref -d "$private_ref" 2>/dev/null \
            || echo "premerge-check: could not delete $private_ref; run: git -C $REPO update-ref -d $private_ref" >&2
    fi
    if [ "${PREMERGE_KEEP:-0}" = "1" ]; then
        echo "premerge-check: kept $scratch (its wt/ is a worktree registered in $REPO; retire it with: git -C $REPO worktree remove --force $scratch/wt)" >&2
        return
    fi
    # The merged-tree worktree is registered in the repository: remove the
    # directory, then prune, which clears the entry of a directory that is
    # gone, so no admin entry outlives the run whichever step failed.
    rm -rf "$scratch"
    git -C "$REPO" worktree prune || echo "premerge-check: could not prune worktree entries; run: git -C $REPO worktree prune" >&2
}
trap cleanup EXIT

# One anchor for every git call: the script's own repository, never the
# caller's cwd — a run from a subdirectory or from another clone must not
# resolve refs against the wrong repository. First, so its message is the
# one that surfaces when $REPO is not a repository at all.
git -C "$REPO" rev-parse --git-dir >/dev/null 2>&1 || fail "not a git repository: $REPO"

# The one "does this name resolve to a commit in $REPO" predicate: the
# anchor, the `^{commit}` peel and the redirection are stated here, so the
# four sites that ask the question cannot drift apart.
is_commit() {
    git -C "$REPO" rev-parse --verify --quiet "$1^{commit}" >/dev/null
}

# The two meanings of "what to merge" are two inputs: `--pr <number>` names
# a pull request, a positional names a rev. Nothing is sniffed from the
# shape of a string, and head_rev/base_rev are each assigned once.
pr_number=
args=()
while [ $# -gt 0 ]; do
    case $1 in
        --pr)
            [ $# -ge 2 ] && [ -n "$2" ] || usage
            pr_number=$2
            shift 2
            ;;
        --pr=*)
            pr_number=${1#--pr=}
            [ -n "$pr_number" ] || usage
            shift
            ;;
        -*) usage ;;
        *)
            args+=("$1")
            shift
            ;;
    esac
done
[[ -z $pr_number || $pr_number =~ ^[0-9]+$ ]] || usage

# With --pr the positionals are `[<base>]`; otherwise `<rev> [<base>]`.
if [ -n "$pr_number" ]; then
    [ ${#args[@]} -le 1 ] || usage
    command -v gh >/dev/null || fail "gh is not on PATH — pass the head rev explicitly"
    # Anchored like every git call: gh resolves its repository by walking
    # up from the cwd, so an unanchored lookup run from another clone would
    # read that clone's PR while every git call below runs against $REPO.
    resolved=$(cd "$REPO" && gh pr view "$pr_number" --json headRefOid,baseRefName \
            --jq '.headRefOid, .baseRefName' 2>"$scratch/gh.err") \
        || fail "gh could not read PR $pr_number:" "$scratch/gh.err"
    # One field per line: the head/base boundary is the newline. A response
    # that does not carry both is an environment error (2), never the
    # exit-1 "do not merge" verdict a bare failing `read` would give.
    { read -r pr_head; read -r pr_base; } <<<"$resolved" || true
    [ -n "$pr_head" ] && [ -n "$pr_base" ] \
        || fail "gh returned an unexpected response for PR $pr_number:" "$scratch/gh.err"
    head_rev=$pr_head
    base_rev=${args[0]:-$pr_base}
else
    [ ${#args[@]} -ge 1 ] && [ ${#args[@]} -le 2 ] || usage
    head_rev=${args[0]}
    base_rev=${args[1]:-main}
fi

is_commit "$head_rev" || fail "$head_rev is not a commit (fetch it first)"

# Resolve the base to the ref the merge runs against. A branch name is
# fetched once, by its bare name, into a private ref of this run — never into
# refs/remotes/origin/<name>: every worktree of the clone shares that ref,
# and a second fetch (a watcher, another worker) updating it at the same
# moment fails this one with "cannot lock ref ... is at X but expected Y".
# The fetch names the remote by URL, not by name, because a named remote
# also refreshes its tracking ref opportunistically. The fetched ref is
# verified as a commit. A failed fetch is reported with git's own error
# rather than a guess, and it is an error, never a fall back to the stale
# local branch of that name.
# A base spelled as a FULL object id is a commit id used as it stands, for
# after-the-fact checks against a pinned base; one that is not a local
# commit is an error, never reinterpreted as a branch name. Assigns
# `base_ref` in the caller's shell, so `fail` owns the exit status directly.
resolve_base() {
    local given=$1 ref remote_url attempt
    case $given in
        origin/*) given=${given#origin/} ;;
        refs/remotes/origin/*) given=${given#refs/remotes/origin/} ;;
    esac
    # Only a FULL object id names itself. A shorter hex spelling is a name
    # like any other — a branch or tag can be spelled in hex — so it is
    # fetched and verified rather than trusted as a pinned commit.
    if [[ $given =~ ^([0-9a-f]{40}|[0-9a-f]{64})$ ]]; then
        is_commit "$given" \
            || fail "pinned base $given is not a local commit (fetch it first)"
        base_ref=$given
        return 0
    fi
    remote_url=$(git -C "$REPO" remote get-url origin 2>"$scratch/fetch.err") \
        || fail "cannot read the origin remote:" "$scratch/fetch.err"
    ref="refs/premerge/base-$$"
    private_ref=$ref
    # Another process fetching the same new commit into this repository (a
    # sibling run, a watcher) can leave its commit visible before its tree
    # and blobs are all written; this fetch's connectivity check then reads
    # that half-written closure and fails with "did not send all necessary
    # objects" for a ref it did not make. The objects land within
    # milliseconds, so the fetch is tried again, a bounded three times; the
    # last attempt's error is the one reported.
    attempt=1
    until git -C "$REPO" fetch --no-tags "$remote_url" "+refs/heads/$given:$ref" >/dev/null 2>"$scratch/fetch.err"; do
        [ "$attempt" -lt 3 ] || fail "cannot fetch base branch $given (after $attempt attempts):" "$scratch/fetch.err"
        attempt=$((attempt + 1))
        sleep "0.$((attempt * 2))"
    done
    if ! is_commit "$ref"; then
        fail "fetching $given did not produce a commit at $ref, refusing to merge against an unverified base"
    fi
    base_ref=$ref
}
resolve_base "$base_rev"


# A relative target dir is resolved against the caller's cwd, not the
# export's — the export is removed on the way out, and a cache pointed
# inside it would warm nothing and vanish.
case ${PREMERGE_TARGET_DIR:-} in
    "") target_dir=$scratch/target ;;
    /*) target_dir=$PREMERGE_TARGET_DIR ;;
    *) target_dir=$PWD/$PREMERGE_TARGET_DIR ;;
esac

# Environment preflight, before anything is concluded about the merge: a
# missing cargo or an unwritable target dir is exit 2, not a verdict.
command -v cargo >/dev/null || fail "cargo is not on PATH"
mkdir -p "$target_dir" 2>"$scratch/mkdir.err" \
    || fail "cannot create target dir $target_dir" "$scratch/mkdir.err"

# The merge is decided in object space first, so a conflict is a conflict
# and never a half-applied tree. merge-tree exits 1 for a conflict and
# something other than 0 or 1 for an error (unsupported option, corrupt
# object): the two are not the same verdict, and collapsing them would
# report a broken environment as a conflict.
echo "premerge-check: merging $head_rev onto $base_rev"
merge_status=0
git -C "$REPO" merge-tree --write-tree "$base_ref" "$head_rev" \
    >"$scratch/tree" 2>"$scratch/tree.err" || merge_status=$?
# The conflict report is merge-tree's own output, so it goes through the
# verdict reporter's raw-block form; the other statuses are read through
# the one mapping.
if [ "$merge_status" -eq "$STATUS_DO_NOT_MERGE" ]; then
    do_not_merge_block "the merge CONFLICTS — resolve before merging:" "$scratch/tree"
fi
verdict "$merge_status" "merge-tree" "$scratch/tree.err"
tree=$(head -n 1 "$scratch/tree")
echo "premerge-check: merged tree $tree"

# Materialize exactly that tree, as a commit on both parents in a detached
# worktree: the bytes checked here are the merge's own, and the history guards
# (`shape`, `lint-baseline`, ... compare with the merge base) see the merge as
# a commit on top of the base, the way main will. The commit is a dangling
# object, never a ref; the cleanup trap removes the worktree.
merge_commit=$(git -C "$REPO" -c user.name=premerge -c user.email=premerge@localhost \
    commit-tree "$tree" -p "$base_ref" -p "$head_rev" -m "premerge-check: $head_rev onto $base_rev") \
    || fail "could not commit the merged tree"
# A persistent PREMERGE_WORKTREE moves to the merge commit in place: only the
# files that differ are rewritten, so the unchanged ones keep their mtimes
# and a warm PREMERGE_TARGET_DIR rebuilds only what changed. A fresh export
# has new paths and new mtimes on every file, which recompiles the whole
# workspace (cold: ~11 minutes).
if [ -n "${PREMERGE_WORKTREE:-}" ] && [ -e "$PREMERGE_WORKTREE/.git" ]; then
    wt=$PREMERGE_WORKTREE
    git -C "$wt" checkout -q -f --detach "$merge_commit" 2>"$scratch/wt.err" \
        || fail "could not move PREMERGE_WORKTREE to the merged tree" "$scratch/wt.err"
else
    wt=${PREMERGE_WORKTREE:-$scratch/wt}
    git -C "$REPO" worktree add --detach "$wt" "$merge_commit" >/dev/null 2>"$scratch/wt.err" \
        || fail "could not check out the merged tree" "$scratch/wt.err"
fi

# The one anchor for running a command inside the merged tree: the `cd` and the
# shared CARGO_TARGET_DIR prefix are stated here, so every check the merged
# tree gets runs the same way.
in_export() {
    (cd "$wt" && CARGO_TARGET_DIR="$target_dir" "$@")
}

echo "premerge-check: type-checking the merged tree (target dir $target_dir)"
# `cargo check` is the one command here that does not go through `verdict`:
# cargo reports a rustc diagnostic and a failure of cargo itself (a fetch, a
# manifest, a toolchain) with the same status, so its status cannot carry
# the cause. Every nonzero is therefore the one fact both share — the
# merged tree is not checkable, so it is not mergeable — and cargo's own
# output, still on the terminal above, tells the operator which it was.
in_export cargo check --workspace --exclude relate-python || do_not_merge \
    "THE MERGED TREE DOES NOT COMPILE." \
    "this is the commit CI on the head cannot see — the merge would break" \
    "$base_rev. Rebase the branch onto $base_rev, fix, and re-run."

echo "premerge-check: the merged tree compiles"

# The merged tree's repo-level guards, the ones the Lint job runs: a branch
# that extracts a helper into a second unbounded `Vec<Row>` (or breaks a
# crate boundary, or drifts a fixture copy) compiles fine and still breaks
# main's Lint — the case a PR's own CI cannot report when its Lint job
# fails on an unrelated setup step (REL8-2026: #671 merged with the ADR-0555
# guard unrun). `check-guards` is the one verb that runs the whole table
# (the Lint job calls it too), and it reports its finding through the same
# status table: 1 is a guard finding, anything else means a guard never ran.
# The merged tree is a commit on the base, so every guard runs, history ones
# included.
echo "premerge-check: checking the merged tree's repo guards (cargo xtask check-guards)"
in_export cargo xtask check-guards --base "$base_ref" || verdict $? "cargo xtask check-guards" "" \
    "THE MERGED TREE FAILS A REPO GUARD (see above)." \
    "CI's Lint job reports the same failure on main after the merge; fix it" \
    "on the branch and re-run."

echo "premerge-check: the merged tree passes the repo guards"

# The cache-save guard lives in the scripts suite, which this check does not
# run, so a workflow merged after the rule (a branch based before it) passed
# every per-PR check and broke main. Run it on the merged tree here.
echo "premerge-check: checking the merged tree's cache saves (scripts/check_cache_save_main_only.py)"
in_export python3 scripts/check_cache_save_main_only.py . || verdict $? "check_cache_save_main_only.py" "" \
    "THE MERGED TREE SAVES A CI CACHE FROM A PULL REQUEST (see above)." \
    "a workflow on the branch or on $base_rev lacks a default-branch save-if;" \
    "rebase onto $base_rev and add the save-if (docs/testing/build-caches.md)."
echo "premerge-check: the merged tree's cache saves are main-only"

# The test round. A semantic conflict compiles and passes the guards: one
# side changes a behaviour, the other side's test, already on `main`,
# expects the old one, and each side's own CI is green (#2395 made graph
# types refuse NUL names after #2392's identifier_round_trip, already on
# main, expected acceptance). The merged tree runs the tests that could
# tell: the test files the pull request changes, and the test files changed
# on `main` since the merge base — the tests the pull request's CI never ran
# against its code (scripts/premerge-test-filter.py owns the selection and
# prints one nextest filterset). A selected test failing here is reported as
# a MERGED-TREE TEST FAILURE, apart from a compile error: the test targets
# build in the same warm target dir. Run it with a dedicated, warm
# PREMERGE_TARGET_DIR that no feature worktree shares: a shared one poisons
# incremental artifacts.
if [ "${PREMERGE_TESTS:-1}" != "0" ]; then
    command -v python3 >/dev/null || fail "python3 is not on PATH (the test round selects with it)"
    cargo nextest --version >/dev/null 2>&1 \
        || fail "cargo-nextest is not installed (the test round needs it; PREMERGE_TESTS=0 skips the round)"
    merge_base=$(git -C "$REPO" merge-base "$base_ref" "$head_rev") \
        || fail "no merge base between $base_rev and $head_rev"
    filter_args=()
    [ "${PREMERGE_CRATE_TESTS:-1}" = "1" ] && filter_args+=(--crates)
    filterset=$(python3 "$REPO/scripts/premerge-test-filter.py" "$wt" "$merge_base" "$head_rev" "$base_ref" "${filter_args[@]+"${filter_args[@]}"}") \
        || fail "could not select the tests for the merged tree"
    if [ -z "$filterset" ]; then
        echo "premerge-check: no test file changed on either side; the test round has nothing to run"
    else
        echo "premerge-check: running the selected tests on the merged tree (cargo nextest)"
        started=$SECONDS
        # Live output and the log for the summary: the status is nextest's,
        # read from PIPESTATUS (the tee must not mask it).
        set +e
        in_export cargo nextest run --workspace --exclude relate-python \
            -E "$filterset" --no-fail-fast --no-tests=pass 2>&1 | tee "$scratch/nextest.log"
        test_status=${PIPESTATUS[0]}
        set -e
        test_count=$(awk '/Summary/ { for (i = 2; i <= NF; i++) if ($i ~ /^tests?$/ && $(i + 1) == "run:") n = $(i - 1) } END { print n }' "$scratch/nextest.log")
        echo "premerge-check: test round: ${test_count:-0} tests selected and run, $((SECONDS - started))s (target: about 60s warm)"
        # nextest: 100 = a test failed, 101 = the test targets did not build.
        case $test_status in
            0) ;;
            100)
                do_not_merge "MERGED-TREE TEST FAILURE (see above)." \
                    "a test on the merged tree fails: the head and $base_rev disagree about" \
                    "behaviour, though each one's own CI is green. Rebase onto $base_rev," \
                    "reconcile the test or the code, and re-run." ;;
            101)
                do_not_merge "THE MERGED TREE'S TESTS DO NOT COMPILE (see above)." \
                    "the code compiles, a test target does not: rebase onto $base_rev," \
                    "fix, and re-run." ;;
            *) fail "cargo nextest could not run (status $test_status)" ;;
        esac
        echo "premerge-check: the selected tests pass on the merged tree"
    fi
fi
