//! Integration tests for P2.1:
//! - Optimistic MVCC concurrent writes (`BEGIN CONCURRENT`, First-Committer-Wins)
//! - Change Data Capture (`Database::subscribe_cdc`, `CdcEvent`)
//! - Physical WAL frame replication (`export_wal_frames_since` / `apply_wal_frames`).

use ferrous_db::{CdcEvent, DataType, Database, FerrousDBError, OpenOptions};

#[test]
fn begin_concurrent_commits_disjoint_tables_in_parallel() {
    let db = Database::in_memory();
    {
        let mut setup = db.connect();
        setup
            .execute("CREATE TABLE t1 (id INT PRIMARY KEY, v TEXT)")
            .unwrap();
        setup
            .execute("CREATE TABLE t2 (id INT PRIMARY KEY, v TEXT)")
            .unwrap();
    }

    let mut c1 = db.connect();
    let mut c2 = db.connect();

    // Both open BEGIN CONCURRENT simultaneously without blocking each other!
    c1.execute("BEGIN CONCURRENT").unwrap();
    c2.execute("BEGIN CONCURRENT").unwrap();

    c1.execute("INSERT INTO t1 VALUES (1, 'from_c1')").unwrap();
    c2.execute("INSERT INTO t2 VALUES (1, 'from_c2')").unwrap();

    // Each sees its own uncommitted writes, not the other's.
    assert_eq!(
        c1.query("SELECT COUNT(*) FROM t1").unwrap().rows[0][0],
        Some(DataType::Integer(1))
    );
    assert_eq!(
        c1.query("SELECT COUNT(*) FROM t2").unwrap().rows[0][0],
        Some(DataType::Integer(0))
    );
    assert_eq!(
        c2.query("SELECT COUNT(*) FROM t2").unwrap().rows[0][0],
        Some(DataType::Integer(1))
    );
    assert_eq!(
        c2.query("SELECT COUNT(*) FROM t1").unwrap().rows[0][0],
        Some(DataType::Integer(0))
    );

    // Both commit cleanly because their write sets are disjoint!
    c1.execute("COMMIT").unwrap();
    c2.execute("COMMIT").unwrap();

    let reader = db.connect();
    assert_eq!(
        reader.query("SELECT v FROM t1 WHERE id = 1").unwrap().rows,
        vec![vec![Some(DataType::Text("from_c1".into()))]]
    );
    assert_eq!(
        reader.query("SELECT v FROM t2 WHERE id = 1").unwrap().rows,
        vec![vec![Some(DataType::Text("from_c2".into()))]]
    );
    reader.check_physical_integrity().unwrap();
}

#[test]
fn begin_concurrent_detects_write_conflict_first_committer_wins() {
    let db = Database::in_memory();
    {
        let mut setup = db.connect();
        setup
            .execute("CREATE TABLE accounts (id INT PRIMARY KEY, bal INT)")
            .unwrap();
        setup
            .execute("INSERT INTO accounts VALUES (1, 100)")
            .unwrap();
    }

    let mut c1 = db.connect();
    let mut c2 = db.connect();

    c1.begin_concurrent().unwrap();
    c2.begin_concurrent().unwrap();

    c1.execute("UPDATE accounts SET bal = 150 WHERE id = 1")
        .unwrap();
    c2.execute("UPDATE accounts SET bal = 200 WHERE id = 1")
        .unwrap();

    // First committer wins.
    c1.commit().unwrap();
    // Second committer gets Conflict and leaves c1's commit intact.
    let err = c2.commit().unwrap_err();
    assert!(
        matches!(err, FerrousDBError::Conflict(_)),
        "expected Conflict, got {err:?}"
    );
    assert!(!c2.in_transaction());

    let bal = db
        .connect()
        .query("SELECT bal FROM accounts WHERE id = 1")
        .unwrap()
        .rows[0][0]
        .clone();
    assert_eq!(bal, Some(DataType::Integer(150)));
}

