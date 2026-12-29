#!/usr/bin/env python3
"""The monthly bug-corpus lane (ADR-0995 decisions 3, 8, 9 and 10).

Runs inside a tree `cargo xtask corpus materialize` wrote (the corpus runtime
module and every switch bug, never pushed or merged). Three commands:

    corpus_monthly.py verify --tree DIR [--corpus DIR] [--verified FILE]
        `cargo xtask corpus verify ID` for every bug; exit 1 if one does not.
        --verified writes the ids that did verify, one per line: the gates
        command measures those and names the rest in its report.
    corpus_monthly.py gates --tree DIR --out DIR [--corpus DIR] [--verified FILE] [--seed N] [--only GATE,GATE]
        Pass 1 runs every gate once with every switch off and canaries on:
        reach, trigger and the baseline. Pass 2 reruns a gate with one bug on
        for each (bug, gate) pair that triggered (the whole gate). Writes results.jsonl, one
        row per bug and gate, and report.md.
    corpus_monthly.py gates --list
        The gate table.

A finding is data, never red: a bug no gate detects, a pair that was not
reached, a flaky flip are rows in the report. The lane is red only when it
broke: a gate red or timed out with every switch off (the baseline must be
green), a verify that failed, or no verified bug to measure. The lane never
blocks a merge (ADR-0995 decision 9). Environment: RELATE_CORPUS_BUG selects a
bug, RELATE_CORPUS_OUT receives its canaries (read by the materialized tree);
PROPTEST_RNG_SEED is pinned by --seed.
"""

from __future__ import annotations

import argparse
import dataclasses
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import time
import tomllib
from collections.abc import Callable
from pathlib import Path

GATE_TIMEOUT_S = 1800
VERIFY_BUDGET_S = 2400
# The manifest enums of testing/xtask/src/corpus/manifest.rs (`status` is free
# text there); a value outside them is a typo that would silently drop a bug
# from the measurement.
KINDS = ("switch", "static")
PREDICATE_KINDS = ("guard", "dual", "panic-precondition", "reach-only")
TRIAGE_CLEAN = "0 divergences not in the known list"
FAILED_TEST = re.compile(r"^test (\S+) \.\.\. FAILED$", re.M)

# Outcomes of one (bug, gate) pair.
NOT_REACHED, NOT_TRIGGERED, BASELINE_RED = "not-reached", "not-triggered", "baseline-red"
DETECTED, MISSED, FLAKY, TIMEOUT = "detected", "missed", "flaky", "timeout"


@dataclasses.dataclass(frozen=True)
class Ctx:
    """What a gate's command may name: the tree, the output directory, the CLI."""

    tree: Path
    out: Path
    cli: Path


@dataclasses.dataclass(frozen=True)
class Gate:
    """One gate of the table: the commands it runs in the tree, its budget, and
    how a run is judged (default: every command exits zero)."""

    name: str
    steps: Callable[[Ctx], list[list[str]]]
    budget_s: int = GATE_TIMEOUT_S
    env: tuple[tuple[str, str], ...] = ()
    fresh: Callable[[Ctx], list[Path]] = lambda ctx: []
    judge: Callable[[list[subprocess.CompletedProcess]], bool] | None = None
    names_failures: bool = True  # a cargo gate names the tests that failed


def cargo_test(*args: str) -> Callable[[Ctx], list[list[str]]]:
    return lambda ctx: [["cargo", "test", *args]]


def metamorphic(ctx: Ctx) -> list[list[str]]:
    script = "testing/expand-workload/skill/scripts/metamorphic_oracle.py"
    result = ctx.out / "metamorphic.jsonl"
    return [
        ["python3", script, "run", "--relate", str(ctx.cli), "--seed", "1", "2", "3", "7",
         "--count", "30", "--out", str(result)],
        ["python3", script, "triage", str(result), "--known",
         "testing/expand-workload/metamorphic/known-divergences.txt"],
    ]


def metamorphic_clean(done: list[subprocess.CompletedProcess]) -> bool:
    """The oracle's verdict is its triage line, not an exit code."""
    lines = done[-1].stdout.strip().splitlines() if done and done[-1].stdout else []
    return bool(lines) and lines[-1] == TRIAGE_CLEAN


def fraud(ctx: Ctx) -> list[list[str]]:
    return [["cargo", "run", "-q", "-p", "relate-datasets", "--bin", "fraud-loadtest", "--",
             "--uri", str(ctx.out / "fraud-store"), "--reset", "--scale", "0.02", "--ops", "100",
             "--warmup", "2", "--workers", "2", "--out", str(ctx.out / "fraud.json")]]


