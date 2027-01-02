//! Phase 3 tests: engine-enforced `ExecutionLimits`, `preview` equivalence
//! against real CDC events (including randomized statements), volatile
//! function flagging, and restore points / `undo`.

mod common;

use common::{Rng, TempDir};
use ferrous_db::{CdcEvent, DataType, Database, ExecutionLimits, FerrousDBError, RowChange};

#[test]
fn preview_matches_real_cdc_events_for_random_dml_sequences() {
    let db = Database::in_memory();
    let sub = db.subscribe_cdc();
    let mut conn = db.connect();

    conn.execute(
        "CREATE TABLE parents (id INTEGER PRIMARY KEY, label TEXT NOT NULL, score INTEGER NOT NULL)",
    )
    .unwrap();
    conn.execute(
        "CREATE TABLE children (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES parents(id) ON DELETE CASCADE, note TEXT)",
    )
    .unwrap();
    conn.execute("CREATE TABLE audit (id INTEGER PRIMARY KEY, msg TEXT)")
        .unwrap();
    conn.execute(
        "CREATE TRIGGER log_parent_del AFTER DELETE ON parents BEGIN INSERT INTO audit VALUES (OLD.id * 100, OLD.label); END",
    )
    .unwrap();

    // Drain DDL commits if any
    while sub.try_recv().is_ok() {}

    let mut rng = Rng::new(0x5A1E_7103);
    let mut next_parent_id = 1i64;
    let mut next_child_id = 1i64;
    let mut live_parents: Vec<i64> = Vec::new();

    for step in 0..120 {
        let op = rng.below(5);
        let sql = match op {
            0 | 1 => {
                let id = next_parent_id;
                next_parent_id += 1;
                let score = (rng.below(100) as i64) - 20;
                live_parents.push(id);
                format!("INSERT INTO parents VALUES ({id}, 'p{id}', {score})")
            }
            2 if !live_parents.is_empty() => {
                let idx = rng.below(live_parents.len());
                let pid = live_parents[idx];
                let cid = next_child_id;
                next_child_id += 1;
                format!("INSERT INTO children VALUES ({cid}, {pid}, 'c{cid}')")
            }
            3 if !live_parents.is_empty() => {
                let threshold = (rng.below(100) as i64) - 20;
                format!("UPDATE parents SET score = score + 1 WHERE score < {threshold}")
            }
            4 if !live_parents.is_empty() => {
                let idx = rng.below(live_parents.len());
                let pid = live_parents.remove(idx);
                format!("DELETE FROM parents WHERE id = {pid}")
            }
            _ => continue,
        };

        let before_parents = conn
            .query("SELECT id, label, score FROM parents ORDER BY id")
            .unwrap();
        let before_children = conn
            .query("SELECT id, pid, note FROM children ORDER BY id")
            .unwrap();

        let preview = conn.preview(&sql).unwrap_or_else(|e| {
            panic!("step {step}: preview failed for `{sql}`: {e}");
        });
        assert!(!preview.may_differ, "step {step}: unexpected volatile flag");

        // Preview must not have mutated any table or published any CDC events.
        assert!(sub.try_recv().is_err(), "preview leaked CDC events");
        assert_eq!(
            conn.query("SELECT id, label, score FROM parents ORDER BY id")
                .unwrap(),
            before_parents
        );
        assert_eq!(
            conn.query("SELECT id, pid, note FROM children ORDER BY id")
                .unwrap(),
            before_children
        );

        // Execute for real and collect committed CDC row events.
        conn.execute(&sql).unwrap_or_else(|e| {
            panic!("step {step}: execute failed for `{sql}`: {e}");
        });
        let mut real_changes = Vec::new();
        while let Ok(ev) = sub.try_recv() {
            if let Some(rc) = RowChange::from_cdc_event(&ev) {
                real_changes.push(rc);
            } else if matches!(ev, CdcEvent::Commit { .. }) {
                break;
            }
        }
        assert_eq!(
            preview.changes, real_changes,
            "step {step}: preview changes differed from real CDC events for `{sql}`"
        );
        assert_eq!(preview.rows_affected, real_changes.len());
    }
}

