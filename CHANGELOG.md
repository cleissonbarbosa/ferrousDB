# Changelog

All notable changes to FerrousDB are documented in this file.

## Unreleased

### Breaking changes

- `FerrousDB`, the engine in memory, which the desktop app uses, enforces `CREATE UNIQUE INDEX`
  as `Database` does. It accepted any row, and made the index where values already repeated.
  Now `INSERT`, `UPDATE`, `edit_rows`, `ALTER TABLE` and `CREATE UNIQUE INDEX` itself fail with
  `UNIQUE constraint failed: <index>` where two rows would have the same in it. See `Fixed`
  for files that it wrote.
- `Fault` has a new variant, `RepeatedInIndex(name)`: rows have in a unique index what a row
  before them has. A `match` on `Fault` without `_` must handle it.
- New database files have shorter cells in the leaves of their trees, and say so in the header
  (bit 1 of its flags). Versions before this one refuse them with `unsupported header flags
  0x0002`. Files that they wrote are read and written as they were, and can still be opened
  with them, until a `VACUUM` with this version writes them again in the new form.
- `IndexSchema` has a new public field, `unique: bool`: code that builds one with a struct
  literal must set it.
- `.indexes` shows what kind an index is: `name UNIQUE on table (column)` and `name on table
  USING HASH (column)`. The others are shown as before. With `--json` the texts are the same.
- A merge has two new kinds of conflict. `unique_index_conflict`: the merged rows would repeat
  a value in an index that the branch made unique. Neither `fail` nor `theirs` changes anything
  then, so a merge with `theirs` can now say `applied: false`; `ours` leaves the index out.
  `index_add_conflict`: both branches made an index of the same name, and not the same one.
  The one of the active branch was kept without a word. See `Merging a branch` in `docs/sql.md`.
- A merge tells, and merges, what it left out without a word (see `Fixed`), so a merge that was
  made can now be refused, and one can change more than it did:
  - Indexes, views and triggers that the branch dropped or changed are dropped or changed. If
    the active branch changed them too, it is an `index_drop_conflict`, `index_modify_conflict`,
    or the same with `view_` and `trigger_`, which also have `_add_conflict`. Full-text and
    vector indexes are merged as the others, and `.diff` shows them.
  - `schema_drop_conflict` is also told when the active branch dropped a table in which the other
    changed something, and when the table dropped had changes only of its rows.
  - `unique_conflict`: rows of the two branches would have the same in a primary key, a `UNIQUE`
    or a unique index. The merge failed with an error.
  - `schema_change_refused`: a change of the branch cannot be made on the active one, such as an
    index on a column that it does not have. The merge failed with an error.
  - `theirs` changes nothing with a `schema_modify_conflict` or a `schema_alter_unsupported`.
    It said `applied: true`, and left the rows of the table out.
- `Connection::branch_list` gives as the `parent` of a branch the one that its parent was made
  from, once the parent is deleted. A merge of two branches of which no snapshot in common is
  left, because a branch was deleted by an earlier version, is refused with an error.
- Rows are paired in a merge by their primary key, where there is one, and not by their row ids,
  and the report tells the row ids that they have in the active branch.
- A trigger that both branches have does not fire for the rows that a merge brings: what it did
  on the other branch comes with them.
