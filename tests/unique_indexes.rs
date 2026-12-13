//! What a `CREATE UNIQUE INDEX` refuses. Each statement runs in both engines,
//! the one that keeps all in memory and the one that works on pages, and both
//! have to say the same of it and be left with the same rows.

mod common;

use std::collections::HashMap;

use common::{rounds, seed, Rng, TempDir};
use ferrous_db::{
    Connection, DataType, Database, EditedRow, Fault, FerrousDB, FerrousDBError, Index, IndexType,
    RowEdits, RowUpdate,
};

struct Both {
    memory: FerrousDB,
    paged: Connection,
}

fn told(result: Result<impl Sized, FerrousDBError>) -> Result<(), String> {
    result.map(|_| ()).map_err(|err| err.to_string())
}

impl Both {
    fn new(statements: &[&str]) -> Self {
        let mut both = Both {
            memory: FerrousDB::in_memory(),
            paged: Database::in_memory().connect(),
        };
        both.fine(statements);
        both
    }

    /// What each engine says of a statement: in memory, and in pages.
    fn each(&mut self, sql: &str) -> [Result<(), String>; 2] {
        [
            told(self.memory.execute(sql)),
            told(self.paged.execute(sql)),
        ]
    }

    /// What both engines say of a statement, which has to be the same.
    fn run(&mut self, sql: &str) -> Result<(), String> {
        let [memory, paged] = self.each(sql);
        assert_eq!(memory, paged, "{sql}: in memory, and in pages");
        self.check(sql);
        memory
    }

    fn fine(&mut self, statements: &[&str]) {
        for sql in statements {
            self.run(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
        }
    }

    /// Each statement fails because of the unique index of this name.
    fn refused(&mut self, index: &str, statements: &[&str]) {
        for sql in statements {
            let expected = format!("Constraint violation: UNIQUE constraint failed: {index}");
            assert_eq!(self.run(sql), Err(expected), "{sql}");
        }
    }

    /// Both have the same rows, and nothing is wrong with them.
    fn check(&self, after: &str) {
        for table in self.memory.tables.keys() {
            let sql = format!("SELECT rowid, * FROM {table} ORDER BY rowid");
            let memory = self.memory.query(&sql).unwrap().rows;
            assert_eq!(memory, self.paged.query(&sql).unwrap().rows, "{after}");
        }
        let memory = self.memory.check_integrity().problems;
        assert!(memory.is_empty(), "{after}: {memory:?}");
        let paged = self.paged.check_integrity().unwrap().problems;
        assert!(paged.is_empty(), "{after}: {paged:?}");
    }
}

#[test]
fn no_two_rows_have_the_same_in_a_unique_index() {
    let mut both = Both::new(&[
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER, v INTEGER)",
        "CREATE UNIQUE INDEX u ON t (n)",
        "INSERT INTO t VALUES (1, 10, 0), (2, 20, 0), (3, NULL, 0)",
    ]);
    both.refused(
        "u",
        &[
            "INSERT INTO t VALUES (4, 10, 0)",
            // Some of the rows are fine, and none is added.
            "INSERT INTO t VALUES (4, 40, 0), (5, 20, 0)",
            "INSERT INTO t VALUES (4, 40, 0), (5, 40, 0)",
            "INSERT INTO t SELECT id + 10, n, v FROM t",
            "UPDATE t SET n = 20 WHERE id = 1",
            "UPDATE t SET n = 5",
            "UPDATE t SET n = 10 WHERE n IS NULL",
        ],
    );
    both.fine(&[
        // NULL is like nothing else.
        "INSERT INTO t VALUES (4, NULL, 0), (5, NULL, 0)",
        "UPDATE t SET n = NULL WHERE id = 2",
        "UPDATE t SET n = 20 WHERE id = 2",
        // A row is not in the way of itself.
        "UPDATE t SET n = 10 WHERE id = 1",
        "UPDATE t SET v = 1",
        // Looked at when all of them are changed.
        "UPDATE t SET n = n + 10",
        "UPDATE t SET n = n - 10",
        "DELETE FROM t WHERE n = 10",
        "INSERT INTO t VALUES (1, 10, 0)",
    ]);
}

