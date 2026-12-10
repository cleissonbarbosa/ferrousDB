//! `FerrousDB::open_encrypted`: the file, as `Database::open_encrypted` writes
//! it, is read with its key, and whatever is written stays encrypted.

mod common;

use std::{fs, path::Path};

use common::{integers, run_all, TempDir};
use ferrous_db::{CheckpointMode, Database, FerrousDB, FerrousDBError};

const KEY: [u8; 32] = [0x42; 32];
const WRONG: [u8; 32] = [0x99; 32];
/// How an encrypted file starts.
const MAGIC: &[u8] = b"FeENC001";

/// Every file in `dir`, with what is in it, in order of name, but the lock
/// file: on Windows, where locks are mandatory, it cannot be read while the
/// database is open. Locking writes nothing in it ([`assert_lock_is_empty`]).
fn files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_none_or(|ext| ext != "lock"))
        .map(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, fs::read(&path).unwrap())
        })
        .collect();
    files.sort();
    files
}

/// The lock file of the database at `path`, read once it is closed, is empty.
fn assert_lock_is_empty(path: &Path) {
    let mut lock = path.as_os_str().to_owned();
    lock.push(".lock");
    assert_eq!(fs::read(lock).unwrap(), b"");
}

/// No file in `dir` has `secret` in it.
fn assert_no_plaintext(dir: &Path, secret: &[u8]) {
    for (name, bytes) in files(dir) {
        assert!(
            !bytes.windows(secret.len()).any(|w| w == secret),
            "{name} has the secret in plain text"
        );
    }
}

/// An encrypted database written by `Database`, with one secret row. With
/// `checkpoint`, all of it is in the file; without, part is in its WAL.
fn written_by_database(path: &Path, checkpoint: bool) {
    let db = Database::open_encrypted(path, KEY).unwrap();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, note TEXT)")
        .unwrap();
    conn.execute("INSERT INTO t VALUES (1, 'TOP_SECRET_NOTE')")
        .unwrap();
    if checkpoint {
        db.checkpoint(CheckpointMode::Truncate).unwrap();
    }
}

fn ids_in_database(path: &Path) -> Vec<i64> {
    let db = Database::open_encrypted(path, KEY).unwrap();
    let conn = db.connect();
    let rows = conn.query("SELECT id FROM t ORDER BY id").unwrap().rows;
    rows.iter()
        .map(|row| match &row[0] {
            Some(ferrous_db::DataType::Integer(id)) => *id,
            other => panic!("not an id: {other:?}"),
        })
        .collect()
}

#[test]
fn a_database_written_by_database_opens_with_its_key_and_stays_encrypted() {
    for checkpoint in [true, false] {
        let dir = TempDir::new();
        let path = dir.db_file();
        written_by_database(&path, checkpoint);

        let mut db = FerrousDB::open_encrypted(&path, KEY).unwrap();
        assert!(db.is_encrypted());
        assert_eq!(integers(&db, "t", "id"), [1]);
        db.execute("INSERT INTO t VALUES (2, 'ANOTHER_SECRET')")
            .unwrap();

        // The whole file is written again, encrypted, and the WAL goes.
        assert!(fs::read(&path).unwrap().starts_with(MAGIC));
        assert_no_plaintext(dir.path(), b"TOP_SECRET");
        assert_no_plaintext(dir.path(), b"ANOTHER_SECRET");
        let names: Vec<_> = files(dir.path())
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert!(
            names.iter().all(|name| !name.ends_with(".log")),
            "a statement log was written: {names:?}"
        );
        assert!(
            names.iter().all(|name| !name.ends_with(".wal")),
            "{names:?}"
        );

        // A copy is encrypted with the same key.
        let copy = dir.path().join("copy.ferrous");
        db.save_copy(&copy).unwrap();
        assert!(fs::read(&copy).unwrap().starts_with(MAGIC));
        assert_no_plaintext(dir.path(), b"ANOTHER_SECRET");
        drop(db);

        assert_eq!(ids_in_database(&path), [1, 2], "checkpoint: {checkpoint}");
        assert_eq!(ids_in_database(&copy), [1, 2]);
        let db = FerrousDB::open_encrypted(&path, KEY).unwrap();
        assert_eq!(integers(&db, "t", "id"), [1, 2]);
    }
}

