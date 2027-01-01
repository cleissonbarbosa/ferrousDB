# FerrousDB Architecture

FerrousDB is organized as a modular Rust workspace with a strict separation between storage, SQL execution, wire/tool interfaces, and verification harnesses.

---

## 1. Repository & Crate Map

```mermaid
flowchart TD
    CLI["ferrous_cli (ferrousdb binary)"] --> DB["ferrous_db (SQL engine & public API)"]
    CLI --> MCP["ferrous_mcp (MCP stdio server)"]
    CLI --> PG["ferrous_pgwire (PostgreSQL v3 server)"]
    GUI["ferrous_gui (ferrousdb-gui desktop app)"] --> DB
    FFI["ferrous_ffi (C99 ABI / Python)"] --> DB
    WASM["ferrous_wasm (wasm32 / npm / website)"] --> DB
    MCP --> DB
    PG --> DB
    DB --> STORAGE["ferrous_storage (Format v2 B+Tree + WAL + VFS)"]
    COMPAT["ferrous_compat (SQLite 3.54.1 differential suite)"] -.tests.-> DB
    FUZZ["ferrous_fuzz (libFuzzer targets)"] -.fuzzes.-> DB
```

| Workspace | Crate | Purpose |
|-----------|-------|---------|
| Root (`Cargo.toml`) | `ferrous_storage` | Format v2 4 KiB pages, B+Trees, binary WAL, Clock-Sweep buffer pool, XChaCha20-Poly1305 encryption, CoW overlay, async VFS. |
| Root | `ferrous_db` | SQL dialect/parser, expression evaluator, schema/constraints, cost-based planner, Volcano executor, MVCC, CDC, FTS (BM25), Vector (HNSW), safety/branching. |
| Root | `ferrous_cli` | Interactive REPL, `--json` NDJSON mode, `--mcp`, `--pgwire`, `--from-sqlite`, dot commands. |
| Root | `ferrous_mcp` | Model Context Protocol (MCP) JSON-RPC 2.0 stdio server. |
| Root | `ferrous_pgwire` | Zero-dependency PostgreSQL wire protocol v3 server. |
| Root | `ferrous_ffi` | Panic-safe C99 ABI (`cdylib`/`staticlib`) and `include/ferrousdb.h`. |
| Root | `ferrous_wasm` | `wasm32-unknown-unknown` runtime with IndexedDB and OPFS random-access backends. |
| `gui/` | `ferrous_gui` | Cross-platform desktop app (`egui`/`eframe`) in English and Portuguese. |
| `compat/` | `ferrous_compat` | Differential test suite, random statement fuzzer, importer, and release benchmarks vs bundled SQLite 3.54.1. |
| `fuzz/` | `ferrous_fuzz` | `cargo-fuzz` targets (`parse`, `statements`, `from_bytes`, `sealed_file`) and stable helper tests. |

Keeping `gui/`, `compat/`, and `fuzz/` in independent workspaces prevents desktop graphics, bundled C SQLite, and libFuzzer dependencies from entering the root `Cargo.lock`.

---

## 2. Query Pipeline (`src/core/`)

```mermaid
flowchart LR
    SQL["SQL text + params"] --> PARSER["parser/ (FerrousDialect + token depth limits)"]
    PARSER --> CMD["SQLCommand AST"]
    CMD --> SAFETY["engine/safety.rs (ExecutionLimits & audit)"]
    SAFETY --> PLANNER["query/planner.rs (CostBasedPlanner + ANALYZE stats)"]
    PLANNER --> EXEC["query/executor.rs & advanced_sql.rs (Volcano streaming / CTEs / Windows)"]
    EXEC --> BTREE["ferrous_storage (TableBTree / IndexBTree / FTS / HNSW)"]
```

