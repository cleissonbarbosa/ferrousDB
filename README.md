<img src="gui/assets/icon/ferrousdb-256.png" alt="" width="88" align="right">

# FerrousDB

[![CI](https://github.com/cleissonbarbosa/ferrousDB/actions/workflows/ci.yml/badge.svg)](https://github.com/cleissonbarbosa/ferrousDB/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/cleissonbarbosa/ferrousDB?label=release)](https://github.com/cleissonbarbosa/ferrousDB/releases)
[![License: AGPL-3.0-or-later](https://img.shields.io/badge/license-AGPL--3.0--or--later-blue.svg)](LICENSE)

FerrousDB is an embedded SQL database written in Rust. It reads SQLite's dialect of SQL
with strict column types, and keeps each database in one file plus a write-ahead log.

It is built to be used by coding agents such as Claude Code, Codex and Cursor, not only
by people. An error names the closest table or column and says what to write instead. A
change can be previewed before it is written and undone after. Limits such as "no
`DELETE` without `WHERE`" are checked by the engine, so they hold whatever the client.

`0.1.0` is the first public release. While in the `0.x` series, the file format and public
APIs may still evolve between minor versions.

```sh
$ ferrousdb --require-where app.ferrous
sql> CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, role TEXT, active BOOLEAN);
Table 'users' created successfully
sql> INSERT INTO users VALUES (1, 'Ann', 'admin', true), (2, 'Bob', 'member', false);
2 row(s) inserted into table 'users'
sql> SELECT nme FROM users;
Error: Column 'nme' not found
Hint: Did you mean 'name'?
sql> DELETE FROM users;
Error: Execution limit exceeded: DELETE without WHERE is disallowed by connection limits
Hint: Add a WHERE clause to restrict which rows are modified, or relax allow_unfiltered_write if a full-table mutation is intended.
sql> .preview UPDATE users SET role = 'guest' WHERE active = false
Preview: 1 row change(s), 0 schema change(s)
  ROW: {"op":"update","table":"users","row_id":2,"old":[2,"Bob","member",false],"new":[2,"Bob","guest",false]}
sql> UPDATE users SET role = 'guest' WHERE active = false;
1 row(s) updated in table 'users'
sql> .undo 1
Undid back to before step #4: UPDATE users SET role = 'guest' WHERE active = false
```

## Install

Each [release](https://github.com/cleissonbarbosa/ferrousDB/releases) has the shell
(`ferrousdb`) and the desktop app (`ferrousdb-gui`) for x86-64 and ARM64: `.deb`, `.rpm`
and `.tar.gz` for Linux, `.tar.gz` and `.dmg` for macOS, `.zip` for Windows. The files
are not signed, so macOS and Windows warn the first time the desktop app opens.
`gh attestation verify FILE --repo cleissonbarbosa/ferrousDB` checks that a file was
built by this repository's release workflow.

On Linux or macOS, this puts the shell of the newest release in `~/.local/bin`, after
checking it against the release's `SHA256SUMS`:

```sh
curl -fsSL https://raw.githubusercontent.com/cleissonbarbosa/ferrousDB/main/packaging/install.sh | sh
```

From crates.io, `cargo-binstall`, or Docker:

```sh
cargo install --locked ferrous_cli             # installs ferrousdb
cargo binstall ferrous_cli                     # prebuilt binary from GitHub Releases
docker run --rm -it -v ferrousdb:/data ghcr.io/cleissonbarbosa/ferrousdb app.ferrous
```

As a library:

```sh
cargo add ferrous_db            # Rust
npm install @ferrousdb/wasm     # JavaScript, through WebAssembly
pip install ferrousdb           # Python, through the C ABI
```

The Python package does not include the C library yet. Build it with
`cargo build --release -p ferrous_ffi` from this repository and set `FERROUS_FFI_LIB` to
the `libferrous_ffi` file in `target/release/`.

## Use it from Rust

```rust
use ferrous_db::{params, Database, Output};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open("app.ferrous")?; // or Database::in_memory()
    let mut conn = db.connect();

    conn.execute("CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY, name TEXT)")?;
    // Values for `?` are bound after the SQL is split into tokens, so they are never read as SQL.
    conn.execute_with("INSERT INTO users VALUES (?, ?), (?, ?)", params![1, "Ann", 2, "Bob; --"])?;

    if let Output::Rows(result) = conn.execute("SELECT name FROM users WHERE id > 1")? {
        println!("{:?}", result.rows); // [[Some(Text("Bob; --"))]]
    }
    Ok(())
}
```

## Performance next to SQLite

<!-- bench:start -->
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/bench-dark.gif">
  <img src="docs/images/bench-light.gif" width="840" alt="SQLite and FerrousDB race through the same work on 100,000 orders: their logos run side by side, slowed down, each over the work it is doing. A chart then shows the 11 operations. FerrousDB is faster in 11: UPDATE one row by its key, outside a transaction, 8.5 times; INSERT one row, outside a transaction, 7.8 times; DELETE one row by its key, outside a transaction, 7.6 times; Open the file and count the rows, 3.2 times; GROUP BY, 2.3 times; JOIN and GROUP BY, 2.1 times; SELECT one row by its key, 1.9 times; ORDER BY, LIMIT 10, 1.8 times; Load the rows, in one transaction, 1.6 times; COUNT the rows in a range, 1.2 times; SELECT the rows of an indexed value, 1.1 times.">
</picture>

Measured on 2026-12-13 at commit 14ea87f, on a GitHub runner: INTEL XEON PLATINUM 8573C, 4
cores. [`docs/bench.md`](docs/bench.md) has every time. At 100,000 orders FerrousDB takes
less time than SQLite in 11 of the 11 operations. The one it does worst in is “SELECT the
rows of an indexed value”. There it takes this much of SQLite's time: 0.5× at 1,000, 0.7×
at 10,000 and 0.9× at 100,000 orders.
<!-- bench:end -->

`ferrous-compat bench` runs the same tables and statements in both, on files, with each
statement prepared once. SQLite ran with its defaults, a rollback journal and
`synchronous = FULL`, and with foreign keys on, as FerrousDB always has them. FerrousDB
commits through its write-ahead log, so the single-row writes compare two ways of
journaling: the rollback journal waits for three `fsync`s, the log for one.

SQLite in WAL mode is not in the GIF nor in what the command prints. Measured apart, on an
AMD Ryzen 5 5600G:

- With `synchronous = FULL`, which promises the same as FerrousDB, its single-row writes take
  a third of the time they take with the rollback journal, and FerrousDB's take half of that,
  about 250 µs. FerrousDB is faster in the eleven operations at the three sizes. The two are
  closest in the rows of an indexed value at 10,000 and 100,000 orders, about 0.85×.
- With `synchronous = NORMAL` it does not wait for the disk at each commit, and the last ones
  may be lost if the power fails. With `SyncMode::Normal` FerrousDB does not wait either, and
  is again faster in the eleven operations at the three sizes: a single-row write takes 11 to
  20 µs, and SQLite's 15 to 26.

These are medians of five runs, and a median leaves out the few commits that fill the log,
which do wait for the disk. FerrousDB logs more pages for each row added or deleted, so it waits
for longer there. Over 4,000 commits with `NORMAL`, the mean of an `INSERT` or a `DELETE` was
1.1 to 1.9 times that of SQLite.

To measure again, start the Benchmark workflow (`gh workflow run bench.yml`). Five machines
of GitHub run the same program, and it opens a pull request with the times of the one in the
middle: the page, the GIFs and the numbers above. The same on your machine:

```sh
cd compat
cargo run --release -- bench --full > target/bench.md
python3 tools/bench_page.py target/bench.md
python3 tools/bench_gif.py ../docs/bench.md
```

The GIFs are made with Remotion, in `docs/promo`, and need node, ffmpeg and Pillow.

## SQL compatibility

<!-- compat-summary:start -->
The compatibility suite runs each of its statements in SQLite and in FerrousDB and
compares the rows, the counts and the tables after each. It currently covers 860
statements: 705 gave the same result and 14 more differed only in column names. 97 were
refused: 38 used something FerrousDB does not support (100% with an actionable hint), and
59 broke a rule FerrousDB is stricter about, such as storing text in an `INTEGER` column.
37 gave another result, 7 ran in FerrousDB where SQLite refuses them, and 0 crashed.
<!-- compat-summary:end -->
[docs/compat.md](docs/compat.md) has every statement, with the current counts, and a test
writes it again from the suite.

Not supported, and refused with an error that says so: `NATURAL JOIN`, `BEFORE` and
`INSTEAD OF` triggers, exact decimal types, functions in `FROM` such as `json_each`,
local time (`'localtime'`), `ATTACH` and schema names (`main.t`).

## For agents and tools

- `ferrousdb --mcp app.ferrous` runs an MCP server over stdio. `ferrousdb --mcp-config claude`
  prints the command that registers it (also `codex`, `cursor`, `gemini` or `all`); it
  edits no file.
- `--json` prints one JSON object per statement.
- `--read-only`, `--no-write`, `--no-schema`, `--no-drop`, `--require-where`,
  `--max-rows N` and `--timeout MS` set limits on the connection, which the engine
  enforces. A statement that is running can be
  [stopped](docs/sql.md#time-limit-and-interruption) in every way in but WebAssembly.
- `.preview` shows what a statement would change without keeping it. `.history` lists the
  last writes, `.undo` goes back before one of them, and `.restore` saves and returns to
  named restore points. `.branch` and `.diff` try a change on a branch of the database
  that can be merged or thrown away.
- `--from-sqlite shop.sqlite` copies the tables, rows, indexes, views and triggers of a
  SQLite file into the database.
- `--pgwire 127.0.0.1:5432` serves the database over the PostgreSQL wire protocol (v3).
- [llms.txt](llms.txt) and [skills/ferrousdb/SKILL.md](skills/ferrousdb/SKILL.md) describe
  the SQL for a model. A test keeps `llms.txt` in step with the SQL reference.

## Desktop app

`ferrousdb-gui app.ferrous` opens a window for browsing and editing tables, running SQL,
changing the schema, and importing or exporting CSV, JSON and SQL. Edits in the grid are
shown as SQL and written only when confirmed. An encrypted database opens with its key, and
nothing of it is kept outside its file. The interface is in English and Portuguese: it
follows the language of the system, and the View menu chooses the other.

<img src="docs/images/gui-promo.gif" width="800" alt="A tour of the desktop app in 20 seconds. A city is edited, a row deleted and one added in a table of customers; each waits as the SQL it stands for, and the three are saved together. A query is typed, the name of a table taken from what the editor offers, and its rows shown. An error is circled under the word it is about. The diagram shows the four tables and how they connect. The window is shown light and in English, and dark and in Portuguese. The icon assembles in 3D, with the name, what FerrousDB is, and where to download the app for Linux, macOS and Windows.">

The pictures of the app in it are the real window, driven by
[`gui/examples/promo.rs`](gui/examples/promo.rs); [`docs/promo`](docs/promo) makes it again.

## Build from source

Use a recent stable Rust. The oldest one the library and the shell build with is
`rust-version` in [Cargo.toml](Cargo.toml); the desktop app needs a newer one.

```sh
cargo build --release --locked                # target/release/ferrousdb
cargo test --locked
cd gui && cargo build --release --locked      # gui/target/release/ferrousdb-gui
```

| Path | Crate | |
|---|---|---|
| `src/` | `ferrous_db` | SQL engine and public API |
| `crates/ferrous-storage/` | `ferrous_storage` | Pages, B+trees, write-ahead log, encryption |
| `crates/ferrous-cli/` | `ferrous_cli` | The `ferrousdb` shell |
| `crates/ferrous-mcp/` | `ferrous_mcp` | MCP server |
| `crates/ferrous-pgwire/` | `ferrous_pgwire` | PostgreSQL wire protocol server |
| `crates/ferrous-ffi/` | `ferrous_ffi` | C ABI ([`include/ferrousdb.h`](crates/ferrous-ffi/include/ferrousdb.h)) |
| `crates/ferrous-wasm/` | `ferrous_wasm` | WebAssembly build |
| `gui/` | `ferrous_gui` | Desktop app |
| `compat/` | `ferrous_compat` | Comparison with SQLite: cases, importer, benchmark, random statements |
| `fuzz/` | `ferrous_fuzz` | Fuzz targets |

## Documentation

- [SQL reference](docs/sql.md) — accepted statements, strict types, expressions, indexes, views, triggers, CLI & dot commands
- [AI coding agents guide](docs/agents.md) — MCP server tools, `--json` NDJSON contract, `ExecutionLimits`, preview, undo, branching, and structured diagnostics
- [Language bindings & clients](docs/bindings.md) — Rust, JavaScript/TypeScript (`@ferrousdb/wasm` & Drizzle), Python (DB-API 2.0 & LangGraph), C/C++, and PostgreSQL wire clients (`--pgwire`)
- [Architecture](docs/architecture.md) — Format v2 storage engine, B+Trees, WAL, MVCC, encryption-at-rest, cost-based planner, FTS/HNSW search, and DST/fuzzing
- [FerrousDB and SQLite, statement by statement](docs/compat.md)
- [Changelog](CHANGELOG.md) · [Contributing](CONTRIBUTING.md) · [Security policy](SECURITY.md) · [Making a release](packaging/README.md)

## License

Copyright (C) 2024 Cleisson Barbosa

FerrousDB is free software: you can redistribute it and/or modify it under the terms of the
GNU Affero General Public License as published by the Free Software Foundation, either version
3 of the License, or (at your option) any later version. See [LICENSE](LICENSE). Releases up to
`0.1.0-rc.5` were published under MIT.
