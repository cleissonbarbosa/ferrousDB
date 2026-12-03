//! Constraints that have a name or are about several columns.

mod common;

use common::{run_all, TempDir};
use ferrous_db::{
    Alteration, ColumnSchema, Constraint, DataType, Fault, FerrousDB, RowEdits, TableConstraint,
    TableRule,
};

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

const TABLE: &str = "CREATE TABLE t (a INT, b TEXT, c INT, UNIQUE (a, b), \
     CONSTRAINT one_c UNIQUE (c), CONSTRAINT in_order CHECK (a < c))";

#[test]
fn several_columns_are_unique_together() {
    let mut db = db(&[
        "CREATE TABLE t (a INT, b TEXT, c INT, UNIQUE (a, b))",
        "INSERT INTO t VALUES (1, 'x', 0), (1, 'y', 0), (2, 'x', 0)",
        // Those with NULL in one of them are like no other.
        "INSERT INTO t VALUES (1, NULL, 0), (1, NULL, 0), (NULL, 'x', 0), (NULL, NULL, 0), (NULL, NULL, 0)",
    ]);
    let failed = "Constraint violation: UNIQUE constraint failed: a, b";
    refused(
        &mut db,
        &[
            ("INSERT INTO t VALUES (2, 'x', 1)", failed),
            (
                "INSERT INTO t VALUES (3, 'z', 1), (4, 'z', 1), (3, 'z', 2)",
                failed,
            ),
            ("UPDATE t SET b = 'x'", failed),
            ("UPDATE t SET a = 2 WHERE b = 'x'", failed),
            ("UPDATE t SET b = 'y' WHERE a = 1 AND b = 'x'", failed),
        ],
    );
    run_all(
        &mut db,
        &[
            // What is swapped is only looked at in the end.
            "UPDATE t SET b = CASE WHEN b = 'x' THEN 'y' ELSE 'x' END WHERE a = 1 AND b IS NOT NULL",
            "UPDATE t SET c = c + 1",
            "UPDATE t SET a = a, b = b",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT a, b FROM t LIMIT 3"),
        ["1|y", "1|x", "2|x"]
    );
    let err = db
        .insert_many(
            "t",
            vec![common::values(&[
                ("a", DataType::Integer(1)),
                ("b", common::text("x")),
            ])],
        )
        .unwrap_err();
    assert_eq!(err.to_string(), failed);
    let edits = RowEdits {
        inserts: vec![
            [
                ("a".to_string(), Some(DataType::Integer(7))),
                ("b".to_string(), Some(common::text("q"))),
            ]
            .into(),
            [
                ("a".to_string(), Some(DataType::Integer(7))),
                ("b".to_string(), Some(common::text("q"))),
            ]
            .into(),
        ],
        ..RowEdits::default()
    };
    let err = db.edit_rows(&[("t", &edits)]).unwrap_err();
    assert_eq!(err.to_string(), failed);
    assert_eq!(err.row, Some(ferrous_db::EditedRow::Insert(0)));
}

#[test]
fn many_rows_that_start_alike_are_told_apart() {
    let mut db = db(&["CREATE TABLE t (tenant TEXT, n INT, UNIQUE (tenant, n))"]);
    let values: Vec<String> = (0..5_000).map(|n| format!("('same', {n})")).collect();
    run_all(
        &mut db,
        &[&format!("INSERT INTO t VALUES {}", values.join(", "))],
    );
    refused(
        &mut db,
        &[(
            "INSERT INTO t VALUES ('same', 4999)",
            "UNIQUE constraint failed: tenant, n",
        )],
    );
    run_all(
        &mut db,
        &["INSERT INTO t VALUES ('same', 5000), ('other', 1)"],
    );
}

#[test]
fn a_name_is_told_with_what_it_is_of() {
    let mut db = db(&[
        TABLE,
        "CREATE TABLE u (c INT REFERENCES t (c), CONSTRAINT \"of t\" FOREIGN KEY (c) REFERENCES t (c))",
        "INSERT INTO t VALUES (1, 'x', 5), (2, 'x', 6)",
    ]);
    refused(
        &mut db,
        &[
            (
                "INSERT INTO t VALUES (1, 'y', 6)",
                "UNIQUE constraint failed: one_c (c)",
            ),
            (
                "INSERT INTO t VALUES (1, 'x', 7)",
                "UNIQUE constraint failed: a, b",
            ),
            (
                "INSERT INTO t VALUES (9, 'x', 7)",
                "CHECK constraint failed: in_order (a < c)",
            ),
            (
                "UPDATE t SET c = 0 WHERE a = 2",
                "CHECK constraint failed: in_order (a < c)",
            ),
            (
                "INSERT INTO u VALUES (4)",
                "FOREIGN KEY constraint failed: c references t.c",
            ),
        ],
    );
    run_all(
        &mut db,
        &[
            "INSERT INTO t (a) VALUES (99)",
            "INSERT INTO u VALUES (5), (NULL)",
        ],
    );
    // A named one can be pointed to, and is.
    refused(
        &mut db,
        &[("UPDATE t SET c = 50 WHERE c = 5", "u.c references t.c")],
    );
}

#[test]
fn those_that_make_no_sense_are_refused() {
    let mut db = db(&["CREATE TABLE p (id INT PRIMARY KEY, a INT, b INT, UNIQUE (a, b))"]);
    for (definition, words) in [
        ("a INT, UNIQUE (a, nope)", "Column 'nope' not found"),
        (
            "a INT, b INT, UNIQUE (a, b, a)",
            "Column a is listed more than once in UNIQUE",
        ),
        ("a INT, CONSTRAINT k CHECK (b > 0)", "Column 'b' not found"),
        (
            "a INT, CONSTRAINT k CHECK (1 > 0)",
            "A CHECK has to name a column",
        ),
        (
            "a INT, CONSTRAINT k CHECK (rowid > 0)",
            "Column 'rowid' not found",
        ),
        (
            "a TEXT, CONSTRAINT k CHECK (a < CURRENT_TIMESTAMP)",
            "A CHECK cannot use CURRENT_TIMESTAMP",
        ),
        (
            "a INT, CONSTRAINT k UNIQUE (a), CONSTRAINT k CHECK (a > 0)",
            "more than one constraint called k",
        ),
        (
            "a INT, CONSTRAINT \"\" CHECK (a > 0)",
            "A constraint needs a name",
        ),
        (
            "a INT, CONSTRAINT k FOREIGN KEY (b) REFERENCES p (id)",
            "Column 'b' not found",
        ),
        (
            "a INT, CONSTRAINT k FOREIGN KEY (a) REFERENCES nope (id)",
            "Table 'nope' not found",
        ),
        (
            "a TEXT, CONSTRAINT k FOREIGN KEY (a) REFERENCES p (id)",
            "Type mismatch for column 'a'",
        ),
        // One column of several that are unique is not unique.
        (
            "a INT, CONSTRAINT k FOREIGN KEY (a) REFERENCES p (a)",
            "neither UNIQUE nor PRIMARY KEY",
        ),
        ("a INT REFERENCES p (b)", "neither UNIQUE nor PRIMARY KEY"),
        (
            "a INT, b INT, CONSTRAINT k FOREIGN KEY (a, b) REFERENCES p (a, b)",
            "several columns",
        ),
        (
            "a INT, CONSTRAINT k PRIMARY KEY (a)",
            "A PRIMARY KEY with a name (CONSTRAINT k)",
        ),
        (
            "a INT, b INT, PRIMARY KEY (a, b)",
            "PRIMARY KEY (a, b) over several columns",
        ),
        (
            "a INT CONSTRAINT k NOT NULL",
            "A named constraint (CONSTRAINT k) that is not after the columns",
        ),
        (
            "a INT CONSTRAINT k CHECK (a > 0)",
            "that is not after the columns",
        ),
    ] {
        let sql = format!("CREATE TABLE t ({definition})");
        refused(&mut db, &[(sql.as_str(), words)]);
    }
}

#[test]
fn the_library_makes_them_too() {
    let mut db = FerrousDB::in_memory();
    let column = |name: &str| ColumnSchema::new(name.to_string(), "INT".to_string());
    let unique = TableConstraint {
        name: Some("pair".to_string()),
        rule: TableRule::Unique(vec!["a".to_string(), "b".to_string()]),
    };
    db.create_constrained_table("t", vec![column("a"), column("b")], vec![unique.clone()])
        .unwrap();
    assert_eq!(db.tables["t"].constraints, [unique]);
    assert_eq!(
        db.tables["t"].to_sql(),
        "CREATE TABLE t (a INTEGER, b INTEGER, CONSTRAINT pair UNIQUE (a, b))"
    );
    assert!(!db.tables["t"].is_key("a"));
    let before = db.clone();
    let wrong = TableConstraint {
        name: None,
        rule: TableRule::Check("nope > 1".to_string()),
    };
    assert!(db
        .create_constrained_table("u", vec![column("a")], vec![wrong])
        .is_err());
    assert!(db == before);
}

#[test]
fn they_are_written_back_and_kept_in_the_file() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            TABLE,
            "CREATE TABLE \"a b\" (\"x y\" INT, z INT, CONSTRAINT \"the c\" CHECK (\"x y\" > 0 OR z IS NULL), \
             UNIQUE (z, \"x y\"))",
            "INSERT INTO t VALUES (1, 'x', 2)",
        ],
    );
    let expected = [
        (
            "t",
            "CREATE TABLE t (a INTEGER, b TEXT, c INTEGER, UNIQUE (a, b), CONSTRAINT one_c UNIQUE (c), \
             CONSTRAINT in_order CHECK (a < c))",
        ),
        (
            "a b",
            "CREATE TABLE \"a b\" (\"x y\" INTEGER, z INTEGER, CONSTRAINT \"the c\" CHECK (\"x y\" > 0 OR z \
             IS NULL), UNIQUE (z, \"x y\"))",
        ),
    ];
    let saved = db.to_bytes().unwrap();
    drop(db);
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(db.to_bytes().unwrap(), saved);
    let mut copy = FerrousDB::in_memory();
    for (table, sql) in expected {
        assert_eq!(db.tables[table].to_sql(), sql);
        run_all(&mut copy, &[sql]);
        assert_eq!(copy.tables[table].constraints, db.tables[table].constraints);
    }
    refused(
        &mut db,
        &[
            (
                "INSERT INTO t VALUES (1, 'x', 3)",
                "UNIQUE constraint failed: a, b",
            ),
            ("INSERT INTO t VALUES (5, 'x', 3)", "in_order"),
        ],
    );
    // A table without any is what it always was.
    let plain = self::db(&["CREATE TABLE t (a INT UNIQUE, b TEXT, CHECK (a > 0))"]);
    let dropped = self::db(&[
        "CREATE TABLE t (a INT UNIQUE, b TEXT, CHECK (a > 0), CONSTRAINT k CHECK (b <> ''))",
        "ALTER TABLE t DROP CONSTRAINT k",
    ]);
    assert_eq!(plain.to_bytes().unwrap(), dropped.to_bytes().unwrap());
    assert_eq!(
        plain.tables["t"].schema[0].constraints,
        [Constraint::Unique, Constraint::Check("a > 0".to_string())]
    );
}

