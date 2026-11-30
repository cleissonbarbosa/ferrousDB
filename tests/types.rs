//! Numbers with a fraction, blobs and the ids of rows.

mod common;

use common::{run_all, text, TempDir};
use ferrous_db::{DataType, FerrousDB, FerrousDBError, Real, RowEdits, RowUpdate};

fn db(statements: &[&str]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    run_all(&mut db, statements);
    db
}

fn real(number: f64) -> DataType {
    DataType::Real(Real::new(number).unwrap())
}

fn blob(bytes: &[u8]) -> DataType {
    DataType::Blob(bytes.into())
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

// ------------------------------------------------------------------- reals

fn prices() -> FerrousDB {
    db(&[
        "CREATE TABLE p (id INT PRIMARY KEY, price REAL, n INT, name TEXT)",
        "INSERT INTO p VALUES (1, 2.5, 2, 'a'), (2, 10, 10, 'b'), (3, -0.25, NULL, 'c')",
        "INSERT INTO p VALUES (4, 1e3, 3, 'd'), (5, NULL, 0, 'e'), (6, .5, 1, 'f')",
    ])
}

#[test]
fn reals_are_kept_and_shown_as_they_are() {
    let db = prices();
    assert_eq!(
        rows(&db, "SELECT price FROM p"),
        ["2.5", "10.0", "-0.25", "1000.0", "NULL", "0.5"]
    );
    assert_eq!(db.tables["p"].rows[1].get(1), Some(&real(10.0)));
    let shown = db.query("SELECT price, name FROM p WHERE id < 3").unwrap();
    assert_eq!(
        shown.to_string(),
        "price | name\n------+-----\n  2.5 | a\n 10.0 | b\n(2 rows)"
    );
    let text = db.query("SELECT name FROM p WHERE id = 1").unwrap();
    assert_eq!(text.to_string(), "name\n----\na\n(1 row)");
}

#[test]
fn every_way_a_real_is_shown_is_read_as_the_same_number() {
    let mut db = db(&["CREATE TABLE t (id INT, a REAL)"]);
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut numbers = vec![
        0.1,
        1e16,
        1e-7,
        f64::MAX,
        f64::MIN,
        f64::MIN_POSITIVE,
        5e-324,
    ];
    while numbers.len() < 400 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        numbers.extend(Some(f64::from_bits(seed)).filter(|number| number.is_finite()));
    }
    for (id, number) in numbers.iter().enumerate() {
        let written = real(*number).get_value();
        db.execute(&format!("INSERT INTO t VALUES ({id}, {written})"))
            .unwrap_or_else(|err| panic!("{written}: {err}"));
        assert_eq!(db.tables["t"].rows[id].get(1), Some(&real(*number)));
        // And in a condition, which is kept as text.
        let found = rows(&db, &format!("SELECT id FROM t WHERE a = {written}"));
        assert!(found.contains(&id.to_string()), "{written}");
    }
    let read = FerrousDB::from_bytes(&db.to_bytes().unwrap()).unwrap();
    assert!(read == db);
}

#[test]
fn reals_are_compared_with_numbers_of_both_types() {
    let mut db = prices();
    for (condition, ids) in [
        ("price > 2", "1 2 4"),
        ("price >= 2.5", "1 2 4"),
        ("price = 10", "2"),
        ("price = '10'", "2"),
        ("price = ' 1e1 '", "2"),
        ("price <> 10.0", "1 3 4 6"),
        ("price = n", "2"),
        ("price < n", "6"),
        ("n < price", "1 4"),
        ("n = 2.0", "1"),
        ("n > 2.5", "2 4"),
        ("n < 0.5", "5"),
        ("n = 2.5", ""),
        ("0.5 = price", "6"),
        ("NOT price > 0", "3"),
        ("price IS NULL", "5"),
    ] {
        let found = rows(&db, &format!("SELECT id FROM p WHERE {condition}"));
        assert_eq!(found.join(" "), ids, "{condition}");
    }
    refused(
        &mut db,
        &[
            ("SELECT * FROM p WHERE price = 'abc'", "Type mismatch"),
            ("SELECT * FROM p WHERE price = 'nan'", "Type mismatch"),
            ("SELECT * FROM p WHERE price = 'inf'", "Type mismatch"),
            ("SELECT * FROM p WHERE price = true", "Type mismatch"),
            ("SELECT * FROM p WHERE price = name", "Type mismatch"),
            ("SELECT * FROM p WHERE price", "Type mismatch"),
        ],
    );
}

