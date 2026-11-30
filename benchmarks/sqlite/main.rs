use std::{
    ffi::{c_char, c_int, c_void, CStr, CString},
    fs,
    path::Path,
    ptr,
    time::{Duration, Instant},
};

use ferrous_db::{DataType, FerrousDB, Output};

const SCHEMA: &str =
    "CREATE TABLE items (id INTEGER, category INTEGER, label TEXT, amount INTEGER)";
const INDEX: &str = "CREATE INDEX items_id ON items (id)";
const SIZES: [usize; 3] = [1_000, 10_000, 100_000];
const INSERT_ROWS: usize = 10_000;

#[derive(Clone, Copy)]
enum Engine {
    Ferrous,
    Sqlite,
}

enum Database {
    Ferrous(FerrousDB),
    Sqlite(Sqlite),
}

impl Database {
    fn open(engine: Engine, file: bool, path: &Path) -> Self {
        match engine {
            Engine::Ferrous if file => {
                Self::Ferrous(FerrousDB::open(path.with_extension("ferrous")).unwrap())
            }
            Engine::Ferrous => Self::Ferrous(FerrousDB::in_memory()),
            Engine::Sqlite => {
                let path = path.with_extension("sqlite");
                let path = if file {
                    path.to_str().unwrap()
                } else {
                    ":memory:"
                };
                Self::Sqlite(Sqlite::open(path))
            }
        }
    }

    fn create(engine: Engine, file: bool, path: &Path) -> Self {
        let mut db = Self::open(engine, file, path);
        if let Self::Sqlite(connection) = &db {
            connection.configure(file);
        }
        db.run(SCHEMA);
        db.run(INDEX);
        db
    }

    fn run(&mut self, sql: &str) -> usize {
        match self {
            Self::Ferrous(db) => match db.execute(sql).unwrap() {
                Output::Affected { rows, .. } => rows,
                Output::Done(_) => 0,
                Output::Rows(_) => unreachable!("expected a write: {sql}"),
            },
            Self::Sqlite(db) => db.run(sql),
        }
    }

    fn integers(&self, sql: &str) -> Vec<Vec<i64>> {
        match self {
            Self::Ferrous(db) => db
                .query(sql)
                .unwrap()
                .rows
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|value| match value {
                            Some(DataType::Integer(value)) => value,
                            _ => panic!("expected an integer: {sql}"),
                        })
                        .collect()
                })
                .collect(),
            Self::Sqlite(db) => db.integers(sql),
        }
    }

    fn load(&mut self, inserts: &[String]) -> usize {
        self.run("BEGIN");
        let inserted = inserts.iter().map(|sql| self.run(sql)).sum();
        self.run("COMMIT");
        inserted
    }
}

fn inserts(size: usize) -> Vec<String> {
    (0..size)
        .step_by(100)
        .map(|start| {
            let tuples: Vec<_> = (start..(start + 100).min(size))
                .map(|id| {
                    let category = id % 10;
                    let amount = id * 7_919 % 100_003;
                    format!("({id}, {category}, 'item-{id:06}', {amount})")
                })
                .collect();
            format!("INSERT INTO items VALUES {}", tuples.join(", "))
        })
        .collect()
}

fn timed<T>(work: impl FnOnce() -> T) -> (Duration, T) {
    let start = Instant::now();
    let value = work();
    (start.elapsed(), value)
}

fn paired<T: Eq + std::fmt::Debug>(
    storage: &str,
    rows: usize,
    operation: &str,
    warmup: usize,
    samples: usize,
    mut measure: impl FnMut(Engine, usize) -> (Duration, T),
) {
    for iteration in 0..(warmup + samples) {
        let (ferrous, sqlite) = if iteration % 2 == 0 {
            let ferrous = measure(Engine::Ferrous, iteration);
            (ferrous, measure(Engine::Sqlite, iteration))
        } else {
            let sqlite = measure(Engine::Sqlite, iteration);
            (measure(Engine::Ferrous, iteration), sqlite)
        };
        assert_eq!(ferrous.1, sqlite.1, "{operation}, {storage}, {rows}");
        if iteration >= warmup {
            println!(
                "{storage},{rows},{operation},{},{},{}",
                iteration - warmup + 1,
                ferrous.0.as_nanos(),
                sqlite.0.as_nanos()
            );
        }
    }
}