/// More rows than are moved one by one in an index.
#[test]
fn many_rows_at_once_are_looked_at_too() {
    let mut both = Both::new(&[
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)",
        "CREATE UNIQUE INDEX u ON t (n)",
    ]);
    let values: Vec<String> = (1..=300).map(|n| format!("({n}, {n})")).collect();
    both.fine(&[&format!("INSERT INTO t VALUES {}", values.join(", "))]);
    both.refused("u", &["UPDATE t SET n = n / 2", "UPDATE t SET n = n % 299"]);
    both.fine(&["UPDATE t SET n = 301 - n", "UPDATE t SET n = n * 2"]);
    both.refused("u", &["UPDATE t SET n = 2 WHERE n > 590"]);
}

#[test]
fn what_is_compared_is_what_the_index_is_on() {
    for (on, taken, free) in [
        // Both columns together, and none of them NULL.
        (
            "(a, b)",
            vec![
                "INSERT INTO t VALUES (9, 1, 'x')",
                "UPDATE t SET b = 'x' WHERE id = 2",
            ],
            vec![
                "INSERT INTO t VALUES (9, 2, 'x'), (10, NULL, 'x'), (11, NULL, 'x')",
                "INSERT INTO t VALUES (12, 1, NULL), (13, 1, NULL)",
                "UPDATE t SET a = NULL, b = 'x'",
            ],
        ),
        (
            "(a DESC, b)",
            vec!["INSERT INTO t VALUES (9, 1, 'x')"],
            vec!["INSERT INTO t VALUES (9, 1, NULL), (10, 1, NULL)"],
        ),
        (
            "(b DESC)",
            vec!["INSERT INTO t VALUES (9, 5, 'x')"],
            vec!["INSERT INTO t VALUES (9, 1, NULL), (10, 1, NULL)"],
        ),
        (
            "USING HASH (b)",
            vec!["INSERT INTO t VALUES (9, 5, 'x')"],
            vec!["INSERT INTO t VALUES (9, 1, NULL), (10, 1, NULL)"],
        ),
        (
            "(LOWER(b))",
            vec![
                "INSERT INTO t VALUES (9, 5, 'X')",
                "UPDATE t SET b = 'Y' WHERE id = 1",
            ],
            vec!["UPDATE t SET b = 'X' WHERE id = 1"],
        ),
        // The expression has a value where the column has none, so the rows
        // have the same with nothing written to the column.
        (
            "(COALESCE(b, 'none'))",
            vec![
                "INSERT INTO t VALUES (9, 5, NULL), (10, 5, NULL)",
                "INSERT INTO t (id) VALUES (9), (10)",
                "UPDATE t SET b = NULL",
            ],
            vec!["UPDATE t SET b = NULL WHERE id = 1"],
        ),
        // Only the rows that the condition is true for.
        (
            "(b) WHERE a > 0",
            vec![
                "INSERT INTO t VALUES (9, 5, 'x')",
                "UPDATE t SET b = 'x' WHERE id = 2",
            ],
            vec![
                "INSERT INTO t VALUES (9, 0, 'x'), (10, -1, 'x'), (11, NULL, 'x')",
                "UPDATE t SET a = 0, b = 'same'",
            ],
        ),
    ] {
        let mut both = Both::new(&[
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT)",
            "INSERT INTO t VALUES (1, 1, 'x'), (2, 1, 'y')",
            &format!("CREATE UNIQUE INDEX u ON t {on}"),
        ]);
        both.refused("u", &taken);
        both.fine(&free);
    }
}

/// A row comes into a partial index with a change of a column that is only in
/// the condition, even to NULL.
#[test]
fn a_row_that_comes_into_a_partial_index_is_compared() {
    let mut both = Both::new(&[
        "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT, gone INTEGER)",
        "CREATE UNIQUE INDEX u ON users (email) WHERE gone IS NULL",
        "INSERT INTO users VALUES (1, 'a', 5), (2, 'a', 6), (3, 'a', NULL)",
    ]);
    both.refused("u", &["UPDATE users SET gone = NULL WHERE id = 1"]);
    both.fine(&[
        "UPDATE users SET gone = 7 WHERE id = 3",
        "UPDATE users SET gone = NULL WHERE id = 1",
    ]);
    both.refused("u", &["UPDATE users SET gone = NULL"]);
}

