//! What is made of a table and of its indexes is kept from a statement to the
//! next, and so is what a prepared one reads in its text. Whoever changed the
//! schema or the rows meanwhile, a statement does what it does in a database
//! that was just opened, and what the engine that keeps all in memory does.

mod common;

use common::{quote, rounds, seed, Rng, TempDir};
use ferrous_db::{
    Connection, Database, FerrousDB, FerrousDBError, Index, IndexType, Output, Param, Statement,
    SyncMode,
};

const SCHEMA: [&str; 4] = [
    "CREATE TABLE items (id INTEGER PRIMARY KEY, code INTEGER UNIQUE, name TEXT, \
     amount INTEGER DEFAULT 3 CHECK (amount < 40), twice INTEGER AS (amount * 2) STORED)",
    "CREATE INDEX items_amount ON items (amount)",
    "CREATE TABLE notes (id INTEGER PRIMARY KEY, \
     item INTEGER REFERENCES items (id) ON DELETE CASCADE ON UPDATE CASCADE, note TEXT)",
    "CREATE INDEX notes_item ON notes (item)",
];

/// The statements that are prepared once, and whether their second value is a
/// text.
const PREPARED: [(&str, bool); 14] = [
    (
        "INSERT INTO items (id, code, name) VALUES (?1, ?1 * 7, ?2)",
        true,
    ),
    (
        "INSERT INTO items (id, code, amount) VALUES (?1, ?2, ?2)",
        false,
    ),
    (
        "INSERT INTO notes (id, item, note) VALUES (?1, ?2, 'n')",
        false,
    ),
    ("UPDATE items SET name = ?2 WHERE id = ?1", true),
    ("UPDATE items SET amount = amount + ?2 WHERE id = ?1", false),
    (
        "UPDATE items SET amount = ?2 WHERE code = ?1 * 7 AND amount > 1",
        false,
    ),
    ("UPDATE items SET id = ?2 WHERE id = ?1", false),
    (
        "UPDATE items SET code = ?2 WHERE ?1 = id AND name IS NOT NULL",
        false,
    ),
    ("UPDATE notes SET item = ?2 WHERE item = ?1", false),
    ("DELETE FROM items WHERE id = ?1 AND ?2 = ?2", false),
    ("DELETE FROM items WHERE id = ?1 AND amount < ?2", false),
    ("DELETE FROM items WHERE code = ?1 AND ?2 = ?2", false),
    ("DELETE FROM notes WHERE id = ?1 AND ?2 = ?2", false),
    ("DELETE FROM notes WHERE item = ?1 AND ?2 > 5", false),
];

const CHANGES: [&str; 25] = [
    "CREATE INDEX items_name ON items (name)",
    "CREATE UNIQUE INDEX items_name ON items (name)",
    "DROP INDEX items_name",
    "DROP INDEX items_amount",
    "CREATE INDEX items_amount ON items (amount)",
    "CREATE INDEX items_amount ON items (amount DESC, code)",
    "ALTER TABLE items ADD COLUMN more INTEGER DEFAULT 7",
    "ALTER TABLE items DROP COLUMN more",
    // Those after it have another place, the indexed ones too.
    "ALTER TABLE items DROP COLUMN name",
    "ALTER TABLE items ADD COLUMN name TEXT",
    "ALTER TABLE notes ADD COLUMN item INTEGER",
    "ALTER TABLE items RENAME COLUMN name TO label",
    "ALTER TABLE items RENAME COLUMN label TO name",
    "ALTER TABLE items RENAME TO things",
    "ALTER TABLE things RENAME TO items",
    "ALTER TABLE notes RENAME COLUMN item TO of_item",
    "ALTER TABLE notes RENAME COLUMN of_item TO item",
    "DROP TABLE notes",
    "CREATE TABLE notes (id INTEGER PRIMARY KEY, item INTEGER, note TEXT NOT NULL DEFAULT 'x')",
    "CREATE TRIGGER told AFTER UPDATE ON items BEGIN \
     INSERT INTO notes (item, note) VALUES (NEW.id, 'was ' || CAST(OLD.id AS TEXT)); END",
    "DROP TRIGGER told",
    "DELETE FROM notes",
    "DELETE FROM items",
    // Some of the new keys are old ones of other rows.
    "UPDATE items SET id = id + 3 WHERE id > 20",
    "UPDATE items SET amount = amount + 1",
];

fn outcome(result: Result<Output, FerrousDBError>) -> String {
    match result {
        Ok(output) => format!("{output:?}"),
        Err(err) => format!("error: {err}"),
    }
}

