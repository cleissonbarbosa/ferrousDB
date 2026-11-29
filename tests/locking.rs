//! A database file is open in one session at a time. Checked with the `ferrousdb`
//! binary, so with real processes, and with the library.

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use ferrous_db::{FerrousDB, FerrousDBError};

/// A directory of its own for one test, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ferrous_db-locking-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn db_file(&self) -> PathBuf {
        self.file("data.ferrous")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A running REPL, killed when dropped.
struct Repl(Child);

impl Repl {
    /// Starts a REPL on the `data.ferrous` of `dir`.
    fn spawn(dir: &Path) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        Repl(child)
    }

    /// Starts a REPL and waits until it has opened the database.
    fn start(dir: &Path) -> Self {
        let mut repl = Self::spawn(dir);
        repl.run("");
        repl
    }

    /// Runs `statement`, waits for it to finish and returns what it printed.
    ///
    /// There is no prompt to wait for when the input is a pipe, so a statement
    /// with a known answer is run after it. Does not return if the REPL
    /// neither answers nor exits.
    fn run(&mut self, statement: &str) -> String {
        let stdin = self.0.stdin.as_mut().unwrap();
        writeln!(stdin, "{statement}\nSELECT * FROM end_of_answer").unwrap();

        const END: &str = "Error: Table 'end_of_answer' not found\n";
        let stdout = self.0.stdout.as_mut().unwrap();
        let mut printed = Vec::new();
        let mut byte = [0];
        while !printed.ends_with(END.as_bytes()) {
            assert_eq!(stdout.read(&mut byte).unwrap(), 1, "the repl exited");
            printed.push(byte[0]);
        }
        printed.truncate(printed.len() - END.len());
        String::from_utf8(printed).unwrap()
    }

    /// Waits for the REPL to exit by itself, with its input still open.
    fn output(mut self) -> Output {
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "the repl did not exit");
            thread::sleep(Duration::from_millis(5));
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let (out, err) = (self.0.stdout.as_mut(), self.0.stderr.as_mut());
        out.unwrap().read_to_end(&mut stdout).unwrap();
        err.unwrap().read_to_end(&mut stderr).unwrap();
        Output {
            status,
            stdout,
            stderr,
        }
    }

    /// Ends the REPL with SIGKILL, which it has no chance to react to.
    fn kill(&mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

impl Drop for Repl {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn is_locked(result: Result<FerrousDB, FerrousDBError>) -> bool {
    matches!(result, Err(FerrousDBError::DatabaseLocked { .. }))
}

/// Opens the database at `path` with a table `t (n INTEGER)` added to it.
fn create(path: impl AsRef<Path>) -> FerrousDB {
    let mut db = FerrousDB::open(path).unwrap();
    db.execute_sql("CREATE TABLE t (n INTEGER)").unwrap();
    db
}

fn insert(db: &mut FerrousDB, n: i64) -> Result<String, FerrousDBError> {
    db.execute_sql(&format!("INSERT INTO t (n) VALUES ({n})"))
}

/// The numbers in table `t`, in row order.
fn numbers(db: &FerrousDB) -> Vec<String> {
    let rows = &db.tables["t"].rows;
    let text = |row: &ferrous_db::Row| row.get(0).unwrap().get_value();
    rows.iter().map(text).collect()
}

#[test]
fn a_second_process_is_refused_and_touches_nothing() {
    let dir = TempDir::new();
    let mut first = Repl::start(&dir.0);
    first.run("CREATE TABLE t (n INTEGER)");
    first.run("INSERT INTO t (n) VALUES (1)");
    let contents = fs::read(dir.db_file()).unwrap();
    let modified = fs::metadata(dir.db_file()).unwrap().modified().unwrap();
    let log = fs::read(dir.file("ferrousdb.log")).unwrap();

    let second = Repl::spawn(&dir.0).output();

    assert_eq!(second.status.code(), Some(1));
    let stderr = String::from_utf8(second.stderr).unwrap();
    assert!(stderr.contains("is already open"), "{stderr}");
    assert!(stderr.contains("data.ferrous"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert_eq!(second.stdout, b"");
    assert_eq!(fs::read(dir.db_file()).unwrap(), contents);
    let still = fs::metadata(dir.db_file()).unwrap().modified().unwrap();
    assert_eq!(still, modified);
    assert_eq!(fs::read(dir.file("ferrousdb.log")).unwrap(), log);

    // The first session is not disturbed, and a save does not let go of the
    // lock although it replaces the file.
    first.run("INSERT INTO t (n) VALUES (2)");
    assert!(!Repl::spawn(&dir.0).output().status.success());
    first.kill();
    assert_eq!(
        numbers(&FerrousDB::open(dir.db_file()).unwrap()),
        ["1", "2"]
    );
}

#[test]
fn a_killed_process_leaves_the_database_unlocked() {
    let dir = TempDir::new();
    let mut first = Repl::start(&dir.0);
    first.run("CREATE TABLE t (n INTEGER)");
    first.run("INSERT INTO t (n) VALUES (1)");
    assert!(is_locked(FerrousDB::open(dir.db_file())));

    first.kill();

    let mut second = Repl::start(&dir.0);
    let printed = second.run("SELECT * FROM t");
    assert!(printed.contains("n\n-\n1\n(1 row)"), "{printed}");
}

#[test]
fn only_one_of_many_processes_gets_the_database() {
    let dir = TempDir::new();
    let mut repls: Vec<Repl> = (0..8).map(|_| Repl::spawn(&dir.0)).collect();

    let deadline = Instant::now() + Duration::from_secs(10);
    let running = loop {
        let mut running = repls.iter_mut();
        let running = running.position(|repl| repl.0.try_wait().unwrap().is_none());
        let exited = repls
            .iter_mut()
            .filter_map(|repl| repl.0.try_wait().unwrap())
            .filter(|status| status.code() == Some(1))
            .count();
        if exited == repls.len() - 1 {
            break running.expect("no process got the database");
        }
        assert!(Instant::now() < deadline, "{exited} processes were refused");
        thread::sleep(Duration::from_millis(5));
    };

    repls[running].run("");
    let printed = repls[running].run("CREATE TABLE t (n INTEGER)");
    assert!(printed.contains("created"), "{printed}");
}

#[test]
fn a_database_stays_open_until_its_last_copy_is_dropped() {
    let dir = TempDir::new();
    let mut db = create(dir.db_file());
    let copy = db.clone();
    assert!(copy == db);
    // Every change replaces the database by a changed copy of it.
    insert(&mut db, 1).unwrap();

    assert!(is_locked(FerrousDB::open(dir.db_file())));
    drop(db);
    assert!(is_locked(FerrousDB::open(dir.db_file())));
    drop(copy);
    let db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(numbers(&db), ["1"]);
    drop(db);
    assert!(
        dir.file("data.ferrous.lock").exists(),
        "removing the lock file would let two sessions lock different files"
    );
}

/// The lock has to be released although a process being started shares, for a
/// moment, every file that is open.
#[test]
fn starting_processes_does_not_hold_on_to_the_lock() {
    let dir = TempDir::new();
    let other = TempDir::new();
    let stop = AtomicUsize::new(0);
    thread::scope(|scope| {
        scope.spawn(|| {
            while stop.load(Ordering::Relaxed) == 0 {
                drop(Repl::spawn(&other.0));
            }
        });
        let opened: Vec<_> = (0..2000)
            .map(|_| is_locked(FerrousDB::open(dir.db_file())))
            .collect();
        stop.store(1, Ordering::Relaxed);
        assert!(!opened.contains(&true));
    });
}

#[test]
fn databases_side_by_side_do_not_lock_each_other() {
    let dir = TempDir::new();
    let mut first = create(dir.file("first.ferrous"));
    let mut second = create(dir.file("second.ferrous"));
    let memory = (FerrousDB::in_memory(), FerrousDB::in_memory());

    insert(&mut first, 1).unwrap();
    insert(&mut second, 2).unwrap();

    assert_eq!(numbers(&first), ["1"]);
    assert_eq!(numbers(&second), ["2"]);
    assert!(memory.0 == memory.1);
}

#[test]
fn a_file_that_cannot_be_read_is_not_left_locked() {
    let dir = TempDir::new();
    fs::write(dir.db_file(), [1]).unwrap();
    for _ in 0..2 {
        assert!(matches!(
            FerrousDB::open(dir.db_file()),
            Err(FerrousDBError::CorruptDatabase { .. })
        ));
    }
    fs::remove_file(dir.db_file()).unwrap();
    FerrousDB::open(dir.db_file()).unwrap();
}

#[test]
fn paths_that_do_not_lead_to_a_file_are_errors() {
    let dir = TempDir::new();
    for path in [PathBuf::new(), dir.file("missing/data.ferrous")] {
        let error = FerrousDB::open(&path).unwrap_err().to_string();
        assert!(error.contains("cannot open"), "{error}");
    }
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 0);
}

/// Working without the lock would bring back the silent loss of changes, so a
/// session that lost it stops saving.
#[cfg(unix)]
#[test]
fn a_session_whose_lock_file_was_removed_saves_nothing_more() {
    let dir = TempDir::new();
    let mut first = create(dir.db_file());
    fs::remove_file(dir.file("data.ferrous.lock")).unwrap();

    let error = insert(&mut first, 1).unwrap_err().to_string();
    assert!(
        error.contains("data.ferrous.lock' was moved or removed"),
        "{error}"
    );

    let mut second = FerrousDB::open(dir.db_file()).unwrap();
    insert(&mut second, 2).unwrap();
    assert!(insert(&mut first, 3).is_err());
    assert!(numbers(&first).is_empty());
    drop((first, second));
    assert_eq!(numbers(&FerrousDB::open(dir.db_file()).unwrap()), ["2"]);
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn every_way_of_naming_a_file_leads_to_the_same_lock() {
        let dir = TempDir::new();
        fs::create_dir_all(dir.file("home/inner")).unwrap();
        symlink("home", dir.file("linked")).unwrap();
        // A relative path through a link, as the REPL uses.
        symlink("home/real.ferrous", dir.db_file()).unwrap();
        symlink("../data.ferrous", dir.file("home/twice")).unwrap();
        let paths = [
            "home/real.ferrous",
            "home/./inner/../real.ferrous",
            "linked/real.ferrous",
            "data.ferrous",
            "home/twice",
        ];

        // First with the file still missing, then with it in place.
        for exists in [false, true] {
            assert_eq!(dir.file("home/real.ferrous").exists(), exists);
            for opened in paths {
                let _db = FerrousDB::open(dir.file(opened)).unwrap();
                for again in paths {
                    let again = FerrousDB::open(dir.file(again));
                    assert!(is_locked(again), "{opened}");
                }
                assert!(!Repl::spawn(&dir.0).output().status.success(), "{opened}");
            }
            if !exists {
                create(dir.file(paths[0]));
            }
        }
        // A lock held by a process that knows the file by a relative path.
        let _repl = Repl::start(&dir.0);
        assert!(is_locked(FerrousDB::open(dir.file("home/real.ferrous"))));
    }

    #[test]
    fn saving_through_a_link_writes_the_file_it_points_to() {
        let dir = TempDir::new();
        fs::create_dir(dir.file("home")).unwrap();
        symlink("home/real.ferrous", dir.db_file()).unwrap();

        // Both when the file is missing and when it exists.
        let mut db = create(dir.db_file());
        insert(&mut db, 1).unwrap();
        drop(db);

        assert!(dir.db_file().is_symlink());
        assert!(!dir.file("home/real.ferrous").is_symlink());
        let db = FerrousDB::open(dir.file("home/real.ferrous")).unwrap();
        assert_eq!(numbers(&db), ["1"]);
    }

    #[test]
    fn links_in_a_circle_are_an_error() {
        let dir = TempDir::new();
        symlink("b", dir.file("a")).unwrap();
        symlink("a", dir.file("b")).unwrap();
        let error = FerrousDB::open(dir.file("a")).unwrap_err().to_string();
        assert!(error.contains("cannot open"), "{error}");
    }

    /// Permissions do not hold root back, so root cannot check them.
    fn can_write_anywhere(dir: &TempDir) -> bool {
        let probe = dir.file("probe");
        fs::write(&probe, "").unwrap();
        set_mode(&probe, 0o444);
        fs::OpenOptions::new().write(true).open(&probe).is_ok()
    }

    #[test]
    fn a_database_that_cannot_be_locked_is_not_opened() {
        let dir = TempDir::new();
        if can_write_anywhere(&dir) {
            return;
        }
        drop(create(dir.db_file()));
        fs::remove_file(dir.file("data.ferrous.lock")).unwrap();
        set_mode(&dir.0, 0o555);

        let error = FerrousDB::open(dir.db_file()).unwrap_err();
        set_mode(&dir.0, 0o755);

        assert!(matches!(error, FerrousDBError::IoError(_)));
        let error = error.to_string();
        assert!(error.contains("cannot lock"), "{error}");
        assert!(error.contains("data.ferrous'"), "{error}");
    }

    #[test]
    fn a_lock_file_of_another_user_is_enough() {
        let dir = TempDir::new();
        drop(create(dir.db_file()));
        // Readable but not writable, as a file of another user usually is.
        set_mode(&dir.file("data.ferrous.lock"), 0o444);

        let mut db = FerrousDB::open(dir.db_file()).unwrap();
        insert(&mut db, 1).unwrap();
        assert!(is_locked(FerrousDB::open(dir.db_file())));
        assert!(!Repl::spawn(&dir.0).output().status.success());
    }
}