#[test]
fn it_is_not_made_of_values_that_repeat() {
    let mut both = Both::new(&[
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT)",
        "INSERT INTO t VALUES (1, 1, 'x'), (2, 1, 'y'), (3, 3, 'X'), (4, NULL, 'z'), (5, NULL, 'w')",
    ]);
    both.refused(
        "u",
        &[
            "CREATE UNIQUE INDEX u ON t (a)",
            "CREATE UNIQUE INDEX IF NOT EXISTS u ON t (a DESC)",
            "CREATE UNIQUE INDEX u ON t USING HASH (a)",
            "CREATE UNIQUE INDEX u ON t (LOWER(b))",
            "CREATE UNIQUE INDEX u ON t (a) WHERE id < 3",
        ],
    );
    both.refused("t_a", &["CREATE UNIQUE INDEX ON t (a)"]);
    assert!(both.memory.indexes.is_empty(), "none was left behind");
    both.fine(&[
        "CREATE UNIQUE INDEX u ON t (a, b)",
        "CREATE UNIQUE INDEX u2 ON t (a) WHERE id > 1",
        "CREATE UNIQUE INDEX IF NOT EXISTS u ON t (a)",
        "DROP INDEX u2",
        "INSERT INTO t VALUES (6, 3, 'q')",
    ]);
}

/// A unique index says more than another on the same, and that one says nothing
/// more than it.
#[test]
fn it_can_be_made_where_there_is_one_that_is_not_unique() {
    let mut both = Both::new(&[
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)",
        "CREATE INDEX plain ON t (n)",
        "CREATE UNIQUE INDEX u ON t (n)",
        "INSERT INTO t VALUES (1, 1)",
    ]);
    both.refused("u", &["INSERT INTO t VALUES (2, 1)"]);
    let err = both.memory.execute("CREATE INDEX again ON t (n)");
    let err = err.unwrap_err().to_string();
    assert!(err.contains("already has an index"), "{err}");
    both.fine(&["DROP INDEX u", "INSERT INTO t VALUES (2, 1)"]);
}

#[test]
fn a_change_of_the_table_keeps_it() {
    let mut both = Both::new(&[
        "CREATE TABLE t (id INTEGER PRIMARY KEY, code TEXT, n INTEGER, \
         twice INTEGER AS (n * 2) STORED)",
        "CREATE UNIQUE INDEX codes ON t (code)",
        "CREATE UNIQUE INDEX doubles ON t (twice)",
        "CREATE UNIQUE INDEX pairs ON t (code, n) WHERE n > 0",
        "INSERT INTO t (id, code, n) VALUES (1, '7', 1), (2, '07', 2)",
    ]);
    // The values are other ones, and two of them the same.
    both.refused("codes", &["ALTER TABLE t MODIFY COLUMN code INTEGER"]);
    both.refused(
        "doubles",
        &["ALTER TABLE t MODIFY COLUMN twice INTEGER AS (n / 5) STORED"],
    );
    both.fine(&[
        "ALTER TABLE t RENAME TO things",
        "ALTER TABLE things RENAME COLUMN code TO label",
        "ALTER TABLE things ADD COLUMN more INTEGER DEFAULT 7",
        "ALTER TABLE things MODIFY COLUMN label TEXT NOT NULL FIRST",
    ]);
    both.refused(
        "codes",
        &["INSERT INTO things (id, label, n) VALUES (3, '7', 3)"],
    );
    both.refused("doubles", &["UPDATE things SET n = 2"]);
    both.fine(&[
        "UPDATE things SET label = 'other' WHERE id = 2",
        "ALTER TABLE things DROP COLUMN twice",
        "UPDATE things SET n = 2",
        "DROP TABLE things",
    ]);
}

