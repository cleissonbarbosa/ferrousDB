# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

FerrousDB is an embedded SQL database inspired by SQLite, built on a Format v2 paged B+Tree + Write-Ahead Log (WAL) storage engine.

## Direction: a database for AI agents

The aim, set on 2026-12-03, is that FerrousDB be the embedded database that AI agents which write software (Claude Code, Codex, Cursor, Gemini CLI and the like) use most easily and with the least harm. Features alone do not set it apart: Turso has MVCC, vector and full-text search, CDC, encryption and an MCP server too. What should is how it treats an agent: an error tells it what to write instead, what it runs can be seen before it changes anything and undone after, and it can try a change on a branch and throw the branch away.

When a change touches one of these, it goes this way:

- An error is read by a model that will try again. It says what was refused, where in the statement, and what is accepted instead, and an unknown table or column comes with the closest names. A hint is kept apart from the message: `compat/src/random/refusal.rs` tells deliberate refusals by their message, and `docs/sql.md` copies messages from runs.
- What the shell prints for a person also has a form for programs (`--json`). That form changes only with a line under `Breaking changes`.
- A limit on what a statement may do (read only, no `UPDATE` or `DELETE` without `WHERE`, a cap on the rows changed) is enforced by the engine, for every way in, never only by a prompt or by one client.
- The MCP server, the skill and `llms.txt` sit on the shell and the library. They never run statements another way.
- A new mode of the shell is an option (`--json`, `--read-only`, `--mcp`) or a dot command, not a subcommand: the first argument that is not an option is the database (`args.rs`).

## Workspaces

- **Root (`Cargo.toml`)** — 7 crates: `ferrous_storage` (`crates/ferrous-storage/`), `ferrous_db` (`src/`, organized into 7 domain modules under `src/core/`: `parser/`, `expr/`, `schema/`, `query/`, `engine/`, `search/`, `runtime/`), `ferrous_cli` (`crates/ferrous-cli/`, binary `ferrousdb`), `ferrous_ffi` (`crates/ferrous-ffi/`, C-ABI), `ferrous_wasm` (`crates/ferrous-wasm/`, `wasm32-unknown-unknown`), `ferrous_mcp` (`crates/ferrous-mcp/`, MCP stdio server), and `ferrous_pgwire` (`crates/ferrous-pgwire/`, PostgreSQL wire protocol v3 server).
- **`gui/`** — crate `ferrous_gui`, binary `ferrousdb-gui` (egui/eframe). Separate `[workspace]`, with its own `Cargo.lock` and `target/`.
- **`compat/`** — crate `ferrous_compat`, binary `ferrous-compat`: differential SQLite 3.54.1 compatibility suite, importer, benchmarks, randomized fuzzer, and sqllogictest runner. Separate `[workspace]`.
- **`fuzz/`** — crate `ferrous_fuzz`: `cargo fuzz` targets (nightly) and helpers (stable). Separate `[workspace]`.

Cargo commands run at the root never build or test `gui/`, `compat/` or `fuzz/`. They use the library's public API (the re-exports in `src/lib.rs`), so after changing a public signature, also build them.

The `version` in `Cargo.toml` and `gui/Cargo.toml` must be the same, and the four lock files, the npm package and the Python package follow it. `make bump VERSION=0.1.0` sets it in all of them (`packaging/bump-version.sh`), and `make version-check` says what was left behind.

## Commands

Engine and shell, from the root:

```sh
cargo build --locked
cargo test --locked                                        # everything, about 40 s
cargo test --locked --test select                          # one file of tests/
cargo test --locked --test select -- a_sum_out_of_range    # one test of it
cargo test --locked --lib core::like                       # the unit tests of one module
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo run --bin ferrousdb -- some.ferrous -c "SELECT 1 FROM t"
cargo run --release --example bench                        # cost of a statement as the database grows
```

GUI, from `gui/`:

```sh
cargo build --locked
cargo test --locked --lib                                  # what CI runs
cargo test --locked                                        # also the window tests, which compare images
UPDATE_SNAPSHOTS=1 cargo test --locked --test window       # accept new images
cargo test --release --test speed -- --nocapture           # frame time, only checked in release
cargo run -- some.ferrous
```