/// Where a double is too coarse to tell two whole numbers apart.
#[test]
fn large_whole_numbers_are_not_rounded() {
    let mut db = db(&[
        "CREATE TABLE t (n INT, r REAL)",
        "INSERT INTO t VALUES (9007199254740993, 9007199254740992.0)",
        "INSERT INTO t VALUES (9223372036854775807, 9223372036854775808.0)",
    ]);
    assert_eq!(rows(&db, "SELECT COUNT(*) FROM t WHERE n = r"), ["0"]);
    assert_eq!(rows(&db, "SELECT COUNT(*) FROM t WHERE n > r"), ["1"]);
    assert_eq!(
        rows(&db, "SELECT COUNT(*) FROM t WHERE n = 9007199254740992.0"),
        ["0"]
    );
    refused(
        &mut db,
        &[
            ("INSERT INTO t (r) VALUES (9007199254740993)", "'r'"),
            ("UPDATE t SET r = 9223372036854775807", "'r'"),
        ],
    );
    run_all(&mut db, &["UPDATE t SET r = 9007199254740994"]);
}

#[test]
fn a_column_takes_only_numbers_it_can_hold() {
    let mut db = prices();
    let insert = |values: &str| format!("INSERT INTO p (id, price) VALUES (9, {values})");
    for (value, words) in [
        ("'2.5'", "Type mismatch"),
        ("true", "Type mismatch"),
        ("x'00'", "Type mismatch"),
        ("1e999", "Unsupported value"),
        ("-1e999", "Unsupported value"),
        ("1234567890123456789012", "Unsupported value"),
        ("1.5 + 'x'", "'x' is TEXT"),
        ("1e308 * 10", "does not fit a REAL"),
    ] {
        refused(&mut db, &[(&insert(value), words)]);
    }
    refused(
        &mut db,
        &[
            ("INSERT INTO p (id) VALUES (9.0)", "Type mismatch"),
            ("INSERT INTO p (id, name) VALUES (9, 2.5)", "Type mismatch"),
            ("UPDATE p SET n = 2.0", "Type mismatch"),
            (
                "CREATE TABLE x (a DECIMAL(10,2))",
                "Unsupported column type",
            ),
            ("CREATE TABLE x (a NUMERIC)", "Unsupported column type"),
        ],
    );
    let edits = RowEdits {
        updates: vec![RowUpdate {
            row: 1,
            values: [("price".to_string(), Some(DataType::Integer(7)))].into(),
        }],
        inserts: vec![[
            ("id".to_string(), Some(DataType::Integer(7))),
            ("price".to_string(), Some(DataType::Integer(8))),
        ]
        .into()],
        ..Default::default()
    };
    db.edit_rows(&[("p", &edits)]).unwrap();
    assert_eq!(
        rows(&db, "SELECT price FROM p WHERE id = 1 OR id = 7"),
        ["7.0", "8.0"]
    );
    let values = [
        ("id".to_string(), DataType::Integer(8)),
        ("price".to_string(), DataType::Integer(9)),
    ];
    db.insert_into("p", values.into()).unwrap();
    assert_eq!(rows(&db, "SELECT price FROM p WHERE id = 8"), ["9.0"]);
}

