# Contributing to FerrousDB

Thank you for your interest in contributing to FerrousDB!

## Prerequisites

- **Rust 1.89+** for the root workspace (`ferrous_storage`, `ferrous_db`, `ferrous_cli`, `ferrous_ffi`, `ferrous_wasm`, `ferrous_mcp`, `ferrous_pgwire`) and `compat/`. CI tests MSRV (`rust-version` in `Cargo.toml`), so avoid newer `std` APIs in these crates.
- **Rust 1.95+** for the desktop client (`gui/`).
- Optional:
  - `wasm32-unknown-unknown` target (`rustup target add wasm32-unknown-unknown`) + Node.js for `@ferrousdb/wasm` and `site/`.
  - Python 3.9+ for `packaging/python` tests.
  - Docker for Linux `.deb`/`.rpm` package tests (`packaging/linux/`).

## Repository Layout

FerrousDB uses four independent Cargo workspaces:

1. **Root (`Cargo.toml`)** — 7 crates (`ferrous_storage`, `ferrous_db`, `ferrous_cli`, `ferrous_ffi`, `ferrous_wasm`, `ferrous_mcp`, `ferrous_pgwire`).
2. **`gui/`** — `ferrous_gui` desktop app (`ferrousdb-gui`, English & Portuguese UI).
3. **`compat/`** — SQLite 3.54.1 differential compatibility suite, importer, random fuzzer, and benchmarks.
4. **`fuzz/`** — `cargo-fuzz` targets (nightly) and stable helper tests.

If you change any public API re-exported in `src/lib.rs`, build and test `gui/`, `compat/`, and `fuzz/` as well.

## Common Commands

```sh
make build             # Build the 7-crate root workspace
make test-all          # Run tests across root workspace, GUI, fuzz helpers, and SQLite compat
make test-dst          # Run Deterministic Simulation Testing (crash, crypto, MVCC, model)
make fmt               # Format all 4 workspaces
make clippy            # Strict Clippy (-D warnings) across the root workspace
make update-docs       # Regenerate docs/compat.md, llms.txt, README compat summary, and sync LICENSE copies
make check             # Full pre-PR gate (fmt, versions, licenses, clippy, wasm, all tests)
make release-check     # Full pre-release validation (adds npm, Python, site, and release-info checks)
```

## Design Rules to Keep in Mind

1. **Nothing is silently ignored.** Destructure `sqlparser` AST nodes explicitly without `..` wildcards so unsupported clauses are refused with a clear error rather than dropped.
2. **Errors are read by both humans and coding agents.** Include what was refused, where in the statement, and an actionable hint (kept separate from the error message so `compat/src/random/refusal.rs` and `docs/sql.md` stay stable). Unknown table/column errors suggest closest names.
3. **Safety limits live in the engine.** Read-only mode and `ExecutionLimits` must apply identically through the CLI, MCP server, PostgreSQL wire server, C-ABI, and WebAssembly.
4. **Keep generated docs in sync.** After changing SQL behavior or adding cases in `compat/cases/`:
   - Update `docs/sql.md`.
   - Run `make update-docs` to regenerate `docs/compat.md`, `llms.txt`, and the compatibility summary in `README.md`.
   - Add a line to `CHANGELOG.md` under `## Unreleased` (`Breaking changes`, `Added`, or `Fixed`).
5. **Never edit versions by hand.** Use `make bump VERSION=X.Y.Z` so all manifests and all four `Cargo.lock` files stay locked in step.

## Pull Request Checklist

- [ ] Tests added/updated for the change (including `compat/cases/` for SQL behavior changes).
- [ ] `make check` passes cleanly across all workspaces.
- [ ] `CHANGELOG.md` updated under `## Unreleased` (note any `--json` NDJSON contract change under `Breaking changes`).
- [ ] Generated docs updated via `make update-docs` if SQL or compatibility behavior changed.

## License

FerrousDB is licensed under [AGPL-3.0-or-later](LICENSE). Contributions submitted to this repository are made under the same license.