#[test]
fn preview_flags_volatile_functions_and_captures_schema_ddl() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE events (id INTEGER PRIMARY KEY, rnd INTEGER, ts TEXT DEFAULT (CURRENT_TIMESTAMP))")
        .unwrap();

    // Explicit RANDOM()
    let p1 = conn
        .preview("INSERT INTO events (id, rnd) VALUES (1, RANDOM())")
        .unwrap();
    assert!(p1.may_differ);
    assert!(p1.volatile_functions.iter().any(|f| f == "RANDOM"));
    assert!(p1
        .volatile_functions
        .iter()
        .any(|f| f == "CURRENT_TIMESTAMP"));
    assert!(p1.note.is_some());
    assert_eq!(p1.rows_affected, 1);

    // Table must remain empty after preview
    assert_eq!(
        conn.query("SELECT COUNT(*) FROM events").unwrap().rows[0][0],
        Some(DataType::Integer(0))
    );

    // Schema preview captures DDL and rolls back
    let p_ddl = conn
        .preview("ALTER TABLE events ADD COLUMN tag TEXT")
        .unwrap();
    assert_eq!(p_ddl.schema_changes.len(), 1);
    assert!(
        p_ddl.schema_changes[0].contains("ALTER TABLE events ADD COLUMN"),
        "{:?}",
        p_ddl.schema_changes
    );
    assert!(conn.query("SELECT tag FROM events").is_err());
}

#[test]
fn connection_limits_enforce_unfiltered_write_drop_schema_and_max_rows() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, val INTEGER)")
        .unwrap();
    conn.execute("INSERT INTO items VALUES (1, 10), (2, 20), (3, 30)")
        .unwrap();

    conn.set_limits(ExecutionLimits {
        allow_read: true,
        allow_write: true,
        allow_schema: true,
        allow_unfiltered_write: false,
        allow_drop: false,
        max_rows_affected: Some(2),
        timeout_ms: None,
    });

    // Unfiltered UPDATE and DELETE are refused
    assert!(matches!(
        conn.execute("UPDATE items SET val = 0"),
        Err(FerrousDBError::LimitExceeded(_))
    ));
    assert!(matches!(
        conn.execute("DELETE FROM items"),
        Err(FerrousDBError::LimitExceeded(_))
    ));

    // DROP is refused
    assert!(matches!(
        conn.execute("DROP TABLE items"),
        Err(FerrousDBError::LimitExceeded(_))
    ));

    // Filtered UPDATE touching 3 rows exceeds max_rows_affected(2) and rolls back atomically
    assert!(matches!(
        conn.execute("UPDATE items SET val = 99 WHERE id >= 1"),
        Err(FerrousDBError::LimitExceeded(_))
    ));
    let rs = conn.query("SELECT val FROM items ORDER BY id").unwrap();
    assert_eq!(
        rs.rows,
        vec![
            vec![Some(DataType::Integer(10))],
            vec![Some(DataType::Integer(20))],
            vec![Some(DataType::Integer(30))],
        ]
    );

    // Filtered UPDATE touching 2 rows succeeds
    conn.execute("UPDATE items SET val = 77 WHERE id <= 2")
        .unwrap();
    assert_eq!(
        conn.query("SELECT val FROM items WHERE id = 1")
            .unwrap()
            .rows[0][0],
        Some(DataType::Integer(77))
    );

    // Disable schema & write
    conn.set_limits(ExecutionLimits {
        allow_read: true,
        allow_write: false,
        allow_schema: false,
        ..ExecutionLimits::default()
    });
    assert!(matches!(
        conn.execute("INSERT INTO items VALUES (4, 40)"),
        Err(FerrousDBError::LimitExceeded(_))
    ));
    assert!(matches!(
        conn.execute("CREATE TABLE other (id INTEGER)"),
        Err(FerrousDBError::LimitExceeded(_))
    ));
    assert!(conn.query("SELECT COUNT(*) FROM items").is_ok());
}