fn existing(dir: &Path, storage: &str, file: bool, size: usize) {
    let path = dir.join(format!("seed-{size}"));
    let mut databases =
        [Engine::Ferrous, Engine::Sqlite].map(|engine| Database::create(engine, file, &path));
    let seed = inserts(size);
    for db in &mut databases {
        assert_eq!(db.load(&seed), size);
        assert_eq!(db.integers("SELECT COUNT(*) FROM items"), [[size as i64]]);
    }
    if file {
        println!(
            "# file_bytes,{size},{},{},{}",
            fs::metadata(path.with_extension("ferrous")).unwrap().len(),
            fs::metadata(path.with_extension("sqlite")).unwrap().len(),
            fs::metadata(dir.join(format!("ferrousdb-seed-{size}.ferrous.log")))
                .unwrap()
                .len()
        );
    }

    let key = |iteration: usize| (iteration * 7_919 + size / 2) % size;
    for name in ["lookup_index", "lookup_scan", "group_by", "order_limit_50"] {
        paired(storage, size, name, 5, 31, |engine, i| {
            let id = key(i);
            let sql = match name {
                "lookup_index" => format!("SELECT id, amount FROM items WHERE id = {id}"),
                "lookup_scan" => {
                    format!("SELECT id, amount FROM items WHERE label = 'item-{id:06}'")
                }
                "group_by" => {
                    "SELECT category, COUNT(*), SUM(amount) FROM items GROUP BY category ORDER BY category".into()
                }
                _ => "SELECT id, amount FROM items ORDER BY amount, id LIMIT 50".into(),
            };
            let (duration, result) = timed(|| databases[engine as usize].integers(&sql));
            let expected_rows = match name {
                "group_by" => 10,
                "order_limit_50" => 50,
                _ => 1,
            };
            assert_eq!(result.len(), expected_rows, "{sql}");
            (duration, result)
        });
    }

    for (name, count) in [("update_autocommit", 1), ("update_100_transaction", 100)] {
        paired(storage, size, name, 3, 21, |engine, i| {
            let value = -((i + 1 + count) as i64);
            let ids: Vec<_> = (0..count).map(|j| key(i * count + j)).collect();
            let statements: Vec<_> = ids
                .iter()
                .map(|id| format!("UPDATE items SET amount = {value} WHERE id = {id}"))
                .collect();
            let db = &mut databases[engine as usize];
            let (duration, changed) = timed(|| {
                if count > 1 {
                    db.run("BEGIN");
                }
                let changed = statements.iter().map(|sql| db.run(sql)).sum::<usize>();
                if count > 1 {
                    db.run("COMMIT");
                }
                changed
            });
            assert_eq!(changed, count);
            let verify = format!("SELECT COUNT(*) FROM items WHERE amount = {value}");
            assert_eq!(db.integers(&verify), [[count as i64]]);
            (duration, changed)
        });
    }

    drop(databases);
    if file {
        paired(storage, size, "reopen_first_lookup", 3, 21, |engine, i| {
            let sql = format!("SELECT id, amount FROM items WHERE id = {}", key(i));
            let (duration, (_db, result)) = timed(|| {
                let db = Database::open(engine, file, &path);
                let result = db.integers(&sql);
                (db, result)
            });
            assert_eq!(result.len(), 1);
            (duration, result)
        });
    }
}

fn fresh_load(dir: &Path, storage: &str, file: bool) {
    let seed = inserts(INSERT_ROWS);
    paired(
        storage,
        INSERT_ROWS,
        "insert_10000_transaction",
        2,
        11,
        |engine, i| {
            let path = dir.join(format!("load-{i}"));
            let mut db = Database::create(engine, file, &path);
            let (duration, count) = timed(|| db.load(&seed));
            assert_eq!(count, INSERT_ROWS);
            let result = db.integers("SELECT COUNT(*), SUM(amount) FROM items");
            assert_eq!(result[0][0], INSERT_ROWS as i64);
            (duration, result)
        },
    );
}

fn main() {
    let dir = std::env::args_os().nth(1).expect("benchmark directory");
    let dir = Path::new(&dir).canonicalize().unwrap();
    println!("# sqlite,{}", Sqlite::version());
    println!("storage,rows,operation,sample,ferrous_ns,sqlite_ns");
    for (storage, file) in [("memory", false), ("disk", true)] {
        for size in SIZES {
            existing(&dir, storage, file, size);
        }
        fresh_load(&dir, storage, file);
    }
}

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;