#[test]
fn a_file_with_constraints_of_nothing_is_refused() {
    let mut db = db(&[TABLE]);
    let table = db.tables.remove("t").unwrap();
    db.tables.insert("u".to_string(), table);
    // The table is saved under its name, so this one can be read.
    assert!(FerrousDB::from_bytes(&db.to_bytes().unwrap()).is_ok());
    let bytes = db.to_bytes().unwrap();
    for at in 0..bytes.len() {
        let mut damaged = bytes.clone();
        damaged[at] ^= 1;
        assert!(FerrousDB::from_bytes(&damaged).is_err(), "byte {at}");
    }
}

#[test]
fn they_follow_the_names_of_columns() {
    let mut db = db(&[
        "CREATE TABLE p (id INT, CONSTRAINT key UNIQUE (id))",
        "CREATE TABLE t (a INT, b INT, up INT, CONSTRAINT one UNIQUE (a, b), CONSTRAINT more CHECK (a + b > 0), \
         CONSTRAINT up FOREIGN KEY (up) REFERENCES t (a) ON DELETE SET NULL, CONSTRAINT one_a UNIQUE (a), \
         CONSTRAINT to_p FOREIGN KEY (b) REFERENCES p (id))",
        "INSERT INTO p VALUES (1), (2)",
        "INSERT INTO t VALUES (5, 1, NULL), (6, 2, 5)",
        "ALTER TABLE t RENAME COLUMN a TO \"new a\", RENAME COLUMN up TO parent, RENAME TO u",
        "ALTER TABLE p RENAME COLUMN id TO number, RENAME TO q",
    ]);
    assert_eq!(
        db.tables["u"].to_sql(),
        "CREATE TABLE u (\"new a\" INTEGER, b INTEGER, parent INTEGER, CONSTRAINT one UNIQUE (\"new a\", b), \
         CONSTRAINT more CHECK (\"new a\" + b > 0), CONSTRAINT up FOREIGN KEY (parent) REFERENCES u (\"new a\") \
         ON DELETE SET NULL, CONSTRAINT one_a UNIQUE (\"new a\"), CONSTRAINT to_p FOREIGN KEY (b) REFERENCES q \
         (number))"
    );
    refused(
        &mut db,
        &[
            ("INSERT INTO u VALUES (5, 2, NULL)", "one_a (new a)"),
            ("INSERT INTO u VALUES (7, -9, NULL)", "more"),
            (
                "INSERT INTO u VALUES (7, 9, NULL)",
                "to_p (b references q.number)",
            ),
            ("DROP TABLE q", "u.b references it"),
        ],
    );
    run_all(&mut db, &["DELETE FROM u WHERE \"new a\" = 5"]);
    assert_eq!(rows(&db, "SELECT * FROM u"), ["6|2|NULL"]);
}

