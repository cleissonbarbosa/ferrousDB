# Language Bindings & Client Guides

FerrousDB exposes one core Format v2 storage and SQL engine across Rust, JavaScript/TypeScript (WebAssembly), Python, C/C++, and the PostgreSQL wire protocol.

---

## 1. Rust (`ferrous_db`)

Add the crate to `Cargo.toml`:

```sh
cargo add ferrous_db
```

### Basic CRUD, Prepared Statements & Transactions

```rust
use ferrous_db::{params, Database, Output};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open("app.ferrous")?; // or Database::in_memory()
    let mut conn = db.connect();

    conn.execute(
        "CREATE TABLE IF NOT EXISTS users (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            role TEXT NOT NULL DEFAULT 'member'
        )",
    )?;

    let stmt = conn.prepare("INSERT INTO users (name, role) VALUES (?, ?)")?;
    conn.transaction(|tx| {
        stmt.execute_on(tx, params!["Ann", "admin"])?;
        stmt.execute_on(tx, params!["Bob", "member"])?;
        Ok(())
    })?;

    if let Output::Rows(rs) = conn.execute_with(
        "SELECT id, name, role FROM users WHERE role = ? ORDER BY id",
        params!["admin"],
    )? {
        for row in &rs.rows {
            println!("{row:?}");
        }
    }
    Ok(())
}
```

### Safety Limits, Preview, Audit & Branching

```rust
use ferrous_db::{Database, ExecutionLimits, MergeStrategy};

let db = Database::open("app.ferrous")?;
let mut conn = db.connect_with_limits(ExecutionLimits {
    allow_unfiltered_write: false,
    allow_drop: false,
    max_rows_affected: Some(100),
    timeout_ms: Some(5_000), // for each statement
    ..ExecutionLimits::default()
});

conn.enable_audit("agent", 50);

let preview = conn.preview("UPDATE users SET role = 'guest' WHERE id = 2")?;
println!("Would touch {} row(s)", preview.rows_affected);

// Work on a branch while the other connections stay on main.
conn.branch_create("exp")?;
let mut scenario = conn.branch_connection("exp")?;
scenario.execute("UPDATE users SET role = 'guest' WHERE id = 2")?;
let diff = conn.branch_diff("main", "exp")?;
println!("Row diffs: {}", diff.row_changes.len());

drop(scenario);
conn.branch_merge("exp", MergeStrategy::Fail, false)?;
conn.branch_delete("exp")?;
```

A running statement is stopped from another thread. It fails with `FerrousDBError::Interrupted` and changes nothing:

```rust
let handle = conn.interrupt_handle(); // take it before the statement starts
std::thread::spawn(move || {
    std::thread::sleep(std::time::Duration::from_secs(1));
    handle.interrupt(); // does nothing if no statement is running
});
let report = conn.query("SELECT COUNT(*) FROM events AS a CROSS JOIN events AS b");
```

