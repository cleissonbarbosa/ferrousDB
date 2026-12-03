//! Integration tests for P2.2:
//! - Transparent XChaCha20-Poly1305 Encryption-at-Rest (`Database::open_encrypted`)
//! - Runtime-agnostic Asynchronous I/O (`AsyncDatabase` + `block_on`).

mod common;

use std::fs;

use ferrous_db::{block_on, AsyncDatabase, CheckpointMode, DataType, Database};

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
