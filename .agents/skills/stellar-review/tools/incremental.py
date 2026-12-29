#!/usr/bin/env python3
"""Stale-ledger-proof incremental diff (LABS-311, ADR-0292).

The incremental anchoring diff is `last_head…head`. A force-push or a
rebase onto a newer main makes `last_head` unreachable or no longer an
ancestor of head; a naive diff then drags main's unrelated commits (or
nothing at all) into the round. This tool picks the smallest covering
base and restricts the patch to the files the PR itself changed, so
pre-merged and other-PR code can never anchor a finding and a stale
ledger can never trigger a full re-scope.

    incremental.py --facts F --ledger L --out PATCH [--repo DIR]

Base choice, in order:
  1. last_head, when it exists locally and is an ancestor of head.
  2. merge-base(last_head, head), when last_head exists but diverged
     (force-push / rebase) — never the main merge-base.
  3. none: the patch is left empty and the round falls back to its
     file-level scope (the ledger's per-unit hashes), not a full review.
Prints `base=<sha|none> reason=<why>` for the CI log.

From round 3 on (ADR-1063), a diverged last_head (the amended or squashed
push every fix round here makes) is reviewed as a delta matched by patch
content: the lines the pull request adds now that its previous head did
not already add, so an amend never falls back to re-reviewing the whole
pull request.
"""

from __future__ import annotations

import argparse
import collections
import json
import os
import re
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import facts as facts_mod  # noqa: E402
import briefs as briefs_mod  # noqa: E402
from briefs import diff_sections  # noqa: E402
from fileout import ensure_parent  # noqa: E402

SHA_RE = re.compile(r"^[0-9a-f]{40}$")


def _git_ok(repo: str, *args: str) -> str | None:
    r = subprocess.run(["git", "-C", repo, *args], stdout=subprocess.PIPE,
                       stderr=subprocess.DEVNULL)
    return r.stdout.decode("utf-8", errors="replace") if r.returncode == 0 else None


def resolve_base(repo: str, last_head: str | None, head: str) -> tuple[str | None, str]:
    if not last_head or not SHA_RE.match(last_head):
        return None, "no-valid-last-head"
    if _git_ok(repo, "cat-file", "-e", f"{last_head}^{{commit}}") is None:
        return None, "last-head-unreachable"
    if _git_ok(repo, "merge-base", "--is-ancestor", last_head, head) is not None:
        return last_head, "ancestor"
    mb = _git_ok(repo, "merge-base", last_head, head)
    if mb and mb.strip():
        return mb.strip(), "diverged-merge-base"
    return None, "no-common-ancestor"


def incremental_patch(repo: str, base: str, head: str, pr_files: list[str]) -> str:
    if not pr_files:
        return ""
    # --literal-pathspecs: a PR-controlled file name like `:(exclude)*.rs`
    # must be a path, never pathspec magic that shrinks the anchoring diff.
    # --no-ext-diff --no-textconv: the anchoring diff recomputes inside
    # the token-bearing post steps, so external diff drivers and textconv
    # filters (facts.py's pins, the same spelling) never run during it.
    return _git_ok(
        repo, "--literal-pathspecs",
        "-c", "core.fsmonitor=", "-c", "core.pager=cat",
        "diff",
        "--no-ext-diff", "--no-textconv", base, head, "--", *pr_files,
    ) or ""


def _added_by_file(patch: str) -> dict[str, list[tuple[int, str]]]:
    """path → [(new-file line number, text)] of every `+` line of a
    multi-file patch."""
    out: dict[str, list[tuple[int, str]]] = {}
    for path, lines in diff_sections(patch):
        added: list[tuple[int, str]] = []
        new_line = 0
        in_hunk = False
        for line in lines:
            m = facts_mod.HUNK_RE.match(line)
            if m:
                new_line, in_hunk = int(m.group(1)), True
            elif not in_hunk or line.startswith("\\") or line.startswith("-"):
                continue
            elif line.startswith("+"):
                added.append((new_line, line[1:]))
                new_line += 1
            else:
                new_line += 1
        out[path] = added
    return out


def content_delta(old_patch: str, new_patch: str) -> str:
    """The pull request's changes that are new since `old_patch`, matched
    by patch content (ADR-1063): per file, an added line of `new_patch`
    that `old_patch` also added (same text, each old line used once) is
    unchanged by this push and dropped, wherever it now sits (a moved
    line is matched, not new); the rest are emitted as zero-context
    hunks, so the poster's hunk anchoring sees exactly the new lines. A
    re-indented or edited line differs in text and counts as new."""
    old = {p: collections.Counter(text for _, text in rows)
           for p, rows in _added_by_file(old_patch).items()}
    out: list[str] = []
    for path, rows in _added_by_file(new_patch).items():
        seen = old.get(path, collections.Counter())
        fresh: list[tuple[int, str]] = []
        for num, text in rows:
            if seen[text] > 0:
                seen[text] -= 1
            else:
                fresh.append((num, text))
        runs: list[list[tuple[int, str]]] = []
        for row in fresh:
            if runs and runs[-1][-1][0] + 1 == row[0]:
                runs[-1].append(row)
            else:
                runs.append([row])
        if not runs:
            continue
        a, b = (briefs_mod.quote_diff_path(f"{side}/{path}") for side in ("a", "b"))
        out.append(f"diff --git {a} {b}\n--- {a}\n+++ {b}\n")
        for run in runs:
            out.append(f"@@ -0,0 +{run[0][0]},{len(run)} @@\n")
            out.extend(f"+{text}\n" for _, text in run)
    return "".join(out)


def delta_patch(repo: str, facts_base: str, last_head: str, head: str,
                pr_files: list[str]) -> str | None:
    """The content delta between the previous head's pull-request patch
    and this head's (empty when the push added nothing new), or None when
    the previous head's fork point cannot be found (the caller falls
    back to the merge-base patch). The previous patch is last_head
    against its own fork point from the base."""
    fork = _git_ok(repo, "merge-base", facts_base, last_head)
    if not fork or not fork.strip():
        return None
    old = incremental_patch(repo, fork.strip(), last_head, pr_files)
    new = incremental_patch(repo, facts_base, head, pr_files)
    return content_delta(old, new)


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--facts", required=True)
    ap.add_argument("--ledger", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--repo", default=".")
    args = ap.parse_args()

    with open(args.facts) as fh:
        facts = json.load(fh)
    with open(args.ledger) as fh:
        led = json.load(fh)
    last = led.get("last_head")
    led_rounds = led.get("rounds", 0)
    head = facts["head"]
    base, reason = resolve_base(args.repo, last, head)
    patch = ""
    pr_files = [f["path"] for f in facts["files"]]
    if base and base != head:
        patch = incremental_patch(args.repo, base, head, pr_files)
        # round >= 3 and an amended/squashed/rebased push: the delta by
        # patch content replaces the merge-base fallback (ADR-1063)
        if reason == "diverged-merge-base" and led_rounds >= 2 and facts.get("base"):
            delta = delta_patch(args.repo, facts["base"], last, head, pr_files)
            if delta is not None:
                patch, reason = delta, "content-delta"
    with open(ensure_parent(args.out), "w") as fh:
        fh.write(patch)
    print(f"incremental: base={base or 'none'} reason={reason} bytes={len(patch)}")


if __name__ == "__main__":
    main()