#[test]
fn what_follows_a_change_is_looked_at_too() {
    let mut both = Both::new(&[
        "CREATE TABLE parents (id INTEGER PRIMARY KEY)",
        "CREATE TABLE children (id INTEGER PRIMARY KEY, \
         parent INTEGER REFERENCES parents (id) ON UPDATE CASCADE ON DELETE SET NULL, n INTEGER)",
        "CREATE UNIQUE INDEX one_each ON children (COALESCE(parent, 0))",
        "CREATE UNIQUE INDEX numbers ON children (n)",
        "INSERT INTO parents VALUES (1), (2), (3)",
        "INSERT INTO children VALUES (1, 1, 10), (2, 2, 20)",
        "CREATE TRIGGER copy AFTER INSERT ON parents BEGIN \
         INSERT INTO children VALUES (NEW.id, NEW.id, 10 * (NEW.id % 5)); END",
        "UPDATE parents SET id = 9 WHERE id = 1",
        "DELETE FROM parents WHERE id = 9",
    ]);
    // A second child is left with no parent.
    both.refused("one_each", &["DELETE FROM parents WHERE id = 2"]);
    // The trigger cannot add the child, so the parent is not added either.
    let sql = "INSERT INTO parents VALUES (7)";
    let err = both.run(sql).unwrap_err();
    assert!(
        err.contains("UNIQUE constraint failed: numbers"),
        "{sql}: {err}"
    );
    both.fine(&["INSERT INTO parents VALUES (8)"]);
}

#[test]
fn a_transaction_gives_it_back() {
    let mut both = Both::new(&[
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)",
        "CREATE UNIQUE INDEX u ON t (n)",
        "INSERT INTO t VALUES (1, 1)",
        "BEGIN",
        "DROP INDEX u",
        "CREATE INDEX u ON t (n)",
        "INSERT INTO t VALUES (2, 1)",
        "ROLLBACK",
    ]);
    both.refused("u", &["INSERT INTO t VALUES (2, 1)"]);
    both.fine(&["BEGIN", "INSERT INTO t VALUES (2, 2)"]);
    both.refused("u", &["INSERT INTO t VALUES (3, 2)"]);
    both.fine(&["INSERT INTO t VALUES (3, 3)", "COMMIT"]);
}

fn row(values: &[(&str, i64)]) -> HashMap<String, Option<DataType>> {
    let values = values.iter();
    values
        .map(|(column, value)| (column.to_string(), Some(DataType::Integer(*value))))
        .collect()
}

/// What the desktop app saves the changes of its grid with.
#[test]
fn rows_that_are_edited_together_are_looked_at_together() {
    let mut both = Both::new(&[
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER, v INTEGER)",
        "CREATE UNIQUE INDEX u ON t (n)",
        "INSERT INTO t VALUES (1, 1, 0), (2, 2, 0), (3, 3, 0)",
    ]);
    let update = |row_id: i64, n: i64| RowUpdate {
        row: row_id,
        values: row(&[("n", n)]),
    };
    let mut save = |edits: &RowEdits| {
        let memory = both.memory.edit_rows(&[("t", edits)]);
        let paged = both.paged.edit_rows(&[("t", edits)]);
        let error = |result: &Result<(), ferrous_db::EditError>| {
            result.as_ref().err().map(|err| err.to_string())
        };
        assert_eq!(error(&memory), error(&paged));
        both.check("edit_rows");
        memory.map_err(|err| (err.table, err.row, err.error.to_string()))
    };
    // They change places.
    let swap = RowEdits {
        updates: vec![update(1, 2), update(2, 1)],
        ..RowEdits::default()
    };
    save(&swap).unwrap();
    let violation = "Constraint violation: UNIQUE constraint failed: u";
    let fault = |row: EditedRow| Err((Some("t".to_string()), Some(row), violation.to_string()));
    let edits = RowEdits {
        updates: vec![update(2, 8), update(3, 2)],
        ..RowEdits::default()
    };
    assert_eq!(save(&edits), fault(EditedRow::Update(1)));
    let edits = RowEdits {
        inserts: vec![
            row(&[("id", 4), ("n", 4)]),
            row(&[("id", 5), ("n", 5)]),
            row(&[("id", 6), ("n", 3)]),
        ],
        ..RowEdits::default()
    };
    assert_eq!(save(&edits), fault(EditedRow::Insert(2)));
    // The one that had the value goes away in the same step.
    let edits = RowEdits {
        deletes: vec![3],
        ..edits
    };
    save(&edits).unwrap();
}

/// The text that the paged engine gives of each index, by name.
fn indexes_of(conn: &Connection) -> Vec<String> {
    let sql = "SELECT sql FROM sqlite_schema WHERE type = 'index' ORDER BY name";
    let rows = conn.query(sql).unwrap().rows;
    let texts = rows.into_iter().map(|row| match row.into_iter().next() {
        Some(Some(DataType::Text(text))) => text,
        other => panic!("{other:?}"),
    });
    texts.collect()
}

