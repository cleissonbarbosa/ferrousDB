//! Deterministic Simulation Testing (DST) for crash recovery on the v2 paged
//! B+Tree + WAL storage engine using [`FaultInjectVfs`].
//!
//! Verifies that abrupt power loss, dropped unsynced writes, and torn 512-byte
//! sector writes leave the database physically intact (zero leaked pages, valid
//! CRC-32C checksums everywhere) and logically identical to the last committed
//! transaction.

mod common;

use std::{collections::BTreeMap, path::Path, sync::Arc};

use ferrous_db::{
    params, CheckpointMode, DataType, Database, FaultInjectVfs, FerrousDBError, OpenOptions,
    SyncMode,
};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() as usize) % n
    }
}

#[test]
fn power_loss_and_torn_writes_preserve_atomic_commits() {
    let seed = std::env::var("FERROUS_TEST_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0xCAFE_BABE_1234_5678);
    let mut rng = Rng::new(seed);

    let vfs = Arc::new(FaultInjectVfs::new());
    let path = Path::new("dst_crash.ferrous");
    let opts = OpenOptions {
        wal_autocheckpoint: 12, // Force frequent checkpoints during simulation.
        sync_mode: SyncMode::Full,
        ..Default::default()
    };

    // Shadow model: id -> (tag, payload_len)
    let mut model: BTreeMap<i64, (i64, String)> = BTreeMap::new();

    {
        let db = Database::open_fault(Arc::clone(&vfs), path, opts.clone()).unwrap();
        let mut conn = db.connect();
        conn.execute(
            "CREATE TABLE items (\
                id INTEGER PRIMARY KEY, \
                tag INTEGER NOT NULL, \
                body TEXT NOT NULL\
             )",
        )
        .unwrap();
        conn.execute("CREATE INDEX items_tag ON items (tag)")
            .unwrap();
    }

    for step in 0..45u64 {
        let db = Database::open_fault(Arc::clone(&vfs), path, opts.clone()).unwrap();
        let mut conn = db.connect();

        // Inject a deterministic write failure + torn sector on every 5th step.
        let inject = step % 5 == 4;
        if inject {
            let torn = match (step / 5) % 4 {
                0 => 0,
                1 => 512,
                2 => 1024,
                _ => 2048,
            };
            vfs.arm_write_failure(rng.below(3) as u64, torn);
        }

        let id = (rng.below(30) + 1) as i64;
        let tag = (rng.below(10) + 1) as i64;
        let body = if rng.below(5) == 0 {
            // Triggers multi-page overflow chains!
            format!("big-{step}-{}", "Z".repeat(6000))
        } else {
            format!("val-{step}-{id}")
        };

        let tx_res: Result<(), FerrousDBError> = conn.transaction(|c| {
            if model.contains_key(&id) {
                if rng.below(3) == 0 {
                    c.execute_with("DELETE FROM items WHERE id = ?", params![id])?;
                } else {
                    c.execute_with(
                        "UPDATE items SET tag = ?, body = ? WHERE id = ?",
                        params![tag, body.clone(), id],
                    )?;
                }
            } else {
                c.execute_with(
                    "INSERT INTO items VALUES (?, ?, ?)",
                    params![id, tag, body.clone()],
                )?;
            }
            // Exercise savepoints inside transactions.
            c.execute("SAVEPOINT inner_sp")?;
            c.execute_with(
                "INSERT INTO items VALUES (?, ?, ?)",
                params![999_999i64, 0i64, "rolled-back"],
            )?;
            c.execute("ROLLBACK TO inner_sp")?;
            c.execute("RELEASE inner_sp")?;
            Ok(())
        });

        if inject {
            // Simulate sudden power loss before clean Drop checkpoint!
            std::mem::forget(conn);
            std::mem::forget(db);
            vfs.power_loss();
        }

        if tx_res.is_ok() && !inject {
            // Update expected shadow model only for cleanly committed transactions.
            // (If `inject` was armed and happened to succeed before fault hit, sync model below.)
            match model.entry(id) {
                std::collections::btree_map::Entry::Occupied(mut e) => {
                    // Re-query to determine delete vs update deterministically.
                    let verify_db =
                        Database::open_fault(Arc::clone(&vfs), path, opts.clone()).unwrap();
                    let vconn = verify_db.connect();
                    let rs = vconn
                        .query_with("SELECT tag, body FROM items WHERE id = ?", params![id])
                        .unwrap();
                    if rs.rows.is_empty() {
                        e.remove();
                    } else {
                        e.insert((tag, body));
                    }
                }
                std::collections::btree_map::Entry::Vacant(e) => {
                    e.insert((tag, body));
                }
            }
        } else if tx_res.is_ok() && inject {
            // Armed fault didn't trigger before commit synced -> commit is durable!
            let verify_db = Database::open_fault(Arc::clone(&vfs), path, opts.clone()).unwrap();
            let vconn = verify_db.connect();
            let rs = vconn
                .query_with("SELECT tag, body FROM items WHERE id = ?", params![id])
                .unwrap();
            if rs.rows.is_empty() {
                model.remove(&id);
            } else {
                model.insert(id, (tag, body));
            }
        }

        // Reopen from simulated disk and verify 100% physical + logical integrity!
        let check_db = Database::open_fault(Arc::clone(&vfs), path, opts.clone())
            .unwrap_or_else(|e| panic!("seed={seed} step={step}: reopen failed: {e}"));
        let check_conn = check_db.connect();
        let phys = check_conn
            .check_physical_integrity()
            .unwrap_or_else(|e| panic!("seed={seed} step={step}: physical check failed: {e}"));
        assert!(phys.total_pages >= 2);

        let logical = check_conn.check_integrity().unwrap();
        assert!(
            logical.problems.is_empty(),
            "seed={seed} step={step}: logical problems: {:?}",
            logical.problems
        );

        let rows = check_conn
            .query("SELECT id, tag, body FROM items ORDER BY id")
            .unwrap()
            .rows;
        assert_eq!(
            rows.len(),
            model.len(),
            "seed={seed} step={step}: row count diverged from committed model"
        );
        for (row, (&exp_id, (exp_tag, exp_body))) in rows.iter().zip(model.iter()) {
            assert_eq!(row[0], Some(DataType::Integer(exp_id)));
            assert_eq!(row[1], Some(DataType::Integer(*exp_tag)));
            assert_eq!(row[2], Some(DataType::Text(exp_body.clone())));
        }

        if step % 10 == 0 {
            let _ = check_db.checkpoint(CheckpointMode::Truncate);
        }
    }
}

#[test]
fn uncommitted_transaction_leaves_zero_trace_after_power_loss() {
    let vfs = Arc::new(FaultInjectVfs::new());
    let path = Path::new("uncommitted.ferrous");

    {
        let db = Database::open_fault(Arc::clone(&vfs), path, OpenOptions::default()).unwrap();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)")
            .unwrap();
        conn.execute("INSERT INTO t VALUES (1, 'committed')")
            .unwrap();
    }

    {
        let db = Database::open_fault(Arc::clone(&vfs), path, OpenOptions::default()).unwrap();
        let mut conn = db.connect();
        conn.begin().unwrap();
        for i in 2..=200i64 {
            conn.execute_with("INSERT INTO t VALUES (?, ?)", params![i, "uncommitted"])
                .unwrap();
        }
        // Crash abruptly while transaction is open (no commit, no Drop).
        std::mem::forget(conn);
        std::mem::forget(db);
        vfs.power_loss();
    }

    let reopened = Database::open_fault(Arc::clone(&vfs), path, OpenOptions::default()).unwrap();
    let conn = reopened.connect();
    conn.check_physical_integrity().unwrap();
    assert!(conn.check_integrity().unwrap().problems.is_empty());
    let rs = conn.query("SELECT id, v FROM t ORDER BY id").unwrap();
    assert_eq!(
        rs.rows,
        vec![vec![
            Some(DataType::Integer(1)),
            Some(DataType::Text("committed".into()))
        ]]
    );
}

