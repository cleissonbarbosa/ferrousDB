//! Two databases, one in each engine, that go on from the same tables.

use std::collections::BTreeSet;

use ferrous_db::{Connection as FerrousConn, Database, IndexedValue};
use rusqlite::Connection;

use super::Refusal;
use crate::{
    compare::{classify, contents, differing_tables, is_ordered, Kind, TableDifference},
    outcome::{run_ferrous, run_sqlite_and_tell, Outcome},
    split::first_word,
};

/// What each engine gave for a statement, and how they compare.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub kind: Kind,
    pub sqlite: Outcome,
    pub ferrous: Outcome,
    /// The tables that are not the same after it, when they are what makes
    /// it [`Kind::Different`].
    pub tables: Vec<TableDifference>,
    /// What else differs, such as whether a transaction is open, or the
    /// indexes, views and triggers there are.
    pub note: Option<String>,
    /// When FerrousDB refused what SQLite ran: the refusal it makes on
    /// purpose that this is, if it is one.
    pub refusal: Option<Refusal>,
}

impl Step {
    /// Whether this is a finding: FerrousDB panicked, ran what SQLite
    /// refuses, gave other rows, names, counts, tables, schema or transaction,
    /// or refused what SQLite ran, other than on purpose.
    pub fn is_finding(&self) -> bool {
        is_finding(self.kind, self.refusal)
    }
}

fn is_finding(kind: Kind, refusal: Option<Refusal>) -> bool {
    match kind {
        Kind::Same => false,
        Kind::Stricter | Kind::Unsupported => refusal.is_none(),
        Kind::Names | Kind::Different | Kind::Looser | Kind::Crashed => true,
    }
}

/// A database in each engine, in memory, with foreign keys on in both.
pub struct Twin {
    pub sqlite: Connection,
    pub ferrous: FerrousConn,
}

impl Default for Twin {
    fn default() -> Self {
        Self::new()
    }
}

/// What a twin runs before anything else: SQLite checks foreign keys only
/// when asked, and FerrousDB always does.
pub const SETUP: &str = "PRAGMA foreign_keys = ON";

impl Twin {
    pub fn new() -> Twin {
        let sqlite = Connection::open_in_memory().expect("SQLite opens a database in memory");
        sqlite
            .execute_batch(SETUP)
            .expect("SQLite takes PRAGMA foreign_keys");
        let mut ferrous = Database::in_memory().connect();
        ferrous
            .execute(SETUP)
            .expect("FerrousDB takes PRAGMA foreign_keys = ON");
        Twin { sqlite, ferrous }
    }

    /// Runs `sql`, one statement, in both, and compares what they gave, the
    /// tables they leave, the names of their indexes, views and triggers, and
    /// whether a transaction is open.
    ///
    /// When FerrousDB refuses what SQLite runs, what SQLite did is undone, by
    /// a savepoint around statements that do not control transactions or
    /// savepoints, so that the next statement finds the same tables in both.
    /// The refusal is a finding unless it is a [`Refusal`].
    pub fn run(&mut self, sql: &str) -> Step {
        let control = is_transaction_control(sql);
        if !control {
            self.sqlite
                .execute_batch("SAVEPOINT random")
                .expect("SQLite opens a savepoint");
        }
        let (mut sqlite, _) = run_sqlite_and_tell(&self.sqlite, sql);
        let mut ferrous = run_ferrous(&mut self.ferrous, sql);
        if !is_ordered(sql) {
            for outcome in [&mut sqlite, &mut ferrous] {
                if let Outcome::Rows(rows) = outcome {
                    rows.sort();
                }
            }
        }
        let mut kind = classify(&sqlite, &ferrous);
        let refused = matches!(kind, Kind::Unsupported | Kind::Stricter);
        let refusal = match (&ferrous, refused) {
            (Outcome::Error(message), true) => Refusal::of(message),
            _ => None,
        };
        if !control {
            let end = if refused {
                "ROLLBACK TO random; RELEASE random"
            } else {
                "RELEASE random"
            };
            self.sqlite
                .execute_batch(end)
                .expect("SQLite ends its savepoint");
        }

        let mut tables = Vec::new();
        let mut note = None;
        // A query changes nothing. Anything else is followed by a look at
        // every table, also when it failed: a statement that fails changes
        // nothing, in either.
        if !is_query(sql) {
            let differing = differing_tables(&self.sqlite, &self.ferrous);
            if !differing.is_empty() {
                if !is_finding(kind, refusal) {
                    if refused {
                        note = Some("FerrousDB refused it, and its tables changed".to_string());
                    }
                    kind = Kind::Different;
                }
                tables = differing
                    .iter()
                    .map(|name| contents(&self.sqlite, &self.ferrous, name))
                    .collect();
            }
        }
        if changes_schema(sql) && !is_finding(kind, refusal) {
            let (in_sqlite, in_ferrous) =
                (sqlite_schema(&self.sqlite), ferrous_schema(&self.ferrous));
            if in_sqlite != in_ferrous {
                kind = Kind::Different;
                let only = |a: &BTreeSet<String>, b: &BTreeSet<String>| {
                    let names: Vec<&str> = a.difference(b).map(String::as_str).collect();
                    if names.is_empty() {
                        "nothing".to_string()
                    } else {
                        names.join(", ")
                    }
                };
                note = Some(format!(
                    "SQLite alone has {}, and FerrousDB alone has {}",
                    only(&in_sqlite, &in_ferrous),
                    only(&in_ferrous, &in_sqlite)
                ));
            } else if let Some(mismatch) = index_binding_difference(&self.sqlite, &self.ferrous) {
                kind = Kind::Different;
                note = Some(mismatch);
            }
        }
        let open_in_sqlite = !self.sqlite.is_autocommit();
        let open_in_ferrous = self.ferrous.in_transaction();
        if open_in_sqlite != open_in_ferrous && !is_finding(kind, refusal) {
            kind = Kind::Different;
            let open = |open: bool| if open { "open" } else { "not open" };
            note = Some(format!(
                "a transaction is {} in SQLite and {} in FerrousDB",
                open(open_in_sqlite),
                open(open_in_ferrous)
            ));
        }
        Step {
            kind,
            sqlite,
            ferrous,
            tables,
            note,
            refusal,
        }
    }
}

