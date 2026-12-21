#!/usr/bin/env python3
"""Tests for scripts/repo_policy.py: drift is reported, a setting the token
cannot read is UNREADABLE (never a pass), and drift outranks unreadable."""

import json
import tempfile
import unittest
from pathlib import Path

from script_loader import ROOT, load

rp = load("repo_policy", ROOT / "scripts" / "repo_policy.py")
POLICY = json.loads((ROOT / ".github" / "repo-policy.json").read_text())

GOOD_RULES = [
    {"type": "deletion"},
    {"type": "non_fast_forward"},
    {"type": "pull_request", "parameters": {}},
    {"type": "required_status_checks", "parameters": {"required_status_checks": [{"context": "CI gate"}]}},
]


def api(**routes):
    """A fetcher over fixed answers; an unlisted path is HTTP 401."""

    def fetch(path):
        return routes.get(path, rp.Reply(401, {"message": "Requires authentication"}))

    return fetch


def full(**over):
    routes = {
        "rules/branches/main": rp.Reply(200, GOOD_RULES),
        "branches/main/protection": rp.Reply(404, {"message": "Branch not protected"}),
        "actions/permissions/workflow": rp.Reply(200, {"default_workflow_permissions": "read", "can_approve_pull_request_reviews": False}),
        "actions/permissions": rp.Reply(200, {"allowed_actions": "all"}),
        "keys": rp.Reply(200, [{"title": "release-push", "read_only": False}, {"title": "ci-read", "read_only": True}]),
    }
    routes.update(over)
    return api(**routes)


def states(items):
    return {i.name: i.status for i in items}


class Policy(unittest.TestCase):
    def test_everything_matching_is_ok_and_exits_zero(self):
        items = rp.check_all(POLICY, full())
        self.assertTrue(all(i.status is rp.Status.OK for i in items), rp.render_text(items))
        self.assertEqual(rp.exit_code(items), 0)

    def test_missing_required_check_and_pr_rule_are_drift(self):
        rules = [{"type": "deletion"}, {"type": "non_fast_forward"}]
        items = rp.check_all(POLICY, full(**{"rules/branches/main": rp.Reply(200, rules)}))
        s = states(items)
        self.assertIs(s["main: required checks"], rp.Status.DRIFT)
        self.assertIs(s["main: pull request required"], rp.Status.DRIFT)
        self.assertEqual(rp.exit_code(items), 1)

    def test_a_missing_deletion_or_force_push_rule_is_drift(self):
        rules = [r for r in GOOD_RULES if r["type"] not in ("deletion", "non_fast_forward")]
        s = states(rp.check_all(POLICY, full(**{"rules/branches/main": rp.Reply(200, rules)})))
        self.assertIs(s["main: deletion blocked"], rp.Status.DRIFT)
        self.assertIs(s["main: force-push blocked"], rp.Status.DRIFT)

    def test_a_check_named_differently_is_not_the_required_one(self):
        rules = [dict(r) for r in GOOD_RULES]
        rules[3] = {"type": "required_status_checks", "parameters": {"required_status_checks": [{"context": "ci gate"}]}}
        s = states(rp.check_all(POLICY, full(**{"rules/branches/main": rp.Reply(200, rules)})))
        self.assertIs(s["main: required checks"], rp.Status.DRIFT)

    def test_classic_protection_can_supply_the_required_check(self):
        rules = [r for r in GOOD_RULES if r["type"] != "required_status_checks"]
        classic = rp.Reply(200, {"required_status_checks": {"contexts": ["CI gate"], "checks": []}})
        s = states(rp.check_all(POLICY, full(**{"rules/branches/main": rp.Reply(200, rules), "branches/main/protection": classic})))
        self.assertIs(s["main: required checks"], rp.Status.OK)

    def test_unreadable_settings_are_never_a_pass(self):
        items = rp.check_all(POLICY, api(**{"rules/branches/main": rp.Reply(200, GOOD_RULES)}))
        s = states(items)
        self.assertIs(s["main: classic branch protection"], rp.Status.UNREADABLE)
        self.assertIs(s["actions: default_workflow_permissions"], rp.Status.UNREADABLE)
        self.assertEqual(rp.exit_code(items), 2)

    def test_drift_outranks_unreadable(self):
        rules = [{"type": "deletion"}]
        items = rp.check_all(POLICY, api(**{"rules/branches/main": rp.Reply(200, rules)}))
        self.assertEqual(rp.exit_code(items), 1)

    def test_a_failed_call_is_unreadable_not_ok(self):
        down = rp.Reply(0, error="timed out")
        items = rp.check_all(POLICY, api(**{"rules/branches/main": down}))
        self.assertTrue(all(i.status is rp.Status.UNREADABLE for i in items if i.name.startswith("main: ") and "classic" not in i.name))
        self.assertEqual(rp.exit_code(items), 2)

    def test_a_404_that_is_not_the_not_protected_answer_is_unreadable(self):
        s = states(rp.check_all(POLICY, full(**{"branches/main/protection": rp.Reply(404, {"message": "Not Found"})})))
        self.assertIs(s["main: classic branch protection"], rp.Status.UNREADABLE)

    def test_workflow_token_permission_drift(self):
        wide = rp.Reply(200, {"default_workflow_permissions": "write", "can_approve_pull_request_reviews": False})
        s = states(rp.check_all(POLICY, full(**{"actions/permissions/workflow": wide})))
        self.assertIs(s["actions: default_workflow_permissions"], rp.Status.DRIFT)

    def test_optional_policy_keys_are_checked_only_when_declared(self):
        policy = json.loads(json.dumps(POLICY))
        policy["actions"].update({"can_approve_pull_request_reviews": False, "allowed_actions": "selected"})
        loose = rp.Reply(200, {"default_workflow_permissions": "read", "can_approve_pull_request_reviews": True})
        s = states(rp.check_all(policy, full(**{"actions/permissions/workflow": loose})))
        self.assertIs(s["actions: can_approve_pull_request_reviews"], rp.Status.DRIFT)
        self.assertIs(s["actions: allowed_actions"], rp.Status.DRIFT)
        self.assertNotIn("actions: can_approve_pull_request_reviews", states(rp.check_all(POLICY, full())))