FerrousDB next to SQLite, from `compat/`:

```sh
cargo test --locked                                        # what CI runs: the cases, the importer, random statements
UPDATE_SNAPSHOTS=1 cargo test --locked --test cases        # write docs/compat.md again
FERROUS_TEST_SEED=7 FERROUS_TEST_ROUNDS=10 cargo test --locked --test random   # other random statements, ten times as many
cargo run -- run script.sql                                # a SQLite script in both: what is not the same
cargo run -- import some.sqlite new.ferrous                # copy a SQLite file: what FerrousDB refused
cargo run --release -- bench [--full] [DIRECTORY]          # the same work timed in both, on files
cargo run --release -- random 7 2000                       # 2,000 random episodes of seed 7: each kind of difference once, cut down
cargo run --release -- random 7 1 --show                   # every statement of one episode, and how the two compare
cargo run -- run --twin repro.sql                          # a script as the random runs run it: what they print replays here
tools/sqllogictest.sh                                      # get the files of sqllogictest, 1.1 GB, in target/sqllogictest
(ulimit -v 8000000; cargo run --release -- sqllogictest target/sqllogictest/test)   # what of them FerrousDB passes, and why not the rest: about 4 minutes
cargo run --release -- sqllogictest --show target/sqllogictest/test/select4.test    # each failure of one file
```

The fuzz targets, from `fuzz/`. Each run here has a cap on memory: `ulimit -v` for the whole process (an out-of-memory once took the desktop down) and libFuzzer's own `-rss_limit_mb`. They are built without a sanitizer: the engine has no `unsafe`, and AddressSanitizer reserves terabytes of address space, which `ulimit -v` refuses.

```sh
cargo test --locked --lib                                  # the helpers of the targets
cargo run --locked --example seeds                         # write seeds/ again, after compat/cases or the file format change
cargo fuzz build --sanitizer none
(ulimit -v 8000000; cargo fuzz run --sanitizer none statements corpus/statements seeds/statements -- -dict=sql.dict -max_total_time=300 -rss_limit_mb=4096 -timeout=10)
(ulimit -v 8000000; cargo fuzz run --sanitizer none parse corpus/parse seeds/statements -- -dict=sql.dict -max_total_time=300 -rss_limit_mb=4096 -timeout=10)
(ulimit -v 8000000; cargo fuzz run --sanitizer none from_bytes corpus/from_bytes seeds/from_bytes -- -max_total_time=300 -rss_limit_mb=4096 -timeout=10)
(ulimit -v 8000000; cargo fuzz run --sanitizer none sealed_file corpus/sealed_file seeds/from_bytes -- -max_total_time=300 -rss_limit_mb=4096 -timeout=10)
cargo fuzz tmin --sanitizer none statements artifacts/statements/crash-...   # the smallest input that still fails
```

- `parse`: `parse_sql` never panics, whatever the text. `statements` (`ferrous_fuzz::check_statements`): no sequence of statements, cut where the shell cuts them, panics on a database in memory; a statement that fails leaves `to_bytes()` and the open transaction as they were; `check_integrity()`, which compares the indexes with the rows, finds nothing after any statement; a `ROLLBACK` gives back the bytes there were at `BEGIN`; and the database reads back from its bytes. `from_bytes`: `FerrousDB::from_bytes` never panics, and what it reads writes and reads back to the same bytes. `sealed_file`: the same, on files whose lengths and CRC-32s `ferrous_fuzz::sealed` makes right, so that the changes reach what reads each section.
- With `-fork=2 -ignore_crashes=1 -ignore_timeouts=1 -ignore_ooms=1` after the others, a run goes on after a failure, to find several. What a run finds is in `artifacts/<target>/`; what it learned is in `corpus/<target>/`. Both are ignored by git: a minimized input that fails is kept in `reproducers/<target>/`, with a line in `reproducers/README.md`.

