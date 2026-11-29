//! Values given apart from the SQL they are for.

mod common;

use common::{run_all, text, TempDir};
use ferrous_db::{params, DataType, FerrousDB, FerrousDBError, Output, Param, Real};

fn notes() -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    run_all(
        &mut db,
        &["CREATE TABLE notes (id INT PRIMARY KEY, body TEXT, score REAL, done BOOLEAN, raw BLOB)"],
    );
    db
}

fn int(value: i64) -> Option<DataType> {
    Some(DataType::Integer(value))
}

fn ids(db: &FerrousDB, sql: &str, params: Vec<Param>) -> Vec<i64> {
    let result = db.query_with(sql, params);
    let result = result.unwrap_or_else(|err| panic!("{sql}: {err}"));
    let ids = result.rows.iter().map(|row| match row[0] {
        Some(DataType::Integer(id)) => id,
        ref other => panic!("{sql}: {other:?}"),
    });
    ids.collect()
}

#[test]
fn every_type_is_stored_as_it_was_given() {
    let mut db = notes();
    let insert = "INSERT INTO notes VALUES (?, ?, ?, ?, ?)";
    db.execute_with(insert, params![1, "a", 2.5, true, vec![0_u8, 255]])
        .unwrap();
    db.execute_with(insert, params![2, None, None, None, None])
        .unwrap();
    db.execute_with(
        insert,
        params![i64::MIN, String::new(), -0.25, false, b"".as_slice()],
    )
    .unwrap();
    db.execute_with(insert, params![i64::MAX, "b", 1e300, None, None])
        .unwrap();

    let rows = &db.tables["notes"].rows;
    let rows: Vec<_> = rows.iter().map(|row| row.values.clone()).collect();
    let real = |number| Some(DataType::Real(Real::new(number).unwrap()));
    let blob = |bytes: &[u8]| Some(DataType::Blob(bytes.into()));
    let flag = |value| Some(DataType::Boolean(value));
    let some = |value: &str| Some(text(value));
    assert_eq!(
        rows,
        [
            [int(1), some("a"), real(2.5), flag(true), blob(&[0, 255])],
            [int(2), None, None, None, None],
            [int(i64::MIN), some(""), real(-0.25), flag(false), blob(b"")],
            [int(i64::MAX), some("b"), real(1e300), None, None],
        ]
    );
}

#[test]
fn text_is_never_read_as_sql() {
    let mut db = notes();
    let hostile = [
        "it's",
        "'",
        "''",
        "'''",
        "\"",
        "x'); DROP TABLE notes; --",
        "' OR '1' = '1",
        "/* ? */ -- ?",
        "?",
        "?1",
        "\\",
        "\\'",
        "\0",
        "\n\r\t",
        "NULL",
        "true",
        "ação 😀 \u{2028}",
        "",
        " ",
    ];
    for (id, body) in (1..).zip(hostile) {
        db.execute_with(
            "INSERT INTO notes (id, body) VALUES (?, ?)",
            params![id, body],
        )
        .unwrap_or_else(|err| panic!("{body:?}: {err}"));
    }
    assert_eq!(db.tables["notes"].rows.len(), hostile.len());
    for (id, body) in (1..).zip(hostile) {
        let found = ids(&db, "SELECT id FROM notes WHERE body = ?", params![body]);
        assert_eq!(found, [id], "{body:?}");
        let found = db
            .query_with("SELECT body FROM notes WHERE id = ?", [id])
            .unwrap();
        assert_eq!(found.rows, [[Some(text(body))]]);
    }
    assert_eq!(
        ids(&db, "SELECT id FROM notes WHERE body <> ?", params!["it's"]).len(),
        hostile.len() - 1
    );
}

