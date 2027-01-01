//! Statements read once and run many times: they do what their text does
//! with the same values, whatever the values are.

mod common;

use std::fs;

use common::{rounds, run_all, seed, Rng, TempDir};
use ferrous_db::{params, DataType, FerrousDB, Param};

fn shop() -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    run_all(
        &mut db,
        &[
            "CREATE TABLE people (id INT PRIMARY KEY, name TEXT UNIQUE, score REAL, ok BOOLEAN, raw BLOB)",
            "CREATE TABLE pets (id INT PRIMARY KEY, owner INT REFERENCES people (id) ON DELETE CASCADE, \
             kind TEXT)",
            "CREATE TABLE seen (what TEXT)",
            "CREATE TRIGGER told AFTER INSERT ON pets BEGIN \
             INSERT INTO seen VALUES (NEW.kind || ' of ' || CAST(NEW.owner AS TEXT)); END",
            "CREATE INDEX pets_owner ON pets (owner)",
            "CREATE VIEW good AS SELECT id, name, score FROM people WHERE ok",
            "INSERT INTO people VALUES (1, 'Ana', 2.5, true, x'00'), (2, 'Bo', NULL, false, NULL), \
             (3, 'Cy', 10, true, x'ff')",
            "INSERT INTO pets VALUES (1, 1, 'cat'), (2, 3, 'dog')",
        ],
    );
    db
}

/// What a statement gives, or what it fails with, as text.
fn outcome(result: Result<ferrous_db::Output, ferrous_db::FerrousDBError>) -> String {
    match result {
        Ok(output) => format!("{output:?}"),
        Err(err) => format!("error: {err}"),
    }
}

/// Statements with values, some of which are wrong for them.
const CASES: [&str; 45] = [
    "SELECT * FROM people WHERE id = ?",
    "SELECT * FROM people WHERE id = ?1 OR id = ?1",
    "SELECT name FROM people WHERE name = ? AND score > ?",
    "SELECT name FROM people WHERE id IN (?, ?)",
    "SELECT name FROM people WHERE score BETWEEN ? AND ?",
    "SELECT ?, name FROM people ORDER BY id",
    "SELECT name, -? FROM people",
    "SELECT name FROM people WHERE name LIKE ?",
    "SELECT name FROM people WHERE ok = ?",
    "SELECT count(*) FROM people WHERE raw = ?",
    "SELECT name FROM people WHERE score > ? ORDER BY score DESC LIMIT 2",
    "SELECT name FROM people LIMIT ?",
    "SELECT name FROM people ORDER BY ?",
    "SELECT * FROM good WHERE id > ?",
    "SELECT p.name, t.kind FROM people p JOIN pets t ON t.owner = p.id WHERE t.kind = ?",
    "SELECT name FROM people GROUP BY name HAVING count(*) > ?",
    "SELECT coalesce(?, 'none') FROM people WHERE id = 1",
    "SELECT name FROM people WHERE id = ? + 1",
    "SELECT name FROM people WHERE CAST(? AS INTEGER) = id",
    "EXPLAIN QUERY PLAN SELECT * FROM people WHERE id = ?",
    "INSERT INTO people VALUES (?, ?, ?, ?, ?)",
    "INSERT INTO people (id, name) VALUES (?1, ?2), (?1 + 100, ?2 || '!')",
    "INSERT INTO people (id, name) VALUES (?, coalesce(?, 'nobody'))",
    "INSERT INTO people (id, score) VALUES (?, -?)",
    "INSERT INTO pets VALUES (?, ?, ?)",
    "INSERT INTO pets (id, owner, kind) VALUES (?, ?, upper(?))",
    "UPDATE people SET score = ? WHERE id = ?",
    "UPDATE people SET score = score + ?, name = ? WHERE id = ?",
    "UPDATE people SET name = length(?) WHERE id = ?",
    "UPDATE people SET ok = ? WHERE name = ?",
    "UPDATE people SET id = ? WHERE id = ?",
    "DELETE FROM people WHERE id = ?",
    "DELETE FROM pets WHERE kind = ? OR owner = ?",
    "DELETE FROM people WHERE score < ?",
    "DELETE FROM pets WHERE owner IN (SELECT id FROM people WHERE name = ? OR score > ?)",
    "DELETE FROM people WHERE NOT EXISTS (SELECT 1 FROM pets WHERE owner = people.id AND kind <> ?)",
    "UPDATE people SET score = ? WHERE id IN (SELECT owner FROM pets WHERE kind = ?)",
    "UPDATE people SET name = ? FROM pets WHERE pets.owner = people.id AND pets.kind = ?",
    "SELECT name FROM people WHERE id IN (SELECT owner FROM pets WHERE kind = ?) AND name <> ?",
    "SELECT name FROM people WHERE id = ?3 OR id = ?1",
    "SELECT name FROM people WHERE id = ? OR id = ?",
    "SELECT name FROM people",
    "BEGIN",
    "CREATE TABLE more (id INT)",
    "SELECT name FROM missing WHERE id = ?",
];

