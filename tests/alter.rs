//! ALTER TABLE: what it does to the definition, the rows, the indexes and the
//! tables that refer to it, and that a refused one does nothing.

mod common;

use common::TempDir;
use ferrous_db::{
    command::SQLCommand, sql_parser::parse_sql, Alteration, ColumnSchema, DataType, FerrousDB,
    IndexType, Place, Row,
};

fn run(db: &mut FerrousDB, statements: &[&str]) {
    for sql in statements {
        if let Err(err) = db.execute(sql) {
            panic!("{sql}: {err}");
        }
    }
}

fn db_with(statements: &[&str]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    run(&mut db, statements);
    db
}

/// That each statement fails with an error that has the text, and changes
/// nothing.
fn refused(db: &mut FerrousDB, statements: &[(&str, &str)]) {
    for (sql, expected) in statements {
        let before = db.clone();
        let err = db.execute(sql).expect_err(sql).to_string();
        assert!(err.contains(expected), "{sql}: {err}");
        assert!(*db == before, "{sql} changed the database");
    }
}

fn columns(db: &FerrousDB, table: &str) -> Vec<String> {
    let schema = &db.tables[table].schema;
    schema.iter().map(|column| column.to_sql()).collect()
}

/// The rows of a query, as text.
fn rows(db: &FerrousDB, sql: &str) -> Vec<Vec<String>> {
    let text = |value: Option<DataType>| value.map_or("NULL".to_string(), |v| v.get_value());
    let rows = db.query(sql).unwrap().rows.into_iter();
    rows.map(|row| row.into_iter().map(text).collect())
        .collect()
}

/// That every index says what a fresh one would.
fn check_indexes(db: &FerrousDB) {
    for (name, index) in &db.indexes {
        let table = &db.tables[index.table_name()];
        let mut fresh = index.clone();
        fresh.rebuild(&table.rows);
        assert!(*index == fresh, "{name}");
        let column = index.column_name();
        assert!(table.schema.iter().any(|one| one.name == column), "{name}");
    }
}

fn shop() -> FerrousDB {
    db_with(&[
        "CREATE TABLE cities (id INT PRIMARY KEY, name TEXT NOT NULL UNIQUE)",
        "CREATE TABLE people (id INT PRIMARY KEY, name TEXT, age INT CHECK (age >= 0), \
         city INT REFERENCES cities (id), boss INT REFERENCES people (id))",
        "INSERT INTO cities VALUES (1, 'Rio'), (2, 'Sao Paulo')",
        "INSERT INTO people VALUES (1, 'Ana', 30, 1, NULL), (2, 'Ivo', NULL, 2, 1), \
         (3, NULL, 41, NULL, 1)",
        "CREATE INDEX by_city ON people (city)",
        "CREATE INDEX by_name ON people USING HASH (name)",
    ])
}

#[test]
fn a_column_is_added_without_a_value() {
    let mut db = shop();
    run(
        &mut db,
        &[
            "ALTER TABLE people ADD COLUMN email VARCHAR(80) UNIQUE",
            "ALTER TABLE people ADD active BOOLEAN FIRST",
            "ALTER TABLE people ADD COLUMN note TEXT AFTER name",
        ],
    );
    assert_eq!(
        columns(&db, "people"),
        [
            "active BOOLEAN",
            "id INTEGER PRIMARY KEY",
            "name TEXT",
            "note TEXT",
            "age INTEGER CHECK (age >= 0)",
            "city INTEGER REFERENCES cities (id)",
            "boss INTEGER REFERENCES people (id)",
            "email TEXT UNIQUE",
        ]
    );
    assert_eq!(
        rows(&db, "SELECT id, email, active FROM people WHERE id = 1"),
        [["1", "NULL", "NULL"]]
    );
    run(&mut db, &["UPDATE people SET email = 'a' WHERE id = 1"]);
    refused(
        &mut db,
        &[("UPDATE people SET email = 'a' WHERE id = 2", "UNIQUE")],
    );
}

