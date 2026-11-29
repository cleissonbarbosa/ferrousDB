# FerrousDB
A Database write in rust, inspired by sqlite.

> [!CAUTION]
> This project is only for educational purposes, it is not recommended to use it in production.

FerrousDB is an SQL database engine written in Rust. It is a library (`ferrous_db`),
a command-line shell (`ferrousdb`) and a desktop client (`ferrousdb-gui`). The whole
database is kept in memory and saved to one file.

The SQL that is accepted, with types, NULL rules, errors and transactions, is
described in [docs/sql.md](docs/sql.md). Changes between versions are in
[CHANGELOG.md](CHANGELOG.md).

## Features

| Feature | Status | Notes |
|---------|--------|-------|
| Create and drop tables | Yes | `CREATE TABLE [IF NOT EXISTS]`, `DROP TABLE [IF EXISTS]` |
| Insert | Yes | One or many rows, column lists, `NULL` |
| Select | Yes | `WHERE`, `DISTINCT`, `ORDER BY`, `LIMIT`, `OFFSET` |
| Update | Yes | `SET` with `WHERE` |
| Delete | Yes | With `WHERE` |
| Conditions | Yes | `=`, `!=`, `<>`, `<`, `<=`, `>`, `>=`, `AND`, `OR`, `NOT`, `IS NULL`, parentheses |
| Group by and having | Yes | |
| Aggregations | Partial | `COUNT`, `SUM`, `MIN`, `MAX`. No `AVG`, no expressions |
| Order by | Yes | `ASC`, `DESC`, `NULLS FIRST`, `NULLS LAST`, positions and aliases |
| Limit and offset | Yes | |
| Constraints | Partial | `NOT NULL`, `UNIQUE`, `PRIMARY KEY`, `CHECK`, `REFERENCES`. No `DEFAULT`, no `ON DELETE` / `ON UPDATE` actions |
| Indexes | Partial | Created with `CREATE INDEX` and kept up to date. Queries do not use them yet |
| Transactions | Partial | `BEGIN`, `COMMIT`, `ROLLBACK`. One at a time, no savepoints |
| Joins | No | |
| Subqueries | No | |
| Views | No | `CREATE VIEW` is refused |
| Triggers | No | |
| `ALTER TABLE` | Partial | Rename a table or a column, add, drop and redefine columns. No named constraints |
| Desktop GUI | Partial | `ferrousdb-gui`, in [gui/](gui). The old one is the optional `gui` feature, with GTK on Linux |

## Install

