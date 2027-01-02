# `@ferrousdb/wasm`

WebAssembly build of [FerrousDB](https://github.com/cleissonbarbosa/FerrousDB) — an embedded SQL database in Rust with PostgreSQL-strict typing, a Format v2 paged B+Tree + WAL engine, structured error diagnostics with hints, engine-enforced safety limits, and savepoint dry-run previews. Zero runtime dependencies.

## Install

```sh
npm install @ferrousdb/wasm
```

## Quick start (Node.js, `better-sqlite3`-compatible API)

```js
import { openDatabase } from "@ferrousdb/wasm";

const db = await openDatabase("app.ferrous"); // or ":memory:"
db.exec(`
  CREATE TABLE IF NOT EXISTS tasks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    title TEXT NOT NULL,
    done BOOLEAN NOT NULL DEFAULT FALSE
  );
`);

const insert = db.prepare("INSERT INTO tasks (title, done) VALUES (?, ?)");
insert.run("Ship v0.1.0", false);

// Preview a change without mutating the database:
const preview = db.preview("UPDATE tasks SET done = TRUE WHERE id = ?", 1);
console.log(preview.changes);

// Enforce engine-level guardrails, with at most 2 s for each statement:
db.setLimits({ allowUnfilteredWrite: false, allowDrop: false, timeoutMs: 2000 });

console.log(db.prepare("SELECT id, title, done FROM tasks").all());
db.close();
```

## Drizzle ORM proxy adapter

```js
import { openDatabase } from "@ferrousdb/wasm";
import { createDrizzleProxy } from "@ferrousdb/wasm/drizzle";

const db = await openDatabase("app.ferrous");
const proxy = createDrizzleProxy(db);
```

## Low-level WASM runtime (browsers & workers)

```js
import { FerrousWasmRuntime } from "@ferrousdb/wasm";

const runtime = await FerrousWasmRuntime.load();
const db = runtime.openMemory();
db.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)");
db.execute("INSERT INTO users VALUES (1, 'Ann')");
console.log(db.query("SELECT id, name FROM users"));
db.close();
```

The module imports one function, its clock (`ferrous.now_ms`), which the runtime gives it. To
instantiate `ferrous_wasm.wasm` yourself, pass `wasmImports`, which this package exports.

## Documentation & License

- [SQL Reference](https://github.com/cleissonbarbosa/FerrousDB/blob/main/docs/sql.md)
- [SQLite Compatibility Matrix](https://github.com/cleissonbarbosa/FerrousDB/blob/main/docs/compat.md)

Licensed under [AGPL-3.0-or-later](https://github.com/cleissonbarbosa/FerrousDB/blob/main/LICENSE).
