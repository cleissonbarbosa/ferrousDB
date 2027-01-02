//! `EXPLAIN QUERY PLAN` tells, for each table a `SELECT` reads, whether every
//! row is read or an index finds them, and what the index is asked.

mod common;

use common::run_all;
use ferrous_db::{params, Connection, DataType, Database, FerrousDB};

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
    let cases: [(&str, &[&str]); 10] = [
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
        // An INTEGER column equal to what is computed from the tables before.
        (
            "SELECT * FROM orders o JOIN customers c ON c.id = o.customer % 3 + 1",
            &[
                "0: SCAN orders AS o",
                "0: SEARCH customers AS c USING PRIMARY KEY (id = ?)",
            ],
        ),
        (
            "SELECT * FROM customers c JOIN orders o ON c.id - 1 = o.n AND o.total > 5",
            &[
                "0: SCAN customers AS c",
                "0: SEARCH orders AS o USING A HASH TABLE OF ITS ROWS (n = ?)",
            ],
        ),
        // Not when another part of the ON may fail, for a row that is not
        // looked up.
        (
            "SELECT * FROM customers c JOIN orders o ON o.n = c.id - 1 AND 10 / o.n > 1",
            &["0: SCAN customers AS c", "0: SCAN orders AS o"],
        ),
        // Not one of another type, nor what is not the same each time.
        (
            "SELECT * FROM customers c JOIN orders o ON o.total = c.id * 2",
            &["0: SCAN customers AS c", "0: SCAN orders AS o"],
        ),
        (
            "SELECT * FROM customers c JOIN orders o ON o.n = c.id + ABS(RANDOM()) % 2",
            &["0: SCAN customers AS c", "0: SCAN orders AS o"],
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

// A database that is kept in pages

/// The statements that make a shop with enough rows for an index to be worth
/// reading. No two indexes of a table start with the same column: which of
/// them is read would not be told by the statement.
fn shop_with_many_rows() -> Vec<String> {
    let rows = |count: i64, row: &dyn Fn(i64) -> String| {
        let rows: Vec<String> = (1..=count).map(row).collect();
        rows.join(", ")
    };
    let customers = rows(50, &|id| {
        let city = ["Recife", "Belém", "Natal"][(id % 3) as usize];
        format!("({id}, 'c{id}', 'c{id}@x', '{city}')")
    });
    let orders = rows(2000, &|id| {
        let status = ["new", "paid", "sent", "back"][(id % 4) as usize];
        let (customer, day) = (id % 50 + 1, id % 28 + 1);
        format!("({id}, {customer}, {id}.5, '{status}', '2025-01-{day:02}')")
    });
    let items = rows(4000, &|id| format!("({id}, {}, {})", id % 2000 + 1, id % 7));
    let stock = rows(200, &|id| format!("({}, {}, {id})", id % 10, id / 10));
    let schema = [
        "CREATE TABLE customers (id INT PRIMARY KEY, name TEXT NOT NULL, email TEXT UNIQUE, \
         city TEXT)",
        "CREATE TABLE orders (id INT PRIMARY KEY, customer INT NOT NULL REFERENCES customers (id), \
         total REAL NOT NULL, status TEXT, day TEXT NOT NULL)",
        "CREATE TABLE items (id INT PRIMARY KEY, order_id INT NOT NULL, qty INT)",
        "CREATE TABLE stock (store INT, product INT, qty INT NOT NULL, PRIMARY KEY (store, product))",
        "CREATE INDEX orders_customer_day ON orders (customer, day)",
        "CREATE INDEX orders_total ON orders (total)",
        "CREATE INDEX by_status ON orders USING HASH (status)",
        "CREATE INDEX items_order ON items (order_id)",
        "CREATE VIEW big AS SELECT id, customer, total FROM orders WHERE total > 100",
    ];
    let mut statements: Vec<String> = schema.iter().map(|sql| sql.to_string()).collect();
    statements.extend([
        format!("INSERT INTO customers VALUES {customers}"),
        format!("INSERT INTO orders VALUES {orders}"),
        format!("INSERT INTO items VALUES {items}"),
        format!("INSERT INTO stock VALUES {stock}"),
    ]);
    statements
}

/// What a statement starts with, to tell which one failed.
fn start_of(sql: &str) -> String {
    sql.chars().take(60).collect()
}

/// The shop in a database that is kept in pages.
fn shop_in_pages() -> Connection {
    let mut shop = Database::in_memory().connect();
    for sql in shop_with_many_rows() {
        let done = shop.execute(&sql);
        done.unwrap_or_else(|err| panic!("{}: {err}", start_of(&sql)));
    }
    shop
}

/// The steps of the plan of `sql` in a database in pages, each as
/// `parent: detail`.
fn steps(shop: &Connection, sql: &str) -> Vec<String> {
    let sql = format!("EXPLAIN QUERY PLAN {sql}");
    let result = shop
        .query(&sql)
        .unwrap_or_else(|err| panic!("{sql}: {err}"));
    assert_eq!(result.columns, ["id", "parent", "detail"]);
    let step = |row: &Vec<Option<DataType>>| match row.as_slice() {
        [Some(DataType::Integer(_)), Some(DataType::Integer(parent)), Some(DataType::Text(detail))] =>
        {
            format!("{parent}: {detail}")
        }
        other => panic!("{sql}: {other:?}"),
    };
    result.rows.iter().map(step).collect()
}

/// The name of the way that the database runs `sql`, which is what its
/// planner gives for it: `IndexPrefixScan`, `GeneralFallback`.
fn way(shop: &Connection, sql: &str) -> String {
    let plan = shop
        .plan_select(sql)
        .unwrap_or_else(|err| panic!("{sql}: {err}"));
    let plan = format!("{plan:?}");
    let name = plan.split(|c: char| !c.is_alphanumeric()).next();
    name.unwrap_or_default().to_string()
}

/// A database in pages reads its tables as its planner says, and that is
/// what the steps tell: an index of several columns, the count that is kept,
/// a table of the rows of the other side of a join.
#[test]
fn a_database_in_pages_tells_the_way_that_it_runs() {
    let shop = shop_in_pages();
    let cases: [(&str, &str, &[&str]); 22] = [
        (
            "SELECT COUNT(*) FROM orders",
            "O1TableCount",
            &["0: STORED ROW COUNT OF orders"],
        ),
        // The name that a statement gives its only table is not kept.
        (
            "SELECT COUNT(*) AS n FROM orders AS o",
            "O1TableCount",
            &["0: STORED ROW COUNT OF orders"],
        ),
        (
            "SELECT COUNT(*) FROM orders WHERE customer = 7",
            "IndexOnlyRangeCount",
            &[
                "0: SEARCH orders USING INDEX orders_customer_day (customer = ?), \
               COUNTING ITS ENTRIES",
            ],
        ),
        (
            "SELECT COUNT(*) FROM orders WHERE customer = 7 AND day >= '2025-01-10'",
            "IndexOnlyRangeCount",
            &["0: SEARCH orders USING INDEX orders_customer_day \
               (customer = ? AND day >= ?), COUNTING ITS ENTRIES"],
        ),
        (
            "SELECT * FROM orders WHERE id = 2",
            "IndexPrefixScan",
            &["0: SEARCH orders USING PRIMARY KEY (id = ?)"],
        ),
        (
            "SELECT * FROM customers WHERE email = 'c7@x'",
            "IndexPrefixScan",
            &["0: SEARCH customers USING UNIQUE KEY (email = ?)"],
        ),
        // An index of two columns: the first equal to a value, the second
        // within bounds. What else the WHERE says is tested on the rows.
        (
            "SELECT * FROM orders WHERE customer = 7 AND day > '2025-01-10' \
             AND day <= '2025-01-20' AND status = 'new' ORDER BY total",
            "IndexPrefixScan",
            &[
                "0: SEARCH orders USING INDEX orders_customer_day \
                 (customer = ? AND day > ? AND day <= ?)",
                "0: SORT FOR ORDER BY",
            ],
        ),
        (
            "SELECT * FROM orders WHERE status IN ('new', 'paid')",
            "IndexPrefixScan",
            &["0: SEARCH orders USING INDEX by_status (status IN (?, ?))"],
        ),
        (
            "SELECT * FROM stock WHERE store = 3 AND product = 4",
            "IndexPrefixScan",
            &["0: SEARCH stock USING PRIMARY KEY (store = ? AND product = ?)"],
        ),
        (
            "SELECT * FROM stock WHERE store = 3",
            "IndexPrefixScan",
            &["0: SEARCH stock USING PRIMARY KEY (store = ?)"],
        ),
        (
            "SELECT id FROM orders ORDER BY total DESC LIMIT 10",
            "IndexOrderLimit",
            &["0: SCAN orders USING INDEX orders_total, IN REVERSE ORDER"],
        ),
        (
            "SELECT id FROM orders ORDER BY total LIMIT 10 OFFSET 5",
            "IndexOrderLimit",
            &["0: SCAN orders USING INDEX orders_total, IN ORDER"],
        ),
        // No index of the column: every row is read, and the first ones kept.
        (
            "SELECT id FROM orders ORDER BY status LIMIT 3",
            "TopNTableScan",
            &["0: SCAN orders", "0: SORT FOR ORDER BY"],
        ),
        (
            "SELECT * FROM orders LIMIT 3",
            "StreamingFilterLimit",
            &["0: SCAN orders"],
        ),
        (
            "SELECT status, COUNT(*) FROM orders GROUP BY status ORDER BY status",
            "StreamingTableScan",
            &["0: SCAN orders", "0: SORT FOR ORDER BY"],
        ),
        (
            "SELECT * FROM orders WHERE total + 0 = 1",
            "StreamingTableScan",
            &["0: SCAN orders"],
        ),
        // The table on the right is the small one: all its rows are put in
        // a table, although its key has an index.
        (
            "SELECT c.name, o.total FROM orders AS o JOIN customers AS c ON c.id = o.customer",
            "PagedJoin",
            &[
                "0: SCAN orders AS o",
                "0: SEARCH customers AS c USING A HASH TABLE OF ITS ROWS (id = ?)",
            ],
        ),
        // It is the large one: its index is asked for each row on the left.
        (
            "SELECT c.name, o.total FROM customers AS c JOIN orders AS o ON o.customer = c.id \
             WHERE c.id = 3",
            "PagedJoin",
            &[
                "0: SEARCH customers AS c USING PRIMARY KEY (id = ?)",
                "0: SEARCH orders AS o USING INDEX orders_customer_day (customer = ?)",
            ],
        ),
        (
            "SELECT * FROM customers c LEFT JOIN orders o ON o.id = c.id ORDER BY c.name",
            "PagedJoin",
            &[
                "0: SCAN customers AS c",
                "0: SEARCH orders AS o USING PRIMARY KEY (id = ?)",
                "0: SORT FOR ORDER BY",
            ],
        ),
        (
            "SELECT * FROM customers JOIN items ON items.qty = customers.id",
            "PagedJoin",
            &[
                "0: SCAN customers",
                "0: SEARCH items USING A HASH TABLE OF ITS ROWS (qty = ?)",
            ],
        ),
        (
            "SELECT 1 + 1",
            "GeneralFallback",
            &["0: ONE ROW, OF NO TABLE"],
        ),
        (
            "SELECT name FROM sqlite_schema ORDER BY name",
            "GeneralFallback",
            &["0: SCAN sqlite_schema", "0: SORT FOR ORDER BY"],
        ),
    ];
    for (sql, expected_way, expected) in cases {
        assert_eq!(way(&shop, sql), expected_way, "{sql}");
        assert_eq!(steps(&shop, sql), expected, "{sql}");
        shop.query(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    }
}

/// What is not read from the pages is run on copies of its tables, which have
/// no index: the steps name none, and say that the rows of a table that is
/// joined by a column are looked up in a table of them. The rows are those
/// that a database in memory gives with the indexes, in the same order.
#[test]
fn what_is_run_on_copies_of_the_tables_asks_no_index() {
    let cases: [(&str, &[&str]); 4] = [
        (
            "SELECT * FROM big WHERE customer = 2",
            &["0: SCAN VIEW big", "1: SCAN orders"],
        ),
        (
            "SELECT id FROM big ORDER BY total DESC LIMIT 5",
            &["0: SCAN VIEW big", "1: SCAN orders", "0: SORT FOR ORDER BY"],
        ),
        (
            "SELECT c.name, b.total FROM customers c JOIN big b ON b.customer = c.id \
             WHERE c.id = 9 ORDER BY b.total LIMIT 4",
            &[
                "0: SCAN customers AS c",
                "0: SEARCH big AS b USING A HASH TABLE OF ITS ROWS (customer = ?)",
                "2: SCAN orders",
                "0: SORT FOR ORDER BY",
            ],
        ),
        // The ON of a LEFT JOIN that may fail, for a number that is too large.
        (
            "SELECT s.qty, o.id FROM stock s LEFT JOIN orders o ON o.id = s.qty \
             AND o.customer = s.store + 1",
            &[
                "0: SCAN stock AS s",
                "0: SEARCH orders AS o USING A HASH TABLE OF ITS ROWS (id = ?)",
            ],
        ),
    ];
    let told = check_joins("GeneralFallback", &cases);
    let asks_an_index = |step: &String| step.contains("INDEX") || step.contains("KEY");
    assert!(!told.iter().any(asks_an_index), "{told:?}");
}

/// A join is told in the order that its tables are read in, which is not the
/// one that they are written in where another costs less. The rows come in that
/// of the `FROM` all the same.
#[test]
fn a_join_in_pages_is_told_in_the_order_that_its_tables_are_read() {
    let cases: [(&str, &[&str]); 12] = [
        (
            "SELECT c.city, SUM(i.qty) FROM orders o JOIN customers c ON c.id = o.customer \
             JOIN items i ON i.order_id = o.id WHERE o.id < 40 GROUP BY c.city ORDER BY c.city",
            &[
                "0: SEARCH orders AS o USING PRIMARY KEY (id < ?)",
                "0: SEARCH customers AS c USING A HASH TABLE OF ITS ROWS (id = ?)",
                "0: SEARCH items AS i USING INDEX items_order (order_id = ?)",
                "0: SORT FOR ORDER BY",
            ],
        ),
        (
            "SELECT c.id, o.id, i.id FROM customers c JOIN orders o ON o.customer = c.id \
             JOIN items i ON i.order_id = o.id WHERE c.id = 3 AND o.day = '2025-01-03'",
            &[
                "0: SEARCH customers AS c USING PRIMARY KEY (id = ?)",
                "0: SEARCH orders AS o USING INDEX orders_customer_day (customer = ? AND day = ?)",
                "0: SEARCH items AS i USING INDEX items_order (order_id = ?)",
            ],
        ),
        // Written from the last table to the first.
        (
            "SELECT c.id, o.id, i.id FROM items i JOIN orders o ON i.order_id = o.id \
             JOIN customers c ON o.customer = c.id WHERE c.id = 3",
            &[
                "0: SEARCH customers AS c USING PRIMARY KEY (id = ?)",
                "0: SEARCH orders AS o USING INDEX orders_customer_day (customer = ?)",
                "0: SEARCH items AS i USING INDEX items_order (order_id = ?)",
            ],
        ),
        (
            "SELECT c.id, o.id, i.id FROM customers c LEFT JOIN orders o ON o.customer = c.id \
             AND o.total < 60 LEFT JOIN items i ON i.order_id = o.id AND i.qty = 3 \
             WHERE c.id < 6",
            &[
                "0: SEARCH customers AS c USING PRIMARY KEY (id < ?)",
                "0: SEARCH orders AS o USING INDEX orders_customer_day (customer = ?)",
                "0: SEARCH items AS i USING INDEX items_order (order_id = ?)",
            ],
        ),
        (
            "SELECT s.qty, o.id FROM stock s JOIN orders o ON o.id = s.qty \
             AND o.customer = s.product",
            &[
                "0: SCAN stock AS s",
                "0: SEARCH orders AS o USING PRIMARY KEY (id = ?)",
            ],
        ),
        // It may fail for a row, so it is asked of all those of `s`, before
        // what is written after it leaves any of them out.
        (
            "SELECT s.qty, o.id FROM stock s JOIN orders o ON o.id = s.qty \
             WHERE s.store + 1 > 2 AND o.customer = 7",
            &[
                "0: SCAN stock AS s",
                "0: SEARCH orders AS o USING A HASH TABLE OF ITS ROWS (id = ?)",
            ],
        ),
        (
            "SELECT c.id, o.id FROM customers c JOIN orders o ON o.id = c.id * 40",
            &[
                "0: SCAN customers AS c",
                "0: SEARCH orders AS o USING PRIMARY KEY (id = ?)",
            ],
        ),
        (
            "SELECT COUNT(*) FROM customers CROSS JOIN stock",
            &[
                "0: SCAN customers USING PRIMARY KEY",
                "0: SCAN stock USING PRIMARY KEY",
            ],
        ),
        (
            "SELECT COUNT(*) FROM customers c JOIN stock s ON s.qty > c.id",
            &[
                "0: SCAN customers AS c USING PRIMARY KEY",
                "0: SCAN stock AS s",
            ],
        ),
        // Only the first rows are needed.
        (
            "SELECT o.id, c.name FROM orders o JOIN customers c ON c.id = o.customer \
             ORDER BY o.id DESC LIMIT 3",
            &[
                "0: SCAN orders AS o USING PRIMARY KEY, IN REVERSE ORDER",
                "0: SEARCH customers AS c USING PRIMARY KEY (id = ?)",
            ],
        ),
        (
            "SELECT o.id, c.name FROM orders o JOIN customers c ON c.id = o.customer LIMIT 3",
            &[
                "0: SCAN orders AS o",
                "0: SEARCH customers AS c USING PRIMARY KEY (id = ?)",
            ],
        ),
        (
            "SELECT o.id, c.name FROM orders o JOIN customers c ON c.id = o.customer \
             WHERE o.customer = 5 AND o.day > '2025-01-03' ORDER BY o.total",
            &[
                "0: SEARCH orders AS o USING INDEX orders_customer_day (customer = ? AND day > ?)",
                "0: SEARCH customers AS c USING PRIMARY KEY (id = ?)",
                "0: SORT FOR ORDER BY",
            ],
        ),
    ];
    check_joins("PagedJoin", &cases);
}

/// Runs each of them in a database in pages, where it is run in this `way` in
/// these steps, and in one in memory, which gives the same rows. Gives the
/// steps of them all.
fn check_joins(expected_way: &str, cases: &[(&str, &[&str])]) -> Vec<String> {
    let shop = shop_in_pages();
    // The same tables, in memory and with their indexes.
    let mut in_memory = FerrousDB::in_memory();
    for sql in shop_with_many_rows() {
        let done = in_memory.execute(&sql);
        done.unwrap_or_else(|err| panic!("{}: {err}", start_of(&sql)));
    }
    let mut all = Vec::new();
    for (sql, expected) in cases {
        assert_eq!(way(&shop, sql), expected_way, "{sql}");
        let told = steps(&shop, sql);
        assert_eq!(told, *expected, "{sql}");
        let found = shop.query(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
        assert!(!found.rows.is_empty(), "{sql}");
        assert_eq!(found, in_memory.query(sql).unwrap(), "{sql}");
        all.extend(told);
    }
    all
}

/// It reads the `SELECT` as running it does, in the tables that an open
/// transaction has, and reads no row: a view that fails when it is read does
/// not make it fail.
#[test]
fn a_database_in_pages_reads_no_row_for_the_plan() {
    let mut shop = shop_in_pages();
    for sql in [
        "SELECT nope FROM orders",
        "SELECT * FROM orders WHERE nope = 1",
        "SELECT * FROM orders ORDER BY nope",
        "SELECT * FROM orders o JOIN customers c ON c.nope = o.id",
        "SELECT * FROM orders o JOIN customers c ON c.id = o.customer JOIN items i ON i.x = o.id",
        "SELECT * FROM missing",
        "SELECT status FROM orders GROUP BY day",
    ] {
        let run = shop.query(sql).unwrap_err().to_string();
        let told = shop.query(&format!("EXPLAIN QUERY PLAN {sql}"));
        assert_eq!(told.unwrap_err().to_string(), run, "{sql}");
    }
    let found = shop.query_with(
        "EXPLAIN QUERY PLAN SELECT * FROM orders WHERE id = ?",
        params![1],
    );
    let detail = "SEARCH orders USING PRIMARY KEY (id = ?)".to_string();
    assert_eq!(found.unwrap().rows[0][2], Some(DataType::Text(detail)));

    shop.begin().unwrap();
    for sql in [
        "CREATE TABLE t (a INT PRIMARY KEY, b INT)",
        "INSERT INTO t VALUES (1, 0), (2, 5)",
        "CREATE VIEW fails AS SELECT a, 1 / b AS x FROM t",
    ] {
        shop.execute(sql).unwrap();
    }
    assert_eq!(
        steps(&shop, "SELECT * FROM fails WHERE a = 1"),
        ["0: SCAN VIEW fails", "1: SCAN t"]
    );
    assert!(shop.query("SELECT * FROM fails").is_err());
    assert_eq!(
        steps(&shop, "SELECT * FROM t WHERE a = 2"),
        ["0: SEARCH t USING PRIMARY KEY (a = ?)"]
    );
    shop.rollback().unwrap();
    let gone = shop.query("EXPLAIN QUERY PLAN SELECT * FROM t");
    assert!(gone.unwrap_err().to_string().contains("'t'"));
}

/// A full-text index and a vector index are named when they are what is
/// read, and a vector index is not when the rows without a vector, which it
/// does not have, come first.
#[test]
fn an_index_of_words_or_of_vectors_is_told_when_it_is_read() {
    let mut db = Database::in_memory().connect();
    for sql in [
        "CREATE TABLE articles (id INTEGER PRIMARY KEY, body TEXT NOT NULL)",
        "INSERT INTO articles VALUES (1, 'Rust embedded database'), (2, 'Python tutorial'), \
         (3, 'Rust systems programming')",
        "CREATE FULLTEXT INDEX articles_body ON articles (body)",
        "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT, emb VECTOR(3))",
        "INSERT INTO items VALUES (1, 'north', VEC('[1.0, 0.0, 0.0]')), \
         (2, 'east', VEC('[0.0, 1.0, 0.0]')), (3, 'ne', VEC('[0.7, 0.7, 0.0]'))",
        "CREATE VECTOR INDEX items_emb ON items (emb) USING cosine",
    ] {
        db.execute(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    }
    let words = "SELECT id FROM articles WHERE FTS_MATCH(body, 'rust database')";
    assert_eq!(way(&db, words), "FullTextIndexScan");
    assert_eq!(
        steps(&db, words),
        ["0: SEARCH articles USING FULLTEXT INDEX articles_body"]
    );
    let nearest = "SELECT label FROM items \
                   ORDER BY VEC_COSINE_DISTANCE(emb, VEC('[0.95, 0.05, 0.0]')) ASC LIMIT 2";
    assert_eq!(way(&db, nearest), "VectorKnnScan");
    assert_eq!(
        steps(&db, nearest),
        ["0: SEARCH items USING VECTOR INDEX items_emb, FOR THE NEAREST ROWS"]
    );
    let first = db.query(nearest).unwrap().rows;
    db.execute("INSERT INTO items VALUES (4, 'none', NULL)")
        .unwrap();
    assert_eq!(way(&db, nearest), "VectorKnnScan");
    assert_eq!(
        steps(&db, nearest),
        ["0: SCAN items", "0: SORT FOR ORDER BY"]
    );
    assert_ne!(db.query(nearest).unwrap().rows, first);
}