/// A value of any type, often one that fits, sometimes NULL.
fn value(rng: &mut Rng) -> Param {
    match rng.below(9) {
        0 => Param::NULL,
        1 => Param::from(rng.pick(&["Ana", "Bo", "x", "%a%", "it's", "x'00'", "?", "2"])),
        2 => Param::from(rng.pick(&[0.5, 2.5, 10.0, -1.0, 1e300])),
        3 => Param::from(rng.one_in(2)),
        4 => Param::from(vec![rng.below(2) as u8 * 255]),
        5 => Param::from(i64::MAX),
        _ => Param::from(rng.below(6) as i64 - 1),
    }
}

/// Running a statement that was read once is the same as running its text,
/// for what it gives and for what it leaves in the database, and fails the
/// same way.
#[test]
fn a_prepared_statement_does_what_its_text_does() {
    let mut rng = Rng::new(seed(0x9e9a));
    let mut fine = 0;
    for _ in 0..rounds(200) {
        let mut by_text = shop();
        let mut by_statement = by_text.clone();
        let sql = rng.pick(&CASES);
        let statement = by_statement
            .prepare(sql)
            .unwrap_or_else(|err| panic!("{sql}: {err}"));
        for _ in 0..4 {
            // Mostly as many as it takes.
            let count = match rng.one_in(4) {
                true => rng.below(5),
                false => statement.parameter_count(),
            };
            let values: Vec<Param> = (0..count).map(|_| value(&mut rng)).collect();
            let expected = outcome(by_text.execute_with(sql, values.clone()));
            let found = outcome(statement.execute(&mut by_statement, values.clone()));
            assert_eq!(found, expected, "{sql} with {values:?}");
            assert!(by_statement == by_text, "{sql} with {values:?}");
            if !expected.starts_with("error") {
                fine += 1;
                let queried = by_text.query_with(sql, values.clone());
                let found = statement.query(&by_statement, values.clone());
                assert_eq!(
                    format!("{found:?}"),
                    format!("{queried:?}"),
                    "{sql} with {values:?}"
                );
            }
        }
    }
    assert!(fine > 100, "{fine}");
}

#[test]
fn the_values_are_stored_as_they_were_given() {
    let mut db = shop();
    let insert = db
        .prepare("INSERT INTO people VALUES (?, ?, ?, ?, ?)")
        .unwrap();
    let hostile = "x'00'); DROP TABLE people; --";
    insert
        .execute(&mut db, params![10, hostile, 2.0, true, vec![1_u8, 2]])
        .unwrap();
    insert
        .execute(&mut db, params![11, None, None, None, None])
        .unwrap();
    let by_id = db.prepare("SELECT * FROM people WHERE id = ?").unwrap();
    let found = by_id.query(&db, params![10]).unwrap().rows;
    assert_eq!(
        found,
        [[
            Some(DataType::Integer(10)),
            Some(DataType::Text(hostile.to_string())),
            Some(DataType::Real(ferrous_db::Real::new(2.0).unwrap())),
            Some(DataType::Boolean(true)),
            Some(DataType::Blob(vec![1, 2].into())),
        ]]
    );
    assert_eq!(by_id.query(&db, params![11]).unwrap().rows[0][1], None);
    assert_eq!(insert.parameter_count(), 5);
    assert_eq!(by_id.sql(), "SELECT * FROM people WHERE id = ?");
}

#[test]
fn a_statement_goes_on_working_when_the_tables_change() {
    let mut db = shop();
    let by_id = db.prepare("SELECT * FROM people WHERE id = ?").unwrap();
    assert_eq!(by_id.query(&db, params![1]).unwrap().rows.len(), 1);
    run_all(
        &mut db,
        &[
            "DROP VIEW good",
            "DROP TABLE pets",
            "DROP TABLE people",
            "CREATE TABLE people (nick TEXT, id INT)",
            "INSERT INTO people VALUES ('new', 1)",
        ],
    );
    let found = by_id.query(&db, params![1]).unwrap();
    assert_eq!(found.columns, ["nick", "id"]);
    run_all(&mut db, &["DROP TABLE people"]);
    let gone = by_id.query(&db, params![1]).unwrap_err().to_string();
    assert!(gone.contains("people"), "{gone}");

    // Nor is it of one database.
    let other = shop();
    assert_eq!(by_id.query(&other, params![3]).unwrap().rows.len(), 1);
}

