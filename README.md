# FerrousDB

An embedded SQL database engine written in Rust with PostgreSQL-strict typing and a
paged B+Tree + Write-Ahead Log (WAL) storage engine. Organized as a Cargo workspace:

- `ferrous_storage` ([crates/ferrous-storage/](crates/ferrous-storage)) — Format v2 paged storage engine (VFS, 4 KiB slotted pages with CRC-32C, Clock-Sweep buffer pool, binary WAL with multi-reader Snapshot Isolation & WAL-frame replication, XChaCha20-Poly1305 encryption at rest, async I/O, on-disk `TableBTree` & `IndexBTree`, persistent `SystemCatalog`)
- `ferrous_db` (root crate) — SQL parser, cost-based planner (`ANALYZE`), Volcano streaming executor, advanced relational engine (CTEs, set ops, subqueries, window functions), optimistic MVCC (`BEGIN CONCURRENT`), CDC, Full-Text Search (BM25), Vector Search (HNSW), and public `Database` / `Connection` / `AsyncDatabase` APIs
- `ferrousdb` ([crates/ferrous-cli/](crates/ferrous-cli)) — interactive command-line shell (`--json`, `--read-only`, `--mcp`, `--mcp-config`, `--pgwire`, `--from-sqlite`, safety limits, `.preview`, `.history`, `.undo`, `.restore`, `.branch`, `.diff`, `.import-sqlite`)
- `ferrous_mcp` ([crates/ferrous-mcp/](crates/ferrous-mcp)) — Model Context Protocol (MCP `2026-07-28` stateless & legacy) stdio server
- `ferrous_pgwire` ([crates/ferrous-pgwire/](crates/ferrous-pgwire)) — zero-dependency PostgreSQL Wire Protocol v3 server (`ferrousdb --pgwire 127.0.0.1:5432`)
- `ferrous_ffi` ([crates/ferrous-ffi/](crates/ferrous-ffi)) — stable C-ABI (`cdylib`/`staticlib`) with `include/ferrousdb.h` and Python PEP 249 DB-API 2.0 + LangGraph `FerrousSaver` package ([packaging/python/](packaging/python))
- `ferrous_wasm` ([crates/ferrous-wasm/](crates/ferrous-wasm)) — `wasm32-unknown-unknown` runtime, browser OPFS/IndexedDB bridge, and npm package with `better-sqlite3`-compatible persistence & Drizzle ORM adapter ([packaging/npm/](packaging/npm))
- `ferrousdb-gui` ([gui/](gui)) — desktop client with its interface in Portuguese

> [!NOTE]
> **Status: Early Beta (Pre-1.0).** FerrousDB's Format v2 storage engine is tested continuously with deterministic power-loss/torn-write simulation (DST), libFuzzer targets, and 724 differential SQLite compatibility tests (`0` crashes). APIs and minor on-disk metadata extensions may still evolve before `1.0`.

## Why FerrousDB for AI Agents & Local-First Apps

```sh
# 1. Import an existing SQLite database in one command
ferrousdb --from-sqlite app.sqlite app.ferrous

# 2. Preview a risky change before it touches disk, with engine-enforced guardrails
ferrousdb --require-where --no-drop --max-rows 100 app.ferrous
sql> .preview UPDATE users SET role = 'member' WHERE active = false;
sql> DELETE FROM users;
Error: Limit exceeded: DELETE without WHERE is disallowed by connection limits
Hint: Add a WHERE clause to restrict affected rows, or re-open without --require-where.

# 3. Experiment on an isolated branch, inspect the diff, and 3-way merge back to main
sql> .branch create migration-test
sql> .branch switch migration-test
sql> ALTER TABLE users ADD COLUMN verified BOOLEAN DEFAULT FALSE;
sql> .diff main migration-test
sql> .branch switch main
sql> .branch merge migration-test --preview
sql> .branch merge migration-test

# 4. Inspect audited writes and surgically undo mistakes step-by-step
sql> .history 10
sql> .undo 1

# 5. Connect any PostgreSQL client/ORM (psql, DBeaver, Drizzle, Prisma, SQLAlchemy)
ferrousdb --pgwire 127.0.0.1:5432 app.ferrous
```

