"""ADR-1063 seeded tests for the stellar lane: class fails closed, scope is
computed from the diff, the verdict is the lane's table row, a posted
finding is never re-posted, and the round cap stops carried findings from
failing the check while a new important finding still can."""

import io
import os
import sys
import unittest
from contextlib import redirect_stderr

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from helpers import FACTS  # noqa: E402
import facts  # noqa: E402
import ledger as ledger_mod  # noqa: E402
import test_post as tp  # noqa: E402
import verdict_policy as policy  # noqa: E402

CHANGED = (5, 9)       # inside FACTS' hunk [3, 12]
OFF_DIFF = (50, 55)    # outside every hunk


def seeded_ledger(findings, rounds):
    """A ledger holding `findings` as filed in round 1, then rolled to
    `rounds` completed rounds (the next post is round rounds+1)."""
    led = ledger_mod.apply_update(
        FACTS, ledger_mod.empty_ledger(), tp.findings_doc(findings), [])
    led["rounds"] = rounds
    return led


class VerdictPolicyUnit(unittest.TestCase):
    def test_class_fails_closed(self):
        self.assertEqual(policy.finding_class({"severity": "medium"}), "important")
        self.assertEqual(policy.finding_class({"severity": "medium", "class": "x"}), "important")
        self.assertEqual(policy.finding_class({"severity": "medium", "class": 7}), "important")
        self.assertEqual(policy.finding_class({"severity": "medium", "class": "cleanup"}), "cleanup")

    def test_critical_high_blocker_cannot_be_downgraded(self):
        for sev in ("Critical", "High", "blocker"):
            self.assertEqual(
                policy.finding_class({"severity": sev, "class": "nit"}), "important")

    def test_round_cap_default_env_and_loud_error(self):
        self.assertEqual(policy.round_cap({}), 3)
        self.assertEqual(policy.round_cap({"REVIEW_ROUND_CAP": "5"}), 5)
        for bad in ("0", "-1", "three", "2.5", "\u00b2"):
            with self.subTest(bad=bad), self.assertRaises(SystemExit):
                policy.round_cap({"REVIEW_ROUND_CAP": bad})

    def test_a_finding_on_a_deleted_file_is_changed_not_pre_existing(self):
        doc = {"files": [{"path": "gone.rs", "status": "d", "hunks": []},
                         {"path": "kept.rs", "status": "m", "hunks": [[3, 4]]}]}
        hunks, removed = facts.hunks_by_path(doc), facts.removed_paths(doc)
        self.assertEqual(removed, frozenset({"gone.rs"}))
        self.assertEqual(hunks["gone.rs"], [])  # no fabricated head-side range
        self.assertEqual(policy.computed_scope("gone.rs", 40, 41, hunks, None, removed),
                         policy.SCOPE_CHANGED)
        self.assertEqual(policy.computed_scope("kept.rs", 40, 41, hunks, None, removed),
                         policy.SCOPE_PRE_EXISTING)
        self.assertTrue(policy.fails("Security review", {"severity": "Medium", "class": "nit"},
                                     policy.computed_scope("gone.rs", 40, 41, hunks, None, removed)))
        f = {"path": "gone.rs", "start_line": 40, "end_line": 41}
        self.assertTrue(tp.post.intersects_hunks(f, hunks, removed))
        # no head-side line exists, so there is no inline anchor: summary only
        self.assertIsNone(tp.post.anchor_line(f, hunks))

    def test_the_1k_crossing_finding_is_on_the_diff_for_every_reader(self):
        hunks = {"a.rs": [[3, 12]]}
        self.assertEqual(policy.computed_scope("a.rs", 50, 2000, hunks), policy.SCOPE_PRE_EXISTING)
        self.assertEqual(policy.computed_scope(
            "a.rs", 50, 2000, hunks, policy.ONE_K_CROSSING), policy.SCOPE_CHANGED)
        # the stellar anchoring reads the same definition
        f = {"path": "a.rs", "start_line": 50, "end_line": 2000,
             "checklist_id": policy.ONE_K_CROSSING}
        self.assertTrue(tp.post.intersects_hunks(f, hunks))

    def test_a_non_integer_start_line_is_a_findings_error(self):
        with self.assertRaises(SystemExit):
            tp.post.validate_findings(tp.findings_doc([dict(tp.mkfinding(1), start_line="5")]))

    def test_unknown_lane_is_loud(self):
        with self.assertRaises(SystemExit):
            policy.fails("Nope review", {"severity": "High"}, policy.SCOPE_CHANGED)