#[test]
fn a_new_column_that_needs_a_value_is_refused_when_there_are_rows() {
    let mut db = shop();
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE people ADD COLUMN x INT NOT NULL",
                "NOT NULL constraint failed: x",
            ),
            (
                "ALTER TABLE people ADD COLUMN x INT CHECK (x IS NOT NULL)",
                "CHECK constraint failed: x IS NOT NULL",
            ),
            (
                "ALTER TABLE people ADD COLUMN x INT PRIMARY KEY",
                "more than one PRIMARY KEY",
            ),
            (
                "ALTER TABLE people ADD COLUMN name INT",
                "already has a column 'name'",
            ),
            ("ALTER TABLE people ADD COLUMN x FLOAT", "FLOAT"),
            (
                "ALTER TABLE people ADD COLUMN x INT AFTER y",
                "'y' not found",
            ),
            ("ALTER TABLE nope ADD COLUMN x INT", "'nope' not found"),
        ],
    );
    run(
        &mut db,
        &[
            "CREATE TABLE empty (a INT)",
            "ALTER TABLE empty ADD COLUMN x INT NOT NULL CHECK (x > a)",
        ],
    );
    refused(&mut db, &[("INSERT INTO empty VALUES (2, 1)", "CHECK")]);
}

#[test]
fn a_column_is_dropped_with_its_values_and_its_index() {
    let mut db = shop();
    run(&mut db, &["ALTER TABLE people DROP COLUMN city"]);
    assert_eq!(db.tables["people"].schema.len(), 4);
    assert!(!db.indexes.contains_key("by_city"));
    assert!(db.indexes.contains_key("by_name"));
    let has_city = |row: &Row| row.data.contains_key("city");
    assert!(!db.tables["people"].rows.iter().any(has_city));
    // Nothing is left of it for a new one to show.
    run(&mut db, &["ALTER TABLE people ADD COLUMN city INT"]);
    assert_eq!(
        rows(&db, "SELECT city FROM people"),
        [["NULL"], ["NULL"], ["NULL"]]
    );
    // Nothing refers to the cities anymore.
    run(
        &mut db,
        &["ALTER TABLE people DROP age", "DELETE FROM cities"],
    );
    check_indexes(&db);
}

#[test]
fn a_column_that_is_needed_is_not_dropped() {
    let mut db = shop();
    run(
        &mut db,
        &[
            "CREATE TABLE one (a INT)",
            "CREATE TABLE span (low INT, high INT, CHECK (low < high))",
            "CREATE TABLE odd (a INT CHECK (b > 0), b INT)",
        ],
    );
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE cities DROP COLUMN id",
                "Column 'cities.id' cannot be dropped: people.city references it",
            ),
            (
                "ALTER TABLE people DROP COLUMN id",
                "Column 'people.id' cannot be dropped: people.boss references it",
            ),
            ("ALTER TABLE one DROP COLUMN a", "at least one column"),
            ("ALTER TABLE people DROP COLUMN nope", "'nope' not found"),
            (
                "ALTER TABLE span DROP COLUMN high",
                "Column 'span.high' cannot be dropped: CHECK (low < high) names it",
            ),
            (
                "ALTER TABLE span DROP COLUMN low",
                "Column 'span.low' cannot be dropped: CHECK (low < high) names it",
            ),
            // The condition is about another column, which would lose it.
            (
                "ALTER TABLE odd DROP COLUMN a",
                "Column 'odd.a' cannot be dropped: it keeps CHECK (b > 0)",
            ),
            (
                "ALTER TABLE people DROP COLUMN name, DROP COLUMN name",
                "'name' not found",
            ),
        ],
    );
    // What is about the column alone goes with it.
    run(
        &mut db,
        &[
            "ALTER TABLE people DROP COLUMN age",
            "ALTER TABLE odd DROP COLUMN b",
            "ALTER TABLE people DROP COLUMN boss, DROP COLUMN id",
            "ALTER TABLE span DROP COLUMN low, DROP COLUMN high, ADD COLUMN a INT",
        ],
    );
    assert_eq!(columns(&db, "odd"), ["a INTEGER"]);
    assert_eq!(columns(&db, "span"), ["a INTEGER"]);
}

