# Changelog

The first release is `0.1.0`, tried out as `0.1.0-rc.1`. Changes are listed since
commit `d1c4d81`.

## Unreleased

### Breaking changes

- FerrousDB is under the GNU Affero General Public License, version 3 or any later version
  (`AGPL-3.0-or-later`), instead of MIT: the crates, the shell, the GUI, the C library, the npm
  and Python packages and the container image. Whoever conveys a program that includes
  FerrousDB, or lets people use a changed FerrousDB over a network, has to offer its source
  under the same license. Releases up to `0.1.0-rc.5` stay under MIT.
- `SQLCommand::InsertSelect` keeps its query as a `SourceQuery`: `SourceQuery::Select`, which
  is the `Select` it had, or `SourceQuery::Extended`, the SQL of a query with `WITH`, `UNION`
  and the like. Code that matches on the command reads the `Select` from the first.
- A `WITH` with two tables of one name is refused with `WITH has two tables named 'w'`, as in
  SQLite. The second took the place of the first without a word.
- A window function is refused when it is given what it would not look at: `DISTINCT`, as in
  `SUM(DISTINCT x) OVER ()`, which SQLite refuses too
  (`SELECT does not support DISTINCT in a window function`), and a value too many, as in
  `ROW_NUMBER(1) OVER ()` (`The window function ROW_NUMBER takes no value, not 1`). Both ran,
  with the word or the value left out.
- Three refusals say something else, each with a hint that says what to write. A window function
  where none is read, as in a `WHERE`, says
  `The window function ROW_NUMBER() OVER (ORDER BY id) cannot be used here`, which was
  `SELECT does not support window functions (OVER)`. An `ORDER BY` that is not a column of the
  result, after a `UNION` and beside a window function or a subquery that reads the row around
  it, says `ORDER BY price is not a column of the result, which has id, n`, which was
  `Column 'price' not found` or `Unsupported ORDER BY expression in set/window query`. And a
  subquery that reads the row around it where the `SELECT` around has a `JOIN` or a `GROUP BY`
  says `A subquery reads the row of s around it, which is done only where ...`, which was
  `Column 's.id' not found`.
