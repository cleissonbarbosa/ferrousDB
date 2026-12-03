//! What is confirmed stays, whatever happens to the process, the file or the
//! disk, and a file that cannot be read is an error and nothing worse.
//!
//! Killing a process shows that a save is all or nothing. It does not show
//! what a power cut would: the kernel still has every write it was given.

mod common;

use std::{
    env,
    fs::{self, OpenOptions},
    panic::resume_unwind,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
};

use common::{child, integers, listen, rounds, run, say, seed, text, values, Rng, TempDir};
use ferrous_db::{
    ColumnSchema, Constraint, DataType, FerrousDB, FerrousDBError, IndexType, Reference,
};

/// Variable with the directory a child process works in.
const DIR: &str = "FERROUS_TEST_DIR";

/// Not a check by itself: the work of the child processes of this file.
#[test]
fn child_process() {
    match common::child_job().as_deref() {
        None => return,
        Some("insert until killed") => insert_until_killed(),
        Some("open damaged files") => open_damaged_files(),
        Some("fill the disk") => fill_the_disk(),
        Some("insert one row") => insert_one_row(),
        Some("change directory") => write_after_changing_directory(),
        Some(job) => panic!("there is no job {:?}", job),
    }
    say("done");
}

fn job(name: &str, dir: &Path, shell_setup: Option<&str>) -> Command {
    let mut command = child("child_process", name, shell_setup);
    command.env(DIR, dir);
    command
}

/// The directory of this child process.
fn job_dir() -> PathBuf {
    PathBuf::from(env::var_os(DIR).unwrap())
}

fn insert(db: &mut FerrousDB, n: i64) -> Result<(), FerrousDBError> {
    db.insert_into("t", values(&[("a", DataType::Integer(n))]))
}

/// A database in `path` with a table `t (a INT)` that holds `rows`.
fn create(path: &Path, rows: &[i64]) -> FerrousDB {
    let mut db = FerrousDB::open(path).unwrap();
    db.execute_sql("CREATE TABLE t (a INT)").unwrap();
    for &row in rows {
        insert(&mut db, row).unwrap();
    }
    db
}

/// The rows of the table `t` of the file at `path`.
fn stored(path: &Path) -> Vec<i64> {
    integers(&FerrousDB::open(path).unwrap(), "t", "a")
}

// ---------------------------------------------------------------------------
// The process dies
// ---------------------------------------------------------------------------

/// Inserts 0, 1, 2 and so on, from where the file stopped, and says each one
/// that was confirmed. Rows are large, so most of the time goes to saving.
fn insert_until_killed() {
    let filler = text(&"x".repeat(128 << 10));
    let mut db = FerrousDB::open(job_dir().join("data.ferrous")).unwrap();
    if !db.tables.contains_key("t") {
        db.execute_sql("CREATE TABLE t (a INT, filler TEXT)")
            .unwrap();
    }
    let mut next = db.tables["t"].rows.len() as i64;
    loop {
        let row = values(&[("a", DataType::Integer(next)), ("filler", filler.clone())]);
        db.insert_into("t", row).unwrap();
        say(&format!("stored {}", next));
        next += 1;
    }
}

/// Starts a child that inserts, kills it at a random moment and checks the
/// file. Returns how many rows there are after it, given those before.
fn kill_one(rng: &mut Rng, dir: &TempDir, before: usize) -> usize {
    let mut process = job("insert until killed", dir.path(), None)
        .spawn()
        .unwrap();
    let lines = listen(&mut process);
    let mut confirmed = before;
    let mut read = |line: String| match line.strip_prefix("@stored ") {
        Some(number) => confirmed = number.parse::<usize>().unwrap() + 1,
        None => panic!("{}", line),
    };
    // Any moment will do for the kill: what is checked holds at all of them,
    // so a slow machine changes the moment and not the result.
    for _ in 0..rng.below(5) {
        read(lines.recv_timeout(Duration::from_secs(60)).unwrap());
    }
    thread::sleep(Duration::from_micros(rng.below(8000) as u64));
    process.kill().unwrap();
    process.wait().unwrap();
    lines.iter().for_each(read);

    let db = FerrousDB::open(dir.db_file()).unwrap();
    let rows = match db.tables.contains_key("t") {
        true => integers(&db, "t", "a"),
        false => Vec::new(),
    };
    assert!(
        rows.len() == confirmed || rows.len() == confirmed + 1,
        "{} rows confirmed, {} found",
        confirmed,
        rows.len()
    );
    assert!(rows.iter().copied().eq(0..rows.len() as i64), "{:?}", rows);
    rows.len()
}

