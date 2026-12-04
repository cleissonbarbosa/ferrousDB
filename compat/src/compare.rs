//! Running the same statements in SQLite and in FerrousDB, and saying how
//! their answers differ.

use std::collections::BTreeSet;

use ferrous_db::{Connection as FerrousConn, Database};
use rusqlite::Connection;

use crate::outcome::{
    query_ferrous, run_ferrous_with_hint, run_sqlite, run_sqlite_and_tell, Outcome,
};

/// How FerrousDB's answer to a statement compares with SQLite's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// The same rows, in the same order if the statement has `ORDER BY`, the
    /// same number of changed rows and the same tables after it; or an error
    /// in both.
    Same,
    /// The same values, under other column names. SQLite promises names only
    /// for columns with `AS`.
    Names,
    /// SQLite runs it; FerrousDB refuses it as something it does not support.
    Unsupported,
    /// SQLite runs it; FerrousDB refuses it for another reason, such as a
    /// type, a constraint or a value.
    Stricter,
    /// Both run it, and the rows, the count or the tables after it differ.
    Different,
    /// FerrousDB runs what SQLite refuses.
    Looser,
    /// FerrousDB panicked.
    Crashed,
}

impl Kind {
    pub const ALL: [Kind; 7] = [
        Kind::Same,
        Kind::Names,
        Kind::Unsupported,
        Kind::Stricter,
        Kind::Different,
        Kind::Looser,
        Kind::Crashed,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Same => "Same",
            Kind::Names => "Other names",
            Kind::Unsupported => "Not supported",
            Kind::Stricter => "Stricter",
            Kind::Different => "Different",
            Kind::Looser => "Looser",
            Kind::Crashed => "Crashed",
        }
    }

    pub fn meaning(self) -> &'static str {
        match self {
            Kind::Same => "The same rows, the same number of changed rows and the same tables after it, or an error in both.",
            Kind::Names => "The same values, under other column names. SQLite promises names only for columns with `AS`.",
            Kind::Unsupported => "SQLite runs it; FerrousDB refuses it as something it does not support.",
            Kind::Stricter => "SQLite runs it; FerrousDB refuses it for another reason: a type, a constraint, a value, a name it does not have.",
            Kind::Different => "Both run it, and the rows, the count or the tables after it differ.",
            Kind::Looser => "FerrousDB runs what SQLite refuses.",
            Kind::Crashed => "FerrousDB panicked.",
        }
    }
}

/// A table that a statement left with other rows in each engine.
#[derive(Debug, Clone, PartialEq)]
pub struct TableDifference {
    pub name: String,
    pub sqlite: Outcome,
    pub ferrous: Outcome,
}

/// What each engine gave for a statement, and how they compare.
#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub kind: Kind,
    pub sqlite: Outcome,
    pub ferrous: Outcome,
    /// Actionable hint produced alongside a FerrousDB refusal, if any.
    pub ferrous_hint: Option<String>,
    /// The tables that differ since this statement, when they are what makes
    /// it [`Kind::Different`].
    pub tables: Vec<TableDifference>,
    /// Whether a statement before it that may have changed something was not
    /// the same, so its own difference may only follow from that one.
    pub follows: bool,
}

/// How FerrousDB's outcome compares with SQLite's. Rows that came in no order
/// must be sorted.
pub fn classify(sqlite: &Outcome, ferrous: &Outcome) -> Kind {
    match (sqlite, ferrous) {
        (_, Outcome::Panic(_)) => Kind::Crashed,
        (Outcome::Error(_), Outcome::Error(_)) => Kind::Same,
        (Outcome::Error(_), _) => Kind::Looser,
        (_, Outcome::Error(message)) if is_unsupported(message) => Kind::Unsupported,
        (_, Outcome::Error(_)) => Kind::Stricter,
        (Outcome::Rows(a), Outcome::Rows(b)) if !a.same_values(b) => Kind::Different,
        (Outcome::Rows(a), Outcome::Rows(b)) if !a.same_names(b) => Kind::Names,
        (Outcome::Rows(_), Outcome::Rows(_)) => Kind::Same,
        (Outcome::Ran { changed: Some(a) }, Outcome::Ran { changed: Some(b) }) if a != b => {
            Kind::Different
        }
        (Outcome::Ran { .. }, Outcome::Ran { .. }) => Kind::Same,
        // Nothing to read in either: SQLite runs some statements, such as
        // ALTER TABLE ... ADD CONSTRAINT, as a query that finds no rows.
        (Outcome::Rows(rows), Outcome::Ran { .. }) | (Outcome::Ran { .. }, Outcome::Rows(rows))
            if rows.rows.is_empty() =>
        {
            Kind::Same
        }
        // Rows from one only.
        _ => Kind::Different,
    }
}