#[test]
fn parameters_stand_where_values_can() {
    let mut db = notes();
    let insert = "INSERT INTO notes (id, body) VALUES (?, ?), (?, 'fixed'), (4, ?)";
    let output = db.execute_with(insert, params![1, "a", 2, "c"]).unwrap();
    assert!(matches!(output, Output::Affected { rows: 3, .. }));

    let update = "UPDATE notes SET body = ?, score = ? WHERE id = ? OR id = -?";
    let output = db.execute_with(update, params!["new", 3, 2, -4]).unwrap();
    assert!(matches!(output, Output::Affected { rows: 2, .. }));
    assert_eq!(
        ids(
            &db,
            "SELECT id FROM notes WHERE score = ? ORDER BY id",
            params![3.0]
        ),
        [2, 4]
    );

    let page = "SELECT id FROM notes ORDER BY id LIMIT ? OFFSET ?";
    assert_eq!(ids(&db, page, params![1, 1]), [2]);
    assert_eq!(
        ids(
            &db,
            "SELECT COUNT(*) FROM notes GROUP BY body HAVING COUNT(*) > ?",
            params![1]
        ),
        [2]
    );
    assert_eq!(
        ids(&db, "SELECT id FROM notes WHERE ? = body", params!["a"]),
        [1]
    );

    let output = db
        .execute_with("DELETE FROM notes WHERE id > ?", [1])
        .unwrap();
    assert!(matches!(output, Output::Affected { rows: 2, .. }));
    let output = db
        .execute_with("SELECT id FROM notes WHERE id = ?;", [1])
        .unwrap();
    assert!(matches!(output, Output::Rows(result) if result.rows == [[int(1)]]));
}

#[test]
fn a_null_parameter_is_null() {
    let mut db = notes();
    run_all(
        &mut db,
        &["INSERT INTO notes (id, body) VALUES (1, 'a'), (2, NULL)"],
    );
    // As with the word, nothing is equal to it.
    let equal = "SELECT id FROM notes WHERE body = ?";
    assert_eq!(ids(&db, equal, params![None]), [] as [i64; 0]);
    db.execute_with("UPDATE notes SET body = ? WHERE id = ?", params![None, 1])
        .unwrap();
    assert_eq!(
        ids(&db, "SELECT id FROM notes WHERE body IS NULL", params![]),
        [1, 2]
    );

    let err = db
        .execute_with("INSERT INTO notes (id) VALUES (?)", params![None])
        .unwrap_err();
    assert!(
        matches!(err, FerrousDBError::ConstraintViolation(_)),
        "{err}"
    );
}

#[test]
fn numbered_parameters_can_be_used_more_than_once_and_in_any_order() {
    let mut db = notes();
    db.execute_with(
        "INSERT INTO notes (id, body) VALUES (?2, ?1), (3, ?1)",
        params!["same", 2],
    )
    .unwrap();
    assert_eq!(
        ids(&db, "SELECT id FROM notes WHERE body = ?1", params!["same"]),
        [2, 3]
    );
    assert_eq!(
        ids(
            &db,
            "SELECT id FROM notes WHERE id >= ?1 AND id <= ?1",
            params![3]
        ),
        [3]
    );
}

#[test]
fn a_question_mark_in_text_a_name_or_a_comment_is_no_parameter() {
    let mut db = notes();
    run_all(&mut db, &["CREATE TABLE \"a?b\" (\"?\" TEXT)"]);
    db.execute_with(
        "INSERT INTO \"a?b\" /* ? */ VALUES ('?'), (?) -- ?",
        params!["x"],
    )
    .unwrap();
    let result = db
        .query_with("SELECT \"?\" FROM `a?b` WHERE \"?\" <> ?", ["x"])
        .unwrap();
    assert_eq!(result.rows, [[Some(text("?"))]]);
}

