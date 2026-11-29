//! End-to-end checks of column and table constraints, through `execute_sql`.

use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use ferrous_db::{ColumnSchema, Constraint, DataType, FerrousDB, FerrousDBError, Table};

/// A directory of its own for one test, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ferrous_db-constraints-test-{}-{}",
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

/// Runs a statement that has to be refused without changing anything.
fn refused(db: &mut FerrousDB, statement: &str) -> FerrousDBError {
    let before = db.clone();
    match db.execute_sql(statement) {
        Ok(message) => panic!("{} was accepted: {}", statement, message),
        Err(err) => {
            assert!(*db == before, "{} changed the database", statement);
            err
        }
    }
}

/// Runs statements that have to break a constraint, described by `expected`.
fn violations(db: &mut FerrousDB, expected: &str, statements: &[&str]) {
    for statement in statements {
        match refused(db, statement) {
            FerrousDBError::ConstraintViolation(message) => assert!(
                message.contains(expected),
                "{}: \"{}\" does not mention \"{}\"",
                statement,
                message,
                expected
            ),
            other => panic!("{}: {}", statement, other),
        }
    }
}

/// The values of one column, in row order, with "NULL" for a missing one.
fn column(db: &FerrousDB, table: &str, column: &str) -> Vec<String> {
    db.tables[table]
        .rows
        .iter()
        .map(|row| match db.tables[table].value(row, column) {
            Some(value) => value.get_value(),
            None => "NULL".to_string(),
        })
        .collect()
}

fn constraints_of(db: &FerrousDB, table: &str) -> Vec<(String, Vec<Constraint>)> {
    db.tables[table]
        .schema
        .iter()
        .map(|column| (column.name.clone(), column.constraints.clone()))
        .collect()
}

fn foreign_key(ref_table: &str, ref_column: &str) -> Constraint {
    Constraint::ForeignKey {
        ref_table: ref_table.to_string(),
        ref_column: ref_column.to_string(),
    }
}

fn check(text: &str) -> Constraint {
    Constraint::Check(text.to_string())
}

#[test]
fn create_table_keeps_every_constraint_it_accepts() {
    let db = db_with(&[
        "CREATE TABLE teams (id INT PRIMARY KEY, code TEXT NOT NULL UNIQUE)",
        "CREATE TABLE players (
            id INT NULL,
            team INT REFERENCES teams (id) ON DELETE RESTRICT ON UPDATE NO ACTION,
            code TEXT,
            low INT CHECK (low >= 0) CHECK (low <> 13),
            high INT,
            nick TEXT,
            PRIMARY KEY (nick),
            UNIQUE (code),
            FOREIGN KEY (code) REFERENCES teams (code),
            CHECK (high IS NULL OR (low < high AND NOT code = 'it''s'))
        )",
    ]);

    let expected = [
        ("id", vec![Constraint::PrimaryKey]),
        ("code", vec![Constraint::NotNull, Constraint::Unique]),
    ];
    assert_eq!(
        constraints_of(&db, "teams"),
        expected.map(|(name, constraints)| (name.to_string(), constraints))
    );
    let expected = [
        ("id", vec![]),
        ("team", vec![foreign_key("teams", "id")]),
        (
            "code",
            vec![Constraint::Unique, foreign_key("teams", "code")],
        ),
        ("low", vec![check("low >= 0"), check("low <> 13")]),
        // A CHECK of the table is kept with the first column it names.
        (
            "high",
            vec![check("high IS NULL OR low < high AND NOT code = 'it''s'")],
        ),
        ("nick", vec![Constraint::PrimaryKey]),
    ];
    assert_eq!(
        constraints_of(&db, "players"),
        expected.map(|(name, constraints)| (name.to_string(), constraints))
    );
}

