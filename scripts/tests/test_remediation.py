#!/usr/bin/env python3
"""A failing gate says what to do: every gate that can fail a PR or main ends
its failure with the remediation block (rule, fix, escalation where one
exists). One behavioural run per helper, one source check per gate script."""
import os
import subprocess
import sys
import tempfile
import unittest

SCRIPTS = os.path.join(os.path.dirname(__file__), "..")
sys.path.insert(0, SCRIPTS)
import remediation  # noqa: E402

PY_GATES = {
    "check_c_abi.py": "api-break-approved",
    "api_gate.py": "api-break-approved",
    "check_shard_exemptions.py": "shard-exemption-approved",
    "release_dryrun_installer.py": "ADR-0967",
    "release_dryrun_packages.py": "ADR-0970",
    "check_adr_numbers.py": "adr_mint.py",
    "check_cache_save_main_only.py": "save-if",
    "check_atomic64_seam.py": "relate_core::atomic64",
    "zizmor_ratchet.py": "baseline",
    "golden_stores.py": "golden",
    "check-os-matrix.py": "Linux",
    "unchecked_invariants_compare.py": "expected-failures",
}
SH_GATES = {
    "check-api-stability.sh": "api-break-approved",
    "gitleaks-scan.sh": ".gitleaks.toml",
    "release_dryrun_sdist_install.sh": "ADR-0971",
}


def read(name):
    with open(os.path.join(SCRIPTS, name)) as f:
        return f.read()


class Block(unittest.TestCase):
    def test_block_names_rule_fix_and_escalation(self):
        text = remediation.block("g", "ADR-1: why", "do this", "ask a human")
        for part in ("g failed", "Why it is a rule: ADR-1: why", "How to fix: do this", "Escalate when: ask a human", "verification-gates.md"):
            self.assertIn(part, text)

    def test_block_without_escalation_says_so(self):
        self.assertIn("Escalation: none", remediation.block("g", "r", "f", None))


class Gates(unittest.TestCase):
    def test_every_python_gate_emits_the_block_with_its_fix_text(self):
        for name, needle in PY_GATES.items():
            source = read(name)
            self.assertIn("import remediation", source, name)
            self.assertIn("remediation.emit(", source, name)
            self.assertIn(needle, source, f"{name}: fix text lost `{needle}`")

    def test_every_shell_gate_prints_the_block(self):
        for name, needle in SH_GATES.items():
            source = read(name)
            self.assertIn("remediation.sh", source, name)
            self.assertIn('remediation "', source, name)
            self.assertIn(needle, source, name)

    def test_premerge_verdicts_carry_why_fix_escalation(self):
        source = read("premerge-check.sh")
        self.assertEqual(source.count("merged_tree_remediation\n"), 2)
        self.assertIn('remediation "premerge-check', source)
        self.assertIn("remediation.sh", source)
        self.assertIn("check_cache_save_main_only.py", source, "the merged tree runs the cache-save guard")

    def test_semver_escalation_names_the_label_and_who_applies_it(self):
        source = read("check-api-stability.sh")
        self.assertIn("api-break-approved", source)
        self.assertIn("not yours to apply", source)

    def test_shell_helper_prints_the_same_shape(self):
        out = subprocess.run(
            ["bash", "-c", f'. "{SCRIPTS}/remediation.sh"; remediation g r f e'],
            capture_output=True, text=True, check=True,
        ).stderr
        for part in ("g failed", "Why it is a rule: r", "How to fix: f", "Escalate when: e"):
            self.assertIn(part, out)

    def test_a_failing_cache_save_run_prints_the_block(self):
        with tempfile.TemporaryDirectory() as root:
            os.makedirs(os.path.join(root, ".github/workflows"))
            with open(os.path.join(root, ".github/workflows/w.yml"), "w") as f:
                f.write("on:\n  pull_request:\njobs:\n  j:\n    steps:\n      - uses: Swatinem/rust-cache@abc # v2\n")
            run = subprocess.run(
                [sys.executable, os.path.join(SCRIPTS, "check_cache_save_main_only.py"), root],
                capture_output=True, text=True,
            )
        self.assertEqual(run.returncode, 1)
        self.assertIn("How to fix:", run.stderr)
        self.assertIn("default branch", run.stderr)


if __name__ == "__main__":
    unittest.main()
