// A wasm instance gives back what its calls took (ADR-1062). Linear memory
// only ever grows, and only in whole 64 KiB pages, so the measure is exact:
// after a warm-up, `memory.buffer.byteLength` must not move across rounds of
// the same work. Runs under node, no browser. Needs the built bundle:
// node --test surfaces/relate-wasm/tests/memory-flat.test.mjs
// (env RELATE_WASM_PKG overrides the bundle directory).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";
import { assertFlat, growth } from "./judges.mjs";

const repo = resolve(dirname(fileURLToPath(import.meta.url)), "../../..");
const pkg = resolve(process.env.RELATE_WASM_PKG ?? join(repo, "surfaces/relate-wasm/pkg"));
const wasm = await import(pathToFileURL(join(pkg, "relate.js")).href);
const exports = wasm.initSync({ module: readFileSync(join(pkg, "relate_bg.wasm")) });
const { parseEnvelope } = await import(pathToFileURL(join(pkg, "envelope.js")).href);
const { RelateDb } = wasm;

const WARM = 200;
const ROUNDS = 8;
const CYCLES_PER_ROUND = 100;
const bytes = () => exports.memory.buffer.byteLength;

const run = (db, q) => parseEnvelope(db.execute(q, null, undefined));
const ok = (db, q) => {
  const e = run(db, q);
  assert.equal(e.error, null, `${q}: ${e.error}`);
  return e;
};

// Linear-memory bytes after each round of `cycle` (called with the case's one
// long-lived database), after an unread warm-up.
function series(cycle) {
  const db = new RelateDb();
  ok(db, "UNWIND range(1, 1000) AS i CREATE (:N {p: i})");
  for (let i = 0; i < WARM; i++) cycle(db);
  const readings = [];
  for (let r = 0; r < ROUNDS; r++) {
    for (let i = 0; i < CYCLES_PER_ROUND; i++) cycle(db);
    readings.push(bytes());
  }
  db.free();
  return readings;
}

const CASES = {
  "open, query and free a database": () => {
    const d = new RelateDb();
    ok(d, "CREATE (:T {p: 1})");
    ok(d, "MATCH (n:T) RETURN n.p");
    d.free();
  },
  "a read statement": (db) => ok(db, "MATCH (n:N) WHERE n.p % 7 = 0 RETURN n.p"),
  "a write statement that creates and deletes": (db) => ok(db, "CREATE (n:Tmp {p: 1}) WITH n DELETE n"),
  "a statement the engine refuses": (db) => assert.notEqual(run(db, "THIS IS NOT CYPHER").error, null),
};

test("the judge reads a seeded leak red", () => {
  // A database that is never freed keeps its store: linear memory must grow,
  // and the flatness judge must name the case that did it.
  const kept = [];
  const leaky = series(() => {
    const d = new RelateDb();
    ok(d, "CREATE (:T {p: 1})");
    kept.push(d);
  });
  assert.ok(growth(leaky) > 0, "the seeded leak did not move linear memory: the judge is blind");
  assert.throws(
    () => assertFlat({ "a database that is never freed": leaky }),
    (err) => String(err.message).includes("a database that is never freed: linear memory grew") && String(err.message).includes("---- wasm memory flatness failed ----"),
  );
  for (const d of kept) d.free();
});

test("linear memory stays flat across rounds of the same work", () => {
  const measured = {};
  for (const [name, cycle] of Object.entries(CASES)) {
    measured[name] = series(cycle);
    console.log(`${name}: growth ${growth(measured[name])} B over ${ROUNDS} rounds of ${CYCLES_PER_ROUND} cycles`);
  }
  assertFlat(measured);
});