#[test]
fn reals_are_added_up_and_averaged() {
    let mut db = prices();
    assert_eq!(
        rows(
            &db,
            "SELECT SUM(price), AVG(price), MIN(price), MAX(price), COUNT(price) FROM p"
        ),
        ["1012.75|202.55|-0.25|1000.0|5"]
    );
    assert_eq!(rows(&db, "SELECT SUM(n), AVG(n) FROM p"), ["16|3.2"]);
    assert_eq!(
        rows(
            &db,
            "SELECT SUM(price), AVG(price), AVG(n) FROM p WHERE id > 99"
        ),
        ["NULL|NULL|NULL"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT n, AVG(price) AS m FROM p GROUP BY n HAVING AVG(price) > 2 ORDER BY m DESC"
        ),
        ["3|1000.0", "10|10.0", "2|2.5"]
    );
    run_all(
        &mut db,
        &["INSERT INTO p VALUES (7, 2.5, 2, 'g'), (8, 10.0, 2, 'h')"],
    );
    assert_eq!(
        rows(&db, "SELECT COUNT(DISTINCT price), AVG(DISTINCT n) FROM p"),
        ["5|3.2"]
    );
    refused(
        &mut db,
        &[
            ("SELECT SUM(name) FROM p", "Type mismatch"),
            ("SELECT AVG(name) FROM p", "Type mismatch"),
            ("SELECT AVG(*) FROM p", "AVG(*)"),
        ],
    );
}

#[test]
fn a_sum_does_not_lose_what_is_small() {
    let mut db = db(&[
        "CREATE TABLE t (a REAL, b REAL)",
        "INSERT INTO t VALUES (1e100, 1), (1, 1), (-1e100, 1)",
    ]);
    assert_eq!(rows(&db, "SELECT SUM(a) FROM t"), ["1.0"]);
    // In whatever order.
    run_all(
        &mut db,
        &[
            "CREATE TABLE u (a REAL)",
            "INSERT INTO u VALUES (1), (1e100), (-1e100)",
        ],
    );
    assert_eq!(rows(&db, "SELECT SUM(a) FROM u"), ["1.0"]);
    for _ in 0..10 {
        run_all(&mut db, &["INSERT INTO t (b) VALUES (0.1)"]);
    }
    assert_eq!(rows(&db, "SELECT SUM(b) FROM t WHERE b < 1"), ["1.0"]);
    run_all(&mut db, &["INSERT INTO t (a) VALUES (1.7e308), (1.7e308)"]);
    refused(
        &mut db,
        &[
            ("SELECT SUM(a) FROM t", "SUM(a) does not fit a REAL"),
            ("SELECT AVG(a) FROM t", "AVG(a) does not fit a REAL"),
        ],
    );
}

#[test]
fn reals_are_sorted_indexed_and_unique() {
    let mut db = db(&[
        "CREATE TABLE t (a REAL UNIQUE)",
        "CREATE INDEX by_a ON t (a)",
        "INSERT INTO t VALUES (0.0), (-1.5), (3), (1e-9), (-1e9)",
    ]);
    assert_eq!(
        rows(&db, "SELECT a FROM t ORDER BY a"),
        ["-1000000000.0", "-1.5", "0.0", "1e-9", "3.0"]
    );
    // There is one zero.
    refused(
        &mut db,
        &[
            ("INSERT INTO t VALUES (-0.0)", "UNIQUE"),
            ("INSERT INTO t VALUES (3.0)", "UNIQUE"),
        ],
    );
    assert_eq!(db.indexes["by_a"].find(&real(3.0)), Some(&vec![2]));
    run_all(
        &mut db,
        &[
            "CREATE TABLE child (a FLOAT REFERENCES t (a))",
            "INSERT INTO child VALUES (3)",
        ],
    );
    refused(
        &mut db,
        &[
            ("INSERT INTO child VALUES (4)", "FOREIGN KEY"),
            ("DELETE FROM t WHERE a = 3", "FOREIGN KEY"),
            (
                "CREATE TABLE other (a INT REFERENCES t (a))",
                "Type mismatch",
            ),
        ],
    );
}

#[test]
fn a_check_on_reals_is_kept_and_tested() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (a DOUBLE PRECISION CHECK (a > 0.5 AND a < 1e2), b INT CHECK (b < 2.5))",
            "INSERT INTO t VALUES (0.75, 2), (NULL, NULL)",
        ],
    );
    drop(db);
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    refused(
        &mut db,
        &[
            ("INSERT INTO t VALUES (0.5, 1)", "CHECK"),
            ("INSERT INTO t VALUES (100, 1)", "CHECK"),
            ("INSERT INTO t VALUES (1, 3)", "CHECK"),
        ],
    );
}

