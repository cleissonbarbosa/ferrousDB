//! What one engine gives for a statement, in values both can be compared in.

use std::{
    cmp::Ordering,
    fmt,
    panic::{self, AssertUnwindSafe},
};

use ferrous_db::{Connection as FerrousConn, DataType, Output, ResultSet};
use rusqlite::{types::ValueRef, Connection};

/// A value as SQLite has it. SQLite has no booleans, so FerrousDB's `true` is
/// 1 and `false` is 0.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Value {
    pub fn from_sqlite(value: ValueRef<'_>) -> Value {
        match value {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(number) => Value::Integer(number),
            ValueRef::Real(number) => Value::Real(number),
            ValueRef::Text(bytes) => Value::Text(String::from_utf8_lossy(bytes).into_owned()),
            ValueRef::Blob(bytes) => Value::Blob(bytes.to_vec()),
        }
    }

    pub fn from_ferrous(value: &Option<DataType>) -> Value {
        match value {
            None => Value::Null,
            Some(DataType::Integer(number)) => Value::Integer(*number),
            Some(DataType::Boolean(value)) => Value::Integer(i64::from(*value)),
            Some(DataType::Real(number)) => Value::Real(number.get()),
            Some(DataType::Text(text)) => Value::Text(text.clone()),
            Some(DataType::Blob(bytes)) => Value::Blob(bytes.to_vec()),
        }
    }

    /// Whether the two are the same value of the same type. Real numbers may
    /// be a billionth of their size apart, as a sum added up in another order
    /// can be.
    pub fn same(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Real(a), Value::Real(b)) => {
                a == b || (a - b).abs() <= 1e-9 * a.abs().max(b.abs())
            }
            _ => self == other,
        }
    }

    /// An order of all values, to sort rows that come in no order: NULL,
    /// numbers, texts, then bytes.
    fn order(&self, other: &Value) -> Ordering {
        let rank = |value: &Value| match value {
            Value::Null => 0,
            Value::Integer(_) | Value::Real(_) => 1,
            Value::Text(_) => 2,
            Value::Blob(_) => 3,
        };
        let number = |value: &Value| match value {
            Value::Integer(number) => *number as f64,
            Value::Real(number) => *number,
            _ => 0.0,
        };
        match (self, other) {
            (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
            (Value::Text(a), Value::Text(b)) => a.cmp(b),
            (Value::Blob(a), Value::Blob(b)) => a.cmp(b),
            (Value::Integer(_) | Value::Real(_), Value::Integer(_) | Value::Real(_)) => {
                let by_number = number(self).partial_cmp(&number(other));
                // An integer before a real number of the same size.
                let by_type = matches!(self, Value::Real(_)).cmp(&matches!(other, Value::Real(_)));
                by_number.unwrap_or(Ordering::Equal).then(by_type)
            }
            _ => rank(self).cmp(&rank(other)),
        }
    }
}

/// SQL-style diagnostics with control characters escaped. A long text is cut.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const LONGEST: usize = 40;
        match self {
            Value::Null => f.write_str("NULL"),
            Value::Integer(number) => write!(f, "{number}"),
            // `{:?}` keeps the point of a whole number: 2.0, not 2.
            Value::Real(number) => write!(f, "{number:?}"),
            Value::Text(text) => {
                f.write_str("'")?;
                let mut chars = text.chars();
                for ch in chars.by_ref().take(LONGEST) {
                    match ch {
                        '\'' => f.write_str("''")?,
                        '\\' => f.write_str("\\\\")?,
                        ch if ch.is_control() => write!(f, "{}", ch.escape_debug())?,
                        ch => write!(f, "{ch}")?,
                    }
                }
                if !chars.as_str().is_empty() {
                    f.write_str("…")?;
                }
                f.write_str("'")
            }
            Value::Blob(bytes) => {
                f.write_str("X'")?;
                for byte in bytes.iter().take(LONGEST / 2) {
                    write!(f, "{byte:02X}")?;
                }
                if bytes.len() > LONGEST / 2 {
                    f.write_str("…")?;
                }
                f.write_str("'")
            }
        }
    }
}

/// The rows of a query.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rows {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

impl Rows {
    fn from_ferrous(set: ResultSet) -> Rows {
        let rows = set.rows.iter();
        Rows {
            columns: set.columns,
            rows: rows
                .map(|row| row.iter().map(Value::from_ferrous).collect())
                .collect(),
        }
    }

    /// Puts rows that came in no order in one, so the same rows are written
    /// the same way.
    pub fn sort(&mut self) {
        self.rows.sort_by(|a, b| {
            let pairs = a.iter().zip(b);
            let by_value = pairs.map(|(a, b)| a.order(b)).find(|o| o.is_ne());
            by_value.unwrap_or(a.len().cmp(&b.len()))
        });
    }

