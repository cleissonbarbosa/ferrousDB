//! Values that are computed: operators, functions and what they do in
//! statements and constraints.

mod common;

use common::{run_all, TempDir};
use ferrous_db::{params, FerrousDB, FerrousDBError, Output};

fn db(statements: &[&str]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    run_all(&mut db, statements);
    db
}

/// The rows of a query as text, the values of each with a bar between them.
fn rows(db: &FerrousDB, sql: &str) -> Vec<String> {
    let result = db.query(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    let text = |value: &Option<ferrous_db::DataType>| match value {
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

fn items() -> FerrousDB {
    db(&[
        "CREATE TABLE items (id INT PRIMARY KEY, name TEXT, price REAL, stock INT, sold BOOLEAN)",
        "INSERT INTO items VALUES (1, 'Blue pen', 1.5, 10, true), (2, 'red pen', 2, 0, false)",
        "INSERT INTO items VALUES (3, 'Book 100%', 30, NULL, true), (4, NULL, NULL, 5, NULL)",
    ])
}

// -------------------------------------------------------------- conditions

#[test]
fn where_takes_what_is_computed() {
    let db = items();
    for (condition, ids) in [
        ("price * stock > 10", &["1"][..]),
        ("id % 2 = 0", &["2", "4"]),
        ("items.id + 1 = 2", &["1"]),
        ("name LIKE '%pen'", &["1", "2"]),
        ("name LIKE 'b%'", &[]),
        ("name ILIKE 'b%'", &["1", "3"]),
        ("name LIKE '%!%' ESCAPE '!'", &["3"]),
        ("name NOT LIKE '%pen'", &["3"]),
        ("id IN (1, 3, 99)", &["1", "3"]),
        ("stock NOT IN (0, NULL)", &[]),
        ("COALESCE(stock, 0) IN (0)", &["2", "3"]),
        ("price BETWEEN 1.5 AND 2", &["1", "2"]),
        ("UPPER(SUBSTR(name, 1, 1)) = 'B'", &["1", "3"]),
        ("LENGTH(name) = 8", &["1"]),
        ("name || '!' = 'red pen!'", &["2"]),
        ("CAST(id AS TEXT) || '0' = '40'", &["4"]),
        ("(stock > 5) = sold", &["1", "2"]),
        ("NULLIF(stock, 0) IS NULL", &["2", "3"]),
        ("rowid * 10 = 30", &["3"]),
    ] {
        let sql = format!("SELECT id FROM items WHERE {condition}");
        assert_eq!(rows(&db, &sql), ids, "{condition}");
    }
}

#[test]
fn update_and_delete_take_them_too() {
    let mut db = items();
    run_all(
        &mut db,
        &[
            "UPDATE items SET stock = 99 WHERE name LIKE '%pen' AND stock + 1 = 1",
            "DELETE FROM items WHERE price / 2 > 10 OR id IN (4)",
        ],
    );
    assert_eq!(rows(&db, "SELECT id, stock FROM items"), ["1|10", "2|99"]);
}

#[test]
fn parameters_are_values_in_them() {
    let db = items();
    let ids = |sql: &str, params| {
        let result = db.query_with(sql, params).unwrap();
        result.rows.len()
    };
    let like = "SELECT id FROM items WHERE name LIKE ?";
    assert_eq!(ids(like, params!["%100%"]), 1);
    assert_eq!(ids(like, params![None]), 0);
    let in_list = "SELECT id FROM items WHERE id IN (?, ?, ?)";
    assert_eq!(ids(in_list, params![1, 2, None]), 2);
    let between = "SELECT id FROM items WHERE price BETWEEN ? AND ?";
    assert_eq!(ids(between, params![-1, 2.5]), 2);
    let sum = "SELECT id FROM items WHERE id - ? = ? AND ?";
    assert_eq!(ids(sum, params![-1, 2, true]), 1);
    assert_eq!(ids(sum, params![-1, 2, false]), 0);
    assert_eq!(ids(sum, params![-1, 2, None]), 0);
}

#[test]
fn what_has_no_value_fails_the_statement() {
    let mut db = items();
    refused(
        &mut db,
        &[
            (
                "SELECT id FROM items WHERE 10 / stock > 1",
                "10 / 0 divides by zero",
            ),
            (
                "UPDATE items SET price = 0 WHERE 10 / stock > 1",
                "divides by zero",
            ),
            ("DELETE FROM items WHERE 10 % stock = 0", "divides by zero"),
            (
                "DELETE FROM items WHERE id + 9223372036854775807 > 0",
                "does not fit an INTEGER",
            ),
            (
                "SELECT name FROM items GROUP BY name HAVING 1 / (COUNT(*) - 1) > 0",
                "divides by zero",
            ),
        ],
    );
    // Reading stops at the limit, so the second row is never looked at.
    let sql = "SELECT id FROM items WHERE 10 / stock = 1 LIMIT 1";
    assert_eq!(rows(&db, sql), ["1"]);
    let err = db.get_page_where("items", Some("10 / stock = 1"), 1, 1, None, None);
    assert!(err.is_ok());
    let err = db.get_page_where("items", Some("10 / stock = 1"), 1, 9, None, None);
    assert!(matches!(err, Err(FerrousDBError::Evaluation(_))));
    // One that comes after what already decides the condition is not needed.
    let sql = "SELECT id FROM items WHERE stock <> 0 AND 10 / stock > 1";
    assert_eq!(rows(&db, sql), ["4"]);
}

#[test]
fn a_short_expression_does_not_ask_for_all_the_memory() {
    let mut db = items();
    let many = "a".repeat(2000);
    let mut text = "'a'".to_string();
    for _ in 0..30 {
        text = format!("REPLACE({text}, 'a', '{many}')");
    }
    for sql in [
        format!("SELECT {text}"),
        format!("SELECT LENGTH({text})"),
        format!("INSERT INTO items (id, name) VALUES (9, {text})"),
        format!("UPDATE items SET name = {text}"),
        format!("SELECT id FROM items WHERE name = {text}"),
    ] {
        refused(&mut db, &[(&sql, "REPLACE would make a text of more than")]);
    }
    let sql = "SELECT LENGTH(REPLACE(REPLACE(REPLACE('aaaaaaaaaa', 'a', 'bbbbbbbbbb'), 'b', \
               'cccccccccc'), 'c', 'dddddddddd'))";
    assert_eq!(rows(&db, sql), ["10000"]);
}

// ------------------------------------------------------------------ checks

#[test]
fn a_check_takes_them_and_keeps_them_in_the_file() {
    let dir = TempDir::new();
    let create = "CREATE TABLE people (\
         email TEXT CHECK (email LIKE '%_@_%' AND LOWER(email) = email), \
         age INT CHECK (age BETWEEN 0 AND 150), \
         kind TEXT CHECK (kind IN ('a', 'b''c', \"email\")), \
         low INT, high INT, \
         CHECK (high - low >= 0 AND (high + low) % 2 = 0), \
         CHECK (COALESCE(LENGTH(TRIM(kind)), 1) > 0))";
    let good = [
        "INSERT INTO people VALUES ('a@b.c', 30, 'b''c', 2, 4)",
        "INSERT INTO people VALUES (NULL, NULL, NULL, NULL, 1)",
    ];
    let bad = [
        ("INSERT INTO people (email) VALUES ('A@b.c')", "LIKE"),
        ("INSERT INTO people (email) VALUES ('@')", "LIKE"),
        ("INSERT INTO people (age) VALUES (151)", "BETWEEN 0 AND 150"),
        (
            "INSERT INTO people (email, kind) VALUES ('x@y', 'z')",
            "IN ('a', 'b''c', email)",
        ),
        (
            "INSERT INTO people (low, high) VALUES (4, 2)",
            "high - low >= 0",
        ),
        ("INSERT INTO people (low, high) VALUES (1, 2)", "% 2 = 0"),
        (
            "INSERT INTO people (email, kind) VALUES ('  @ ', '  ')",
            "IN (",
        ),
        (
            "INSERT INTO people (low, high) VALUES (1, 9223372036854775807)",
            "cannot be evaluated: Evaluation error: 9223372036854775807 + 1",
        ),
    ];
    let mut saved = FerrousDB::open(dir.db_file()).unwrap();
    run_all(&mut saved, &[create]);
    run_all(&mut saved, &good);
    refused(&mut saved, &bad);
    let schema = saved.tables["people"].to_owned();
    drop(saved);

    let mut read = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(read.tables["people"], schema);
    refused(&mut read, &bad);
    run_all(&mut read, &[good[1]]);
    assert!(read.check_integrity().problems.is_empty());
}

#[test]
fn renaming_a_column_follows_it_into_a_check() {
    let mut db = db(&[
        "CREATE TABLE t (a TEXT, b INT, CHECK (LENGTH(a) + b IN (1, b) AND a LIKE '%a%'))",
        "ALTER TABLE t RENAME COLUMN a TO \"new a\"",
    ]);
    let columns: Vec<String> = db.tables["t"].schema.iter().map(|c| c.to_sql()).collect();
    let check = "CHECK (LENGTH(\"new a\") + b IN (1, b) AND \"new a\" LIKE '%a%')";
    assert!(columns[0].contains(check), "{columns:?}");
    refused(
        &mut db,
        &[
            ("ALTER TABLE t DROP COLUMN \"new a\"", "new a"),
            ("ALTER TABLE t DROP COLUMN b", "b"),
        ],
    );
}

#[test]
fn a_view_keeps_them() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (a INT, b TEXT)",
            "INSERT INTO t VALUES (1, 'x'), (2, 'Y'), (3, 'xy')",
            "CREATE VIEW v AS SELECT a FROM t WHERE b ILIKE '%y%' AND a * 2 BETWEEN 4 AND 6",
            "CREATE VIEW g AS SELECT b, COUNT(*) AS n FROM t GROUP BY b HAVING LENGTH(b) % 2 = 1",
        ],
    );
    drop(db);
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(rows(&db, "SELECT a FROM v"), ["2", "3"]);
    assert_eq!(rows(&db, "SELECT b FROM g WHERE n + 1 = 2"), ["x", "Y"]);
    let output = db.execute("SELECT a FROM v WHERE a IN (3)").unwrap();
    assert!(matches!(output, Output::Rows(result) if result.rows.len() == 1));
}