- `EXPLAIN QUERY PLAN`, with `Database` and in the shell, tells the plan that runs the
  `SELECT`, so the `detail` of some steps is other words. A `COUNT(*)` of a whole table says
  `STORED ROW COUNT OF t`, which was `SCAN t`, and one that an index answers ends in
  `, COUNTING ITS ENTRIES`. A `JOIN` that puts the rows of the joined table in a table says
  `SEARCH c USING A HASH TABLE OF ITS ROWS (id = ?)`, which was
  `SEARCH c USING PRIMARY KEY (id = ?)`. What reads a view says `SCAN` of the tables of the
  view, where it named an index. The columns `id`, `parent` and `detail` are as they were, and
  so is all of it for a `FerrousDB`. [docs/sql.md](docs/sql.md#explain-query-plan) has the words.
- **Format v2 paged storage engine:** Database files now use the 4 KiB paged B+Tree + binary
  WAL format (`ferrous_storage`). Legacy Format v1 files are refused cleanly with an
  unsupported-version error; there is no automatic migration.
- **Workspace reorganization:** The repository root is now a 5-crate Cargo workspace
  consisting of `crates/ferrous-storage` (`ferrous_storage`), root (`ferrous_db`),
  `crates/ferrous-cli` (`ferrousdb` binary), `crates/ferrous-ffi` (stable C-ABI), and
  `crates/ferrous-wasm` (`wasm32-unknown-unknown` runtime). Legacy `src/core/file.rs` and
  `src/core/bptree.rs` were removed.
- `FerrousDBError` has four new variants: `Busy` (write lock timeout), `ReadOnly`
  (mutation attempted on a read-only database), `Conflict` (optimistic MVCC write conflict),
  and `LimitExceeded` (connection `ExecutionLimits` exceeded; C-ABI code `FERROUS_ERR_LIMIT = 10`).
- Rust 1.89 or newer is required (`rust-version` in `Cargo.toml`). The lock on
  the database file uses `File::try_lock`, which needs it.
- A database file can be open in one session at a time. A second
  `FerrousDB::open` of the same file, from any process, fails with
  `FerrousDBError::DatabaseLocked`. The lock is the file `<database>.lock`, which
  is kept.
- A database file with bytes after its saved contents is refused with
  `is not a valid FerrousDB file`. Earlier versions read it, and the next change
  overwrote those bytes.
- Comparing values of different types is an error.
  - A column compared with a value that cannot be converted to its type fails with
    `Type mismatch for column '...'`. A value that can be converted is, as in
    `age = '30'` on an `INTEGER` column.
  - Two columns of different types fail the same way.
  - Two literals of different types fail with `Cannot compare ...`.
- `FerrousDBError` has another variant, `Evaluation`, for what has no value: a division by
  zero or a number that does not fit is an error, and not `NULL`.
- A `SELECT` with a clause the engine does not support is refused with an error.
  Earlier versions read some fields of a `SELECT` and ignored the rest, so a
  clause such as `DISTINCT` could be dropped without a message.
- A word that the SQL parser reads and then keeps nowhere is refused, instead of
  being dropped. Examples are `GENERATED` in `a INT GENERATED` and `OR ALTER`.
- Double quotes mark a name, not text, everywhere. Text goes in single quotes.
- Empty table and column names are refused.
- Quotes are not part of a name: `t`, `"t"` and `` `t` `` name the same table.
  Tables that earlier versions stored with the quotes are still found, without
  them, unless another table has that name.
- `SQLCommand` changed:
  - `CreateView` is gone. `CREATE VIEW` is still refused, now by the parser, with
    the same message `Views are not implemented yet`.
  - `SelectFrom { table, page_size, page, group_by, order_by }` is now
    `SelectFrom(Select)`. `Select` holds the tables and how they are joined, the items,
    `DISTINCT`, the condition, `GROUP BY`, `HAVING`, `ORDER BY`, `LIMIT` and `OFFSET`.
  - `InsertInto` holds `columns: Option<Vec<String>>` and `rows` of `Inserted` instead of
    a map of values.
  - `Update` assigns `Assignment`: a value, where `None` is `NULL`, or an expression.
  - `CreateTable` gained `if_not_exists` and `constraints`. New variants: `DropTable`,
    `CreateIndex`, `DropIndex`, `CreateTrigger`, `DropTrigger`, `PragmaForeignKeys`, `Begin`,
    `Commit`, `Rollback`. `Inserted` has `Expr`, for what is not always the same.
  - `Savepoint { name }`, `RollbackTo { name }` and `Release { name }` are new variants.
    Exhaustive matches on `SQLCommand` need to handle them.
  - The `to_string` method and the `FromStr` and `FromIterator<String>` impls
    are gone.
- The database file has another format, with a version, checksums and a third of the
  size. Files of earlier versions are not read: they are refused and left alone. The
  layout is described in `src/core/file.rs`.
- Library: a `Row` is an `id` and a list of `values` in the order of the schema, instead
  of a map. `Table::value`, `Table::named` and `Row::get` read it; `Table::listed` and
  `Table::add_row` add one. `Index::rebuild` takes the table. `RowEdits` and `RowUpdate`
  name rows by their ids. The database, its tables and its indexes are no longer
  `Serialize`: `FerrousDB::to_bytes` and `from_bytes` take their place, and `bincode`
  is not a dependency anymore.
- Library: a column that `insert_into`, `insert_many` and `RowEdits::inserts` leave out has
  its default. `RowEdits::inserts` has an `Option` for each value, where `None` is `NULL`.
- `1.5` is read as a `REAL` by `DataType::from_str`. `DataType` has two more variants,
  `Real` and `Blob`.
- The names of tables that earlier versions stored with their quotes are not looked for.
- Library: `Constraint::ForeignKey` has a `Reference`, with the table, the column and what
  happens on delete and on update. `Table` has `constraints`, and `FerrousDB` has `triggers`.
  `Index::column_name` gives an `Option`, as an index can be on more than a column.
- In the shell, a blank line inside brackets does not end a statement, and a `CREATE INDEX`
  without `;` waits for its `WHERE`.
- The shell is called `ferrousdb`, not `repl`.
- The GUI of earlier versions, the binary `gui`, is gone, and with it the `druid`
  dependency: neither the library nor the shell links GTK. The desktop program is
  `ferrousdb-gui`, in `gui/`. The `time`, `im` and `chrono` dependencies were
  removed.
- `SQLCommand` has another variant, `ExplainQueryPlan(Select)`, and is `Clone`.
- `a ISNULL` and `a NOTNULL` are `a IS NULL` and `a IS NOT NULL`, and `a GLOB b` is an operator,
  as in SQLite. `a ISNULL` was read as a column `a` called `ISNULL`, so a column named `isnull`,
  `notnull` or `glob` without `AS`, as in `SELECT a isnull FROM t`, needs `AS` now.
- A condition that is given to a function has no brackets of its own in the name of a column:
  `SELECT COALESCE(a = 1, b)` gives a column called `COALESCE(a = 1, b)`, which was
  `COALESCE((a = 1), b)`. So does a column of a view without `AS`.
- The names `TOTAL`, `GROUP_CONCAT` and `STRING_AGG` are of aggregates, and `MAX` and `MIN` of
  two values or more are functions of them.

### Added

- **The desktop app in English.** `ferrousdb-gui` is in Portuguese and in English, and takes the
  language the system asks for (`LANGUAGE`, `LC_ALL`, `LC_MESSAGES` and `LANG` on Linux, the
  preferred languages on macOS and Windows): Portuguese where the first it knows is `pt`, English
  otherwise. So on a system in English the window that was in Portuguese is now in English;
  **View › Português** chooses it again, and **Exibir › Idioma do sistema** goes back to the
  system's. The choice is kept in `gui.json`, as `"language": "pt"`, `"en"` or `"system"`. Numbers
  follow the language too: `1,012.75` in English, `1.012,75` in Portuguese.
- **`WITH` before `INSERT`, and any query as the rows of an `INSERT`.**
  `WITH ... INSERT INTO t SELECT ...` is read as SQLite reads it, with recursive tables too.
  After `INSERT INTO t`, a compound query (`UNION`, `VALUES ... UNION VALUES ...`), a `WITH`,
  subqueries and window functions are read, where only one plain `SELECT` was. It is so in
  `FerrousDB` and in `Database`, with parameters and in prepared statements; the query reads
  the open transaction, and a statement that fails leaves nothing. Refused, each with a hint
  that says what to write: `WITH` before `INSERT ... VALUES` and `DEFAULT VALUES`,
  `INSERT OR ...` after a `WITH`, a `WITH` in both places, and `WITH` before `UPDATE` or
  `DELETE`.
- **A window function inside an expression**, as in `ROUND(AVG(x) OVER (...), 2)`,
  `x - LAG(x) OVER (...)`, a `CASE`, and `100.0 * SUM(x) / SUM(SUM(x)) OVER ()` with a
  `GROUP BY`. It was read only as a whole item of a `SELECT`, and refused inside anything else.
  What is around it sees a value of one type, whatever the rows are, so that what is refused
  for a type, such as `note || ROW_NUMBER() OVER (...)`, is refused with no row too.
  `docs/sql.md` has a section on window functions, and one on subqueries.
- `FILTER (WHERE ...)` before `OVER`, for `COUNT`, `SUM`, `AVG`, `MIN` and `MAX`, and `t.*`
  beside a window function.
- **A subquery that reads the row around it is run once for all the rows**, and not once for
  each, when it is an `EXISTS`, a `NOT EXISTS` or an aggregate such as `(SELECT COUNT(*) ...)`
  whose `WHERE` ties a column of its own to one of that row with `=`, both integers, as in
  `WHERE o.customer_id = c.id AND o.status = 'paid'`. It gives the same rows, and the same
  error where one of them fails. A query of 100,000 customers with one of each kind on
  500,000 orders did not end in 4 minutes, and takes 3 seconds. The other subqueries that read
  the row around them are run for each row, as before.
- **A query with `WITH`, `UNION`, a subquery or a window function copies a table only where it
  has to**, with `Database` and in the shell. Each one copied every table that it names, all
  its rows, made the indexes of the copy, and then copied all of it once more, before it read
  a row: `SELECT COUNT(*) FROM order_items UNION ALL SELECT COUNT(*) FROM orders` took 3.4
  seconds on 2,000,000 and 500,000 rows, each time, where each `SELECT` alone takes none. Now
  a part of the query that counts a table, or that an index or a `LIMIT` answers, reads the
  pages as the same `SELECT` alone does. A table that is read whole is copied once for the
  query, when a second part reads it, and the indexes of the copy are made only for a table
  that many parts read, as a subquery that is run for each row does. The rows are the same.
  Six counts with `UNION ALL` on 3,000,000 rows went from 5.0 seconds to 0.16, a moving
  average over a `WITH` from 2.7 to 0.7, and the query above of 100,000 customers from 3.4 to
  2.2. A query on a `FerrousDB`, which has its tables in memory, copies them as before.
- **An aggregate window function is not computed again from the first row of its frame for
  each row.** `SUM(x) OVER (PARTITION BY g)` added up the partition once for each of its rows,
  6.2 seconds for 100,000 rows in 8 partitions, and takes 0.08. A total up to each row, with
  `ORDER BY` or `ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW`, is the same, and so are
  `COUNT`, `AVG`, `MIN` and `MAX`. A frame that starts at another row for each row, as
  `ROWS BETWEEN 6 PRECEDING AND CURRENT ROW`, is computed as before. With the change above, a
  `WITH` of a three-table join, ranked by `ROW_NUMBER` and totalled by `SUM` in 100,000 rows,
  went from 10.9 seconds to 3.0.
- **A `SELECT` that joins three tables or more, or that reads a view, makes no index of the
  copies it is run on**, with `Database` and in the shell. Such a statement copied each table
  that it reads and made every index of each copy before it read a row, which took longer
  than the join itself. It now looks up the rows that it joins in a table of them, as it did
  for a column that has no index, and gives the same rows in the same order. A join of six
  tables with 3,000,000 rows went from 4.9 seconds to 3.8, and from 1.3 GB of memory to 0.75;
  one of three tables from 3.7 seconds to 2.2; a count through a view of 500,000 rows from
  1.3 to 0.3. A `SELECT` of one table, and a `JOIN` of two tables by one column of each, are
  read from the file as before, and so is every `SELECT` of a `FerrousDB`.
- **`EXPLAIN QUERY PLAN` reads no row**, with `Database` and in the shell. It copied every
  table of the `SELECT` and made the indexes of the copies to tell the steps: 1.3 seconds for
  a table of 500,000 rows and 3.6 for the join of six tables above, where it now takes none.
  It has words for what it did not tell: an index of several columns
  (`(customer_id = ? AND created_at >= ?)`), the count that is kept with a table, a count in
  an index alone, and a full-text or a vector index.
- **`VALUES` as a query**, in a `WITH`, in parentheses in `FROM` and beside a `UNION`, with
  the columns `column1`, `column2` and so on of SQLite. Alone, as a statement, it is still
  refused.
- A table of a `WITH` is recursive by what it reads, with the word `RECURSIVE` or without it,
  as in SQLite, and a `LIMIT` after its step ends it.
- A prepared `WITH ... SELECT`, or another query of that kind, runs with `Statement::query`,
  which said `Only SELECT can be run as a query`.
- A `JOIN` looks up the rows of a table whose `INTEGER` column has to be equal to what is
  computed from the tables before it, as in `ON p.id = o.id % 100 + 1`: in an index of the
  column, or in a table of its rows made for the statement. It read every row of the table
  for each row on its left. `EXPLAIN QUERY PLAN` says `SEARCH` for it. A load of 2,000,000
  rows that joins 20,000 products this way did not end in 14 minutes, and takes 8 seconds.
- **Project website:** An English landing page with an in-browser WebAssembly
  playground for editing SQL, running queries and previewing changes, published
  through GitHub Pages. The installation section links to the releases and
  supported registries and provides copyable commands.

- **Faster reads and loads.** In `ferrous-compat bench`, next to SQLite 3.54.1 and at 10,000
  orders, a `COUNT` of a range went from 9.3 times SQLite's time to 0.9, `ORDER BY ... LIMIT`
  from 11 to 1.0, `GROUP BY` from 1.8 to 0.6, a `JOIN` with `GROUP BY` from 2.0 to 0.6, the
  rows of an indexed value from 2.0 to 1.1, and loading every row in one transaction from 6.7
  to 3.0. But for what is under `Fixed`, no statement gives another answer for it, and the
  file format is the same.
  - A scan lends each row to the statement that reads it, where it gave a copy
    (`ferrous_storage::TableScan`, `IndexScan`, `TableBTree::get_with`,
    `IndexBTree::for_each_from`). Only the columns that the statement names are read from the
    bytes of a row, and a comparison of a number in a `WHERE` that cannot fail is tested on
    those bytes first. Joins of two tables, by hash or through an index, read lent rows too.
  - `ORDER BY ... LIMIT n` keeps the first `n` rows as they come, where its keys cannot fail,
    and sorts no more than them.
  - The catalog is shared by the statements that read it, and the `WHERE` of a scan is read
    once for each run of the statement.
  - An insert goes down each B-tree once. A leaf that fills up at the end of a tree is left
    full and the next one started, so rows loaded in the order of their key fill their pages.
    The checks of `UNIQUE` and of a foreign key ask the index without a copy of the key.
  - The CRC-32C of a page is computed with the SSE4.2 instructions of the processor, where it
    has them. It is the one `unsafe` this adds, and it reads nothing through a pointer.
  - A new database and its log are made durable with four `fsync`s where six were called: the
    directory is synced once for both files, and the log is not synced again after a
    checkpoint has emptied it, since the database file, which is, already has what it held.
- **AI-agent diagnostics, program output, MCP, safety limits, branching & hybrid search:**
  - `Diagnostic`, `ErrorCode`, and `ErrorLocation` alongside `FerrousDBError` (`Connection::diagnose`), with stable `FERROUS_ERR_*` codes, source line/column, Levenshtein closest-name suggestions, and 100% hint coverage for *Not supported* refusals tracked in `docs/compat.md`.
  - CLI `--json` (NDJSON per statement/command/error), `--read-only`, `--mcp` (`crates/ferrous-mcp`, dual MCP `2026-07-28` stateless + legacy handshake), `--mcp-config <claude|codex|cursor|gemini|all>`, and documented exit statuses (`0`, `1`, `2`).
  - Engine-enforced `ExecutionLimits` (`--no-write`, `--no-schema`, `--require-where`, `--no-drop`, `--max-rows`), savepoint `Connection::preview` (with volatile-function detection and pre-commit row/schema diff), and Format v2 restore points (`Connection::create_restore_point` / `restore_to`, automatic `session_start` + `undo` in MCP), exposed across CLI, MCP, C API, and WASM.
  - Database branching, diffing, and three-way merging (`.branch create|list|switch|merge|delete`, `.diff A B`, `Connection::branch_*`, and MCP `branch`/`diff`/`merge_branch` tools) stored in `<db>.branches/` with git commit metadata, plus page-level Copy-on-Write `CowOverlayVfs` (`Database::open_cow_branch`) for $O(\text{dirty pages})$ branch isolation.
  - Step-level audit trail and surgical undo (`AuditEntry`, `Connection::enable_audit`/`audit_history`/`undo_steps`/`undo_to`, `PRAGMA audit_log`, CLI `.history`/`.undo`, MCP `history`/`undo` with `steps`/`step_id`).
  - Zero-dependency pure-Rust SQLite 3 B-tree importer (`Connection::import_sqlite_file`/`import_sqlite_bytes`, CLI `--from-sqlite` and `.import-sqlite`).
  - Zero-dependency PostgreSQL Wire Protocol v3 server crate (`crates/ferrous-pgwire`, CLI `--pgwire <ADDR>`) with Simple & Extended Query (`$1` placeholder translation), SQLSTATE + `Hint` error mapping, and engine-enforced `ExecutionLimits`.
  - Modern SQLite/ORM SQL additions: `INTEGER PRIMARY KEY AUTOINCREMENT`, composite `PRIMARY KEY (a, b)`, `CREATE TABLE ... AS SELECT`, `CREATE TEMP TABLE`, `UPDATE ... FROM`, aggregate `FILTER (WHERE ...)`, and strict aliases (`DATE`, `DATETIME`, `TIMESTAMP`, `TINYINT`, `INT8`, `MEDIUMINT`, `CHARACTER`, `NVARCHAR`, `NCHAR`, `CLOB`).
  - Discovery & ecosystem packaging: auto-checked `llms.txt`, Agent Skill (`skills/ferrousdb/SKILL.md`), npm package (`packaging/npm/` with `better-sqlite3`-compatible disk persistence & Drizzle ORM proxy adapter), Python PEP 249 DB-API 2.0 + LangGraph `FerrousSaver` package (`packaging/python/`), Homebrew formula (`packaging/homebrew/ferrousdb.rb`), `packaging/install.sh`, `cargo-binstall` metadata, reproducible `ferrous-compat agent-eval` benchmark vs SQLite, and gated publish jobs in `.github/workflows/release.yml`.
  - Hybrid full-text (BM25) + vector (HNSW) Reciprocal Rank Fusion recipe (`docs/sql.md`, `examples/hybrid_search.rs`, `examples/hybrid_search.sql`) and `Connection::hybrid_search`.
- **Paged B+Tree + WAL storage engine (`crates/ferrous-storage`):**
  - Pluggable `Vfs` abstraction with `OsVfs`, `MemoryVfs`, and `FaultInjectVfs` (simulating
    power loss and torn sector writes for Deterministic Simulation Testing).
  - Format v2 binary pages (4096-byte slotted pages, overflow chains, freelist trunks) with
    page-ID-bound CRC-32C checksums.
  - Clock-Sweep `BufferPool` + `Pager` with `OpenOptions` (`cache_bytes`, `sync_mode`,
    `wal_autocheckpoint`, `busy_timeout`, `read_only`) and $O(\text{dirty pages})$ savepoints.
  - Real binary `<db>.wal` with chained 64-bit CRC-32C, multi-reader / single-writer Snapshot
    Isolation, crash recovery ignoring torn tails, and `CheckpointMode::Passive` / `Truncate`.
  - Iterative on-disk `TableBTree` (`RowId -> Record`) and `IndexBTree` (`EncodedKey -> ()`)
    with bidirectional cursors, persistent `SystemCatalog` on Page 1, and full physical
    integrity verification (`check_physical_integrity`).
- **Concurrent `Database` and `Connection` API** in `ferrous_db`: `Database` (`Clone + Send + Sync`)
  shares the paged storage handle across concurrent readers and writers, with fast on-disk paths
  for `COUNT(*)`, indexed `WHERE` lookups, `ORDER BY ... LIMIT`, and direct paged DML.
- **Cost-Based Query Planner (`ANALYZE`) & Volcano Streaming Executor:**
  - `ANALYZE [table]` persists table/column cardinality, null-fraction, and min/max statistics
    in `SystemCatalog` (`CatalogKind::Stats`).
  - `CostBasedPlanner` (`LogicalPlan` → `PhysicalPlan`) chooses between `O1TableCount`,
    `IndexOnlyRangeCount` (via leaf-granular `IndexBTree::count_range`), composite `IndexPrefixScan`,
    `IndexOrderLimit`, bounded-heap `TopNTableScan`, and `StreamingFilterLimit`.
- **Advanced SQL Relational Engine:**
  - CTEs (`WITH` and `WITH RECURSIVE`), set operations (`UNION`, `UNION ALL`, `INTERSECT`, `EXCEPT`),
    subqueries (`FROM (SELECT ...)`, `IN (SELECT ...)`, `EXISTS`, scalar), `RIGHT`/`FULL OUTER JOIN`,
    and window functions (`ROW_NUMBER`, `RANK`, `DENSE_RANK`, `LAG`, `LEAD`, `FIRST_VALUE`,
    `LAST_VALUE`, and window `SUM`/`COUNT`/`AVG`/`MIN`/`MAX` with `PARTITION BY` / `ORDER BY`).
- **Optimistic MVCC, CDC & WAL Replication:**
  - `BEGIN CONCURRENT` / `Connection::begin_concurrent()` with First-Committer-Wins page and
    table-version conflict detection (`FerrousDBError::Conflict`).
  - `Database::subscribe_cdc()` streaming committed `CdcEvent`s (`Insert`, `Update`, `Delete`,
    `Ddl`, `Commit`) with zero overhead when unused.
  - Physical WAL frame export/apply (`export_wal_frames_since` / `apply_wal_frames`) for replica sync.
- **Native Encryption-at-Rest & Async I/O:**
  - Pure-Rust RFC 8439 **XChaCha20-Poly1305** block-level authenticated encryption (`EncryptedVfs`,
    `Database::open_encrypted`, `OpenOptions::encryption_key`) with WAL-frame-aligned AEAD blocks
    verified under Deterministic Simulation Testing (power loss + torn writes).
  - Runtime-agnostic `AsyncVfs`, `ThreadedAsyncVfs`, `AsyncDatabase`, and `block_on`.
- **Full-Text Search (BM25) & Vector Search (HNSW):**
  - `CREATE FULLTEXT INDEX` persisted inverted `IndexBTree` storing doc lengths and per-term
    frequencies (zero-table-fetch Okapi BM25 ranking), prefix (`term*`) & exclusion (`-term`)
    queries, `Connection::fts_search`, SQL `FTS_MATCH` / `FTS_SCORE`, and `CostBasedPlanner`
    `FullTextIndexScan` routing.
  - `VECTOR` column type, `VEC`, `VEC_DIMS`, `VEC_NORM`, `VEC_COSINE_DISTANCE`, `VEC_L2_DISTANCE`,
    `VEC_DOT` SQL functions, binary per-node incremental persisted HNSW graph index
    (`CREATE VECTOR INDEX ... [USING cosine|l2]`, $O(M \log N)$ paged insert/delete and lazy
    paged search), `Connection::vector_search`, and `CostBasedPlanner` `VectorKnnScan` routing.
- **Production SQL Parity & Query Engine Hardening:**
  - `INSERT OR IGNORE`, `INSERT OR REPLACE` / `REPLACE INTO`, `INSERT ... ON CONFLICT (...) DO NOTHING | DO UPDATE SET ...`
    (with `excluded.<col>`), and `RETURNING` on `INSERT`, `UPDATE`, and `DELETE`.
  - `CREATE UNIQUE INDEX`, `VACUUM` (compacting freelist/fragmented pages atomically), virtual
    `sqlite_schema` / `sqlite_master` introspection, and `PRAGMA table_info`, `index_list`,
    `user_version`, `journal_mode`, `integrity_check`, `foreign_key_check`.
  - Correlated subqueries (`EXISTS`, `NOT EXISTS`, `IN (SELECT ...)`, scalar `(SELECT ...)`).
  - Paged streaming query execution: `StreamingTableScan` (streaming `GROUP BY`/`HAVING`),
    `PagedHashJoin`, and `PagedIndexNestedLoopJoin` directly over `PageReader`; zero-reparse
    prepared point lookup fast path (`SELECT ... WHERE indexed_col = ?`).
  - True paged optimistic MVCC (`BEGIN CONCURRENT`) operating directly on `Pager`/`WriteTx`
    without full-database staging clones; bounded `CdcHub` channels (`subscribe_cdc_bounded`,
    `dropped_count`) preventing OOM on slow consumers.
  - Storage hardening: bounded global async I/O worker pool (`io_worker_count`), B+Tree leaf
    coalescing on sparse deletes, cross-process external WAL commit refresh, and pluggable
    object-safe VFS (`DynVfsBackend` / `Database::open_with_vfs`).
  - Expanded C-ABI (`crates/ferrous-ffi`) with prepared statements, typed error codes, BLOB
    reading, transactions/MVCC, and checkpointing; true paged Format v2 WASM runtime
    (`crates/ferrous-wasm`) with random-access OPFS `OpfsStorageBackend` and complete JS linear-memory ABI.
    and `Connection::vector_search`, automatically maintained on `INSERT`/`UPDATE`/`DELETE`.
- **Ecosystem Crates, CLI & CI:**
  - `crates/ferrous-ffi` (`cdylib`/`staticlib` + `include/ferrousdb.h`) and `crates/ferrous-wasm`
    (`wasm32-unknown-unknown` + `BrowserStorageBackend` OPFS/IndexedDB bridge).
  - CLI `.analyze` and `.checkpoint` dot commands, Portuguese conflict messages in `ferrousdb-gui`,
    and `.github/workflows/fuzz-dst.yml` for scheduled extended DST, WASM builds, and `cargo-fuzz`.
- SQL supports `INSERT ... SELECT` with the ordinary SELECT clauses and parameters.
  It reads the source before writing, even when it reads the destination table,
  and inserts the result as one atomic statement. `Statement::execute` runs prepared
  inserts of this form. `SQLCommand::InsertSelect { table, columns, query }` is
  an additive public variant alongside `InsertInto` for `VALUES` and `DEFAULT VALUES`.
- The functions and operators of SQLite that applications use, with FerrousDB's types: each
  takes values of the types it says and refuses others before any row is read, and what SQLite
  gives `NULL` for, such as `SQRT(-1)` or the date `2024-02-30`, is an error.
  - Text: `LTRIM` and `RTRIM`, `TRIM` of other characters than spaces, `INSTR`, `CHAR`,
    `UNICODE`, `QUOTE`, `CONCAT`, `CONCAT_WS`, and `PRINTF` and `FORMAT`, with `%d`, `%i`, `%f`,
    `%s`, `%x`, `%X`, `%o` and `%%`, the flags `-`, `+`, space and `0`, a width and a precision,
    which write what SQLite's `printf` writes: 16 significant digits for `%f`, the zeros of `0`
    as digits of `%d`, `%x` and `%o`, and widths of `%s` in bytes.
  - Numbers: `ROUND`, which rounds half away from zero from 18 significant digits, as SQLite
    does, `SIGN`, `CEIL`, `CEILING`, `FLOOR`, `SQRT`, `POWER`, `POW`, `MOD`, and `MAX` and `MIN`
    of two values or more.
  - `IFNULL`, `IIF`, `TYPEOF` and `RANDOM`, which is not the same each time, as `RANDOMBLOB`.
  - Dates and times, as SQLite writes them: `DATE`, `TIME`, `DATETIME`, `STRFTIME`, `JULIANDAY`
    and `UNIXEPOCH`, with the modifiers `+N days`, `hours`, `minutes`, `seconds`, `months` and
    `years`, `+HH:MM` and `+YYYY-MM-DD HH:MM`, `start of` and `end of` a day, a month and a year,
    `weekday N`, `unixepoch`, `julianday`, `auto`, `subsec`, `ceiling` and `floor`, and
    `CURRENT_DATE` and `CURRENT_TIME`. Times are read as SQLite reads them, from negative years
    to `24:00` and fractions of a second kept to the millisecond. `'now'` is the time of the
    statement, and is refused in a `CHECK`, a generated column and an index. There is no time
    zone but UTC, so `localtime` and `utc` are refused.
  - A function takes 1000 values at most, as in SQLite, and a text that it is given or makes
    has 256 MiB at most.
  - Where FerrousDB gives another answer than SQLite on purpose, `docs/sql.md` says so next to
    the function and `docs/compat.md` shows it: `->>` is always `TEXT`, as `JSON_EXTRACT`, so
    `MAX`, `ORDER BY` and comparisons of what it gives differ from SQLite's, where a number of
    the JSON is a number; `MAX`, `MIN`, `COALESCE`, `IFNULL` and `IIF` make whole numbers `REAL`
    among `REAL`s, where SQLite keeps the `INTEGER`; `CHAR` and `PRINTF` with a `NULL` are
    `NULL`; a `BOOLEAN` is `true` or `false` in JSON and `QUOTE`, where SQLite writes 1 or 0; a
    `REAL` is written with the fewest digits that read back as it, `1e100` where SQLite writes
    `1.0e+100`; `%` of a `REAL` keeps its fraction; and a character 0 is a character like
    another in `UNICODE` and `PRINTF`.
  - Aggregates: `TOTAL`, `GROUP_CONCAT` and `STRING_AGG`.
  - JSON: `JSON`, `JSON_OBJECT`, `JSON_ARRAY`, `JSON_ARRAY_LENGTH`, `->` and `->>`.
  - Operators: `GLOB` and `NOT GLOB`; `IS`, `IS NOT` and `IS [NOT] DISTINCT FROM` between any
    two values; the bits of `INTEGER`s with `&`, `|`, `~`, `<<` and `>>`, applied in SQLite's
    order; `+a`; and `COLLATE NOCASE`, `RTRIM` and `BINARY` on what is compared and in
    `ORDER BY`. A `COLLATE` where it would change nothing is refused.
- Library: `dialect::FerrousDialect`, the dialect of `sqlparser` that the engine reads SQL in:
  the generic one, with SQLite's `IS`, `GLOB`, `ISNULL`, `NOTNULL` and `~`, and SQLite's order
  of `&`, `|`, `<<`, `>>`, `->` and `->>`. The shell tells where a statement ends with it. A
  `CHECK`, a view or a trigger with `a IS b`, `a ISNULL` or `a NOTNULL` keeps the words it was
  written with, so what `.schema` writes reads back.
- `compat/`, the tool `ferrous-compat`, which runs the same SQL in SQLite and in FerrousDB.
  `docs/compat.md` is written from its runs of `compat/cases/`, and
  says for each feature what is the same and what each engine gives where it is not; a test,
  run by CI, fails when the page is not what the engine gives. `ferrous-compat import` copies
  a SQLite database into a new FerrousDB file and lists what was refused, `run` compares a
  SQLite script, and `bench` times the same work in both.
- A `PRIMARY KEY` and each `UNIQUE`, of one column or of several, have an index of their own,
  which every change keeps up to date and which is made again when a file is opened. It is not
  in the file, whose bytes are the same as they were. The checks of keys and of the foreign
  keys that point to them read it, and so do `WHERE id = ?` and a `JOIN` on a key: finding an
  order by its key among 100,000 took 1.2 ms and takes 14 µs, or 7 µs as a prepared
  statement.
- An index of one column answers ranges, `<`, `<=`, `>`, `>=` and `BETWEEN`, and what several
  of them say of one column together. An `ORDER BY` whose first key is its column, with a
  `LIMIT`, reads the rows in its order until it has enough, instead of sorting them all. Both
  are so only where nothing in the `WHERE` or the `ORDER BY` can fail, as for `=`. Of the parts
  of a `WHERE` that indexes answer, the one with the fewest rows is read, and a number of the
  other type is looked up when it is exactly one of the column's, as `2` in a `REAL` column.
- `EXPLAIN QUERY PLAN SELECT ...`: a row for each step, with an `id`, the `id` of the step it
  is a part of, and what is read: every row of a table or a view (`SCAN`), or what an index is
  asked (`SEARCH ... USING INDEX i (a > ?)`), and whether the rows are sorted. `query` and
  `query_with` run it too.
- Prepared statements: `FerrousDB::prepare` reads a statement once, and `Statement::execute`
  and `Statement::query` run it with values for its parameters, as `execute_with` and
  `query_with` run its text. `Statement::sql` and `Statement::parameter_count` tell what it is.
  Finding a row by its key among 100,000 takes 5 µs with one and 15 µs without. `ferrous-compat
  bench` uses them, as it uses those of SQLite.
- Random statements run in SQLite and in FerrousDB, from a seed: tables with constraints,
  changes, queries with joins and aggregates, indexes, views, triggers, `ALTER TABLE` and
  transactions, in the part of SQL both read the same way. A test in `compat/` fails when
  FerrousDB panics, runs what SQLite refuses, refuses what SQLite runs other than on purpose
  (`random::Refusal`), or differs in rows, column names, counts, tables, index keys,
  schema object names or transaction state. The test reduces each finding to a shorter script.
  `ferrous-compat random` runs as many as asked, and `ferrous-compat run --twin` replays what
  it prints. The differences that are known, and why, are `random::Known`.
- `fuzz/`, `cargo fuzz` targets for the parser, for statements on a database in memory (a
  statement that fails changes nothing, the integrity check finds nothing, a `ROLLBACK` gives
  back the database there was at `BEGIN`), and for reading a file.
- Indexes: ordered indexes, of kind `BTREE` (default) or `HASH`, kept up
  to date by every change; the index code supports range scans and ordered
  iteration. `CREATE INDEX [IF NOT EXISTS]
  [name] ON table [USING ...] (...)`, `DROP INDEX [IF EXISTS]`, and the REPL
  command `.indexes`. A `JOIN` uses the indexes, and so does a `WHERE` that says what a
  column is equal to.
- A `WHERE` is tested on no more rows than it takes. An index on one column answers
  `column = value` and `column IN (...)` in `SELECT`, `UPDATE` and `DELETE`, and in a `JOIN`
  the parts of a `WHERE` that name the tables already joined are tested before the next one
  is. Only what cannot fail is tested early, so the rows and the errors are the same. In a
  test with 50,000 orders and 150,000 items, joining three tables for one order took 1.6 ms
  instead of 25 ms, and a trigger that finds its row by an indexed `id`, fired for 10,000
  rows, 0.2 s instead of 1.0 s.
- A view makes no more rows than the statement that reads it wants. What a `WHERE` or an `ON`
  says of its columns is tested on the rows it is made of, where an index may answer it, and so
  are the values that a `JOIN` looks for in it when they are few. Columns that are not read are
  not computed, and with only a `LIMIT` it stops at the last row of that. One order of a view of
  129,000 rows took 66 ms, and takes 0.1 ms. A view that may fail for some row, as by arithmetic
  or `SUM`, is still read whole, and fails if it does. A view read alone gives its rows without
  copying them.
- Constraints: `NOT NULL`, `UNIQUE`, `PRIMARY KEY`, `CHECK` and `REFERENCES`, read
  from `CREATE TABLE` and enforced on every change. A change that breaks one
  leaves the database as it was.
- SQL: multi-row `INSERT`, `NULL` values, `DROP TABLE` (refused while another
  table references it), `CREATE TABLE IF NOT EXISTS`, `DROP ... IF EXISTS`, and
  `BEGIN`, `COMMIT`, `ROLLBACK` (`START TRANSACTION`, `END` and the `WORK` and
  `TRANSACTION` words are read too).
- SQL savepoints with `SAVEPOINT`, `ROLLBACK TO` and `RELEASE`, including named
  nesting and transactions opened by a savepoint. Each savepoint keeps an
  in-memory snapshot of the database contents.
- Transactions in the library: `begin`, `commit`, `rollback`, `in_transaction`
  and `transaction`, which commits its closure's work or undoes it.
- `WHERE` conditions with `=`, `!=`/`<>`, `<`, `<=`, `>`, `>=`, `AND`, `OR`, `NOT`,
  `IS NULL`, `IS NOT NULL` and parentheses, in `SELECT`, `UPDATE`, `DELETE` and
  `CHECK`. Literals are converted to the type of the column they are compared
  with.
- Conditions: `LIKE`, `ILIKE`, `IN`, `BETWEEN` and their opposites. `LIKE` is case sensitive.
- Expressions: the operators `+`, `-`, `*`, `/`, `%` and `||`, `CASE`, `CAST`, and the functions
  `LOWER`, `UPPER`, `LENGTH`, `TRIM`, `SUBSTR`, `REPLACE`, `ABS`, `COALESCE` and `NULLIF`. They
  can be in conditions, in every clause of a `SELECT`, in `VALUES` and in `SET`.
- `SELECT` without `FROM`, as in `SELECT 1 + 1`.
- `DEFAULT` in the definition of a column, as a value in `VALUES` and `SET`, and in `INSERT INTO t
  DEFAULT VALUES`. `ADD COLUMN` fills the rows with it. In the library, `Constraint::Default` and
  `ColumnSchema::default_value`.
- A default that is computed for each row, as in `DEFAULT CURRENT_TIMESTAMP` and
  `DEFAULT (lower(hex(randomblob(16))))`. It is constraint 8 of the file format, as text. In the
  library, `Constraint::DefaultExpression`, `ColumnSchema::default_expression` and
  `has_default`.
- Functions: `HEX`, `RANDOMBLOB`, `CURRENT_TIMESTAMP`, `JSON_VALID`, `JSON_TYPE` and
  `JSON_EXTRACT`. `CURRENT_TIMESTAMP` is one time in a statement. `RANDOMBLOB` gets its bytes
  from the system, through the crate `getrandom`.
- `STRICT` after the columns of a table, which is what always happens, and
  `PRAGMA foreign_keys = ON`.
- Table constraints: `UNIQUE` over several columns, and names for `UNIQUE`, `CHECK` and
  `FOREIGN KEY`, which errors tell. `ALTER TABLE ... ADD CONSTRAINT` and `DROP CONSTRAINT`. In the
  file they are sections of kind 4. In the library, `TableConstraint`, `TableRule`,
  `FerrousDB::create_constrained_table`, `Table::foreign_keys`, `Table::is_key` and
  `Table::to_sql`.
- Foreign keys with `ON DELETE` and `ON UPDATE`, `CASCADE` or `SET NULL`. What follows a change
  is part of its statement, and is followed in turn. They are constraint 10 of the file
  format. In the library, `Reference` and `Action`. `edit_rows` follows them too, and can
  change several tables inside a transaction.
- Indexes on several columns, on expressions, with `DESC` and with `WHERE`. They are kept up to
  date and saved, in sections of kind 5, and nothing reads them yet. In the library,
  `IndexKey`, `IndexedValue`, `Index::on`, `find_all`, `keys`, `condition` and `to_sql`, and
  `FerrousDB::create_index_on`.
- Triggers: `CREATE TRIGGER ... AFTER INSERT`, `UPDATE [OF ...]` or `DELETE`, for each row, with
  `WHEN` and a body of `INSERT`, `UPDATE` and `DELETE`, and `DROP TRIGGER`. They are fired when
  the statement has made all its changes, and are part of it. In the file they are sections
  of kind 6. In the library, `Trigger`, `TriggerEvent`, `FerrousDB::create_trigger` and
  `drop_trigger`.
- Files without any of these are the same as before, byte by byte. An earlier build refuses a
  file that has one, and leaves it alone.
- Generated columns: `column type GENERATED ALWAYS AS (expression) STORED`, in `CREATE TABLE`
  and in `ALTER TABLE`. The database computes the column from other columns of the same row
  when a row is inserted and when one of those columns changes, and refuses a value given to
  it. `ADD COLUMN` and `MODIFY COLUMN` compute it for the rows there are. With `VIRTUAL` in the
  place of `STORED`, the values are not in the file, and are computed when it is opened
  (constraint 9, `Constraint::Virtual`, `ColumnSchema::is_virtual`).
  It is constraint 7 of the file format, with the expression as text; files without one are
  the same as before, and an earlier build refuses a file that has one. In the library,
  `Constraint::Generated`, `ColumnSchema::generated`, `rename_in_expression` and
  `columns_in_expression`; `check_integrity` tells a row whose value is not what is computed.
  In the GUI, the cells of a generated column are not edited, the import does not fill it and
  the structure editor shows its expression.
- Types `REAL` (`FLOAT`, `DOUBLE`, `DOUBLE PRECISION`) and `BLOB`, with the literals
  `2.5`, `1e3` and `x'0AFF'`. `INTEGER` and `REAL` are compared without rounding.
- Every row has an id, which `rowid` reads. It never changes and is not used again.
- Views: `CREATE VIEW [IF NOT EXISTS] name [(columns)] AS SELECT` and `DROP VIEW
  [IF EXISTS]`. What a view needs cannot be taken from it. In the library,
  `FerrousDB::create_view`, `drop_view`, `view_table`, `view_columns`, `sources_of_view` and
  `View`.
- `SELECT` over several tables and views: `JOIN`, `LEFT JOIN` and `CROSS JOIN`. Equal columns
  are looked up in an index of the joined table, if there is one.
- `SELECT`: `DISTINCT`, `GROUP BY`, `HAVING`, the aggregates `COUNT`, `SUM`, `AVG`,
  `MIN` and `MAX` (with `DISTINCT` inside them), `ORDER BY` with `NULLS FIRST` and
  `NULLS LAST`, positions and aliases, qualified column names and table aliases.
- Library: `FerrousDB::execute` returns an `Output` (`Rows(ResultSet)`,
  `Affected` or `Done`). `FerrousDB::query` runs a `SELECT` and returns a
  `ResultSet`. Also `insert_many`, `update_values`, `drop_table`, `drop_index`
  and `create_named_index`. The crate root exports `Output`, `ResultSet`,
  `Index`, `IndexType` and `sql_name`.
- Library: parameters, `?` and `?1`, whose values are given apart from the SQL.
  `FerrousDB::execute_with`, `FerrousDB::query_with`, `Param`, the `params!` macro and
  `parse_sql_with`. Integers, `bool`, text and bytes become a `DataType` with `into`.
- Library: `FerrousDB::edit_rows` updates, deletes and adds many rows at once, in
  one or several tables, all or nothing. The rows are known by their ids and the
  constraints are checked once, when all the changes are made. The error,
  `EditError`, names the first row that breaks one.
- `ALTER TABLE`: `RENAME TO`, `RENAME COLUMN`, `ADD COLUMN` and `MODIFY COLUMN` (with
  `FIRST` or `AFTER`) and `DROP COLUMN`, several in one statement, all or nothing.
  Foreign keys, conditions and indexes follow the new names. In the library,
  `FerrousDB::alter_table`, `Alteration`, `Place`, `ColumnSchema::to_sql` and
  `rename_in_condition`.
- Library: `FerrousDB::check_integrity` looks at the whole database for rows that
  break a constraint, values of the wrong type, and definitions, indexes and views
  that make no sense. `FerrousDB::save_copy` writes the database to another file.
- REPL: `-c`/`--command` (repeatable, stops at the first error, exit status 1),
  a database path argument, `-h` and `-V`, statements over several lines, quoted
  text over several lines, and the dot commands `.help`, `.tables`, `.schema`,
  `.indexes`, `.read FILE`, `.exit`/`.quit`.
- Locking: the database file is locked while it is open, through `<database>.lock`.
- Statement log: `ferrousdb.log` beside the database (named after the database
  for other names, as `ferrousdb-<name>.log`). When it reaches 4 MiB it is moved to
  `<log>.1`, replacing the previous one. `SELECT` statements are logged too, and
  a `SELECT`, a `COMMIT` or a `ROLLBACK` runs even if the log cannot be written.
  The log is no more readable by others than the database is.
- GUI: `ferrousdb-gui`, a new desktop program. Rows are sorted, filtered and edited
  in a grid, and changes are reviewed as SQL before they are written; there are an
  SQL editor, an editor and a diagram of the schema, views, import and export of CSV,
  JSON and SQL, a copy of the database and a check of its integrity.
- CI: the library and the REPL are built and tested on Linux, macOS and Windows,
  and so is the GUI; the minimum Rust version is tested; a security audit runs.
  Formatting and clippy run without failing the job, as they do not pass yet.

- Releases: a tag builds the shell and the GUI (`ferrousdb-gui`) for Linux, macOS and
  Windows, on x86-64 and ARM64, the `.deb` and `.rpm` packages and a container image.
- The crates are on crates.io since `0.1.0-rc.3`: `ferrous_db`, `ferrous_storage`,
  `ferrous_cli` (the shell: `cargo install ferrous_cli --version 0.1.0-rc.3`),
  `ferrous_ffi`, `ferrous_wasm`, `ferrous_mcp` and `ferrous_pgwire`. A release sends a
  pre-release to crates.io, npm and PyPI as it does any other version, where publishing
  there is turned on; on npm a pre-release is `next`, not `latest`.

### Fixed

- In `ferrousdb-gui`, the colored edge of a notice, such as `3 changes saved.`, covered its first
  letter. It is now the edge of the band.
- A recursive `WITH` stopped after 10,000 steps and gave the rows it had by then, without a
  word, so a sequence to 500,000 had only its first numbers. It now goes to its end, and one
  that has none fails after 1,000,000 steps with
  `Recursive WITH 'seq' did not end after 1000000 steps`.
- A window function beside `*`, as in `SELECT *, ROW_NUMBER() OVER (PARTITION BY state ...)`,
  was partitioned and ordered by other columns than the ones it names, and gave other numbers.
- A column written after a window function showed the values of the column after it:
  `SELECT a, ROW_NUMBER() OVER (...) AS r, b, c FROM t` gave `c` under `b`.
- `FILTER (WHERE ...)` before `OVER` was read and left out, so `COUNT(*) FILTER (WHERE x > 5) OVER ()`
  counted every row.
- A column written with its table and without `AS` beside a window function, as `t.b`, was
  called `t.b` and not `b`, so that `ORDER BY b` and a `SELECT b` around it did not find it.
- A recursive `WITH` that reads itself before its last `UNION` failed with
  `Table 'x' not found`. It says that only the `SELECT` after it can.
- A `WITH` that has the name of a table gave the wrong rows when the `SELECT` after it had a
  `WHERE` on a column that the table has an index or a key of: the rows of the `WITH` were
  looked for in the index of the table, which is of other rows. On a table `o` with an index
  of `c`, `WITH o AS (SELECT id, c, s FROM o WHERE s <> 'a') SELECT id FROM o WHERE c = 10`
  gave no row where there were two.
- `EXPLAIN QUERY PLAN`, with `Database` and in the shell, told the steps of another plan than
  the one that is run: what a database in memory with every index of one column would do. A
  `SELECT` that reads an index of two columns was told as `SCAN orders`, and is told as
  `SEARCH orders USING INDEX idx_orders_customer_date (customer_id = ? AND created_at >= ?)`.
  A `JOIN` of two tables that reads the joined one whole into a table was told to ask its
  key. The steps are now those of the plan that the `SELECT` is run by.
- No way to install the shell from a release found its files. `packaging/install.sh`, the
  Homebrew formula and the `cargo-binstall` metadata of `ferrous_cli` asked for
  `ferrousdb-v0.1.0-rc.4-x86_64-unknown-linux-gnu.tar.gz`, and a release has
  `ferrousdb-0.1.0-rc.4-x86_64-unknown-linux-musl.tar.gz`, with the shell in a folder of
  that name. `install.sh` also stopped before downloading anything while every release is a
  pre-release, because GitHub then has no latest release: it now installs the newest release
  that is not a pre-release or, while there is none, the newest pre-release, and checks the
  archive against the release's `SHA256SUMS` first. `cargo binstall ferrous_cli` finds the
  files from the next version published to crates.io. The formula is at 0.1.0-rc.4, with the
  checksums of its files; the tap it is meant for, `cleissonbarbosa/homebrew-tap`, does not
  exist yet.
- A statement whose `RETURNING` could not be read or computed told its error after its rows
  were written, and they stayed: `INSERT INTO t VALUES (10, 'j', 100) RETURNING id, nope` gave
  `Column 'nope' not found` and left the row in `t`. So did an `UPDATE`, a `DELETE` and an
  `INSERT ... ON CONFLICT`, for a column that is not there and for a value that cannot be
  computed, such as `RETURNING n + 1` where it does not fit an INTEGER, outside a transaction
  and inside one. The statement now fails with nothing changed. An `UPDATE ... FROM` with such
  a `RETURNING` also left open a transaction that no one began; in a transaction, one that
  failed at a row, with a `RETURNING` or without, kept its changes to the rows before it; and
  with no row to change it did not read what `RETURNING` names, and gave a result with no
  columns.
- `Connection::check_integrity` and `Connection::check_physical_integrity` failed inside a
  transaction that had made or dropped a table or an index, or had added the rows that make
  the root of a tree move, with
  `page accounting mismatch: accounted for 3 pages out of 4`, until its `COMMIT` or
  `ROLLBACK`. They counted the pages from the catalog written in the file, which a transaction
  writes only when it commits; inside one they now count them from the catalog the transaction
  has. `ferrous_storage::verify_physical_integrity_of` is that check, of the objects it is
  given.
- `Database::from_bytes` panicked with `capacity overflow` on a file whose checksums are right
  and whose catalog says that a trigger has more columns than can be held in memory: room was
  made for as many as the file said before any was read. The entries of tables, indexes and
  views were read the same way, for their columns, constraints, keys and statements. A count
  larger than the bytes left of its catalog entry, where each thing counted takes a byte or
  more, is now refused as a corrupt database, and so is a default value longer than what is
  left of its entry.
- Reading a whole vector index, as `VACUUM` does, panicked with `Hash table capacity overflow`
  when the header of the index in the file said it had more nodes than can be held in memory:
  room was made for as many as the header said before a node was read. Room is now made for
  65,536 at most, and for the others as they are read. The count of dimensions of a node is
  no longer multiplied before it is compared with the bytes the node has: where a `usize` is
  of 32 bits, as in WebAssembly, the product could pass its end.
- A `SELECT` with an aggregate, no `GROUP BY` and a `LIMIT` read only as many rows as the
  `LIMIT` said: `SELECT COUNT(a) FROM t LIMIT 2` gave 2 for a table of five rows. The `LIMIT`
  is of the one row that the aggregate makes.
- An index on one `DESC` column (`CREATE INDEX i ON t (a DESC)`) was searched as if its entries
  were kept from the last to the first, which they are not. `WHERE a = 7`, `WHERE a <= 7` and
  `COUNT(*)` of them found no rows through it, and `ORDER BY a LIMIT n` gave the rows of the
  other end.
- A `UNIQUE` or `PRIMARY KEY` of several columns keeps no entry for a row with a NULL in one of
  them, and what was searched through its index missed those rows: with `UNIQUE (c, a)`,
  `WHERE c = 'x'` left out the rows whose `a` is NULL, in a `JOIN` on `c` too. It is now read
  in the place of the rows only where the columns that the search does not give can have no
  NULL. Which index was taken, and so the answer, could change from one run to the next.
- Multi-process `Database::open` safety: `Wal` now holds a shared OS lock while open and `Pager` serializes `open`, `checkpoint`, `copy_to`, and `apply_wal_frames` with `db_file` exclusive locks, preventing a closing second process from truncating WAL frames under an active reader or wiping concurrent commits, and allowing read-only processes to pick up WAL files created after open.
  Not on Windows, whose locks also stop reads and writes: there a shared lock on the WAL
  made every write to a database in a file fail with
  `The process cannot access the file because another process has locked a portion of the file. (os error 33)`.
  The WAL takes no lock where `VfsFile::locks_are_mandatory` says so, which `OsFile` does on
  Windows, so a checkpoint there does not see the readers of other processes.
  `MemoryVfs::with_mandatory_locks` follows Windows' rules on any system, for tests.
- Bound text parameters in advanced SQL queries (`WITH`, `UNION`, subqueries, window functions, and prepared `Statement`s) are normalized to standard single-quoted SQL literals instead of unescaped triple quotes, preventing parameter values from being misread or parsed as SQL.
- Window frames (`ROWS BETWEEN ...` and `RANGE BETWEEN ...`) in `advanced_sql.rs` are now evaluated for `SUM`, `COUNT`, `AVG`, `MIN`, `MAX`, `FIRST_VALUE`, and `LAST_VALUE`, and unsupported frame clauses (`GROUPS`, numeric `RANGE` offsets, named windows) are explicitly refused.
- Schema-qualified names such as `other.x` and `main.t` were taken as single names. FerrousDB
  now refuses them with an error such as
  `A schema before the name of a table, as in other.x, is not supported`. It also refuses a
  schema before a qualified column, as in `other.x.a`. A dot inside quotes is part of the name.
  To use a table previously created as `other.x`, write `"other.x"`.
- Loading rows took a time that grew with the square of the rows. Each new row of a table
  with a `PRIMARY KEY` or a `UNIQUE` was compared with every row of the table, and its foreign
  keys with every row of the table they point to. Loading 100,000 orders in one transaction
  took 449 s, and takes 2.7 s, or 1.85 s with prepared statements. Opening the file takes
  longer, 35 ms instead of 27 ms, as the indexes of the keys are made again.
- An `UPDATE` that set two columns to values they cannot have told one of the two errors, a
  different one from run to run. It tells that of the first of them in the table.
- A change to a table that foreign keys point to copied all of its keys, even if none of them
  changed. 10,000 updates by key on 10,000 rows of a table that points to itself took 16.9 s, and
  take 1.6 s.
- A statement took 0.3 ms more for each time it named a column by a word that is also a keyword,
  such as `id`, `name`, `date` or `status`, in an expression or in the columns of a `JOIN`. Whether
  such a word needs quotes was found out each time, and now is once. Joining three tables for one
  order, all of them by index, took 0.38 ms, and takes 0.06 ms.
- A `CREATE TRIGGER` is refused whole, as `Unsupported SQL command: CREATE TRIGGER`. The shell and
  the GUI ended it at the first `;` of its body: the statements after that were run by
  themselves, and its `END` was read as a `COMMIT`. In the GUI, that `END` also made `Tudo ou
  nada` keep what came before an error.
- Two sessions on one file no longer undo each other's changes.
- `UPDATE` and `DELETE` refuse the clauses they used to ignore, such as `LIMIT`,
  `USING`, `FROM` and `RETURNING`, and an `UPDATE` or `DELETE` typed in the REPL
  without a `;` waits for the rest of its condition. Both could change or delete
  more rows than were asked for.
- `LIMIT` and `OFFSET` count rows, `ORDER BY` sorts integers by value, a `SELECT`
  returns only the columns it names, and the hidden limit of 1000 rows is gone.
- A file of zeros is no longer read as an empty database and overwritten.
- A save that fails leaves the file as it was, also when the directory cannot be
  read.
- The permissions of the database file are kept when it is saved.
- A copy of the database made inside a transaction can end its own transaction.
- An unfinished line no longer joins the statement that follows it, and carriage
  returns inside quoted text are kept.
- Text left over after a statement is refused (`Unexpected ... after the
  statement`), not ignored.
- Conditions keep their exact meaning, and SQL that is too deep to parse (more
  than 25,000 operators and keywords, or more than 50 open brackets) is an error
  rather than a crash.
- When a database is opened, each index is rebuilt from its table, so an index
  of one table no longer feeds the index of another table with the same name.
- Columns are read and written together with their constraints.
- A type with something after its length is refused (`Unsupported column type
  'VARCHAR(10)[]'`), in a column and in a `CAST`. The array `VARCHAR(10)[]` was
  stored as `TEXT`, and `INT(11) UNSIGNED` as an `INTEGER` that took negative
  numbers.
- GUI: what the engine does not support in a column, a constraint or an index is
  told in Portuguese alone, as in `O motor não aceita um índice de mais de uma
  coluna.`, and a text of the statement with ` in ` in it is shown as it was written.
- Locked dependencies with security advisories were updated.