#[test]
fn create_table_refuses_what_it_cannot_keep() {
    let mut db = db_with(&[
        "CREATE TABLE p (id INT PRIMARY KEY, name TEXT UNIQUE, plain INT)",
        "INSERT INTO p (id) VALUES (1)",
    ]);
    for (definition, expected) in [
        // Things a constraint cannot hold.
        ("(a INT DEFAULT (b))", "Unsupported value b"),
        ("(a INT GENERATED ALWAYS AS (1) STORED)", "on column a"),
        ("(a INT PRIMARY KEY AUTOINCREMENT)", "AUTOINCREMENT"),
        ("(a INT AUTO_INCREMENT)", "AUTO_INCREMENT"),
        ("(a TEXT COLLATE nocase)", "COLLATE"),
        ("(a INT COMMENT 'x')", "COMMENT"),
        ("(a INT, b INT GENERATED ALWAYS AS (a) STORED)", "GENERATED"),
        ("(a INT CONSTRAINT positive CHECK (a > 0))", "positive"),
        ("(a INT, CONSTRAINT one_a UNIQUE (a))", "one_a"),
        ("(a INT, CONSTRAINT k PRIMARY KEY (a))", "CONSTRAINT k"),
        ("(a INT UNIQUE DEFERRABLE)", "DEFERRABLE"),
        ("(a INT, UNIQUE (a) NOT ENFORCED)", "NOT ENFORCED"),
        ("(a INT, b INT, PRIMARY KEY (a, b))", "(a, b)"),
        ("(a INT, b INT, UNIQUE (a, b))", "(a, b)"),
        ("(a INT, UNIQUE KEY name (a))", "name"),
        ("(a INT, INDEX (a))", "INDEX"),
        (
            "(a INT, b INT, FOREIGN KEY (a, b) REFERENCES p (id, plain))",
            "(a, b)",
        ),
        ("(a INT REFERENCES p)", "REFERENCES p"),
        ("(a INT REFERENCES p (id, plain))", "id, plain"),
        (
            "(a INT REFERENCES p (id) ON DELETE CASCADE)",
            "ON DELETE CASCADE",
        ),
        (
            "(a INT REFERENCES p (id) ON DELETE SET NULL)",
            "ON DELETE SET NULL",
        ),
        (
            "(a INT REFERENCES p (id) ON UPDATE CASCADE)",
            "ON UPDATE CASCADE",
        ),
        (
            "(a INT, FOREIGN KEY (a) REFERENCES p (id) ON DELETE SET DEFAULT)",
            "ON DELETE SET DEFAULT",
        ),
        ("(a INT) STRICT", "after the columns"),
        ("(a INT) WITHOUT ROWID", "after the columns"),
        ("(a INT) ENGINE=InnoDB", "after the columns"),
        ("(a INT) PARTITION BY a", "after the columns"),
        // Definitions that make no sense.
        ("", "at least one column"),
        ("()", "at least one column"),
        ("(a INT, a TEXT)", "more than once"),
        (
            "(a INT PRIMARY KEY, b INT PRIMARY KEY)",
            "more than one PRIMARY KEY",
        ),
        (
            "(a INT PRIMARY KEY, PRIMARY KEY (a))",
            "more than one PRIMARY KEY",
        ),
        ("(a INT NULL NOT NULL)", "NULL"),
        ("(a INT NULL PRIMARY KEY)", "NULL"),
        ("(a INT, PRIMARY KEY (b))", "'b'"),
        ("(a INT, UNIQUE (b))", "'b'"),
        ("(a INT, FOREIGN KEY (b) REFERENCES p (id))", "'b'"),
        // Foreign keys that could never hold.
        ("(a INT REFERENCES missing (id))", "'missing'"),
        ("(a INT REFERENCES p (height))", "p.height"),
        ("(a INT REFERENCES t (b))", "t.b"),
        ("(a TEXT REFERENCES p (id))", "'a'"),
        ("(a INT REFERENCES p (plain))", "p.plain"),
        ("(a INT, b INT REFERENCES t (a))", "t.a"),
        // Checks that cannot be evaluated.
        ("(a INT CHECK (b > 0))", "'b'"),
        ("(a INT, CHECK (b > 0))", "'b'"),
        ("(a INT CHECK (a > 'x'))", "'a'"),
        ("(a INT CHECK (a))", "'a'"),
        ("(a INT, b TEXT, CHECK (a = b))", "'a'"),
        ("(a INT CHECK (1 = 2))", "name a column"),
        ("(a INT CHECK (a > 0 AND 1 = 'x'))", "Cannot compare 1"),
        ("(a INT CHECK (a + 1))", "not a condition"),
        ("(a INT CHECK (a || 'x' = 'x'))", "|| takes TEXT"),
        ("(a INT CHECK (a IN (1, 'x')))", "'a'"),
        ("(a INT CHECK (a LIKE 'x%'))", "LIKE takes TEXT"),
        ("(a TEXT CHECK (soundex(a) > 'x'))", "soundex"),
        (
            "(a INT CHECK (COUNT(*) > 2))",
            "COUNT(*) cannot be used here",
        ),
        ("(a INT CHECK (t.a > 2))", "t.a"),
        ("(a INT CHECK (LENGTH('x') > 2))", "name a column"),
        ("(a INT CHECK (a > (SELECT 1)))", "Subqueries"),
        ("(a INT CHECK (a IN (SELECT 1)))", "Unsupported"),
        // Double quotes mark a name, as in WHERE.
        ("(a TEXT CHECK (a <> \"x\"))", "'x'"),
        ("(a INT CHECK (\"a\" > 'x'))", "'a'"),
    ] {
        let err = refused(&mut db, &format!("CREATE TABLE t {}", definition)).to_string();
        assert!(
            err.contains(expected),
            "{}: \"{}\" does not mention \"{}\"",
            definition,
            err,
            expected
        );
    }
    for (statement, expected) in [
        ("CREATE OR REPLACE TABLE t (a INT)", "OR REPLACE"),
        ("CREATE TEMPORARY TABLE t (a INT)", "TEMPORARY"),
        ("CREATE TABLE t AS SELECT * FROM p", "AS SELECT"),
        ("CREATE TABLE t (a INT) AS SELECT * FROM p", "AS SELECT"),
        ("CREATE TABLE t LIKE p", "LIKE"),
        ("CREATE TABLE t CLONE p", "CLONE"),
    ] {
        let err = refused(&mut db, statement).to_string();
        assert!(err.contains(expected), "{}: {}", statement, err);
    }
}

