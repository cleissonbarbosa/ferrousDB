//! Multi-reader / single-writer concurrency tests for the WAL-backed
//! [`Database`] and [`Connection`] API.

mod common;

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
};

use ferrous_db::{params, CheckpointMode, DataType, Database};

#[cfg(unix)]
#[test]
fn a_new_read_sees_another_process_commit_while_an_old_snapshot_is_open() {
    const CHILD_PATH: &str = "FERROUS_TEST_WAL_WRITER_PATH";
    if let Some(path) = std::env::var_os(CHILD_PATH) {
        Database::open(path)
            .unwrap()
            .connect()
            .execute("UPDATE sessions SET revoked = TRUE WHERE id = 1")
            .unwrap();
        return;
    }

    let dir = common::TempDir::new();
    let db = Database::open(dir.db_file()).unwrap();
    let mut old = db.connect();
    old.execute("CREATE TABLE sessions (id INT PRIMARY KEY, revoked BOOLEAN)")
        .unwrap();
    old.execute("INSERT INTO sessions VALUES (1, FALSE)")
        .unwrap();
    old.begin_concurrent().unwrap();
    let query = "SELECT revoked FROM sessions WHERE id = 1";
    assert_eq!(
        old.query(query).unwrap().rows,
        [[Some(DataType::Boolean(false))]]
    );

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_new_read_sees_another_process_commit_while_an_old_snapshot_is_open",
        ])
        .env(CHILD_PATH, dir.db_file())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(
        db.connect().query(query).unwrap().rows,
        [[Some(DataType::Boolean(true))]]
    );
    assert_eq!(
        old.query(query).unwrap().rows,
        [[Some(DataType::Boolean(false))]]
    );
    old.rollback().unwrap();
}

#[test]
fn concurrent_readers_see_consistent_snapshots_during_writes_and_checkpoints() {
    let dir = common::TempDir::new();
    let path = dir.db_file();
    let db = Database::open(&path).unwrap();

    {
        let mut init = db.connect();
        init.execute("CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER NOT NULL)")
            .unwrap();
        init.execute("INSERT INTO accounts VALUES (1, 5000), (2, 5000)")
            .unwrap();
    }

    let done = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let db_r = db.clone();
        let done_r = Arc::clone(&done);
        readers.push(thread::spawn(move || {
            let conn = db_r.connect();
            let mut reads = 0usize;
            while !done_r.load(Ordering::Relaxed) || reads < 20 {
                let rs = conn
                    .query("SELECT SUM(balance) FROM accounts")
                    .expect("concurrent reader must never fail");
                assert_eq!(
                    rs.rows,
                    vec![vec![Some(DataType::Integer(10_000))]],
                    "reader observed non-atomic intermediate transfer state!"
                );
                reads += 1;
            }
            reads
        }));
    }

    // Writer executes 150 atomic transfers + interleaved checkpoints.
    {
        let mut writer = db.connect();
        for step in 0..150i64 {
            let delta = if step % 2 == 0 { 10 } else { -10 };
            writer
                .transaction(|tx| {
                    tx.execute_with(
                        "UPDATE accounts SET balance = balance - ? WHERE id = 1",
                        params![delta],
                    )?;
                    tx.execute_with(
                        "UPDATE accounts SET balance = balance + ? WHERE id = 2",
                        params![delta],
                    )?;
                    Ok(())
                })
                .unwrap();
            if step % 30 == 29 {
                let _ = db.checkpoint(CheckpointMode::Passive);
            }
        }
    }

    done.store(true, Ordering::Relaxed);
    for handle in readers {
        assert!(handle.join().unwrap() >= 20);
    }

    let conn = db.connect();
    conn.check_physical_integrity().unwrap();
    assert!(conn.check_integrity().unwrap().problems.is_empty());
}

#[test]
fn concurrent_writers_serialize_cleanly_without_lost_updates() {
    let dir = common::TempDir::new();
    let db = Database::open(dir.db_file()).unwrap();

    {
        let mut init = db.connect();
        init.execute("CREATE TABLE counter (id INTEGER PRIMARY KEY, n INTEGER NOT NULL)")
            .unwrap();
        init.execute("INSERT INTO counter VALUES (1, 0)").unwrap();
    }

    let mut handles = Vec::new();
    for _ in 0..4 {
        let db_w = db.clone();
        handles.push(thread::spawn(move || {
            let mut conn = db_w.connect();
            for _ in 0..40 {
                conn.execute("UPDATE counter SET n = n + 1 WHERE id = 1")
                    .unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let conn = db.connect();
    let rs = conn.query("SELECT n FROM counter WHERE id = 1").unwrap();
    assert_eq!(rs.rows, vec![vec![Some(DataType::Integer(160))]]);
    conn.check_physical_integrity().unwrap();
}

#[test]
fn cloned_database_handles_share_pager_safely() {
    let dir = common::TempDir::new();
    let path = dir.db_file();
    let db1 = Database::open(&path).unwrap();
    let db2 = db1.clone();

    let mut c1 = db1.connect();
    let mut c2 = db2.connect();
    c1.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, text TEXT)")
        .unwrap();
    c1.execute("INSERT INTO notes VALUES (1, 'from-1')")
        .unwrap();
    c2.execute("INSERT INTO notes VALUES (2, 'from-2')")
        .unwrap();

    drop(c1);
    drop(c2);
    drop(db1);
    drop(db2);

    let reopened = Database::open(&path).unwrap();
    let conn = reopened.connect();
    let rs = conn
        .query("SELECT id, text FROM notes ORDER BY id")
        .unwrap();
    assert_eq!(
        rs.rows,
        vec![
            vec![
                Some(DataType::Integer(1)),
                Some(DataType::Text("from-1".into()))
            ],
            vec![
                Some(DataType::Integer(2)),
                Some(DataType::Text("from-2".into()))
            ],
        ]
    );
}