#[test]
fn a_killed_process_loses_nothing_it_confirmed() {
    let seed = seed(0xdead);
    let workers: Vec<_> = (0..4)
        .map(|worker| {
            thread::spawn(move || {
                let seed = seed + worker;
                eprintln!("seed {}", seed);
                let mut rng = Rng::new(seed);
                let mut stored = 0;
                for _ in 0..rounds(2) {
                    // A kill leaves the kernel what was written, so nothing
                    // here depends on a disk, and without one the moments of
                    // writing are a larger part of all moments.
                    let dir = TempDir::in_memory();
                    let mut rows = 0;
                    for _ in 0..12 {
                        rows = kill_one(&mut rng, &dir, rows);
                    }
                    stored += rows;
                }
                stored
            })
        })
        .collect();
    // All of them end, and remove what they made, before any failure counts.
    let results: Vec<_> = workers.into_iter().map(|worker| worker.join()).collect();
    let stored: usize = results
        .into_iter()
        .map(|result| result.unwrap_or_else(|panic| resume_unwind(panic)))
        .sum();
    assert!(stored > 0, "no child stored anything");
}

#[test]
fn a_temporary_file_left_by_a_crash_is_not_in_the_way() {
    let dir = TempDir::new();
    let tmp = dir.path().join("data.ferrous.tmp");
    drop(create(&dir.db_file(), &[1]));
    let whole = fs::read(dir.db_file()).unwrap();
    for left in [&b""[..], &b"half a fi"[..], &[0xff; 100_000], &whole] {
        fs::write(&tmp, left).unwrap();
        let before = stored(&dir.db_file());

        let mut db = FerrousDB::open(dir.db_file()).unwrap();
        insert(&mut db, 9).unwrap();
        drop(db);
        assert_eq!(stored(&dir.db_file()), [before, vec![9]].concat());
    }

    // With no database yet, what was being saved was never confirmed.
    let dir = TempDir::new();
    fs::write(dir.path().join("data.ferrous.tmp"), &whole).unwrap();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    assert!(db.tables.is_empty());
    db.execute_sql("CREATE TABLE t (a INT)").unwrap();
    drop(db);
    assert!(stored(&dir.db_file()).is_empty());
}

// ---------------------------------------------------------------------------
// The file is damaged
// ---------------------------------------------------------------------------

/// A small database with every kind of thing a file can hold.
fn sample(path: &Path) -> FerrousDB {
    let mut db = FerrousDB::open(path).unwrap();
    db.create_table(
        "users",
        vec![
            ColumnSchema::with_constraints(
                "id".to_string(),
                "INTEGER".to_string(),
                vec![Constraint::PrimaryKey, Constraint::NotNull],
            ),
            ColumnSchema::with_constraints(
                "name".to_string(),
                "TEXT".to_string(),
                vec![Constraint::Unique],
            ),
            ColumnSchema::new("active".to_string(), "BOOLEAN".to_string()),
        ],
    )
    .unwrap();
    let reference = Constraint::ForeignKey(Reference::new("users", "id"));
    db.create_table(
        "posts",
        vec![ColumnSchema::with_constraints(
            "user".to_string(),
            "INTEGER".to_string(),
            vec![reference],
        )],
    )
    .unwrap();
    for (id, name) in [(1, "ação"), (2, "Bob")] {
        db.insert_into(
            "users",
            values(&[
                ("id", DataType::Integer(id)),
                ("name", text(name)),
                ("active", DataType::Boolean(id == 1)),
            ]),
        )
        .unwrap();
    }
    db.insert_into("posts", values(&[("user", DataType::Integer(2))]))
        .unwrap();
    db.create_index("users", "name", IndexType::Hash).unwrap();
    db.create_index("users", "id", IndexType::BTree).unwrap();
    db
}