#[test]
fn values_can_be_of_one_type_and_optional() {
    let mut db = notes();
    let body: Option<String> = Some("b".to_string());
    let nothing: Option<i64> = None;
    let name = "c".to_string();
    db.execute_with(
        "INSERT INTO notes (id, body, score) VALUES (?, ?, ?)",
        params![1, body, nothing],
    )
    .unwrap();
    db.execute_with(
        "INSERT INTO notes (id, body) VALUES (?, ?)",
        params![2, &name],
    )
    .unwrap();
    db.execute_with(
        "INSERT INTO notes (id, body) VALUES (3, ?)",
        [DataType::from("d")],
    )
    .unwrap();
    db.execute_with(
        "INSERT INTO notes (id, body) VALUES (4, ?)",
        [None::<DataType>],
    )
    .unwrap();
    db.execute_with(
        "INSERT INTO notes (id, body) VALUES (?, 'e')",
        vec![Some(5_i64)],
    )
    .unwrap();
    let result = db.query("SELECT id, body FROM notes").unwrap();
    let bodies: Vec<_> = result.rows.iter().map(|row| row[1].clone()).collect();
    let some = |value: &str| Some(text(value));
    assert_eq!(bodies, [some("b"), some("c"), some("d"), None, some("e")]);
    assert_eq!(result.rows[4][0], int(5));
}

#[test]
fn a_statement_without_parameters_takes_no_values() {
    let mut db = notes();
    db.execute_with("INSERT INTO notes (id) VALUES (1)", params![])
        .unwrap();
    assert_eq!(ids(&db, "SELECT id FROM notes", params![]), [1]);
}

#[test]
fn what_does_not_match_is_refused() {
    let mut db = notes();
    run_all(&mut db, &["INSERT INTO notes (id, body) VALUES (1, 'a')"]);
    let before = db.clone();
    let a_definition = "Parameters are for SELECT, INSERT, UPDATE and DELETE";
    for (sql, params, expected) in [
        ("id = ?", params![], "has 1 parameter but 0 values"),
        ("id = ?", params![1, 2], "has 1 parameter but 2 values"),
        (
            "id = ? OR id = ?",
            params![1],
            "has 2 parameters but 1 value",
        ),
        ("id = 1", params![1], "has 0 parameters but 1 value"),
        ("id = ?2", params![1], "?2 has no value: 1 was given"),
        ("id = ?2", params![1, 2], "Value 1 is not for any parameter"),
        ("id = ?1", params![1, 2], "Value 2 is not for any parameter"),
        ("id = ?0", params![1], "?0"),
        (
            "id = ?99999999999999999999",
            params![1],
            "?99999999999999999999",
        ),
        (
            "id = ? OR id = ?1",
            params![1],
            "both ? and numbered parameters",
        ),
        (
            "id = ?1 OR id = ?",
            params![1],
            "both ? and numbered parameters",
        ),
        ("id = $1", params![1], "Unsupported parameter $1"),
        ("id = :id", params![], ":id"),
        ("score > ?", params![f64::NAN], "Value 1 is NaN"),
        (
            "id = ? AND score > ?",
            params![1, f64::INFINITY],
            "Value 2 is inf",
        ),
        ("id = ?", params!["abc"], "Type mismatch for column 'id'"),
        ("body = 'a' ?", params!["x"], "x"),
    ] {
        let sql = format!("SELECT id FROM notes WHERE {sql}");
        match db.execute_with(&sql, params) {
            Ok(output) => panic!("{sql} was accepted: {output}"),
            Err(err) => {
                let err = err.to_string();
                assert!(err.contains(expected), "{sql}: {err}");
            }
        }
        assert!(db == before, "{sql}");
    }
    for (sql, params, expected) in [
        // A value does not take the place of a name.
        ("SELECT id FROM ?", params!["notes"], "notes"),
        ("SELECT id FROM ?", params![None], "NULL"),
        ("SELECT id FROM ?", params![true], "TRUE"),
        ("SELECT id ? FROM notes", params!["x"], "x"),
        ("SELECT id ? FROM notes", params![true], "TRUE"),
        ("SELECT id AS ? FROM notes", params!["x"], "x"),
        ("SELECT id AS ? FROM notes", params![true], "TRUE"),
        ("INSERT INTO ? (id) VALUES (2)", params!["notes"], "notes"),
        ("INSERT INTO notes (?) VALUES (2)", params!["id"], "id"),
        ("UPDATE notes SET ? = 2", params!["id"], "id"),
        ("DELETE FROM ?", params!["notes"], "notes"),
        // Nor of a part of a statement.
        (
            "SELECT id FROM notes ORDER BY id ?",
            params!["DESC"],
            "DESC",
        ),
        (
            "SELECT id FROM notes LIMIT ?",
            params!["1"],
            "LIMIT needs a number",
        ),
        (
            "SELECT id FROM notes LIMIT ?",
            params![-1],
            "of rows, not -1",
        ),
        (
            "SELECT id FROM notes LIMIT ?",
            params![None],
            "of rows, not NULL",
        ),
        (
            "SELECT id FROM notes ORDER BY ?",
            params!["id"],
            "ORDER BY 'id' is the same for every row",
        ),
        // What a definition says is kept as it is written.
        (
            "CREATE TABLE t (a INT CHECK (a > ?))",
            params![1],
            a_definition,
        ),
        (
            "CREATE VIEW v AS SELECT id FROM notes WHERE id > ?",
            params![1],
            a_definition,
        ),
        (
            "ALTER TABLE notes ADD COLUMN c INT CHECK (c > ?)",
            params![1],
            a_definition,
        ),
    ] {
        match db.execute_with(sql, params) {
            Ok(output) => panic!("{sql} was accepted: {output}"),
            Err(err) => {
                let err = err.to_string();
                assert!(err.contains(expected), "{sql}: {err}");
            }
        }
        assert!(db == before, "{sql}");
    }
    // Without values a parameter is refused like any other.
    let err = db
        .execute("SELECT id FROM notes WHERE id = ?")
        .unwrap_err()
        .to_string();
    assert!(err.contains("has 1 parameter but 0 values"), "{err}");
}