#[test]
fn a_column_that_is_in_one_goes_only_with_it() {
    let mut db = db(&[
        "CREATE TABLE t (a INT, b INT, c INT, up INT, CONSTRAINT pair UNIQUE (a, b), UNIQUE (b, c), \
         CONSTRAINT alone CHECK (c > 0), CONSTRAINT both CHECK (a < c), CONSTRAINT k UNIQUE (up), \
         CONSTRAINT self FOREIGN KEY (c) REFERENCES t (up))",
        "INSERT INTO t VALUES (1, 1, 2, 2)",
    ]);
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE t DROP COLUMN a",
                "Column 't.a' cannot be dropped: CONSTRAINT pair UNIQUE (a, b) names it",
            ),
            ("ALTER TABLE t DROP COLUMN b", "pair UNIQUE (a, b) names it"),
            (
                "ALTER TABLE t DROP CONSTRAINT pair, DROP COLUMN b",
                "UNIQUE (b, c) names it",
            ),
            (
                "ALTER TABLE t DROP COLUMN up",
                "CONSTRAINT self FOREIGN KEY (c) REFERENCES t (up) names it",
            ),
            (
                "ALTER TABLE t DROP CONSTRAINT k",
                "neither UNIQUE nor PRIMARY KEY",
            ),
            (
                "ALTER TABLE t DROP CONSTRAINT nope",
                "Table 't' has no constraint called 'nope'",
            ),
            (
                "ALTER TABLE t DROP CONSTRAINT pair, DROP CONSTRAINT pair",
                "has no constraint",
            ),
        ],
    );
    run_all(
        &mut db,
        &["ALTER TABLE t DROP CONSTRAINT pair, DROP CONSTRAINT both, DROP COLUMN a, DROP CONSTRAINT self, DROP COLUMN up"],
    );
    assert_eq!(
        db.tables["t"].to_sql(),
        "CREATE TABLE t (b INTEGER, c INTEGER, UNIQUE (b, c), CONSTRAINT alone CHECK (c > 0))"
    );
    run_all(&mut db, &["INSERT INTO t VALUES (5, 1)"]);
    refused(&mut db, &[("INSERT INTO t VALUES (5, -1)", "alone")]);

    // What others point to has to stay.
    run_all(
        &mut db,
        &[
            "CREATE TABLE p (id INT, CONSTRAINT key UNIQUE (id))",
            "CREATE TABLE c (id INT REFERENCES p (id))",
        ],
    );
    refused(
        &mut db,
        &[(
            "ALTER TABLE p DROP CONSTRAINT key",
            "Column 'p.id' cannot be changed: c.id references it",
        )],
    );
    run_all(
        &mut db,
        &["DROP TABLE c", "ALTER TABLE p DROP CONSTRAINT key"],
    );
}

