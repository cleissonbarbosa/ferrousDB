//! Columns whose values are computed from the others of their row.

mod common;

use std::process::Command;

use common::{run_all, text, values, TempDir};
use ferrous_db::{
    params, Alteration, ColumnSchema, Constraint, DataType, EditedRow, Fault, FerrousDB,
    FerrousDBError, RowEdits, RowUpdate,
};

const LEVEL: &str = "CASE WHEN risk_score >= 90 THEN 'critical' WHEN risk_score >= 70 THEN 'high' \
                     WHEN risk_score >= 40 THEN 'medium' ELSE 'low' END";

/// The table of the script that first asked for this.
fn risk() -> String {
    format!(
        "CREATE TABLE r (risk_score INT, risk_level VARCHAR(10) GENERATED ALWAYS AS ({LEVEL}) \
         STORED)"
    )
}

const SUMS: &str = "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, total INT GENERATED ALWAYS \
     AS (a + b) STORED, name TEXT, shout TEXT GENERATED ALWAYS AS (UPPER(name)) STORED)";

const GIVEN: &str = "is generated and cannot be given a value";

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

/// The columns of a table as `.schema` writes them.
fn written(db: &FerrousDB, table: &str) -> Vec<String> {
    let schema = &db.tables[table].schema;
    schema.iter().map(|column| column.to_sql()).collect()
}

