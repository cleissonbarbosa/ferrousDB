//! Core reliability gate tests:
//! 1. Two processes on one `Database` file do not break each other when one
//!    writes and closes while the other keeps reading and writing.
//! 2. Text parameters in `advanced_sql.rs` (`UNION`, `WITH`, subqueries, window
//!    functions) are bound as literal values, never parsed as SQL.
//! 3. Window frames (`ROWS BETWEEN ...`, `RANGE BETWEEN ...`) are evaluated
//!    faithfully and unsupported frame clauses are refused explicitly.

mod common;

use std::{
    env,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use common::{child, child_job, listen, run, say, TempDir};
use ferrous_db::{DataType, Database, OpenOptions};

const DB_PATH_ENV: &str = "FERROUS_PHASE0_DB";

#[test]
fn child_process() {
    match child_job().as_deref() {
        None => (),
        Some("write and close") => {
            let path = PathBuf::from(env::var_os(DB_PATH_ENV).unwrap());
            let db = Database::open(&path).unwrap();
            let mut conn = db.connect();
            conn.execute("INSERT INTO items VALUES (2, 'from_proc2')")
                .unwrap();
            conn.execute("INSERT INTO items VALUES (3, 'also_proc2')")
                .unwrap();
            // Drop closes DatabaseInner and attempts checkpoint(Truncate).
            drop(conn);
            drop(db);
            say("done");
        }
        Some("hold reader and verify") => {
            let path = PathBuf::from(env::var_os(DB_PATH_ENV).unwrap());
            let db = Database::open(&path).unwrap();
            let mut conn = db.connect();

            let before = conn
                .query("SELECT COUNT(*) FROM items")
                .unwrap()
                .rows
                .pop()
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(before, Some(DataType::Integer(1)));
            say("ready");

            // Wait until parent signals that Process 2 has written and closed.
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();

            // Must see Process 2's writes without any I/O error and be able to write.
            let after = conn
                .query("SELECT COUNT(*) FROM items")
                .unwrap()
                .rows
                .pop()
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(after, Some(DataType::Integer(3)));

            conn.execute("INSERT INTO items VALUES (4, 'from_proc1_after')")
                .unwrap();
            let final_count = conn
                .query("SELECT COUNT(*) FROM items")
                .unwrap()
                .rows
                .pop()
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(final_count, Some(DataType::Integer(4)));
            say("done");
        }
        Some("hold readonly before wal") => {
            let path = PathBuf::from(env::var_os(DB_PATH_ENV).unwrap());
            let db = Database::open_with(
                &path,
                OpenOptions {
                    read_only: true,
                    ..OpenOptions::default()
                },
            )
            .unwrap();
            let conn = db.connect();
            let before = conn
                .query("SELECT COUNT(*) FROM items")
                .unwrap()
                .rows
                .pop()
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(before, Some(DataType::Integer(1)));
            say("ready");

            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();

            let after = conn
                .query("SELECT COUNT(*) FROM items")
                .unwrap()
                .rows
                .pop()
                .unwrap()
                .pop()
                .unwrap();
            assert_eq!(after, Some(DataType::Integer(3)));
            say("done");
        }
        Some(other) => panic!("unknown child job: {other:?}"),
    }
}

fn spawn_job(job: &str, db_path: &Path) -> Command {
    let mut cmd = child("child_process", job, None);
    cmd.env(DB_PATH_ENV, db_path);
    cmd
}

#[test]
fn two_processes_on_one_database_do_not_break_each_other() {
    let dir = TempDir::new();
    let db_path = dir.path().join("shared.ferrous");

    {
        let db = Database::open(&db_path).unwrap();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
            .unwrap();
        conn.execute("INSERT INTO items VALUES (1, 'initial')")
            .unwrap();
    }

    // Start Process 1 and wait for it to open and read initial state.
    let mut proc1 = spawn_job("hold reader and verify", &db_path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let proc1_lines = listen(&mut proc1);
    let mut ready = false;
    while let Ok(line) = proc1_lines.recv_timeout(Duration::from_secs(10)) {
        if line == "@ready" {
            ready = true;
            break;
        }
    }
    assert!(ready, "proc1 never signaled ready");

    // Process 2 opens the same file, writes two rows, and closes cleanly.
    let proc2_out = run(spawn_job("write and close", &db_path));
    assert!(
        proc2_out.finished(),
        "proc2 failed: {}",
        proc2_out.describe()
    );

    // Tell Process 1 to resume reading and writing.
    writeln!(proc1.stdin.as_mut().unwrap(), "go").unwrap();
    proc1.stdin.take();

    let mut said_done = false;
    let mut noise = String::new();
    while let Ok(line) = proc1_lines.recv_timeout(Duration::from_secs(10)) {
        if line == "@done" {
            said_done = true;
        } else {
            noise.push_str(&line);
            noise.push('\n');
        }
    }
    let status = proc1.wait().unwrap();
    assert!(
        status.success() && said_done,
        "proc1 failed after proc2 closed: status={status} done={said_done} stderr={noise}"
    );

    // Reopen fresh and confirm all 4 rows persisted durably.
    let db = Database::open(&db_path).unwrap();
    let conn = db.connect();
    let rs = conn
        .query("SELECT id, name FROM items ORDER BY id")
        .unwrap();
    assert_eq!(rs.rows.len(), 4);
    assert_eq!(rs.rows[0][1], Some(DataType::Text("initial".into())));
    assert_eq!(rs.rows[1][1], Some(DataType::Text("from_proc2".into())));
    assert_eq!(rs.rows[2][1], Some(DataType::Text("also_proc2".into())));
    assert_eq!(
        rs.rows[3][1],
        Some(DataType::Text("from_proc1_after".into()))
    );
}

#[test]
fn readonly_process_sees_writes_after_wal_is_created_by_second_process() {
    let dir = TempDir::new();
    let db_path = dir.path().join("ro.ferrous");

    {
        let db = Database::open(&db_path).unwrap();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
            .unwrap();
        conn.execute("INSERT INTO items VALUES (1, 'initial')")
            .unwrap();
    }
    // Remove WAL so the read-only process opens with no existing WAL file.
    let wal_path = db_path.with_extension("ferrous.wal");
    let _ = std::fs::remove_file(&wal_path);

    let mut ro_proc = spawn_job("hold readonly before wal", &db_path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let ro_lines = listen(&mut ro_proc);
    let mut ready = false;
    while let Ok(line) = ro_lines.recv_timeout(Duration::from_secs(10)) {
        if line == "@ready" {
            ready = true;
            break;
        }
    }
    assert!(ready, "ro_proc never signaled ready");

    let proc2_out = run(spawn_job("write and close", &db_path));
    assert!(
        proc2_out.finished(),
        "proc2 failed: {}",
        proc2_out.describe()
    );

    writeln!(ro_proc.stdin.as_mut().unwrap(), "go").unwrap();
    ro_proc.stdin.take();
    let mut said_done = false;
    let mut noise = String::new();
    while let Ok(line) = ro_lines.recv_timeout(Duration::from_secs(10)) {
        if line == "@done" {
            said_done = true;
        } else {
            noise.push_str(&line);
            noise.push('\n');
        }
    }
    let status = ro_proc.wait().unwrap();
    assert!(
        status.success() && said_done,
        "read-only process failed to see writes: status={status} done={said_done} stderr={noise}"
    );
}

#[test]
fn advanced_sql_text_parameters_are_values_not_sql() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute(
        "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL, dept TEXT NOT NULL)",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO people VALUES \
         (1, 'Alice', 'eng'), \
         (2, 'O''Brien', 'eng'), \
         (3, ''' OR 1=1 --', 'sec'), \
         (4, 'Bob', 'ops')",
    )
    .unwrap();

    // 1. CTE (WITH) with plain text parameter
    let rs = conn
        .query_with(
            "WITH cte AS (SELECT id, name FROM people WHERE name = ?) SELECT id, name FROM cte",
            ["Alice"],
        )
        .unwrap();
    assert_eq!(rs.rows.len(), 1);
    assert_eq!(rs.rows[0][0], Some(DataType::Integer(1)));
    assert_eq!(rs.rows[0][1], Some(DataType::Text("Alice".into())));

    // 2. UNION with single quote inside text parameter
    let rs = conn
        .query_with(
            "SELECT id, name FROM people WHERE name = ? UNION SELECT id, name FROM people WHERE name = ? ORDER BY id",
            ["O'Brien", "Bob"],
        )
        .unwrap();
    assert_eq!(rs.rows.len(), 2);
    assert_eq!(rs.rows[0][1], Some(DataType::Text("O'Brien".into())));
    assert_eq!(rs.rows[1][1], Some(DataType::Text("Bob".into())));

    // 3. Subquery with SQL-injection-like text parameter must match ONLY the literal row, not all rows
    let rs = conn
        .query_with(
            "SELECT id, name FROM (SELECT id, name FROM people) sub WHERE name = ?",
            ["' OR 1=1 --"],
        )
        .unwrap();
    assert_eq!(rs.rows.len(), 1);
    assert_eq!(rs.rows[0][0], Some(DataType::Integer(3)));

    // 4. Non-matching injection payload returns 0 rows (never injects OR 1=1)
    let rs = conn
        .query_with(
            "WITH p AS (SELECT id, name FROM people) SELECT id FROM p WHERE name = ?",
            ["nobody' OR 1=1 --"],
        )
        .unwrap();
    assert_eq!(rs.rows.len(), 0);

    // 5. Window function with bound text parameter
    let rs = conn
        .query_with(
            "SELECT id, name, ROW_NUMBER() OVER (PARTITION BY dept ORDER BY id) AS rn FROM people WHERE dept = ? ORDER BY id",
            ["eng"],
        )
        .unwrap();
    assert_eq!(rs.rows.len(), 2);
    assert_eq!(rs.rows[0][1], Some(DataType::Text("Alice".into())));
    assert_eq!(rs.rows[1][1], Some(DataType::Text("O'Brien".into())));

    // 6. Prepared Statement on advanced SQL with text parameters
    let stmt = conn
        .prepare(
            "WITH cte AS (SELECT id, name FROM people) SELECT id, name FROM cte WHERE name = ?",
        )
        .unwrap();
    let rs1 = stmt.query_on(&conn, ["O'Brien"]).unwrap();
    assert_eq!(rs1.rows.len(), 1);
    assert_eq!(rs1.rows[0][0], Some(DataType::Integer(2)));

    let rs2 = stmt.query_on(&conn, ["' OR 1=1 --"]).unwrap();
    assert_eq!(rs2.rows.len(), 1);
    assert_eq!(rs2.rows[0][0], Some(DataType::Integer(3)));
}

#[test]
fn window_frames_rows_and_range_are_evaluated_and_unsupported_refused() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute(
        "CREATE TABLE sales (id INTEGER PRIMARY KEY, grp INTEGER NOT NULL, val INTEGER NOT NULL)",
    )
    .unwrap();
    conn.execute("INSERT INTO sales VALUES (1, 1, 10), (2, 1, 20), (3, 2, 30), (4, 2, 40)")
        .unwrap();

    // Moving window: ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING
    let rs = conn
        .query(
            "SELECT id, \
             SUM(val) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS win_sum, \
             FIRST_VALUE(val) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS fv, \
             LAST_VALUE(val) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS lv \
             FROM sales ORDER BY id",
        )
        .unwrap();
    assert_eq!(
        rs.rows,
        vec![
            vec![
                Some(DataType::Integer(1)),
                Some(DataType::Integer(30)),
                Some(DataType::Integer(10)),
                Some(DataType::Integer(20)),
            ],
            vec![
                Some(DataType::Integer(2)),
                Some(DataType::Integer(60)),
                Some(DataType::Integer(10)),
                Some(DataType::Integer(30)),
            ],
            vec![
                Some(DataType::Integer(3)),
                Some(DataType::Integer(90)),
                Some(DataType::Integer(20)),
                Some(DataType::Integer(40)),
            ],
            vec![
                Some(DataType::Integer(4)),
                Some(DataType::Integer(70)),
                Some(DataType::Integer(30)),
                Some(DataType::Integer(40)),
            ],
        ]
    );

    // ROWS vs RANGE with peer ties on grp (rows 1 & 2 share grp=1; rows 3 & 4 share grp=2)
    let rs = conn
        .query(
            "SELECT id, \
             SUM(val) OVER (ORDER BY grp ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS rows_sum, \
             SUM(val) OVER (ORDER BY grp RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS range_sum \
             FROM sales ORDER BY id",
        )
        .unwrap();
    assert_eq!(rs.rows[0][1], Some(DataType::Integer(10))); // ROWS: only row 1
    assert_eq!(rs.rows[0][2], Some(DataType::Integer(30))); // RANGE: includes peer row 2
    assert_eq!(rs.rows[1][1], Some(DataType::Integer(30)));
    assert_eq!(rs.rows[1][2], Some(DataType::Integer(30)));

    // Forward-only frame that is empty on the last row
    let rs = conn
        .query(
            "SELECT id, \
             SUM(val) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING) AS fwd_sum, \
             COUNT(val) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING) AS fwd_cnt \
             FROM sales ORDER BY id",
        )
        .unwrap();
    assert_eq!(rs.rows[0][1], Some(DataType::Integer(50)));
    assert_eq!(rs.rows[3][1], None);
    assert_eq!(rs.rows[3][2], Some(DataType::Integer(0)));

    // Unsupported window frame units/offsets are refused explicitly (never silently ignored)
    assert!(conn
        .query("SELECT SUM(val) OVER (ORDER BY id GROUPS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM sales")
        .is_err());
    assert!(conn
        .query("SELECT SUM(val) OVER (ORDER BY id RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM sales")
        .is_err());
    assert!(conn
        .query("SELECT SUM(val) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED FOLLOWING AND CURRENT ROW) FROM sales")
        .is_err());
}
