mod common;

use common::TempDir;
use ferrous_db::{DataType, Database, FerrousDBError, Output, PhysicalPlan};

#[test]
fn create_unique_index_enforces_uniqueness_and_allows_multiple_nulls() {
    let db = Database::in_memory();
    let mut conn = db.connect();

    conn.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT)")
        .unwrap();
    conn.execute("INSERT INTO users VALUES (1, 'a@x.com'), (2, NULL), (3, NULL)")
        .unwrap();
    conn.execute("CREATE UNIQUE INDEX idx_users_email ON users (email)")
        .unwrap();

    // Multiple NULLs are distinct in SQL UNIQUE indexes.
    conn.execute("INSERT INTO users VALUES (4, NULL)").unwrap();

    // Duplicate non-NULL fails with ConstraintViolation.
    let err = conn
        .execute("INSERT INTO users VALUES (5, 'a@x.com')")
        .unwrap_err();
    assert!(matches!(err, FerrousDBError::ConstraintViolation(_)));

    // UPDATE causing duplicate fails too.
    let err = conn
        .execute("UPDATE users SET email = 'a@x.com' WHERE id = 2")
        .unwrap_err();
    assert!(matches!(err, FerrousDBError::ConstraintViolation(_)));

    // Creating a UNIQUE index on existing duplicates fails cleanly.
    conn.execute("CREATE TABLE dups (id INT PRIMARY KEY, tag TEXT)")
        .unwrap();
    conn.execute("INSERT INTO dups VALUES (1, 'x'), (2, 'x')")
        .unwrap();
    let err = conn
        .execute("CREATE UNIQUE INDEX idx_dups_tag ON dups (tag)")
        .unwrap_err();
    assert!(matches!(err, FerrousDBError::ConstraintViolation(_)));
}

#[test]
fn alter_table_preserves_unique_indexes() {
    let dir = TempDir::new();
    let path = dir.path().join("alter-unique.ferrous");
    let db = Database::open(&path).unwrap();
    let mut conn = db.connect();
    for sql in [
        "CREATE TABLE t (kind TEXT NOT NULL CHECK (kind IN ('x', 'y')), email TEXT, code INT)",
        "CREATE UNIQUE INDEX emails ON t (kind, email) WHERE email IS NOT NULL",
        "CREATE UNIQUE INDEX codes ON t (code)",
        "INSERT INTO t VALUES ('x', 'same', 1)",
        "ALTER TABLE t ADD COLUMN extra INT",
        "ALTER TABLE t MODIFY COLUMN kind TEXT NOT NULL CHECK (kind IN ('x', 'y', 'z'))",
    ] {
        conn.execute(sql).unwrap();
    }
    drop(conn);
    drop(db);

    let db = Database::open(&path).unwrap();
    let mut conn = db.connect();
    let Output::Rows(indexes) = conn.execute("PRAGMA index_list(t)").unwrap() else {
        panic!("expected indexes");
    };
    assert_eq!(indexes.rows.len(), 2);
    assert!(indexes
        .rows
        .iter()
        .all(|row| row[2] == Some(DataType::Integer(1))));
    for sql in [
        "INSERT INTO t VALUES ('x', 'same', 2, NULL)",
        "INSERT INTO t VALUES ('z', 'other', 1, NULL)",
    ] {
        assert!(conn
            .execute(sql)
            .unwrap_err()
            .to_string()
            .contains("UNIQUE constraint failed"));
    }
    conn.execute("INSERT INTO t VALUES ('z', NULL, 2, NULL), ('z', NULL, 3, NULL)")
        .unwrap();
}