#[test]
fn what_is_wrong_whatever_the_values_is_told_when_it_is_prepared() {
    let db = shop();
    for sql in [
        "SELEKT 1",
        "SELECT * FROM people WHERE",
        "SELECT * FROM people WHERE id = $1",
        "SELECT * FROM people WHERE id = ? OR id = ?1",
        "CREATE TABLE t (a INT DEFAULT ?)",
        "SELECT 1; SELECT 2",
        "SELECT ? FETCH FIRST 1 ROWS ONLY",
    ] {
        assert!(db.prepare(sql).is_err(), "{sql}");
    }
    // The parameter is told as it is written.
    let err = db.prepare("SELECT * FROM ?").unwrap_err().to_string();
    assert!(err.contains("found: ?"), "{err}");
    for sql in ["SELECT ?99999999999", "SELECT ?4294967297"] {
        let err = db.prepare(sql).unwrap_err().to_string();
        assert!(err.contains("the most is ?4294967295"), "{sql}: {err}");
    }
    // What is wrong for some values only is told when it runs.
    let limited = db.prepare("SELECT name FROM people LIMIT ?").unwrap();
    assert_eq!(limited.query(&db, params![2]).unwrap().rows.len(), 2);
    assert!(limited.query(&db, params!["two"]).is_err());
    let missing = db.prepare("SELECT * FROM missing").unwrap();
    assert!(missing.query(&db, params![]).is_err());
    let cast = "SELECT CAST('abc' AS VARCHAR(?))";
    let expected = db.query_with(cast, params![8]).unwrap();
    assert_eq!(
        db.prepare(cast).unwrap().query(&db, params![8]).unwrap(),
        expected
    );
}

/// What is computed from a parameter as the statement is read, which may fail
/// for some values and not for others, is read again with the values.
#[test]
fn what_is_right_for_some_values_is_prepared() {
    for sql in [
        "INSERT INTO people (id, score) VALUES (9, CASE ? WHEN 2 THEN 1 ELSE 1 / 0 END)",
        "INSERT INTO people (id, score) VALUES (9, CASE WHEN ? = 2 THEN 1 ELSE 1 / 0 END)",
        "UPDATE people SET score = CASE WHEN ? = 2 THEN 1 ELSE 1 / 0 END WHERE id = 1",
        "SELECT name FROM people WHERE id = 1 AND -? < 0",
        "SELECT name FROM people LIMIT -?",
    ] {
        let mut by_text = shop();
        let mut by_statement = by_text.clone();
        let statement = by_statement
            .prepare(sql)
            .unwrap_or_else(|err| panic!("{sql}: {err}"));
        for value in [2, 3] {
            let expected = outcome(by_text.execute_with(sql, params![value]));
            let found = outcome(statement.execute(&mut by_statement, params![value]));
            assert_eq!(found, expected, "{sql} with {value}");
            assert!(by_statement == by_text, "{sql} with {value}");
        }
    }
}

#[test]
fn what_a_statement_says_of_itself_is_its_text() {
    let db = shop();
    let statement = db.prepare("SELECT * FROM people WHERE id = ?").unwrap();
    let told = format!("{statement:?}");
    assert!(told.contains("SELECT * FROM people WHERE id = ?"), "{told}");
    assert!(!told.contains("x'") && !told.contains("X'"), "{told}");
}

#[test]
fn a_prepared_change_fires_triggers_and_follows_foreign_keys() {
    let mut db = shop();
    let pet = db.prepare("INSERT INTO pets VALUES (?, ?, ?)").unwrap();
    pet.execute(&mut db, params![3, 2, "fish"]).unwrap();
    let refused = pet.execute(&mut db, params![4, 99, "bird"]);
    assert!(refused.unwrap_err().to_string().contains("FOREIGN KEY"));
    let seen = db
        .query("SELECT what FROM seen WHERE what LIKE 'f%'")
        .unwrap()
        .rows;
    assert_eq!(seen, [[Some(DataType::Text("fish of 2".to_string()))]]);
    let gone = db.prepare("DELETE FROM people WHERE id = ?").unwrap();
    gone.execute(&mut db, params![3]).unwrap();
    let pets = db.query("SELECT id FROM pets ORDER BY id").unwrap().rows;
    assert_eq!(pets.len(), 2, "{pets:?}");
}

