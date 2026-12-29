#!/usr/bin/env python3
"""ADR-1064 seeded tests: the miner's filters over planted commits in a
real throwaway repository. A planted fix with an added test is a candidate;
one with no production diff, one with no test, and one already in the
corpus are not."""

import os
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import corpus_candidates as cc  # noqa: E402

LIB = "relate/relate-executor/src/lib.rs"
TESTS = "relate/relate-executor/tests/hub.rs"

BASE_LIB = """pub fn window(n: usize) -> usize {
    n
}

#[cfg(test)]
mod tests {
    #[test]
    fn existing_window_test() {
        assert_eq!(super::window(1), 1);
    }
}
"""


def sh(repo, *args):
    return subprocess.run(
        ["git", "-C", repo, "-c", "user.name=t", "-c", "user.email=t@example.com", *args],
        check=True, stdout=subprocess.PIPE).stdout.decode().strip()


class Miner(unittest.TestCase):
    def setUp(self):
        self.repo = tempfile.mkdtemp()
        sh(self.repo, "init", "-q", "-b", "main")
        self.write(LIB, BASE_LIB)
        self.write(TESTS, "#[test]\nfn hub_reads() {\n    assert!(true);\n}\n")
        self.write("docs/a.md", "a\n")
        self.write("Cargo.lock", "# lock\n")
        self.commit("chore: base (#1)")
        self.base = sh(self.repo, "rev-parse", "HEAD")
        self.corpus = os.path.join(self.repo, "testing", "bug-corpus")
        os.makedirs(os.path.join(self.corpus, "bugs"))

    def write(self, path, text):
        full = os.path.join(self.repo, path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w") as fh:
            fh.write(text)

    def commit(self, subject, body=""):
        sh(self.repo, "add", "-A")
        sh(self.repo, "commit", "-q", "-m", subject + ("\n\n" + body if body else ""))
        return sh(self.repo, "rev-parse", "HEAD")

    def mined(self, labels_of=cc.no_labels):
        return cc.mine(self.repo, self.corpus, "HEAD", self.base, cc.DEFAULT_SINCE_DAYS, labels_of)

    def fix_with_test(self, subject="fix(executor): stop a cancelled hub read (#10)", body=""):
        self.write(LIB, BASE_LIB.replace("    n\n", "    n.min(1024)\n").replace(
            "    }\n}\n", "    }\n\n    #[test]\n    fn a_cancelled_read_stops() {\n"
            "        assert_eq!(super::window(5000), 1024);\n    }\n}\n"))
        return self.commit(subject, body)

    def test_a_fix_with_production_and_an_added_test_is_a_candidate(self):
        sha = self.fix_with_test(body="Closes REL8-1234.")
        (c,) = self.mined()
        self.assertEqual((c.pr, c.sha), (10, sha))
        self.assertEqual(c.tests, ("a_cancelled_read_stops",))
        self.assertEqual(c.production_files, (LIB,))
        self.assertEqual(c.components, ("relate-executor",))
        self.assertEqual(c.tickets, ("REL8-1234",))
        self.assertGreater(c.production_lines, 0)

    def test_a_fix_changing_an_existing_test_is_a_candidate(self):
        self.write(LIB, BASE_LIB.replace("    n\n", "    n + 0\n").replace(
            "window(1), 1", "window(1), 1 + 0"))
        self.commit("fix(executor): adjust (#11)")
        (c,) = self.mined()
        self.assertEqual(c.tests, ("existing_window_test",))

    def test_a_revert_is_mined(self):
        self.fix_with_test(subject='Revert "feat: window cap" (#12)')
        self.assertEqual([c.pr for c in self.mined()], [12])

    def test_no_production_diff_is_not_a_candidate(self):
        self.write(TESTS, "#[test]\nfn hub_reads() {\n    assert!(1 == 1);\n}\n")
        self.commit("fix(executor): test only (#20)")
        self.assertEqual(self.mined(), [])

    def test_a_unit_test_inside_a_source_file_is_not_a_production_change(self):
        self.write(LIB, BASE_LIB.replace("assert_eq!(super::window(1), 1);",
                                          "assert_eq!(super::window(2), 2);"))
        self.commit("fix(executor): only the inline test changed (#21)")
        self.assertEqual(self.mined(), [])

    def test_no_test_is_not_a_candidate(self):
        self.write(LIB, BASE_LIB.replace("    n\n", "    n.min(8)\n"))
        self.commit("fix(executor): production only (#22)")
        self.assertEqual(self.mined(), [])

    def test_docs_workflow_and_lockfile_only_are_not_candidates(self):
        self.write("docs/a.md", "b\n")
        self.write("Cargo.lock", "# lock2\n")
        self.write(".github/workflows/x.yml", "name: x\n")
        self.commit("fix(ci): docs and lock (#23)")
        self.assertEqual(self.mined(), [])

    def test_a_non_fix_subject_is_not_mined(self):
        self.fix_with_test(subject="feat(executor): cap the window (#24)")
        self.assertEqual(self.mined(), [])

    def test_a_fix_without_a_pull_request_number_is_not_listed(self):
        self.fix_with_test(subject="fix(executor): direct push")
        self.assertEqual(self.mined(), [])

    def test_a_fix_already_in_the_corpus_is_dropped(self):
        self.fix_with_test()
        os.makedirs(os.path.join(self.corpus, "bugs", "B1"), exist_ok=True)
        with open(os.path.join(self.corpus, "bugs", "B1", "bug.toml"), "w") as fh:
            fh.write('id = "B1"\nprs = [10]\nstatus = "verified"\n')
        self.assertEqual(self.mined(), [])

    def test_a_retired_fix_is_dropped(self):
        self.fix_with_test()
        os.makedirs(self.corpus, exist_ok=True)
        with open(os.path.join(self.corpus, "retired.toml"), "w") as fh:
            fh.write("prs = [10]\n")
        self.assertEqual(self.mined(), [])

    def test_a_correctness_label_raises_priority_and_sorts_first(self):
        self.fix_with_test(subject="fix(executor): older (#10)")
        self.write(LIB, BASE_LIB.replace("    n\n", "    n.min(64)\n").replace(
            "    }\n}\n", "    }\n\n    #[test]\n    fn second_test() {\n    }\n}\n"))
        self.commit("fix(executor): newer wrong result (#11)")
        cands = self.mined(labels_of=lambda pr: ["correctness"] if pr == 10 else [])
        self.assertEqual([(c.pr, c.priority) for c in cands], [(10, "high"), (11, "normal")])
        self.assertEqual(cands[1].class_guess, "WRONG-RESULT")

    def test_only_the_exact_correctness_label_raises_priority(self):
        self.fix_with_test()
        (c,) = self.mined(labels_of=lambda pr: ["not-correctness-related"])
        self.assertEqual(c.priority, "normal")

    def test_a_deleted_test_file_is_a_test_change_not_an_error(self):
        os.remove(os.path.join(self.repo, TESTS))
        self.write(LIB, BASE_LIB.replace("    n\n", "    n.min(3)\n"))
        self.commit("fix(executor): drop a test file (#30)")
        self.assertEqual(self.mined(), [])  # no test function survives to witness the fix

    def test_content_that_looks_like_a_diff_header_still_counts(self):
        self.write(LIB, BASE_LIB.replace("    n\n", "    n.min(2)\n    // ++ marker\n"))
        self.commit("fix(executor): a ++ line (#31)")
        self.assertEqual(self.mined(), [])  # production only, no test: dropped for that reason
        lines = cc.changed_lines("--- a/f\n+++ b/f\n@@ -1,0 +1,2 @@\n+x\n+++ y\n")
        self.assertEqual(lines, [(1, 1), (2, 1)])

    def test_a_commit_message_with_a_field_separator_does_not_split_a_record(self):
        self.fix_with_test(subject="fix(executor): clamp (#32)", body="body with \x1f and \x1e inside")
        self.assertEqual([c.pr for c in self.mined()], [32])

    def test_a_manifest_without_prs_or_a_bug_dir_without_a_manifest_is_an_error(self):
        self.write("testing/bug-corpus/bugs/B9/bug.toml", 'id = "B9"\n')
        with self.assertRaises(cc.MinerError):
            cc.corpus_prs(self.corpus)
        os.remove(os.path.join(self.corpus, "bugs", "B9", "bug.toml"))
        with self.assertRaises(cc.MinerError):
            cc.corpus_prs(self.corpus)

    def test_a_missing_corpus_bugs_directory_is_an_error_not_an_empty_corpus(self):
        import shutil
        shutil.rmtree(os.path.join(self.corpus, "bugs"), ignore_errors=True)
        self.fix_with_test()
        with self.assertRaises(cc.MinerError):
            self.mined()

    def test_the_window_starts_after_the_last_mined_commit(self):
        first = self.fix_with_test(subject="fix(executor): first (#10)")
        self.write(LIB, BASE_LIB.replace("    n\n", "    n.min(7)\n").replace(
            "    }\n}\n", "    }\n\n    #[test]\n    fn later_test() {\n    }\n}\n"))
        self.commit("fix(executor): second (#11)")
        got = cc.mine(self.repo, self.corpus, "HEAD", first, cc.DEFAULT_SINCE_DAYS, cc.no_labels)
        self.assertEqual([c.pr for c in got], [11])

    def test_the_list_replaces_and_carries_the_marker(self):
        self.fix_with_test()
        head = sh(self.repo, "rev-parse", "HEAD")
        body = cc.render(self.mined(), head)
        self.assertEqual(cc.last_mined(body), head)
        self.assertIn("| #10 ", body)
        empty = cc.render([], head)
        self.assertIn("No candidates in this window.", empty)
        self.assertEqual(cc.last_mined(empty), head)

    def test_an_unreachable_last_mined_commit_falls_back_to_the_default_window(self):
        self.assertIsNone(cc.reachable(self.repo, "f" * 40))
        self.assertEqual(cc.reachable(self.repo, self.base), self.base)

    def test_the_list_command_prints_the_body(self):
        self.fix_with_test()
        out = subprocess.run(
            [sys.executable, cc.__file__, "list", "--repo", self.repo, "--since", self.base,
             "--corpus", self.corpus], check=True, stdout=subprocess.PIPE).stdout.decode()
        self.assertIn("| #10 ", out)


if __name__ == "__main__":
    unittest.main()