/// Whichever engine wrote the file, the other finds the index as unique as it
/// was made, and a plain one plain.
#[test]
fn it_is_unique_in_the_file() {
    let made = [
        "CREATE INDEX plain ON t (b)",
        "CREATE UNIQUE INDEX u_desc ON t (a DESC, b)",
        "CREATE UNIQUE INDEX u_hash ON t USING HASH (a)",
        "CREATE UNIQUE INDEX u_lower ON t (LOWER(b)) WHERE a > 5",
    ];
    for from_memory in [true, false] {
        let dir = TempDir::new();
        let path = dir.db_file();
        let first = [
            "CREATE TABLE t (a INTEGER, b TEXT)",
            "INSERT INTO t VALUES (1, 'x')",
        ];
        let statements = first.iter().chain(&made);
        if from_memory {
            let mut db = FerrousDB::open(&path).unwrap();
            statements.for_each(|sql| drop(db.execute(sql).unwrap()));
        } else {
            let mut conn = Database::open(&path).unwrap().connect();
            statements.for_each(|sql| drop(conn.execute(sql).unwrap()));
        }
        // One opens it and saves it after the other, more than once.
        for round in 0..2 {
            let mut db = FerrousDB::open(&path).unwrap();
            let err = db.execute("INSERT INTO t VALUES (1, 'z')").unwrap_err();
            assert!(err.to_string().ends_with("failed: u_hash"), "{err}");
            let add = format!("INSERT INTO t VALUES ({}, 'x')", 2 + 2 * round);
            db.execute(&add).unwrap();
            let mut texts: Vec<String> = db.indexes.iter().map(|(n, i)| i.to_sql(n)).collect();
            texts.sort_unstable();
            assert_eq!(texts, made);
            drop(db);
            let mut conn = Database::open(&path).unwrap().connect();
            let err = conn.execute("INSERT INTO t VALUES (1, 'z')").unwrap_err();
            assert!(err.to_string().ends_with("failed: u_hash"), "{err}");
            let add = format!("INSERT INTO t VALUES ({}, 'x')", 3 + 2 * round);
            conn.execute(&add).unwrap();
            conn.execute("VACUUM").unwrap();
            assert_eq!(indexes_of(&conn), made);
        }
    }
}

/// No statement leaves values that repeat in a unique index, but a program can
/// put one over them. The file is opened, with all its rows. What writes one of
/// those rows, or the table, is refused until they have other values.
#[test]
fn a_file_where_they_repeat_is_opened_and_told() {
    let dir = TempDir::new();
    let file = dir.db_file();
    let mut db = FerrousDB::open(&file).unwrap();
    for sql in [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, v INTEGER)",
        "INSERT INTO t VALUES (1, 'a', 0), (2, 'a', 0), (3, 'b', 0), (4, 'a', 0), (5, 'b', 0)",
    ] {
        db.execute(sql).unwrap();
    }
    let index = Index::new("t".to_string(), "name".to_string(), IndexType::BTree);
    let mut index = index.unique();
    index.rebuild(&db.tables["t"]);
    db.indexes.insert("names".to_string(), index);
    // With which it is saved.
    db.execute("INSERT INTO t VALUES (6, NULL, 0)").unwrap();
    drop(db);
    let copy = dir.path().join("copy.ferrous");
    std::fs::copy(&file, &copy).unwrap();

    let mut both = Both {
        memory: FerrousDB::open(&file).unwrap(),
        paged: Database::open(&copy).unwrap().connect(),
    };
    let found = both.memory.check_integrity();
    assert_eq!(found, both.paged.check_integrity().unwrap());
    let [problem] = found.problems.as_slice() else {
        panic!("{:?}", found.problems);
    };
    assert_eq!(problem.fault, Fault::RepeatedInIndex("names".to_string()));
    assert_eq!(problem.table.as_deref(), Some("t"));
    // All but the first that has each value.
    assert_eq!(
        (problem.count, problem.rows.as_slice()),
        (3, &[1, 3, 4][..])
    );
    for sql in [
        "INSERT INTO t VALUES (7, 'a', 0)",
        "UPDATE t SET v = 1 WHERE id = 1",
        "UPDATE t SET name = 'b' WHERE id = 1",
        "ALTER TABLE t ADD COLUMN more INTEGER",
    ] {
        let expected = Err("Constraint violation: UNIQUE constraint failed: names".to_string());
        assert_eq!(both.each(sql), [expected.clone(), expected], "{sql}");
    }
    for sql in [
        "INSERT INTO t VALUES (7, 'c', 0)",
        "UPDATE t SET v = 1 WHERE id > 5",
        "UPDATE t SET name = 'd', v = 1 WHERE id = 2",
        "DELETE FROM t WHERE id = 4",
        "UPDATE t SET name = NULL WHERE id = 5",
    ] {
        assert_eq!(both.each(sql), [Ok(()), Ok(())], "{sql}");
    }
    both.fine(&[
        "UPDATE t SET v = 1",
        "ALTER TABLE t ADD COLUMN more INTEGER",
    ]);
}

