//! Values of the columns that a new row leaves out.

mod common;

use common::{run_all, text, values, TempDir};
use ferrous_db::{
    params, Alteration, ColumnSchema, Constraint, DataType, FerrousDB, FerrousDBError, Real,
    RowEdits, RowUpdate,
};

const TABLE: &str = "CREATE TABLE t (id INT PRIMARY KEY, n INT DEFAULT -5, name TEXT NOT NULL \
     DEFAULT 'it''s', price REAL DEFAULT 1 + 1, on_sale BOOLEAN DEFAULT true, raw BLOB DEFAULT \
     x'0aff', plain TEXT, none INT DEFAULT NULL)";

fn db(statements: &[&str]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    run_all(&mut db, statements);
    db
}

/// The rows of a query as text, the values of each with a bar between them.
fn rows(db: &FerrousDB, sql: &str) -> Vec<String> {
    let result = db.query(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    let text = |value: &Option<DataType>| match value {
        Some(value) => value.get_value(),
        None => "NULL".to_string(),
    };
    let rows = result.rows.iter();
    rows.map(|row| row.iter().map(text).collect::<Vec<_>>().join("|"))
        .collect()
}

fn refused(db: &mut FerrousDB, statements: &[(&str, &str)]) {
    let before = db.clone();
    for (sql, words) in statements {
        let err = match db.execute(sql) {
            Ok(output) => panic!("{sql} was accepted: {output}"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains(words), "{sql}: {err}");
        assert!(*db == before, "{sql}");
    }
}

const ALL_DEFAULT: &str = "-5|it's|2.0|true|x'0AFF'|NULL|NULL";

#[test]
fn a_column_that_is_left_out_has_its_default() {
    let mut db = db(&[TABLE]);
    run_all(
        &mut db,
        &[
            "INSERT INTO t (id) VALUES (1), (2)",
            "INSERT INTO t (id, n, plain) VALUES (3, NULL, 'x')",
            "INSERT INTO t VALUES (4, 1, 'y', 2.5, false, x'00', 'z', 0)",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT * FROM t"),
        [
            format!("1|{ALL_DEFAULT}"),
            format!("2|{ALL_DEFAULT}"),
            "3|NULL|it's|2.0|true|x'0AFF'|x|NULL".to_string(),
            "4|1|y|2.5|false|x'00'|z|0".to_string(),
        ]
    );
    // NULL is a value that is given.
    refused(
        &mut db,
        &[
            ("INSERT INTO t (id, name) VALUES (9, NULL)", "NOT NULL"),
            ("INSERT INTO t (n) VALUES (9)", "PRIMARY KEY"),
        ],
    );
}

#[test]
fn the_word_stands_for_the_default() {
    let mut db = db(&[TABLE]);
    run_all(
        &mut db,
        &[
            "INSERT INTO t VALUES (1, DEFAULT, default, DEFAULT, DEFAULT, DEFAULT, DEFAULT, DEFAULT)",
            "INSERT INTO t (n, id) VALUES (DEFAULT, 2), (7, 3), (NULL, 4)",
            "CREATE TABLE u (a INT DEFAULT 3, b TEXT)",
            "INSERT INTO u DEFAULT VALUES",
            "INSERT INTO u DEFAULT VALUES;",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT * FROM t WHERE id = 1"),
        [format!("1|{ALL_DEFAULT}")]
    );
    assert_eq!(rows(&db, "SELECT n FROM t"), ["-5", "-5", "7", "NULL"]);
    assert_eq!(rows(&db, "SELECT * FROM u"), ["3|NULL", "3|NULL"]);
    run_all(
        &mut db,
        &[
            "UPDATE t SET n = DEFAULT, plain = DEFAULT, name = name || '!' WHERE id > 2",
            "UPDATE u SET a = 9",
            "UPDATE u SET a = DEFAULT",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT n, name FROM t WHERE id > 2"),
        ["-5|it's!", "-5|it's!"]
    );
    assert_eq!(rows(&db, "SELECT a FROM u"), ["3", "3"]);
    db.execute_with("INSERT INTO u VALUES (DEFAULT, ?)", params!["p"])
        .unwrap();
    assert_eq!(rows(&db, "SELECT a FROM u WHERE b = 'p'"), ["3"]);
    refused(
        &mut db,
        &[
            ("INSERT INTO t DEFAULT VALUES", "PRIMARY KEY"),
            (
                "INSERT INTO t (id, n) VALUES (9, DEFAULT + 1)",
                "Unsupported value DEFAULT",
            ),
            ("SELECT DEFAULT FROM t", "Column 'DEFAULT' not found"),
            (
                "INSERT INTO u (nothing) VALUES (DEFAULT)",
                "Column 'nothing' not found",
            ),
            (
                "UPDATE u SET nothing = DEFAULT",
                "Column 'nothing' not found",
            ),
            ("UPDATE t SET id = DEFAULT", "PRIMARY KEY"),
        ],
    );
    // A column of that name needs its quotes.
    run_all(
        &mut db,
        &[
            "CREATE TABLE d (\"default\" INT DEFAULT 1, b INT)",
            "INSERT INTO d VALUES (DEFAULT, 5)",
            "UPDATE d SET b = \"default\" + 10",
        ],
    );
    assert_eq!(rows(&db, "SELECT * FROM d"), ["1|11"]);
}

#[test]
fn a_default_has_to_be_one_value_that_fits() {
    let mut db = db(&[]);
    for (definition, words) in [
        ("a INT DEFAULT 'x'", "Type mismatch for column 'a'"),
        ("a INT DEFAULT 1.5", "Type mismatch for column 'a'"),
        ("a TEXT DEFAULT 1", "Type mismatch for column 'a'"),
        ("a BOOLEAN DEFAULT 1", "Type mismatch for column 'a'"),
        (
            "a REAL DEFAULT 9007199254740993",
            "Type mismatch for column 'a'",
        ),
        ("a BLOB DEFAULT 'x'", "Type mismatch for column 'a'"),
        ("a INT DEFAULT 1 DEFAULT 2", "more than one DEFAULT"),
        ("a INT DEFAULT b, b INT", "Unsupported value b"),
        ("a INT DEFAULT \"b\"", "single quotes"),
        ("a INT DEFAULT 1 / 0", "divides by zero"),
        ("a INT DEFAULT COUNT(*)", "COUNT(*)"),
        ("a INT DEFAULT (SELECT 1)", "Subqueries"),
        ("a INT DEFAULT nextval('x')", "Unknown function nextval"),
        ("a INT DEFAULT DEFAULT", "Unsupported value DEFAULT"),
        ("a INT DEFAULT ?", "has 1 parameter"),
    ] {
        refused(
            &mut db,
            &[(&format!("CREATE TABLE t ({definition})"), words)],
        );
    }
    let wrong = ColumnSchema::with_constraints(
        "a".to_string(),
        "INT".to_string(),
        vec![Constraint::Default(text("x"))],
    );
    assert!(matches!(
        db.create_table("t", vec![wrong]),
        Err(FerrousDBError::TypeMismatch(column)) if column == "a"
    ));
    let twice = ColumnSchema::with_constraints(
        "a".to_string(),
        "INT".to_string(),
        vec![Constraint::Default(DataType::Integer(1)); 2],
    );
    assert!(db.create_table("t", vec![twice]).is_err());
    // A whole number is a REAL in a column of them.
    let whole = ColumnSchema::with_constraints(
        "a".to_string(),
        "FLOAT".to_string(),
        vec![Constraint::Default(DataType::Integer(2))],
    );
    db.create_table("t", vec![whole]).unwrap();
    let real = DataType::Real(Real::new(2.0).unwrap());
    let column = &db.tables["t"].schema[0];
    assert_eq!(column.constraints, [Constraint::Default(real.clone())]);
    assert_eq!(column.default_value(), Some(&real));
}

#[test]
fn the_other_constraints_hold_for_a_default() {
    let mut db = db(&[
        "CREATE TABLE p (id INT PRIMARY KEY)",
        "INSERT INTO p VALUES (1)",
        "CREATE TABLE t (a INT DEFAULT -1 CHECK (a > 0), b INT DEFAULT 1 UNIQUE, \
         c INT DEFAULT 1 REFERENCES p (id))",
        "INSERT INTO t (a) VALUES (5)",
    ]);
    refused(
        &mut db,
        &[
            ("INSERT INTO t (b) VALUES (2)", "CHECK"),
            ("INSERT INTO t (a) VALUES (6)", "UNIQUE"),
            ("INSERT INTO t DEFAULT VALUES", "CHECK"),
            ("INSERT INTO t (a, b, c) VALUES (1, 2, 9)", "FOREIGN KEY"),
            ("DELETE FROM p", "FOREIGN KEY"),
        ],
    );
    run_all(&mut db, &["INSERT INTO t (a, b) VALUES (7, 8)"]);
    assert_eq!(rows(&db, "SELECT * FROM t"), ["5|1|1", "7|8|1"]);
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn it_is_written_back_as_it_was_read_and_kept_in_the_file() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(&mut db, &[TABLE]);
    let written = |db: &FerrousDB| -> Vec<String> {
        let schema = &db.tables["t"].schema;
        schema.iter().map(|column| column.to_sql()).collect()
    };
    let expected = [
        "id INTEGER PRIMARY KEY",
        "n INTEGER DEFAULT -5",
        "name TEXT NOT NULL DEFAULT 'it''s'",
        "price REAL DEFAULT 2.0",
        "on_sale BOOLEAN DEFAULT true",
        "raw BLOB DEFAULT x'0AFF'",
        "plain TEXT",
        "none INTEGER",
    ];
    assert_eq!(written(&db), expected);
    for column in &db.tables["t"].schema {
        assert_eq!(column.to_sql().parse::<ColumnSchema>().unwrap(), *column);
        assert_eq!(column.to_string().parse::<ColumnSchema>().unwrap(), *column);
    }
    let copy = FerrousDB::from_bytes(&db.to_bytes().unwrap()).unwrap();
    assert_eq!(copy.tables, db.tables);
    drop(db);

    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(written(&db), expected);
    run_all(&mut db, &["INSERT INTO t (id) VALUES (1)"]);
    assert_eq!(rows(&db, "SELECT * FROM t"), [format!("1|{ALL_DEFAULT}")]);
    assert!(db.check_integrity().problems.is_empty());
    let log = std::fs::read_to_string(dir.path().join("ferrousdb.log")).unwrap();
    assert!(log.contains("INSERT INTO t (id) VALUES (1)"), "{log}");
    run_all(
        &mut db,
        &[
            "INSERT INTO t (id, n) VALUES (2, DEFAULT)",
            "UPDATE t SET n = DEFAULT",
        ],
    );
    let log = std::fs::read_to_string(dir.path().join("ferrousdb.log")).unwrap();
    assert!(log.contains("VALUES (2, DEFAULT)"), "{log}");
    assert!(log.contains("\"n\":\"DEFAULT\""), "{log}");
}

#[test]
fn a_file_without_defaults_is_what_it_was() {
    let mut plain = db(&[
        "CREATE TABLE t (a INT NOT NULL, b TEXT)",
        "INSERT INTO t VALUES (1, 'x')",
    ]);
    let before = plain.to_bytes().unwrap();
    run_all(
        &mut plain,
        &[
            "ALTER TABLE t MODIFY COLUMN b TEXT DEFAULT 'y'",
            "ALTER TABLE t MODIFY COLUMN b TEXT",
        ],
    );
    assert_eq!(plain.to_bytes().unwrap(), before);
}

#[test]
fn a_new_column_fills_the_rows_with_its_default() {
    let mut db = db(&[
        "CREATE TABLE t (id INT PRIMARY KEY)",
        "INSERT INTO t VALUES (1), (2)",
        "ALTER TABLE t ADD COLUMN n INT NOT NULL DEFAULT 0, ADD COLUMN s TEXT DEFAULT 'a' FIRST, \
         ADD COLUMN r REAL DEFAULT 3, ADD COLUMN x TEXT",
    ]);
    assert_eq!(
        rows(&db, "SELECT * FROM t"),
        ["a|1|0|3.0|NULL", "a|2|0|3.0|NULL"]
    );
    run_all(&mut db, &["INSERT INTO t (id) VALUES (3)"]);
    assert_eq!(
        rows(&db, "SELECT * FROM t WHERE id = 3"),
        ["a|3|0|3.0|NULL"]
    );
    refused(
        &mut db,
        &[
            ("ALTER TABLE t ADD COLUMN y INT NOT NULL", "NOT NULL"),
            ("ALTER TABLE t ADD COLUMN y INT DEFAULT 1 UNIQUE", "UNIQUE"),
            (
                "ALTER TABLE t ADD COLUMN y INT DEFAULT 1 CHECK (y > 1)",
                "CHECK",
            ),
            (
                "ALTER TABLE t ADD COLUMN y INT DEFAULT 'x'",
                "Type mismatch for column 'y'",
            ),
            (
                "ALTER TABLE t MODIFY COLUMN n INT DEFAULT 'x'",
                "Type mismatch for column 'n'",
            ),
            (
                "ALTER TABLE t MODIFY COLUMN n TEXT DEFAULT 0",
                "Type mismatch for column 'n'",
            ),
        ],
    );
    // The rows there are keep what they have.
    run_all(
        &mut db,
        &[
            "ALTER TABLE t MODIFY COLUMN x TEXT DEFAULT 'new'",
            "ALTER TABLE t RENAME COLUMN x TO z",
            "INSERT INTO t (id) VALUES (4)",
            "ALTER TABLE t MODIFY COLUMN n TEXT DEFAULT 'zero'",
            "INSERT INTO t (id) VALUES (5)",
            "ALTER TABLE t MODIFY COLUMN z TEXT",
            "INSERT INTO t (id) VALUES (6)",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT id, n, z FROM t"),
        [
            "1|0|NULL",
            "2|0|NULL",
            "3|0|NULL",
            "4|0|new",
            "5|zero|new",
            "6|zero|NULL"
        ]
    );
    db.alter_table(
        "t",
        &[Alteration::AddColumn {
            column: "q INT DEFAULT 7".parse().unwrap(),
            place: None,
        }],
    )
    .unwrap();
    assert_eq!(rows(&db, "SELECT DISTINCT q FROM t"), ["7"]);
    run_all(
        &mut db,
        &[
            "BEGIN",
            "ALTER TABLE t ADD COLUMN w INT DEFAULT 1",
            "ROLLBACK",
        ],
    );
    assert!(db.query("SELECT w FROM t").is_err());
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn the_library_uses_it_too() {
    let mut db = db(&[TABLE]);
    db.insert_into("t", values(&[("id", DataType::Integer(1))]))
        .unwrap();
    db.insert_many(
        "t",
        vec![
            values(&[("id", DataType::Integer(2)), ("n", DataType::Integer(0))]),
            values(&[("id", DataType::Integer(3)), ("plain", text("p"))]),
        ],
    )
    .unwrap();
    let edits = RowEdits {
        updates: vec![RowUpdate {
            row: 1,
            values: [("name".to_string(), Some(text("changed")))].into(),
        }],
        // What is left out, and what is said to be NULL.
        inserts: vec![
            [("id".to_string(), Some(DataType::Integer(4)))].into(),
            [
                ("id".to_string(), Some(DataType::Integer(5))),
                ("n".to_string(), None),
                ("raw".to_string(), None),
            ]
            .into(),
        ],
        ..Default::default()
    };
    db.edit_rows(&[("t", &edits)]).unwrap();
    assert_eq!(
        rows(&db, "SELECT * FROM t"),
        [
            "1|-5|changed|2.0|true|x'0AFF'|NULL|NULL".to_string(),
            "2|0|it's|2.0|true|x'0AFF'|NULL|NULL".to_string(),
            "3|-5|it's|2.0|true|x'0AFF'|p|NULL".to_string(),
            format!("4|{ALL_DEFAULT}"),
            "5|NULL|it's|2.0|true|NULL|NULL|NULL".to_string(),
        ]
    );
    // A default that breaks a constraint is the fault of the row.
    run_all(&mut db, &["CREATE TABLE u (a INT, b INT DEFAULT 1 UNIQUE)"]);
    let edits = RowEdits {
        inserts: vec![
            [("a".to_string(), Some(DataType::Integer(1)))].into(),
            [("a".to_string(), Some(DataType::Integer(2)))].into(),
        ],
        ..Default::default()
    };
    let before = db.clone();
    let err = db.edit_rows(&[("u", &edits)]).unwrap_err();
    assert!(err.to_string().contains("UNIQUE"), "{err}");
    assert!(db == before);
}
