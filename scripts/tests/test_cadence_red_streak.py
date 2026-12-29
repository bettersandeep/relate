#!/usr/bin/env python3
"""Tests for scripts/cadence_red_streak.py: a scheduled job red for STREAK runs
gets one issue (filed, then commented on), a green run closes it, skipped and
cancelled runs carry no verdict, and the issue names the failing step and the
gate rows behind it."""

import io
import json
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path

from script_loader import ROOT, load

alert = load("cadence_red_streak", ROOT / "scripts" / "cadence_red_streak.py")

GATES = """| Gate | Status | Checks | Runs | CI time | Local | Fix | ADR |
| --- | --- | --- | --- | --- | --- | --- | --- |
| wasm host-stack budget | live | x | y | z | l | f | [0982](../adr/0982-x.md) |
| wasm dead-module latch | live | x | y | z | l | f | [0982](../adr/0982-x.md) |
| Other gate | live | x | y | z | l | f | none |
"""


def tree(scheduled: str = "cad.yml") -> Path:
    root = Path(tempfile.mkdtemp())
    (root / ".github/workflows").mkdir(parents=True)
    (root / ".github/workflows" / scheduled).write_text("on:\n  schedule:\n    - cron: '0 * * * *'\njobs: {}\n")
    (root / ".github/workflows/pr.yml").write_text("on:\n  pull_request:\njobs: {}\n")
    (root / "docs/testing").mkdir(parents=True)
    (root / "docs/testing/verification-gates.md").write_text(GATES)
    return root


class FakeGh:
    """`gh` over canned runs: `conclusions` is the job's runs, newest first."""

    def __init__(self, conclusions, open_issue=None, log=None, reported=None, extra_issues=()):
        self.log = log
        self.reported = reported  # newest run id the open issue already reports
        self.commenter = "github-actions"  # who wrote the comment that carries it
        self.extra_issues = list(extra_issues)
        self.calls = []
        self.conclusions = conclusions
        self.open_issue = open_issue
        self.writes = []

    def __call__(self, args):
        self.calls.append(args)
        if args[0] == "api" and args[-1].endswith("/logs"):
            if self.log is None:
                raise subprocess.CalledProcessError(1, args, stderr="gh: Not Found (HTTP 404)")
            return self.log
        if args[0] == "api" and "/workflows/" in args[1]:
            runs = [{"id": 100 - i, "created_at": "2026-12-28T00:30:00Z"} for i in range(len(self.conclusions))]
            return json.dumps({"workflow_runs": runs})
        if args[0] == "api" and "/jobs" in args[1]:
            run_id = int(args[1].split("/runs/")[1].split("/")[0])
            conclusion = self.conclusions[100 - run_id]
            steps = [
                {"name": "Browser smoke", "conclusion": "failure" if conclusion == "failure" else "success"},
                {"name": "WASM host-stack budget (ADR-0982)", "conclusion": "skipped" if conclusion == "failure" else "success"},
                {"name": "WASM dead-module latch (ADR-0982)", "conclusion": "skipped" if conclusion == "failure" else "success"},
            ]
            job = {"name": "WASM full", "id": 5000 + run_id, "conclusion": conclusion, "html_url": f"https://x/{run_id}", "steps": steps}
            return json.dumps({"jobs": [job]})
        if args[:2] == ["issue", "list"]:
            title = "Cadence red streak: cad.yml / WASM full"
            own = [{"number": self.open_issue, "title": title}] if self.open_issue else []
            return json.dumps(own + self.extra_issues)
        if args[:2] == ["issue", "view"]:
            marker = f"text\n<!-- cadence-red-streak newest-run={self.reported} -->" if self.reported else "text"
            comments = [{"author": {"login": self.commenter}, "body": marker}] if self.reported else []
            return json.dumps({"author": {"login": "app/github-actions"}, "body": "text", "comments": comments})
        self.writes.append(args)
        return ""


