//! `EXPLAIN QUERY PLAN` tells, for each table a `SELECT` reads, whether every
//! row is read or an index finds them, and what the index is asked.

mod common;

use common::run_all;
use ferrous_db::{params, DataType, FerrousDB};

fn shop() -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    run_all(
        &mut db,
        &[
            "CREATE TABLE customers (id INT PRIMARY KEY, name TEXT NOT NULL, email TEXT UNIQUE, \
             city TEXT)",
            "CREATE TABLE orders (id INT PRIMARY KEY, customer INT NOT NULL REFERENCES customers (id), \
             total REAL NOT NULL, status TEXT, n INT)",
            "CREATE INDEX orders_customer ON orders (customer)",
            "CREATE INDEX orders_total ON orders (total)",
            "CREATE INDEX by_status ON orders USING HASH (status)",
            "CREATE VIEW big AS SELECT id, customer, total FROM orders WHERE total > 100",
            "INSERT INTO customers VALUES (1, 'Ana', 'a@x', 'Recife'), (2, 'Bo', NULL, 'Belém'), \
             (3, 'Cy', 'c@x', 'Recife')",
            "INSERT INTO orders VALUES (1, 1, 10, 'new', 1), (2, 1, 200, 'paid', 0), \
             (3, 2, 150, 'new', 2), (4, 3, 99, 'sent', NULL)",
        ],
    );
    db
}

