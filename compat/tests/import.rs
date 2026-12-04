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