// ------------------------------------------------------------------ select

#[test]
fn the_items_of_a_select_are_computed() {
    let db = items();
    for (select, expected) in [
        ("price * stock", &["15.0", "0.0", "NULL", "NULL"][..]),
        (
            "id + 1, 'x' || name",
            &["2|xBlue pen", "3|xred pen", "4|xBook 100%", "5|NULL"],
        ),
        (
            "1, true, NULL, x'0a', 2.50, 'it''s'",
            &["1|true|NULL|x'0A'|2.5|it's"; 4],
        ),
        (
            "id > 2, name LIKE '%pen', sold",
            &[
                "false|true|true",
                "false|true|false",
                "true|false|true",
                "true|NULL|NULL",
            ],
        ),
        (
            "CASE WHEN stock IS NULL THEN 'none' WHEN stock > 5 THEN 'many' END",
            &["many", "NULL", "none", "NULL"],
        ),
        (
            "CASE id % 2 WHEN 0 THEN 'even' ELSE 'odd' END",
            &["odd", "even", "odd", "even"],
        ),
        (
            "CASE stock WHEN NULL THEN 1 WHEN '10' THEN 2 ELSE 3 END",
            &["2", "3", "3", "3"],
        ),
        (
            "CASE WHEN sold THEN 1 ELSE 0.5 END",
            &["1.0", "0.5", "1.0", "0.5"],
        ),
        ("items.id * 10 + rowid", &["11", "22", "33", "44"]),
        ("COALESCE(stock, -1) AS s", &["10", "0", "-1", "5"]),
    ] {
        assert_eq!(
            rows(&db, &format!("SELECT {select} FROM items")),
            expected,
            "{select}"
        );
    }
    let sql = "SELECT id+1 AS n, id+(1), lower(name), \"id\" = 1, (id), COUNT(*) + 1 \
               FROM items i GROUP BY id, name LIMIT 0";
    let result = db.query(sql).unwrap();
    assert_eq!(
        result.columns,
        ["n", "id + 1", "LOWER(name)", "id = 1", "id", "COUNT(*) + 1"]
    );
}