/// The steps of the plan of `sql`, each as `parent: detail`.
fn plan(db: &FerrousDB, sql: &str) -> Vec<String> {
    let sql = format!("EXPLAIN QUERY PLAN {sql}");
    let result = db.query(&sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    assert_eq!(result.columns, ["id", "parent", "detail"]);
    let rows = result.rows.iter().enumerate();
    let steps = rows.map(|(at, row)| match row.as_slice() {
        [Some(DataType::Integer(id)), Some(DataType::Integer(parent)), Some(DataType::Text(detail))] => {
            assert_eq!(*id as usize, at + 1, "{sql}");
            format!("{parent}: {detail}")
        }
        other => panic!("{sql}: {other:?}"),
    });
    steps.collect()
}

#[test]
fn a_table_is_read_whole_or_through_an_index() {
    let db = shop();
    let cases: [(&str, &[&str]); 18] = [
        ("SELECT * FROM orders", &["0: SCAN orders"]),
        (
            "SELECT * FROM orders WHERE id = 2",
            &["0: SEARCH orders USING PRIMARY KEY (id = ?)"],
        ),
        (
            "SELECT * FROM customers WHERE email = 'a@x'",
            &["0: SEARCH customers USING UNIQUE KEY (email = ?)"],
        ),
        (
            "SELECT * FROM orders WHERE customer IN (1, 2)",
            &["0: SEARCH orders USING INDEX orders_customer (customer IN (?, ?))"],
        ),
        (
            "SELECT * FROM orders WHERE status = 'new'",
            &["0: SEARCH orders USING INDEX by_status (status = ?)"],
        ),
        (
            "SELECT count(*) FROM orders WHERE total BETWEEN 100 AND 200",
            &["0: SEARCH orders USING INDEX orders_total (total >= ? AND total <= ?)"],
        ),
        (
            "SELECT * FROM orders WHERE total > 100 AND total < 180",
            &["0: SEARCH orders USING INDEX orders_total (total > ? AND total < ?)"],
        ),
        (
            "SELECT * FROM orders WHERE 100 < id",
            &["0: SEARCH orders USING PRIMARY KEY (id > ?)"],
        ),
        // The part with the fewest rows.
        (
            "SELECT * FROM orders WHERE total > 5 AND customer = 2",
            &["0: SEARCH orders USING INDEX orders_customer (customer = ?)"],
        ),
        // Only a B-tree knows about order.
        (
            "SELECT * FROM orders WHERE status > 'a'",
            &["0: SCAN orders"],
        ),
        ("SELECT * FROM orders WHERE n = 1", &["0: SCAN orders"]),
        // What may fail is tested on every row.
        (
            "SELECT * FROM orders WHERE id = 1 AND 10 / n > 1",
            &["0: SCAN orders"],
        ),
        (
            "SELECT * FROM orders WHERE id = 1 OR id = 2",
            &["0: SCAN orders"],
        ),
        (
            "SELECT * FROM orders ORDER BY n",
            &["0: SCAN orders", "0: SORT FOR ORDER BY"],
        ),
        (
            "SELECT id FROM orders ORDER BY total DESC, id LIMIT 2",
            &["0: SCAN orders USING INDEX orders_total, IN REVERSE ORDER"],
        ),
        (
            "SELECT id FROM orders WHERE total > 50 ORDER BY total LIMIT 1",
            &["0: SEARCH orders USING INDEX orders_total (total > ?), IN ORDER"],
        ),
        // The rows of another index are fewer.
        (
            "SELECT id FROM orders WHERE customer = 1 ORDER BY total LIMIT 1",
            &[
                "0: SEARCH orders USING INDEX orders_customer (customer = ?)",
                "0: SORT FOR ORDER BY",
            ],
        ),
        ("SELECT 1 + 1", &["0: ONE ROW, OF NO TABLE"]),
    ];
    for (sql, expected) in cases {
        assert_eq!(plan(&db, sql), expected, "{sql}");
    }
}

#[test]
fn each_table_of_a_join_says_how_its_rows_are_found() {
    let db = shop();
    let cases: [(&str, &[&str]); 5] = [
        (
            "SELECT c.city, count(*) FROM orders AS o JOIN customers AS c ON c.id = o.customer \
             GROUP BY c.city",
            &[
                "0: SCAN orders AS o",
                "0: SEARCH customers AS c USING PRIMARY KEY (id = ?)",
            ],
        ),
        (
            "SELECT * FROM customers c JOIN orders o ON o.customer = c.id WHERE c.id = 3",
            &[
                "0: SEARCH customers AS c USING PRIMARY KEY (id = ?)",
                "0: SEARCH orders AS o USING INDEX orders_customer (customer = ?)",
            ],
        ),
        (
            "SELECT * FROM customers c LEFT JOIN orders o ON o.n = c.id",
            &[
                "0: SCAN customers AS c",
                "0: SEARCH orders AS o USING A HASH TABLE OF ITS ROWS (n = ?)",
            ],
        ),
        (
            "SELECT * FROM customers CROSS JOIN orders",
            &["0: SCAN customers", "0: SCAN orders"],
        ),
        (
            "SELECT * FROM customers c JOIN orders o ON o.total > c.id ORDER BY o.id",
            &[
                "0: SCAN customers AS c",
                "0: SCAN orders AS o",
                "0: SORT FOR ORDER BY",
            ],
        ),
    ];
    for (sql, expected) in cases {
        assert_eq!(plan(&db, sql), expected, "{sql}");
    }
}

#[test]
fn a_view_is_read_as_its_select_says() {
    let db = shop();
    assert_eq!(
        plan(&db, "SELECT * FROM big"),
        [
            "0: SCAN VIEW big",
            "1: SEARCH orders USING INDEX orders_total (total > ?)"
        ]
    );
    // What is asked of the view goes into it.
    assert_eq!(
        plan(&db, "SELECT * FROM big WHERE customer = 2"),
        [
            "0: SCAN VIEW big",
            "1: SEARCH orders USING INDEX orders_customer (customer = ?)"
        ]
    );
    assert_eq!(
        plan(
            &db,
            "SELECT * FROM big b JOIN customers c ON c.id = b.customer"
        ),
        [
            "0: SCAN VIEW big AS b",
            "1: SEARCH orders USING INDEX orders_total (total > ?)",
            "0: SEARCH customers AS c USING PRIMARY KEY (id = ?)",
        ]
    );
}

#[test]
fn it_is_of_a_select_and_changes_nothing() {
    let mut db = shop();
    let before = db.clone();
    let found = db.query_with(
        "EXPLAIN QUERY PLAN SELECT * FROM orders WHERE id = ?",
        params![1],
    );
    assert_eq!(found.unwrap().rows.len(), 1);
    let found = db
        .execute("explain query plan SELECT * FROM orders")
        .unwrap();
    assert!(found.to_string().contains("SCAN orders"), "{found}");
    for (sql, expected) in [
        ("EXPLAIN SELECT 1", "only as EXPLAIN QUERY PLAN"),
        ("EXPLAIN QUERY PLAN DELETE FROM orders", "only of a SELECT"),
        (
            "DESCRIBE orders",
            "Unsupported SQL command: DESCRIBE orders",
        ),
        ("DESC orders", "Unsupported SQL command: DESC orders"),
        ("EXPLAIN QUERY PLAN SELECT * FROM missing", "missing"),
        ("EXPLAIN QUERY PLAN SELECT 1; SELECT 2", "single"),
        (
            "EXPLAIN QUERY PLAN SELECT * FROM orders o JOIN customers c ON c.wrong = o.id",
            "wrong",
        ),
    ] {
        let err = db.execute(sql).unwrap_err().to_string();
        assert!(err.contains(expected), "{sql}: {err}");
    }
    assert!(db == before);
    // A statement read once tells its plan too.
    let explain = db
        .prepare("EXPLAIN QUERY PLAN SELECT * FROM customers WHERE email = ?")
        .unwrap();
    let rows = explain.query(&db, params!["c@x"]).unwrap().rows;
    assert_eq!(
        rows[0][2],
        Some(DataType::Text(
            "SEARCH customers USING UNIQUE KEY (email = ?)".to_string()
        ))
    );
}

/// No view is read to tell the plan, so one that would fail when it is read
/// does not make its plan fail.
#[test]
fn no_view_is_read_for_the_plan() {
    let mut db = FerrousDB::in_memory();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (a INT, b INT, PRIMARY KEY (a))",
            "INSERT INTO t VALUES (1, 0), (2, 5)",
            "CREATE VIEW v1 AS SELECT a, 1 / b AS x FROM t",
            "CREATE VIEW v2 AS SELECT a FROM t",
        ],
    );
    for sql in [
        "SELECT * FROM v1 JOIN v2 ON v1.a = v2.a",
        "SELECT * FROM v2 JOIN v1 ON v1.a = v2.a",
    ] {
        let steps = plan(&db, sql);
        assert_eq!(steps.len(), 4, "{sql}: {steps:?}");
        assert!(db.query(sql).is_err(), "{sql} is run");
    }
}

