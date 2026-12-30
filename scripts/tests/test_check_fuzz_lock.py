"""scripts/check_fuzz_lock.py: the fuzz lock may differ from the workspace lock
only by the harness crates each fuzz crate adds; the real files pass today."""
import tempfile
import unittest
from pathlib import Path

from script_loader import ROOT, load

chk = load("check_fuzz_lock", ROOT / "scripts" / "check_fuzz_lock.py")


ALLOWED = chk.FUZZ_CRATES["relate/relate/fuzz"]


def lock(*pkgs):
    d = Path(tempfile.mkdtemp()) / "Cargo.lock"
    d.write_text("version = 4\n" + "".join(f'\n[[package]]\nname = "{n}"\nversion = "{v}"\n' for n, v in pkgs))
    return d


class Drift(unittest.TestCase):
    def test_a_subset_plus_the_allowed_crates_is_clean(self):
        ws = lock(("a", "1.0.0"), ("b", "2.0.0"))
        fz = lock(("a", "1.0.0"), ("libfuzzer-sys", "0.4.13"), ("arbitrary", "1.5.0"), ("relate-open-fuzz", "0.0.0"))
        self.assertEqual(chk.drift(ws, fz, ALLOWED), [])

    def test_a_different_version_of_a_shared_crate_is_drift(self):
        ws = lock(("arrow", "60.1.0"))
        fz = lock(("arrow", "60.2.0"))
        self.assertEqual(chk.drift(ws, fz, ALLOWED), [("arrow", "60.2.0")])

    def test_a_new_crate_beyond_the_allowed_crates_is_drift(self):
        self.assertEqual(chk.drift(lock(("a", "1.0.0")), lock(("a", "1.0.0"), ("extra", "1.0.0")), ALLOWED), [("extra", "1.0.0")])

    def test_the_surface_crate_is_not_allowed_into_the_engine_lock(self):
        ws = lock(("a", "1.0.0"))
        fz = lock(("a", "1.0.0"), ("relate-surface-fuzz", "0.0.0"))
        self.assertEqual(chk.drift(ws, fz, ALLOWED), [("relate-surface-fuzz", "0.0.0")])
        self.assertEqual(chk.drift(ws, fz, chk.FUZZ_CRATES["surfaces/relate-serve/fuzz"]), [])

    def test_every_committed_fuzz_lock_resolves_only_the_products_versions(self):
        self.assertEqual(chk.drift_all(), [], "run: python3 scripts/check_fuzz_lock.py --reseed")

    def test_every_fuzz_crate_row_names_a_crate_with_a_lock(self):
        for rel in chk.FUZZ_CRATES:
            self.assertTrue((chk.ROOT / rel / "Cargo.lock").is_file(), rel)


if __name__ == "__main__":
    unittest.main()