#[test]
fn a_select_without_from_has_one_row() {
    let mut db = items();
    for (sql, expected) in [
        ("SELECT 1 + 1", &["2"][..]),
        ("SELECT 'a' AS x, NULL, 1 = 1", &["a|NULL|true"]),
        ("SELECT UPPER('a') WHERE 1 = 1", &["A"]),
        ("SELECT 1 WHERE false", &[]),
        ("SELECT 1 WHERE NULL", &[]),
        ("SELECT 1 LIMIT 0", &[]),
        ("SELECT DISTINCT 1 AS one ORDER BY one", &["1"]),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    let found = db
        .query_with("SELECT ? || ?, ?", params!["a", "b", 2.5])
        .unwrap();
    assert_eq!(found.to_string().lines().nth(2), Some("ab         | 2.5"));
    run_all(
        &mut db,
        &["CREATE VIEW one AS SELECT 1 AS n, 'x' || 'y' AS s"],
    );
    assert_eq!(rows(&db, "SELECT s, n + 1 FROM one"), ["xy|2"]);
    assert!(db.sources_of_view("one").is_empty());
    refused(
        &mut db,
        &[
            ("SELECT 1 / 0", "divides by zero"),
            ("SELECT id", "No FROM clause"),
            (
                "CREATE VIEW v AS SELECT NULL AS n",
                "has no type: give it one with CAST",
            ),
            ("CREATE VIEW v AS SELECT id", "No FROM clause"),
        ],
    );
    run_all(
        &mut db,
        &["CREATE VIEW v AS SELECT CAST(NULL AS REAL) AS n"],
    );
    assert_eq!(db.view_columns("v").unwrap()[0].data_type, "REAL");
}

#[test]
fn rows_are_sorted_and_grouped_by_what_is_computed() {
    let db = items();
    for (rest, expected) in [
        ("id FROM items ORDER BY -id", &["4", "3", "2", "1"][..]),
        (
            "id FROM items ORDER BY LOWER(name), id",
            &["4", "1", "3", "2"],
        ),
        (
            "id FROM items ORDER BY id % 2 DESC, price * -1",
            &["3", "1", "4", "2"],
        ),
        (
            "id * -1 AS n FROM items ORDER BY n",
            &["-4", "-3", "-2", "-1"],
        ),
        ("id AS n FROM items ORDER BY n * -1 LIMIT 1", &["4"]),
        (
            "DISTINCT id % 2 AS odd FROM items ORDER BY id % 2",
            &["0", "1"],
        ),
        (
            "id % 2, COUNT(*) FROM items GROUP BY id % 2",
            &["1|2", "0|2"],
        ),
        (
            "id % 2 AS odd, MAX(id) FROM items GROUP BY odd ORDER BY odd",
            &["0|4", "1|3"],
        ),
        (
            "(id % 2) * 10 + 1 FROM items GROUP BY id % 2 ORDER BY 1",
            &["1", "11"],
        ),
        (
            "stock IS NULL, SUM(id) FROM items GROUP BY 1",
            &["false|7", "true|3"],
        ),
        (
            "SUM(price * id) / COUNT(price) FROM items",
            &["31.833333333333332"],
        ),
        (
            "COUNT(*) * 2, COUNT(1), SUM(1), COUNT(NULL) FROM items",
            &["8|4|4|0"],
        ),
        (
            "COUNT(DISTINCT id % 2), MIN(-id), AVG(id + 0.5) FROM items",
            &["2|-4|3.0"],
        ),
        ("COALESCE(SUM(stock), 0) FROM items WHERE id = 3", &["0"]),
        (
            "CASE WHEN COUNT(*) > 3 THEN 'many' ELSE 'few' END FROM items",
            &["many"],
        ),
        (
            "sold FROM items GROUP BY sold HAVING COUNT(*) + 1 > 2",
            &["true"],
        ),
        ("MAX(id) - MIN(id) AS d FROM items HAVING d = 3", &["3"]),
        (
            "sold FROM items GROUP BY sold ORDER BY COUNT(*) * -1, MAX(id)",
            &["true", "false", "NULL"],
        ),
        (
            "id FROM items WHERE id > 1 ORDER BY CASE id WHEN 3 THEN 0 ELSE id END",
            &["3", "2", "4"],
        ),
    ] {
        assert_eq!(rows(&db, &format!("SELECT {rest}")), expected, "{rest}");
    }
    for (rest, words) in [
        (
            "id + 1 FROM items GROUP BY id + 2",
            "Column 'id' has to be in GROUP BY",
        ),
        (
            "COUNT(*) + price FROM items",
            "Column 'price' has to be in GROUP BY",
        ),
        (
            "SUM(price) AS p FROM items GROUP BY p",
            "SUM(price) cannot be used in GROUP BY",
        ),
        ("SUM(COUNT(*)) FROM items", "COUNT(*) cannot be used here"),
        ("SUM(name || 'x') FROM items", "SUM takes INTEGER or REAL"),
        ("SUM(name) FROM items", "Type mismatch for column 'name'"),
        (
            "DISTINCT id FROM items ORDER BY id + 1",
            "id + 1 has to be selected",
        ),
        (
            "id FROM items ORDER BY 'id'",
            "ORDER BY 'id' is the same for every row",
        ),
        (
            "id + name FROM items",
            "+ takes INTEGER or REAL, and name is TEXT",
        ),
        (
            "CASE WHEN id THEN 1 END FROM items",
            "WHEN takes BOOLEAN, and id is INTEGER",
        ),
        (
            "CASE name WHEN 1.5 THEN 1 WHEN id THEN 2 END FROM items",
            "Type mismatch",
        ),
        (
            "CASE WHEN sold THEN 1 ELSE 'x' END FROM items",
            "1 is INTEGER and 'x' is TEXT",
        ),
        ("10 / stock FROM items", "10 / 0 divides by zero"),
        (
            "id FROM items ORDER BY 10 / stock",
            "10 / 0 divides by zero",
        ),
        (
            "stock FROM items GROUP BY 10 / stock",
            "Column 'stock' has to be in GROUP BY",
        ),
        ("SUM(10 / stock) FROM items", "10 / 0 divides by zero"),
    ] {
        let err = db
            .query(&format!("SELECT {rest}"))
            .expect_err(rest)
            .to_string();
        assert!(err.contains(words), "{rest}: {err}");
    }
    // Those past the limit are never computed.
    let sql = "SELECT 10 / stock FROM items LIMIT 1";
    assert_eq!(rows(&db, sql), ["1"]);
    let sql = "SELECT 10 / stock FROM items WHERE id <> 3 LIMIT 1 OFFSET 2";
    assert_eq!(rows(&db, sql), ["2"]);
}

#[test]
fn the_columns_of_a_view_have_the_types_of_what_they_are() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (a INT, b REAL, c TEXT, d BOOLEAN)",
            "INSERT INTO t VALUES (2, 1.5, 'x', true), (NULL, NULL, NULL, NULL)",
            "CREATE VIEW v AS SELECT a * 2 AS i, a * b AS r, c || '!' AS t, a > 1 AS o, \
             CASE WHEN d THEN a ELSE b END AS m, LENGTH(c) AS l, CAST(a AS TEXT) AS s, x'00' AS x, \
             COALESCE(a, 1.5) AS q FROM t",
            "CREATE VIEW g AS SELECT a % 2 AS k, COUNT(*) * 2, SUM(b) / COUNT(*) FROM t GROUP BY a % 2",
        ],
    );
    drop(db);
    let db = FerrousDB::open(dir.db_file()).unwrap();
    let types = |view: &str| -> Vec<String> {
        let columns = db.view_columns(view).unwrap();
        columns.into_iter().map(|one| one.data_type).collect()
    };
    assert_eq!(
        types("v"),
        ["INTEGER", "REAL", "TEXT", "BOOLEAN", "REAL", "INTEGER", "TEXT", "BLOB", "REAL"]
    );
    assert_eq!(types("g"), ["INTEGER", "INTEGER", "REAL"]);
    assert_eq!(
        rows(&db, "SELECT * FROM v"),
        [
            "4|3.0|x!|true|2.0|1|2|x'00'|2.0",
            "NULL|NULL|NULL|NULL|NULL|NULL|NULL|x'00'|1.5"
        ]
    );
    assert_eq!(
        rows(&db, "SELECT \"COUNT(*) * 2\" FROM g WHERE k = 0"),
        ["2"]
    );
}