/// Checks the table and ordered key columns of each common named index.
/// SQLite's metadata gives the direction but no text for expression keys.
fn index_binding_difference(sqlite: &Connection, ferrous: &FerrousConn) -> Option<String> {
    let snap = ferrous.schema_snapshot().ok()?;
    if snap.indexes.is_empty() {
        return None;
    }
    let mut indexes: Vec<_> = snap.indexes.iter().collect();
    indexes.sort_unstable_by_key(|(name, _)| *name);
    let mut table = sqlite
        .prepare_cached("SELECT tbl_name FROM sqlite_schema WHERE type = 'index' AND name = ?1")
        .expect("SQLite exposes the indexed table");
    let mut keys = sqlite
        .prepare_cached(
            "SELECT name, desc FROM pragma_index_xinfo(?1) WHERE key = 1 ORDER BY seqno",
        )
        .expect("SQLite exposes the ordered index keys");
    for (name, index) in indexes {
        let other_table: String = table
            .query_row([name], |row| row.get(0))
            .expect("the index exists in both databases");
        let other_keys: Vec<(Option<String>, bool)> = keys
            .query_map([name], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("SQLite can read the index keys")
            .collect::<Result<_, _>>()
            .expect("the keys have names or NULL and a direction");
        let has_same_keys = index.keys.len() == other_keys.len()
            && index
                .keys
                .iter()
                .zip(&other_keys)
                .all(|(key, (column, desc))| {
                    let same_column = match &key.on {
                        IndexedValue::Column(name) => column.as_ref() == Some(name),
                        IndexedValue::Expression(_) => true,
                    };
                    same_column && key.descending == *desc
                });
        if index.table != other_table || !has_same_keys {
            return Some(format!(
                "index {name} is on {other_table} {other_keys:?} in SQLite and on {} {:?} in FerrousDB",
                index.table,
                index.keys
            ));
        }
    }
    None
}

/// Whether `sql` may change the indexes, views or triggers there are: a
/// statement that makes, drops or changes something, or that ends a
/// transaction.
fn changes_schema(sql: &str) -> bool {
    let first = first_word(sql);
    [
        "CREATE", "DROP", "ALTER", "COMMIT", "END", "ROLLBACK", "RELEASE",
    ]
    .iter()
    .any(|word| first.eq_ignore_ascii_case(word))
}

/// The indexes, views and triggers of SQLite, as `index i1`, `view v2` and
/// `trigger g3`, without the indexes it makes itself for keys.
pub fn sqlite_schema(connection: &Connection) -> BTreeSet<String> {
    let sql = "SELECT type || ' ' || name FROM sqlite_schema \
               WHERE type IN ('index', 'view', 'trigger') AND sql IS NOT NULL";
    let mut statement = connection.prepare(sql).expect("sqlite_schema can be read");
    let names = statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("sqlite_schema can be read");
    names.map(|name| name.expect("a name is text")).collect()
}

/// The indexes, views and triggers of FerrousDB, named as
/// [`sqlite_schema`] names them. FerrousDB keeps only the indexes that
/// CREATE INDEX made.
pub fn ferrous_schema(db: &FerrousConn) -> BTreeSet<String> {
    let Ok(snap) = db.schema_snapshot() else {
        return BTreeSet::new();
    };
    let indexes = snap.indexes.into_keys().map(|name| format!("index {name}"));
    let views = snap.views.into_keys().map(|name| format!("view {name}"));
    let triggers = snap
        .triggers
        .into_keys()
        .map(|name| format!("trigger {name}"));
    indexes.chain(views).chain(triggers).collect()
}

/// Whether the statement needs to see the real transaction and savepoint stack.
fn is_transaction_control(sql: &str) -> bool {
    let first = first_word(sql);
    [
        "BEGIN",
        "START",
        "COMMIT",
        "END",
        "ROLLBACK",
        "SAVEPOINT",
        "RELEASE",
    ]
    .iter()
    .any(|word| first.eq_ignore_ascii_case(word))
}

/// Whether `sql` is a SELECT, which changes nothing in either engine.
fn is_query(sql: &str) -> bool {
    first_word(sql).eq_ignore_ascii_case("SELECT")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_ferrous_refuses_is_undone_in_sqlite() {
        let mut twin = Twin::new();
        for sql in [
            "CREATE TABLE t (a INTEGER UNIQUE)",
            "INSERT INTO t VALUES (1), (2)",
        ] {
            assert_eq!(twin.run(sql).kind, Kind::Same, "{sql}");
        }
        // SQLite gives NULL; FerrousDB refuses the division.
        let step = twin.run("UPDATE t SET a = a / 0");
        assert_eq!(step.kind, Kind::Stricter, "{step:?}");
        assert!(step.tables.is_empty());
        // The tables are the same again, and so is what comes after.
        assert_eq!(twin.run("UPDATE t SET a = 5 WHERE a = 1").kind, Kind::Same);
        assert_eq!(twin.run("SELECT a FROM t").kind, Kind::Same);
    }

    #[test]
    fn a_change_that_differs_is_found_in_the_tables() {
        let mut twin = Twin::new();
        twin.run("CREATE TABLE t (a TEXT)");
        twin.run("INSERT INTO t VALUES ('Ab'), ('ab')");
        // LIKE ignores case in SQLite, and not in FerrousDB.
        let step = twin.run("DELETE FROM t WHERE a LIKE 'ab'");
        assert_eq!(step.kind, Kind::Different);
    }

    #[test]
    fn what_only_ferrous_refuses_is_a_finding_unless_it_is_on_purpose() {
        let mut twin = Twin::new();
        twin.run("CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER)");
        // SQLite reads '12abc' as 12; FerrousDB refuses it, on purpose.
        let cast = twin.run("INSERT INTO t VALUES (1, CAST('12abc' AS INTEGER))");
        assert_eq!(cast.refusal, Some(Refusal::CastOfText), "{cast:?}");
        assert!(!cast.is_finding());
        // SQLite gives a NULL INTEGER PRIMARY KEY the next rowid.
        let key = twin.run("INSERT INTO t VALUES (NULL, 1)");
        assert_eq!(key.kind, Kind::Stricter);
        assert!(key.is_finding(), "{key:?}");
    }

    #[test]
    fn indexes_views_and_triggers_are_compared_by_name() {
        let mut twin = Twin::new();
        twin.run("CREATE TABLE t (a INTEGER UNIQUE)");
        assert_eq!(twin.run("CREATE INDEX i ON t (a)").kind, Kind::Same);
        assert_eq!(sqlite_schema(&twin.sqlite), ferrous_schema(&twin.ferrous));
        // Only in FerrousDB, as if a statement had made it there alone.
        twin.ferrous
            .execute("CREATE VIEW v AS SELECT a FROM t")
            .unwrap();
        let step = twin.run("DROP INDEX i");
        assert_eq!(step.kind, Kind::Different);
        let note = step.note.unwrap();
        assert!(note.contains("FerrousDB alone has view v"), "{note}");
    }

    #[test]
    fn savepoint_commands_run_without_a_wrapper() {
        let mut twin = Twin::new();
        for sql in [
            "CREATE TABLE t (a INTEGER UNIQUE)",
            "-- the outer savepoint\n/* starts a transaction */ SAVEPOINT outer_mark;",
            "INSERT INTO t VALUES (1)",
            "SAVEPOINT random",
            "CREATE VIEW v AS SELECT a FROM t",
            "INSERT INTO t VALUES (2)",
        ] {
            let step = twin.run(sql);
            assert_eq!(step.kind, Kind::Same, "{sql}: {step:?}");
        }
        assert!(!twin.sqlite.is_autocommit());
        assert!(twin.ferrous.in_transaction());

        // A statement FerrousDB refuses is still undone using the inner
        // wrapper, even when it shadows a savepoint of the same name.
        assert_eq!(twin.run("UPDATE t SET a = a / 0").kind, Kind::Stricter);
        for sql in [
            "ROLLBACK/* rewind */TRANSACTION TO SAVEPOINT RANDOM",
            "SELECT a FROM t",
            "RELEASE random",
            "/* commits */ ReLeAsE/* outer */ SAVEPOINT outer_mark",
        ] {
            let step = twin.run(sql);
            assert_eq!(step.kind, Kind::Same, "{sql}: {step:?}");
        }
        assert!(sqlite_schema(&twin.sqlite).is_empty());
        assert!(ferrous_schema(&twin.ferrous).is_empty());
        assert!(twin.sqlite.is_autocommit());
        assert!(!twin.ferrous.in_transaction());
    }

    #[test]
    fn savepoint_errors_do_not_touch_the_wrapper_or_real_savepoints() {
        let mut twin = Twin::new();
        for (sql, fails) in [
            ("RELEASE random", true),
            ("ROLLBACK TO random", true),
            ("BEGIN;", false),
            ("SAVEPOINT random", false),
            ("SAVEPOINT later", false),
            ("ROLLBACK TO random", false),
            ("RELEASE later", true),
            ("RELEASE random", false),
            ("ROLLBACK TO random", true),
        ] {
            let step = twin.run(sql);
            assert_eq!(step.kind, Kind::Same, "{sql}: {step:?}");
            assert_eq!(step.sqlite.is_error(), fails, "{sql}: {step:?}");
        }
        assert!(!twin.sqlite.is_autocommit());
        assert!(twin.ferrous.in_transaction());
        assert_eq!(twin.run("COMMIT;").kind, Kind::Same);
    }

    #[test]
    fn transactions_are_followed_in_both() {
        let mut twin = Twin::new();
        twin.run("CREATE TABLE t (a INTEGER)");
        for sql in [
            "BEGIN;",
            "/* change */ INSERT INTO t VALUES (1);",
            "-- end the transaction\nROLLBACK;",
            "; /* settings */ BEGIN/* transaction */ TRANSACTION;",
            "INSERT INTO t VALUES (2);",
            "COMMIT;",
        ] {
            assert_eq!(twin.run(sql).kind, Kind::Same, "{sql}");
        }
        assert!(twin.sqlite.is_autocommit());
        assert!(!twin.ferrous.in_transaction());
        assert_eq!(twin.run("SELECT a FROM t").kind, Kind::Same);
    }

    #[test]
    fn changed_row_counts_and_contents_can_differ_together() {
        let mut twin = Twin::new();
        twin.run("CREATE TABLE t (word TEXT)");
        twin.run("INSERT INTO t VALUES ('Ab'), ('ab')");
        let step = twin.run("DELETE FROM t WHERE word LIKE 'ab'");
        assert_eq!(step.kind, Kind::Different);
        assert_eq!(step.tables.len(), 1);
        assert_eq!(step.tables[0].name, "t");
    }

    #[test]
    fn a_common_index_can_have_different_key_columns() {
        let mut twin = Twin::new();
        twin.run("CREATE TABLE t (a INTEGER, b INTEGER)");
        twin.run("BEGIN");
        twin.sqlite
            .execute("CREATE INDEX i ON t (a DESC)", [])
            .unwrap();
        twin.ferrous
            .execute("CREATE INDEX i ON t (b DESC)")
            .unwrap();
        let step = twin.run("COMMIT");
        assert_eq!(step.kind, Kind::Different);
        assert!(step.note.unwrap().starts_with("index i is on t"));
    }
}
