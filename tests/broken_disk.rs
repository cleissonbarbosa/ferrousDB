//! A disk that fails at each operation of a statement in turn: reads, writes,
//! syncs and changes of size. It fails that one, or every one from then on.
//!
//! Whatever fails, the statement is whole or changed nothing, no transaction
//! is left open that nobody began, the lock is let go, and the next statement
//! is written.

mod common;

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
        Arc,
    },
    time::Duration,
};

use ferrous_db::{
    Connection, DataType, Database, DynVfsBackend, FaultInjectVfs, FerrousDBError, OpenFlags,
    OpenOptions, Output, RowEdits, Vfs, VfsFile,
};

const FILE: &str = "broken.ferrous";

// ---------------------------------------------------------------------------
// The disk
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// One operation fails.
    Once,
    /// It fails, and so do all after it.
    Lasting,
}

/// Which operations fail, and when.
#[derive(Default)]
struct Faults {
    armed: AtomicBool,
    /// How many more go well.
    left: AtomicU64,
    lasting: AtomicBool,
    /// Whether one failed.
    failed: AtomicBool,
}

impl Faults {
    fn arm(&self, after: u64, fault: Fault) {
        self.left.store(after, SeqCst);
        self.lasting.store(fault == Fault::Lasting, SeqCst);
        self.failed.store(false, SeqCst);
        self.armed.store(true, SeqCst);
    }

    /// Ends the faults, and says whether there was one.
    fn disarm(&self) -> bool {
        self.armed.store(false, SeqCst);
        self.failed.load(SeqCst)
    }

    fn operation(&self, what: &str) -> io::Result<()> {
        if !self.armed.load(SeqCst) {
            return Ok(());
        }
        if self.failed.load(SeqCst) {
            return match self.lasting.load(SeqCst) {
                true => Err(io::Error::other(format!("{what} failed again"))),
                false => Ok(()),
            };
        }
        match self.left.load(SeqCst) {
            0 => {
                self.failed.store(true, SeqCst);
                Err(io::Error::other(format!("{what} failed")))
            }
            left => {
                self.left.store(left - 1, SeqCst);
                Ok(())
            }
        }
    }
}

#[derive(Clone, Default)]
struct Disk {
    files: FaultInjectVfs,
    faults: Arc<Faults>,
}

impl Disk {
    /// A disk with the files of this one, as they are.
    fn copy(&self) -> Disk {
        let copy = Disk::default();
        for path in [PathBuf::from(FILE), PathBuf::from(format!("{FILE}.wal"))] {
            if !self.files.exists(&path) {
                continue;
            }
            let from = self.files.open(&path, OpenFlags::READ_ONLY).unwrap();
            let mut bytes = vec![0; from.file_size().unwrap() as usize];
            from.read_exact_at(0, &mut bytes).unwrap();
            let to = copy.files.open(&path, OpenFlags::READ_WRITE_CREATE);
            let to = to.unwrap();
            to.write_all_at(0, &bytes).unwrap();
            to.sync_all().unwrap();
        }
        copy
    }

    /// With next to no cache, so that what is read comes from the disk.
    fn open(&self) -> Result<Database, FerrousDBError> {
        let options = OpenOptions {
            cache_bytes: 4096,
            wal_autocheckpoint: 12,
            busy_timeout: Duration::from_millis(50),
            ..Default::default()
        };
        Database::open_with_vfs(Arc::new(self.clone()), FILE, options)
    }
}

impl DynVfsBackend for Disk {
    fn open(&self, path: &Path, flags: OpenFlags) -> io::Result<Box<dyn VfsFile>> {
        Ok(Box::new(DiskFile {
            file: Box::new(self.files.open(path, flags)?),
            faults: Arc::clone(&self.faults),
        }))
    }

    fn delete(&self, path: &Path) -> io::Result<()> {
        self.files.delete(path)
    }

    fn exists(&self, path: &Path) -> bool {
        self.files.exists(path)
    }

    fn sync_dir(&self, _: &Path) -> io::Result<()> {
        Ok(())
    }
}