/// A condition on a column that is gone must not become one on another that
/// is given its name.
#[test]
fn a_new_column_does_not_take_the_place_of_a_dropped_one() {
    let mut db = db_with(&[
        "CREATE TABLE t (id INT PRIMARY KEY, low INT, high INT, up INT REFERENCES t (id), \
         CHECK (low < high))",
    ]);
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE t DROP COLUMN high, ADD COLUMN high INT",
                "'t.high' cannot be dropped: CHECK (low < high) names it",
            ),
            (
                "ALTER TABLE t DROP COLUMN id, ADD COLUMN id INT PRIMARY KEY",
                "'t.id' cannot be dropped: t.up references it",
            ),
            (
                "ALTER TABLE t DROP COLUMN high, RENAME COLUMN low TO x, ADD COLUMN high INT",
                "'t.high' cannot be dropped: CHECK (low < high) names it",
            ),
        ],
    );
    // Unless it is written again.
    run(
        &mut db,
        &[
            "ALTER TABLE t DROP COLUMN high, MODIFY COLUMN low INT CHECK (low < high), \
             ADD COLUMN high INT",
            "ALTER TABLE t DROP COLUMN id, DROP COLUMN up",
        ],
    );
    assert_eq!(
        columns(&db, "t"),
        ["low INTEGER CHECK (low < high)", "high INTEGER"]
    );
}

#[test]
fn a_renamed_column_takes_everything_with_it() {
    let mut db = shop();
    run(
        &mut db,
        &[
            "ALTER TABLE people RENAME COLUMN age TO years",
            "ALTER TABLE people RENAME city TO \"home town\"",
            "ALTER TABLE cities RENAME COLUMN id TO code",
            "ALTER TABLE people RENAME COLUMN id TO number",
        ],
    );
    assert_eq!(
        columns(&db, "people"),
        [
            "number INTEGER PRIMARY KEY",
            "name TEXT",
            "years INTEGER CHECK (years >= 0)",
            "\"home town\" INTEGER REFERENCES cities (code)",
            "boss INTEGER REFERENCES people (number)",
        ]
    );
    assert_eq!(
        rows(&db, "SELECT number, years, \"home town\" FROM people"),
        [["1", "30", "1"], ["2", "NULL", "2"], ["3", "41", "NULL"]]
    );
    assert_eq!(db.indexes["by_city"].column_name(), "home town");
    check_indexes(&db);
    refused(
        &mut db,
        &[
            ("UPDATE people SET years = -1 WHERE number = 1", "CHECK"),
            ("DELETE FROM cities WHERE code = 1", "FOREIGN KEY"),
            ("DELETE FROM people WHERE number = 1", "FOREIGN KEY"),
            (
                "ALTER TABLE people RENAME COLUMN name TO boss",
                "already has a column 'boss'",
            ),
            (
                "ALTER TABLE people RENAME COLUMN name TO name",
                "already has a column 'name'",
            ),
            ("ALTER TABLE people RENAME COLUMN x TO y", "'x' not found"),
            (
                "ALTER TABLE people RENAME COLUMN name TO \"\"",
                "need a name",
            ),
        ],
    );
}

#[test]
fn names_can_be_exchanged() {
    let mut db = db_with(&[
        "CREATE TABLE t (a INT, b INT, CHECK (a < b))",
        "CREATE INDEX on_a ON t (a)",
        "INSERT INTO t VALUES (1, 2), (3, 4)",
        "ALTER TABLE t RENAME COLUMN a TO x, RENAME COLUMN b TO a, RENAME COLUMN x TO b",
    ]);
    assert_eq!(columns(&db, "t"), ["b INTEGER CHECK (b < a)", "a INTEGER"]);
    assert_eq!(rows(&db, "SELECT a, b FROM t"), [["2", "1"], ["4", "3"]]);
    assert_eq!(db.indexes["on_a"].column_name(), "b");
    check_indexes(&db);
    refused(&mut db, &[("INSERT INTO t (a, b) VALUES (1, 2)", "CHECK")]);
}

