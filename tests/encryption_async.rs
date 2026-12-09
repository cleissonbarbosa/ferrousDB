//! Integration tests for P2.2:
//! - Transparent XChaCha20-Poly1305 Encryption-at-Rest (`Database::open_encrypted`)
//! - Runtime-agnostic Asynchronous I/O (`AsyncDatabase` + `block_on`).

mod common;

use std::{fs, path::Path};

use ferrous_db::{
    block_on, AsyncDatabase, CheckpointMode, DataType, Database, FerrousDBError, MergeStrategy,
    OpenOptions,
};

/// Every file under `dir`, at any depth.
fn files_under(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else {
            out.push(path);
        }
    }
    out
}

/// No file beside an encrypted database has `secret` in it.
fn assert_no_plaintext(dir: &Path, secret: &[u8]) {
    for file in files_under(dir) {
        let raw = fs::read(&file).unwrap();
        assert!(
            !raw.windows(secret.len()).any(|w| w == secret),
            "{} has the secret in plaintext",
            file.display()
        );
    }
}

fn ids(conn: &ferrous_db::Connection) -> Vec<i64> {
    conn.query("SELECT id FROM t ORDER BY id")
        .unwrap()
        .rows
        .iter()
        .map(|row| match &row[0] {
            Some(DataType::Integer(id)) => *id,
            other => panic!("not an id: {other:?}"),
        })
        .collect()
}

#[test]
fn a_branch_connection_leaves_main_open_and_keeps_its_merge_base() {
    for key in [None, Some([0x42; 32])] {
        let dir = common::TempDir::new();
        let path = dir.db_file();
        let db = Database::open_with(
            &path,
            OpenOptions {
                encryption_key: key,
                ..OpenOptions::default()
            },
        )
        .unwrap();
        let mut main = db.connect();
        main.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, note TEXT)")
            .unwrap();
        main.execute("INSERT INTO t VALUES (1, 'original'), (3, 'live')")
            .unwrap();
        main.branch_create("scenario").unwrap();

        let mut branch = main.branch_connection("scenario").unwrap();
        branch
            .execute("UPDATE t SET note = 'BRANCH_SECRET_NOTE' WHERE id = 1")
            .unwrap();
        branch
            .execute("INSERT INTO t VALUES (2, 'alternative')")
            .unwrap();
        assert_eq!(ids(&main), [1, 3]);
        assert_eq!(ids(&branch), [1, 2, 3]);
        assert_eq!(
            main.branch_diff("main", "scenario")
                .unwrap()
                .row_changes
                .len(),
            2
        );
        assert!(matches!(
            main.branch_delete("scenario"),
            Err(FerrousDBError::DatabaseLocked { .. })
        ));
        assert!(matches!(
            main.branch_switch("scenario"),
            Err(FerrousDBError::DatabaseLocked { .. })
        ));
        branch.checkpoint(CheckpointMode::Truncate).unwrap();
        drop(branch);

        let db_ro = Database::open_with(
            &path,
            OpenOptions {
                encryption_key: key,
                read_only: true,
                ..OpenOptions::default()
            },
        )
        .unwrap();
        let mut branch = db_ro.connect().branch_connection("scenario").unwrap();
        assert_eq!(ids(&branch), [1, 2, 3]);
        assert!(matches!(
            branch.execute("DELETE FROM t WHERE id = 2"),
            Err(FerrousDBError::ReadOnly)
        ));
        drop(branch);
        drop(db_ro);

        main.execute("UPDATE t SET note = 'changed on main' WHERE id = 3")
            .unwrap();
        assert!(
            main.branch_merge("scenario", MergeStrategy::Fail, false)
                .unwrap()
                .applied
        );
        assert_eq!(ids(&main), [1, 2, 3]);
        assert_eq!(
            main.query("SELECT note FROM t WHERE id = 1").unwrap().rows,
            [[Some(DataType::Text("BRANCH_SECRET_NOTE".into()))]]
        );
        main.branch_switch("scenario").unwrap();
        assert_eq!(ids(&main), [1, 2, 3]);
        main.branch_switch("main").unwrap();
        main.branch_delete("scenario").unwrap();
        if key.is_some() {
            assert_no_plaintext(dir.path(), b"BRANCH_SECRET_NOTE");
        }
    }
}