// -------------------------------------------------------- values and changes

#[test]
fn values_are_computed_before_they_are_kept() {
    let mut db = db(&["CREATE TABLE t (a INT, b TEXT, c REAL, d BOOLEAN)"]);
    run_all(
        &mut db,
        &[
            "INSERT INTO t VALUES (1 + 2 * 3, 'a' || UPPER('b'), 3 / 2, 1 < 2 AND NOT false)",
            "INSERT INTO t VALUES (-(5), NULL || 'x', 3 / 2.0, CASE WHEN 1 = 1 THEN false END)",
            "INSERT INTO t (a) VALUES (LENGTH('ação')), (NULLIF(1, 1))",
        ],
    );
    db.execute_with(
        "INSERT INTO t (a, b) VALUES (? * 2, ? || '!')",
        params![21, "it's"],
    )
    .unwrap();
    assert_eq!(
        rows(&db, "SELECT * FROM t"),
        [
            "7|aB|1.0|true",
            "-5|NULL|1.5|false",
            "4|NULL|NULL|NULL",
            "NULL|NULL|NULL|NULL",
            "42|it's!|NULL|NULL"
        ]
    );
    refused(
        &mut db,
        &[
            ("INSERT INTO t (a) VALUES (1 / 0)", "divides by zero"),
            (
                "INSERT INTO t (a) VALUES (1.5 + 1)",
                "Type mismatch for column 'a'",
            ),
            ("INSERT INTO t (a) VALUES (a + 1)", "Unsupported value a"),
            (
                "INSERT INTO t (b) VALUES (\"x\")",
                "text goes in single quotes",
            ),
            (
                "INSERT INTO t (a) VALUES (1), (9223372036854775807 + 1)",
                "does not fit",
            ),
        ],
    );
}