- The Rust parser's `SQLCommand::CreateView::query` field is now a `SourceQuery`.
  Match `SourceQuery::Select` for a plain `SELECT` or `SourceQuery::Extended` for SQL
  handled by the advanced query engine. ([#10])
- `AuditEntry` has a new public field, `transaction: Option<u64>`: code that builds one with a
  struct literal must set it (`None` outside a transaction). It is left out of the JSON of the
  audit log when `None`, and logs written before it read back with `None`.
- `PRAGMA audit_log` has one more column, `transaction`, after the others.
- `ExecutionLimits` has a new public field, `timeout_ms: Option<u64>`: code that builds one with a
  struct literal and without `..ExecutionLimits::default()` must set it (`None` for no limit).
- `FerrousDBError::Interrupted`, `StorageError::Interrupted` and `ErrorCode::Interrupt`
  (`FERROUS_ERR_INTERRUPT`, `11`) are new variants: a statement was told to stop while it ran. A
  `match` on one of these types without `_` must handle it.
- `ferrous_wasm.wasm` imports a function, `ferrous.now_ms`, which gives the time in milliseconds.
  Code that instantiates it without the runtime of `@ferrousdb/wasm` must pass it, as in
  `WebAssembly.instantiate(bytes, wasmImports)`.
- `McpServer::serve_stdio` takes a reader that is `Send + 'static`, by value, and no longer a
  borrowed one: it reads on a thread of its own, to hear of a cancellation while a call runs.
- In a query of `FTS_MATCH`, `FTS_SCORE` or `fts_search`, `"` begins and ends a phrase (see
  `Fixed`), and `-word*` leaves out every word that starts so, and not only `word`.
- `FerrousDBError` has a new variant, `WrongKey { path }`: the key given does not open an
  encrypted file (it is not the key it was written with, or the file was changed). A `match` on
  `FerrousDBError` without `_` must handle it. `Database::open_encrypted` with a wrong key gives
  it in the place of an `IoError`; its `ErrorCode` is still `Io`.
- `PhysicalPlan::PagedHashJoin` and `PhysicalPlan::PagedIndexNestedLoopJoin` are gone. A join of
  any number of tables is `PhysicalPlan::PagedJoin { plan }`. `PhysicalPlan::IndexOnlyRangeCount`
  has `ranges`, a list, in the place of `range`.
- `-(-9223372036854775808)` fails with `-(-9223372036854775808) does not fit an INTEGER`, as the
  other operators do, in the place of `... has no value`.

### Added

- **A limit on how long a statement may run.** `--timeout MS` in the shell, in the MCP server and
  in the PostgreSQL server, `ExecutionLimits::timeout_ms`, `ferrous_conn_set_timeout_ms` in C,
  `timeout_ms` in Python and `timeoutMs` in JavaScript. The engine stops a statement that takes
  longer, which then fails with `FERROUS_ERR_LIMIT` and changes nothing. There is none unless one
  is given. It does not limit memory, and `FerrousDB`, the engine in memory, does not have it.
- **A statement that is running can be stopped**: with Ctrl-C in the shell, which ended it
  before; `Connection::interrupt_handle` and `AsyncConnection::interrupt_handle`, for another
  thread; `ferrous_interrupt` in C; `interrupt()` of a connection in Python;
  `notifications/cancelled` of MCP; and the cancel request of the PostgreSQL protocol, which is
  Ctrl-C in `psql`. It fails with `FERROUS_ERR_INTERRUPT` and changes nothing. See `Time limit
  and interruption` in `docs/sql.md`.
- The PostgreSQL server reads `SET`, `SHOW` and `RESET` of `statement_timeout`. A client cannot
  ask for more time than the `--timeout` of the server.
- `UPDATE` and `DELETE` accept subqueries in their `WHERE`, as in `DELETE FROM n WHERE alert_id IN
  (SELECT id FROM a WHERE kind = 'old')`: after `IN`, in `EXISTS`, and as one value, also when
  they read the row that is changed. So do the filter of a table in the desktop app and the
  conditions given to `FerrousDB::update`, `delete_from` and `get_page_where`. The rows are
  chosen before any is changed. In `SET` and in triggers a subquery is still refused. ([#17])
- `Connection::branch_connection` opens an inactive branch independently while the live database
  stays on its current branch. It supports encrypted and read-only connections. ([#12])
- `AsyncDatabase::connect` and `connect_with_limits` give an `AsyncConnection`: one connection,
  on a thread of its own, whose futures are `Send`. It keeps a transaction across statements
  (`begin`, `commit`, `rollback`, `transaction`), its `ExecutionLimits` (`set_limits`), and runs
  statements with parameters (`execute_with`, `query_with`) or any method of `Connection`
  (`run`). A transaction left open is rolled back when it is dropped. ([#8])
- `AsyncDatabase::execute_with` and `query_with`, for one statement with parameters. ([#8])
- `.history` shows ` tx=#N` for a step that ran in a transaction.
- `IndexSchema::unique`, and `unique` in what the MCP tool `schema` says of an index, tell
  whether it is a unique one.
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
- Aggregates in a `SELECT` without `FROM`, as in SQLite: `SELECT MAX(4)`, `SELECT COUNT(*)`, and
  in views, subqueries, `WITH`, compound queries and `INSERT ... SELECT`.
- Tables with commas between them in `FROM`, as in `SELECT o.id, c.name FROM orders o, customers c
  WHERE c.id = o.customer`, in every `SELECT` and in `UPDATE ... FROM`. A comma is a `CROSS JOIN`,
  read from left to right with the `JOIN`s as in SQLite. Brackets around tables are accepted
  where they change nothing. Of the 5.9 million records of sqllogictest, FerrousDB gives the
  answer of SQLite for 99.7%, where it gave it for 88.6%.

### Changed

- A `SELECT` that reads no table, such as `SELECT 1` or `SELECT MAX(4)`, is read and run in about
  a fifteenth of the time, and less than in SQLite. So is the text of most expressions wherever
  the engine reads them.
- `CREATE TABLE ... AS SELECT` takes a third to a tenth of the time.
- **Joins of any number of tables are read from the pages, in the order that costs the least.**
  Only joins of two tables by one column of each were; the others copied their tables whole into
  memory, and a `CROSS JOIN` with its condition in the `WHERE` tried every pair of rows. With
  20,000 orders and 60,000 items, a `GROUP BY` over five tables went from 55 s to 9 ms (SQLite:
  27), and finding an order and its customer from 7.8 ms to 0.7 µs (SQLite: 3.6). The rows still
  come in the order of the `FROM` as it is written. `EXPLAIN QUERY PLAN` tells the order that the
  tables are read in.
- A `SELECT` or an `INSERT` of one row that a connection is given again is read once, also with
  other values in its `WHERE` or its row, and it keeps up to 32. A `SELECT` that is run again,
  prepared or as text, is not planned again either, whatever the values of its parameters are.
  The text `SELECT ... WHERE id = 777` takes a third of the time of SQLite, where it took 1.5
  times as long.
- `WHERE id >= 777 ORDER BY id LIMIT 10` reads 10 rows, and not all those from 777 on. So does
  any `WHERE` with an `ORDER BY` of an indexed column and a `LIMIT` where that costs less.
- A `WITH` or a subquery in `FROM` that only picks rows and columns of tables is run as a part of
  the `SELECT` that reads it, so it uses the indexes of its tables. What another makes is joined
  with the tables of the database by their indexes, where those were copied whole: a `WITH
  RECURSIVE` that goes down a tree of 20,000 rows by its keys takes a sixtieth of the time.
- A connection keeps the last 16 queries with `WITH`, `UNION`, a subquery or a window function
  that it was given, and does not read the same text again.
- `ORDER BY` of a column without an index and a `LIMIT` reads only the rows that may be among the
  first. Over 20,000 rows and a column of text, it takes half the time of SQLite, where it took
  four times as long.
- `RIGHT JOIN` is read from the pages, by the indexes of its tables, as a `LEFT JOIN` is.
- A `GROUP BY` of a table of 256 rows or more reads an index in the place of the table, if the
  index has all that is asked.
- `IN`, `NOT IN`, `EXISTS` and `NOT EXISTS` with a subquery, over whole tables, take from half to
  twice the time of SQLite, where `IN` took hundreds of times as long. With 20,000 rows and
  10,000 values, a `SELECT` with `IN (SELECT ...)` went from 1.8 s to 2.2 ms (SQLite: 2.9), and a
  `DELETE` with `NOT IN` from 1.8 s to 5.6 ms (SQLite: 7.2).
  - `IN` and `NOT IN`, also with a list of more than 4 values written in the statement, look each
    row up in the values instead of comparing it with each of them. What a subquery gives is no
    longer written as SQL and read back.
  - `EXISTS` and `NOT EXISTS` that compare one column with one of the row around are a lookup of
    the same kind, of any type. Where the rest of the `WHERE` leaves few rows, only what those
    have is looked for, in an index if there is one.
  - A value looked for by its key, `(SELECT k FROM b WHERE b.id = a.b_id)`, is found once for all
    the rows, and texts are compared as integers were.
  - `FerrousDB`, the engine in memory, no longer copies the whole database for a query with a
    subquery, a `WITH` or a `UNION`.
- A `DELETE` of many rows changes each page of the table and of its indexes once: from 12.6 to
  4.1 ms for 10,000 of 20,000 rows with two indexes. An `UPDATE` or a `DELETE` that reads the
  whole table keeps only the rows that it changes.
- A `WHERE` that compares a column with a text tests the rows without copying the text of each.
- A prepared `INSERT` of one row, run in a transaction, looks its keys up and writes the row
  where it found that it goes, in one pass over each tree. With the shorter cells and what
  follows, loading 100,000 orders with an index and a foreign key went from 2.1× SQLite's time
  to 0.5×.
- In the shorter cells the number of a row takes 2 to 4 bytes rather than 16 with its lengths,
  and an entry of an ascending index of one integer takes 9 bytes when both the value and the
  row are from 0 to 2³² − 1. A row whose number follows from the first of its page is found
  without a search. Reading the rows of an indexed value takes less time than in SQLite at
  every size of the benchmark, in WAL mode too.
- A statement that only changes rows in place does not write the page of the catalog again.
- A commit that adds more pages than the log keeps before a checkpoint writes the new pages to
  the database file, once, and only the pages that were there to the log. It is not done while
  another process has the database open or a snapshot is being read. A program that sends the
  log to replicas with `export_wal_frames_since` has every page in it with
  `OpenOptions::wal_autocheckpoint` at 0.
- The log is made longer than it has to be, from the second commit, so that the next ones are
  written where the file already has space and only their data is synced. On ext4 a commit
  waits for half the time. A log that is full starts over in the same file, if it has up to
  16 MiB, rather than being cut and made longer again. On Linux only; the space left is taken
  off when the last program that has the database open closes it.
- A row added, changed or deleted by itself takes a quarter to a third of the time with
  `SyncMode::Normal`, and less than in SQLite with `synchronous = NORMAL`. The pages that were
  read stay in memory when the log starts over, a commit writes no page that it did not
  change, and what the catalog says of a table is read once rather than by each statement. A
  prepared `UPDATE` or `DELETE` is not read again for each run either.
- `WHERE id = 7`, on a column that is a key, looks first at the row number 7, which is the one
  when the keys were given in order from 1.
- On Linux, reading a database does not write down when its files were last read.
- Creating a database file does not wait for the disk: the first commit does.
- Release builds are optimized across crates (`lto = "fat"`, `codegen-units = 1`), and take
  longer to make.

### Fixed

- `ORDER BY ... LIMIT` now keeps tied rows in insertion order before applying `OFFSET` and
  `LIMIT`. Reading an index backwards reversed ties, and a composite index could break
  them by columns absent from the `ORDER BY`.
- Nested subqueries in `FROM` now keep their rows separate from each other and from tables
  with names such as `__ferrous_part_0`. With `ORDER BY alias LIMIT n`, a result alias takes
  precedence over a column of the same name even after a subquery or a CTE is inlined.
- A correlated `EXISTS` or `NOT EXISTS` now checks its select list and `ORDER BY` before
  taking a shortcut. An unknown column there could let an `INSERT ... SELECT` write rows.
- The statement timeout includes the wait for an audit restore point. Prepared and cached
  inserts in a transaction can be interrupted and rolled back. A query checks its deadline
  again before returning rows, even when a single expression took all the time.
- Full-text search counts a word or phrase and its prefix separately for BM25. Searching for
  `red red*` could lose matches in an older index until it was rebuilt.
- The website demo supplies the clock required by the WebAssembly module at startup.
- **A `COMMIT` that could not write the catalog left the transaction open with half of it
  written, and a second `COMMIT` took that half for all.** So did `RELEASE` of the savepoint
  that began the transaction. A single statement whose change could not be written, such as
  `ANALYZE`, left open a transaction that nobody began: it held the lock on writing, and what
  came after it was never written. Now the transaction ends and nothing of it is left, as when
  its pages cannot be written, also when a statement panics.
- `CREATE TABLE ... AS SELECT` made every column `TEXT` when the query gave no row, or only
  `NULL`s in a column, so the table refused the values it was made for. A column has the type
  that the query tells. See `A table made of a query` in `docs/sql.md`.
- `CREATE TEMP TABLE IF NOT EXISTS t`, where `t` was a permanent table, dropped it when the
  connection closed.
- A `WITH RECURSIVE` with `UNION` kept the rows that its first part gave twice: `VALUES (1), (1)
  UNION SELECT ...` began with 1 and 1, and SQLite's with 1.
- `RIGHT JOIN` and `FULL JOIN` gave columns of the same name as `cities__name`, and `SELECT p.*`
  failed with `Table 'p' not found`. They are named as in the other joins: `cities.name`.
- **`SELECT COUNT(*)` could count rows with a `NULL` that the `WHERE` leaves out.** With an index
  on `(a, b)` or `(a, b DESC)`, `WHERE a = 1 AND b < 5` counted the rows where `b` is `NULL` too.
- **`FTS_MATCH` left the quotes of a phrase out without a word.** `"big red"` also found `red,
  big dogs`. It now finds the words one right after the other, with a full-text index and without
  one, and so do `FTS_SCORE` and `fts_search`. A phrase can end in `*` and be left out with `-`.
- An `UPDATE ... FROM` failed with `Type mismatch for column` when the table to change had no
  rows, or had only `NULL` in a column that was compared. So did a query that compared or computed
  with a column of a subquery in `FROM` or of a `WITH` that had no value in it, and a `WITH
  RECURSIVE` that came to a row with a `NULL`, as the one that goes up a tree does at its root.
- `--mcp-config` left `--require-where`, `--no-drop`, `--max-rows` and the other limits out of
  the snippets that it prints, so the server that they start had none of them.
- `CURRENT_TIMESTAMP` and the other functions of the time gave 1970 in WebAssembly.
- **An aggregate beside a subquery that reads the row around it could be wrong.** `SELECT COUNT(*)
  FROM t WHERE EXISTS (SELECT 1 FROM o WHERE o.name = t.name)` gave a row for each row of `t`,
  with 0 or 1, and none at all where `t` was empty. That was so when what is compared was not an
  integer, or was compared with anything but `=`, and with a value that is no aggregate, as
  `x < (SELECT ...)`. Now it is of all the rows, as in SQLite. What cannot be computed so, such as
  `SUM((SELECT COUNT(*) FROM o WHERE o.x > t.x))`, is refused, with how to write it. `ORDER BY`
  takes any column of the table there, where it took only those of the result.
- **The text of a parameter could be read as SQL.** In a query with `WITH`, `UNION`, a subquery
  or a query in `FROM`, also in an `INSERT ... SELECT`, and in any `UPDATE ... FROM`, a text with
  a backslash before a quote ended there, and the rest of it was run as part of the statement:
  with `x\' OR 1=1 --`, `UPDATE t SET a = 1 FROM o WHERE t.name = ?` changed every row. Whoever
  gives such statements texts that come from outside should update. Two quotes together in a
  text, `a''b`, became one in the same places.
- `FETCH`, `FOR UPDATE` and the other clauses that a `SELECT` refuses were left out without a
  word in a subquery of `WHERE`, `HAVING` or the items of a `SELECT`. They are refused there too.
- An `UPDATE ... FROM` with parameters failed with a type mismatch when it was prepared, or
  wrote other bytes in a `BLOB` column.
- `rowid` was 1 in every row of a `SELECT` with a subquery that is run once for each row.
- A `WHERE` of thousands of conditions beside a subquery overflowed the stack, which ended the
  program.
- On Windows, while a transaction was open nobody else could read the database: any page that
  was not in memory failed with `The process cannot access the file because another process has
  locked a portion of the file` (os error 33). Others read what was last committed, as on the
  other systems. Writers lock a file beside the database, `<database>.wal.lock`.
- On Windows, a checkpoint or a `VACUUM` did not see that another program had the database
  open, and could write over pages that it was reading. Now, as on the other systems, the
  checkpoint waits until nobody else has it open, and `VACUUM` is refused as busy. While this
  version has a database open, versions before it can only open it to read.
- `FerrousDB` wrote every unique index to the file as one that is not unique, so a database
  saved by the desktop app, or by a program that uses `FerrousDB`, lost its unique indexes for
  `Database` and the shell too. They are kept now. In a file that was already saved that way
  they are plain indexes, which refuse nothing, and nothing in it tells which were unique:
  `SELECT name, sql FROM sqlite_schema WHERE type = 'index'` shows how they are now, and
  `DROP INDEX` and `CREATE UNIQUE INDEX` make one again, which fails if values already repeat.
- A merge made the `UNIQUE` and the `USING HASH` indexes of the branch as plain ones, so the
  database accepted values that the branch refuses. They arrive as they are on the branch, and
  are made after the rows are merged, so that a branch can end the repeats and then make the
  index unique. In a database that was merged before, the indexes are still plain: `.branch
  merge NAME --preview` names them, if the branch is still there, and `DROP INDEX` and `CREATE
  UNIQUE INDEX` make one again.
- `.diff`, `.preview` and `IndexSchema::to_sql` wrote `UNIQUE` and `USING HASH` indexes as plain
  ones, and `.diff` showed nothing when an index only became unique or stopped being it.
- A merge with `theirs` that put the table of the branch in the place of another of the same
  name left out an index, if the other had one of the same name.
- **A merge could leave out the rows of the branch and say that it was applied.** When both
  branches had added rows to a table, it took that for a change of its definition on both, a
  `schema_modify_conflict`. `fail` refused the merge, and `ours` and `theirs` made it without any
  row of that table. Merging the branch again with this version brings them.
- Rows that each of two branches added were taken for one row, changed on both, when they had
  the same row id. A key that had another row id on each branch made the merge fail with
  `PRIMARY KEY constraint failed`.
- A merge with `theirs` that replaced a table did not put back the rows that were the same in
  the one it dropped.
- Views that read other views of the branch, and tables that reference other tables of it, were
  made in any order, and the merge failed at random with `Table 'v' not found`.
- With a branch active, a merge of `main` deleted what only the branch had, and told no conflict.
  A branch made from another branch, merged into `main`, left out what the other had done. A
  merge now starts from the snapshot of the nearest branch that both come from, and a branch that
  is deleted leaves its snapshot to those that were made from it.
- **A merge could lose rows of branches that were made in the same millisecond**, as a program
  can make them, or with a clock that was set back in between. It took the later of two
  snapshots for the earlier one, so a row added between the two was deleted, or left out, and no
  conflict was told. Branches are now in an order that the clock does not give, kept in
  `<db>.branches/<name>.meta.json`. Those made by earlier versions have only their times, and
  are still in the order of them.
- A merge could lose rows in the same way, whatever the times, after the branch that others were
  made from was deleted and another one took its name. What is not of the new one is now told
  from it by when its snapshot was taken, and not by when the branch was made. Where no snapshot
  in common is left, the merge is refused.
- What a trigger did on the branch was done again by the merge, for each row that it brought.
- A merge into a branch where a column was dropped put the values of the others one column over,
  and a table that the active branch had dropped took the changes of its rows on the other with
  it without a word.
- `sqlite_schema` and the SQL that the desktop app exports wrote a unique index as
  `CREATE INDEX`. They write `CREATE UNIQUE INDEX`.
- **Rows could be lost.** After nearly all of a large range of rows was deleted, deleting one
  more beside it could take a whole page of other rows, or of entries of an index, with it. It
  took a table or an index of at least three levels: tens of thousands of short rows, or a few
  hundred with keys of 1 KB. Every version since 0.1.0-rc.2 has it. `check_integrity` tells
  a file that was damaged: some page is `referenced twice`, or out of the order of its tree.
- With `SyncMode::Normal`, a power loss during a checkpoint could damage the database, and not
  only take its last commits: pages were written over before the log was on the disk. The log is
  synced first. So are, in any mode, the commits that another process left in the log.
- After a checkpoint, a power loss during the next commit could bring back older commits from
  the log, over newer pages of the database file, on a disk that wrote that commit out of order.
  The header of the log is synced before its old frames are written over, as SQLite does: one
  more sync for each checkpoint, not for each commit.
- An encrypted database did not open after a crash in the middle of a checkpoint, if it left
  part of the first page: the key was said to be wrong. The page is read from the log.
- Pages that a crash left after the end of the database file stayed there. The next checkpoint
  cuts them.
- Prepared inserts in a transaction avoid rebuilding rows that already match
  the table. Numeric range counts and limited sorts can skip decoding rows,
  and indexed lookups reuse the table root across matches.
- Checkpoints copy consecutive WAL frames in blocks. Page reads avoid an
  extra copy, and x86-64 CPUs with SSE4.2 compute page checksums in parallel
  without changing the file format.
- SQLite imports now reuse prepared inserts for groups of up to 32 rows in the
  shell, Rust API and `ferrous-compat`. Failed groups are retried one row at a
  time so valid rows are kept and refusals are reported individually.
- **Rows could be left pointing to the wrong row.** When an `UPDATE` of several keys gave one
  the old key of another, as `UPDATE items SET id = id - 3` with the keys 10, 13 and 16,
  `ON UPDATE CASCADE` and `SET NULL` left the rows that pointed to 10 and to 13 as they were,
  which by then are the keys of other rows. Through a second table the statement failed. Every
  version since 0.1.0-rc.2 has it, in `Database`, the shell and all that is made on them, and
  nothing in a file tells which rows were left. `Connection::edit_rows` did the same to the rows
  of a key that it took away and gave to another row.
- `FerrousDB` moved a row twice, to the key of another, when two foreign keys led to it or when
  the same `UPDATE` wrote it and the keys of its own table. An `UPDATE` of a key that points to
  itself, such as `SET id = id - 1`, failed.
- `FerrousDB::edit_rows`, which the desktop app saves with, took away a row that the same edit sent
  to a key given again. With 1 deleted, and its key given to another row or to a new one, a row
  set to point to 1 was deleted with `ON DELETE CASCADE`, and became `NULL` with `SET NULL`. When
  the row that had the key was given another, it followed that one. Now a row stays where the edit
  put it when there is such a key in the end. A row that is deleted after the edit gave it the key
  of another no longer takes with it those that pointed to the other.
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
[#17]: https://github.com/cleissonbarbosa/ferrousDB/issues/17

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
