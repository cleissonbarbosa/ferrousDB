//! Values of the columns that a new row leaves out.

mod common;

use std::collections::HashMap;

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

// ------------------------------------------------- computed for each row

const IDS: &str =
    "CREATE TABLE ids (id TEXT PRIMARY KEY NOT NULL DEFAULT (lower(hex(randomblob(16)))), \
     n INT, made TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, changed TEXT DEFAULT current_timestamp, \
     raw BLOB DEFAULT (randomblob(4)), CHECK (changed >= made))";

fn only(db: &FerrousDB, sql: &str) -> Vec<String> {
    rows(db, sql)
}

#[test]
fn one_that_is_not_the_same_is_computed_for_each_row() {
    let mut db = db(&[
        IDS,
        "INSERT INTO ids (n) VALUES (1), (2), (3)",
        "INSERT INTO ids DEFAULT VALUES",
        "INSERT INTO ids VALUES (DEFAULT, 5, DEFAULT, DEFAULT, NULL)",
        "INSERT INTO ids VALUES (LOWER(HEX(randomblob(2))), 6, CURRENT_TIMESTAMP, 'z', randomblob(1))",
    ]);
    let ids = only(&db, "SELECT DISTINCT id FROM ids WHERE LENGTH(id) = 32");
    assert_eq!(ids.len(), 5);
    assert!(ids
        .iter()
        .flat_map(|id| id.chars())
        .all(|c| c.is_ascii_hexdigit()));
    assert_eq!(only(&db, "SELECT COUNT(DISTINCT raw) FROM ids"), ["5"]);
    // A statement has one time.
    assert_eq!(
        only(&db, "SELECT COUNT(*) FROM ids WHERE made = changed"),
        ["5"]
    );
    assert_eq!(
        only(
            &db,
            "SELECT COUNT(*) FROM ids WHERE made <= CURRENT_TIMESTAMP AND LENGTH(made) = 19"
        ),
        ["6"]
    );
    assert_eq!(
        only(&db, "SELECT raw IS NULL FROM ids WHERE n = 5"),
        ["true"]
    );

    run_all(
        &mut db,
        &[
            "UPDATE ids SET id = DEFAULT, raw = DEFAULT, changed = DEFAULT",
            "UPDATE ids SET n = 0, raw = randomblob(8) WHERE n IS NOT NULL",
            "ALTER TABLE ids ADD COLUMN other BLOB NOT NULL UNIQUE DEFAULT (randomblob(9))",
        ],
    );
    assert_eq!(
        only(
            &db,
            "SELECT COUNT(DISTINCT id), COUNT(DISTINCT raw) FROM ids"
        ),
        ["6|6"]
    );
    assert_eq!(
        only(&db, "SELECT COUNT(*) FROM ids WHERE LENGTH(id) = 32"),
        ["6"]
    );
    assert_eq!(only(&db, "SELECT COUNT(DISTINCT other) FROM ids"), ["6"]);
}

#[test]
fn the_library_computes_them_too() {
    let mut db = db(&[IDS]);
    db.insert_many(
        "ids",
        vec![
            values(&[("n", DataType::Integer(1))]),
            values(&[("n", DataType::Integer(2))]),
        ],
    )
    .unwrap();
    let edits = RowEdits {
        inserts: vec![
            HashMap::from([("n".to_string(), Some(DataType::Integer(3)))]),
            HashMap::from([("raw".to_string(), None)]),
        ],
        ..RowEdits::default()
    };
    db.edit_rows(&[("ids", &edits)]).unwrap();
    assert_eq!(only(&db, "SELECT COUNT(DISTINCT id) FROM ids"), ["4"]);
    assert_eq!(
        only(&db, "SELECT COUNT(*) FROM ids WHERE raw IS NULL"),
        ["1"]
    );
    db.execute_with(
        "INSERT INTO ids (n, changed) VALUES (?, CURRENT_TIMESTAMP)",
        params![9],
    )
    .unwrap();
    assert_eq!(
        only(&db, "SELECT made = changed FROM ids WHERE n = 9"),
        ["true"]
    );

    let column = &db.tables["ids"].schema[0];
    assert!(column.has_default() && column.default_value().is_none());
    assert_eq!(
        column.default_expression(),
        Some("LOWER(HEX(RANDOMBLOB(16)))")
    );
    // What is always the same is kept as the value it is, and NULL is no default.
    let written = |text: &str| vec![Constraint::DefaultExpression(text.to_string())];
    let column = |name: &str, kind: &str, text: &str| {
        ColumnSchema::with_constraints(name.to_string(), kind.to_string(), written(text))
    };
    db.create_table(
        "t",
        vec![
            column("a", "INT", "1 + 1"),
            column("b", "TEXT", "NULLIF('x', 'x')"),
            column("c", "BLOB", "randomblob( 2 )"),
        ],
    )
    .unwrap();
    let kept: Vec<String> = db.tables["t"]
        .schema
        .iter()
        .map(ColumnSchema::to_sql)
        .collect();
    assert_eq!(
        kept,
        [
            "a INTEGER DEFAULT 2",
            "b TEXT",
            "c BLOB DEFAULT (RANDOMBLOB(2))"
        ]
    );
}

