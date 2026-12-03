//! End-to-end checks of the statements that change the database: INSERT,
//! UPDATE, DELETE, DROP, CREATE INDEX and transactions.

use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, Write},
    panic::{catch_unwind, AssertUnwindSafe},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

use ferrous_db::{DataType, FerrousDB, FerrousDBError, IndexType, Output, Table};

/// A directory of its own for one test, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ferrous_db-statements-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn db_file(&self) -> PathBuf {
        self.0.join("data.ferrous")
    }

    fn open(&self) -> FerrousDB {
        FerrousDB::open(self.db_file()).unwrap()
    }

    /// Makes every save fail, or no longer.
    fn block_saving(&self, block: bool) {
        let temporary = self.0.join("data.ferrous.tmp");
        if block {
            fs::create_dir(temporary).unwrap();
        } else {
            fs::remove_dir(temporary).unwrap();
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(db: &mut FerrousDB, statements: &[&str]) {
    for statement in statements {
        db.execute_sql(statement)
            .unwrap_or_else(|err| panic!("{}: {}", statement, err));
    }
}

fn db_with(statements: &[&str]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    run(&mut db, statements);
    db
}

/// Runs statements that have to be refused without changing anything, each
/// with an error that mentions something.
fn refused(db: &mut FerrousDB, statements: &[(&str, &str)]) {
    for (statement, expected) in statements {
        let before = db.clone();
        let err = match db.execute_sql(statement) {
            Ok(message) => panic!("{} was accepted: {}", statement, message),
            Err(err) => err.to_string(),
        };
        assert!(
            err.contains(expected),
            "{}: \"{}\" does not mention \"{}\"",
            statement,
            err,
            expected
        );
        assert!(*db == before, "{} changed the database", statement);
        check_indexes(db);
    }
}

/// The values of some columns, in row order, with "NULL" for a missing one.
fn rows(db: &FerrousDB, table: &str, columns: &[&str]) -> Vec<String> {
    db.tables[table]
        .rows
        .iter()
        .map(|row| {
            let values: Vec<String> = columns
                .iter()
                .map(|column| match db.tables[table].value(row, column) {
                    Some(value) => value.get_value(),
                    None => "NULL".to_string(),
                })
                .collect();
            values.join(" ")
        })
        .collect()
}

/// Checks that every index holds exactly what its table does.
fn check_indexes(db: &FerrousDB) {
    for (name, index) in &db.indexes {
        let mut rebuilt = index.clone();
        rebuilt.rebuild(&db.tables[index.table_name()]);
        assert!(*index == rebuilt, "index {} is out of step", name);
    }
}

fn int(value: i64) -> DataType {
    DataType::Integer(value)
}

fn values(pairs: &[(&str, DataType)]) -> HashMap<String, DataType> {
    pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// INSERT
// ---------------------------------------------------------------------------

#[test]
fn insert_takes_many_rows_and_no_list_of_columns() {
    let mut db = db_with(&["CREATE TABLE t (a INT, b TEXT, c BOOLEAN)"]);

    let one = db.execute_sql("INSERT INTO t VALUES (1, 'x', true)");
    assert_eq!(one.unwrap(), "Data inserted into table 't' successfully");
    let many = db.execute_sql("INSERT INTO t (b, a) VALUES ('y', 2), ('z', NULL), (NULL, NULL)");
    assert_eq!(many.unwrap(), "3 row(s) inserted into table 't'");
    run(
        &mut db,
        &["INSERT INTO t VALUES (NULL, 'w', false), (5, null, NULL)"],
    );

    assert_eq!(
        rows(&db, "t", &["a", "b", "c"]),
        [
            "1 x true",
            "2 y NULL",
            "NULL z NULL",
            "NULL NULL NULL",
            "NULL w false",
            "5 NULL NULL",
        ]
    );
    // NULL is the same as leaving the column out.
    assert_eq!(db.tables["t"].rows[3].values, [None, None, None]);
    let nulls = db.execute_sql("DELETE FROM t WHERE a IS NULL");
    assert_eq!(nulls.unwrap(), "3 row(s) deleted from table 't'");
}

#[test]
fn the_number_of_rows_is_part_of_the_outcome() {
    let mut db = db_with(&["CREATE TABLE t (a INT)"]);
    let mut affected = |sql: &str| match db.execute(sql).unwrap() {
        Output::Affected { rows, .. } => Some(rows),
        Output::Done(_) => None,
        Output::Rows(_) => panic!("{} returned rows", sql),
    };
    for (sql, rows) in [
        ("BEGIN", None),
        ("INSERT INTO t VALUES (1), (2), (NULL)", Some(3)),
        ("UPDATE t SET a = NULL WHERE a > 1", Some(1)),
        ("DELETE FROM t WHERE a IS NULL", Some(2)),
        ("COMMIT", None),
        ("CREATE INDEX ON t (a)", None),
        ("DROP TABLE t", None),
    ] {
        assert_eq!(affected(sql), rows, "{}", sql);
    }
}

#[test]
fn an_insert_with_one_bad_row_inserts_none() {
    let mut db = db_with(&[
        "CREATE TABLE t (id INT PRIMARY KEY, u TEXT UNIQUE, n INT NOT NULL, c INT CHECK (c > 0))",
        "CREATE INDEX ON t (n)",
        "CREATE INDEX ON t (u)",
        "INSERT INTO t VALUES (1, 'a', 10, 1)",
    ]);
    refused(
        &mut db,
        &[
            // Types, columns and how many values there are.
            (
                "INSERT INTO t VALUES (2, 'b', 2, 1), (3, 'c', 'x', 1)",
                "'n'",
            ),
            ("INSERT INTO t VALUES (2, 'b', 2, 1), (3, 3, 3, 1)", "'u'"),
            (
                "INSERT INTO t VALUES (2, 'b', 2, 1), (3, 'c', 3)",
                "has 4 columns but a row has 3",
            ),
            (
                "INSERT INTO t VALUES (2, 'b', 2, 1, 1)",
                "has 4 columns but a row has 5",
            ),
            (
                "INSERT INTO t (id, n) VALUES (2, 2), (3)",
                "2 columns but 1 values",
            ),
            ("INSERT INTO t (id, n, x) VALUES (2, 2, 2)", "'x'"),
            // Nothing of a NULL is kept, but the column has to exist.
            ("INSERT INTO t (id, n, x) VALUES (2, 2, NULL)", "'x'"),
            ("INSERT INTO missing VALUES (1)", "'missing'"),
            ("INSERT INTO missing VALUES (NULL)", "'missing'"),
            // Constraints, with the rows there are and among the new ones.
            (
                "INSERT INTO t VALUES (2, 'b', 2, 1), (1, 'c', 3, 1)",
                "PRIMARY KEY",
            ),
            (
                "INSERT INTO t VALUES (2, 'b', 2, 1), (2, 'c', 3, 1)",
                "PRIMARY KEY",
            ),
            (
                "INSERT INTO t VALUES (2, 'b', 2, 1), (NULL, 'c', 3, 1)",
                "PRIMARY KEY",
            ),
            (
                "INSERT INTO t VALUES (2, 'b', 2, 1), (3, 'a', 3, 1)",
                "UNIQUE",
            ),
            (
                "INSERT INTO t VALUES (2, 'b', 2, 1), (3, 'b', 3, 1)",
                "UNIQUE",
            ),
            (
                "INSERT INTO t VALUES (2, 'b', 2, 1), (3, 'c', NULL, 1)",
                "NOT NULL",
            ),
            ("INSERT INTO t (id, u) VALUES (2, 'b')", "NOT NULL"),
            (
                "INSERT INTO t VALUES (2, 'b', 2, 1), (3, 'c', 3, 0)",
                "CHECK",
            ),
        ],
    );

    // Several NULLs are not a repeated value.
    run(
        &mut db,
        &["INSERT INTO t VALUES (2, NULL, 2, NULL), (3, NULL, 2, 5)"],
    );
    assert_eq!(
        rows(&db, "t", &["id", "u", "n", "c"]),
        ["1 a 10 1", "2 NULL 2 NULL", "3 NULL 2 5"]
    );
    check_indexes(&db);
}

#[test]
fn the_rows_of_an_insert_can_reference_one_another_in_any_order() {
    let mut db = db_with(&[
        "CREATE TABLE people (id INT PRIMARY KEY, boss INT REFERENCES people (id))",
        "INSERT INTO people VALUES (1, 3), (2, 1), (3, NULL), (4, 4)",
    ]);
    refused(
        &mut db,
        &[
            ("INSERT INTO people VALUES (5, 6), (6, 7)", "FOREIGN KEY"),
            ("INSERT INTO people VALUES (5, 9)", "FOREIGN KEY"),
        ],
    );
    run(&mut db, &["INSERT INTO people VALUES (5, 6), (6, 5)"]);
    assert_eq!(
        rows(&db, "people", &["id", "boss"]),
        ["1 3", "2 1", "3 NULL", "4 4", "5 6", "6 5"]
    );
}

#[test]
fn the_word_trigger_is_a_name_like_any_other() {
    let mut db = FerrousDB::in_memory();
    for sql in [
        "CREATE TABLE trigger (begin INT)",
        "INSERT INTO trigger VALUES (1)",
        "CREATE INDEX trigger ON trigger (begin)",
        "DROP TABLE trigger",
    ] {
        db.execute_sql(sql).unwrap();
    }
}

/// Each of these was once carried out as if the clause were not there.
#[test]
fn clauses_that_cannot_be_honoured_are_refused() {
    let mut db = db_with(&[
        "CREATE TABLE t (a INT PRIMARY KEY, b INT)",
        "CREATE TABLE u (a INT)",
        "CREATE INDEX ON t (b)",
        "INSERT INTO t VALUES (1, 10), (2, 20)",
        "INSERT INTO u VALUES (1)",
    ]);
    refused(
        &mut db,
        &[
            ("DELETE FROM t USING u WHERE a = 1", "USING"),
            ("DELETE FROM t WHERE a = 1 RETURNING a", "RETURNING"),
            // The parser takes the word for an alias.
            ("DELETE FROM t RETURNING a", "found: a"),
            ("DELETE FROM t RETURNING", "alias"),
            ("DELETE FROM t LIMIT 1", "LIMIT"),
            ("DELETE FROM t ORDER BY a", "ORDER BY"),
            ("DELETE FROM t ORDER BY a LIMIT 1", "ORDER BY"),
            ("DELETE FROM t JOIN u ON true", "JOIN"),
            ("DELETE FROM t, u", "exactly one table"),
            ("DELETE FROM t AS x", "alias"),
            ("DELETE FROM t END WHERE a = 1", "END"),
            ("UPDATE t SET b = 1 FROM u WHERE a = 1", "FROM"),
            ("UPDATE t SET b = 1 RETURNING a", "RETURNING"),
            ("UPDATE t JOIN u ON true SET b = 1", "JOIN"),
            ("UPDATE t SET b = 1 LIMIT 1", "LIMIT"),
            ("UPDATE t SET b = 1 END WHERE a = 1", "END"),
            ("INSERT INTO t VALUES (3, 3), (4, 4) LIMIT 1", "LIMIT"),
            (
                "INSERT INTO t VALUES (3, 3) ON CONFLICT DO NOTHING",
                "ON CONFLICT",
            ),
            (
                "INSERT INTO t VALUES (1, 3) ON CONFLICT (a) DO UPDATE SET b = 3",
                "ON CONFLICT",
            ),
            ("INSERT INTO t VALUES (3, 3) RETURNING a", "RETURNING"),
            ("INSERT OVERWRITE t VALUES (3, 3)", "OVERWRITE"),
            ("INSERT OVERWRITE TABLE t VALUES (3, 3)", "OVERWRITE"),
            ("REPLACE INTO t VALUES (1, 3)", "REPLACE"),
            ("INSERT OR REPLACE INTO t VALUES (1, 3)", "REPLACE"),
            ("INSERT INTO LOCAL t VALUES (3, 3)", "LOCAL"),
            ("INSERT LOCAL t VALUES (3, 3)", "LOCAL"),
            ("INSERT INTO t SELECT a, a FROM u FOR UPDATE", "FOR UPDATE"),
            ("INSERT INTO t (a) VALUES (DEFAULT + 1)", "DEFAULT"),
            ("INSERT INTO t (a) DEFAULT VALUES", "DEFAULT"),
            (
                "CREATE TEMPORARY INDEX x ON u (a)",
                "between CREATE and INDEX",
            ),
            ("DROP TABLE u CASCADE", "CASCADE"),
        ],
    );
}

#[test]
fn the_api_inserts_many_rows_or_none() {
    let mut db = db_with(&[
        "CREATE TABLE t (id INT PRIMARY KEY, n INT)",
        "CREATE INDEX ON t (n)",
    ]);
    let row = |id, n| values(&[("id", int(id)), ("n", int(n))]);

    db.insert_into("t", row(1, 10)).unwrap();
    let count = db.insert_many("t", vec![row(2, 20), values(&[("id", int(3))])]);
    assert_eq!(count.unwrap(), 2);
    assert_eq!(db.insert_many("t", Vec::new()).unwrap(), 0);

    let before = db.clone();
    assert!(matches!(
        db.insert_many("t", vec![row(4, 40), row(1, 10)]),
        Err(FerrousDBError::ConstraintViolation(_))
    ));
    assert!(matches!(
        db.insert_many("t", vec![row(4, 40), values(&[("x", int(1))])]),
        Err(FerrousDBError::ColumnNotFound(column)) if column == "x"
    ));
    assert!(matches!(
        db.insert_many("missing", Vec::new()),
        Err(FerrousDBError::TableNotFound(_))
    ));
    assert!(db == before);
    assert_eq!(rows(&db, "t", &["id", "n"]), ["1 10", "2 20", "3 NULL"]);
    check_indexes(&db);
}

// ---------------------------------------------------------------------------
// UPDATE
// ---------------------------------------------------------------------------

#[test]
fn update_can_set_columns_to_null() {
    let mut db = db_with(&[
        "CREATE TABLE teams (id INT PRIMARY KEY, code TEXT UNIQUE)",
        "CREATE TABLE players (id INT PRIMARY KEY, team INT REFERENCES teams (id), \
         code TEXT REFERENCES teams (code), age INT NOT NULL, spare INT CHECK (spare > 0))",
        "CREATE INDEX ON players (team)",
        "CREATE INDEX ON teams (code)",
        "INSERT INTO teams VALUES (1, 'R'), (2, 'B'), (3, NULL)",
        "INSERT INTO players VALUES (1, 1, 'R', 20, 1), (2, 2, 'R', 30, 2), (3, 2, NULL, 40, 3)",
    ]);
    refused(
        &mut db,
        &[
            ("UPDATE players SET age = NULL WHERE id = 1", "NOT NULL"),
            ("UPDATE players SET id = NULL", "PRIMARY KEY"),
            ("UPDATE players SET height = NULL", "'height'"),
            ("UPDATE players SET height = NULL WHERE id = 99", "'height'"),
            ("UPDATE players SET spare = NULL, age = 'x'", "'age'"),
            // Somebody still points to R.
            ("UPDATE teams SET code = NULL", "FOREIGN KEY"),
            ("UPDATE teams SET code = NULL WHERE id = 1", "FOREIGN KEY"),
        ],
    );

    let updated = db.execute_sql("UPDATE players SET team = NULL, spare = 9 WHERE team = 2");
    assert_eq!(updated.unwrap(), "2 row(s) updated in table 'players'");
    run(
        &mut db,
        &[
            "UPDATE players SET spare = NULL WHERE id = 3",
            "UPDATE teams SET code = NULL WHERE id = 2",
        ],
    );

    assert_eq!(
        rows(&db, "players", &["id", "team", "spare"]),
        ["1 1 1", "2 NULL 9", "3 NULL NULL"]
    );
    assert_eq!(rows(&db, "teams", &["code"]), ["R", "NULL", "NULL"]);
    let index = &db.indexes["players_team"];
    assert_eq!(index.find(&int(2)), None);
    assert_eq!(index.find(&int(1)), Some(&vec![0]));
    check_indexes(&db);

    // And back from NULL, by the API.
    let assignments = HashMap::from([
        ("team".to_string(), Some(int(2))),
        ("spare".to_string(), None),
    ]);
    let updated = db.update_values("players", assignments, Some("team IS NULL".to_string()));
    assert_eq!(updated.unwrap(), 2);
    assert_eq!(db.indexes["players_team"].find(&int(2)), Some(&vec![1, 2]));
    check_indexes(&db);
}

#[test]
fn updating_few_or_many_rows_keeps_the_indexes() {
    const ROWS: i64 = 1000;
    let mut db = db_with(&[
        "CREATE TABLE t (id INT, kind INT, other INT)",
        "CREATE INDEX ON t (kind)",
        "CREATE INDEX ON t (id)",
    ]);
    let row = |id| values(&[("id", int(id)), ("kind", int(id % 2)), ("other", int(1))]);
    db.insert_many("t", (0..ROWS).map(row).collect()).unwrap();

    for (statement, count) in [
        ("UPDATE t SET kind = 2 WHERE kind = 1", ROWS / 2),
        ("UPDATE t SET kind = 1", ROWS),
        ("UPDATE t SET kind = NULL", ROWS),
        ("UPDATE t SET kind = 7, other = 3", ROWS),
        // Around the number of rows from which an index is built again.
        ("UPDATE t SET kind = 8 WHERE id < 64", 64),
        ("UPDATE t SET kind = 9 WHERE id < 65", 65),
        ("UPDATE t SET kind = NULL WHERE id >= 10 AND id < 20", 10),
        ("UPDATE t SET id = 1, kind = 5 WHERE kind IS NULL", 10),
    ] {
        let updated = db.execute_sql(statement).unwrap();
        assert_eq!(updated, format!("{} row(s) updated in table 't'", count));
        check_indexes(&db);
    }
    let found = |value| db.indexes["t_kind"].find(&int(value)).map(Vec::len);
    assert_eq!(found(9), Some(55));
    assert_eq!(found(5), Some(10));
}

// ---------------------------------------------------------------------------
// Tables and indexes
// ---------------------------------------------------------------------------

#[test]
fn drop_table_takes_its_indexes_and_refuses_to_leave_references_behind() {
    let mut db = db_with(&[
        "CREATE TABLE teams (id INT PRIMARY KEY)",
        "CREATE TABLE players (team INT REFERENCES teams (id))",
        "CREATE TABLE people (id INT UNIQUE, boss INT REFERENCES people (id))",
        "INSERT INTO people VALUES (1, 1)",
        "CREATE INDEX ON teams (id)",
        "CREATE INDEX ON players (team)",
        "CREATE INDEX bosses ON people (boss)",
    ]);
    refused(
        &mut db,
        &[
            // Even with no rows that reference it.
            ("DROP TABLE teams", "players.team"),
            ("DROP TABLE IF EXISTS teams", "players.team"),
            ("DROP TABLE missing", "'missing' not found"),
            ("DROP INDEX missing", "'missing' not found"),
            ("DROP TABLE teams, players", "several names"),
        ],
    );
    let before = db.clone();
    for statement in [
        "DROP TABLE IF EXISTS missing",
        "DROP INDEX IF EXISTS missing",
    ] {
        assert!(db.execute_sql(statement).unwrap().contains("not exist"));
    }
    assert!(db == before);

    let dropped = db.execute_sql("DROP TABLE people");
    assert_eq!(dropped.unwrap(), "Table 'people' dropped");
    run(&mut db, &["DROP TABLE players", "DROP TABLE teams"]);
    assert!(db.tables.is_empty());
    assert!(db.indexes.is_empty());

    // The name is free again, and the new table has nothing of the old one.
    run(
        &mut db,
        &[
            "CREATE TABLE people (name TEXT)",
            "INSERT INTO people VALUES ('a')",
        ],
    );
    assert!(db.drop_table("people").is_ok());
    assert!(matches!(
        db.drop_table("people"),
        Err(FerrousDBError::TableNotFound(_))
    ));
}

#[test]
fn create_table_if_not_exists_leaves_an_existing_table_alone() {
    let mut db = db_with(&[
        "CREATE TABLE IF NOT EXISTS t (a INT)",
        "INSERT INTO t VALUES (1)",
    ]);
    let before = db.clone();
    let message = db.execute_sql("CREATE TABLE IF NOT EXISTS t (b TEXT)");
    assert_eq!(message.unwrap(), "Table 't' already exists");
    assert!(db == before);
    refused(
        &mut db,
        &[
            ("CREATE TABLE t (b TEXT)", "already exists"),
            ("CREATE TABLE IF NOT EXISTS u (b DATE)", "DATE"),
            ("CREATE TABLE IF NOT EXISTS u (b INT DEFAULT b)", "b"),
        ],
    );
}

#[test]
fn indexes_of_different_tables_never_mix_even_with_names_that_collide() {
    let mut db = db_with(&[
        "CREATE TABLE a (b_c INT, x INT)",
        "CREATE TABLE a_b (c INT, x INT)",
        "INSERT INTO a VALUES (1, 1), (2, 2)",
        "INSERT INTO a_b VALUES (2, 1), (1, 2), (3, 3)",
    ]);
    db.create_index("a", "b_c", IndexType::Hash).unwrap();
    db.create_index("a_b", "c", IndexType::BTree).unwrap();
    assert_eq!(db.indexes.len(), 2);
    let on = |db: &FerrousDB, table: &str, value: i64| {
        let mut found = db
            .indexes
            .values()
            .filter(|index| index.table_name() == table);
        let index = found.next().unwrap();
        assert!(found.next().is_none());
        index.find(&int(value)).cloned().unwrap_or_default()
    };

    run(
        &mut db,
        &[
            "INSERT INTO a VALUES (7, 3)",
            "INSERT INTO a_b VALUES (8, 4)",
            "UPDATE a SET b_c = 9 WHERE x = 1",
            "UPDATE a_b SET c = 10 WHERE x = 1",
            "DELETE FROM a WHERE x = 2",
        ],
    );
    check_indexes(&db);
    assert_eq!(on(&db, "a", 9), [0]);
    assert_eq!(on(&db, "a", 7), [1]);
    assert_eq!(on(&db, "a", 8), [] as [usize; 0]);
    assert_eq!(on(&db, "a_b", 10), [0]);
    assert_eq!(on(&db, "a_b", 8), [3]);
    assert_eq!(on(&db, "a_b", 7), [] as [usize; 0]);

    run(&mut db, &["DROP TABLE a"]);
    assert_eq!(db.indexes.len(), 1);
    check_indexes(&db);
}

/// The name an index is under is not what ties it to its table.
#[test]
fn an_index_works_whatever_its_name() {
    let mut db = db_with(&[
        "CREATE TABLE t (a INT, b INT)",
        "CREATE TABLE u (a INT)",
        "CREATE INDEX u_a ON t (a)",
        "CREATE INDEX t_b ON u (a)",
        "INSERT INTO t VALUES (1, 10), (2, 20)",
        "INSERT INTO u VALUES (5)",
        "UPDATE t SET a = 3, b = 30 WHERE a = 2",
    ]);
    check_indexes(&db);
    assert_eq!(db.indexes["u_a"].find(&int(3)), Some(&vec![1]));
    // The name that would have been given is taken, so another one is.
    let created = db.execute_sql("CREATE INDEX ON t (b)").unwrap();
    assert_eq!(created, "Index 't_b_2' created on t.b");
    check_indexes(&db);
    assert_eq!(db.indexes["t_b_2"].find(&int(30)), Some(&vec![1]));
}

#[test]
fn indexes_are_created_and_dropped_by_name_and_never_replaced() {
    let mut db = db_with(&[
        "CREATE TABLE t (a INT, b TEXT)",
        "INSERT INTO t VALUES (1, 'x'), (1, 'y'), (NULL, 'z')",
    ]);
    let created = db.execute_sql("CREATE INDEX by_a ON t (a)");
    assert_eq!(created.unwrap(), "Index 'by_a' created on t.a");
    run(&mut db, &["CREATE INDEX by_b ON t USING HASH (b)"]);
    assert_eq!(db.indexes["by_a"].find(&int(1)), Some(&vec![0, 1]));
    assert!(db.indexes["by_a"].iter_ordered().is_some());
    assert!(db.indexes["by_b"].iter_ordered().is_none());

    refused(
        &mut db,
        &[
            ("CREATE INDEX by_a ON t (b)", "already exists"),
            (
                "CREATE INDEX other ON t (a)",
                "already has an index, 'by_a'",
            ),
            ("CREATE INDEX ON t USING HASH (a)", "already has an index"),
            (
                "CREATE INDEX IF NOT EXISTS other ON t (a)",
                "already has an index",
            ),
            ("CREATE INDEX x ON t (c)", "'c'"),
            ("CREATE INDEX x ON missing (a)", "'missing'"),
            ("CREATE UNIQUE INDEX x ON t (a)", "UNIQUE"),
        ],
    );
    let before = db.clone();
    for index_type in [IndexType::Hash, IndexType::BTree] {
        assert!(db.create_index("t", "a", index_type).is_err());
        assert!(db.create_named_index("z", "t", "a", index_type).is_err());
    }
    let kept = db.execute_sql("CREATE INDEX IF NOT EXISTS by_a ON t (a)");
    assert_eq!(kept.unwrap(), "Index 'by_a' already exists");
    assert!(db == before);

    run(
        &mut db,
        &["DROP INDEX by_a", "INSERT INTO t VALUES (2, 'w')"],
    );
    assert!(!db.indexes.contains_key("by_a"));
    run(&mut db, &["CREATE INDEX by_a ON t USING hash (a)"]);
    assert!(db.indexes["by_a"].iter_ordered().is_none());
    check_indexes(&db);
    assert!(matches!(
        db.drop_index("missing"),
        Err(FerrousDBError::IndexNotFound(name)) if name == "missing"
    ));
}

/// Before the fix, a file could be saved with an index that holds rows of
/// another table.
#[test]
fn an_index_that_was_saved_wrong_is_right_once_opened() {
    let dir = TempDir::new();
    let mut db = dir.open();
    run(
        &mut db,
        &[
            "CREATE TABLE t (a INT)",
            "CREATE INDEX ON t (a)",
            "INSERT INTO t VALUES (1), (2)",
        ],
    );
    let index = db.indexes.get_mut("t_a").unwrap();
    index.insert(int(99), 0);
    index.remove(&int(2), 1);
    run(&mut db, &["CREATE TABLE u (a INT)"]);
    drop(db);

    let db = dir.open();
    check_indexes(&db);
    assert_eq!(db.indexes["t_a"].find(&int(99)), None);
}

// ---------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------

#[test]
fn the_quotes_around_a_name_are_not_part_of_it() {
    let mut db = db_with(&[
        "CREATE TABLE \"plain\" (\"plain\" INT PRIMARY KEY, `b` INT)",
        "CREATE TABLE child (up INT, FOREIGN KEY (\"up\") REFERENCES `plain` (\"plain\"))",
        "INSERT INTO plain VALUES (1, 10)",
        "INSERT INTO \"plain\" (\"plain\", `b`) VALUES (2, 20)",
        "INSERT INTO `plain` (b, plain) VALUES (30, 3)",
        "INSERT INTO \"child\" VALUES (1)",
        "CREATE INDEX \"by b\" ON \"plain\" (\"b\")",
        "CREATE INDEX ON `plain` (plain)",
        "UPDATE \"plain\" SET \"plain\" = 5 WHERE \"plain\" = 2",
        "UPDATE `plain` SET `b` = NULL WHERE `plain` = 3",
        "DELETE FROM \"plain\" WHERE plain = 5 AND \"b\" = 20",
        "CREATE TABLE IF NOT EXISTS `plain` (x INT)",
    ]);
    let mut names: Vec<&String> = db.tables.keys().chain(db.indexes.keys()).collect();
    names.sort();
    assert_eq!(names, ["by b", "child", "plain", "plain_plain"]);
    assert_eq!(rows(&db, "plain", &["plain", "b"]), ["1 10", "3 NULL"]);
    check_indexes(&db);
    for table in ["plain", "\"plain\"", "`plain`"] {
        let found = db.query(&format!("SELECT \"plain\" FROM {} ORDER BY plain", table));
        let found: Vec<_> = found.unwrap().rows.into_iter().flatten().collect();
        assert_eq!(found, [Some(int(1)), Some(int(3))]);
    }

    refused(
        &mut db,
        &[
            ("CREATE TABLE `plain` (x INT)", "'plain' already exists"),
            ("INSERT INTO \"plain\" VALUES (1, 1)", "PRIMARY KEY"),
            ("INSERT INTO \"Plain\" VALUES (9, 9)", "'Plain' not found"),
            ("UPDATE \"plain\" SET \"x\" = 1", "'x'"),
            ("DROP TABLE \"plain\"", "child.up"),
            ("DROP INDEX \"by c\"", "'by c'"),
            // Nothing could name it later.
            ("CREATE TABLE \"\" (a INT)", "need a name"),
            ("CREATE TABLE d (a INT, \"\" INT)", "need a name"),
            ("CREATE INDEX `` ON plain (b)", "needs a name"),
        ],
    );
    run(
        &mut db,
        &[
            "DROP INDEX `by b`",
            "DELETE FROM `child`",
            "DROP TABLE `child`",
            "DROP TABLE \"plain\"",
        ],
    );
    assert!(db.tables.is_empty() && db.indexes.is_empty());
}

/// There is one database, with no schemas and nothing attached. SQLite reads
/// `main.t` as the table `t` of the database `main`, and earlier versions took
/// it for a table called "main.t". It is refused wherever a name is; a dot in
/// quotes is part of a name.
#[test]
fn a_name_with_a_schema_is_refused_in_every_statement() {
    let dir = TempDir::new();
    let mut db = dir.open();
    run(
        &mut db,
        &[
            "CREATE TABLE t (a INT PRIMARY KEY)",
            "CREATE TABLE \"main.t\" (a INT)",
            "INSERT INTO t VALUES (1)",
            "INSERT INTO \"main.t\" VALUES (2)",
            "CREATE INDEX i ON t (a)",
            "CREATE VIEW \"main.w\" AS \
             SELECT a ISNULL AS ISNULL, a NOTNULL AS NOTNULL FROM \"main.t\"",
            "CREATE TRIGGER g AFTER UPDATE ON t BEGIN DELETE FROM \"main.t\"; END",
        ],
    );
    let on_disk = || fs::read(dir.db_file()).unwrap();
    let saved = on_disk();
    refused(
        &mut db,
        &[
            (
                "CREATE TABLE other.x (a INTEGER)",
                "A schema before the name of a table, as in other.x, is not supported",
            ),
            // There is a table called that, so it would have done nothing.
            ("CREATE TABLE IF NOT EXISTS main.t (a INT)", "as in main.t,"),
            ("CREATE TABLE \"main\".`t` (a INT)", "as in \"main\".`t`,"),
            (
                "CREATE TABLE r (b INT REFERENCES main.t (a))",
                "as in main.t,",
            ),
            (
                "CREATE TABLE r (b INT, FOREIGN KEY (b) REFERENCES main.t (a))",
                "as in main.t,",
            ),
            ("INSERT INTO main.t VALUES (3)", "of a table, as in main.t,"),
            ("INSERT INTO main.t DEFAULT VALUES", "as in main.t,"),
            ("UPDATE main.t SET a = 3", "as in main.t,"),
            ("DELETE FROM main.t", "as in main.t,"),
            ("DELETE main.t WHERE a = 2", "as in main.t,"),
            ("SELECT a FROM main.t", "as in main.t,"),
            ("SELECT x.a FROM t JOIN main.t x ON true", "as in main.t,"),
            ("SELECT main.t.a FROM \"main.t\"", "as in main.t.a,"),
            ("SELECT main.t.* FROM \"main.t\"", "as in main.t,"),
            (
                "EXPLAIN QUERY PLAN SELECT a FROM main.t",
                "of a table, as in main.t,",
            ),
            ("SELECT a FROM t WHERE main.t.a = 1", "as in main.t.a,"),
            ("SELECT a FROM t ORDER BY main.t.a", "as in main.t.a,"),
            ("SELECT main.upper('x')", "of a function, as in main.upper,"),
            (
                "SELECT main.count(*) FROM t",
                "of a function, as in main.count,",
            ),
            (
                "SELECT a FROM t WHERE main.glob('x', 'x')",
                "of a function, as in main.glob,",
            ),
            (
                "SELECT 'x' COLLATE main.nocase",
                "of a collation, as in main.nocase,",
            ),
            ("CREATE INDEX main.j ON t (a)", "of an index, as in main.j,"),
            ("CREATE INDEX j ON main.t (a)", "of a table, as in main.t,"),
            (
                "CREATE VIEW main.v AS SELECT a FROM t",
                "of a view, as in main.v,",
            ),
            ("CREATE VIEW v AS SELECT a FROM main.t", "as in main.t,"),
            ("DROP TABLE main.t", "of a table, as in main.t,"),
            ("DROP TABLE IF EXISTS other.x", "as in other.x,"),
            ("DROP INDEX main.i", "of an index, as in main.i,"),
            ("DROP VIEW main.w", "of a view, as in main.w,"),
            ("ALTER TABLE main.t ADD COLUMN b INT", "as in main.t,"),
            ("ALTER TABLE t RENAME TO main.u", "as in main.u,"),
            (
                "CREATE TRIGGER main.h AFTER INSERT ON t BEGIN DELETE FROM t; END",
                "of the trigger, as in main.h,",
            ),
            (
                "CREATE TRIGGER h AFTER INSERT ON main.t BEGIN DELETE FROM t; END",
                "of a table, as in main.t,",
            ),
            ("DROP TRIGGER main.g", "of the trigger, as in main.g,"),
            ("PRAGMA main.foreign_keys = ON", "PRAGMA main.foreign_keys"),
        ],
    );
    assert_eq!(on_disk(), saved);
    let mut tables: Vec<&String> = db.tables.keys().collect();
    tables.sort();
    assert_eq!(tables, ["main.t", "t"]);
    let found = db.query("SELECT \"main.t\".a FROM \"main.t\"").unwrap();
    assert_eq!(found.rows, [[Some(int(2))]]);

    let prepared = db
        .prepare("SELECT \"main.t\".* FROM \"main.t\" WHERE a = ?")
        .unwrap();
    assert_eq!(
        prepared.query(&db, ferrous_db::params![2]).unwrap().rows,
        found.rows
    );
    let err = db.prepare("SELECT a FROM main.t").unwrap_err().to_string();
    assert!(err.contains("of a table, as in main.t,"), "{err}");

    let found = db
        .query("SELECT \"ISNULL\", \"NOTNULL\" FROM \"main.w\"")
        .unwrap();
    assert_eq!(
        found.rows,
        [[
            Some(DataType::Boolean(false)),
            Some(DataType::Boolean(true))
        ]]
    );
}

#[test]
fn any_name_can_be_used_in_every_statement() {
    for name in [
        "my t", "from", "1st", "a\"b", "a`b", "a.b", "it's", "é ü", "--", ";", "isnull", "NotNull",
    ] {
        let sql = ferrous_db::sql_name(name);
        let mut db = db_with(&[
            &format!("CREATE TABLE {sql} ({sql} INT UNIQUE, up INT REFERENCES {sql} ({sql}))"),
            &format!("CREATE INDEX {sql} ON {sql} ({sql})"),
            &format!("INSERT INTO {sql} ({sql}) VALUES (1), (2)"),
            &format!("INSERT INTO {sql} VALUES (3, 1), (4, 4)"),
            &format!("UPDATE {sql} SET {sql} = 5 WHERE {sql} = 2"),
            &format!("DELETE FROM {sql} WHERE {sql} = 3"),
        ]);
        assert_eq!(rows(&db, name, &[name]), ["1", "5", "4"], "{}", name);
        check_indexes(&db);
        let found = db.query(&format!("SELECT {sql} FROM {sql} WHERE {sql} > 4"));
        assert_eq!(found.unwrap().rows, [[Some(int(5))]], "{}", name);
        run(
            &mut db,
            &[&format!("DROP INDEX {sql}"), &format!("DROP TABLE {sql}")],
        );
        assert!(db.tables.is_empty() && db.indexes.is_empty());
    }
}

// ---------------------------------------------------------------------------
// Transactions
// ---------------------------------------------------------------------------

#[test]
fn a_transaction_is_written_by_commit_and_only_then() {
    let dir = TempDir::new();
    let mut db = dir.open();
    run(
        &mut db,
        &["CREATE TABLE t (a INT)", "INSERT INTO t VALUES (1)"],
    );
    let on_disk = || fs::read(dir.db_file()).unwrap();
    let before = on_disk();

    assert!(!db.in_transaction());
    assert_eq!(db.execute_sql("BEGIN").unwrap(), "Transaction started");
    assert!(db.in_transaction());
    run(
        &mut db,
        &[
            "INSERT INTO t VALUES (2), (3)",
            "UPDATE t SET a = 10 WHERE a = 1",
            "DELETE FROM t WHERE a = 2",
            "CREATE TABLE u (b INT)",
            "CREATE INDEX ON u (b)",
            "INSERT INTO u VALUES (5)",
        ],
    );
    // The session sees its own changes.
    assert_eq!(rows(&db, "t", &["a"]), ["10", "3"]);
    assert!(db.execute_sql("SELECT * FROM u WHERE b = 5").is_ok());
    assert_eq!(on_disk(), before);

    assert_eq!(db.execute_sql("COMMIT").unwrap(), "Transaction committed");
    assert!(!db.in_transaction());
    assert_ne!(on_disk(), before);
    drop(db);
    let db = dir.open();
    assert_eq!(rows(&db, "t", &["a"]), ["10", "3"]);
    assert_eq!(rows(&db, "u", &["b"]), ["5"]);
    check_indexes(&db);
}

#[test]
fn rollback_goes_back_to_begin() {
    let dir = TempDir::new();
    let mut db = dir.open();
    run(
        &mut db,
        &[
            "CREATE TABLE t (a INT PRIMARY KEY)",
            "CREATE TABLE gone (a INT)",
            "CREATE INDEX ON t (a)",
            "INSERT INTO t VALUES (1), (2)",
        ],
    );
    let before = db.clone();
    let on_disk = fs::read(dir.db_file()).unwrap();
    run(
        &mut db,
        &[
            "BEGIN",
            "INSERT INTO t VALUES (3)",
            "UPDATE t SET a = 20 WHERE a = 2",
            "DELETE FROM t WHERE a = 1",
            "DROP TABLE gone",
            "DROP INDEX t_a",
            "CREATE TABLE u (b INT)",
            "CREATE INDEX t_a ON u (b)",
        ],
    );
    let rolled_back = db.execute_sql("ROLLBACK");
    assert_eq!(rolled_back.unwrap(), "Transaction rolled back");
    assert!(db == before);
    assert_eq!(fs::read(dir.db_file()).unwrap(), on_disk);

    // And the next statement is written as ever.
    run(&mut db, &["INSERT INTO t VALUES (9)"]);
    let expected = db.tables.clone();
    drop((db, before));
    assert!(dir.open().tables == expected);
}

#[test]
fn transactions_do_not_nest_and_end_only_once() {
    let mut db = db_with(&["CREATE TABLE t (a INT)"]);
    refused(
        &mut db,
        &[
            ("COMMIT", "no transaction"),
            ("ROLLBACK", "no transaction"),
            ("END", "no transaction"),
        ],
    );
    assert!(db.commit().is_err());
    assert!(db.rollback().is_err());

    db.begin().unwrap();
    run(&mut db, &["INSERT INTO t VALUES (1)"]);
    refused(
        &mut db,
        &[
            ("BEGIN", "already open"),
            ("START TRANSACTION", "already open"),
            ("BEGIN READ ONLY", "mode"),
            ("ROLLBACK TO SAVEPOINT s", "savepoint"),
            ("COMMIT AND CHAIN", "AND CHAIN"),
        ],
    );
    assert!(db.begin().is_err());
    assert!(db.transaction(|_| Ok(())).is_err());
    assert!(db.in_transaction());
    assert_eq!(rows(&db, "t", &["a"]), ["1"]);
    db.commit().unwrap();
    assert_eq!(rows(&db, "t", &["a"]), ["1"]);
    assert!(db.rollback().is_err());
}

#[test]
fn rollback_to_restores_rows_and_schema_and_keeps_the_savepoint() {
    let mut db = db_with(&[
        "CREATE TABLE t (a INT PRIMARY KEY)",
        "CREATE TABLE audit (a INT)",
        "CREATE INDEX i ON t (a)",
        "CREATE VIEW v AS SELECT a FROM t",
        "CREATE TRIGGER copied AFTER INSERT ON t BEGIN INSERT INTO audit VALUES (NEW.a); END",
        "INSERT INTO t VALUES (1)",
    ]);
    let initial = db.clone();
    run(
        &mut db,
        &["BEGIN", "INSERT INTO t VALUES (2)", "SAVEPOINT early"],
    );
    let checkpoint = db.clone();
    run(
        &mut db,
        &[
            "UPDATE t SET a = 10 WHERE a = 1",
            "CREATE TABLE u (b INT)",
            "SAVEPOINT later",
            "INSERT INTO t VALUES (3)",
            "DROP TRIGGER copied",
            "DROP VIEW v",
            "DROP INDEX i",
            "DELETE FROM t WHERE a = 2",
            "ALTER TABLE t ADD COLUMN b INT",
            "ROLLBACK TRANSACTION TO SAVEPOINT EARLY",
        ],
    );
    assert_eq!(db, checkpoint);
    check_indexes(&db);
    refused(
        &mut db,
        &[
            ("RELEASE later", "No such savepoint"),
            ("ROLLBACK TO later", "No such savepoint"),
            ("INSERT INTO t VALUES (3), (2)", "PRIMARY KEY"),
        ],
    );

    run(&mut db, &["INSERT INTO t VALUES (4)"]);
    assert_eq!(rows(&db, "audit", &["a"]), ["1", "2", "4"]);
    run(&mut db, &["ROLLBACK TO early"]);
    assert_eq!(db, checkpoint);
    run(&mut db, &["RELEASE early"]);
    assert!(db.in_transaction());
    run(&mut db, &["ROLLBACK"]);
    assert_eq!(db, initial);
}

#[test]
fn reusing_a_name_selects_the_newest_savepoint() {
    let mut db = db_with(&["CREATE TABLE t (a INT)"]);
    refused(
        &mut db,
        &[
            ("RELEASE repeat", "No such savepoint"),
            ("ROLLBACK TO repeat", "No such savepoint"),
        ],
    );
    run(
        &mut db,
        &[
            "SAVEPOINT repeat",
            "INSERT INTO t VALUES (1)",
            "SAVEPOINT RePeAt",
            "INSERT INTO t VALUES (2)",
            "SAVEPOINT newer",
            "INSERT INTO t VALUES (3)",
            "ROLLBACK TO REPEAT",
        ],
    );
    assert!(db.in_transaction());
    assert_eq!(rows(&db, "t", &["a"]), ["1"]);
    refused(&mut db, &[("RELEASE newer", "No such savepoint")]);

    run(
        &mut db,
        &[
            "INSERT INTO t VALUES (4)",
            "SAVEPOINT newer",
            "INSERT INTO t VALUES (5)",
            "RELEASE SAVEPOINT repeat",
        ],
    );
    assert!(db.in_transaction());
    assert_eq!(rows(&db, "t", &["a"]), ["1", "4", "5"]);
    refused(&mut db, &[("ROLLBACK TO newer", "No such savepoint")]);

    let mut copy = db.clone();
    run(&mut copy, &["RELEASE repeat"]);
    assert!(!copy.in_transaction());
    assert!(db.in_transaction());
    run(&mut db, &["ROLLBACK TO repeat"]);
    assert!(rows(&db, "t", &["a"]).is_empty());
    assert!(db.in_transaction());
    run(&mut db, &["RELEASE repeat"]);
    assert!(!db.in_transaction());

    run(
        &mut db,
        &[
            "SAVEPOINT repeat",
            "INSERT INTO t VALUES (6)",
            "SAVEPOINT newer",
            "COMMIT",
            "SAVEPOINT repeat",
            "INSERT INTO t VALUES (7)",
            "SAVEPOINT newer",
            "ROLLBACK",
        ],
    );
    assert!(!db.in_transaction());
    assert_eq!(rows(&db, "t", &["a"]), ["6"]);
}

#[test]
fn releasing_an_outer_savepoint_is_atomic_and_can_be_retried() {
    let dir = TempDir::new();
    let mut db = dir.open();
    run(
        &mut db,
        &["CREATE TABLE t (a INT)", "INSERT INTO t VALUES (1)"],
    );
    let read_file = || fs::read(dir.db_file()).unwrap();
    let before = read_file();
    run(
        &mut db,
        &[
            r#"SAVEPOINT "Root mark""#,
            "INSERT INTO t VALUES (2)",
            "SAVEPOINT child",
            "INSERT INTO t VALUES (3)",
        ],
    );
    let pending = db.clone();
    dir.block_saving(true);
    for _ in 0..2 {
        assert!(matches!(
            db.execute_sql(r#"RELEASE "root mark""#),
            Err(FerrousDBError::IoError(_))
        ));
        assert_eq!(db, pending);
        assert_eq!(read_file(), before);
    }

    let log = dir.0.join("ferrousdb.log");
    let logged = fs::read_to_string(&log).unwrap();
    let commands: Vec<_> = logged
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .collect();
    assert!(commands.contains(&serde_json::json!({ "Command": "SAVEPOINT \"Root mark\"" })));
    assert!(commands.contains(&serde_json::json!({ "Command": "RELEASE SAVEPOINT \"root mark\"" })));
    fs::remove_file(&log).unwrap();
    fs::create_dir(&log).unwrap();
    assert!(matches!(
        db.execute_sql("SAVEPOINT unavailable"),
        Err(FerrousDBError::IoError(_))
    ));
    assert_eq!(db, pending);

    run(&mut db, &["ROLLBACK TO child", "RELEASE child"]);
    assert!(db.in_transaction());
    assert_eq!(rows(&db, "t", &["a"]), ["1", "2"]);
    assert_eq!(read_file(), before);
    dir.block_saving(false);
    run(&mut db, &[r#"RELEASE "Root mark""#]);
    assert!(!db.in_transaction());
    drop((db, pending));
    let db = dir.open();
    assert_eq!(rows(&db, "t", &["a"]), ["1", "2"]);
    assert!(!db.in_transaction());
}

#[test]
fn scoped_transactions_can_use_savepoints_without_ending_the_scope() {
    let dir = TempDir::new();
    let mut db = dir.open();
    run(&mut db, &["CREATE TABLE t (a INT)"]);
    let before = fs::read(dir.db_file()).unwrap();

    db.transaction(|db| {
        run(
            db,
            &[
                "SAVEPOINT first",
                "INSERT INTO t VALUES (1)",
                "SAVEPOINT second",
                "INSERT INTO t VALUES (2)",
                "ROLLBACK TO second",
                "RELEASE first",
            ],
        );
        assert!(db.in_transaction());
        assert_eq!(fs::read(dir.db_file()).unwrap(), before);
        refused(
            db,
            &[
                ("COMMIT", "FerrousDB::transaction"),
                ("ROLLBACK", "FerrousDB::transaction"),
                ("RELEASE first", "No such savepoint"),
            ],
        );
        run(db, &["SAVEPOINT left_open"]);
        Ok(())
    })
    .unwrap();
    assert!(!db.in_transaction());
    assert_eq!(rows(&db, "t", &["a"]), ["1"]);
    refused(&mut db, &[("RELEASE left_open", "No such savepoint")]);

    let before = fs::read(dir.db_file()).unwrap();
    dir.block_saving(true);
    let failed = db.transaction(|db| {
        run(db, &["SAVEPOINT left_open", "INSERT INTO t VALUES (2)"]);
        Ok(())
    });
    assert!(matches!(failed, Err(FerrousDBError::IoError(_))));
    assert!(!db.in_transaction());
    assert_eq!(rows(&db, "t", &["a"]), ["1"]);
    assert_eq!(fs::read(dir.db_file()).unwrap(), before);
}

#[test]
fn a_statement_that_fails_in_a_transaction_undoes_only_itself() {
    let mut db = db_with(&[
        "CREATE TABLE t (id INT PRIMARY KEY, n INT CHECK (n > 0))",
        "CREATE TABLE child (t INT REFERENCES t (id))",
        "CREATE INDEX ON t (n)",
        "INSERT INTO t VALUES (1, 1), (2, 2)",
        "INSERT INTO child VALUES (1)",
        "BEGIN",
        "INSERT INTO t VALUES (3, 3)",
    ]);
    refused(
        &mut db,
        &[
            ("INSERT INTO t VALUES (4, 4), (3, 3)", "PRIMARY KEY"),
            ("INSERT INTO t VALUES (4, 4), (5, 0)", "CHECK"),
            ("UPDATE t SET n = -1", "CHECK"),
            ("UPDATE t SET id = 7", "PRIMARY KEY"),
            ("DELETE FROM t", "FOREIGN KEY"),
            ("DROP TABLE t", "child.t"),
            ("CREATE TABLE t (a INT)", "already exists"),
            ("CREATE TABLE v (a INT, a INT)", "more than once"),
            ("nonsense", "Parse error"),
        ],
    );
    assert!(db.in_transaction());
    run(&mut db, &["INSERT INTO t VALUES (4, 4)", "COMMIT"]);
    assert_eq!(rows(&db, "t", &["id"]), ["1", "2", "3", "4"]);
    check_indexes(&db);
}

#[test]
fn a_commit_that_cannot_be_written_leaves_the_transaction_open() {
    let dir = TempDir::new();
    let mut db = dir.open();
    run(
        &mut db,
        &[
            "CREATE TABLE t (a INT)",
            "CREATE INDEX ON t (a)",
            "INSERT INTO t VALUES (1)",
            "BEGIN",
            "INSERT INTO t VALUES (2)",
        ],
    );
    let on_disk = fs::read(dir.db_file()).unwrap();
    dir.block_saving(true);
    let pending = db.clone();
    for _ in 0..2 {
        assert!(matches!(
            db.execute_sql("COMMIT"),
            Err(FerrousDBError::IoError(_))
        ));
        assert!(db.in_transaction());
        assert!(db == pending);
    }
    assert_eq!(fs::read(dir.db_file()).unwrap(), on_disk);

    // It can go on, and be committed once the problem is solved ...
    run(&mut db, &["INSERT INTO t VALUES (3)"]);
    dir.block_saving(false);
    run(&mut db, &["COMMIT"]);
    assert_eq!(rows(&db, "t", &["a"]), ["1", "2", "3"]);

    // A log that cannot be written does not keep it from being committed ...
    run(&mut db, &["BEGIN", "INSERT INTO t VALUES (4)"]);
    fs::remove_file(dir.0.join("ferrousdb.log")).unwrap();
    fs::create_dir(dir.0.join("ferrousdb.log")).unwrap();
    run(&mut db, &["COMMIT"]);
    assert!(!db.in_transaction());
    fs::remove_dir(dir.0.join("ferrousdb.log")).unwrap();
    run(&mut db, &["DELETE FROM t WHERE a = 4"]);

    // ... or be rolled back even if nothing can be written, not even the log.
    run(&mut db, &["BEGIN", "DELETE FROM t"]);
    dir.block_saving(true);
    fs::remove_file(dir.0.join("ferrousdb.log")).unwrap();
    fs::create_dir(dir.0.join("ferrousdb.log")).unwrap();
    assert!(db.execute_sql("COMMIT").is_err());
    run(&mut db, &["ROLLBACK"]);
    assert_eq!(rows(&db, "t", &["a"]), ["1", "2", "3"]);
    check_indexes(&db);

    let expected = db.tables.clone();
    drop((db, pending));
    dir.block_saving(false);
    assert!(dir.open().tables == expected);
}

#[test]
fn a_transaction_that_changes_nothing_writes_nothing() {
    let dir = TempDir::new();
    let mut db = dir.open();
    run(&mut db, &["CREATE TABLE t (a INT)"]);
    dir.block_saving(true);
    run(
        &mut db,
        &[
            "BEGIN",
            "CREATE TABLE u (a INT)",
            "DROP TABLE u",
            "UPDATE t SET a = 2",
            "COMMIT",
            // Nor does a statement that changes nothing.
            "UPDATE t SET a = 1",
            "DELETE FROM t",
            "CREATE TABLE IF NOT EXISTS t (a INT)",
        ],
    );
}

#[test]
fn dropping_the_database_is_a_rollback() {
    let dir = TempDir::new();
    let mut db = dir.open();
    run(
        &mut db,
        &[
            "CREATE TABLE t (a INT)",
            "INSERT INTO t VALUES (1)",
            "BEGIN",
            "INSERT INTO t VALUES (2)",
        ],
    );
    drop(db);

    let mut db = dir.open();
    assert!(!db.in_transaction());
    assert_eq!(rows(&db, "t", &["a"]), ["1"]);
    run(&mut db, &["BEGIN", "INSERT INTO t VALUES (3)", "COMMIT"]);
}

#[test]
fn a_closure_is_committed_if_it_succeeds_and_rolled_back_if_not() {
    let dir = TempDir::new();
    let mut db = dir.open();
    run(
        &mut db,
        &[
            "CREATE TABLE t (a INT PRIMARY KEY)",
            "INSERT INTO t VALUES (1)",
        ],
    );
    let row = |a| values(&[("a", int(a))]);

    let count = db.transaction(|db| {
        db.insert_into("t", row(2))?;
        assert!(db.in_transaction());
        // A failure that is handled does not end the transaction.
        assert!(db.insert_into("t", row(2)).is_err());
        db.insert_into("t", row(3))?;
        // The closure is what ends it.
        for statement in ["COMMIT", "ROLLBACK", "BEGIN"] {
            assert!(db.execute_sql(statement).is_err());
        }
        assert!(db.commit().is_err() && db.rollback().is_err() && db.begin().is_err());
        assert!(db.in_transaction());
        db.delete_from("t", Some("a = 1".to_string()))
    });
    assert_eq!(count.unwrap(), 1);
    assert!(!db.in_transaction());
    assert_eq!(rows(&db, "t", &["a"]), ["2", "3"]);

    let before = db.clone();
    let on_disk = fs::read(dir.db_file()).unwrap();
    let failed = db.transaction(|db| {
        db.execute_sql("DELETE FROM t")?;
        db.insert_into("t", row(4))?;
        db.insert_into("t", row(4))
    });
    assert!(matches!(
        failed,
        Err(FerrousDBError::ConstraintViolation(_))
    ));
    assert!(db == before);

    let panicked = catch_unwind(AssertUnwindSafe(|| {
        db.transaction(|db| -> Result<(), FerrousDBError> {
            db.execute_sql("DELETE FROM t")?;
            panic!("on purpose");
        })
    }));
    assert!(panicked.is_err());
    assert!(db == before);

    // A closure cannot be committed later, so it is rolled back.
    dir.block_saving(true);
    let unwritten = db.transaction(|db| db.insert_into("t", row(5)));
    assert!(matches!(unwritten, Err(FerrousDBError::IoError(_))));
    assert!(db == before);
    assert_eq!(fs::read(dir.db_file()).unwrap(), on_disk);
    dir.block_saving(false);
    run(&mut db, &["INSERT INTO t VALUES (6)"]);
}

#[test]
fn a_copy_has_a_transaction_of_its_own() {
    let mut db = db_with(&[
        "CREATE TABLE t (a INT)",
        "BEGIN",
        "INSERT INTO t VALUES (1)",
    ]);
    let mut copy = db.clone();
    assert!(copy == db);

    run(&mut copy, &["INSERT INTO t VALUES (2)", "ROLLBACK"]);
    assert_eq!(rows(&copy, "t", &["a"]), [] as [&str; 0]);
    assert_eq!(rows(&db, "t", &["a"]), ["1"]);
    run(&mut db, &["COMMIT"]);
    assert_eq!(rows(&db, "t", &["a"]), ["1"]);

    // Also when it is a closure that ends the one of the original.
    let copy = db.transaction(|db| {
        db.execute_sql("INSERT INTO t VALUES (3)")?;
        assert!(db.clone() == *db);
        Ok(db.clone())
    });
    let mut copy = copy.unwrap();
    assert!(!db.in_transaction() && copy.in_transaction());
    run(&mut copy, &["ROLLBACK"]);
    assert_eq!(rows(&copy, "t", &["a"]), ["1"]);
    let mut db = copy;

    // Databases that a ROLLBACK would leave different are not equal.
    let closed = db.clone();
    db.begin().unwrap();
    assert!(db != closed);
    let mut other = db_with(&[
        "CREATE TABLE t (a INT)",
        "BEGIN",
        "INSERT INTO t VALUES (1)",
    ]);
    assert!(other.tables == db.tables && other != db);
    run(
        &mut other,
        &["ROLLBACK", "INSERT INTO t VALUES (1)", "BEGIN"],
    );
    assert!(other == db);
}

#[test]
fn a_transaction_is_not_part_of_the_saved_data() {
    let mut db = db_with(&["CREATE TABLE t (a INT)"]);
    let bytes = |db: &FerrousDB| db.to_bytes().unwrap();
    let before = bytes(&db);
    db.begin().unwrap();
    assert_eq!(bytes(&db), before);
    assert!(!FerrousDB::from_bytes(&before).unwrap().in_transaction());
}

// ---------------------------------------------------------------------------
// Failures of the file system
// ---------------------------------------------------------------------------

#[test]
fn a_statement_that_cannot_be_saved_changes_nothing() {
    let dir = TempDir::new();
    let mut db = dir.open();
    run(
        &mut db,
        &[
            "CREATE TABLE t (id INT PRIMARY KEY, n INT, s TEXT)",
            "CREATE INDEX ON t (n)",
            "CREATE INDEX named ON t (s)",
            "INSERT INTO t VALUES (1, 1, 'a'), (2, 1, 'b'), (3, 2, NULL), (4, NULL, 'a')",
        ],
    );
    let on_disk = fs::read(dir.db_file()).unwrap();
    dir.block_saving(true);
    refused(
        &mut db,
        &[
            ("INSERT INTO t VALUES (5, 1, 'a')", "IO error"),
            (
                "INSERT INTO t VALUES (5, 1, 'a'), (6, 9, 'z'), (7, NULL, NULL)",
                "IO error",
            ),
            ("UPDATE t SET n = 5", "IO error"),
            ("UPDATE t SET n = NULL, s = 'q' WHERE id < 3", "IO error"),
            ("DELETE FROM t WHERE id = 1 OR id = 3", "IO error"),
            ("DELETE FROM t", "IO error"),
            ("DROP TABLE t", "IO error"),
            ("DROP INDEX named", "IO error"),
            ("DROP INDEX t_n", "IO error"),
            ("CREATE TABLE u (a INT)", "IO error"),
            ("CREATE INDEX ON t (id)", "IO error"),
        ],
    );
    assert_eq!(fs::read(dir.db_file()).unwrap(), on_disk);
    dir.block_saving(false);
    run(&mut db, &["DELETE FROM t WHERE id = 1"]);
    check_indexes(&db);
}

/// A directory that can be written but not read cannot be flushed. Finding
/// that out after the file was replaced used to leave the statement undone in
/// memory and done on disk.
#[cfg(unix)]
#[test]
fn memory_and_disk_agree_when_the_directory_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new();
    let mut db = dir.open();
    run(
        &mut db,
        &["CREATE TABLE t (a INT)", "INSERT INTO t VALUES (1)"],
    );
    let mode = |mode| fs::set_permissions(&dir.0, fs::Permissions::from_mode(mode)).unwrap();
    let before = fs::read(dir.db_file()).unwrap();

    mode(0o300);
    let result = db.execute_sql("INSERT INTO t VALUES (2)");
    let committed = db.transaction(|db| db.execute_sql("INSERT INTO t VALUES (3)"));
    mode(0o700);

    // Root can read any directory, so it succeeds there.
    if let Err(err) = result {
        let err = err.to_string();
        assert!(err.contains("cannot open the directory"), "{}", err);
        assert!(committed.is_err());
        assert_eq!(fs::read(dir.db_file()).unwrap(), before);
        assert_eq!(rows(&db, "t", &["a"]), ["1"]);
    }
    let in_memory = db.tables.clone();
    drop(db);
    assert!(dir.open().tables == in_memory);
}

// ---------------------------------------------------------------------------
// A process that dies
// ---------------------------------------------------------------------------

/// A REPL that is talked to while it runs.
struct Repl {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Repl {
    fn start(dir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Repl {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    /// Sends a statement without waiting for it. Without the `;` an UPDATE or
    /// DELETE would wait for more lines.
    fn send(&mut self, statement: &str) {
        writeln!(self.input, "{};", statement).unwrap();
        self.input.flush().unwrap();
    }

    /// Runs a statement and returns its answer.
    fn say(&mut self, statement: &str) -> String {
        self.send(statement);
        let mut answer = String::new();
        self.output.read_line(&mut answer).unwrap();
        answer
    }

    /// Kills the process the hard way: SIGKILL, on Unix.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

#[test]
fn a_killed_process_leaves_the_file_as_it_was_before_begin() {
    let dir = TempDir::new();
    let mut repl = Repl::start(&dir.0);
    for (statement, answer) in [
        ("CREATE TABLE t (a INT)", "created"),
        ("INSERT INTO t VALUES (1)", "inserted"),
        ("BEGIN", "started"),
        ("INSERT INTO t VALUES (2)", "inserted"),
        ("COMMIT", "committed"),
        ("BEGIN", "started"),
        ("INSERT INTO t VALUES (3)", "inserted"),
        ("DELETE FROM t WHERE a = 1", "1 row(s) deleted"),
        ("CREATE TABLE u (a INT)", "created"),
    ] {
        let said = repl.say(statement);
        assert!(said.contains(answer), "{}: {}", statement, said);
    }
    repl.kill();

    // What was committed survived, and nothing else.
    let mut db = dir.open();
    assert_eq!(rows(&db, "t", &["a"]), ["1", "2"]);
    assert!(!db.tables.contains_key("u"));
    run(&mut db, &["BEGIN", "INSERT INTO t VALUES (4)", "COMMIT"]);
}

#[test]
fn a_commit_interrupted_at_any_moment_is_whole_or_absent() {
    const ROWS: usize = 4000;
    let values: Vec<String> = (0..ROWS).map(|n| format!("({}, 'row {}')", n, n)).collect();
    let insert = format!("INSERT INTO t VALUES {}", values.join(", "));
    for moment in 0..12u64 {
        let dir = TempDir::new();
        let mut repl = Repl::start(&dir.0);
        repl.say("CREATE TABLE t (a INT, b TEXT)");
        repl.say("INSERT INTO t VALUES (-1, 'before')");
        repl.say("BEGIN");
        let said = repl.say(&insert);
        assert!(said.contains("4000 row(s) inserted"), "{}", said);
        repl.send("COMMIT");
        thread::sleep(Duration::from_micros(moment * moment * 500));
        repl.kill();

        let mut db = dir.open();
        let count = db.tables["t"].rows.len();
        assert!(count == 1 || count == ROWS + 1, "{} rows", count);
        // Whatever was left behind is not in the way.
        run(&mut db, &["INSERT INTO t VALUES (-2, 'after')"]);
        assert_eq!(db.tables["t"].rows.len(), count + 1);
    }
}

// ---------------------------------------------------------------------------
// Everything at once
// ---------------------------------------------------------------------------

/// A small generator of random numbers (xorshift), the same on every run.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }

    fn value(&mut self) -> String {
        match self.below(6) {
            0 => "NULL".to_string(),
            1 => "'x'".to_string(),
            _ => self.below(9).to_string(),
        }
    }

    fn condition(&mut self) -> String {
        match self.below(5) {
            0 => String::new(),
            1 => " WHERE n IS NULL".to_string(),
            2 => format!(" WHERE n <= {}", self.below(9)),
            _ => format!(" WHERE id = {}", self.below(40)),
        }
    }

    fn statement(&mut self) -> String {
        let table = ["a", "a_b", "c"][self.below(3) as usize];
        match self.below(20) {
            0 => "BEGIN".to_string(),
            1 => "COMMIT".to_string(),
            2 => "ROLLBACK".to_string(),
            3 => format!("DROP TABLE {}", table),
            4 | 5 => format!(
                "CREATE TABLE {} (id INT PRIMARY KEY, n INT UNIQUE, b_c INT, c INT CHECK (c < 8){})",
                table,
                ["", ", up INT REFERENCES a (id)"][self.below(2) as usize]
            ),
            6 => format!("CREATE INDEX ON {} ({})", table, ["n", "b_c", "c"][self.below(3) as usize]),
            7 => format!("DROP INDEX {}_{}", table, ["n", "b_c", "c"][self.below(3) as usize]),
            8..=13 => {
                let rows: Vec<String> = (0..1 + self.below(3))
                    .map(|_| {
                        let id = self.below(40);
                        format!("({}, {}, {}, {})", id, self.value(), self.value(), self.value())
                    })
                    .collect();
                format!("INSERT INTO {} (id, n, b_c, c) VALUES {}", table, rows.join(", "))
            }
            14 => format!("UPDATE {} SET up = {}{}", table, self.value(), self.condition()),
            15 | 16 => {
                let column = ["id", "n", "b_c", "c"][self.below(4) as usize];
                let (value, condition) = (self.value(), self.condition());
                format!("UPDATE {} SET {} = {}{}", table, column, value, condition)
            }
            17 => format!("UPDATE {} SET b_c = {}, c = {}", table, self.value(), self.value()),
            _ => format!("DELETE FROM {}{}", table, self.condition()),
        }
    }
}

/// The database that the statements are expected to leave, worked out with
/// nothing but whole copies.
struct Expected {
    tables: HashMap<String, Table>,
    at_begin: Option<HashMap<String, Table>>,
    saved: HashMap<String, Table>,
}

#[test]
fn random_statements_never_leave_a_trace_of_what_failed() {
    let mut accepted = 0;
    for seed in 1..=20u64 {
        let dir = TempDir::new();
        let mut db = dir.open();
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut expected = Expected {
            tables: HashMap::new(),
            at_begin: None,
            saved: HashMap::new(),
        };
        let mut blocked = false;
        for step in 0..250 {
            if random.below(8) == 0 {
                blocked = !blocked;
                dir.block_saving(blocked);
            }
            let sql = random.statement();
            let context = format!("seed {} step {}: {}", seed, step, sql);
            let before = db.clone();
            match db.execute_sql(&sql) {
                Err(_) => assert!(db == before, "{} failed and changed something", context),
                Ok(_) => {
                    accepted += 1;
                    match sql.as_str() {
                        "BEGIN" => expected.at_begin = Some(expected.tables.clone()),
                        "COMMIT" => expected.at_begin = None,
                        "ROLLBACK" => expected.tables = expected.at_begin.take().unwrap(),
                        _ => {
                            // What is accepted does the same to a copy that
                            // has no transaction, indexes or file.
                            let mut plain = FerrousDB::in_memory();
                            plain.tables = expected.tables.clone();
                            if !sql.contains("INDEX") {
                                run(&mut plain, &[&sql]);
                            }
                            expected.tables = plain.tables;
                        }
                    }
                    if expected.at_begin.is_none() {
                        expected.saved = expected.tables.clone();
                    }
                }
            }
            drop(before);
            assert!(db.tables == expected.tables, "{}", context);
            assert_eq!(db.in_transaction(), expected.at_begin.is_some());
            check_indexes(&db);

            if random.below(25) == 0 {
                drop(db);
                db = dir.open();
                assert!(db.tables == expected.saved, "{}, reopened", context);
                check_indexes(&db);
                expected.tables = expected.saved.clone();
                expected.at_begin = None;
            }
        }
    }
    // A generator that only makes nonsense would check nothing.
    assert!(accepted > 1000, "only {} statements ran", accepted);
}

/// Row by row, but in one transaction.
#[test]
fn loading_many_rows_is_not_quadratic() {
    const ROWS: usize = 10_000;
    let dir = TempDir::new();
    let mut db = dir.open();
    run(
        &mut db,
        &["CREATE TABLE t (a INT, b INT)", "CREATE INDEX ON t (a)"],
    );
    // A copy of the rows, or a save, for each row inserted takes close to a
    // minute without optimizations; this takes a fraction of a second.
    let started = Instant::now();
    db.transaction(|db| {
        for n in 0..ROWS as i64 {
            db.insert_into("t", values(&[("a", int(n % 10)), ("b", int(n))]))?;
        }
        Ok(())
    })
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    drop(db);

    let db = dir.open();
    assert_eq!(db.tables["t"].rows.len(), ROWS);
    check_indexes(&db);
}