/// Opens every damaged version of a good file it can think of. A size read
/// from the file is not to be trusted: the process runs with little memory,
/// so asking for what a damaged size says would end it.
fn open_damaged_files() {
    let dir = job_dir();
    drop(sample(&dir.join("good.ferrous")));
    let good = fs::read(dir.join("good.ferrous")).unwrap();
    let path = dir.join("data.ferrous");
    let open = |bytes: &[u8]| {
        fs::write(&path, bytes).unwrap();
        let result = FerrousDB::open(&path);
        assert!(fs::read(&path).unwrap() == bytes, "open changed the file");
        result
    };

    let interesting = |pos: usize, len: usize| {
        let in_page = pos % 4096;
        pos < 64 || pos + 64 >= len || in_page < 64 || in_page + 64 >= 4096 || pos % 257 == 1
    };
    for length in 0..good.len() {
        if !interesting(length, good.len()) {
            continue;
        }
        say(&format!("first {} bytes of {}", length, good.len()));
        assert!(
            matches!(
                open(&good[..length]),
                Err(FerrousDBError::CorruptDatabase { .. })
            ),
            "a file cut at {} was accepted",
            length
        );
    }
    say("the whole file");
    open(&good).unwrap();

    let mut accepted = 0;
    let mut damaged = |what: String, bytes: &[u8]| {
        say(&what);
        if open(bytes).is_ok() {
            accepted += 1;
            use_every_table(bytes);
        }
    };
    for offset in 0..good.len() {
        if !interesting(offset, good.len()) {
            continue;
        }
        let byte = good[offset];
        for new in [0, 0xff, 0x7f, 0x80, byte ^ 1, byte.wrapping_add(1)] {
            let mut bytes = good.clone();
            bytes[offset] = new;
            damaged(format!("byte {} is {}", offset, new), &bytes);
        }
        // A length is 8 bytes; the file says nothing about where they are.
        for size in [
            u64::MAX,
            i64::MAX as u64,
            1 << 62,
            1 << 40,
            1 << 32,
            (1 << 32) - 1,
            1 << 31,
            1 << 28,
            1 << 20,
            good.len() as u64,
            good.len() as u64 + 1,
        ] {
            let mut bytes = good.clone();
            let end = (offset + 8).min(bytes.len());
            bytes[offset..end].copy_from_slice(&size.to_le_bytes()[..end - offset]);
            damaged(format!("a length of {} at {}", size, offset), &bytes);
        }
    }

    let mut rng = Rng::new(seed(0xbad));
    for round in 0..rounds(1000) {
        let mut bytes = match rng.below(3) {
            0 => (0..rng.below(300)).map(|_| rng.next() as u8).collect(),
            1 => vec![rng.next() as u8; rng.below(5000)],
            _ => good.clone(),
        };
        for _ in 0..rng.below(4) {
            let at = rng.below(bytes.len() + 1);
            let end = at + rng.below(bytes.len() - at + 1);
            match rng.below(3) {
                0 => drop(bytes.drain(at..end)),
                1 => {
                    let copied = bytes[at..end].to_vec();
                    bytes.splice(at..at, copied);
                }
                _ => bytes[at..end].fill(rng.next() as u8),
            }
        }
        damaged(format!("random damage {}", round), &bytes);
    }
    // Were nothing accepted, using what is would have checked nothing.
    assert!(accepted > 0);
}