#[test]
fn restore_points_and_branches_work_on_an_encrypted_database() {
    let dir = common::TempDir::new();
    let path = dir.db_file();
    let key = [0x42u8; 32];
    let db = Database::open_encrypted(&path, key).unwrap();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, note TEXT)")
        .unwrap();
    conn.execute("INSERT INTO t VALUES (1, 'TOP_SECRET_NOTE')")
        .unwrap();

    // Restore points.
    conn.create_restore_point("rp1").unwrap();
    conn.execute("INSERT INTO t VALUES (2, 'two')").unwrap();
    conn.restore_to("rp1").unwrap();
    assert_eq!(ids(&conn), vec![1]);

    // Branches: create, change, diff, switch both ways, merge.
    conn.branch_create("exp").unwrap();
    conn.branch_switch("exp").unwrap();
    conn.execute("INSERT INTO t VALUES (3, 'three')").unwrap();
    assert_eq!(ids(&conn), vec![1, 3]);
    let diff = conn.branch_diff("main", "exp").unwrap();
    assert_eq!(diff.row_changes.len(), 1, "{diff:?}");
    conn.branch_switch("main").unwrap();
    assert_eq!(ids(&conn), vec![1]);
    let diff = conn.branch_diff("main", "exp").unwrap();
    assert_eq!(diff.row_changes.len(), 1, "{diff:?}");
    let merged = conn
        .branch_merge("exp", MergeStrategy::Fail, false)
        .unwrap();
    assert!(merged.applied, "{merged:?}");
    assert_eq!(ids(&conn), vec![1, 3]);
    conn.branch_switch("exp").unwrap();
    assert_eq!(ids(&conn), vec![1, 3]);
    conn.branch_switch("main").unwrap();
    conn.branch_delete("exp").unwrap();

    drop(conn);
    drop(db);
    assert_no_plaintext(dir.path(), b"TOP_SECRET_NOTE");

    // The database still opens with its key, and only with it.
    assert!(Database::open(&path).is_err());
    let db = Database::open_encrypted(&path, key).unwrap();
    assert_eq!(ids(&db.connect()), vec![1, 3]);
}

/// The audit log of an encrypted database is encrypted with it, and one
/// written in plaintext before it was is read, then encrypted.
#[test]
fn the_audit_log_of_an_encrypted_database_is_encrypted() {
    let dir = common::TempDir::new();
    let path = dir.db_file();
    let key = [0x07u8; 32];
    let mut log = path.as_os_str().to_os_string();
    log.push(".audit.jsonl");
    {
        let db = Database::open_encrypted(&path, key).unwrap();
        db.connect()
            .execute("CREATE TABLE t (id INTEGER PRIMARY KEY, note TEXT)")
            .unwrap();
    }
    fs::write(
        &log,
        "{\"id\":1,\"timestamp_ms\":1,\"actor\":\"old\",\"sql\":\"INSERT INTO t VALUES \
         (7, 'LEGACY_SECRET')\",\"rows_affected\":1,\"status\":\"ok\"}\n",
    )
    .unwrap();

    let db = Database::open_encrypted(&path, key).unwrap();
    let mut conn = db.connect();
    conn.enable_audit("agent", 5);
    assert_eq!(conn.audit_history(None).unwrap().len(), 1);
    conn.execute("INSERT INTO t VALUES (1, 'AUDITED_SECRET')")
        .unwrap();
    for sql in [
        "BEGIN",
        "INSERT INTO t VALUES (2, 'IN_A_TRANSACTION')",
        "COMMIT",
    ] {
        conn.execute(sql).unwrap();
    }
    let history = conn.audit_history(None).unwrap();
    let ids_of: Vec<u64> = history.iter().map(|e| e.id).collect();
    assert_eq!(ids_of, [1, 2, 3]);
    assert!(history[1].sql.contains("AUDITED_SECRET"));
    assert_eq!(history[2].transaction, Some(3));
    assert_eq!(conn.undo_steps(1).unwrap().id, 3);
    assert_eq!(ids(&conn), vec![1]);
    drop(conn);
    drop(db);

    for secret in [
        &b"LEGACY_SECRET"[..],
        b"AUDITED_SECRET",
        b"IN_A_TRANSACTION",
    ] {
        assert_no_plaintext(dir.path(), secret);
    }
    let db = Database::open_encrypted(&path, key).unwrap();
    let statuses: Vec<String> = db
        .connect()
        .audit_history(None)
        .unwrap()
        .into_iter()
        .map(|e| e.status)
        .collect();
    assert_eq!(statuses, ["ok", "ok", "undone"]);
}