#[test]
fn what_changes_is_tested_again() {
    let mut db = db(&[
        "CREATE TABLE t (a TEXT, b INT, g TEXT AS (a || 'x') STORED, CONSTRAINT pair UNIQUE (a, b), \
         CONSTRAINT made UNIQUE (g, b), CONSTRAINT short CHECK (LENGTH(g) < 4))",
        "INSERT INTO t (a, b) VALUES ('1', 1), ('01', 1)",
    ]);
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE t MODIFY COLUMN g TEXT AS (a || 'xxx') STORED",
                "short",
            ),
            (
                "ALTER TABLE t MODIFY COLUMN g TEXT AS ('x' || CAST(b AS TEXT)) STORED",
                "UNIQUE constraint failed: made (g, b)",
            ),
            ("ALTER TABLE t MODIFY COLUMN a INT", "|| takes TEXT"),
        ],
    );
    run_all(
        &mut db,
        &["ALTER TABLE t DROP CONSTRAINT made, DROP CONSTRAINT short, DROP COLUMN g"],
    );
    refused(
        &mut db,
        &[(
            "ALTER TABLE t MODIFY COLUMN a INT",
            "UNIQUE constraint failed: pair (a, b)",
        )],
    );
}

#[test]
fn rows_that_break_them_are_found() {
    let mut db = db(&[
        "CREATE TABLE p (id INT PRIMARY KEY)",
        "CREATE TABLE t (a INT, b INT, CONSTRAINT pair UNIQUE (a, b), CONSTRAINT less CHECK (a < b), \
         CONSTRAINT to_p FOREIGN KEY (a) REFERENCES p (id))",
    ]);
    assert!(db.check_integrity().problems.is_empty());
    let table = db.tables.get_mut("t").unwrap();
    for (a, b) in [
        (Some(1), Some(2)),
        (Some(1), Some(2)),
        (Some(3), Some(1)),
        (None, Some(2)),
        (None, Some(2)),
    ] {
        let values = [a, b].map(|value| value.map(DataType::Integer));
        table.add_row(values.to_vec()).unwrap();
    }
    let found = db.check_integrity().problems;
    let told: Vec<(String, Vec<usize>)> = (found.iter())
        .map(|problem| match &problem.fault {
            Fault::BrokenTogether(constraint) => {
                (constraint.name.clone().unwrap(), problem.rows.clone())
            }
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        told,
        [
            ("pair".to_string(), vec![1]),
            ("less".to_string(), vec![2]),
            ("to_p".to_string(), vec![0, 1, 2]),
        ]
    );
    let table = db.tables.get_mut("t").unwrap();
    table.rows.clear();
    table.constraints[0].rule = TableRule::Unique(vec!["nope".to_string()]);
    table.constraints[1].rule = TableRule::Check("nope > 1".to_string());
    let found = db.check_integrity().problems;
    let (first, remaining) = found.split_first().unwrap();
    assert_eq!(
        first.fault,
        Fault::KeyOutOfDate("UNIQUE (a, b)".to_string())
    );
    assert_eq!(remaining.len(), 2);
    assert!(remaining
        .iter()
        .all(|problem| matches!(problem.fault, Fault::UnusableTogether(..))));
}

#[test]
fn one_can_be_added() {
    let mut db = db(&[
        "CREATE TABLE p (id INT PRIMARY KEY)",
        "CREATE TABLE t (a INT, b INT, up INT)",
        "INSERT INTO p VALUES (1)",
        "INSERT INTO t VALUES (1, 1, NULL), (1, 2, NULL), (NULL, NULL, 9)",
    ]);
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE t ADD CONSTRAINT k UNIQUE (a)",
                "UNIQUE constraint failed: k (a)",
            ),
            (
                "ALTER TABLE t ADD CONSTRAINT k CHECK (b < 2)",
                "CHECK constraint failed: k (b < 2)",
            ),
            (
                "ALTER TABLE t ADD CONSTRAINT k FOREIGN KEY (b) REFERENCES p (id)",
                "FOREIGN KEY constraint failed: k (b references p.id)",
            ),
            (
                "ALTER TABLE t ADD CONSTRAINT k UNIQUE (nope)",
                "Column 'nope' not found",
            ),
            (
                "ALTER TABLE t ADD CHECK (b > 0)",
                "without a name in ALTER TABLE",
            ),
            (
                "ALTER TABLE t ADD CONSTRAINT k CHECK (a > 0), ADD CONSTRAINT k CHECK (b > 0)",
                "more than one constraint called k",
            ),
        ],
    );
    run_all(
        &mut db,
        &[
            "ALTER TABLE t ADD UNIQUE (a, b), ADD CONSTRAINT one_b UNIQUE (b), \
             ADD CONSTRAINT self FOREIGN KEY (a) REFERENCES t (b) ON DELETE CASCADE, \
             ADD COLUMN c INT DEFAULT 3, ADD CONSTRAINT small CHECK (c < 4)",
        ],
    );
    assert_eq!(
        db.tables["t"].to_sql(),
        "CREATE TABLE t (a INTEGER, b INTEGER, up INTEGER, c INTEGER DEFAULT 3, UNIQUE (a, b), \
         CONSTRAINT one_b UNIQUE (b), CONSTRAINT self FOREIGN KEY (a) REFERENCES t (b) ON DELETE CASCADE, \
         CONSTRAINT small CHECK (c < 4))"
    );
    refused(
        &mut db,
        &[("INSERT INTO t VALUES (NULL, 2, 1, 1)", "one_b (b)")],
    );
    run_all(&mut db, &["DELETE FROM t WHERE b = 1"]);
    assert_eq!(rows(&db, "SELECT * FROM t"), ["NULL|NULL|9|3"]);
    let change = Alteration::AddConstraint(TableConstraint {
        name: Some("more".to_string()),
        rule: TableRule::Check("c > 0".to_string()),
    });
    assert_eq!(change.to_string(), "ADD CONSTRAINT more CHECK (c > 0)");
    db.alter_table("t", &[change]).unwrap();
    run_all(&mut db, &["ALTER TABLE t DROP CONSTRAINT more"]);
}