/// A damaged file can still read as some database. Using it must not panic
/// either, whatever it says.
fn use_every_table(bytes: &[u8]) {
    // Read this way it has no file, so nothing below is saved.
    let Ok(mut db) = FerrousDB::from_bytes(bytes) else {
        return;
    };
    let names: Vec<String> = db.tables.keys().cloned().collect();
    for name in names {
        let _ = db.get_page(
            &name,
            1,
            10,
            None,
            db.tables[&name]
                .schema
                .first()
                .map(|column| (column.name.clone(), true)),
        );
        let _ = db.total_pages(&name, 10);
        let table = &db.tables[&name];
        let row = table.rows.first().map(|row| table.named(row));
        if let Some(row) = row {
            let _ = db.insert_into(&name, row.clone());
            let _ = db.update(&name, row, None);
        }
        let _ = db.delete_from(&name, Some("id = 1 OR active".to_string()));
        let _ = db.delete_from(&name, None);
    }
    let _ = db.execute_sql("SELECT * FROM users WHERE name > 'a' ORDER BY id");
    let _ = db.execute_sql("CREATE TABLE users (id INT)");
}

#[test]
#[cfg(target_os = "linux")]
fn a_damaged_file_is_an_error_and_costs_no_memory() {
    let dir = TempDir::in_memory();
    // 512 MiB of addresses. The test itself needs less than 150, nearly all of
    // it reserved by the allocator and never used.
    let outcome = run(job(
        "open damaged files",
        dir.path(),
        Some("ulimit -v 524288"),
    ));
    assert!(outcome.finished(), "{}", outcome.describe());
}

/// Blocks of zeros are what a file system may leave of a file after a power
/// cut. They begin like a database with no tables and no indexes, which takes
/// 17 bytes.
#[test]
fn a_file_of_zeros_is_not_an_empty_database() {
    let dir = TempDir::new();
    for size in [18, 100, 4096] {
        fs::write(dir.db_file(), vec![0; size]).unwrap();
        assert!(
            matches!(
                FerrousDB::open(dir.db_file()),
                Err(FerrousDBError::CorruptDatabase { .. })
            ),
            "{} zeros were accepted",
            size
        );
    }
}

#[test]
fn bytes_after_the_end_are_an_error() {
    let dir = TempDir::new();
    drop(create(&dir.db_file(), &[1]));
    let mut bytes = fs::read(dir.db_file()).unwrap();
    bytes.extend_from_slice(b"something else");
    fs::write(dir.db_file(), &bytes).unwrap();
    assert!(matches!(
        FerrousDB::open(dir.db_file()),
        Err(FerrousDBError::CorruptDatabase { .. })
    ));
}

#[test]
fn a_path_that_is_not_a_file_is_an_error() {
    let dir = TempDir::new();
    let directory = dir.path().join("directory");
    fs::create_dir(&directory).unwrap();
    assert!(FerrousDB::open(directory).is_err());
    assert!(FerrousDB::open("/dev/null/data.ferrous").is_err());

    // A directory that does not exist is an error here or at the first
    // change, which then leaves nothing behind in memory.
    let missing = dir.path().join("missing").join("data.ferrous");
    if let Ok(mut db) = FerrousDB::open(missing) {
        let before = db.clone();
        assert!(db.execute_sql("CREATE TABLE t (a INT)").is_err());
        assert!(db
            .create_table("t", vec![ColumnSchema::new("a".into(), "INT".into())])
            .is_err());
        assert!(db == before);
    }
}

// ---------------------------------------------------------------------------
// The disk refuses
// ---------------------------------------------------------------------------