struct DiskFile {
    file: Box<dyn VfsFile>,
    faults: Arc<Faults>,
}

impl VfsFile for DiskFile {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.faults.operation("a read")?;
        self.file.read_exact_at(offset, buf)
    }

    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.faults.operation("a write")?;
        self.file.write_all_at(offset, buf)
    }

    fn sync_all(&self) -> io::Result<()> {
        self.faults.operation("a sync")?;
        self.file.sync_all()
    }

    fn set_len(&self, size: u64) -> io::Result<()> {
        self.faults.operation("a change of size")?;
        self.file.set_len(size)
    }

    fn file_size(&self) -> io::Result<u64> {
        self.file.file_size()
    }

    fn lock_shared(&self) -> io::Result<()> {
        self.file.lock_shared()
    }

    fn lock_exclusive(&self) -> io::Result<()> {
        self.file.lock_exclusive()
    }

    fn try_lock_exclusive(&self) -> io::Result<bool> {
        self.file.try_lock_exclusive()
    }

    fn unlock(&self) -> io::Result<()> {
        self.file.unlock()
    }

    fn faster_in_place(&self) -> bool {
        self.file.faster_in_place()
    }
}

// ---------------------------------------------------------------------------
// The database
// ---------------------------------------------------------------------------

/// A table with an index, one with a parent and a trigger, and a catalog of
/// several pages, which a commit has to read to write in it.
fn base() -> Disk {
    let disk = Disk::default();
    let db = disk.open().unwrap();
    let mut conn = db.connect();
    for sql in [
        "CREATE TABLE p (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
        "CREATE TABLE c (id INTEGER PRIMARY KEY, p INTEGER REFERENCES p (id) ON DELETE CASCADE, n REAL)",
        "CREATE TABLE told (what TEXT)",
        "CREATE TABLE next (what TEXT)",
        "CREATE INDEX c_p ON c (p)",
        "CREATE TRIGGER tells AFTER DELETE ON c BEGIN INSERT INTO told VALUES ('gone'); END",
    ] {
        conn.execute(sql).unwrap();
    }
    conn.begin().unwrap();
    for i in 0..40 {
        let wide: Vec<String> = (0..12).map(|c| format!("column_{i}_{c} TEXT")).collect();
        conn.execute(&format!("CREATE TABLE other_{i} ({})", wide.join(", ")))
            .unwrap();
    }
    for i in 1..=150 {
        conn.execute(&format!("INSERT INTO p VALUES ({i}, 'parent number {i}')"))
            .unwrap();
        conn.execute(&format!("INSERT INTO c VALUES ({i}, {}, {i}.5)", 1 + i / 8))
            .unwrap();
    }
    conn.commit().unwrap();
    drop((conn, db));
    disk
}

/// Every definition, and the rows of every table.
type State = BTreeMap<String, String>;

fn state(conn: &Connection) -> State {
    let named = "SELECT name, type, sql FROM sqlite_schema";
    let mut found = BTreeMap::new();
    for row in conn.query(named).unwrap().rows {
        let [Some(DataType::Text(name)), Some(DataType::Text(kind)), sql] = &row[..] else {
            panic!("{row:?}");
        };
        let mut is = format!("{sql:?}");
        if kind == "table" {
            let rows = conn.query(&format!("SELECT * FROM {name}")).unwrap().rows;
            is = format!("{is} {rows:?}");
        }
        found.insert(format!("{kind} {name}"), is);
    }
    found
}

fn sound(db: &Database, case: &str) {
    let conn = db.connect();
    conn.check_physical_integrity()
        .unwrap_or_else(|err| panic!("{case}: {err}"));
    let found = conn.check_integrity().unwrap();
    assert!(found.problems.is_empty(), "{case}: {:?}", found.problems);
}

type Work = fn(&mut Connection) -> Result<(), FerrousDBError>;

macro_rules! sql {
    ($sql:literal) => {
        ($sql, |conn: &mut Connection| conn.execute($sql).map(|_| ()))
    };
}