#[test]
fn the_public_create_table_checks_the_schema_too() {
    let mut db = db_with(&["CREATE TABLE p (id INT PRIMARY KEY, plain INT)"]);
    let int = |name: &str, constraints| {
        ColumnSchema::with_constraints(name.to_string(), "INT".to_string(), constraints)
    };
    for columns in [
        vec![],
        vec![int("a", vec![]), int("a", vec![])],
        vec![
            int("a", vec![Constraint::PrimaryKey]),
            int("b", vec![Constraint::PrimaryKey]),
        ],
        vec![int("a", vec![foreign_key("missing", "id")])],
        vec![int("a", vec![foreign_key("p", "plain")])],
        vec![int("a", vec![check("b > 0")])],
        vec![int("a", vec![check("a >")])],
        vec![int("a", vec![check("a <> \"x\"")])],
        vec![int("a", vec![check("1 = 1")])],
    ] {
        let before = db.clone();
        assert!(
            db.create_table("t", columns.clone()).is_err(),
            "{columns:?}"
        );
        assert!(db == before);
    }
    let columns = vec![
        int("a", vec![Constraint::PrimaryKey, check("a > 0")]),
        int("b", vec![foreign_key("p", "id"), foreign_key("t", "a")]),
    ];
    db.create_table("t", columns).unwrap();
}

