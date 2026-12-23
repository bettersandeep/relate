#!/usr/bin/env python3
"""The atomics seam guard (ADR-1026): engine code may not take 64-bit atomics
from std. Each case builds a tiny tree; the live tree must be clean."""

import tempfile
import unittest
from pathlib import Path

from script_loader import ROOT, load

guard = load("check_atomic64_seam", ROOT / "scripts" / "check_atomic64_seam.py")


def tree(files):
    d = tempfile.TemporaryDirectory()
    for rel, text in files.items():
        p = Path(d.name) / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)
    return d


class AtomicSeamGuard(unittest.TestCase):
    def found(self, files):
        with tree(files) as d:
            return guard.findings(d)

    def test_the_live_tree_is_clean(self):
        self.assertEqual(guard.findings(str(ROOT)), [])

    def test_a_direct_std_import_is_refused(self):
        hits = self.found({"relate/relate-ir/src/a.rs": "use std::sync::atomic::AtomicU64;\n"})
        self.assertEqual(len(hits), 1)
        self.assertIn("relate/relate-ir/src/a.rs:1", hits[0])

    def test_a_braced_import_naming_a_wide_atomic_is_refused(self):
        src = "use std::sync::atomic::{\n    AtomicBool,\n    AtomicI64,\n    Ordering,\n};\n"
        self.assertEqual(len(self.found({"relate/relate/src/b.rs": src})), 1)

    def test_a_qualified_use_and_the_core_spelling_are_refused(self):
        src = "fn f() { let _ = core::sync::atomic::AtomicU64::new(0); }\n"
        self.assertEqual(len(self.found({"relate/relate-core/src/c.rs": src})), 1)

    def test_narrow_atomics_and_the_seam_import_pass(self):
        src = "use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};\nuse relate_core::atomic64::AtomicU64;\n"
        self.assertEqual(self.found({"relate/relate-ir/src/d.rs": src}), [])

    def test_the_seam_file_itself_and_comments_are_exempt(self):
        seam = "pub use std::sync::atomic::{AtomicI64, AtomicU64};\n"
        prose = "// not std::sync::atomic::AtomicU64 here\nfn f() {}\n"
        files = {"relate/relate-core/src/atomic64.rs": seam, "relate/relate-ir/src/e.rs": prose}
        self.assertEqual(self.found(files), [])

    def test_host_crates_outside_the_engine_are_not_scanned(self):
        src = "use std::sync::atomic::AtomicU64;\n"
        self.assertEqual(self.found({"surfaces/relate-cli/src/f.rs": src}), [])


if __name__ == "__main__":
    unittest.main()