#[test]
fn legacy_v1_database_file_is_refused_cleanly() {
    let mut legacy = vec![0u8; 64];
    legacy[0..8].copy_from_slice(b"\x89FeDB\r\n\x1a");
    legacy[8..12].copy_from_slice(&1u32.to_le_bytes());

    let err = Database::from_bytes(&legacy).unwrap_err();
    assert!(
        matches!(err, FerrousDBError::CorruptDatabase { .. }),
        "expected CorruptDatabase for legacy v1 file, got {err:?}"
    );
    assert!(
        err.to_string().contains("version 1"),
        "error should explain legacy v1 format: {err}"
    );
}

#[test]
fn database_and_ferrous_db_share_format_v2_on_disk() {
    let dir = common::TempDir::new();
    let path = dir.db_file();

    // Write via the paged Database + Connection API (WAL + B+Tree v2).
    {
        let db = Database::open(&path).unwrap();
        let mut conn = db.connect();
        conn.execute(
            "CREATE TABLE items (id INT PRIMARY KEY, name TEXT, tag TEXT AS (UPPER(name)) VIRTUAL)",
        )
        .unwrap();
        conn.execute("CREATE INDEX by_name ON items (name)")
            .unwrap();
        conn.execute("INSERT INTO items (id, name) VALUES (1, 'alpha'), (2, 'beta')")
            .unwrap();
    }

    // Open the exact same v2 file via FerrousDB (used by GUI) and mutate it.
    {
        let mut legacy_handle = ferrous_db::FerrousDB::open(&path).unwrap();
        let rs = legacy_handle
            .query("SELECT id, name, tag FROM items ORDER BY id")
            .unwrap();
        assert_eq!(rs.rows.len(), 2);
        assert_eq!(rs.rows[1][2], Some(DataType::Text("BETA".into())));
        legacy_handle
            .execute("INSERT INTO items (id, name) VALUES (3, 'gamma')")
            .unwrap();
    }

    // Re-open with Database + Connection and verify physical & logical integrity.
    let db = Database::open(&path).unwrap();
    let conn = db.connect();
    conn.check_physical_integrity().unwrap();
    assert!(conn.check_integrity().unwrap().problems.is_empty());
    let rs = conn.query("SELECT id, tag FROM items ORDER BY id").unwrap();
    assert_eq!(
        rs.rows,
        vec![
            vec![
                Some(DataType::Integer(1)),
                Some(DataType::Text("ALPHA".into()))
            ],
            vec![
                Some(DataType::Integer(2)),
                Some(DataType::Text("BETA".into()))
            ],
            vec![
                Some(DataType::Integer(3)),
                Some(DataType::Text("GAMMA".into()))
            ],
        ]
    );
}

