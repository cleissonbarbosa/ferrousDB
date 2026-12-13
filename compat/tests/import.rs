//! A SQLite database copied into FerrousDB, and the report of what was not.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process,
};

use ferrous_compat::import::import;
use ferrous_db::Database;
use rusqlite::Connection;

/// A directory of its own, removed with what is in it when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let path = env::temp_dir().join(format!("ferrous-compat-{}-{name}", process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sqlite_file(path: &Path, sql: &str) {
    let connection = Connection::open(path).unwrap();
    connection.execute_batch(sql).unwrap();
}

/// A shop with what FerrousDB takes and what it does not.
const SHOP: &str = "
    -- Made before the table it points at.
    CREATE TABLE orders (
        id INTEGER PRIMARY KEY,
        customer INTEGER REFERENCES customers (id),
        total REAL,
        gross REAL AS (total * 2) STORED
    );
    CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
    CREATE INDEX orders_customer ON orders (customer);
    CREATE VIEW names AS SELECT name FROM customers;
    CREATE TRIGGER early BEFORE INSERT ON orders BEGIN SELECT 1; END;
    CREATE TABLE notes (id INTEGER PRIMARY KEY, at DECIMAL(10, 2));
    INSERT INTO customers VALUES (1, 'Ana'), (2, 'Bia');
    -- SQLite keeps the text in the REAL column.
    INSERT INTO orders (id, customer, total) VALUES (1, 1, 5.0), (2, 2, 20.0), (3, 1, 'lots');
    INSERT INTO notes VALUES (1, '2024-01-01');
";

#[test]
fn what_is_refused_is_reported_and_the_rest_is_copied() {
    let dir = TempDir::new("refused");
    let source = dir.join("shop.sqlite");
    sqlite_file(&source, SHOP);

    let report = import(&source, None).unwrap();
    assert!(!report.is_whole());
    let item = |name: &str| report.items.iter().find(|item| item.name == name).unwrap();

    // The parent first, though SQLite made it second.
    let names: Vec<&str> = report.items.iter().map(|item| item.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "customers",
            "orders",
            "notes",
            "orders_customer",
            "names",
            "early"
        ]
    );

    assert!(item("customers").refused.is_none());
    let customers = item("customers").rows.as_ref().unwrap();
    assert_eq!((customers.copied, customers.total), (2, 2));
    assert!(
        item("customers").differs.is_none(),
        "{:?}",
        item("customers").differs
    );

    let orders = item("orders").rows.as_ref().unwrap();
    assert_eq!((orders.copied, orders.total), (2, 3));
    assert_eq!(orders.refused.len(), 1);
    assert_eq!(orders.refused[0].1, 1);

    assert!(item("notes")
        .refused
        .as_deref()
        .unwrap()
        .contains("DECIMAL"));
    assert!(item("notes").rows.is_none());
    assert!(item("orders_customer").refused.is_none());
    assert!(item("names").refused.is_none());
    assert!(item("names").differs.is_none());
    assert!(item("early").refused.as_deref().unwrap().contains("BEFORE"));

    let text = report.to_string();
    assert!(text.contains("nothing was written"), "{text}");
    assert!(text.contains("1 of the 3 rows of orders"), "{text}");
    assert!(text.contains("rows      4 of 5 copied"), "{text}");
}

#[test]
fn a_database_ferrous_takes_whole_is_written_once_and_the_same() {
    let dir = TempDir::new("whole");
    let source = dir.join("small.sqlite");
    sqlite_file(
        &source,
        "CREATE TABLE a (id INTEGER PRIMARY KEY, name TEXT, price REAL, data BLOB);
         INSERT INTO a VALUES (1, 'x', 1.5, X'00FF'), (2, NULL, NULL, NULL);
         CREATE INDEX a_name ON a (name);
         CREATE VIEW cheap AS SELECT id FROM a WHERE price < 2;",
    );
    let target = dir.join("small.ferrous");

    let report = import(&source, Some(&target)).unwrap();
    assert!(report.is_whole(), "{report}");
    assert!(report.to_string().contains("copied into"), "{report}");

    let db = Database::open(&target).unwrap().connect();
    assert_eq!(db.query("SELECT * FROM a").unwrap().rows.len(), 2);
    assert_eq!(db.query("SELECT id FROM cheap").unwrap().rows.len(), 1);
    drop(db);

    // A file that is there is never written over.
    let again = import(&source, Some(&target)).unwrap_err();
    assert!(again.contains("already exists"), "{again}");
}

#[test]
fn a_file_that_is_no_database_is_an_error() {
    let dir = TempDir::new("not-a-database");
    let source = dir.join("text.sqlite");
    fs::write(
        &source,
        "this is not a database, only some text that is long enough",
    )
    .unwrap();
    assert!(import(&source, None).is_err());
}