#[test]
fn it_is_computed_when_a_row_is_added() {
    let mut db = db(&[&risk()]);
    run_all(
        &mut db,
        &[
            "INSERT INTO r (risk_score) VALUES (95), (70), (40), (0)",
            "INSERT INTO r (risk_score) VALUES (NULL)",
            // The word stands for what is computed, and is all that can be
            // written in its place.
            "INSERT INTO r VALUES (89, DEFAULT), (90, default)",
            "INSERT INTO r (risk_level, risk_score) VALUES (DEFAULT, 39)",
            "INSERT INTO r DEFAULT VALUES",
        ],
    );
    db.execute_with("INSERT INTO r (risk_score) VALUES (?)", params![75])
        .unwrap();
    assert_eq!(
        rows(&db, "SELECT * FROM r"),
        [
            "95|critical",
            "70|high",
            "40|medium",
            "0|low",
            "NULL|low",
            "89|high",
            "90|critical",
            "39|low",
            "NULL|low",
            "75|high",
        ]
    );
    // It is a column like the others for what reads the rows.
    assert_eq!(
        rows(
            &db,
            "SELECT risk_score FROM r WHERE risk_level = 'high' ORDER BY risk_score"
        ),
        ["70", "75", "89"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT risk_level, COUNT(*) FROM r GROUP BY risk_level ORDER BY risk_level"
        ),
        ["critical|2", "high|3", "low|4", "medium|1"]
    );
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn it_is_of_the_type_of_its_column() {
    let db = db(&[
        "CREATE TABLE s (shout TEXT GENERATED ALWAYS AS (UPPER(name) || '!') STORED, a INT, \
         name TEXT, twice INT AS (a * 2) STORED, big BOOLEAN GENERATED ALWAYS AS (a > 1) STORED, \
         half REAL GENERATED ALWAYS AS (a / 2.0) STORED, whole REAL GENERATED ALWAYS AS (a + 1) \
         STORED, same TEXT GENERATED ALWAYS AS ('x' || 'y') STORED, nothing INT GENERATED ALWAYS \
         AS (NULL) STORED, raw BLOB GENERATED ALWAYS AS (x'0aff') STORED)",
        "INSERT INTO s (a, name) VALUES (3, 'ana'), (NULL, NULL)",
    ]);
    assert_eq!(
        rows(&db, "SELECT * FROM s"),
        [
            "ANA!|3|ana|6|true|1.5|4.0|xy|NULL|x'0AFF'",
            "NULL|NULL|NULL|NULL|NULL|NULL|NULL|xy|NULL|x'0AFF'",
        ]
    );
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn it_cannot_be_given_a_value() {
    let mut db = db(&[&risk(), "INSERT INTO r (risk_score) VALUES (50)"]);
    refused(
        &mut db,
        &[
            (
                "INSERT INTO r VALUES (1, 'low')",
                "Column 'risk_level' is generated and cannot be given a value",
            ),
            (
                "INSERT INTO r (risk_score, risk_level) VALUES (1, NULL)",
                GIVEN,
            ),
            ("INSERT INTO r (risk_level) VALUES ('low')", GIVEN),
            ("INSERT INTO r VALUES (1, DEFAULT), (2, 'low')", GIVEN),
            (
                "INSERT INTO r VALUES (1), (2)",
                "has 2 columns but a row has 1 values",
            ),
            ("UPDATE r SET risk_level = 'low'", GIVEN),
            ("UPDATE r SET risk_level = NULL", GIVEN),
            ("UPDATE r SET risk_level = risk_level || '!'", GIVEN),
            ("UPDATE r SET risk_score = 1, risk_level = 'low'", GIVEN),
            // Whether or not there are rows for it.
            (
                "UPDATE r SET risk_level = 'low' WHERE risk_score = 12345",
                GIVEN,
            ),
        ],
    );
    let before = db.clone();
    let err = db
        .execute_with("INSERT INTO r VALUES (1, ?)", params!["low"])
        .unwrap_err();
    assert!(err.to_string().contains(GIVEN), "{err}");
    assert!(db == before);
    assert_eq!(rows(&db, "SELECT * FROM r"), ["50|medium"]);
}

#[test]
fn it_follows_the_columns_it_is_made_from() {
    let mut db = db(&[
        SUMS,
        "INSERT INTO t (id, a, b, name) VALUES (1, 1, 2, 'ana'), (2, 10, 20, 'bia'), \
         (3, 5, NULL, NULL)",
    ]);
    let all = "SELECT id, a, b, total, name, shout FROM t";
    assert_eq!(
        rows(&db, all),
        [
            "1|1|2|3|ana|ANA",
            "2|10|20|30|bia|BIA",
            "3|5|NULL|NULL|NULL|NULL"
        ]
    );
    run_all(
        &mut db,
        &[
            "UPDATE t SET a = 100 WHERE id = 1",
            "UPDATE t SET b = 0 WHERE id = 3",
        ],
    );
    assert_eq!(
        rows(&db, all),
        [
            "1|100|2|102|ana|ANA",
            "2|10|20|30|bia|BIA",
            "3|5|0|5|NULL|NULL"
        ]
    );
    // What is set is computed from the rows as they were, and what is
    // generated from the rows as they are left.
    run_all(&mut db, &["UPDATE t SET a = a + 1, name = name || '!'"]);
    assert_eq!(
        rows(&db, all),
        [
            "1|101|2|103|ana!|ANA!",
            "2|11|20|31|bia!|BIA!",
            "3|6|0|6|NULL|NULL"
        ]
    );
    run_all(
        &mut db,
        &[
            "UPDATE t SET a = b, b = a WHERE id = 2",
            "UPDATE t SET name = LOWER(shout) || '?', a = total WHERE id = 1",
            "UPDATE t SET b = NULL WHERE id = 3",
        ],
    );
    assert_eq!(
        rows(&db, all),
        [
            "1|103|2|105|ana!?|ANA!?",
            "2|20|11|31|bia!|BIA!",
            "3|6|NULL|NULL|NULL|NULL"
        ]
    );
    // The word is all that it can be set to.
    run_all(
        &mut db,
        &[
            "UPDATE t SET total = DEFAULT",
            "UPDATE t SET b = 1, total = DEFAULT, shout = default WHERE id = 3",
        ],
    );
    assert_eq!(
        rows(&db, all),
        [
            "1|103|2|105|ana!?|ANA!?",
            "2|20|11|31|bia!|BIA!",
            "3|6|1|7|NULL|NULL"
        ]
    );
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn a_row_it_cannot_be_computed_for_changes_nothing() {
    let mut db = db(&[
        "CREATE TABLE d (a INT, b INT GENERATED ALWAYS AS (100 / a) STORED, c INT GENERATED \
         ALWAYS AS (a * 4611686018427387904) STORED)",
        "INSERT INTO d (a) VALUES (1), (-2)",
    ]);
    refused(
        &mut db,
        &[
            (
                "INSERT INTO d (a) VALUES (-1), (0)",
                "Column 'b' cannot be generated",
            ),
            ("INSERT INTO d (a) VALUES (0)", "divides by zero"),
            (
                "INSERT INTO d (a) VALUES (2)",
                "Column 'c' cannot be generated",
            ),
            ("UPDATE d SET a = 0", "Column 'b' cannot be generated"),
            (
                "UPDATE d SET a = a - 1 WHERE a = 1",
                "Column 'b' cannot be generated",
            ),
            (
                "UPDATE d SET a = 2 WHERE a = 1",
                "Column 'c' cannot be generated",
            ),
        ],
    );
    run_all(&mut db, &["BEGIN", "INSERT INTO d (a) VALUES (-1)"]);
    assert!(db.execute("INSERT INTO d (a) VALUES (0)").is_err());
    assert!(db.execute("UPDATE d SET a = 0").is_err());
    run_all(&mut db, &["COMMIT"]);
    assert_eq!(
        rows(&db, "SELECT a, b FROM d"),
        ["1|100", "-2|-50", "-1|-100"]
    );
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn a_long_expression_is_computed_on_a_small_stack() {
    let test = || {
        let chain = format!("a{}", " + 1".repeat(1000));
        let nested = format!("{}a{}", "(1 - ".repeat(21), ")".repeat(21));
        let cases = format!(
            "{}a{}",
            "CASE WHEN a > 1 THEN 1 ELSE ".repeat(20),
            " END".repeat(20)
        );
        let table = format!(
            "CREATE TABLE d (a INT, b INT AS ({chain}) STORED, c INT AS ({nested}) STORED, \
             e INT GENERATED ALWAYS AS ({cases}) STORED)"
        );
        let mut db = db(&[&table, "INSERT INTO d (a) VALUES (1), (5)"]);
        assert_eq!(rows(&db, "SELECT * FROM d"), ["1|1001|0|1", "5|1005|-4|1"]);
        run_all(
            &mut db,
            &[
                "UPDATE d SET a = a - 1",
                "ALTER TABLE d RENAME COLUMN a TO z",
                "INSERT INTO d (z) VALUES (-7)",
            ],
        );
        assert_eq!(
            rows(&db, "SELECT * FROM d"),
            ["0|1000|1|0", "4|1004|-3|1", "-7|993|8|-7"]
        );
        let copy = FerrousDB::from_bytes(&db.to_bytes().unwrap()).unwrap();
        assert_eq!(copy.tables, db.tables);
        assert!(db.check_integrity().problems.is_empty());
        for column in &db.tables["d"].schema {
            assert_eq!(column.to_sql().parse::<ColumnSchema>().unwrap(), *column);
        }
    };
    let thread = std::thread::Builder::new().stack_size(2 * 1024 * 1024);
    if let Err(panic) = thread.spawn(test).unwrap().join() {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn what_it_is_made_from_is_checked_when_the_table_is_created() {
    let mut db = db(&[]);
    let stored = "write STORED or VIRTUAL after the expression";
    for (definition, words) in [
        // Only what is kept in the rows.
        ("a INT, b INT GENERATED ALWAYS AS (a + 1)", stored),
        ("a INT, b INT AS (a + 1)", stored),
        ("a INT GENERATED ALWAYS AS IDENTITY", "is not supported"),
        ("a INT GENERATED BY DEFAULT AS IDENTITY", "is not supported"),
        (
            "a INT, b INT GENERATED ALWAYS AS (a +) STORED",
            "Parse error",
        ),
        ("a INT, b INT GENERATED ALWAYS AS STORED", "Parse error"),
        // A value of the type of the column.
        (
            "a INT, b TEXT GENERATED ALWAYS AS (a + 1) STORED",
            "Type mismatch for column 'b'",
        ),
        (
            "a TEXT, b INT GENERATED ALWAYS AS (a) STORED",
            "Type mismatch for column 'b'",
        ),
        (
            "a REAL, b INT GENERATED ALWAYS AS (a) STORED",
            "Type mismatch for column 'b'",
        ),
        (
            "a INT, b BOOLEAN GENERATED ALWAYS AS (a) STORED",
            "Type mismatch for column 'b'",
        ),
        (
            "a INT, b INT GENERATED ALWAYS AS (a > 1) STORED",
            "Type mismatch for column 'b'",
        ),
        (
            "a INT, b INT GENERATED ALWAYS AS (a || 'x') STORED",
            "|| takes TEXT",
        ),
        // Of the plain columns of the same row.
        (
            "a INT, b INT GENERATED ALWAYS AS (c) STORED",
            "Column 'c' not found",
        ),
        (
            "a INT, b INT GENERATED ALWAYS AS (t.a) STORED",
            "name the column without its table",
        ),
        (
            "a INT, b INT GENERATED ALWAYS AS (rowid) STORED",
            "Column 'rowid' not found",
        ),
        (
            "a INT, b INT GENERATED ALWAYS AS (b + 1) STORED",
            "Column 'b' cannot be generated from itself",
        ),
        (
            "a INT, b INT GENERATED ALWAYS AS (a) STORED, c INT GENERATED ALWAYS AS (b) STORED",
            "Column 'c' cannot be generated from 'b', which is generated too",
        ),
        (
            "c INT GENERATED ALWAYS AS (a + b) STORED, a INT, b INT GENERATED ALWAYS AS (a) STORED",
            "Column 'c' cannot be generated from 'b', which is generated too",
        ),
        (
            "a INT, b INT GENERATED ALWAYS AS (COUNT(*)) STORED",
            "COUNT(*)",
        ),
        ("a INT, b INT GENERATED ALWAYS AS (SUM(a)) STORED", "SUM(a)"),
        (
            "a INT, b INT GENERATED ALWAYS AS ((SELECT 1)) STORED",
            "Subqueries",
        ),
        (
            "a INT, b INT GENERATED ALWAYS AS (nextval('x')) STORED",
            "Unknown function nextval",
        ),
        (
            "a INT, b INT GENERATED ALWAYS AS (a + ?) STORED",
            "parameter",
        ),
        // And nothing else to say what it has.
        (
            "a INT, b INT DEFAULT 1 GENERATED ALWAYS AS (a) STORED",
            "Column 'b' is generated and cannot have a DEFAULT",
        ),
        (
            "a INT, b INT GENERATED ALWAYS AS (a) STORED DEFAULT 1",
            "Column 'b' is generated and cannot have a DEFAULT",
        ),
        (
            "a INT, b INT GENERATED ALWAYS AS (a) STORED GENERATED ALWAYS AS (a) STORED",
            "Column 'b' has more than one GENERATED",
        ),
    ] {
        refused(
            &mut db,
            &[(&format!("CREATE TABLE t ({definition})"), words)],
        );
    }
    // What the library is handed is checked as well.
    let generated = |expression: &str| {
        let constraints = vec![Constraint::Generated(expression.to_string())];
        ColumnSchema::with_constraints("b".to_string(), "INT".to_string(), constraints)
    };
    let plain = ColumnSchema::new("a".to_string(), "INT".to_string());
    for expression in ["a +", "", "COUNT(*)", "nope", "b", "t.a", "a > 1", "a; a"] {
        let columns = vec![plain.clone(), generated(expression)];
        assert!(db.create_table("t", columns).is_err(), "{expression}");
        assert!(db.tables.is_empty());
    }
    let mut twice = generated("a");
    twice
        .constraints
        .push(Constraint::Generated("a".to_string()));
    assert!(db.create_table("t", vec![plain.clone(), twice]).is_err());
    let mut with_default = generated("a");
    with_default
        .constraints
        .push(Constraint::Default(DataType::Integer(1)));
    assert!(db
        .create_table("t", vec![plain.clone(), with_default])
        .is_err());

    db.create_table("t", vec![plain, generated("a + 1")])
        .unwrap();
    db.insert_into("t", values(&[("a", DataType::Integer(1))]))
        .unwrap();
    assert_eq!(rows(&db, "SELECT * FROM t"), ["1|2"]);
    assert_eq!(db.tables["t"].schema[1].generated(), Some("a + 1"));
    assert_eq!(db.tables["t"].schema[0].generated(), None);
}

#[test]
fn the_other_constraints_hold_for_what_is_computed() {
    let mut db = db(&[
        "CREATE TABLE p (id INT PRIMARY KEY)",
        "INSERT INTO p VALUES (1), (2), (60)",
        "CREATE TABLE t (a INT, b INT GENERATED ALWAYS AS (a * 2) STORED NOT NULL UNIQUE \
         CHECK (b < 100), c INT GENERATED ALWAYS AS (a) STORED REFERENCES p (id), \
         x INT CHECK (x <> b))",
        "INSERT INTO t (a, x) VALUES (1, 1)",
    ]);
    refused(
        &mut db,
        &[
            ("INSERT INTO t (a) VALUES (NULL)", "NOT NULL"),
            ("INSERT INTO t DEFAULT VALUES", "NOT NULL"),
            ("INSERT INTO t (a) VALUES (1)", "UNIQUE"),
            (
                "INSERT INTO t (a) VALUES (60)",
                "CHECK constraint failed: b < 100",
            ),
            ("INSERT INTO t (a) VALUES (3)", "FOREIGN KEY"),
            (
                "INSERT INTO t (a, x) VALUES (2, 4)",
                "CHECK constraint failed: x <> b",
            ),
            ("UPDATE t SET a = NULL", "NOT NULL"),
            ("UPDATE t SET a = 60", "CHECK"),
            ("UPDATE t SET a = 9", "FOREIGN KEY"),
            ("UPDATE t SET x = 2", "CHECK constraint failed: x <> b"),
            ("DELETE FROM p WHERE id = 1", "FOREIGN KEY"),
        ],
    );
    run_all(
        &mut db,
        &["INSERT INTO t (a) VALUES (2)", "UPDATE t SET a = a"],
    );
    refused(&mut db, &[("UPDATE t SET a = 2", "UNIQUE")]);
    assert_eq!(rows(&db, "SELECT * FROM t"), ["1|2|1|1", "2|4|2|NULL"]);

    // A key, and one that others point to.
    run_all(
        &mut db,
        &[
            "CREATE TABLE k (a INT, b INT GENERATED ALWAYS AS (a + 1) STORED PRIMARY KEY)",
            "INSERT INTO k (a) VALUES (1), (2)",
            "CREATE TABLE child (of INT REFERENCES k (b))",
            "INSERT INTO child VALUES (2)",
        ],
    );
    refused(
        &mut db,
        &[
            ("INSERT INTO k (a) VALUES (1)", "PRIMARY KEY"),
            ("INSERT INTO k (a) VALUES (NULL)", "PRIMARY KEY"),
            ("INSERT INTO child VALUES (9)", "FOREIGN KEY"),
            ("UPDATE k SET a = 5 WHERE a = 1", "FOREIGN KEY"),
            ("UPDATE k SET a = a + 10", "FOREIGN KEY"),
            ("DELETE FROM k WHERE b = 2", "FOREIGN KEY"),
        ],
    );
    run_all(&mut db, &["UPDATE k SET a = 7 WHERE b = 3"]);
    assert_eq!(rows(&db, "SELECT * FROM k"), ["1|2", "7|8"]);
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn an_index_on_it_follows_what_is_computed() {
    let mut db = db(&[
        SUMS,
        "CREATE TABLE names (total INT, word TEXT)",
        "INSERT INTO names VALUES (3, 'three'), (30, 'thirty'), (7, 'seven')",
        "CREATE INDEX by_total ON t (total)",
        "INSERT INTO t (id, a, b) VALUES (1, 1, 2), (2, 10, 20), (3, 0, 0)",
    ]);
    let joined = "SELECT t.id, names.word FROM names JOIN t ON t.total = names.total ORDER BY t.id";
    assert_eq!(rows(&db, joined), ["1|three", "2|thirty"]);
    run_all(
        &mut db,
        &[
            "UPDATE t SET a = 5 WHERE id = 1",
            "UPDATE t SET b = b + 3 WHERE id = 3",
        ],
    );
    assert_eq!(rows(&db, joined), ["1|seven", "2|thirty", "3|three"]);
    // Enough rows for the index to be built again instead.
    let more: Vec<String> = (4..200).map(|id| format!("({id}, {id}, 0)")).collect();
    let more = format!("INSERT INTO t (id, a, b) VALUES {}", more.join(", "));
    run_all(&mut db, &[&more, "UPDATE t SET a = 3, b = 0 WHERE id > 2"]);
    assert_eq!(rows(&db, joined).len(), 199);
    let problems = db.check_integrity().problems;
    assert!(problems.is_empty(), "{problems:?}");
}

#[test]
fn it_is_written_back_as_it_was_read_and_kept_in_the_file() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            &risk(),
            "CREATE TABLE q (\"select\" INT, \"a b\" TEXT AS (cast(\"select\"   AS text)||'it''s') \
             STORED NOT NULL, c BOOLEAN NOT NULL GENERATED ALWAYS AS (\"select\" IS NULL) STORED)",
        ],
    );
    let level = format!("risk_level TEXT GENERATED ALWAYS AS ({LEVEL}) STORED");
    assert_eq!(written(&db, "r"), ["risk_score INTEGER", level.as_str()]);
    let expected = [
        "\"select\" INTEGER",
        "\"a b\" TEXT GENERATED ALWAYS AS (CAST(\"select\" AS TEXT) || 'it''s') STORED NOT NULL",
        "c BOOLEAN NOT NULL GENERATED ALWAYS AS (\"select\" IS NULL) STORED",
    ];
    assert_eq!(written(&db, "q"), expected);
    for column in db.tables.values().flat_map(|table| &table.schema) {
        assert_eq!(column.to_sql().parse::<ColumnSchema>().unwrap(), *column);
    }
    for column in &db.tables["r"].schema {
        assert_eq!(column.to_string().parse::<ColumnSchema>().unwrap(), *column);
    }
    let copy = FerrousDB::from_bytes(&db.to_bytes().unwrap()).unwrap();
    assert_eq!(copy.tables, db.tables);
    run_all(
        &mut db,
        &[
            "INSERT INTO r (risk_score) VALUES (95)",
            "INSERT INTO q (\"select\") VALUES (4)",
        ],
    );
    let saved = db.to_bytes().unwrap();
    drop(db);

    assert_eq!(std::fs::read(dir.db_file()).unwrap(), saved);
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(db.to_bytes().unwrap(), saved);
    assert_eq!(written(&db, "q"), expected);
    run_all(
        &mut db,
        &[
            "INSERT INTO r (risk_score) VALUES (40)",
            "UPDATE q SET \"select\" = \"select\" + 1",
        ],
    );
    assert_eq!(rows(&db, "SELECT * FROM r"), ["95|critical", "40|medium"]);
    assert_eq!(rows(&db, "SELECT * FROM q"), ["5|5it's|false"]);
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn equal_tables_are_equal_bytes_however_they_were_written() {
    let long = db(&[
        "CREATE TABLE t (a INT, b INT GENERATED ALWAYS AS (a + 1) STORED NOT NULL)",
        "INSERT INTO t (a) VALUES (1)",
    ]);
    let short = db(&[
        "create table t (a integer, b int as ((\"a\")+1) stored not null)",
        "INSERT INTO t VALUES (1, DEFAULT)",
    ]);
    let added = db(&[
        "CREATE TABLE t (a INT)",
        "INSERT INTO t VALUES (1)",
        "ALTER TABLE t ADD COLUMN b INT GENERATED ALWAYS AS (a + 1) STORED NOT NULL",
    ]);
    let bytes = long.to_bytes().unwrap();
    assert_eq!(short.to_bytes().unwrap(), bytes);
    assert_eq!(added.to_bytes().unwrap(), bytes);
    // The expression is there as text, after the number of its kind.
    let kept = b"\x07\x05a + 1";
    assert!(bytes.windows(kept.len()).any(|window| window == kept));
}

#[test]
fn a_file_without_one_is_what_it_was() {
    let mut plain = db(&[
        "CREATE TABLE t (a INT NOT NULL, b TEXT)",
        "INSERT INTO t VALUES (1, 'x')",
    ]);
    let before = plain.to_bytes().unwrap();
    run_all(
        &mut plain,
        &[
            "ALTER TABLE t ADD COLUMN c INT GENERATED ALWAYS AS (a * 2) STORED",
            "ALTER TABLE t DROP COLUMN c",
        ],
    );
    assert_eq!(plain.to_bytes().unwrap(), before);
}

#[test]
fn a_new_one_is_computed_for_the_rows_there_are() {
    let mut db = db(&[
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT)",
        "INSERT INTO t VALUES (1, 2, 3), (2, 5, NULL), (3, 0, 1)",
        "ALTER TABLE t ADD COLUMN total INT GENERATED ALWAYS AS (a + b) STORED, \
         ADD COLUMN twice INT AS (a * 2) STORED NOT NULL AFTER a, \
         ADD COLUMN same TEXT GENERATED ALWAYS AS ('x') STORED FIRST",
    ]);
    assert_eq!(
        rows(&db, "SELECT * FROM t"),
        ["x|1|2|4|3|5", "x|2|5|10|NULL|NULL", "x|3|0|0|1|1"]
    );
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE t ADD COLUMN q INT GENERATED ALWAYS AS (10 / a) STORED",
                "Column 'q' cannot be generated",
            ),
            (
                "ALTER TABLE t ADD COLUMN q INT GENERATED ALWAYS AS (a + b) STORED NOT NULL",
                "NOT NULL",
            ),
            (
                "ALTER TABLE t ADD COLUMN q INT GENERATED ALWAYS AS (a - a) STORED UNIQUE",
                "UNIQUE",
            ),
            (
                "ALTER TABLE t ADD COLUMN q INT GENERATED ALWAYS AS (a) STORED CHECK (q > 0)",
                "CHECK",
            ),
            (
                "ALTER TABLE t ADD COLUMN q INT GENERATED ALWAYS AS (a) STORED REFERENCES t (id)",
                "FOREIGN KEY",
            ),
            (
                "ALTER TABLE t ADD COLUMN q INT GENERATED ALWAYS AS (total) STORED",
                "Column 'q' cannot be generated from 'total', which is generated too",
            ),
            (
                "ALTER TABLE t ADD COLUMN q TEXT GENERATED ALWAYS AS (a) STORED",
                "Type mismatch for column 'q'",
            ),
            (
                "ALTER TABLE t ADD COLUMN q INT GENERATED ALWAYS AS (a)",
                "write STORED or VIRTUAL after the expression",
            ),
            (
                "ALTER TABLE t ADD COLUMN q INT GENERATED ALWAYS AS (a) STORED DEFAULT 1",
                "cannot have a DEFAULT",
            ),
            (
                "ALTER TABLE t ADD COLUMN q INT GENERATED ALWAYS AS (nope) STORED",
                "Column 'nope' not found",
            ),
        ],
    );
    // Of columns that come in the same statement.
    run_all(
        &mut db,
        &[
            "ALTER TABLE t ADD COLUMN n INT DEFAULT 4, ADD COLUMN m INT AS (n + id) STORED",
            "INSERT INTO t (id, a) VALUES (9, 1)",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT id, n, m, twice, total FROM t"),
        ["1|4|5|4|5", "2|4|6|10|NULL", "3|4|7|0|1", "9|4|13|2|NULL"]
    );
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn a_column_it_is_made_from_cannot_just_go() {
    let mut db = db(&[
        SUMS,
        "INSERT INTO t (id, a, b, name) VALUES (1, 1, 2, 'ana'), (2, 10, 20, 'bia')",
    ]);
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE t DROP COLUMN a",
                "Column 't.a' cannot be dropped: total is generated from it",
            ),
            (
                "ALTER TABLE t DROP COLUMN name",
                "Column 't.name' cannot be dropped: shout is generated from it",
            ),
            (
                "ALTER TABLE t DROP COLUMN b, ADD COLUMN b INT",
                "total is generated from it",
            ),
            // The expression would be of another type.
            (
                "ALTER TABLE t MODIFY COLUMN a REAL",
                "Type mismatch for column 'total'",
            ),
            (
                "ALTER TABLE t MODIFY COLUMN b TEXT",
                "+ takes INTEGER or REAL",
            ),
            // And the values it has have to be of the new one first.
            (
                "ALTER TABLE t MODIFY COLUMN name INT",
                "Type mismatch for column 'name'",
            ),
        ],
    );
    // With the one that is made from it, in any order, or once that one is
    // made from something else.
    let mut gone = db.clone();
    run_all(
        &mut gone,
        &[
            "ALTER TABLE t DROP COLUMN a, DROP COLUMN total",
            "ALTER TABLE t DROP COLUMN shout, DROP COLUMN name",
        ],
    );
    assert_eq!(rows(&gone, "SELECT * FROM t"), ["1|2", "2|20"]);
    run_all(
        &mut db,
        &[
            "ALTER TABLE t DROP COLUMN a, MODIFY COLUMN total INT GENERATED ALWAYS AS (b * 2) STORED",
            "ALTER TABLE t DROP COLUMN shout",
            "ALTER TABLE t DROP COLUMN name",
        ],
    );
    assert_eq!(rows(&db, "SELECT * FROM t"), ["1|2|4", "2|20|40"]);
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn it_follows_the_names_and_the_types_of_the_columns() {
    let mut db = db(&[
        SUMS,
        "INSERT INTO t (id, a, b, name) VALUES (1, 1, 2, 'ana')",
        "ALTER TABLE t RENAME COLUMN a TO \"first one\", RENAME COLUMN name TO who",
        "ALTER TABLE t RENAME COLUMN total TO sum",
        "ALTER TABLE t RENAME TO u",
        "INSERT INTO u (id, \"first one\", b, who) VALUES (2, 10, 20, 'bia')",
        "UPDATE u SET b = 3 WHERE id = 1",
    ]);
    assert_eq!(
        written(&db, "u")[3..],
        [
            "sum INTEGER GENERATED ALWAYS AS (\"first one\" + b) STORED",
            "who TEXT",
            "shout TEXT GENERATED ALWAYS AS (UPPER(who)) STORED",
        ]
    );
    assert_eq!(
        rows(&db, "SELECT id, sum, shout FROM u"),
        ["1|4|ANA", "2|30|BIA"]
    );

    // The values are computed again from those of another type.
    run_all(
        &mut db,
        &[
            "CREATE TABLE c (n INT, t TEXT GENERATED ALWAYS AS (CAST(n AS TEXT) || '!') STORED, \
             r REAL GENERATED ALWAYS AS (n + 1) STORED, l INT AS (LENGTH(CAST(n AS TEXT))) STORED)",
            "INSERT INTO c (n) VALUES (7), (NULL)",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT * FROM c"),
        ["7|7!|8.0|1", "NULL|NULL|NULL|NULL"]
    );
    run_all(&mut db, &["ALTER TABLE c MODIFY COLUMN n REAL"]);
    assert_eq!(
        rows(&db, "SELECT * FROM c"),
        ["7.0|7.0!|8.0|3", "NULL|NULL|NULL|NULL"]
    );
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE c MODIFY COLUMN n TEXT",
                "+ takes INTEGER or REAL",
            ),
            (
                "ALTER TABLE c MODIFY COLUMN n BOOLEAN, DROP COLUMN r, DROP COLUMN l",
                "Type mismatch for column 'n'",
            ),
        ],
    );
    run_all(
        &mut db,
        &["ALTER TABLE c MODIFY COLUMN n TEXT, DROP COLUMN r"],
    );
    assert_eq!(
        rows(&db, "SELECT * FROM c"),
        ["7.0|7.0!|3", "NULL|NULL|NULL"]
    );
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn it_can_be_given_another_definition() {
    let mut db = db(&[
        SUMS,
        "INSERT INTO t (id, a, b, name) VALUES (1, 1, 2, 'ana'), (2, 10, 20, 'bia')",
        // Another expression is computed for every row.
        "ALTER TABLE t MODIFY COLUMN total INT GENERATED ALWAYS AS (a * b) STORED NOT NULL",
    ]);
    assert_eq!(rows(&db, "SELECT total FROM t"), ["2", "200"]);
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE t MODIFY COLUMN total INT GENERATED ALWAYS AS (NULLIF(a, 1)) STORED \
                 NOT NULL",
                "NOT NULL",
            ),
            (
                "ALTER TABLE t MODIFY COLUMN total INT GENERATED ALWAYS AS (b / (a - 1)) STORED",
                "Column 'total' cannot be generated",
            ),
            (
                "ALTER TABLE t MODIFY COLUMN total INT GENERATED ALWAYS AS (a - a) STORED UNIQUE",
                "UNIQUE",
            ),
            (
                "ALTER TABLE t MODIFY COLUMN total TEXT GENERATED ALWAYS AS (a) STORED",
                "Type mismatch for column 'total'",
            ),
            (
                "ALTER TABLE t MODIFY COLUMN total INT GENERATED ALWAYS AS (LENGTH(shout)) STORED",
                "Column 'total' cannot be generated from 'shout', which is generated too",
            ),
            (
                "ALTER TABLE t MODIFY COLUMN name TEXT GENERATED ALWAYS AS ('x') STORED",
                "Column 'shout' cannot be generated from 'name', which is generated too",
            ),
        ],
    );
    // Without one it is a column like the others, with the values it had.
    run_all(
        &mut db,
        &[
            "ALTER TABLE t MODIFY COLUMN total INT",
            "UPDATE t SET a = 0",
            "INSERT INTO t (id, total) VALUES (3, -1)",
        ],
    );
    assert_eq!(rows(&db, "SELECT total FROM t"), ["2", "200", "-1"]);
    // And one that was like the others has what is computed from now on.
    run_all(
        &mut db,
        &[
            "ALTER TABLE t MODIFY COLUMN b INT GENERATED ALWAYS AS (id * 10) STORED, \
             MODIFY COLUMN total TEXT AS (name || '?') STORED FIRST",
            "INSERT INTO t (id, name) VALUES (4, 'dea')",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT total, id, b FROM t"),
        ["ana?|1|10", "bia?|2|20", "NULL|3|30", "dea?|4|40"]
    );
    refused(&mut db, &[("UPDATE t SET b = 1", GIVEN)]);

    // Whatever it had, as none of that is kept.
    run_all(
        &mut db,
        &[
            "CREATE TABLE w (a INT, b TEXT, c BLOB)",
            "INSERT INTO w VALUES (1, 'not a number', x'00'), (2, NULL, NULL)",
            "CREATE INDEX by_b ON w (b)",
            "ALTER TABLE w MODIFY COLUMN b INT AS (a * 10) STORED, \
             MODIFY COLUMN c BOOLEAN AS (a > 1) STORED",
        ],
    );
    assert_eq!(rows(&db, "SELECT * FROM w"), ["1|10|false", "2|20|true"]);

    // What points to it has to go on finding its keys.
    run_all(
        &mut db,
        &[
            "CREATE TABLE k (a INT, b INT GENERATED ALWAYS AS (a + 1) STORED UNIQUE)",
            "INSERT INTO k (a) VALUES (1), (2)",
            "CREATE TABLE child (of INT REFERENCES k (b))",
            "INSERT INTO child VALUES (2)",
        ],
    );
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE k MODIFY COLUMN b INT GENERATED ALWAYS AS (a + 2) STORED UNIQUE",
                "FOREIGN KEY",
            ),
            (
                "ALTER TABLE k MODIFY COLUMN b INT GENERATED ALWAYS AS (a + 1) STORED",
                "child.of references it",
            ),
        ],
    );
    run_all(
        &mut db,
        &[
            "ALTER TABLE k MODIFY COLUMN b INT GENERATED ALWAYS AS (a * 2) STORED UNIQUE",
            "BEGIN",
            "ALTER TABLE k ADD COLUMN c INT GENERATED ALWAYS AS (a * 3) STORED",
            "INSERT INTO k (a) VALUES (5)",
            "ROLLBACK",
        ],
    );
    assert_eq!(rows(&db, "SELECT * FROM k"), ["1|2", "2|4"]);
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn the_library_uses_it_too() {
    let mut db = db(&[SUMS]);
    let int = DataType::Integer;
    db.insert_into("t", values(&[("id", int(1)), ("a", int(1)), ("b", int(2))]))
        .unwrap();
    db.insert_many(
        "t",
        vec![
            values(&[("id", int(2)), ("name", text("bia"))]),
            values(&[("id", int(3)), ("a", int(5)), ("b", int(5))]),
        ],
    )
    .unwrap();
    db.update("t", values(&[("a", int(7))]), Some("id = 1".to_string()))
        .unwrap();
    db.update_values(
        "t",
        [
            ("b".to_string(), None),
            ("name".to_string(), Some(text("cid"))),
        ]
        .into(),
        Some("id = 3".to_string()),
    )
    .unwrap();
    let all = "SELECT id, total, shout FROM t";
    assert_eq!(rows(&db, all), ["1|9|NULL", "2|NULL|BIA", "3|NULL|CID"]);

    let before = db.clone();
    let given = |err: FerrousDBError| assert!(err.to_string().contains(GIVEN), "{err}");
    given(
        db.insert_into("t", values(&[("id", int(9)), ("total", int(1))]))
            .unwrap_err(),
    );
    given(
        db.insert_many(
            "t",
            vec![
                values(&[("id", int(8))]),
                values(&[("id", int(9)), ("shout", text("X"))]),
            ],
        )
        .unwrap_err(),
    );
    given(
        db.update("t", values(&[("total", int(1))]), None)
            .unwrap_err(),
    );
    given(
        db.update_values("t", [("shout".to_string(), None)].into(), None)
            .unwrap_err(),
    );
    assert!(db == before);

    let edits = RowEdits {
        updates: vec![
            RowUpdate {
                row: 1,
                values: [("b".to_string(), Some(int(3)))].into(),
            },
            RowUpdate {
                row: 2,
                values: [
                    ("a".to_string(), Some(int(1))),
                    ("b".to_string(), Some(int(1))),
                    ("name".to_string(), None),
                ]
                .into(),
            },
        ],
        deletes: vec![3],
        inserts: vec![
            [
                ("id".to_string(), Some(int(4))),
                ("a".to_string(), Some(int(40))),
                ("b".to_string(), Some(int(2))),
                ("name".to_string(), Some(text("dea"))),
            ]
            .into(),
            [("id".to_string(), Some(int(5)))].into(),
        ],
    };
    db.edit_rows(&[("t", &edits)]).unwrap();
    assert_eq!(
        rows(&db, all),
        ["1|10|NULL", "2|2|NULL", "4|42|DEA", "5|NULL|NULL"]
    );

    // A value for it is the fault of the row that brings it.
    let before = db.clone();
    let update = RowEdits {
        updates: vec![
            RowUpdate {
                row: 1,
                values: [("a".to_string(), Some(int(0)))].into(),
            },
            RowUpdate {
                row: 2,
                values: [("total".to_string(), Some(int(0)))].into(),
            },
        ],
        ..Default::default()
    };
    let err = db.edit_rows(&[("t", &update)]).unwrap_err();
    assert!(err.to_string().contains(GIVEN), "{err}");
    assert_eq!(err.row, Some(EditedRow::Update(1)));
    assert_eq!(err.table.as_deref(), Some("t"));
    let insert = RowEdits {
        inserts: vec![
            [("id".to_string(), Some(int(6)))].into(),
            [
                ("id".to_string(), Some(int(7))),
                ("shout".to_string(), None),
            ]
            .into(),
        ],
        ..Default::default()
    };
    let err = db.edit_rows(&[("t", &insert)]).unwrap_err();
    assert!(err.to_string().contains(GIVEN), "{err}");
    assert_eq!(err.row, Some(EditedRow::Insert(1)));
    assert!(db == before);

    // So is one that it cannot be computed for, or that breaks a constraint
    // with what is computed.
    run_all(
        &mut db,
        &[
            "CREATE TABLE d (a INT, b INT GENERATED ALWAYS AS (100 / a) STORED UNIQUE)",
            "INSERT INTO d (a) VALUES (1), (2), (3)",
        ],
    );
    let before = db.clone();
    let update = |a: i64| RowEdits {
        updates: vec![
            RowUpdate {
                row: 1,
                values: [("a".to_string(), Some(int(4)))].into(),
            },
            RowUpdate {
                row: 3,
                values: [("a".to_string(), Some(int(a)))].into(),
            },
        ],
        inserts: vec![[("a".to_string(), Some(int(5)))].into()],
        ..Default::default()
    };
    let err = db.edit_rows(&[("d", &update(0))]).unwrap_err();
    let cannot = "Column 'b' cannot be generated";
    assert!(err.to_string().contains(cannot), "{err}");
    assert_eq!(err.row, Some(EditedRow::Update(1)));
    let err = db.edit_rows(&[("d", &update(2))]).unwrap_err();
    assert!(err.to_string().contains("UNIQUE"), "{err}");
    assert_eq!(err.row, Some(EditedRow::Update(1)));
    assert!(db == before);
    db.edit_rows(&[("d", &update(10))]).unwrap();
    assert_eq!(
        rows(&db, "SELECT * FROM d"),
        ["4|25", "2|50", "10|10", "5|20"]
    );

    db.alter_table(
        "d",
        &[Alteration::AddColumn {
            column: "c INT GENERATED ALWAYS AS (a + 1) STORED".parse().unwrap(),
            place: None,
        }],
    )
    .unwrap();
    assert_eq!(rows(&db, "SELECT c FROM d"), ["5", "3", "11", "6"]);
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn a_value_that_is_not_what_is_computed_is_found() {
    let mut db = db(&[&risk(), "INSERT INTO r (risk_score) VALUES (95), (10)"]);
    // Rows that no statement put there.
    let table = db.tables.get_mut("r").unwrap();
    for (score, level) in [(95, Some("low")), (50, Some("medium")), (20, None)] {
        let level = level.map(text);
        table
            .add_row(vec![Some(DataType::Integer(score)), level])
            .unwrap();
    }
    let level = Constraint::Generated(LEVEL.to_string());
    let problems = db.check_integrity().problems;
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].table.as_deref(), Some("r"));
    assert_eq!(problems[0].column.as_deref(), Some("risk_level"));
    assert_eq!(problems[0].fault, Fault::Broken(level));
    assert_eq!(problems[0].rows, [2, 4]);
    assert_eq!(problems[0].count, 2);
    // Asking for it to be computed puts them right.
    run_all(&mut db, &["UPDATE r SET risk_level = DEFAULT"]);
    assert!(db.check_integrity().problems.is_empty());
    assert_eq!(
        rows(&db, "SELECT risk_level FROM r"),
        ["critical", "low", "critical", "medium", "low"]
    );

    // An expression that says nothing about the table.
    let table = db.tables.get_mut("r").unwrap();
    table.schema[1].constraints = vec![Constraint::Generated("nope + 1".to_string())];
    let problems = db.check_integrity().problems;
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        matches!(&problems[0].fault, Fault::Unusable(_, reason) if reason.contains("nope")),
        "{problems:?}"
    );
    assert!(db.execute("INSERT INTO r (risk_score) VALUES (1)").is_err());
}