#[test]
fn a_table_can_get_back_the_name_it_had() {
    let mut db = shop();
    let before = db.clone();
    run(
        &mut db,
        &["ALTER TABLE people RENAME TO staff, RENAME TO people"],
    );
    assert!(db == before);
    run(
        &mut db,
        &["ALTER TABLE people RENAME TO staff, ADD COLUMN x INT, RENAME TO people"],
    );
    assert_eq!(columns(&db, "people")[5], "x INTEGER");
    assert_eq!(
        columns(&db, "people")[4],
        "boss INTEGER REFERENCES people (id)"
    );
}

#[test]
fn a_name_with_quotes_is_followed() {
    let mut db = db_with(&[
        "CREATE TABLE t (\"a \"\"b\"\"\" INT CHECK (\"a \"\"b\"\"\" > 0))",
        "ALTER TABLE t RENAME COLUMN \"a \"\"b\"\"\" TO c",
    ]);
    assert_eq!(columns(&db, "t"), ["c INTEGER CHECK (c > 0)"]);
    run(
        &mut db,
        &["ALTER TABLE t RENAME COLUMN c TO \"d\"\"\", ADD COLUMN e INT"],
    );
    assert_eq!(
        columns(&db, "t")[0],
        "\"d\"\"\" INTEGER CHECK (\"d\"\"\" > 0)"
    );
    run(&mut db, &["ALTER TABLE t DROP COLUMN \"d\"\"\""]);
    assert_eq!(columns(&db, "t"), ["e INTEGER"]);
}

/// Text that looks like the name is left alone.
#[test]
fn only_names_are_renamed_in_a_condition() {
    let mut db = db_with(&[
        "CREATE TABLE t (a TEXT CHECK (a <> 'a' AND (a <> 'it''s a' OR \"a\" IS NULL)), \
         ab INT CHECK (ab > 1))",
        "ALTER TABLE t RENAME COLUMN a TO \"true\"",
    ]);
    assert_eq!(
        columns(&db, "t"),
        [
            "\"true\" TEXT CHECK (\"true\" <> 'a' AND (\"true\" <> 'it''s a' OR \"true\" IS NULL))",
            "ab INTEGER CHECK (ab > 1)",
        ]
    );
    run(&mut db, &["INSERT INTO t (\"true\") VALUES ('b')"]);
    refused(
        &mut db,
        &[("INSERT INTO t (\"true\") VALUES ('a')", "CHECK")],
    );
}

#[test]
fn a_renamed_table_takes_everything_with_it() {
    let mut db = shop();
    run(
        &mut db,
        &[
            "ALTER TABLE cities RENAME TO places",
            "ALTER TABLE people RENAME TO \"all people\"",
        ],
    );
    assert!(!db.tables.contains_key("cities") && !db.tables.contains_key("people"));
    assert_eq!(db.tables["all people"].name, "all people");
    assert_eq!(
        columns(&db, "all people")[3..],
        [
            "city INTEGER REFERENCES places (id)",
            "boss INTEGER REFERENCES \"all people\" (id)"
        ]
    );
    assert_eq!(db.indexes["by_city"].table_name(), "all people");
    check_indexes(&db);
    refused(
        &mut db,
        &[
            ("DELETE FROM places WHERE id = 1", "FOREIGN KEY"),
            ("DROP TABLE places", "references it"),
            (
                "ALTER TABLE places RENAME TO \"all people\"",
                "already exists",
            ),
            ("ALTER TABLE places RENAME TO places", "already exists"),
            ("ALTER TABLE places RENAME TO \"\"", "need a name"),
            ("ALTER TABLE cities RENAME TO x", "'cities' not found"),
        ],
    );
    run(&mut db, &["CREATE TABLE people (a INT)"]);
}