    /// Whether the two have the same values in the same places. Both must be
    /// sorted if their order does not count.
    pub fn same_values(&self, other: &Rows) -> bool {
        self.columns.len() == other.columns.len()
            && self.rows.len() == other.rows.len()
            && self
                .rows
                .iter()
                .zip(&other.rows)
                .all(|(a, b)| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.same(b)))
    }

    /// Whether the columns have the same names, apart from spaces, quotes and
    /// case: SQLite names `10/4` what FerrousDB names `10 / 4`.
    pub fn same_names(&self, other: &Rows) -> bool {
        let plain = |name: &String| -> String {
            let kept = name
                .chars()
                .filter(|c| !c.is_whitespace() && !matches!(c, '"' | '`' | '[' | ']'));
            kept.flat_map(char::to_lowercase).collect()
        };
        let mine = self.columns.iter().map(plain);
        mine.eq(other.columns.iter().map(plain))
    }
}

/// What a statement gave.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Rows(Rows),
    /// It gave no rows. `changed` is the number of rows an `INSERT`, `UPDATE`
    /// or `DELETE` changed, when the engine says it.
    Ran {
        changed: Option<u64>,
    },
    Error(String),
    /// FerrousDB panicked.
    Panic(String),
}

impl Outcome {
    pub fn is_error(&self) -> bool {
        matches!(self, Outcome::Error(_) | Outcome::Panic(_))
    }

    /// In a few words, for a report: the columns and the first rows, how many
    /// rows were changed, or the message of the error.
    pub fn describe(&self) -> String {
        const SHOWN: usize = 3;
        match self {
            Outcome::Rows(rows) => {
                let mut text = format!("[{}]", rows.columns.join(", "));
                if rows.rows.is_empty() {
                    text.push_str(" no rows");
                }
                for (index, row) in rows.rows.iter().take(SHOWN).enumerate() {
                    let values: Vec<String> = row.iter().map(Value::to_string).collect();
                    let separator = if index == 0 { " " } else { ", " };
                    text.push_str(&format!("{separator}({})", values.join(", ")));
                }
                if rows.rows.len() > SHOWN {
                    text.push_str(&format!(" and {} more", rows.rows.len() - SHOWN));
                }
                text
            }
            Outcome::Ran { changed: Some(1) } => "ran, 1 row changed".to_string(),
            Outcome::Ran {
                changed: Some(count),
            } => format!("ran, {count} rows changed"),
            Outcome::Ran { changed: None } => "ran".to_string(),
            Outcome::Error(message) => message.clone(),
            Outcome::Panic(message) => format!("panicked: {message}"),
        }
    }
}

/// Runs `sql`, one statement, in SQLite.
pub fn run_sqlite(connection: &Connection, sql: &str) -> Outcome {
    run_sqlite_and_tell(connection, sql).0
}

/// Runs `sql`, one statement, in SQLite, and tells whether it is one that only
/// reads, as a SELECT and unlike an INSERT ... RETURNING, which gives rows too.
/// A statement SQLite could not read changed nothing.
pub fn run_sqlite_and_tell(connection: &Connection, sql: &str) -> (Outcome, bool) {
    let mut statement = match connection.prepare(sql) {
        Ok(statement) => statement,
        Err(err) => return (Outcome::Error(err.to_string()), true),
    };
    // BEGIN, COMMIT and ROLLBACK only read in SQLite's words, and give no rows.
    let only_reads = statement.readonly() && statement.column_count() > 0;
    (run_prepared(&mut statement, sql), only_reads)
}

fn run_prepared(statement: &mut rusqlite::Statement<'_>, sql: &str) -> Outcome {
    let columns: Vec<String> = statement.column_names().map(str::to_string).collect();
    if columns.is_empty() {
        return match statement.execute([]) {
            // SQLite keeps the count of the last INSERT, UPDATE or DELETE
            // through any statement that is none of them.
            Ok(changed) if changes_rows(sql) => Outcome::Ran {
                changed: Some(changed as u64),
            },
            Ok(_) => Outcome::Ran { changed: None },
            Err(err) => Outcome::Error(err.to_string()),
        };
    }
    let mut query = match statement.query([]) {
        Ok(query) => query,
        Err(err) => return Outcome::Error(err.to_string()),
    };
    let mut rows = Vec::new();
    loop {
        match query.next() {
            Ok(Some(row)) => rows.push(
                (0..columns.len())
                    .map(|index| Value::from_sqlite(row.get_ref_unwrap(index)))
                    .collect(),
            ),
            Ok(None) => break,
            Err(err) => return Outcome::Error(err.to_string()),
        }
    }
    Outcome::Rows(Rows { columns, rows })
}

/// Whether `sql` starts as a statement that changes rows.
fn changes_rows(sql: &str) -> bool {
    let first = crate::split::first_word(sql);
    ["INSERT", "UPDATE", "DELETE", "REPLACE"]
        .iter()
        .any(|word| first.eq_ignore_ascii_case(word))
}