#[test]
fn the_shell_shows_it_and_writes_what_reads_back() {
    let dir = TempDir::new();
    let shell = |file: &str, commands: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ferrousdb"));
        command.current_dir(dir.path()).arg(file);
        for one in commands {
            command.args(["-c", one]);
        }
        let output = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        String::from_utf8(output.stdout).unwrap()
    };
    let shown = shell(
        "a.ferrous",
        &[
            &risk(),
            "INSERT INTO r (risk_score) VALUES (95), (70), (40), (0)",
            "SELECT risk_score, risk_level FROM r",
        ],
    );
    let mut rest = shown.as_str();
    for word in ["95", "critical", "70", "high", "40", "medium", "0", "low"] {
        let at = rest.find(word).unwrap_or_else(|| panic!("{word}: {shown}"));
        rest = &rest[at + word.len()..];
    }
    let schema = shell("a.ferrous", &[".schema"]);
    assert!(
        schema.contains(&format!("GENERATED ALWAYS AS ({LEVEL}) STORED")),
        "{schema}"
    );
    shell("b.ferrous", &[&schema]);
    assert_eq!(shell("b.ferrous", &[".schema"]), schema);
}

// ----------------------------------------------------------------- VIRTUAL

/// It is the same as one that is stored, but for what is in the file.
#[test]
fn a_virtual_one_is_not_in_the_file() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE v (a INT, twice INT GENERATED ALWAYS AS (a * 2) VIRTUAL UNIQUE, name TEXT, \
             shout TEXT AS (UPPER(name)) VIRTUAL NOT NULL, kept INT AS (a + 1) STORED)",
            "CREATE INDEX by_shout ON v (shout)",
            "INSERT INTO v (a, name) VALUES (1, 'ann'), (2, 'bob')",
            "INSERT INTO v VALUES (NULL, DEFAULT, 'cy', DEFAULT, DEFAULT)",
            "UPDATE v SET a = a + 10, name = name || '!' WHERE a > 1",
        ],
    );
    let expected = [
        "1|2|ann|ANN|2",
        "12|24|bob!|BOB!|13",
        "NULL|NULL|cy|CY|NULL",
    ];
    assert_eq!(rows(&db, "SELECT * FROM v"), expected);
    assert_eq!(
        written(&db, "v")[1..4],
        [
            "twice INTEGER GENERATED ALWAYS AS (a * 2) VIRTUAL UNIQUE",
            "name TEXT",
            "shout TEXT GENERATED ALWAYS AS (UPPER(name)) VIRTUAL NOT NULL",
        ]
    );
    refused(
        &mut db,
        &[
            ("INSERT INTO v (a, twice) VALUES (3, 6)", GIVEN),
            ("UPDATE v SET shout = 'x'", GIVEN),
            ("INSERT INTO v (a, name) VALUES (1, 'x')", "UNIQUE"),
            ("INSERT INTO v (a) VALUES (7)", "NOT NULL"),
            (
                "ALTER TABLE v DROP COLUMN name",
                "shout is generated from it",
            ),
        ],
    );
    let saved = db.to_bytes().unwrap();
    drop(db);

    let bytes = std::fs::read(dir.db_file()).unwrap();
    assert_eq!(bytes, saved);
    let has = |text: &[u8]| bytes.windows(text.len()).any(|window| window == text);
    assert!(has(b"bob!") && !has(b"BOB!"));
    assert!(has(b"\x09\x0bUPPER(name)"));
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(rows(&db, "SELECT * FROM v"), expected);
    assert!(db.check_integrity().problems.is_empty());
    assert_eq!(db.indexes["by_shout"].find(&text("BOB!")), Some(&vec![1]));
    run_all(&mut db, &["UPDATE v SET name = 'z' WHERE a = 1"]);
    assert_eq!(rows(&db, "SELECT shout FROM v WHERE a = 1"), ["Z"]);
}