- The engine and the shell must build with Rust 1.89 (`rust-version` in `Cargo.toml`; the CI job `msrv` tests it). Do not use newer std APIs there. The GUI needs 1.95.
- CI (`.github/workflows/ci.yml`) builds and tests the engine and the GUI on Linux, macOS and Windows, tests `compat/` on Linux, and runs `cargo audit` on the four lock files. It runs the helpers' tests of `fuzz/` on stable, but not the targets, which need nightly. `fuzz/Cargo.lock` was started from the root's, so that the engine fuzzed is built with the same dependencies; keep the two the same. Its `fmt` and `clippy` jobs are enforced in CI: keep all workspaces passing both.
- Running the shell or `FerrousDB::new()` without a path uses `data.ferrous` in the current directory and leaves `data.ferrous.lock` and `ferrousdb.log` beside it. All three are ignored by git. Tests use `FerrousDB::in_memory()` or a `TempDir` from `tests/common`.

## Tests

- `tests/*.rs` are integration tests, each with `mod common;` (`tests/common/mod.rs`: `TempDir`, a seeded `Rng`, `run_all`, child-process helpers).
- Randomized tests have fixed seeds and print the seed on failure. `FERROUS_TEST_SEED=n` picks another sequence and `FERROUS_TEST_ROUNDS=n` multiplies their length. `tests/model.rs` checks random statements against a small model kept in plain vectors.
- `compat/tests/random.rs` runs random statements in SQLite and in FerrousDB (`compat/src/random/`: `generate/` writes them, `twin.rs` runs them in both and undoes in SQLite what FerrousDB refused, `reduce.rs` cuts a difference down). It fails on a panic, on what FerrousDB runs and SQLite refuses, on what FerrousDB refuses and SQLite runs unless it is a `random::Refusal` (one that `docs/sql.md` makes on purpose, told by its message), and on other rows, column names, counts, tables, names of indexes, views and triggers, or transaction. It prints the seed (and `FERROUS_TEST_ROUNDS`) and the fewest statements that still differ the same way, which `ferrous-compat run --twin` runs again as the test does. The generator writes only the part of SQL both read the same way. A difference it keeps finding is a `random::Known`, with why: one that is deliberate is left out by name in `AVOIDED`, never by loosening the comparison; a bug is reported, and left out by name only until it is fixed. After a change to SQL behavior, look at whether a `Known` can go.
- `ferrous-compat sqllogictest` (`compat/src/slt/`) runs sqllogictest, 5.9 million statements and queries that the authors of SQLite wrote for any database, each with its answer in the file. FerrousDB is given the records for SQLite. Each file runs in a process of its own, which is stopped when a record takes more than the limit, and another goes on after it. A failure is counted by why: a wrong answer is a bug, unless it comes after a statement of the file that was refused (`Wrong after an error`); the rest is what FerrousDB refuses. With `--sqlite` everything has to pass: when it does not, the runner is wrong. CI runs only `compat/tests/sqllogictest.rs`, on small files. After a change to the planner or to how queries run, run it all: no answer may be wrong.
- `crates/ferrous-cli/tests/` (`repl.rs`, `repl_shell.rs`, `shell_integration.rs`, `cloud_resources.rs`) run the real binary (`CARGO_BIN_EXE_ferrousdb`).
- What can only be seen from outside, such as a stack overflow, is tested by running the same test binary as a child process (`common::child`, `say`, `run`).
- The one `#[ignore]` in `tests/durability.rs` documents a known bug: a clone of a `FerrousDB` and the original save over each other.
- GUI: `gui/tests/*.rs` drive the whole `App` without a display through `egui_kittest` with wgpu (`gui/tests/common`: `shop_window`, `settle`), and compare the window with PNGs in `gui/tests/snapshots/`. The images depend on the graphics driver, so CI skips these tests and most snapshots are local, ignored by git.

## Engine architecture (`src/core/`)

`FerrousDB` (`db.rs`) is four public maps: `tables`, `indexes`, `views` and `triggers`. Its path, lock and open transaction are not part of the saved data.

### From SQL to a change