#[test]
fn both_importers_retry_failed_inserts_in_source_order() {
    let dir = TempDir::new("retry");
    let source = dir.join("rows.sqlite");
    sqlite_file(
        &source,
        "PRAGMA foreign_keys = OFF;
         CREATE TABLE parent (id INTEGER PRIMARY KEY);
         INSERT INTO parent VALUES (1);
         CREATE TABLE child (id INTEGER PRIMARY KEY, p INTEGER REFERENCES parent(id), qty INTEGER);
         WITH RECURSIVE seq(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM seq WHERE i<99)
         INSERT INTO child SELECT i, CASE WHEN i IN (2, 32) THEN 9 ELSE 1 END,
             CASE WHEN i IN (65, 99) THEN 'bad' ELSE i END FROM seq;",
    );
    let target = dir.join("rows.ferrous");
    let report = import(&source, Some(&target)).unwrap();
    let child = report.items[1].rows.as_ref().unwrap();
    assert_eq!((child.total, child.copied), (99, 95));
    assert_eq!(child.refused.len(), 2);
    assert!(child.refused.iter().all(|(_, n)| *n == 2));
    let copied = Database::open(target).unwrap().connect();
    let mut native = Database::in_memory().connect();
    let result = native.import_sqlite_file(&source).unwrap();
    assert_eq!((result.rows_copied, result.rows_failed), (96, 4));
    assert_eq!(result.warnings.len(), 2);
    assert!(result.warnings[0].starts_with("table 'child' row 2:"));
    assert!(result.warnings[1].starts_with("table 'child' row 65:"));
    for conn in [&copied, &native] {
        let rows = conn.query("SELECT id FROM child ORDER BY id").unwrap().rows;
        let expected: Vec<_> = (1..=99)
            .filter(|i| ![2, 32, 65, 99].contains(i))
            .map(|i| vec![Some(ferrous_db::DataType::Integer(i))])
            .collect();
        assert_eq!(rows, expected);
    }
}

#[test]
fn a_later_row_cannot_satisfy_an_earlier_self_reference() {
    let dir = TempDir::new("self-reference");
    let source = dir.join("nodes.sqlite");
    sqlite_file(
        &source,
        "PRAGMA foreign_keys = OFF;
         CREATE TABLE nodes (id INTEGER PRIMARY KEY, parent INTEGER REFERENCES nodes(id));
         WITH RECURSIVE seq(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM seq WHERE i<64)
         INSERT INTO nodes SELECT i, CASE WHEN i=1 THEN 2 ELSE NULL END FROM seq;",
    );
    let report = import(&source, None).unwrap();
    let rows = report.items[0].rows.as_ref().unwrap();
    assert_eq!((rows.total, rows.copied), (64, 63));
    let mut conn = Database::in_memory().connect();
    let result = conn.import_sqlite_file(&source).unwrap();
    assert_eq!((result.rows_copied, result.rows_failed), (63, 1));
}

#[test]
fn native_import_preserves_per_row_audit_entries_and_write_limits() {
    let dir = TempDir::new("audit");
    let source = dir.join("data.sqlite");
    sqlite_file(
        &source,
        "CREATE TABLE t (id INTEGER PRIMARY KEY);
         WITH RECURSIVE seq(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM seq WHERE i<64)
         INSERT INTO t SELECT i FROM seq;",
    );
    let mut audited = Database::in_memory().connect();
    audited.enable_audit("import", 0);
    assert_eq!(audited.import_sqlite_file(&source).unwrap().rows_copied, 64);
    let entries = audited.audit_history(None).unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|e| e.sql.starts_with("INSERT"))
            .count(),
        64
    );
    for cap in [0, 1] {
        let mut conn = Database::in_memory().connect();
        conn.set_limits(ferrous_db::ExecutionLimits {
            max_rows_affected: Some(cap),
            ..Default::default()
        });
        let report = conn.import_sqlite_file(&source).unwrap();
        assert_eq!(report.rows_copied, 64 * cap as u64);
        assert_eq!(report.rows_failed, 64 - report.rows_copied);
    }
}

#[test]
fn large_values_and_invalid_parameters_keep_rows_aligned() {
    let dir = TempDir::new("large-rows");
    let source = dir.join("data.sqlite");
    sqlite_file(
        &source,
        "CREATE TABLE records (id INTEGER PRIMARY KEY, amount REAL, payload BLOB);
         WITH RECURSIVE seq(i) AS (VALUES (1) UNION ALL SELECT i+1 FROM seq WHERE i<70)
         INSERT INTO records SELECT i, CASE WHEN i=40 THEN 1e999 ELSE 1.5 END,
             CASE WHEN i=3 THEN zeroblob(1048577) ELSE X'FF' END FROM seq;",
    );
    let target = dir.join("data.ferrous");
    let report = import(&source, Some(&target)).unwrap();
    let rows = report.items[0].rows.as_ref().unwrap();
    assert_eq!((rows.total, rows.copied), (70, 69));
    let copied = Database::open(target).unwrap().connect();
    let mut native = Database::in_memory().connect();
    let result = native.import_sqlite_file(&source).unwrap();
    assert_eq!((result.rows_copied, result.rows_failed), (69, 1));
    assert!(result.warnings[0].starts_with("table 'records' row 40:"));
    for conn in [&copied, &native] {
        let rows = conn
            .query("SELECT id, payload FROM records ORDER BY id")
            .unwrap()
            .rows;
        assert_eq!(rows.len(), 69);
        for (row, id) in rows.iter().zip((1..=70i64).filter(|id| *id != 40)) {
            assert_eq!(row[0], Some(id.into()));
            let bytes = if id == 3 { vec![0; 1048577] } else { vec![255] };
            assert_eq!(row[1], Some(bytes.into()));
        }
    }
}