#[test]
fn a_virtual_one_can_become_stored_and_back() {
    let mut db = db(&[
        "CREATE TABLE t (a INT, b INT AS (a * 2) STORED)",
        "INSERT INTO t (a) VALUES (1), (2)",
    ]);
    let stored = db.to_bytes().unwrap();
    run_all(
        &mut db,
        &["ALTER TABLE t MODIFY COLUMN b INT AS (a * 2) VIRTUAL"],
    );
    let smaller = db.to_bytes().unwrap();
    assert!(smaller.len() < stored.len() + 8 && smaller != stored);
    let copy = FerrousDB::from_bytes(&smaller).unwrap();
    assert_eq!(copy.tables, db.tables);
    run_all(
        &mut db,
        &["ALTER TABLE t RENAME COLUMN a TO x, MODIFY COLUMN b INT AS (x * 3) VIRTUAL"],
    );
    assert_eq!(rows(&db, "SELECT * FROM t"), ["1|3", "2|6"]);
    assert_eq!(
        written(&db, "t")[1],
        "b INTEGER GENERATED ALWAYS AS (x * 3) VIRTUAL"
    );
    run_all(
        &mut db,
        &["ALTER TABLE t MODIFY COLUMN b INT AS (x * 2) STORED, RENAME COLUMN x TO a"],
    );
    assert_eq!(db.to_bytes().unwrap(), stored);
}