/// Inserts until the limit on the size of a file, which stands for a disk
/// that is full, and checks that nothing is lost and work goes on.
fn fill_the_disk() {
    let path = job_dir().join("data.ferrous");
    let mut db = FerrousDB::open(path).unwrap();
    db.create_table(
        "t",
        vec![
            ColumnSchema::new("a".to_string(), "INTEGER".to_string()),
            ColumnSchema::new("filler".to_string(), "TEXT".to_string()),
        ],
    )
    .unwrap();
    let row = |n| {
        values(&[
            ("a", DataType::Integer(n)),
            ("filler", text(&"x".repeat(1000))),
        ])
    };
    let mut count = 0;
    loop {
        let before = db.clone();
        match db.insert_into("t", row(count)) {
            Ok(()) => count += 1,
            Err(err) => {
                assert!(matches!(err, FerrousDBError::IoError(_)), "{}", err);
                assert!(db == before, "a failed insert changed the database");
                break;
            }
        }
        assert!(count < 1000, "the limit was never reached");
    }
    let full = db.clone();
    assert!(db.update("t", row(1), None).is_ok() || db == full);
    let long = values(&[("filler", text(&"y".repeat(6000)))]);
    assert!(db.update("t", long, None).is_err());
    assert_eq!(db.tables["t"].rows.len(), count as usize);

    // Room is made, and the row that did not fit now does.
    db.delete_from("t", None).unwrap();
    for n in 0..count {
        db.insert_into("t", row(n)).unwrap();
    }
    assert!(db.insert_into("t", row(count)).is_err());
    say(&format!("stored {}", count));
}

#[test]
#[cfg(unix)]
fn a_full_disk_is_an_error_that_changes_nothing() {
    let dir = TempDir::in_memory();
    // Without the trap the kernel would end the process instead.
    let limit = Some("trap '' XFSZ && ulimit -f 192");
    let outcome = run(job("fill the disk", dir.path(), limit));
    assert!(outcome.finished(), "{}", outcome.describe());
    let count: i64 = outcome
        .said
        .iter()
        .find_map(|line| line.strip_prefix("stored "))
        .unwrap()
        .parse()
        .unwrap();
    assert!(count > 10);
    assert!(stored(&dir.db_file()).into_iter().eq(0..count));
}

/// Whether permissions stop this user: they do not stop root.
#[cfg(unix)]
fn permissions_apply() -> bool {
    let dir = TempDir::new();
    common::set_mode(dir.path(), 0o500);
    fs::write(dir.path().join("probe"), "").is_err()
}

#[test]
#[cfg(unix)]
fn a_directory_without_write_permission_is_an_error_that_changes_nothing() {
    if !permissions_apply() {
        eprintln!("skipped: permissions do not apply to this user");
        return;
    }
    let dir = TempDir::new();
    let mut db = create(&dir.db_file(), &[1]);
    let before = db.clone();
    let bytes = fs::read(dir.db_file()).unwrap();

    common::set_mode(dir.path(), 0o500);
    assert!(matches!(
        insert(&mut db, 2),
        Err(FerrousDBError::IoError(_))
    ));
    assert!(matches!(
        db.delete_from("t", None),
        Err(FerrousDBError::IoError(_))
    ));
    for sql in [
        "INSERT INTO t (a) VALUES (2)",
        "UPDATE t SET a = 2",
        "DELETE FROM t",
        "CREATE TABLE u (a INT)",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{}", sql);
    }
    assert!(db == before);
    assert!(fs::read(dir.db_file()).unwrap() == bytes);

    common::set_mode(dir.path(), 0o700);
    insert(&mut db, 3).unwrap();
    drop((db, before));
    assert_eq!(stored(&dir.db_file()), [1, 3]);
}

#[test]
#[cfg(unix)]
fn reading_needs_no_write_permission() {
    let dir = TempDir::new();
    let mut db = create(&dir.db_file(), &[1]);
    if permissions_apply() {
        common::set_mode(dir.path(), 0o500);
        // The log exists from the statements above.
        common::set_mode(&dir.path().join("ferrousdb.log"), 0o400);
    } else {
        let log = dir.path().join("ferrousdb.log");
        fs::remove_file(&log).unwrap();
        fs::create_dir(&log).unwrap();
    }
    db.execute_sql("SELECT * FROM t").unwrap();
}

