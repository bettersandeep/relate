"""ADR-1063: an amended or squashed push is reviewed as a delta matched by
patch content, never as the whole pull request."""

import json
import os
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import facts as facts_mod  # noqa: E402
import briefs  # noqa: E402
import incremental  # noqa: E402

TOOL = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "incremental.py")


def git(repo, *args):
    return subprocess.run(
        ["git", "-C", repo, "-c", "user.name=t", "-c", "user.email=t@example.com", *args],
        check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE).stdout.decode().strip()


def lines(n, extra=()):
    return "".join(f"line {i}\n" for i in range(1, n + 1)) + "".join(f"{x}\n" for x in extra)


class ContentDelta(unittest.TestCase):
    def test_only_lines_the_old_patch_did_not_add_survive(self):
        old = ("diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1,1 +1,3 @@\n"
               " keep\n+alpha\n+beta\n")
        new = ("diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1,1 +1,4 @@\n"
               " keep\n+alpha\n+beta\n+gamma\n")
        delta = incremental.content_delta(old, new)
        _, ranges = facts_mod.parse_file_diff(delta)
        self.assertEqual(ranges, [[4, 4]])
        self.assertIn("+gamma", delta)
        self.assertNotIn("+alpha", delta)

    def test_a_file_unchanged_since_the_old_patch_yields_no_section(self):
        patch = ("diff --git a/f.rs b/f.rs\n--- a/f.rs\n+++ b/f.rs\n@@ -1,1 +1,2 @@\n x\n+y\n")
        self.assertEqual(incremental.content_delta(patch, patch), "")

    def test_a_new_file_is_wholly_new(self):
        new = ("diff --git a/n.rs b/n.rs\n--- /dev/null\n+++ b/n.rs\n@@ -0,0 +1,2 @@\n+a\n+b\n")
        delta = incremental.content_delta("", new)
        _, ranges = facts_mod.parse_file_diff(delta)
        self.assertEqual(ranges, [[1, 2]])

    def test_a_repeated_line_is_matched_once_per_old_occurrence(self):
        old = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -0,0 +1,1 @@\n+dup\n"
        new = "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -0,0 +1,2 @@\n+dup\n+dup\n"
        _, ranges = facts_mod.parse_file_diff(incremental.content_delta(old, new))
        self.assertEqual(ranges, [[2, 2]])


class AmendedPush(unittest.TestCase):
    """A real repository: main, a one-commit branch, then the amend every
    fix round makes (last_head is no longer an ancestor of head)."""

    def setUp(self):
        self.repo = tempfile.mkdtemp()
        git(self.repo, "init", "-q", "-b", "main")
        with open(os.path.join(self.repo, "f.rs"), "w") as fh:
            fh.write(lines(30))
        git(self.repo, "add", "f.rs")
        git(self.repo, "commit", "-q", "-m", "base")
        self.base = git(self.repo, "rev-parse", "HEAD")
        git(self.repo, "checkout", "-q", "-b", "pr")
        with open(os.path.join(self.repo, "f.rs"), "w") as fh:
            fh.write(lines(30, extra=["pr one", "pr two"]))
        git(self.repo, "commit", "-q", "-am", "pr")
        self.first = git(self.repo, "rev-parse", "HEAD")
        with open(os.path.join(self.repo, "f.rs"), "w") as fh:
            fh.write(lines(30, extra=["pr one", "pr two", "fix round"]))
        git(self.repo, "commit", "-q", "--amend", "-am", "pr amended")
        self.head = git(self.repo, "rev-parse", "HEAD")

    def run_tool(self, rounds):
        d = tempfile.mkdtemp()
        paths = {n: os.path.join(d, n) for n in ("facts.json", "ledger.json", "out.patch")}
        with open(paths["facts.json"], "w") as fh:
            json.dump({"base": self.base, "head": self.head,
                       "files": [{"path": "f.rs"}]}, fh)
        with open(paths["ledger.json"], "w") as fh:
            json.dump({"rounds": rounds, "last_head": self.first}, fh)
        out = subprocess.run(
            [sys.executable, TOOL, "--facts", paths["facts.json"], "--ledger",
             paths["ledger.json"], "--out", paths["out.patch"], "--repo", self.repo],
            check=True, stdout=subprocess.PIPE).stdout.decode()
        with open(paths["out.patch"]) as fh:
            return out, fh.read()

    def test_round_three_reviews_only_the_amended_in_lines(self):
        out, patch = self.run_tool(rounds=2)
        self.assertIn("reason=content-delta", out)
        self.assertIn("+fix round", patch)
        self.assertNotIn("+pr one", patch)
        _, ranges = facts_mod.parse_file_diff(patch)
        self.assertEqual(ranges, [[33, 33]])

    def test_before_round_three_the_merge_base_patch_is_unchanged(self):
        out, patch = self.run_tool(rounds=1)
        self.assertIn("reason=diverged-merge-base", out)
        self.assertIn("+pr one", patch)  # the old behaviour, untouched


class QuotedPaths(unittest.TestCase):
    def test_a_delta_header_round_trips_paths_git_would_quote(self):
        paths = ["src/x y.rs", "src/caf\u00e9.rs", 'src/q"uote.rs', "src/back\\slash.rs", "src/plain.rs"]
        for path in paths:
            self.assertEqual(briefs.unquote_diff_path(briefs.quote_diff_path(path)), path)
        quoted = "".join(
            f"diff --git {briefs.quote_diff_path('a/' + p)} {briefs.quote_diff_path('b/' + p)}\n"
            f"--- {briefs.quote_diff_path('a/' + p)}\n+++ {briefs.quote_diff_path('b/' + p)}\n"
            "@@ -0,0 +1,1 @@\n+x\n" for p in paths)
        delta = incremental.content_delta("", quoted)
        self.assertEqual([p for p, _ in briefs.diff_sections(delta)], paths)


if __name__ == "__main__":
    unittest.main()