#[test]
fn a_file_with_a_row_that_cannot_be_computed_is_refused() {
    let mut db = db(&[
        "CREATE TABLE t (a INT, b INT AS (10 / a) VIRTUAL)",
        "INSERT INTO t (a) VALUES (5)",
    ]);
    // A row that no statement leaves.
    db.tables.get_mut("t").unwrap().rows[0].values[0] = Some(DataType::Integer(0));
    assert_eq!(db.check_integrity().problems.len(), 1);
    let bytes = db.to_bytes().unwrap();
    let err = FerrousDB::from_bytes(&bytes).unwrap_err().to_string();
    assert!(
        err.contains("a row of 't' cannot be computed: ") && err.contains("10 / 0 divides by zero"),
        "{err}"
    );
}

#[test]
fn what_changes_by_itself_generates_nothing() {
    let mut db = db(&[]);
    for kind in ["STORED", "VIRTUAL"] {
        for (expression, name) in [
            ("CURRENT_TIMESTAMP", "CURRENT_TIMESTAMP"),
            ("a || CURRENT_TIMESTAMP", "CURRENT_TIMESTAMP"),
            ("LOWER(HEX(RANDOMBLOB(4)))", "RANDOMBLOB"),
        ] {
            let sql = format!("CREATE TABLE t (a TEXT, b TEXT AS ({expression}) {kind})");
            let words = format!("A generated column cannot use {name}, which is not the same");
            refused(&mut db, &[(sql.as_str(), words.as_str())]);
        }
    }
}
