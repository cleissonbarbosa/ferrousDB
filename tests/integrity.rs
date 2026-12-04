//! Finding what is wrong in a database, and copying it.

mod common;

use std::fs;

use common::TempDir;
use ferrous_db::{
    ColumnSchema, Connection, Constraint, DataType, Database, Fault, FerrousDB, FerrousDBError,
    Index, IndexType, Reference,
};

fn db_with(statements: &[&str]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    for sql in statements {
        db.execute(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    }
    db
}

fn shop() -> FerrousDB {
    db_with(&[
        "CREATE TABLE cities (id INT PRIMARY KEY, name TEXT NOT NULL UNIQUE)",
        "CREATE TABLE people (id INT PRIMARY KEY, age INT CHECK (age >= 0), \
         city INT REFERENCES cities (id), boss INT REFERENCES people (id))",
        "INSERT INTO cities VALUES (1, 'Rio'), (2, 'Recife')",
        "INSERT INTO people VALUES (1, 30, 1, NULL), (2, NULL, 2, 1), (3, 5, NULL, 2)",
        "CREATE INDEX by_city ON people (city)",
    ])
}

/// The problems, as table, column, rows and fault.
fn found(db: &FerrousDB) -> Vec<(String, String, Vec<usize>, Fault)> {
    let problems = db.check_integrity().problems.into_iter();
    problems
        .map(|one| {
            assert_eq!(one.rows.len().min(100), one.count.min(100));
            let (table, column) = (
                one.table.unwrap_or_default(),
                one.column.unwrap_or_default(),
            );
            (table, column, one.rows, one.fault)
        })
        .collect()
}

fn set(db: &mut FerrousDB, table: &str, row: usize, column: &str, value: Option<DataType>) {
    let table = db.tables.get_mut(table).unwrap();
    let column = table.position(column).unwrap();
    table.rows[row].values[column] = value;
}

#[test]
fn nothing_is_wrong_in_a_sound_database() {
    let checked = shop().check_integrity();
    assert_eq!((checked.tables, checked.rows, checked.indexes), (2, 5, 1));
    assert!(checked.problems.is_empty());
    assert!(FerrousDB::in_memory().check_integrity().problems.is_empty());
}

#[test]
fn rows_that_break_a_constraint_are_told() {
    let mut db = shop();
    let int = |n| Some(DataType::Integer(n));
    set(&mut db, "cities", 1, "id", int(1));
    set(&mut db, "cities", 0, "name", None);
    set(&mut db, "people", 0, "age", int(-1));
    set(&mut db, "people", 2, "boss", int(9));
    db.indexes.clear();
    let foreign = |table: &str| Fault::Broken(Constraint::ForeignKey(Reference::new(table, "id")));
    let told = |table: &str, column: &str, rows: &[usize], fault| {
        (table.to_string(), column.to_string(), rows.to_vec(), fault)
    };
    // The rows changed under the indexes of the keys of `cities`.
    let stale = |key: &str| told("cities", "", &[], Fault::KeyOutOfDate(key.to_string()));
    assert_eq!(
        found(&db),
        [
            stale("PRIMARY KEY (id)"),
            stale("UNIQUE (name)"),
            told("cities", "id", &[1], Fault::Broken(Constraint::PrimaryKey)),
            told("cities", "name", &[0], Fault::Broken(Constraint::NotNull)),
            told(
                "people",
                "age",
                &[0],
                Fault::Broken(Constraint::Check("age >= 0".to_string()))
            ),
            told("people", "city", &[1], foreign("cities")),
            told("people", "boss", &[2], foreign("people")),
        ]
    );
    // It only looks.
    let before = db.clone();
    db.check_integrity();
    assert!(db == before);
    // They can be made again.
    db.tables.get_mut("cities").unwrap().rebuild_keys();
    let keys = |fault: &Fault| matches!(fault, Fault::KeyOutOfDate(_));
    assert!(!found(&db).iter().any(|(.., fault)| keys(fault)));
}

/// A program that changes rows in place has the indexes of their keys made
/// again before the next statement, or that statement may let a value in
/// twice.
#[test]
fn keys_that_rows_changed_under_are_made_again() {
    let mut db = shop();
    set(&mut db, "cities", 0, "id", Some(DataType::Integer(7)));
    let refused = |db: &mut FerrousDB| {
        let err = db.execute("INSERT INTO cities VALUES (7, 'Belém')");
        err.is_err_and(|err| err.to_string().contains("PRIMARY KEY"))
    };
    db.tables.get_mut("cities").unwrap().rebuild_keys();
    assert!(refused(&mut db));
    let found = db
        .query("SELECT name FROM cities WHERE id = 7")
        .unwrap()
        .rows;
    assert_eq!(found, [[Some(DataType::Text("Rio".to_string()))]]);
}

#[test]
fn values_and_definitions_that_make_no_sense_are_told() {
    let mut db = shop();
    set(&mut db, "people", 1, "age", Some(DataType::Boolean(true)));
    let people = db.tables.get_mut("people").unwrap();
    people.schema[1].constraints = vec![Constraint::Check("age >".to_string())];
    people.schema[2].constraints = vec![Constraint::ForeignKey(Reference::new("nothing", "id"))];
    people
        .schema
        .push(ColumnSchema::new("id".into(), "INTEGER".into()));
    people
        .schema
        .push(ColumnSchema::new("x".into(), "MONEY".into()));
    people.schema[3].constraints.push(Constraint::PrimaryKey);
    let cities = db.tables.remove("cities").unwrap();
    db.tables.insert("towns".to_string(), cities);
    let faults: Vec<(String, String)> = found(&db)
        .into_iter()
        .map(|(table, column, _, fault)| {
            let fault = format!("{fault:?}");
            let kind = fault.split(['(', ' ']).next().unwrap().to_string();
            (format!("{table}.{column}"), kind)
        })
        .collect();
    let told = |place: &str, kind: &str| (place.to_string(), kind.to_string());
    assert_eq!(
        faults,
        [
            told("people.", "SeveralPrimaryKeys"),
            told("people.", "KeyOutOfDate"),
            told("people.", "WrongLength"),
            told("people.age", "WrongType"),
            told("people.age", "Unusable"),
            told("people.city", "Unusable"),
            told("people.boss", "Broken"),
            told("people.id", "RepeatedColumn"),
            told("people.x", "UnknownType"),
            told("towns.", "OtherName"),
        ]
    );
    db.tables.get_mut("people").unwrap().schema.clear();
    assert!(found(&db).iter().any(|one| one.3 == Fault::NoColumns));
}

#[test]
fn indexes_that_make_no_sense_are_told() {
    let mut db = shop();
    let people = db.tables.get_mut("people").unwrap();
    let values = [("id", 9), ("city", 1)];
    let values = values.map(|(name, value)| (name.to_string(), DataType::Integer(value)));
    let values = people.listed(values).unwrap();
    people.add_row(values).unwrap();
    let lost = Index::new("people".into(), "gone".into(), IndexType::Hash);
    db.indexes.insert("lost".to_string(), lost);
    let faults: Vec<Fault> = found(&db).into_iter().map(|one| one.3).collect();
    assert_eq!(
        faults,
        [
            Fault::IndexOutOfDate("by_city".to_string()),
            Fault::IndexOnNothing("lost".to_string()),
        ]
    );
}

#[test]
fn ids_that_are_not_in_order_are_told() {
    let mut db = shop();
    let people = db.tables.get_mut("people").unwrap();
    let count = people.rows.len();
    people.rows[1].id = people.rows[0].id;
    people.rows[count - 1].id = people.next_id;
    let told = found(&db);
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told[0].2, [1, count - 1]);
    assert_eq!(told[0].3, Fault::WrongId);
    // Nor could they be saved.
    assert!(db.to_bytes().is_err());
}