/// Random changes of a table with unique indexes of every kind.
#[test]
fn both_engines_refuse_the_same() {
    const INDEXES: [(&str, &str); 8] = [
        ("one", "(a)"),
        ("two", "(a, b)"),
        ("down", "(b DESC)"),
        ("both", "(c DESC, a)"),
        ("part", "(a) WHERE b > 2"),
        ("empty", "(c) WHERE a IS NULL"),
        ("made", "(COALESCE(a, b, -1))"),
        ("sum", "((a + b)) WHERE c <> 'x'"),
    ];
    let seed = seed(0x0517);
    let mut rng = Rng::new(seed);
    println!("seed {seed}");
    let (mut fine, mut refused) = (0, 0);
    for _ in 0..rounds(6) {
        let mut both =
            Both::new(&["CREATE TABLE t (id INTEGER PRIMARY KEY, a INT, b INT, c TEXT)"]);
        let mut next = 0;
        for _ in 0..120 {
            let number = |rng: &mut Rng| match rng.below(9) {
                0 => "NULL".to_string(),
                n => n.to_string(),
            };
            let word = |rng: &mut Rng| rng.pick(&["NULL", "'x'", "'y'", "'z'", "'X'"]);
            let sql = match rng.below(12) {
                0 | 1 => {
                    let (name, on) = rng.pick(&INDEXES);
                    format!("CREATE UNIQUE INDEX {name} ON t {on}")
                }
                2 => format!("DROP INDEX {}", rng.pick(&INDEXES).0),
                3 => format!("DELETE FROM t WHERE a = {}", rng.below(9)),
                4 => format!(
                    "UPDATE t SET a = {} WHERE id = {}",
                    number(&mut rng),
                    rng.below(9)
                ),
                5 => format!("UPDATE t SET b = NULL WHERE a = {}", rng.below(9)),
                6 => format!(
                    "UPDATE t SET c = {} WHERE b = {}",
                    word(&mut rng),
                    rng.below(9)
                ),
                7 => rng
                    .pick(&[
                        "UPDATE t SET a = a + 1",
                        "UPDATE t SET b = a",
                        "UPDATE t SET a = b",
                    ])
                    .to_string(),
                _ => {
                    let mut rows = Vec::new();
                    for _ in 0..1 + rng.below(3) {
                        next += 1;
                        let (a, b, c) = (number(&mut rng), number(&mut rng), word(&mut rng));
                        rows.push(format!("({next}, {a}, {b}, {c})"));
                    }
                    format!("INSERT INTO t VALUES {}", rows.join(", "))
                }
            };
            // Of two indexes that have the same, each engine tells the one that
            // it looks at first.
            let [memory, paged] = both.each(&sql).map(|said| {
                said.map_err(|err| match err.split_once("UNIQUE constraint failed: ") {
                    Some(_) => "UNIQUE".to_string(),
                    None => err,
                })
            });
            assert_eq!(memory, paged, "{sql}: in memory, and in pages");
            both.check(&sql);
            match memory {
                Ok(()) => fine += 1,
                Err(err) => refused += usize::from(err == "UNIQUE"),
            }
        }
    }
    assert!(fine > 200 && refused > 100, "{fine} {refused}");
}
