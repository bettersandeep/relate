#!/usr/bin/env python3
"""ADR-0995 seeded tests for the monthly lane's runner: stub gates over a
throwaway tree stand in for the real suites. A stub writes the canary files the
materialized tree would and goes red when the bug it names is on, so each rule
of the measurement is pinned without a build: reach before run, trigger before
pass 2, detect = red with the bug on and green in the baseline, a flip that
does not reproduce is flaky, a detect resting only on the fix's own tests is
not hindsight-free, a finding is data and only a broken lane is red."""

import os
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import corpus_monthly as cm  # noqa: E402

# A gate stub: reaches the bugs in REACH, triggers those in TRIGGER (both
# through RELATE_CORPUS_OUT, as the tree's canaries do), and goes red naming
# the failing test when RELATE_CORPUS_BUG is in RED. FLIP makes the rerun of a red
# not reproduce it; BASE_RED is red with every switch off.
STUB = r"""
import os, sys, pathlib
cfg = dict(a.split("=", 1) for a in sys.argv[1:])
out = os.environ.get("RELATE_CORPUS_OUT")
bug = os.environ.get("RELATE_CORPUS_BUG", "")
if out:
    for b in filter(None, cfg.get("reach", "").split(",")):
        pathlib.Path(out, b + ".reach").write_text("x\n")
    for b in filter(None, cfg.get("trigger", "").split(",")):
        pathlib.Path(out, b + ".trigger").write_text("x\n")
if cfg.get("base_red") and not bug:
    print("test base::fails ... FAILED"); sys.exit(1)
if bug and bug in cfg.get("red", "").split(","):
    mark = pathlib.Path(os.environ["STUB_STATE"], bug)
    if cfg.get("flip") and mark.exists():
        sys.exit(0)  # the rerun: the red did not reproduce
    mark.write_text("seen")
    print("test " + cfg.get("fails", "gate::catches") + " ... FAILED"); sys.exit(1)
"""


def gate(name, **cfg):
    args = [f"{k}={v}" for k, v in cfg.items()]
    return cm.Gate(name, lambda ctx: [[sys.executable, "-c", STUB, *args]], budget_s=20)


def bug(id, fix_tests=(), reach_only=False):
    return cm.Bug(id, (), tuple(fix_tests), reach_only)


