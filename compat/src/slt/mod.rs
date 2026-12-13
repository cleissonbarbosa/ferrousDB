//! sqllogictest, the tests that the authors of SQLite wrote to check that any
//! SQL database gives the right answers, run in FerrousDB.
//!
//! - [`script`] reads its files and [`md5`] its long results.
//! - [`Session`] runs a record and compares what it gave, as the program of
//!   sqllogictest does.
//! - [`run`] runs many files, each in a process of its own, and [`report`]
//!   counts what passed and why the rest did not.
//!
//! The files are not in this repository: `compat/tools/sqllogictest.sh` gets
//! them. They say what the answer is, so SQLite is not asked here, except to
//! check the runner itself.

use std::{fmt, str::FromStr};

use ferrous_db::{Connection as FerrousConn, Database};
use rusqlite::{types::ToSqlOutput, Connection, ToSql};

use crate::{
    compare::is_unsupported,
    outcome::{run_ferrous, run_sqlite, Outcome, Value},
    split,
};
use script::{Answer, Expected, Record, Sort, Type};

pub mod md5;
pub mod report;
pub mod run;
pub mod script;

/// Which database runs the files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Sqlite,
    Ferrous,
}

impl fmt::Display for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Engine::Sqlite => "SQLite",
            Engine::Ferrous => "FerrousDB",
        })
    }
}

/// Why a record did not pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Wrong,
    Follows,
    Unsupported,
    Refused,
    Accepted,
    Crashed,
    TooSlow,
    NotRun,
}

impl Kind {
    pub const ALL: [Kind; 8] = [
        Kind::Wrong,
        Kind::Follows,
        Kind::Unsupported,
        Kind::Refused,
        Kind::Accepted,
        Kind::Crashed,
        Kind::TooSlow,
        Kind::NotRun,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Wrong => "Wrong answer",
            Kind::Follows => "Wrong after an error",
            Kind::Unsupported => "Not supported",
            Kind::Refused => "Other error",
            Kind::Accepted => "Not refused",
            Kind::Crashed => "Crashed",
            Kind::TooSlow => "Too slow",
            Kind::NotRun => "Not run",
        }
    }

    pub fn meaning(self) -> &'static str {
        match self {
            Kind::Wrong => "It ran, and gave other rows than the file says.",
            Kind::Follows => "The same, after a statement of the file, such as an INSERT, had failed: it may only follow from that.",
            Kind::Unsupported => "It was refused as something the database does not support.",
            Kind::Refused => "It was refused for another reason: a type, a value, a name that is not there.",
            Kind::Accepted => "It ran, and the file says that it has to fail.",
            Kind::Crashed => "The database panicked, or its process ended.",
            Kind::TooSlow => "It took longer than the limit and was stopped.",
            Kind::NotRun => "Too many records of the same file had crashed or been stopped before it.",
        }
    }
}

impl FromStr for Kind {
    type Err = String;

    fn from_str(label: &str) -> Result<Kind, String> {
        let found = Kind::ALL.into_iter().find(|kind| kind.label() == label);
        found.ok_or_else(|| format!("no kind of failure is called {label:?}"))
    }
}

/// How a record failed.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub kind: Kind,
    pub reason: String,
}

impl Failure {
    pub fn new(kind: Kind, reason: impl Into<String>) -> Failure {
        Failure {
            kind,
            reason: reason.into(),
        }
    }
}

enum Open {
    Sqlite(Connection),
    Ferrous(Box<FerrousConn>),
}

/// An empty database in memory, and what checks the answers it gives.
pub struct Session {
    database: Open,
    /// Writes the real numbers of both engines, so that they are rounded as
    /// they were for the files: by SQLite's `printf`.
    writer: Connection,
}

impl Session {
    pub fn new(engine: Engine) -> Session {
        let sqlite = || Connection::open_in_memory().expect("SQLite opens a database in memory");
        Session {
            database: match engine {
                Engine::Sqlite => Open::Sqlite(sqlite()),
                Engine::Ferrous => Open::Ferrous(Box::new(Database::in_memory().connect())),
            },
            writer: sqlite(),
        }
    }