/// The rows without a value come first in ascending order, and are found by
/// reading every row, which the plan says.
#[test]
fn rows_without_a_value_are_read_first_in_their_order() {
    let mut db = FerrousDB::in_memory();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (id INT PRIMARY KEY, n INT)",
            "CREATE INDEX t_n ON t (n)",
            "INSERT INTO t VALUES (1, 5), (2, 3), (3, 9)",
        ],
    );
    let ascending = "SELECT id FROM t ORDER BY n LIMIT 2";
    let descending = "SELECT id FROM t ORDER BY n DESC LIMIT 2";
    // None is without a value yet.
    assert_eq!(
        plan(&db, ascending),
        ["0: SCAN t USING INDEX t_n, IN ORDER"]
    );
    run_all(&mut db, &["INSERT INTO t VALUES (4, NULL)"]);
    assert_eq!(
        plan(&db, ascending),
        [
            "0: SCAN t FOR NULL IN n",
            "0: SCAN t USING INDEX t_n, IN ORDER"
        ]
    );
    assert_eq!(
        plan(&db, descending),
        ["0: SCAN t USING INDEX t_n, IN REVERSE ORDER"]
    );
    assert_eq!(
        plan(&db, "SELECT id FROM t ORDER BY n DESC LIMIT 4"),
        [
            "0: SCAN t USING INDEX t_n, IN REVERSE ORDER",
            "0: SCAN t FOR NULL IN n IF MORE ROWS ARE NEEDED"
        ]
    );
    let ids = |sql: &str| db.query(sql).unwrap().rows;
    let int = |n| vec![Some(DataType::Integer(n))];
    assert_eq!(ids(ascending), [int(4), int(2)]);
    assert_eq!(ids(descending), [int(3), int(1)]);
}
