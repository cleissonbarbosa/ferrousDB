# AGENTS.md

This file provides guidance to Codex / AI agents when working with code in this repository.

FerrousDB is an embedded SQL database written in Rust with PostgreSQL-strict typing and a Format v2 paged B+Tree + Write-Ahead Log (WAL) storage engine.

## Direction: a database for AI agents

The aim, set on 2026-12-03, is that FerrousDB be the embedded database that AI agents which write software (Claude Code, Codex, Cursor, Gemini CLI and the like) use most easily and with the least harm. Features alone do not set it apart: Turso has MVCC, vector and full-text search, CDC, encryption and an MCP server too. What should is how it treats an agent:

- **It teaches:** an error tells the agent what to write instead.
- **It is safe to hand to an agent:** what a statement would change can be seen before it runs and undone after, and limits are enforced by the engine.
- **It branches:** an agent can try a change on a copy, compare it with the original and throw it away.

Rules for any change that touches these:

- **Errors are read by a model that will try again.** Say what was refused, where in the statement, and what is accepted instead; an unknown table or column comes with the closest names. Keep a hint apart from the message: `compat/src/random/refusal.rs` tells deliberate refusals by their message, and `docs/sql.md` copies messages from runs.
- **Output has a form for programs.** What the shell prints for a person also has an NDJSON form (`--json`); changes to that JSON contract require a line under `Breaking changes`.
- **Limits live in the engine.** Read only, no `UPDATE`/`DELETE` without `WHERE`, a cap on rows changed: enforced for every way in (shell, MCP, C API, WASM), never only by a prompt or by one client.
- **One way of running statements.** The MCP server, the skill and `llms.txt` sit on the shell and the library and never run statements another way.
- **New shell modes are options or dot commands** (`--json`, `--read-only`, `--mcp`, `.branch`), not subcommands: the first argument that is not an option is the database (`crates/ferrous-cli/src/args.rs`).

## Cargo workspaces

- **Root workspace (`Cargo.toml`)** — 7 crates:
  - `ferrous_storage` (`crates/ferrous-storage/`) — Format v2 paged storage engine (VFS, 4 KiB slotted pages + CRC-32C, Clock-Sweep Buffer Pool, binary WAL with Snapshot Isolation & frame replication, XChaCha20-Poly1305 `EncryptedVfs`, `AsyncVfs`, `TableBTree`, `IndexBTree`, `SystemCatalog`, physical integrity checker).
  - `ferrous_db` (`src/`) — Core SQL database engine (`Database` / `Connection` / `AsyncDatabase` + `FerrousDB`).
  - `ferrous_cli` (`crates/ferrous-cli/`) — Interactive shell binary `ferrousdb`.
  - `ferrous_ffi` (`crates/ferrous-ffi/`) — Stable C-ABI (`cdylib` / `staticlib`) with `include/ferrousdb.h`.
  - `ferrous_wasm` (`crates/ferrous-wasm/`) — `wasm32-unknown-unknown` runtime and `BrowserStorageBackend` (OPFS/IndexedDB) bridge.
  - `ferrous_mcp` (`crates/ferrous-mcp/`) — Model Context Protocol (MCP) stdio server.
  - `ferrous_pgwire` (`crates/ferrous-pgwire/`) — PostgreSQL wire protocol v3 server.
- **`gui/`** — crate `ferrous_gui`, binary `ferrousdb-gui` (egui/eframe). Separate `[workspace]` with its own `Cargo.lock` and `target/`.
- **`compat/`** — SQLite 3.54.1 compatibility suite, importer, differential fuzzer, and release benchmarks. Separate `[workspace]` so bundled SQLite never enters the root lock file.
- **`fuzz/`** — engine fuzz targets and helpers. Helpers are tested on stable Rust; targets use nightly + `cargo-fuzz`.

Cargo commands at the root cover all 7 root workspace crates. After changing the public API in `src/lib.rs`, build and test `gui/`, `compat/`, and `fuzz/`.

The `version` in `Cargo.toml` (`[workspace.package]`) and `gui/Cargo.toml` must stay identical. Change it only with `make bump VERSION=0.1.0`, which also sets the four lock files and the npm and Python packages; `make version-check` verifies them.

## Commands

Root workspace (7 crates):

```sh
cargo build --locked --workspace
cargo test --locked --workspace
cargo test --locked --test select                          # one integration test file
cargo test --locked --lib core::expr::like                 # unit tests of one module
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo build --locked --target wasm32-unknown-unknown -p ferrous_wasm
cargo run --bin ferrousdb -- some.ferrous -c "SELECT 1 FROM t"
cargo run --release --example bench
```

GUI (`gui/`), compat (`compat/`), fuzz (`fuzz/`):

```sh
cargo test --locked --manifest-path gui/Cargo.toml --lib
cargo test --locked --manifest-path compat/Cargo.toml
UPDATE_SNAPSHOTS=1 cargo test --locked --manifest-path compat/Cargo.toml --test cases
cargo run --release --manifest-path compat/Cargo.toml -- bench /tmp
cargo test --locked --manifest-path fuzz/Cargo.toml --lib
```

- Root workspace crates must build with Rust 1.89 (`rust-version` literal in root `Cargo.toml`; CI job `msrv` tests it). Do not use newer std APIs there. The GUI needs 1.95.
- CI (`.github/workflows/ci.yml`) runs builds, tests, `fmt`, `clippy`, `wasm32-unknown-unknown`, `compat`, `fuzz` helpers, `gui`, and `cargo audit` on all 4 lock files. `.github/workflows/fuzz-dst.yml` runs extended DST rounds and nightly `cargo-fuzz` smoke runs.
- Running `ferrousdb` or `FerrousDB::new()` without a path uses `data.ferrous` in the current directory (`*.ferrous`, `*.ferrous.wal`, `*.ferrous.lock`, `*.log` are git-ignored). Tests use `Database::in_memory()`, `FerrousDB::in_memory()`, or `TempDir` from `tests/common`.

