#!/usr/bin/env python3
"""The open-fuzz lane fuzzes the dependency build we ship (REL8 fuzz lane).

Each fuzz crate (relate/relate/fuzz, surfaces/relate-serve/fuzz) is its own
cargo workspace, so it has its own Cargo.lock. A lock generated from scratch resolves newest-compatible versions (arrow,
bytes, zstd, ...) the product does not run, and the lane would find, or miss,
defects in a build nobody ships. The fuzz lock must therefore be the
workspace Cargo.lock plus only the crates the fuzz crate itself adds.

  check_fuzz_lock.py            fail when a fuzz-lock (name, version) is not in
                                the workspace lock, apart from the crate's allowed
                                harness crates, for every fuzz crate below
  check_fuzz_lock.py --reseed   copy the workspace lock over each fuzz lock and
                                let cargo prune and add only what the crate needs
"""
import shutil
import subprocess
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORKSPACE_LOCK = ROOT / "Cargo.lock"
# One row per fuzz crate that must fuzz the product's dependency build: its
# directory and what it adds on top (the harness crates, the crate itself and
# the structured-input crate libfuzzer-sys pulls).
FUZZ_CRATES = {
    "relate/relate/fuzz": {"libfuzzer-sys", "arbitrary", "relate-open-fuzz"},
    # Depends on the open-path crate for the shared counting allocator.
    "surfaces/relate-serve/fuzz": {"libfuzzer-sys", "arbitrary", "relate-open-fuzz", "relate-surface-fuzz"},
}


def packages(lock: Path) -> set[tuple[str, str]]:
    with lock.open("rb") as f:
        return {(p["name"], p["version"]) for p in tomllib.load(f)["package"]}


def drift(workspace: Path, fuzz: Path, allowed: set[str]) -> list[tuple[str, str]]:
    """Packages of the `fuzz` lock the product's lock does not carry, minus the allowed harness crates."""
    return sorted(p for p in packages(fuzz) - packages(workspace) if p[0] not in allowed)


def drift_all() -> list[tuple[str, str]]:
    """The same check over every fuzz crate; each name is prefixed with its directory."""
    return sorted(
        (f"{rel}: {name}", version)
        for rel, allowed in FUZZ_CRATES.items()
        for name, version in drift(WORKSPACE_LOCK, ROOT / rel / "Cargo.lock", allowed)
    )


def reseed() -> int:
    for rel in FUZZ_CRATES:
        shutil.copyfile(WORKSPACE_LOCK, ROOT / rel / "Cargo.lock")
        # `cargo metadata` without --locked adds the missing crates and prunes
        # the rest, resolving nothing already locked to a different version.
        done = subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--manifest-path", str(ROOT / rel / "Cargo.toml")],
            capture_output=True, text=True,
        )
        if done.returncode:
            sys.stderr.write(done.stderr)
            return 1
    return 0


def main(argv: list[str]) -> int:
    if argv == ["--reseed"]:
        return reseed()
    if argv:
        sys.stderr.write(__doc__)
        return 2
    bad = drift_all()
    if not bad:
        print(f"check_fuzz_lock: {len(FUZZ_CRATES)} fuzz locks resolve only the product's versions (plus their harness crates)")
        return 0
    for name, version in bad:
        print(f"check_fuzz_lock: {name} {version} is in a fuzz lock but not in Cargo.lock")
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import remediation

    remediation.emit(
        "Fuzz lock drift",
        "the open-fuzz lane must fuzz the dependency build the product ships; a lock resolved on its own runs newer versions nobody ships",
        "run `python3 scripts/check_fuzz_lock.py --reseed` and commit every fuzz Cargo.lock it changes",
        "if the reseed adds crates beyond the allowed harness crates, the fuzz crate took a dependency the product lacks: escalate to the human driver (an ADR) before accepting it",
    )
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