#[test]
fn only_some_of_many_rows_are_told() {
    let mut db = db_with(&["CREATE TABLE t (a INT)"]);
    let table = db.tables.get_mut("t").unwrap();
    for _ in 0..250 {
        table.add_row(vec![None]).unwrap();
    }
    table.schema[0].constraints.push(Constraint::NotNull);
    let problems = db.check_integrity().problems;
    assert_eq!((problems[0].count, problems[0].rows.len()), (250, 100));
}

#[test]
fn a_copy_is_the_same_database() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    db.execute("CREATE TABLE t (a INT UNIQUE)").unwrap();
    db.execute("INSERT INTO t VALUES (1), (2)").unwrap();
    let copy = dir.path().join("copy.ferrous");
    db.save_copy(&copy).unwrap();
    assert_eq!(fs::read(&copy).unwrap(), fs::read(dir.db_file()).unwrap());
    let left: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("copy"))
        .collect();
    assert_eq!(left, ["copy.ferrous"], "nothing else is left");
    // It is replaced whole, and is a database of its own.
    db.execute("INSERT INTO t VALUES (3)").unwrap();
    db.save_copy(&copy).unwrap();
    let mut other = FerrousDB::open(&copy).unwrap();
    assert_eq!(other.tables["t"].rows.len(), 3);
    other.execute("INSERT INTO t VALUES (4)").unwrap();
    assert_eq!(db.tables["t"].rows.len(), 3);
    // One that is open is left alone.
    let before = fs::read(&copy).unwrap();
    let err = db.save_copy(&copy).unwrap_err();
    assert!(
        matches!(err, FerrousDBError::DatabaseLocked { .. }),
        "{err}"
    );
    assert_eq!(fs::read(&copy).unwrap(), before);
    drop(other);
    db.save_copy(&copy).unwrap();
}