#[test]
fn a_modified_column_is_as_it_is_written() {
    let mut db = shop();
    run(
        &mut db,
        &[
            "UPDATE people SET age = 9 WHERE age IS NULL",
            "ALTER TABLE people MODIFY COLUMN age INT NOT NULL CHECK (age < 200) FIRST",
            "ALTER TABLE people MODIFY name TEXT AFTER city",
        ],
    );
    assert_eq!(
        columns(&db, "people"),
        [
            "age INTEGER NOT NULL CHECK (age < 200)",
            "id INTEGER PRIMARY KEY",
            "city INTEGER REFERENCES cities (id)",
            "name TEXT",
            "boss INTEGER REFERENCES people (id)",
        ]
    );
    // What was not written is gone, and what was is tested from now on.
    run(&mut db, &["UPDATE people SET age = -1 WHERE id = 1"]);
    refused(
        &mut db,
        &[
            ("UPDATE people SET age = 200 WHERE id = 1", "CHECK"),
            ("UPDATE people SET age = NULL WHERE id = 1", "NOT NULL"),
            (
                "ALTER TABLE people MODIFY COLUMN name TEXT NOT NULL",
                "NOT NULL constraint failed: name",
            ),
            (
                "ALTER TABLE people MODIFY COLUMN boss INT UNIQUE",
                "UNIQUE constraint failed: boss",
            ),
            (
                "ALTER TABLE people MODIFY COLUMN boss INT CHECK (boss > 1)",
                "CHECK constraint failed: boss > 1",
            ),
            (
                "ALTER TABLE people MODIFY COLUMN age INT REFERENCES cities (id)",
                "FOREIGN KEY constraint failed: age references cities.id",
            ),
            (
                "ALTER TABLE people MODIFY COLUMN age INT CHECK (nope > 1)",
                "'nope' not found",
            ),
            (
                "ALTER TABLE people MODIFY COLUMN nope INT",
                "'nope' not found",
            ),
            (
                "ALTER TABLE people MODIFY COLUMN name TEXT AFTER name",
                "'name' not found",
            ),
            // Other columns point to it.
            (
                "ALTER TABLE cities MODIFY COLUMN id INT",
                "Column 'cities.id' cannot be changed: people.city references it",
            ),
            (
                "ALTER TABLE cities MODIFY COLUMN id TEXT PRIMARY KEY",
                "Column 'cities.id' cannot be changed: people.city references it",
            ),
        ],
    );
    run(
        &mut db,
        &["ALTER TABLE cities MODIFY COLUMN id INT UNIQUE NOT NULL"],
    );
}

#[test]
fn values_are_converted_to_the_new_type_or_nothing_is() {
    let mut db = db_with(&[
        "CREATE TABLE t (n INT, b BOOLEAN, s TEXT, f TEXT)",
        "CREATE INDEX ON t (n)",
        "CREATE INDEX ON t (s)",
        "INSERT INTO t VALUES (7, true, ' 12 ', 'false'), (NULL, NULL, NULL, NULL), \
         (10, false, '-3', 'true')",
        "ALTER TABLE t MODIFY COLUMN n TEXT, MODIFY COLUMN b TEXT, MODIFY COLUMN s INT, \
         MODIFY COLUMN f BOOLEAN",
    ]);
    assert_eq!(
        rows(&db, "SELECT n, b, s, f FROM t ORDER BY n"),
        [
            ["NULL", "NULL", "NULL", "NULL"],
            ["10", "false", "-3", "true"],
            ["7", "true", "12", "false"],
        ]
    );
    assert_eq!(
        db.indexes["t_s"].find(&DataType::Integer(12)),
        Some(&vec![0])
    );
    check_indexes(&db);
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE t MODIFY COLUMN b INT",
                "Type mismatch for column 'b'",
            ),
            (
                "ALTER TABLE t MODIFY COLUMN f INT",
                "Type mismatch for column 'f'",
            ),
            (
                "ALTER TABLE t MODIFY COLUMN s BOOLEAN",
                "Type mismatch for column 's'",
            ),
        ],
    );
}

/// Another type can make values equal, and a condition mean something else.
#[test]
fn conversions_are_checked_against_every_constraint() {
    let mut db = db_with(&[
        "CREATE TABLE t (code TEXT UNIQUE, n INT, m INT, CHECK (n > 9), CHECK (n < m))",
        "INSERT INTO t VALUES ('7', 100, 200), ('07', 50, 70)",
        "CREATE TABLE odd (n INT, m INT CHECK (n > 9))",
        "INSERT INTO odd VALUES (100, 1)",
    ]);
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE t MODIFY COLUMN code INT UNIQUE",
                "UNIQUE constraint failed: code",
            ),
            // A number is not compared with a text.
            (
                "ALTER TABLE t MODIFY COLUMN n TEXT CHECK (n < m)",
                "Type mismatch",
            ),
            // '100' is not greater than '9', wherever that is asked.
            (
                "ALTER TABLE t MODIFY COLUMN n TEXT CHECK (n > 9)",
                "CHECK constraint failed: n > 9",
            ),
            (
                "ALTER TABLE odd MODIFY COLUMN n TEXT",
                "CHECK constraint failed: n > 9",
            ),
        ],
    );
}

