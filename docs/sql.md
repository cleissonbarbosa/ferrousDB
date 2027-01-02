# SQL reference

This page describes the SQL that FerrousDB runs today, as the `ferrousdb` binary and
`FerrousDB::execute_sql` / `FerrousDB::execute` accept it. Anything that is not
described here is refused with an error such as `Parse error: ...` or
`Unsupported ...`. Nothing is silently ignored: a statement either does what it
says or does not change the database.

The output blocks below are copied from a run of the `ferrousdb` binary. Lines are
the messages it prints; `Error:` lines are errors and the statement changed
nothing.

- [Statements](#statements)
- [Names and quotes](#names-and-quotes)
- [Types and literals](#types-and-literals)
- [Parameters](#parameters)
- [NULL and three-valued logic](#null-and-three-valued-logic)
- [Expressions](#expressions)
- [Conditions (WHERE, CHECK)](#conditions-where-check)
- [SELECT](#select)
- [WITH, VALUES and compound queries](#with-values-and-compound-queries)
- [Subqueries](#subqueries)
- [Window functions](#window-functions)
- [JOIN](#join)
- [Constraints](#constraints)
- [Changing a table](#changing-a-table)
- [Indexes](#indexes)
- [EXPLAIN QUERY PLAN](#explain-query-plan)
- [Triggers](#triggers)
- [Views](#views)
- [Transactions](#transactions)
- [Parser limits](#parser-limits)
- [Error messages](#error-messages)
- [REPL commands and where a statement ends](#repl-commands-and-where-a-statement-ends)
- [Program output, limits, preview, restore points and branches](#program-output-limits-preview-restore-points-and-branches)
- [Hybrid full-text and vector search (Reciprocal Rank Fusion)](#hybrid-full-text-and-vector-search-reciprocal-rank-fusion)

## Statements

| Statement | Form accepted |
|-----------|---------------|
| Create a table | `CREATE [TEMP \| TEMPORARY] TABLE [IF NOT EXISTS] name (column definition, ... [, table constraint, ...]) [STRICT]`, `CREATE [TEMP \| TEMPORARY] TABLE [IF NOT EXISTS] name AS SELECT ...` |
| Drop a table | `DROP TABLE [IF EXISTS] name` (`RESTRICT` is accepted; `CASCADE` is not) |
| Change a table | `ALTER TABLE name change, ...` (see [Changing a table](#changing-a-table)) |
| Create an index | `CREATE [UNIQUE] INDEX [IF NOT EXISTS] [name] ON table [USING BTREE \| HASH] (key [ASC \| DESC], ...) [WHERE condition]` |
| Full-text / vector index | `CREATE FULLTEXT INDEX [IF NOT EXISTS] name ON table (column)`, `CREATE VECTOR INDEX [IF NOT EXISTS] name ON table (column) [USING cosine \| l2]` |
| Drop an index | `DROP INDEX [IF EXISTS] name` |
| Create a view | `CREATE VIEW [IF NOT EXISTS] name [(column, ...)] AS SELECT ...` (see [Views](#views)) |
| Drop a view | `DROP VIEW [IF EXISTS] name` |
| Create a trigger | `CREATE TRIGGER [IF NOT EXISTS] name AFTER event ON table [FOR EACH ROW] [WHEN condition] BEGIN statement; ... END` (see [Triggers](#triggers)) |
| Drop a trigger | `DROP TRIGGER [IF EXISTS] name` |
| Insert | `INSERT [OR IGNORE \| OR REPLACE] INTO table [(column, ...)] VALUES (...) [ON CONFLICT (...) DO NOTHING \| DO UPDATE SET ...] [RETURNING ...]`, `REPLACE INTO ...`, `INSERT INTO table DEFAULT VALUES [RETURNING ...]`, `[WITH ...] INSERT INTO table [(column, ...)] SELECT ... [RETURNING ...]` |
| Select | `[WITH [RECURSIVE] ...] SELECT [DISTINCT] item, ... [FROM table-or-view [[AS] alias] [, ...] [JOIN ...]] [WHERE ...] [GROUP BY ...] [HAVING ...] [ORDER BY ...] [LIMIT n] [OFFSET n]` (plus `UNION` / `INTERSECT` / `EXCEPT` and `VALUES`) |
| Update | `UPDATE table SET column = expression, ... [FROM ...] [WHERE ...] [RETURNING ...]` |
| Delete | `DELETE FROM table [WHERE ...] [RETURNING ...]` (`DELETE table WHERE ...` is also read) |
| Explain | `EXPLAIN QUERY PLAN SELECT ...` (see [EXPLAIN QUERY PLAN](#explain-query-plan)) |
| Maintenance & introspection | `ANALYZE [table]`, `VACUUM`, `SELECT * FROM sqlite_schema` (`sqlite_master`), `PRAGMA foreign_keys [= ON]`, `PRAGMA table_info(table)`, `PRAGMA index_list(table)`, `PRAGMA user_version [= n]`, `PRAGMA journal_mode`, `PRAGMA integrity_check`, `PRAGMA foreign_key_check`, `PRAGMA audit_log` |
| Transaction | `BEGIN [CONCURRENT \| WORK \| TRANSACTION]`, `START TRANSACTION`, `COMMIT [WORK]`, `END` (same as `COMMIT`), `ROLLBACK [WORK \| TRANSACTION]`, `SAVEPOINT name`, `ROLLBACK [TRANSACTION] TO [SAVEPOINT] name`, `RELEASE [SAVEPOINT] name` |

`STRICT` is what always happens here: no column takes values of another type.
`PRAGMA foreign_keys = ON` is accepted for the same reason, and `PRAGMA foreign_keys`
gives 1.

Keywords are not case sensitive. Names are (see below). A statement may end with
`;`; several statements may share a line when each ends with `;`. SQL comments
(`-- ...` and `/* ... */`) are allowed.

Refused, with the message in brackets:

- `ALTER INDEX`, `ALTER VIEW`, `TRUNCATE`, `SET`, `DESCRIBE` (`Unsupported SQL command`).
- `EXPLAIN` without `QUERY PLAN` (`EXPLAIN is supported only as EXPLAIN QUERY PLAN, of a
  SELECT`), and `EXPLAIN QUERY PLAN` of anything but a `SELECT` (`EXPLAIN QUERY PLAN is
  supported only of a SELECT`).
- Unsupported `PRAGMA` names, and `PRAGMA foreign_keys = OFF`
  (`PRAGMA foreign_keys = OFF, as foreign keys are always enforced, is not supported`).
- `CREATE VIEW` with `OR REPLACE`, `MATERIALIZED`, `TEMPORARY` or `WITH CHECK OPTION`.
- `CREATE TABLE ... LIKE`, `CREATE OR REPLACE TABLE`, and `WITHOUT ROWID`.
- `DROP TABLE a, b` (`DROP with several names is not supported`) and `DROP ... CASCADE`.
- `USING GIST` and other unsupported index methods, and `NULLS FIRST` or `LAST` in an index.
- `COMMIT AND CHAIN`, `ROLLBACK AND CHAIN`.
- Schema-qualified names (`A schema before the name of a table, as in other.x, is not
  supported`). See [Names and quotes](#names-and-quotes).

A `CREATE TABLE` without columns (`CREATE TABLE e;`, `CREATE TABLE d ();`) fails
with `Parse error: Table e needs at least one column`.

## Names and quotes

- Table and column names are case sensitive: after `CREATE TABLE Parent`,
  `SELECT * FROM parent` fails with `Table 'parent' not found`.
- A name can be written with double quotes or backticks. Quote a name that is not
  a plain word, such as one with a space. The quotes are not part of the name.

```sql
CREATE TABLE "my table" ("select" INT, "a b" TEXT);
INSERT INTO "my table" VALUES (1, 'x');
SELECT "select", "a b" FROM "my table";
```

```text
Table 'my table' created successfully
Data inserted into table 'my table' successfully
select | a b
-------+----
     1 | x
(1 row)
```

- Double quotes always mark a name, and single quotes a text. In a `WHERE`, a `CHECK`, a
  `SET` or a `SELECT`, `"name"` is a column: `CHECK (s <> "bad")` fails at `CREATE TABLE` with
  `Column 'bad' not found`. In `VALUES` there is no column to name, so `VALUES ("x")` fails with
  `Unsupported value "x": it is the name of a column, and text goes in single quotes`.
- A single quote inside a text is written twice: `'it''s'`.

`WHERE city = "Rio"` looks for a column called `Rio`:

```sql
SELECT id FROM sales WHERE city = "Rio";
SELECT id FROM sales WHERE city = 'Rio';
```

```text
Error: Column 'Rio' not found
id
--
 1
 2
(2 rows)
```

FerrousDB has one database and refuses schema-qualified names such as `other.x` and `main.t`.
SQLite uses such names to refer to a table in a named database. The error identifies the kind
of name, as in `A schema before the name of an index, as in main.i, is not supported`.
FerrousDB also refuses a schema before a qualified column, as in `other.x.a`.
A dot inside quotes is part of the name, so `"other.x"` names one table.

```sql
CREATE TABLE other.x (a INTEGER);
CREATE TABLE "other.x" (a INTEGER);
INSERT INTO "other.x" VALUES (1);
SELECT other.x.a FROM "other.x";
SELECT "other.x".a FROM "other.x";
```

```text
Error: Parse error: A schema before the name of a table, as in other.x, is not supported
Table 'other.x' created successfully
Data inserted into table 'other.x' successfully
Error: Parse error: A schema before the name of a table, as in other.x.a, is not supported
a
-
1
(1 row)
```

`key`, `fulltext` and `spatial` are names of columns without quotes, as in SQLite. Followed by
a name and a list in parentheses, they are a MySQL index inside `CREATE TABLE`, which is refused:
an index is made with `CREATE INDEX`.

```sql
CREATE TABLE setting (key TEXT PRIMARY KEY, fulltext TEXT, spatial INT);
INSERT INTO setting VALUES ('theme', 'dark mode', 1);
SELECT key, fulltext, spatial FROM setting;
CREATE TABLE m (a INT, KEY idx (a));
```

```text
Table 'setting' created successfully
Data inserted into table 'setting' successfully
key   | fulltext  | spatial
------+-----------+--------
theme | dark mode |       1
(1 row)
Error: Parse error: KEY idx (a) is not supported
```

## Types and literals

| Declared type | Stored as | Notes |
|---------------|-----------|-------|
| `INTEGER`, `INT`, `BIGINT`, `SMALLINT` | `INTEGER` | 64-bit signed integer, from -9223372036854775808 to 9223372036854775807 |
| `TEXT`, `VARCHAR`, `CHAR`, `STRING` | `TEXT` | Any length. `VARCHAR(2)` accepts a 21-character text |
| `BOOLEAN`, `BOOL` | `BOOLEAN` | `true` or `false` |
| `REAL`, `FLOAT`, `DOUBLE`, `DOUBLE PRECISION` | `REAL` | 64-bit floating point. Never infinite, never "not a number", and with a single zero |
| `BLOB` | `BLOB` | Any bytes, any length |

- The declared type name is case insensitive. A length in brackets is read and
  dropped: `.schema` shows `TEXT` for `VARCHAR(10)`.
- Any other type is refused: `CREATE TABLE f (a DATE)` fails with
  `Unsupported column type 'DATE'`. `NUMBER` and `DECIMAL(10,2)` are refused the same way:
  they promise digits that a floating point number does not keep.
- Only the length is dropped. A type with something after it is another type, and is
  refused: the array `VARCHAR(10)[]` fails with `Unsupported column type 'VARCHAR(10)[]'`,
  and so do `TEXT[]` and `INT(11) UNSIGNED`. The same holds for the type of a `CAST`.
- `NULL` is allowed in any column that has no `NOT NULL` and no `PRIMARY KEY`.
- Literals are whole numbers (`10`), numbers with a point or an exponent (`2.5`,
  `.5`, `1e3`), both with an optional minus sign, `'text'`, bytes (`x'0AFF'`, two digits
  each), `true`, `false` and `NULL`. `x'0'`, a whole number that does not fit 64 bits and a
  number such as `1e999` are refused with `Unsupported value ...`.
- A value is checked against its column when it is written. Inserts and updates do
  not convert: a text `'5'` is not stored in an `INTEGER` column, and `'true'` is
  not stored in a `BOOLEAN` column. The exception is a whole number in a `REAL`
  column, which is stored if the column can hold exactly that number.
- A `REAL` is shown with the fewest digits that are read back as the same number, and
  always with a point or an exponent: `10` is shown as `10.0`.

```sql
CREATE TABLE v (a VARCHAR(2), n INT, b BOOLEAN NOT NULL);
INSERT INTO v VALUES ('it''s longer than two', 1, true);
INSERT INTO v VALUES ('x', '5', true);
INSERT INTO v VALUES ('x', 1, 'true');
INSERT INTO v VALUES ("dq", 1, false);
INSERT INTO v VALUES ('dq', 1, false);
SELECT * FROM v;
```

```text
Table 'v' created successfully
Data inserted into table 'v' successfully
Error: Type mismatch for column 'n'
Error: Type mismatch for column 'b'
Error: Parse error: Unsupported value "dq": it is the name of a column, and text goes in single quotes
Data inserted into table 'v' successfully
a                    | n | b
---------------------+---+------
it's longer than two | 1 | true
dq                   | 1 | false
(2 rows)
```

```sql
CREATE TABLE p (name TEXT, price REAL, photo BLOB);
INSERT INTO p VALUES ('pen', 2.5, x'0aFF'), ('book', 10, NULL);
INSERT INTO p VALUES ('cup', '1', NULL);
SELECT rowid, name, price, photo FROM p WHERE price > 2;
SELECT SUM(price), AVG(price), AVG(rowid) FROM p;
UPDATE p SET price = 9.75 WHERE rowid = 2;
```

```text
Table 'p' created successfully
2 row(s) inserted into table 'p'
Error: Type mismatch for column 'price'
rowid | name | price | photo
------+------+-------+--------
    1 | pen  |   2.5 | x'0AFF'
    2 | book |  10.0 | NULL
(2 rows)
SUM(price) | AVG(price) | AVG(rowid)
-----------+------------+-----------
      12.5 |       6.25 |        1.5
(1 row)
1 row(s) updated in table 'p'
```

- Each row of a table has an id, which `rowid` stands for where a column can be read:
  in the select list, in `WHERE`, `GROUP BY`, `HAVING`, `ORDER BY` and aggregates. It
  is given when the row is inserted, never changes and is never given to another row
  of the table, unless a rollback takes the first one back. It is not in `*`, cannot be
  written and cannot be in a `CHECK` or in the expression of a generated column. In a
  table with a column called `rowid`, the name is that of the column.
- `INSERT` may leave columns out of its column list; they get their [default](#constraints) or,
  without one, `NULL`. A [generated column](#generated-columns) gets what is computed for it.
  `INSERT INTO people (id, name) VALUES (3, 'Cy')` stores `NULL` in `age` and `active`
  (see the first example in [README](../README.md#run-the-repl)).
- A multi-row `INSERT` is all or nothing: if one row fails, no row of that statement is kept.

### Inserting query results

`INSERT INTO table [(column, ...)] SELECT ...` inserts the result of a [SELECT](#select)
in the order it returns rows. The source is read in full before any rows are inserted,
so it can read the target table directly or through a view. It sees any earlier changes
in the current transaction.

- The result must have one column for each named target column, in the order listed.
  Without a list it must have one for every column of the table, in schema order.
  These rules apply even if the query returns zero rows.
- Omitted columns get their defaults or `NULL`. Omit generated columns from the target
  list so the engine computes them. Each row is checked using the usual INSERT type
  and constraint rules, and the inserted rows fire the target table's triggers.
- A failure in the query, a row or a trigger rolls back the statement. The source
  is any query: the ordinary SELECT clauses, including joins, grouping, ordering, limits
  and offsets, and also `WITH`, compound queries such as `UNION`, subqueries and window
  functions. `INSERT INTO t VALUES (1) UNION VALUES (2)` is one too.
- A `WITH` goes before the `SELECT` or, as in SQLite, before the `INSERT`, and not in both
  places: see [WITH, VALUES and compound queries](#with-values-and-compound-queries). Before
  the `INSERT` its tables are for a `SELECT`, so it is refused with `VALUES`, with
  `DEFAULT VALUES` and with `INSERT OR ...`. `WITH` before `UPDATE` or `DELETE` is refused.
- A query in parentheses, `INSERT INTO t (id) (SELECT 1)`, is refused, as in SQLite.

```sql
CREATE TABLE queue (id INT PRIMARY KEY, state TEXT DEFAULT 'new');
INSERT INTO queue (id) SELECT 1;
INSERT INTO queue (id) SELECT id + 10 FROM queue ORDER BY id DESC;
SELECT * FROM queue ORDER BY id;
```

```text
Table 'queue' created successfully
Data inserted into table 'queue' successfully
Data inserted into table 'queue' successfully
id  | state
----+------
  1 | new
 11 | new
(2 rows)
```

With a `WITH` before the `INSERT`, and with a compound query:

```sql
WITH RECURSIVE seq (n) AS (VALUES (1) UNION ALL SELECT n + 1 FROM seq WHERE n < 3)
INSERT INTO queue SELECT n + 100, 'r' || CAST(n AS TEXT) FROM seq;
INSERT INTO queue (id) SELECT id + 1000 FROM queue WHERE id > 100 UNION ALL SELECT 2000;
SELECT * FROM queue WHERE id > 100 ORDER BY id;
WITH one AS (SELECT 1) INSERT INTO queue VALUES (5, 'x');
WITH one AS (SELECT 1 AS id) INSERT OR IGNORE INTO queue (id) SELECT id FROM one;
WITH a AS (SELECT 7 AS id) INSERT INTO queue (id) WITH b AS (SELECT 8 AS id) SELECT id FROM b;
WITH old AS (SELECT id FROM queue) DELETE FROM queue WHERE id > 1000;
```

```text
3 row(s) inserted into table 'queue'
4 row(s) inserted into table 'queue'
  id | state
-----+------
 101 | r1
 102 | r2
 103 | r3
1101 | new
1102 | new
1103 | new
2000 | new
(7 rows)
Error: Parse error: WITH before INSERT needs a SELECT to read its tables: INSERT INTO t SELECT ... FROM one of them
Error: Parse error: OR in an INSERT after WITH is not supported
Error: Parse error: WITH both before INSERT and before its SELECT is not supported: put all the tables in the first WITH
Error: Parse error: WITH before DELETE is not supported
```

In the library, `parse_sql` returns `SQLCommand::InsertSelect { table, columns, query }`
for this form. `SQLCommand::InsertInto { table, columns, rows }` represents `VALUES`
and `DEFAULT VALUES`. Exhaustive matches on `SQLCommand` need an arm for `InsertSelect`.

### A table made of a query

`CREATE TABLE name AS SELECT ...` makes a table with the columns and the rows of a query.
It has no constraint, default value or index of the tables that are read.

- A column has the type that the query tells: that of the column it shows, or of the expression.
  So the table is the same when the query gives no row, and takes the same rows afterwards.
- Where the query does not tell, as with `NULL AS nothing`, or a value is not of the type that it
  tells, the values decide. Without any, the column is `TEXT`.
- `INTEGER` and `REAL` in the two sides of a `UNION` make a `REAL` column.

```sql
CREATE TABLE t (a INTEGER, r REAL);
CREATE TABLE c AS SELECT a, r, a * 2 AS twice, NULL AS nothing FROM t;
SELECT sql FROM sqlite_schema WHERE name = 'c';
INSERT INTO c VALUES (1, 2.5, 2, 'x');
CREATE TABLE u AS SELECT a FROM t UNION ALL SELECT r FROM t;
SELECT sql FROM sqlite_schema WHERE name = 'u';
```

```text
Table 't' created successfully
Table 'c' created with 0 row(s)
sql
---------------------------------------------------------------
CREATE TABLE c (a INTEGER, r REAL, twice INTEGER, nothing TEXT)
(1 row)
Data inserted into table 'c' successfully
Table 'u' created with 0 row(s)
sql
-----------------------
CREATE TABLE u (a REAL)
(1 row)
```

## Parameters

In the library, `execute_with` and `query_with` take values apart from the SQL. The
value is never read as SQL, so there is nothing to quote or escape in it.

```rust
use ferrous_db::{params, FerrousDB};

let mut db = FerrousDB::in_memory();
db.execute("CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT, age INTEGER)")?;
db.execute_with("INSERT INTO people VALUES (?, ?, ?)", params![1, "O'Brien; --", None])?;
let found = db.query_with("SELECT id FROM people WHERE name = ?1 OR age = ?2", params!["Ann", 30])?;
```

- A parameter is `?`, or a number from `?1` on that can be used more than once. A
  statement has parameters of one kind or of the other. Named ones, such as `:name` and
  `$1`, are refused.
- There has to be one value for each parameter:
  `The statement has 2 parameters but 1 value was given`.
- A value can be an integer, a floating point number, a `bool`, text, bytes, a `DataType`
  or an `Option` of one of them. `None` is `NULL`. A number that is infinite or not a
  number is refused: `Value 1 is NaN, which is not a number that can be kept`.
- A parameter can be where a value can: in an [expression](#expressions), and in `LIMIT` and
  `OFFSET`. It cannot be a name, a keyword or a part of one. In `ORDER BY ?` and `GROUP BY ?`
  a whole number is a position, and anything else is refused.
- Only `SELECT`, `INSERT`, `UPDATE` and `DELETE` have parameters, and `EXPLAIN QUERY PLAN`
  of a `SELECT`.
- The statement log has the statement with its values, as it always does.

A statement that is run many times can be read once, with `prepare`, and run with other
values each time. That takes less time than reading it again: finding a row by its key in a
table of 100,000 took 15 µs with `query_with` and takes 5 µs, and an `INSERT` in a
transaction 10 µs and 3 µs.

```rust
let insert = db.prepare("INSERT INTO people VALUES (?, ?, ?)")?;
for (id, name) in [(2, "Ann"), (3, "Bo")] {
    insert.execute(&mut db, params![id, name, None])?;
}
let by_id = db.prepare("SELECT name FROM people WHERE id = ?")?;
let found = by_id.query(&db, params![3])?;
```

- `Statement::execute` runs it as `execute_with` runs its text, and `Statement::query` as
  `query_with` does: they give the same, change the same and fail the same way.
- The source of `INSERT ... SELECT` takes the same parameters as a standalone SELECT.
  Run a prepared insert with `Statement::execute`. A source with `LIMIT ?`, for example,
  is read again with its bound values on each execution.
- `prepare` checks the SQL syntax and the statement form. It rejects multiple statements
  and forms that accept no parameters. If a statement needs the parameter values to be
  read, some expression checks happen when it runs. Table and column names are resolved
  at execution time.
- It is not of one database, and what it names is looked for each time it runs, so it goes on
  working when tables change.
- What is computed from a parameter as the statement is read, as in `VALUES (? + 1)` or a
  `CASE` of a parameter in a `SET`, and a parameter in `LIMIT`, `OFFSET`, `ORDER BY` or
  `GROUP BY`, or in a type length such as `VARCHAR(?)`, may require parsing again with the
  values on each execution.
- A parameter goes no further than `?4294967295` in `prepare`.

A `Connection` does this by itself for the texts that it is given more than once, and keeps the
last 32. Texts that differ only in the values that a `WHERE` compares, as `WHERE id = 1` and
`WHERE id = 2`, or in those of an `INSERT` of one row, are one. A statement gives the same, and
fails with the same error, whether it was given before or not.

## NULL and three-valued logic

- A comparison with `NULL` is unknown, not false. `WHERE price = NULL` matches no row; use `IS NULL` and `IS NOT NULL`, or `IS`, which takes two `NULL`s for equal: `a IS b`.
- `AND`, `OR` and `NOT` use SQL's three-valued logic. A `WHERE` keeps only the rows where the condition is true.
- A `CHECK` passes when its condition is true *or unknown*, so `CHECK (x > 1)` accepts `NULL`.
- A `UNIQUE` column accepts several `NULL`s. A `PRIMARY KEY` column accepts none.
- `COUNT(*)` counts all rows; `COUNT(column)` counts the non-`NULL` values. `SUM`, `AVG`, `TOTAL`, `MIN`, `MAX`, `GROUP_CONCAT` and `STRING_AGG` ignore `NULL`s.
  `SUM`, `AVG` and `GROUP_CONCAT` over no non-`NULL` values are `NULL`; `COUNT(*)` over no rows is `0` and `TOTAL` is `0.0`.
- `DISTINCT` and `GROUP BY` treat all `NULL`s as one value, and a `NULL` group is a group of its own.
- `ORDER BY` puts `NULL` first in `ASC` and last in `DESC`. `NULLS FIRST` and `NULLS LAST` override that.

## Expressions

An expression is a value made of columns and literals. It can be wherever a value can: in
the items of a `SELECT`, in `WHERE`, `ON`, `GROUP BY`, `HAVING`, `ORDER BY` and `CHECK`, in
`VALUES`, which has no columns, and in `SET`.

| Expression | Gives |
|------------|-------|
| `a + b`, `a - b`, `a * b`, `-a` | An `INTEGER` of two `INTEGER`s, and a `REAL` if one of them is a `REAL` |
| `a / b`, `a % b` | The same. Between `INTEGER`s the division leaves the fraction out: `7 / 2` is 3 and `-7 / 2` is -3 |
| `+a` | `a`, of a number |
| `a & b`, `a \| b`, `~a` | The bits of two `INTEGER`s that are both 1, that are 1 in either, and those of one turned over: `6 & 3` is 2, `6 \| 3` is 7, `~0` is -1 |
| `a << n`, `a >> n` | The bits of an `INTEGER` moved left or right, as in SQLite: what is moved out is lost, a negative `n` moves them the other way, and `>>` keeps the sign. `1 << 64` is 0 and `-8 >> 1` is -4 |
| `a \|\| b` | `TEXT`, of two `TEXT`s. Use `CAST` to join a number |
| `json -> path`, `json ->> path` | What is at a path of a JSON (see [JSON](#json)) |
| `CASE WHEN condition THEN b ... [ELSE c] END` | What the first condition that is true gives, or `NULL` without one and without `ELSE`. As with `COALESCE`, whole numbers become `REAL` among `REAL` results. SQLite keeps the type of the chosen value |
| `CASE a WHEN b THEN c ... [ELSE d] END` | The same for `a = b` |
| `CAST(a AS type)` | The value read as another type |
| `(condition)` | A `BOOLEAN`, as in `(a > 1) = b` |
| `function(a, ...)` | One of the [functions](#functions) |

- What is computed from a `NULL` is `NULL`, except in `COALESCE`, `IFNULL`, `NULLIF`, `IIF`,
  `CASE`, `CONCAT`, `CONCAT_WS`, `QUOTE`, `TYPEOF`, `JSON_OBJECT`, `JSON_ARRAY` and conditions.
- Casting a `REAL` to `TEXT` uses the shortest representation that reads back as the same
  number. For example, `CAST(1e16 AS TEXT)` gives `'1e16'`. SQLite can use more digits.
- An `UPDATE` validates a constant `SET` value even when the `WHERE` matches no rows. For example,
  `SET a = CAST('x' AS INTEGER) WHERE 1 = 0` fails here and changes zero rows in SQLite.
- `*`, `/`, `%`, `||`, `->` and `->>` are applied first, then `+` and `-`, then `&`, `|`, `<<`
  and `>>`, each from left to right, as in SQLite: `6 | 1 & 3` is 3, and `1 << 2 + 1` is 8.
- Types are checked before any row is read: `name + 1` fails with
  `+ takes INTEGER or REAL, and name is TEXT`. Nothing is converted without `CAST`.
- What has no value is an error, and not `NULL`: a division by zero, an `INTEGER` that does
  not fit 64 bits, a `REAL` that would be infinite, a text of more than 256 MiB, and a `CAST` of
  a text that is not a number.
  The message is `Evaluation error: 10 / 0 divides by zero`. The statement changes nothing.
  `AND` and `OR` stop at what decides them, so `n <> 0 AND 10 / n > 1` is safe.
- `CAST` does not round: `CAST(2.5 AS INTEGER)` is an error and `CAST(2.0 AS INTEGER)` is 2.
- `%` of a `REAL` keeps its fraction: `5.5 % 2` is 1.5, where SQLite takes the whole part of each
  number and gives 1.0.
- A `REAL` is written as text, by `CAST`, `QUOTE`, JSON and the shell, with the fewest digits that
  read back as the same number: `1e100`, `1e-5`, `0.1`. SQLite writes 15 to 17 significant digits,
  as `1.0e+100` and `1.0e-05`, and the number of them changed in its version 3.54.
- `SET` is computed on the row as it was before the statement, so `SET a = b, b = a` swaps
  two columns. The result has to be of the type of the column.
- `CURRENT_TIMESTAMP`, `CURRENT_DATE`, `CURRENT_TIME`, `'now'`, `RANDOM` and `RANDOMBLOB` cannot be
  in a `CHECK`, in a generated column nor in an index, which have to be the same whenever they are
  looked at.
- Refused: other functions (`Unknown function SOUNDEX`), functions in `FROM` such as
  `json_each`, `a::type`, `TRY_CAST` and `^`. [Window functions](#window-functions) are for a
  `SELECT`. [Subqueries](#subqueries) are for a `SELECT` and for the `WHERE` of an `UPDATE` or a
  `DELETE`, and are refused in `SET`, `CHECK`, triggers, generated columns and indexes.

```sql
CREATE TABLE cart (id INT PRIMARY KEY, item TEXT, price REAL, n INT);
INSERT INTO cart VALUES (1, 'pen', 1.5, 2 * 5), (2, 'Book', 60 / 2, 1), (3, 'ink ' || 'pot', 4, NULL);
SELECT item, price * n AS total, CASE WHEN n > 5 THEN 'many' WHEN n > 0 THEN 'few' END AS how FROM cart;
SELECT n > 5, COUNT(*), SUM(price * n) / COUNT(n) FROM cart GROUP BY n > 5;
SELECT id FROM cart ORDER BY LOWER(item);
UPDATE cart SET n = COALESCE(n, 0) + 1, price = n WHERE id <> 2;
SELECT * FROM cart;
SELECT 1 + 1 AS two, 'a' || 'b';
SELECT id + item FROM cart;
SELECT id FROM cart ORDER BY 'item';
INSERT INTO cart (id, item) VALUES (4, "pen");
UPDATE cart SET n = 10 / (n - 1);
```

```text
Table 'cart' created successfully
3 row(s) inserted into table 'cart'
item    | total | how
--------+-------+-----
pen     |  15.0 | many
Book    |  30.0 | few
ink pot |  NULL | NULL
(3 rows)
n > 5 | COUNT(*) | SUM(price * n) / COUNT(n)
------+----------+--------------------------
true  |        1 |                      15.0
false |        1 |                      30.0
NULL  |        1 |                      NULL
(3 rows)
id
--
 2
 3
 1
(3 rows)
2 row(s) updated in table 'cart'
id | item    | price |  n
---+---------+-------+---
 1 | pen     |  10.0 | 11
 2 | Book    |  30.0 |  1
 3 | ink pot |  NULL |  1
(3 rows)
two | 'a' || 'b'
----+-----------
  2 | ab
(1 row)
Error: Parse error: + takes INTEGER or REAL, and item is TEXT
Error: Parse error: ORDER BY 'item' is the same for every row: use a column or a position
Error: Parse error: Unsupported value "pen": it is the name of a column, and text goes in single quotes
Error: Evaluation error: 10 / 0 divides by zero
```

### Functions

They are called by their name in any case: `lower(a)` is `LOWER(a)`. Each takes values of the
types it says, and a call with others fails before any row is read, as
`LTRIM takes TEXT, and 1 is INTEGER`. A function takes 1000 values at most, as in SQLite, and a
text or a `BLOB` that it makes or is given has 268435456 bytes (256 MiB) at most.

Text:

| Function | Gives |
|----------|-------|
| `LOWER(a)`, `UPPER(a)` | The `TEXT` in small or capital letters, also letters such as `Ç` and `ß`, which `UPPER` makes `SS`. SQLite changes the 26 letters of ASCII only |
| `TRIM(a [, characters])`, `LTRIM(...)`, `RTRIM(...)` | The `TEXT` without the characters at both ends, at the start or at the end: spaces, or those of the second `TEXT` |
| `LENGTH(a)` | The number of characters of a `TEXT`, or of bytes of a `BLOB` |
| `SUBSTR(a, start [, count])` | A part of a `TEXT`. The first character is 1, and the last one is -1. `SUBSTRING(a, 1, 2)` and `SUBSTRING(a FROM 1 FOR 2)` are read too |
| `REPLACE(a, from, to)` | `TEXT`, of three `TEXT`s |
| `INSTR(a, b)` | Where `b` is first in `a`, from 1, or 0 if it is not: in characters of two `TEXT`s, in bytes of two `BLOB`s |
| `CHAR(n, ...)` | The `TEXT` of the characters of these code points. A number that is no character is an error. With a `NULL` it is `NULL`, where SQLite takes `NULL` for the character 0 |
| `UNICODE(a)` | The code point of the first character of a `TEXT`. Of `''` it is an error. Of a text that starts with the character 0 it is 0, where SQLite gives `NULL`; and `PRINTF`'s `%s` writes a text past a character 0, where SQLite stops at it |
| `CONCAT(a, ...)` | The `TEXT`s one after the other, leaving out the `NULL`s. It is never `NULL` |
| `CONCAT_WS(separator, a, ...)` | The same, with the separator between them. `NULL` if the separator is |
| `PRINTF(format, ...)`, `FORMAT(format, ...)` | The values written as the format says (below) |
| `QUOTE(a)` | The value as it is written in SQL, also `NULL`: `'it''s'`, `1.5`, `true`, `X'0A'`, `NULL`. SQLite writes a `BOOLEAN` as 1 or 0 and a `REAL` otherwise (below) |
| `HEX(a)` | The bytes of a `TEXT` or a `BLOB` as `TEXT`, two digits each. `HEX(NULL)` returns `NULL` here and an empty string in SQLite |

- A format of `PRINTF` has `%d` and `%i` for an `INTEGER`, `%f` for a number, `%s` for a `TEXT`,
  `%x`, `%X` and `%o` for the 64 bits of an `INTEGER` in hexadecimal or octal, and `%%` for `%`.
  Each may have the flags `-` (on the left of its width), `+` (a sign also when it is positive),
  a space (a space where there is no sign) and `0` (zeros on the left), a width and a precision:
  `%-8s`, `%05.2f`, `%.3s`, as SQLite's `printf` has them: `%f` writes 16 significant digits at
  most, rounded half away from zero, and zeros after them; `+` and a space are for `%d`, `%i` and
  `%f` only; and `0` with `%d`, `%x` and `%o` gives as many digits as the width has room for, also
  with `-`, so `%-05d` of 42 is `00042`. The width and the precision of `%s` are in bytes, as in
  SQLite, and a precision that would cut a character in two is refused. `%5%` is `%` in a width of
  5, and a `%` at the end is itself.
- Refused: `%c`, `%e`, `%E`, `%g`, `%G`, `%q`, `%Q`, `%w`, `%z`, `%n` and `%p`, the flags `#`,
  `,` and `!`, and a width or a precision of `*`.
- The format has to be for as many values as it is given, each of the type it takes: `%s` of a
  number fails with `PRINTF %s takes TEXT, and 12 is INTEGER`, where SQLite writes the number.
  A format that is not written in the statement is checked when it is computed. A `NULL` makes
  the result `NULL`, where SQLite writes nothing or 0.
- `CONCAT` and `CONCAT_WS` take `TEXT`s only, where SQLite also writes numbers.

Numbers:

| Function | Gives |
|----------|-------|
| `ABS(a)` | A number without its sign |
| `ROUND(a [, decimals])` | A `REAL` with no more decimals than asked, 0 if not asked and 30 at most, rounded half away from zero as SQLite does it, from the first 18 significant digits of the number: `ROUND(2.5)` is 3.0, `ROUND(0.125, 2)` is 0.13 and `ROUND(2.675, 2)`, which is a little less, is 2.67. A negative number of decimals is an error |
| `SIGN(a)` | -1, 0 or 1, as an `INTEGER` |
| `CEIL(a)`, `CEILING(a)`, `FLOOR(a)` | The nearest whole number above or below: an `INTEGER` of an `INTEGER` and a `REAL` of a `REAL` |
| `SQRT(a)`, `POWER(a, b)`, `POW(a, b)`, `MOD(a, b)` | A `REAL`: the square root, `a` to the power of `b`, and what is left of `a` divided by `b`. What has no value, as `SQRT(-1)` and `MOD(1, 0)`, is an error |
| `MAX(a, b, ...)`, `MIN(a, b, ...)` | The largest or the smallest of two values or more, which have to be of one type, or `NULL` if one is. Whole numbers become `REAL` among `REAL`s, as in `COALESCE`: `MAX(3, 2.5)` is 3.0, where SQLite gives the `INTEGER` 3. With one value they are the aggregates |
| `RANDOM()` | An `INTEGER` that nobody can tell beforehand, another each time |
| `RANDOMBLOB(n)` | A `BLOB` of `n` bytes that nobody can tell beforehand, another each time |

Others:

| Function | Gives |
|----------|-------|
| `COALESCE(a, b, ...)`, `IFNULL(a, b)` | The first one that is not `NULL`. They have to be of one type; whole numbers become `REAL` among `REAL`s: `IFNULL(1, 2.5)` is 1.0, where SQLite gives the `INTEGER` 1. Only what is needed is computed |
| `NULLIF(a, b)` | `a`, or `NULL` if it is equal to `b` |
| `IIF(condition, a [, b])` | `a` if the condition is true, otherwise `b`, or `NULL` without it. Only the one chosen is computed. Whole numbers become `REAL` among `REAL`s, as in `COALESCE`, where SQLite keeps an `INTEGER` |
| `TYPEOF(a)` | `integer`, `real`, `text`, `blob`, `boolean` or `null`. SQLite has no `boolean`: it gives `integer` for `1 > 0` |

```sql
SELECT ltrim('xxaxx', 'x') AS l, instr('hello', 'l') AS i, char(72, 105) AS c, unicode('é') AS u, quote('it''s') AS q;
SELECT concat('a', NULL, 'b') AS joined, concat_ws(', ', 'x', NULL, 'y') AS listed, printf('%-6s|%05.1f|%+d|%x', 'pen', 3.14159, 7, 255) AS printed;
SELECT round(2.675, 2), round(0.125, 2), round(-2.5), sign(-4), ceil(1.2), floor(-1.2), mod(7, 3), max(1, 5, 3), min('a', 'B');
SELECT iif(2 > 1, 'yes', 'no') AS chosen, ifnull(NULL, 'x') AS other, typeof(1.5) AS kind, typeof(NULL) AS nothing, 6 & 3, 6 | 1 & 3, ~0, 1 << 4;
SELECT concat('n', 1);
SELECT printf('%d', 'x');
SELECT unicode('');
```

```text
l   | i | c  |   u | q
----+---+----+-----+--------
axx | 3 | Hi | 233 | 'it''s'
(1 row)
joined | listed | printed
-------+--------+-------------------
ab     | x, y   | pen   |003.1|+7|ff
(1 row)
ROUND(2.675, 2) | ROUND(0.125, 2) | ROUND(-2.5) | SIGN(-4) | CEIL(1.2) | FLOOR(-1.2) | MOD(7, 3) | MAX(1, 5, 3) | MIN('a', 'B')
----------------+-----------------+-------------+----------+-----------+-------------+-----------+--------------+--------------
           2.67 |            0.13 |        -3.0 |       -1 |       2.0 |        -2.0 |       1.0 |            5 | B
(1 row)
chosen | other | kind | nothing | 6 & 3 | 6 | 1 & 3 | ~0 | 1 << 4
-------+-------+------+---------+-------+-----------+----+-------
yes    | x     | real | null    |     2 |         3 | -1 |     16
(1 row)
Error: Parse error: CONCAT takes TEXT, and 1 is INTEGER
Error: Parse error: PRINTF %d takes INTEGER, and 'x' is TEXT
Error: Evaluation error: UNICODE('') has no value: the text has no character
```

### Dates and times

| Function | Gives |
|----------|-------|
| `DATE(time, modifier, ...)` | The day, as `TEXT`: `2024-03-15` |
| `TIME(time, modifier, ...)` | The time of the day: `10:20:30` |
| `DATETIME(time, modifier, ...)` | Both: `2024-03-15 10:20:30` |
| `STRFTIME(format, time, modifier, ...)` | The time written as the format says |
| `JULIANDAY(time, modifier, ...)` | The number of days since noon of 24 November 4714 BC, as a `REAL` |
| `UNIXEPOCH(time, modifier, ...)` | The whole seconds since 1970-01-01, rounded down, as an `INTEGER` |
| `CURRENT_TIMESTAMP`, `CURRENT_DATE`, `CURRENT_TIME` | The time of the statement in UTC, as `TEXT`: `2026-11-29 18:05:00`, `2026-11-29` and `18:05:00`. It is the same for all that the statement does |

- A time is a `TEXT` of the forms `2024-03-15`, `-0001-12-31`, `2024-03-15 10:20`,
  `2024-03-15 10:20:30` and `2024-03-15 10:20:30.123` (with spaces or a `T` between the day and
  the time), `10:20` and `10:20:30` (of 2000-01-01), and `24:00` for the end of a day, with `Z`
  or a time zone such as `+02:00` at the end; a number of julian days, as an `INTEGER`, a `REAL`
  or a `TEXT`; or `'now'`, the time of the statement, which is what there is without a time. A
  fraction of a second is kept to the millisecond, rounded, as in SQLite. All times are in UTC.
- The modifiers are applied in order: `+N days`, `hours`, `minutes`, `seconds`, `months` or
  `years` (also `-N`, without a sign and in the singular, and with a fraction, which SQLite takes
  as 30 days to a month and 365 to a year); `start of day`, `start of month` and `start of year`;
  `end of day`, `end of month` and `end of year`; `+HH:MM[:SS]` and `+YYYY-MM-DD [HH:MM:SS]`, also
  with a minus; `weekday N`, the next day that is the `N`th of the week, from 0 for Sunday,
  unless it is that day, or the one before with a minus; `unixepoch`, `julianday` and `auto`,
  which read the number before them as seconds since 1970, as julian days, or as either by its
  size, and have to come first; `subsec`, which writes milliseconds and makes `UNIXEPOCH` a `REAL`;
  and `ceiling` and `floor`, which keep or take back the days that a month added to the 31st of
  January goes past the end of February: `date('2024-01-31', '+1 month')` is `2024-03-02`, as in
  SQLite, and `2024-02-29` with `floor`. The time has to be one after each modifier, where SQLite
  only looks at the end.
  FerrousDB accepts `date('9999-12-15', 'end of month')` as `9999-12-31`. SQLite gives `NULL`.
- `STRFTIME` knows `%d %e %f %F %G %g %H %I %j %J %k %l %m %M %p %P %R %s %S %T %u %U %V %w %W %Y
  %%`, as SQLite does.
- What SQLite gives `NULL` for is an error: a text that is no time, a day that its month does
  not have (SQLite takes `2024-02-30` for the first of March), a modifier that is none and a
  time before julian day 0, -4713-11-24 12:00:00, or after 9999. `localtime` and `utc` are
  refused, as there is no time zone but UTC.
- `'now'` and `'subsec'` have to be written in the statement: a `'now'` that a row has is an
  error, so that only what is written may change from one statement to the next. So is a
  `'subsec'` that a row gives `UNIXEPOCH`, whose type has to be known before a row is read.

```sql
SELECT date('2024-01-31', '+1 month') AS next, datetime('2024-03-15 10:20:30', '+1.5 hours', 'start of day') AS day, date('2024-03-15', 'weekday 0') AS sunday;
SELECT strftime('%d/%m/%Y %H:%M', '2024-03-05 07:08:09') AS written, julianday('2024-03-15') AS julian, unixepoch('2024-03-15') AS seconds, datetime(1710460800, 'unixepoch') AS back;
SELECT date('now') = CURRENT_DATE AS today;
SELECT date('2024-02-30');
SELECT date('2024-03-15', 'localtime');
CREATE TABLE logs (day TEXT CHECK (day < date('now')));
```

```text
next       | day                 | sunday
-----------+---------------------+-----------
2024-03-02 | 2024-03-15 00:00:00 | 2024-03-17
(1 row)
written          |    julian |    seconds | back
-----------------+-----------+------------+--------------------
05/03/2024 07:08 | 2460384.5 | 1710460800 | 2024-03-15 00:00:00
(1 row)
today
-----
true
(1 row)
Error: Evaluation error: '2024-02-30' is not a time: write it as 2024-03-15, 2024-03-15 10:20:30, 10:20 or a number of julian days
Error: Parse error: 'localtime' cannot be computed: there is no time zone but UTC
Error: Parse error: A CHECK cannot use 'now', which is not the same each time
```

### JSON

| Function | Gives |
|----------|-------|
| `JSON_VALID(a)` | Whether a `TEXT` is JSON |
| `JSON(a)` | The JSON without spaces |
| `JSON_TYPE(a [, path])` | What the value at a path of a JSON is: `object`, `array`, `text`, `integer`, `real`, `true`, `false` or `null` |
| `JSON_EXTRACT(a, path)` | The value at a path of a JSON, as `TEXT` |
| `JSON_ARRAY_LENGTH(a [, path])` | How many elements the array at a path has, or 0 if it is no array |
| `JSON_OBJECT(name, value, ...)`, `JSON_ARRAY(value, ...)` | A JSON of the values: a `TEXT` is a string, a number a number, a `BOOLEAN` `true` or `false`, where SQLite writes 1 or 0, and `NULL` `null`. A `BLOB` is an error |
| `a -> path` | The JSON at a path, without spaces, as `TEXT`: `"x"` for a string, `null` for null |
| `a ->> path` | The same as `JSON_EXTRACT`: always `TEXT`. SQLite gives a number of the JSON as an `INTEGER` or a `REAL`, so what is sorted, compared or taken as the `MAX` differs: `9` comes after `10` here. Use `CAST(doc ->> '$.n' AS INTEGER)` for a number |

- A path in a JSON is `$` and then `.name`, `."a name"`, `[0]` or `[#-1]`, the last element.
  After `->` and `->>` it may also be a name alone, as in `doc -> 'tags'`, `[0]`, or an
  `INTEGER`, where -1 is the last element; `''` is refused, as in SQLite. These functions are `NULL` where there is nothing,
  and fail if the text is not JSON.
- `JSON_EXTRACT` and `->>` are always `TEXT`: that of a text, the digits of a number as they are
  written, `true` or `false`, and JSON without spaces for an array or an object. They are `NULL`
  for `null`. Use `CAST` for a number. (SQLite gives a value of its own type, and 1 for `true`.)
- In `JSON_OBJECT` and `JSON_ARRAY`, what `JSON`, `JSON_OBJECT`, `JSON_ARRAY` and `->` give is
  put in as JSON, and any other `TEXT` as a string, also what `JSON_EXTRACT` gives.

```sql
SELECT json('{ "a" : [1, 2] }') AS minified, json_object('name', 'Ann', 'tags', json_array('a', 'b'), 'age', NULL) AS made;
SELECT '{"a": {"b": [5, 6]}}' -> '$.a' AS inner_json, '{"a": {"b": [5, 6]}}' -> 'a' ->> 'b' AS inner_text, '[1, 2, 3]' -> -1 AS last, json_array_length('[1, 2, 3]') AS n;
SELECT json_object('a', x'00');
```

```text
minified    | made
------------+-------------------------------------------
{"a":[1,2]} | {"name":"Ann","tags":["a","b"],"age":null}
(1 row)
inner_json  | inner_text | last | n
------------+------------+------+--
{"b":[5,6]} | [5,6]      | 3    | 3
(1 row)
Error: Parse error: JSON_OBJECT takes TEXT or INTEGER or REAL or BOOLEAN, and x'00' is BLOB
```

```sql
CREATE TABLE docs (id INT PRIMARY KEY, doc TEXT NOT NULL CHECK (json_valid(doc) AND json_type(doc) = 'object'));
INSERT INTO docs VALUES (1, '{"name": "Ann", "tags": ["a", "b"], "age": 30}'), (2, '{"name": null}');
SELECT id, json_extract(doc, '$.name'), json_type(doc, '$.tags'), json_extract(doc, '$.tags[#-1]') FROM docs;
SELECT id FROM docs WHERE CAST(json_extract(doc, '$.age') AS INTEGER) > 18;
INSERT INTO docs VALUES (3, '[]');
SELECT json_type('nope');
```

```text
Table 'docs' created successfully
2 row(s) inserted into table 'docs'
id | JSON_EXTRACT(doc, '$.name') | JSON_TYPE(doc, '$.tags') | JSON_EXTRACT(doc, '$.tags[#-1]')
---+-----------------------------+--------------------------+---------------------------------
 1 | Ann                         | array                    | b
 2 | NULL                        | NULL                     | NULL
(2 rows)
id
--
 1
(1 row)
Error: Constraint violation: CHECK constraint failed: JSON_VALID(doc) AND JSON_TYPE(doc) = 'object'
Error: Evaluation error: JSON_TYPE takes JSON, and 'nope' is not
```

## Conditions (WHERE, CHECK)

Conditions are used by `SELECT`, `UPDATE`, `DELETE` and by `CHECK`.

- Comparisons: `=`, `!=` or `<>`, `<`, `<=`, `>`, `>=`.
- `IS NULL`, `IS NOT NULL` (also written `ISNULL` and `NOTNULL`), `AND`, `OR`, `NOT` and
  parentheses.
- `a IS b` and `a IS NOT b`: whether they are equal, where two `NULL`s are equal and `NULL` is
  equal to nothing else, so it is never unknown. `IS NOT DISTINCT FROM` and `IS DISTINCT FROM`
  are the same. The two sides have to be of types that can be compared, as with `=`.
- `a LIKE pattern`, where `%` is any text and `_` is one character. It is case sensitive in
  all letters, unlike that of SQLite; `ILIKE` is not, also in letters such as `Ç`. With
  `ESCAPE '!'`, the characters after a `!` stand for themselves. Without it no character does.
- `a GLOB pattern`, where `*` is any text, `?` one character and `[...]` one of the characters
  between the brackets: `[a-z]` is a range of them, `[^...]` any other character, and `]` first
  is itself. It tells capitals apart, as in SQLite, and has no `ESCAPE`. A pattern with a `[` that
  is not closed matches nothing.
- `a IN (b, c, ...)` and `a BETWEEN low AND high`, which includes both ends.
- `NOT LIKE`, `NOT ILIKE`, `NOT GLOB`, `NOT IN` and `NOT BETWEEN`.
- `COLLATE NOCASE`, `COLLATE RTRIM` and `COLLATE BINARY` after a text that is compared by `=`,
  `<` and the others, by `IS`, by `BETWEEN` and by `IN`, on what it looks for: `NOCASE` takes the
  capitals of the 26 letters of ASCII for small ones, as SQLite does, so `'é' = 'É' COLLATE NOCASE`
  is false; `RTRIM` leaves out the spaces at the end; and `BINARY` compares as without one. If
  both sides have one, that on the left counts. `ORDER BY` takes one too, also after a position
  (`ORDER BY 1 COLLATE NOCASE`) and with `DISTINCT`. Anywhere else it is refused: SQLite also uses
  it in `GROUP BY`, `DISTINCT`, `LIKE`, `MIN` and `MAX`, which FerrousDB does not do, and carries
  it from an item of a `SELECT` or a column of a table to what reads it, which FerrousDB does not
  have; in an index it would not be used.
- A `BOOLEAN` on its own: `WHERE active`, `WHERE true`.
- Both sides can be any [expression](#expressions). In a `SELECT`, a column may be
  written with its table name or alias: `v.n = 1`, `s.price = 7`.
- What is applied to a condition needs it in brackets, as in `(a = 1) = b` and
  `(a < b) IS NULL`: `a < b < c` is refused.
- Refused: `IS TRUE`, `IS FALSE`, `SIMILAR TO`, `RLIKE`, `REGEXP`, `ANY` and `ALL`
  (`Unsupported condition ... use =, !=, <, ...`). `EXISTS`, `IN (SELECT ...)` and the other
  [subqueries](#subqueries) are for the `WHERE` of a `SELECT`, an `UPDATE` or a `DELETE` and for
  `HAVING`, and are refused in `ON` and `CHECK`.

```sql
CREATE TABLE goods (id INT PRIMARY KEY, name TEXT, price REAL, stock INT, CHECK (price >= 0 AND name NOT LIKE ' %'));
INSERT INTO goods VALUES (1, 'Blue pen', 1.5, 10), (2, 'red pen', 2, 0), (3, 'Book 100%', 30, NULL);
SELECT id FROM goods WHERE name LIKE '%pen';
SELECT id FROM goods WHERE name ILIKE 'b%' AND id IN (1, 3);
SELECT id FROM goods WHERE price * COALESCE(stock, 1) BETWEEN 10 AND 30;
SELECT id FROM goods WHERE stock NOT IN (0, NULL);
SELECT id FROM goods WHERE name LIKE '%!%' ESCAPE '!';
SELECT id FROM goods WHERE 100 / stock > 1;
SELECT id FROM goods WHERE name + 1 = 2;
SELECT id FROM goods WHERE name LIKE 5;
INSERT INTO goods VALUES (4, ' x', 1, 1);
```

```text
Table 'goods' created successfully
3 row(s) inserted into table 'goods'
id
--
 1
 2
(2 rows)
id
--
 1
 3
(2 rows)
id
--
 1
 3
(2 rows)
id
--
(0 rows)
id
--
 3
(1 row)
Error: Evaluation error: 100 / 0 divides by zero
Error: Parse error: + takes INTEGER or REAL, and name is TEXT
Error: Parse error: LIKE takes TEXT, and 5 is INTEGER
Error: Constraint violation: CHECK constraint failed: price >= 0 AND name NOT LIKE ' %'
```

`stock NOT IN (0, NULL)` finds nothing: no number is known to be different from `NULL`.

```sql
CREATE TABLE fruit (id INT PRIMARY KEY, name TEXT, n INT);
INSERT INTO fruit VALUES (1, 'Apple', 3), (2, 'banana', NULL), (3, 'apple', 4), (4, 'Cherry', NULL);
SELECT id FROM fruit WHERE name GLOB '[A-Z]*';
SELECT id FROM fruit WHERE n IS NOT 3;
SELECT id FROM fruit WHERE name = 'APPLE' COLLATE NOCASE;
SELECT name FROM fruit ORDER BY name COLLATE NOCASE, id;
SELECT name COLLATE NOCASE FROM fruit;
```

```text
Table 'fruit' created successfully
4 row(s) inserted into table 'fruit'
id
--
 1
 4
(2 rows)
id
--
 2
 3
 4
(3 rows)
id
--
 1
 3
(2 rows)
name
------
Apple
apple
banana
Cherry
(4 rows)
Error: Parse error: COLLATE is for what =, <, IN, BETWEEN and IS compare and for ORDER BY, and not for name COLLATE NOCASE
```

Types:

- A literal compared with a column is converted to the column's type when that is
  possible. `n = '1'` on an `INTEGER` column finds the integer 1; `a = 1` on a `TEXT` column looks for `'1'`; `b = 'true'` on a `BOOLEAN` column finds `true`.
- When the literal cannot be converted, the statement fails: `Type mismatch for column 'n'`
  (for example `n = 'abc'`, or `b = 1`).
- `INTEGER` and `REAL` are compared with one another, columns and literals, as the
  numbers they are and without rounding: `n > 2.5`, `n = price`.
- Otherwise two columns of different types cannot be compared (`n = a` fails with `Type mismatch for column 'n'`),
  nor can two literals (`1 = 'a'` fails with `Cannot compare 1 with "a"`), nor two
  expressions (`n + 1 = 'a'` fails with `Cannot compare n + 1 with 'a'`).
- Only a literal is converted, and only next to a column, in a comparison, in `IN` and in `BETWEEN`.
- Blobs are compared byte by byte, and with nothing but blobs.

```sql
SELECT a FROM v WHERE n = '1';
SELECT a FROM v WHERE n = 'abc';
SELECT a FROM v WHERE a = 1;
SELECT a FROM v WHERE n = a;
```

```text
a
--------------------
it's longer than two
dq
(2 rows)
Error: Type mismatch for column 'n'
a
-
(0 rows)
Error: Type mismatch for column 'n'
```

The third query is not an error: `a` is a `TEXT` column, so `1` is compared as
`'1'`, and no row has that value.

## SELECT

```text
SELECT [DISTINCT] item [AS alias], ...
FROM table [[AS] alias]
[, table [[AS] alias]] ...
[[INNER | LEFT | RIGHT | FULL [OUTER]] JOIN table [[AS] alias] ON condition] ...
[CROSS JOIN table [[AS] alias]] ...
[WHERE condition]
[GROUP BY key, ...]
[HAVING condition]
[ORDER BY key [COLLATE collation] [ASC | DESC] [NULLS FIRST | NULLS LAST], ...]
[LIMIT n] [OFFSET n]
```

- Items are `*`, `table.*` and [expressions](#expressions), in which there can be aggregates:
  `COUNT(*)`, `COUNT(a)`, `SUM(a)`, `AVG(a)`, `TOTAL(a)`, `MIN(a)`, `MAX(a)`,
  `GROUP_CONCAT(a [, 'separator'])` and `STRING_AGG(a, 'separator')`, of any expression, each
  optionally with `DISTINCT` inside the brackets. `SUM(price * n) / COUNT(*)` is an item.
- Without `AS`, a column of the result has its own name, and an expression is called as it is
  written, with the spaces and the parentheses it needs.
- A `SELECT` without `FROM` has one row: `SELECT 1 + 1`. Aggregates are over that row, as in
  SQLite: `COUNT(*)` is 1 and `MAX(4)` is 4, and with a `WHERE` that is not true, as in
  `SELECT COUNT(*), MAX(4) WHERE 1 = 2`, 0 and `NULL`. With a column or `*` it fails with
  `No FROM clause in SELECT statement: there is no table for column 'a'`. In a subquery, an
  aggregate of a column of the `SELECT` around it, such as `(SELECT MAX(t.n)) FROM t`, fails too:
  it is over the rows of `t`, and is written in that `SELECT`.
- `SUM` has the type of what it adds up. Over integers it fails with `SUM(a) does not fit an INTEGER: ...` only when the total does not fit 64 bits; over reals, with `SUM(a) does not fit a REAL`, also when only the total of the rows so far does not. `AVG` is a `REAL`, and fails with its total.
- `SUM` and `AVG` are of numbers: `SELECT SUM(note) FROM sales` gives `Type mismatch for column 'note'`. `MIN` and `MAX` work on every type; text is compared by code point.
- `TOTAL` is a sum that is always a `REAL`, and 0.0 of no values, as in SQLite. It fails only if
  the total would be infinite.
- `GROUP_CONCAT` and `STRING_AGG` put the `TEXT`s of the group one after the other, in the order
  the rows are read, with `,` or the separator between them, and leave out the `NULL`s; of no
  values they are `NULL`. The separator is a text in quotes, the same for all the rows. Numbers
  are refused, where SQLite writes them: use `CAST`. With `DISTINCT` they take no separator, as in
  SQLite.
- `MIN` and `MAX` of two values or more, as `MAX(a, b)`, are no aggregates but
  [functions](#functions) of the values of a row.
- Without `ORDER BY`, rows come in insertion order, and groups in the order of their first row.
- Rows equal on every `ORDER BY` key keep their original order, even with `DESC`. For a
  single table this is insertion order. `OFFSET` and `LIMIT` apply after ties are resolved.
- `ORDER BY` accepts an expression, an alias from the select list or a position (`ORDER BY 1`).
  An expression may have a collation, as in `ORDER BY name COLLATE NOCASE`, which sorts texts as
  [conditions](#conditions-where-check) compare them.
  `GROUP BY` does too, but for aggregates. What is the same for every row, such as
  `ORDER BY 'name'`, is refused.
- An `ORDER BY` name that identifies one result column refers to that column even without `AS`.
  If both joined tables have a `name` column and the result selects only `b.name`, FerrousDB
  sorts by `b.name`. SQLite reports an ambiguous name.
- An item, `HAVING` or `ORDER BY` can have what is grouped by inside: `SELECT (a % 2) * 10` with
  `GROUP BY a % 2`. A column that is neither grouped nor inside an aggregate fails with
  `Column 'id' has to be in GROUP BY or in an aggregate such as MIN(id)`.
- `HAVING` is a condition on the groups: `HAVING COUNT(*) > 1`.
- `LIMIT 0` returns no rows. A negative `LIMIT` fails with `LIMIT needs a number of rows, not -1`.
  `OFFSET` works without `LIMIT`.
- `WITH`, `UNION` and the other compound queries, and `VALUES` in the place of a query are in
  [WITH, VALUES and compound queries](#with-values-and-compound-queries). A query inside
  another is in [Subqueries](#subqueries), and `OVER` in [Window functions](#window-functions).
- Refused clauses and forms: `FETCH` (use `LIMIT`), `TOP`, `DISTINCT ON`, `FOR UPDATE`, `INTO`.
  Each one is named in its error message.

```sql
SELECT city, COUNT(*), SUM(price), MIN(price), MAX(note) FROM sales GROUP BY city;
SELECT city, COUNT(price) AS n FROM sales GROUP BY city HAVING COUNT(price) > 0 ORDER BY n DESC;
SELECT COUNT(DISTINCT price), SUM(DISTINCT price) FROM sales;
SELECT AVG(price) FROM sales;
SELECT id FROM sales GROUP BY city;
```

```text
city | COUNT(*) | SUM(price) | MIN(price) | MAX(note)
-----+----------+------------+------------+----------
Rio  |        2 |         10 |         10 | a
Sao  |        2 |         14 |          7 | d
NULL |        1 |          3 |          3 | c
(3 rows)
city | n
-----+--
Sao  | 2
Rio  | 1
NULL | 1
(3 rows)
COUNT(DISTINCT price) | SUM(DISTINCT price)
----------------------+--------------------
                    3 |                  20
(1 row)
AVG(price)
----------
      6.75
(1 row)
Error: Parse error: Column 'id' has to be in GROUP BY or in an aggregate such as MIN(id)
```

```sql
SELECT city, total(price), group_concat(note), string_agg(note, ' / ') FROM sales GROUP BY city;
SELECT total(price), group_concat(note) FROM sales WHERE id > 100;
SELECT group_concat(note, price) FROM sales;
```

```text
city | TOTAL(price) | GROUP_CONCAT(note) | STRING_AGG(note, ' / ')
-----+--------------+--------------------+------------------------
Rio  |         10.0 | a                  | a
Sao  |         14.0 | b,d                | b / d
NULL |          3.0 | c                  | c
(3 rows)
TOTAL(price) | GROUP_CONCAT(note)
-------------+-------------------
         0.0 | NULL
(1 row)
Error: Parse error: GROUP_CONCAT takes what goes between the texts as a text in quotes, such as ', ', and not price
```

Ordering with `NULL`s (the same table, `price` is `10, NULL, 7, 3, 7` for ids `1..5`):

```sql
SELECT id FROM sales ORDER BY price;
SELECT id FROM sales ORDER BY price DESC;
SELECT id FROM sales ORDER BY price DESC NULLS FIRST;
```

```text
id
--
 2
 4
 3
 5
 1
(5 rows)
id
--
 1
 3
 5
 4
 2
(5 rows)
id
--
 2
 1
 3
 5
 4
(5 rows)
```

## WITH, VALUES and compound queries

```text
[WITH [RECURSIVE] name [(column, ...)] AS (query) [, ...]]
query [UNION [ALL] | INTERSECT | EXCEPT query] ...
[ORDER BY key, ...] [LIMIT n] [OFFSET n]
```

A query is a `SELECT` or, beside a `UNION`, in a `WITH` and in parentheses in `FROM`,
`VALUES (...), (...)`.

- A table of a `WITH` is there for its statement alone: for the `SELECT`, for the tables of
  the same `WITH` that come after it, and for their subqueries. One with the name of a table
  of the database is read in its place. Two of one name are refused:
  `WITH has two tables named 'w'`.
- With a list of columns, the query has to give as many:
  `CTE 'w' specifies 1 column(s), but query returns 2`.
- `WITH` goes before a `SELECT` and before an [`INSERT ... SELECT`](#inserting-query-results).
  Before `UPDATE` and `DELETE` it is refused.
- A table of a `WITH` is recursive when its query is `first UNION [ALL] step` and `step` reads
  the table itself in its `FROM`, with the word `RECURSIVE` or without it, as in SQLite. The
  rows of `first` are its first rows. `step` is then run again and again, each time reading
  only the rows that were added the time before, until it adds none. With `UNION`, a row
  that the table already has is not added, which ends it too.
- A `LIMIT`, with or without `OFFSET`, after the step ends it when it has that many rows. One
  that does not end fails after 1,000,000 steps, and is never cut short without a word:
  `Recursive WITH 'seq' did not end after 1000000 steps`.
- Only the `SELECT` after the last `UNION` reads the table itself:
  `Recursive WITH 'seq' reads itself before its last UNION: only the SELECT after it can`.
- `UNION` leaves out the rows it has twice and `UNION ALL` keeps them. `INTERSECT` has the rows
  of both, and `EXCEPT` those of the first that the second has not. The queries give as many
  columns as each other, `Set operation requires matching column counts (1 vs 2)`, which are
  called as in the first. An `ORDER BY`, a `LIMIT` and an `OFFSET` at the end are of them all.
- `VALUES` in the place of a query has the columns `column1`, `column2` and so on, as in
  SQLite, and every row has as many values as the first. Alone, as a statement, it is
  refused: write `SELECT 1, 'a' UNION ALL SELECT 2, 'b'`.

With the table `sales` of [SELECT](#select):

```sql
WITH big AS (SELECT * FROM sales WHERE price > 5),
     cities (name, n) AS (SELECT city, COUNT(*) FROM big GROUP BY city)
SELECT name, n FROM cities ORDER BY name;
SELECT city FROM sales UNION SELECT city FROM sales;
```

```text
name | n
-----+--
Rio  | 1
Sao  | 2
(2 rows)
city
----
Rio
Sao
NULL
(3 rows)
```

```sql
WITH RECURSIVE seq (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 4)
SELECT n, n * n AS square FROM seq;
WITH seq (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq LIMIT 3) SELECT n FROM seq;
WITH seq (n) AS (SELECT 1 UNION SELECT (n * 2) % 7 FROM seq) SELECT n FROM seq ORDER BY n;
WITH RECURSIVE seq (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq) SELECT COUNT(*) FROM seq;
```

```text
n | square
--+-------
1 |      1
2 |      4
3 |      9
4 |     16
(4 rows)
n
-
1
2
3
(3 rows)
n
-
1
2
4
(3 rows)
Error: Parse error: Recursive WITH 'seq' did not end after 1000000 steps
```

```sql
WITH v (id, name) AS (VALUES (1, 'a'), (2, 'b')) SELECT * FROM v;
SELECT * FROM (VALUES (1, 'a'), (2, 'b'));
SELECT 1 UNION ALL VALUES (2), (3);
VALUES (1), (2);
WITH v AS (VALUES (1, 'a'), (2)) SELECT * FROM v;
```

```text
id | name
---+-----
 1 | a
 2 | b
(2 rows)
column1 | column2
--------+--------
      1 | a
      2 | b
(2 rows)
1
-
1
2
3
(3 rows)
Error: Parse error: Unsupported query type
Error: Parse error: Every row of VALUES needs as many values as the first, which has 2: one has 1
```

## Subqueries

A subquery is a query in parentheses inside a `SELECT`, or in the `WHERE` of an `UPDATE` or a
`DELETE`.

```text
(query)                       one value: one column, and one row at most
value [NOT] IN (query)        one column
[NOT] EXISTS (query)
FROM (query) [[AS] alias]     a table, also after JOIN
```

- It is read among the items of a `SELECT`, in its `WHERE`, in its `HAVING` and in its `FROM`.
  In `ON`, `GROUP BY` and `ORDER BY` it is refused, `Subqueries are not supported, as in (SELECT 1)`:
  give its value a name in a `WITH` or in a subquery in `FROM`. It is refused in the `SET` of an
  `UPDATE`, where [`UPDATE ... FROM`](#statements) takes a value from another table, and in `CHECK`,
  triggers, generated columns and indexes too.
- In the `WHERE` of an `UPDATE` or a `DELETE` it reads what there was before the statement
  changed any row, also in the table that is changed.
- One that is a value is `NULL` when it has no row, and fails when it has more than one,
  `Scalar subquery returned more than one row`, or more than one column,
  `Scalar subquery must return exactly 1 column`.
- A subquery can read the row of the `SELECT` around it, by the name of its table or by its
  alias, as in `WHERE v.sale = s.id`. A name without a table is looked for in the subquery
  first, as in SQLite.
- This is done where the `SELECT` around has one table in `FROM` and no `GROUP BY`, `HAVING`
  or window function. Elsewhere it is refused, and the join or the grouping goes first, in a
  `WITH` or in a subquery in `FROM`.
- An `ORDER BY` of a `SELECT` with such a subquery among its items takes the columns of the
  result, by name or by place:
  `ORDER BY s.price is not a column of the result, which has id, n`.
- A subquery that does not read the row around it is run once, and the values that `IN` looks
  in are looked up, not compared one by one: `DELETE FROM a WHERE id IN (SELECT ...)` costs the
  rows of `a` and those of the subquery, not one times the other.
- A subquery that reads the row around it is run once for each row, so that it costs the rows
  around times the rows inside. Two kinds are run once for all the rows instead, and give the
  same: `EXISTS` and `NOT EXISTS`, and a value that is an aggregate, as `(SELECT COUNT(*) ...)`,
  or that no row around finds twice, as what is looked for by its key. That is so when the
  subquery has only `FROM`, with or without `JOIN`, and `WHERE`, and all that its `WHERE` says
  of the row around is that a column of its own is equal to one of that row, as
  `v.sale = s.id`, both of one type and not `REAL`. The rest of the `WHERE` is joined to it with
  `AND`. `EXISTS` with one such column may have a `REAL` too, and where the rest of the `WHERE`
  around it leaves few rows, it looks up only what those have.
- One that is run for each row is refused beside or inside an aggregate:
  `A subquery that reads the row of s around it is not computed beside or inside an aggregate`.

With the table `sales` of [SELECT](#select):

```sql
CREATE TABLE visits (id INT PRIMARY KEY, sale INT, minutes INT);
INSERT INTO visits VALUES (1, 1, 30), (2, 1, 15), (3, 3, 20), (4, 9, 5);
SELECT id, price FROM sales WHERE price > (SELECT AVG(price) FROM sales);
SELECT id FROM sales WHERE id IN (SELECT sale FROM visits) ORDER BY id;
SELECT city, n FROM (SELECT city, COUNT(*) AS n FROM sales GROUP BY city) WHERE n > 1;
SELECT (SELECT id FROM sales WHERE id > 9) AS none;
SELECT (SELECT id FROM sales);
```

```text
Table 'visits' created successfully
4 row(s) inserted into table 'visits'
id | price
---+------
 1 |    10
 3 |     7
 5 |     7
(3 rows)
id
--
 1
 3
(2 rows)
city | n
-----+--
Rio  | 2
Sao  | 2
(2 rows)
none
----
NULL
(1 row)
Error: Evaluation error: Scalar subquery returned more than one row
```

Reading the row around, here that of `s`:

```sql
SELECT s.id, (SELECT SUM(v.minutes) FROM visits v WHERE v.sale = s.id) AS minutes
FROM sales s
WHERE NOT EXISTS (SELECT 1 FROM visits v WHERE v.sale = s.id AND v.minutes < 20);
SELECT s.city, COUNT(*) FROM sales s WHERE EXISTS (SELECT 1 FROM visits v WHERE v.sale = s.id) GROUP BY s.city;
WITH seen AS (SELECT s.city FROM sales s WHERE EXISTS (SELECT 1 FROM visits v WHERE v.sale = s.id))
SELECT city, COUNT(*) FROM seen GROUP BY city;
SELECT id FROM sales ORDER BY (SELECT 1);
```

```text
id | minutes
---+--------
 2 |    NULL
 3 |      20
 4 |    NULL
 5 |    NULL
(4 rows)
Error: Parse error: A subquery reads the row of s around it, which is done only where the SELECT around it has one table in FROM and no GROUP BY, HAVING or window function
city | COUNT(*)
-----+---------
Rio  |        1
Sao  |        1
(2 rows)
Error: Parse error: Subqueries are not supported, as in (SELECT 1)
```

In an `UPDATE` and a `DELETE`:

```sql
DELETE FROM visits WHERE sale NOT IN (SELECT id FROM sales);
UPDATE visits SET minutes = 0 WHERE sale IN (SELECT id FROM sales WHERE city = 'Rio');
DELETE FROM visits WHERE EXISTS (SELECT 1 FROM visits v WHERE v.sale = visits.sale AND v.id < visits.id);
SELECT * FROM visits;
UPDATE visits SET minutes = (SELECT MAX(id) FROM sales);
```

```text
1 row(s) deleted from table 'visits'
2 row(s) updated in table 'visits'
1 row(s) deleted from table 'visits'
id | sale | minutes
---+------+--------
 1 |    1 |       0
 3 |    3 |      20
(2 rows)
Error: Parse error: Subqueries are not supported, as in (SELECT MAX(id) FROM sales)
```

## Window functions

```text
function(...) [FILTER (WHERE condition)] OVER (
    [PARTITION BY expression, ...]
    [ORDER BY key [ASC | DESC] [NULLS FIRST | NULLS LAST], ...]
    [ROWS | RANGE  start | BETWEEN start AND end])

start, end: UNBOUNDED PRECEDING | n PRECEDING | CURRENT ROW | n FOLLOWING | UNBOUNDED FOLLOWING
```

A window function gives each row a value computed on other rows of the result: those with the
same `PARTITION BY`, in the order of its `ORDER BY`.

- The functions are `ROW_NUMBER()`, `RANK()`, `DENSE_RANK()`, `LAG(value [, rows [, default]])`,
  `LEAD` with the same, `FIRST_VALUE(value)`, `LAST_VALUE(value)`, and the aggregates `COUNT(*)`,
  `COUNT(value)`, `SUM`, `AVG`, `MIN` and `MAX`. Others are refused by name:
  `Unsupported window function: NTILE`.
- They are computed after `WHERE`, `GROUP BY` and `HAVING`, on the rows these leave. With
  `GROUP BY`, what they are given is of the groups: `SUM(SUM(price)) OVER ()` is the total
  of the totals.
- A window function is an item of a `SELECT`, or a part of one, as in
  `ROUND(AVG(price) OVER (...), 1)`, `price - LAG(price) OVER (...)` and a `CASE`.
- What is around it sees a value of one type, whatever the rows are: `ROW_NUMBER`, `RANK`,
  `DENSE_RANK` and `COUNT` are `INTEGER`, `AVG` is `REAL`, and the others have the type of
  their value. So `note || ROW_NUMBER() OVER (...)` is refused as `note || 1` is, and a `LAG` or
  `LEAD` whose default is of another type is refused inside an expression:
  `LAG(price, 1, 'none') OVER (ORDER BY id) gives TEXT and INTEGER values, and inside an expression it has to give one type`.
- Anywhere else, in `WHERE`, `ON`, `GROUP BY`, `HAVING`, `ORDER BY`, `UPDATE` and `DELETE`, it is
  refused: `The window function ROW_NUMBER() OVER (ORDER BY id) cannot be used here`. Compute
  it in a subquery in `FROM`, under a name, and use the name outside.
- An `ORDER BY` of a `SELECT` with a window function takes the columns of the result, by name
  or by place: `ORDER BY price is not a column of the result, which has id, n`.
- Without `ROWS` or `RANGE`, a function with an `ORDER BY` sees from the first row of its
  partition to the last one that sorts as its own, and one without sees the whole partition, as
  in SQLite. `ROWS` counts rows, and `ROWS 2 PRECEDING` ends at the row itself. `RANGE` takes
  only `UNBOUNDED` and `CURRENT ROW`:
  `Numeric offsets in RANGE window frames are not supported`.
- `FILTER (WHERE ...)` leaves rows out of what `COUNT`, `SUM`, `AVG`, `MIN` and `MAX` are
  computed on. For the others it is refused:
  `ROW_NUMBER is not an aggregate, and FILTER is only for aggregates`.
- Refused: `DISTINCT` inside, as in SQLite, a window function or an aggregate computed on a
  window function, `GROUPS`, `IGNORE NULLS`, and a window with a name, `OVER w` with
  `WINDOW w AS (...)`. A value too many is refused as well:
  `The window function ROW_NUMBER takes no value, not 1`.

```sql
SELECT id, city, price,
       ROW_NUMBER() OVER (PARTITION BY city ORDER BY price DESC, id) AS place,
       SUM(price) OVER (PARTITION BY city) AS of_city
FROM sales ORDER BY id;
SELECT id, price, price - LAG(price) OVER (ORDER BY id) AS more,
       ROUND(AVG(price) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW), 1) AS moving
FROM sales ORDER BY id;
SELECT city, SUM(price) AS total, ROUND(100.0 * SUM(price) / SUM(SUM(price)) OVER (), 1) AS share
FROM sales GROUP BY city ORDER BY total DESC;
SELECT id, COUNT(*) FILTER (WHERE price > 5) OVER () AS dear FROM sales WHERE id < 3;
```

```text
id | city | price | place | of_city
---+------+-------+-------+--------
 1 | Rio  |    10 |     1 |      10
 2 | Rio  |  NULL |     2 |      10
 3 | Sao  |     7 |     1 |      14
 4 | NULL |     3 |     1 |       3
 5 | Sao  |     7 |     2 |      14
(5 rows)
id | price | more | moving
---+-------+------+-------
 1 |    10 | NULL |   10.0
 2 |  NULL | NULL |   10.0
 3 |     7 | NULL |    7.0
 4 |     3 |   -4 |    5.0
 5 |     7 |    4 |    5.0
(5 rows)
city | total | share
-----+-------+------
Sao  |    14 |  51.9
Rio  |    10 |  37.0
NULL |     3 |  11.1
(3 rows)
id | dear
---+-----
 1 |    1
 2 |    1
(2 rows)
```

```sql
SELECT id FROM sales WHERE ROW_NUMBER() OVER (ORDER BY id) < 3;
SELECT id FROM (SELECT id, ROW_NUMBER() OVER (ORDER BY id) AS n FROM sales) WHERE n < 3;
SELECT id, note || ROW_NUMBER() OVER (ORDER BY id) FROM sales;
SELECT id, ROW_NUMBER() OVER (ORDER BY id) AS n FROM sales ORDER BY price;
SELECT SUM(DISTINCT price) OVER () FROM sales;
SELECT SUM(ROW_NUMBER() OVER ()) OVER () FROM sales;
SELECT NTILE(2) OVER (ORDER BY id) FROM sales;
```

```text
Error: Parse error: The window function ROW_NUMBER() OVER (ORDER BY id) cannot be used here
id
--
 1
 2
(2 rows)
Error: Parse error: || takes TEXT, and "ROW_NUMBER() OVER (ORDER BY id)" is INTEGER
Error: Parse error: ORDER BY price is not a column of the result, which has id, n
Error: Parse error: SELECT does not support DISTINCT in a window function
Error: Parse error: The window function SUM(ROW_NUMBER() OVER ()) OVER () is computed on another window function
Error: Parse error: Unsupported window function: NTILE
```

## JOIN

A `SELECT` can read several tables and views, put together from left to right.

- `JOIN` (or `INNER JOIN`) has the pairs of rows that the condition in `ON` is true for.
  `LEFT JOIN` has those too, and once each row on its left that goes with none, with `NULL`
  in the columns of the other table. `RIGHT JOIN` keeps the rows of the table it joins in the
  same way, and `FULL JOIN` those of both sides. `CROSS JOIN` has every pair.
- A comma is a `CROSS JOIN`: `FROM a, b WHERE b.a = a.id` has the rows of
  `FROM a JOIN b ON b.a = a.id`, and is as fast. As in SQLite, commas and `JOIN`s are read
  together from left to right, so an `ON` can name every table written before it, also one
  before a comma.
- Brackets are accepted where they change nothing: around the first tables of the `FROM`, and
  around tables after a comma or `CROSS JOIN`, as in `FROM (a JOIN b ON ...), (c CROSS JOIN d)`.
- `ON` is any [condition](#conditions-where-check) on the tables on its left and the one it joins.
- A name that several of the tables have needs the one of its table, or its alias:
  `The name 'id' is ambiguous`. A table that is read twice needs an alias.
- `*` has the columns of all the tables, and `t.*` those of one. A column of the result is
  called as it is in its table. When two would have the same name, both have the one of
  their table before it, such as `people.name`.
- Rows come in the order of the first table, and then in that of the next.
- The tables are put together in the order that costs the least, as far as is known of how
  many rows they have, and the rows still come in the order above. Columns that have to be
  equal, in an `ON` or in the `WHERE`, are looked up: in an index, such as that of a
  `PRIMARY KEY`, or in a table of the rows that is made for the statement.
  [`EXPLAIN QUERY PLAN`](#explain-query-plan) tells the order and the way. So is a column that
  has to be equal to what is computed from the tables before it, as in
  `ON p.id = o.id % 100 + 1`. Other conditions are tested for every pair of rows.
- What a `WHERE` says of the tables that are already put together is tested before the next
  one is joined, so the rows it leaves out are joined with nothing: in
  `FROM a JOIN b ON ... WHERE a.n = 1 AND b.s = 'x'`, only the rows of `a` with that `n` are
  joined. This is for the parts of a `WHERE`, between its `AND`s, that cannot fail, such as
  comparisons, `LIKE`, `IN`, `BETWEEN` and `IS NULL` of columns and values, and a division by a
  number that is written and is neither 0 nor -1. A part that can fail, such as `a / b = 1`, is
  tested for the rows that it is written for: the rows and the errors are the same as if all
  of the `WHERE` were tested after all the joins.
- Refused, each with its name: `NATURAL JOIN`, `USING`, `JOIN` without `ON`, `rowid`, `JOIN` in
  `DELETE`, and brackets that change which rows there are, as in
  `a LEFT JOIN (b JOIN c ON ...) ON ...`. The error says what to write instead: a subquery.

```sql
CREATE TABLE cities (id INT PRIMARY KEY, name TEXT);
CREATE TABLE people (id INT PRIMARY KEY, name TEXT, city INT REFERENCES cities (id));
INSERT INTO cities VALUES (1, 'Rio'), (2, 'Porto'), (3, 'Faro');
INSERT INTO people VALUES (1, 'Ann', 1), (2, 'Bob', 2), (3, 'Cy', NULL), (4, 'Di', 1);
SELECT p.name, c.name AS city FROM people AS p JOIN cities AS c ON p.city = c.id;
SELECT p.name, c.name AS city FROM people AS p, cities AS c WHERE p.city = c.id AND c.id = 1;
SELECT people.name, cities.name FROM people LEFT JOIN cities ON city = cities.id WHERE people.id > 2;
SELECT c.name, COUNT(p.id) AS people FROM cities c LEFT JOIN people p ON p.city = c.id GROUP BY c.name ORDER BY people DESC, c.name;
SELECT name FROM people JOIN cities ON city = cities.id;
SELECT people.id FROM people NATURAL JOIN cities;
SELECT j.id FROM (people p JOIN cities c ON c.id = p.city) AS j;
SELECT people.id FROM people JOIN cities ON people.name = cities.id;
```

```text
Table 'cities' created successfully
Table 'people' created successfully
3 row(s) inserted into table 'cities'
4 row(s) inserted into table 'people'
name | city
-----+------
Ann  | Rio
Bob  | Porto
Di   | Rio
(3 rows)
name | city
-----+-----
Ann  | Rio
Di   | Rio
(2 rows)
people.name | cities.name
------------+------------
Cy          | NULL
Di          | Rio
(2 rows)
name  | people
------+-------
Rio   |      2
Porto |      1
Faro  |      0
(3 rows)
Error: Parse error: The name 'name' is ambiguous
Error: Parse error: SELECT does not support NATURAL JOIN; use ON
Error: Parse error: SELECT does not support a name for parentheses in FROM
Error: Type mismatch for column 'people.name'
```

## Constraints

Column constraints, written after the type:

| Constraint | Meaning |
|------------|---------|
| `NOT NULL` | The column cannot be `NULL`. |
| `UNIQUE` | No two rows have the same non-`NULL` value. |
| `PRIMARY KEY` | `UNIQUE` and `NOT NULL` at once. A table has at most one. |
| `CHECK (condition)` | Every row must satisfy the condition, or make it unknown (see [NULL](#null-and-three-valued-logic)). The condition may name only columns of the table, and it must name at least one. |
| `DEFAULT value` | What a new row has in the column when the `INSERT` leaves it out. The value is an [expression](#expressions) without columns, of the type of the column. It is computed once, or for each row if it has `CURRENT_TIMESTAMP`, `CURRENT_DATE`, `CURRENT_TIME`, `'now'`, `RANDOM` or `RANDOMBLOB`. |
| `GENERATED ALWAYS AS (expression) STORED` or `VIRTUAL` | The database computes the column from other columns of the same row, and nothing else gives it a value (see [Generated columns](#generated-columns)). |
| `REFERENCES table (column) [ON DELETE action] [ON UPDATE action]` | Every non-`NULL` value must be a value of `column` in `table`. The types must be the same. The actions are of [foreign keys](#foreign-keys). |

All but `NOT NULL`, `DEFAULT` and `GENERATED` can be written as [table constraints](#table-constraints) too:
`PRIMARY KEY (c)`, `UNIQUE (c, ...)`, `FOREIGN KEY (c) REFERENCES t (d)` and `CHECK (condition)`.

```sql
CREATE TABLE p (id INT PRIMARY KEY, code TEXT UNIQUE, n INTEGER NOT NULL CHECK (n > 0));
INSERT INTO p VALUES (1, 'a', 5);
INSERT INTO p VALUES (1, 'b', 5);
INSERT INTO p VALUES (2, 'a', 5);
INSERT INTO p VALUES (3, 'c', 0);
INSERT INTO p VALUES (4, NULL, 1);
INSERT INTO p VALUES (NULL, 'd', 1);
INSERT INTO p VALUES (5, 'e', NULL);
CREATE TABLE c (id INT REFERENCES p (id), x INT);
INSERT INTO c VALUES (1, 1);
INSERT INTO c VALUES (99, 1);
DELETE FROM p WHERE id = 1;
SELECT * FROM p;
```

```text
Table 'p' created successfully
Data inserted into table 'p' successfully
Error: Constraint violation: PRIMARY KEY constraint failed: id
Error: Constraint violation: UNIQUE constraint failed: code
Error: Constraint violation: CHECK constraint failed: n > 0
Data inserted into table 'p' successfully
Error: Constraint violation: PRIMARY KEY constraint failed: id
Error: Constraint violation: NOT NULL constraint failed: n
Table 'c' created successfully
Data inserted into table 'c' successfully
Error: Constraint violation: FOREIGN KEY constraint failed: id references p.id
Error: Constraint violation: FOREIGN KEY constraint failed: c.id references p.id
id | code | n
---+------+--
 1 | a    | 5
 4 | NULL | 1
(2 rows)
```

- A statement that breaks a constraint changes nothing, even when only some of its
  rows break it.
- `UNIQUE` and `PRIMARY KEY` are checked on the table as the statement leaves it, so
  `UPDATE t SET id = id + 1` takes the keys 1, 2 and 3 to 2, 3 and 4. (SQLite checks them
  row by row, and refuses it.)
- Without actions, a foreign key blocks changes that would leave a child row without its
  parent: inserting a child with a missing parent, changing or deleting a referenced value,
  and dropping the parent table (`Table 'parent' cannot be dropped: child.pid references it`).
- A `NULL` in a foreign key column is allowed.
- The referenced table and column must exist when the table is created
  (`Table 'nope' not found`, `Column 'parent.nope' not found`), and the two columns must have the same type.
- Refused in a column or table definition: a name (`CONSTRAINT k`) for a constraint inside a
  column or for a `PRIMARY KEY`, `COLLATE`, `GENERATED ... AS IDENTITY`, a generated column
  that is neither `STORED` nor `VIRTUAL`, `AUTO_INCREMENT`, `ON DELETE SET DEFAULT`,
  `PRIMARY KEY` and `FOREIGN KEY` over several columns, two primary keys in one table, a
  column listed twice, and a column declared both `NULL` and `NOT NULL`.
- `CREATE TABLE IF NOT EXISTS t ...` on an existing table does nothing and prints
  `Table 't' already exists`.

Constraints are printed by `.schema` in the form that `CREATE TABLE` accepts:

```text
CREATE TABLE c6 (x INTEGER REFERENCES parent (id) CHECK (x > 0));
```

The word `DEFAULT` stands for the default of a column in `VALUES` and in `SET`, and
`INSERT INTO t DEFAULT VALUES` adds a row of nothing else. A `NULL` that is written is kept as
`NULL`. Without a default, and with `DEFAULT NULL`, it is `NULL`.

```sql
CREATE TABLE posts (id INT PRIMARY KEY, title TEXT NOT NULL DEFAULT 'Untitled', stars INT DEFAULT 0, note TEXT);
INSERT INTO posts (id) VALUES (1);
INSERT INTO posts VALUES (2, DEFAULT, NULL, 'x'), (3, 'Third', 2 + 3, DEFAULT);
ALTER TABLE posts ADD COLUMN open BOOLEAN NOT NULL DEFAULT true;
UPDATE posts SET stars = DEFAULT WHERE stars IS NULL;
SELECT * FROM posts;
.schema posts
CREATE TABLE bad (n INT DEFAULT 'x');
CREATE TABLE bad (n INT DEFAULT m, m INT);
```

```text
Table 'posts' created successfully
Data inserted into table 'posts' successfully
2 row(s) inserted into table 'posts'
Table 'posts' altered
1 row(s) updated in table 'posts'
id | title    | stars | note | open
---+----------+-------+------+-----
 1 | Untitled |     0 | NULL | true
 2 | Untitled |     0 | x    | true
 3 | Third    |     5 | NULL | true
(3 rows)
CREATE TABLE posts (id INTEGER PRIMARY KEY, title TEXT NOT NULL DEFAULT 'Untitled', stars INTEGER DEFAULT 0, note TEXT, open BOOLEAN NOT NULL DEFAULT true);
Error: Type mismatch for column 'n'
Error: Parse error: Unsupported value m: use a number, 'text' in quotes, x'..' for bytes, true or false
```

A default that is not always the same is kept as an expression, and computed for each row
that needs it. In a statement, `CURRENT_TIMESTAMP` is one time.

```sql
CREATE TABLE notes (id TEXT PRIMARY KEY DEFAULT (lower(hex(randomblob(4)))), text TEXT, made TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
INSERT INTO notes (text) VALUES ('one'), ('two');
SELECT COUNT(DISTINCT id), MIN(LENGTH(id)), COUNT(DISTINCT made) FROM notes;
.schema
CREATE TABLE bad (made TEXT CHECK (made <= CURRENT_TIMESTAMP));
```

```text
Table 'notes' created successfully
2 row(s) inserted into table 'notes'
COUNT(DISTINCT id) | MIN(LENGTH(id)) | COUNT(DISTINCT made)
-------------------+-----------------+---------------------
                 2 |               8 |                    1
(1 row)
CREATE TABLE notes (id TEXT PRIMARY KEY DEFAULT (LOWER(HEX(RANDOMBLOB(4)))), text TEXT, made TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
Error: Parse error: A CHECK cannot use CURRENT_TIMESTAMP, which is not the same each time
```

### Table constraints

After the columns, `UNIQUE` can be over several of them, and `UNIQUE`, `CHECK` and
`FOREIGN KEY` can have a name.

- Several columns are unique together: no two rows have the same values in all of them. Rows
  with `NULL` in any of them are never the same.
- The message of an error has the name of the constraint, and what it is about.
- A foreign key can point to a column that a named `UNIQUE` is about alone.
- Names are of one table, and no two of its constraints have the same.

```sql
CREATE TABLE stock (shop TEXT, item TEXT, n INT, CONSTRAINT one_each UNIQUE (shop, item), CONSTRAINT some CHECK (n > 0));
INSERT INTO stock VALUES ('Rio', 'pen', 1), ('Rio', 'ink', 2), (NULL, 'pen', 1), (NULL, 'pen', 1);
INSERT INTO stock VALUES ('Rio', 'pen', 5);
INSERT INTO stock VALUES ('Sao', 'pen', 0);
ALTER TABLE stock DROP COLUMN item;
ALTER TABLE stock DROP CONSTRAINT some, ADD CONSTRAINT few CHECK (n < 100);
.schema
```

```text
Table 'stock' created successfully
4 row(s) inserted into table 'stock'
Error: Constraint violation: UNIQUE constraint failed: one_each (shop, item)
Error: Constraint violation: CHECK constraint failed: some (n > 0)
Error: Constraint violation: Column 'stock.item' cannot be dropped: CONSTRAINT one_each UNIQUE (shop, item) names it
Table 'stock' altered
CREATE TABLE stock (shop TEXT, item TEXT, n INTEGER, CONSTRAINT one_each UNIQUE (shop, item), CONSTRAINT few CHECK (n < 100));
```

### Foreign keys

`ON DELETE` says what happens to a row when the one it points to is deleted, and `ON UPDATE`
when that one gets another value in the column.

| Action | What happens |
|--------|--------------|
| `NO ACTION`, `RESTRICT`, or none | The statement is refused. It is tested when the statement has made all its changes. |
| `CASCADE` | The row is deleted too, or gets the new value. |
| `SET NULL` | Its foreign key becomes `NULL`. |

- What follows is part of the statement: it is followed by others in turn, its constraints are
  checked, and if anything fails nothing changes. Rows that swap their keys take the rows that
  point to them along, and so do those of `UPDATE t SET id = id - 1`, where each takes the key
  that another had. (SQLite applies the actions row by row, as it changes each row, also to
  the rows that the statement goes on to delete itself.)
- A row is moved once, also where two foreign keys lead to it. One that the statement itself
  points to a key, in a table that points to itself, stays there if there is such a key when
  the statement has made its changes: `UPDATE t SET id = id - 1, up = up - 1` is what it says.
- Only the rows the statement names are counted in its message.
- `SET DEFAULT` is refused. The foreign key of a generated column can only have
  `ON DELETE CASCADE`.

```sql
CREATE TABLE teams (id INT PRIMARY KEY, name TEXT);
CREATE TABLE players (id INT PRIMARY KEY, team INT REFERENCES teams (id) ON DELETE SET NULL ON UPDATE CASCADE);
CREATE TABLE shirts (number INT, player INT REFERENCES players (id) ON DELETE CASCADE);
INSERT INTO teams VALUES (1, 'a'), (2, 'b');
INSERT INTO players VALUES (10, 1), (11, 2);
INSERT INTO shirts VALUES (7, 10), (9, 11);
UPDATE teams SET id = 5 WHERE id = 1;
DELETE FROM teams WHERE id = 2;
SELECT * FROM players;
DELETE FROM players WHERE id = 10;
SELECT * FROM shirts;
```

```text
Table 'teams' created successfully
Table 'players' created successfully
Table 'shirts' created successfully
2 row(s) inserted into table 'teams'
2 row(s) inserted into table 'players'
2 row(s) inserted into table 'shirts'
1 row(s) updated in table 'teams'
1 row(s) deleted from table 'teams'
id | team
---+-----
10 |    5
11 | NULL
(2 rows)
1 row(s) deleted from table 'players'
number | player
-------+-------
     9 |     11
(1 row)
```

### Generated columns

`column type GENERATED ALWAYS AS (expression) STORED` makes a column whose values the database
computes. `column type AS (expression) STORED` is the same. `.schema` writes the first form.
`VIRTUAL` in the place of `STORED` makes one whose values are not in the file: they are
computed when it is opened, and are otherwise the same.

- The [expression](#expressions) names columns of the same row, without the name of the
  table. It cannot name the column itself, another generated column or `rowid`, and it has
  no aggregates and no subqueries. One that names no column is the same value in every row.
- The expression has to be of the type of the column, as in `SET column = expression`: a
  whole number is kept by a `REAL` column, and `NULL` by any. Other types are refused when
  the table is created (`Type mismatch for column 'b'`).
- The column is computed when a row is inserted, and again when an `UPDATE` sets a column
  that the expression names. It is computed before the constraints are checked.
- The values are kept in the rows and, if it is `STORED`, in the file. Those are not computed
  again when the database is opened. The integrity check of the library (`FerrousDB::check_integrity`) and
  of the GUI tells a row that has another value, and `UPDATE t SET column = DEFAULT`
  computes it again.
- Giving it a value is refused, in `INSERT` and in `UPDATE`, even when the value is `NULL`
  (`Column 'risk_level' is generated and cannot be given a value`). The word `DEFAULT` is
  accepted in its place and stands for what is computed.
- `INSERT INTO t VALUES (...)` without a list of columns has a value for every column of the
  table, so `DEFAULT` is written for a generated one.
- `INSERT ... SELECT` needs a list of target columns that omits generated columns.
- If the expression has no value for a row, as in a division by zero, the statement fails
  and changes nothing (`Column 'per_point' cannot be generated: 100 / 0 divides by zero`).
- It can have `NOT NULL`, `UNIQUE`, `PRIMARY KEY`, `CHECK` and `REFERENCES`, be pointed to by
  a foreign key and have an index. All of them are about the computed value.
- Refused: an expression with neither `STORED` nor `VIRTUAL` after it, which some databases
  read as one and others as the other; a `DEFAULT` on the same column; two `GENERATED`
  on one column; `GENERATED ... AS IDENTITY`.

```sql
CREATE TABLE r (id INT PRIMARY KEY, risk_score INT, risk_level VARCHAR(10) GENERATED ALWAYS AS (CASE WHEN risk_score >= 90 THEN 'critical' WHEN risk_score >= 70 THEN 'high' WHEN risk_score >= 40 THEN 'medium' ELSE 'low' END) STORED);
INSERT INTO r (id, risk_score) VALUES (1, 95), (2, 70), (3, 40), (4, 0);
INSERT INTO r VALUES (5, NULL, DEFAULT);
SELECT * FROM r;
INSERT INTO r VALUES (6, 50, 'high');
UPDATE r SET risk_level = 'low';
ALTER TABLE r ADD COLUMN per_point INT AS (100 / risk_score) STORED;
UPDATE r SET risk_score = 75 WHERE id = 4;
ALTER TABLE r DROP COLUMN risk_score;
ALTER TABLE r RENAME COLUMN risk_score TO score, ADD COLUMN twice INT AS (score * 2) STORED;
SELECT * FROM r WHERE id >= 4;
.schema r
CREATE TABLE bad (a INT, b INT GENERATED ALWAYS AS (a + 1));
CREATE TABLE bad (a INT, b TEXT GENERATED ALWAYS AS (a + 1) STORED);
CREATE TABLE bad (a INT, b INT AS (a) STORED, c INT AS (b) STORED);
```

```text
Table 'r' created successfully
4 row(s) inserted into table 'r'
Data inserted into table 'r' successfully
id | risk_score | risk_level
---+------------+-----------
 1 |         95 | critical
 2 |         70 | high
 3 |         40 | medium
 4 |          0 | low
 5 |       NULL | low
(5 rows)
Error: Constraint violation: Column 'risk_level' is generated and cannot be given a value
Error: Constraint violation: Column 'risk_level' is generated and cannot be given a value
Error: Evaluation error: Column 'per_point' cannot be generated: 100 / 0 divides by zero
1 row(s) updated in table 'r'
Error: Constraint violation: Column 'r.risk_score' cannot be dropped: risk_level is generated from it
Table 'r' altered
id | score | risk_level | twice
---+-------+------------+------
 4 |    75 | high       |   150
 5 |  NULL | low        |  NULL
(2 rows)
CREATE TABLE r (id INTEGER PRIMARY KEY, score INTEGER, risk_level TEXT GENERATED ALWAYS AS (CASE WHEN score >= 90 THEN 'critical' WHEN score >= 70 THEN 'high' WHEN score >= 40 THEN 'medium' ELSE 'low' END) STORED, twice INTEGER GENERATED ALWAYS AS (score * 2) STORED);
Error: Parse error: GENERATED ALWAYS AS (a + 1) on column b is not supported: write STORED or VIRTUAL after the expression
Error: Type mismatch for column 'b'
Error: Parse error: Column 'c' cannot be generated from 'b', which is generated too
```

## Changing a table

```text
ALTER TABLE name change, ...
```

| Change | What it does |
|--------|--------------|
| `RENAME TO name` | Gives the table another name. |
| `RENAME [COLUMN] name TO name` | Gives a column another name. |
| `ADD [COLUMN] definition [FIRST \| AFTER column]` | Adds a column, at the end unless a place is given. The rows get its `DEFAULT` or, without one, `NULL`. A [generated column](#generated-columns) is computed for them. |
| `DROP [COLUMN] name` | Removes a column, with its values, the indexes on it alone and the constraints that name it alone. |
| `MODIFY [COLUMN] definition [FIRST \| AFTER column]` | Gives the column of that name the type and the constraints written, in place of those it has. |
| `ADD CONSTRAINT name constraint`, `ADD UNIQUE (column, column, ...)` | Adds a [table constraint](#table-constraints). One without a name that is about one column is part of that column, and is for `MODIFY`. |
| `DROP CONSTRAINT name` | Removes the table constraint of that name. |

- The changes are made one after the other, each seeing the names the ones before
  it gave, and all of them or none. What they leave is checked at the end.
- `MODIFY` takes the whole definition. A constraint that is not written is gone,
  which is how one is removed: `MODIFY COLUMN age INT` leaves `age` with no constraint.
- Foreign keys, conditions, the expressions of generated columns and indexes follow the
  new name of a table or a column.
- `MODIFY` to another type converts the values: any value but a blob to `TEXT`, a text or
  a `REAL` that is a whole number to `INTEGER`, a text that is a number or a whole number
  to `REAL`, and `true` or `false` to `BOOLEAN`. If one value cannot be converted without
  losing something, nothing changes (`Type mismatch for column 'n'`).
- What is new is tested on the rows there are. So `ADD COLUMN x INT NOT NULL` fails
  if the table has rows, and `ADD COLUMN x INT NOT NULL DEFAULT 0` does not. The `DEFAULT` that
  `MODIFY` gives a column is for the rows to come: those there are keep what they have.
- A generated column is computed again for every row when `MODIFY` gives it another
  definition, and when a column its expression names is given another type. If the
  expression is not of the type of the column anymore, or a row cannot be computed or
  breaks a constraint with its new value, nothing changes.
- `MODIFY` without `GENERATED` makes a generated column one like the others, with the
  values it has. `MODIFY` with `GENERATED` on a column that was not generated replaces
  its values by what is computed.
- A column cannot be dropped while a foreign key points to it, while a constraint or an index
  names it together with another column, or while a generated column is made from it
  (`Column 'r.risk_score' cannot be dropped: risk_level is generated from it`), unless that
  one is dropped or given another expression in the same statement. Nor can it lose its
  `UNIQUE` or `PRIMARY KEY`, or change type, while the foreign key of another table points
  to it.
- A table may keep only generated columns after `DROP COLUMN` when their expressions still
  resolve. SQLite requires at least one non-generated column.
- No change is made that would leave a view that cannot be read (see [Views](#views)) or a
  trigger that cannot be fired, nor one that gives another name to a column a trigger names.
- Refused: any other change, such as `ALTER COLUMN` and `CHANGE COLUMN`, and `IF EXISTS`,
  `IF NOT EXISTS`, `ONLY` and `CASCADE`. `MODIFY COLUMN` adds and removes the constraints of
  a column.

```sql
CREATE TABLE t (id INT PRIMARY KEY, n TEXT, CHECK (n <> 'x'));
INSERT INTO t VALUES (1, '10'), (2, NULL);
ALTER TABLE t RENAME COLUMN n TO size, ADD COLUMN note TEXT AFTER id;
ALTER TABLE t MODIFY COLUMN size INT CHECK (size > 0);
SELECT * FROM t;
ALTER TABLE t ADD COLUMN x INT NOT NULL;
ALTER TABLE t DROP COLUMN note, RENAME TO u;
.schema
```

```text
Table 't' created successfully
2 row(s) inserted into table 't'
Table 't' altered
Table 't' altered
id | note | size
---+------+-----
 1 | NULL |   10
 2 | NULL | NULL
(2 rows)
Error: Constraint violation: NOT NULL constraint failed: x
Table 't' altered
CREATE TABLE u (id INTEGER PRIMARY KEY, size INTEGER CHECK (size > 0));
```

## Indexes

```sql
CREATE TABLE t (a INT, b TEXT);
CREATE INDEX ON t (a);
CREATE INDEX byb ON t USING HASH (b);
CREATE INDEX ON t (a, b);
CREATE INDEX recent ON t (a DESC) WHERE b IS NOT NULL;
CREATE INDEX lower_b ON t (lower(b), (a + 1) DESC);
CREATE INDEX same ON t (a, b);
CREATE INDEX ON t (upper(b));
.indexes
```

```text
Table 't' created successfully
Index 't_a' created on t.a
Index 'byb' created on t.b
Index 't_a_b' created on t (a, b)
Index 'recent' created on t (a DESC) WHERE b IS NOT NULL
Index 'lower_b' created on t (LOWER(b), (a + 1) DESC)
Error: Parse error: Table 't' already has an index on (a, b), 't_a_b'
Error: Parse error: An index on an expression needs a name
byb on t USING HASH (b)
lower_b on t (LOWER(b), (a + 1) DESC)
recent on t (a DESC) WHERE b IS NOT NULL
t_a on t (a)
t_a_b on t (a, b)
```

- An index is on one key or more. A key is a column or an [expression](#expressions) on
  columns of the row, in ascending order or, with `DESC`, in descending. What is not a call
  needs brackets, as in `((a + 1))`.
- With `WHERE`, it is only of the rows that the [condition](#conditions-where-check) is true for.
- `USING BTREE` is the default. `USING HASH` is of one column, and keeps equality only.
- Without a name the index is called `<table>_<column>`, with all its columns. One on an
  expression needs a name.
- A table does not have two indexes on the same. A second `CREATE INDEX` on the same column
  fails with `Column a of table 't' already has an index, 't_a'`. A [unique one](#unique-indexes)
  can be made where there is one that is not.
- A row that an expression of an index has no value for is refused, as in a division by zero
  (`Index 'i' has no place for a row: 100 / 0 divides by zero`).
- An index cannot name `rowid`, nor use `CURRENT_TIMESTAMP`, `CURRENT_DATE`, `CURRENT_TIME`, `'now'`, `RANDOM` or `RANDOMBLOB`.
- `CREATE INDEX IF NOT EXISTS name ...` prints `Index 'name' already exists` when it exists.
- `DROP TABLE` drops the table's indexes too.
- `INSERT`, `UPDATE` and `DELETE` keep the indexes up to date.
- A `PRIMARY KEY` and each `UNIQUE`, of one column or of several, have an index of their own.
  `.indexes` does not list it, and it is not in the file: it is made again from the rows when
  the file is opened. Checking the key, and the foreign keys that point to it, reads it and not
  every row, so a row takes as long to add however many there are. A row with `NULL` in a
  column of the key is in none of its indexes. The index of a key of one column is used as any
  other index of the column.
- An index on one column and of all the rows is used in three ways. A [`JOIN`](#join) of two
  tables by one column of each finds with it the rows of the table it joins, when that table
  has many times the rows of the other, some twenty or more: asking the index for each row
  then costs less than reading the table. A `WHERE` that says what the column is equal to, or
  between which values it is, reads only those rows, and not the whole table: `n = 1`,
  `n IN (1, 2)`, `n > 1`, `n BETWEEN 1 AND 5`, `n >= 1 AND n < 5`, `n = 1 AND name LIKE 'a%'`.
  Of several such parts, it reads the one with the fewest rows. And an `ORDER BY` whose first
  key is the column, with a `LIMIT`, reads the rows in the order of the index until it has
  enough, instead of sorting them all.
- A `WHERE` reads an index in `UPDATE` and `DELETE`, and in a `SELECT` of one table,
  with values of the type of the column or numbers that are exactly one of them (`2` for a
  `REAL`, `2.0` for an `INTEGER`), and when no part of the `WHERE` can fail as a division can.
  Only a `BTREE` index answers about bounds and order; a `HASH` one answers `=` and `IN`.
- A `SELECT` that joins three tables or more, or two by more than one column of each, or that
  reads a [view](#views), asks no index. It reads every row of its tables once, and looks up
  the rows of a table that is joined by its columns in a table of them made for the
  statement.
- An `ORDER BY` reads an index when the `SELECT` reads one table, has no `GROUP BY`, `DISTINCT`
  or aggregate, has no key or part of its `WHERE` that can fail, and has no index of another
  column for its `WHERE`.
- Any other `WHERE` reads every row, such as `n <> 1`, `n = 1 OR m = 2` and `n + 0 = 1`. The
  result is the same with and without an index. Only a [unique index](#unique-indexes) is
  also a constraint.
  [`EXPLAIN QUERY PLAN`](#explain-query-plan) tells which index a `SELECT` reads.
- `DROP INDEX nope` fails with `Index on 'nope' not found`. The wording says "on" although the name given is the index's name.

### Unique indexes

```sql
CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT, team TEXT, active INTEGER);
INSERT INTO users VALUES (1, 'ana@x.org', 'red', 1), (2, NULL, 'red', 0), (3, NULL, 'blue', 1);
CREATE UNIQUE INDEX one_email ON users (LOWER(email));
CREATE UNIQUE INDEX one_active ON users (team) WHERE active = 1;
INSERT INTO users VALUES (4, 'ANA@x.org', NULL, 0);
UPDATE users SET active = 1 WHERE id = 2;
INSERT INTO users VALUES (5, NULL, 'red', 0);
CREATE UNIQUE INDEX one_team ON users (team);
SELECT sql FROM sqlite_schema WHERE type = 'index';
```

```text
Table 'users' created successfully
3 row(s) inserted into table 'users'
Index 'one_email' created on users (LOWER(email))
Index 'one_active' created on users (team) WHERE active = 1
Error: Constraint violation: UNIQUE constraint failed: one_email
Error: Constraint violation: UNIQUE constraint failed: one_active
Data inserted into table 'users' successfully
Error: Constraint violation: UNIQUE constraint failed: one_team
sql
---------------------------------------------------------------
CREATE UNIQUE INDEX one_active ON users (team) WHERE active = 1
CREATE UNIQUE INDEX one_email ON users (LOWER(email))
(2 rows)
```

- With `UNIQUE`, a statement that would leave two rows with the same in the index fails, and
  the error has the name of the index. It is checked after the statement has changed all its
  rows, so `UPDATE t SET n = n + 1` is fine where each row takes the value of the next.
- What is compared is all the keys of the index, with the value that each expression gives.
  `DESC` and `USING HASH` make no difference. A row with a `NULL` in any of the keys repeats
  no other.
- With `WHERE`, only the rows that the condition is true for are compared. A row that comes to
  follow it is compared then, as by the `UPDATE` above.
- `CREATE UNIQUE INDEX` fails, and makes no index, where two rows already have the same. So
  does an `ALTER TABLE` that would leave two that do, as when a column changes to a type in
  which two values are the same.
- `sqlite_schema`, `PRAGMA index_list` and `.indexes` tell which indexes are unique.
- A [merge](#merging-a-branch) brings an index that a branch made unique only if no value
  repeats in it once the rows are merged.
- Up to version 0.1.1-alpha.3, `FerrousDB`, the library's engine in memory, which the desktop
  app uses, did not enforce them, and wrote them to the file as indexes that are not unique.
  So in a file that it saved, an index made with `CREATE UNIQUE INDEX` may refuse nothing:
  the file is opened, and nothing in it tells that the index was to be unique. `DROP INDEX`
  and `CREATE UNIQUE INDEX` make it again, if no value repeats by then.
- No statement leaves values that repeat in a unique index, but a program that changes
  `FerrousDB::indexes` itself can. A file with one is opened, and all its rows are read.
  `PRAGMA integrity_check` gives `RepeatedInIndex("name")`, and `check_integrity` in the
  library also which rows. A row that repeats another cannot be changed, in any column, unless
  the change ends the repeat, and `ALTER TABLE` of the table and `VACUUM` fail too. All are
  accepted once the rows have different values, all but one are deleted, or the index is dropped.

## EXPLAIN QUERY PLAN

```sql
CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT, email TEXT UNIQUE);
CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER REFERENCES customers (id), total REAL, status TEXT);
CREATE TABLE items (order_id INTEGER, line INTEGER, qty INTEGER);
CREATE INDEX orders_customer ON orders (customer);
CREATE INDEX orders_total ON orders (total);
CREATE INDEX items_line ON items (order_id, line);
CREATE VIEW big AS SELECT id, customer, total FROM orders WHERE total > 100;
EXPLAIN QUERY PLAN SELECT * FROM orders WHERE id = 2;
EXPLAIN QUERY PLAN SELECT * FROM orders WHERE total BETWEEN 100 AND 200 AND status = 'new';
EXPLAIN QUERY PLAN SELECT * FROM items WHERE order_id = 2 AND line > 1;
EXPLAIN QUERY PLAN SELECT COUNT(*) FROM orders;
EXPLAIN QUERY PLAN SELECT COUNT(*) FROM orders WHERE customer = 2;
EXPLAIN QUERY PLAN SELECT id, total FROM orders ORDER BY total DESC LIMIT 10;
EXPLAIN QUERY PLAN SELECT status FROM orders ORDER BY status;
EXPLAIN QUERY PLAN SELECT c.name, o.total FROM orders AS o JOIN customers AS c ON c.id = o.customer WHERE o.status = 'new';
EXPLAIN QUERY PLAN SELECT c.name, i.qty FROM orders AS o JOIN customers AS c ON c.id = o.customer JOIN items AS i ON i.order_id = o.id;
EXPLAIN QUERY PLAN SELECT * FROM big WHERE customer = 2;
EXPLAIN SELECT 1;
```

```text
Table 'customers' created successfully
Table 'orders' created successfully
Table 'items' created successfully
Index 'orders_customer' created on orders.customer
Index 'orders_total' created on orders.total
Index 'items_line' created on items (order_id, line)
View 'big' created
id | parent | detail
---+--------+-----------------------------------------
 1 |      0 | SEARCH orders USING PRIMARY KEY (id = ?)
(1 row)
id | parent | detail
---+--------+-------------------------------------------------------------------
 1 |      0 | SEARCH orders USING INDEX orders_total (total >= ? AND total <= ?)
(1 row)
id | parent | detail
---+--------+----------------------------------------------------------------
 1 |      0 | SEARCH items USING INDEX items_line (order_id = ? AND line > ?)
(1 row)
id | parent | detail
---+--------+---------------------------
 1 |      0 | STORED ROW COUNT OF orders
(1 row)
id | parent | detail
---+--------+-------------------------------------------------------------------------------
 1 |      0 | SEARCH orders USING INDEX orders_customer (customer = ?), COUNTING ITS ENTRIES
(1 row)
id | parent | detail
---+--------+-------------------------------------------------------
 1 |      0 | SCAN orders USING INDEX orders_total, IN REVERSE ORDER
(1 row)
id | parent | detail
---+--------+------------------
 1 |      0 | SCAN orders
 2 |      0 | SORT FOR ORDER BY
(2 rows)
id | parent | detail
---+--------+-------------------------------------------------
 1 |      0 | SCAN orders AS o
 2 |      0 | SEARCH customers AS c USING PRIMARY KEY (id = ?)
(2 rows)
id | parent | detail
---+--------+--------------------------------------------------------
 1 |      0 | SCAN orders AS o
 2 |      0 | SEARCH customers AS c USING PRIMARY KEY (id = ?)
 3 |      0 | SEARCH items AS i USING INDEX items_line (order_id = ?)
(3 rows)
id | parent | detail
---+--------+--------------
 1 |      0 | SCAN VIEW big
 2 |      1 | SCAN orders
(2 rows)
Error: Parse error: EXPLAIN is supported only as EXPLAIN QUERY PLAN, of a SELECT
```

- `EXPLAIN QUERY PLAN` before a `SELECT` gives the steps the `SELECT` takes to read the tables and
  views it reads, without running it. Each step is a row, with its `id`, the `id` of the step
  it is a part of or 0, and its `detail`. A view is read as a part of the step that reads it,
  by the steps of its own `SELECT`.
- The words are close to those of SQLite, and not the same:
  - `SCAN t`: every row of `t` is read. `SCAN VIEW v`: every row that the view gives.
  - `SEARCH t USING INDEX i (a = ?)`: the index `i` finds the rows with a value of `a`, or with
    one of several, `(a IN (?, ?))`, or within bounds, `(a > ? AND a <= ?)`. Of an index of
    several columns, the first ones are each equal to a value and the one after them may be
    within bounds: `(a = ? AND b > ?)`. `USING PRIMARY KEY` and `USING UNIQUE KEY` are the
    indexes of the [keys](#indexes). Values are written `?`.
  - `SCAN t USING INDEX i`: the index has all that is asked of the table, and is read in its
    place, as for `SELECT total, COUNT(*) FROM orders GROUP BY total` once there are 256 rows.
  - `, COUNTING ITS ENTRIES`: a `COUNT(*)` whose `WHERE` the index answers whole counts what
    the index has, and reads no row of the table.
  - `STORED ROW COUNT OF t`: a `COUNT(*)` of a whole table reads no row either. The number of
    its rows is kept with the table.
  - `, IN ORDER` and `, IN REVERSE ORDER`: the rows are read in the order of the index for an
    `ORDER BY`, until there are as many as its `LIMIT` and `OFFSET` need. It can come after a
    `SEARCH` too: `SELECT * FROM orders WHERE id >= 777 ORDER BY id LIMIT 10` starts at 777.
    If a limit cuts through a tie on the first column of a composite index, the engine
    checks all entries with that value to keep the earliest rows in insertion order.
  - `SEARCH t USING A HASH TABLE OF ITS ROWS (a = ?)`: a `JOIN` finds the rows of `t` by its
    columns in a table of all its rows made for the statement, and asks no index.
  - `SEARCH t USING FULLTEXT INDEX i`: a `WHERE` with `FTS_MATCH` reads the rows that the
    full-text index finds. `SEARCH t USING VECTOR INDEX i, FOR THE NEAREST ROWS`: an
    `ORDER BY` of a distance, with a `LIMIT`, reads the rows that the vector index finds.
  - `SORT FOR ORDER BY`: the rows are sorted. `ONE ROW, OF NO TABLE`: a `SELECT` without `FROM`.
- The steps are those of the plan that runs the `SELECT`, not of another reckoning. The index
  that a `WHERE` reads, the order that tables are joined in, and whether a `JOIN` asks an index
  or makes a table of the rows, are told by how many rows the tables have and by what `ANALYZE` counted of them
  if it was run, so a plan can change as the rows do. When two indexes of a table start with the same
  column and either would do, which of them is read is not told by the statement.
- A `SELECT` of one table, and a join of up to 64 tables, are read from the file as their steps
  say, in the order that the steps are listed. Any other `SELECT` is run on copies of the tables
  it reads, which have no index: one that reads a view or `sqlite_schema`, a join of more
  tables, and a `LEFT JOIN` whose `ON` can fail. Every row of each of its tables is read once,
  and the rows of a table that is joined by its columns are looked up in a table of them.
- A query with `WITH`, a subquery in `FROM` or a recursion has no steps of its own here
  (`EXPLAIN QUERY PLAN` is of one `SELECT`), and is run in the same ways: what it makes stays in
  memory, and the tables of the database that are joined with it are read from the file by
  their indexes. They are copied where an `=` between two tables comes after a part of the
  `WHERE` that can fail, and where a column of what was made has values of several types.
- It takes [parameters](#parameters) as a `SELECT` does, and changes nothing. A `SELECT` that
  is wrong, as one that names a column there is not, fails in it the same way.
- No row is read for it, of a table or of a view, so a view that fails when it is read does
  not make it fail.
- A `FerrousDB`, the database of the library that is whole in memory, reads its tables in its
  own way and tells its own steps. An index of one column answers its `JOIN`s of any number of
  tables and the first table of a view. `SCAN t FOR NULL IN a` is a step of it: before the rows
  in the order of an index, every row is read for those without a value in `a`, which come
  first in ascending order and are in no index. A view in a `JOIN` may be asked only for the
  rows that go with the values of another view before it, if those are few ([Views](#views));
  its plan, which does not read those values, leaves that out, and the view may read fewer
  rows than it says.
- Refused: `EXPLAIN` without `QUERY PLAN`, and `EXPLAIN QUERY PLAN` of anything but a `SELECT`.

## Triggers

A trigger has statements that are run for each row that another statement inserts, updates or
deletes in a table.

```text
CREATE TRIGGER [IF NOT EXISTS] name
AFTER INSERT | DELETE | UPDATE [OF column, ...] ON table
[FOR EACH ROW]
[WHEN condition]
BEGIN
  statement;
  ...
END
```

```sql
CREATE TABLE items (id INT PRIMARY KEY, price INT, version INT DEFAULT 1);
CREATE TABLE log (id INT, was INT, is_now INT);
CREATE TRIGGER next_version AFTER UPDATE ON items FOR EACH ROW WHEN NEW.version = OLD.version
BEGIN
  UPDATE items SET version = OLD.version + 1 WHERE id = NEW.id;
END;
CREATE TRIGGER logged AFTER UPDATE OF price ON items BEGIN INSERT INTO log VALUES (NEW.id, OLD.price, NEW.price); END;
INSERT INTO items (id, price) VALUES (1, 10), (2, 20);
UPDATE items SET price = price + 1;
UPDATE items SET price = 5 WHERE id = 1;
SELECT * FROM items;
SELECT * FROM log;
CREATE TRIGGER small AFTER INSERT ON log WHEN NEW.is_now < 0 BEGIN INSERT INTO log VALUES (1 / 0, 0, 0); END;
UPDATE items SET price = -1 WHERE id = 2;
DROP TABLE log;
CREATE TRIGGER bad BEFORE INSERT ON items BEGIN DELETE FROM log; END;
```

```text
Table 'items' created successfully
Table 'log' created successfully
Trigger 'next_version' created
Trigger 'logged' created
2 row(s) inserted into table 'items'
2 row(s) updated in table 'items'
1 row(s) updated in table 'items'
id | price | version
---+-------+--------
 1 |     5 |       3
 2 |    21 |       2
(2 rows)
id | was | is_now
---+-----+-------
 1 |  10 |     11
 2 |  20 |     21
 1 |  11 |      5
(3 rows)
Trigger 'small' created
Error: Evaluation error: 1 / 0 divides by zero (in trigger 'small') (in trigger 'logged')
Error: Constraint violation: Table 'log' cannot be dropped: trigger 'logged' uses it
Error: Parse error: A BEFORE trigger is not supported
```

- `NEW.column` and `OLD.column` are what the row has after and before the statement. An
  `INSERT` has no `OLD`, and a `DELETE` no `NEW`. In the `WHEN` there are no other columns.
- The statements are `INSERT`, `UPDATE` and `DELETE`, each ended by `;`.
  `INSERT ... SELECT` is refused inside a trigger body.
- Triggers are fired when the statement has made all its changes, those of foreign keys
  included, and its constraints were checked. So the statements of a trigger see all the rows
  as they were left. (SQLite fires them after each row.)
- Those of one row are fired in the order of their names, and the rows fire them in the order
  they were inserted. (SQLite fires the trigger made last first, and goes through the rows by
  rowid or by an index.) Rows that a foreign key changes fire them too.
- A trigger is not fired by what it does itself, directly or through others. Triggers fire
  one another up to 16 deep.
- `UPDATE OF a` is fired when the statement sets `a`, also to the value that it had.
- What a trigger does is part of the statement. If it fails, nothing of the statement is left,
  and the message ends with the name of the trigger.
- FerrousDB checks foreign keys after each statement in the trigger. SQLite can check them at
  the end of the outer statement. An insert in a trigger therefore needs its parent to exist
  before the trigger moves to its next statement.
- What a trigger names has to be there, and of types that make sense, when it is created. A
  table it uses cannot be dropped or renamed afterwards, nor a column of it dropped, renamed or
  changed to a type that it cannot work with. The triggers of a table go with it.
- Each row a trigger is fired for runs its statements. One that finds its row with
  `WHERE id = NEW.id` reads every row of the table, unless `id` has an [index](#indexes) or is
  a key, and then takes a time that grows with the square of the rows: 1.0 s for 10,000 of
  10,000 rows without an index and 0.2 s with one, in a test.
- Refused: `BEFORE`, `INSTEAD OF`, `FOR EACH STATEMENT`, several events, `TEMPORARY`,
  `OR REPLACE`, `SELECT` (and so `RAISE`) in the body, [subqueries](#subqueries) and
  parameters. A trigger is refused whole: the statements between its `BEGIN` and its `END;` are
  not run by themselves.

## Views

A view is a `SELECT` with a name, which can be read wherever a table can.

```sql
CREATE VIEW cheap (what, cost) AS SELECT name, price FROM p WHERE price < 9.8;
SELECT * FROM cheap ORDER BY cost DESC;
DELETE FROM cheap;
ALTER TABLE p RENAME COLUMN price TO cost;
.schema
```

```text
View 'cheap' created
what | cost
-----+-----
book | 9.75
pen  |  2.5
(2 rows)
Error: Parse error: 'cheap' is a view, not a table
Error: Constraint violation: Table 'p' cannot be changed like this: view 'cheap' uses what it has
CREATE TABLE p (name TEXT, price REAL, photo BLOB);
CREATE TABLE v (a TEXT, n INTEGER, b BOOLEAN NOT NULL);
CREATE VIEW cheap (what, cost) AS SELECT "name", price FROM p WHERE price < 9.8;
```

- What it shows is worked out each time it is read, from the rows there are.
- The defining query can use CTEs, derived tables and subqueries, including correlated
  subqueries wherever the same query is supported outside a view.
- It makes no more rows than the statement that reads it wants, where it can tell. The parts of a
  `WHERE` or an `ON` that name only its columns are tested on the rows it is made of, before they
  are joined, sorted or grouped: `SELECT * FROM cheap WHERE what = 'pen'` computes nothing of
  the rows of `p` with another name.
  So are the values that a column of it has to be equal to in a `JOIN`, if they are 32 or fewer.
  The rows of the tables of a view are all read for that, and no index is asked, but in a
  `FerrousDB`, which is whole in memory and may ask an index of a table for them.
  Columns that the statement does not name are not computed. With a `LIMIT`, and no `WHERE`,
  `ORDER BY`, `DISTINCT` or groups, it stops at the last row of that.
- The rows and the errors are the same as if it made them all. So nothing is left out where
  something may fail for a row, as arithmetic, `CAST`, `SUM` and `AVG` may, be it in the view or
  in the `WHERE` and the `ON`s that read it. `10 / n` in a view fails for a row where `n` is 0,
  whatever rows are asked for. Nor are rows left out of a view with a `LIMIT` or an `OFFSET`, or by
  columns of a view with `GROUP BY` that are not made of what it groups by.
- The names of its columns are those of the `SELECT`, or the ones listed after its name.
  No two can be the same. Their types are those of what is selected.
  FerrousDB requires a type for each view column. Give an untyped expression such as `NULL`
  a type with `CAST(NULL AS INTEGER)`. SQLite accepts the untyped expression.
- Views and tables share their names. A view can be made of another view, up to 32 deep.
- Its rows are not changed through it, it has no indexes and no `rowid`, and no foreign key can point to it.
- A table, a column or a view that a view needs cannot be dropped, renamed or changed
  to a type it cannot work with. Drop the view first, or make it again afterwards.
  Nor can a column called `rowid` come to a table, or go, when a view of it has that name.
- The `SELECT` is kept as the database writes it, without comments.

## Transactions

```sql
CREATE TABLE t (a INT UNIQUE);
BEGIN;
INSERT INTO t VALUES (1);
INSERT INTO t VALUES (1);
INSERT INTO t VALUES (2);
SELECT * FROM t ORDER BY a;
ROLLBACK;
SELECT * FROM t;
BEGIN;
INSERT INTO t VALUES (3);
COMMIT;
BEGIN;
INSERT INTO t VALUES (4);
```

```text
Table 't' created successfully
Transaction started
Data inserted into table 't' successfully
Error: Constraint violation: UNIQUE constraint failed: a
Data inserted into table 't' successfully
a
-
1
2
(2 rows)
Transaction rolled back
a
-
(0 rows)
Transaction started
Data inserted into table 't' successfully
Transaction committed
Transaction started
Data inserted into table 't' successfully
Warning: the transaction was not committed, so it was rolled back
```

- Between `BEGIN` and `COMMIT` the changes are seen by the session but not written to the file. `COMMIT` writes them all at once; `ROLLBACK` drops them.
- A statement that fails inside a transaction undoes only itself. The transaction goes on (the second `INSERT` above).
- Create, alter and drop statements are part of the transaction too: `CREATE TABLE`, `ALTER TABLE`, `DROP TABLE` and `CREATE INDEX` are rolled back by `ROLLBACK`.
- One transaction at a time: `BEGIN` inside a transaction fails with `Parse error: A transaction is already open`.
- `COMMIT` or `ROLLBACK` without an open transaction fails with `There is no transaction to COMMIT` (or `ROLLBACK`).
- If `COMMIT` cannot write the file, it fails (for example `IO error: Permission denied (os error 13)`), and the transaction ends: its changes are undone, and the next statement is outside of it. When only the last wait for the disk fails, the changes may be there, all of them. In the library, the `FerrousDB` of the desktop app keeps the transaction open instead, and it can be committed again or rolled back.
- When the REPL ends with a transaction open, the transaction is rolled back and the REPL prints a warning. With `--command` the same is an error and the exit status is 1.
- A process that is killed while a transaction is open loses the transaction. The file keeps the state from before it opened.
- Outside a transaction every change is its own transaction and is saved before the statement reports success.

### Savepoints

- `SAVEPOINT name` marks the current state of the database. If no transaction is open, it starts one. Names can be quoted and are matched without regard to ASCII case. If a name is used more than once, `ROLLBACK TO` and `RELEASE` act on the most recent match.
- `ROLLBACK [TRANSACTION] TO [SAVEPOINT] name` restores the state at that savepoint, including schema and rows. The transaction and the named savepoint stay open, and newer savepoints are discarded.
- `RELEASE [SAVEPOINT] name` removes the named savepoint and any newer ones, keeping their changes in the transaction. Releasing the savepoint that started an implicit transaction commits it. If the write fails, the transaction ends as with `COMMIT`.
- An unknown savepoint name is an error and leaves the transaction as it was. A plain `COMMIT` or `ROLLBACK` ends the whole transaction and clears its savepoints.
- A `FerrousDB::transaction` closure can create, roll back to and release savepoints. The closure's result still determines whether the transaction commits or rolls back.

Each savepoint copies the full database contents in memory, including indexes, views and triggers. The first savepoint of an implicit transaction shares its copy with the transaction. Rolling back to a savepoint copies its contents again so the same savepoint can be used for another rollback.

## Parser limits

- A statement can be up to 16 MiB of SQL text.
- At most 50 brackets can be open at once. In a test, `SELECT COUNT(*) FROM z WHERE`
  followed by 46 pairs of parentheses around `a = 1` ran, and 47 pairs failed with
  `Parse error: The SQL is too complex: it has more than 50 levels of nesting`.
  Keep nesting well below this.
- A statement can have at most 25,000 operators and keywords. A chain such as
  `a = 1 OR a = 2 OR ...` of 1,000 terms runs; a chain of 30,000 `a = 1 OR` terms
  fails with `Parse error: the statement has more than 25000 operators and keywords`.
- `.read` files may read one another up to 16 levels deep.

## Error messages

| Message | Meaning |
|---------|---------|
| `Table 'x' not found` / `Table 'x' already exists` | Unknown or duplicate table. |
| `Column 'x' not found` | Unknown column, or a `"name"` in a condition that is not a column. |
| `Type mismatch for column 'x'` | A value does not fit the column's type. |
| `Constraint violation: PRIMARY KEY / UNIQUE / CHECK / NOT NULL / FOREIGN KEY constraint failed: ...` | A constraint rejected the statement. |
| `Constraint violation: Column 't.c' cannot be dropped: ...` / `... cannot be changed: ...` | Something else of the database needs the column as it is. |
| `Constraint violation: Column 'c' is generated and cannot be given a value` | An `INSERT` or an `UPDATE` has a value for a generated column. |
| `Constraint violation: Table 'x' cannot be dropped: t.c references it` | A foreign key of another table still points at the table. |
| `Constraint violation: ... view 'v' uses it` / `... uses what it has` | A view needs what the statement would take away. |
| `View 'x' not found` / `View 'x' already exists` | Unknown or duplicate view. |
| `'x' is a view, not a table` / `'x' is a table, not a view` | The statement is for the other one. |
| `Unsupported column type 'T'` | The type is not INTEGER, REAL, TEXT, BOOLEAN or BLOB (or a synonym). |
| `Evaluation error: ...` | Something in an expression has no value, such as `1 / 0`. `Column 'c' cannot be generated: ...` is the expression of a generated column, and `Index 'i' has no place for a row: ...` that of an index. |
| `... (in trigger 'g')` | The error is of a statement of that trigger. |
| `Parse error: ...` | The SQL is not accepted. The rest of the message says why, or quotes the SQL parser. |
| `Execution limit exceeded: ...` | The connection does not allow the statement, or not for that long ([limits](#engine-enforced-execution-limits)). |
| `The statement was interrupted` | It was [told to stop](#time-limit-and-interruption) while it ran. It changed nothing. |
| `IO error: ...` | The file could not be read or written. |
| `Database '...' is already open in another session` | Another process has the file open. |
| `'...' is not a valid FerrousDB file: ...` | The file is not a database, or it is damaged: every byte of it is covered by a checksum. |
| `'...' was made by a newer version of FerrousDB (file format n)` | The file has what this version does not know. It is left alone. |

## REPL commands and where a statement ends

Dot commands (also `exit` and `quit` without the dot):

| Command | Does |
|---------|------|
| `.analyze [TABLE]` | Collects table and column statistics for the cost-based query planner. |
| `.branch ACTION` | Manages branches: `create NAME \| list \| switch NAME \| merge NAME [--strategy fail\|ours\|theirs] [--preview] \| delete NAME`. |
| `.checkpoint` | Flushes committed WAL frames back into the main database file. |
| `.diff A B` | Shows schema SQL and row-level differences from branch `A` to `B`. |
| `.exit`, `.quit`, `exit`, `quit` | Leaves the REPL. |
| `.help` | Prints the list of commands and statement-ending rules. |
| `.history [N]` | Shows the last `N` audited write/DDL steps (default: 20). |
| `.import-sqlite FILE` | Imports tables, rows, indexes, views, and triggers from a SQLite 3 file. |
| `.indexes [TABLE]` | Lists the indexes as `name on table (column)`, with all their keys and their `WHERE`. A unique one is `name UNIQUE on table (column)`, and a hash one `name on table USING HASH (column)`. |
| `.preview SQL` | Dry-runs `SQL` inside a savepoint and shows changes without keeping them. |
| `.read FILE` | Runs the statements in the file. Errors name the file and the lines. |
| `.restore ACTION` | Manages named restore points: `save NAME \| list \| undo NAME \| delete NAME`. |
| `.schema [TABLE]` | Prints the statement that creates every table, view and trigger, or one table with its triggers, or one view. |
| `.tables` | Lists the tables and the views, one per line. |
| `.undo [N \| --to ID]` | Undoes the last `N` audited steps (default: 1) or rolls back before step `ID`. |

```text
Error: unknown command '.nothing': type .help for the list
Error: .tables takes no argument
Error: cannot read 'missing.sql': No such file or directory (os error 2)
```

A statement ends with `;`. Several statements on one line are run in order.

- A statement that is whole on one line runs without a `;`, unless it is an
  `UPDATE`, a `DELETE` or a `CREATE INDEX`, whose `WHERE` may be on the next line. A `SELECT` with columns or aggregates is not whole before its `FROM`;
  `SELECT 1 + 1` is.
- A statement that goes on over several lines runs at a blank line, at a `;`, or when
  the next statement starts.
- An `UPDATE` or `DELETE` without a `;` waits for the same signal, because the next
  line may narrow its condition. A `DELETE FROM t` followed by a line that starts with
  `SELECT` runs the delete at that moment. A program that writes one to a pipe and
  waits for the answer has to write the `;`.
- A blank line inside a quoted text is part of the text.
- A blank line inside brackets ends nothing, unless the line after it starts another statement
  with `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `CREATE`, `DROP` or `ALTER`.
- A `CREATE TRIGGER` ends after the `END;` of its body. Until then, semicolons, blank lines
  and lines that look like other statements or commands are part of it.
- In a file given to `.read`, and in `--command`, the text is complete, so blank lines end nothing.

## Program output, limits, preview, restore points and branches

### CLI options and exit statuses

- `--json` — emits one compact JSON object per statement, dot command, or error on `stdout` in order (`kind`: `"query"`, `"affected"`, `"done"`, `"command"`, `"error"`). Every error carries a structured `Diagnostic` (`code`, `numeric_code`, `variant`, `message`, optional `location`, `hint`, and `suggestions`).
- `--read-only` — opens the database with `OpenOptions::read_only`; the engine itself refuses mutations with `FERROUS_ERR_READONLY` (`7`).
- `--mcp` — starts a Model Context Protocol (MCP) JSON-RPC 2.0 server over `stdin`/`stdout` (supporting MCP revision `2026-07-28` stateless calls and legacy `initialize` handshakes) exposing `schema`, `query`, `execute`, `explain`, `preview`, `history`, `undo`, `branch`, `diff`, and `merge_branch`. See [docs/agents.md](agents.md).
- `--mcp-config <claude|codex|cursor|gemini|all>` — prints client setup snippets to `stdout` without editing external files.
- `--pgwire <ADDR>` — serves the database over the PostgreSQL wire protocol v3 (e.g. `127.0.0.1:5432`), enforcing the same connection `ExecutionLimits`.
- `--from-sqlite <FILE>` — imports tables, rows, indexes, views, and triggers from a SQLite 3 file directly in pure Rust before running (or exits).
- Exit statuses: `0` success, `1` SQL/database/command/I/O error, `2` invalid CLI arguments, `101` internal panic.

### Engine-enforced execution limits

Connection limits (`ExecutionLimits`) are enforced inside the engine across the shell, MCP server, C API (`ferrous_conn_set_limits`), and WebAssembly (`ferrous_wasm_set_limits`):

- `--no-write` (`allow_write = false`): refuses `INSERT`, `UPDATE`, and `DELETE`.
- `--no-schema` (`allow_schema = false`): refuses `CREATE`, `ALTER`, and `DROP`.
- `--require-where` (`allow_unfiltered_write = false`): refuses `UPDATE` and `DELETE` without a `WHERE` clause.
- `--no-drop` (`allow_drop = false`): refuses `DROP TABLE`, `DROP INDEX`, `DROP VIEW`, and `DROP TRIGGER`.
- `--max-rows <N>` (`max_rows_affected = Some(N)`): rolls back any statement whose total row changes (including foreign-key cascades and triggers) exceed `N`.
- `--timeout <MS>` (`timeout_ms = Some(MS)`): stops any statement that runs for longer than `MS` milliseconds.

Any violation fails with `FerrousDBError::LimitExceeded` (`FERROUS_ERR_LIMIT`, code `10`).

### Time limit and interruption

A statement that runs for longer than `--timeout` fails and changes nothing:

```sh
ferrousdb --timeout 200 app.ferrous -c "SELECT COUNT(*) FROM numbers AS a CROSS JOIN numbers AS b CROSS JOIN numbers AS c"
```

```text
Error: Execution limit exceeded: the statement ran for longer than timeout_ms (200)
Hint: It changed nothing. Read fewer rows with a WHERE, a LIMIT or an index (EXPLAIN QUERY PLAN tells what is read), join tables ON a column, split the work into smaller statements, or allow more time with --timeout / timeout_ms.
```

A running statement can also be told to stop. It then fails with `The statement was interrupted`
(`FerrousDBError::Interrupted`, `FERROUS_ERR_INTERRUPT`, code `11`):

| Way in | Time limit | How to interrupt |
|--------|------------|------------------|
| Shell | `--timeout MS` | Ctrl-C while a statement runs. It also leaves out the rest of the line, or of the file of `.read`. At the prompt, or a second time, Ctrl-C ends the shell, as it does in a script and with `-c` |
| MCP server | `--timeout MS` | The notification `notifications/cancelled`, with the `requestId`. The call cancelled is not answered |
| PostgreSQL server | `--timeout MS`, and `SET statement_timeout` for less than that | The cancel request of the protocol: Ctrl-C in `psql`. Both are SQLSTATE `57014` |
| Rust | `ExecutionLimits::timeout_ms` | `Connection::interrupt_handle`, and `interrupt` on it from any thread |
| C | `ferrous_conn_set_timeout_ms` | `ferrous_interrupt_handle` and `ferrous_interrupt` |
| Python | `ExecutionLimits(timeout_ms=MS)` | `interrupt()` of the connection, from another thread |
| WebAssembly | `setLimits({ timeoutMs: MS })` | It has one thread, so there is nothing to interrupt it from |

- The time is that of each statement, with its triggers and cascades, and not that of a
  transaction. A statement that fails leaves the transaction open as it was before it.
- There is no time limit unless one is given.
- A statement that had already been written is not stopped, and neither is a `COMMIT`.
- `interrupt` is about the statement that runs at that moment. With none running it does nothing.
- The time spent waiting for another connection to write counts.
- It is a limit of time, and not of memory: a query can fill the memory before its time is up.
- `FerrousDB`, the engine in memory of the desktop app, has no `ExecutionLimits`, and so no time
  limit.

### Preview, restore points and branches

- `.preview <SQL>` (or `Connection::preview` / MCP `preview`): runs the statement inside a savepoint, records all row changes (`insert`/`update`/`delete` with old/new values) and schema changes as SQL, flags volatile functions (`RANDOM`, `CURRENT_TIMESTAMP`, etc.) via `may_differ`, and rolls back without persisting.
- `.history [N]` and `.undo [N | --to ID]` (or `Connection::audit_history` / `undo_steps` / `undo_to` / `PRAGMA audit_log` / MCP `history` & `undo`): inspects the step-level audit trail and surgically undoes recent writes or DDL.
  - Prepared statements are recorded like the others.
  - A statement inside a transaction is recorded when the transaction ends, not when it runs. Each such entry names the transaction by the id of its first step (`AuditEntry::transaction`, the last column of `PRAGMA audit_log`, ` tx=#N` in `.history`).
  - If the transaction is committed, its statements are `ok`. If it is rolled back, or a connection closes with it open, they are `rolled_back`. A statement undone by `ROLLBACK TO` a savepoint is `rolled_back` too.
  - A committed transaction has one restore point, on its first step, and is undone whole. `.undo --to` a later step of it fails and names the step to undo instead: `Audit step #10 ran in the transaction that begins at step #8, which is undone whole: undo step #8`.
- `.restore save NAME | list | undo NAME | delete NAME` (or `Connection::create_restore_point` / `restore_to` / MCP `undo`): saves and atomically restores Format v2 snapshots kept in `<db>.restore/` (or in RAM for `:memory:`). Writable MCP sessions automatically save `session_start`.
- `.branch create|list|switch|merge|delete NAME` and `.diff A B` (or `Connection::branch_*` / MCP `branch`, `diff`, `merge_branch`): manages isolated branches in `<db>.branches/` (recording the git commit when inside a git work tree), diffs schema SQL + row changes by `rowid`, and performs three-way merges with conflict strategies (`fail`, `ours`, `theirs`) and dry-run `--preview`.
- `Connection::branch_connection(NAME)` opens an inactive branch independently of the live database. Its commits are visible in `branch_diff` on the live connection. Drop the independent connection before switching to or deleting its branch.
- On an encrypted database (`Database::open_encrypted`), the restore points, the branches and the audit log (`<db>.audit.jsonl`) are encrypted with the key of the database, like its WAL. An audit log written in plain text by an earlier version is read, and encrypted the next time it is written.

### Merging a branch

```sql
CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);
INSERT INTO notes VALUES (1, 'one'), (2, 'two');
.branch create draft
.branch switch draft
UPDATE notes SET body = 'ONE' WHERE id = 1;
INSERT INTO notes VALUES (3, 'three'), (4, 'of draft');
.branch switch main
INSERT INTO notes VALUES (5, 'five'), (4, 'of main');
.branch merge draft
.branch merge draft --strategy theirs
SELECT * FROM notes ORDER BY id;
```

```text
Table 'notes' created successfully
2 row(s) inserted into table 'notes'
Branch 'draft' created (16384 bytes)
Switched to branch 'draft'
1 row(s) updated in table 'notes'
2 row(s) inserted into table 'notes'
Switched to branch 'main'
2 row(s) inserted into table 'notes'
Merge 'draft' -> 'main' [aborted (conflicts)]: 0 schema change(s), 2 row change(s), 1 conflict(s)
  CONFLICT [row_conflict]: A row with id = 4 was added to 'notes' on both 'main' and 'draft', with other values on each
Merge 'draft' -> 'main' [applied]: 0 schema change(s), 3 row change(s), 1 conflict(s)
  CONFLICT [row_conflict]: A row with id = 4 was added to 'notes' on both 'main' and 'draft', with other values on each
id | body
---+---------
 1 | ONE
 2 | two
 3 | three
 4 | of draft
 5 | five
(5 rows)
```

A merge brings what the other branch changed into the active one. What each of them changed is
told by a snapshot of what they come from, taken when the branch was made. What only one of them
changed is merged, and what both changed, each in its way, is a conflict. `--preview` says the
same as the merge, and changes nothing.

**Which rows are the same one.** With a primary key, the rows with the same key are, whatever
their row ids. A row whose key a branch changed is still the one that it was in the snapshot.
Without a primary key, a row of the snapshot is known by its row id, and the rows that both
branches added are the same, one for one, if they have the same values. A row that is added by a
merge gets the next row id of the active branch.

**All the rows are merged as by one statement.** The `ON UPDATE` and `ON DELETE` of foreign keys
are followed, also in rows that only the active branch has, and the constraints are tested once
all the rows are there. If one fails, such as a row of the other branch that references one that
the active branch deleted, the merge is an error, and nothing changes. `.undo` undoes a merge
whole.

**Triggers.** One that the other branch has too does not fire for the rows that are merged: what
it did there is in the rows that come. One that only the active branch has fires for them, and all
do for the rows that then follow a foreign key.

**The schema.** Tables, views, indexes and triggers that the other branch made or dropped are
made or dropped, and those of them that it changed, but for tables, are dropped and made again.
In a table that both have, only new columns are merged, in their places. Any other change of it
has to be made by hand on the active branch too, after which the rows are merged.

With the strategy `fail`, the default, any conflict leaves all as it was. `ours` and `theirs` say
what is done with each:

| Conflict | When | `ours` | `theirs` |
|---|---|---|---|
| `row_conflict` | Both changed or deleted a row, or added one with the same primary key, each in its way. | Keeps the row of the active branch. | Takes that of the other. |
| `unique_conflict` | Rows of the two would have the same in a primary key, a `UNIQUE` or a unique index of the active branch. | Leaves each of those rows as the active branch has it. | Leaves them as the other has them. If that repeats a value too, nothing changes. |
| `schema_add_conflict` | Both made a table of the same name, and not the same one. | Keeps the one of the active branch, with its rows. | Drops it, and makes the other with all its rows. |
| `schema_drop_conflict` | One dropped a table in which the other changed something, a row or the table itself. | As the active branch has it. | As the other has it. |
| `schema_modify_conflict` | Both changed a table, each in its way. | Leaves the table as it is, without the rows, indexes and triggers that the other changed in it. | Changes nothing. |
| | The other gave rows a value in a column that the active branch dropped. | Merges those rows without it. | Changes nothing. |
| | The active branch changed the type of a column, and the other has a value in it that cannot be read as one of that type. | Leaves the table as it is, as above. | Changes nothing. |
| `schema_alter_unsupported` | The other changed a table in another way than with new columns. | Leaves the table as it is, as above. | Changes nothing. |
| `view_add_conflict`, `view_drop_conflict`, `view_modify_conflict`, and the same with `index_` and `trigger_` | Both made one of the same name, one dropped what the other changed, or both changed it, each in its way. | As the active branch has it. | As the other has it. |
| `schema_change_refused` | A change of the other cannot be made on the active branch, such as an index on a column that it dropped. | Leaves it out. | Changes nothing. |
| `unique_index_conflict` | The rows that are merged would repeat a value in an index that the other made unique. | Leaves the index out. | Changes nothing. |

- A merge that is not made says `applied: false` in its report, and in the shell it is an error:
  `"ok": false` with `--json`, and the exit status 1.
- The snapshot stays as it is after a merge. So a branch can be merged again, which brings what
  is new on it, and what `ours` left out is told again. But a row that it added, and that was
  changed on the active branch after it was merged, is a `row_conflict` then, or without a primary
  key comes a second time.
- Any branch can be merged into any other: with a branch active, `.branch merge main` brings it
  what is new on `main`, and one that was made from another branch brings what that one had done
  by then. The snapshot is that of the nearest branch that both come from.
- When a branch is deleted, those that were made from it are then of the one that it was made
  from, and what it had done is theirs. If that branch was `main`, or was deleted by a version
  before this one, there may be no snapshot in common, and the merge is refused: `Cannot merge
  branch 'c' into 'main': a branch that they come from was deleted`.
- `PRAGMA user_version` is not merged: the active branch keeps its own.

An index that is unique on the branch, where the rows of `main` repeat a value:

```sql
CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT, team TEXT);
INSERT INTO users VALUES (1, 'ana@x.org', 'red'), (2, 'bea@x.org', 'red');
.branch create emails
.branch switch emails
CREATE UNIQUE INDEX one_email ON users (email);
CREATE INDEX by_team ON users USING HASH (team);
.branch switch main
INSERT INTO users VALUES (3, 'ana@x.org', 'blue');
.branch merge emails
UPDATE users SET email = 'ann@x.org' WHERE id = 3;
.branch merge emails
.indexes
INSERT INTO users VALUES (4, 'bea@x.org', 'blue');
```

```text
Table 'users' created successfully
2 row(s) inserted into table 'users'
Branch 'emails' created (16384 bytes)
Switched to branch 'emails'
Index 'one_email' created on users.email
Index 'by_team' created on users.team
Switched to branch 'main'
Data inserted into table 'users' successfully
Merge 'emails' -> 'main' [aborted (conflicts)]: 1 schema change(s), 0 row change(s), 1 conflict(s)
  CONFLICT [unique_index_conflict]: Index 'one_email' is unique on 'emails', but rows 1 and 3 of 'users' would have the same in it on 'main'. Change or delete the rows that repeat, or merge without the index with the strategy 'ours'
1 row(s) updated in table 'users'
Merge 'emails' -> 'main' [applied]: 2 schema change(s), 0 row change(s), 0 conflict(s)
by_team on users USING HASH (team)
one_email UNIQUE on users (email)
Error: Constraint violation: UNIQUE constraint failed: one_email
```

- An index that the branch made arrives as it is there: `UNIQUE`, `USING HASH`, its keys with
  their `DESC`, and its `WHERE`. The indexes and the triggers are made after the rows are merged,
  so a branch can end the repeats of a column and then make a unique index on it.
- A `unique_index_conflict` names two of the rows that repeat, as they would be on the active
  branch.
- What triggers do as the rows are merged is not looked at beforehand. If it leaves two rows with
  the same in a unique index, the merge fails with `UNIQUE constraint failed: <index>`, and
  changes nothing.

## Hybrid full-text and vector search (Reciprocal Rank Fusion)

Full-text search folds Unicode accents in both documents and queries, including search prefixes
and exclusions. For example, `acao` matches `ação`. Indexes built before accent folding use
the original document text for searches. Run `VACUUM` to rebuild their postings for indexed search.

A query is made of what a text has to have, in any order:

| In the query | The text has |
|--------------|--------------|
| `big red` | Both words, anywhere |
| `"big red"` | The phrase: the words one right after the other. What is between them, and the case, do not matter |
| `dat*`, `"big re"*` | A word that starts with it. In a phrase it is the last one |
| `-red`, `-"big red"`, `-re*` | None of it. Something else has to be looked for too |

```sql
CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);
INSERT INTO notes VALUES (1, 'A big red dog'), (2, 'Red, big dogs'), (3, 'A big redwood');
CREATE FULLTEXT INDEX notes_body ON notes (body);
SELECT id FROM notes WHERE FTS_MATCH(body, 'big red');
SELECT id FROM notes WHERE FTS_MATCH(body, '"big red"');
SELECT id FROM notes WHERE FTS_MATCH(body, '"big red"*');
SELECT id FROM notes WHERE FTS_MATCH(body, 'big -"big red"');
```

```text
Table 'notes' created successfully
3 row(s) inserted into table 'notes'
Full-text index 'notes_body' created on 'notes(body)'
id
--
 1
 2
(2 rows)
id
--
 1
(1 row)
id
--
 1
 3
(2 rows)
id
--
 2
 3
(2 rows)
```

- A phrase with no `"` to close it goes on to the end of the query.
- `FTS_MATCH` gives the same with a full-text index and without one. The index finds the rows that
  have all the words of a phrase, and their text says whether they are in order.
- `FTS_SCORE` and `Connection::fts_search` score a text that has any of what is looked for, and
  nothing of what is left out. A phrase counts as one thing.

Full-text BM25 (`FTS_MATCH` / `FTS_SCORE`) and vector similarity (`VEC_COSINE_DISTANCE` / `VEC_L2_DISTANCE`) can be fused in one SQL query using Reciprocal Rank Fusion (`1.0 / (60.0 + rank)`):

```sql
WITH
  fts_scores AS (
    SELECT id, FTS_SCORE(body, 'agent memory vector') AS s_fts
    FROM memories
    WHERE FTS_MATCH(body, 'agent memory vector')
  ),
  fts_ranked AS (
    SELECT id, ROW_NUMBER() OVER (ORDER BY s_fts DESC) AS r_fts
    FROM fts_scores
  ),
  vec_top AS (
    SELECT id, VEC_COSINE_DISTANCE(embedding, VEC('[0.75, 0.65, 0.1]')) AS dist
    FROM memories
    ORDER BY VEC_COSINE_DISTANCE(embedding, VEC('[0.75, 0.65, 0.1]')) ASC
    LIMIT 20
  ),
  vec_ranked AS (
    SELECT id, ROW_NUMBER() OVER (ORDER BY dist ASC) AS r_vec
    FROM vec_top
  )
SELECT
  m.id,
  m.body,
  COALESCE(1.0 / (60.0 + f.r_fts), 0.0) + COALESCE(1.0 / (60.0 + v.r_vec), 0.0) AS rrf_score
FROM memories AS m
LEFT JOIN fts_ranked AS f ON f.id = m.id
LEFT JOIN vec_ranked AS v ON v.id = m.id
WHERE f.id IS NOT NULL OR v.id IS NOT NULL
ORDER BY rrf_score DESC, m.id ASC
LIMIT 10;
```

For lower latency directly over persisted `CREATE FULLTEXT INDEX` and `CREATE VECTOR INDEX` structures, use `Connection::hybrid_search(fts_index, vector_index, text_query, vector_query, limit, 60.0)` (see `examples/hybrid_search.rs` and `examples/hybrid_search.sql`).
