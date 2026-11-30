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
- [JOIN](#join)
- [Constraints](#constraints)
- [Changing a table](#changing-a-table)
- [Indexes](#indexes)
- [Triggers](#triggers)
- [Views](#views)
- [Transactions](#transactions)
- [Parser limits](#parser-limits)
- [Error messages](#error-messages)
- [REPL commands and where a statement ends](#repl-commands-and-where-a-statement-ends)

## Statements

| Statement | Form accepted |
|-----------|---------------|
| Create a table | `CREATE TABLE [IF NOT EXISTS] name (column definition, ... [, table constraint, ...]) [STRICT]` |
| Drop a table | `DROP TABLE [IF EXISTS] name` (`RESTRICT` is accepted; `CASCADE` is not) |
| Change a table | `ALTER TABLE name change, ...` (see [Changing a table](#changing-a-table)) |
| Create an index | `CREATE INDEX [IF NOT EXISTS] [name] ON table [USING BTREE \| HASH] (key [ASC \| DESC], ...) [WHERE condition]` |
| Drop an index | `DROP INDEX [IF EXISTS] name` |
| Create a view | `CREATE VIEW [IF NOT EXISTS] name [(column, ...)] AS SELECT ...` (see [Views](#views)) |
| Drop a view | `DROP VIEW [IF EXISTS] name` |
| Create a trigger | `CREATE TRIGGER [IF NOT EXISTS] name AFTER event ON table [FOR EACH ROW] [WHEN condition] BEGIN statement; ... END` (see [Triggers](#triggers)) |
| Drop a trigger | `DROP TRIGGER [IF EXISTS] name` |
| Insert | `INSERT INTO table [(column, ...)] VALUES (expression, ...), (expression, ...), ...`, `INSERT INTO table DEFAULT VALUES` |
| Select | `SELECT [DISTINCT] item, ... [FROM table-or-view [[AS] alias] [JOIN ...]] [WHERE ...] [GROUP BY ...] [HAVING ...] [ORDER BY ...] [LIMIT n] [OFFSET n]` |
| Update | `UPDATE table SET column = expression, ... [WHERE ...]` |
| Delete | `DELETE FROM table [WHERE ...]` (`DELETE table WHERE ...` is also read) |
| Transaction | `BEGIN`, `BEGIN WORK`, `BEGIN TRANSACTION`, `START TRANSACTION`, `COMMIT`, `COMMIT WORK`, `END` (same as `COMMIT`), `ROLLBACK`, `ROLLBACK WORK`, `ROLLBACK TRANSACTION` |

`STRICT` is what always happens here: no column takes values of another type.
`PRAGMA foreign_keys = ON` is accepted for the same reason, and `PRAGMA foreign_keys`
gives 1.

Keywords are not case sensitive. Names are (see below). A statement may end with
`;`; several statements may share a line when each ends with `;`. SQL comments
(`-- ...` and `/* ... */`) are allowed.

Refused, with the message in brackets:

- `ALTER INDEX`, `ALTER VIEW`, `TRUNCATE`, `EXPLAIN`, `SET` (`Unsupported SQL command`).
- `PRAGMA` of anything else, and `PRAGMA foreign_keys = OFF`
  (`PRAGMA foreign_keys = OFF, as foreign keys are always enforced, is not supported`).
- `CREATE VIEW` with `OR REPLACE`, `MATERIALIZED`, `TEMPORARY` or `WITH CHECK OPTION`.
- `INSERT ... SELECT` (`INSERT without VALUES, as in INSERT ... SELECT, is not supported`),
  `INSERT OR IGNORE`, `INSERT OR REPLACE`.
- `CREATE TABLE ... AS SELECT`, `CREATE TABLE ... LIKE`, `OR REPLACE`, `TEMPORARY`,
  `WITHOUT ROWID`.
- `DROP TABLE a, b` (`DROP with several names is not supported`) and `DROP ... CASCADE`.
- `CREATE UNIQUE INDEX` (`UNIQUE in CREATE INDEX is not supported`), `USING GIST` and
  other index methods, and `NULLS FIRST` or `LAST` in an index.
- `SAVEPOINT`, `ROLLBACK TO`, `COMMIT AND CHAIN`.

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
- Only `SELECT`, `INSERT`, `UPDATE` and `DELETE` have parameters.
- The statement log has the statement with its values, as it always does.

## NULL and three-valued logic

- A comparison with `NULL` is unknown, not false. `WHERE price = NULL` matches no row; use `IS NULL` and `IS NOT NULL`.
- `AND`, `OR` and `NOT` use SQL's three-valued logic. A `WHERE` keeps only the rows where the condition is true.
- A `CHECK` passes when its condition is true *or unknown*, so `CHECK (x > 1)` accepts `NULL`.
- A `UNIQUE` column accepts several `NULL`s. A `PRIMARY KEY` column accepts none.
- `COUNT(*)` counts all rows; `COUNT(column)` counts the non-`NULL` values. `SUM`, `AVG`, `MIN` and `MAX` ignore `NULL`s.
  `SUM` and `AVG` over no non-`NULL` values are `NULL`; `COUNT(*)` over no rows is `0`.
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
| `a \|\| b` | `TEXT`, of two `TEXT`s. Use `CAST` to join a number |
| `LOWER(a)`, `UPPER(a)`, `TRIM(a)` | `TEXT`, of a `TEXT`. `TRIM` takes the spaces from both ends |
| `LENGTH(a)` | The number of characters of a `TEXT`, or of bytes of a `BLOB` |
| `SUBSTR(a, start [, count])` | A part of a `TEXT`. The first character is 1, and the last one is -1. `SUBSTRING(a, 1, 2)` and `SUBSTRING(a FROM 1 FOR 2)` are read too |
| `REPLACE(a, from, to)` | `TEXT`, of three `TEXT`s |
| `ABS(a)` | A number without its sign |
| `COALESCE(a, b, ...)` | The first one that is not `NULL`. They have to be of one type; whole numbers become `REAL` among `REAL`s |
| `NULLIF(a, b)` | `a`, or `NULL` if it is equal to `b` |
| `HEX(a)` | The bytes of a `TEXT` or a `BLOB` as `TEXT`, two digits each |
| `RANDOMBLOB(n)` | A `BLOB` of `n` bytes that nobody can tell beforehand, another each time |
| `CURRENT_TIMESTAMP` | The time of the statement in UTC, as `TEXT`: `2026-11-29 18:05:00`. It is the same for all that the statement does |
| `JSON_VALID(a)` | Whether a `TEXT` is JSON |
| `JSON_TYPE(a [, path])` | What the value at a path of a JSON is: `object`, `array`, `text`, `integer`, `real`, `true`, `false` or `null` |
| `JSON_EXTRACT(a, path)` | The value at a path of a JSON, as `TEXT` |
| `CASE WHEN condition THEN b ... [ELSE c] END` | What the first condition that is true gives, or `NULL` without one and without `ELSE` |
| `CASE a WHEN b THEN c ... [ELSE d] END` | The same for `a = b` |
| `CAST(a AS type)` | The value read as another type |
| `(condition)` | A `BOOLEAN`, as in `(a > 1) = b` |

- What is computed from a `NULL` is `NULL`, except in `COALESCE`, `NULLIF`, `CASE` and conditions.
- `*`, `/`, `%` and `||` are applied before `+` and `-`, from left to right.
- Types are checked before any row is read: `name + 1` fails with
  `+ takes INTEGER or REAL, and name is TEXT`. Nothing is converted without `CAST`.
- What has no value is an error, and not `NULL`: a division by zero, an `INTEGER` that does
  not fit 64 bits, a `REAL` that would be infinite, a text of more than 256 MiB, and a `CAST` of
  a text that is not a number.
  The message is `Evaluation error: 10 / 0 divides by zero`. The statement changes nothing.
  `AND` and `OR` stop at what decides them, so `n <> 0 AND 10 / n > 1` is safe.
- `CAST` does not round: `CAST(2.5 AS INTEGER)` is an error and `CAST(2.0 AS INTEGER)` is 2.
- `SET` is computed on the row as it was before the statement, so `SET a = b, b = a` swaps
  two columns. The result has to be of the type of the column.
- A path in a JSON is `$` and then `.name`, `."a name"`, `[0]` or `[#-1]`, the last element.
  `JSON_TYPE` and `JSON_EXTRACT` are `NULL` where there is nothing, and fail if the text is
  not JSON.
- `JSON_EXTRACT` is always `TEXT`: that of a text, the digits of a number as they are written,
  `true` or `false`, and JSON without spaces for an array or an object. It is `NULL` for
  `null`. Use `CAST` for a number. (SQLite gives a value of its own type, and 1 for `true`.)
- `CURRENT_TIMESTAMP` and `RANDOMBLOB` cannot be in a `CHECK`, in a generated column nor in an
  index, which have to be the same whenever they are looked at.
- Refused: other functions (`Unknown function SOUNDEX`), `a::type`, `TRY_CAST`, `^`, `&`, `|`,
  `+a`, and subqueries.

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
- `IS NULL`, `IS NOT NULL`, `AND`, `OR`, `NOT` and parentheses.
- `a LIKE pattern`, where `%` is any text and `_` is one character. It is case sensitive in
  all letters, unlike that of SQLite; `ILIKE` is not, also in letters such as `Ç`. With
  `ESCAPE '!'`, the characters after a `!` stand for themselves. Without it no character does.
- `a IN (b, c, ...)` and `a BETWEEN low AND high`, which includes both ends.
- `NOT LIKE`, `NOT ILIKE`, `NOT IN` and `NOT BETWEEN`.
- A `BOOLEAN` on its own: `WHERE active`, `WHERE true`.
- Both sides can be any [expression](#expressions). In a `SELECT`, a column may be
  written with its table name or alias: `v.n = 1`, `s.price = 7`.
- What is applied to a condition needs it in brackets, as in `(a = 1) = b` and
  `(a < b) IS NULL`: `a < b < c` is refused.
- Refused: `IS TRUE`, `IS DISTINCT FROM`, `SIMILAR TO`, `RLIKE`, `ANY` and `ALL`
  (`Unsupported condition ... use =, !=, <, ...`), `EXISTS`, `IN (SELECT ...)` and other subqueries.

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
[[INNER | LEFT [OUTER]] JOIN table [[AS] alias] ON condition] ...
[CROSS JOIN table [[AS] alias]] ...
[WHERE condition]
[GROUP BY key, ...]
[HAVING condition]
[ORDER BY key [ASC | DESC] [NULLS FIRST | NULLS LAST], ...]
[LIMIT n] [OFFSET n]
```

- Items are `*`, `table.*` and [expressions](#expressions), in which there can be aggregates:
  `COUNT(*)`, `COUNT(a)`, `SUM(a)`, `AVG(a)`, `MIN(a)` and `MAX(a)`, of any expression, each
  optionally with `DISTINCT` inside the brackets. `SUM(price * n) / COUNT(*)` is an item.
- Without `AS`, a column of the result has its own name, and an expression is called as it is
  written, with the spaces and the parentheses it needs.
- A `SELECT` without `FROM` has one row: `SELECT 1 + 1`. With a column, `*` or an aggregate it
  fails with `No FROM clause in SELECT statement: there is no table for column 'a'`.
- `SUM` has the type of what it adds up. Over integers it fails with `SUM(a) does not fit an INTEGER: ...` only when the total does not fit 64 bits; over reals, with `SUM(a) does not fit a REAL`, also when only the total of the rows so far does not. `AVG` is a `REAL`, and fails with its total.
- `SUM` and `AVG` are of numbers: `SELECT SUM(note) FROM sales` gives `Type mismatch for column 'note'`. `MIN` and `MAX` work on every type; text is compared by code point.
- Without `ORDER BY`, rows come in insertion order, and groups in the order of their first row.
- `ORDER BY` accepts an expression, an alias from the select list or a position (`ORDER BY 1`).
  `GROUP BY` does too, but for aggregates. What is the same for every row, such as
  `ORDER BY 'name'`, is refused.
- An item, `HAVING` or `ORDER BY` can have what is grouped by inside: `SELECT (a % 2) * 10` with
  `GROUP BY a % 2`. A column that is neither grouped nor inside an aggregate fails with
  `Column 'id' has to be in GROUP BY or in an aggregate such as MIN(id)`.
- `HAVING` is a condition on the groups: `HAVING COUNT(*) > 1`.
- `LIMIT 0` returns no rows. A negative `LIMIT` fails with `LIMIT needs a number of rows, not -1`.
  `OFFSET` works without `LIMIT`.
- Refused clauses and forms: `UNION` and other set operations, subqueries in `FROM`, `WITH`,
  window functions (`OVER`), `FETCH` (use `LIMIT`), `TOP`, `DISTINCT ON`, `FOR UPDATE`, `INTO`.
  Each one is named in its error message.

```sql
SELECT city, COUNT(*), SUM(price), MIN(price), MAX(note) FROM sales GROUP BY city;
SELECT city, COUNT(price) AS n FROM sales GROUP BY city HAVING COUNT(price) > 0 ORDER BY n DESC;
SELECT COUNT(DISTINCT price), SUM(DISTINCT price) FROM sales;
SELECT AVG(price) FROM sales;
SELECT city FROM sales UNION SELECT city FROM sales;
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
Error: Parse error: SELECT does not support UNION
Error: Parse error: Column 'id' has to be in GROUP BY or in an aggregate such as MIN(id)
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

## JOIN

A `SELECT` can read several tables and views, put together from left to right.

- `JOIN` (or `INNER JOIN`) has the pairs of rows that the condition in `ON` is true for.
  `LEFT JOIN` has those too, and once each row on its left that goes with none, with `NULL`
  in the columns of the other table. `CROSS JOIN` has every pair.
- `ON` is any [condition](#conditions-where-check) on the tables on its left and the one it joins.
- A name that several of the tables have needs the one of its table, or its alias:
  `The name 'id' is ambiguous`. A table that is read twice needs an alias.
- `*` has the columns of all the tables, and `t.*` those of one. A column of the result is
  called as it is in its table. When two would have the same name, both have the one of
  their table before it, such as `people.name`.
- Rows come in the order of the first table, and then in that of the next.
- Columns of one type that have to be equal are looked up, in an index of the joined table
  if there is one. Other conditions are tested for every pair of rows.
- What a `WHERE` says of the tables that are already put together is tested before the next
  one is joined, so the rows it leaves out are joined with nothing: in
  `FROM a JOIN b ON ... WHERE a.n = 1 AND b.s = 'x'`, only the rows of `a` with that `n` are
  joined. This is for the parts of a `WHERE`, between its `AND`s, that cannot fail, such as
  comparisons, `LIKE`, `IN`, `BETWEEN` and `IS NULL` of columns and values. A part that can
  fail, such as a division, is tested after all the joins, and so is what comes after it.
  The rows and the errors are the same as if all of it were.
- Refused, each with its name: `RIGHT JOIN`, `FULL JOIN`, `NATURAL JOIN`, `USING`, `JOIN` without
  `ON`, a comma in `FROM`, `rowid`, and `JOIN` in `UPDATE` and `DELETE`.

```sql
CREATE TABLE cities (id INT PRIMARY KEY, name TEXT);
CREATE TABLE people (id INT PRIMARY KEY, name TEXT, city INT REFERENCES cities (id));
INSERT INTO cities VALUES (1, 'Rio'), (2, 'Porto'), (3, 'Faro');
INSERT INTO people VALUES (1, 'Ann', 1), (2, 'Bob', 2), (3, 'Cy', NULL), (4, 'Di', 1);
SELECT p.name, c.name AS city FROM people AS p JOIN cities AS c ON p.city = c.id;
SELECT people.name, cities.name FROM people LEFT JOIN cities ON city = cities.id WHERE people.id > 2;
SELECT c.name, COUNT(p.id) AS people FROM cities c LEFT JOIN people p ON p.city = c.id GROUP BY c.name ORDER BY people DESC, c.name;
SELECT name FROM people JOIN cities ON city = cities.id;
SELECT people.id FROM people RIGHT JOIN cities ON true;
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
Error: Parse error: SELECT does not support RIGHT JOIN; use LEFT JOIN from the other side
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
| `DEFAULT value` | What a new row has in the column when the `INSERT` leaves it out. The value is an [expression](#expressions) without columns, of the type of the column. It is computed once, or for each row if it has `CURRENT_TIMESTAMP` or `RANDOMBLOB`. |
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
  point to them along.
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
byb on t (b)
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
  fails with `Column a of table 't' already has an index, 't_a'`.
- A row that an expression of an index has no value for is refused, as in a division by zero
  (`Index 'i' has no place for a row: 100 / 0 divides by zero`).
- An index cannot name `rowid`, nor use `CURRENT_TIMESTAMP` or `RANDOMBLOB`.
- `CREATE INDEX IF NOT EXISTS name ...` prints `Index 'name' already exists` when it exists.
- `DROP TABLE` drops the table's indexes too.
- `INSERT`, `UPDATE` and `DELETE` keep the indexes up to date. An index on one column and of
  all the rows is used in two ways. A [`JOIN`](#join) finds with it the rows of the table it
  joins. And a `WHERE` that says what the column is equal to reads only the rows with those
  values, and not the whole table: `n = 1`, `n IN (1, 2)`, `n = 1 AND name LIKE 'a%'`. That is
  so in `SELECT`, `UPDATE` and `DELETE`, for the first table of a `FROM`, with values of the
  type of the column, and when no part of the `WHERE` can fail as a division can. It is so for
  the first table of a [view](#views) too, with what is asked of the view.
- Any other `WHERE` reads every row, such as `n > 1` and `n = 1 OR m = 2`, and `ORDER BY` never
  reads an index. The result is the same with and without one. An index is not a constraint
  either, and a `PRIMARY KEY` has no index unless one is created.
- `DROP INDEX nope` fails with `Index on 'nope' not found`. The wording says "on" although the name given is the index's name.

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
- Triggers are fired when the statement has made all its changes, those of foreign keys
  included, and its constraints were checked. So the statements of a trigger see all the rows
  as they were left. (SQLite fires them after each row.)
- Those of one row are fired in the order of their names. Rows that a foreign key changes fire
  them too.
- A trigger is not fired by what it does itself, directly or through others. Triggers fire
  one another up to 16 deep.
- `UPDATE OF a` is fired when the statement sets `a`, also to the value that it had.
- What a trigger does is part of the statement. If it fails, nothing of the statement is left,
  and the message ends with the name of the trigger.
- What a trigger names has to be there, and of types that make sense, when it is created. A
  table it uses cannot be dropped or renamed afterwards, nor a column of it dropped, renamed or
  changed to a type that it cannot work with. The triggers of a table go with it.
- Each row a trigger is fired for runs its statements. One that finds its row with
  `WHERE id = NEW.id` reads every row of the table, unless `id` has an [index](#indexes), and
  then takes a time that grows with the square of the rows: 1.0 s for 10,000 of 10,000 rows
  without an index and 0.2 s with one, in a test.
- Refused: `BEFORE`, `INSTEAD OF`, `FOR EACH STATEMENT`, several events, `TEMPORARY`,
  `OR REPLACE`, `SELECT` (and so `RAISE`) in the body, and parameters. A trigger is refused
  whole: the statements between its `BEGIN` and its `END;` are not run by themselves.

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
- It makes no more rows than the statement that reads it wants, where it can tell. The parts of a
  `WHERE` or an `ON` that name only its columns are tested on the rows it is made of, before they
  are joined, sorted or grouped, and an index of a table may answer them. With an index on
  `p (name)`, `SELECT * FROM cheap WHERE what = 'pen'` reads only the rows of `p` with that name.
  So are the values that a column of it has to be equal to in a `JOIN`, if they are 32 or fewer.
  Columns that the statement does not name are not computed. With a `LIMIT`, and no `WHERE`,
  `ORDER BY`, `DISTINCT` or groups, it stops at the last row of that.
- The rows and the errors are the same as if it made them all. So nothing is left out where
  something may fail for a row, as arithmetic, `CAST`, `SUM` and `AVG` may, be it in the view or
  in the `WHERE` and the `ON`s that read it. `10 / n` in a view fails for a row where `n` is 0,
  whatever rows are asked for. Nor are rows left out of a view with a `LIMIT` or an `OFFSET`, or by
  columns of a view with `GROUP BY` that are not made of what it groups by.
- The names of its columns are those of the `SELECT`, or the ones listed after its name.
  No two can be the same. Their types are those of what is selected.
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
- If `COMMIT` cannot write the file, it fails (for example `IO error: Permission denied (os error 13)`), and the transaction stays open with its changes. It can be committed again or rolled back.
- When the REPL ends with a transaction open, the transaction is rolled back and the REPL prints a warning. With `--command` the same is an error and the exit status is 1.
- A process that is killed while a transaction is open loses the transaction; the file keeps the state from before `BEGIN`.
- `SAVEPOINT`, `ROLLBACK TO`, `COMMIT AND CHAIN` and nested transactions are refused.
- Outside a transaction every change is its own transaction: it is saved to the file before the statement reports success.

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
| `IO error: ...` | The file could not be read or written. |
| `Database '...' is already open in another session` | Another process has the file open. |
| `'...' is not a valid FerrousDB file: ...` | The file is not a database, or it is damaged: every byte of it is covered by a checksum. |
| `'...' was made by a newer version of FerrousDB (file format n)` | The file has what this version does not know. It is left alone. |

## REPL commands and where a statement ends

Dot commands (also `exit` and `quit` without the dot):

| Command | Does |
|---------|------|
| `.help` | Prints the list of commands and the rule below. |
| `.tables` | Lists the tables and the views, one per line. |
| `.schema [TABLE]` | Prints the statement that creates every table, view and trigger, or one table with its triggers, or one view. |
| `.indexes [TABLE]` | Lists the indexes as `name on table (column)`, with all their keys and their `WHERE`. |
| `.read FILE` | Runs the statements in the file. Errors name the file and the lines. |
| `.exit`, `.quit`, `exit`, `quit` | Leaves the REPL. |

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