class StellarVerdict(tp.PostHarnessMixin, unittest.TestCase):
    def verdict(self, out):
        return out.split("--- verdict:", 1)[1].split("\n", 1)[0].strip()

    def test_a_blocker_on_a_changed_line_fails_even_when_the_model_says_pre_existing(self):
        f = dict(tp.mkfinding(1, severity="blocker", lines=CHANGED),
                 scope="pre-existing", **{"class": "cleanup"})
        err = io.StringIO()
        with redirect_stderr(err):
            out = self.run_post([f])
        self.assertEqual(self.verdict(out), "fail")
        self.assertIn("model scope 'pre-existing' ignored", err.getvalue())

    def test_a_blocker_off_the_diff_is_pre_existing_and_passes(self):
        out = self.run_post([tp.mkfinding(1, severity="blocker", lines=OFF_DIFF)])
        self.assertEqual(self.verdict(out), "pass")
        self.assertIn("- [Pre-existing] **[High]", out)

    def test_a_medium_never_fails_the_stellar_lane_and_is_tagged(self):
        important = dict(tp.mkfinding(1, lines=CHANGED), **{"class": "important"})
        cleanup = dict(tp.mkfinding(2, lines=CHANGED, checklist_id="std-6"),
                       **{"class": "cleanup"})
        out = self.run_post([important, cleanup])
        self.assertEqual(self.verdict(out), "pass")
        self.assertIn("- [Cleanup] **[Medium]", out)

    def test_a_nit_passes_and_is_tagged(self):
        out = self.run_post([tp.mkfinding(1, severity="nit", lines=CHANGED)])
        self.assertEqual(self.verdict(out), "pass")
        self.assertIn("[Nit] **[Low]", out)

    def test_a_blocker_with_no_class_fails_closed(self):
        out = self.run_post([tp.mkfinding(1, severity="blocker", lines=CHANGED)])
        self.assertEqual(self.verdict(out), "fail")


class NoRepost(unittest.TestCase):
    def test_a_finding_already_posted_is_carried_not_re_posted(self):
        led = seeded_ledger([tp.mkfinding(1, lines=CHANGED)], rounds=1)
        again = tp.findings_doc([tp.mkfinding(2, lines=(6, 8))])  # same file, same checklist id
        err = io.StringIO()
        with redirect_stderr(err):
            led2 = ledger_mod.apply_update(FACTS, led, again, [])
        self.assertEqual(sorted(led2["findings"]), ["F-1-1"])
        self.assertIn("repeats F-1-1", err.getvalue())

    def test_a_new_blocker_beside_an_open_same_class_medium_is_new_and_fails(self):
        led = seeded_ledger([tp.mkfinding(1, severity="medium", lines=CHANGED)], rounds=1)
        stronger = tp.mkfinding(2, severity="blocker", lines=CHANGED)
        led2 = ledger_mod.apply_update(FACTS, led, tp.findings_doc([stronger]), [])
        self.assertEqual(sorted(led2["findings"]), ["F-1-1", "F-2-1"])
        self.assertEqual(led2["findings"]["F-2-1"]["severity"], "blocker")

    def test_a_same_class_finding_on_other_lines_is_new(self):
        led = seeded_ledger([tp.mkfinding(1, lines=CHANGED)], rounds=1)
        elsewhere = tp.mkfinding(2, lines=(CHANGED[1] + 40, CHANGED[1] + 41))
        led2 = ledger_mod.apply_update(FACTS, led, tp.findings_doc([elsewhere]), [])
        self.assertIn("F-2-1", led2["findings"])

    def test_a_different_class_of_problem_or_file_is_new(self):
        led = seeded_ledger([tp.mkfinding(1, lines=CHANGED)], rounds=1)
        other_check = tp.mkfinding(2, lines=CHANGED, checklist_id="std-9")
        other_file = tp.mkfinding(3, lines=CHANGED, path="src/other.rs", unit=None)
        led2 = ledger_mod.apply_update(
            FACTS, led, tp.findings_doc([other_check, other_file]), [])
        self.assertEqual(sorted(led2["findings"]), ["F-1-1", "F-2-1", "F-2-2"])

    def test_a_resolved_finding_that_comes_back_is_new(self):
        led = seeded_ledger([tp.mkfinding(1, lines=CHANGED)], rounds=1)
        led["findings"]["F-1-1"]["status"] = "resolved"
        led["findings"]["F-1-1"]["round_closed"] = 1
        led2 = ledger_mod.apply_update(
            FACTS, led, tp.findings_doc([tp.mkfinding(2, lines=CHANGED)]), [])
        self.assertIn("F-2-1", led2["findings"])

    def test_two_findings_of_one_round_are_both_new(self):
        led = ledger_mod.apply_update(
            FACTS, ledger_mod.empty_ledger(),
            tp.findings_doc([tp.mkfinding(1, lines=CHANGED),
                             tp.mkfinding(2, lines=OFF_DIFF)]), [])
        self.assertEqual(sorted(led["findings"]), ["F-1-1", "F-1-2"])


