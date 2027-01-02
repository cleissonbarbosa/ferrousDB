//! Statements that are stopped while they run: by the time that they may take
//! (`ExecutionLimits::timeout_ms`) and by another thread (`InterruptHandle`).
//! That one changes nothing wherever it stops is tested in `stop.rs`, one
//! moment at a time.

mod common;

use std::{
    thread,
    time::{Duration, Instant},
};

use common::TempDir;
use ferrous_db::{
    block_on, AsyncDatabase, Connection, Database, ErrorCode, ExecutionLimits, FerrousDBError,
    RowEdits,
};

/// Long enough for what comes before the slow part of a statement, and much
/// shorter than any of them takes.
const LIMIT: u64 = 60;
/// How late a statement may stop on a machine with a lot to do.
const SOON: Duration = Duration::from_secs(10);

fn limited(timeout_ms: u64) -> ExecutionLimits {
    ExecutionLimits {
        timeout_ms: Some(timeout_ms),
        ..ExecutionLimits::default()
    }
}

fn fill(conn: &mut Connection) {
    for sql in [
        "CREATE TABLE n (i INTEGER)",
        "INSERT INTO n WITH RECURSIVE up (i) AS
            (SELECT 1 UNION ALL SELECT i + 1 FROM up WHERE i < 1000) SELECT i FROM up",
        "CREATE TABLE k (id INTEGER PRIMARY KEY, v INTEGER)",
        "INSERT INTO k SELECT i, i % 7 FROM n",
        "CREATE VIEW pairs AS SELECT a.i AS x, b.i AS y FROM n a CROSS JOIN n b",
    ] {
        conn.execute(sql)
            .unwrap_or_else(|err| panic!("{sql}: {err}"));
    }
}

fn count(conn: &Connection, table: &str) -> String {
    let sql = format!("SELECT COUNT(*) FROM {table}");
    format!("{:?}", conn.query(&sql).unwrap().rows)
}

fn is_late(result: Result<impl Sized, FerrousDBError>, sql: &str) {
    match result {
        Err(FerrousDBError::LimitExceeded(why)) if why.contains("timeout_ms") => {}
        Err(err) => panic!("{sql}: {err}"),
        Ok(_) => panic!("{sql}: it ended"),
    }
}

/// Each takes minutes, or more memory than there is, when it is not stopped.
const SLOW_QUERIES: &[&str] = &[
    "SELECT COUNT(*) FROM n a CROSS JOIN n b CROSS JOIN n c CROSS JOIN n d",
    "SELECT SUM(a.i * b.i) FROM n a JOIN n b ON a.i < b.i JOIN n c ON b.i <> c.i",
    "SELECT MAX(x + y + i) FROM pairs CROSS JOIN n",
    "SELECT a.x FROM pairs a WHERE EXISTS (SELECT 1 FROM pairs b WHERE b.x + b.y = a.x - 9999)",
    "WITH RECURSIVE up (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM up) SELECT COUNT(*) FROM up",
    "SELECT a.i FROM n a FULL JOIN n b ON a.i = b.i + 5000 FULL JOIN n c ON a.i = c.i + 5000",
    "SELECT COUNT(*) FROM (SELECT x, ROW_NUMBER() OVER (PARTITION BY y ORDER BY x) FROM pairs) p
        CROSS JOIN n",
    "SELECT x FROM pairs UNION SELECT a.i * b.i * c.i FROM n a CROSS JOIN n b CROSS JOIN n c",
];

#[test]
fn a_query_stops_when_its_time_runs_out() {
    let mut conn = Database::in_memory().connect();
    fill(&mut conn);
    conn.set_limits(limited(LIMIT));
    for sql in SLOW_QUERIES {
        let started = Instant::now();
        is_late(conn.query(sql), sql);
        assert!(started.elapsed() >= Duration::from_millis(LIMIT), "{sql}");
        assert!(started.elapsed() < SOON, "{sql}: {:?}", started.elapsed());
        is_late(conn.execute(sql), sql);
        // The next one has time of its own.
        assert_eq!(count(&conn, "n"), "[[Some(Integer(1000))]]");
    }
}