#[test]
fn keys_can_change_type_together() {
    let mut db = db_with(&[
        "CREATE TABLE t (id INT PRIMARY KEY, up INT REFERENCES t (id))",
        "INSERT INTO t VALUES (1, NULL), (2, 1)",
        "ALTER TABLE t MODIFY COLUMN id TEXT PRIMARY KEY, \
         MODIFY COLUMN up TEXT REFERENCES t (id)",
    ]);
    refused(
        &mut db,
        &[
            ("DELETE FROM t WHERE id = '1'", "FOREIGN KEY"),
            (
                "ALTER TABLE t MODIFY COLUMN id INT PRIMARY KEY",
                "Type mismatch",
            ),
        ],
    );
}

#[test]
fn a_statement_is_done_whole_or_not_at_all() {
    let mut db = shop();
    refused(
        &mut db,
        &[
            (
                "ALTER TABLE people ADD COLUMN x INT, DROP COLUMN name, \
                 RENAME COLUMN age TO years, RENAME TO staff, MODIFY COLUMN x INT NOT NULL",
                "NOT NULL constraint failed: x",
            ),
            (
                "ALTER TABLE cities RENAME COLUMN id TO code, RENAME TO places, RENAME TO people",
                "'people' already exists",
            ),
        ],
    );
    run(
        &mut db,
        &["ALTER TABLE people ADD COLUMN x INT, DROP COLUMN name, \
           RENAME COLUMN age TO years, RENAME TO staff, MODIFY COLUMN x INT CHECK (x > years)"],
    );
    assert_eq!(
        columns(&db, "staff"),
        [
            "id INTEGER PRIMARY KEY",
            "years INTEGER CHECK (years >= 0)",
            "city INTEGER REFERENCES cities (id)",
            "boss INTEGER REFERENCES staff (id)",
            "x INTEGER CHECK (x > years)",
        ]
    );
    check_indexes(&db);
}

#[test]
fn a_transaction_takes_it_back() {
    let mut db = shop();
    let before = db.clone();
    run(
        &mut db,
        &[
            "BEGIN",
            "ALTER TABLE cities RENAME TO places, RENAME COLUMN id TO code",
            "ALTER TABLE people DROP COLUMN name, MODIFY COLUMN age TEXT",
            "ROLLBACK",
        ],
    );
    assert!(db == before);
}

#[test]
fn it_is_there_when_the_file_is_opened_again() {
    let dir = TempDir::new();
    let path = dir.db_file();
    let mut db = FerrousDB::open(&path).unwrap();
    run(
        &mut db,
        &[
            "CREATE TABLE t (a INT, b TEXT)",
            "INSERT INTO t VALUES (1, 'x')",
            "CREATE INDEX ON t (b)",
            "ALTER TABLE t RENAME TO u, RENAME COLUMN b TO c, ADD COLUMN d BOOLEAN",
        ],
    );
    let before = std::fs::read(&path).unwrap();
    refused(&mut db, &[("ALTER TABLE u DROP COLUMN nope", "not found")]);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let log = std::fs::read_to_string(dir.path().join("ferrousdb.log")).unwrap();
    assert!(
        log.contains("ALTER TABLE t RENAME TO u, RENAME COLUMN b TO c, ADD COLUMN d BOOLEAN"),
        "{log}"
    );
    drop(db);
    let db = FerrousDB::open(&path).unwrap();
    assert_eq!(columns(&db, "u"), ["a INTEGER", "c TEXT", "d BOOLEAN"]);
    assert_eq!(rows(&db, "SELECT a, c, d FROM u"), [["1", "x", "NULL"]]);
    check_indexes(&db);
}

