# Changelog

All notable changes to FerrousDB are documented in this file.

## Unreleased

### Breaking changes

- New database files have shorter cells in the leaves of their trees, and say so in the header
  (bit 0 of its flags). Versions before this one refuse them with `unsupported header flags
  0x0001`. Files that they wrote are read and written as they were, and can still be opened
  with them, until a `VACUUM` with this version writes them again in the new form.
- The Rust parser's `SQLCommand::CreateView::query` field is now a `SourceQuery`.
  Match `SourceQuery::Select` for a plain `SELECT` or `SourceQuery::Extended` for SQL
  handled by the advanced query engine. ([#10])
- `AuditEntry` has a new public field, `transaction: Option<u64>`: code that builds one with a
  struct literal must set it (`None` outside a transaction). It is left out of the JSON of the
  audit log when `None`, and logs written before it read back with `None`.
- `PRAGMA audit_log` has one more column, `transaction`, after the others.
- `FerrousDBError` has a new variant, `WrongKey { path }`: the key given does not open an
  encrypted file (it is not the key it was written with, or the file was changed). A `match` on
  `FerrousDBError` without `_` must handle it. `Database::open_encrypted` with a wrong key gives
  it in the place of an `IoError`; its `ErrorCode` is still `Io`.

### Added

- `Connection::branch_connection` opens an inactive branch independently while the live database
  stays on its current branch. It supports encrypted and read-only connections. ([#12])
- `AsyncDatabase::connect` and `connect_with_limits` give an `AsyncConnection`: one connection,
  on a thread of its own, whose futures are `Send`. It keeps a transaction across statements
  (`begin`, `commit`, `rollback`, `transaction`), its `ExecutionLimits` (`set_limits`), and runs
  statements with parameters (`execute_with`, `query_with`) or any method of `Connection`
  (`run`). A transaction left open is rolled back when it is dropped. ([#8])
- `AsyncDatabase::execute_with` and `query_with`, for one statement with parameters. ([#8])
- `.history` shows ` tx=#N` for a step that ran in a transaction.
- `FerrousDB::open_encrypted(path, key)` opens a file encrypted as `Database::open_encrypted`
  writes it, with or without its WAL, and `FerrousDB::is_encrypted` tells one. Whatever it
  writes is encrypted with the key: the file, the temporary file of each save, and copies made
  with `save_copy`. It keeps no statement log. A file that is not encrypted is refused.
- `ferrous_storage::encrypt_file` and `decrypt_file` encrypt and decrypt a whole database file;
  `is_encrypted` and `is_authentication_failure` tell an encrypted file and a block a key does
  not open.
- The desktop app opens encrypted databases. It asks for the key, 64 hexadecimal digits (the
  32 bytes the library takes), and keeps it only while the database is open. A key that does
  not open the file is told in the dialog, and nothing is changed. Nothing of an encrypted
  database is kept outside its file: its tabs, saved queries and history last only while it is
  open.

### Changed

- A prepared `INSERT` of one row, run in a transaction, looks its keys up and writes the row
  where it found that it goes, in one pass over each tree. With the shorter cells and what
  follows, loading 100,000 orders with an index and a foreign key went from 2.1× SQLite's time
  to 0.6×.
- A commit that adds more pages than the log keeps before a checkpoint writes the new pages to
  the database file, once, and only the pages that were there to the log. It is not done while
  another process has the database open or a snapshot is being read. A program that sends the
  log to replicas with `export_wal_frames_since` has every page in it with
  `OpenOptions::wal_autocheckpoint` at 0.
- The log is made longer than it has to be, from the second commit, so that the next ones are
  written where the file already has space and only their data is synced. On ext4 a commit
  waits for half the time. On Linux only; the space left is taken off when the database is
  closed.
- Creating a database file does not wait for the disk: the first commit does.
- Release builds are optimized across crates (`lto = "fat"`, `codegen-units = 1`), and take
  longer to make.

### Fixed

- Prepared inserts in a transaction avoid rebuilding rows that already match
  the table. Numeric range counts and limited sorts can skip decoding rows,
  and indexed lookups reuse the table root across matches.
- Checkpoints copy consecutive WAL frames in blocks. Page reads avoid an
  extra copy, and x86-64 CPUs with SSE4.2 compute page checksums in parallel
  without changing the file format.
- SQLite imports now reuse prepared inserts for groups of up to 32 rows in the
  shell, Rust API and `ferrous-compat`. Failed groups are retried one row at a
  time so valid rows are kept and refusals are reported individually.
- `CREATE VIEW` accepts CTEs, derived tables and scalar or correlated subqueries. It
  validates output types and dependencies against the schema, including empty tables. ([#10])
- New reads see commits from other processes even while earlier local snapshots are active.
  Earlier snapshots retain their original view. ([#13])
- Full-text search folds Unicode diacritics in documents and queries. Existing full-text
  indexes use a text scan until rebuilt by `VACUUM`. ([#11])
- `ALTER TABLE` preserves uniqueness on rebuilt indexes, including partial indexes. ([#9])
- An encrypted file was still written when there were no random bytes for the nonce of a
  block: the nonce was then only a counter, which starts again with each opening, so it could
  repeat with the same key. Nothing is written then; the write fails.
- `restore_to`, `branch_switch`, `branch_diff` and `branch_merge` failed on a database opened
  with `Database::open_encrypted`: they read the snapshots, which are encrypted, as plain bytes.
  They now read them through the key of the database. ([#5])
- A column named `key`, `fulltext` or `spatial` without quotes, as in
  `CREATE TABLE t (key TEXT PRIMARY KEY)`, was read as a MySQL index and refused. It is a column
  now, as in SQLite; `KEY name (a)` inside `CREATE TABLE` is still refused. ([#6])
- The audit log of an encrypted database was written in plain text, statements in
  `BEGIN ... COMMIT` were not recorded, and prepared statements were not recorded. The log is now
  encrypted with the key of the database (a log in plain text is encrypted the next time it is
  written). A statement in a transaction is recorded when the transaction ends: `ok` if it is
  committed, `rolled_back` if not, or if `ROLLBACK TO` undid it. A committed transaction has one
  restore point and is undone whole. ([#7])

[#5]: https://github.com/cleissonbarbosa/ferrousDB/issues/5
[#6]: https://github.com/cleissonbarbosa/ferrousDB/issues/6
[#7]: https://github.com/cleissonbarbosa/ferrousDB/issues/7
[#8]: https://github.com/cleissonbarbosa/ferrousDB/issues/8
[#9]: https://github.com/cleissonbarbosa/ferrousDB/issues/9
[#10]: https://github.com/cleissonbarbosa/ferrousDB/issues/10
[#11]: https://github.com/cleissonbarbosa/ferrousDB/issues/11
[#12]: https://github.com/cleissonbarbosa/ferrousDB/issues/12
[#13]: https://github.com/cleissonbarbosa/ferrousDB/issues/13

## 0.1.0 — 2026-12-06

First public release of FerrousDB, following pre-releases `0.1.0-rc.1` through `0.1.0-rc.5`.

### License

- Starting with `0.1.0`, FerrousDB is licensed under the GNU Affero General Public License,
  version 3 or any later version (`AGPL-3.0-or-later`), across all crates, the shell, the
  desktop app, the C library, the npm and Python packages, and the container image. Earlier
  pre-releases up to `0.1.0-rc.5` remain under MIT.

### Changes since `0.1.0-rc.5`

- **Desktop app in English and Portuguese:** `ferrousdb-gui` follows the system language
  (`LANGUAGE`, `LC_ALL`, `LC_MESSAGES`, and `LANG` on Linux; preferred languages on macOS and
  Windows), defaulting to English when not Portuguese. The language can be switched in
  **View › Português / English** and is persisted in `gui.json` alongside locale-aware number
  formatting.
- **Release & package hygiene:** Every published Rust crate, npm package, and Python package
  now bundles the `AGPL-3.0-or-later` `LICENSE` file; `ferrous_db` excludes repo-only media
  and website files from its crate tarball; the release workflow validates all package versions
  and publishes the full 7-crate workspace together.
- **Docs & website:** Updated `README.md`, the GitHub Pages landing page (`site/index.html`),
  and npm/PyPI package READMEs for the `0.1.0` release.

### Highlights of `0.1.0`

#### Format v2 Storage Engine (`ferrous_storage`)
- 4 KiB slotted pages, overflow chains, freelist trunks, and page-ID-bound CRC-32C checksums
  (with SSE4.2 acceleration where available).
- Clock-Sweep buffer pool and binary `<db>.wal` Write-Ahead Log with chained 64-bit CRC-32C,
  multi-reader Snapshot Isolation, cross-process WAL refresh, crash recovery ignoring torn
  tails, and `CheckpointMode::Passive` / `Truncate`.
- Iterative on-disk `TableBTree` and `IndexBTree` with bidirectional cursors, leaf coalescing
  on sparse deletes, `VACUUM` compaction, Page 1 `SystemCatalog`, and full physical integrity
  verification (`check_physical_integrity`).
- Pluggable `Vfs` (`OsVfs`, `MemoryVfs`, `FaultInjectVfs` for Deterministic Simulation Testing,
  object-safe `DynVfsBackend`), Copy-on-Write `CowOverlayVfs`, native RFC 8439
  **XChaCha20-Poly1305** block-level authenticated encryption (`Database::open_encrypted`), and
  runtime-agnostic `AsyncVfs` / `AsyncDatabase`.
- Optimistic MVCC (`BEGIN CONCURRENT` with First-Committer-Wins conflict detection),
  bounded `CdcHub` change-data-capture streaming (`Database::subscribe_cdc`), and physical WAL
  frame export/apply for replica sync.

#### PostgreSQL-Strict SQL Engine & Query Optimizer (`ferrous_db`)
- Strict types (`INTEGER`, `REAL`, `TEXT`, `BOOLEAN`, `BLOB`, `VECTOR`), strict SQLite/ORM
  type aliases, explicit `CAST`, no implicit type coercion, always-enforced foreign keys with
  `ON DELETE` / `ON UPDATE` (`CASCADE`, `SET NULL`), `CHECK`, `UNIQUE`, single & composite
  `PRIMARY KEY`, `INTEGER PRIMARY KEY AUTOINCREMENT`, `DEFAULT` expressions, and `STORED` /
  `VIRTUAL` generated columns.
- Full DML & DDL: `INSERT ... VALUES`, `INSERT ... SELECT` (including `WITH` and compound
  queries), `INSERT OR IGNORE`, `INSERT OR REPLACE`, `ON CONFLICT ... DO NOTHING | DO UPDATE`,
  `UPDATE ... FROM`, `RETURNING` on `INSERT`/`UPDATE`/`DELETE`, `ALTER TABLE`, `CREATE TEMP
  TABLE`, `CREATE TABLE ... AS SELECT`, views, `AFTER` triggers, transactions, and nested
  `SAVEPOINT`s.
- Analytical SQL: `WITH` / `WITH RECURSIVE` CTEs, `UNION` / `UNION ALL` / `INTERSECT` /
  `EXCEPT`, `VALUES` queries, correlated & uncorrelated subqueries (`EXISTS`, `IN`, scalar),
  `INNER` / `LEFT` / `RIGHT` / `FULL OUTER` / `CROSS` joins, aggregates with `FILTER (WHERE ...)`,
  and window functions (`ROW_NUMBER`, `RANK`, `DENSE_RANK`, `LAG`, `LEAD`, `FIRST_VALUE`,
  `LAST_VALUE`, and aggregate windows with `ROWS`/`RANGE` frames).
- Cost-based query planner (`ANALYZE`) and Volcano streaming executor with lent-row scans,
  $O(1)$ table counts, index-only range counts, composite prefix & `DESC` index scans,
  bounded-heap Top-N `ORDER BY ... LIMIT`, paged hash/index joins, `EXPLAIN QUERY PLAN`, and
  prepared statements with parameter binding (`?`, `?1`).
- Built-in **Full-Text Search** (`CREATE FULLTEXT INDEX`, Okapi BM25, `FTS_MATCH`, `FTS_SCORE`),
  **Vector Search** (`VECTOR` type, `VEC_*` metrics, persisted HNSW graph `CREATE VECTOR INDEX`),
  and **Hybrid Search** Reciprocal Rank Fusion (`Connection::hybrid_search`).

#### Built for Coding Agents
- **Actionable diagnostics:** Structured `Diagnostic` (`code`, `numeric_code`, `variant`,
  `message`, `location`, `hint`, `suggestions` via Levenshtein closest names) alongside
  `FerrousDBError` — 100% hint coverage on *Not supported* SQL refusals.
- **Engine-enforced safety limits:** `ExecutionLimits` (`--read-only`, `--no-write`,
  `--no-schema`, `--no-drop`, `--require-where`, `--max-rows N`) enforced inside the engine for
  CLI, MCP, pgwire, C-ABI, and WASM alike.
- **Preview, audit history, restore points & branches:** Savepoint dry-run `preview` / `.preview`
  (with volatile-function detection), step-level audit trail and surgical `.undo` / `.history`,
  named Format v2 restore points (`.restore`), and database branching, diffing, and three-way
  merging (`.branch`, `.diff`, plus $O(\text{dirty pages})$ CoW branches).
- **MCP & PostgreSQL Wire Protocol:** Built-in MCP stdio server (`ferrousdb --mcp`,
  `crates/ferrous-mcp`) with `--mcp-config <claude|codex|cursor|gemini|all>`, PostgreSQL v3
  wire server (`ferrousdb --pgwire`, `crates/ferrous-pgwire`), zero-dependency pure-Rust
  SQLite 3 importer (`--from-sqlite` / `.import-sqlite`), NDJSON `--json` output, auto-verified
  `llms.txt`, and coding-agent skill (`skills/ferrousdb/SKILL.md`).

#### Desktop App, Bindings & Distribution
- **Desktop app (`ferrousdb-gui`):** Cross-platform GUI in English and Portuguese with data
  grid editing and SQL review, SQL editor with autocomplete, schema editor & ER diagram, views,
  CSV/JSON/SQL import & export, and integrity checking.
- **7 Rust crates** on crates.io (`ferrous_storage`, `ferrous_db`, `ferrous_cli`, `ferrous_ffi`,
  `ferrous_wasm`, `ferrous_mcp`, `ferrous_pgwire`), stable C99 ABI (`include/ferrousdb.h`),
  WebAssembly npm package (`@ferrousdb/wasm` with `better-sqlite3`-compatible persistence and
  Drizzle ORM adapter), Python package (`ferrousdb` with PEP 249 DB-API 2.0 and LangGraph
  `FerrousSaver`), multi-arch container image (`ghcr.io/cleissonbarbosa/ferrousdb`), Linux
  `.deb`/`.rpm`/`.tar.gz`, macOS universal `.dmg`/`.tar.gz`, Windows `.zip`, and a live
  in-browser WebAssembly SQL playground on GitHub Pages.

#### SQLite 3.54.1 Compatibility (`docs/compat.md`)
- Across 756 differential test statements: **604** identical, **12** identical values with
  different unaliased column names, **38** refused as unsupported (100% with hints), **58**
  refused by stricter typing/rules (94% with hints), **37** deliberate semantic differences,
  **7** looser, and **0** crashes.