def run(conclusions, open_issue=None, log=None, **kw):
    gh = FakeGh(conclusions, open_issue, log, **kw)
    said = alert.alert(gh, "o/r", tree())
    return gh.writes, said


def hourly_tree() -> Path:
    root = tree()
    (root / ".github/workflows/ci.yml").write_text("on:\n  schedule:\n    - cron: '7 * * * *'\njobs: {}\n")
    return root


class FirstRedWorkflow(unittest.TestCase):
    """ADR-1029: the hourly ci.yml run on main alerts on its first red; the
    cadence workflows keep three."""

    def run_ci(self, conclusions, **kw):
        gh = FakeGh(conclusions)
        said = alert.alert(gh, "o/r", hourly_tree(), only="ci.yml", **kw)
        return gh.writes, said

    def test_one_red_files_for_the_hourly_main_run(self):
        writes, said = self.run_ci(["failure", "success"])
        self.assertEqual(sum(1 for w in writes if w[:2] == ["issue", "create"]), 1)
        self.assertIn("ci.yml", said[0])

    def test_one_red_does_not_file_for_a_cadence_workflow(self):
        gh = FakeGh(["failure", "success"])
        alert.alert(gh, "o/r", hourly_tree(), only="cad.yml")
        self.assertEqual([w for w in gh.writes if w[:2] == ["issue", "create"]], [])

    def test_only_judges_the_named_workflow(self):
        gh = FakeGh(["failure"] * 3)
        said = alert.alert(gh, "o/r", hourly_tree(), only="ci.yml")
        self.assertTrue(all("ci.yml" in line for line in said))

    def test_the_current_run_in_progress_is_read_first(self):
        class Gh(FakeGh):
            def __call__(self, args):
                if args[0] == "api" and args[1].endswith("/runs/555"):
                    return json.dumps({"id": 555, "created_at": "2026-12-28T00:40:00Z"})
                if args[0] == "api" and args[1].endswith("/runs/555/jobs?per_page=100"):
                    job = {"name": "CI gate", "id": 1, "conclusion": "failure", "html_url": "https://x/555", "steps": []}
                    return json.dumps({"jobs": [job]})
                return super().__call__(args)

        gh = Gh(["success"])
        said = alert.alert(gh, "o/r", hourly_tree(), only="ci.yml", current_run=555)
        self.assertTrue(any("CI gate" in line and "filed" in line for line in said), said)

    def test_a_skipped_hourly_run_ends_no_streak_and_files_nothing(self):
        writes, said = self.run_ci(["skipped", "success"])
        self.assertEqual([w for w in writes if w[:2] == ["issue", "create"]], [])


class SeededHistory(FakeGh):
    """`gh` over a seeded schedule: runs listed newest first, paged as the runs
    API pages them (`per_page`, `page`), each with its jobs. `jobs_of(index)`
    gives the job rows of the run `index` runs back (0 = newest)."""

    def __init__(self, runs, jobs_of):
        super().__init__([])
        self.runs = runs  # [(id, created_at)]
        self.jobs_of = jobs_of
        self.job_fetches = 0
        self.run_pages = []

    def __call__(self, args):
        if args[0] == "api" and "/workflows/" in args[1]:
            query = dict(kv.split("=") for kv in args[1].split("?")[1].split("&"))
            per, page = int(query["per_page"]), int(query.get("page", "1"))
            self.run_pages.append((per, page))
            window = self.runs[(page - 1) * per : page * per]
            return json.dumps({"workflow_runs": [{"id": i, "created_at": at} for i, at in window]})
        if args[0] == "api" and "/jobs" in args[1]:
            run_id = int(args[1].split("/runs/")[1].split("/")[0])
            index = [i for i, _ in self.runs].index(run_id)
            self.job_fetches += 1
            return json.dumps({"jobs": self.jobs_of(index)})
        return super().__call__(args)