#[test]
fn encrypted_database_at_rest_protects_plaintext_and_detects_tampering() {
    let dir = common::TempDir::new();
    let path = dir.db_file();
    let key = [0xABu8; 32];
    let wrong_key = [0xCDu8; 32];

    {
        let db = Database::open_encrypted(&path, key).unwrap();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE secrets (id INT PRIMARY KEY, payload TEXT)")
            .unwrap();
        conn.execute("INSERT INTO secrets VALUES (1, 'SUPER_CONFIDENTIAL_TOKEN_999')")
            .unwrap();
    }

    // Raw file bytes on disk MUST NOT contain any plaintext.
    let raw = fs::read(&path).unwrap();
    assert!(!raw.windows(12).any(|w| w == b"CONFIDENTIAL"));
    assert!(!raw.windows(7).any(|w| w == b"secrets"));

    // Opening without key or with wrong key MUST fail cleanly.
    assert!(Database::open(&path).is_err());
    assert!(Database::open_encrypted(&path, wrong_key).is_err());

    // Opening with correct key recovers all rows + passes physical integrity.
    {
        let db = Database::open_encrypted(&path, key).unwrap();
        let conn = db.connect();
        conn.check_physical_integrity().unwrap();
        let rs = conn
            .query("SELECT payload FROM secrets WHERE id = 1")
            .unwrap();
        assert_eq!(
            rs.rows,
            vec![vec![Some(DataType::Text(
                "SUPER_CONFIDENTIAL_TOKEN_999".into()
            ))]]
        );
    }

    // Flipping a single bit in the encrypted file on disk must fail AEAD authentication!
    let mut tampered = raw;
    let mid = tampered.len() / 2;
    tampered[mid] ^= 0x01;
    fs::write(&path, &tampered).unwrap();
    assert!(Database::open_encrypted(&path, key).is_err());
}

#[test]
fn async_database_executes_queries_and_checkpoints_non_blocking() {
    let dir = common::TempDir::new();
    let path = dir.db_file();

    block_on(async {
        let db = AsyncDatabase::open(&path).await.unwrap();
        db.execute("CREATE TABLE tasks (id INT PRIMARY KEY, title TEXT)")
            .await
            .unwrap();
        db.execute("INSERT INTO tasks VALUES (1, 'async-write'), (2, 'non-blocking')")
            .await
            .unwrap();

        let rs = db
            .query("SELECT title FROM tasks ORDER BY id")
            .await
            .unwrap();
        assert_eq!(
            rs.rows,
            vec![
                vec![Some(DataType::Text("async-write".into()))],
                vec![Some(DataType::Text("non-blocking".into()))],
            ]
        );
        let stats = db.checkpoint(CheckpointMode::Truncate).await.unwrap();
        assert!(stats.truncated || stats.wal_frames == 0);
    });
}

fn assert_send<T: Send>(value: T) -> T {
    value
}

