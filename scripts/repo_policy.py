#!/usr/bin/env python3
"""Check the repository's protection settings against the declared policy.

Usage:
  scripts/repo_policy.py [--policy FILE] [--repo OWNER/NAME] [--markdown FILE]

Reads the live settings through the GitHub REST API and compares them with
`.github/repo-policy.json`. Every item ends in one of three states:

  OK          readable, and equal to the policy
  DRIFT       readable, and different from the policy
  UNREADABLE  the token may not read it (401/403), or the call failed: the
              setting is unknown, and unknown is never a pass
  INFO        context beside a finding (what an evaluate-mode ruleset would
              have blocked in the last day); not a policy claim, no effect on
              the exit status

The main-branch rules come from the ruleset endpoints, which any caller can
read on a public repository (the default workflow token included). Classic
branch protection and the Actions permissions need Administration: read, so
they need a token the owner provides (env GH_TOKEN, the secret
REPO_POLICY_TOKEN in the nightly workflow).

Exit: 0 every item OK; 1 at least one DRIFT; 2 no drift but at least one
UNREADABLE, or the policy file / arguments are unusable. Drift outranks
unreadable so the report names the real finding first.

Environment: GH_TOKEN (optional bearer token), GITHUB_REPOSITORY (default
repo when --repo is absent), GITHUB_API_URL (default https://api.github.com).
"""
from __future__ import annotations

import argparse
import json
import os
import sys
import urllib.error
import urllib.request
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Callable, NoReturn

DEFAULT_POLICY = Path(__file__).resolve().parent.parent / ".github" / "repo-policy.json"
NOT_PROTECTED = "Branch not protected"


class Status(Enum):
    OK = "OK"
    DRIFT = "DRIFT"
    UNREADABLE = "UNREADABLE"
    INFO = "INFO"  # context for a finding, never a policy claim: does not move the exit status


@dataclass(frozen=True)
class Item:
    name: str
    status: Status
    detail: str


@dataclass(frozen=True)
class Reply:
    """One API answer: the HTTP status (0 = the call itself failed) and its
    JSON body when it had one. `error` carries the transport failure."""

    code: int
    body: object = None
    error: str = ""


Fetch = Callable[[str], Reply]


def die(message: str) -> NoReturn:
    print(f"repo_policy: {message}", file=sys.stderr)
    sys.exit(2)


def http_fetch(repo: str, token: str, api: str) -> Fetch:
    def fetch(path: str) -> Reply:
        request = urllib.request.Request(f"{api}/repos/{repo}/{path}")
        request.add_header("Accept", "application/vnd.github+json")
        request.add_header("X-GitHub-Api-Version", "2022-11-28")
        if token:
            request.add_header("Authorization", f"Bearer {token}")
        try:
            with urllib.request.urlopen(request, timeout=30) as response:
                return Reply(response.status, json.load(response))
        except urllib.error.HTTPError as e:
            try:
                body = json.load(e)
            except ValueError:
                body = None
            return Reply(e.code, body)
        except (urllib.error.URLError, TimeoutError, ValueError) as e:
            return Reply(0, error=str(e))

    return fetch


def unreadable(name: str, reply: Reply, hint: str) -> Item:
    why = reply.error or f"HTTP {reply.code}"
    return Item(name, Status.UNREADABLE, f"{why}; {hint}")


NEEDS_TOKEN = "needs a token with Administration: read (secret REPO_POLICY_TOKEN)"


def rule_contexts(rules: list[dict]) -> set[str]:
    contexts: set[str] = set()
    for rule in rules:
        if rule.get("type") == "required_status_checks":
            params = rule.get("parameters") or {}
            for check in params.get("required_status_checks") or []:
                contexts.add(check["context"])
    return contexts


@dataclass(frozen=True)
class Ruleset:
    id: int
    name: str
    enforcement: str
    rule_types: frozenset[str]
    contexts: frozenset[str]


def targets_branch(ruleset: dict, branch: str) -> bool:
    ref = (ruleset.get("conditions") or {}).get("ref_name") or {}
    include = set(ref.get("include") or [])
    exclude = set(ref.get("exclude") or [])
    names = {"~DEFAULT_BRANCH", "~ALL", f"refs/heads/{branch}"}
    hit = bool(include & names)
    return hit and not (exclude & names)


def inactive_rulesets(fetch: Fetch, branch: str) -> list[Ruleset]:
    """Rulesets that name the branch but are not `active` (evaluate or
    disabled). `rules/branches/<b>` lists only active rules, so these are
    invisible there; they are read to say WHY a declared rule is missing.
    Best effort: a failed read just leaves the explanation out, the verdict
    comes from the active rules."""
    listing = fetch("rulesets")
    if listing.code != 200 or not isinstance(listing.body, list):
        return []
    found = []
    for entry in listing.body:
        if entry.get("enforcement") == "active":
            continue
        detail = fetch(f"rulesets/{entry['id']}")
        if detail.code != 200 or not isinstance(detail.body, dict) or not targets_branch(detail.body, branch):
            continue
        rules = detail.body.get("rules") or []
        found.append(Ruleset(entry["id"], entry.get("name", ""), entry["enforcement"],
                             frozenset(r.get("type", "") for r in rules), frozenset(rule_contexts(rules))))
    return found