#[test]
fn restore_points_work_on_disk_and_in_memory() {
    // 1. In-memory restore point
    let mem = Database::in_memory();
    let mut mconn = mem.connect();
    mconn
        .execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT)")
        .unwrap();
    mconn.execute("INSERT INTO notes VALUES (1, 'v1')").unwrap();
    let rp = mconn.create_restore_point("before_edit").unwrap();
    assert_eq!(rp.name, "before_edit");
    assert!(rp.bytes >= 8192);

    mconn.execute("DELETE FROM notes WHERE id = 1").unwrap();
    mconn.execute("INSERT INTO notes VALUES (2, 'v2')").unwrap();
    mconn.restore_to("before_edit").unwrap();
    let rs = mconn
        .query("SELECT id, body FROM notes ORDER BY id")
        .unwrap();
    assert_eq!(
        rs.rows,
        vec![vec![
            Some(DataType::Integer(1)),
            Some(DataType::Text("v1".into()))
        ]]
    );

    // 2. File-backed restore point
    let dir = TempDir::new();
    let db_path = dir.path().join("app.ferrous");
    let db = Database::open(&db_path).unwrap();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE kv (k TEXT PRIMARY KEY, v INTEGER)")
        .unwrap();
    conn.execute("INSERT INTO kv VALUES ('a', 1)").unwrap();
    conn.create_restore_point("checkpoint_1").unwrap();
    conn.execute("UPDATE kv SET v = 999 WHERE k = 'a'").unwrap();
    conn.execute("DROP TABLE kv").unwrap();

    conn.restore_to("checkpoint_1").unwrap();
    let rs = conn.query("SELECT k, v FROM kv").unwrap();
    assert_eq!(
        rs.rows,
        vec![vec![
            Some(DataType::Text("a".into())),
            Some(DataType::Integer(1))
        ]]
    );
    let listed = conn.list_restore_points().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "checkpoint_1");
    conn.drop_restore_point("checkpoint_1").unwrap();
    assert!(conn.list_restore_points().unwrap().is_empty());
}

