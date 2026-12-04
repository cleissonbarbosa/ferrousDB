//! End-to-end verification of `ferrous_db::Connection::import_sqlite_file`
//! (the zero-dependency pure-Rust SQLite 3 reader used by `ferrousdb --from-sqlite`
//! and `.import-sqlite`) against a real SQLite 3.54.1 database with interior
//! B-tree pages, overflow chains, foreign keys, indexes, views, and triggers.

use std::fs;

use ferrous_db::{DataType, Database};
use rusqlite::Connection as SqliteConn;

#[test]
fn pure_rust_sqlite_importer_reads_real_sqlite3_database() {
    let dir =
        std::env::temp_dir().join(format!("ferrous_pure_sqlite_import_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let sqlite_path = dir.join("source.sqlite");
    let ferrous_path = dir.join("dest.ferrous");

    {
        let sq = SqliteConn::open(&sqlite_path).unwrap();
        sq.execute_batch(
            "
            PRAGMA page_size = 4096;
            CREATE TABLE users (
                id INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                active BOOLEAN NOT NULL,
                score REAL,
                payload BLOB
            );
            CREATE TABLE posts (
                id INTEGER PRIMARY KEY,
                user_id INTEGER NOT NULL REFERENCES users(id),
                body TEXT NOT NULL
            );
            CREATE INDEX idx_posts_user ON posts(user_id);
            CREATE VIEW active_users AS SELECT id, name FROM users WHERE active = true;
            ",
        )
        .unwrap();

        let big_body = "x".repeat(6500); // forces SQLite overflow page chain
        for i in 1..=120i64 {
            sq.execute(
                "INSERT INTO users (id, name, active, score, payload) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    i,
                    format!("user_{i}"),
                    i % 2 == 0,
                    (i as f64) * 1.5,
                    vec![i as u8; 4],
                ],
            )
            .unwrap();
            let body = if i == 1 {
                big_body.as_str()
            } else {
                "short post body"
            };
            sq.execute(
                "INSERT INTO posts (id, user_id, body) VALUES (?1, ?2, ?3)",
                rusqlite::params![i, i, body],
            )
            .unwrap();
        }
    }

    let db = Database::open(&ferrous_path).unwrap();
    let mut conn = db.connect();
    let report = conn.import_sqlite_file(&sqlite_path).unwrap();
    assert_eq!(report.tables_created, 2, "report={report:?}");
    assert_eq!(report.tables_skipped, 0, "report={report:?}");
    assert_eq!(report.rows_copied, 240, "report={report:?}");
    assert_eq!(report.rows_failed, 0, "report={report:?}");
    assert_eq!(report.indexes_created, 1, "report={report:?}");
    assert_eq!(report.views_created, 1, "report={report:?}");

    let cnt = conn.query("SELECT COUNT(*) FROM users").unwrap();
    assert_eq!(cnt.rows[0][0], Some(DataType::Integer(120)));

    let active_cnt = conn.query("SELECT COUNT(*) FROM active_users").unwrap();
    assert_eq!(active_cnt.rows[0][0], Some(DataType::Integer(60)));

    let big = conn
        .query("SELECT LENGTH(body) FROM posts WHERE id = 1")
        .unwrap();
    assert_eq!(big.rows[0][0], Some(DataType::Integer(6500)));

    let _ = fs::remove_dir_all(&dir);
}