#[test]
fn upsert_on_conflict_or_ignore_or_replace_and_returning() {
    let db = Database::in_memory();
    let mut conn = db.connect();

    conn.execute("CREATE TABLE kv (id INTEGER PRIMARY KEY, name TEXT, score INTEGER)")
        .unwrap();
    conn.execute("INSERT INTO kv VALUES (1, 'a', 10), (2, 'b', 20)")
        .unwrap();

    // INSERT OR IGNORE skips conflicts and keeps non-conflicting rows.
    let out = conn
        .execute("INSERT OR IGNORE INTO kv VALUES (1, 'dup', 99), (3, 'c', 30)")
        .unwrap();
    assert!(matches!(out, Output::Affected { rows: 1, .. }));

    // INSERT OR REPLACE / REPLACE INTO replaces existing row cleanly.
    conn.execute("INSERT OR REPLACE INTO kv VALUES (1, 'a_rep', 15)")
        .unwrap();
    conn.execute("REPLACE INTO kv VALUES (2, 'b_rep', 25)")
        .unwrap();

    // ON CONFLICT DO NOTHING
    let out = conn
        .execute("INSERT INTO kv VALUES (3, 'c_dup', 999) ON CONFLICT DO NOTHING")
        .unwrap();
    assert!(matches!(out, Output::Affected { rows: 0, .. }));

    // ON CONFLICT (id) DO UPDATE SET ... using `excluded.<col>`
    conn.execute(
        "INSERT INTO kv VALUES (1, 'a_new', 5) ON CONFLICT (id) DO UPDATE SET name = excluded.name, score = score + excluded.score",
    )
    .unwrap();
    assert_eq!(
        conn.query("SELECT id, name, score FROM kv ORDER BY id")
            .unwrap()
            .rows,
        vec![
            vec![
                Some(DataType::Integer(1)),
                Some(DataType::Text("a_new".into())),
                Some(DataType::Integer(20)),
            ],
            vec![
                Some(DataType::Integer(2)),
                Some(DataType::Text("b_rep".into())),
                Some(DataType::Integer(25)),
            ],
            vec![
                Some(DataType::Integer(3)),
                Some(DataType::Text("c".into())),
                Some(DataType::Integer(30)),
            ],
        ]
    );

    // RETURNING on INSERT, UPDATE, DELETE!
    let Output::Rows(ins_ret) = conn
        .execute("INSERT INTO kv VALUES (4, 'd', 40) RETURNING id, score * 2 AS doubled")
        .unwrap()
    else {
        panic!("expected Rows from INSERT RETURNING");
    };
    assert_eq!(ins_ret.columns, vec!["id", "doubled"]);
    assert_eq!(
        ins_ret.rows,
        vec![vec![
            Some(DataType::Integer(4)),
            Some(DataType::Integer(80))
        ]]
    );

    let Output::Rows(upd_ret) = conn
        .execute("UPDATE kv SET score = score + 1 WHERE id = 4 RETURNING id, score")
        .unwrap()
    else {
        panic!("expected Rows from UPDATE RETURNING");
    };
    assert_eq!(
        upd_ret.rows,
        vec![vec![
            Some(DataType::Integer(4)),
            Some(DataType::Integer(41))
        ]]
    );

    let Output::Rows(del_ret) = conn
        .execute("DELETE FROM kv WHERE id = 4 RETURNING name")
        .unwrap()
    else {
        panic!("expected Rows from DELETE RETURNING");
    };
    assert_eq!(del_ret.rows, vec![vec![Some(DataType::Text("d".into()))]]);
}