/// Runs `sql`, one statement, in FerrousDB, returning both its [`Outcome`] and
/// any actionable hint attached to an error.
pub fn run_ferrous_with_hint(db: &mut FerrousConn, sql: &str) -> (Outcome, Option<String>) {
    match panic::catch_unwind(AssertUnwindSafe(|| db.execute(sql))) {
        Ok(Ok(Output::Rows(set))) => (Outcome::Rows(Rows::from_ferrous(set)), None),
        Ok(Ok(Output::Affected { rows, .. })) => (
            Outcome::Ran {
                changed: Some(rows as u64),
            },
            None,
        ),
        Ok(Ok(Output::Done(_))) => (Outcome::Ran { changed: None }, None),
        Ok(Err(err)) => {
            let hint = db.diagnose(&err, Some(sql)).hint;
            (Outcome::Error(err.to_string()), hint)
        }
        Err(panic) => (Outcome::Panic(panic_message(panic.as_ref())), None),
    }
}

/// Runs `sql`, one statement, in FerrousDB. A panic is caught: the database
/// undoes what the statement did, whatever stopped it.
pub fn run_ferrous(db: &mut FerrousConn, sql: &str) -> Outcome {
    run_ferrous_with_hint(db, sql).0
}

/// Runs `sql`, a query that changes nothing, in FerrousDB.
pub fn query_ferrous(db: &FerrousConn, sql: &str) -> Outcome {
    match panic::catch_unwind(AssertUnwindSafe(|| db.query(sql))) {
        Ok(Ok(set)) => Outcome::Rows(Rows::from_ferrous(set)),
        Ok(Err(err)) => Outcome::Error(err.to_string()),
        Err(panic) => Outcome::Panic(panic_message(panic.as_ref())),
    }
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = panic.downcast_ref::<&str>() {
        text.to_string()
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text.clone()
    } else {
        "no message".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_the_same_as_sqlite_has_them() {
        assert!(Value::from_ferrous(&Some(DataType::Boolean(true))).same(&Value::Integer(1)));
        assert!(Value::Real(0.1 + 0.2).same(&Value::Real(0.3)));
        assert!(!Value::Real(2.0).same(&Value::Integer(2)));
        assert!(!Value::Real(1.0).same(&Value::Real(1.001)));
    }

    #[test]
    fn rows_in_no_order_sort_the_same_way() {
        let rows = |values: Vec<Vec<Value>>| Rows {
            columns: vec!["a".into(), "b".into()],
            rows: values,
        };
        let mut a = rows(vec![
            vec![Value::Text("x".into()), Value::Null],
            vec![Value::Integer(2), Value::Real(1.5)],
            vec![Value::Null, Value::Integer(1)],
        ]);
        let mut b = rows(vec![
            vec![Value::Integer(2), Value::Real(1.5)],
            vec![Value::Null, Value::Integer(1)],
            vec![Value::Text("x".into()), Value::Null],
        ]);
        assert!(!a.same_values(&b));
        a.sort();
        b.sort();
        assert!(a.same_values(&b));
        assert_eq!(a.rows[0][0], Value::Null);
    }

    #[test]
    fn names_are_compared_without_spaces_quotes_or_case() {
        let named = |names: &[&str]| Rows {
            columns: names.iter().map(|name| name.to_string()).collect(),
            rows: Vec::new(),
        };
        assert!(named(&["10/4", "AVG(a)"]).same_names(&named(&["10 / 4", "avg(a)"])));
        assert!(!named(&["a"]).same_names(&named(&["b"])));
    }

    #[test]
    fn what_each_engine_gives() {
        let sqlite = Connection::open_in_memory().unwrap();
        let mut ferrous = ferrous_db::Database::in_memory().connect();
        for sql in [
            "CREATE TABLE t (a INTEGER)",
            "INSERT INTO t VALUES (1), (2)",
        ] {
            run_sqlite(&sqlite, sql);
            run_ferrous(&mut ferrous, sql);
        }
        let update = "UPDATE t SET a = a + 1";
        assert_eq!(
            run_sqlite(&sqlite, update),
            Outcome::Ran { changed: Some(2) }
        );
        assert_eq!(
            run_ferrous(&mut ferrous, update),
            Outcome::Ran { changed: Some(2) }
        );
        let create = "CREATE TABLE u (b TEXT)";
        assert_eq!(run_sqlite(&sqlite, create), Outcome::Ran { changed: None });
        let Outcome::Rows(rows) = run_sqlite(&sqlite, "SELECT a * 2 AS d FROM t") else {
            panic!("no rows");
        };
        assert_eq!(rows.describe_rows(), "[d] (4), (6)");
        assert!(run_ferrous(&mut ferrous, "SELECT nope FROM t").is_error());
    }

    impl Rows {
        fn describe_rows(&self) -> String {
            Outcome::Rows(self.clone()).describe()
        }
    }
}