#[test]
fn a_copy_that_cannot_be_made_changes_nothing() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    db.execute("CREATE TABLE t (a INT)").unwrap();
    let before = fs::read(dir.db_file()).unwrap();
    let err = db.save_copy(dir.db_file()).unwrap_err().to_string();
    assert!(err.contains("copy of itself"), "{err}");
    for beside in ["data.ferrous.lock", "data.ferrous.tmp"] {
        let err = db.save_copy(dir.path().join(beside)).unwrap_err();
        assert!(
            err.to_string().contains("copy of itself"),
            "{beside}: {err}"
        );
    }
    assert!(db.save_copy(dir.path()).is_err(), "a directory");
    assert!(db.save_copy(dir.path().join("no/where.ferrous")).is_err());
    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO t VALUES (1)").unwrap();
    let copy = dir.path().join("copy.ferrous");
    let err = db.save_copy(&copy).unwrap_err().to_string();
    assert!(err.contains("transaction"), "{err}");
    assert!(!copy.exists());
    db.execute("ROLLBACK").unwrap();
    assert_eq!(fs::read(dir.db_file()).unwrap(), before);
    // One that lives in memory can be kept too.
    let memory = db_with(&["CREATE TABLE m (a INT)"]);
    memory.save_copy(&copy).unwrap();
    assert!(FerrousDB::open(&copy).unwrap().tables.contains_key("m"));
}

#[cfg(unix)]
#[test]
fn a_copy_is_as_private_as_the_database() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    db.execute("CREATE TABLE t (a INT)").unwrap();
    common::set_mode(&dir.db_file(), 0o600);
    let copy = dir.path().join("copy.ferrous");
    db.save_copy(&copy).unwrap();
    let mode = fs::metadata(&copy).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// Runs `sql` in a transaction, one statement at a time, and checks after
/// each that nothing is wrong, as seen from inside the transaction.
fn sound_after_each(conn: &mut Connection, statements: &[&str]) {
    for sql in statements {
        conn.execute(sql)
            .unwrap_or_else(|err| panic!("{sql}: {err}"));
        let checked = conn
            .check_integrity()
            .unwrap_or_else(|err| panic!("after {sql}: {err}"));
        assert!(
            checked.problems.is_empty(),
            "after {sql}: {:?}",
            checked.problems
        );
    }
}