def job(name, conclusion, run_id):
    steps = [{"name": "Measure", "conclusion": "failure" if conclusion == "failure" else "success"}]
    return {"name": name, "id": 9000 + run_id, "conclusion": conclusion, "html_url": f"https://x/{run_id}", "steps": steps}


def six_hourly(days, start="2026-12-28"):
    """Four runs a day, newest first: 00:30, 18:17, 12:17, 06:17 ... like the cadence workflow's crons."""
    from datetime import datetime, timedelta

    now = datetime.fromisoformat(f"{start}T00:30:00")
    return [(1000 - n, (now - timedelta(hours=6 * n)).strftime("%Y-%m-%dT%H:%M:%SZ")) for n in range(days * 4)]


class SparseJobs(unittest.TestCase):
    """A nightly or weekly job has one verdict per night or week, so the last
    few runs of the workflow cannot hold STREAK of them: the history is read per
    job, back until each job has its verdicts or the runs get too old."""

    def alert_for(self, runs, jobs_of):
        gh = SeededHistory(runs, jobs_of)
        return gh, alert.alert(gh, "o/r", tree())

    def test_a_nightly_job_red_three_nights_among_six_hourly_greens_files(self):
        runs = six_hourly(6)

        def jobs_of(index):
            night = index % 4 == 0  # the 00:30 run is the nightly one
            nightly = job("Nightly lane", "failure" if night and index <= 8 else ("success" if night else "skipped"), runs[index][0])
            return [nightly, job("Six-hourly lane", "success", runs[index][0])]

        gh, said = self.alert_for(runs, jobs_of)
        self.assertEqual([w[3] for w in gh.writes if w[:2] == ["issue", "create"]], ["Cadence red streak: cad.yml / Nightly lane"])
        self.assertTrue(any("Nightly lane: red 3 runs; filed" in line for line in said), said)

    def test_a_nightly_job_red_two_nights_files_nothing(self):
        runs = six_hourly(6)

        def jobs_of(index):
            night = index % 4 == 0
            return [job("Nightly lane", ("failure" if index <= 4 else "success") if night else "skipped", runs[index][0])]

        gh, _ = self.alert_for(runs, jobs_of)
        self.assertEqual([w for w in gh.writes if w[:2] == ["issue", "create"]], [])

    def test_a_monthly_job_files_on_its_first_red(self):
        runs = six_hourly(10)  # ten days of runs; the monthly lane ran once, 2 days ago (index 8)

        def jobs_of(index):
            monthly = job("Bug corpus monthly lane", "failure" if index == 8 else "skipped", runs[index][0])
            return [monthly, job("Six-hourly lane", "success", runs[index][0])]

        gh = SeededHistory(runs, jobs_of)
        said = alert.alert(gh, "o/r", tree("background-cadences.yml"))
        self.assertTrue(any("Bug corpus monthly lane: red 1 runs; filed" in line for line in said), said)

    def test_the_monthly_threshold_is_one_and_every_other_job_keeps_the_default(self):
        self.assertEqual(alert.threshold("background-cadences.yml", "Bug corpus monthly lane"), 1)
        self.assertEqual(alert.threshold("background-cadences.yml", "Mutation lane verdict"), alert.STREAK)
        self.assertEqual(alert.threshold("ci.yml", "anything"), 1)

    def test_a_weekly_job_red_three_weeks_files(self):
        runs = six_hourly(28)  # four weeks of runs; the weekly lane runs at index % 28 == 0

        def jobs_of(index):
            weekly = index % 28 == 0
            return [job("Weekly lane", ("failure" if index <= 56 else "success") if weekly else "skipped", runs[index][0])]

        gh, said = self.alert_for(runs, jobs_of)
        self.assertTrue(any("Weekly lane: red 3 runs; filed" in line for line in said), said)

    def test_a_job_whose_newest_verdict_is_green_stops_the_search_at_once(self):
        runs = six_hourly(20)
        gh, said = self.alert_for(runs, lambda index: [job("Six-hourly lane", "success", runs[index][0])])
        self.assertEqual(gh.job_fetches, 1)
        self.assertEqual(said, [])

    def test_the_search_stops_at_the_age_bound(self):
        runs = six_hourly(100)  # 25 days... and a job that never has a verdict
        gh, _ = self.alert_for(runs, lambda index: [job("Never lane", "skipped", runs[index][0])])
        self.assertLessEqual(gh.job_fetches, len(runs))
        self.assertLess(gh.job_fetches, 4 * alert.MAX_AGE_DAYS + 2)

    def test_a_job_with_no_verdict_costs_at_most_the_read_cap_and_says_so(self):
        """The alert job's API budget and its 10-minute timeout: 200 runs, a job that is always skipped."""
        runs = six_hourly(50)
        gh = SeededHistory(runs, lambda index: [job("Never lane", "skipped", runs[index][0])])
        err = io.StringIO()
        with redirect_stderr(err):
            _, blind = alert.history(gh, "o/r", "w.yml")
        self.assertEqual(gh.job_fetches, alert.MAX_RUNS)
        self.assertIn("::notice::", err.getvalue())
        self.assertIn("without settling 1 job(s)", err.getvalue())
        self.assertEqual(blind, [], "a job with no red verdict at all hides no streak")

    def daily(self, days):
        from datetime import datetime, timedelta

        now = datetime.fromisoformat("2026-12-28T00:30:00")
        return [(1000 - n, (now - timedelta(days=n)).strftime("%Y-%m-%dT%H:%M:%SZ")) for n in range(days)]

    def red_then_quiet(self, runs):
        """One red verdict in the newest run, then only skipped runs: a streak the window may cut off."""
        return SeededHistory(runs, lambda index: [job("Nightly lane", "failure" if index == 0 else "skipped", runs[index][0])])

    def test_the_age_bound_that_cuts_off_a_red_job_is_reported_not_silent(self):
        runs = self.daily(60)
        gh = self.red_then_quiet(runs)
        err = io.StringIO()
        with redirect_stderr(err):
            _, blind = alert.history(gh, "o/r", "w.yml")
        self.assertEqual(blind, ["Nightly lane"])
        self.assertIn("::error::", err.getvalue())
        self.assertIn(f"{alert.MAX_AGE_DAYS} days", err.getvalue())
        self.assertLessEqual(gh.job_fetches, alert.MAX_AGE_DAYS + 1)

    def test_the_read_cap_that_cuts_off_a_red_job_is_reported_the_same_way(self):
        runs = six_hourly(50)
        gh = self.red_then_quiet(runs)
        err = io.StringIO()
        with redirect_stderr(err):
            _, blind = alert.history(gh, "o/r", "w.yml")
        self.assertEqual(blind, ["Nightly lane"])
        self.assertIn(f"the newest {alert.MAX_RUNS} runs", err.getvalue())

    def test_the_shared_budget_bounds_the_whole_invocation_and_reports_the_cut(self):
        runs = six_hourly(10)
        budget = alert.Budget(left=5)
        err = io.StringIO()
        spent = []
        with redirect_stderr(err):
            for name in ("a.yml", "b.yml", "c.yml"):
                gh = self.red_then_quiet(runs)
                _, blind = alert.history(gh, "o/r", name, budget=budget)
                spent.append((gh.job_fetches, blind))
        self.assertEqual(sum(n for n, _ in spent), 5)
        self.assertEqual(spent[-1], (0, [alert.UNREAD]), "an exhausted budget reads nothing more, and says so")
        self.assertEqual(spent[0][1], ["Nightly lane"])
        self.assertIn("reads", err.getvalue())

    def test_a_workflow_reached_with_the_budget_already_spent_is_red_not_silent(self):
        """The budget ran out in the workflows before this one: it was never read, so it was never judged."""
        runs = six_hourly(10)
        gh = self.red_then_quiet(runs)
        err = io.StringIO()
        with redirect_stderr(err):
            found, blind = alert.history(gh, "o/r", "w.yml", budget=alert.Budget(left=0))
        self.assertEqual((gh.job_fetches, found, blind), (0, {}, [alert.UNREAD]))
        self.assertIn("::error::", err.getvalue())
        self.assertIn("w.yml was not judged", err.getvalue())
        with redirect_stderr(io.StringIO()):
            self.assertEqual(alert.history(SeededHistory([], lambda index: []), "o/r", "w.yml", budget=alert.Budget(left=0))[1], [],
                             "a workflow with no completed run has nothing to hide")

    def test_a_blind_alert_fails_after_filing_what_it_could_see(self):
        runs = self.daily(60)
        gh = self.red_then_quiet(runs)
        with redirect_stderr(io.StringIO()):
            with self.assertRaises(alert.Blind) as raised:
                alert.alert(gh, "o/r", ROOT, only="background-cadences.yml")
        self.assertEqual(raised.exception.jobs, ["background-cadences.yml / Nightly lane"])

    def test_a_quiet_lane_reads_one_job_listing_per_workflow(self):
        """12 hourly runs over every cadence workflow, all green: the planned reads are the workflows' count."""
        runs = six_hourly(3)
        total = 0
        for name in alert.scheduled_workflows(ROOT):
            gh = SeededHistory(runs, lambda index: [job("Lane", "success", runs[index][0])])
            _, blind = alert.history(gh, "o/r", name)
            self.assertEqual(blind, [])
            total += gh.job_fetches
        self.assertEqual(total, len(alert.scheduled_workflows(ROOT)))

    def test_the_runs_api_is_paged_not_cut_at_a_fixed_count(self):
        runs = six_hourly(40)  # 160 runs: more than one page
        gh, _ = self.alert_for(runs, lambda index: [job("Never lane", "skipped", runs[index][0])])
        self.assertTrue(any(page > 1 for _, page in gh.run_pages), gh.run_pages)

    def test_a_job_the_newest_run_no_longer_has_is_not_judged(self):
        runs = six_hourly(6)

        def jobs_of(index):
            old = job("Retired lane", "failure", runs[index][0])
            return [old] if index >= 1 else []  # the newest run has no such job

        gh, said = self.alert_for(runs, lambda index: jobs_of(index) + [job("Kept lane", "success", runs[index][0])])
        self.assertEqual([w for w in gh.writes if w[:2] == ["issue", "create"]], [])

    def test_the_first_red_workflow_still_files_on_one_red(self):
        runs = six_hourly(3)
        gh = SeededHistory(runs, lambda index: [job("CI gate", "failure" if index == 0 else "success", runs[index][0])])
        said = alert.alert(gh, "o/r", hourly_tree(), only="ci.yml")
        self.assertTrue(any("CI gate: red 1 runs; filed" in line for line in said), said)
        self.assertEqual(gh.job_fetches, 1)