    /// Runs `record`, and says how what it gave is not what it had to.
    pub fn check(&mut self, record: &Record) -> Result<(), Failure> {
        match (&record.expected, self.run(record)) {
            (_, Outcome::Panic(message)) => Err(Failure::new(Kind::Crashed, message)),
            (Expected::Fails, Outcome::Error(_)) => Ok(()),
            (Expected::Fails, _) => Err(Failure::new(Kind::Accepted, "it ran")),
            (Expected::Rows { answer, .. }, Outcome::Error(message))
                if overflowed(&message) && *answer == Answer::Values(Vec::new()) =>
            {
                Ok(())
            }
            (_, Outcome::Error(message)) => {
                let kind = match is_unsupported(&message) {
                    true => Kind::Unsupported,
                    false => Kind::Refused,
                };
                Err(Failure::new(kind, message))
            }
            (Expected::Runs, _) => Ok(()),
            (Expected::Rows { .. }, Outcome::Ran { .. }) => {
                Err(Failure::new(Kind::Wrong, "it gave no rows"))
            }
            (
                Expected::Rows {
                    types,
                    sort,
                    answer,
                },
                Outcome::Rows(rows),
            ) => {
                if rows.columns.len() != types.len() {
                    let reason =
                        format!("{} columns instead of {}", rows.columns.len(), types.len());
                    return Err(Failure::new(Kind::Wrong, reason));
                }
                let written = rows
                    .rows
                    .iter()
                    .map(|row| {
                        let values = row.iter().zip(types);
                        values
                            .map(|(value, kind)| self.write(value, *kind))
                            .collect()
                    })
                    .collect();
                compare(in_order(written, *sort), answer)
                    .map_err(|reason| Failure::new(Kind::Wrong, reason))
            }
        }
    }

    /// A `statement` may be several, up to the first that fails.
    fn run(&mut self, record: &Record) -> Outcome {
        let mut run = |sql: &str| match &mut self.database {
            Open::Sqlite(connection) => run_sqlite(connection, sql),
            Open::Ferrous(connection) => run_ferrous(connection, sql),
        };
        // Most are one, which needs no reading to be told so.
        let one = matches!(record.expected, Expected::Rows { .. }) || !record.sql.contains(';');
        if one {
            return run(&record.sql);
        }
        let mut outcome = Outcome::Ran { changed: None };
        for piece in split::statements(&record.sql) {
            outcome = run(&piece.sql);
            if outcome.is_error() {
                break;
            }
        }
        outcome
    }

    /// `value` as the files write a value of a column of this type.
    fn write(&self, value: &Value, kind: Type) -> String {
        match (kind, value) {
            (_, Value::Null) => "NULL".to_string(),
            (Type::Integer, Value::Integer(number)) => (*number as i32).to_string(),
            // What `sqlite3_column_int` and `sqlite3_column_double` give for
            // a value of another type is what CAST gives.
            (Type::Integer, value) => {
                let number: i64 = self.ask("SELECT CAST(?1 AS INTEGER)", value);
                (number as i32).to_string()
            }
            (Type::Real, value) => self.ask("SELECT printf('%.3f', CAST(?1 AS REAL))", value),
            (Type::Text, Value::Text(text)) => shown(text.as_bytes()),
            (Type::Text, Value::Blob(bytes)) => shown(bytes),
            (Type::Text, value) => self.ask("SELECT CAST(?1 AS TEXT)", value),
        }
    }

    fn ask<T: rusqlite::types::FromSql>(&self, sql: &str, value: &Value) -> T {
        let mut statement = self.writer.prepare_cached(sql).expect("the SQL is right");
        statement
            .query_row([value], |row| row.get(0))
            .expect("CAST takes any value")
    }
}

impl ToSql for Value {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        use rusqlite::types::ValueRef;
        Ok(ToSqlOutput::Borrowed(match self {
            Value::Null => ValueRef::Null,
            Value::Integer(number) => ValueRef::Integer(*number),
            Value::Real(number) => ValueRef::Real(*number),
            Value::Text(text) => ValueRef::Text(text.as_bytes()),
            Value::Blob(bytes) => ValueRef::Blob(bytes),
        }))
    }
}

/// Whether a query failed because a number did not fit. The program of
/// sqllogictest takes the rows of a query up to an error and does not look at
/// the error, so a `SUM` that overflows has an answer without values in the
/// files. Any other error is one that SQLite does not have there.
fn overflowed(message: &str) -> bool {
    // What SQLite says, and what FerrousDB does.
    message.contains("integer overflow") || message.contains("does not fit an INTEGER")
}

/// A text, with `@` for each byte that is not a printable character of ASCII.
fn shown(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return "(empty)".to_string();
    }
    let printable = bytes.iter().map(|byte| match byte {
        b' '..=b'~' => char::from(*byte),
        _ => '@',
    });
    printable.collect()
}

/// The values of `rows`, one after the other, sorted as the record says.
fn in_order(mut rows: Vec<Vec<String>>, sort: Sort) -> Vec<String> {
    if sort == Sort::Rows {
        rows.sort_unstable();
    }
    let mut values: Vec<String> = rows.into_iter().flatten().collect();
    if sort == Sort::Values {
        values.sort_unstable();
    }
    values
}