/// What a transaction made, dropped or moved is in its own catalog until
/// COMMIT, and not yet in the one written in the file: the check inside the
/// transaction counts the pages of the trees as the transaction has them.
#[test]
fn a_transaction_that_changed_the_schema_is_sound_from_inside() {
    let ways = ["BEGIN", "BEGIN CONCURRENT"]
        .into_iter()
        .flat_map(|begin| [(begin, "ROLLBACK"), (begin, "COMMIT")]);
    for (begin, end) in ways {
        let db = Database::in_memory();
        let mut conn = db.connect();
        sound_after_each(
            &mut conn,
            &[
                "CREATE TABLE t (a INTEGER)",
                "INSERT INTO t VALUES (1)",
                "CREATE TABLE old (id INTEGER PRIMARY KEY, name TEXT UNIQUE)",
                "INSERT INTO old VALUES (1, 'a'), (2, 'b')",
                "CREATE INDEX old_name ON old (name)",
                "CREATE INDEX t_a ON t (a)",
            ],
        );
        let before = db.to_bytes().unwrap();
        let at_start = conn.check_physical_integrity().unwrap();
        sound_after_each(
            &mut conn,
            &[
                begin,
                "CREATE TABLE u (b TEXT)",
                "INSERT INTO u VALUES ('x')",
                "CREATE TABLE keyed (id INTEGER PRIMARY KEY, name TEXT UNIQUE)",
                "INSERT INTO keyed VALUES (1, 'a')",
                "CREATE INDEX u_b ON u (b)",
                "DROP INDEX t_a",
                "DROP TABLE old",
                "ALTER TABLE t ADD COLUMN c TEXT",
                "CREATE VIEW v AS SELECT a FROM t",
                "SAVEPOINT s",
                "CREATE TABLE w (a INTEGER)",
                "DROP TABLE u",
                "ROLLBACK TO s",
                "RELEASE s",
                "DROP TABLE keyed",
            ],
        );
        let inside = conn.check_physical_integrity().unwrap();
        // The check reads; it leaves the transaction as it was.
        assert!(conn.in_transaction());
        assert!(db.to_bytes().unwrap() == before);
        sound_after_each(&mut conn, &[end]);
        let after = conn.check_physical_integrity().unwrap();
        if end == "ROLLBACK" {
            assert!(db.to_bytes().unwrap() == before);
            assert_eq!(after, at_start);
        } else {
            // t, u and its index, and v.
            assert_eq!(inside.catalog_entries, 4, "{inside:?}");
            assert_eq!(after.catalog_entries, 4, "{after:?}");
            let again = Database::from_bytes(&db.to_bytes().unwrap()).unwrap();
            assert!(again
                .connect()
                .check_integrity()
                .unwrap()
                .problems
                .is_empty());
        }
    }
}

/// The root of a tree moves when it splits, with no change to the schema.
#[test]
fn a_transaction_that_grew_a_table_is_sound_from_inside() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    sound_after_each(
        &mut conn,
        &[
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT)",
            "CREATE INDEX t_a ON t (a)",
            "INSERT INTO t VALUES (1, 'x')",
        ],
    );
    let before = db.to_bytes().unwrap();
    let pages = conn.check_physical_integrity().unwrap().total_pages;
    conn.execute("BEGIN").unwrap();
    let wide = "w".repeat(200);
    for id in 2..400 {
        conn.execute(&format!("INSERT INTO t VALUES ({id}, '{wide}{id}')"))
            .unwrap();
    }
    sound_after_each(&mut conn, &["DELETE FROM t WHERE id % 3 = 0"]);
    let inside = conn.check_physical_integrity().unwrap();
    assert!(inside.total_pages > pages + 20, "{inside:?}");
    sound_after_each(&mut conn, &["DELETE FROM t WHERE id > 1"]);
    sound_after_each(&mut conn, &["ROLLBACK"]);
    assert!(db.to_bytes().unwrap() == before);
}

/// The trees of a full-text and of a vector index are counted as well.
#[test]
fn a_transaction_that_made_search_indexes_is_sound_from_inside() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    sound_after_each(
        &mut conn,
        &[
            "CREATE TABLE items (id INTEGER PRIMARY KEY, body TEXT NOT NULL, emb VECTOR)",
            "INSERT INTO items VALUES (1, 'paged trees in rust', VEC('[1.0, 0.0, 0.0]'))",
            "CREATE FULLTEXT INDEX old_body ON items (body)",
        ],
    );
    let before = db.to_bytes().unwrap();
    sound_after_each(
        &mut conn,
        &[
            "BEGIN",
            "CREATE FULLTEXT INDEX items_body ON items (body)",
            "CREATE VECTOR INDEX items_emb ON items (emb) USING cosine",
            "INSERT INTO items VALUES (2, 'a log written ahead', VEC('[0.0, 1.0, 0.0]'))",
            "DROP INDEX old_body",
            "PRAGMA user_version = 7",
            "ANALYZE",
        ],
    );
    // items and its key, two search indexes, the statistics and the version.
    let inside = conn.check_physical_integrity().unwrap();
    assert_eq!(inside.catalog_entries, 6, "{inside:?}");
    sound_after_each(&mut conn, &["ROLLBACK"]);
    assert!(db.to_bytes().unwrap() == before);
}
