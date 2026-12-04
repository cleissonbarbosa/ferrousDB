import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { FerrousError, openDatabase } from "./index.mjs";
import { createDrizzleProxy } from "./drizzle.mjs";

const dir = mkdtempSync(join(tmpdir(), "ferrous_npm_eco_"));
const dbPath = join(dir, "app.ferrous");

try {
  // 1. better-sqlite3 compatible API with real disk persistence across reopen.
  const db = await openDatabase(dbPath);
  db.exec(`
    CREATE TABLE tasks (
      id INTEGER PRIMARY KEY AUTOINCREMENT,
      title TEXT NOT NULL,
      done BOOLEAN NOT NULL DEFAULT FALSE
    );
  `);

  const insert = db.prepare("INSERT INTO tasks (title, done) VALUES (?, ?)");
  const insertMany = db.transaction((items) => {
    for (const [title, done] of items) {
      insert.run(title, done);
    }
  });
  insertMany([
    ["ship pgwire", true],
    ["ship drizzle", false],
  ]);

  const first = db.prepare("SELECT id, title, done FROM tasks WHERE id = ?").get(1);
  assert.deepEqual(first, { id: 1, title: "ship pgwire", done: true });

  // Preview dry-run works without mutating data.
  const preview = db.preview("UPDATE tasks SET done = TRUE WHERE id = ?", 2);
  assert.equal(preview.changes.length, 1);
  assert.equal(db.prepare("SELECT done FROM tasks WHERE id = 2").get().done, false);

  // Engine limits enforced through better-sqlite3 wrapper.
  db.setLimits({ allowUnfilteredWrite: false });
  assert.throws(() => db.prepare("DELETE FROM tasks").run(), (err) => {
    return err instanceof FerrousError && err.diagnostic?.code === "FERROUS_ERR_LIMIT";
  });
  db.close();

  // 2. Reopen persisted file from disk and test Drizzle proxy adapter.
  const reopened = await openDatabase(dbPath);
  const proxy = createDrizzleProxy(reopened);

  await proxy("INSERT INTO tasks (title, done) VALUES (?, ?)", ["persisted ok", true], "run");
  const allRes = await proxy("SELECT id, title, done FROM tasks ORDER BY id", [], "all");
  assert.equal(allRes.rows.length, 3);
  assert.deepEqual(allRes.rows[2], [3, "persisted ok", true]);

  const getRes = await proxy("SELECT title FROM tasks WHERE id = ?", [2], "get");
  assert.deepEqual(getRes.rows, ["ship drizzle"]);

  reopened.close();
  console.log("OK: better-sqlite3 file persistence + Drizzle ORM proxy tests passed");
} finally {
  rmSync(dir, { recursive: true, force: true });
}