def explain(inactive: list[Ruleset], rule_type: str, context: str = "") -> str:
    for rs in inactive:
        if rule_type in rs.rule_types and (not context or context in rs.contexts):
            return f"; declared active, live {rs.enforcement} (ruleset {rs.id} {rs.name!r})"
    return ""


def check_branch_rules(policy: dict, fetch: Fetch, classic_contexts: set[str], inactive: list[Ruleset] = ()) -> list[Item]:
    branch = policy["branch"]
    want = policy["rules"]
    reply = fetch(f"rules/branches/{branch}")
    names = ["required checks", "pull request required", "deletion blocked", "force-push blocked"]
    if reply.code != 200 or not isinstance(reply.body, list):
        return [unreadable(f"{branch}: {n}", reply, "the ruleset endpoint should be public") for n in names]
    rules = reply.body
    types = {r.get("type") for r in rules}
    items: list[Item] = []
    have = rule_contexts(rules) | classic_contexts
    missing = [c for c in want.get("required_status_checks", []) if c not in have]
    items.append(
        Item(
            f"{branch}: required checks",
            Status.DRIFT if missing else Status.OK,
            f"not required: {', '.join(missing)} (required today: {', '.join(sorted(have)) or 'none'})"
            + "".join(explain(inactive, "required_status_checks", c) for c in missing[:1])
            if missing
            else f"required: {', '.join(sorted(have))}",
        )
    )
    for key, rule_type, label in (
        ("pull_request", "pull_request", "pull request required"),
        ("deletion", "deletion", "deletion blocked"),
        ("non_fast_forward", "non_fast_forward", "force-push blocked"),
    ):
        wanted = want.get(key)
        if not wanted:
            continue
        present = rule_type in types
        items.append(
            Item(f"{branch}: {label}", Status.OK if present else Status.DRIFT,
                 "rule present" if present else f"no `{rule_type}` rule on {branch}{explain(inactive, rule_type)}")
        )
    return items


def check_classic(policy: dict, fetch: Fetch) -> tuple[list[Item], set[str]]:
    """Classic branch protection: it can add required checks the rulesets do
    not show. Unreadable here means the required-checks verdict may be
    incomplete, so it is its own item, never folded into a pass."""
    branch = policy["branch"]
    reply = fetch(f"branches/{branch}/protection")
    name = f"{branch}: classic branch protection"
    if reply.code == 404 and isinstance(reply.body, dict) and reply.body.get("message") == NOT_PROTECTED:
        return [Item(name, Status.OK, "none (rulesets are the only protection)")], set()
    if reply.code == 200 and isinstance(reply.body, dict):
        checks = (reply.body.get("required_status_checks") or {})
        contexts = set(checks.get("contexts") or []) | {c["context"] for c in checks.get("checks") or []}
        return [Item(name, Status.OK, f"present; required checks: {', '.join(sorted(contexts)) or 'none'}")], contexts
    return [unreadable(name, reply, NEEDS_TOKEN)], set()


def check_actions(policy: dict, fetch: Fetch) -> list[Item]:
    want = policy.get("actions") or {}
    if not want:
        return []
    items: list[Item] = []
    reply = fetch("actions/permissions/workflow")
    keys = {"default_workflow_permissions", "can_approve_pull_request_reviews"} & want.keys()
    if reply.code == 200 and isinstance(reply.body, dict):
        for key in sorted(keys):
            got = reply.body.get(key)
            items.append(Item(f"actions: {key}", Status.OK if got == want[key] else Status.DRIFT,
                              f"is {got!r}" if got == want[key] else f"is {got!r}, policy {want[key]!r}"))
    else:
        items.extend(unreadable(f"actions: {key}", reply, NEEDS_TOKEN) for key in sorted(keys))
    if "allowed_actions" in want:
        reply = fetch("actions/permissions")
        if reply.code == 200 and isinstance(reply.body, dict):
            got = reply.body.get("allowed_actions")
            items.append(Item("actions: allowed_actions", Status.OK if got == want["allowed_actions"] else Status.DRIFT,
                              f"is {got!r}" if got == want["allowed_actions"] else f"is {got!r}, policy {want['allowed_actions']!r}"))
        else:
            items.append(unreadable("actions: allowed_actions", reply, NEEDS_TOKEN))
    return items