`execute` / `execute_with` → `parser::sql_parser::parse_sql_with` → `SQLCommand` (`parser/command.rs`) → `FerrousDB::run`, which logs the statement and dispatches. `query` runs a `SELECT` only, without logging.

- Parsing is done by the `sqlparser` crate (0.51), in `parser/dialect.rs`'s `FerrousDialect`: the generic dialect, with SQLite's `IS`, `GLOB`, `ISNULL`, `NOTNULL`, `~` and order of operators. The modules under `parser/`, and `query.rs` for `SELECT`, turn its syntax tree into `SQLCommand`.
- **Nothing is silently ignored.** A clause that cannot be carried out is refused with an error, never dropped. `parser/statements.rs` and `query.rs` therefore destructure the syntax tree field by field, without `..`, so a field is either used or refused and a new one does not compile until someone decides. Keep to this when adding SQL support.
- **Depth limits.** `parser/limits.rs` measures how deep a statement is from its tokens, before there is a tree, and reads larger statements on a thread whose stack fits them. The shell runs statements on a thread with a 512 MiB stack. Anything new that walks a tree must not recurse per operator: `Scalar` keeps a chain such as `a + b - c` as a list for this reason.
- Parameters (`params.rs`) take the place of `?` and `?1` after the text is split in tokens, so a value is never read as SQL. A prepared statement (`prepared.rs`, `FerrousDB::prepare`) is read once with a mark in the place of each parameter (`params::Marks`, `sql_parser::parse_marked`). When it runs, the values take the place of the marks that the command keeps as values, and of those in its texts when the texts are read (`parse_tokens` calls `params::fill_marks`). One whose values are computed as it is read (`VALUES (? + 1)`) or needed as numbers (`LIMIT ?`) is read again each time.

### Expressions and conditions

`scalar.rs` has the expressions with a value (operators, functions, `CAST`); `condition.rs` has `WHERE`, `ON`, `CHECK` and `HAVING`, with three-valued logic. Both are read in two steps: `from_expr` looks at how it is written, and `bind` at the columns and types of what it is about (a `Table`, or the `Sources` of a join). Only then can one be computed.

Conditions travel as SQL text: `SQLCommand::Update` and `DeleteFrom` hold `condition: Option<String>`, `Constraint::Check` holds a `String`, an `Index` its expressions and its `WHERE`, a `Trigger` its statements, and a `View` its `SELECT`. They are parsed again against the table when run (`Condition::parse`). So `Condition::to_sql` and the `Display` of `Select` must write text that reads back as the same value; tests check that.

`CURRENT_TIMESTAMP`, `CURRENT_DATE`, `CURRENT_TIME`, `'now'`, `RANDOM` and `RANDOMBLOB` are *volatile* (`Scalar::volatile`): they are never computed while a statement is parsed, and are refused in what has to be the same whenever it is looked at (`CHECK`, generated columns, indexes). `clock.rs` gives a statement one time: whatever runs statements starts it.

**A `WHERE` is tested early only where it cannot fail.** `join.rs` tests each part of a `WHERE` (what its `AND`s join) as soon as a row has the tables it names (`Tests`), and `filter.rs` asks an index instead of reading every row. Both leave rows out before the rest of the statement sees them, so they act only on what `Condition::never_fails` says, and only when nothing that may fail, a later part or an `ON`, is left untested for those rows: a statement fails for the same rows as it is written. A new operator or function needs its line in `never_fails`. `tests/filters.rs` compares every `WHERE` with its condition computed on all the rows.

`SELECT`: `query.rs` reads it and runs it, `join.rs` puts together the rows of the tables in `FROM` (`Sources`, `Joined`), and `aggregate.rs` has `COUNT`, `SUM` and the like. `FerrousDB::select` is in `view.rs`: a `SELECT` becomes a `Reading`, which is the `SELECT` bound to what it reads (`Prepared`) with the `Reading` of each view in its `FROM`, before any row is looked at. When it is run, each view gives its rows as a `Table`. Which clauses are read and which are refused changes often: `docs/sql.md` says, not this file.

