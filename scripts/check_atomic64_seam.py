#!/usr/bin/env python3
"""Guard: engine code takes 64-bit atomics from the relate-core seam.

ESP-IDF and other 32-bit-atomics targets have no `std::sync::atomic::AtomicU64`
or `AtomicI64`: engine code (`relate/*`) imports them from
`relate_core::atomic64` (ADR-1026), which re-exports std's types where they
exist. A direct std import compiles on native and breaks the ESP-IDF build.
Clippy cannot enforce this (on native the seam is std's type and a re-export
resolves to its original path), so this scans the source text.

Refused, in any file under relate/*/ except the seam itself:
  * `std::sync::atomic::AtomicU64` / `AtomicI64` written in a path or a `use`;
  * the same names inside a braced `use std::sync::atomic::{ ... }`;
  * the `core::sync::atomic` spellings of both.

Usage: check_atomic64_seam.py [ROOT]   (ROOT defaults to the repo root)
Exit 0 clean, 1 with one line per finding on stderr.
"""
import os
import re
import sys
import remediation

SEAM = os.path.join("relate", "relate-core", "src", "atomic64.rs")
WIDE = r"Atomic(?:U|I)64"
PATH = re.compile(r"\b(?:std|core)::sync::atomic::" + WIDE + r"\b")
BRACED = re.compile(r"\b(?:std|core)::sync::atomic::\{([^}]*)\}", re.S)
WIDE_NAME = re.compile(r"\b" + WIDE + r"\b")


def strip_comments(text):
    """Blank `//` comments (keeping line numbers) so prose that names the
    forbidden path does not trip the scan; strings are left alone."""
    return re.sub(r"//[^\n]*", lambda m: " " * len(m.group(0)), text)


def findings(root):
    out = []
    engine = os.path.join(root, "relate")
    for base, _dirs, files in os.walk(engine):
        if os.sep + "target" + os.sep in base + os.sep:
            continue
        for name in files:
            if not name.endswith(".rs"):
                continue
            path = os.path.join(base, name)
            rel = os.path.relpath(path, root)
            if rel == SEAM:
                continue
            text = strip_comments(open(path, encoding="utf-8").read())
            hits = []
            for m in PATH.finditer(text):
                hits.append(m.start())
            for m in BRACED.finditer(text):
                if WIDE_NAME.search(m.group(1)):
                    hits.append(m.start())
            for pos in sorted(set(hits)):
                line = text.count("\n", 0, pos) + 1
                out.append(f"{rel}:{line}: 64-bit atomic taken from std; import it from relate_core::atomic64")
    return out


def main(argv):
    root = os.path.abspath(argv[1] if len(argv) > 1 else os.path.join(os.path.dirname(__file__), ".."))
    found = findings(root)
    for line in found:
        print(line, file=sys.stderr)
    if found:
        remediation.emit(
            "64-bit atomics come from the relate-core seam",
            "ADR-1026: ESP-IDF has no std 64-bit atomics; `relate_core::atomic64` is std's types on native and portable-atomic there.",
            "Replace `std::sync::atomic::{AtomicU64, AtomicI64}` with `relate_core::atomic64::{AtomicU64, AtomicI64}` (inside relate-core: `crate::atomic64`). Keep `Ordering` and the other atomics on std.",
            "A host-only crate that never builds for such a target lives outside `relate/*`; if engine code truly cannot use the seam, that is an ADR question for the human driver.",
        )
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
