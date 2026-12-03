# FerrousDB

An SQL database engine written in Rust, inspired by SQLite. The whole database is kept
in memory and saved to one file. It is three things:

- `ferrous_db`, a library
- `ferrousdb`, a command-line shell
- `ferrousdb-gui`, a desktop client in [gui/](gui), with its interface in Portuguese

> [!CAUTION]
> This project is only for educational purposes. It is not recommended for production.

## Features

- **Tables:** `CREATE`, `ALTER` and `DROP TABLE`, with `NOT NULL`, `UNIQUE`,
  `PRIMARY KEY`, `CHECK`, `DEFAULT` and `REFERENCES` (with `CASCADE` and `SET NULL`). The types
  are `INTEGER`, `REAL`, `TEXT`, `BOOLEAN` and `BLOB`.
- **Triggers:** `AFTER INSERT`, `UPDATE` or `DELETE`, for each row.
- **Views:** `CREATE` and `DROP VIEW`. They are read-only.
- **Data:** `INSERT` of one or many rows, `UPDATE`, `DELETE`, `NULL`, and generated columns
  (`GENERATED ALWAYS AS (...)`, `STORED` or `VIRTUAL`).
- **Queries:** `JOIN`, `LEFT JOIN` and `CROSS JOIN`, `WHERE`, `DISTINCT`, `GROUP BY`, `HAVING`,
  `ORDER BY` (with `COLLATE`), `LIMIT`, `OFFSET`, `COUNT`, `SUM`, `AVG`, `TOTAL`, `MIN`, `MAX`,
  `GROUP_CONCAT`, `STRING_AGG` and `rowid`.
- **Expressions:** arithmetic, the bits of numbers, `||`, `LIKE`, `GLOB`, `IS`, `IN`, `BETWEEN`,
  `COLLATE`, `CASE`, `CAST`, `->` and `->>`, and SQLite's functions of text (`TRIM`, `INSTR`,
  `PRINTF`, ...), of numbers (`ROUND`, `MOD`, ...), of dates (`DATE`, `STRFTIME`, ...) and of
  JSON (`JSON_OBJECT`, `JSON_EXTRACT`, ...), in queries, in `VALUES` and in `SET`.
- **Transactions:** `BEGIN`, `COMMIT`, `ROLLBACK` and named savepoints.
- **Indexes:** `CREATE INDEX`, an index of its own for each `PRIMARY KEY` and `UNIQUE`, and
  `EXPLAIN QUERY PLAN`.
- **Library:** statement parameters, prepared statements, batch row edits, integrity check and
  copy of the database.
- **GUI:** grid to sort, filter and edit rows, with changes reviewed as SQL before they
  are written; SQL editor; schema editor and diagram; views; import and export of CSV,
  JSON and SQL.

Not supported: `RIGHT`, `FULL` and `NATURAL JOIN`, subqueries, `UNION`, `WITH`,
`BEFORE` and `INSTEAD OF` triggers, keys of several columns, exact decimal types, window
functions, functions in `FROM` such as `json_each`, local time (`localtime`), and schemas
or attached databases (`other.t`). Each is refused with an error.
[docs/compat.md](docs/compat.md) shows the results of the SQLite compatibility suite.

## Install