#[test]
fn a_change_that_is_stopped_is_undone_and_the_connection_goes_on() {
    let dir = TempDir::new();
    let db = Database::open(dir.db_file()).unwrap();
    let mut conn = db.connect();
    fill(&mut conn);
    conn.execute("CREATE TABLE told (i INTEGER)").unwrap();
    conn.execute(
        "CREATE TRIGGER slow AFTER UPDATE ON k BEGIN
            INSERT INTO told VALUES (NEW.id);
            UPDATE n SET i = i + 1;
         END",
    )
    .unwrap();
    for in_transaction in [false, true] {
        if in_transaction {
            conn.execute("BEGIN").unwrap();
            conn.execute("INSERT INTO k VALUES (5000, 1)").unwrap();
        }
        let rows = count(&conn, "k");
        conn.set_limits(limited(LIMIT));
        for sql in [
            "INSERT INTO n SELECT a.i FROM n a CROSS JOIN n b CROSS JOIN n c",
            "UPDATE k SET v = v + 1",
            "DELETE FROM k WHERE id IN (SELECT a.i FROM n a CROSS JOIN n b CROSS JOIN n c)",
            "CREATE TABLE copied AS SELECT a.i FROM n a CROSS JOIN n b CROSS JOIN n c",
        ] {
            is_late(conn.execute(sql), sql);
            assert_eq!(conn.in_transaction(), in_transaction, "{sql}");
        }
        let preview = conn.preview("UPDATE k SET v = v + 1");
        is_late(preview, "a preview");
        assert_eq!(conn.in_transaction(), in_transaction);

        conn.set_limits(ExecutionLimits::default());
        assert_eq!(count(&conn, "k"), rows);
        assert_eq!(count(&conn, "told"), "[[Some(Integer(0))]]");
        assert!(conn.query("SELECT * FROM copied").is_err());
        assert!(conn.check_integrity().unwrap().problems.is_empty());
    }
    // What the transaction changed before is not lost with what was stopped,
    // and keeping it takes as long as it takes.
    conn.set_limits(limited(0));
    conn.execute("COMMIT").unwrap();
    drop(conn);
    drop(db);
    let conn = Database::open(dir.db_file()).unwrap().connect();
    assert_eq!(count(&conn, "k"), "[[Some(Integer(1001))]]");
}

/// With no time at all whatever reads or changes rows is stopped, and what
/// ends a transaction is not.
#[test]
fn without_time_only_a_transaction_ends() {
    let mut conn = Database::in_memory().connect();
    fill(&mut conn);
    let insert = conn.prepare("INSERT INTO k VALUES (?, 0)").unwrap();
    conn.set_limits(limited(0));
    conn.execute("BEGIN").unwrap();
    for sql in ["SELECT * FROM k", "DELETE FROM k"] {
        is_late(conn.execute(sql), sql);
    }
    conn.execute("ROLLBACK").unwrap();
    is_late(conn.execute("VACUUM"), "VACUUM");
    is_late(conn.execute("ANALYZE"), "ANALYZE");
    let edits = RowEdits {
        deletes: vec![1],
        ..RowEdits::default()
    };
    let refused = conn.edit_rows(&[("k", &edits)]).unwrap_err();
    is_late(Err::<(), _>(refused.error), "edit_rows");
    is_late(insert.execute_on(&mut conn, [2000]), "a prepared INSERT");
    conn.set_limits(ExecutionLimits::default());
    assert_eq!(count(&conn, "k"), "[[Some(Integer(1000))]]");
}

#[test]
fn bound_and_cached_inserts_obey_the_limit_inside_a_transaction() {
    let mut conn = Database::in_memory().connect();
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")
        .unwrap();
    let insert = conn.prepare("INSERT INTO t VALUES (?)").unwrap();
    conn.execute("BEGIN").unwrap();
    insert.execute_on(&mut conn, [1]).unwrap();
    conn.set_limits(limited(0));
    is_late(insert.execute_on(&mut conn, [2]), "a bound row");
    // Once the text has been seen twice, subsequent rows use a cached statement.
    for id in 3..=7 {
        let sql = format!("INSERT INTO t VALUES ({id})");
        is_late(conn.execute(&sql), &sql);
    }
    conn.execute("COMMIT").unwrap();
    conn.set_limits(ExecutionLimits::default());
    assert_eq!(
        conn.query("SELECT id FROM t").unwrap().rows,
        [[Some(1.into())]]
    );
}

#[test]
fn a_scalar_that_outlasts_the_deadline_gives_no_result() {
    let conn = Database::in_memory().connect_with_limits(limited(1));
    let sql = "SELECT LENGTH(HEX(RANDOMBLOB(4000000)))";
    is_late(conn.query(sql), sql);
}

