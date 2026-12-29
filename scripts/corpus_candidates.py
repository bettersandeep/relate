#!/usr/bin/env python3
"""Weekly bug-corpus candidate miner (ADR-1064).

Lists merged fixes that could join `testing/bug-corpus/` and keeps one
GitHub issue up to date with the list. It does not port a bug and never
touches the corpus: choosing and porting a candidate is the monthly
ladder of ADR-0995, by a human or a reviewed model-drafted port.

Sources: commits on the default branch since the last mined commit whose
subject is a conventional `fix(`/`fix:` or a `Revert`; the labels of the
commit's pull request (a correctness label raises the priority); ticket
identifiers found in the commit message, carried as hints only (this
script reads no tracker, uses no secret, and the token it is handed is the
workflow's own read-scoped token).

A commit is a candidate only if it changes production code (not tests,
docs, workflows or lockfiles alone) AND adds or changes at least one test
function (the witness oracle of ADR-0995 needs a test that fails with the
bug and passes with the fix), and its pull request is not already in a
`testing/bug-corpus/bugs/*/bug.toml` (any status) or in the corpus's
`retired.toml`.

Usage:
    corpus_candidates.py list  [--repo DIR] [--since SHA | --since-days N]
                               [--head REV] [--corpus DIR] [--gh-repo OWNER/NAME]
                               [--json]
    corpus_candidates.py issue --gh-repo OWNER/NAME [--repo DIR]
                               [--since-days N] [--corpus DIR] [--dry-run]

`list` prints the candidates. `issue` finds the one open issue titled
ISSUE_TITLE, mines since the commit its marker names (or the last N days
when there is no issue yet), and replaces the issue body with the new
list; the list never accumulates.
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import os
import re
import subprocess
import sys
import tomllib
from collections.abc import Callable
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent / "lib"))
import gh as lib_gh  # noqa: E402  (the one gh policy, scripts/lib/gh.py)

class MinerError(Exception):
    """A GitHub read or write the miner cannot trust: the typed refusal the
    shared gh policy (scripts/lib/gh.py) raises for this script."""


# A pull request's labels reader: the seam `mine` ranks priority through.
LabelsOf = Callable[[int], list[str]]

ISSUE_TITLE = "Bug corpus candidates (weekly miner)"
MARKER_RE = re.compile(r"<!-- corpus-miner-last: ([0-9a-f]{40}) -->")
DEFAULT_SINCE_DAYS = 7
# A pull request label that raises a candidate's priority (exact name, any case).
PRIORITY_LABEL = "correctness"

# Production code is source under these roots (the workspace groups of
# AGENTS.md's crate layout); everything else — docs, workflows, lockfiles,
# scripts, baselines — never makes a commit a candidate on its own.
PRODUCTION_ROOTS = ("relate/", "surfaces/", "extensions/")
CODE_SUFFIXES = (".rs", ".py", ".c", ".h", ".go", ".java", ".swift", ".cs", ".ts", ".js", ".mjs")
FIX_SUBJECT_RE = re.compile(r"^(fix(\([^)]*\))?!?:|fix\(|Revert\b)")
PR_RE = re.compile(r"\(#(\d+)\)\s*$")
TICKET_RE = re.compile(r"\b(?:REL8|LABS)-\d+\b")
RUST_TEST_ATTR_RE = re.compile(r"^(\s*)#\[(?:[\w:]+::)?test(?:\(.*\))?\]\s*$")
RUST_FN_RE = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)")
PY_TEST_RE = re.compile(r"^(\s*)(?:async\s+)?def\s+(test_\w+)")
HUNK_RE = re.compile(r"^@@ -\d+(?:,\d+)? \+(\d+)(?:,(\d+))? @@")

# ADR-0995's class vocabulary, guessed from the subject (a heuristic, said
# so in the issue): the first matching rule wins.
CLASS_RULES = (
    (re.compile(r"panic|crash|abort|overflow|unwrap", re.I), "CRASH"),
    (re.compile(r"wal|durab|recover|checkpoint|lost|corrupt|fsync", re.I), "DATA-LOSS"),
    (re.compile(r"leak|memory|bound|cap\b|limit|unbounded|budget", re.I), "RESOURCE-BOUND"),
    (re.compile(r"error|refus|reject|message", re.I), "ERROR-HANDLING"),
    (re.compile(r"wrong|incorrect|result|answer|null|order|count|predicate|filter", re.I),
     "WRONG-RESULT"),
)


@dataclasses.dataclass(frozen=True)
class Candidate:
    pr: int
    sha: str
    subject: str
    production_files: tuple[str, ...]
    components: tuple[str, ...]
    tests: tuple[str, ...]
    production_lines: int
    class_guess: str
    priority: str
    tickets: tuple[str, ...]


def git(repo: str, *args: str) -> str:
    out = subprocess.run(
        ["git", "-C", repo, "-c", "core.pager=cat", *args],
        check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    return out.stdout.decode("utf-8", errors="replace")


# ---------------------------------------------------------------------------
# path and diff classification


def is_test_path(path: str) -> bool:
    base = os.path.basename(path)
    return ("/tests/" in f"/{path}" or "/test/" in f"/{path}" or base.startswith("test_")
            or base.endswith(("_test.rs", "_tests.rs", "_test.py", ".test.mjs", ".test.js"))
            or base in ("tests.rs", "conftest.py"))


def is_production_path(path: str) -> bool:
    return (path.startswith(PRODUCTION_ROOTS) and path.endswith(CODE_SUFFIXES)
            and not is_test_path(path))


def component_of(path: str) -> str:
    parts = path.split("/")
    return parts[1] if len(parts) > 1 else parts[0]


def test_spans(path: str, text: str) -> list[tuple[str, int, int]]:
    """(name, first line, last line) — 1-based, inclusive — of every test
    function in `text`: a Rust `#[test]`-attributed fn (through its closing
    brace at the attribute's indent) or a Python `test_*` def (through its
    indented body). Other languages carry no spans: their tests are not
    recognised, so such a commit is never a candidate on its tests."""
    lines = text.splitlines()
    spans: list[tuple[str, int, int]] = []
    if path.endswith(".rs"):
        i = 0
        while i < len(lines):
            m = RUST_TEST_ATTR_RE.match(lines[i])
            if not m:
                i += 1
                continue
            indent = m.group(1)
            j = i + 1
            while j < len(lines) and not RUST_FN_RE.match(lines[j]):
                j += 1  # stacked attributes between #[test] and the fn
            if j >= len(lines):
                break
            name = RUST_FN_RE.match(lines[j]).group(1)
            k = j
            while k < len(lines) and lines[k].rstrip() != f"{indent}}}":
                k += 1
            spans.append((name, i + 1, min(k, len(lines) - 1) + 1))
            i = k + 1
    elif path.endswith(".py"):
        for i, line in enumerate(lines):
            m = PY_TEST_RE.match(line)
            if not m:
                continue
            width = len(m.group(1))
            k = i + 1
            while k < len(lines) and (not lines[k].strip()
                                      or len(lines[k]) - len(lines[k].lstrip()) > width):
                k += 1
            while k > i + 1 and not lines[k - 1].strip():
                k -= 1
            spans.append((m.group(2), i + 1, k))
    return spans


def changed_lines(diff: str) -> list[tuple[int, int]]:
    """(new-file line, weight) per changed line of one file's -U0 diff:
    each added line is weight 1 at its own line; a deletion run is
    weight = its length, placed at the line it was cut from."""
    out: list[tuple[int, int]] = []
    new_line = 0
    pending_del = 0
    in_hunk = False  # the ---/+++ file header precedes the first hunk header
    for line in diff.splitlines():
        m = HUNK_RE.match(line)
        if m:
            if pending_del:
                out.append((new_line, pending_del))
                pending_del = 0
            new_line = int(m.group(1))
            in_hunk = True
            continue
        if not in_hunk:
            continue
        if line.startswith("+"):
            if pending_del:
                out.append((new_line, pending_del))
                pending_del = 0
            out.append((new_line, 1))
            new_line += 1
        elif line.startswith("-"):
            pending_del += 1
    if pending_del:
        out.append((new_line, pending_del))
    return out


def classify_commit(repo: str, sha: str) -> tuple[list[str], list[str], int]:
    """(production files, test names touched, production diff size) for one
    commit. Test names are the test functions whose span holds a changed
    line; production size counts the changed lines of production files
    that sit outside every test span (so a source file whose only change
    is a unit test is not a production change)."""
    status = git(repo, "show", "--no-renames", "--name-status", "--format=", sha).splitlines()
    files, deleted = [], set()
    for row in status:
        flag, _, path = row.partition("\t")
        files.append(path)
        if flag == "D":
            deleted.add(path)
    production: list[str] = []
    tests: list[str] = []
    size = 0
    for path in files:
        if not path.endswith(CODE_SUFFIXES):
            continue
        diff = git(repo, "show", "--no-renames", "-U0", "--format=", sha, "--", path)
        changes = changed_lines(diff)
        # a deleted file has no post-image: all its lines are removals; any
        # other read failure is an error, never an empty file
        text = "" if path in deleted else git(repo, "show", f"{sha}:{path}")
        spans = test_spans(path, text)
        in_test_file = is_test_path(path)
        outside = 0
        for line, weight in changes:
            hit = [name for name, lo, hi in spans if lo <= line <= hi]
            tests.extend(hit)
            if not hit and not in_test_file:
                outside += weight
        if is_production_path(path) and outside:
            production.append(path)
            size += outside
    return production, sorted(set(tests)), size


# ---------------------------------------------------------------------------
# the corpus and the commit stream


def corpus_prs(corpus: str) -> set[int]:
    """Every pull request the corpus already records: the `prs` of each
    bug.toml whatever its status, and of `retired.toml` when it exists."""
    seen: set[int] = set()
    bugs = os.path.join(corpus, "bugs")
    if not os.path.isdir(bugs):
        raise MinerError(f"{bugs} is not a directory: the corpus must exist to dedupe against")
    manifests = [os.path.join(bugs, d, "bug.toml") for d in sorted(os.listdir(bugs))]
    for path in manifests:  # every bugs/<ID>/ carries a bug.toml (ADR-0995)
        if not os.path.isfile(path):
            raise MinerError(f"{path} is missing: every corpus entry carries a bug.toml")
    retired = os.path.join(corpus, "retired.toml")
    if os.path.isfile(retired):  # optional: absent until a bug is retired
        manifests.append(retired)
    for path in manifests:
        with open(path, "rb") as fh:
            doc = tomllib.load(fh)
        if "prs" not in doc:
            raise MinerError(f"{path} has no `prs` key")
        seen.update(int(n) for n in doc["prs"])
    return seen


def fix_commits(repo: str, head: str, since: str | None,
                since_days: int) -> list[tuple[str, str, str]]:
    """(sha, subject, message) of every fix or revert commit in the window,
    oldest first. The window is `since..head`, or the last `since_days`
    days when there is no usable last-mined commit."""
    span = [f"{since}..{head}"] if since else [f"--since={since_days}.days", head]
    # -z ends each record with NUL, which a commit message cannot contain;
    # %x1f splits the fields, and the field count is asserted per record.
    raw = git(repo, "log", "-z", "--reverse", "--format=%H%x1f%s%x1f%B", *span)
    out = []
    for rec in raw.split("\0"):
        if not rec.strip():
            continue
        fields = rec.strip().split("\x1f", 2)
        if len(fields) != 3:
            raise MinerError(f"unparseable git log record: {rec[:80]!r}")
        sha, subject, message = fields
        if FIX_SUBJECT_RE.match(subject):
            out.append((sha, subject, message))
    return out


def class_guess(subject: str) -> str:
    for pattern, name in CLASS_RULES:
        if pattern.search(subject):
            return name
    return "UNCLASSIFIED"


def no_labels(_pr: int) -> list[str]:
    """The labels reader for a run with no GitHub repository to ask:
    every candidate keeps the normal priority."""
    return []


def mine(repo: str, corpus: str, head: str, since: str | None,
         since_days: int, labels_of: LabelsOf) -> list[Candidate]:
    """The candidates, highest priority first then newest pull request
    first. `labels_of(pr)` returns a pull request's labels (`no_labels`
    when there is no repository to ask): the priority never depends on
    which command ran."""
    known = corpus_prs(corpus)
    out: list[Candidate] = []
    for sha, subject, message in fix_commits(repo, head, since, since_days):
        m = PR_RE.search(subject)
        if not m or int(m.group(1)) in known:
            continue
        pr = int(m.group(1))
        production, tests, size = classify_commit(repo, sha)
        if not production or not tests:
            continue
        labels = labels_of(pr)
        out.append(Candidate(
            pr=pr, sha=sha, subject=subject,
            production_files=tuple(production),
            components=tuple(sorted({component_of(p) for p in production})),
            tests=tuple(tests), production_lines=size,
            class_guess=class_guess(subject),
            priority="high" if any(lab.lower() == PRIORITY_LABEL for lab in labels) else "normal",
            tickets=tuple(sorted(set(TICKET_RE.findall(message))))))
    out.sort(key=lambda c: (c.priority != "high", -c.pr))
    return out


# ---------------------------------------------------------------------------
# rendering and the issue


def render(candidates: list[Candidate], head_sha: str) -> str:
    lines = [
        "Merged fixes that could join the bug corpus (ADR-1064). The weekly miner "
        "replaces this list on each run; it ports nothing. Picking and porting a "
        "candidate is the monthly ladder's work (ADR-0995 section 2), reviewed as "
        "section 3 requires.",
        "",
        "The classification is a heuristic (subject, label): a fix it missed is not "
        "listed, and a defect with only a ticket and no merged fix is out of reach. "
        "Add either by hand.",
        "",
    ]
    if not candidates:
        lines.append("No candidates in this window.")
    else:
        lines += ["| PR | Priority | Class guess | Components | Tests added or changed | "
                  "Production lines | Tickets (hint) |", "| --- | --- | --- | --- | --- | --- | --- |"]
        for c in candidates:
            lines.append(
                f"| #{c.pr} (`{c.sha[:9]}`) | {c.priority} | {c.class_guess} | "
                f"{', '.join(c.components)} | {', '.join(f'`{t}`' for t in c.tests)} | "
                f"{c.production_lines} | {', '.join(c.tickets) or '-'} |")
        lines += ["", "Changed production files:"]
        for c in candidates:
            lines.append(f"- #{c.pr}: " + ", ".join(f"`{p}`" for p in c.production_files))
    lines += ["", f"<!-- corpus-miner-last: {head_sha} -->"]
    return "\n".join(lines) + "\n"


def last_mined(body: str) -> str | None:
    """The last-mined commit the issue body's marker names, else None."""
    found = MARKER_RE.findall(body or "")
    return found[-1] if found else None