# The ten gates of the 12-22 pilot, ported from the hand scripts they replace:
# same commands, same scope, same budgets.
GATES: tuple[Gate, ...] = (
    Gate("constraint", cargo_test("-p", "relate", "--test", "constraint_validation"), 900),
    Gate("safe", cargo_test("-p", "relate", "--test", "integration", "--", "safe_mode", "labs680"), 900),
    Gate("privilege", cargo_test("-p", "relate", "--test", "integration", "--",
                                 "privilege_write_path_matrix"), 900),
    Gate("ident", cargo_test("-p", "relate", "--test", "integration", "--",
                             "identifier_round_trip"), 900),
    Gate("perturb", cargo_test("-p", "relate", "--test", "integration", "--",
                               "property_roundtrip_perturbation"), 900),
    Gate("wal", cargo_test("-p", "relate-storage", "--test", "wal_proptest", "--test",
                           "wal_state_machine_proptest", "--test", "recovery_proptest"), 1200),
    Gate("crash", cargo_test("-p", "relate-storage", "--test", "recovery_crash_exhaustive"), 1500),
    Gate("mm", metamorphic, 600, judge=metamorphic_clean, names_failures=False),
    Gate("ql", cargo_test("--profile", "corpus", "-p", "relate-query-latency", "--test",
                          "graph_benchmark_ldbc"), 1500, env=(("RELATE_QUERY_LATENCY", "1"),)),
    Gate("fraud", fraud, 900, fresh=lambda ctx: [ctx.out / "fraud-store"], names_failures=False),
)


@dataclasses.dataclass(frozen=True)
class Bug:
    id: str
    witness: tuple[str, ...]
    fix_tests: tuple[str, ...]
    reach_only: bool


@dataclasses.dataclass
class Run:
    result: str  # pass | fail | timeout
    seconds: int
    failing: tuple[str, ...] = ()


def load_bugs(corpus: Path) -> list[Bug]:
    """The verified switch bugs of the corpus, by id."""
    bugs = []
    for manifest in sorted((corpus / "bugs").glob("*/bug.toml")):
        doc = tomllib.loads(manifest.read_text())
        if doc.get("kind") not in KINDS:
            raise SystemExit(f"corpus_monthly: {manifest}: kind {doc.get('kind')!r} is not one of {KINDS}")
        if doc.get("status") == "verified" and doc["kind"] == "switch":
            missing = [k for k in ("witness", "fix_tests", "predicate_kind") if k not in doc]
            if missing:
                raise SystemExit(f"corpus_monthly: {manifest}: a verified bug needs {', '.join(missing)}")
            if doc["predicate_kind"] not in PREDICATE_KINDS:
                raise SystemExit(f"corpus_monthly: {manifest}: predicate_kind {doc['predicate_kind']!r} "
                                 f"is not one of {PREDICATE_KINDS}")
            bugs.append(Bug(doc["id"], tuple(doc["witness"]), tuple(doc["fix_tests"]),
                            doc["predicate_kind"] == "reach-only"))
    return bugs


def canary(directory: Path, bug: str) -> tuple[int, int]:
    """(reach lines, trigger lines) the materialized tree recorded for `bug`."""
    def lines(kind: str) -> int:
        path = directory / f"{bug}.{kind}"
        return len(path.read_text().splitlines()) if path.is_file() else 0
    return lines("reach"), lines("trigger")


