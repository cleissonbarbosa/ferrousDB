# FerrousDB for AI Coding Agents

FerrousDB is designed to be safe and ergonomic for coding agents (Claude Code, Codex, Cursor, Gemini CLI, and custom tool loops) without relying on prompt discipline alone:

- **Errors teach the next attempt:** Every failure returns a structured `Diagnostic` with a stable error code, source line/column, closest table/column suggestions, and an actionable hint.
- **Guardrails live in the engine:** Read-only mode, `--require-where`, `--no-drop`, `--no-write`, `--no-schema`, `--max-rows`, and `--timeout` are enforced identically by the engine across the CLI, MCP server, PostgreSQL wire server, C-ABI, and WebAssembly.
- **Changes are reversible:** Every mutation can be dry-run with `.preview`, inspected with `.history`, rolled back with `.undo` / `.restore`, or tested in isolation on a `.branch` and compared with `.diff`.

---

## 1. MCP Server Setup

The `ferrousdb` binary includes a zero-dependency stdio MCP server (`crates/ferrous-mcp`) supporting both MCP revision `2026-07-28` (stateless calls with `_meta` protocol version and cacheable `tools/list` hints) and legacy `initialize` handshakes (`2024-11-05` through `2025-11-25`).

Generate ready-to-copy client setup snippets without modifying any external config files:

```sh
ferrousdb --mcp-config claude app.ferrous
ferrousdb --mcp-config codex app.ferrous
ferrousdb --mcp-config cursor app.ferrous
ferrousdb --mcp-config gemini app.ferrous
ferrousdb --mcp-config all app.ferrous
```

Add `--read-only` to generate a read-only setup snippet:

```sh
ferrousdb --mcp-config all --read-only app.ferrous
```

Recommended launch command when granting write access to an agent:

```sh
ferrousdb --mcp --require-where --no-drop --max-rows 500 --timeout 30000 app.ferrous
```

There is no time limit unless `--timeout` gives one. A client can also stop a call that is running with the notification `notifications/cancelled`. Give `--mcp-config` the same limits, and the snippets have them.

### Exposed MCP Tools

Every MCP tool calls directly into `ferrous_db::Connection` — there is no separate SQL path.