- **Strict parsing (`parser/`):** Built on `sqlparser` 0.51 with `FerrousDialect`. Syntax trees are destructured explicitly without wildcard `..` matches so unsupported clauses are never silently dropped — they always return a clear error with a hint.
- **Stack safety (`parser/limits.rs`):** Depth limits are enforced on tokens before AST construction; expressions (`Scalar`) store operator chains iteratively to prevent stack overflows.
- **Zero-copy scan paths (`query/executor.rs`):** Scans lend raw records directly from 4 KiB pages (`TableScan`, `IndexScan`), decoding only referenced columns and pushing down non-failing predicates (`Condition::never_fails`) before allocating rows.
- **What is read of the catalog once (`engine/paged.rs`, `engine/places.rs`):** a `TableDef` and an `IndexDef` are what a definition says, with what is worked out of it (defaults, generated columns, the reader of each index), shared by every statement until DDL makes others. A write transaction copies only the entry of a table whose rows it changes.
- **Cost-Based Planner (`query/planner.rs`, `query/stats.rs`):** Uses persisted `ANALYZE` statistics to pick among $O(1)$ table counts, index-only range counts, composite prefix & `DESC` index scans, bounded-heap Top-N `ORDER BY ... LIMIT`, paged hash/index joins, `FullTextIndexScan`, and `VectorKnnScan`.
- **Advanced SQL (`query/advanced_sql.rs`):** Evaluates `WITH` / `WITH RECURSIVE`, `UNION` / `INTERSECT` / `EXCEPT`, `VALUES`, correlated/uncorrelated subqueries (with decorrelation for `EXISTS`, keyed aggregates and keyed lookups), `RIGHT` / `FULL OUTER JOIN`, and window functions (with incremental partition/running-frame evaluation). `advanced_sql/condition.rs` chooses the rows of an `UPDATE` or a `DELETE` whose `WHERE` has subqueries: those that do not read the row are run once and their values take their place, so an index can still answer; the others run as in a `SELECT`. `advanced_sql/exists.rs` turns a keyed `EXISTS` into an `IN` of the values that its subquery has, which are those of the few rows around it when they are few. The values that a subquery gives an `IN` are kept in a `List` (`expr/list.rs`) that the text of the condition has only a mark of, and each row is looked up in it (a bitmap or a sorted list of integers, a hash table of texts). The tables of a database, in memory or in pages, are read where they are (`Stored`), and copied only for a part that reads them beside a table made for the query. `advanced_sql/written.rs` is the only place that writes such a query back as text, and no text in it can end early.

---

## 3. Format v2 Storage Engine (`crates/ferrous-storage/`)

### Page Layout & Integrity
- Fixed **4096-byte slotted pages** for table B+Tree leaves/interiors, index B+Tree leaves/interiors, overflow chains (for large `TEXT`/`BLOB`/`VECTOR` payloads), and freelist trunks.
- Every page carries a **page-ID-bound CRC-32C checksum** (using hardware SSE4.2 instructions when available), catching both bitrot and misdirected writes.
- **Short cells (`btree/cell.rs`):** the leaves of a database made by this version have a row id of 2 to 4 bytes and no lengths before each payload that fits in the page; the others (overflow chains, row ids that are negative or from 2²⁹ on) are marked and keep the wide form. An entry of an ascending index of one integer takes 9 bytes when the value and the row id are from 0 to 2³² − 1. Byte 1 of the page header says which form a leaf has and bit 1 of the flags in the database header says which one new leaves get, so files from older versions are read and written as they are. `VACUUM` writes them again in the short form, which older versions refuse.
- **Page 1** holds the persistent `SystemCatalog` (`Table`, `Index`, `View`, `Trigger`, `Stats`, `FullTextIndex`, `VectorIndex`, `Metadata`).
- Legacy Format v1 files are detected by header magic/version and refused cleanly without modification.

### WAL, Snapshot Isolation & MVCC
- **Clock-Sweep Buffer Pool (`pager.rs`):** Bounded memory cache evicting cold pages while tracking dirty pages per write transaction and $O(\text{dirty pages})$ savepoints.
- **Binary Write-Ahead Log (`<db>.wal`, `wal.rs`):** Append-only frames protected by chained 64-bit CRC-32C checksums. Readers capture an immutable WAL snapshot index so concurrent reads never block writes; torn tails after power loss are ignored on recovery.
- **One wait per commit:** a commit writes its frames in blocks of 64 KiB and syncs once. Where a file that does not grow is written and synced in less time (`VfsFile::faster_in_place`, on Linux), the log is made longer with zeros from the second commit, 256 KiB to 1 MiB, and only the data is synced. A log that is full, of up to 16 MiB, starts over in the same file and keeps its length. What is after the last frame has not the salts of the log's header: recovery stops there, and another process tells by it, not by the length of the file, that nothing was committed. The last process to close takes the space off.
- **What a commit leaves out:** the page of the header is written only when something of it changes, which the rows changed in place do not. So a commit is told by the frames in the log and not by the change counter. Each process with the log open has a shared lock on it, and the log starts over only under an exclusive one: while the lock is held, its header is known and is not read again.
- **Pages kept over a checkpoint:** the frames of a log that starts over are in the database file, so the pages in memory that are the last of each go on being good, under the new generation of the log, and the others are dropped. The writer takes a page out of the pool to change it, and copies it only when a reader has it too.
- **New pages at once (`pager/new_pages.rs`):** a commit that would fill the log writes the pages it adds after the end of the database file straight to it, syncs them, and only then commits the changed pages through the log and checkpoints. Before that commit nothing refers to the new pages, so a crash leaves the database as it was. It is not done with other processes or readers around; with `wal_autocheckpoint: 0` every page goes through the log, as replication needs.
- **Checkpoint:** the log is synced before any page of the database file is written over, if it is not known to be on the disk (`SyncMode::Normal`, or commits that another process left there). The pages are copied, what is after the end of the database is cut, the file is synced, and only then the log starts over, with a new header. That header is synced by the next commit, before it writes over the frames of before: a disk that wrote them out of order could otherwise bring back the first of them.
- **Creation (`pager/creation.rs`):** a new file is written without a sync, and the first commit has the whole of it in the log. A file that a crash leaves incomplete before that is made again, empty.
- **Cross-Process Safety:** `Pager` coordinates opens, checkpoints, copies, and WAL frame application with OS file locks (respecting Windows mandatory locking semantics via `VfsFile::locks_are_mandatory`). A writer holds its lock for the whole transaction. It is on the database file, except where a lock stops reads too, as on Windows: there it is on `<db>.wal.lock` (`pager/writer_lock.rs`). Whoever has the database open has a shared lock on the log, or on the database file on Windows, where it would stop the writes to the log; the database file is written only under the exclusive one. A new snapshot checks for external commits even while other snapshots remain active. Appending committed frames keeps earlier read marks valid.
- **Optimistic MVCC (`BEGIN CONCURRENT`):** Tracks read/write page sets and table versions directly on the `Pager`/`WriteTx` and enforces First-Committer-Wins (`FerrousDBError::Conflict`).
- **Replication & CDC:** Committed WAL frames can be exported and replayed on replicas (`export_wal_frames_since` / `apply_wal_frames`); `CdcHub` broadcasts committed row/DDL events over bounded channels with zero overhead when unused.