**A view makes only the rows that are wanted of it, where nothing can fail.** Before a view is run, `Reading::give_only` gives it, as conditions on what its columns are made of, what the statement that reads it says of them (`wanted.rs`), and takes from it the columns and, with a `LIMIT`, the rows that are not read. It is the rule above, for both sides: nothing that may fail, in the statement or in the view, is left untested or not computed. `tests/view_filters.rs` compares every view with a table of all its rows.

### Changing the database

The rule: a statement that fails changes nothing, in memory or in the file.

- Every change goes through `FerrousDB::apply(Scope, closure)` in `db.rs`. `undo::Attempt` keeps only what the `Scope` says the statement can change, and puts it back when dropped, after an error or a panic, unless it is kept. The closure must change nothing outside its scope.
- Rows are changed by `changes.rs`, through `FerrousDB::attempt`, in steps that each say what they are about to change (`Attempt::about_to_change`) and are undone in reverse: the changes asked for, the rows whose foreign keys follow them (`CASCADE`, `SET NULL`), the checks, and the triggers (`trigger.rs`), whose statements are made in the same way. The `planned_*` methods of `db.rs` find out what a statement does without changing anything. A new way of changing rows goes through here, or it skips foreign keys and triggers.
- Constraints (`constraints.rs`) are checked after the change, on the tables as the statement leaves them, and rely on the `Attempt` to undo it. Those with a name or about several columns are in `Table::constraints`; the others are in their column. `Table::foreign_keys` has those of both places.
- On success outside a transaction, `save()` writes the **whole file** again: a temporary file, fsync, a rename over the database, fsync of the directory (`replace_file`). In a transaction (`transaction.rs`) nothing is written until `COMMIT`; `BEGIN` keeps a copy of the contents for `ROLLBACK`.
- Other ways in, with the same guarantee: `alter.rs` (`ALTER TABLE`, through a `Plan`), `edits.rs` (`edit_rows`: many rows by id, all or nothing, which the GUI saves with), `definitions.rs` (indexes, `DROP TABLE`) and `view.rs`.

### Storage (`crates/ferrous-storage/`)

- **Format v2 (`page.rs`, `btree.rs`, `catalog.rs`, `record.rs`):** 4 KiB slotted pages, overflow chains, freelist trunks, page-ID-bound CRC-32C checksums, Page 1 `SystemCatalog` (`Table`, `Index`, `View`, `Trigger`, `Stats`, `FullTextIndex`, `VectorIndex`, `Metadata`). Legacy Format v1 files are refused cleanly.
- **WAL & Buffer Pool (`wal.rs`, `pager.rs`):** Clock-Sweep page cache, binary `<db>.wal` with chained 64-bit CRC-32C, multi-reader Snapshot Isolation with cross-process WAL refresh, optimistic paged MVCC (`BEGIN CONCURRENT`), `VACUUM` compaction (`replace_from_bytes`), `CheckpointMode::Passive`/`Truncate`, and physical frame export/apply.
- **VFS, Encryption & Async (`vfs.rs`, `crypto.rs`, `async_io.rs`):** `OsVfs`, `MemoryVfs`, `FaultInjectVfs`, object-safe `DynVfsBackend` (`Database::open_with_vfs`), transparent XChaCha20-Poly1305 `EncryptedVfs`, and bounded-pool `AsyncVfs` / `ThreadedAsyncVfs` / `block_on`.
- **B+Trees (`btree.rs`):** `TableBTree` and `IndexBTree` with bidirectional cursors and automatic underflow leaf coalescing on sparse deletes.
- `write_ahead_log.rs` (in `src/core/runtime/`) is only the legacy JSON statement audit log for the `FerrousDB` compatibility wrapper; primary durability comes from `ferrous_storage`'s binary WAL.

## Shell (`crates/ferrous-cli/`)

`statement.rs` finds where statements end in text that arrives line by line, `shell.rs` runs them and the dot commands of `commands.rs`. With `-c` the shell is strict: it stops at the first error and exits with status 1.