def run_gate(gate: Gate, ctx: Ctx, env: dict[str, str]) -> Run:
    """Run every step of the gate under its budget, killing the whole process
    group at the deadline (a hung cargo child must not outlive its budget)."""
    for path in gate.fresh(ctx):
        shutil.rmtree(path, ignore_errors=True)
    started, deadline, done = time.monotonic(), time.monotonic() + gate.budget_s, []
    merged = {**os.environ, **dict(gate.env), **env}
    for argv in gate.steps(ctx):
        proc = subprocess.Popen(argv, cwd=ctx.tree, env=merged, text=True, start_new_session=True,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        try:
            out, _ = proc.communicate(timeout=max(1, deadline - time.monotonic()))
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.communicate()
            return Run("timeout", int(time.monotonic() - started))
        done.append(subprocess.CompletedProcess(argv, proc.returncode, out, ""))
    ok = gate.judge(done) if gate.judge else all(d.returncode == 0 for d in done)
    failing = tuple(FAILED_TEST.findall("\n".join(d.stdout for d in done))) if gate.names_failures else ()
    return Run("pass" if ok else "fail", int(time.monotonic() - started), failing)


def hindsight_free(gate: Gate, bug: Bug, failing: tuple[str, ...]) -> bool:
    """A detect that does not rest on the fix's own tests (ADR-0995 decision 7):
    some failing test is not one the fix added or the witness names. A gate
    that names no failing tests has none of the fix's tests to exclude."""
    if not gate.names_failures:
        return True
    own = {t.rsplit("::", 1)[-1] for t in (*bug.fix_tests, *bug.witness)}
    return any(t.rsplit("::", 1)[-1] not in own for t in failing)


def measure(gates: tuple[Gate, ...], bugs: list[Bug], ctx: Ctx) -> tuple[list[dict], list[str]]:
    """Both passes over `gates` and `bugs`: the result rows and the reasons the
    lane itself is red (an empty list is a clean lane, whatever the rows say)."""
    rows: list[dict] = []
    problems: list[str] = []
    if not bugs:
        problems.append("no verified switch bug in the corpus to measure")
    for gate in gates:
        out_dir = ctx.out / "canary" / gate.name
        shutil.rmtree(out_dir, ignore_errors=True)
        out_dir.mkdir(parents=True)
        base = run_gate(gate, ctx, {"RELATE_CORPUS_OUT": str(out_dir)})
        print(f"corpus_monthly: gate {gate.name} baseline {base.result} in {base.seconds}s, "
              f"{shutil.disk_usage(ctx.tree).free // 2**30} GiB free", flush=True)
        rows.append({"kind": "baseline", "gate": gate.name, "result": base.result, "seconds": base.seconds})
        if base.result != "pass":
            problems.append(f"gate {gate.name} is {base.result} with every switch off (the baseline must be green)")
        for bug in bugs:
            reach, trigger = canary(out_dir, bug.id)
            row = {"kind": "pair", "bug": bug.id, "gate": gate.name, "reached": reach > 0,
                   "triggered": None if bug.reach_only else trigger > 0, "detect": False,
                   "hindsight_free": False, "flaky": False, "seconds": 0, "failing": []}
            if base.result != "pass":
                row["outcome"] = BASELINE_RED
            elif reach == 0:
                row["outcome"] = NOT_REACHED
            elif row["triggered"] is False:
                row["outcome"] = NOT_TRIGGERED
            else:
                judge_pair(gate, bug, ctx, row, problems)
            rows.append(row)
    return rows, problems


def judge_pair(gate: Gate, bug: Bug, ctx: Ctx, row: dict, problems: list[str]) -> None:
    """Pass 2 for one pair: the gate with the bug on; a red is rerun once and a
    red that does not reproduce is flaky, never a detect."""
    env = {"RELATE_CORPUS_BUG": bug.id}
    first = run_gate(gate, ctx, env)
    row["seconds"] = first.seconds
    if first.result == "timeout":
        row["outcome"] = TIMEOUT
        problems.append(f"gate {gate.name} timed out with {bug.id} on")
    elif first.result == "pass":
        row["outcome"] = MISSED
    elif first.result == "fail":
        again = run_gate(gate, ctx, env)
        row["seconds"] += again.seconds
        row["failing"] = list(first.failing)
        if again.result == "timeout":
            row["outcome"] = TIMEOUT
            problems.append(f"gate {gate.name} timed out with {bug.id} on (the rerun)")
        elif again.result == "fail":
            row["outcome"], row["detect"] = DETECTED, True
            row["hindsight_free"] = hindsight_free(gate, bug, first.failing)
        elif again.result == "pass":
            row["outcome"], row["flaky"] = FLAKY, True
        else:
            raise SystemExit(f"corpus_monthly: gate {gate.name} returned unknown result {again.result!r}")
    else:
        raise SystemExit(f"corpus_monthly: gate {gate.name} returned unknown result {first.result!r}")


def report(rows: list[dict], gates: tuple[Gate, ...], bugs: list[Bug], problems: list[str]) -> str:
    """Per gate: reached, triggered, detected, hindsight-free detected, unique
    detects (bugs only this gate detects) and minutes per unique detect."""
    pairs = [r for r in rows if r["kind"] == "pair"]
    detectors: dict[str, set[str]] = {b.id: set() for b in bugs}
    for r in pairs:
        if r["hindsight_free"]:
            detectors[r["bug"]].add(r["gate"])
    lines = [f"# Bug corpus monthly lane: {len(bugs)} bugs, {len(gates)} gates", ""]
    lines += ["Lane status: " + ("RED: " + "; ".join(problems) if problems else "clean"), ""]
    lines += ["| gate | baseline | reached | triggered | detected | hindsight-free | unique | minutes | min/unique |",
              "| --- | --- | --- | --- | --- | --- | --- | --- | --- |"]
    for gate in gates:
        mine = [r for r in pairs if r["gate"] == gate.name]
        base = next(r for r in rows if r["kind"] == "baseline" and r["gate"] == gate.name)
        unique = sum(1 for b in detectors.values() if b == {gate.name})
        minutes = (base["seconds"] + sum(r["seconds"] for r in mine)) / 60
        lines.append(
            f"| {gate.name} | {base['result']} | {sum(r['reached'] for r in mine)} | "
            f"{sum(1 for r in mine if r['triggered'] is True)} | "
            f"{sum(r['detect'] for r in mine)} | {sum(r['hindsight_free'] for r in mine)} | {unique} | "
            f"{minutes:.1f} | {f'{minutes / unique:.1f}' if unique else '-'} |")
    undetected = sorted(b for b, g in detectors.items() if not g)
    lines += ["", f"Bugs no gate detects (hindsight-free): {len(undetected)} of {len(bugs)}"]
    lines += [", ".join(undetected) or "none", ""]
    flaky = [f"{r['bug']}/{r['gate']}" for r in pairs if r["flaky"]]
    lines += [f"Flaky flips (reported, never counted): {', '.join(flaky) or 'none'}", ""]
    return "\n".join(lines)


def xtask_verify(tree: Path, corpus: Path, bugs: list[Bug]) -> list[str]:
    """`cargo xtask corpus verify` for every bug; the ids that did not verify."""
    failed = []
    for bug in bugs:
        proc = subprocess.Popen(
            ["cargo", "run", "-q", "-p", "xtask", "--", "corpus", "verify", bug.id,
             "--corpus", str(corpus), "--tree", str(tree), "--budget", str(VERIFY_BUDGET_S)],
            text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, start_new_session=True)
        try:
            out, _ = proc.communicate(timeout=VERIFY_BUDGET_S + 300)
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)
            out, _ = proc.communicate()
            failed.append(bug.id)
            print(f"corpus_monthly: verify {bug.id} hung past its budget and was killed", file=sys.stderr)
            continue
        print(out, end="")
        if proc.returncode != 0:
            failed.append(bug.id)
    return failed


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--corpus", type=Path, default=Path("testing/bug-corpus"))
    v = sub.add_parser("verify", parents=[common])
    v.add_argument("--tree", type=Path, required=True)
    v.add_argument("--verified", type=Path, help="write the ids that verified, one per line")
    g = sub.add_parser("gates", parents=[common])
    g.add_argument("--tree", type=Path)
    g.add_argument("--out", type=Path)
    g.add_argument("--seed", type=int, default=0, help="pinned PROPTEST_RNG_SEED (the lane passes YYYYMM)")
    g.add_argument("--only", help="comma-separated gate names")
    g.add_argument("--verified", type=Path, help="measure only the ids this file lists (verify wrote it)")
    g.add_argument("--list", action="store_true", help="print the gate table")
    args = ap.parse_args(argv)
    if args.cmd == "verify":
        bugs = load_bugs(args.corpus)
        failed = xtask_verify(args.tree.resolve(), args.corpus.resolve(), bugs)
        if args.verified:
            args.verified.write_text("".join(f"{b.id}\n" for b in bugs if b.id not in failed))
        print(f"corpus_monthly: {len(bugs) - len(failed)} of {len(bugs)} bugs verified")
        if failed:
            print(f"corpus_monthly: not verified: {', '.join(failed)}", file=sys.stderr)
        return 1 if failed or not bugs else 0
    if args.list:
        for gate in GATES:
            print(f"{gate.name}\t{gate.budget_s}s")
        return 0
    if not args.tree or not args.out:
        ap.error("gates needs --tree and --out")
    names = set(args.only.split(",")) if args.only else {g.name for g in GATES}
    unknown = names - {g.name for g in GATES}
    if unknown:
        ap.error(f"unknown gate(s): {', '.join(sorted(unknown))}")
    gates = tuple(g for g in GATES if g.name in names)
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    tree = args.tree.resolve()
    os.environ["PROPTEST_RNG_SEED"] = str(args.seed)
    if any(g.name == "mm" for g in gates):  # the metamorphic oracle drives the CLI binary
        subprocess.run(["cargo", "build", "-q", "-p", "relate-cli"], cwd=tree, check=True)
    target = tree / os.environ.get("CARGO_TARGET_DIR", "target")  # cargo resolves it against its cwd, the tree
    ctx = Ctx(tree, out, target / "debug" / "relate")
    bugs = load_bugs(args.corpus)
    unmeasured: list[str] = []
    if args.verified:
        keep = set(args.verified.read_text().split())
        unmeasured = [b.id for b in bugs if b.id not in keep]
        bugs = [b for b in bugs if b.id in keep]
    rows, problems = measure(gates, bugs, ctx)
    if unmeasured:
        problems.append(
            f"not measured, they did not place or verify: {', '.join(unmeasured)} "
            "(the inject patch no longer applies to main or its witness no longer sees the bug: "
            "refresh the patch against main, ADR-0995 decision 2, then `cargo xtask corpus verify ID`)")
    (out / "results.jsonl").write_text("".join(json.dumps(r, sort_keys=True) + "\n" for r in rows))
    text = report(rows, gates, bugs, problems)
    (out / "report.md").write_text(text)
    print(text)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
