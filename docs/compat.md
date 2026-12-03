# FerrousDB and SQLite

<!-- Written by compat/tests/cases.rs from compat/cases/. Do not edit it: change the cases or the engine, then run `UPDATE_SNAPSHOTS=1 cargo test --locked` in compat/. -->

Each statement of [compat/cases](../compat/cases) runs in SQLite 3.54.1 and in FerrousDB, from the same tables, and what they give is compared. This page is written from those runs, and a test fails when it is not what they give now.

Rows are compared in their order when the statement has `ORDER BY`, and as a set when it has not. Values are compared as SQLite has them: FerrousDB's `true` is 1, and two real numbers are equal within a billionth of their size. After a statement that may change something, every table is compared too.

| Kind | Statements | What it means |
|---|---:|---|
| Same | 506 | The same rows, the same number of changed rows and the same tables after it, or an error in both. |
| Other names | 11 | The same values, under other column names. SQLite promises names only for columns with `AS`. |
| Not supported | 93 | SQLite runs it; FerrousDB refuses it as something it does not support. |
| Stricter | 66 | SQLite runs it; FerrousDB refuses it for another reason: a type, a constraint, a value, a name it does not have. |
| Different | 40 | Both run it, and the rows, the count or the tables after it differ. |
| Looser | 8 | FerrousDB runs what SQLite refuses. |
| Crashed | 0 | FerrousDB panicked. |
| **All** | **724** | |

