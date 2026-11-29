//! Values that are computed: operators, functions and what they do in
//! statements and constraints.

mod common;

use common::{run_all, TempDir};
use ferrous_db::{params, FerrousDB, FerrousDBError, Output};

fn db(statements: &[&str]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    run_all(&mut db, statements);
    db
}

/// The rows of a query as text, the values of each with a bar between them.
fn rows(db: &FerrousDB, sql: &str) -> Vec<String> {
    let result = db.query(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    let text = |value: &Option<ferrous_db::DataType>| match value {
        Some(value) => value.get_value(),
        None => "NULL".to_string(),
    };
    let rows = result.rows.iter();
    rows.map(|row| row.iter().map(text).collect::<Vec<_>>().join("|"))
        .collect()
}

fn refused(db: &mut FerrousDB, statements: &[(&str, &str)]) {
    let before = db.clone();
    for (sql, words) in statements {
        let err = match db.execute(sql) {
            Ok(output) => panic!("{sql} was accepted: {output}"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains(words), "{sql}: {err}");
        assert!(*db == before, "{sql}");
    }
}

fn items() -> FerrousDB {
    db(&[
        "CREATE TABLE items (id INT PRIMARY KEY, name TEXT, price REAL, stock INT, sold BOOLEAN)",
        "INSERT INTO items VALUES (1, 'Blue pen', 1.5, 10, true), (2, 'red pen', 2, 0, false)",
        "INSERT INTO items VALUES (3, 'Book 100%', 30, NULL, true), (4, NULL, NULL, 5, NULL)",
    ])
}

// -------------------------------------------------------------- conditions

#[test]
fn where_takes_what_is_computed() {
    let db = items();
    for (condition, ids) in [
        ("price * stock > 10", &["1"][..]),
        ("id % 2 = 0", &["2", "4"]),
        ("items.id + 1 = 2", &["1"]),
        ("name LIKE '%pen'", &["1", "2"]),
        ("name LIKE 'b%'", &[]),
        ("name ILIKE 'b%'", &["1", "3"]),
        ("name LIKE '%!%' ESCAPE '!'", &["3"]),
        ("name NOT LIKE '%pen'", &["3"]),
        ("id IN (1, 3, 99)", &["1", "3"]),
        ("stock NOT IN (0, NULL)", &[]),
        ("COALESCE(stock, 0) IN (0)", &["2", "3"]),
        ("price BETWEEN 1.5 AND 2", &["1", "2"]),
        ("UPPER(SUBSTR(name, 1, 1)) = 'B'", &["1", "3"]),
        ("LENGTH(name) = 8", &["1"]),
        ("name || '!' = 'red pen!'", &["2"]),
        ("CAST(id AS TEXT) || '0' = '40'", &["4"]),
        ("(stock > 5) = sold", &["1", "2"]),
        ("NULLIF(stock, 0) IS NULL", &["2", "3"]),
        ("rowid * 10 = 30", &["3"]),
    ] {
        let sql = format!("SELECT id FROM items WHERE {condition}");
        assert_eq!(rows(&db, &sql), ids, "{condition}");
    }
}

#[test]
fn update_and_delete_take_them_too() {
    let mut db = items();
    run_all(
        &mut db,
        &[
            "UPDATE items SET stock = 99 WHERE name LIKE '%pen' AND stock + 1 = 1",
            "DELETE FROM items WHERE price / 2 > 10 OR id IN (4)",
        ],
    );
    assert_eq!(rows(&db, "SELECT id, stock FROM items"), ["1|10", "2|99"]);
}

#[test]
fn parameters_are_values_in_them() {
    let db = items();
    let ids = |sql: &str, params| {
        let result = db.query_with(sql, params).unwrap();
        result.rows.len()
    };
    let like = "SELECT id FROM items WHERE name LIKE ?";
    assert_eq!(ids(like, params!["%100%"]), 1);
    assert_eq!(ids(like, params![None]), 0);
    let in_list = "SELECT id FROM items WHERE id IN (?, ?, ?)";
    assert_eq!(ids(in_list, params![1, 2, None]), 2);
    let between = "SELECT id FROM items WHERE price BETWEEN ? AND ?";
    assert_eq!(ids(between, params![-1, 2.5]), 2);
    let sum = "SELECT id FROM items WHERE id - ? = ? AND ?";
    assert_eq!(ids(sum, params![-1, 2, true]), 1);
    assert_eq!(ids(sum, params![-1, 2, false]), 0);
    assert_eq!(ids(sum, params![-1, 2, None]), 0);
}

#[test]
fn what_has_no_value_fails_the_statement() {
    let mut db = items();
    refused(
        &mut db,
        &[
            (
                "SELECT id FROM items WHERE 10 / stock > 1",
                "10 / 0 divides by zero",
            ),
            (
                "UPDATE items SET price = 0 WHERE 10 / stock > 1",
                "divides by zero",
            ),
            ("DELETE FROM items WHERE 10 % stock = 0", "divides by zero"),
            (
                "DELETE FROM items WHERE id + 9223372036854775807 > 0",
                "does not fit an INTEGER",
            ),
            (
                "SELECT name FROM items GROUP BY name HAVING 1 / (COUNT(*) - 1) > 0",
                "divides by zero",
            ),
        ],
    );
    // Reading stops at the limit, so the second row is never looked at.
    let sql = "SELECT id FROM items WHERE 10 / stock = 1 LIMIT 1";
    assert_eq!(rows(&db, sql), ["1"]);
    let err = db.get_page_where("items", Some("10 / stock = 1"), 1, 1, None, None);
    assert!(err.is_ok());
    let err = db.get_page_where("items", Some("10 / stock = 1"), 1, 9, None, None);
    assert!(matches!(err, Err(FerrousDBError::Evaluation(_))));
    // One that comes after what already decides the condition is not needed.
    let sql = "SELECT id FROM items WHERE stock <> 0 AND 10 / stock > 1";
    assert_eq!(rows(&db, sql), ["4"]);
}

// ------------------------------------------------------------------ checks

#[test]
fn a_check_takes_them_and_keeps_them_in_the_file() {
    let dir = TempDir::new();
    let create = "CREATE TABLE people (\
         email TEXT CHECK (email LIKE '%_@_%' AND LOWER(email) = email), \
         age INT CHECK (age BETWEEN 0 AND 150), \
         kind TEXT CHECK (kind IN ('a', 'b''c', \"email\")), \
         low INT, high INT, \
         CHECK (high - low >= 0 AND (high + low) % 2 = 0), \
         CHECK (COALESCE(LENGTH(TRIM(kind)), 1) > 0))";
    let good = [
        "INSERT INTO people VALUES ('a@b.c', 30, 'b''c', 2, 4)",
        "INSERT INTO people VALUES (NULL, NULL, NULL, NULL, 1)",
    ];
    let bad = [
        ("INSERT INTO people (email) VALUES ('A@b.c')", "LIKE"),
        ("INSERT INTO people (email) VALUES ('@')", "LIKE"),
        ("INSERT INTO people (age) VALUES (151)", "BETWEEN 0 AND 150"),
        (
            "INSERT INTO people (email, kind) VALUES ('x@y', 'z')",
            "IN ('a', 'b''c', email)",
        ),
        (
            "INSERT INTO people (low, high) VALUES (4, 2)",
            "high - low >= 0",
        ),
        ("INSERT INTO people (low, high) VALUES (1, 2)", "% 2 = 0"),
        (
            "INSERT INTO people (email, kind) VALUES ('  @ ', '  ')",
            "IN (",
        ),
        (
            "INSERT INTO people (low, high) VALUES (1, 9223372036854775807)",
            "cannot be evaluated: Evaluation error: 9223372036854775807 + 1",
        ),
    ];
    let mut saved = FerrousDB::open(dir.db_file()).unwrap();
    run_all(&mut saved, &[create]);
    run_all(&mut saved, &good);
    refused(&mut saved, &bad);
    let schema = saved.tables["people"].to_owned();
    drop(saved);

    let mut read = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(read.tables["people"], schema);
    refused(&mut read, &bad);
    run_all(&mut read, &[good[1]]);
    assert!(read.check_integrity().problems.is_empty());
}

#[test]
fn renaming_a_column_follows_it_into_a_check() {
    let mut db = db(&[
        "CREATE TABLE t (a TEXT, b INT, CHECK (LENGTH(a) + b IN (1, b) AND a LIKE '%a%'))",
        "ALTER TABLE t RENAME COLUMN a TO \"new a\"",
    ]);
    let columns: Vec<String> = db.tables["t"].schema.iter().map(|c| c.to_sql()).collect();
    let check = "CHECK (LENGTH(\"new a\") + b IN (1, b) AND \"new a\" LIKE '%a%')";
    assert!(columns[0].contains(check), "{columns:?}");
    refused(
        &mut db,
        &[
            ("ALTER TABLE t DROP COLUMN \"new a\"", "new a"),
            ("ALTER TABLE t DROP COLUMN b", "b"),
        ],
    );
}

#[test]
fn a_view_keeps_them() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (a INT, b TEXT)",
            "INSERT INTO t VALUES (1, 'x'), (2, 'Y'), (3, 'xy')",
            "CREATE VIEW v AS SELECT a FROM t WHERE b ILIKE '%y%' AND a * 2 BETWEEN 4 AND 6",
            "CREATE VIEW g AS SELECT b, COUNT(*) AS n FROM t GROUP BY b HAVING LENGTH(b) % 2 = 1",
        ],
    );
    drop(db);
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(rows(&db, "SELECT a FROM v"), ["2", "3"]);
    assert_eq!(rows(&db, "SELECT b FROM g WHERE n + 1 = 2"), ["x", "Y"]);
    let output = db.execute("SELECT a FROM v WHERE a IN (3)").unwrap();
    assert!(matches!(output, Output::Rows(result) if result.rows.len() == 1));
}