class SharedBudgetFloor(unittest.TestCase):
    """A night shaped like 2026-12-29: two workflows (ci.yml, background-cadences.yml)
    each hold jobs that never settle and read their whole cap, then eleven quiet
    ones. The early readers may not take what the later workflows need."""

    GREEDY = ("a1.yml", "a2.yml")
    QUIET = 11

    def night(self):
        root = tree(self.GREEDY[0])
        for name in self.GREEDY[1:]:
            (root / ".github/workflows" / name).write_text("on:\n  schedule:\n    - cron: '0 * * * *'\njobs: {}\n")
        for n in range(self.QUIET):
            (root / ".github/workflows" / f"q{n:02}.yml").write_text("on:\n  schedule:\n    - cron: '0 * * * *'\njobs: {}\n")
        return root

    def gh(self):
        runs = six_hourly(30)

        class Night(SeededHistory):
            def __init__(self):
                super().__init__(runs, self.jobs)
                self.read = {}
                self.current = None

            def jobs(self, index):
                if self.current in SharedBudgetFloor.GREEDY:
                    return [job("Never lane", "skipped", runs[index][0])]
                return [job("Lane", "success", runs[index][0])]

            def __call__(self, args):
                if args[0] == "api" and "/workflows/" in args[1]:
                    self.current = args[1].split("/workflows/")[1].split("/")[0]
                if args[0] == "api" and "/jobs" in args[1]:
                    self.read[self.current] = self.read.get(self.current, 0) + 1
                return super().__call__(args)

        return Night()

    def test_a_night_that_would_starve_the_late_workflows_judges_every_one(self):
        gh = self.gh()
        err = io.StringIO()
        with redirect_stderr(err):
            alert.alert(gh, "o/r", self.night(), budget=alert.Budget(left=150))
        self.assertEqual(len(gh.read), len(self.GREEDY) + self.QUIET, "every scheduled workflow was read at least once")
        self.assertTrue(all(gh.read[f"q{n:02}.yml"] >= 1 for n in range(self.QUIET)))
        self.assertNotIn("was not judged", err.getvalue())
        self.assertLessEqual(sum(gh.read.values()), 150)

    def test_the_floor_costs_nothing_on_a_night_under_budget(self):
        gh = self.gh()
        with redirect_stderr(io.StringIO()):
            alert.alert(gh, "o/r", self.night())
        self.assertEqual((gh.read["a1.yml"], gh.read["a2.yml"]), (alert.MAX_RUNS, alert.MAX_RUNS))

    def test_a_budget_too_small_for_every_workflow_is_still_loud(self):
        gh = self.gh()
        err = io.StringIO()
        with redirect_stderr(err):
            with self.assertRaises(alert.Blind) as raised:
                alert.alert(gh, "o/r", self.night(), budget=alert.Budget(left=20))
        self.assertIn("a1.yml / " + alert.UNREAD, raised.exception.jobs)
        self.assertIn("was not judged", err.getvalue())

    def test_a_greedy_workflow_cut_by_the_floor_with_a_red_job_is_blind_not_silent(self):
        runs = six_hourly(30)
        gh = SeededHistory(runs, lambda index: [job("Nightly lane", "failure" if index == 0 else "skipped", runs[index][0])])
        err = io.StringIO()
        with redirect_stderr(err):
            _, blind = alert.history(gh, "o/r", "w.yml", budget=alert.Budget(left=alert.FLOOR_READS))
        self.assertEqual(blind, ["Nightly lane"])
        self.assertEqual(gh.job_fetches, alert.FLOOR_READS)
        self.assertIn("its share of the invocation's", err.getvalue())


