# Changelog

All notable changes to FerrousDB are documented in this file.

## Unreleased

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