/// Whether FerrousDB's message says that what was asked is not supported,
/// rather than wrong.
pub fn is_unsupported(message: &str) -> bool {
    let message = message.to_lowercase();
    [
        "not supported",
        "does not support",
        "unsupported",
        "unknown function",
        // Syntax its parser does not read.
        "sql parser error",
    ]
    .iter()
    .any(|words| message.contains(words))
}

/// Whether the order of the rows of `sql` counts.
pub fn is_ordered(sql: &str) -> bool {
    let words: Vec<String> = sql.split_whitespace().map(str::to_uppercase).collect();
    words
        .windows(2)
        .any(|pair| pair[0] == "ORDER" && pair[1] == "BY")
}

/// A database in each engine, with the same statements run in both.
pub struct Pair {
    pub sqlite: Connection,
    pub ferrous: FerrousConn,
    /// The tables that differ, as the last statement left them.
    differing: BTreeSet<String>,
    /// Whether a statement that may have changed something was not the same.
    differed: bool,
}

impl Pair {
    /// Two empty databases, in memory.
    pub fn in_memory() -> Pair {
        Pair {
            sqlite: Connection::open_in_memory().expect("SQLite opens a database in memory"),
            ferrous: Database::in_memory().connect(),
            differing: BTreeSet::new(),
            differed: false,
        }
    }

    /// Runs `sql`, one statement, in both, and compares what they gave and
    /// the tables they leave.
    pub fn run(&mut self, sql: &str) -> Verdict {
        let (mut sqlite, sqlite_only_reads) = run_sqlite_and_tell(&self.sqlite, sql);
        let (mut ferrous, ferrous_hint) = run_ferrous_with_hint(&mut self.ferrous, sql);
        if !is_ordered(sql) {
            for outcome in [&mut sqlite, &mut ferrous] {
                if let Outcome::Rows(rows) = outcome {
                    rows.sort();
                }
            }
        }
        let mut kind = classify(&sqlite, &ferrous);
        let mut tables = Vec::new();
        // A statement that failed changes nothing, and neither does a query:
        // FerrousDB gives rows only for a SELECT, SQLite also for RETURNING.
        let sqlite_quiet = sqlite.is_error() || sqlite_only_reads;
        let ferrous_quiet = ferrous.is_error() || matches!(ferrous, Outcome::Rows(_));
        let may_change = !(sqlite_quiet && ferrous_quiet);
        if may_change {
            let now = differing_tables(&self.sqlite, &self.ferrous);
            let new: Vec<&String> = now.difference(&self.differing).collect();
            if !new.is_empty() && matches!(kind, Kind::Same | Kind::Names) {
                kind = Kind::Different;
                tables = new
                    .into_iter()
                    .map(|name| contents(&self.sqlite, &self.ferrous, name))
                    .collect();
            }
            self.differing = now;
        }
        let follows = self.differed;
        // A query that differs leaves nothing for a later one to differ by.
        self.differed |= may_change && !matches!(kind, Kind::Same | Kind::Names);
        Verdict {
            kind,
            sqlite,
            ferrous,
            ferrous_hint,
            tables,
            follows,
        }
    }
}

/// The tables of either that are not in the other, or not with the same
/// columns and rows.
pub fn differing_tables(sqlite: &Connection, ferrous: &FerrousConn) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = sqlite_tables(sqlite).into_iter().collect();
    if let Ok(snap) = ferrous.schema_snapshot() {
        names.extend(snap.tables.into_keys());
    }
    let differ = |name: &String| !contents(sqlite, ferrous, name).is_same();
    names.into_iter().filter(differ).collect()
}

/// All the rows of table or view `name` in each, sorted.
pub fn contents(sqlite: &Connection, ferrous: &FerrousConn, name: &str) -> TableDifference {
    let sql = format!("SELECT * FROM {}", quote(name));
    let mut in_sqlite = run_sqlite(sqlite, &sql);
    let mut in_ferrous = query_ferrous(ferrous, &sql);
    for outcome in [&mut in_sqlite, &mut in_ferrous] {
        if let Outcome::Rows(rows) = outcome {
            rows.sort();
        }
    }
    // A table missing from one is a difference, not an error in both.
    if in_sqlite.is_error() && in_ferrous.is_error() {
        in_sqlite = Outcome::Rows(Default::default());
    }
    TableDifference {
        name: name.to_string(),
        sqlite: in_sqlite,
        ferrous: in_ferrous,
    }
}

