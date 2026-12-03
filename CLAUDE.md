# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

FerrousDB is an educational SQL database inspired by SQLite: the whole database lives in memory and is saved to one file.

## Three Cargo workspaces

- **Root** — crate `ferrous_db`: the library (`src/lib.rs`, `src/core/`) and the shell binary `ferrousdb` (`src/bin/repl/`).
- **`gui/`** — crate `ferrous_gui`, binary `ferrousdb-gui` (egui/eframe). It declares its own `[workspace]`, with its own `Cargo.lock` and `target/`, and depends on the engine by path.
- **`compat/`** — crate `ferrous_compat`, binary `ferrous-compat`: the same SQL run in SQLite (`rusqlite`, which builds SQLite from its source) and in FerrousDB. Also its own `[workspace]`, so SQLite never enters the engine's lock file. Not published, so it has no version.

Cargo commands run at the root never build or test `gui/` or `compat/`. Both use the library's public API (the re-exports in `src/lib.rs`), so after changing a public signature, also build them.

The `version` in `Cargo.toml` and `gui/Cargo.toml` must be the same.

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
cargo test --locked                                        # what CI runs: the cases, the importer
UPDATE_SNAPSHOTS=1 cargo test --locked --test cases        # write docs/compat.md again
cargo run -- run script.sql                                # a SQLite script in both: what is not the same
cargo run -- import some.sqlite new.ferrous                # copy a SQLite file: what FerrousDB refused
cargo run --release -- bench [--full] [DIRECTORY]          # the same work timed in both, on files
```

- The engine and the shell must build with Rust 1.89 (`rust-version` in `Cargo.toml`; the CI job `msrv` tests it). Do not use newer std APIs there. The GUI needs 1.95.
- CI (`.github/workflows/ci.yml`) builds and tests the engine and the GUI on Linux, macOS and Windows, tests `compat/` on Linux, and runs `cargo audit` on the three lock files. Its `fmt` and `clippy` jobs are `continue-on-error`, but the root crate passes both today: keep it that way.
- Running the shell or `FerrousDB::new()` without a path uses `data.ferrous` in the current directory and leaves `data.ferrous.lock` and `ferrousdb.log` beside it. All three are ignored by git. Tests use `FerrousDB::in_memory()` or a `TempDir` from `tests/common`.

## Tests

- `tests/*.rs` are integration tests, each with `mod common;` (`tests/common/mod.rs`: `TempDir`, a seeded `Rng`, `run_all`, child-process helpers).
- Randomized tests have fixed seeds and print the seed on failure. `FERROUS_TEST_SEED=n` picks another sequence and `FERROUS_TEST_ROUNDS=n` multiplies their length. `tests/model.rs` checks random statements against a small model kept in plain vectors.
- `tests/repl.rs` and `tests/repl_shell.rs` run the real binary (`CARGO_BIN_EXE_ferrousdb`).
- What can only be seen from outside, such as a stack overflow, is tested by running the same test binary as a child process (`common::child`, `say`, `run`).
- The one `#[ignore]` in `tests/durability.rs` documents a known bug: a clone of a `FerrousDB` and the original save over each other.
- GUI: `gui/tests/*.rs` drive the whole `App` without a display through `egui_kittest` with wgpu (`gui/tests/common`: `shop_window`, `settle`), and compare the window with PNGs in `gui/tests/snapshots/`. The images depend on the graphics driver, so CI skips these tests and most snapshots are local, ignored by git.

## Engine architecture (`src/core/`)

`FerrousDB` (`db.rs`) is four public maps: `tables`, `indexes`, `views` and `triggers`. Its path, lock and open transaction are not part of the saved data.

### From SQL to a change

`execute` / `execute_with` → `parser::sql_parser::parse_sql_with` → `SQLCommand` (`parser/command.rs`) → `FerrousDB::run`, which logs the statement and dispatches. `query` runs a `SELECT` only, without logging.

- Parsing is done by the `sqlparser` crate (0.51, `GenericDialect`). The modules under `parser/`, and `query.rs` for `SELECT`, turn its syntax tree into `SQLCommand`.
- **Nothing is silently ignored.** A clause that cannot be carried out is refused with an error, never dropped. `parser/statements.rs` and `query.rs` therefore destructure the syntax tree field by field, without `..`, so a field is either used or refused and a new one does not compile until someone decides. Keep to this when adding SQL support.
- **Depth limits.** `parser/limits.rs` measures how deep a statement is from its tokens, before there is a tree, and reads larger statements on a thread whose stack fits them. The shell runs statements on a thread with a 512 MiB stack. Anything new that walks a tree must not recurse per operator: `Scalar` keeps a chain such as `a + b - c` as a list for this reason.
- Parameters (`params.rs`) take the place of `?` and `?1` after the text is split in tokens, so a value is never read as SQL.

### Expressions and conditions

`scalar.rs` has the expressions with a value (operators, functions, `CAST`); `condition.rs` has `WHERE`, `ON`, `CHECK` and `HAVING`, with three-valued logic. Both are read in two steps: `from_expr` looks at how it is written, and `bind` at the columns and types of what it is about (a `Table`, or the `Sources` of a join). Only then can one be computed.

Conditions travel as SQL text: `SQLCommand::Update` and `DeleteFrom` hold `condition: Option<String>`, `Constraint::Check` holds a `String`, an `Index` its expressions and its `WHERE`, a `Trigger` its statements, and a `View` its `SELECT`. They are parsed again against the table when run (`Condition::parse`). So `Condition::to_sql` and the `Display` of `Select` must write text that reads back as the same value; tests check that.

`CURRENT_TIMESTAMP` and `RANDOMBLOB` are *volatile* (`Scalar::volatile`): they are never computed while a statement is parsed, and are refused in what has to be the same whenever it is looked at (`CHECK`, generated columns, indexes). `clock.rs` gives a statement one time: whatever runs statements starts it.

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

### Storage

- `file.rs` is the file format, version 1: a header and one section per table, index, view, trigger and set of table constraints, each with a CRC-32. What is new gets a new kind of section or constraint, so that files without it stay the same byte by byte. The module documentation is the specification, so change them together. Equal databases give equal bytes. Files from before format 1 are refused; there is no migration.
- `lock.rs`: the lock is the operating system's, on `<database>.lock`, which is never removed. One session per file.
- `write_ahead_log.rs` is, despite its name, an append-only log of statements as JSON lines, moved aside at 4 MiB by `log_rotation.rs`. Nothing reads it back; durability comes from the rewrite of the file.
- Indexes (`index.rs`, `bptree.rs`) are kept up to date by every change and rebuilt when a database is opened. An `index::Reader` tells where a row goes in one. They are read in two places, and only those on one column and of all the rows: `JOIN` looks up the rows that go with one (`Finder` in `join.rs`), and a `WHERE` that says what a column is equal to reads only those rows (`filter.rs`, in `SELECT`, `UPDATE` and `DELETE`). Any other `WHERE` reads every row. An index is found by its table and what it is on, not by its name (`definitions.rs`).
- A `Row` is an `id` and `values` in the order of the schema. An id never changes and is not used again.

## Shell (`src/bin/repl/`)

`statement.rs` finds where statements end in text that arrives line by line, `shell.rs` runs them and the dot commands of `commands.rs`. With `-c` the shell is strict: it stops at the first error and exits with status 1.

## GUI (`gui/src/`)

- What the person reads is in Portuguese, and so are the names of the snapshots. Code and comments are in English.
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

## Releases

`packaging/README.md` has the steps. `.github/workflows/release.yml` runs the scripts in `packaging/`; a tag `v<version>` publishes, and a manual run only builds and tests. Publishing to crates.io is off unless the repository variable `PUBLISH_CRATE` is `true`.