Each [release](https://github.com/cleissonbarbosa/FerrousDB/releases) has the shell and
the GUI for x86-64 and ARM64. Until `0.1.0-rc.1` is out, [build from source](#build).

| System | Shell | GUI |
|--------|-------|-----|
| Linux | `.deb`, `.rpm`, `.tar.gz` | `.deb`, `.rpm`, `.tar.gz` |
| macOS | `.tar.gz` | `.dmg` |
| Windows | `.zip` | `.zip` |

The files are not signed, so macOS and Windows warn when the GUI is first opened. Check
where a file came from with `gh attestation verify FILE --repo cleissonbarbosa/FerrousDB`.

The shell is also a container image. Pre-releases have no `latest`, so name the version:

```sh
docker run --rm -it --volume ferrousdb:/data ghcr.io/cleissonbarbosa/ferrousdb:0.1.0-rc.1
```

## Build

Needs Rust 1.89 for the library and the shell, and 1.95 for the GUI.

```sh
cargo build --release                # target/release/ferrousdb
cargo test --locked

cd gui
cargo build --release                # gui/target/release/ferrousdb-gui
cargo test --locked --lib
```

## Run the REPL

```sh
ferrousdb data.ferrous                        # reads statements from the terminal or a pipe
ferrousdb data.ferrous -c "SELECT * FROM t"   # runs one and exits
```

```sql
CREATE TABLE people (id INTEGER PRIMARY KEY, name VARCHAR(10) NOT NULL, age INT, active BOOLEAN);
INSERT INTO people VALUES (1, 'Ann', 31, true), (2, 'Bob', NULL, false);
INSERT INTO people (id, name) VALUES (3, 'Cy');
SELECT name, age FROM people WHERE age > 10 OR age IS NULL ORDER BY age;
```

```text
Table 'people' created successfully
2 row(s) inserted into table 'people'
Data inserted into table 'people' successfully
name |  age
-----+-----
Bob  | NULL
Cy   | NULL
Ann  |   31
(3 rows)
```

`.help` lists the dot commands: `.tables`, `.schema`, `.indexes`, `.read`, `.exit`.

## Run the GUI

```sh
ferrousdb-gui data.ferrous
```

## Use it as a library

```toml
[dependencies]
ferrous_db = { path = "/path/to/FerrousDB" }
```

```rust
use ferrous_db::{params, FerrousDB, Output};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = FerrousDB::open("example.ferrous")?; // or FerrousDB::in_memory()

    db.execute_sql("CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY, name TEXT)")?;
    // Values for `?` are never read as SQL, whatever is in them. `None` is NULL.
    db.execute_with("INSERT INTO users VALUES (?, ?), (?, ?)", params![1, "Ann", 2, "Bob; --"])?;

    // `execute` returns values; `execute_sql`, the text the REPL prints.
    if let Output::Rows(result) = db.execute("SELECT * FROM users WHERE id > 1")? {
        println!("{:?}", result.rows); // [[Some(Integer(2)), Some(Text("Bob; --"))]]
    }
    Ok(())
}
```

## Coming from SQLite

`ferrous-compat`, in [compat/](compat), runs the same SQL in SQLite and in FerrousDB:

```sh
cd compat
cargo run --release -- import shop.sqlite shop.ferrous   # copies a database, and lists what was refused
cargo run --release -- run script.sql                    # lists the statements that are not the same
cargo run --release -- bench                             # times the same work in both
cargo run --release -- random                            # random statements in both: each kind of difference, cut down
```

## Good to know

- One session at a time can have a database open. The lock is an empty `<name>.lock`
  beside it, which is never removed.
- Each change outside a transaction rewrites the whole file, so group many of them in
  `BEGIN` ... `COMMIT`. The file is replaced in one step and is never left half written;
  a crash loses only the open transaction.
- The file has a version and checksums. Files made before format 1 are refused and left
  as they are.
- Every statement that parses is recorded in `ferrousdb.log` (`ferrousdb-<name>.log` if
  the database is not `data.ferrous`), with its values. Nothing reads it back. At 4 MiB it
  becomes `<log>.1`.
- An index of one column, or of a `PRIMARY KEY` or `UNIQUE` one, is used by `JOIN`, by a
  `WHERE` that says what the column is equal to or between which values it is, and by an
  `ORDER BY` of the column with a `LIMIT`. Other conditions read every row, and other
  `ORDER BY`s sort them all. `EXPLAIN QUERY PLAN` tells which is used.
- `VARCHAR(n)` does not limit the length. `INTEGER` and `REAL` are 64-bit.

## Documentation

- [SQL reference](docs/sql.md)
- [FerrousDB and SQLite](docs/compat.md), statement by statement
- [Changelog](CHANGELOG.md)
- [Making a release](packaging/README.md)

## License

MIT. See [LICENSE](LICENSE).