## GUI (`gui/src/`)

- What the person reads is in Portuguese and in English. Each text is written in both where it is used, `tr!(portuguese, english)` (`i18n.rs`), and only the chosen one is computed. The language is one for the whole program (`i18n::set`); `i18n::with` changes it for one thread, for unit tests in English.
- The window takes the language the system asks for (`i18n::system()`, read in `main.rs` only) unless `gui.json` has another. An `App` not told the system's language (`with_system_language`) is in Portuguese, so the window tests find widgets by their Portuguese labels on any machine. `tests/english.rs` is the window in English, in a program of its own, and checks that no Portuguese is left on the main screens.
- The names of the snapshots are in Portuguese. Code and comments are in English.
- `engine.rs` is the bridge to `ferrous_db`: it wraps engine calls in `guard` (a panic becomes an error) and `explain.rs` words the errors.
- The window never waits for the engine. `Session.db` is an `Option<Arc<FerrousDB>>`: work that changes the database takes it to another thread (`job::Job`) and gives it back with the answer. `app/work.rs` has the one piece of `Work` in progress and what is `Queued` behind it.
- Edits in the grid are not written as they are made. `pending/` keeps them as an overlay on the stored rows, turns them into SQL for review (`app/review.rs`), and they are written with `FerrousDB::edit_rows`.
- The structure editor writes whole columns again (`schema/sql.rs`), so whatever a column can have has to be carried by `ColumnDraft`, with a field or without one. What is of no column alone is only shown.
- `grid/` draws only the rows on screen, from a `RowSource`.
- `theme.rs`: neutrals carry the interface, and color only ever means state.

## Documents that follow the code

- `docs/sql.md` is the SQL reference. It lists exactly what is accepted and refused, and its output blocks are copied from runs of `ferrousdb`. Update it with any change to SQL behavior.
- `docs/compat.md` is written by `compat/tests/cases.rs` from the statements of `compat/cases/`, each run in SQLite and in FerrousDB, and that test fails, in CI too, when the page is not what the engine gives. After a change to SQL behavior, write it again with `UPDATE_SNAPSHOTS=1 cargo test --locked --test cases` in `compat/`, and read its diff: it is the change as a SQLite user sees it. Something newly supported gets a section in a case file; `compat/src/cases.rs` says how they are written. Each section starts from the file's setup alone, so keep the tables a section only reads in the setup, and test one thing per statement: one refused part fails the whole statement.
- `CHANGELOG.md`: add to `Unreleased`, under `Breaking changes`, `Added` or `Fixed`.
- `README.md` has the list of what is not supported.
- `llms.txt` is checked against `docs/sql.md` and `docs/compat.md` by `tests/llms_txt.rs` (`UPDATE_SNAPSHOTS=1 cargo test --locked --test llms_txt`).
- `docs/bench.md`, `docs/images/bench-light.gif` and `bench-dark.gif`, and what the README has between `<!-- bench:start -->` and `<!-- bench:end -->`, are written by the Benchmark workflow (`.github/workflows/bench.yml`) from times measured on five machines of GitHub. Started by hand on a branch, it opens a pull request with them. On a pull request that changes how it is measured or drawn, it only shows the GIF in a comment. Do not write those numbers by hand. `compat/tools/bench_page.py` (page and README) and `bench_gif.py` (GIFs) do it from the output of `ferrous-compat bench`, and run on any machine, to try a change.
- `docs/images/gui-promo.gif`, the video of the desktop app in the README, is made by `docs/promo/make.sh`: it films the real window with `gui/examples/promo.rs`, renders the icon in 3D with Blender (`docs/promo/blender/icon.py`), and composes both with Remotion (`docs/promo/src/`). After a visible change to the GUI, make it again; `docs/promo/STORYBOARD.md` has the scenes.

## Releases

`packaging/README.md` has the steps. `.github/workflows/release.yml` runs the scripts in `packaging/`; a tag `v<version>` publishes, and a manual run only builds and tests. Publishing to crates.io is off unless the repository variable `PUBLISH_CRATE` is `true`.