impl TableDifference {
    /// Whether both have the same columns and rows.
    pub fn is_same(&self) -> bool {
        classify(&self.sqlite, &self.ferrous) == Kind::Same
    }
}

/// The names of the tables of a SQLite database, other than its own.
pub fn sqlite_tables(connection: &Connection) -> Vec<String> {
    let sql = "SELECT name FROM sqlite_schema WHERE type = 'table' \
               AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name";
    let mut statement = connection.prepare(sql).expect("sqlite_schema can be read");
    let names = statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("sqlite_schema can be read");
    names.map(|name| name.expect("a name is text")).collect()
}

/// `name` in double quotes, as both read a name.
pub fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_say_whether_something_is_not_supported() {
        assert!(is_unsupported("Parse error: SELECT does not support UNION"));
        assert!(is_unsupported("Parse error: Unknown function strftime"));
        assert!(is_unsupported(
            "Parse error: ON CONFLICT in INSERT is not supported"
        ));
        assert!(!is_unsupported("Type mismatch for column 'a'"));
        assert!(!is_unsupported("Evaluation error: 1 / 0 divides by zero"));
    }

    #[test]
    fn order_counts_only_with_order_by() {
        assert!(is_ordered("SELECT a FROM t ORDER\n  BY a"));
        assert!(!is_ordered("SELECT a AS \"order\" FROM t"));
    }

    #[test]
    fn statements_that_agree_and_that_do_not() {
        let mut pair = Pair::in_memory();
        let kinds: Vec<Kind> = [
            "CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT)",
            "INSERT INTO t VALUES (1, 'x'), (2, 'y')",
            "SELECT b, a FROM t",
            "SELECT 10/4, 10/4.0",
            "SELECT nope FROM t",
            "CREATE TABLE wr (k TEXT PRIMARY KEY) WITHOUT ROWID",
            // An INTEGER PRIMARY KEY takes only integers in SQLite too.
            "INSERT INTO t VALUES ('abc', 'z')",
            // NULL in SQLite.
            "SELECT 1/0",
            "SELECT 'a' ILIKE 'A'",
            "INSERT OR FAIL INTO t VALUES (3, 'z')",
            "SELECT count(*) FROM t",
        ]
        .iter()
        .map(|sql| pair.run(sql).kind)
        .collect();
        assert_eq!(
            kinds,
            [
                Kind::Same,
                Kind::Same,
                Kind::Same,
                Kind::Same,
                Kind::Same,
                Kind::Unsupported,
                Kind::Same,
                Kind::Stricter,
                Kind::Looser,
                Kind::Unsupported,
                // The row SQLite took and FerrousDB did not.
                Kind::Different,
            ]
        );
    }

    #[test]
    fn a_change_that_differs_is_told_by_the_tables_after_it() {
        let mut pair = Pair::in_memory();
        pair.run("CREATE TABLE t (a TEXT)");
        pair.run("INSERT INTO t VALUES ('Ab'), ('ab')");
        // LIKE ignores case in SQLite, and not in FerrousDB.
        let verdict = pair.run("DELETE FROM t WHERE a LIKE 'ab'");
        assert_eq!(verdict.kind, Kind::Different);
        // The counts differ before the tables do.
        assert!(verdict.tables.is_empty());
        // Once the tables differ, later statements are not blamed for it.
        assert_eq!(pair.run("INSERT INTO t VALUES ('c')").kind, Kind::Same);

        // INSERT ... SELECT ... RETURNING gives rows in SQLite, and changes the table all the same.
        let mut pair = Pair::in_memory();
        pair.run("CREATE TABLE t (a INTEGER)");
        let returning = pair.run("INSERT INTO t SELECT 1 RETURNING a");
        assert_eq!(returning.kind, Kind::Unsupported);
        let after = pair.run("INSERT INTO t VALUES (2)");
        assert_eq!(after.kind, Kind::Same, "{after:?}");
        assert!(after.follows);

        let mut pair = Pair::in_memory();
        pair.run("CREATE TABLE t (a TEXT)");
        pair.run("INSERT INTO t VALUES ('X')");
        // SQLite's LOWER changes only ASCII letters. Both change one row.
        let verdict = pair.run("UPDATE t SET a = LOWER('ÀB')");
        assert_eq!(verdict.kind, Kind::Different);
        assert_eq!(verdict.tables.len(), 1, "{verdict:?}");
        assert_eq!(verdict.tables[0].name, "t");
    }
}