#[test]
fn another_thread_stops_what_is_running_and_nothing_else() {
    let mut conn = Database::in_memory().connect();
    fill(&mut conn);
    let handle = conn.interrupt_handle();
    for sql in SLOW_QUERIES {
        // What was asked with nothing running does not stop the next one.
        handle.interrupt();
        assert_eq!(count(&conn, "n"), "[[Some(Integer(1000))]]");
        let other = handle.clone();
        let stop = thread::spawn(move || {
            thread::sleep(Duration::from_millis(LIMIT));
            other.interrupt();
        });
        let started = Instant::now();
        let stopped = conn.execute(sql).unwrap_err();
        assert!(matches!(stopped, FerrousDBError::Interrupted), "{sql}");
        assert!(started.elapsed() < SOON, "{sql}: {:?}", started.elapsed());
        stop.join().unwrap();
        let told = conn.diagnose(&stopped, Some(sql));
        assert_eq!(told.code, ErrorCode::Interrupt.as_str());
        assert!(told.hint.is_some());
    }
}

/// Each connection has its own, and one that waits for another to end its
/// transaction stops waiting.
#[test]
fn a_wait_for_the_lock_stops_too() {
    let dir = TempDir::new();
    let db = Database::open(dir.db_file()).unwrap();
    let mut first = db.connect();
    fill(&mut first);
    first.execute("BEGIN").unwrap();
    first.execute("INSERT INTO k VALUES (5000, 1)").unwrap();

    let mut second = db.connect_with_limits(limited(LIMIT));
    let started = Instant::now();
    is_late(second.execute("DELETE FROM k"), "while it waits");
    assert!(started.elapsed() < Duration::from_secs(4), "{started:?}");

    second.set_limits(ExecutionLimits::default());
    let handle = second.interrupt_handle();
    first.interrupt_handle().interrupt();
    let stop = thread::spawn(move || {
        thread::sleep(Duration::from_millis(LIMIT));
        handle.interrupt();
    });
    let stopped = second.execute("DELETE FROM k");
    assert!(matches!(stopped, Err(FerrousDBError::Interrupted)));
    stop.join().unwrap();
    first.execute("COMMIT").unwrap();
    second.execute("DELETE FROM k WHERE id = 5000").unwrap();
    assert_eq!(count(&first, "k"), "[[Some(Integer(1000))]]");
}

#[test]
fn an_audited_write_stops_while_waiting_for_its_restore_point() {
    let dir = TempDir::new();
    let db = Database::open(dir.db_file()).unwrap();
    let mut first = db.connect();
    first
        .execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")
        .unwrap();
    first.execute("BEGIN").unwrap();
    first.execute("INSERT INTO t VALUES (1)").unwrap();
    let mut second = db.connect_with_limits(limited(LIMIT));
    second.enable_audit("cli", 50);
    let sql = "INSERT INTO t VALUES (2)";
    let started = Instant::now();
    is_late(second.execute(sql), sql);
    assert!(started.elapsed() < Duration::from_secs(4));
    first.execute("COMMIT").unwrap();
    assert_eq!(
        first.query("SELECT id FROM t").unwrap().rows,
        [[Some(1.into())]]
    );
    let history = second.audit_history(None).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].status, "error");
    assert!(history[0].restore_point.is_none());
    assert!(second.list_restore_points().unwrap().is_empty());
    second.set_limits(ExecutionLimits::default());
    second.execute(sql).unwrap();
}

#[test]
fn an_asynchronous_connection_is_stopped_too() {
    let db = Database::in_memory();
    fill(&mut db.connect());
    let db: AsyncDatabase = db.into_async();
    block_on(async {
        let conn = db.connect().unwrap();
        let handle = conn.interrupt_handle();
        let stop = thread::spawn(move || {
            thread::sleep(Duration::from_millis(LIMIT));
            handle.interrupt();
        });
        let stopped = conn.query(SLOW_QUERIES[0]).await;
        assert!(matches!(stopped, Err(FerrousDBError::Interrupted)));
        stop.join().unwrap();
        conn.set_limits(limited(LIMIT)).await.unwrap();
        is_late(conn.query(SLOW_QUERIES[0]).await, SLOW_QUERIES[0]);
        assert_eq!(
            conn.query("SELECT i FROM n").await.unwrap().rows.len(),
            1000
        );
    });
}
