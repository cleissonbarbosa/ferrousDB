import assert from "node:assert/strict";
import { copyFileSync, existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { resolve, dirname } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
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

// A statement that runs for too long is stopped, and changes nothing.
db.setLimits();
db.execute("CREATE TABLE n (i INTEGER)");
db.execute(
  "INSERT INTO n WITH RECURSIVE up (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM up WHERE i < 500) SELECT i FROM up",
);
db.setLimits({ timeoutMs: 50 });
for (const run of [
  // COUNT(*) can skip whole groups of rows and finish before the deadline.
  () => db.query("SELECT SUM(a.i + b.i + c.i) FROM n a CROSS JOIN n b CROSS JOIN n c"),
  () => db.execute("INSERT INTO n SELECT a.i FROM n a CROSS JOIN n b CROSS JOIN n c"),
]) {
  assert.throws(
    run,
    (err) =>
      err instanceof FerrousError &&
      err.diagnostic?.code === "FERROUS_ERR_LIMIT" &&
      err.message.includes("timeout_ms (50)"),
  );
}
assert.equal(db.query("SELECT COUNT(*) FROM n").rows[0][0], 500);
assert.throws(() => db.setLimits({ timeoutMs: 0 }), /above 0/);
db.setLimits();

// The module has the time of its host
const [[now]] = db.query("SELECT CURRENT_TIMESTAMP FROM users LIMIT 1").rows;
assert.ok(Math.abs(Date.parse(`${now.replace(" ", "T")}Z`) - Date.now()) < 60_000, now);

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

// The site loads the same module without going through the npm loader.
// Stage the worker and runtime as site/build.sh does, with a local fetch.
const site = mkdtempSync(resolve(tmpdir(), "ferrous-demo-"));
const originalFetch = globalThis.fetch;
try {
  const worker = resolve(site, "demo-worker.mjs");
  copyFileSync(resolve(here, "../../site/demo-worker.mjs"), worker);
  copyFileSync(resolve(here, "runtime.mjs"), resolve(site, "runtime.mjs"));
  globalThis.fetch = async (url) => {
    assert.ok(url.pathname.endsWith("/ferrous_wasm.wasm"));
    return new Response(readFileSync(wasmPath));
  };
  let receive, reply;
  globalThis.self = {
    addEventListener(event, handler) {
      if (event === "message") receive = handler;
    },
    postMessage(message) {
      reply = message;
    },
  };
  await import(pathToFileURL(worker));
  await receive({ data: { id: 1, action: "start" } });
  assert.deepEqual(reply, { id: 1, result: null });
  await receive({ data: { id: 2, action: "inspect" } });
  assert.equal(reply.result.totalRows, 2);
} finally {
  globalThis.fetch = originalFetch;
  delete globalThis.self;
  rmSync(site, { recursive: true, force: true });
}
console.log("npm @ferrousdb/wasm smoke test passed");