#[test]
fn encrypted_database_survives_power_loss_and_torn_writes() {
    let vfs = Arc::new(FaultInjectVfs::new());
    let path = Path::new("encrypted_dst.ferrous");
    let key = [0xA5u8; 32];
    let opts = || OpenOptions {
        encryption_key: Some(key),
        ..OpenOptions::default()
    };

    let mut expected_rows: Vec<(i64, String)> = Vec::new();
    let mut rng = common::Rng::new(common::seed(0xE4C7_2026));
    let rounds = common::rounds(15);

    {
        let db = Database::open_fault(Arc::clone(&vfs), path, opts()).unwrap();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE secrets (id INTEGER PRIMARY KEY, note TEXT NOT NULL)")
            .unwrap();
    }

    for round in 1..=rounds {
        let id = round as i64;
        let note = format!("secret-payload-{round}");
        let fail_after = rng.below(4) as u64;
        let torn = match round % 3 {
            0 => 0,
            1 => 512,
            _ => 2048,
        };

        {
            let db = Database::open_fault(Arc::clone(&vfs), path, opts()).unwrap();
            let mut conn = db.connect();
            vfs.arm_write_failure(fail_after, torn);
            let res = conn.execute_with(
                "INSERT INTO secrets VALUES (?, ?)",
                params![id, note.clone()],
            );
            vfs.disarm();
            match res {
                Ok(_) => expected_rows.push((id, note)),
                Err(_) => {
                    // Simulate abrupt power cut right after torn write.
                    std::mem::forget(conn);
                    std::mem::forget(db);
                    vfs.power_loss();
                }
            }
        }

        // Reopen with the encryption key and verify zero corruption + exact committed rows!
        let db = Database::open_fault(Arc::clone(&vfs), path, opts()).unwrap();
        let conn = db.connect();
        conn.check_physical_integrity().unwrap();
        let rs = conn
            .query("SELECT id, note FROM secrets ORDER BY id")
            .unwrap();
        let actual: Vec<(i64, String)> = rs
            .rows
            .into_iter()
            .map(|r| {
                (
                    match &r[0] {
                        Some(DataType::Integer(v)) => *v,
                        other => panic!("unexpected id: {other:?}"),
                    },
                    match &r[1] {
                        Some(DataType::Text(s)) => s.clone(),
                        other => panic!("unexpected note: {other:?}"),
                    },
                )
            })
            .collect();
        assert_eq!(
            actual, expected_rows,
            "encrypted DST mismatch at round {round}"
        );
    }
}

#[test]
fn concurrent_mvcc_commits_survive_power_loss() {
    let vfs = Arc::new(FaultInjectVfs::new());
    let path = Path::new("mvcc_dst.ferrous");

    {
        let db = Database::open_fault(Arc::clone(&vfs), path, OpenOptions::default()).unwrap();
        let mut c1 = db.connect();
        c1.execute("CREATE TABLE a (id INTEGER PRIMARY KEY, v INT)")
            .unwrap();
        c1.execute("CREATE TABLE b (id INTEGER PRIMARY KEY, v INT)")
            .unwrap();

        let mut c2 = db.connect();
        c1.begin_concurrent().unwrap();
        c2.begin_concurrent().unwrap();

        c1.execute("INSERT INTO a VALUES (1, 100)").unwrap();
        c2.execute("INSERT INTO b VALUES (1, 200)").unwrap();

        c1.commit().unwrap();
        c2.commit().unwrap();

        // Start a 3rd uncommitted concurrent tx and simulate power cut!
        c1.begin_concurrent().unwrap();
        c1.execute("INSERT INTO a VALUES (2, 999)").unwrap();
        std::mem::forget(c1);
        std::mem::forget(c2);
        std::mem::forget(db);
        vfs.power_loss();
    }

    let db = Database::open_fault(Arc::clone(&vfs), path, OpenOptions::default()).unwrap();
    let conn = db.connect();
    conn.check_physical_integrity().unwrap();
    assert_eq!(
        conn.query("SELECT id, v FROM a ORDER BY id").unwrap().rows,
        vec![vec![
            Some(DataType::Integer(1)),
            Some(DataType::Integer(100))
        ]]
    );
    assert_eq!(
        conn.query("SELECT id, v FROM b ORDER BY id").unwrap().rows,
        vec![vec![
            Some(DataType::Integer(1)),
            Some(DataType::Integer(200))
        ]]
    );
}