class RoundCap(tp.PostHarnessMixin, unittest.TestCase):
    def verdict(self, out):
        return out.split("--- verdict:", 1)[1].split("\n", 1)[0].strip()

    def carried_blocker(self, rounds):
        return seeded_ledger([tp.mkfinding(1, severity="blocker", lines=CHANGED)], rounds)

    def test_before_the_cap_a_carried_blocker_still_fails(self):
        out = self.run_post([], ledger_doc=self.carried_blocker(rounds=2))  # round 3
        self.assertEqual(self.verdict(out), "fail")
        self.assertNotIn("Waived by the round cap", out)

    def test_round_four_passes_a_carried_blocker_and_lists_it_as_waived(self):
        out = self.run_post([], ledger_doc=self.carried_blocker(rounds=3))  # round 4
        self.assertEqual(self.verdict(out), "pass")
        waived = out.split("**Waived by the round cap (3 rounds)**")[1]
        self.assertIn("F-1-1", waived)

    def test_round_four_still_fails_on_a_new_important_finding(self):
        new = tp.mkfinding(2, severity="blocker", lines=CHANGED, checklist_id="std-9")
        out = self.run_post([new], ledger_doc=self.carried_blocker(rounds=3))
        self.assertEqual(self.verdict(out), "fail")
        self.assertIn("1 important issue(s) open", out)

    def test_round_four_does_not_fail_on_a_new_cleanup_medium_or_nit(self):
        cleanup = dict(tp.mkfinding(2, lines=CHANGED, checklist_id="std-9"),
                       **{"class": "cleanup"})
        nit = tp.mkfinding(3, severity="nit", lines=CHANGED, checklist_id="std-10")
        out = self.run_post([cleanup, nit], ledger_doc=self.carried_blocker(rounds=3))
        self.assertEqual(self.verdict(out), "pass")

    def test_a_timed_out_review_still_fails_after_the_cap(self):
        out = self.run_post([], ledger_doc=self.carried_blocker(rounds=3), timeout_partial=True)
        self.assertEqual(self.verdict(out), "fail")

    def test_the_cap_is_configurable(self):
        os.environ[policy.ROUND_CAP_ENV] = "1"
        try:
            out = self.run_post([], ledger_doc=self.carried_blocker(rounds=1))  # round 2 > 1
        finally:
            del os.environ[policy.ROUND_CAP_ENV]
        self.assertEqual(self.verdict(out), "pass")
        self.assertIn("Waived by the round cap (1 rounds)", out)


class ReplayPR2762(tp.PostHarnessMixin, unittest.TestCase):
    """Replay of the two structural findings that held the cadence-alert
    PR red (F-3-5 duplicated-derivation in a test, F-3-6 an inline
    conditional typed three times): both are Medium, branching/code-shape
    findings the merge bar defers. They sat open on changed lines, and
    under the old table failed every later round; the lane table passes
    them, with or without a class."""

    PATH = "scripts/tests/test_cadence_red_streak.py"

    def replay_facts(self):
        facts = dict(FACTS)
        facts["files"] = [dict(FACTS["files"][0], path=self.PATH, hunks=[[150, 300]])]
        facts["units"] = [dict(FACTS["units"][0], id=f"{self.PATH}::SparseJobs",
                               path=self.PATH, start=150, end=300)]
        facts["changed_units"] = [facts["units"][0]["id"]]
        return facts

    def entries(self, with_class):
        base = dict(area="branching", severity="medium", confidence="high", status="open",
                    path=self.PATH, unit=None, round_filed=3, quote="q", quote_hash="h",
                    unit_hash_at_filing="u", file_hash_at_filing="f", remedy="r")
        out = {
            "F-3-5": dict(base, id="F-3-5", checklist_id="std-3", lines=[242, 247],
                          summary="The expected value is re-derived from the same scan "
                                  "that drives the loop (total accumulator, second scan)"),
            "F-3-6": dict(base, id="F-3-6", checklist_id="q-missing-helper", lines=[194, 194],
                          summary="The new class re-types the same inline conditional "
                                  "three times; add one helper"),
        }
        if with_class:
            for e in out.values():
                e["class"] = "cleanup"
        return out

    def run_replay(self, with_class):
        import json
        import tempfile
        d = tempfile.mkdtemp()
        paths = self.write_fixtures(d, [])
        with open(paths["facts"], "w") as fh:
            json.dump(self.replay_facts(), fh)
        led = ledger_mod.empty_ledger()
        led["rounds"] = 3  # round 4: past the cap, and the findings are carried
        led["findings"] = self.entries(with_class)
        with open(paths["ledger"], "w") as fh:
            json.dump(led, fh)
        import io as _io
        from contextlib import redirect_stdout
        buf = _io.StringIO()
        with redirect_stdout(buf):
            tp.post.cmd_post(self.mkargs(d, paths))
        return buf.getvalue()

    def test_the_two_structural_mediums_do_not_fail_the_round(self):
        for with_class in (True, False):
            with self.subTest(with_class=with_class):
                out = self.run_replay(with_class)
                self.assertIn("--- verdict: pass", out)
                self.assertIn("F-3-5", out)
                self.assertIn("F-3-6", out)


if __name__ == "__main__":
    unittest.main()