#[test]
fn pragmas_sqlite_schema_vacuum_and_correlated_subqueries() {
    let dir = TempDir::new();
    let path = dir.db_file();
    let db = Database::open(&path).unwrap();
    let mut conn = db.connect();

    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, grp TEXT NOT NULL, n INTEGER)")
        .unwrap();
    conn.execute("CREATE INDEX t_grp ON t (grp)").unwrap();
    conn.execute("INSERT INTO t VALUES (1, 'a', 10), (2, 'a', 20), (3, 'b', 30), (4, 'c', 5)")
        .unwrap();

    // PRAGMA user_version roundtrip & persistence.
    let Output::Rows(uv0) = conn.execute("PRAGMA user_version").unwrap() else {
        panic!("expected rows");
    };
    assert_eq!(uv0.rows, vec![vec![Some(DataType::Integer(0))]]);
    conn.execute("PRAGMA user_version = 42").unwrap();
    let Output::Rows(uv1) = conn.execute("PRAGMA user_version").unwrap() else {
        panic!("expected rows");
    };
    assert_eq!(uv1.rows, vec![vec![Some(DataType::Integer(42))]]);

    // PRAGMA table_info & index_list & journal_mode & integrity_check.
    let Output::Rows(ti) = conn.execute("PRAGMA table_info(t)").unwrap() else {
        panic!("expected rows");
    };
    assert_eq!(ti.rows.len(), 3);
    assert_eq!(ti.rows[0][1], Some(DataType::Text("id".into())));
    assert_eq!(ti.rows[0][5], Some(DataType::Integer(1))); // pk = 1

    let Output::Rows(il) = conn.execute("PRAGMA index_list(t)").unwrap() else {
        panic!("expected rows");
    };
    assert_eq!(il.rows.len(), 1);
    assert_eq!(il.rows[0][1], Some(DataType::Text("t_grp".into())));

    let Output::Rows(jm) = conn.execute("PRAGMA journal_mode").unwrap() else {
        panic!("expected rows");
    };
    assert_eq!(jm.rows, vec![vec![Some(DataType::Text("wal".into()))]]);

    let Output::Rows(ic) = conn.execute("PRAGMA integrity_check").unwrap() else {
        panic!("expected rows");
    };
    assert_eq!(ic.rows, vec![vec![Some(DataType::Text("ok".into()))]]);

    // Virtual sqlite_schema / sqlite_master.
    let master = conn
        .query("SELECT type, name FROM sqlite_schema ORDER BY type, name")
        .unwrap();
    assert_eq!(
        master.rows,
        vec![
            vec![
                Some(DataType::Text("index".into())),
                Some(DataType::Text("t_grp".into()))
            ],
            vec![
                Some(DataType::Text("table".into())),
                Some(DataType::Text("t".into()))
            ],
        ]
    );

    // Correlated EXISTS, NOT EXISTS, and scalar subqueries!
    let corr_exists = conn
        .query("SELECT id FROM t AS x WHERE EXISTS (SELECT 1 FROM t AS y WHERE y.grp = x.grp AND y.id <> x.id) ORDER BY id")
        .unwrap();
    assert_eq!(
        corr_exists.rows,
        vec![
            vec![Some(DataType::Integer(1))],
            vec![Some(DataType::Integer(2))],
        ]
    );

    let corr_scalar = conn
        .query("SELECT id, (SELECT COUNT(*) FROM t AS y WHERE y.grp = x.grp) AS cnt FROM t AS x ORDER BY id")
        .unwrap();
    assert_eq!(
        corr_scalar.rows,
        vec![
            vec![Some(DataType::Integer(1)), Some(DataType::Integer(2))],
            vec![Some(DataType::Integer(2)), Some(DataType::Integer(2))],
            vec![Some(DataType::Integer(3)), Some(DataType::Integer(1))],
            vec![Some(DataType::Integer(4)), Some(DataType::Integer(1))],
        ]
    );

    // Paged Hash Join & Streaming Group By plans selected automatically!
    conn.execute("CREATE TABLE dept (grp TEXT PRIMARY KEY, label TEXT)")
        .unwrap();
    conn.execute("INSERT INTO dept VALUES ('a', 'Alpha'), ('b', 'Beta')")
        .unwrap();
    let jplan = conn
        .plan_select("SELECT d.label, COUNT(*), SUM(t.n) FROM t JOIN dept AS d ON d.grp = t.grp GROUP BY d.label")
        .unwrap();
    assert!(
        matches!(
            jplan,
            PhysicalPlan::PagedHashJoin { .. } | PhysicalPlan::PagedIndexNestedLoopJoin { .. }
        ),
        "expected paged join plan, got {jplan:?}"
    );
    let jres = conn
        .query("SELECT d.label, COUNT(*), SUM(t.n) FROM t JOIN dept AS d ON d.grp = t.grp GROUP BY d.label ORDER BY d.label")
        .unwrap();
    assert_eq!(
        jres.rows,
        vec![
            vec![
                Some(DataType::Text("Alpha".into())),
                Some(DataType::Integer(2)),
                Some(DataType::Integer(30)),
            ],
            vec![
                Some(DataType::Text("Beta".into())),
                Some(DataType::Integer(1)),
                Some(DataType::Integer(30)),
            ],
        ]
    );

    // VACUUM compacts fragmented database file and preserves user_version & data!
    conn.execute("CREATE TABLE bulk (id INTEGER PRIMARY KEY, pad TEXT)")
        .unwrap();
    conn.begin().unwrap();
    let big = "P".repeat(2000);
    for i in 1..=100i64 {
        conn.execute(&format!("INSERT INTO bulk VALUES ({i}, '{big}')"))
            .unwrap();
    }
    conn.commit().unwrap();
    conn.execute("DROP TABLE bulk").unwrap();
    let before_vac = conn.check_physical_integrity().unwrap();
    assert!(before_vac.freelist_pages > 0);

    conn.execute("VACUUM").unwrap();
    let after_vac = conn.check_physical_integrity().unwrap();
    assert_eq!(after_vac.freelist_pages, 0);
    assert!(after_vac.total_pages < before_vac.total_pages);

    // Reopen after VACUUM and verify user_version & rows survived!
    drop(conn);
    drop(db);
    let db2 = Database::open(&path).unwrap();
    let mut conn2 = db2.connect();
    let Output::Rows(uv2) = conn2.execute("PRAGMA user_version").unwrap() else {
        panic!("expected rows");
    };
    assert_eq!(uv2.rows, vec![vec![Some(DataType::Integer(42))]]);
    assert_eq!(conn2.table_row_count("t").unwrap(), 4);
}