def rule_insights(fetch: Fetch, branch: str, evaluating: list[Ruleset], cap: int = 50) -> list[Item]:
    """What each evaluate-mode ruleset would have done to the last day's
    pushes to the branch, from the rule-suite records (needs a token: 401
    anonymously, reported as INFO, not as a failure)."""
    ids = {rs.id: rs for rs in evaluating if rs.enforcement == "evaluate"}
    if not ids:
        return []
    name = f"{branch}: evaluate-mode insights"
    listing = fetch(f"rulesets/rule-suites?ref=refs/heads/{branch}&time_period=day&per_page=100")
    if listing.code != 200 or not isinstance(listing.body, list):
        why = listing.error or f"HTTP {listing.code}"
        return [Item(name, Status.INFO, f"not readable with this token ({why}); {NEEDS_TOKEN}")]
    seen = listing.body[:cap]
    tally = {i: {"pass": 0, "fail": 0, "bypass": 0} for i in ids}
    unreadable_suites = 0
    for suite in seen:
        detail = fetch(f"rulesets/rule-suites/{suite['id']}")
        if detail.code != 200 or not isinstance(detail.body, dict):
            unreadable_suites += 1
            continue
        for ev in detail.body.get("rule_evaluations") or []:
            rid = (ev.get("rule_source") or {}).get("id")
            if rid in tally and ev.get("enforcement") == "evaluate":
                result = ev.get("result")
                if result in tally[rid]:
                    tally[rid][result] += 1
    parts = []
    for rid, counts in tally.items():
        total = sum(counts.values())
        parts.append(
            f"ruleset {rid} {ids[rid].name!r}: of {len(seen)} pushes to {branch} in the last day "
            f"(newest {len(seen)} of {len(listing.body)} listed), {total} carried its evaluation: "
            f"{counts['fail']} would be blocked, {counts['bypass']} bypassed, {counts['pass']} passed"
        )
    if unreadable_suites:
        parts.append(f"{unreadable_suites} suite(s) unreadable")
    return [Item(name, Status.INFO, "; ".join(parts))]


def check_deploy_keys(policy: dict, fetch: Fetch) -> list[Item]:
    """The write deploy keys must be exactly the declared titles: a deploy
    key with write access is a bypass actor for any ruleset that names the
    `DeployKey` type, so an extra one is an unreviewed way around the rules."""
    if "write_deploy_keys" not in policy:
        return []
    name = "deploy keys: write access"
    reply = fetch("keys")
    if reply.code != 200 or not isinstance(reply.body, list):
        return [unreadable(name, reply, NEEDS_TOKEN)]
    have = sorted(k.get("title", "") for k in reply.body if not k.get("read_only", True))
    want = sorted(policy["write_deploy_keys"])
    if have == want:
        return [Item(name, Status.OK, f"exactly: {', '.join(want) or 'none'}")]
    return [Item(name, Status.DRIFT, f"is [{', '.join(have)}], policy [{', '.join(want)}]")]


def check_all(policy: dict, fetch: Fetch) -> list[Item]:
    classic_items, classic_contexts = check_classic(policy, fetch)
    inactive = inactive_rulesets(fetch, policy["branch"])
    return (
        check_branch_rules(policy, fetch, classic_contexts, inactive)
        + classic_items
        + check_actions(policy, fetch)
        + check_deploy_keys(policy, fetch)
        + rule_insights(fetch, policy["branch"], inactive)
    )


def exit_code(items: list[Item]) -> int:
    if any(i.status is Status.DRIFT for i in items):
        return 1
    if any(i.status is Status.UNREADABLE for i in items):
        return 2
    return 0


def render_text(items: list[Item]) -> str:
    return "\n".join(f"{i.status.value:<10} {i.name}: {i.detail}" for i in items)


def render_markdown(repo: str, items: list[Item]) -> str:
    lines = [f"Repository policy check for `{repo}` (`.github/repo-policy.json`).", "", "| State | Item | Detail |", "| --- | --- | --- |"]
    lines += [f"| {i.status.value} | {i.name} | {i.detail} |" for i in items]
    if any(i.status is Status.UNREADABLE for i in items):
        lines += ["", f"UNREADABLE items are unknown, not passing: {NEEDS_TOKEN}."]
    return "\n".join(lines) + "\n"


def load_policy(path: Path) -> dict:
    try:
        policy = json.loads(path.read_text())
        policy["branch"], policy["rules"]
    except (OSError, ValueError, KeyError, TypeError) as e:
        die(f"unusable policy file {path}: {e}")
    return policy


def main(argv: list[str] | None = None, fetch: Fetch | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--policy", type=Path, default=DEFAULT_POLICY)
    parser.add_argument("--repo", default="")
    parser.add_argument("--markdown", type=Path, help="also write the report as a markdown table here")
    args = parser.parse_args(argv)
    policy = load_policy(args.policy)
    repo = args.repo or os.environ.get("GITHUB_REPOSITORY") or policy.get("repository", "")
    if not repo:
        die("no repository: pass --repo, set GITHUB_REPOSITORY, or declare `repository` in the policy")
    if fetch is None:
        api = os.environ.get("GITHUB_API_URL", "https://api.github.com").rstrip("/")
        fetch = http_fetch(repo, os.environ.get("GH_TOKEN", ""), api)
    items = check_all(policy, fetch)
    print(render_text(items))
    if args.markdown:
        args.markdown.write_text(render_markdown(repo, items))
    return exit_code(items)


if __name__ == "__main__":
    sys.exit(main())