/// The statements of a transaction are in the audit log once it ends: as
/// they ran when it is committed, as `rolled_back` when it is not. A
/// transaction is undone whole, to where it began.
#[test]
fn the_audit_log_records_what_runs_in_transactions() {
    let dir = TempDir::new();
    for db in [
        Database::in_memory(),
        Database::open(dir.db_file()).unwrap(),
    ] {
        let mut conn = db.connect();
        conn.enable_audit("agent", 10);
        conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)")
            .unwrap();
        for sql in [
            "BEGIN",
            "INSERT INTO t VALUES (1, 'a')",
            "INSERT INTO t VALUES (2, 'b')",
            "COMMIT",
        ] {
            conn.execute(sql).unwrap();
        }
        conn.transaction(|tx| tx.execute("INSERT INTO t VALUES (3, 'c')"))
            .unwrap();
        let insert = conn.prepare("INSERT INTO t VALUES (?, ?)").unwrap();
        conn.transaction(|tx| insert.execute_on(tx, ferrous_db::params![4, "d"]))
            .unwrap();
        for sql in ["BEGIN", "INSERT INTO t VALUES (9, 'z')", "ROLLBACK"] {
            conn.execute(sql).unwrap();
        }
        let failed: Result<(), FerrousDBError> = conn.transaction(|tx| {
            tx.execute("INSERT INTO t VALUES (8, 'w')")?;
            Err(FerrousDBError::Conflict("given up".into()))
        });
        assert!(failed.is_err());
        for sql in [
            "BEGIN",
            "INSERT INTO t VALUES (10, 'x')",
            "SAVEPOINT s",
            "INSERT INTO t VALUES (11, 'y')",
            "ROLLBACK TO s",
        ] {
            conn.execute(sql).unwrap();
        }
        conn.execute("INSERT INTO t VALUES (1, 'taken')")
            .unwrap_err();
        conn.execute("COMMIT").unwrap();
        insert
            .execute_on(&mut conn, ferrous_db::params![5, "e"])
            .unwrap();

        let log: Vec<(u64, String, &str, Option<u64>, bool)> = conn
            .audit_history(None)
            .unwrap()
            .iter()
            .map(|e| {
                let status = match e.status.as_str() {
                    "ok" => "ok",
                    "error" => "error",
                    "rolled_back" => "rolled_back",
                    other => panic!("status {other}"),
                };
                (
                    e.id,
                    e.sql.clone(),
                    status,
                    e.transaction,
                    e.restore_point.is_some(),
                )
            })
            .collect();
        let expected: Vec<(u64, &str, &str, Option<u64>, bool)> = vec![
            (
                1,
                "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)",
                "ok",
                None,
                true,
            ),
            (2, "INSERT INTO t VALUES (1, 'a')", "ok", Some(2), true),
            (3, "INSERT INTO t VALUES (2, 'b')", "ok", Some(2), false),
            (4, "INSERT INTO t VALUES (3, 'c')", "ok", Some(4), true),
            (5, "INSERT INTO t VALUES (?, ?)", "ok", Some(5), true),
            (
                6,
                "INSERT INTO t VALUES (9, 'z')",
                "rolled_back",
                Some(6),
                false,
            ),
            (
                7,
                "INSERT INTO t VALUES (8, 'w')",
                "rolled_back",
                Some(7),
                false,
            ),
            (8, "INSERT INTO t VALUES (10, 'x')", "ok", Some(8), true),
            (
                9,
                "INSERT INTO t VALUES (11, 'y')",
                "rolled_back",
                Some(8),
                false,
            ),
            (
                10,
                "INSERT INTO t VALUES (1, 'taken')",
                "error",
                Some(8),
                false,
            ),
            (11, "INSERT INTO t VALUES (?, ?)", "ok", None, true),
        ];
        let expected: Vec<_> = expected
            .into_iter()
            .map(|(id, sql, status, tx, rp)| (id, sql.to_string(), status, tx, rp))
            .collect();
        assert_eq!(log, expected);

        let ids = |conn: &ferrous_db::Connection| -> Vec<i64> {
            conn.query("SELECT id FROM t ORDER BY id")
                .unwrap()
                .rows
                .iter()
                .map(|row| match row[0] {
                    Some(DataType::Integer(id)) => id,
                    _ => panic!("{row:?}"),
                })
                .collect()
        };
        assert_eq!(ids(&conn), [1, 2, 3, 4, 5, 10]);

        // A step in the middle of a transaction is not undone alone.
        let err = conn.undo_to(9).unwrap_err().to_string();
        assert!(err.contains("was rolled back"), "{err}");
        let err = conn.undo_to(10).unwrap_err().to_string();
        assert!(err.contains("undo step #8"), "{err}");
        let err = conn.undo_to(3).unwrap_err().to_string();
        assert!(err.contains("step #2"), "{err}");
        assert_eq!(ids(&conn), [1, 2, 3, 4, 5, 10]);

        // The last two steps that can be undone: a statement, then a transaction.
        assert_eq!(conn.undo_steps(1).unwrap().id, 11);
        assert_eq!(ids(&conn), [1, 2, 3, 4, 10]);
        assert_eq!(conn.undo_steps(1).unwrap().id, 8);
        assert_eq!(ids(&conn), [1, 2, 3, 4]);
        assert_eq!(conn.undo_to(2).unwrap().id, 2);
        assert_eq!(ids(&conn), Vec::<i64>::new());
        let statuses: Vec<String> = conn
            .audit_history(None)
            .unwrap()
            .into_iter()
            .map(|e| e.status)
            .collect();
        assert_eq!(
            statuses,
            [
                "ok",
                "undone",
                "undone",
                "undone",
                "undone",
                "rolled_back",
                "rolled_back",
                "undone",
                "rolled_back",
                "error",
                "undone"
            ]
        );
    }
}

/// A connection closed with a transaction open rolls it back, and the log
/// says so: its statements are `rolled_back`, with no restore point.
#[test]
fn a_transaction_left_open_is_recorded_as_rolled_back() {
    let dir = TempDir::new();
    let db = Database::open(dir.db_file()).unwrap();
    let mut conn = db.connect();
    conn.enable_audit("agent", 10);
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")
        .unwrap();
    conn.execute("BEGIN").unwrap();
    conn.execute("INSERT INTO t VALUES (1)").unwrap();
    conn.execute("INSERT INTO t VALUES (2)").unwrap();
    drop(conn);

    let mut conn = db.connect();
    conn.enable_audit("agent", 10);
    let log: Vec<(u64, String, Option<u64>, bool)> = conn
        .audit_history(None)
        .unwrap()
        .into_iter()
        .map(|e| (e.id, e.status, e.transaction, e.restore_point.is_some()))
        .collect();
    assert_eq!(
        log,
        [
            (1, "ok".to_string(), None, true),
            (2, "rolled_back".to_string(), Some(2), false),
            (3, "rolled_back".to_string(), Some(2), false),
        ]
    );
    let rows = conn.query("SELECT COUNT(*) FROM t").unwrap().rows;
    assert_eq!(rows, vec![vec![Some(DataType::Integer(0))]]);
    assert_eq!(conn.undo_steps(1).unwrap().id, 1);
}