#[test]
fn columns_are_changed_to_reals_and_back() {
    let mut db = db(&[
        "CREATE TABLE t (i INT, s TEXT, r REAL)",
        "INSERT INTO t VALUES (3, ' 2.50 ', 4.0), (NULL, '1e2', -7)",
    ]);
    run_all(
        &mut db,
        &["ALTER TABLE t MODIFY i REAL, MODIFY s REAL, MODIFY r INT"],
    );
    assert_eq!(
        rows(&db, "SELECT i, s, r FROM t"),
        ["3.0|2.5|4", "NULL|100.0|-7"]
    );
    run_all(&mut db, &["ALTER TABLE t MODIFY i INT, MODIFY s TEXT"]);
    assert_eq!(rows(&db, "SELECT i, s FROM t"), ["3|2.5", "NULL|100.0"]);
}

#[test]
fn a_change_of_type_that_would_lose_something_is_refused() {
    let mut db = db(&[
        "CREATE TABLE t (r REAL, s TEXT, n INT, z BLOB, b BOOLEAN)",
        "INSERT INTO t VALUES (2.5, 'nan', 9007199254740993, x'01', true)",
    ]);
    refused(
        &mut db,
        &[
            ("ALTER TABLE t MODIFY r INT", "'r'"),
            ("ALTER TABLE t MODIFY r BOOLEAN", "'r'"),
            ("ALTER TABLE t MODIFY r BLOB", "'r'"),
            ("ALTER TABLE t MODIFY s REAL", "'s'"),
            ("ALTER TABLE t MODIFY s BLOB", "'s'"),
            ("ALTER TABLE t MODIFY n REAL", "'n'"),
            ("ALTER TABLE t MODIFY z TEXT", "'z'"),
            ("ALTER TABLE t MODIFY z INT", "'z'"),
            ("ALTER TABLE t MODIFY b REAL", "'b'"),
        ],
    );
}

/// What is written after the length of a type says what the column holds, so
/// it is not dropped with the length: an array of texts is not a text, and an
/// unsigned number is never negative.
#[test]
fn a_type_with_something_after_its_length_is_refused() {
    let mut db = db(&[
        "CREATE TABLE t (a TEXT, n INTEGER)",
        "INSERT INTO t VALUES ('5', -5)",
    ]);
    for declared in [
        "VARCHAR(100)[]",
        "CHAR(3)[][]",
        "VARCHAR(3)[5]",
        "INT(11) UNSIGNED",
        "BIGINT(20) UNSIGNED",
    ] {
        let words = format!("Unsupported column type '{declared}'");
        for sql in [
            format!("CREATE TABLE x (a {declared})"),
            format!("ALTER TABLE t ADD COLUMN b {declared}"),
            format!("ALTER TABLE t MODIFY COLUMN a {declared}"),
            format!("SELECT a FROM t WHERE CAST(a AS {declared}) = a"),
            format!("DELETE FROM t WHERE CAST(n AS {declared}) = n"),
        ] {
            refused(&mut db, &[(&sql, &words)]);
        }
    }
    // The length alone is still read and dropped.
    run_all(
        &mut db,
        &[
            "CREATE TABLE y (a VARCHAR(100), b CHAR (3), n INT(11), r FLOAT(10), z BLOB(8))",
            "INSERT INTO y VALUES ('longer than three', 'four', -5, 2.5, x'00')",
        ],
    );
    let types: Vec<&str> = (db.tables["y"].schema.iter())
        .map(|column| column.data_type.as_str())
        .collect();
    assert_eq!(types, ["TEXT", "TEXT", "INTEGER", "REAL", "BLOB"]);
    assert_eq!(
        rows(&db, "SELECT a FROM t WHERE CAST(a AS VARCHAR(10)) = a"),
        ["5"]
    );
}

// ------------------------------------------------------------------- blobs