#[test]
fn cdc_streams_committed_mutations_and_omits_rollbacks() {
    let db = Database::in_memory();
    let sub = db.subscribe_cdc();
    let mut conn = db.connect();

    conn.execute("CREATE TABLE items (id INT PRIMARY KEY, name TEXT)")
        .unwrap();
    conn.execute("INSERT INTO items VALUES (1, 'alpha')")
        .unwrap();
    conn.execute("UPDATE items SET name = 'beta' WHERE id = 1")
        .unwrap();

    // Rolled-back transaction must NOT emit any CDC events.
    conn.begin().unwrap();
    conn.execute("INSERT INTO items VALUES (2, 'rolled_back')")
        .unwrap();
    conn.rollback().unwrap();

    conn.execute("DELETE FROM items WHERE id = 1").unwrap();

    let events = sub.drain();
    let mut saw_insert = false;
    let mut saw_update = false;
    let mut saw_delete = false;
    let mut prev_lsn = 0u64;
    for ev in &events {
        let lsn = match ev {
            CdcEvent::Insert {
                lsn, table, values, ..
            } => {
                assert_eq!(table, "items");
                assert_ne!(values[1], Some(DataType::Text("rolled_back".into())));
                saw_insert = true;
                *lsn
            }
            CdcEvent::Update {
                lsn,
                table,
                old,
                new,
                ..
            } => {
                assert_eq!(table, "items");
                assert_eq!(old[1], Some(DataType::Text("alpha".into())));
                assert_eq!(new[1], Some(DataType::Text("beta".into())));
                saw_update = true;
                *lsn
            }
            CdcEvent::Delete {
                lsn, table, old, ..
            } => {
                assert_eq!(table, "items");
                assert_eq!(old[1], Some(DataType::Text("beta".into())));
                saw_delete = true;
                *lsn
            }
            CdcEvent::Ddl { lsn, .. } | CdcEvent::Commit { lsn } => *lsn,
        };
        assert!(lsn > prev_lsn, "LSNs must be strictly monotonic");
        prev_lsn = lsn;
    }
    assert!(
        saw_insert && saw_update && saw_delete,
        "missing CDC events: {events:?}"
    );
}

#[test]
fn physical_wal_frame_replication_primary_to_replica() {
    // Disable auto-checkpoint on primary so WAL frames stay available for incremental export.
    let opts = OpenOptions {
        wal_autocheckpoint: 0,
        ..OpenOptions::default()
    };
    let primary = Database::in_memory_with(opts.clone());
    let replica = Database::in_memory_with(opts);

    let mut pconn = primary.connect();
    pconn
        .execute("CREATE TABLE log (id INT PRIMARY KEY, msg TEXT)")
        .unwrap();
    pconn
        .execute("INSERT INTO log VALUES (1, 'hello'), (2, 'replica')")
        .unwrap();

    // Export all committed WAL frames since frame 0 and apply to replica.
    let frames1 = primary.export_wal_frames_since(0).unwrap();
    assert!(!frames1.is_empty());
    let last_frame = frames1.last().unwrap().frame_no;
    let applied1 = replica.apply_wal_frames(&frames1).unwrap();
    assert_eq!(applied1, 2); // CREATE TABLE + INSERT

    let rconn = replica.connect();
    assert_eq!(
        rconn
            .query("SELECT id, msg FROM log ORDER BY id")
            .unwrap()
            .rows,
        vec![
            vec![
                Some(DataType::Integer(1)),
                Some(DataType::Text("hello".into()))
            ],
            vec![
                Some(DataType::Integer(2)),
                Some(DataType::Text("replica".into()))
            ],
        ]
    );
    rconn.check_physical_integrity().unwrap();

    // Incremental replication batch 2!
    pconn
        .execute("UPDATE log SET msg = 'synced' WHERE id = 2")
        .unwrap();
    let frames2 = primary.export_wal_frames_since(last_frame).unwrap();
    assert!(!frames2.is_empty());
    let applied2 = replica.apply_wal_frames(&frames2).unwrap();
    assert_eq!(applied2, 1);

    assert_eq!(
        rconn
            .query("SELECT msg FROM log WHERE id = 2")
            .unwrap()
            .rows,
        vec![vec![Some(DataType::Text("synced".into()))]]
    );
    rconn.check_physical_integrity().unwrap();
}

#[test]
fn cdc_bounded_channel_applies_backpressure_and_counts_dropped_events() {
    let db = Database::in_memory();
    let sub = db.subscribe_cdc_bounded(4);
    assert_eq!(sub.capacity(), 4);
    assert_eq!(sub.dropped_count(), 0);

    let mut conn = db.connect();
    conn.execute("CREATE TABLE log (id INT PRIMARY KEY)")
        .unwrap();
    for i in 1..=20i64 {
        conn.execute(&format!("INSERT INTO log VALUES ({i})"))
            .unwrap();
    }

    // Writers never stalled, queue stayed bounded at capacity=4, and excess events were counted.
    assert!(sub.dropped_count() > 0);
    let drained = sub.drain();
    assert_eq!(drained.len(), 4);
}