#[test]
fn one_that_cannot_be_is_refused() {
    let mut db = db(&["CREATE TABLE t (a INT)", "INSERT INTO t VALUES (1)"]);
    refused(
        &mut db,
        &[
            (
                "CREATE TABLE u (a INT DEFAULT CURRENT_TIMESTAMP)",
                "Type mismatch for column 'a'",
            ),
            (
                "CREATE TABLE u (a TEXT DEFAULT (randomblob(4)))",
                "Type mismatch for column 'a'",
            ),
            (
                "CREATE TABLE u (a BLOB DEFAULT (randomblob('x')))",
                "RANDOMBLOB takes INTEGER",
            ),
            (
                "CREATE TABLE u (a BLOB DEFAULT (randomblob(b)), b INT)",
                "Unsupported value b",
            ),
            (
                "CREATE TABLE u (a TEXT DEFAULT CURRENT_TIMESTAMP DEFAULT 'x')",
                "more than one DEFAULT",
            ),
            (
                "CREATE TABLE u (a TEXT DEFAULT CURRENT_TIMESTAMP, CHECK (a < CURRENT_TIMESTAMP))",
                "A CHECK cannot use CURRENT_TIMESTAMP",
            ),
            (
                "CREATE TABLE u (a TEXT, b TEXT AS (a) STORED DEFAULT CURRENT_TIMESTAMP)",
                "cannot have a DEFAULT",
            ),
            (
                "CREATE TABLE u (a TEXT DEFAULT CURRENT_TIMESTAMP())",
                "Unsupported call",
            ),
            (
                "CREATE TABLE u (a TEXT DEFAULT CURRENT_DATE())",
                "Unsupported call",
            ),
            (
                "CREATE TABLE u (a TEXT DEFAULT CURRENT_DATE, CHECK (a <= date('now')))",
                "A CHECK cannot use 'now', which is not the same each time",
            ),
            (
                "ALTER TABLE t ADD COLUMN b INT NOT NULL DEFAULT (CAST(CURRENT_TIMESTAMP AS INT))",
                "cannot be read as INTEGER",
            ),
            (
                "INSERT INTO t VALUES (CURRENT_TIMESTAMP)",
                "Type mismatch for column 'a'",
            ),
            (
                "INSERT INTO t VALUES (randomblob(0))",
                "RANDOMBLOB cannot make 0 bytes",
            ),
            ("SELECT randomblob(-1)", "RANDOMBLOB cannot make -1 bytes"),
            (
                "SELECT randomblob(999999999999)",
                "more than 268435456 bytes",
            ),
            ("SELECT randomblob(1, 2)", "RANDOMBLOB takes 1 value, not 2"),
            (
                "SELECT a FROM t ORDER BY CURRENT_TIMESTAMP",
                "the same for every row",
            ),
        ],
    );
    assert_eq!(only(&db, "SELECT a FROM t ORDER BY randomblob(4)"), ["1"]);
    assert_eq!(
        only(&db, "SELECT CURRENT_TIMESTAMP = CURRENT_TIMESTAMP"),
        ["true"]
    );
    // One that fails is only computed for the rows that need it.
    run_all(
        &mut db,
        &[
            "CREATE TABLE u (a INT, b INT DEFAULT (CAST(CURRENT_TIMESTAMP AS INT)))",
            "INSERT INTO u VALUES (1, 2)",
        ],
    );
    refused(
        &mut db,
        &[("INSERT INTO u (a) VALUES (1)", "cannot be read as INTEGER")],
    );
}

#[test]
fn one_that_is_computed_is_kept_in_the_file() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(&mut db, &[IDS, "INSERT INTO ids (n) VALUES (1)"]);
    let saved = db.to_bytes().unwrap();
    drop(db);
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(db.to_bytes().unwrap(), saved);
    let kept = b"\x08\x11CURRENT_TIMESTAMP";
    assert!(saved.windows(kept.len()).any(|window| window == kept));
    run_all(&mut db, &["INSERT INTO ids (n) VALUES (2)"]);
    assert_eq!(only(&db, "SELECT COUNT(DISTINCT id) FROM ids"), ["2"]);
    assert!(db.check_integrity().problems.is_empty());
    for column in &db.tables["ids"].schema {
        assert_eq!(column.to_sql().parse::<ColumnSchema>().unwrap(), *column);
    }
}

#[test]
fn the_time_is_that_of_the_statement_in_a_view_too() {
    let db = db(&[
        IDS,
        "INSERT INTO ids (n) VALUES (1), (2)",
        "CREATE VIEW now AS SELECT n, CURRENT_TIMESTAMP AS at FROM ids WHERE made <= CURRENT_TIMESTAMP",
    ]);
    assert_eq!(
        only(&db, "SELECT COUNT(DISTINCT at), COUNT(*) FROM now"),
        ["1|2"]
    );
}