/// Says how `got` is not `answer`.
fn compare(got: Vec<String>, answer: &Answer) -> Result<(), String> {
    let wanted = match answer {
        Answer::Values(values) => values.len(),
        Answer::Hash { values, .. } => *values,
    };
    if got.len() != wanted {
        return Err(format!("{} values instead of {wanted}", got.len()));
    }
    match answer {
        Answer::Values(values) => {
            let differs = got.iter().zip(values).find(|(got, wanted)| got != wanted);
            match differs {
                None => Ok(()),
                Some((got, wanted)) => Err(format!("'{got}' instead of '{wanted}'")),
            }
        }
        Answer::Hash { md5, .. } => {
            let mut text = String::new();
            for value in &got {
                text.push_str(value);
                text.push('\n');
            }
            match md5::hex(text.as_bytes()) == *md5 {
                true => Ok(()),
                false => Err("as many values, and not the same".to_string()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The failures of `text` in `engine`, by line.
    fn failures(engine: Engine, text: &str) -> Vec<(usize, Kind, String)> {
        let mut session = Session::new(engine);
        let records = script::records(text, "sqlite").unwrap();
        let failures = records.iter().filter_map(|record| {
            let failure = session.check(record).err()?;
            Some((record.line, failure.kind, failure.reason))
        });
        failures.collect()
    }

    #[test]
    fn values_are_written_as_the_files_have_them() {
        let text = "\
statement ok
CREATE TABLE t(i INTEGER, r REAL, s TEXT)

statement ok
INSERT INTO t VALUES (3, 2.0005, ''), (NULL, -0.5, 'a b'), (4294967297, 1e10, 'é')

query IRT nosort
SELECT i, r, s FROM t ORDER BY r
----
NULL
-0.500
a b
3
2.001
(empty)
1
10000000000.000
@@

query RIT nosort
SELECT i, r, r FROM t WHERE i = 3
----
3.000
2
2.0005
";
        assert_eq!(failures(Engine::Sqlite, text), []);
        assert_eq!(failures(Engine::Ferrous, text), []);
    }

    #[test]
    fn rows_and_values_are_sorted_as_text() {
        let text = "\
statement ok
CREATE TABLE t(a INTEGER, b INTEGER)

statement ok
INSERT INTO t VALUES (9, 1), (10, 2)

query II rowsort
SELECT a, b FROM t
----
10
2
9
1

query II valuesort
SELECT a, b FROM t
----
1
10
2
9

query II rowsort
SELECT a, b FROM t
----
4 values hashing to ba9b0d8db2acb0b9c7b39c4ed4bd9d1a
";
        let failures = failures(Engine::Ferrous, text);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].2, "as many values, and not the same");
        let hash = md5::hex(b"10\n2\n9\n1\n");
        let text = text.replace("ba9b0d8db2acb0b9c7b39c4ed4bd9d1a", &hash);
        assert_eq!(self::failures(Engine::Ferrous, &text), []);
    }

    #[test]
    fn a_statement_can_be_several_and_an_overflow_gives_no_rows() {
        let text = "\
statement ok
CREATE TABLE t(a INTEGER);
INSERT INTO t VALUES(9223372036854775807);
INSERT INTO t VALUES(1);

query I
SELECT count(*) FROM t
----
2

query I
SELECT sum(a) FROM t
----

statement error
DELETE FROM t; SELECT nope; CREATE TABLE u(a INTEGER)

statement error
SELECT * FROM u
";
        assert_eq!(failures(Engine::Sqlite, text), []);
        assert_eq!(failures(Engine::Ferrous, text), []);
    }

    #[test]
    fn each_way_to_fail_is_told_apart() {
        let text = "\
statement ok
CREATE TABLE t(a INTEGER)

statement error
SELECT a FROM t

statement ok
SELECT a FROM nope

statement ok
ATTACH DATABASE ':memory:' AS other

query I
SELECT 1
----
2

query II
SELECT 1
----
1
1

query I
SELECT a FROM t
----
1
";
        let failures = failures(Engine::Ferrous, text);
        let kinds: Vec<(usize, Kind)> = failures.iter().map(|f| (f.0, f.1)).collect();
        assert_eq!(
            kinds,
            [
                (4, Kind::Accepted),
                (7, Kind::Refused),
                (10, Kind::Unsupported),
                (13, Kind::Wrong),
                (18, Kind::Wrong),
                (24, Kind::Wrong),
            ]
        );
        let reasons: Vec<&str> = failures[3..].iter().map(|f| f.2.as_str()).collect();
        assert_eq!(
            reasons,
            [
                "'1' instead of '2'",
                "1 columns instead of 2",
                "0 values instead of 1"
            ]
        );
    }
}
