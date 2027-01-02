//! A text that is given again is not read again, and neither is one that differs
//! from it only in the values written in it. Nothing else tells them apart: it
//! gives the same rows, changes the same and fails with the same error as the
//! first time.

mod common;

use ferrous_db::{params, Connection, Database, ExecutionLimits, FerrousDBError, Output};

fn with_table() -> Connection {
    let mut conn = Database::in_memory().connect();
    for sql in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT NOT NULL, n INTEGER CHECK (n < 100))",
        "INSERT INTO t VALUES (1, 'one', 10), (2, 'two', 20), (3, 'three', NULL)",
    ] {
        conn.execute(sql).unwrap();
    }
    conn
}

fn told(result: Result<Output, FerrousDBError>) -> String {
    match result {
        Ok(Output::Rows(rows)) => format!("{:?} {:?}", rows.columns, rows.rows),
        Ok(other) => other.to_string(),
        Err(err) => format!("error: {err}"),
    }
}

/// What a connection that was given nothing before says of each.
fn first_time(sql: &str) -> String {
    told(with_table().execute(sql))
}

#[test]
fn a_select_with_other_values_gives_what_it_does_the_first_time() {
    let mut conn = with_table();
    for _ in 0..3 {
        for sql in [
            "SELECT name FROM t WHERE id = 1",
            "SELECT name FROM t WHERE id = 2",
            "SELECT name FROM t WHERE id = '2'",
            "SELECT name FROM t WHERE id = 2.0",
            "SELECT name FROM t WHERE id = 2.5",
            "SELECT name FROM t WHERE id = 2;",
            "SELECT id + 1, 7 FROM t WHERE name = 'one'",
            "SELECT id + 2, 7 FROM t WHERE name = 'two'",
            "SELECT id + 2, 7 FROM t WHERE name = '?'",
            "SELECT id FROM t WHERE id BETWEEN 1 AND 2 ORDER BY id LIMIT 1",
            "SELECT id FROM t WHERE id BETWEEN 2 AND 3 ORDER BY id LIMIT 1",
            "SELECT id FROM t WHERE id BETWEEN 2 AND 3 ORDER BY id LIMIT 2",
            "SELECT COUNT(*) FROM t WHERE n > 10 GROUP BY name HAVING COUNT(*) > 0",
            "SELECT COUNT(*) FROM t WHERE n > 20 GROUP BY name HAVING COUNT(*) > 0",
            "SELECT \"name\" FROM t WHERE \"n\" = 10",
        ] {
            assert_eq!(told(conn.execute(sql)), first_time(sql), "{sql}");
            let rows = conn.query(sql).map(Output::Rows);
            assert_eq!(told(rows), first_time(sql), "{sql}");
        }
    }
}

#[test]
fn what_fails_says_the_same_each_time() {
    let mut conn = with_table();
    for n in 0..4 {
        for sql in [
            format!("SELECT nothing FROM t WHERE id = {n}"),
            format!("SELECT id FROM nowhere WHERE id = {n}"),
            format!("SELECT id FROM t WHERE nothing = {n}"),
            format!("SELECT id FROM t WHERE id + 9223372036854775807 > {n}"),
            format!("SELECT id FROM t WHERE MAX(id) = {n}"),
            format!("SELECT id FROM t WHERE id = {n} {n}"),
            format!("INSERT INTO t VALUES (1, 'again', {n})"),
            format!("INSERT INTO t VALUES (7{n}, NULL, {n})"),
            format!("INSERT INTO t VALUES (7{n}, 'much', 10{n})"),
            format!("INSERT INTO t VALUES (7{n}, 'few')"),
            format!("INSERT INTO t VALUES (7{n}, 'many', 1, 2)"),
            format!("INSERT INTO t VALUES (7{n}, 'word', 'n{n}')"),
            format!("INSERT INTO t (id, nothing) VALUES (7{n}, 1)"),
            format!("INSERT INTO t (id, id) VALUES (7{n}, 1)"),
            format!("INSERT INTO nowhere VALUES ({n})"),
        ] {
            let first = first_time(&sql);
            assert!(first.starts_with("error"), "{sql}: {first}");
            assert_eq!(told(conn.execute(&sql)), first, "{sql}");
        }
    }
    assert_eq!(conn.query("SELECT id FROM t").unwrap().rows.len(), 3);
}