fn rows(conn: &Connection, sql: &str) -> String {
    match conn.query(sql) {
        Ok(found) => format!("{:?}", found.rows),
        Err(err) => format!("error: {err}"),
    }
}

/// Two programs with the same file, that keep what they know; the same
/// statements as text in a file that is opened for each; and the other engine.
struct All {
    programs: Vec<(Connection, Vec<Statement>)>,
    fresh: Option<Connection>,
    model: FerrousDB,
    fine: usize,
    refused: usize,
    dir: TempDir,
}

impl All {
    fn new() -> Self {
        let mut all = All {
            programs: Vec::new(),
            fresh: None,
            model: FerrousDB::in_memory(),
            fine: 0,
            refused: 0,
            dir: TempDir::in_memory(),
        };
        for path in ["kept.ferrous", "fresh.ferrous"] {
            let mut conn = all.open(path);
            for sql in SCHEMA {
                conn.execute(sql).unwrap();
            }
        }
        for sql in SCHEMA {
            all.model.execute(sql).unwrap();
        }
        for _ in 0..2 {
            let conn = all.open("kept.ferrous");
            let prepare = |(sql, _): (&str, bool)| conn.prepare(sql).unwrap();
            let statements = PREPARED.map(prepare).into();
            all.programs.push((conn, statements));
        }
        all
    }

    fn open(&self, name: &str) -> Connection {
        let options = ferrous_db::OpenOptions {
            sync_mode: SyncMode::Off,
            wal_autocheckpoint: 60,
            ..Default::default()
        };
        let path = self.dir.path().join(name);
        Database::open_with(path, options).unwrap().connect()
    }

    /// Compares what a program was told with what the others are, which get the
    /// statement as `sql`.
    fn compare(&mut self, sql: &str, found: &str) {
        let mut fresh = match self.fresh.take() {
            Some(conn) => conn,
            None => self.open("fresh.ferrous"),
        };
        let expected = outcome(fresh.execute(sql));
        assert_eq!(found, expected, "{sql}");
        if fresh.in_transaction() {
            self.fresh = Some(fresh);
        }
        let failed = found.starts_with("error");
        let model = outcome(self.model.execute(sql));
        let refused = model.starts_with("error");
        assert_eq!(refused, failed, "{sql}: {found}, {model}");
        match failed {
            true => self.refused += 1,
            false => self.fine += 1,
        }
    }

    fn check(&mut self) {
        let fresh = match self.fresh.take() {
            Some(conn) => conn,
            None => self.open("fresh.ferrous"),
        };
        for sql in [
            "SELECT * FROM items ORDER BY id",
            "SELECT * FROM things ORDER BY id",
            "SELECT * FROM notes ORDER BY id",
            "SELECT id FROM items WHERE amount = 5 ORDER BY id",
            "SELECT id FROM notes WHERE item = 4 ORDER BY id",
            "SELECT id, code FROM items WHERE code = 14",
        ] {
            let expected = rows(&fresh, sql);
            for (conn, _) in &self.programs {
                // One that has a transaction open sees more than the other.
                if fresh.in_transaction() == conn.in_transaction() {
                    assert_eq!(rows(conn, sql), expected, "{sql}");
                }
            }
            if let Ok(found) = self.model.query(sql) {
                assert_eq!(format!("{:?}", found.rows), expected, "{sql}");
            }
        }
        for (conn, _) in &self.programs {
            let found = conn.check_integrity().unwrap();
            assert!(found.problems.is_empty(), "{:?}", found.problems);
            conn.check_physical_integrity().unwrap();
        }
        if fresh.in_transaction() {
            self.fresh = Some(fresh);
        }
    }
}