## Features

- **Tables:** `CREATE`, `ALTER` and `DROP TABLE`, with `NOT NULL`, `UNIQUE`,
  `PRIMARY KEY`, `CHECK`, `DEFAULT` and `REFERENCES` (with `CASCADE` and `SET NULL`). The types
  are `INTEGER`, `REAL`, `TEXT`, `BOOLEAN`, `BLOB`, and `VECTOR`.
- **Triggers:** `AFTER INSERT`, `UPDATE` or `DELETE`, for each row.
- **Views:** `CREATE` and `DROP VIEW`. They are read-only.
- **Data:** `INSERT` of one or many rows, `INSERT OR IGNORE`, `INSERT OR REPLACE` / `REPLACE INTO`,
  `INSERT ... ON CONFLICT (...) DO NOTHING | DO UPDATE SET ...` (`excluded.<col>`), `UPDATE`,
  `DELETE`, `RETURNING`, `NULL`, and generated columns (`GENERATED ALWAYS AS (...)`, `STORED` or `VIRTUAL`).
- **Queries:** `JOIN`, `LEFT JOIN`, `RIGHT JOIN`, `FULL OUTER JOIN` and `CROSS JOIN`, `WHERE`,
  `DISTINCT`, `GROUP BY`, `HAVING`, `ORDER BY` (with `COLLATE`), `LIMIT`, `OFFSET`, `COUNT`,
  `SUM`, `AVG`, `TOTAL`, `MIN`, `MAX`, `GROUP_CONCAT`, `STRING_AGG`, `rowid`, CTEs
  (`WITH` and `WITH RECURSIVE`), set operations (`UNION`, `UNION ALL`, `INTERSECT`, `EXCEPT`),
  uncorrelated & correlated subqueries (`FROM (SELECT ...)`, `IN (SELECT ...)`, `EXISTS`, scalar),
  and window functions (`ROW_NUMBER`, `RANK`, `DENSE_RANK`, `LAG`, `LEAD`, `FIRST_VALUE`, `LAST_VALUE`,
  window `SUM`/`COUNT`/`AVG`/`MIN`/`MAX`).
- **Expressions:** arithmetic, the bits of numbers, `||`, `LIKE`, `GLOB`, `IS`, `IN`, `BETWEEN`,
  `COLLATE`, `CASE`, `CAST`, `->` and `->>`, SQLite's functions of text (`TRIM`, `INSTR`,
  `PRINTF`, ...), numbers (`ROUND`, `MOD`, ...), dates (`DATE`, `STRFTIME`, ...) and JSON
  (`JSON_OBJECT`, `JSON_EXTRACT`, ...), plus Full-Text (`FTS_MATCH` with prefix `*` & `-negation`,
  `FTS_SCORE`) and Vector (`VEC`, `VEC_DIMS`, `VEC_NORM`, `VEC_COSINE_DISTANCE`, `VEC_L2_DISTANCE`,
  `VEC_DOT`) functions.
- **Transactions & Concurrency:** `BEGIN`, `BEGIN CONCURRENT` (paged optimistic MVCC with
  First-Committer-Wins conflict detection), `COMMIT`, `ROLLBACK` and named savepoints.
- **Indexes, Maintenance & Optimizer:** `CREATE [UNIQUE] INDEX` (single & composite),
  `CREATE FULLTEXT INDEX` (persisted zero-row-fetch BM25 inverted index), `CREATE VECTOR INDEX`
  (incremental binary per-node HNSW graph with cosine/L2 metrics), `ANALYZE` statistics,
  `VACUUM`, `PRAGMA` introspection (`table_info`, `index_list`, `user_version`, `journal_mode`,
  `integrity_check`, `foreign_key_check`), virtual `sqlite_schema`/`sqlite_master`, cost-based
  query planner (streaming scans, paged Hash/Index joins, Top-N heap, FTS & HNSW KNN routing),
  and `EXPLAIN QUERY PLAN`.