See [time limit and interruption](sql.md#time-limit-and-interruption) for what it does in each way in.

### Encryption-at-Rest, Optimistic MVCC, CDC & Async I/O

- **Encryption-at-Rest (XChaCha20-Poly1305):**
  ```rust
  let key = [0x42u8; 32]; // load from a KMS or secret manager in production
  let db = Database::open_encrypted("vault.ferrous", key)?;
  ```
  `FerrousDB::open_encrypted("vault.ferrous", key)` opens the same file (with or without its
  WAL) as a `FerrousDB`, and writes it, the temporary file of each save and copies made with
  `save_copy` encrypted with the same key; it keeps no statement log. A key that does not open
  the file is `FerrousDBError::WrongKey`, and nothing is changed. The desktop app opens these
  files too: it asks for the key as 64 hexadecimal digits, the 32 bytes in order.
- **Optimistic MVCC:** Call `conn.begin_concurrent()?` (or execute `BEGIN CONCURRENT`) for concurrent writers using First-Committer-Wins page and table-version conflict detection (`FerrousDBError::Conflict`).
- **Change Data Capture (CDC):** Call `db.subscribe_cdc()` or `db.subscribe_cdc_bounded(1024)` to stream committed `CdcEvent`s (`Insert`, `Update`, `Delete`, `Ddl`, `Commit`).
- **WAL Frame Replication:** Export committed frames with `db.export_wal_frames_since(seq)` and apply them to a replica with `replica.apply_wal_frames(&frames)`.
- **Async API:** Convert any `Database` via `let async_db = db.into_async();` (runtime-agnostic futures powered by a bounded I/O worker pool). `async_db.execute(sql)`, `execute_with(sql, params)`, `query(sql)` and `query_with(sql, params)` each run on a connection of their own, so a transaction does not outlive one call. For a transaction, limits or several statements on one connection, take an `AsyncConnection`:
  ```rust
  let conn = async_db.connect_with_limits(ExecutionLimits::default())?; // or async_db.connect()?
  conn.begin().await?;
  conn.execute_with("INSERT INTO t (id, name) VALUES (?, ?)", [Param::from(1), Param::from("a")]).await?;
  conn.commit().await?;
  let n = conn.run(|c| c.query("SELECT COUNT(*) FROM t")).await?;
  ```
  An `AsyncConnection` runs its statements in order on a thread of its own; its futures are `Send`, and a transaction left open is rolled back when it is dropped.
- **Hybrid Search (BM25 + HNSW):** See [examples/hybrid_search.rs](../examples/hybrid_search.rs) for `CREATE FULLTEXT INDEX`, `CREATE VECTOR INDEX`, and `Connection::hybrid_search(...)`.

---

## 2. JavaScript & TypeScript (`@ferrousdb/wasm`)

Install the zero-dependency WebAssembly package:

```sh
npm install @ferrousdb/wasm
```

### Node.js (`better-sqlite3`-compatible API with Disk Persistence)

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
insert.run("Write docs", true);

// Dry-run preview before mutating
const preview = db.preview("UPDATE tasks SET done = FALSE WHERE id = ?", 1);
console.log(preview.changes);

// Engine-enforced guardrails, with at most 2 s for each statement
db.setLimits({ allowUnfilteredWrite: false, allowDrop: false, timeoutMs: 2000 });

console.log(db.prepare("SELECT id, title, done FROM tasks").all());
db.close();
```

### Drizzle ORM Proxy Adapter

```js
import { openDatabase } from "@ferrousdb/wasm";
import { createDrizzleProxy } from "@ferrousdb/wasm/drizzle";

const db = await openDatabase("app.ferrous");
const proxy = createDrizzleProxy(db);
```

### Browsers & Web Workers

```js
import { FerrousWasmRuntime } from "@ferrousdb/wasm";

const runtime = await FerrousWasmRuntime.load();
const db = runtime.openMemory();
db.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)");
db.execute("INSERT INTO notes VALUES (1, 'Stored in WASM Format v2')");
console.log(db.query("SELECT id, body FROM notes"));
db.close();
```

To instantiate `ferrous_wasm.wasm` without `FerrousWasmRuntime`, give it the clock that it imports, `ferrous.now_ms`: `WebAssembly.instantiate(bytes, wasmImports)`, with `wasmImports` from `@ferrousdb/wasm`.

---

## 3. Python (`ferrousdb`)

Install from PyPI:

```sh
pip install ferrousdb
```

Build the native C-ABI shared library (`ferrous_ffi`) and set `FERROUS_FFI_LIB`:

```sh
git clone https://github.com/cleissonbarbosa/FerrousDB.git
cd FerrousDB
cargo build --locked --release -p ferrous_ffi
export FERROUS_FFI_LIB="$PWD/target/release/libferrous_ffi.so"  # .dylib on macOS, ferrous_ffi.dll on Windows
```

### PEP 249 (DB-API 2.0)

```python
from ferrousdb import ExecutionLimits, connect