EVAL_LIST = rp.Reply(200, [{"id": 7, "name": "main: CI gate required", "enforcement": "evaluate"}])
EVAL_DETAIL = rp.Reply(200, {
    "id": 7, "enforcement": "evaluate",
    "conditions": {"ref_name": {"include": ["~DEFAULT_BRANCH"], "exclude": []}},
    "rules": [{"type": "required_status_checks", "parameters": {"required_status_checks": [{"context": "CI gate"}]}}],
})
ACTIVE_ONLY = [{"type": "deletion"}, {"type": "non_fast_forward"}, {"type": "pull_request"}]


def suite(result):
    return rp.Reply(200, {"rule_evaluations": [{"rule_source": {"id": 7}, "enforcement": "evaluate", "result": result}]})


class Evaluate(unittest.TestCase):
    def routes(self, **extra):
        return full(**{"rules/branches/main": rp.Reply(200, ACTIVE_ONLY), "rulesets": EVAL_LIST, "rulesets/7": EVAL_DETAIL, **extra})

    def test_an_evaluate_ruleset_is_drift_that_says_so(self):
        items = rp.check_all(POLICY, self.routes())
        item = next(i for i in items if i.name == "main: required checks")
        self.assertIs(item.status, rp.Status.DRIFT)
        self.assertIn("declared active, live evaluate (ruleset 7", item.detail)
        self.assertEqual(rp.exit_code(items), 1)

    def test_a_ruleset_on_another_branch_is_not_an_explanation(self):
        other = rp.Reply(200, {**EVAL_DETAIL.body, "conditions": {"ref_name": {"include": ["refs/heads/dev"], "exclude": []}}})
        item = next(i for i in rp.check_all(POLICY, self.routes(**{"rulesets/7": other})) if i.name == "main: required checks")
        self.assertNotIn("evaluate", item.detail)

    def test_insights_count_what_would_have_been_blocked(self):
        listing = rp.Reply(200, [{"id": 1}, {"id": 2}, {"id": 3}, {"id": 4}])
        routes = self.routes(**{
            "rulesets/rule-suites?ref=refs/heads/main&time_period=day&per_page=100": listing,
            "rulesets/rule-suites/1": suite("fail"), "rulesets/rule-suites/2": suite("bypass"),
            "rulesets/rule-suites/3": suite("pass"),
            "rulesets/rule-suites/4": rp.Reply(200, {"rule_evaluations": []}),  # predates the ruleset
        })
        item = next(i for i in rp.check_all(POLICY, routes) if i.name == "main: evaluate-mode insights")
        self.assertIs(item.status, rp.Status.INFO)
        self.assertIn("3 carried its evaluation: 1 would be blocked, 1 bypassed, 1 passed", item.detail)

    def test_insights_unreadable_is_info_and_never_moves_the_exit_status(self):
        items = rp.check_all(POLICY, self.routes())
        item = next(i for i in items if i.name == "main: evaluate-mode insights")
        self.assertIs(item.status, rp.Status.INFO)
        self.assertIn("not readable with this token", item.detail)
        clean = rp.check_all(POLICY, full())
        self.assertNotIn("main: evaluate-mode insights", states(clean))
        self.assertEqual(rp.exit_code([rp.Item("x", rp.Status.INFO, "")]), 0)