## Engine architecture (`src/core/`)

`src/core/` is organized into 7 cohesive domain modules (re-exported via `src/lib.rs`):

- **`parser/`** — `FerrousDialect` (`sqlparser` 0.51), token-based depth limits (`limits.rs`), AST → `SQLCommand` (`command.rs`, `sql_parser.rs`, `statements.rs`, `triggers.rs`, `statement_end.rs`).
  - **Nothing is silently ignored.** Destructure syntax trees explicitly without `..` so unsupported clauses are refused with an error.
  - **Depth limits:** avoid per-operator recursion on AST chains; `Scalar` stores operator chains iteratively.
- **`expr/`** — `scalar.rs`, `condition.rs` (three-valued logic + `never_fails`), `dates.rs`, `format.rs`, `json.rs`, `like.rs`, `params.rs`, `names.rs`.
- **`schema/`** — `table.rs`, `row.rs`, `constraints.rs`, `defaults.rs`, `generated.rs`, `alter.rs`, `index.rs`, `keys.rs`, `view.rs`, `trigger.rs`, `definitions.rs`.
- **`query/`** — `select.rs` (core `SELECT` AST & evaluator), `stats.rs` (`ANALYZE`), `planner.rs` (Cost-Based `LogicalPlan` → `PhysicalPlan`), `executor.rs` (Volcano pull-based streaming iterators & Top-N heap), `advanced_sql.rs` (CTEs `WITH [RECURSIVE]`, `UNION`/`INTERSECT`/`EXCEPT`, subqueries, `RIGHT`/`FULL OUTER JOIN`, window functions), `aggregate.rs`, `join.rs`, `filter.rs`, `explain.rs`, `wanted.rs`, `prepared.rs`.
- **`engine/`** — `database.rs` (`Database`, `Connection`, `AsyncDatabase`, optimistic MVCC `BEGIN CONCURRENT`, WAL replication), `paged.rs` (Format v2 `CatalogState` & paged storage bridge), `paged_dml.rs` (direct paged `INSERT`/`UPDATE`/`DELETE` + index/FTS/HNSW maintenance), `cdc.rs` (`CdcHub`, `CdcEvent`, `CdcSubscription`), `db.rs` (`FerrousDB` compatibility handle used by GUI & in-memory helpers), `changes.rs`, `edits.rs`, `transaction.rs`, `undo.rs`, `copies.rs`, `integrity.rs`.
- **`search/`** — `fts.rs` (Okapi BM25 + persisted inverted `IndexBTree` for `CREATE FULLTEXT INDEX`), `vector.rs` (`VECTOR` codec, `VEC_*` metrics, persisted HNSW graph for `CREATE VECTOR INDEX`).
- **`runtime/`** — `error_handling.rs` (`FerrousDBError`), `clock.rs`, `lock.rs`, `permissions.rs`, `log_rotation.rs`, `write_ahead_log.rs` (JSON statement audit log for `FerrousDB`).

## Storage (`crates/ferrous-storage/`)

- **Format v2 (`page.rs`, `btree.rs`, `catalog.rs`, `record.rs`):** 4 KiB slotted pages, overflow chains, freelist trunks, page-ID-bound CRC-32C checksums, Page 1 `SystemCatalog` (`Table`, `Index`, `View`, `Trigger`, `Stats`, `FullTextIndex`, `VectorIndex`). Format v1 files are refused cleanly.
- **WAL & Buffer Pool (`wal.rs`, `pager.rs`):** Clock-Sweep page cache, binary `<db>.wal` with chained 64-bit CRC-32C, multi-reader Snapshot Isolation, optimistic concurrent commits (First-Committer-Wins), `CheckpointMode::Passive`/`Truncate`, and physical frame export/apply.
- **VFS, Encryption & Async (`vfs.rs`, `crypto.rs`, `async_io.rs`):** `OsVfs`, `MemoryVfs`, `FaultInjectVfs` (DST power loss + torn writes), transparent XChaCha20-Poly1305 `EncryptedVfs` with WAL-frame-aligned AEAD blocks, and runtime-agnostic `AsyncVfs` / `ThreadedAsyncVfs` / `block_on`.

## Shell (`crates/ferrous-cli/`) & GUI (`gui/src/`)

- CLI supports `.analyze`, `.checkpoint`, `.tables`, `.schema`, `.indexes`, `.read`, `.help`, `.exit`. With `-c`, the shell stops at the first error (exit 1).
- GUI user-facing text is in Portuguese; code and comments are in English. `gui/src/explain.rs` translates every `FerrousDBError` variant (including `Busy`, `ReadOnly`, `Conflict`).

## Documents that follow the code

- `docs/sql.md`: SQL reference.
- `docs/compat.md`: generated by `UPDATE_SNAPSHOTS=1 cargo test --locked --manifest-path compat/Cargo.toml --test cases`.
- `CHANGELOG.md`: update `Unreleased` under `Breaking changes`, `Added`, or `Fixed`.
- `README.md`: feature summary and unsupported clauses list.
- `llms.txt`: generated from `docs/sql.md` and `docs/compat.md` (`UPDATE_SNAPSHOTS=1 cargo test --locked --test llms_txt`).