with connect("app.ferrous") as conn:  # or ":memory:"
    cur = conn.cursor()
    cur.execute("CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL)")
    cur.executemany("INSERT INTO items (name) VALUES (?)", [("alpha",), ("beta",)])

    preview = conn.preview("DELETE FROM items WHERE id = ?", (2,))
    print("Preview changes:", preview["changes"])

    conn.set_limits(
        ExecutionLimits(allow_unfiltered_write=False, allow_drop=False, timeout_ms=5000)
    )
    cur.execute("SELECT id, name FROM items ORDER BY id")
    print(cur.fetchall())
```

`conn.interrupt()`, from another thread, stops the statement that is running.

### LangGraph Checkpointer (`FerrousSaver`)

```python
from ferrousdb import FerrousSaver

saver = FerrousSaver.from_conn_string("agent.ferrous")
```

---

## 4. C & C++ (`ferrous_ffi`)

Build the `cdylib` and `staticlib` artifacts:

```sh
cargo build --locked --release -p ferrous_ffi
```

Include [crates/ferrous-ffi/include/ferrousdb.h](../crates/ferrous-ffi/include/ferrousdb.h) and link against `target/release/libferrous_ffi.so` (or `.dylib` / `.a` / `.dll`):

```c
#include <stdio.h>
#include "ferrousdb.h"

int main(void) {
    FerrousDbHandle *db = ferrous_open_in_memory();
    FerrousConnHandle *conn = ferrous_connect(db);

    int64_t affected = 0;
    ferrous_execute(conn, "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)", &affected);
    ferrous_execute(conn, "INSERT INTO t VALUES (1, 'FerrousDB')", &affected);

    FerrousResultHandle *res = ferrous_query(conn, "SELECT id, name FROM t");
    if (!res) {
        char *diag = ferrous_last_diagnostic_json();
        fprintf(stderr, "Error (%d): %s\n", ferrous_last_error_code(), diag);
        ferrous_string_free(diag);
    } else {
        char *name = ferrous_result_cell_text(res, 0, 1);
        printf("Row 0: %s\n", name);
        ferrous_string_free(name);
        ferrous_result_free(res);
    }

    ferrous_conn_close(conn);
    ferrous_close(db);
    return 0;
}
```

`ferrous_conn_set_timeout_ms(conn, ms)` stops a statement that runs for longer. To stop one from another thread, take a handle with `ferrous_interrupt_handle(conn)` before it starts, call `ferrous_interrupt(handle)`, and free it with `ferrous_interrupt_handle_free(handle)`; the handle may outlive the connection.

All FFI entry points wrap calls in `catch_unwind` so Rust panics never cross the FFI boundary.

---

## 5. PostgreSQL Wire Protocol (`--pgwire`)

Start a local PostgreSQL v3 server backed by a FerrousDB file:

```sh
ferrousdb --pgwire 127.0.0.1:5432 --require-where --no-drop app.ferrous
```

Connect with `psql` or any standard PostgreSQL client driver:

```sh
psql "host=127.0.0.1 port=5432 dbname=app sslmode=disable"
```

- Supports both Simple Query (`Q`) and Extended Query (`Parse`/`Bind`/`Describe`/`Execute`/`Sync`), translating `$1, $2` placeholders to `?1, ?2`.
- Maps FerrousDB `Diagnostic` codes and hints to PostgreSQL `ErrorResponse` `SQLSTATE` + `Hint` fields.
- Enforces the same engine `ExecutionLimits` configured on startup.
- `SET statement_timeout` (`'5s'`, `2000`), `SHOW` and `RESET` are read, also as an option of the connection. With `--timeout` on the server a client can ask for less time, and not for more.
- A cancel request (Ctrl-C in `psql`) stops the statement that the session is running, with SQLSTATE `57014`, which is also that of one that took too long.
