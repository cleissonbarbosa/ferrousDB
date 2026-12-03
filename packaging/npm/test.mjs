import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { resolve, dirname } from "node:path";
import { fileURLToPath } from "node:url";
import { FerrousWasmRuntime, FerrousError } from "./index.mjs";

const here = dirname(fileURLToPath(import.meta.url));
const candidates = [
  resolve(here, "dist/ferrous_wasm.wasm"),
  resolve(here, "../../target/wasm32-unknown-unknown/release/ferrous_wasm.wasm"),
  resolve(here, "../../target/wasm32-unknown-unknown/debug/ferrous_wasm.wasm"),
];
const wasmPath = candidates.find((p) => existsSync(p));
assert.ok(wasmPath, `ferrous_wasm.wasm not found in ${candidates.join(", ")}`);

const rt = await FerrousWasmRuntime.load(wasmPath);
const db = rt.openMemory();
db.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)");
db.execute("INSERT INTO users VALUES (1, 'Ada'), (2, 'Bob')");

const res = db.query("SELECT id, name FROM users ORDER BY id");
assert.deepEqual(res, { columns: ["id", "name"], rows: [[1, "Ada"], [2, "Bob"]] });

// Preview without mutating
const prev = db.preview("UPDATE users SET name = 'Grace' WHERE id = 1");
assert.equal(prev.rows_affected, 1);
assert.equal(db.query("SELECT name FROM users WHERE id = 1").rows[0][0], "Ada");

// Limits enforced by engine
db.setLimits({ allowUnfilteredWrite: false, allowDrop: false, maxRowsAffected: 1 });
assert.throws(
  () => db.execute("DELETE FROM users"),
  (err) => err instanceof FerrousError && err.diagnostic?.code === "FERROUS_ERR_LIMIT",
);

// Read-only roundtrip with structured Diagnostic
const bytes = db.exportBytes();
db.close();

const ro = rt.openBytes(bytes, { readOnly: true });
assert.equal(ro.query("SELECT COUNT(*) FROM users").rows[0][0], 2);
assert.throws(
  () => ro.execute("INSERT INTO users VALUES (3, 'Cy')"),
  (err) => err instanceof FerrousError && err.diagnostic?.code === "FERROUS_ERR_READONLY",
);
ro.close();
console.log("npm @ferrousdb/wasm smoke test passed");