#[test]
fn what_is_kept_is_what_there_is() {
    let seed = seed(0x6ef7);
    let mut rng = Rng::new(seed);
    println!("seed {seed}");
    let (mut fine, mut refused) = (0, 0);
    for _ in 0..rounds(3) {
        let mut all = All::new();
        let mut who = 0;
        let mut next = 0;
        for step in 0..1_200 {
            let open = all.programs[who].0.in_transaction();
            if !open && rng.one_in(6) {
                who = 1 - who;
            }
            let (conn, statements) = &mut all.programs[who];
            let (sql, found) = match rng.below(14) {
                0 => {
                    let sql = rng.pick(&CHANGES);
                    (sql.to_string(), outcome(conn.execute(sql)))
                }
                1 => {
                    let sql = match open {
                        true => rng.pick(&[
                            "COMMIT",
                            "ROLLBACK",
                            "SAVEPOINT a",
                            "ROLLBACK TO a",
                            "RELEASE a",
                        ]),
                        false => "BEGIN",
                    };
                    (sql.to_string(), outcome(conn.execute(sql)))
                }
                _ => {
                    let at = rng.below(PREPARED.len());
                    let (sql, text) = PREPARED[at];
                    // The keys are given in order most of the time, so that
                    // most rows have theirs for id.
                    let first = match sql.starts_with("INSERT INTO items") && !rng.one_in(5) {
                        true => {
                            next += 1;
                            next
                        }
                        false => 1 + rng.below(next as usize + 3) as i64,
                    };
                    let (second, written) = match text {
                        true => {
                            let word = format!("it's {}", rng.below(30));
                            (Param::from(word.as_str()), quote(&word))
                        }
                        false => {
                            let number = rng.below(45) as i64;
                            (Param::from(number), number.to_string())
                        }
                    };
                    let values = [Param::from(first), second];
                    let found = outcome(statements[at].execute_on(conn, values));
                    let sql = sql.replace("?1", &first.to_string());
                    (sql.replace("?2", &written), found)
                }
            };
            all.compare(&sql, &found);
            if step % 20 == 0 {
                all.check();
            }
        }
        if all.programs[who].0.in_transaction() {
            let found = outcome(all.programs[who].0.execute("COMMIT"));
            all.compare("COMMIT", &found);
        }
        all.check();
        fine += all.fine;
        refused += all.refused;
    }
    assert!(fine > 1_000 && refused > 200, "{fine} {refused}");
}

/// A row is looked for first where its id would be its key. A row that has
/// another key there is not it, and neither is one that is not there.
#[test]
fn a_row_is_found_by_its_key_whatever_its_id_is() {
    let mut conn = Database::in_memory().connect();
    for sql in [
        "CREATE TABLE t (k INTEGER PRIMARY KEY, v INTEGER)",
        // The ids are 1, 2, 3 and 4.
        "INSERT INTO t VALUES (2, 0), (1, 0), (3, 0), (9, 0)",
    ] {
        conn.execute(sql).unwrap();
    }
    let up = conn.prepare("UPDATE t SET v = v + 1 WHERE k = ?").unwrap();
    let mut add = |key: i64| match up.execute_on(&mut conn, [key]).unwrap() {
        Output::Affected { rows, .. } => rows,
        other => panic!("{other:?}"),
    };
    let keys = [3, 2, 1, 9, 4, 3, 0, -1, 5, i64::MAX, i64::MIN, 9];
    assert_eq!(keys.map(&mut add), [1, 1, 1, 1, 0, 1, 0, 0, 0, 0, 0, 1]);
    let left = rows(&conn, "SELECT k, v FROM t ORDER BY k");
    for sql in [
        "UPDATE t SET k = 4 WHERE k = 3",
        "INSERT INTO t VALUES (3, 10)",
        "DELETE FROM t WHERE k = 3 AND v = 2",
        "DELETE FROM t WHERE k = 3 AND v = 10",
        "DELETE FROM t WHERE k = 4 AND k = 3",
        "UPDATE t SET k = 3 WHERE k = 4",
    ] {
        conn.execute(sql).unwrap();
    }
    assert_eq!(rows(&conn, "SELECT k, v FROM t ORDER BY k"), left);
}

/// No statement leaves values that repeat in a unique index, but a program can
/// put one over them, so there may be files where they do. All the rows with a
/// value are changed.
#[test]
fn a_unique_index_of_values_that_repeat_hides_no_row() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    for sql in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, v INTEGER)",
        "INSERT INTO t VALUES (1, 'a', 0), (2, 'a', 0)",
    ] {
        db.execute(sql).unwrap();
    }
    let index = Index::new("t".to_string(), "name".to_string(), IndexType::BTree);
    let mut index = index.unique();
    index.rebuild(&db.tables["t"]);
    db.indexes.insert("names".to_string(), index);
    // With which it is saved.
    db.execute("INSERT INTO t VALUES (3, 'b', 0)").unwrap();
    drop(db);
    let mut conn = Database::open(dir.db_file()).unwrap().connect();
    let again = conn.execute("INSERT INTO t VALUES (4, 'b', 0)");
    again.expect_err("the index is unique in the file");
    conn.execute("DELETE FROM t WHERE name = 'a' AND v = 0")
        .unwrap();
    assert_eq!(
        rows(&conn, "SELECT id FROM t ORDER BY id"),
        "[[Some(Integer(3))]]"
    );
}