#[test]
fn a_new_encrypted_database_is_written_encrypted_from_its_first_change() {
    let dir = TempDir::new();
    let path = dir.db_file();
    let mut db = FerrousDB::open_encrypted(&path, KEY).unwrap();
    assert!(!path.exists());
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (id INTEGER PRIMARY KEY, note TEXT)",
            "INSERT INTO t VALUES (1, 'TOP_SECRET_NOTE')",
            "BEGIN",
            "INSERT INTO t VALUES (2, 'IN_A_TRANSACTION')",
            "COMMIT",
        ],
    );
    assert!(fs::read(&path).unwrap().starts_with(MAGIC));
    assert_no_plaintext(dir.path(), b"TOP_SECRET");
    assert_no_plaintext(dir.path(), b"IN_A_TRANSACTION");
    drop(db);
    assert_lock_is_empty(&path);
    assert_eq!(ids_in_database(&path), [1, 2]);
}

#[test]
fn a_wrong_key_is_told_and_changes_nothing() {
    let dir = TempDir::new();
    let path = dir.db_file();
    {
        let mut db = FerrousDB::open_encrypted(&path, KEY).unwrap();
        run_all(
            &mut db,
            &[
                "CREATE TABLE t (id INTEGER PRIMARY KEY)",
                "INSERT INTO t VALUES (1)",
            ],
        );
    }
    let before = files(dir.path());

    let err = FerrousDB::open_encrypted(&path, WRONG).unwrap_err();
    assert!(matches!(err, FerrousDBError::WrongKey { .. }), "{err:?}");
    assert!(
        err.to_string().contains("not the key it was written with"),
        "{err}"
    );
    let err = Database::open_encrypted(&path, WRONG).unwrap_err();
    assert!(matches!(err, FerrousDBError::WrongKey { .. }), "{err:?}");
    assert!(FerrousDB::open(&path).is_err());
    assert_eq!(files(dir.path()), before);

    // And with the WAL of `Database`. The lock file, which `FerrousDB::open`
    // leaves beside it too, is all that is new.
    let dir = TempDir::new();
    let path = dir.db_file();
    written_by_database(&path, false);
    let before = files(dir.path());
    let err = FerrousDB::open_encrypted(&path, WRONG).unwrap_err();
    assert!(matches!(err, FerrousDBError::WrongKey { .. }), "{err:?}");
    assert_eq!(files(dir.path()), before);
    assert_lock_is_empty(&path);
}

#[test]
fn a_file_that_is_not_encrypted_is_refused_with_a_key() {
    let dir = TempDir::new();
    let path = dir.db_file();
    {
        let mut db = FerrousDB::open(&path).unwrap();
        run_all(&mut db, &["CREATE TABLE t (id INTEGER)"]);
        assert!(!db.is_encrypted());
    }
    let before = fs::read(&path).unwrap();
    let err = FerrousDB::open_encrypted(&path, KEY).unwrap_err();
    assert!(err.to_string().contains("is not encrypted"), "{err}");
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn a_statement_that_fails_leaves_the_encrypted_file_as_it_was() {
    let dir = TempDir::new();
    let path = dir.db_file();
    let mut db = FerrousDB::open_encrypted(&path, KEY).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (id INTEGER PRIMARY KEY)",
            "INSERT INTO t VALUES (1)",
        ],
    );
    let before = fs::read(&path).unwrap();
    assert!(db.execute("INSERT INTO t VALUES (1)").is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(integers(&db, "t", "id"), [1]);
}

#[test]
fn the_key_is_never_shown() {
    let db = FerrousDB::open_encrypted(TempDir::new().db_file(), KEY).unwrap();
    let shown = format!("{db:?}");
    assert!(shown.contains("Key(..)"), "{shown}");
    assert!(!shown.contains("66, 66"), "{shown}");
}
