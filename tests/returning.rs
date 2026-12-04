//! A `RETURNING` that cannot be read or computed fails its statement, and a
//! statement that fails changes nothing: not the file, and not what an open
//! transaction sees.

use ferrous_db::{Connection, DataType, Database, FerrousDBError, Output};

fn shop() -> (Database, Connection) {
    let db = Database::in_memory();
    let mut conn = db.connect();
    for sql in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT UNIQUE, n INTEGER)",
        "CREATE INDEX t_n ON t (n)",
        "INSERT INTO t VALUES (1, 'a', 10), (2, 'b', 20), (3, 'c', 30)",
        "CREATE TABLE changes (id INTEGER, n INTEGER)",
        "INSERT INTO changes VALUES (1, 100), (3, 300)",
        "CREATE TABLE log (what TEXT, id INTEGER)",
        "CREATE TRIGGER t_added AFTER INSERT ON t BEGIN \
         INSERT INTO log VALUES ('added', NEW.id); END",
        "CREATE TRIGGER t_changed AFTER UPDATE ON t BEGIN \
         INSERT INTO log VALUES ('changed', NEW.id); END",
        "CREATE TRIGGER t_removed AFTER DELETE ON t BEGIN \
         INSERT INTO log VALUES ('removed', OLD.id); END",
    ] {
        conn.execute(sql)
            .unwrap_or_else(|err| panic!("{sql}: {err}"));
    }
    (db, conn)
}

/// Every row of every table, as the connection sees them now.
fn seen(conn: &Connection) -> Vec<Vec<Vec<Option<DataType>>>> {
    ["t", "changes", "log"]
        .iter()
        .map(|table| {
            conn.query(&format!("SELECT * FROM {table} ORDER BY 1, 2"))
                .unwrap()
                .rows
        })
        .collect()
}

fn bytes(conn: &Connection) -> Vec<u8> {
    conn.database().to_bytes().unwrap()
}

fn assert_sound(conn: &Connection, sql: &str) {
    let problems = conn.check_integrity().unwrap().problems;
    assert!(problems.is_empty(), "after {sql}: {problems:?}");
}

/// Each changes rows, and then asks for something that is not there or that
/// cannot be computed from them.
const FAILING: &[&str] = &[
    "INSERT INTO t VALUES (10, 'j', 100) RETURNING id, nope",
    "INSERT INTO t VALUES (10, 'j', 100), (11, 'k', 110) RETURNING u.id",
    "INSERT INTO t VALUES (10, 'j', 9223372036854775807) RETURNING n + 1",
    "INSERT INTO t VALUES (3, 'z', 1) ON CONFLICT (id) DO UPDATE SET n = 0 RETURNING nope",
    "INSERT OR REPLACE INTO t VALUES (3, 'z', 1) RETURNING nope",
    "UPDATE t SET n = n + 1 WHERE id = 1 RETURNING nope",
    "UPDATE t SET n = 9223372036854775807 RETURNING n + 1",
    "UPDATE t SET n = c.n FROM changes c WHERE c.id = t.id RETURNING nope",
    "UPDATE t SET n = 9223372036854775807 FROM changes c WHERE c.id = t.id RETURNING n + 1",
    "DELETE FROM t WHERE id = 2 RETURNING nope",
    "DELETE FROM t RETURNING ABS(-9223372036854775807 - n / 30)",
];

#[test]
fn a_returning_that_fails_changes_nothing() {
    for sql in FAILING {
        let (_db, mut conn) = shop();
        let (file, rows) = (bytes(&conn), seen(&conn));
        let err = conn.execute(sql).expect_err(sql);
        assert!(
            matches!(
                err,
                FerrousDBError::ColumnNotFound(_)
                    | FerrousDBError::ParseError(_)
                    | FerrousDBError::Evaluation(_)
            ),
            "{sql}: {err:?}"
        );
        assert!(!conn.in_transaction(), "{sql} left a transaction open");
        assert!(bytes(&conn) == file, "{sql} failed and changed the file");
        assert_eq!(seen(&conn), rows, "{sql} failed and changed the rows");
        assert_sound(&conn, sql);
    }
}

#[test]
fn a_returning_that_fails_in_a_transaction_changes_nothing_of_it() {
    for sql in FAILING {
        let (_db, mut conn) = shop();
        conn.execute("BEGIN").unwrap();
        conn.execute("INSERT INTO t VALUES (4, 'd', 40)").unwrap();
        let (file, rows) = (bytes(&conn), seen(&conn));
        conn.execute(sql).expect_err(sql);
        assert!(conn.in_transaction(), "{sql} ended the transaction");
        assert!(bytes(&conn) == file, "{sql} failed and changed the file");
        assert_eq!(seen(&conn), rows, "{sql} failed and changed the rows");
        assert_sound(&conn, sql);

        // What the transaction did before is still there to commit.
        conn.execute("COMMIT").unwrap();
        assert_eq!(seen(&conn), rows, "{sql} changed what was committed");
        assert_sound(&conn, sql);

        // And nothing of the statement comes back with a ROLLBACK either.
        let committed = bytes(&conn);
        conn.execute("BEGIN").unwrap();
        conn.execute(sql).expect_err(sql);
        conn.execute("ROLLBACK").unwrap();
        assert!(
            bytes(&conn) == committed,
            "{sql}: ROLLBACK gave other bytes"
        );
    }
}