#[test]
fn a_column_is_set_from_the_row_as_it_was() {
    let mut db = items();
    run_all(
        &mut db,
        &[
            "CREATE INDEX ON items (stock)",
            "UPDATE items SET stock = stock + 1, price = stock",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT stock, price FROM items"),
        ["11|10.0", "1|0.0", "NULL|NULL", "6|5.0"]
    );
    run_all(
        &mut db,
        &["UPDATE items SET stock = id, id = stock WHERE id IN (1, 4)"],
    );
    assert_eq!(
        rows(&db, "SELECT id, stock FROM items ORDER BY name"),
        ["6|4", "11|1", "3|NULL", "2|1"]
    );
    let index = &db.indexes["items_stock"];
    let found = |value: i64| index.find(&ferrous_db::DataType::Integer(value)).cloned();
    assert_eq!(found(1), Some(vec![0, 1]));
    assert_eq!(found(4), Some(vec![3]));
    assert_eq!(found(11), None);
    run_all(
        &mut db,
        &[
            "UPDATE items SET name = \"name\" || ' ' || CAST(id AS TEXT), sold = NOT sold, \
             price = CASE WHEN price > 1 THEN price / 2 ELSE 0 END WHERE name ILIKE '%pen'",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT name, sold, price FROM items"),
        [
            "Blue pen 11|false|5.0",
            "red pen 2|true|0.0",
            "Book 100%|true|NULL",
            "NULL|NULL|5.0"
        ]
    );
    let output = db
        .execute_with(
            "UPDATE items SET stock = COALESCE(stock, 0) + ?",
            params![5],
        )
        .unwrap();
    assert!(matches!(output, Output::Affected { rows: 4, .. }));
    assert_eq!(rows(&db, "SELECT stock FROM items"), ["6", "6", "5", "9"]);

    refused(
        &mut db,
        &[
            (
                "UPDATE items SET stock = 10 / (stock - 5)",
                "10 / 0 divides by zero",
            ),
            (
                "UPDATE items SET stock = name",
                "Type mismatch for column 'stock'",
            ),
            (
                "UPDATE items SET stock = price",
                "Type mismatch for column 'stock'",
            ),
            (
                "UPDATE items SET stock = name WHERE false",
                "Type mismatch for column 'stock'",
            ),
            (
                "UPDATE items SET stock = height",
                "Column 'height' not found",
            ),
            (
                "UPDATE items SET height = stock",
                "Column 'height' not found",
            ),
            (
                "UPDATE items SET stock = SUM(stock)",
                "SUM(stock) cannot be used here",
            ),
            ("UPDATE items SET id = 1", "PRIMARY KEY"),
            ("UPDATE items SET id = id / 100", "PRIMARY KEY"),
            ("UPDATE items SET rowid = id", "rowid"),
        ],
    );
    // Keys move together, whatever their order.
    run_all(&mut db, &["UPDATE items SET id = id + 1"]);
    assert_eq!(rows(&db, "SELECT id FROM items"), ["12", "3", "4", "7"]);
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn many_rows_are_set_each_to_its_own() {
    let mut db = db(&[
        "CREATE TABLE t (id INT PRIMARY KEY, n INT)",
        "CREATE INDEX ON t (n)",
    ]);
    let values: Vec<String> = (0..500).map(|id| format!("({id}, {})", id % 7)).collect();
    run_all(
        &mut db,
        &[
            &format!("INSERT INTO t VALUES {}", values.join(", ")),
            "UPDATE t SET n = n * 100 + id WHERE id >= 100",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT n FROM t WHERE id IN (99, 100, 499)"),
        ["1", "300", "699"]
    );
    let index = &db.indexes["t_n"];
    assert_eq!(
        index.find(&ferrous_db::DataType::Integer(300)),
        Some(&vec![100])
    );
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn the_log_keeps_what_was_written() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (a INT, b TEXT)",
            "INSERT INTO t VALUES (1 + 1, 'x')",
            "UPDATE t SET a = a + 1, b = NULL WHERE a > 1",
        ],
    );
    let log = std::fs::read_to_string(dir.path().join("ferrousdb.log")).unwrap();
    assert!(log.contains("INSERT INTO t VALUES (2, 'x')"), "{log}");
    assert!(log.contains("\"a\":\"a + 1\""), "{log}");
    assert!(log.contains("\"b\":null"), "{log}");
}

#[test]
fn bytes_are_written_in_digits() {
    let mut db = db(&[]);
    assert_eq!(
        rows(&db, "SELECT HEX('aé'), hex(x'0AfF'), Hex(''), HEX(NULL)"),
        ["61C3A9|0AFF||NULL"]
    );
    refused(
        &mut db,
        &[
            ("SELECT HEX(1)", "HEX takes TEXT or BLOB, and 1 is INTEGER"),
            ("SELECT HEX()", "HEX takes 1 value, not 0"),
        ],
    );
}

#[test]
fn json_is_read_where_it_is_one() {
    let mut db = db(&[
        "CREATE TABLE docs (id INT PRIMARY KEY, doc TEXT DEFAULT '{}' CHECK (json_valid(doc) AND \
         json_type(doc) = 'object'), owner TEXT AS (json_extract(doc, '$.owner')) VIRTUAL, path TEXT)",
        "INSERT INTO docs (id, doc, path) VALUES (1, '{\"owner\": \"Ann\", \"n\": [1, 2.50, true, null]}', '$.n[1]'), \
         (2, '{\"owner\": {\"first\": \"Bob\"}}', '$.owner.first'), (3, DEFAULT, '$'), (4, NULL, NULL)",
    ]);
    assert_eq!(
        rows(&db, "SELECT owner FROM docs"),
        ["Ann", "{\"first\":\"Bob\"}", "NULL", "NULL"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT json_extract(doc, path), json_type(doc, path) FROM docs"
        ),
        ["2.50|real", "Bob|text", "{}|object", "NULL|NULL"]
    );
    // It is text, whatever it is in there.
    assert_eq!(
        rows(
            &db,
            "SELECT CAST(json_extract(doc, '$.n[0]') AS INTEGER) + 1, json_extract(doc, '$.n[2]'), \
             json_extract(doc, '$.n[3]'), json_type(doc, '$.n[3]'), json_type(doc, '$.n[#-4]') \
             FROM docs WHERE id = 1"
        ),
        ["2|true|NULL|null|integer"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT json_valid('[1]'), json_valid('[1'), json_valid(NULL), NOT json_valid('')"
        ),
        ["true|false|NULL|true"]
    );
    refused(
        &mut db,
        &[
            (
                "INSERT INTO docs (id, doc) VALUES (5, '[]')",
                "CHECK constraint failed: JSON_VALID(doc) AND",
            ),
            (
                "INSERT INTO docs (id, doc) VALUES (5, 'nope')",
                "Column 'owner' cannot be generated: JSON_EXTRACT takes JSON, and 'nope' is not",
            ),
            (
                "SELECT json_type('nope')",
                "JSON_TYPE takes JSON, and 'nope' is not",
            ),
            (
                "SELECT json_extract('[\"\\ud800\"]', '$[0]')",
                "half of a character",
            ),
            (
                "SELECT json_extract(doc, 'owner') FROM docs",
                "Parse error: 'owner' is not a path in JSON",
            ),
            (
                "SELECT json_extract(path, path) FROM docs WHERE id = 3",
                "JSON_EXTRACT takes JSON, and '$' is not",
            ),
            (
                "SELECT json_extract('{}', path || 'x') FROM docs WHERE id = 3",
                "Evaluation error: '$x' is not a path",
            ),
            (
                "SELECT json_extract('{}', '$.a', '$.b')",
                "JSON_EXTRACT takes 2 values, not 3",
            ),
            (
                "SELECT json_extract('{}')",
                "JSON_EXTRACT takes 2 values, not 1",
            ),
            (
                "SELECT json_valid(1)",
                "JSON_VALID takes TEXT, and 1 is INTEGER",
            ),
            ("SELECT json_type(x'00')", "JSON_TYPE takes TEXT"),
            (
                "SELECT id FROM docs WHERE json_extract(doc, '$.n[0]') = 1",
                "Cannot compare JSON_EXTRACT(doc, '$.n[0]') with 1",
            ),
            (
                "SELECT id FROM docs WHERE doc -> 'owner' = 'x'",
                "Unsupported expression",
            ),
        ],
    );
}