class RedStreak(unittest.TestCase):
    def test_only_workflows_with_a_schedule_are_read(self):
        self.assertEqual(alert.scheduled_workflows(tree()), ["cad.yml"])

    def test_three_reds_file_one_issue_naming_the_step_and_the_gate_rows(self):
        writes, _ = run(["failure"] * 3 + ["success"])
        self.assertEqual(len(writes), 1)
        self.assertEqual(writes[0][:4], ["issue", "create", "--title", "Cadence red streak: cad.yml / WASM full"])
        text = writes[0][5]
        self.assertIn("failing step: `Browser smoke`", text)
        self.assertIn("`WASM host-stack budget (ADR-0982)`", text)
        self.assertIn("**wasm host-stack budget**", text)
        self.assertIn("**wasm dead-module latch**", text)
        self.assertNotIn("Other gate", text)

    def test_the_issue_quotes_the_first_error_lines_of_the_log(self):
        log = "\n".join(
            ["2026-12-20T01:00:00.1Z compiling x"]
            + [f"2026-12-20T01:00:0{i}.0Z error: could not determine which binary to run #{i}" for i in range(9)]
            + ["2026-12-20T01:00:30.0Z ##[error]Process completed with exit code 101."]
        )
        text = run(["failure"] * 3, log=log)[0][0][5]
        self.assertIn("error: could not determine which binary to run #0", text)
        self.assertIn("run #7", text)
        self.assertNotIn("run #8", text)  # bounded to EXCERPT_LINES
        self.assertNotIn("##[error]Process", text)
        self.assertNotIn("2026-12-20T", text)  # timestamps stripped
        self.assertNotIn("compiling x", text)

    def test_a_log_with_no_error_line_says_so(self):
        text = run(["failure"] * 3, log="2026-12-20T01:00:00Z all fine\n")[0][0][5]
        self.assertIn("the log has no ##[error]", text)

    def test_a_gone_log_is_said_not_left_blank(self):
        text = run(["failure"] * 3)[0][0][5]
        self.assertIn("the job log is not available: gh: Not Found (HTTP 404)", text)

    def test_a_fence_in_the_log_cannot_break_out_of_the_quote(self):
        fence = "\x60" * 3
        text = run(["failure"] * 3, log=f"error: {fence}evil{fence}\n")[0][0][5]
        self.assertEqual(text.count(fence), 2)

    def test_two_reds_file_nothing(self):
        self.assertEqual(run(["failure", "failure", "success"])[0], [])

    def test_a_green_in_the_middle_ends_the_streak(self):
        self.assertEqual(run(["failure", "failure", "success", "failure", "failure"])[0], [])

    def test_an_open_issue_gets_a_comment_not_a_second_issue(self):
        writes, _ = run(["failure"] * 4, open_issue=7)
        self.assertEqual([w[:3] for w in writes], [["issue", "comment", "7"]])

    def test_skipped_and_cancelled_runs_carry_no_verdict(self):
        writes, _ = run(["failure", "skipped", "failure", "cancelled", "failure"])
        self.assertEqual(len(writes), 1)
        writes, _ = run(["failure", "failure", "skipped", "success", "failure"])
        self.assertEqual(writes, [])

    def test_the_next_green_closes_the_open_issue(self):
        writes, said = run(["success", "failure", "failure", "failure"], open_issue=7)
        self.assertEqual([w[:3] for w in writes], [["issue", "close", "7"]])
        self.assertIn("closed #7", said[0])

    def test_green_with_no_open_issue_writes_nothing(self):
        self.assertEqual(run(["success"] * 3)[0], [])

    def test_a_red_job_with_an_issue_but_under_the_streak_stays_open(self):
        self.assertEqual(run(["failure", "success"], open_issue=7)[0], [])

    def test_an_unchanged_newest_run_posts_nothing_again(self):
        # the alert runs daily; a streak whose newest red run the issue already
        # reports is not repeated (run ids count down from 100: newest is 100)
        writes, said = run(["failure"] * 4, open_issue=7, reported=100)
        self.assertEqual(writes, [])
        self.assertIn("already reports run 100", said[0])

    def test_a_marker_from_anyone_but_the_automation_is_not_trusted(self):
        gh = FakeGh(["failure"] * 4, open_issue=7, reported=100)
        gh.commenter = "someone-else"
        alert.alert(gh, "o/r", tree())
        self.assertEqual([w[:3] for w in gh.writes], [["issue", "comment", "7"]])

    def test_an_issue_someone_else_filed_under_the_title_is_not_trusted_either(self):
        class Forged(FakeGh):
            def __call__(self, args):
                if args[:2] == ["issue", "view"]:
                    marker = "<!-- cadence-red-streak newest-run=100 -->"
                    return json.dumps({"author": {"login": "someone-else"}, "body": marker, "comments": []})
                return super().__call__(args)

        gh = Forged(["failure"] * 4, open_issue=7)
        alert.alert(gh, "o/r", tree())
        self.assertEqual([w[:3] for w in gh.writes], [["issue", "comment", "7"]])

    def test_an_unchanged_run_does_not_fetch_the_log(self):
        gh = FakeGh(["failure"] * 4, open_issue=7, reported=100)
        alert.alert(gh, "o/r", tree())
        self.assertFalse(any(c[-1].endswith("/logs") for c in gh.calls if c[0] == "api"))

    def test_a_new_red_run_posts_a_comment_with_its_marker(self):
        writes, _ = run(["failure"] * 4, open_issue=7, reported=99)
        self.assertEqual([w[:3] for w in writes], [["issue", "comment", "7"]])
        self.assertIn("<!-- cadence-red-streak newest-run=100 -->", writes[0][4])

    def test_the_log_is_fetched_allowing_escapes_and_stripped_of_them(self):
        log = (
            "2026-12-24T03:00:00.0000000Z \x1b[36;1mcargo deny check\x1b[0m\n"
            "2026-12-24T03:00:01.0000000Z \x1b[31;1merror[vulnerability]\x1b[0m: RUSTSEC-2026-0001 in foo\n"
            "2026-12-24T03:00:02.0000000Z \x1b]0;title\x07FAILED: advisories\n"
        )
        gh = FakeGh(["failure"] * 3, log=log)
        alert.alert(gh, "o/r", tree())
        fetch = next(c for c in gh.calls if c[-1].endswith("/logs"))
        self.assertIn("--allow-escape-sequences", fetch)
        text = next(w for w in gh.writes if w[:2] == ["issue", "create"])[5]
        self.assertIn("error[vulnerability]: RUSTSEC-2026-0001 in foo", text)
        self.assertIn("FAILED: advisories", text)
        self.assertNotIn("\x1b", text)

    def excerpt_of(self, fixture):
        log = (ROOT / "scripts/tests/fixtures/cadence-logs" / fixture).read_text()
        gh = FakeGh(["failure"] * 3, log=log)
        alert.alert(gh, "o/r", tree())
        return next(w for w in gh.writes if w[:2] == ["issue", "create"])[5]

    def test_a_windows_stack_overflow_log_names_the_overflow_and_the_status(self):
        # relate-bolt on windows-latest, 2026-12-25: bash reports the crash as exit 127
        text = self.excerpt_of("windows-stack-overflow.log")
        self.assertIn("has overflowed its stack", text)
        self.assertIn("STATUS_STACK_OVERFLOW", text)
        self.assertIn("Process completed with exit code 127", text)

    def test_a_windows_connection_reset_log_names_the_reset(self):
        # the same suite on 2026-12-24: a test panicked on an unwrapped reset
        text = self.excerpt_of("windows-connection-reset.log")
        self.assertIn("panicked at surfaces\\relate-bolt\\src\\websocket_tests.rs:37:38", text)
        self.assertIn("kind: ConnectionReset", text)

    def test_an_open_issue_of_a_workflow_with_no_schedule_any_more_is_closed_and_says_so(self):
        gone = {"number": 9, "title": "Cadence red streak: pr.yml / old job"}
        gh = FakeGh(["success"], extra_issues=[gone])
        said = alert.alert(gh, "o/r", tree())  # tree(): pr.yml has no schedule
        close = [w for w in gh.writes if w[:3] == ["issue", "close", "9"]]
        self.assertEqual(len(close), 1)
        self.assertIn("no longer declares a `schedule:`", close[0][4])
        self.assertTrue(any("closed #9" in line for line in said))
        # its old runs are never read as a streak
        self.assertFalse(any("/workflows/pr.yml/" in c[1] for c in gh.calls if c[0] == "api"))

    def test_an_issue_of_a_workflow_that_still_has_a_schedule_is_left_to_its_streak(self):
        keep = {"number": 8, "title": "Cadence red streak: cad.yml / other job"}
        gh = FakeGh(["failure", "success"], extra_issues=[keep])
        alert.alert(gh, "o/r", tree())
        self.assertEqual([w for w in gh.writes if w[:3] == ["issue", "close", "8"]], [])

    def test_the_streak_constant_is_three(self):
        self.assertEqual(alert.STREAK, 3)


if __name__ == "__main__":
    unittest.main()