| Case | Statements | Same | Not the same |
|---|---:|---:|---:|
| [Tables and columns](#tables-and-columns) | 69 | 34 | 35 |
| [Values and types](#values-and-types) | 30 | 12 | 18 |
| [Constraints](#constraints) | 69 | 57 | 12 |
| [INSERT, UPDATE and DELETE](#insert-update-and-delete) | 41 | 25 | 16 |
| [SELECT](#select) | 53 | 42 | 11 |
| [Joins](#joins) | 25 | 19 | 6 |
| [Subqueries, WITH and compound SELECT](#subqueries-with-and-compound-select) | 19 | 2 | 17 |
| [Expressions](#expressions) | 63 | 46 | 17 |
| [Functions](#functions) | 116 | 83 | 33 |
| [Indexes](#indexes) | 30 | 25 | 5 |
| [Views](#views) | 36 | 33 | 3 |
| [Triggers](#triggers) | 41 | 33 | 8 |
| [Transactions](#transactions) | 58 | 52 | 6 |
| [ALTER TABLE](#alter-table) | 23 | 20 | 3 |
| [PRAGMA, the schema and other statements](#pragma-the-schema-and-other-statements) | 28 | 9 | 19 |
| [Deliberate differences in engine semantics](#deliberate-differences-in-engine-semantics) | 23 | 14 | 9 |

## Tables and columns

[compat/cases/01-tables.sql](../compat/cases/01-tables.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| CREATE TABLE | Same | 3 | 0 |
| CREATE TABLE IF NOT EXISTS | Same | 3 | 0 |
| VARCHAR and CHAR, with a size | Partial | 3 | 3 |
| Other names of integer types | Partial | 3 | 2 |
| Other names of real types | Same | 5 | 0 |
| NUMERIC and DECIMAL | Not supported | 0 | 4 |
| DATE and DATETIME | Not supported | 0 | 4 |
| BOOLEAN | Same | 3 | 0 |
| Columns without a type | Not supported | 0 | 3 |
| INTEGER PRIMARY KEY is the rowid | Stricter | 1 | 4 |
| AUTOINCREMENT | Not supported | 0 | 3 |
| STRICT | Same | 3 | 0 |
| WITHOUT ROWID | Not supported | 0 | 3 |
| TEMP tables | Not supported | 0 | 2 |
| CREATE TABLE AS SELECT | Not supported | 0 | 2 |
| DROP TABLE | Same | 4 | 0 |
| Names in quotes | Same | 3 | 0 |
| Names in brackets | Not supported | 0 | 3 |
| The case of names | Stricter | 1 | 2 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [25](../compat/cases/01-tables.sql#L25) | `CREATE TABLE chars (a CHARACTER(20));` | `ran` | **Not supported** `Unsupported column type 'CHARACTER(20)'` |
| [26](../compat/cases/01-tables.sql#L26) | `CREATE TABLE nchars (a NVARCHAR(5));` | `ran` | **Not supported**, after one above `Unsupported column type 'NVARCHAR(5)'` |
| [27](../compat/cases/01-tables.sql#L27) | `CREATE TABLE clobs (a CLOB);` | `ran` | **Not supported**, after one above `Unsupported column type 'CLOB'` |
| [34](../compat/cases/01-tables.sql#L34) | `CREATE TABLE tinyints (a TINYINT);` | `ran` | **Not supported** `Unsupported column type 'TINYINT'` |
| [35](../compat/cases/01-tables.sql#L35) | `CREATE TABLE int8s (a INT8);` | `ran` | **Not supported**, after one above `Unsupported column type 'INT8'` |
| [47](../compat/cases/01-tables.sql#L47) | `CREATE TABLE numerics (a NUMERIC);` | `ran` | **Not supported** `Unsupported column type 'NUMERIC'` |
| [48](../compat/cases/01-tables.sql#L48) | `CREATE TABLE decimals (a DECIMAL(10, 2));` | `ran` | **Not supported**, after one above `Unsupported column type 'DECIMAL(10,2)'` |
| [49](../compat/cases/01-tables.sql#L49) | `INSERT INTO decimals VALUES (2.25);` | `ran, 1 row changed` | **Stricter**, after one above `Table 'decimals' not found` |
| [50](../compat/cases/01-tables.sql#L50) | `SELECT a FROM decimals;` | `[a] (2.25)` | **Stricter**, after one above `Table 'decimals' not found` |
| [54](../compat/cases/01-tables.sql#L54) | `CREATE TABLE dates (a DATE);` | `ran` | **Not supported** `Unsupported column type 'DATE'` |
| [55](../compat/cases/01-tables.sql#L55) | `CREATE TABLE times (a DATETIME);` | `ran` | **Not supported**, after one above `Unsupported column type 'DATETIME'` |
| [56](../compat/cases/01-tables.sql#L56) | `INSERT INTO dates VALUES ('2024-03-15');` | `ran, 1 row changed` | **Stricter**, after one above `Table 'dates' not found` |
| [57](../compat/cases/01-tables.sql#L57) | `SELECT a FROM dates;` | `[a] ('2024-03-15')` | **Stricter**, after one above `Table 'dates' not found` |
| [67](../compat/cases/01-tables.sql#L67) | `CREATE TABLE anything (a, b);` | `ran` | **Not supported** `Parse error: sql parser error: Expected: a data type name, found: , at Line: 1, Column: 25` |
| [68](../compat/cases/01-tables.sql#L68) | `INSERT INTO anything VALUES (1, 'x');` | `ran, 1 row changed` | **Stricter**, after one above `Table 'anything' not found` |
| [69](../compat/cases/01-tables.sql#L69) | `SELECT * FROM anything;` | `[a, b] (1, 'x')` | **Stricter**, after one above `Table 'anything' not found` |
| [75](../compat/cases/01-tables.sql#L75) | `INSERT INTO items (name) VALUES ('first');` | `ran, 1 row changed` | **Stricter** `Constraint violation: PRIMARY KEY constraint failed: id`<br>*SQLite gives the row the next id.* |
| [76](../compat/cases/01-tables.sql#L76) | `INSERT INTO items (id, name) VALUES (NULL, 'second');` | `ran, 1 row changed` | **Stricter**, after one above `Constraint violation: PRIMARY KEY constraint failed: id` |
| [77](../compat/cases/01-tables.sql#L77) | `SELECT id, name FROM items;` | `[id, name] (1, 'first'), (2, 'second')` | **Different**, after one above `[id, name] no rows` |
| [78](../compat/cases/01-tables.sql#L78) | `SELECT rowid, name FROM items;` | `[id, name] (1, 'first'), (2, 'second')` | **Different**, after one above `[rowid, name] no rows` |
| [82](../compat/cases/01-tables.sql#L82) | `CREATE TABLE counted (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT);` | `ran` | **Not supported** `Parse error: AUTOINCREMENT on column id is not supported` |
| [83](../compat/cases/01-tables.sql#L83) | `INSERT INTO counted (name) VALUES ('a');` | `ran, 1 row changed` | **Stricter**, after one above `Table 'counted' not found` |
| [84](../compat/cases/01-tables.sql#L84) | `SELECT id FROM counted;` | `[id] (1)` | **Stricter**, after one above `Table 'counted' not found` |
| [95](../compat/cases/01-tables.sql#L95) | `CREATE TABLE wr (k TEXT PRIMARY KEY, v INTEGER) WITHOUT ROWID;` | `ran` | **Not supported** `Parse error: Anything before the name or after the columns of a CREATE TABLE is not supported` |
| [96](../compat/cases/01-tables.sql#L96) | `INSERT INTO wr VALUES ('a', 1);` | `ran, 1 row changed` | **Stricter**, after one above `Table 'wr' not found` |
| [97](../compat/cases/01-tables.sql#L97) | `SELECT * FROM wr;` | `[k, v] ('a', 1)` | **Stricter**, after one above `Table 'wr' not found` |
| [101](../compat/cases/01-tables.sql#L101) | `CREATE TEMP TABLE scratch (a INTEGER);` | `ran` | **Not supported** `Parse error: TEMPORARY in CREATE TABLE is not supported` |
| [102](../compat/cases/01-tables.sql#L102) | `INSERT INTO scratch VALUES (1);` | `ran, 1 row changed` | **Stricter**, after one above `Table 'scratch' not found` |
| [106](../compat/cases/01-tables.sql#L106) | `CREATE TABLE copied AS SELECT * FROM src;` | `ran` | **Not supported** `Parse error: AS SELECT in CREATE TABLE is not supported` |
| [107](../compat/cases/01-tables.sql#L107) | `SELECT * FROM copied;` | `[a, b] (1, 'x'), (2, 'y')` | **Stricter**, after one above `Table 'copied' not found` |
| [125](../compat/cases/01-tables.sql#L125) | `CREATE TABLE [Old Style] ([qty] INTEGER);` | `ran` | **Not supported** `Parse error: sql parser error: Expected: identifier, found: [ at Line: 1, Column: 14` |
| [126](../compat/cases/01-tables.sql#L126) | `INSERT INTO [Old Style] VALUES (2);` | `ran, 1 row changed` | **Not supported**, after one above `Parse error: sql parser error: Expected: identifier, found: [ at Line: 1, Column: 13` |
| [127](../compat/cases/01-tables.sql#L127) | `SELECT [qty] FROM [Old Style];` | `[qty] (2)` | **Not supported**, after one above `Parse error: sql parser error: Expected: identifier, found: [ at Line: 1, Column: 19` |
| [133](../compat/cases/01-tables.sql#L133) | `INSERT INTO mixed VALUES (1);` | `ran, 1 row changed` | **Stricter** `Table 'mixed' not found`<br>*SQLite reads names without regard to case.* |
| [134](../compat/cases/01-tables.sql#L134) | `SELECT VALUE FROM MIXED;` | `[Value] (1)` | **Stricter**, after one above `Table 'MIXED' not found` |

## Values and types

[compat/cases/02-types.sql](../compat/cases/02-types.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| Values of the column's type | Same | 2 | 0 |
| Text that reads as a number, in an INTEGER column | Stricter | 0 | 2 |
| Text in an INTEGER column | Stricter | 0 | 2 |
| An integer in a REAL column | Same | 2 | 0 |
| A number in a TEXT column | Stricter | 0 | 2 |
| TRUE and FALSE | Stricter | 2 | 1 |
| Integers at their limits | Partial | 1 | 1 |
| Real numbers | Other names | 1 | 2 |
| Integer division and remainder | Same | 1 | 0 |
| Division by zero | Stricter | 0 | 3 |
| Blobs | Same | 1 | 0 |
| Comparing values of other types | Stricter | 1 | 2 |
| Sorting values of all types | Not supported | 0 | 3 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [13](../compat/cases/02-types.sql#L13) | `INSERT INTO v (i) VALUES ('12');` | `ran, 1 row changed` | **Stricter** `Type mismatch for column 'i'`<br>*SQLite keeps '12' as the integer 12.* |
| [14](../compat/cases/02-types.sql#L14) | `SELECT i FROM v;` | `[i] (12)` | **Different**, after one above `[i] no rows` |
| [19](../compat/cases/02-types.sql#L19) | `INSERT INTO v (i) VALUES ('abc');` | `ran, 1 row changed` | **Stricter** `Type mismatch for column 'i'`<br>*SQLite keeps 'abc' as text.* |
| [20](../compat/cases/02-types.sql#L20) | `SELECT i FROM v;` | `[i] ('abc')` | **Different**, after one above `[i] no rows` |
| [31](../compat/cases/02-types.sql#L31) | `INSERT INTO v (t) VALUES (42);` | `ran, 1 row changed` | **Stricter** `Type mismatch for column 't'`<br>*SQLite keeps 42 as the text '42'.* |
| [32](../compat/cases/02-types.sql#L32) | `SELECT t FROM v;` | `[t] ('42')` | **Different**, after one above `[t] no rows` |
| [39](../compat/cases/02-types.sql#L39) | `SELECT TRUE + 1;` | `[TRUE + 1] (2)` | **Stricter** `Parse error: + takes INTEGER or REAL, and true is BOOLEAN`<br>*SQLite's TRUE is the integer 1.* |
| [45](../compat/cases/02-types.sql#L45) | `SELECT 9223372036854775808;` | `[9223372036854775808] (9.223372036854776e18)` | **Not supported** `Parse error: Unsupported value 9223372036854775808: use a number, 'text' in quotes, x'..' for bytes, true or f…`<br>*SQLite reads it as a real number.* |
| [49](../compat/cases/02-types.sql#L49) | `SELECT 1.5, 2.0, .5, 1E-3;` | `[1.5, 2.0, .5, 1E-3] (1.5, 2.0, 0.5, 0.001)` | **Other names** `[1.5, 2.0, 0.5, 0.001] (1.5, 2.0, 0.5, 0.001)` |
| [50](../compat/cases/02-types.sql#L50) | `SELECT 1e10;` | `[1e10] (10000000000.0)` | **Other names** `[10000000000.0] (10000000000.0)` |
| [60](../compat/cases/02-types.sql#L60) | `SELECT 1 / 0;` | `[1 / 0] (NULL)` | **Stricter** `Evaluation error: 1 / 0 divides by zero`<br>*SQLite gives NULL.* |
| [61](../compat/cases/02-types.sql#L61) | `SELECT 1 % 0;` | `[1 % 0] (NULL)` | **Stricter** `Evaluation error: 1 % 0 divides by zero` |
| [62](../compat/cases/02-types.sql#L62) | `SELECT 1.0 / 0;` | `[1.0 / 0] (NULL)` | **Stricter** `Evaluation error: 1.0 / 0 divides by zero` |
| [72](../compat/cases/02-types.sql#L72) | `SELECT 1 < 'a';` | `[1 < 'a'] (1)` | **Stricter** `Parse error: Cannot compare 1 with "a"`<br>*SQLite orders every number before every text.* |
| [73](../compat/cases/02-types.sql#L73) | `SELECT '1' = 1;` | `['1' = 1] (0)` | **Stricter** `Parse error: Cannot compare "1" with 1` |
| [77](../compat/cases/02-types.sql#L77) | `CREATE TABLE mixed (x);` | `ran` | **Not supported** `Parse error: sql parser error: Expected: a data type name, found: ) at Line: 1, Column: 22` |
| [78](../compat/cases/02-types.sql#L78) | `INSERT INTO mixed VALUES (NULL), (2), (1.5), ('b'), ('a'), (X'00');` | `ran, 6 rows changed` | **Stricter**, after one above `Table 'mixed' not found` |
| [79](../compat/cases/02-types.sql#L79) | `SELECT x FROM mixed ORDER BY x;` | `[x] (NULL), (1.5), (2) and 3 more` | **Stricter**, after one above `Table 'mixed' not found` |

## Constraints

[compat/cases/03-constraints.sql](../compat/cases/03-constraints.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| NOT NULL | Same | 3 | 0 |
| UNIQUE | Same | 4 | 0 |
| PRIMARY KEY | Stricter | 3 | 1 |
| PRIMARY KEY of several columns | Not supported | 1 | 2 |
| UNIQUE of several columns | Same | 3 | 0 |
| CHECK | Same | 5 | 0 |
| DEFAULT | Same | 4 | 0 |
| ON CONFLICT in a constraint | Not supported | 0 | 3 |
| FOREIGN KEY | Same | 7 | 0 |
| ON DELETE CASCADE | Same | 6 | 0 |
| ON DELETE SET NULL | Same | 6 | 0 |
| ON UPDATE CASCADE | Same | 6 | 0 |
| FOREIGN KEY of several columns | Not supported | 0 | 2 |
| Foreign keys as SQLite has them unless asked | Not supported | 2 | 2 |
| Generated columns | Partial | 6 | 2 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [28](../compat/cases/03-constraints.sql#L28) | `INSERT INTO t VALUES (NULL, 3);` | `ran, 1 row changed` | **Stricter** `Constraint violation: PRIMARY KEY constraint failed: k`<br>*SQLite lets a key that is not an INTEGER PRIMARY KEY be NULL.* |
| [32](../compat/cases/03-constraints.sql#L32) | `CREATE TABLE pairs (a INTEGER, b INTEGER, PRIMARY KEY (a, b));` | `ran` | **Not supported** `Parse error: PRIMARY KEY (a, b) over several columns is not supported` |
| [33](../compat/cases/03-constraints.sql#L33) | `INSERT INTO pairs VALUES (1, 1), (1, 2);` | `ran, 2 rows changed` | **Stricter**, after one above `Table 'pairs' not found` |
| [64](../compat/cases/03-constraints.sql#L64) | `CREATE TABLE t (a INTEGER UNIQUE ON CONFLICT IGNORE);` | `ran` | **Not supported** `Parse error: sql parser error: Expected: ',' or ')' after column definition, found: ON at Line: 1, Column: 34` |
| [65](../compat/cases/03-constraints.sql#L65) | `INSERT INTO t VALUES (1);` | `ran, 1 row changed` | **Stricter**, after one above `Table 't' not found` |
| [66](../compat/cases/03-constraints.sql#L66) | `INSERT INTO t VALUES (1);` | `ran, 0 rows changed` | **Stricter**, after one above `Table 't' not found` |
| [109](../compat/cases/03-constraints.sql#L109) | `CREATE TABLE parent (a INTEGER, b INTEGER, PRIMARY KEY (a, b));` | `ran` | **Not supported** `Parse error: PRIMARY KEY (a, b) over several columns is not supported` |
| [110](../compat/cases/03-constraints.sql#L110) | `CREATE TABLE child (a INTEGER, b INTEGER, FOREIGN KEY (a, b) REFERENCES parent (a, b));` | `ran` | **Not supported**, after one above `Parse error: FOREIGN KEY (a, b) over several columns is not supported` |
| [114](../compat/cases/03-constraints.sql#L114) | `PRAGMA foreign_keys = OFF;` | `ran` | **Not supported** `Parse error: PRAGMA foreign_keys = OFF, as foreign keys are always enforced, is not supported` |
| [118](../compat/cases/03-constraints.sql#L118) | `INSERT INTO child VALUES (9);` | `ran, 1 row changed` | **Stricter**, after one above `Constraint violation: FOREIGN KEY constraint failed: parent references parent.id`<br>*SQLite checks foreign keys only after PRAGMA foreign_keys = ON.* |
| [130](../compat/cases/03-constraints.sql#L130) | `CREATE TABLE doubled (a INTEGER, b INTEGER AS (a * 2));` | `ran` | **Not supported** `Parse error: AS (a * 2) on column b is not supported: write STORED or VIRTUAL after the expression`<br>*SQLite makes it VIRTUAL.* |
| [132](../compat/cases/03-constraints.sql#L132) | `CREATE TABLE labels (net REAL, label TEXT AS ('net ' \|\| net) VIRTUAL);` | `ran` | **Stricter**, after one above `Parse error: \|\| takes TEXT, and net is REAL`<br>*SQLite writes the number as text.* |

## INSERT, UPDATE and DELETE

[compat/cases/04-changes.sql](../compat/cases/04-changes.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| INSERT ... VALUES | Same | 5 | 0 |
| INSERT ... DEFAULT VALUES | Same | 2 | 0 |
| INSERT ... SELECT | Same | 3 | 0 |
| INSERT OR IGNORE | Not supported | 0 | 2 |
| INSERT OR REPLACE and REPLACE | Not supported | 0 | 3 |
| INSERT ... ON CONFLICT | Not supported | 0 | 4 |
| RETURNING | Not supported | 0 | 3 |
| UPDATE | Same | 4 | 0 |
| UPDATE ... FROM | Not supported | 0 | 2 |
| UPDATE with a subquery | Not supported | 0 | 2 |
| DELETE | Same | 5 | 0 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [31](../compat/cases/04-changes.sql#L31) | `INSERT OR IGNORE INTO t VALUES (1, 'x', 0), (9, 'y', 90);` | `ran, 1 row changed` | **Not supported** `Parse error: sql parser error: Expected: SELECT, VALUES, or a subquery in the query body, found: IGNORE at Lin…` |
| [32](../compat/cases/04-changes.sql#L32) | `SELECT * FROM t;` | `[id, name, n] (1, 'a', 10), (2, 'b', 20), (3, 'c', 30) and 1 more` | **Different**, after one above `[id, name, n] (1, 'a', 10), (2, 'b', 20), (3, 'c', 30)` |
| [36](../compat/cases/04-changes.sql#L36) | `INSERT OR REPLACE INTO t VALUES (1, 'x', 0);` | `ran, 1 row changed` | **Not supported** `Parse error: sql parser error: Expected: SELECT, VALUES, or a subquery in the query body, found: REPLACE at Li…` |
| [37](../compat/cases/04-changes.sql#L37) | `REPLACE INTO t VALUES (2, 'y', 0);` | `ran, 1 row changed` | **Not supported**, after one above `Parse error: REPLACE in INSERT is not supported` |
| [38](../compat/cases/04-changes.sql#L38) | `SELECT * FROM t;` | `[id, name, n] (1, 'x', 0), (2, 'y', 0), (3, 'c', 30)` | **Different**, after one above `[id, name, n] (1, 'a', 10), (2, 'b', 20), (3, 'c', 30)` |
| [42](../compat/cases/04-changes.sql#L42) | `INSERT INTO t VALUES (1, 'x', 0) ON CONFLICT (id) DO UPDATE SET n = n + 1;` | `ran, 1 row changed` | **Not supported** `Parse error: ON CONFLICT in INSERT is not supported` |
| [43](../compat/cases/04-changes.sql#L43) | `INSERT INTO t VALUES (2, 'y', 0) ON CONFLICT DO NOTHING;` | `ran, 0 rows changed` | **Not supported**, after one above `Parse error: ON CONFLICT in INSERT is not supported` |
| [44](../compat/cases/04-changes.sql#L44) | `INSERT INTO t VALUES (3, 'z', 5) ON CONFLICT (id) DO UPDATE SET name = excluded.name;` | `ran, 1 row changed` | **Not supported**, after one above `Parse error: ON CONFLICT in INSERT is not supported` |
| [45](../compat/cases/04-changes.sql#L45) | `SELECT * FROM t;` | `[id, name, n] (1, 'a', 11), (2, 'b', 20), (3, 'z', 30)` | **Different**, after one above `[id, name, n] (1, 'a', 10), (2, 'b', 20), (3, 'c', 30)` |
| [49](../compat/cases/04-changes.sql#L49) | `INSERT INTO t VALUES (10, 'j', 100) RETURNING id, n * 2;` | `[id, n * 2] (10, 200)` | **Not supported** `Parse error: RETURNING in INSERT is not supported` |
| [50](../compat/cases/04-changes.sql#L50) | `UPDATE t SET n = n + 1 WHERE id = 1 RETURNING n;` | `[n] (11)` | **Not supported**, after one above `Parse error: RETURNING in UPDATE is not supported` |
| [51](../compat/cases/04-changes.sql#L51) | `DELETE FROM t WHERE id = 2 RETURNING name;` | `[name] ('b')` | **Not supported**, after one above `Parse error: RETURNING in DELETE is not supported` |
| [62](../compat/cases/04-changes.sql#L62) | `UPDATE t SET n = changes.n FROM changes WHERE changes.id = t.id;` | `ran, 1 row changed` | **Not supported** `Parse error: FROM in UPDATE is not supported` |
| [63](../compat/cases/04-changes.sql#L63) | `SELECT * FROM t;` | `[id, name, n] (1, 'a', 100), (2, 'b', 20), (3, 'c', 30)` | **Different**, after one above `[id, name, n] (1, 'a', 10), (2, 'b', 20), (3, 'c', 30)` |
| [67](../compat/cases/04-changes.sql#L67) | `UPDATE t SET n = (SELECT max(n) FROM t) WHERE id = 1;` | `ran, 1 row changed` | **Not supported** `Parse error: Subqueries are not supported, as in (SELECT max(n) FROM t)` |
| [68](../compat/cases/04-changes.sql#L68) | `SELECT * FROM t;` | `[id, name, n] (1, 'a', 30), (2, 'b', 20), (3, 'c', 30)` | **Different**, after one above `[id, name, n] (1, 'a', 10), (2, 'b', 20), (3, 'c', 30)` |

## SELECT

[compat/cases/05-select.sql](../compat/cases/05-select.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| SELECT without FROM | Same | 1 | 0 |
| Columns, * and aliases | Same | 5 | 0 |
| WHERE | Same | 4 | 0 |
| ORDER BY | Same | 4 | 0 |
| ORDER BY a column's place | Same | 1 | 0 |
| NULLS FIRST and NULLS LAST | Same | 1 | 0 |
| LIMIT and OFFSET | Stricter | 3 | 1 |
| DISTINCT | Same | 2 | 0 |
| Aggregates | Same | 5 | 0 |
| total | Same | 2 | 0 |
| GROUP BY | Same | 5 | 0 |
| HAVING | Same | 2 | 0 |
| A column that is not grouped | Stricter | 0 | 2 |
| group_concat and string_agg | Same | 5 | 0 |
| FILTER | Not supported | 0 | 1 |
| Window functions | Not supported | 0 | 4 |
| VALUES as a query | Not supported | 0 | 1 |
| rowid | Partial | 0 | 2 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [53](../compat/cases/05-select.sql#L53) | `SELECT id FROM sales ORDER BY id LIMIT -1 OFFSET 4;` | `[id] (5), (6)` | **Stricter** `Parse error: LIMIT needs a number of rows, not -1`<br>*A negative LIMIT is no limit in SQLite.* |
| [89](../compat/cases/05-select.sql#L89) | `SELECT region, product FROM sales WHERE product = 'apple' GROUP BY region;` | `[region, product] ('east', 'apple'), ('north', 'apple'), ('south', 'apple')` | **Stricter** `Parse error: Column 'product' has to be in GROUP BY or in an aggregate such as MIN(product)`<br>*SQLite takes it from one of the rows of the group.* |
| [91](../compat/cases/05-select.sql#L91) | `SELECT region, product, max(amount) FROM sales GROUP BY region;` | `[region, product, max(amount)] ('east', 'pear', 8), ('north', 'apple', 10), ('south', 'apple', 7)` | **Stricter** `Parse error: Column 'product' has to be in GROUP BY or in an aggregate such as MIN(product)`<br>*With max, from the row that has the max.* |
| [103](../compat/cases/05-select.sql#L103) | `SELECT count(*) FILTER (WHERE amount > 5) FROM sales;` | `[count(*) FILTER (WHERE amount > 5)] (3)` | **Not supported** `Parse error: sql parser error: Expected: end of statement, found: ( at Line: 1, Column: 24` |
| [107](../compat/cases/05-select.sql#L107) | `SELECT id, row_number() OVER (ORDER BY price DESC, id) AS n FROM sales ORDER BY id;` | `[id, n] (1, 4), (2, 2), (3, 5) and 3 more` | **Not supported** `Parse error: SELECT does not support window functions (OVER)` |
| [108](../compat/cases/05-select.sql#L108) | `SELECT id, sum(amount) OVER (PARTITION BY region) FROM sales;` | `[id, sum(amount) OVER (PARTITION BY region)] (1, 15), (2, 15), (3, 7) and 3 more` | **Not supported** `Parse error: SELECT does not support window functions (OVER)` |
| [109](../compat/cases/05-select.sql#L109) | `SELECT id, rank() OVER (ORDER BY price) AS r FROM sales ORDER BY id;` | `[id, r] (1, 2), (2, 4), (3, 2) and 3 more` | **Not supported** `Parse error: SELECT does not support window functions (OVER)` |
| [110](../compat/cases/05-select.sql#L110) | `SELECT id, lag(amount) OVER (ORDER BY id) AS before FROM sales ORDER BY id;` | `[id, before] (1, NULL), (2, 10), (3, 5) and 3 more` | **Not supported** `Parse error: SELECT does not support window functions (OVER)` |
| [114](../compat/cases/05-select.sql#L114) | `VALUES (1, 'a'), (2, 'b');` | `[column1, column2] (1, 'a'), (2, 'b')` | **Not supported** `Parse error: Unsupported query type` |
| [118](../compat/cases/05-select.sql#L118) | `SELECT rowid, id FROM sales WHERE id < 3;` | `[id, id] (1, 1), (2, 2)` | **Other names** `[rowid, id] (1, 1), (2, 2)` |
| [119](../compat/cases/05-select.sql#L119) | `SELECT oid, _rowid_ FROM sales WHERE id = 1;` | `[id, id] (1, 1)` | **Stricter** `Column 'oid' not found` |

## Joins

[compat/cases/06-joins.sql](../compat/cases/06-joins.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| JOIN ... ON | Same | 2 | 0 |
| LEFT JOIN | Same | 3 | 0 |
| CROSS JOIN | Same | 1 | 0 |
| Tables parted by commas | Not supported | 0 | 1 |
| RIGHT JOIN | Not supported | 0 | 1 |
| FULL JOIN | Not supported | 0 | 1 |
| USING | Not supported | 0 | 1 |
| NATURAL JOIN | Not supported | 0 | 1 |
| A table joined to itself | Other names | 0 | 1 |
| Three tables | Same | 1 | 0 |
| Columns named without their table | Same | 2 | 0 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [31](../compat/cases/06-joins.sql#L31) | `SELECT a.name, b.title FROM authors AS a, books AS b WHERE b.author = a.id;` | `[name, title] ('Ana', 'Mar'), ('Ana', 'Rio'), ('Bruno', 'Sol')` | **Not supported** `Parse error: SELECT does not support more than one table in FROM without JOIN` |
| [35](../compat/cases/06-joins.sql#L35) | `SELECT a.name, b.title FROM authors AS a RIGHT JOIN books AS b ON b.author = a.id;` | `[name, title] (NULL, 'Lua'), ('Ana', 'Mar'), ('Ana', 'Rio') and 1 more` | **Not supported** `Parse error: SELECT does not support RIGHT JOIN; use LEFT JOIN from the other side` |
| [39](../compat/cases/06-joins.sql#L39) | `SELECT a.name, b.title FROM authors AS a FULL OUTER JOIN books AS b ON b.author = a.id;` | `[name, title] (NULL, 'Lua'), ('Ana', 'Mar'), ('Ana', 'Rio') and 2 more` | **Not supported** `Parse error: SELECT does not support FULL JOIN` |
| [43](../compat/cases/06-joins.sql#L43) | `SELECT title, prize FROM books JOIN prizes USING (author);` | `[title, prize] ('Mar', 'gold'), ('Rio', 'gold')` | **Not supported** `Parse error: SELECT does not support USING in JOIN; use ON` |
| [47](../compat/cases/06-joins.sql#L47) | `SELECT name, age FROM authors NATURAL JOIN ages;` | `[name, age] ('Ana', 40), ('Bruno', 35)` | **Not supported** `Parse error: SELECT does not support NATURAL JOIN; use ON` |
| [51](../compat/cases/06-joins.sql#L51) | `SELECT x.title, y.title FROM books AS x JOIN books AS y ON x.author = y.author AND x.id < y.id;` | `[title, title] ('Rio', 'Mar')` | **Other names** `[x.title, y.title] ('Rio', 'Mar')` |

## Subqueries, WITH and compound SELECT

[compat/cases/07-subqueries.sql](../compat/cases/07-subqueries.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| Scalar subqueries | Not supported | 0 | 2 |
| IN (SELECT ...) | Not supported | 0 | 2 |
| EXISTS | Not supported | 0 | 2 |
| Correlated subqueries | Not supported | 0 | 1 |
| Subqueries in FROM | Not supported | 0 | 2 |
| WITH | Not supported | 0 | 2 |
| WITH RECURSIVE | Not supported | 0 | 1 |
| UNION and UNION ALL | Not supported | 0 | 3 |
| INTERSECT and EXCEPT | Not supported | 0 | 2 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [8](../compat/cases/07-subqueries.sql#L8) | `SELECT id, (SELECT max(n) FROM t) FROM t;` | `[id, (SELECT max(n) FROM t)] (1, 30), (2, 30), (3, 30) and 1 more` | **Not supported** `Parse error: Subqueries are not supported, as in (SELECT max(n) FROM t)` |
| [9](../compat/cases/07-subqueries.sql#L9) | `SELECT id FROM t WHERE n = (SELECT max(n) FROM t);` | `[id] (3)` | **Not supported** `Parse error: Subqueries are not supported, as in (SELECT max(n) FROM t)` |
| [13](../compat/cases/07-subqueries.sql#L13) | `SELECT id FROM t WHERE grp IN (SELECT grp FROM t WHERE n > 15);` | `[id] (1), (2), (3)` | **Not supported** `Parse error: Unsupported condition "grp IN (SELECT grp FROM t WHERE n > 15)": use =, !=, <, <=, >, >=, LIKE, I…` |
| [14](../compat/cases/07-subqueries.sql#L14) | `SELECT id FROM t WHERE id NOT IN (SELECT id FROM t WHERE n IS NULL);` | `[id] (1), (2), (3)` | **Not supported** `Parse error: Unsupported condition "id NOT IN (SELECT id FROM t WHERE n IS NULL)": use =, !=, <, <=, >, >=, LI…` |
| [18](../compat/cases/07-subqueries.sql#L18) | `SELECT id FROM t AS x WHERE EXISTS (SELECT 1 FROM t AS y WHERE y.grp = x.grp AND y.id <> x.id);` | `[id] (1), (2)` | **Not supported** `Parse error: Unsupported condition "EXISTS (SELECT 1 FROM t AS y WHERE y.grp = x.grp AND y.id <> x.id)": use =…` |
| [19](../compat/cases/07-subqueries.sql#L19) | `SELECT id FROM t AS x WHERE NOT EXISTS (SELECT 1 FROM t AS y WHERE y.n > x.n);` | `[id] (3), (4)` | **Not supported** `Parse error: Unsupported condition "NOT EXISTS (SELECT 1 FROM t AS y WHERE y.n > x.n)": use =, !=, <, <=, >, >…` |
| [23](../compat/cases/07-subqueries.sql#L23) | `SELECT id, (SELECT count(*) FROM t AS y WHERE y.grp = x.grp) FROM t AS x;` | `[id, (SELECT count(*) FROM t AS y WHERE y.grp = x.grp)] (1, 2), (2, 2), (3, 1) and 1 more` | **Not supported** `Parse error: Subqueries are not supported, as in (SELECT count(*) FROM t AS y WHERE y.grp = x.grp)` |
| [27](../compat/cases/07-subqueries.sql#L27) | `SELECT grp, total FROM (SELECT grp, sum(n) AS total FROM t GROUP BY grp) WHERE total > 15;` | `[grp, total] ('a', 30), ('b', 30)` | **Not supported** `Parse error: SELECT does not support a subquery in FROM` |
| [28](../compat/cases/07-subqueries.sql#L28) | `SELECT * FROM (VALUES (1), (2));` | `[column1] (1), (2)` | **Not supported** `Parse error: SELECT does not support a subquery in FROM` |
| [32](../compat/cases/07-subqueries.sql#L32) | `WITH big AS (SELECT * FROM t WHERE n > 15) SELECT id FROM big;` | `[id] (2), (3)` | **Not supported** `Parse error: SELECT does not support WITH` |
| [33](../compat/cases/07-subqueries.sql#L33) | `WITH a AS (SELECT 1 AS x), b AS (SELECT x + 1 AS y FROM a) SELECT y FROM b;` | `[y] (2)` | **Not supported** `Parse error: SELECT does not support WITH` |
| [37](../compat/cases/07-subqueries.sql#L37) | `WITH RECURSIVE c (x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 5) SELECT x FROM c;` | `[x] (1), (2), (3) and 2 more` | **Not supported** `Parse error: SELECT does not support WITH` |
| [41](../compat/cases/07-subqueries.sql#L41) | `SELECT grp FROM t UNION SELECT 'z';` | `[grp] ('a'), ('b'), ('c') and 1 more` | **Not supported** `Parse error: SELECT does not support UNION` |
| [42](../compat/cases/07-subqueries.sql#L42) | `SELECT grp FROM t UNION ALL SELECT grp FROM t WHERE n > 15;` | `[grp] ('a'), ('a'), ('a') and 3 more` | **Not supported** `Parse error: SELECT does not support UNION` |
| [43](../compat/cases/07-subqueries.sql#L43) | `SELECT id FROM t UNION SELECT n FROM t ORDER BY 1;` | `[id] (NULL), (1), (2) and 5 more` | **Not supported** `Parse error: SELECT does not support UNION` |
| [47](../compat/cases/07-subqueries.sql#L47) | `SELECT grp FROM t INTERSECT SELECT grp FROM t WHERE n > 15;` | `[grp] ('a'), ('b')` | **Not supported** `Parse error: SELECT does not support INTERSECT` |
| [48](../compat/cases/07-subqueries.sql#L48) | `SELECT grp FROM t EXCEPT SELECT grp FROM t WHERE n > 15;` | `[grp] ('c')` | **Not supported** `Parse error: SELECT does not support EXCEPT` |

## Expressions

[compat/cases/08-expressions.sql](../compat/cases/08-expressions.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| Arithmetic | Different | 4 | 1 |
| Integer overflow | Stricter | 1 | 2 |
| Text joined with \|\| | Stricter | 1 | 3 |
| Comparisons | Other names | 0 | 2 |
| NULL and three-valued logic | Stricter | 2 | 1 |
| IS NULL and IS NOT NULL | Same | 2 | 0 |
| IS and IS NOT between values | Same | 4 | 0 |
| IS DISTINCT FROM | Other names | 0 | 1 |
| ISNULL and NOTNULL | Other names | 0 | 1 |
| IN with a list | Same | 3 | 0 |
| BETWEEN | Same | 2 | 0 |
| CASE | Same | 2 | 0 |
| LIKE | Different | 3 | 1 |
| LIKE ... ESCAPE | Same | 1 | 0 |
| GLOB | Same | 3 | 0 |
| COLLATE | Same | 5 | 0 |
| COLLATE after a position in ORDER BY | Same | 3 | 0 |
| CAST | Stricter | 2 | 5 |
| Bitwise operators | Same | 6 | 0 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [13](../compat/cases/08-expressions.sql#L13) | `SELECT 5.5 % 2;` | `[5.5 % 2] (1.0)` | **Different** `[5.5 % 2] (1.5)`<br>*SQLite takes the whole part of each number.* |
| [18](../compat/cases/08-expressions.sql#L18) | `SELECT 9223372036854775807 + 1;` | `[9223372036854775807 + 1] (9.223372036854776e18)` | **Stricter** `Evaluation error: 9223372036854775807 + 1 does not fit an INTEGER`<br>*SQLite gives a real number.* |
| [19](../compat/cases/08-expressions.sql#L19) | `SELECT 9223372036854775807 * 2;` | `[9223372036854775807 * 2] (1.8446744073709552e19)` | **Stricter** `Evaluation error: 9223372036854775807 * 2 does not fit an INTEGER` |
| [27](../compat/cases/08-expressions.sql#L27) | `SELECT 'n' \|\| 1;` | `['n' \|\| 1] ('n1')` | **Stricter** `Parse error: \|\| takes TEXT, and 1 is INTEGER`<br>*SQLite writes the number as text.* |
| [28](../compat/cases/08-expressions.sql#L28) | `SELECT 1 \|\| 2;` | `[1 \|\| 2] ('12')` | **Stricter** `Parse error: \|\| takes TEXT, and 1 is INTEGER` |
| [29](../compat/cases/08-expressions.sql#L29) | `SELECT 'r' \|\| 2.5;` | `['r' \|\| 2.5] ('r2.5')` | **Stricter** `Parse error: \|\| takes TEXT, and 2.5 is REAL` |
| [33](../compat/cases/08-expressions.sql#L33) | `SELECT 1 < 2, 2 <= 2, 3 > 4, 'a' < 'b', 'B' < 'a', 1 <> 2, 1 != 1;` | `[1 < 2, 2 <= 2, 3 > 4, 'a' < 'b', 'B' < 'a', 1 <> 2, 1 != 1] (1, 1, 0, 1, 1, 1, 0)` | **Other names** `[1 < 2, 2 <= 2, 3 > 4, 'a' < 'b', 'B' < 'a', 1 <> 2, 1 <> 1] (1, 1, 0, 1, 1, 1, 0)` |
| [34](../compat/cases/08-expressions.sql#L34) | `SELECT 1 == 1;` | `[1 == 1] (1)` | **Other names** `[1 = 1] (1)` |
| [41](../compat/cases/08-expressions.sql#L41) | `SELECT NULL AND 0, NULL OR 1;` | `[NULL AND 0, NULL OR 1] (0, 1)` | **Stricter** `Parse error: 0 is INTEGER, which is not a condition`<br>*SQLite takes 0 as false and other numbers as true.* |
| [57](../compat/cases/08-expressions.sql#L57) | `SELECT 1 IS DISTINCT FROM NULL, NULL IS NOT DISTINCT FROM NULL;` | `[1 IS DISTINCT FROM NULL, NULL IS NOT DISTINCT FROM NULL] (1, 1)` | **Other names** `[1 IS DISTINCT FROM (NULL), NULL IS NOT DISTINCT FROM (NULL)] (1, 1)` |
| [61](../compat/cases/08-expressions.sql#L61) | `SELECT a ISNULL, a NOTNULL FROM t;` | `[a ISNULL, a NOTNULL] (0, 1), (0, 1), (1, 0)` | **Other names** `[a IS NULL, a IS NOT NULL] (0, 1), (0, 1), (1, 0)` |
| [84](../compat/cases/08-expressions.sql#L84) | `SELECT b FROM t WHERE b LIKE 'a%';` | `[b] ('Apple')` | **Different** `[b] no rows`<br>*SQLite's LIKE does not tell ASCII capitals from small letters.* |
| [116](../compat/cases/08-expressions.sql#L116) | `SELECT CAST(3.9 AS INTEGER);` | `[CAST(3.9 AS INTEGER)] (3)` | **Stricter** `Evaluation error: 3.9 cannot be read as INTEGER`<br>*SQLite drops the fraction.* |
| [118](../compat/cases/08-expressions.sql#L118) | `SELECT CAST('12abc' AS INTEGER);` | `[CAST('12abc' AS INTEGER)] (12)` | **Stricter** `Evaluation error: "12abc" cannot be read as INTEGER`<br>*SQLite takes the number at the start of the text, or 0.* |
| [119](../compat/cases/08-expressions.sql#L119) | `SELECT CAST('abc' AS INTEGER);` | `[CAST('abc' AS INTEGER)] (0)` | **Stricter** `Evaluation error: "abc" cannot be read as INTEGER` |
| [120](../compat/cases/08-expressions.sql#L120) | `SELECT CAST(X'41' AS TEXT);` | `[CAST(X'41' AS TEXT)] ('A')` | **Stricter** `Parse error: x'41' is BLOB, which is never read as TEXT` |
| [121](../compat/cases/08-expressions.sql#L121) | `SELECT CAST('a' AS BLOB);` | `[CAST('a' AS BLOB)] (X'61')` | **Stricter** `Parse error: 'a' is TEXT, which is never read as BLOB` |

## Functions

[compat/cases/09-functions.sql](../compat/cases/09-functions.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| lower, upper and length | Different | 2 | 1 |
| substr and substring | Other names | 1 | 1 |
| replace | Same | 1 | 0 |
| trim, ltrim and rtrim | Same | 4 | 0 |
| instr | Same | 1 | 0 |
| char and unicode | Different | 2 | 2 |
| quote and hex | Different | 3 | 2 |
| concat and concat_ws | Stricter | 2 | 1 |
| printf and format | Different | 9 | 5 |
| abs | Same | 1 | 0 |
| round | Same | 6 | 0 |
| max and min of several values | Different | 1 | 2 |
| Mathematical functions | Different | 1 | 3 |
| coalesce, ifnull and nullif | Different | 3 | 2 |
| iif | Different | 1 | 1 |
| typeof | Different | 1 | 1 |
| date, time and datetime | Different | 19 | 4 |
| strftime, julianday and unixepoch | Same | 9 | 0 |
| The current date and time | Same | 2 | 0 |
| json_extract | Different | 1 | 1 |
| json_type and json_valid | Same | 2 | 0 |
| json_object and json_array | Different | 2 | 3 |
| json and json_array_length | Same | 2 | 0 |
| -> and ->> | Different | 5 | 3 |
| json_each | Not supported | 0 | 1 |
| randomblob and random | Same | 2 | 0 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [8](../compat/cases/09-functions.sql#L8) | `SELECT upper('ção');` | `[upper('ção')] ('çãO')` | **Different** `[UPPER('ção')] ('ÇÃO')`<br>*SQLite's lower and upper change only ASCII letters.* |
| [13](../compat/cases/09-functions.sql#L13) | `SELECT substring('hello', 2);` | `[substring('hello', 2)] ('ello')` | **Other names** `[SUBSTR('hello', 2)] ('ello')` |
| [35](../compat/cases/09-functions.sql#L35) | `SELECT char(65, NULL);` | `[char(65, NULL)] ('A\0')` | **Different** `[CHAR(65, NULL)] (NULL)`<br>*FerrousDB gives NULL for what is made of NULL; SQLite takes it for the character 0.* |
| [37](../compat/cases/09-functions.sql#L37) | `SELECT unicode(char(0));` | `[unicode(char(0))] (NULL)` | **Different** `[UNICODE(CHAR(0))] (0)`<br>*SQLite gives NULL for a text that starts with the character 0.* |
| [44](../compat/cases/09-functions.sql#L44) | `SELECT quote(1 = 1);` | `[quote(1 = 1)] ('1')` | **Different** `[QUOTE(1 = 1)] ('true')`<br>*FerrousDB has a BOOLEAN type, which SQLite writes as 1 or 0.* |
| [46](../compat/cases/09-functions.sql#L46) | `SELECT quote(1e100);` | `[quote(1e100)] ('1.0e+100')` | **Different** `[QUOTE(1e100)] ('1e100')`<br>*FerrousDB writes a REAL with the fewest digits that read back as the same number.* |
| [52](../compat/cases/09-functions.sql#L52) | `SELECT concat('a', 1, NULL);` | `[concat('a', 1, NULL)] ('a1')` | **Stricter** `Parse error: CONCAT takes TEXT, and 1 is INTEGER`<br>*FerrousDB writes no number as text without CAST.* |
| [62](../compat/cases/09-functions.sql#L62) | `SELECT printf('%s\|%d', NULL, NULL);` | `[printf('%s\|%d', NULL, NULL)] ('\|0')` | **Different** `[PRINTF('%s\|%d', NULL, NULL)] (NULL)`<br>*FerrousDB gives NULL for what is made of NULL.* |
| [64](../compat/cases/09-functions.sql#L64) | `SELECT printf('%s', 12);` | `[printf('%s', 12)] ('12')` | **Stricter** `Parse error: PRINTF %s takes TEXT, and 12 is INTEGER`<br>*FerrousDB writes a number with %s only after CAST.* |
| [72](../compat/cases/09-functions.sql#L72) | `SELECT hex(printf('%s', 'a' \|\| char(0) \|\| 'b'));` | `[hex(printf('%s', 'a' \|\| char(0) \|\| 'b'))] ('61')` | **Different** `[HEX(PRINTF('%s', 'a' \|\| CHAR(0) \|\| 'b'))] ('610062')`<br>*SQLite's %s stops at a character 0.* |
| [73](../compat/cases/09-functions.sql#L73) | `SELECT printf('%c', 65);` | `[printf('%c', 65)] ('6')` | **Not supported** `Parse error: PRINTF does not support %c: use %d, %i, %f, %s, %x, %X, %o and %%, with the flags -, +, space and…` |
| [75](../compat/cases/09-functions.sql#L75) | `SELECT printf('%F', 1.25);` | `[printf('%F', 1.25)] ('')` | **Not supported** `Parse error: PRINTF does not support %F: use %d, %i, %f, %s, %x, %X, %o and %%, with the flags -, +, space and…`<br>*SQLite gives an empty string for this conversion.* |
| [94](../compat/cases/09-functions.sql#L94) | `SELECT max(3, 2.5);` | `[max(3, 2.5)] (3)` | **Different** `[MAX(3, 2.5)] (3.0)`<br>*FerrousDB makes whole numbers REAL among REALs.* |
| [96](../compat/cases/09-functions.sql#L96) | `SELECT min(2, 3.5);` | `[min(2, 3.5)] (2)` | **Different** `[MIN(2, 3.5)] (2.0)`<br>*FerrousDB makes whole numbers REAL among REALs.* |
| [102](../compat/cases/09-functions.sql#L102) | `SELECT ceil(1.2), floor(1.8);` | `no such function: ceil in SELECT ceil(1.2), floor(1.8); at offset 7` | **Looser** `[CEIL(1.2), FLOOR(1.8)] (2.0, 1.0)`<br>*This SQLite is built without its mathematical functions.* |
| [104](../compat/cases/09-functions.sql#L104) | `SELECT sqrt(16), power(2, 10);` | `no such function: sqrt in SELECT sqrt(16), power(2, 10); at offset 7` | **Looser** `[SQRT(16), POWER(2, 10)] (4.0, 1024.0)`<br>*This SQLite is built without its mathematical functions.* |
| [106](../compat/cases/09-functions.sql#L106) | `SELECT mod(7, 3);` | `no such function: mod in SELECT mod(7, 3); at offset 7` | **Looser** `[MOD(7, 3)] (1.0)`<br>*This SQLite is built without its mathematical functions.* |
| [114](../compat/cases/09-functions.sql#L114) | `SELECT ifnull(1, 2.5);` | `[ifnull(1, 2.5)] (1)` | **Different** `[IFNULL(1, 2.5)] (1.0)`<br>*FerrousDB makes whole numbers REAL among REALs.* |
| [116](../compat/cases/09-functions.sql#L116) | `SELECT coalesce(NULL, 1, 2.5);` | `[coalesce(NULL, 1, 2.5)] (1)` | **Different** `[COALESCE(NULL, 1, 2.5)] (1.0)`<br>*FerrousDB makes whole numbers REAL among REALs.* |
| [122](../compat/cases/09-functions.sql#L122) | `SELECT iif(1 > 0, 1, 2.5);` | `[iif(1 > 0, 1, 2.5)] (1)` | **Different** `[IIF(1 > 0, 1, 2.5)] (1.0)`<br>*FerrousDB makes whole numbers REAL among REALs.* |
| [128](../compat/cases/09-functions.sql#L128) | `SELECT typeof(1 > 0);` | `[typeof(1 > 0)] ('integer')` | **Different** `[TYPEOF(1 > 0)] ('boolean')`<br>*FerrousDB has a BOOLEAN type, which SQLite does not.* |
| [146](../compat/cases/09-functions.sql#L146) | `SELECT date('9999-12-15', 'end of month');` | `[date('9999-12-15', 'end of month')] (NULL)` | **Different** `[DATE('9999-12-15', 'end of month')] ('9999-12-31')`<br>*FerrousDB uses the last day of December 9999. SQLite gives NULL.* |
| [154](../compat/cases/09-functions.sql#L154) | `SELECT date('-4713-11-24', '-1 day');` | `[date('-4713-11-24', '-1 day')] (NULL)` | **Stricter** `Evaluation error: The time is before julian day 0, -4713-11-24 12:00:00, or after 9999-12-31`<br>*SQLite gives NULL for a time before julian day 0.* |
| [156](../compat/cases/09-functions.sql#L156) | `SELECT date('2024-02-30');` | `[date('2024-02-30')] ('2024-03-01')` | **Stricter** `Evaluation error: '2024-02-30' is not a time: write it as 2024-03-15, 2024-03-15 10:20:30, 10:20 or a number o…`<br>*SQLite takes it for the first of March.* |
| [158](../compat/cases/09-functions.sql#L158) | `SELECT date('2024-03-15', 'localtime');` | `[date('2024-03-15', 'localtime')] ('2024-03-14')` | **Stricter** `Parse error: 'localtime' cannot be computed: there is no time zone but UTC`<br>*FerrousDB has no time zone but UTC.* |
| [180](../compat/cases/09-functions.sql#L180) | `SELECT json_extract('{"a": {"b": [1, 2]}}', '$.a.b[1]');` | `[json_extract('{"a": {"b": [1, 2]}}', '$.a.b[1]')] (2)` | **Different** `[JSON_EXTRACT('{"a": {"b": [1, 2]}}', '$.a.b[1]')] ('2')`<br>*SQLite gives the value with the type it has in the JSON.* |
| [193](../compat/cases/09-functions.sql#L193) | `SELECT json_array(1 = 1);` | `[json_array(1 = 1)] ('[1]')` | **Different** `[JSON_ARRAY(1 = 1)] ('[true]')`<br>*FerrousDB has a BOOLEAN type, which SQLite writes as 1 or 0.* |
| [195](../compat/cases/09-functions.sql#L195) | `SELECT json_object('a', 1 = 0);` | `[json_object('a', 1 = 0)] ('{"a":0}')` | **Different** `[JSON_OBJECT('a', 1 = 0)] ('{"a":false}')`<br>*FerrousDB has a BOOLEAN type, which SQLite writes as 1 or 0.* |
| [197](../compat/cases/09-functions.sql#L197) | `SELECT json_array(1e-5);` | `[json_array(1e-5)] ('[1.0e-05]')` | **Different** `[JSON_ARRAY(1e-5)] ('[1e-5]')`<br>*FerrousDB writes a REAL with the fewest digits that read back as the same number.* |
| [210](../compat/cases/09-functions.sql#L210) | `SELECT '{"a": 2}' ->> '$.a';` | `['{"a": 2}' ->> '$.a'] (2)` | **Different** `['{"a": 2}' ->> '$.a'] ('2')`<br>*FerrousDB gives TEXT, as JSON_EXTRACT does.* |
| [212](../compat/cases/09-functions.sql#L212) | `SELECT max('{"n": 9}' ->> '$.n', '{"n": 10}' ->> '$.n');` | `[max('{"n": 9}' ->> '$.n', '{"n": 10}' ->> '$.n')] (10)` | **Different** `[MAX('{"n": 9}' ->> '$.n', '{"n": 10}' ->> '$.n')] ('9')`<br>*FerrousDB gives TEXT, so '9' is the larger.* |
| [214](../compat/cases/09-functions.sql#L214) | `SELECT '{"a": [1, 2]}' ->> '$.a[1]' = '2';` | `['{"a": [1, 2]}' ->> '$.a[1]' = '2'] (0)` | **Different** `['{"a": [1, 2]}' ->> '$.a[1]' = '2'] (1)`<br>*FerrousDB gives TEXT, which is equal to '2'; SQLite's INTEGER 2 is not.* |
| [220](../compat/cases/09-functions.sql#L220) | `SELECT value FROM json_each('[1, 2, 3]');` | `[value] (1), (2), (3)` | **Not supported** `Parse error: SELECT does not support a function in FROM` |

## Indexes

[compat/cases/10-indexes.sql](../compat/cases/10-indexes.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| CREATE INDEX | Same | 4 | 0 |
| Indexes of several columns, and DESC | Same | 2 | 0 |
| CREATE UNIQUE INDEX | Not supported | 0 | 2 |
| A UNIQUE index on values that repeat | Same | 1 | 0 |
| Partial indexes | Same | 2 | 0 |
| Indexes on expressions | Same | 2 | 0 |
| What an index finds after changes | Same | 5 | 0 |
| DROP INDEX | Same | 4 | 0 |
| REINDEX | Not supported | 0 | 1 |
| INDEXED BY and NOT INDEXED | Not supported | 0 | 2 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [24](../compat/cases/10-indexes.sql#L24) | `CREATE UNIQUE INDEX t_b ON t (b);` | `ran` | **Not supported** `Parse error: UNIQUE in CREATE INDEX is not supported` |
| [26](../compat/cases/10-indexes.sql#L26) | `INSERT INTO t VALUES (4, 30, 'x');` | `UNIQUE constraint failed: t.b` | **Looser**, after one above `ran, 1 row changed`<br>*SQLite refuses it.* |
| [61](../compat/cases/10-indexes.sql#L61) | `REINDEX kept_k;` | `ran` | **Not supported** `Parse error: sql parser error: Expected: an SQL statement, found: REINDEX at Line: 1, Column: 1` |
| [65](../compat/cases/10-indexes.sql#L65) | `SELECT k FROM kept INDEXED BY kept_k WHERE k = 1;` | `[k] (1)` | **Not supported** `Parse error: sql parser error: Expected: end of statement, found: WHERE at Line: 1, Column: 38` |
| [66](../compat/cases/10-indexes.sql#L66) | `SELECT k FROM kept NOT INDEXED WHERE k = 1;` | `[k] (1)` | **Not supported** `Parse error: sql parser error: Expected: end of statement, found: INDEXED at Line: 1, Column: 24` |

## Views

[compat/cases/11-views.sql](../compat/cases/11-views.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| CREATE VIEW | Same | 3 | 0 |
| Views that name their columns | Same | 2 | 0 |
| Views of aggregates and joins | Same | 4 | 0 |
| A view of a view | Same | 3 | 0 |
| A view follows its table | Same | 4 | 0 |
| A view in a join | Same | 2 | 0 |
| Changing rows through a view | Same | 3 | 0 |
| DROP VIEW | Same | 4 | 0 |
| Dropping a table that a view reads | Stricter | 1 | 1 |
| CREATE VIEW IF NOT EXISTS | Same | 3 | 0 |
| TEMP views | Not supported | 0 | 2 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [64](../compat/cases/11-views.sql#L64) | `DROP TABLE emp;` | `ran` | **Stricter** `Constraint violation: Table 'emp' cannot be dropped: view 'eng' uses it`<br>*SQLite drops the table and keeps the view.* |
| [74](../compat/cases/11-views.sql#L74) | `CREATE TEMP VIEW t1 AS SELECT 1 AS one;` | `ran` | **Not supported** `Parse error: TEMPORARY in CREATE VIEW is not supported` |
| [75](../compat/cases/11-views.sql#L75) | `SELECT * FROM t1;` | `[one] (1)` | **Stricter**, after one above `Table 't1' not found` |

## Triggers

[compat/cases/12-triggers.sql](../compat/cases/12-triggers.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| AFTER INSERT | Same | 3 | 0 |
| AFTER UPDATE, with OLD and NEW | Same | 3 | 0 |
| AFTER UPDATE OF a column | Same | 4 | 0 |
| AFTER DELETE | Same | 3 | 0 |
| WHEN | Same | 3 | 0 |
| Triggers with several statements | Same | 4 | 0 |
| A trigger that fails undoes the statement | Same | 3 | 0 |
| BEFORE | Not supported | 0 | 3 |
| RAISE | Not supported | 0 | 2 |
| INSTEAD OF, on a view | Not supported | 0 | 3 |
| DROP TRIGGER | Same | 5 | 0 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [71](../compat/cases/12-triggers.sql#L71) | `CREATE TRIGGER early BEFORE INSERT ON accounts BEGIN INSERT INTO log VALUES ('before', NEW.id, NEW.balance); E…` | `ran` | **Not supported** `Parse error: A BEFORE trigger is not supported` |
| [74](../compat/cases/12-triggers.sql#L74) | `INSERT INTO accounts VALUES (8, 8);` | `ran, 1 row changed`<br>then `log` has `[what, id, value] ('before', 8, 8)` | **Different**, after one above `ran, 1 row changed`<br>then `log` has `[what, id, value] no rows` |
| [75](../compat/cases/12-triggers.sql#L75) | `SELECT * FROM log;` | `[what, id, value] ('before', 8, 8)` | **Different**, after one above `[what, id, value] no rows` |
| [79](../compat/cases/12-triggers.sql#L79) | `CREATE TRIGGER guard BEFORE DELETE ON accounts BEGIN SELECT RAISE(ABORT, 'accounts are kept'); END;` | `ran` | **Not supported** `Parse error: A BEFORE trigger is not supported` |
| [83](../compat/cases/12-triggers.sql#L83) | `DELETE FROM accounts;` | `accounts are kept` | **Looser**, after one above `ran, 2 rows changed`<br>*SQLite refuses it with the trigger's message.* |
| [87](../compat/cases/12-triggers.sql#L87) | `CREATE TRIGGER into_rich INSTEAD OF INSERT ON rich BEGIN INSERT INTO accounts VALUES (NEW.id, NEW.balance); EN…` | `ran` | **Not supported** `Parse error: An INSTEAD OF trigger is not supported` |
| [90](../compat/cases/12-triggers.sql#L90) | `INSERT INTO rich VALUES (9, 900);` | `ran, 0 rows changed` | **Stricter**, after one above `Parse error: 'rich' is a view, not a table` |
| [91](../compat/cases/12-triggers.sql#L91) | `SELECT * FROM accounts;` | `[id, balance] (1, 100), (2, 50), (9, 900)` | **Different**, after one above `[id, balance] (1, 100), (2, 50)` |

## Transactions

[compat/cases/13-transactions.sql](../compat/cases/13-transactions.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| BEGIN and COMMIT | Same | 5 | 0 |
| ROLLBACK | Same | 5 | 0 |
| BEGIN DEFERRED, IMMEDIATE and EXCLUSIVE | Not supported | 0 | 6 |
| A statement that fails in a transaction | Same | 6 | 0 |
| Tables made in a transaction | Same | 5 | 0 |
| BEGIN in a transaction, COMMIT outside one | Same | 5 | 0 |
| SAVEPOINT, RELEASE and ROLLBACK TO | Same | 12 | 0 |
| Savepoints with the same name | Same | 12 | 0 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [24](../compat/cases/13-transactions.sql#L24) | `BEGIN DEFERRED;` | `ran` | **Not supported** `Parse error: A transaction mode in BEGIN is not supported` |
| [25](../compat/cases/13-transactions.sql#L25) | `COMMIT;` | `ran` | **Stricter**, after one above `Parse error: There is no transaction to COMMIT` |
| [26](../compat/cases/13-transactions.sql#L26) | `BEGIN IMMEDIATE;` | `ran` | **Not supported**, after one above `Parse error: A transaction mode in BEGIN is not supported` |
| [27](../compat/cases/13-transactions.sql#L27) | `COMMIT;` | `ran` | **Stricter**, after one above `Parse error: There is no transaction to COMMIT` |
| [28](../compat/cases/13-transactions.sql#L28) | `BEGIN EXCLUSIVE TRANSACTION;` | `ran` | **Not supported**, after one above `Parse error: A transaction mode in BEGIN is not supported` |
| [29](../compat/cases/13-transactions.sql#L29) | `END TRANSACTION;` | `ran` | **Stricter**, after one above `Parse error: There is no transaction to COMMIT` |

## ALTER TABLE

[compat/cases/14-alter.sql](../compat/cases/14-alter.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| RENAME TO | Same | 3 | 0 |
| ADD COLUMN | Same | 5 | 0 |
| RENAME COLUMN | Same | 3 | 0 |
| DROP COLUMN | Different | 3 | 1 |
| A renamed column in a view and an index | Stricter | 2 | 2 |
| ADD CONSTRAINT | Same | 2 | 0 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [35](../compat/cases/14-alter.sql#L35) | `ALTER TABLE t DROP COLUMN id;` | `cannot drop PRIMARY KEY column: "id"` | **Looser** `ran`<br>*SQLite does not drop a PRIMARY KEY.* |
| [41](../compat/cases/14-alter.sql#L41) | `ALTER TABLE t RENAME COLUMN name TO title;` | `ran` | **Stricter** `Constraint violation: Table 't' cannot be changed like this: view 'names' uses what it has` |
| [42](../compat/cases/14-alter.sql#L42) | `SELECT * FROM names;` | `[title] ('a'), ('b')` | **Other names**, after one above `[name] ('a'), ('b')` |

## PRAGMA, the schema and other statements

[compat/cases/15-schema.sql](../compat/cases/15-schema.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| PRAGMA foreign_keys | Same | 2 | 0 |
| PRAGMA table_info and index_list | Not supported | 0 | 3 |
| PRAGMA user_version | Not supported | 0 | 2 |
| Other PRAGMAs | Not supported | 0 | 3 |
| sqlite_schema | Stricter | 0 | 2 |
| EXPLAIN | Different | 0 | 1 |
| ANALYZE and VACUUM | Not supported | 0 | 2 |
| ATTACH | Not supported | 0 | 3 |
| Schema-qualified names | Not supported | 3 | 2 |
| Comments | Other names | 1 | 1 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [14](../compat/cases/15-schema.sql#L14) | `PRAGMA table_info(t);` | `[cid, name, type, notnull, dflt_value, pk] (0, 'id', 'INTEGER', 0, NULL, 1), (1, 'name', 'TEXT', 1, '''x''', 0…` | **Not supported** `Parse error: PRAGMA table_info is not supported` |
| [15](../compat/cases/15-schema.sql#L15) | `SELECT name, type FROM pragma_table_info('t');` | `[name, type] ('id', 'INTEGER'), ('name', 'TEXT')` | **Not supported** `Parse error: SELECT does not support a function in FROM` |
| [16](../compat/cases/15-schema.sql#L16) | `PRAGMA index_list(t);` | `[seq, name, unique, origin, partial] (0, 't_name', 0, 'c', 0)` | **Not supported** `Parse error: PRAGMA index_list is not supported` |
| [20](../compat/cases/15-schema.sql#L20) | `PRAGMA user_version;` | `[user_version] (0)` | **Not supported** `Parse error: PRAGMA user_version is not supported` |
| [21](../compat/cases/15-schema.sql#L21) | `PRAGMA user_version = 3;` | `ran` | **Not supported** `Parse error: PRAGMA user_version is not supported` |
| [25](../compat/cases/15-schema.sql#L25) | `PRAGMA journal_mode;` | `[journal_mode] ('memory')` | **Not supported** `Parse error: PRAGMA journal_mode is not supported` |
| [26](../compat/cases/15-schema.sql#L26) | `PRAGMA integrity_check;` | `[integrity_check] ('ok')` | **Not supported**, after one above `Parse error: PRAGMA integrity_check is not supported` |
| [27](../compat/cases/15-schema.sql#L27) | `PRAGMA foreign_key_check;` | `[table, rowid, parent, fkid] no rows` | **Not supported**, after one above `Parse error: PRAGMA foreign_key_check is not supported` |
| [31](../compat/cases/15-schema.sql#L31) | `SELECT type, name FROM sqlite_schema;` | `[type, name] ('index', 't_name'), ('table', 't')` | **Stricter** `Table 'sqlite_schema' not found` |
| [32](../compat/cases/15-schema.sql#L32) | `SELECT name FROM sqlite_master WHERE type = 'table';` | `[name] ('t')` | **Stricter** `Table 'sqlite_master' not found` |
| [36](../compat/cases/15-schema.sql#L36) | `EXPLAIN QUERY PLAN SELECT * FROM t WHERE name = 'a';` | `[id, parent, notused, detail] (2, 0, 56, 'SEARCH t USING COVERING INDEX t_name (na…')` | **Different** `[id, parent, detail] (1, 0, 'SEARCH t USING INDEX t_name (name = ?)')` |
| [40](../compat/cases/15-schema.sql#L40) | `ANALYZE;` | `ran` | **Not supported** `Parse error: sql parser error: Expected: TABLE, found: ; at Line: 1, Column: 8` |
| [41](../compat/cases/15-schema.sql#L41) | `VACUUM;` | `ran` | **Not supported**, after one above `Parse error: sql parser error: Expected: an SQL statement, found: VACUUM at Line: 1, Column: 1` |
| [45](../compat/cases/15-schema.sql#L45) | `ATTACH DATABASE ':memory:' AS other;` | `ran` | **Not supported** `Parse error: Unsupported SQL command: ATTACH DATABASE` |
| [46](../compat/cases/15-schema.sql#L46) | `CREATE TABLE other.x (a INTEGER);` | `ran` | **Not supported**, after one above `Parse error: A schema before the name of a table, as in other.x, is not supported` |
| [47](../compat/cases/15-schema.sql#L47) | `DETACH other;` | `ran` | **Not supported**, after one above `Parse error: Unsupported SQL command: DETACH other` |
| [52](../compat/cases/15-schema.sql#L52) | `SELECT main.t.id FROM main.t;` | `[id] (1)` | **Not supported** `Parse error: A schema before the name of a table, as in main.t, is not supported`<br>*FerrousDB refuses an unquoted schema qualifier, even main.* |
| [53](../compat/cases/15-schema.sql#L53) | `CREATE TABLE main.scoped (a INTEGER);` | `ran` | **Not supported** `Parse error: A schema before the name of a table, as in main.scoped, is not supported` |
| [60](../compat/cases/15-schema.sql#L60) | `SELECT 1 -- to the end of the line ;` | `[1 -- to the end of the line] (1)` | **Other names** `[1] (1)` |

## Deliberate differences in engine semantics

[compat/cases/16-engine-semantics.sql](../compat/cases/16-engine-semantics.sql)

| Feature | Status | Same | Not the same |
|---|---|---:|---:|
| REAL cast to TEXT | Different | 0 | 1 |
| HEX of NULL | Different | 0 | 1 |
| ORDER BY result-column name | Different | 1 | 1 |
| Untyped view column | Stricter | 1 | 1 |
| Dropping the last regular column | Different | 1 | 1 |
| Constant SET with no matching row | Stricter | 3 | 2 |
| Foreign keys inside a trigger | Stricter | 4 | 2 |

| Line | Statement | SQLite | FerrousDB |
|---|---|---|---|
| [11](../compat/cases/16-engine-semantics.sql#L11) | `SELECT CAST(1e16 AS TEXT) AS written;` | `[written] ('10000000000000000.0')` | **Different** `[written] ('1e16')`<br>*FerrousDB uses the shortest representation that reads back as the same number.* |
| [16](../compat/cases/16-engine-semantics.sql#L16) | `SELECT HEX(NULL) AS written;` | `[written] ('')` | **Different** `[written] (NULL)`<br>*FerrousDB propagates NULL and SQLite returns empty text.* |
| [21](../compat/cases/16-engine-semantics.sql#L21) | `SELECT a.id AS id, b.name FROM a JOIN b ON a.id = b.id ORDER BY name;` | `ambiguous column name: name in SELECT a.id AS id, b.name FROM a JOIN b ON a.id = b.id ORDER BY name; at offset…` | **Looser** `[id, name] (2, 'a'), (1, 'b')`<br>*FerrousDB resolves name to the result column b.name even without AS.* |
| [27](../compat/cases/16-engine-semantics.sql#L27) | `CREATE VIEW untyped AS SELECT NULL % 3 AS c FROM a;` | `ran` | **Stricter** `Parse error: Column c of view 'untyped' has no type: give it one with CAST`<br>*FerrousDB requires each view column to have a type.* |
| [34](../compat/cases/16-engine-semantics.sql#L34) | `ALTER TABLE generated_only DROP COLUMN a;` | `error in table generated_only after drop column: must have at least one non-generated column` | **Looser** `ran`<br>*FerrousDB allows the table to keep only its generated column.* |
| [41](../compat/cases/16-engine-semantics.sql#L41) | `UPDATE numbers SET i = CAST('x' AS INTEGER) WHERE 1 = 0;` | `ran, 0 rows changed` | **Stricter** `Evaluation error: "x" cannot be read as INTEGER`<br>*FerrousDB validates a constant SET value even for an empty result.* |
| [43](../compat/cases/16-engine-semantics.sql#L43) | `UPDATE numbers SET r = 9007199254740993 WHERE 1 = 0;` | `ran, 0 rows changed` | **Stricter**, after one above `Type mismatch for column 'r'`<br>*This INTEGER is not representable exactly as a REAL.* |
| [56](../compat/cases/16-engine-semantics.sql#L56) | `INSERT INTO events VALUES (19), (20), (3);` | `ran, 3 rows changed` | **Stricter** `Constraint violation: FOREIGN KEY constraint failed: parent references tree.id (in trigger 'store_event')`<br>*FerrousDB checks the foreign key after each trigger statement. SQLite sees parent 3 at the end of the outer INSERT.* |
| [57](../compat/cases/16-engine-semantics.sql#L57) | `SELECT id, parent FROM tree ORDER BY id;` | `[id, parent] (3, 3), (19, 3), (20, 3)` | **Different**, after one above `[id, parent] no rows` |