/// A directory that can be written but not listed: the rename works and the
/// flush of the directory after it does not.
#[test]
#[cfg(unix)]
fn a_statement_that_fails_is_not_in_the_file() {
    if !permissions_apply() {
        eprintln!("skipped: permissions do not apply to this user");
        return;
    }
    let dir = TempDir::new();
    let mut db = create(&dir.db_file(), &[1]);
    common::set_mode(dir.path(), 0o300);
    let result = insert(&mut db, 2);
    common::set_mode(dir.path(), 0o700);

    let expected: &[i64] = if result.is_ok() { &[1, 2] } else { &[1] };
    assert_eq!(integers(&db, "t", "a"), expected);
    drop(db);
    assert_eq!(stored(&dir.db_file()), expected, "{:?}", result);
}

// ---------------------------------------------------------------------------
// Where the file is
// ---------------------------------------------------------------------------

#[test]
#[cfg(unix)]
fn a_symbolic_link_keeps_leading_to_the_database() {
    let dir = TempDir::new();
    let real_dir = dir.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let real = real_dir.join("data.ferrous");
    drop(create(&real, &[1]));
    let absolute = dir.path().join("absolute.ferrous");
    std::os::unix::fs::symlink(&real, &absolute).unwrap();
    let relative = dir.path().join("relative.ferrous");
    std::os::unix::fs::symlink("real/data.ferrous", &relative).unwrap();

    for (link, row) in [(absolute, 2), (relative, 3)] {
        let mut db = FerrousDB::open(&link).unwrap();
        insert(&mut db, row).unwrap();
        drop(db);
        let kind = fs::symlink_metadata(&link).unwrap().file_type();
        assert!(kind.is_symlink(), "{} is no longer a link", link.display());
        assert!(stored(&real).contains(&row));
    }
    assert_eq!(stored(&real), [1, 2, 3]);
}

