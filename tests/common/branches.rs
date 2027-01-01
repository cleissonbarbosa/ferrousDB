//! A database with two branches, for the tests that merge one into the other.

use std::collections::BTreeMap;

use ferrous_db::{
    Connection, DataType, Database, MergeReport, MergeStrategy, OpenOptions, RowChange, SyncMode,
};
use serde_json::Value;

use super::TempDir;

/// The statements of a schema, and the rows of each table with their ids.
pub type Contents = (Vec<String>, Vec<Vec<Vec<Option<DataType>>>>);

/// The rows by their tables and ids.
pub type JsonRows = BTreeMap<(String, i64), Vec<Value>>;

/// A database on `main`, and a branch `b` made from it.
pub struct Branches {
    pub conn: Connection,
    pub dir: TempDir,
}

impl Branches {
    /// `base` runs before the branch is made, `theirs` on the branch and
    /// `ours` on `main` after it. It is left on `main`.
    pub fn new(base: &[&str], theirs: &[&str], ours: &[&str]) -> Self {
        let dir = TempDir::in_memory();
        // No power is cut here, so nothing waits for the disk. Where there is no
        // directory in memory, the tens of thousands of waits of these tests
        // took 15 minutes on the Windows of CI.
        let options = OpenOptions {
            sync_mode: SyncMode::Off,
            ..OpenOptions::default()
        };
        let conn = Database::open_with(dir.db_file(), options)
            .unwrap()
            .connect();
        let mut branches = Branches { conn, dir };
        branches.run(base);
        branches.conn.branch_create("b").unwrap();
        branches.conn.branch_switch("b").unwrap();
        branches.run(theirs);
        branches.conn.branch_switch("main").unwrap();
        branches.run(ours);
        branches
    }

    /// The same, without the statements that fail.
    pub fn of_those_that_run(base: &[String], theirs: &[String], ours: &[String]) -> Self {
        let mut branches = Branches::new(&[], &[], &[]);
        let run = |branches: &mut Branches, statements: &[String]| {
            for sql in statements {
                let _ = branches.conn.execute(sql);
            }
        };
        branches.conn.branch_delete("b").unwrap();
        run(&mut branches, base);
        branches.conn.branch_create("b").unwrap();
        branches.conn.branch_switch("b").unwrap();
        run(&mut branches, theirs);
        branches.conn.branch_switch("main").unwrap();
        run(&mut branches, ours);
        branches
    }

    pub fn run(&mut self, statements: &[&str]) {
        for sql in statements {
            let run = self.conn.execute(sql);
            run.unwrap_or_else(|err| panic!("{sql}: {err}"));
        }
    }

    pub fn merge(&mut self, strategy: MergeStrategy) -> MergeReport {
        let report = self.conn.branch_merge("b", strategy, false).unwrap();
        let problems = self.conn.check_integrity().unwrap().problems;
        assert!(problems.is_empty(), "{problems:?}");
        report
    }

    pub fn preview(&mut self, strategy: MergeStrategy) -> MergeReport {
        let before = self.contents();
        let report = self.conn.branch_merge("b", strategy, true).unwrap();
        assert!(report.preview && !report.applied);
        assert_eq!(self.contents(), before);
        report
    }

    /// The statements that create the indexes, in the order of their names.
    pub fn indexes(&self) -> Vec<String> {
        self.texts("SELECT sql FROM sqlite_schema WHERE type = 'index' ORDER BY name")
    }

    /// The first column of what a `SELECT` gives.
    pub fn texts(&self, sql: &str) -> Vec<String> {
        let rows = self.conn.query(sql).unwrap().rows;
        let text = |row: Vec<Option<DataType>>| match row.into_iter().next() {
            Some(Some(DataType::Text(text))) => text,
            Some(Some(value)) => value.to_string(),
            other => panic!("{sql}: {other:?}"),
        };
        rows.into_iter().map(text).collect()
    }