#[test]
fn blobs_are_kept_compared_and_shown() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE f (id INT, data BLOB UNIQUE)",
            "CREATE INDEX by_data ON f (data)",
            "INSERT INTO f VALUES (1, x'00FF'), (2, X'ab'), (3, x''), (4, NULL), (5, x'00')",
            "UPDATE f SET data = x'0102' WHERE data = x'AB'",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT id, data FROM f ORDER BY data"),
        ["4|NULL", "3|x''", "5|x'00'", "1|x'00FF'", "2|x'0102'"]
    );
    assert_eq!(
        rows(&db, "SELECT id FROM f WHERE data >= x'00FF'"),
        ["1", "2"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT MIN(data), MAX(data), COUNT(DISTINCT data) FROM f"
        ),
        ["x''|x'0102'|4"]
    );
    refused(
        &mut db,
        &[
            ("INSERT INTO f VALUES (6, x'00ff')", "UNIQUE"),
            ("INSERT INTO f VALUES (6, '00')", "Type mismatch"),
            ("INSERT INTO f VALUES (6, 1)", "Type mismatch"),
            ("INSERT INTO f VALUES (x'01', NULL)", "Type mismatch"),
            ("INSERT INTO f VALUES (6, x'0')", "Unsupported value"),
            ("INSERT INTO f VALUES (6, x'0g')", "Unsupported value"),
            ("SELECT * FROM f WHERE data = '00'", "Type mismatch"),
            ("SELECT * FROM f WHERE data = 0", "Type mismatch"),
            ("SELECT SUM(data) FROM f", "Type mismatch"),
            ("SELECT AVG(data) FROM f", "Type mismatch"),
        ],
    );
    let (tables, indexes) = (db.tables.clone(), db.indexes.clone());
    drop(db);
    let db = FerrousDB::open(dir.db_file()).unwrap();
    assert!(db.tables == tables && db.indexes == indexes);
    assert_eq!(db.indexes["by_data"].find(&blob(&[0, 255])), Some(&vec![0]));
    // The log has the statements that stored them.
    let log = std::fs::read_to_string(dir.path().join("ferrousdb.log")).unwrap();
    assert!(log.contains("x'00FF'"), "{log}");
    assert!(log.contains("\"Blob\":\"0102\""), "{log}");
}

#[test]
fn any_bytes_are_kept() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(&mut db, &["CREATE TABLE f (data BLOB NOT NULL)"]);
    let all: Vec<u8> = (0..=255).cycle().take(100_000).collect();
    let values = [("data".to_string(), blob(&all))];
    db.insert_into("f", values.into()).unwrap();
    let large = blob(&all).get_value();
    run_all(&mut db, &[&format!("INSERT INTO f VALUES ({large})")]);
    drop(db);
    let db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(db.tables["f"].rows.len(), 2);
    for row in &db.tables["f"].rows {
        assert_eq!(row.get(0), Some(&blob(&all)));
    }
}

// --------------------------------------------------------------------- ids

#[test]
fn an_id_is_of_one_row_and_is_not_used_again() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (a TEXT)",
            "INSERT INTO t VALUES ('a'), ('b'), ('c')",
            "DELETE FROM t WHERE a <> 'b'",
            "UPDATE t SET a = 'B'",
            "INSERT INTO t VALUES ('d')",
        ],
    );
    assert_eq!(rows(&db, "SELECT rowid, a FROM t"), ["2|B", "4|d"]);
    run_all(&mut db, &["DELETE FROM t"]);
    drop(db);
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "INSERT INTO t VALUES ('e')",
            // What is undone was never there.
            "BEGIN",
            "INSERT INTO t VALUES ('x'), ('y')",
            "ROLLBACK",
        ],
    );
    assert!(db.execute("INSERT INTO t VALUES ('x'), (1)").is_err());
    run_all(
        &mut db,
        &[
            "INSERT INTO t VALUES ('f')",
            "BEGIN",
            "INSERT INTO t VALUES ('g')",
            "DELETE FROM t WHERE a = 'g'",
            "COMMIT",
        ],
    );
    drop(db);
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(&mut db, &["INSERT INTO t VALUES ('h')"]);
    assert_eq!(rows(&db, "SELECT rowid, a FROM t"), ["5|e", "6|f", "8|h"]);
    // Nor do they change with the table.
    run_all(
        &mut db,
        &["ALTER TABLE t ADD COLUMN n INT FIRST, RENAME TO u"],
    );
    assert_eq!(rows(&db, "SELECT rowid FROM u"), ["5", "6", "8"]);
    assert_eq!(db.tables["u"].row_with_id(6), Some(1));
    assert_eq!(db.tables["u"].row_with_id(7), None);
}