- **Security, Replication & Async:** transparent XChaCha20-Poly1305 encryption at rest
  (`Database::open_encrypted`), bounded Change Data Capture (`Database::subscribe_cdc` /
  `subscribe_cdc_bounded`), physical WAL frame replication (`export_wal_frames_since` /
  `apply_wal_frames`), pluggable `DynVfsBackend` (`Database::open_with_vfs`), and runtime-agnostic
  `AsyncDatabase` + `AsyncVfs`.
- **AI-Agent Safety & Tooling:** structured `Diagnostic` (`code`, `location`, actionable `hint`, Levenshtein `suggestions`, 100% hint coverage on *Not supported* SQLite refusals), NDJSON `--json` & `--read-only` CLI modes, MCP stdio server (`ferrousdb --mcp`), PostgreSQL v3 wire server (`ferrousdb --pgwire`), pure-Rust SQLite 3 importer (`--from-sqlite` / `.import-sqlite`), engine-enforced `ExecutionLimits` (`--require-where`, `--no-drop`, `--no-write`, `--no-schema`, `--max-rows`), savepoint `preview` with volatile-function detection, step-level audit trail (`PRAGMA audit_log`, `.history`, `.undo`, MCP `history`/`undo`), Format v2 restore points, `.branch` / `.diff` / `.branch merge` (3-way conflict detection) + page-level `CowOverlayVfs` (`Database::open_cow_branch`), hybrid FTS + Vector RRF search (`Connection::hybrid_search`), [llms.txt](llms.txt), and Agent Skill ([skills/ferrousdb/SKILL.md](skills/ferrousdb/SKILL.md)).
- **Ecosystem & Library:** C-ABI (`crates/ferrous-ffi`), Python PEP 249 DB-API 2.0 + LangGraph `FerrousSaver` ([packaging/python](packaging/python)), paged WebAssembly runtime (`crates/ferrous-wasm`) & npm package with `better-sqlite3`-style persistence & Drizzle ORM adapter ([packaging/npm](packaging/npm)), Homebrew formula ([packaging/homebrew/ferrousdb.rb](packaging/homebrew/ferrousdb.rb)), curl installer ([packaging/install.sh](packaging/install.sh)), and `cargo-binstall` metadata.
- **GUI:** grid to sort, filter and edit rows, with changes reviewed as SQL before they
  are written; SQL editor; schema editor and diagram; views; import and export of CSV,
  JSON and SQL.

Not supported: `NATURAL JOIN`, `BEFORE` and `INSTEAD OF` triggers, exact decimal types,
table-valued functions in `FROM` such as `json_each`, local time (`localtime`), `CREATE TEMP TABLE`,
and schemas or attached databases (`other.t`). Each is refused with an error.
[docs/compat.md](docs/compat.md) shows the results of the SQLite compatibility suite.

## Install