#[test]
fn a_returning_that_fails_in_a_savepoint_leaves_the_savepoint() {
    for sql in FAILING {
        let (_db, mut conn) = shop();
        let file = bytes(&conn);
        conn.execute("SAVEPOINT s").unwrap();
        conn.execute("DELETE FROM t WHERE id = 1").unwrap();
        let rows = seen(&conn);
        conn.execute(sql).expect_err(sql);
        assert_eq!(seen(&conn), rows, "{sql} failed and changed the rows");
        conn.execute("ROLLBACK TO s").unwrap();
        conn.execute("RELEASE s").unwrap();
        assert!(!conn.in_transaction());
        assert!(
            bytes(&conn) == file,
            "{sql}: the savepoint gave other bytes"
        );
    }
}

#[test]
fn a_returning_that_can_be_computed_still_gives_its_rows() {
    let (_db, mut conn) = shop();
    let int = |n| Some(DataType::Integer(n));
    let rows = |conn: &mut Connection, sql: &str| match conn.execute(sql) {
        Ok(Output::Rows(set)) => set.rows,
        other => panic!("{sql}: {other:?}"),
    };
    assert_eq!(
        rows(
            &mut conn,
            "INSERT INTO t VALUES (10, 'j', 100) RETURNING id, n * 2"
        ),
        [[int(10), int(200)]]
    );
    assert_eq!(
        rows(
            &mut conn,
            "UPDATE t SET n = c.n FROM changes c WHERE c.id = t.id RETURNING id, n"
        ),
        [[int(1), int(100)], [int(3), int(300)]]
    );
    conn.execute("BEGIN").unwrap();
    assert_eq!(
        rows(&mut conn, "UPDATE t SET n = n + 1 WHERE id = 2 RETURNING n"),
        [[int(21)]]
    );
    assert_eq!(
        rows(&mut conn, "DELETE FROM t WHERE id = 2 RETURNING id, n"),
        [[int(2), int(21)]]
    );
    conn.execute("COMMIT").unwrap();
    assert_eq!(
        conn.query("SELECT id FROM t ORDER BY id").unwrap().rows,
        [[int(1)], [int(3)], [int(10)]]
    );
    assert_eq!(
        conn.query("SELECT COUNT(*) FROM log").unwrap().rows,
        [[int(5)]]
    );
    assert_sound(&conn, "the statements above");
}

/// `UPDATE ... FROM` writes its rows one at a time: when one of them breaks a
/// constraint, the ones before it are put back too.
#[test]
fn an_update_from_that_fails_part_way_changes_nothing() {
    for begin in [false, true] {
        let (_db, mut conn) = shop();
        if begin {
            conn.execute("BEGIN").unwrap();
        }
        let (file, rows) = (bytes(&conn), seen(&conn));
        let sql = "UPDATE t SET name = 'same' FROM changes c WHERE c.id = t.id";
        let err = conn.execute(sql).expect_err(sql);
        assert!(
            matches!(err, FerrousDBError::ConstraintViolation(_)),
            "{err:?}"
        );
        assert_eq!(conn.in_transaction(), begin);
        assert!(bytes(&conn) == file, "{sql} failed and changed the file");
        assert_eq!(seen(&conn), rows, "{sql} failed and changed the rows");
        assert_sound(&conn, sql);
    }
}

/// With no row to change, what `RETURNING` names is read all the same.
#[test]
fn a_returning_is_read_when_no_row_is_changed() {
    let (_db, mut conn) = shop();
    let file = bytes(&conn);
    for changing in [
        "UPDATE t SET n = 0 WHERE id = 99",
        "UPDATE t SET n = c.n FROM changes c WHERE c.id = t.id AND t.id = 99",
        "DELETE FROM t WHERE id = 99",
    ] {
        let sql = format!("{changing} RETURNING nope");
        let err = conn.execute(&sql).expect_err(&sql);
        assert!(
            matches!(err, FerrousDBError::ColumnNotFound(_)),
            "{sql}: {err:?}"
        );
        let sql = format!("{changing} RETURNING id, n * 2 AS twice");
        match conn.execute(&sql) {
            Ok(Output::Rows(set)) => {
                assert_eq!(set.columns, ["id", "twice"], "{sql}");
                assert!(set.rows.is_empty(), "{sql}");
            }
            other => panic!("{sql}: {other:?}"),
        }
    }
    assert!(!conn.in_transaction());
    assert!(bytes(&conn) == file);
}
