#!/usr/bin/env python3
"""The review verdict policy (ADR-1063): the one table every lane reads.

A finding carries a model-assigned `class` and a computed `scope`; a
finding fails the check when it is important, in changed lines, and meets
its lane's severity policy. This module is the single home of that rule,
imported by the stellar poster (post.py) and the per-kind poster
(.github/scripts/opencode-review-post.py), so a lane's policy is one
reviewed row and the two posters can never rule differently.

- `class` (`important` / `cleanup` / `nit`) is the model's. A Critical, a
  High and a stellar blocker are always important: the model cannot
  downgrade them. A missing or unknown class is important (fail closed).
- `scope` (`changed` / `pre-existing`) is computed from the pull request
  diff's changed line ranges (the facts document's hunks, the anchoring
  the stellar ledger already uses). A `scope` the model writes is ignored;
  a disagreement is logged, never a verdict input.
"""

from __future__ import annotations

import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import facts as facts_mod  # noqa: E402

CLASSES = ("important", "cleanup", "nit")
SCOPE_CHANGED = "changed"
SCOPE_PRE_EXISTING = "pre-existing"

# Severities that are important whatever class the model writes. Stellar's
# vocabulary is blocker/medium/nit (ADR-0354), the kind lanes' is
# Critical/High/Medium/Low (ADR-0258).
ALWAYS_IMPORTANT = frozenset({"Critical", "High", "blocker"})

# ADR-1063's table, one row per lane: the severities that can fail the
# check in changed lines, and whether a Medium needs class `important`
# (rust: a Medium bug) or fails whatever its class (security: strict).
STELLAR = "stellar"
RUST = "Rust review"
SECURITY = "Security review"
LANE_FAILS = {
    STELLAR: frozenset({"blocker"}),
    RUST: frozenset({"Critical", "High", "Medium"}),
    SECURITY: frozenset({"Critical", "High", "Medium"}),
}
# Lanes where every fail-severity finding fails whatever its class.
CLASS_BLIND_LANES = frozenset({SECURITY})

ROUND_CAP_ENV = "REVIEW_ROUND_CAP"
DEFAULT_ROUND_CAP = 3


def finding_class(finding: dict) -> str:
    """The finding's class, resolved fail-closed: Critical/High/blocker are
    always important; a missing, non-string or unknown class is important."""
    if finding.get("severity") in ALWAYS_IMPORTANT:
        return "important"
    cls = finding.get("class")
    return cls if cls in CLASSES else "important"


# File growth past 1000 lines is a whole-file fact whose natural quote (the
# file span) never intersects a hunk, so the finding is on the diff by
# definition (ADR-0346): the one exemption of the on-diff relation.
ONE_K_CROSSING = "flag-1k-crossing"


def computed_scope(path: str, start: int, end: int,
                   hunks_by_path: dict[str, list[list[int]]],
                   checklist_id: str | None = None,
                   removed: frozenset[str] = frozenset()) -> str:
    """`changed` when the finding's line range intersects a changed hunk of
    the pull request diff, the finding is anchored to a deleted file (its
    removed lines are changed lines), or it is the 1k-crossing finding, else
    `pre-existing`. This is the one definition of "on the diff": the
    stellar anchoring (post.intersects_hunks) and both verdict paths read
    it, so they cannot disagree. The range test is facts.py's
    range_in_hunks."""
    if checklist_id == ONE_K_CROSSING or path in removed:
        return SCOPE_CHANGED
    if facts_mod.range_in_hunks(path, start, end, hunks_by_path):
        return SCOPE_CHANGED
    return SCOPE_PRE_EXISTING


def note_scope_disagreement(finding: dict, scope: str, where: str) -> None:
    """A model-written `scope` is never a verdict input; when it disagrees
    with the computed one the difference is a signal about the model, so it
    is logged and nothing else."""
    claimed = finding.get("scope")
    if claimed is not None and claimed != scope:
        print(f"verdict: model scope {claimed!r} ignored at {where}; "
              f"computed scope is {scope!r}", file=sys.stderr)


def fails(lane: str, finding: dict, scope: str) -> bool:
    """Whether the finding fails the check on `lane` (ADR-1063's table).
    An unregistered lane is a loud error, never a default."""
    try:
        severities = LANE_FAILS[lane]
    except KeyError:
        raise SystemExit(f"verdict_policy: unknown lane {lane!r} "
                         f"(registered: {', '.join(sorted(LANE_FAILS))})") from None
    if scope != SCOPE_CHANGED or finding["severity"] not in severities:
        return False
    return lane in CLASS_BLIND_LANES or finding_class(finding) == "important"


def tag(finding: dict, scope: str) -> str:
    """The tag that leads a non-failing finding's line, empty for a finding
    that is important and in changed lines. Pre-existing outranks the
    class: a finding outside the diff is first of all not this change's."""
    if scope == SCOPE_PRE_EXISTING:
        return "[Pre-existing] "
    if finding.get("severity") in ("nit", "Low"):
        return "[Nit] "
    cls = finding_class(finding)
    if cls == "cleanup":
        return "[Cleanup] "
    if cls == "nit":
        return "[Nit] "
    return ""


def round_cap(environ: dict | None = None) -> int:
    """N, the number of rounds after which only a new important finding in
    changed lines can fail (REVIEW_ROUND_CAP, default 3). A value that is
    not a positive integer is a loud error: a silent fallback to the
    default would hide a mistyped cap."""
    raw = (environ if environ is not None else os.environ).get(ROUND_CAP_ENV, "")
    if raw == "":
        return DEFAULT_ROUND_CAP
    if not (raw.isascii() and raw.isdigit()) or int(raw) < 1:
        raise SystemExit(f"{ROUND_CAP_ENV}={raw!r}: not a positive integer")
    return int(raw)