#[test]
fn not_null_and_primary_key_refuse_a_row_without_the_value() {
    let mut db = db_with(&["CREATE TABLE t (id INT PRIMARY KEY, name TEXT NOT NULL, age INT)"]);

    violations(
        &mut db,
        "NOT NULL constraint failed: name",
        &["INSERT INTO t (id, age) VALUES (1, 30)"],
    );
    violations(
        &mut db,
        "PRIMARY KEY constraint failed: id",
        &["INSERT INTO t (name) VALUES ('Alice')"],
    );

    run(&mut db, &["INSERT INTO t (id, name) VALUES (1, 'Alice')"]);
    assert_eq!(column(&db, "t", "age"), ["NULL"]);
}

#[test]
fn unique_and_primary_key_refuse_a_repeated_value() {
    let mut db = db_with(&[
        "CREATE TABLE t (id INT PRIMARY KEY, email TEXT UNIQUE)",
        "INSERT INTO t (id, email) VALUES (1, 'a@x')",
    ]);

    violations(
        &mut db,
        "PRIMARY KEY constraint failed: id",
        &["INSERT INTO t (id, email) VALUES (1, 'b@x')"],
    );
    violations(
        &mut db,
        "UNIQUE constraint failed: email",
        &["INSERT INTO t (id, email) VALUES (2, 'a@x')"],
    );

    // Rows without a value never repeat each other.
    run(
        &mut db,
        &[
            "INSERT INTO t (id) VALUES (2)",
            "INSERT INTO t (id) VALUES (3)",
            "DELETE FROM t WHERE id = 1",
            "INSERT INTO t (id, email) VALUES (1, 'a@x')",
        ],
    );
    assert_eq!(column(&db, "t", "email"), ["NULL", "NULL", "a@x"]);
}

#[test]
fn an_update_is_judged_by_the_rows_it_leaves() {
    let mut db = db_with(&[
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT NOT NULL, email TEXT UNIQUE, age INT)",
        "INSERT INTO t (id, name, email, age) VALUES (1, 'Alice', 'a@x', 30)",
        "INSERT INTO t (id, name, email, age) VALUES (2, 'Bob', 'b@x', 25)",
        "INSERT INTO t (id, name) VALUES (3, 'Carol')",
    ]);

    run(
        &mut db,
        &[
            // The NOT NULL columns keep the value they had.
            "UPDATE t SET age = 31 WHERE id = 1",
            // A row does not collide with itself.
            "UPDATE t SET id = 1, email = 'a@x' WHERE name = 'Alice'",
        ],
    );
    violations(
        &mut db,
        "UNIQUE constraint failed: email",
        &[
            // With a row the UPDATE does not touch.
            "UPDATE t SET email = 'a@x' WHERE id = 2",
            // Between two rows of the same UPDATE.
            "UPDATE t SET email = 'z@x' WHERE id >= 2",
            "UPDATE t SET email = 'z@x'",
        ],
    );
    violations(
        &mut db,
        "PRIMARY KEY constraint failed: id",
        &["UPDATE t SET id = 3", "UPDATE t SET id = 2 WHERE id = 3"],
    );
    run(
        &mut db,
        &[
            "UPDATE t SET email = 'z@x' WHERE id > 100",
            "UPDATE t SET email = 'c@x', id = 4 WHERE id = 3",
        ],
    );
    assert_eq!(column(&db, "t", "id"), ["1", "2", "4"]);
    assert_eq!(column(&db, "t", "email"), ["a@x", "b@x", "c@x"]);
    assert_eq!(column(&db, "t", "age"), ["31", "25", "NULL"]);
}