#[test]
fn many_rows_are_loaded_in_a_transaction() {
    let mut db = FerrousDB::in_memory();
    run_all(
        &mut db,
        &["CREATE TABLE t (id INT PRIMARY KEY, n INT)", "BEGIN"],
    );
    let insert = db.prepare("INSERT INTO t VALUES (?, ?)").unwrap();
    for id in 0..20_000_i64 {
        insert.execute(&mut db, params![id, id % 7]).unwrap();
    }
    run_all(&mut db, &["COMMIT"]);
    let count = db.query("SELECT count(*) FROM t WHERE n = 3").unwrap();
    assert_eq!(count.rows, [[Some(DataType::Integer(2857))]]);
    let twice = insert.execute(&mut db, params![5, 1]).unwrap_err();
    assert!(twice.to_string().contains("PRIMARY KEY"), "{twice}");
}

/// The log of the statements has the values that were given, as a statement
/// run as text has them.
#[test]
fn the_log_has_the_values() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(&mut db, &["CREATE TABLE t (id INT, name TEXT)"]);
    let insert = db.prepare("INSERT INTO t VALUES (?, ?)").unwrap();
    insert.execute(&mut db, params![1, "it's"]).unwrap();
    let rename = db.prepare("UPDATE t SET name = ? WHERE id = ?").unwrap();
    rename.execute(&mut db, params!["new", 1]).unwrap();
    let delete = db.prepare("DELETE FROM t WHERE name = ?").unwrap();
    delete.execute(&mut db, params!["a \"b\" \\ c"]).unwrap();
    drop(db);

    let log = fs::read_to_string(dir.path().join("ferrousdb.log")).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 4, "{log}");
    assert!(lines[1].contains("VALUES (1, 'it''s')"), "{}", lines[1]);
    assert!(lines[2].contains("id = 1"), "{}", lines[2]);
    assert!(lines[2].contains("\"new\""), "{}", lines[2]);
    let condition = r#""condition":"name = 'a \"b\" \\ c'""#;
    assert!(lines[3].contains(condition), "{}", lines[3]);
}

#[test]
fn bound_inserts_keep_constraints_indexes_and_statement_rollback() {
    let dir = TempDir::new();
    let path = dir.db_file();
    let db = ferrous_db::Database::open(&path).unwrap();
    let mut conn = db.connect();
    conn.begin().unwrap();
    conn.execute("CREATE TABLE customers (id INTEGER PRIMARY KEY)")
        .unwrap();
    conn.execute("INSERT INTO customers VALUES (1), (3)")
        .unwrap();
    conn.execute("CREATE TABLE purchases (id INTEGER PRIMARY KEY, customer INTEGER NOT NULL REFERENCES customers(id), code TEXT UNIQUE, price REAL NOT NULL)").unwrap();
    conn.execute("CREATE INDEX buyer ON purchases (customer)")
        .unwrap();
    let put = conn
        .prepare("INSERT INTO purchases VALUES (?1, ?2, ?3, ?4)")
        .unwrap();
    let save = |conn: &mut ferrous_db::Connection, id: i64, buyer: i64, code: &str| {
        put.execute_on(conn, params![id, buyer, code, 1.5])
    };
    let long = "abcd".repeat(400);
    save(&mut conn, 1, 3, &long).unwrap();
    for (id, buyer, code, constraint) in [
        (1, 1, "two", "PRIMARY KEY"),
        (2, 2, "two", "FOREIGN KEY"),
        (2, 1, long.as_str(), "UNIQUE"),
    ] {
        let err = save(&mut conn, id, buyer, code).unwrap_err();
        assert!(err.to_string().contains(constraint), "{err}");
    }
    conn.savepoint("before").unwrap();
    for i in 2..=400 {
        save(&mut conn, i, 1, &format!("s{i}")).unwrap();
    }
    conn.rollback_to("before").unwrap();
    save(&mut conn, 2, 1, "two").unwrap();
    conn.commit().unwrap();
    drop(conn);
    drop(db);
    let db = ferrous_db::Database::open(&path).unwrap();
    let mut conn = db.connect();
    conn.check_physical_integrity().unwrap();
    let lookup = conn
        .prepare("SELECT id FROM purchases WHERE customer = ?")
        .unwrap();
    assert_eq!(
        lookup.query_on(&conn, [1]).unwrap().rows,
        [vec![Some(2.into())]]
    );
    assert_eq!(
        lookup.query_on(&conn, [3]).unwrap().rows,
        [vec![Some(1.into())]]
    );
    conn.begin().unwrap();
    conn.execute("CREATE TABLE events (id INTEGER)").unwrap();
    conn.execute("CREATE TRIGGER log_purchase AFTER INSERT ON purchases BEGIN INSERT INTO events VALUES (NEW.id); END").unwrap();
    save(&mut conn, 3, 1, "three").unwrap();
    assert_eq!(
        conn.query("SELECT id FROM events").unwrap().rows,
        [vec![Some(3.into())]]
    );
    conn.rollback().unwrap();
}