/// What an earlier version let in does not stop changes that leave it alone.
#[test]
fn old_rows_are_tested_only_where_something_changes() {
    let mut db = db_with(&["CREATE TABLE t (a INT NOT NULL, b INT UNIQUE, c INT CHECK (c > 0))"]);
    let table = db.tables.get_mut("t").unwrap();
    for _ in 0..2 {
        let data = [("b", 1), ("c", -1)].map(|(name, n)| (name.to_string(), DataType::Integer(n)));
        table.rows.push(Row { data: data.into() });
    }
    run(
        &mut db,
        &[
            "ALTER TABLE t ADD COLUMN d INT",
            "ALTER TABLE t RENAME COLUMN c TO e",
            "ALTER TABLE t MODIFY COLUMN b INT UNIQUE FIRST",
            "ALTER TABLE t MODIFY COLUMN e INT CHECK (e > 0) CHECK (e < 9)",
            "ALTER TABLE t RENAME TO u",
        ],
    );
    refused(
        &mut db,
        &[
            ("ALTER TABLE u MODIFY COLUMN e INT CHECK (e > 5)", "CHECK"),
            ("ALTER TABLE u MODIFY COLUMN b TEXT UNIQUE", "UNIQUE"),
            (
                "ALTER TABLE u MODIFY COLUMN a INT PRIMARY KEY",
                "PRIMARY KEY",
            ),
        ],
    );
}

/// What a damaged file has under names that nothing has does not come back
/// when something is given them.
#[test]
fn leftovers_of_a_damaged_file_do_not_come_back() {
    let damaged = || {
        let mut db = db_with(&[
            "CREATE TABLE t (id INT, a INT)",
            "INSERT INTO t VALUES (1, 10), (2, NULL)",
        ]);
        let rows = &mut db.tables.get_mut("t").unwrap().rows;
        for (row, column) in [(0, "z"), (1, "b")] {
            let value = DataType::Integer(77);
            rows[row].data.insert(column.to_string(), value);
        }
        let orphan = ferrous_db::Index::new("gone".into(), "x".into(), IndexType::BTree);
        db.indexes.insert("gone_x".to_string(), orphan);
        db
    };
    for (change, query, expected) in [
        ("ADD COLUMN z INT", "SELECT z FROM t", ["NULL", "NULL"]),
        ("RENAME COLUMN a TO b", "SELECT b FROM t", ["10", "NULL"]),
        (
            "DROP COLUMN a, ADD COLUMN b INT",
            "SELECT b FROM t",
            ["NULL", "NULL"],
        ),
        ("RENAME TO gone", "SELECT a FROM gone", ["10", "NULL"]),
    ] {
        let mut db = damaged();
        run(&mut db, &[&format!("ALTER TABLE t {change}")]);
        assert_eq!(rows(&db, query), expected.map(|value| [value]), "{change}");
        assert!(!db.indexes.values().any(|index| {
            let table = db.tables.get(index.table_name());
            table.is_some_and(|table| {
                !table
                    .schema
                    .iter()
                    .any(|one| one.name == index.column_name())
            })
        }));
    }
    // A refused one leaves even those as they were.
    let mut db = damaged();
    refused(
        &mut db,
        &[(
            "ALTER TABLE t RENAME TO gone, ADD COLUMN z INT NOT NULL",
            "NOT NULL",
        )],
    );
}

