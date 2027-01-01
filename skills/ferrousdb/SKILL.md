---
name: ferrousdb
description: Use when reading, querying, migrating, or testing a local FerrousDB (.ferrous) embedded SQL database via the ferrousdb CLI or MCP server. Teaches read-only inspection first, schema discovery, savepoint previews, engine-enforced safety limits, branching/diffing, and FerrousDB's strict SQL differences from SQLite.
---

# Working Safely with FerrousDB

FerrousDB is an embedded SQL database with PostgreSQL-strict typing and a Format v2 paged B+Tree + WAL engine. It is **not** a permissive clone of SQLite: every error returns a structured `Diagnostic` (`code`, `message`, `location`, `hint`, `suggestions`) explaining what to write instead.

## Recommended Agent Workflow

1. **Inspect read-only first.**
   - CLI: `ferrousdb --read-only --json app.ferrous -c ".tables" -c ".schema"`
   - MCP: start with `ferrousdb --mcp --read-only app.ferrous` and call `schema` before writing any query.
2. **Read the schema before guessing names.**
   - Table, column, view, and index names are **case-sensitive**.
   - Use `schema` (MCP) or `.schema` / `.tables` / `.indexes` (CLI) to check exact names, types, primary keys, foreign keys, and row counts.
3. **Preview every mutation before running it.**
   - MCP: call `preview` with the `INSERT`, `UPDATE`, `DELETE`, or DDL statement. Inspect `changes` (old/new values), `schema_changes` (SQL), and `may_differ` (volatile functions like `RANDOM()` / `CURRENT_TIMESTAMP`).
   - CLI: run `.preview <SQL>` (combine with `--json` for machine-readable output).
4. **Keep engine-enforced limits on.**
   - Always pass guardrails when granting write access:
     - `--require-where` — refuses `UPDATE` / `DELETE` without `WHERE`
     - `--no-drop` — refuses `DROP TABLE` / `DROP INDEX` / `DROP VIEW` / `DROP TRIGGER`
     - `--max-rows N` — rolls back any statement touching more than `N` rows (including FK cascades and triggers)
     - `--timeout MS` — stops any statement that runs for longer than `MS` milliseconds; it changes nothing
     - `--no-schema` / `--no-write` — restrict statement classes
   - These limits live in the engine and apply identically to the shell, MCP, C API, and WASM.
5. **Experiment on a branch, diff, and 3-way merge when ready.**
   - CLI: `.branch create exp` -> `.branch switch exp` -> test changes -> `.diff main exp` -> `.branch switch main` -> `.branch merge exp --preview` -> `.branch merge exp` -> `.branch delete exp`.
   - MCP: use `branch` (`create`/`list`/`switch`/`delete`), `diff` (`from`, `to`), and `merge_branch` (`source`, `strategy`: `fail|ours|theirs`, `preview`).
6. **Inspect history and undo surgically if something went wrong.**
   - Writable CLI and MCP sessions automatically record step-level audit history (`PRAGMA audit_log`).
   - MCP: call `history` to inspect steps, and `undo` with `{"steps": 1}`, `{"step_id": N}`, or `{}` (rolls back to `session_start`).
   - CLI: `.history [N]`, `.undo [N|--to ID]`, or named restore points `.restore save NAME` / `.restore undo NAME`.
7. **Import existing SQLite 3 databases or connect Postgres clients.**
   - One-command import: `ferrousdb --from-sqlite app.sqlite app.ferrous` (or `.import-sqlite app.sqlite`).
   - PostgreSQL wire protocol v3 server: `ferrousdb --pgwire 127.0.0.1:5432 app.ferrous` (enforces the same engine limits).

## Key Differences from SQLite

| Topic | SQLite | FerrousDB |
|---|---|---|
| Column types | Dynamic affinity, untyped columns allowed | Strict types required on every column: `INTEGER`, `REAL`, `TEXT`, `BOOLEAN`, `BLOB`, `VECTOR` |
| Type coercion | `'12'` -> `12`, `1 < 'a'` allowed | Refused (`TypeMismatch` / `Cannot compare`); convert explicitly with `CAST(expr AS TYPE)` |
| Booleans | `TRUE` is `1`, `0` is false in `WHERE` | Distinct `BOOLEAN` type (`true`/`false`); conditions must be boolean (`col != 0`) |
| Quotes | `"text"` sometimes treated as string, `[name]` allowed | Single quotes `'text'` for strings; double quotes `"name"` or backticks `` `name` `` for identifiers |
| Case sensitivity | Table/column names case-insensitive | Names are case-sensitive |
| Primary keys | `INTEGER PRIMARY KEY AUTOINCREMENT`, NULL auto-id | Explicit `INTEGER PRIMARY KEY AUTOINCREMENT` auto-generates monotonic IDs; plain `PRIMARY KEY` (single or composite `PRIMARY KEY (a, b)`) requires explicit non-NULL values |
| Foreign keys | Off by default (`PRAGMA foreign_keys = OFF`) | Always enforced; cannot be disabled |
| Generated columns | `AS (expr)` defaults to `VIRTUAL` | Must specify `STORED` or `VIRTUAL` explicitly |
| Triggers & views | `BEFORE` / `INSTEAD OF` triggers | Only `AFTER` triggers; views are read-only |
| Division by zero | Returns `NULL` | Returns `Evaluation` error; guard with `NULLIF(d, 0)` |
| Dates & time zones | Supports `'localtime'` | Strictly UTC only (`DATE`/`DATETIME`/`TIMESTAMP` accepted as strict `TEXT`) |
| Unsupported clauses | `WITHOUT ROWID`, `ATTACH`, `NATURAL JOIN`, `JOIN ... USING`, `DECIMAL`/`NUMERIC` | Refused with an actionable `hint` suggesting the FerrousDB equivalent |

## Quick CLI & MCP Reference

- Structured JSON output: `ferrousdb --json app.ferrous -c "SELECT * FROM users"`
- MCP server: `ferrousdb --mcp app.ferrous [--read-only] [--require-where] [--no-drop] [--max-rows 100] [--timeout 30000]`
- Print MCP client setup snippets: `ferrousdb --mcp-config all app.ferrous`
- Exit statuses: `0` success, `1` SQL/database/I/O error, `2` invalid CLI arguments.