#[test]
#[cfg(unix)]
fn saving_keeps_the_permissions_of_the_file() {
    let dir = TempDir::new();
    drop(create(&dir.db_file(), &[1]));
    for mode in [0o600, 0o640, 0o660, 0o400] {
        common::set_mode(&dir.db_file(), mode);
        let mut db = FerrousDB::open(dir.db_file()).unwrap();
        // Refusing to change a file that is read-only is also fine.
        let result = insert(&mut db, 2);
        assert!(result.is_ok() || mode == 0o400, "{:o}: {:?}", mode, result);
        drop(db);
        assert_eq!(
            format!("{:o}", common::mode(&dir.db_file())),
            format!("{:o}", mode)
        );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn a_directory_whose_name_is_not_utf8_works() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let dir = TempDir::new();
    let odd = dir.path().join(OsStr::from_bytes(b"caf\xe9"));
    fs::create_dir(&odd).unwrap();
    let path = odd.join("data.ferrous");
    let mut db = FerrousDB::open(&path).unwrap();
    common::run_all(
        &mut db,
        &["CREATE TABLE t (a INT)", "INSERT INTO t (a) VALUES (1)"],
    );
    drop(db);
    assert_eq!(stored(&path), [1]);
}

fn write_after_changing_directory() {
    let dir = job_dir();
    env::set_current_dir(dir.join("first")).unwrap();
    let mut db = create(Path::new("data.ferrous"), &[1]);
    env::set_current_dir(dir.join("second")).unwrap();
    insert(&mut db, 2).unwrap();
}

#[test]
fn a_change_of_directory_does_not_move_the_database() {
    let dir = TempDir::new();
    fs::create_dir(dir.path().join("first")).unwrap();
    fs::create_dir(dir.path().join("second")).unwrap();
    let outcome = run(job("change directory", dir.path(), None));
    assert!(outcome.finished(), "{}", outcome.describe());
    assert_eq!(stored(&dir.path().join("first/data.ferrous")), [1, 2]);
    assert!(!dir.path().join("second/data.ferrous").exists());
}

// ---------------------------------------------------------------------------
// Two databases on one file
// ---------------------------------------------------------------------------
//
// Each one reads the file once, when it opens it, and from then on writes its
// own copy of everything. Were two allowed at once, whoever saved last would
// win and the rows the other confirmed would be gone, without an error on
// either side. What follows holds however that is prevented.

/// Checks that every insert that was confirmed is in the file, however the
/// second opening and the inserts were answered.
fn assert_all_stored(path: &Path, inserts: &[(i64, bool)]) {
    let stored = stored(path);
    for (row, confirmed) in inserts {
        assert_eq!(
            stored.contains(row),
            *confirmed,
            "{} was {}confirmed and the file has {:?}",
            row,
            if *confirmed { "" } else { "not " },
            stored
        );
    }
}

#[test]
fn two_databases_on_one_file_lose_nothing() {
    let dir = TempDir::new();
    let mut first = create(&dir.db_file(), &[1]);
    let mut inserts = vec![(1, true)];
    let mut second = FerrousDB::open(dir.db_file()).ok();
    if let Some(second) = &mut second {
        inserts.push((2, insert(second, 2).is_ok()));
    }
    inserts.push((3, insert(&mut first, 3).is_ok()));
    if let Some(second) = &mut second {
        inserts.push((4, insert(second, 4).is_ok()));
    }
    drop((first, second));
    assert_all_stored(&dir.db_file(), &inserts);
}

/// A copy of a database saves to the same file and shares its lock.
#[test]
#[ignore = "bug: a clone of a FerrousDB and the original save over each other, and the lock they share does not stop them"]
fn a_database_and_its_copy_lose_nothing() {
    let dir = TempDir::new();
    let mut first = create(&dir.db_file(), &[1]);
    let mut copy = first.clone();
    let inserts = [
        (1, true),
        (2, insert(&mut first, 2).is_ok()),
        (3, insert(&mut copy, 3).is_ok()),
        (4, insert(&mut first, 4).is_ok()),
    ];
    drop((first, copy));
    assert_all_stored(&dir.db_file(), &inserts);
}

fn insert_one_row() {
    let path = job_dir().join("data.ferrous");
    let confirmed = FerrousDB::open(path).and_then(|mut db| insert(&mut db, 2));
    say(if confirmed.is_ok() { "yes" } else { "no" });
}

#[test]
fn two_processes_on_one_file_lose_nothing() {
    let dir = TempDir::new();
    let mut db = create(&dir.db_file(), &[1]);
    let outcome = run(job("insert one row", dir.path(), None));
    assert!(outcome.finished(), "{}", outcome.describe());
    let others = outcome.said.contains(&"yes".to_string());
    let own = insert(&mut db, 3).is_ok();
    drop(db);
    assert_all_stored(&dir.db_file(), &[(1, true), (2, others), (3, own)]);
}

/// Whatever keeps two databases apart ends with the first of them.
#[test]
fn a_database_that_was_closed_can_be_opened_again() {
    let dir = TempDir::new();
    drop(create(&dir.db_file(), &[]));
    for n in 0..10 {
        let mut db = FerrousDB::open(dir.db_file()).unwrap();
        insert(&mut db, n).unwrap();
        // Closed with an error as the last thing that happened.
        assert!(db.execute_sql("INSERT INTO t (a) VALUES ('x')").is_err());
    }
    let outcome = run(job("insert one row", dir.path(), None));
    assert!(outcome.finished(), "{}", outcome.describe());
    assert!(outcome.said.contains(&"yes".to_string()));
    let expected: Vec<i64> = (0..10).chain([2]).collect();
    assert_eq!(stored(&dir.db_file()), expected);
}

/// The log is for people to read; no state of it stops the database.
#[test]
fn a_damaged_log_is_not_in_the_way() {
    let dir = TempDir::new();
    let log = dir.path().join("ferrousdb.log");
    fs::write(&log, [0xff, 0x00, b'{', b'\n']).unwrap();
    let mut db = create(&dir.db_file(), &[1]);
    if let Ok(file) = OpenOptions::new().write(true).open(&log) {
        file.set_len(3).unwrap();
    }
    db.execute_sql("INSERT INTO t (a) VALUES (2)").unwrap();
    drop(db);
    assert_eq!(stored(&dir.db_file()), [1, 2]);
}
