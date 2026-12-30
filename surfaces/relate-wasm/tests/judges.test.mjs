// The seeded proofs of the wasm host-stack, dead-module and memory-flatness judges
// (judges.mjs): a fixture that breaks each rule must make its judge fail, with
// the remediation block in the message, and a clean fixture must pass. Needs
// no bundle (the judges are pure):
//   node --test surfaces/relate-wasm/tests/judges.test.mjs
import assert from "node:assert/strict";
import { test } from "node:test";
import { ENVELOPE_SLOTS, THROWING_SLOTS, assertConstructBudget, assertFlat, assertRefusals } from "./judges.mjs";

const POISONED_TEXT = "engine poisoned: the module trapped; reload the module and reopen the database";
const refusedEnvelope = { value: { error: POISONED_TEXT, code: "ENGINE_POISONED" } };
const refusedThrow = { threw: POISONED_TEXT, code: "ENGINE_POISONED", trap: true, clonedTrap: true };

/** The child's record of a module whose latch holds: every later call is refused. */
const deadModule = () => ({
  ...Object.fromEntries(ENVELOPE_SLOTS.map((k) => [k, refusedEnvelope])),
  ...Object.fromEntries(THROWING_SLOTS.map((k) => [k, refusedThrow])),
});

const blockParts = ["Why it is a rule:", "How to fix:", "Escalate when:", "All gates:"];
const carriesBlock = (err) => blockParts.every((part) => String(err.message).includes(part));

test("a dead module whose every call is refused passes the latch judge", () => {
  assertRefusals(deadModule());
});

test("a fixture with a live export (an envelope call that still answers) fails the latch judge with the block", () => {
  for (const slot of ENVELOPE_SLOTS) {
    const out = deadModule();
    out[slot] = { value: { error: null, code: null } };
    assert.throws(() => assertRefusals(out), carriesBlock, slot);
  }
});

test("a fixture whose reopen succeeds after the trap fails the latch judge with the block", () => {
  for (const slot of THROWING_SLOTS) {
    const out = deadModule();
    out[slot] = { value: {} };
    assert.throws(() => assertRefusals(out), carriesBlock, slot);
  }
});

const verdicts = (map) => (depth) => map(depth);

test("a construct clean at its cap and refused past it passes the budget judge", () => {
  assertConstructBudget("c", { cap: 10, pinned: 10, deepest: 100, clean: verdicts((d) => (d <= 10 ? "ran" : "budget")) });
});

test("a fixture that overflows at its cap fails the budget judge with the block", () => {
  const overflow = verdicts((d) => (d <= 10 ? "THROW RangeError: Maximum call stack size exceeded" : "budget"));
  assert.throws(() => assertConstructBudget("c", { cap: 10, pinned: 10, deepest: 100, clean: overflow }), carriesBlock);
});

test("a fixture the budget never refuses fails the budget judge with the block", () => {
  assert.throws(
    () => assertConstructBudget("c", { cap: 10, pinned: 10, deepest: 100, clean: verdicts(() => "ran") }),
    carriesBlock,
  );
});

test("a fixture whose measured cap drifted from the pinned one fails the budget judge with the block", () => {
  assert.throws(
    () => assertConstructBudget("c", { cap: 14, pinned: 10, deepest: 100, clean: verdicts((d) => (d <= 14 ? "ran" : "budget")) }),
    carriesBlock,
  );
});

const PAGE = 65536;
const flatReadings = [10 * PAGE, 10 * PAGE, 10 * PAGE, 10 * PAGE];

test("readings that never move pass the flatness judge", () => {
  assertFlat({ "a read statement": flatReadings, "open, query and free a database": flatReadings });
});

test("a case whose memory grew by one page fails the flatness judge, naming it, with the block", () => {
  const leaky = [10 * PAGE, 10 * PAGE, 11 * PAGE, 11 * PAGE];
  assert.throws(
    () => assertFlat({ "a read statement": flatReadings, "a database that is never freed": leaky }),
    (err) => {
      const text = String(err.message);
      return (
        text.includes(`a database that is never freed: linear memory grew ${PAGE} B`) &&
        !text.includes("a read statement: linear memory grew") &&
        carriesBlock(err)
      );
    },
  );
});