Each [release](https://github.com/cleissonbarbosa/FerrousDB/releases) has files for
x86-64 and ARM64:

| System | Shell | GUI |
|--------|-------|-----|
| Debian, Ubuntu | `ferrousdb_*.deb` | `ferrousdb-gui_*.deb` |
| Fedora, RHEL | `ferrousdb-*.rpm` | `ferrousdb-gui-*.rpm` |
| Other Linux | `ferrousdb-*-unknown-linux-musl.tar.gz` | `ferrousdb-gui-*-unknown-linux-gnu.tar.gz` |
| macOS | `ferrousdb-*-apple-darwin.tar.gz` | `ferrousdb-gui-*-universal-apple-darwin.dmg` |
| Windows | `ferrousdb-*-pc-windows-msvc.zip` | `ferrousdb-gui-*-pc-windows-msvc.zip` |

The files are not signed with a certificate, so macOS and Windows warn when the GUI is
first opened. To check that a file was built by this repository:

```sh
gh attestation verify FILE --repo cleissonbarbosa/FerrousDB
```

The shell is also a container image, which keeps its databases in `/data`:

```sh
docker run --rm -it --volume ferrousdb:/data ghcr.io/cleissonbarbosa/ferrousdb data.ferrous
```

Until a version that is not a pre-release is out, the image has no `latest`: add the
version to its name, as in `ferrousdb:0.1.0-rc.1`.

## Requirements to build

- Rust 1.89 or newer (`rust-version` in `Cargo.toml`; CI builds with that version) for
  the library and the REPL. Rust 1.95 or newer for the GUI in `gui/`.
- For the old GUI on Linux, the GTK 3 development package. On Debian and Ubuntu:
  `sudo apt-get install libgtk-3-dev`. Nothing else needs it.

## Run the REPL

```sh
cargo build --release
./target/release/ferrousdb data.ferrous
```

Usage, from `ferrousdb --help`:

```text
Usage: ferrousdb [OPTIONS] [DATABASE]

Runs SQL statements on a FerrousDB database. Without --command, they are read
from the standard input.

Arguments:
  [DATABASE]           Database file, created by the first change
                       [default: data.ferrous]

Options:
  -c, --command <SQL>  Run SQL (or a command such as .tables) and exit. The
                       exit status is 1 if a statement fails. May be repeated
  -h, --help           Print this help
  -V, --version        Print the version
```

Statements can come from the terminal, from a pipe, from `.read FILE`, or from
`-c`. This is a session with the standard input:

```sql
CREATE TABLE people (id INTEGER PRIMARY KEY, name VARCHAR(10) NOT NULL, age INT, active BOOLEAN);
INSERT INTO people VALUES (1, 'Ann', 31, true), (2, 'Bob', NULL, false);
INSERT INTO people (id, name) VALUES (3, 'Cy');
SELECT * FROM people;
SELECT name, age FROM people WHERE age > 10 OR age IS NULL ORDER BY age;
```

```text
Table 'people' created successfully
2 row(s) inserted into table 'people'
Data inserted into table 'people' successfully
id | name |  age | active
---+------+------+-------
 1 | Ann  |   31 | true
 2 | Bob  | NULL | false
 3 | Cy   | NULL | NULL
(3 rows)
name |  age
-----+-----
Bob  | NULL
Cy   | NULL
Ann  |   31
(3 rows)
```

In a terminal the REPL also prints a greeting and a `sql> ` prompt. `.help` lists
the dot commands (`.tables`, `.schema`, `.indexes`, `.read`, `.exit`). A statement
ends with `;`, and a statement that fits on one line may leave it out. The rules
are in [docs/sql.md](docs/sql.md#repl-commands-and-where-a-statement-ends).

## Run the GUI

```sh
cd gui
cargo run --release
```

The old GUI needs GTK 3 on Linux (see [Requirements](#requirements-to-build)):

```sh
cargo run --features gui --bin gui
```

## Use it as a library

Add the crate by path:

```toml
[dependencies]
ferrous_db = { path = "/path/to/FerrousDB" }
```

This program compiles and runs with that dependency (`src/main.rs`):

```rust
use ferrous_db::{FerrousDB, Output};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The file is created by the first change and stays locked while `db` lives.
    let mut db = FerrousDB::open("example.ferrous")?;

    db.execute_sql("CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")?;
    db.execute_sql("INSERT INTO users VALUES (1, 'Ann'), (2, 'Bob')")?;

    // `execute` returns the values; `None` is NULL.
    if let Output::Rows(result) = db.execute("SELECT id, name FROM users WHERE id > 1")? {
        println!("{:?}", result.columns);
        for row in &result.rows {
            println!("{:?}", row);
        }
    }

    // `execute_sql` returns the text that the REPL would print.
    println!("{}", db.execute_sql("SELECT name FROM users ORDER BY name DESC")?);
    Ok(())
}
```

Run in an empty directory, it prints:

```text
["id", "name"]
[Some(Integer(2)), Some(Text("Bob"))]
name
----
Bob
Ann
(2 rows)
```

Run a second time in the same directory, it stops with
`Error: ConstraintViolation("PRIMARY KEY constraint failed: id")`, because the rows
are already there. `FerrousDB::in_memory()` gives a database that is never written
to disk. Opening a file that another `FerrousDB` in another process has open fails
with `DatabaseLocked`.

## Files next to the database

Opening a database creates a `.lock` file beside it. The other files appear as
described here. All of them are ignored by the `.gitignore` of this repository.

| File | Created | What it is |
|------|---------|------------|
| `data.ferrous` (any name) | by the first change | The database. Each change outside a transaction rewrites it, and so does each `COMMIT`. |
| `<name>.lock` | when the database is opened, even by a `SELECT` | Empty. It holds the operating system's file lock. A leftover file means nothing, and it is never removed by FerrousDB. |
| `ferrousdb.log` for `data.ferrous`, `ferrousdb-<name>.log` for other names | by the first statement that parses | One line per statement that parsed, such as `{"Command":"INSERT INTO t VALUES (1)"}`. It includes `SELECT`s and statements that failed or were rolled back. Nothing reads it back: it is a record, not a recovery log. |
| `<log>.1` | when the log reaches 4 MiB | The previous log. Only one is kept; the next rotation replaces it. |
| `<name>.tmp`, for example `data.ferrous.tmp` | during each save | The new file, renamed over the database when complete. It is left behind only if a save was interrupted. |

## Known limits

- The whole database is in memory. Each change outside a transaction rewrites the
  whole file. Group many changes in `BEGIN` ... `COMMIT`, or in a file run with `.read`.
- One process at a time can have a database file open. A second open fails with
  `Database '...' is already open in another session`.
- Not implemented: joins, subqueries, views, triggers, `UNION`,
  `WITH`, `AVG`, `DEFAULT`, savepoints, referential actions such as `ON DELETE CASCADE`,
  `FLOAT` and `DECIMAL`, `LIKE`, `IN`, `BETWEEN`, and expressions in `VALUES`, `SET`
  and `SELECT`. Each one is refused with an error. See [docs/sql.md](docs/sql.md).
- Indexes are maintained but no query reads them.
- `VARCHAR(n)` does not limit the length. Integers are 64-bit.
- A crash loses the open transaction. The database file is replaced in one step, so
  it is never left half written.

## Tests

```sh
cargo test --locked                  # library and REPL
cargo test --locked --features gui   # with the old GUI (GTK 3 on Linux)
cd gui && cargo test --locked --lib  # the GUI
```

CI runs the first and the last on Linux, macOS and Windows, and the second on Linux.

## Documentation

- [SQL reference](docs/sql.md): statements, types, NULL, constraints, transactions, errors.
- [CHANGELOG](CHANGELOG.md).
- [Making a release](packaging/README.md).

## License

MIT. See [LICENSE](LICENSE).
