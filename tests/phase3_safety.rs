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