def gh_labels_of(gh_repo: str) -> LabelsOf:
    """A labels reader over `gh pr view`; a pull request whose labels
    cannot be read yields none (the priority is a hint, never a gate)."""
    def labels_of(pr: int) -> list[str]:
        try:
            data = lib_gh.gh_json(["gh", "pr", "view", str(pr), "--repo", gh_repo,
                                   "--json", "labels"], error=MinerError)
            labels = lib_gh.field(data, "labels", list, error=MinerError)
            return [lib_gh.field(label, "name", str, error=MinerError) for label in labels]
        except MinerError as exc:
            print(f"corpus_candidates: labels of #{pr} unreadable ({exc}); priority normal",
                  file=sys.stderr)
            return []
    return labels_of


def reachable(repo: str, sha: str | None) -> str | None:
    if not sha:
        return None
    try:
        git(repo, "cat-file", "-e", f"{sha}^{{commit}}")
        return sha
    except subprocess.CalledProcessError:
        print(f"corpus_candidates: last-mined {sha} is not in this checkout; "
              "mining the default window", file=sys.stderr)
        return None


# ---------------------------------------------------------------------------
# commands


def cmd_list(args: argparse.Namespace) -> None:
    head = git(args.repo, "rev-parse", args.head).strip()
    labels_of = gh_labels_of(args.gh_repo) if args.gh_repo else no_labels
    cands = mine(args.repo, args.corpus, head, reachable(args.repo, args.since),
                 args.since_days, labels_of)
    if args.json:
        print(json.dumps([dataclasses.asdict(c) for c in cands], indent=2))
    else:
        sys.stdout.write(render(cands, head))