#[link(name = "sqlite3")]
unsafe extern "C" {
    fn sqlite3_open(filename: *const c_char, db: *mut *mut c_void) -> c_int;
    fn sqlite3_close(db: *mut c_void) -> c_int;
    fn sqlite3_libversion() -> *const c_char;
    fn sqlite3_errmsg(db: *mut c_void) -> *const c_char;
    fn sqlite3_prepare_v2(
        db: *mut c_void,
        sql: *const c_char,
        bytes: c_int,
        statement: *mut *mut c_void,
        tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_step(statement: *mut c_void) -> c_int;
    fn sqlite3_finalize(statement: *mut c_void) -> c_int;
    fn sqlite3_changes(db: *mut c_void) -> c_int;
    fn sqlite3_column_count(statement: *mut c_void) -> c_int;
    fn sqlite3_column_int64(statement: *mut c_void, column: c_int) -> i64;
}

// Both wrappers own their SQLite handle. Statements borrow their connection
// so that it stays open until all statements have been finalized.
struct Sqlite(*mut c_void);
struct Statement<'db> {
    db: &'db Sqlite,
    handle: *mut c_void,
}

impl Sqlite {
    fn open(path: &str) -> Self {
        let path = CString::new(path).unwrap();
        let mut handle = ptr::null_mut();
        let code = unsafe { sqlite3_open(path.as_ptr(), &mut handle) };
        assert!(!handle.is_null(), "SQLite could not allocate a connection");
        let db = Self(handle);
        db.check(code, SQLITE_OK);
        db
    }

    fn configure(&self, file: bool) {
        self.run("PRAGMA cache_size = -16384");
        if file {
            // A new file begins in DELETE mode. The assertion checks the
            // effective journal mode even on a differently configured build.
            assert_eq!(
                self.integers(
                    "SELECT COUNT(*) FROM pragma_journal_mode WHERE journal_mode = 'delete'"
                ),
                [[1]]
            );
            self.run("PRAGMA synchronous = EXTRA");
            assert_eq!(self.integers("PRAGMA synchronous"), [[3]]);
        }
    }

    fn version() -> &'static str {
        unsafe { CStr::from_ptr(sqlite3_libversion()) }
            .to_str()
            .unwrap()
    }

    fn check(&self, code: c_int, expected: c_int) {
        if code != expected {
            let error = unsafe { CStr::from_ptr(sqlite3_errmsg(self.0)) }.to_string_lossy();
            panic!("SQLite error {code} (expected {expected}): {error}");
        }
    }

    fn prepare(&self, sql: &str) -> Statement<'_> {
        let sql = CString::new(sql).unwrap();
        let mut handle = ptr::null_mut();
        let code =
            unsafe { sqlite3_prepare_v2(self.0, sql.as_ptr(), -1, &mut handle, ptr::null_mut()) };
        self.check(code, SQLITE_OK);
        assert!(!handle.is_null(), "empty SQLite statement: {sql:?}");
        Statement { db: self, handle }
    }

    fn run(&self, sql: &str) -> usize {
        let statement = self.prepare(sql);
        self.check(unsafe { sqlite3_step(statement.handle) }, SQLITE_DONE);
        unsafe { sqlite3_changes(self.0) as usize }
    }

    fn integers(&self, sql: &str) -> Vec<Vec<i64>> {
        let statement = self.prepare(sql);
        let columns = unsafe { sqlite3_column_count(statement.handle) };
        let mut rows = Vec::new();
        while statement.next() {
            rows.push(
                (0..columns)
                    .map(|column| unsafe { sqlite3_column_int64(statement.handle, column) })
                    .collect(),
            );
        }
        rows
    }
}

impl Drop for Sqlite {
    fn drop(&mut self) {
        unsafe { sqlite3_close(self.0) };
    }
}

impl Statement<'_> {
    fn next(&self) -> bool {
        let code = unsafe { sqlite3_step(self.handle) };
        if code == SQLITE_ROW {
            return true;
        }
        self.db.check(code, SQLITE_DONE);
        false
    }
}

impl Drop for Statement<'_> {
    fn drop(&mut self) {
        unsafe { sqlite3_finalize(self.handle) };
    }
}
