#!/usr/bin/env python3
"""A hung bolt concurrency case fails the leg by name instead of holding the
job to the action timeout (REL8-4542): nextest kills a case past its
deadline, and the leg's failure message says what a TIMEOUT means."""

import os
import re
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

import yaml
from script_loader import ROOT


def leg_script():
    doc = yaml.safe_load((ROOT / ".sonic/ci.yml").read_text())
    return "\n".join(doc["stages"]["bolt"]["commands"])


class ConcurrencyDeadline(unittest.TestCase):
    def run_leg(self, cargo_exit):
        with tempfile.TemporaryDirectory() as tmp:
            stub = Path(tmp) / "cargo"
            stub.write_text(f"#!/bin/sh\necho 'TIMEOUT [ 180.0s] relate-bolt::concurrency some_case'\nexit {cargo_exit}\n")
            stub.chmod(stub.stat().st_mode | stat.S_IXUSR)
            return subprocess.run(
                ["bash", "-c", leg_script()],
                env={**os.environ, "PATH": f"{tmp}:{os.environ['PATH']}", "leg": "concurrency"},
                capture_output=True,
                text=True,
            )

    def test_a_failed_leg_keeps_its_exit_status_and_says_what_a_timeout_means(self):
        done = self.run_leg(101)
        self.assertEqual(done.returncode, 101)
        self.assertIn("a hang to investigate in the named case", done.stderr)
        self.assertIn("never a limit to raise", done.stderr)
        self.assertIn("Escalate", done.stderr)

    def test_a_passing_leg_stays_quiet_and_green(self):
        done = self.run_leg(0)
        self.assertEqual(done.returncode, 0)
        self.assertNotIn("::error::", done.stderr)

    def test_nextest_kills_a_hung_concurrency_case(self):
        config = (ROOT / ".config/nextest.toml").read_text()
        block = re.search(
            r'filter = "package\(relate-bolt\) & binary\(concurrency\)"\s*\nslow-timeout = \{ period = "(\d+)s", terminate-after = (\d+) \}',
            config,
        )
        self.assertIsNotNone(block, "the concurrency binary has no terminate-after override")
        self.assertLessEqual(int(block.group(1)) * int(block.group(2)), 300)


if __name__ == "__main__":
    unittest.main()