| Tool | Required arguments | Optional arguments | Purpose |
|------|-------------------|-------------------|---------|
| `schema` | — | `table` | Lists tables, columns, strict types, keys, foreign keys, indexes (with their type and whether they are unique), views, triggers, and row counts. |
| `query` | `sql` | `max_rows` | Runs a read-only `SELECT`, `WITH`, `EXPLAIN`, or `PRAGMA` query with automatic row capping. |
| `execute` | `sql` | — | Runs a single DDL/DML statement in one transaction. Refused in `--read-only` mode or when limits fail. |
| `explain` | `sql` | — | Returns the cost-based query plan (`EXPLAIN QUERY PLAN`) without scanning rows. |
| `preview` | `sql` | — | Dry-runs a statement in a savepoint, returning row diffs (`old`/`new`), schema SQL diffs, and volatile-function warnings (`may_differ`), then rolls back. |
| `history` | — | `limit` (1–500, default 20) | Lists recent audited write/DDL steps with step IDs, actor, row counts, and undo availability. |
| `undo` | — | `steps`, `step_id`, `name` | Undoes the last `steps` mutations, rolls back before `step_id`, or restores a named restore point (defaults to `session_start`). |
| `branch` | `action` (`create`, `list`, `switch`, `delete`) | `name` | Manages isolated database branches stored beside the database file in `<db>.branches/`. |
| `diff` | `from`, `to` | — | Compares two branches, returning schema SQL differences and row-level changes by `rowid`. |
| `merge_branch` | `source` | `strategy` (`fail`, `ours`, `theirs`), `preview` (`bool`) | Performs a three-way branch merge with conflict detection and optional dry-run preview. Read `applied` in the answer: when it is `false`, nothing changed, and `conflicts` says why ([which there are, and what each strategy does](sql.md#merging-a-branch)). |

Writable MCP sessions automatically capture a `session_start` restore point on startup and record step-level audit history so `undo` works out of the box.

---

## 2. Scriptable CLI & NDJSON Contract (`--json`)

For agents or scripts invoking `ferrousdb` directly over the command line, pass `--json` to emit one compact JSON object per statement, dot command, or error on `stdout`:

```sh
ferrousdb --read-only --json app.ferrous -c ".tables" -c "SELECT id, name FROM users LIMIT 5"
```

Each line is a self-contained JSON object with a `"kind"` discriminator:

- `"query"` — `columns`, `rows`
- `"affected"` — `rows_affected`
- `"done"` — DDL or transaction control succeeded
- `"command"` — structured output for dot commands (`.tables`, `.schema`, `.preview`, `.history`, `.branch`, `.diff`, etc.)
- `"error"` — includes the structured `diagnostic` object

### Exit Statuses

| Code | Meaning |
|------|---------|
| `0` | All statements and commands succeeded. |
| `1` | SQL, dot-command, database, limit, or I/O error (`-c` stops at the first error). |
| `2` | Invalid command-line arguments. |
| `101` | Internal panic. |

---

## 3. Engine-Enforced Safety Limits (`ExecutionLimits`)

Limits are enforced inside the engine (`Connection::set_limits`), never solely in a wrapper or prompt:

| CLI Flag | `ExecutionLimits` Field | Behavior when violated |
|----------|------------------------|------------------------|
| `--read-only` | `OpenOptions::read_only = true` | Refuses all writes with `FERROUS_ERR_READONLY` (`7`). |
| `--no-write` | `allow_write = false` | Refuses `INSERT`, `UPDATE`, and `DELETE`. |
| `--no-schema` | `allow_schema = false` | Refuses `CREATE`, `ALTER`, and `DROP`. |
| `--require-where` | `allow_unfiltered_write = false` | Refuses `UPDATE` and `DELETE` without a `WHERE` clause. |
| `--no-drop` | `allow_drop = false` | Refuses `DROP TABLE`, `DROP INDEX`, `DROP VIEW`, and `DROP TRIGGER`. |
| `--max-rows N` | `max_rows_affected = Some(N)` | Rolls back any statement touching more than `N` rows (including `ON DELETE CASCADE` and triggers). |
| `--timeout MS` | `timeout_ms = Some(MS)` | Stops any statement that runs for longer than `MS` milliseconds, which then changes nothing ([time limit and interruption](sql.md#time-limit-and-interruption)). |

Every limit violation returns `FerrousDBError::LimitExceeded` (`FERROUS_ERR_LIMIT`, numeric code `10`) with a hint explaining which limit fired.

---

## 4. Safe Agent Workflow

A recommended loop for an agent modifying a database:

```sh
# 1. Inspect schema read-only first
ferrousdb --read-only --json app.ferrous -c ".schema"

# 2. Experiment on an isolated branch with guardrails
ferrousdb --require-where --no-drop --max-rows 200 app.ferrous \
  -c ".branch create migrate-roles" \
  -c ".branch switch migrate-roles" \
  -c ".preview UPDATE users SET role = 'guest' WHERE active = false" \
  -c "UPDATE users SET role = 'guest' WHERE active = false" \
  -c ".diff main migrate-roles"

# 3. Preview and apply the merge back into main, then clean up
ferrousdb app.ferrous \
  -c ".branch switch main" \
  -c ".branch merge migrate-roles --preview" \
  -c ".branch merge migrate-roles" \
  -c ".branch delete migrate-roles"
```

If an applied statement turns out to be wrong, inspect the audit log and roll back surgically:

```sh
ferrousdb app.ferrous -c ".history 10"
ferrousdb app.ferrous -c ".undo 1"          # undo the last step
ferrousdb app.ferrous -c ".undo --to 42"    # restore state before step #42
```

For coarse checkpoints before multi-step migrations, use named restore points:

```sh
ferrousdb app.ferrous -c ".restore save before-backfill"
ferrousdb app.ferrous -c ".restore undo before-backfill"
```

---

## 5. Structured Diagnostics (`Diagnostic`)

Every error includes machine-readable fields alongside the human-readable message:

```json
{
  "code": "FERROUS_ERR_NOT_FOUND",
  "numeric_code": 5,
  "variant": "ColumnNotFound",
  "message": "Column 'nme' not found",
  "hint": "Did you mean 'name'?",
  "suggestions": ["name"]
}
```

| Code | Numeric | Meaning |
|------|--------:|---------|
| `FERROUS_OK` | `0` | Success |
| `FERROUS_ERR` | `1` | General evaluation or execution error |
| `FERROUS_ERR_SYNTAX` | `2` | Parse error or unsupported SQL clause |
| `FERROUS_ERR_CONSTRAINT` | `3` | `PRIMARY KEY`, `UNIQUE`, `NOT NULL`, `CHECK`, or `FOREIGN KEY` violation |
| `FERROUS_ERR_TYPE` | `4` | Strict type mismatch or invalid conversion |
| `FERROUS_ERR_NOT_FOUND` | `5` | Unknown table, column, index, view, trigger, or restore point |
| `FERROUS_ERR_BUSY` | `6` | Write lock busy timeout exceeded |
| `FERROUS_ERR_READONLY` | `7` | Write attempted on a read-only database |
| `FERROUS_ERR_CONFLICT` | `8` | Optimistic MVCC (`BEGIN CONCURRENT`) write conflict |
| `FERROUS_ERR_IO` | `9` | Storage or filesystem I/O error |
| `FERROUS_ERR_LIMIT` | `10` | Connection `ExecutionLimits` violation |

---

## 6. Migrating from SQLite & Connecting Postgres Tools

- **Zero-dependency SQLite 3 import:**
  ```sh
  ferrousdb --from-sqlite legacy.sqlite app.ferrous
  ```
  Or inside a session: `.import-sqlite legacy.sqlite`.
- **PostgreSQL wire protocol v3 (`--pgwire`):**
  ```sh
  ferrousdb --pgwire 127.0.0.1:5432 --require-where --no-drop app.ferrous
  ```
  Standard PostgreSQL drivers (`psql`, `psycopg`, `node-postgres`, SQLAlchemy) connect over TCP while still benefiting from FerrousDB's strict typing, actionable hints (mapped to PostgreSQL `ErrorResponse` `H` field), and engine-enforced `ExecutionLimits`.
- **Agent discovery files:**
  - [llms.txt](../llms.txt) — compact machine-verified index kept in sync with `docs/sql.md` and `docs/compat.md`.
  - [skills/ferrousdb/SKILL.md](../skills/ferrousdb/SKILL.md) — ready-to-install coding agent skill.