class DeployKeys(unittest.TestCase):
    def item(self, keys):
        routes = full(**{"keys": keys})
        return next(i for i in rp.check_all(POLICY, routes) if i.name == "deploy keys: write access")

    def test_exactly_the_declared_write_key_is_ok_read_only_keys_do_not_count(self):
        self.assertIs(self.item(rp.Reply(200, [{"title": "release-push", "read_only": False}, {"title": "x", "read_only": True}])).status, rp.Status.OK)

    def test_an_extra_or_missing_write_key_is_drift(self):
        extra = rp.Reply(200, [{"title": "release-push", "read_only": False}, {"title": "other", "read_only": False}])
        self.assertIs(self.item(extra).status, rp.Status.DRIFT)
        self.assertIs(self.item(rp.Reply(200, [])).status, rp.Status.DRIFT)

    def test_unreadable_keys_are_never_a_pass(self):
        self.assertIs(self.item(rp.Reply(403, {"message": "Resource not accessible"})).status, rp.Status.UNREADABLE)

    def test_the_item_exists_only_when_declared(self):
        policy = {k: v for k, v in POLICY.items() if k != "write_deploy_keys"}
        self.assertNotIn("deploy keys: write access", states(rp.check_all(policy, full())))


class Main(unittest.TestCase):
    def test_main_writes_the_markdown_report_and_returns_the_code(self):
        with tempfile.TemporaryDirectory() as d:
            out = Path(d) / "report.md"
            rc = rp.main(["--repo", "o/r", "--markdown", str(out)], fetch=api(**{"rules/branches/main": rp.Reply(200, [])}))
            text = out.read_text()
        self.assertEqual(rc, 1)
        self.assertIn("| DRIFT | main: required checks |", text)
        self.assertIn("UNREADABLE items are unknown, not passing", text)

    def test_an_unusable_policy_file_exits_two(self):
        with tempfile.TemporaryDirectory() as d:
            bad = Path(d) / "p.json"
            bad.write_text("{not json")
            with self.assertRaises(SystemExit) as raised:
                rp.main(["--policy", str(bad), "--repo", "o/r"], fetch=api())
        self.assertEqual(raised.exception.code, 2)

    def test_the_committed_policy_names_the_required_gate(self):
        self.assertEqual(POLICY["rules"]["required_status_checks"], ["CI gate"])
        self.assertEqual(POLICY["actions"]["default_workflow_permissions"], "read")


if __name__ == "__main__":
    unittest.main()