### Pluggable VFS, Encryption & CoW Branches
- **`Vfs` trait (`vfs.rs`):** `OsVfs` (production disk), `MemoryVfs` (`:memory:` and tests), `FaultInjectVfs` (power-loss and torn-sector simulation), and object-safe `DynVfsBackend` (used by browser OPFS).
- **`EncryptedVfs` (`crypto.rs`):** Pure-Rust RFC 8439 **XChaCha20-Poly1305** block-level authenticated encryption aligned to database pages and WAL frames so torn encrypted writes never corrupt earlier committed frames.
- **`CowOverlayVfs` (`cow.rs`):** Isolates branch writes in an overlay costing $O(\text{dirty pages})$ while sharing read-only base pages with the parent database.

---

## 4. Full-Text & Vector Search (`src/core/search/`)

- **Full-Text Search (`fts.rs`):** `CREATE FULLTEXT INDEX` persists an inverted `IndexBTree` with document lengths and per-term frequencies for Okapi BM25 ranking (`FTS_MATCH`, `FTS_SCORE`), supporting prefix (`term*`), exclusion (`-term`) and phrase (`"two words"`) queries. Terms are ranked without fetching a row; the index keeps no positions, so a phrase reads the text of the rows that have all its words.
- **Vector Search (`vector.rs`):** `VECTOR` columns store compact `f32` vectors; `CREATE VECTOR INDEX ... [USING cosine|l2]` maintains an incremental per-node persisted HNSW graph ($O(M \log N)$ paged insert/delete and lazy paged KNN search).
- **Hybrid Search:** Combines BM25 and HNSW results using Reciprocal Rank Fusion (`Connection::hybrid_search` or SQL CTEs).

---

## 5. Verification & Durability Guarantees

FerrousDB relies on four complementary verification layers:

1. **Deterministic Simulation Testing (DST):** `FaultInjectVfs` injects unsynced-write drops and torn sector writes across crash recovery, XChaCha20-Poly1305 encryption, MVCC, and randomized state-machine tests (`make test-dst`, plus weekly extended runs in `.github/workflows/fuzz-dst.yml`).
2. **Differential Testing vs SQLite 3.54.1 (`compat/`):** 756 curated cases (auto-generating [docs/compat.md](compat.md)) plus a seeded randomized twin-execution fuzzer that shrinks any unexpected divergence to a minimal SQL reproducer.
3. **Continuous Fuzzing (`fuzz/`):** Four `cargo-fuzz` targets verify that parsing, statement execution, rollback invariants, physical integrity, and binary decoding never panic on arbitrary inputs.
4. **End-to-End Packaging & Bindings CI:** Every PR tests the 7-crate workspace across Linux/macOS/Windows, MSRV Rust 1.89, desktop GUI, WASM + `@ferrousdb/wasm`, `ferrous_ffi` + Python DB-API/LangGraph, formatting, strict Clippy, version/license consistency, and `cargo audit`.