#[test]
fn what_cannot_be_done_is_refused() {
    let mut db = shop();
    refused(
        &mut db,
        &[
            ("ALTER TABLE people ADD UNIQUE (name)", "ADD UNIQUE (name)"),
            (
                "ALTER TABLE people ADD CONSTRAINT k CHECK (age > 1)",
                "ADD CONSTRAINT",
            ),
            ("ALTER TABLE people DROP CONSTRAINT k", "DROP CONSTRAINT"),
            ("ALTER TABLE people DROP PRIMARY KEY", "DROP PRIMARY KEY"),
            ("ALTER TABLE people DROP COLUMN name CASCADE", "CASCADE"),
            ("ALTER TABLE people DROP COLUMN IF EXISTS name", "IF EXISTS"),
            (
                "ALTER TABLE people ADD COLUMN IF NOT EXISTS x INT",
                "IF NOT EXISTS",
            ),
            ("ALTER TABLE IF EXISTS people ADD COLUMN x INT", "IF EXISTS"),
            ("ALTER TABLE ONLY people ADD COLUMN x INT", "ONLY"),
            (
                "ALTER TABLE people ALTER COLUMN name SET NOT NULL",
                "ALTER COLUMN",
            ),
            (
                "ALTER TABLE people ALTER COLUMN name SET DEFAULT 1",
                "ALTER COLUMN",
            ),
            (
                "ALTER TABLE people CHANGE COLUMN name n TEXT",
                "CHANGE COLUMN",
            ),
            ("ALTER TABLE people ADD COLUMN x INT DEFAULT 1", "DEFAULT"),
            ("ALTER TABLE people ADD COLUMN x INT GENERATED", "GENERATED"),
            (
                "ALTER TABLE people ADD COLUMN x INT LOCATION 'a'",
                "LOCATION",
            ),
            ("ALTER TABLE people", "EOF"),
            ("ALTER TABLE people ADD COLUMN x INT extra", "extra"),
            ("ALTER INDEX by_city RENAME TO x", "ALTER INDEX"),
            ("ALTER VIEW v AS SELECT 1", "ALTER VIEW"),
        ],
    );
}

#[test]
fn quoted_names_stored_by_earlier_versions_are_found() {
    let mut db = db_with(&["CREATE TABLE plain (id INT PRIMARY KEY)"]);
    let mut table = db.tables.remove("plain").unwrap();
    table.name = "\"my t\"".to_string();
    db.tables.insert(table.name.clone(), table);
    run(
        &mut db,
        &["ALTER TABLE \"my t\" ADD COLUMN up INT REFERENCES \"my t\" (id)"],
    );
    assert_eq!(db.tables["\"my t\""].schema.len(), 2);
    // Its name can lose the quotes that are part of it.
    run(&mut db, &["ALTER TABLE \"my t\" RENAME TO \"my t\""]);
    assert_eq!(
        columns(&db, "my t")[1],
        "up INTEGER REFERENCES \"my t\" (id)"
    );
}

#[test]
fn the_library_can_do_it_without_sql() {
    let mut db = shop();
    db.alter_table(
        "people",
        &[
            Alteration::DropColumn("boss".to_string()),
            Alteration::AddColumn {
                column: ColumnSchema::new("active".to_string(), "bool".to_string()),
                place: Some(Place::After("id".to_string())),
            },
        ],
    )
    .unwrap();
    assert_eq!(columns(&db, "people")[1], "active BOOLEAN");
    assert_eq!(db.indexes["by_name"].index_type(), &IndexType::Hash);
    let before = db.clone();
    db.alter_table("people", &[]).unwrap();
    assert!(db == before);
    assert!(db.alter_table("nope", &[]).is_err());
}

/// What an alteration is written as reads back as the same one.
#[test]
fn alterations_are_written_as_sql() {
    let changes = [
        Alteration::RenameColumn {
            from: "a b".to_string(),
            to: "primary".to_string(),
        },
        Alteration::AddColumn {
            column: "x INT NOT NULL CHECK (x <> 0)".parse().unwrap(),
            place: Some(Place::First),
        },
        Alteration::ModifyColumn {
            column: "\"first\" TEXT REFERENCES \"other t\" (\"i d\") UNIQUE"
                .parse()
                .unwrap(),
            place: Some(Place::After("after".to_string())),
        },
        Alteration::DropColumn("if".to_string()),
        Alteration::RenameTable("only".to_string()),
    ];
    let written: Vec<String> = changes.iter().map(|one| one.to_string()).collect();
    let sql = format!("ALTER TABLE \"a t\" {}", written.join(", "));
    match parse_sql(&sql).unwrap() {
        SQLCommand::AlterTable {
            table,
            changes: read,
        } => {
            assert_eq!(table, "a t");
            assert_eq!(read, changes, "{sql}");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        written[..3],
        [
            "RENAME COLUMN \"a b\" TO \"primary\"",
            "ADD COLUMN x INT NOT NULL CHECK (x <> 0) FIRST",
            "MODIFY COLUMN first TEXT REFERENCES \"other t\" (\"i d\") UNIQUE AFTER after",
        ]
    );
}
