// Drizzle ORM sqlite-proxy driver adapter for FerrousDB.
//
// Usage with `drizzle-orm/sqlite-proxy`:
//   import { drizzle } from "drizzle-orm/sqlite-proxy";
//   import { openDatabase } from "@ferrousdb/wasm";
//   import { createDrizzleProxy } from "@ferrousdb/wasm/drizzle";
//
//   const db = await openDatabase("app.ferrous");
//   const orm = drizzle(createDrizzleProxy(db));

import { bindSql } from "./better_sqlite3.mjs";

/**
 * Returns an async callback matching Drizzle ORM's `AsyncRemoteCallback`
 * (`drizzle-orm/sqlite-proxy`), routing `run`, `all`, `values`, and `get`
 * directly through a `BetterFerrousDatabase`.
 */
export function createDrizzleProxy(db) {
  return async function ferrousDrizzleProxy(sql, params = [], method = "all") {
    const bound = bindSql(sql, params);
    if (method === "run") {
      db._inner.execute(bound);
      db._maybeFlush();
      return { rows: [] };
    }
    const res = db._inner.query(bound);
    if (method === "get") {
      return { rows: res.rows.length > 0 ? res.rows[0] : undefined };
    }
    return { rows: res.rows };
  };
}

/**
 * Convenience object wrapping a `BetterFerrousDatabase` with its Drizzle proxy
 * callback plus FerrousDB's AI-first `preview` and `setLimits` helpers.
 */
export function createFerrousDrizzleDriver(db) {
  return {
    db,
    callback: createDrizzleProxy(db),
    preview: (sql, params = []) => db.preview(sql, params),
    setLimits: (limits) => db.setLimits(limits),
    close: () => db.close(),
  };
}