#[test]
fn a_check_refuses_rows_it_is_false_for() {
    let mut db = db_with(&[
        "CREATE TABLE t (
            id INT,
            low INT CHECK (low >= 0),
            high INT,
            kind TEXT CHECK (kind = 'a' OR kind = 'it''s'),
            CHECK (low < high)
        )",
        "INSERT INTO t (id, low, high, kind) VALUES (1, 1, 5, 'it''s')",
    ]);

    violations(
        &mut db,
        "CHECK constraint failed: low >= 0",
        &[
            "INSERT INTO t (id, low) VALUES (2, -1)",
            "UPDATE t SET low = -1",
        ],
    );
    violations(
        &mut db,
        "CHECK constraint failed: low < high",
        &[
            "INSERT INTO t (id, low, high) VALUES (2, 5, 5)",
            // The other side of the comparison is the value already there.
            "UPDATE t SET high = 1",
            "UPDATE t SET low = 9 WHERE id = 1",
        ],
    );
    violations(
        &mut db,
        "CHECK constraint failed: kind",
        &["INSERT INTO t (id, kind) VALUES (2, 'b')"],
    );

    // Unknown, because a value is missing, is not false.
    run(
        &mut db,
        &[
            "INSERT INTO t (id, low) VALUES (2, 100)",
            "INSERT INTO t (id, high) VALUES (3, -100)",
            "INSERT INTO t (id) VALUES (4)",
            "UPDATE t SET low = 2, high = 3",
        ],
    );
    assert_eq!(column(&db, "t", "low"), ["2", "2", "2", "2"]);
}

#[test]
fn a_foreign_key_needs_the_row_it_points_to() {
    let mut db = db_with(&[
        "CREATE TABLE teams (id INT PRIMARY KEY, name TEXT)",
        "CREATE TABLE players (name TEXT, team INT REFERENCES teams (id))",
        "INSERT INTO teams (id, name) VALUES (1, 'Red')",
        "INSERT INTO teams (id, name) VALUES (2, 'Blue')",
    ]);

    violations(
        &mut db,
        "FOREIGN KEY constraint failed: team references teams.id",
        &["INSERT INTO players (name, team) VALUES ('Alice', 3)"],
    );
    run(
        &mut db,
        &[
            "INSERT INTO players (name, team) VALUES ('Alice', 1)",
            "INSERT INTO players (name, team) VALUES ('Bob', 1)",
            "INSERT INTO players (name) VALUES ('Carol')",
        ],
    );
    violations(
        &mut db,
        "FOREIGN KEY constraint failed: team references teams.id",
        &[
            "UPDATE players SET team = 3",
            "UPDATE players SET team = 3 WHERE name = 'Bob'",
        ],
    );
    run(
        &mut db,
        &[
            "UPDATE players SET name = 'Al' WHERE name = 'Alice'",
            "UPDATE players SET team = 2 WHERE name = 'Bob'",
        ],
    );
    assert_eq!(column(&db, "players", "team"), ["1", "2", "NULL"]);
}

#[test]
fn a_referenced_row_can_be_neither_deleted_nor_renumbered() {
    let mut db = db_with(&[
        "CREATE TABLE teams (id INT PRIMARY KEY, code TEXT UNIQUE, name TEXT)",
        "CREATE TABLE players (name TEXT, team INT REFERENCES teams (id))",
        "CREATE TABLE badges (code TEXT, FOREIGN KEY (code) REFERENCES teams (code))",
        "INSERT INTO teams (id, code, name) VALUES (1, 'R', 'Red')",
        "INSERT INTO teams (id, code, name) VALUES (2, 'B', 'Blue')",
        "INSERT INTO teams (id, name) VALUES (3, 'Green')",
        "INSERT INTO players (name, team) VALUES ('Alice', 1)",
        "INSERT INTO players (name) VALUES ('Carol')",
        "INSERT INTO badges (code) VALUES ('B')",
    ]);

    violations(
        &mut db,
        "FOREIGN KEY constraint failed: players.team references teams.id",
        &[
            "DELETE FROM teams WHERE id = 1",
            "DELETE FROM teams WHERE id <= 1 OR id = 3",
            "UPDATE teams SET id = 9 WHERE id = 1",
        ],
    );
    violations(
        &mut db,
        "FOREIGN KEY constraint failed: badges.code references teams.code",
        &[
            "DELETE FROM teams WHERE id = 2",
            "UPDATE teams SET code = 'X' WHERE id = 2",
        ],
    );
    violations(
        &mut db,
        "FOREIGN KEY constraint failed",
        &["DELETE FROM teams"],
    );

    run(
        &mut db,
        &[
            // Nothing points to these values.
            "UPDATE teams SET name = 'Crimson', id = 1, code = 'RR' WHERE id = 1",
            "UPDATE teams SET id = 7 WHERE id = 2",
            "DELETE FROM teams WHERE id = 3",
            // Once nothing points to it, the row can go.
            "DELETE FROM players WHERE team = 1",
            "DELETE FROM teams WHERE id = 1",
        ],
    );
    assert_eq!(column(&db, "teams", "id"), ["7"]);
}