#[test]
fn rows_are_found_by_their_ids() {
    let mut db = db(&[
        "CREATE TABLE t (a TEXT)",
        "INSERT INTO t VALUES ('a'), ('a'), ('a'), ('a')",
        "UPDATE t SET a = 'x' WHERE rowid = 3",
        "DELETE FROM t WHERE rowid = 1 OR rowid > 3",
    ]);
    assert_eq!(rows(&db, "SELECT * FROM t"), ["a", "x"]);
    assert_eq!(
        rows(&db, "SELECT t.rowid AS n FROM t ORDER BY rowid DESC"),
        ["3", "2"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT MAX(rowid), COUNT(DISTINCT rowid), SUM(rowid) FROM t"
        ),
        ["3|2|5"]
    );
    assert_eq!(
        rows(&db, "SELECT rowid FROM t GROUP BY rowid HAVING rowid > 2"),
        ["3"]
    );
    assert_eq!(db.query("SELECT rowid FROM t").unwrap().columns, ["rowid"]);
    refused(
        &mut db,
        &[
            ("INSERT INTO t (rowid) VALUES (9)", "'rowid' not found"),
            ("UPDATE t SET rowid = 9", "'rowid' not found"),
            ("CREATE INDEX ON t (rowid)", "'rowid' not found"),
            ("ALTER TABLE t MODIFY rowid TEXT", "'rowid' not found"),
            (
                "CREATE TABLE u (a INT CHECK (a < rowid))",
                "'rowid' not found",
            ),
            (
                "CREATE TABLE u (a INT REFERENCES t (rowid))",
                "'t.rowid' not found",
            ),
            ("SELECT * FROM t WHERE rowid = 'x'", "Type mismatch"),
            ("SELECT * FROM t WHERE rowid = a", "Type mismatch"),
        ],
    );
}

#[test]
fn a_column_of_the_name_comes_before_the_id() {
    let db = db(&[
        "CREATE TABLE t (rowid TEXT)",
        "INSERT INTO t VALUES ('x'), ('y')",
        "DELETE FROM t WHERE rowid = 'x'",
        "UPDATE t SET rowid = 'z'",
    ]);
    assert_eq!(rows(&db, "SELECT rowid FROM t"), ["z"]);
    assert_eq!(db.tables["t"].rows[0].id, 2);
}

#[test]
fn rows_of_a_table_without_ids_left_are_refused() {
    let mut db = db(&["CREATE TABLE t (a INT)"]);
    db.tables.get_mut("t").unwrap().next_id = i64::MAX - 1;
    run_all(&mut db, &["INSERT INTO t VALUES (1)"]);
    refused(&mut db, &[("INSERT INTO t VALUES (2)", "no more ids")]);
    assert_eq!(
        rows(&db, "SELECT rowid FROM t"),
        [(i64::MAX - 1).to_string()]
    );
    let read = FerrousDB::from_bytes(&db.to_bytes().unwrap()).unwrap();
    assert!(read == db);
}

#[test]
fn the_library_gives_the_values_by_position_and_by_name() {
    let mut db = db(&["CREATE TABLE t (a TEXT, b REAL)"]);
    let table = db.tables.get_mut("t").unwrap();
    assert!(matches!(
        table.listed([("c".to_string(), text("x"))]),
        Err(FerrousDBError::ColumnNotFound(name)) if name == "c"
    ));
    let values = table.listed([("b".to_string(), real(1.0))]).unwrap();
    assert_eq!(table.add_row(values).unwrap(), 1);
    assert_eq!(table.add_row(vec![Some(text("x"))]).unwrap(), 2);
    let (first, second) = (&table.rows[0], &table.rows[1]);
    assert_eq!((first.get(0), first.get(1)), (None, Some(&real(1.0))));
    assert_eq!(table.value(second, "a"), Some(&text("x")));
    assert_eq!(table.value(second, "c"), None);
    assert_eq!(second.get(9), None);
    assert_eq!(table.named(first), [("b".to_string(), real(1.0))].into());
}