Each [release](https://github.com/cleissonbarbosa/FerrousDB/releases) has the shell and
the GUI for x86-64 and ARM64. Until `0.1.0-rc.1` is out, [build from source](#build).

| System | Shell | GUI |
|--------|-------|-----|
| Linux | `.deb`, `.rpm`, `.tar.gz` | `.deb`, `.rpm`, `.tar.gz` |
| macOS | `.tar.gz` | `.dmg` |
| Windows | `.zip` | `.zip` |

The files are not signed, so macOS and Windows warn when the GUI is first opened. Check
where a file came from with `gh attestation verify FILE --repo cleissonbarbosa/FerrousDB`.

The shell is also a container image. Pre-releases have no `latest`, so name the version:

```sh
docker run --rm -it --volume ferrousdb:/data ghcr.io/cleissonbarbosa/ferrousdb:0.1.0-rc.1
```

## Build

Needs Rust 1.89 for the library and the shell, and 1.95 for the GUI.

```sh
cargo build --release                # target/release/ferrousdb
cargo test --locked

cd gui
cargo build --release                # gui/target/release/ferrousdb-gui
cargo test --locked --lib
```

## Run the REPL

```sh
ferrousdb data.ferrous                        # reads statements from the terminal or a pipe
ferrousdb data.ferrous -c "SELECT * FROM t"   # runs one and exits
```

```sql
CREATE TABLE people (id INTEGER PRIMARY KEY, name VARCHAR(10) NOT NULL, age INT, active BOOLEAN);
INSERT INTO people VALUES (1, 'Ann', 31, true), (2, 'Bob', NULL, false);
INSERT INTO people (id, name) VALUES (3, 'Cy');
SELECT name, age FROM people WHERE age > 10 OR age IS NULL ORDER BY age;
```

```text
Table 'people' created successfully
2 row(s) inserted into table 'people'
Data inserted into table 'people' successfully
name |  age
-----+-----
Bob  | NULL
Cy   | NULL
Ann  |   31
(3 rows)
```

`.help` lists the dot commands: `.analyze`, `.checkpoint`, `.tables`, `.schema`, `.indexes`, `.read`, `.exit`.

## Run the GUI

```sh
ferrousdb-gui data.ferrous
```

## Use it as a library

```toml
[dependencies]
ferrous_db = { path = "/path/to/FerrousDB" }
```

```rust
use ferrous_db::{params, Database, Output};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = Database::open("example.ferrous")?; // or Database::in_memory()
    let mut conn = db.connect();

    conn.execute("CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY, name TEXT)")?;
    // Values for `?` are never read as SQL, whatever is in them. `None` is NULL.
    conn.execute_with(
        "INSERT INTO users VALUES (?, ?), (?, ?)",
        params![1, "Ann", 2, "Bob; --"],
    )?;

    if let Output::Rows(result) = conn.execute("SELECT * FROM users WHERE id > 1")? {
        println!("{:?}", result.rows); // [[Some(Integer(2)), Some(Text("Bob; --"))]]
    }
    Ok(())
}
```

## Coming from SQLite

`ferrous-compat`, in [compat/](compat), runs the same SQL in SQLite and in FerrousDB:

```sh
cd compat
cargo run --release -- import shop.sqlite shop.ferrous   # copies a database, and lists what was refused
cargo run --release -- run script.sql                    # lists the statements that are not the same
cargo run --release -- bench                             # times the same work in both
cargo run --release -- random                            # random statements in both: each kind of difference, cut down
```

## Good to know

- **Paged storage + WAL (Format v2):** Data and indexes live in 4 KiB slotted B+Tree pages
  protected by per-page CRC-32C checksums. Writes append only modified pages to `<name>.wal`
  and checkpoint back into the main file automatically (`CheckpointMode::Passive` / `Truncate`).
- **Concurrency:** `Database` is `Clone + Send + Sync` and supports multiple concurrent
  `Connection` readers with Snapshot Isolation alongside a single serialized writer.
- **Format versioning:** Format v2 replaces legacy v1 files. Earlier format versions are
  refused cleanly and left untouched.
- **Indexes:** Single-column indexes, `PRIMARY KEY` and `UNIQUE` indexes are persisted on disk
  and used for equality, range scans, joins, `COUNT(*)`, and `ORDER BY ... LIMIT`. `EXPLAIN QUERY PLAN`
  shows the chosen access path.
- `VARCHAR(n)` does not limit the length. `INTEGER` and `REAL` are 64-bit.

## Documentation

- [SQL reference](docs/sql.md)
- [FerrousDB and SQLite](docs/compat.md), statement by statement
- [Changelog](CHANGELOG.md)
- [Making a release](packaging/README.md)

## License

MIT. See [LICENSE](LICENSE).