#[test]
fn a_foreign_key_can_point_to_its_own_table() {
    let mut db = db_with(&[
        "CREATE TABLE people (id INT PRIMARY KEY, boss INT REFERENCES people (id))",
        // A row may point to itself.
        "INSERT INTO people (id, boss) VALUES (1, 1)",
        "INSERT INTO people (id, boss) VALUES (2, 1)",
        "INSERT INTO people (id) VALUES (3)",
    ]);

    violations(
        &mut db,
        "FOREIGN KEY constraint failed",
        &[
            "INSERT INTO people (id, boss) VALUES (4, 5)",
            "UPDATE people SET boss = 5 WHERE id = 3",
            "DELETE FROM people WHERE id = 1",
            "UPDATE people SET id = 9 WHERE id = 1",
        ],
    );
    run(
        &mut db,
        &[
            "UPDATE people SET id = 8 WHERE id = 2",
            "DELETE FROM people WHERE id = 3",
            // The rows that point to each other leave together.
            "DELETE FROM people",
        ],
    );
    assert!(db.tables["people"].rows.is_empty());
}

#[test]
fn a_type_error_is_reported_before_the_constraints() {
    let mut db = db_with(&["CREATE TABLE t (id INT PRIMARY KEY, age INT CHECK (age > 0))"]);

    assert!(matches!(
        refused(&mut db, "INSERT INTO t (age) VALUES ('x')"),
        FerrousDBError::TypeMismatch(column) if column == "age"
    ));
    assert!(matches!(
        refused(&mut db, "INSERT INTO t (height) VALUES (1)"),
        FerrousDBError::ColumnNotFound(column) if column == "height"
    ));
    assert!(matches!(
        refused(&mut db, "INSERT INTO missing (id) VALUES (1)"),
        FerrousDBError::TableNotFound(_)
    ));
    assert!(matches!(
        refused(&mut db, "UPDATE missing SET id = 1"),
        FerrousDBError::TableNotFound(_)
    ));
}

#[test]
fn constraints_are_still_enforced_after_reopening() {
    let dir = TempDir::new();
    let schema = {
        let mut db = FerrousDB::open(dir.db_file()).unwrap();
        run(
            &mut db,
            &[
                "CREATE TABLE teams (id INT PRIMARY KEY, name TEXT NOT NULL UNIQUE)",
                "CREATE TABLE players (
                    id INT PRIMARY KEY,
                    team INT REFERENCES teams (id),
                    age INT CHECK (age >= 18 AND age <> 99)
                )",
                "INSERT INTO teams (id, name) VALUES (1, 'Red')",
                "INSERT INTO players (id, team, age) VALUES (1, 1, 20)",
            ],
        );
        (constraints_of(&db, "teams"), constraints_of(&db, "players"))
    };

    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(
        (constraints_of(&db, "teams"), constraints_of(&db, "players")),
        schema
    );
    let on_disk = fs::read(dir.db_file()).unwrap();
    violations(
        &mut db,
        "constraint failed",
        &[
            "INSERT INTO teams (id, name) VALUES (1, 'Blue')",
            "INSERT INTO teams (id, name) VALUES (2, 'Red')",
            "INSERT INTO teams (id) VALUES (2)",
            "INSERT INTO players (id, team) VALUES (2, 2)",
            "INSERT INTO players (id, age) VALUES (2, 99)",
            "UPDATE players SET age = 17",
            "DELETE FROM teams",
        ],
    );
    // A refused statement leaves the file alone as well.
    assert!(fs::read(dir.db_file()).unwrap() == on_disk);
    run(
        &mut db,
        &["INSERT INTO players (id, team, age) VALUES (2, 1, 18)"],
    );
}