class Lane(unittest.TestCase):
    def setUp(self):
        self.dir = Path(tempfile.mkdtemp())
        self.state = self.dir / "state"
        self.state.mkdir()
        os.environ["STUB_STATE"] = str(self.state)
        self.ctx = cm.Ctx(self.dir, self.dir / "out", self.dir / "relate")

    def measure(self, gates, bugs):
        return cm.measure(tuple(gates), bugs, self.ctx)

    def pair(self, rows, b, g):
        (found,) = [r for r in rows if r["kind"] == "pair" and r["bug"] == b and r["gate"] == g]
        return found

    def test_a_triggered_bug_the_gate_goes_red_on_is_a_detect(self):
        rows, problems = self.measure([gate("g", reach="B1", trigger="B1", red="B1")], [bug("B1")])
        r = self.pair(rows, "B1", "g")
        self.assertEqual((r["outcome"], r["detect"], r["hindsight_free"]), (cm.DETECTED, True, True))
        self.assertEqual(r["failing"], ["gate::catches"])
        self.assertEqual(problems, [])

    def test_a_pair_the_gate_never_reached_is_recorded_and_not_run(self):
        rows, _ = self.measure([gate("g", red="B1")], [bug("B1")])
        r = self.pair(rows, "B1", "g")
        self.assertEqual((r["outcome"], r["seconds"], r["detect"]), (cm.NOT_REACHED, 0, False))

    def test_reached_but_never_triggered_is_not_run_either(self):
        rows, _ = self.measure([gate("g", reach="B1", red="B1")], [bug("B1")])
        self.assertEqual(self.pair(rows, "B1", "g")["outcome"], cm.NOT_TRIGGERED)

    def test_a_reach_only_bug_runs_on_reach_alone_and_its_trigger_is_not_applicable(self):
        rows, _ = self.measure([gate("g", reach="B1", red="B1")], [bug("B1", reach_only=True)])
        r = self.pair(rows, "B1", "g")
        self.assertEqual((r["outcome"], r["triggered"]), (cm.DETECTED, None))

    def test_a_gate_that_stays_green_with_the_bug_on_is_a_miss_not_a_red_lane(self):
        rows, problems = self.measure([gate("g", reach="B1", trigger="B1")], [bug("B1")])
        self.assertEqual(self.pair(rows, "B1", "g")["outcome"], cm.MISSED)
        self.assertEqual(problems, [])

    def test_a_red_that_does_not_reproduce_is_flaky_and_never_a_detect(self):
        rows, _ = self.measure([gate("g", reach="B1", trigger="B1", red="B1", flip="1")], [bug("B1")])
        r = self.pair(rows, "B1", "g")
        self.assertEqual((r["outcome"], r["flaky"], r["detect"]), (cm.FLAKY, True, False))

    def test_a_detect_resting_only_on_the_fix_tests_is_not_hindsight_free(self):
        g = gate("g", reach="B1", trigger="B1", red="B1", fails="mod::the_fix_test")
        rows, _ = self.measure([g], [bug("B1", fix_tests=["the_fix_test"])])
        r = self.pair(rows, "B1", "g")
        self.assertEqual((r["detect"], r["hindsight_free"]), (True, False))

    def test_a_gate_red_with_every_switch_off_makes_the_lane_red_and_judges_nothing(self):
        rows, problems = self.measure([gate("g", reach="B1", trigger="B1", red="B1", base_red="1")], [bug("B1")])
        self.assertEqual(self.pair(rows, "B1", "g")["outcome"], cm.BASELINE_RED)
        self.assertTrue(any("with every switch off" in p for p in problems), problems)

    def test_a_gate_past_its_budget_with_a_bug_on_is_a_timeout_and_a_red_lane(self):
        slow = cm.Gate("h", lambda ctx: [[sys.executable, "-c",
                                          "import os,time,pathlib\n"
                                          "out=os.environ.get('RELATE_CORPUS_OUT')\n"
                                          "if out:\n"
                                          " pathlib.Path(out,'B1.reach').write_text('x')\n"
                                          " pathlib.Path(out,'B1.trigger').write_text('x')\n"
                                          "time.sleep(30 if os.environ.get('RELATE_CORPUS_BUG') else 0)"]],
                       budget_s=2)
        rows, problems = self.measure([slow], [bug("B1")])
        self.assertEqual(self.pair(rows, "B1", "h")["outcome"], cm.TIMEOUT)
        self.assertTrue(any("timed out" in p for p in problems), problems)

    def test_no_verified_bug_is_a_red_lane(self):
        _, problems = self.measure([gate("g")], [])
        self.assertTrue(any("no verified switch bug" in p for p in problems), problems)

    def test_the_report_counts_unique_detects_and_names_the_undetected(self):
        gates = [gate("a", reach="B1,B2", trigger="B1,B2", red="B1,B2"),
                 gate("b", reach="B2", trigger="B2", red="B2")]
        bugs = [bug("B1"), bug("B2"), bug("B3")]
        rows, problems = self.measure(gates, bugs)
        text = cm.report(rows, tuple(gates), bugs, problems)
        self.assertIn("Lane status: clean", text)
        self.assertIn("| a | pass | 2 | 2 | 2 | 2 | 1 |", text)  # B1 is a's alone
        self.assertIn("| b | pass | 1 | 1 | 1 | 1 | 0 |", text)
        self.assertIn("Bugs no gate detects (hindsight-free): 1 of 3\nB3", text)

    def test_the_gate_table_is_the_ten_pilot_gates(self):
        self.assertEqual([g.name for g in cm.GATES], [
            "constraint", "safe", "privilege", "ident", "perturb", "wal", "crash", "mm", "ql", "fraud"])
        ctx = cm.Ctx(Path("/t"), Path("/o"), Path("/t/target/debug/relate"))
        self.assertEqual(cm.GATES[0].steps(ctx), [["cargo", "test", "-p", "relate", "--test", "constraint_validation"]])

    def test_the_oracle_verdict_is_its_triage_line(self):
        import subprocess
        clean = subprocess.CompletedProcess([], 0, cm.TRIAGE_CLEAN + "\n", "")
        dirty = subprocess.CompletedProcess([], 0, "3 divergences not in the known list\n", "")
        self.assertTrue(cm.metamorphic_clean([clean]))
        self.assertFalse(cm.metamorphic_clean([dirty]))
        self.assertFalse(cm.metamorphic_clean([]))

    def test_the_corpus_loader_keeps_only_verified_switch_bugs(self):
        corpus = self.dir / "corpus"
        for id, status, kind in (("B1", "verified", "switch"), ("B2", "retired", "switch"),
                                 ("B3", "verified", "static")):
            d = corpus / "bugs" / id
            d.mkdir(parents=True)
            (d / "bug.toml").write_text(
                f'id = "{id}"\nstatus = "{status}"\nkind = "{kind}"\nwitness = []\nfix_tests = ["t"]\n'
                'predicate_kind = "reach-only"\n')
        (found,) = cm.load_bugs(corpus)
        self.assertEqual((found.id, found.fix_tests, found.reach_only), ("B1", ("t",), True))

    def test_verify_writes_the_ids_that_verified_and_gates_measure_only_those(self):
        corpus = self.dir / "corpus4"
        for id in ("B1", "B2"):
            d = corpus / "bugs" / id
            d.mkdir(parents=True)
            (d / "bug.toml").write_text(f'id = "{id}"\nstatus = "verified"\nkind = "switch"\n'
                                        'witness = []\nfix_tests = []\npredicate_kind = "guard"\n')
        listed = self.dir / "verified.txt"
        real = cm.xtask_verify
        try:
            cm.xtask_verify = lambda tree, corpus, bugs: ["B2"]
            self.assertEqual(cm.main(["verify", "--tree", str(self.dir), "--corpus", str(corpus),
                                      "--verified", str(listed)]), 1)
        finally:
            cm.xtask_verify = real
        self.assertEqual(listed.read_text(), "B1\n")
        real_measure, real_report = cm.measure, cm.report
        seen = []
        try:
            cm.measure = lambda gates, bugs, ctx: (seen.append([b.id for b in bugs]) or [], [])
            reported = []
            cm.report = lambda rows, gates, bugs, problems: reported.append(problems) or "report"
            self.assertEqual(cm.main(["gates", "--tree", str(self.dir), "--out", str(self.dir / "o2"), "--corpus",
                                      str(corpus), "--verified", str(listed), "--only", "constraint"]), 1)
        finally:
            cm.measure, cm.report = real_measure, real_report
        self.assertEqual(seen, [["B1"]])
        (problems,) = reported
        self.assertTrue(any("B2" in p and "refresh the patch against main" in p for p in problems), problems)  # B2 is named in the red lane's problems, not measured


    def test_a_misspelt_kind_or_predicate_kind_is_refused_not_dropped(self):
        for field, text in (("kind", 'kind = "Switch"\n'), ("predicate_kind", 'predicate_kind = "trigger"\n')):
            d = self.dir / f"corpus-{field}" / "bugs" / "B8"
            d.mkdir(parents=True)
            kind = "" if field == "kind" else 'kind = "switch"\n'
            pred = text if field == "predicate_kind" else 'predicate_kind = "guard"\n'
            (d / "bug.toml").write_text('id = "B8"\nstatus = "verified"\nwitness = []\nfix_tests = []\n'
                                        + (text if field == "kind" else kind) + pred)
            with self.assertRaises(SystemExit, msg=field):
                cm.load_bugs(self.dir / f"corpus-{field}")

    def test_a_rerun_that_times_out_is_a_timeout_and_a_red_lane_not_flaky(self):
        marker = self.state / "first"
        slow = cm.Gate("h", lambda ctx: [[sys.executable, "-c",
                                          "import os,time,pathlib,sys\n"
                                          "out=os.environ.get('RELATE_CORPUS_OUT')\n"
                                          "if out:\n"
                                          " pathlib.Path(out,'B1.reach').write_text('x')\n"
                                          " pathlib.Path(out,'B1.trigger').write_text('x')\n"
                                          "if os.environ.get('RELATE_CORPUS_BUG'):\n"
                                          f" m=pathlib.Path({str(marker)!r})\n"
                                          " if m.exists(): time.sleep(30)\n"
                                          " m.write_text('x'); sys.exit(1)"]], budget_s=2)
        rows, problems = self.measure([slow], [bug("B1")])
        self.assertEqual(self.pair(rows, "B1", "h")["outcome"], cm.TIMEOUT)
        self.assertTrue(any("the rerun" in p for p in problems), problems)

    def test_a_verified_bug_missing_a_key_is_refused_not_defaulted(self):
        d = self.dir / "corpus2" / "bugs" / "B9"
        d.mkdir(parents=True)
        (d / "bug.toml").write_text('id = "B9"\nstatus = "verified"\nkind = "switch"\nwitness = []\n')
        with self.assertRaises(SystemExit) as refused:
            cm.load_bugs(self.dir / "corpus2")
        self.assertIn("fix_tests, predicate_kind", str(refused.exception))

    def test_the_lane_can_fail_a_bug_that_does_not_verify_is_exit_one(self):
        corpus = self.dir / "corpus3"
        d = corpus / "bugs" / "B1"
        d.mkdir(parents=True)
        (d / "bug.toml").write_text('id = "B1"\nstatus = "verified"\nkind = "switch"\n'
                                    'witness = []\nfix_tests = []\npredicate_kind = "guard"\n')
        real = cm.xtask_verify
        try:
            cm.xtask_verify = lambda tree, corpus, bugs: ["B1"]  # the tree left B1 unplaced or unverified
            self.assertEqual(cm.main(["verify", "--tree", str(self.dir), "--corpus", str(corpus)]), 1)
            cm.xtask_verify = lambda tree, corpus, bugs: []
            self.assertEqual(cm.main(["verify", "--tree", str(self.dir), "--corpus", str(corpus)]), 0)
            self.assertEqual(cm.main(["verify", "--tree", str(self.dir), "--corpus", str(self.dir / "none")]), 1)
        finally:
            cm.xtask_verify = real


if __name__ == "__main__":
    unittest.main()