#[test]
fn only_a_select_is_run_as_a_query() {
    let db = notes();
    let err = db
        .query_with("INSERT INTO notes (id) VALUES (?)", [1])
        .unwrap_err();
    assert!(err.to_string().contains("Only SELECT"), "{err}");
}

#[test]
fn many_values_can_be_given_at_once() {
    let mut db = notes();
    let marks = vec!["(?, ?)"; 5000].join(", ");
    let values: Vec<Param> = (0..5000_i64)
        .flat_map(|id| [Param::from(-id), Param::from(format!("n'{id}"))])
        .collect();
    let sql = format!("INSERT INTO notes (id, body) VALUES {marks}");
    let output = db.execute_with(&sql, values).unwrap();
    assert!(matches!(output, Output::Affected { rows: 5000, .. }));
    let sql = "SELECT id FROM notes WHERE body = ?";
    assert_eq!(ids(&db, sql, params!["n'4321"]), [-4321]);
}

#[test]
fn large_values_do_not_count_as_sql() {
    let mut db = notes();
    let long = "é'".repeat(10 * 1024 * 1024);
    let size = 20 * 1024 * 1024;
    db.execute_with(
        "INSERT INTO notes (id, body, raw) VALUES (1, ?, ?)",
        params![long.as_str(), vec![7_u8; size]],
    )
    .unwrap();
    let row = &db.tables["notes"].rows[0];
    assert!(matches!(row.get(1), Some(DataType::Text(body)) if *body == long));
    assert!(matches!(row.get(4), Some(DataType::Blob(raw)) if raw.len() == size));
}

#[test]
fn the_log_has_the_values() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(&mut db, &["CREATE TABLE t (a TEXT)"]);
    db.execute_with("INSERT INTO t VALUES (?)", params!["it's"])
        .unwrap();
    let log = std::fs::read_to_string(dir.path().join("ferrousdb.log")).unwrap();
    assert!(log.contains("INSERT INTO t VALUES ('it''s')"), "{log}");
}