#[test]
fn a_database_whose_rows_break_constraints_opens() {
    let dir = TempDir::new();
    let text = |value: &str| DataType::Text(value.to_string());
    let column_of = |name: &str, data_type: &str, constraints| {
        ColumnSchema::with_constraints(name.to_string(), data_type.to_string(), constraints)
    };
    let mut users = Table::new(
        "users".to_string(),
        vec![
            column_of("id", "int", vec![Constraint::PrimaryKey]),
            column_of("name", "VARCHAR(9)", vec![Constraint::NotNull]),
            column_of("age", "INT", vec![check("age > 0")]),
            column_of("team", "INT", vec![foreign_key("teams", "id")]),
        ],
    );
    let int = DataType::Integer;
    for values in [
        vec![Some(int(1)), Some(text("a"))],
        vec![Some(int(1)), Some(text("b"))],
        vec![None, Some(text("c")), Some(int(-5))],
        vec![Some(int(2)), None, None, Some(int(7))],
    ] {
        users.add_row(values).unwrap();
    }
    let odd = Table::new(
        "odd".to_string(),
        vec![column_of("a", "INT", vec![check("lower(a) = 'x'")])],
    );
    {
        let mut db = FerrousDB::open(dir.db_file()).unwrap();
        for table in [users, odd] {
            db.tables.insert(table.name.clone(), table);
        }
        // Saves the tables above.
        run(&mut db, &["CREATE TABLE teams (id INT PRIMARY KEY)"]);
    }

    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(column(&db, "users", "id"), ["1", "1", "NULL", "2"]);
    // The rows already there do not stop statements that leave them alone.
    run(
        &mut db,
        &[
            "INSERT INTO users (id, name, age) VALUES (3, 'd', 1)",
            "UPDATE users SET age = 40 WHERE id = 1",
            "INSERT INTO teams (id) VALUES (8)",
            "DELETE FROM teams WHERE id = 8",
            // They can also be put right.
            "UPDATE users SET id = 10 WHERE name = 'a'",
            "UPDATE users SET id = 4, age = 5 WHERE name = 'c'",
        ],
    );
    violations(
        &mut db,
        "constraint failed",
        &[
            "INSERT INTO users (id, name) VALUES (1, 'e')",
            "INSERT INTO users (name) VALUES ('e')",
            "INSERT INTO users (id, name, age) VALUES (5, 'e', 0)",
            "UPDATE users SET age = 1 WHERE id = 2",
        ],
    );
    // A CHECK that cannot be evaluated is reported, never skipped.
    let err = refused(&mut db, "INSERT INTO odd (a) VALUES (1)").to_string();
    assert!(err.contains("lower(a) = 'x'"), "{err}");
    run(&mut db, &["DELETE FROM odd", "SELECT * FROM odd"]);

    // The types have the one spelling they are kept in.
    assert_eq!(db.tables["users"].schema[1].data_type, "TEXT");
    run(
        &mut db,
        &["CREATE TABLE notes (user INT REFERENCES users (id))"],
    );
}

#[test]
fn a_check_too_long_to_read_is_refused() {
    let terms: Vec<String> = (0..20_000).map(|n| format!("a <> {}", n)).collect();
    let mut db = FerrousDB::in_memory();

    let statement = format!(
        "CREATE TABLE t (a INT CHECK ({}))",
        terms[..40].join(" AND ")
    );
    run(&mut db, &[&statement, "INSERT INTO t (a) VALUES (50)"]);
    violations(
        &mut db,
        "CHECK constraint failed",
        &["INSERT INTO t (a) VALUES (39)"],
    );

    let statement = format!("CREATE TABLE u (a INT CHECK ({}))", terms.join(" AND "));
    refused(&mut db, &statement);
}