const WORKS: &[(&str, Work)] = &[
    sql!("INSERT INTO p VALUES (1000, 'another')"),
    sql!("INSERT INTO c SELECT id + 1000, p, n FROM c"),
    sql!("UPDATE p SET name = name || ' changed'"),
    sql!("UPDATE c SET p = 3 WHERE id = 5"),
    sql!("DELETE FROM p WHERE id IN (1, 2, 3)"),
    sql!("CREATE TABLE made (a INTEGER PRIMARY KEY, b TEXT UNIQUE)"),
    sql!("CREATE TABLE made AS SELECT id, name FROM p"),
    sql!("CREATE TABLE made AS SELECT p.name, c.n FROM c JOIN p ON p.id = c.p"),
    sql!("CREATE TABLE made AS SELECT id FROM p WHERE id < 0"),
    // Of several pages, and with rows that go on in others.
    sql!(
        "CREATE TABLE made AS SELECT id, PRINTF('%900d', id) AS long FROM p WHERE id < 50 \
         UNION ALL SELECT id, PRINTF('%9000d', id) FROM p WHERE id < 5"
    ),
    sql!("CREATE UNIQUE INDEX p_name ON p (name)"),
    sql!("ALTER TABLE c ADD COLUMN more TEXT DEFAULT 'x'"),
    sql!("DROP TABLE other_3"),
    sql!("CREATE VIEW seen AS SELECT name FROM p"),
    sql!("ANALYZE"),
    ("edit_rows", |conn| {
        let edits = RowEdits {
            deletes: vec![7],
            inserts: vec![[("id".to_string(), Some(DataType::Integer(2000)))].into()],
            ..Default::default()
        };
        let done = conn.edit_rows(&[("c", &edits)]);
        done.map_err(|err| err.error)
    }),
    ("transaction", |conn| {
        conn.transaction(|conn| {
            conn.execute("INSERT INTO told VALUES ('one')")?;
            conn.execute("INSERT INTO told VALUES ('two')")?;
            Ok(())
        })
    }),
    ("preview", |conn| {
        conn.preview("DELETE FROM p WHERE id = 1").map(|_| ())
    }),
    sql!("VACUUM"),
];

/// Whether it cannot run in a transaction.
fn alone(name: &str) -> bool {
    matches!(name, "transaction" | "VACUUM")
}

/// Runs `work` with each operation of the disk failing in turn, after
/// `begin`, and gives what there is then to `check`, with whether the work was
/// done. Gives how many operations there are.
fn fail_each(
    base: &Disk,
    fault: Fault,
    name: &str,
    begin: impl Fn(&mut Connection),
    work: impl Fn(&mut Connection) -> Result<(), FerrousDBError>,
    check: impl Fn(&Disk, &Database, Connection, bool, &str),
) -> u64 {
    for at in 0.. {
        let disk = base.copy();
        let db = disk.open().unwrap();
        let mut conn = db.connect();
        begin(&mut conn);
        disk.faults.arm(at, fault);
        let done = work(&mut conn);
        let failed = disk.faults.disarm();
        let case = format!("{name}, {fault:?} at {at}: {done:?}");
        assert!(failed || done.is_ok(), "{case}");
        check(&disk, &db, conn, done.is_ok(), &case);
        if !failed {
            return at;
        }
    }
    unreachable!()
}

/// What there is after a statement is `now`: this connection and another one
/// write after it, the database is sound, and it is the same when it is opened
/// again.
fn goes_on(disk: &Disk, db: &Database, mut conn: Connection, now: &State, case: &str) {
    assert!(!conn.in_transaction(), "{case}");
    let mut other = db.connect();
    for conn in [&mut other, &mut conn] {
        let next = conn.execute("INSERT INTO next VALUES ('next')");
        assert!(
            matches!(next, Ok(Output::Affected { rows: 1, .. })),
            "{case}: {next:?}"
        );
    }
    let after = state(&conn);
    let others = |state: &State| {
        let mut state = state.clone();
        state.remove("table next");
        state
    };
    assert!(others(&after) == others(now), "{case}: another state");
    sound(db, case);
    drop((conn, other));

    let again = disk.copy().open().unwrap();
    assert!(state(&again.connect()) == after, "{case}: another file");
}