/// An `AsyncConnection` keeps a session across `.await`s: a transaction
/// spans calls, statements take parameters, and its limits hold.
#[test]
fn an_async_connection_keeps_its_transaction_parameters_and_limits() {
    let dir = common::TempDir::new();
    let path = dir.db_file();

    block_on(async {
        let db = AsyncDatabase::open(&path).await.unwrap();
        db.execute("CREATE TABLE tasks (id INTEGER PRIMARY KEY, title TEXT)")
            .await
            .unwrap();
        db.execute_with(
            "INSERT INTO tasks VALUES (?, ?)",
            ferrous_db::params![1, "one-shot"],
        )
        .await
        .unwrap();

        // A transaction that is rolled back, statement by statement.
        let conn = db.connect().unwrap();
        assert_send(conn.execute("BEGIN")).await.unwrap();
        conn.execute_with(
            "INSERT INTO tasks VALUES (?, ?)",
            ferrous_db::params![2, "rolled back"],
        )
        .await
        .unwrap();
        assert!(conn.in_transaction().await.unwrap());
        let inside = conn
            .query_with("SELECT COUNT(*) FROM tasks WHERE id >= ?", [1])
            .await
            .unwrap();
        assert_eq!(inside.rows, vec![vec![Some(DataType::Integer(2))]]);
        conn.execute("ROLLBACK").await.unwrap();
        assert!(!conn.in_transaction().await.unwrap());

        // One that is committed, with the methods.
        conn.begin().await.unwrap();
        conn.execute("INSERT INTO tasks VALUES (3, 'committed')")
            .await
            .unwrap();
        conn.commit().await.unwrap();

        // A scoped one, on the connection's thread.
        let rows = conn
            .transaction(|tx| {
                tx.execute("INSERT INTO tasks VALUES (4, 'scoped')")?;
                Ok(tx.query("SELECT id FROM tasks ORDER BY id")?.rows.len())
            })
            .await
            .unwrap();
        assert_eq!(rows, 3);

        let titles = db
            .query_with("SELECT title FROM tasks WHERE id > ? ORDER BY id", [0])
            .await
            .unwrap();
        assert_eq!(
            titles.rows,
            vec![
                vec![Some(DataType::Text("one-shot".into()))],
                vec![Some(DataType::Text("committed".into()))],
                vec![Some(DataType::Text("scoped".into()))],
            ]
        );

        // Limits are the engine's, on every statement of the connection.
        let guarded = db
            .connect_with_limits(ferrous_db::ExecutionLimits {
                allow_unfiltered_write: false,
                ..ferrous_db::ExecutionLimits::default()
            })
            .unwrap();
        let refused = guarded.execute("DELETE FROM tasks").await.unwrap_err();
        assert!(
            matches!(refused, ferrous_db::FerrousDBError::LimitExceeded(_)),
            "{refused:?}"
        );
        guarded
            .execute_with("DELETE FROM tasks WHERE id = ?", [4])
            .await
            .unwrap();

        // A connection dropped in a transaction rolls it back.
        let dropped = db.connect().unwrap();
        dropped.begin().await.unwrap();
        dropped
            .execute("INSERT INTO tasks VALUES (5, 'never')")
            .await
            .unwrap();
        drop(dropped);
        let count = conn.query("SELECT COUNT(*) FROM tasks").await.unwrap();
        assert_eq!(count.rows, vec![vec![Some(DataType::Integer(2))]]);
    });
}

/// A transaction left open between `.await`s does not keep its own `COMMIT`
/// waiting behind the statements of other connections that wait for it, as it
/// would on a pool of threads that all of them share.
#[test]
fn an_open_transaction_commits_while_other_connections_wait() {
    use std::time::{Duration, Instant};

    let db = AsyncDatabase::in_memory();
    let holder = db.connect().unwrap();
    block_on(async {
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")
            .await
            .unwrap();
        holder.begin().await.unwrap();
        holder.execute("INSERT INTO t VALUES (0)").await.unwrap();
    });
    // More writers than the shared pool has threads, all waiting for the
    // lock that the transaction holds (for up to the busy timeout, 5 s).
    let writers: Vec<_> = (1..=12)
        .map(|id| {
            let db = db.clone();
            std::thread::spawn(move || {
                let conn = db.connect().unwrap();
                block_on(conn.execute(format!("INSERT INTO t VALUES ({id})")))
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    block_on(holder.commit()).unwrap();
    let took = started.elapsed();
    assert!(took < Duration::from_secs(2), "the COMMIT took {took:?}");
    let written = writers
        .into_iter()
        .map(|writer| writer.join().unwrap())
        .filter(Result::is_ok)
        .count();
    assert_eq!(written, 12);
    let count = block_on(db.query("SELECT COUNT(*) FROM t")).unwrap();
    assert_eq!(count.rows, vec![vec![Some(DataType::Integer(13))]]);
}

/// A panic in what an `AsyncConnection` runs reaches the task that awaits it,
/// and leaves the connection, and its transaction, as they were.
#[test]
fn a_panic_on_an_async_connection_reaches_the_awaiting_task() {
    let db = Database::in_memory().into_async();
    let conn = db.connect().unwrap();
    block_on(conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")).unwrap();
    block_on(conn.begin()).unwrap();
    block_on(conn.execute("INSERT INTO t VALUES (1)")).unwrap();
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        block_on(conn.run(|_| -> Result<(), ferrous_db::FerrousDBError> { panic!("boom") }))
    }));
    let payload = caught.unwrap_err();
    assert_eq!(payload.downcast_ref::<&str>(), Some(&"boom"));

    assert!(block_on(conn.in_transaction()).unwrap());
    block_on(conn.execute("INSERT INTO t VALUES (2)")).unwrap();
    block_on(conn.commit()).unwrap();
    let count = block_on(db.query("SELECT COUNT(*) FROM t")).unwrap();
    assert_eq!(count.rows, vec![vec![Some(DataType::Integer(2))]]);
}
