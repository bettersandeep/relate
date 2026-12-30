// Bulk load on the wasm surface: 43k nodes and 92k relationships, loaded in
// 5000-row UNWIND batches into an in-memory handle. The answers are checked
// outside the timed section (counts, a degree probe); the timings are printed
// as a report line per phase and are not gated yet: a budget needs quiet-box
// numbers first, and a budget is never raised to pass. Needs the built bundle:
// node --test surfaces/relate-wasm/tests/bulk-load.test.mjs
// (env RELATE_WASM_PKG overrides the bundle directory).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const repo = resolve(dirname(fileURLToPath(import.meta.url)), "../../..");
const pkg = resolve(process.env.RELATE_WASM_PKG ?? join(repo, "surfaces/relate-wasm/pkg"));
const wasm = await import(pathToFileURL(join(pkg, "relate.js")).href);
wasm.initSync({ module: readFileSync(join(pkg, "relate_bg.wasm")) });
const { parseEnvelope } = await import(pathToFileURL(join(pkg, "envelope.js")).href);

const NODES = 43_000;
const RELS = 92_000;
const BATCH = 5_000;

function run(db, statement, params) {
  const env = parseEnvelope(db.execute(statement, params === undefined ? null : JSON.stringify(params)));
  assert.equal(env.error, null, `${statement}: ${JSON.stringify(env.error)}`);
  return env;
}

// CPU time, not wall clock: a loaded box moves wall clock by multiples.
function cpuMs(fn) {
  const start = process.cpuUsage();
  fn();
  const used = process.cpuUsage(start);
  return (used.user + used.system) / 1000;
}

test("a 43k-node, 92k-relationship bulk load answers correctly and reports its cost", () => {
  const nodes = Array.from({ length: NODES }, (_, i) => ({ id: i, name: `n${i}`, score: i % 97 }));
  const rels = Array.from({ length: RELS }, (_, i) => ({ a: i % NODES, b: (i * 7 + 3) % NODES }));
  const db = new wasm.RelateDb();
  const report = {};

  report.index = cpuMs(() => run(db, "CREATE INDEX n_id FOR (n:N) ON (n.id)"));
  report.nodes = cpuMs(() => {
    for (let i = 0; i < NODES; i += BATCH) {
      run(db, "UNWIND $rows AS r CREATE (:N {id: r.id, name: r.name, score: r.score})", { rows: nodes.slice(i, i + BATCH) });
    }
  });
  report.rels = cpuMs(() => {
    for (let i = 0; i < RELS; i += BATCH) {
      run(db, "UNWIND $rows AS r MATCH (a:N {id: r.a}), (b:N {id: r.b}) CREATE (a)-[:R]->(b)", { rows: rels.slice(i, i + BATCH) });
    }
  });
  console.log(`bulk-load cpu ms ${JSON.stringify(report)}`);

  const count = (q) => run(db, q).rows[0].c;
  assert.equal(count("MATCH (n:N) RETURN count(n) AS c"), NODES);
  assert.equal(count("MATCH (:N)-[r:R]->(:N) RETURN count(r) AS c"), RELS);
  // Node 3 is the source of every relationship whose index i has i % NODES == 3.
  const expected = rels.filter((r) => r.a === 3).length;
  assert.equal(count("MATCH (:N {id: 3})-[r:R]->() RETURN count(r) AS c"), expected);
  db.free();
});