    /// The rows that a `SELECT` gives, as texts.
    pub fn cells(&self, sql: &str) -> Vec<Vec<String>> {
        let text = |value: Option<DataType>| match value {
            Some(DataType::Text(text)) => text,
            Some(value) => value.to_string(),
            None => "NULL".to_string(),
        };
        let rows = self.conn.query(sql).unwrap().rows.into_iter();
        rows.map(|row| row.into_iter().map(text).collect())
            .collect()
    }

    /// The same, each with spaces between its values.
    pub fn rows(&self, sql: &str) -> Vec<String> {
        self.cells(sql).iter().map(|row| row.join(" ")).collect()
    }

    fn tables(&self) -> Vec<String> {
        self.texts("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
    }

    /// The rows of each table in the order of their values, without their ids.
    pub fn sorted_rows(&self) -> BTreeMap<String, Vec<String>> {
        let sorted = |table: String| {
            let mut rows = self.rows(&format!("SELECT * FROM {table}"));
            rows.sort_unstable();
            (table, rows)
        };
        self.tables().into_iter().map(sorted).collect()
    }

    /// The rows by their tables and ids, with the values as a report has them.
    pub fn json_rows(&self) -> JsonRows {
        let json = |value: Option<DataType>| match value {
            None => Value::Null,
            Some(DataType::Integer(value)) => value.into(),
            Some(DataType::Text(text)) => text.into(),
            Some(other) => panic!("{other}"),
        };
        let mut all = JsonRows::new();
        for table in self.tables() {
            let sql = format!("SELECT rowid, * FROM {table}");
            for row in self.conn.query(&sql).unwrap().rows {
                let mut values: Vec<Value> = row.into_iter().map(json).collect();
                let id = values.remove(0).as_i64().unwrap();
                all.insert((table.clone(), id), values);
            }
        }
        all
    }

    /// The rows are those that there were `before` with the changes that the
    /// report tells, if the merge added no column, and else have those.
    #[track_caller]
    pub fn check_changes(&self, before: JsonRows, report: &MergeReport, at: &str) {
        let now = self.json_rows();
        let mut expected = before;
        for change in &report.row_changes {
            let (id, was, is) = match change.clone() {
                RowChange::Insert {
                    table,
                    row_id,
                    values,
                } => ((table, row_id), None, Some(values)),
                RowChange::Update {
                    table,
                    row_id,
                    old,
                    new,
                } => ((table, row_id), Some(old), Some(new)),
                RowChange::Delete { table, row_id, old } => ((table, row_id), Some(old), None),
            };
            assert_eq!(now.get(&id), is.as_ref(), "{at}: {change:?}");
            assert_eq!(expected.remove(&id), was, "{at}: {change:?}");
            expected.extend(is.map(|is| (id, is)));
        }
        if report.schema_changes.is_empty() {
            assert_eq!(now, expected, "{at}");
        }
        let ids = |rows: &JsonRows| rows.keys().cloned().collect::<Vec<_>>();
        assert_eq!(ids(&now), ids(&expected), "{at}");
    }

    pub fn contents(&self) -> Contents {
        let rows = |table: String| {
            let sql = format!("SELECT rowid, * FROM {table} ORDER BY rowid");
            self.conn.query(&sql).unwrap().rows
        };
        (
            self.texts("SELECT sql FROM sqlite_schema ORDER BY name"),
            self.tables().into_iter().map(rows).collect(),
        )
    }

    #[track_caller]
    pub fn refuses(&mut self, index: &str, sql: &str) {
        let refused = self.conn.execute(sql).unwrap_err().to_string();
        let expected = format!("Constraint violation: UNIQUE constraint failed: {index}");
        assert_eq!(refused, expected, "{sql}");
    }
}

pub fn kinds(report: &MergeReport) -> Vec<&str> {
    let conflicts = report.conflicts.iter();
    conflicts.map(|conflict| conflict.kind.as_str()).collect()
}

#[track_caller]
pub fn applied_without_conflicts(report: &MergeReport) {
    assert!(report.applied && report.conflicts.is_empty(), "{report:?}");
}
