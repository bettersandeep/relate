// The verdict logic of the wasm host-stack, dead-module and memory-flatness
// tests (ADR-0982, ADR-0990, ADR-1062), kept apart from the child processes that need a built bundle so
// a seeded fixture can prove each judge goes red (judges.test.mjs). Every
// failure ends with the remediation block: why it is a rule, how to fix, who
// decides (the shape of scripts/remediation.py, the shared helper).
import assert from "node:assert/strict";
import { isAccepted, refusedByBudget } from "./verdicts.mjs";

/** The block a failing wasm gate ends with. */
export function remediation(gate, rule, fix, escalate) {
  return [
    "",
    `---- ${gate} failed ----`,
    `Why it is a rule: ${rule}`,
    `How to fix: ${fix}`,
    `Escalate when: ${escalate}`,
    "All gates: docs/testing/verification-gates.md",
  ].join("\n");
}

export const FLAT_BLOCK = remediation(
  "wasm memory flatness",
  "ADR-1062: a wasm call gives back what it took; linear memory only grows, in whole pages, so growth across rounds of the same work after a warm-up is memory a call kept",
  "fix what the call retains (a handle `free` skips, a structure the call leaves behind); never widen the allowance (it is zero) or drop a case.",
  "a leak you cannot fix is escalated to the human driver.",
);

export const LATCH_BLOCK = remediation(
  "wasm dead-module latch",
  "ADR-0982: after a trap or panic the module is dead; every later call is refused as `engine poisoned`, never run on corrupt state",
  "Find the call path that ran after the trap and put it behind the liveness latch (the check at the module boundary); never loosen the refusal or its message to pass, and rebuild the bundle with the `trap-probe` feature before rerunning.",
  "a path that must keep working after a trap is a design change to ADR-0982: write the ADR and ask the human driver.",
);

export const HOST_STACK_BLOCK = remediation(
  "wasm host-stack budget",
  "ADR-0982 and ADR-0990: the joint host-stack budget refuses nesting that would overflow the host call stack; an overflow poisons the whole module",
  "Raise the construct's weight in the budget (a deeper compiled frame or a new wasm-opt needs a heavier weight) or fix the recursion; rebuild with scripts/build-wasm.sh (it runs wasm-opt) and rerun. Never raise the stack the test runs at or loosen the margin to pass.",
  "changing the calibration stack or the margin (HALF_STACK_KB, CLEAN_MARGIN_KB) is a budget decision: ask the human driver.",
);

/** The calls made after the module is dead, by slot: envelope calls answer a refusal envelope, throwing calls throw one. */
export const ENVELOPE_SLOTS = ["sameHandle", "otherHandle", "classify", "script"];
export const THROWING_SLOTS = ["begin", "reopen", "cloneBundleToMemory"];

export const POISONED = /^engine poisoned: .*reload the module and reopen the database/;

/** Every later call is refused as engine poisoned (`out`: the child's record). */
export function assertRefusals(out) {
  for (const key of ENVELOPE_SLOTS) {
    assert.match(out[key]?.value?.error ?? "", POISONED, `${key} was not refused as engine poisoned${LATCH_BLOCK}`);
    assert.equal(out[key].value.code, "ENGINE_POISONED", `${key} code${LATCH_BLOCK}`);
  }
  for (const key of THROWING_SLOTS) {
    assert.match(out[key]?.threw ?? "", POISONED, `${key} did not throw engine poisoned${LATCH_BLOCK}`);
    assert.equal(out[key].code, "ENGINE_POISONED", `${key} code${LATCH_BLOCK}`);
    assert.equal(out[key].trap, true, `${key}: isWasmTrap classifies the refusal${LATCH_BLOCK}`);
    assert.equal(out[key].clonedTrap, true, `${key}: ...and its structured clone${LATCH_BLOCK}`);
  }
}

/**
 * One construct's budget: its measured cap sits within one of the pinned
 * figure, it is clean at the cap, and refused one level past it and at the
 * parser's deepest nest. `clean(depth)` is the verdict at that depth.
 */
export function assertConstructBudget(name, { cap, pinned, clean, deepest }) {
  assert.ok(
    Math.abs(cap - pinned) <= 1,
    `${name}: cap ${cap}, inventory ${pinned}${HOST_STACK_BLOCK}`,
  );
  const atCap = clean(cap);
  assert.ok(isAccepted(atCap), `${name} at its cap ${cap}: ${atCap}${HOST_STACK_BLOCK}`);
  const pastCap = clean(cap + 1);
  assert.ok(refusedByBudget(pastCap), `${name} at ${cap + 1}: ${pastCap}${HOST_STACK_BLOCK}`);
  const atDeepest = clean(deepest);
  assert.ok(refusedByBudget(atDeepest), `${name} at ${deepest}: ${atDeepest}${HOST_STACK_BLOCK}`);
}

/** Linear-memory bytes gained between the first and the last round. */
export const growth = (readings) => readings[readings.length - 1] - readings[0];

/** One line per case whose linear memory moved: `measured` maps a case name to its per-round readings. */
export function flatnessFailures(measured) {
  return Object.entries(measured)
    .filter(([, readings]) => growth(readings) !== 0)
    .map(([name, readings]) => `${name}: linear memory grew ${growth(readings)} B, readings ${JSON.stringify(readings)}`);
}

/** Every case's linear memory is flat across its rounds, or the failing cases are named with the block. */
export function assertFlat(measured) {
  assert.deepEqual(flatnessFailures(measured), [], `${flatnessFailures(measured).join("\n")}${FLAT_BLOCK}`);
}
