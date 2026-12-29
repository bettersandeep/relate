// The wasm bundle's fixed footprint (ADR-1069): a fresh instance's linear
// memory is the link stack reservation plus the module's static data. The
// reservation is 8 MiB, so a fresh instance sits near 10 MiB; this guard fails
// above 12 MiB. It bounds the sum, not the reservation alone: it catches the
// old 16 MiB reservation or a few MiB of new static data, and a rise within
// the 2 MiB of slack still passes. Needs the built bundle:
// node --test surfaces/relate-wasm/tests/baseline-memory.test.mjs
// (env RELATE_WASM_PKG overrides the bundle directory).
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

const repo = resolve(dirname(fileURLToPath(import.meta.url)), "../../..");
const pkg = resolve(process.env.RELATE_WASM_PKG ?? join(repo, "surfaces/relate-wasm/pkg"));
const wasm = await import(pathToFileURL(join(pkg, "relate.js")).href);
const exports = wasm.initSync({ module: readFileSync(join(pkg, "relate_bg.wasm")) });
const { parseEnvelope } = await import(pathToFileURL(join(pkg, "envelope.js")).href);

const MIB = 1024 * 1024;
const CEILING_MIB = 12;

function assertUnderCeiling(label) {
  const mib = exports.memory.buffer.byteLength / MIB;
  assert.ok(mib <= CEILING_MIB, `${label} is ${mib.toFixed(1)} MiB, above ${CEILING_MIB} MiB (ADR-1069)`);
}

test("a fresh instance's linear memory stays under the footprint ceiling", () => {
  assertUnderCeiling("fresh linear memory");
});

test("an opened handle and a first write stay under the ceiling", () => {
  const db = new wasm.RelateDb();
  assert.equal(parseEnvelope(db.execute("CREATE (:A {x: 1})", null)).error, null);
  assertUnderCeiling("linear memory after a first write");
  db.free();
});