#[test]
fn rows_that_are_inserted_one_by_one_are_all_there() {
    for in_transaction in [false, true] {
        let mut conn = with_table();
        conn.execute("CREATE TABLE seen (id INTEGER, name TEXT)")
            .unwrap();
        conn.execute(
            "CREATE TRIGGER sees AFTER INSERT ON t BEGIN \
             INSERT INTO seen VALUES (NEW.id, NEW.name); END",
        )
        .unwrap();
        if in_transaction {
            conn.execute("BEGIN").unwrap();
        }
        for id in 10..20 {
            let sql = format!("INSERT INTO t VALUES ({id}, 'row {id}', -{id})");
            assert_eq!(told(conn.execute(&sql)), first_time(&sql));
            let sql = "INSERT INTO t (id, name) VALUES (?, ?)";
            conn.execute_with(sql, params![id + 100, "given"]).unwrap();
            let sql = "INSERT INTO t (name, id) VALUES (UPPER(?), ? + 200)";
            conn.execute_with(sql, params!["computed", id]).unwrap();
        }
        if in_transaction {
            conn.execute("COMMIT").unwrap();
        }
        let sum = "SELECT COUNT(*), SUM(t.n), SUM(t.id), MIN(t.name), COUNT(seen.id) \
                   FROM t LEFT JOIN seen ON seen.id = t.id AND seen.name = t.name WHERE t.id > 3";
        let sum = conn.query(sum).unwrap();
        let found = sum.rows[0].iter().flatten().map(ToString::to_string);
        let found: Vec<String> = found.collect();
        assert_eq!(found, ["30", "-145", "3435", "\"COMPUTED\"", "30"]);
    }
}

#[test]
fn a_table_that_changes_between_two_inserts_is_read_as_it_is() {
    let mut conn = with_table();
    let insert = |conn: &mut Connection, id: i64| {
        told(conn.execute(&format!("INSERT INTO t VALUES ({id}, 'x', 1)")))
    };
    for id in 10..14 {
        assert!(!insert(&mut conn, id).starts_with("error"));
    }
    conn.execute("ALTER TABLE t ADD COLUMN more TEXT").unwrap();
    assert!(insert(&mut conn, 14).starts_with("error"));
    conn.execute("ALTER TABLE t DROP COLUMN more").unwrap();
    assert!(!insert(&mut conn, 15).starts_with("error"));
    conn.execute("DROP TABLE t").unwrap();
    assert!(insert(&mut conn, 16).starts_with("error"));
    conn.execute("CREATE TABLE t (c INTEGER, b TEXT, a INTEGER)")
        .unwrap();
    assert!(!insert(&mut conn, 17).starts_with("error"));
    let rows = conn.query("SELECT a, b, c FROM t").unwrap().rows;
    assert_eq!(rows, [[Some(1.into()), Some("x".into()), Some(17.into())]]);
}

#[test]
fn what_a_connection_may_do_holds_for_a_text_given_again() {
    let mut conn = with_table();
    let insert = |id: i64| format!("INSERT INTO t VALUES ({id}, 'x', 1)");
    for id in 10..14 {
        conn.execute(&insert(id)).unwrap();
        // It is not a query, however often it was run.
        assert!(conn.query(&insert(id + 50)).is_err());
        let sql = "INSERT INTO t VALUES (?, 'x', 1)";
        assert!(conn.query_with(sql, params![id + 50]).is_err());
    }
    conn.set_limits(ExecutionLimits {
        allow_write: false,
        ..ExecutionLimits::default()
    });
    let refused = conn.execute(&insert(20)).unwrap_err().to_string();
    let other = "INSERT INTO t (id, name) VALUES (21, 'y')";
    assert_eq!(conn.execute(other).unwrap_err().to_string(), refused);
    conn.set_limits(ExecutionLimits::default());
    assert_eq!(conn.query("SELECT id FROM t").unwrap().rows.len(), 7);
}

#[test]
fn a_parameter_without_a_value_is_told_however_often_the_text_was_given() {
    let mut conn = with_table();
    let sql = "SELECT name FROM t WHERE id = ?";
    let insert = "INSERT INTO t VALUES (?, ?, ?)";
    let first = [
        told(with_table().execute(sql)),
        told(with_table().execute_with(sql, params![1, 2])),
        told(with_table().execute_with(insert, params![1, 2])),
    ];
    for id in 1..5 {
        // This is the same text once its value is taken out of it.
        let written = format!("SELECT name FROM t WHERE id = {}", id % 3 + 1);
        conn.query(&written).unwrap();
        conn.query_with(sql, params![id]).unwrap();
        conn.execute_with(insert, params![id + 10, "x", 1]).unwrap();
        assert_eq!(told(conn.execute(sql)), first[0]);
        assert_eq!(told(conn.execute_with(sql, params![1, 2])), first[1]);
        assert_eq!(told(conn.execute_with(insert, params![1, 2])), first[2]);
    }
}

#[test]
fn the_audit_log_has_each_insert_as_it_was_given() {
    let mut conn = with_table();
    let insert = |id: i64| format!("INSERT INTO t VALUES ({id}, 'x', 1)");
    for id in 10..14 {
        conn.execute(&insert(id)).unwrap();
    }
    conn.enable_audit("test", 0);
    for id in 20..24 {
        conn.execute(&insert(id)).unwrap();
    }
    let log = conn.audit_history(None).unwrap();
    let texts: Vec<&str> = log.iter().map(|entry| entry.sql.as_str()).collect();
    let expected: Vec<String> = (20..24).map(insert).collect();
    assert_eq!(texts, expected);
}