/// What `work` leaves when nothing fails.
fn whole(base: &Disk, work: Work) -> State {
    let db = base.copy().open().unwrap();
    let mut conn = db.connect();
    work(&mut conn).unwrap();
    assert!(!conn.in_transaction());
    state(&conn)
}

/// Runs `each` for every one of `works`, all at the same time.
fn for_each(works: &[(&'static str, Work)], each: impl Fn(&'static str, Work) + Sync) {
    std::thread::scope(|scope| {
        for &(name, work) in works {
            let each = &each;
            scope.spawn(move || each(name, work));
        }
    });
}

#[test]
fn a_statement_that_the_disk_fails_is_whole_or_changed_nothing() {
    let base = base();
    let before = state(&base.copy().open().unwrap().connect());
    for_each(WORKS, |name, work| {
        let whole = whole(&base, work);
        for fault in [Fault::Once, Fault::Lasting] {
            let operations = fail_each(
                &base,
                fault,
                name,
                |_| {},
                work,
                |disk, db, conn, done, case| {
                    assert!(!conn.in_transaction(), "{case}");
                    let now = state(&conn);
                    // A commit that is written and then not synced may be read.
                    assert!(now == whole || now == before, "{case}: a part of it");
                    assert!(!done || now == whole, "{case}: not done");
                    goes_on(disk, db, conn, &now, case);
                },
            );
            assert!(operations > 0, "{name}: nothing was read or written");
        }
    });
}

#[test]
fn a_statement_that_fails_in_a_transaction_undoes_only_itself() {
    let base = base();
    let first = "INSERT INTO told VALUES ('first')";
    let begin = |conn: &mut Connection| {
        conn.begin().unwrap();
        conn.execute(first).unwrap();
    };
    let inside = WORKS.iter().filter(|(name, _)| !alone(name)).copied();
    for_each(&inside.collect::<Vec<_>>(), |name, work| {
        let db = base.copy().open().unwrap();
        let mut conn = db.connect();
        begin(&mut conn);
        let before = state(&conn);
        work(&mut conn).unwrap();
        let whole = state(&conn);
        drop(conn);
        for fault in [Fault::Once, Fault::Lasting] {
            fail_each(
                &base,
                fault,
                name,
                begin,
                work,
                |disk, db, mut conn, done, case| {
                    assert!(conn.in_transaction(), "{case}");
                    let now = state(&conn);
                    let is = if done { &whole } else { &before };
                    assert!(now == *is, "{case}: not what it says");
                    conn.commit().unwrap_or_else(|err| panic!("{case}: {err}"));
                    goes_on(disk, db, conn, &now, case);
                },
            );
        }
    });
}

#[test]
fn a_commit_that_fails_ends_the_transaction() {
    let base = base();
    let before = state(&base.copy().open().unwrap().connect());
    let commits: [(&str, Work); 2] = [
        ("COMMIT", |conn| conn.commit()),
        ("RELEASE", |conn| conn.release("s")),
    ];
    for_each(&commits, |name, end| {
        let begin = |conn: &mut Connection| {
            match name {
                "COMMIT" => conn.begin().unwrap(),
                _ => conn.savepoint("s").unwrap(),
            }
            for sql in [
                "INSERT INTO p VALUES (1000, 'another')",
                "CREATE TABLE made (a INTEGER)",
                "ANALYZE",
            ] {
                conn.execute(sql).unwrap();
            }
        };
        let db = base.copy().open().unwrap();
        let mut conn = db.connect();
        begin(&mut conn);
        end(&mut conn).unwrap();
        let whole = state(&conn);
        drop(conn);
        for fault in [Fault::Once, Fault::Lasting] {
            let operations = fail_each(
                &base,
                fault,
                name,
                begin,
                end,
                |disk, db, conn, done, case| {
                    let now = state(&conn);
                    assert!(now == whole || now == before, "{case}: a part of it");
                    assert!(!done || now == whole, "{case}: not done");
                    goes_on(disk, db, conn, &now, case);
                },
            );
            assert!(operations > 0, "{name}: nothing was read or written");
        }
    });
}
