// better-sqlite3-compatible API over FerrousDB with optional Node.js atomic file persistence.

import { existsSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { FerrousError, FerrousWasmRuntime } from "./index.mjs";

function sqlLiteral(val) {
  if (val === null || val === undefined) return "NULL";
  if (typeof val === "boolean") return val ? "TRUE" : "FALSE";
  if (typeof val === "number") {
    if (!Number.isFinite(val)) {
      throw new FerrousError(`Cannot bind non-finite number: ${val}`);
    }
    return String(val);
  }
  if (typeof val === "bigint") return val.toString();
  if (typeof val === "string") return `'${val.replace(/'/g, "''")}'`;
  if (val instanceof Uint8Array) {
    let hex = "";
    for (let i = 0; i < val.length; i++) {
      hex += val[i].toString(16).padStart(2, "0");
    }
    return `X'${hex}'`;
  }
  throw new FerrousError(`Unsupported parameter type: ${typeof val}`);
}

export function bindSql(sql, params = []) {
  if (!params || params.length === 0) return sql;
  let out = "";
  let idx = 0;
  let inSingle = false;
  let inDouble = false;
  for (let i = 0; i < sql.length; i++) {
    const ch = sql[i];
    if (inSingle) {
      out += ch;
      if (ch === "'") {
        if (i + 1 < sql.length && sql[i + 1] === "'") {
          out += "'";
          i++;
        } else {
          inSingle = false;
        }
      }
      continue;
    }
    if (inDouble) {
      out += ch;
      if (ch === '"') inDouble = false;
      continue;
    }
    if (ch === "'") {
      inSingle = true;
      out += ch;
      continue;
    }
    if (ch === '"') {
      inDouble = true;
      out += ch;
      continue;
    }
    if (ch === "?") {
      let j = i + 1;
      while (j < sql.length && sql[j] >= "0" && sql[j] <= "9") j++;
      if (j > i + 1) {
        const pos = Number.parseInt(sql.slice(i + 1, j), 10) - 1;
        if (pos < 0 || pos >= params.length) {
          throw new FerrousError(`Parameter index ?${pos + 1} out of range`);
        }
        out += sqlLiteral(params[pos]);
        i = j - 1;
      } else {
        if (idx >= params.length) {
          throw new FerrousError("Not enough parameters supplied for '?' placeholders");
        }
        out += sqlLiteral(params[idx++]);
      }
      continue;
    }
    out += ch;
  }
  return out;
}

function normalizeParams(args) {
  if (args.length === 1 && Array.isArray(args[0])) {
    return args[0];
  }
  return args;
}

function rowToObject(columns, row) {
  const obj = {};
  for (let i = 0; i < columns.length; i++) {
    obj[columns[i]] = row[i];
  }
  return obj;
}

export class BetterStatement {
  constructor(db, sql) {
    this._db = db;
    this.source = sql;
    this._rawMode = false;
  }

  raw(toggle = true) {
    this._rawMode = Boolean(toggle);
    return this;
  }

  run(...args) {
    const bound = bindSql(this.source, normalizeParams(args));
    this._db._inner.execute(bound);
    this._db._maybeFlush();
    return { changes: 1, lastInsertRowid: 0 };
  }

  get(...args) {
    const rows = this.all(...args);
    return rows.length > 0 ? rows[0] : undefined;
  }

  all(...args) {
    const bound = bindSql(this.source, normalizeParams(args));
    const res = this._db._inner.query(bound);
    if (this._rawMode) {
      return res.rows;
    }
    return res.rows.map((r) => rowToObject(res.columns, r));
  }

  *iterate(...args) {
    for (const row of this.all(...args)) {
      yield row;
    }
  }
}

export class BetterFerrousDatabase {
  constructor(inner, { filename = ":memory:", readonly = false } = {}) {
    this._inner = inner;
    this.name = filename;
    this.readonly = Boolean(readonly);
    this.memory = filename === ":memory:";
    this.open = true;
    this._txDepth = 0;
  }

  get inTransaction() {
    return this._txDepth > 0;
  }

  _maybeFlush() {
    if (!this.memory && !this.readonly && this._txDepth === 0) {
      this.flush();
    }
  }

  flush() {
    if (this.memory || this.readonly || !this.open) return;
    const bytes = this._inner.exportBytes();
    const tmp = `${this.name}.tmp.${process.pid}`;
    writeFileSync(tmp, bytes);
    renameSync(tmp, this.name);
  }

  prepare(sql) {
    return new BetterStatement(this, sql);
  }

  exec(sql) {
    // Split semicolon-delimited statements safely outside quotes.
    let cur = "";
    let inSingle = false;
    let inDouble = false;
    for (let i = 0; i < sql.length; i++) {
      const c = sql[i];
      if (inSingle) {
        cur += c;
        if (c === "'") {
          if (i + 1 < sql.length && sql[i + 1] === "'") {
            cur += "'";
            i++;
          } else {
            inSingle = false;
          }
        }
      } else if (inDouble) {
        cur += c;
        if (c === '"') inDouble = false;
      } else if (c === "'") {
        inSingle = true;
        cur += c;
      } else if (c === '"') {
        inDouble = true;
        cur += c;
      } else if (c === ";") {
        const stmt = cur.trim();
        if (stmt) this._inner.execute(stmt);
        cur = "";
      } else {
        cur += c;
      }
    }
    const tail = cur.trim();
    if (tail) this._inner.execute(tail);
    this._maybeFlush();
    return this;
  }

  transaction(fn) {
    const db = this;
    return function wrappedTransaction(...args) {
      const outer = db._txDepth === 0;
      if (outer) db._inner.execute("BEGIN");
      db._txDepth++;
      try {
        const out = fn(...args);
        db._txDepth--;
        if (outer) {
          db._inner.execute("COMMIT");
          db._maybeFlush();
        }
        return out;
      } catch (err) {
        db._txDepth--;
        if (outer) {
          try {
            db._inner.execute("ROLLBACK");
          } catch {
            // ignore rollback secondary failure
          }
        }
        throw err;
      }
    };
  }

  pragma(str, { simple = false } = {}) {
    const res = this._inner.query(`PRAGMA ${str}`);
    if (simple) {
      return res.rows.length > 0 ? res.rows[0][0] : undefined;
    }
    return res.rows.map((r) => rowToObject(res.columns, r));
  }

  setLimits(limits) {
    this._inner.setLimits(limits);
    return this;
  }

  preview(sql, ...params) {
    const bound = bindSql(sql, normalizeParams(params));
    return this._inner.preview(bound);
  }

  exportBytes() {
    return this._inner.exportBytes();
  }

  close() {
    if (this.open) {
      this.flush();
      this._inner.close();
      this.open = false;
    }
  }
}

export async function openDatabase(
  filename = ":memory:",
  { readonly = false, limits = null, wasmSource = undefined } = {},
) {
  const runtime = await FerrousWasmRuntime.load(wasmSource);
  let inner;
  if (filename === ":memory:") {
    inner = runtime.openMemory();
  } else if (existsSync(filename)) {
    const bytes = readFileSync(filename);
    inner = runtime.openBytes(bytes, { readOnly: readonly });
  } else if (readonly) {
    throw new FerrousError(`Database file '${filename}' not found`);
  } else {
    inner = runtime.openMemory();
  }
  const db = new BetterFerrousDatabase(inner, { filename, readonly });
  if (limits) {
    db.setLimits(limits);
  }
  if (!db.memory && !readonly && !existsSync(filename)) {
    db.flush();
  }
  return db;
}
