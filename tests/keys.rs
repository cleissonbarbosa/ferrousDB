//! A PRIMARY KEY or a UNIQUE has an index of its own, which every change keeps
//! up to date and which is made again when a file is opened. Checking a key or
//! a foreign key, and finding a row by its key, read it and not every row: the
//! unit test `loading_rows_reads_no_more_rows_than_it_adds` counts the rows.

mod common;

use common::{run_all, TempDir};
use ferrous_db::{DataType, FerrousDB};

fn detail(db: &FerrousDB, sql: &str) -> String {
    let found = db.query(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    match &found.rows[0][2] {
        Some(DataType::Text(detail)) => detail.clone(),
        other => panic!("{other:?}"),
    }
}

fn count(db: &FerrousDB, sql: &str) -> i64 {
    match db.query(sql).unwrap().rows[0][0] {
        Some(DataType::Integer(count)) => count,
        ref other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn a_key_is_found_by_its_index_after_the_file_is_opened_again() {
    let dir = TempDir::new();
    {
        let mut db = FerrousDB::open(dir.db_file()).unwrap();
        run_all(
            &mut db,
            &[
                "CREATE TABLE t (id INT PRIMARY KEY, code TEXT, a INT, b INT)",
                "ALTER TABLE t ADD CONSTRAINT one_code UNIQUE (code)",
                "ALTER TABLE t ADD CONSTRAINT pair UNIQUE (a, b)",
                "INSERT INTO t VALUES (1, 'x', 1, 1), (2, 'y', 1, 2), (3, NULL, NULL, 1)",
            ],
        );
    }
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(
        detail(&db, "SELECT * FROM t WHERE id = 2"),
        "SEARCH t USING PRIMARY KEY (id = ?)"
    );
    assert_eq!(
        detail(&db, "SELECT * FROM t WHERE code = 'y'"),
        "SEARCH t USING UNIQUE KEY (code = ?)"
    );
    assert_eq!(count(&db, "SELECT id FROM t WHERE code = 'y'"), 2);
    for (sql, failed) in [
        ("INSERT INTO t VALUES (2, 'z', 9, 9)", "PRIMARY KEY"),
        ("INSERT INTO t VALUES (4, 'x', 9, 9)", "one_code"),
        ("INSERT INTO t VALUES (4, 'z', 1, 2)", "pair"),
        ("UPDATE t SET code = 'x' WHERE id = 2", "one_code"),
    ] {
        let err = db.execute(sql).unwrap_err().to_string();
        assert!(err.contains(failed), "{sql}: {err}");
    }
    // NULL is like no other value.
    run_all(
        &mut db,
        &[
            "INSERT INTO t VALUES (4, NULL, NULL, 1)",
            "INSERT INTO t VALUES (5, 'z', 1, NULL)",
            "INSERT INTO t VALUES (6, 'w', 1, NULL)",
        ],
    );
    assert_eq!(count(&db, "SELECT count(*) FROM t"), 6);
}

#[test]
fn a_key_is_what_the_rows_have_after_what_failed_was_undone() {
    let mut db = FerrousDB::in_memory();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (id INT PRIMARY KEY, u INT UNIQUE)",
            "INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)",
            "BEGIN",
        ],
    );
    for sql in [
        // All the rows get one value, and give it back.
        "UPDATE t SET u = 5",
        "UPDATE t SET id = 1",
        "INSERT INTO t VALUES (4, 40), (5, 40)",
        "INSERT INTO t VALUES (6, 60), (6, 61)",
        "UPDATE t SET id = id + 1 WHERE id < 3",
    ] {
        assert!(db.execute(sql).is_err(), "{sql}");
    }
    run_all(
        &mut db,
        &[
            "INSERT INTO t VALUES (4, 5)",
            "UPDATE t SET id = id + 10",
            "DELETE FROM t WHERE u = 20",
        ],
    );
    assert_eq!(count(&db, "SELECT u FROM t WHERE id = 14"), 5);
    assert_eq!(count(&db, "SELECT count(*) FROM t WHERE id = 12"), 0);
    run_all(&mut db, &["ROLLBACK"]);
    assert_eq!(count(&db, "SELECT u FROM t WHERE id = 2"), 20);
    assert!(db.execute("INSERT INTO t VALUES (4, 30)").is_err());
    run_all(&mut db, &["INSERT INTO t VALUES (4, 5)"]);
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn a_foreign_key_is_checked_through_the_key_it_points_to() {
    let mut db = FerrousDB::in_memory();
    run_all(
        &mut db,
        &[
            "CREATE TABLE p (id INT PRIMARY KEY, code TEXT UNIQUE)",
            "CREATE TABLE c (n INT, p INT REFERENCES p (id), code TEXT REFERENCES p (code) \
             ON UPDATE CASCADE)",
            "CREATE TABLE d (n INT, p INT REFERENCES p (id) ON DELETE CASCADE)",
            "CREATE INDEX c_p ON c (p)",
            "INSERT INTO p VALUES (1, 'a'), (2, 'b'), (3, 'c')",
            "INSERT INTO c VALUES (1, 1, 'a'), (2, 1, NULL), (3, NULL, 'b')",
            "INSERT INTO d VALUES (1, 3), (2, 3)",
        ],
    );
    for (sql, failed) in [
        ("INSERT INTO c VALUES (4, 9, NULL)", "FOREIGN KEY"),
        ("INSERT INTO c VALUES (4, NULL, 'z')", "FOREIGN KEY"),
        ("DELETE FROM p WHERE id = 1", "FOREIGN KEY"),
        ("UPDATE p SET id = 7 WHERE id = 1", "FOREIGN KEY"),
    ] {
        let err = db.execute(sql).unwrap_err().to_string();
        assert!(err.contains(failed), "{sql}: {err}");
    }
    run_all(
        &mut db,
        &[
            "UPDATE p SET code = 'bb' WHERE id = 2",
            "DELETE FROM p WHERE id = 3",
            "UPDATE p SET id = 5 WHERE id = 2",
        ],
    );
    assert_eq!(count(&db, "SELECT n FROM c WHERE code = 'bb'"), 3);
    assert_eq!(count(&db, "SELECT count(*) FROM d"), 0);
    assert!(db.check_integrity().problems.is_empty());
}

/// A key follows its columns when they are renamed, moved or given another
/// type, and goes with them.
#[test]
fn a_key_follows_its_columns() {
    let mut db = FerrousDB::in_memory();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (a INT, id INT PRIMARY KEY, u TEXT)",
            "INSERT INTO t VALUES (1, 1, 'x'), (2, 2, 'y')",
            "ALTER TABLE t RENAME COLUMN id TO key",
            "ALTER TABLE t DROP COLUMN a",
            "ALTER TABLE t ADD COLUMN v INT UNIQUE",
            "UPDATE t SET v = key * 10",
            "ALTER TABLE t RENAME TO s",
        ],
    );
    assert_eq!(
        detail(&db, "SELECT * FROM s WHERE key = 2"),
        "SEARCH s USING PRIMARY KEY (key = ?)"
    );
    assert_eq!(count(&db, "SELECT key FROM s WHERE v = 20"), 2);
    assert!(db.execute("INSERT INTO s VALUES (3, 'z', 10)").is_err());
    assert!(db.execute("INSERT INTO s VALUES (2, 'z', 30)").is_err());
    run_all(&mut db, &["INSERT INTO s VALUES (3, 'z', 30)"]);
    assert_eq!(count(&db, "SELECT key FROM s WHERE v = 30"), 3);
}