def cmd_issue(args: argparse.Namespace) -> None:
    existing = lib_gh.gh_json(
        ["gh", "issue", "list", "--repo", args.gh_repo, "--state", "open",
         "--search", f'"{ISSUE_TITLE}" in:title', "--json", "number,title,body"],
        error=MinerError)
    if not isinstance(existing, list):
        raise MinerError("gh issue list payload is not a JSON array")
    open_issues = [i for i in existing
                   if lib_gh.field(i, "title", str, error=MinerError) == ISSUE_TITLE]
    if len(open_issues) > 1:
        numbers = [lib_gh.field(i, "number", int, error=MinerError) for i in open_issues]
        raise MinerError(f"{len(open_issues)} open issues are titled {ISSUE_TITLE!r} "
                         f"({numbers}); close the extras so the list has one home")
    issue = open_issues[0] if open_issues else None
    head = git(args.repo, "rev-parse", "HEAD").strip()
    marker = lib_gh.field(issue, "body", str, error=MinerError, optional=True) if issue else None
    since = reachable(args.repo, last_mined(marker or ""))
    cands = mine(args.repo, args.corpus, head, since, args.since_days,
                 labels_of=gh_labels_of(args.gh_repo))
    body = render(cands, head)
    if args.dry_run:
        sys.stdout.write(body)
        return
    if issue:
        number = lib_gh.field(issue, "number", int, error=MinerError)
        lib_gh.run_gh(["gh", "issue", "edit", str(number), "--repo", args.gh_repo,
                       "--body", body], error=MinerError)
    else:
        lib_gh.run_gh(["gh", "issue", "create", "--repo", args.gh_repo, "--title", ISSUE_TITLE,
                       "--body", body], error=MinerError)
    print(f"corpus_candidates: {len(cands)} candidate(s) listed", file=sys.stderr)


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--repo", default=".")
    common.add_argument("--corpus", default="testing/bug-corpus")
    common.add_argument("--since-days", type=int, default=DEFAULT_SINCE_DAYS)
    p = sub.add_parser("list", parents=[common])
    p.add_argument("--since")
    p.add_argument("--head", default="HEAD")
    p.add_argument("--gh-repo", help="OWNER/NAME to read pull request labels from (priority)")
    p.add_argument("--json", action="store_true")
    p.set_defaults(handler=cmd_list)
    p = sub.add_parser("issue", parents=[common])
    p.add_argument("--gh-repo", required=True)
    p.add_argument("--dry-run", action="store_true")
    p.set_defaults(handler=cmd_issue)
    args = ap.parse_args()
    try:
        args.handler(args)
    except MinerError as exc:
        raise SystemExit(f"corpus_candidates: {exc}") from None


if __name__ == "__main__":
    main()
