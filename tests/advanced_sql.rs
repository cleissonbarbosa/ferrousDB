//! Integration tests for P1.2 Advanced SQL:
//! - CTEs (`WITH` and `WITH RECURSIVE`)
//! - Set operations (`UNION`, `UNION ALL`, `INTERSECT`, `EXCEPT`)
//! - Subqueries (`FROM (SELECT ...)`, `IN (SELECT ...)`, `EXISTS`, scalar)
//! - `RIGHT JOIN` and `FULL OUTER JOIN`
//! - Window functions (`ROW_NUMBER`, `RANK`, `DENSE_RANK`, `LAG`, `LEAD`,
//!   `FIRST_VALUE`, `LAST_VALUE`, and window aggregates `SUM`/`COUNT`/`AVG`/`MIN`/`MAX`).

use ferrous_db::{DataType, Database};

fn rows(db: &Database, sql: &str) -> Vec<Vec<Option<DataType>>> {
    db.connect().query(sql).unwrap().rows
}

fn ints(db: &Database, sql: &str) -> Vec<i64> {
    rows(db, sql)
        .into_iter()
        .map(|r| match r[0] {
            Some(DataType::Integer(n)) => n,
            ref other => panic!("expected int, got {other:?}"),
        })
        .collect()
}

#[test]
fn ctes_and_recursive_ctes() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE sales (dept TEXT, amount INT)")
        .unwrap();
    conn.execute("INSERT INTO sales VALUES ('eng', 100), ('eng', 250), ('ops', 80), ('hr', 40)")
        .unwrap();

    // Chained CTEs
    let rs = conn
        .query(
            "WITH dept_totals (d, total) AS ( \
                SELECT dept, SUM(amount) FROM sales GROUP BY dept \
             ), big AS ( \
                SELECT d, total FROM dept_totals WHERE total >= 80 \
             ) \
             SELECT d, total FROM big ORDER BY total DESC",
        )
        .unwrap();
    assert_eq!(
        rs.rows,
        vec![
            vec![
                Some(DataType::Text("eng".into())),
                Some(DataType::Integer(350))
            ],
            vec![
                Some(DataType::Text("ops".into())),
                Some(DataType::Integer(80))
            ],
        ]
    );

    // Recursive CTE generating 1..=6
    let seq = ints(
        &db,
        "WITH RECURSIVE cnt (x) AS ( \
            SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 6 \
         ) SELECT x FROM cnt ORDER BY x",
    );
    assert_eq!(seq, vec![1, 2, 3, 4, 5, 6]);
}

#[test]
fn set_operations_union_intersect_except() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE a (n INT)").unwrap();
    conn.execute("CREATE TABLE b (n INT)").unwrap();
    conn.execute("INSERT INTO a VALUES (1), (2), (2), (3)")
        .unwrap();
    conn.execute("INSERT INTO b VALUES (2), (3), (4)").unwrap();

    assert_eq!(
        ints(&db, "SELECT n FROM a UNION SELECT n FROM b ORDER BY n"),
        vec![1, 2, 3, 4]
    );
    assert_eq!(
        ints(&db, "SELECT n FROM a UNION ALL SELECT n FROM b ORDER BY n"),
        vec![1, 2, 2, 2, 3, 3, 4]
    );
    assert_eq!(
        ints(&db, "SELECT n FROM a INTERSECT SELECT n FROM b ORDER BY n"),
        vec![2, 3]
    );
    assert_eq!(
        ints(&db, "SELECT n FROM a EXCEPT SELECT n FROM b ORDER BY n"),
        vec![1]
    );
    // Outer LIMIT / OFFSET
    assert_eq!(
        ints(
            &db,
            "SELECT n FROM a UNION SELECT n FROM b ORDER BY n DESC LIMIT 2 OFFSET 1"
        ),
        vec![3, 2]
    );
}

#[test]
fn a_nested_query_does_not_replace_another_table_of_the_same_statement() {
    let mut conn = Database::in_memory().connect();
    conn.execute("CREATE TABLE __ferrous_part_0 (id INTEGER)")
        .unwrap();
    conn.execute("INSERT INTO __ferrous_part_0 VALUES (999)")
        .unwrap();
    for (sql, expected) in [
        (
            "SELECT d.id, e.id FROM (SELECT (SELECT 10) AS id LIMIT 1) d \
             CROSS JOIN (SELECT id FROM (SELECT 30 AS id LIMIT 1) w LIMIT 1) e",
            [10, 30],
        ),
        (
            "SELECT d.id, t.id FROM (SELECT 10 AS id LIMIT 1) d \
             CROSS JOIN __ferrous_part_0 t",
            [10, 999],
        ),
    ] {
        for _ in 0..3 {
            let found = conn.query(sql).unwrap();
            assert_eq!(
                found.rows,
                [expected.map(|n| Some(DataType::Integer(n)))],
                "{sql}"
            );
        }
    }
}

#[test]
fn subqueries_derived_in_exists_and_scalar() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE users (id INT PRIMARY KEY, name TEXT)")
        .unwrap();
    conn.execute("CREATE TABLE orders (id INT PRIMARY KEY, user_id INT, amount INT)")
        .unwrap();
    conn.execute("INSERT INTO users VALUES (1, 'Ada'), (2, 'Grace'), (3, 'Linus')")
        .unwrap();
    conn.execute("INSERT INTO orders VALUES (10, 1, 50), (11, 1, 70), (12, 3, 200)")
        .unwrap();

    // Derived table in FROM
    let rs = conn
        .query(
            "SELECT sub.user_id, sub.tot \
             FROM (SELECT user_id, SUM(amount) AS tot FROM orders GROUP BY user_id) AS sub \
             WHERE sub.tot > 100 ORDER BY sub.user_id",
        )
        .unwrap();
    assert_eq!(
        rs.rows,
        vec![
            vec![Some(DataType::Integer(1)), Some(DataType::Integer(120))],
            vec![Some(DataType::Integer(3)), Some(DataType::Integer(200))],
        ]
    );

    // IN (SELECT ...) and NOT IN (SELECT ...)
    assert_eq!(
        ints(
            &db,
            "SELECT id FROM users WHERE id IN (SELECT user_id FROM orders) ORDER BY id"
        ),
        vec![1, 3]
    );
    assert_eq!(
        ints(
            &db,
            "SELECT id FROM users WHERE id NOT IN (SELECT user_id FROM orders) ORDER BY id"
        ),
        vec![2]
    );

    // EXISTS / NOT EXISTS
    assert_eq!(
        ints(
            &db,
            "SELECT id FROM users WHERE EXISTS (SELECT 1 FROM orders WHERE amount > 150) ORDER BY id"
        ),
        vec![1, 2, 3]
    );
    assert_eq!(
        ints(
            &db,
            "SELECT id FROM users WHERE EXISTS (SELECT 1 FROM orders WHERE amount > 999)"
        ),
        Vec::<i64>::new()
    );

    // Scalar subquery in WHERE and SELECT
    assert_eq!(
        ints(
            &db,
            "SELECT id FROM orders WHERE amount > (SELECT AVG(amount) FROM orders) ORDER BY id"
        ),
        vec![12]
    );
    let max_rs = conn
        .query("SELECT id, (SELECT MAX(amount) FROM orders) AS top FROM users WHERE id = 1")
        .unwrap();
    assert_eq!(
        max_rs.rows,
        vec![vec![
            Some(DataType::Integer(1)),
            Some(DataType::Integer(200))
        ]]
    );
}

#[test]
fn right_and_full_outer_joins() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE l (id INT, lv TEXT)").unwrap();
    conn.execute("CREATE TABLE r (id INT, rv TEXT)").unwrap();
    conn.execute("INSERT INTO l VALUES (1, 'L1'), (2, 'L2')")
        .unwrap();
    conn.execute("INSERT INTO r VALUES (2, 'R2'), (3, 'R3')")
        .unwrap();

    let right_rs = conn
        .query("SELECT l.lv, r.rv FROM l RIGHT JOIN r ON l.id = r.id ORDER BY r.rv")
        .unwrap();
    assert_eq!(
        right_rs.rows,
        vec![
            vec![
                Some(DataType::Text("L2".into())),
                Some(DataType::Text("R2".into()))
            ],
            vec![None, Some(DataType::Text("R3".into()))],
        ]
    );

    let full_rs = conn
        .query("SELECT l.lv, r.rv FROM l FULL OUTER JOIN r ON l.id = r.id ORDER BY l.lv NULLS LAST, r.rv")
        .unwrap();
    assert_eq!(
        full_rs.rows,
        vec![
            vec![Some(DataType::Text("L1".into())), None],
            vec![
                Some(DataType::Text("L2".into())),
                Some(DataType::Text("R2".into()))
            ],
            vec![None, Some(DataType::Text("R3".into()))],
        ]
    );
}

#[test]
fn window_functions_ranking_offset_and_running_aggregates() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE emp (dept TEXT, name TEXT, salary INT)")
        .unwrap();
    conn.execute(
        "INSERT INTO emp VALUES \
         ('eng', 'A', 100), ('eng', 'B', 100), ('eng', 'C', 150), \
         ('ops', 'D', 80), ('ops', 'E', 120)",
    )
    .unwrap();

    let rs = conn
        .query(
            "SELECT dept, name, salary, \
                ROW_NUMBER() OVER (PARTITION BY dept ORDER BY salary DESC, name ASC) AS rn, \
                RANK() OVER (PARTITION BY dept ORDER BY salary DESC) AS rnk, \
                DENSE_RANK() OVER (PARTITION BY dept ORDER BY salary DESC) AS drnk, \
                SUM(salary) OVER (PARTITION BY dept ORDER BY salary ASC) AS running_sum, \
                LAG(name, 1, 'none') OVER (PARTITION BY dept ORDER BY salary DESC, name ASC) AS prev_name \
             FROM emp \
             ORDER BY dept ASC, rn ASC",
        )
        .unwrap();

    assert_eq!(
        rs.rows,
        vec![
            vec![
                Some(DataType::Text("eng".into())),
                Some(DataType::Text("C".into())),
                Some(DataType::Integer(150)),
                Some(DataType::Integer(1)),
                Some(DataType::Integer(1)),
                Some(DataType::Integer(1)),
                Some(DataType::Integer(350)),
                Some(DataType::Text("none".into())),
            ],
            vec![
                Some(DataType::Text("eng".into())),
                Some(DataType::Text("A".into())),
                Some(DataType::Integer(100)),
                Some(DataType::Integer(2)),
                Some(DataType::Integer(2)),
                Some(DataType::Integer(2)),
                Some(DataType::Integer(200)),
                Some(DataType::Text("C".into())),
            ],
            vec![
                Some(DataType::Text("eng".into())),
                Some(DataType::Text("B".into())),
                Some(DataType::Integer(100)),
                Some(DataType::Integer(3)),
                Some(DataType::Integer(2)),
                Some(DataType::Integer(2)),
                Some(DataType::Integer(200)),
                Some(DataType::Text("A".into())),
            ],
            vec![
                Some(DataType::Text("ops".into())),
                Some(DataType::Text("E".into())),
                Some(DataType::Integer(120)),
                Some(DataType::Integer(1)),
                Some(DataType::Integer(1)),
                Some(DataType::Integer(1)),
                Some(DataType::Integer(200)),
                Some(DataType::Text("none".into())),
            ],
            vec![
                Some(DataType::Text("ops".into())),
                Some(DataType::Text("D".into())),
                Some(DataType::Integer(80)),
                Some(DataType::Integer(2)),
                Some(DataType::Integer(2)),
                Some(DataType::Integer(2)),
                Some(DataType::Integer(80)),
                Some(DataType::Text("E".into())),
            ],
        ]
    );
}

#[test]
fn a_recursive_with_has_all_its_rows_however_many_steps_it_takes() {
    let db = Database::in_memory();
    // It once stopped after 10,000 steps, and gave the rows it had by then.
    assert_eq!(
        rows(
            &db,
            "WITH RECURSIVE seq (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 25000) \
             SELECT COUNT(*), MIN(n), MAX(n), SUM(n) FROM seq",
        ),
        [[
            Some(DataType::Integer(25_000)),
            Some(DataType::Integer(1)),
            Some(DataType::Integer(25_000)),
            Some(DataType::Integer(312_512_500)),
        ]]
    );
    // A step that makes several rows from each, and UNION, which leaves out
    // the ones it has.
    assert_eq!(
        ints(
            &db,
            "WITH RECURSIVE reach (n) AS ( \
                SELECT 1 UNION \
                SELECT reach.n * step.k FROM reach \
                CROSS JOIN (SELECT 2 AS k UNION ALL SELECT 3) AS step WHERE reach.n < 20 \
             ) SELECT n FROM reach ORDER BY n",
        ),
        [1, 2, 3, 4, 6, 8, 9, 12, 16, 18, 24, 27, 32, 36, 48, 54]
    );
    // Only the last SELECT reads the table itself, as SQLite has it for these.
    let error = db
        .connect()
        .query(
            "WITH RECURSIVE reach (n) AS ( \
                SELECT 1 UNION \
                SELECT n * 2 FROM reach WHERE n < 20 UNION ALL SELECT n + 3 FROM reach WHERE n < 6 \
             ) SELECT n FROM reach",
        )
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("Recursive WITH 'reach' reads itself before its last UNION"),
        "{error}"
    );
}

#[test]
fn a_with_is_recursive_by_what_it_reads_and_not_by_the_word() {
    let db = Database::in_memory();
    // SQLite does not ask for RECURSIVE either.
    assert_eq!(
        ints(
            &db,
            "WITH seq (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 4), \
                  twice (n) AS (SELECT n * 2 FROM seq) \
             SELECT n FROM twice ORDER BY n",
        ),
        [2, 4, 6, 8]
    );
    // And with the word, a UNION that does not read its own table is run once.
    assert_eq!(
        ints(
            &db,
            "WITH RECURSIVE pair (n) AS (SELECT 1 UNION ALL SELECT 2) SELECT n FROM pair",
        ),
        [1, 2]
    );
    let mut conn = db.connect();
    conn.execute("CREATE TABLE seq (n INT)").unwrap();
    conn.execute("INSERT INTO seq VALUES (7)").unwrap();
    // The table of the WITH hides the one of the database, in its own SELECT too.
    assert_eq!(
        ints(
            &db,
            "WITH seq (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 3) \
             SELECT n FROM seq ORDER BY n",
        ),
        [1, 2, 3]
    );
    assert_eq!(ints(&db, "SELECT n FROM seq"), [7]);
}

/// The second of two tables of one name would take the place of the first.
#[test]
fn a_with_has_one_table_of_each_name() {
    let db = Database::in_memory();
    for sql in [
        "WITH w AS (SELECT 1 AS n), w AS (SELECT 2 AS n) SELECT n FROM w",
        "WITH w AS (SELECT 1 AS n), other AS (SELECT 3 AS n), W AS (SELECT 2 AS n) SELECT n FROM w",
        "SELECT n FROM (WITH w AS (SELECT 1 AS n), w AS (SELECT 2 AS n) SELECT n FROM w) AS s",
    ] {
        let error = db.connect().query(sql).unwrap_err().to_string();
        assert!(
            error.contains("WITH has two tables named"),
            "{sql}: {error}"
        );
    }
    // One of an inner query can have the name of one outside it.
    assert_eq!(
        ints(
            &db,
            "WITH w AS (SELECT 1 AS n) \
             SELECT n FROM (WITH w AS (SELECT 2 AS n) SELECT n FROM w) AS s",
        ),
        [2]
    );
}

#[test]
fn a_limit_ends_a_recursive_with() {
    let db = Database::in_memory();
    assert_eq!(
        ints(
            &db,
            "WITH RECURSIVE seq (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq LIMIT 5) \
             SELECT n FROM seq",
        ),
        [1, 2, 3, 4, 5]
    );
    assert_eq!(
        ints(
            &db,
            "WITH RECURSIVE seq (n) AS ( \
                SELECT 1 UNION ALL SELECT n + 1 FROM seq LIMIT 3 OFFSET 2 \
             ) SELECT n FROM seq",
        ),
        [3, 4, 5]
    );
    assert_eq!(
        ints(
            &db,
            "WITH RECURSIVE seq (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq LIMIT 0) \
             SELECT COUNT(*) FROM seq",
        ),
        [0]
    );
}

#[test]
fn values_are_a_query_in_a_with_in_from_and_beside_a_union() {
    let db = Database::in_memory();
    let conn = db.connect();
    let text = |value: &str| Some(DataType::Text(value.into()));
    let int = |value: i64| Some(DataType::Integer(value));

    // Its columns have the names SQLite gives them, or the ones of the WITH.
    let named = conn
        .query("WITH pairs AS (VALUES (1, 'a'), (2, 'b')) SELECT * FROM pairs")
        .unwrap();
    assert_eq!(named.columns, ["column1", "column2"]);
    assert_eq!(named.rows, [[int(1), text("a")], [int(2), text("b")]]);
    let renamed = conn
        .query(
            "WITH pairs (id, tag) AS (VALUES (1, 'a'), (2, 'b')) \
             SELECT tag, id + 1 AS next FROM pairs WHERE id > 1",
        )
        .unwrap();
    assert_eq!(renamed.columns, ["tag", "next"]);
    assert_eq!(renamed.rows, [[text("b"), int(3)]]);

    assert_eq!(
        rows(
            &db,
            "SELECT v.column2, v.column1 * 10 FROM (VALUES (1, 'a'), (2, 'b')) AS v \
             ORDER BY v.column1 DESC",
        ),
        [[text("b"), int(20)], [text("a"), int(10)]]
    );
    assert_eq!(
        ints(
            &db,
            "SELECT 1 UNION ALL VALUES (2), (1 + 2) UNION ALL SELECT 4"
        ),
        [1, 2, 3, 4]
    );
    assert_eq!(
        ints(
            &db,
            "WITH RECURSIVE seq (n) AS (VALUES (1) UNION ALL SELECT n + 1 FROM seq WHERE n < 3) \
             SELECT n FROM seq",
        ),
        [1, 2, 3]
    );

    for (sql, message) in [
        (
            "WITH pairs AS (VALUES (1, 2), (3)) SELECT * FROM pairs",
            "Every row of VALUES needs as many values as the first, which has 2: one has 1",
        ),
        (
            "WITH pairs (a) AS (VALUES (1, 2)) SELECT * FROM pairs",
            "specifies 1 column(s), but query returns 2",
        ),
        ("SELECT 1 UNION ALL VALUES (1, 2)", "matching column counts"),
    ] {
        let error = conn.query(sql).unwrap_err().to_string();
        assert!(error.contains(message), "{sql}: {error}");
    }
}

#[test]
fn a_with_before_an_insert_reads_the_open_transaction_and_is_undone_with_it() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL)")
        .unwrap();
    conn.execute("CREATE TABLE copies (id INTEGER PRIMARY KEY, label TEXT NOT NULL)")
        .unwrap();

    conn.execute("BEGIN").unwrap();
    conn.execute(
        "WITH RECURSIVE seq (n) AS (VALUES (1) UNION ALL SELECT n + 1 FROM seq WHERE n < 300) \
         INSERT INTO items SELECT n, 'item ' || CAST(n AS TEXT) FROM seq",
    )
    .unwrap();
    // The rows that the transaction has not committed are what it reads.
    conn.execute(
        "WITH slots (n) AS (VALUES (0), (1000)), \
              odd AS (SELECT id, label FROM items WHERE id % 2 = 1) \
         INSERT INTO copies (label, id) \
         SELECT odd.label, odd.id + slots.n FROM odd CROSS JOIN slots",
    )
    .unwrap();
    assert_eq!(
        conn.query("SELECT COUNT(*), MIN(id), MAX(id) FROM copies")
            .unwrap()
            .rows,
        [[
            Some(DataType::Integer(300)),
            Some(DataType::Integer(1)),
            Some(DataType::Integer(1299)),
        ]]
    );

    // One row of many breaks the key, and none of them stays.
    let error = conn
        .execute(
            "WITH more (n) AS (VALUES (2000), (2001), (1299)) \
             INSERT INTO copies SELECT n, 'more' FROM more",
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("PRIMARY KEY"), "{error}");
    assert_eq!(
        conn.query("SELECT COUNT(*) FROM copies WHERE id >= 2000")
            .unwrap()
            .rows,
        [[Some(DataType::Integer(0))]]
    );

    conn.execute("ROLLBACK").unwrap();
    assert_eq!(ints(&db, "SELECT COUNT(*) FROM items"), [0]);
    assert_eq!(ints(&db, "SELECT COUNT(*) FROM copies"), [0]);

    // Outside of a transaction it is one of its own.
    conn.execute_with(
        "WITH seq (n) AS (SELECT ? UNION ALL SELECT n + 1 FROM seq WHERE n < ?) \
         INSERT INTO items SELECT n, ? FROM seq",
        ferrous_db::params![5, 8, "kept"],
    )
    .unwrap();
    assert_eq!(ints(&db, "SELECT id FROM items ORDER BY id"), [5, 6, 7, 8]);
    let prepared = conn
        .prepare("WITH one (n) AS (SELECT ?) INSERT INTO items SELECT n, 'prepared' FROM one")
        .unwrap();
    for id in [20, 21] {
        prepared
            .execute_on(&mut conn, ferrous_db::params![id])
            .unwrap();
    }
    let read = conn
        .prepare("WITH kept AS (SELECT id FROM items WHERE id > ?) SELECT COUNT(*) FROM kept")
        .unwrap();
    assert_eq!(
        read.query_on(&conn, ferrous_db::params![7]).unwrap().rows,
        [[Some(DataType::Integer(3))]]
    );
}

#[test]
fn a_window_beside_a_star_goes_by_the_columns_it_names() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE sales (id INT, region TEXT, amount INT)")
        .unwrap();
    conn.execute(
        "INSERT INTO sales VALUES (1, 'north', 10), (2, 'south', 30), (3, 'north', 20), \
         (4, 'south', 5), (5, 'north', 20)",
    )
    .unwrap();
    // The star gives three columns before the ones the windows are computed
    // from, which were once looked for as if it gave one.
    let ranked = conn
        .query(
            "SELECT *, \
                ROW_NUMBER() OVER (PARTITION BY region ORDER BY amount DESC, id) AS place, \
                SUM(amount) OVER (PARTITION BY region) AS of_region \
             FROM sales ORDER BY region, place",
        )
        .unwrap();
    assert_eq!(
        ranked.columns,
        ["id", "region", "amount", "place", "of_region"]
    );
    let row = |id: i64, region: &str, amount: i64, place: i64, of_region: i64| {
        vec![
            Some(DataType::Integer(id)),
            Some(DataType::Text(region.into())),
            Some(DataType::Integer(amount)),
            Some(DataType::Integer(place)),
            Some(DataType::Integer(of_region)),
        ]
    };
    assert_eq!(
        ranked.rows,
        [
            row(3, "north", 20, 1, 50),
            row(5, "north", 20, 2, 50),
            row(1, "north", 10, 3, 50),
            row(2, "south", 30, 1, 35),
            row(4, "south", 5, 2, 35),
        ]
    );
    // As in the query that showed it: the best of each region, through a WITH.
    assert_eq!(
        ints(
            &db,
            "WITH ranked AS ( \
                SELECT *, ROW_NUMBER() OVER (PARTITION BY region ORDER BY amount DESC, id) AS place \
                FROM sales \
             ) SELECT id FROM ranked WHERE place = 1 ORDER BY id",
        ),
        [2, 3]
    );
}

/// The rows of a query, each as its values with `|` between.
fn shown(db: &Database, sql: &str) -> Vec<String> {
    let cell = |value: &Option<DataType>| match value {
        None => "NULL".to_string(),
        Some(DataType::Integer(integer)) => integer.to_string(),
        Some(DataType::Real(real)) => format!("{:?}", real.get()),
        Some(DataType::Text(text)) => text.clone(),
        Some(DataType::Boolean(boolean)) => boolean.to_string(),
        Some(DataType::Blob(_)) => "blob".to_string(),
    };
    let row = |row: &Vec<Option<DataType>>| row.iter().map(cell).collect::<Vec<_>>().join("|");
    rows(db, sql).iter().map(row).collect()
}

/// Why a query is refused.
fn refused(db: &Database, sql: &str) -> String {
    match db.connect().query(sql) {
        Ok(found) => panic!("{sql} gave {:?}", found.rows),
        Err(error) => error.to_string(),
    }
}

/// Two small tables: `t` of two groups of two rows, and `u` that names the
/// groups. `e` is `t` without rows.
fn windowed() -> Database {
    let db = Database::in_memory();
    let mut conn = db.connect();
    for sql in [
        "CREATE TABLE t (a INT, b INT, c TEXT, d REAL)",
        "INSERT INTO t VALUES (1, 10, 'x', 1.5), (1, 20, 'y', 2.5), (2, 30, 'z', NULL), \
         (2, 40, 'w', 4.0)",
        "CREATE TABLE e (a INT, b INT, c TEXT, d REAL)",
        "CREATE TABLE u (a INT, name TEXT)",
        "INSERT INTO u VALUES (1, 'one'), (2, 'two')",
    ] {
        conn.execute(sql).unwrap();
    }
    db
}

#[test]
fn a_window_function_is_computed_inside_an_expression() {
    let db = windowed();
    // What SQLite gives for each, which was refused: only a window function
    // with nothing around it was read.
    for (sql, rows) in [
        (
            "SELECT a, ROUND(AVG(d) OVER (PARTITION BY a), 1) AS mean FROM t ORDER BY a",
            vec!["1|2.0", "1|2.0", "2|4.0", "2|4.0"],
        ),
        (
            "SELECT b, ROUND(AVG(d) OVER (ORDER BY b ROWS BETWEEN 1 PRECEDING AND CURRENT ROW), \
             2) AS moving FROM t ORDER BY b",
            vec!["10|1.5", "20|2.0", "30|2.5", "40|4.0"],
        ),
        (
            "SELECT b, b - LAG(b) OVER (ORDER BY b) AS more FROM t ORDER BY b",
            vec!["10|NULL", "20|10", "30|10", "40|10"],
        ),
        (
            "SELECT b, -ROW_NUMBER() OVER (ORDER BY b) AS place, \
             NOT (ROW_NUMBER() OVER (ORDER BY b) > 2) AS first, \
             CAST(AVG(b) OVER () AS INTEGER) AS mean FROM t ORDER BY b",
            vec![
                "10|-1|true|25",
                "20|-2|true|25",
                "30|-3|false|25",
                "40|-4|false|25",
            ],
        ),
        (
            "SELECT b, ROW_NUMBER() OVER (ORDER BY b) BETWEEN 2 AND 3 AS inside, \
             ROW_NUMBER() OVER (ORDER BY b) IN (1, 4) AS ends, \
             COALESCE(LAG(c) OVER (ORDER BY b), '-') AS before FROM t ORDER BY b",
            vec![
                "10|false|true|-",
                "20|true|false|x",
                "30|true|false|y",
                "40|false|true|z",
            ],
        ),
        (
            "SELECT b, MAX(b, LAG(b, 1, 99) OVER (ORDER BY b)) AS most, \
             ABS(b - AVG(b) OVER ()) AS away, TRIM(LAG(c) OVER (ORDER BY b)) AS before \
             FROM t ORDER BY b",
            vec![
                "10|99|15.0|NULL",
                "20|20|5.0|x",
                "30|30|5.0|y",
                "40|40|15.0|z",
            ],
        ),
        // The same window function twice, and two that differ by a letter.
        (
            "SELECT b + ROW_NUMBER() OVER (ORDER BY b) + ROW_NUMBER() OVER (ORDER BY b) AS two, \
             LAG(c, 1, 'a') OVER (ORDER BY b) || LAG(c, 1, 'A') OVER (ORDER BY b) AS both \
             FROM t ORDER BY two",
            vec!["12|aA", "24|xx", "36|yy", "48|zz"],
        ),
        // Of the rows of each group, beside the aggregates of the group.
        (
            "SELECT a, SUM(b) AS total, ROUND(100.0 * SUM(b) / SUM(SUM(b)) OVER (), 1) AS share, \
             RANK() OVER (ORDER BY SUM(b) DESC) AS place FROM t GROUP BY a ORDER BY a",
            vec!["1|30|30.0|2", "2|70|70.0|1"],
        ),
        (
            "SELECT a + 1 AS n, (a + 1) * ROW_NUMBER() OVER (ORDER BY a + 1) AS m FROM t \
             GROUP BY a + 1 ORDER BY n",
            vec!["2|2", "3|6"],
        ),
        // Of a join, in a subquery in FROM and in a WITH, beside a subquery.
        (
            "SELECT u.name, t.b, ROUND(100.0 * t.b / SUM(t.b) OVER (PARTITION BY u.name), 1) \
             AS share FROM t JOIN u ON u.a = t.a ORDER BY t.b",
            vec!["one|10|33.3", "one|20|66.7", "two|30|42.9", "two|40|57.1"],
        ),
        (
            "SELECT name, n FROM (SELECT u.name, 10 * ROW_NUMBER() OVER (ORDER BY t.b DESC) AS n \
             FROM t JOIN u ON u.a = t.a) ORDER BY n LIMIT 2",
            vec!["two|10", "two|20"],
        ),
        (
            "WITH steps AS (SELECT a, b - LAG(b, 1, 0) OVER (PARTITION BY a ORDER BY b) AS step \
             FROM t) SELECT a, SUM(step) FROM steps GROUP BY a ORDER BY a",
            vec!["1|20", "2|40"],
        ),
        (
            "SELECT (SELECT MAX(b) FROM t) - b + ROW_NUMBER() OVER (ORDER BY b) AS left FROM t \
             ORDER BY left DESC",
            vec!["31", "22", "13", "4"],
        ),
        (
            "SELECT DISTINCT a, a * 10 + COUNT(*) OVER (PARTITION BY a) AS n FROM t \
             ORDER BY n DESC LIMIT 1",
            vec!["2|22"],
        ),
        // Of no rows there is none, with the names all the same.
        ("SELECT b - LAG(b) OVER (ORDER BY b) AS more FROM e", vec![]),
    ] {
        assert_eq!(shown(&db, sql), rows, "{sql}");
    }

    // What is around a window function is computed for the rows it is written
    // for, and no other: the first row would divide by nothing.
    assert_eq!(
        shown(
            &db,
            "SELECT CASE WHEN ROW_NUMBER() OVER (ORDER BY b) > 1 THEN 100 / (b - 10) ELSE 0 END \
             AS safe FROM t ORDER BY safe"
        ),
        ["0", "3", "5", "10"]
    );
    let failed = refused(
        &db,
        "SELECT 100 / (b - 10) + ROW_NUMBER() OVER (ORDER BY b) FROM t",
    );
    assert!(failed.contains("divides by zero"), "{failed}");
}

#[test]
fn what_a_window_function_gives_has_its_type_whatever_the_rows_are() {
    let db = windowed();
    // A number is not joined to text, be there rows or none, and be what the
    // window function gives for them NULL or not.
    for sql in [
        "SELECT c || ROW_NUMBER() OVER (ORDER BY b) FROM t",
        "SELECT c || ROW_NUMBER() OVER (ORDER BY b) FROM e",
        "SELECT c || LAG(b) OVER (ORDER BY b) FROM t WHERE b = 10",
        "SELECT c || SUM(b) OVER (ORDER BY b) FROM e",
    ] {
        let why = refused(&db, sql);
        assert!(why.contains("|| takes TEXT"), "{sql}: {why}");
        assert!(
            why.contains("OVER (ORDER BY b)") && why.contains("is INTEGER"),
            "{sql}: {why}"
        );
    }
    assert_eq!(
        shown(
            &db,
            "SELECT c || CAST(ROW_NUMBER() OVER (ORDER BY b) AS TEXT) FROM t ORDER BY 1"
        ),
        ["w4", "x1", "y2", "z3"]
    );

    // Alone, a LAG may give what it is told to where there is no row before.
    assert_eq!(
        shown(
            &db,
            "SELECT LAG(b, 1, 'none') OVER (ORDER BY b) FROM t WHERE b < 30"
        ),
        ["none", "10"]
    );
    // Inside an expression it has one type.
    let mixed = refused(
        &db,
        "SELECT COALESCE(LAG(b, 1, 'none') OVER (ORDER BY b), 0) FROM t",
    );
    assert!(mixed.contains("gives TEXT and INTEGER values"), "{mixed}");
    assert_eq!(
        shown(
            &db,
            "SELECT LAG(CAST(b AS TEXT), 1, 'none') OVER (ORDER BY b) || '!' FROM t WHERE b < 30"
        ),
        ["none!", "10!"]
    );
}

#[test]
fn a_column_beside_a_window_function_is_the_one_that_is_written() {
    let db = windowed();
    // A column after a window function once showed the one after it.
    assert_eq!(
        shown(
            &db,
            "SELECT a, ROW_NUMBER() OVER (PARTITION BY a ORDER BY b) AS r, b, c FROM t ORDER BY b"
        ),
        ["1|1|10|x", "1|2|20|y", "2|1|30|z", "2|2|40|w"]
    );
    let after_star = db
        .connect()
        .query(
            "SELECT *, ROW_NUMBER() OVER (PARTITION BY a ORDER BY b DESC) AS r, b * 2 AS twice, c \
             FROM t ORDER BY twice",
        )
        .unwrap();
    assert_eq!(after_star.columns, ["a", "b", "c", "d", "r", "twice", "c"]);
    assert_eq!(
        shown(
            &db,
            "SELECT *, ROW_NUMBER() OVER (PARTITION BY a ORDER BY b DESC) AS r, b * 2 AS twice, c \
             FROM t ORDER BY twice"
        ),
        [
            "1|10|x|1.5|2|20|x",
            "1|20|y|2.5|1|40|y",
            "2|30|z|NULL|2|60|z",
            "2|40|w|4.0|1|80|w"
        ]
    );

    // `*` twice, and that of each table of a join.
    assert_eq!(
        shown(
            &db,
            "SELECT *, *, ROW_NUMBER() OVER (ORDER BY b DESC) AS r FROM t WHERE b > 20 ORDER BY r"
        ),
        ["2|40|w|4.0|2|40|w|4.0|1", "2|30|z|NULL|2|30|z|NULL|2"]
    );
    assert_eq!(
        shown(
            &db,
            "SELECT u.*, t.*, 0 + ROW_NUMBER() OVER (ORDER BY t.b) AS r FROM t JOIN u ON u.a = t.a \
             WHERE t.b < 30 ORDER BY r"
        ),
        ["1|one|1|10|x|1.5|1", "1|one|1|20|y|2.5|2"]
    );

    // A column has the name it has without a window function beside it.
    let named = db
        .connect()
        .query("SELECT t.b, t.b + 1, ROW_NUMBER() OVER (ORDER BY t.b) FROM t ORDER BY t.b")
        .unwrap();
    let plain = db.connect().query("SELECT t.b, t.b + 1 FROM t").unwrap();
    assert_eq!(named.columns[..2], plain.columns[..]);
    assert_eq!(named.columns[2], "ROW_NUMBER() OVER (ORDER BY t.b)");
}

#[test]
fn a_window_function_is_given_nothing_that_it_would_not_look_at() {
    let db = windowed();
    // FILTER leaves rows out of what an aggregate is computed on.
    assert_eq!(
        shown(
            &db,
            "SELECT b, COUNT(*) FILTER (WHERE b > 10) OVER () AS n, \
             SUM(b) FILTER (WHERE c <> 'x') OVER (PARTITION BY a) AS s, \
             MIN(d) FILTER (WHERE d > 2) OVER () AS least FROM t ORDER BY b"
        ),
        ["10|3|20|2.5", "20|3|20|2.5", "30|3|70|2.5", "40|3|70|2.5"]
    );
    // What was read and then left out is refused, as it is in SQLite.
    for (sql, why) in [
        (
            "SELECT SUM(DISTINCT a) OVER () FROM t",
            "SELECT does not support DISTINCT in a window function",
        ),
        (
            "SELECT ROW_NUMBER() FILTER (WHERE b > 10) OVER () FROM t",
            "ROW_NUMBER is not an aggregate, and FILTER is only for aggregates",
        ),
        (
            "SELECT ROW_NUMBER(b) OVER () FROM t",
            "The window function ROW_NUMBER takes no value, not 1",
        ),
        (
            "SELECT SUM(a, b) OVER () FROM t",
            "The window function SUM takes 1 value, not 2",
        ),
        (
            "SELECT LAG(b, 1, 0, 9) OVER (ORDER BY b) FROM t",
            "The window function LAG takes at most 3 values, not 4",
        ),
        (
            "SELECT SUM(ROW_NUMBER() OVER ()) OVER () FROM t",
            "The window function SUM(ROW_NUMBER() OVER ()) OVER () is computed on another window \
             function",
        ),
        (
            "SELECT 1 + SUM(1 + ROW_NUMBER() OVER ()) FROM t GROUP BY a",
            "The aggregate SUM(1 + ROW_NUMBER() OVER ()) is computed on a window function",
        ),
        (
            "SELECT a FROM t WHERE ROW_NUMBER() OVER (ORDER BY b) < 3",
            "The window function ROW_NUMBER() OVER (ORDER BY b) cannot be used here",
        ),
        (
            "SELECT a FROM t GROUP BY a HAVING SUM(b) OVER () > 1",
            "The window function SUM(b) OVER () cannot be used here",
        ),
        (
            "SELECT a, FOO(ROW_NUMBER() OVER ()) FROM t",
            "Unknown function FOO",
        ),
        (
            "SELECT NTILE(2) OVER (ORDER BY b) + 1 FROM t",
            "Unsupported window function: NTILE",
        ),
    ] {
        let refused = refused(&db, sql);
        assert!(refused.contains(why), "{sql}: {refused}");
    }
}

#[test]
fn correlated_subqueries_are_run_once_for_all_the_rows() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    for sql in [
        "CREATE TABLE cust (id INTEGER PRIMARY KEY, name TEXT, active INTEGER, ref INTEGER)",
        "CREATE TABLE ord (id INTEGER PRIMARY KEY, customer_id INTEGER, status TEXT, \
         total INTEGER)",
        "CREATE TABLE pay (id INTEGER PRIMARY KEY, order_id INTEGER, amount INTEGER, status TEXT)",
        "INSERT INTO cust VALUES (1, 'ana', 1, 10), (2, 'bia', 1, NULL), (3, 'caio', 0, 30), \
         (4, 'duda', 1, 40), (5, 'eva', 1, 10)",
        "INSERT INTO ord VALUES (10, 1, 'completed', 100), (11, 1, 'completed', 50), \
         (12, 1, 'open', 70), (20, 2, 'open', 10), (30, 3, 'completed', 500), \
         (40, 4, 'completed', 0), (41, NULL, 'completed', 9)",
        "INSERT INTO pay VALUES (100, 10, 900, 'approved'), (101, 11, 100, 'approved'), \
         (102, 20, 950, 'refused'), (103, 30, 990, 'approved'), (104, 40, 100, 'approved')",
    ] {
        conn.execute(sql).unwrap();
    }
    // What SQLite gives for each.
    for (sql, rows) in [
        (
            "SELECT c.id, c.name, (SELECT COUNT(*) FROM ord o WHERE o.customer_id = c.id \
             AND o.status = 'completed') AS completed FROM cust c WHERE c.active = 1 AND EXISTS \
             (SELECT 1 FROM ord o JOIN pay p ON p.order_id = o.id WHERE o.customer_id = c.id \
             AND p.amount > 500 AND p.status = 'approved') ORDER BY completed DESC, c.id LIMIT 100",
            vec!["1|ana|2"],
        ),
        (
            "SELECT c.id, (SELECT SUM(o.total) FROM ord o WHERE o.customer_id = c.id) AS total, \
             (SELECT MAX(o.total) - MIN(o.total) FROM ord o WHERE c.id = o.customer_id \
             AND o.total > 0) AS spread FROM cust c ORDER BY c.id",
            vec!["1|220|50", "2|10|0", "3|500|0", "4|0|NULL", "5|NULL|NULL"],
        ),
        (
            "SELECT c.name FROM cust c WHERE NOT EXISTS (SELECT * FROM ord o \
             WHERE o.customer_id = c.id AND o.status = 'completed') ORDER BY c.name",
            vec!["bia", "eva"],
        ),
        (
            "SELECT c.id, EXISTS (SELECT 1 FROM ord o WHERE o.customer_id = c.id) AS has, \
             (SELECT COUNT(*) FROM cust) AS everyone FROM cust c ORDER BY c.id",
            vec!["1|true|5", "2|true|5", "3|true|5", "4|true|5", "5|false|5"],
        ),
        (
            "SELECT * FROM cust c WHERE (SELECT COUNT(*) FROM ord o WHERE o.customer_id = c.id) \
             >= 2 OR c.id IN (SELECT customer_id FROM ord WHERE total = 0)",
            vec!["1|ana|1|10", "4|duda|1|40"],
        ),
        (
            "SELECT c.id, (SELECT COUNT(*) FROM ord o WHERE o.total = c.ref) AS by_ref, \
             (SELECT AVG(o.total) FROM ord o WHERE o.customer_id = c.id AND o.id = c.ref) AS two \
             FROM cust c ORDER BY c.id",
            vec!["1|1|100.0", "2|0|NULL", "3|0|500.0", "4|0|0.0", "5|1|NULL"],
        ),
        // And those that are still run for each row.
        (
            "SELECT c.id, (SELECT o.status FROM ord o WHERE o.customer_id = c.id \
             AND o.total = 500) AS status, (SELECT COUNT(*) FROM ord o \
             WHERE o.customer_id > c.id) AS above FROM cust c ORDER BY c.id",
            vec![
                "1|NULL|3",
                "2|NULL|2",
                "3|completed|1",
                "4|NULL|0",
                "5|NULL|0",
            ],
        ),
        (
            "SELECT DISTINCT (SELECT COUNT(*) FROM ord o WHERE o.customer_id = c.id) AS n \
             FROM cust c ORDER BY n",
            vec!["0", "1", "3"],
        ),
    ] {
        assert_eq!(shown(&db, sql), rows, "{sql}");
    }
}

#[test]
fn what_is_refused_beside_a_window_function_or_a_subquery_says_what_is_read() {
    let db = windowed();
    // An ORDER BY of these takes the columns of the result, and names them.
    // It once said that the column was not found, and asked whether its own
    // name was meant.
    for (sql, message) in [
        (
            "SELECT a, ROW_NUMBER() OVER (ORDER BY b) AS n FROM t ORDER BY d",
            "Parse error: ORDER BY d is not a column of the result, which has a, n",
        ),
        (
            "SELECT a, ROW_NUMBER() OVER (ORDER BY b) AS n FROM t ORDER BY n + 1",
            "Parse error: ORDER BY n + 1 is not a column of the result, which has a, n",
        ),
        (
            "SELECT t.a, (SELECT COUNT(*) FROM u WHERE u.a = t.a) AS n FROM t ORDER BY t.b",
            "Parse error: ORDER BY t.b is not a column of the result, which has a, n",
        ),
        (
            "SELECT a FROM t UNION SELECT a FROM u ORDER BY b",
            "Parse error: ORDER BY b is not a column of the result, which has a",
        ),
    ] {
        assert_eq!(refused(&db, sql), message, "{sql}");
    }
    // By its name, with its table or without, and by its place, it is one.
    for (sql, rows) in [
        (
            "SELECT b, ROW_NUMBER() OVER (ORDER BY b) AS n FROM t ORDER BY n DESC LIMIT 2",
            vec!["40|4", "30|3"],
        ),
        (
            "SELECT t.b, (SELECT COUNT(*) FROM u WHERE u.a = t.a) AS n FROM t ORDER BY t.b DESC, 2 \
             LIMIT 1",
            vec!["40|1"],
        ),
    ] {
        assert_eq!(shown(&db, sql), rows, "{sql}");
    }

    // A subquery reads the row around it where the SELECT around has one
    // table and no groups. Elsewhere it once said that `t.a` was not found.
    let around = "Parse error: A subquery reads the row of t around it, which is done only where \
                  the SELECT around it has one table in FROM and no GROUP BY, HAVING or window \
                  function";
    for sql in [
        "SELECT t.a FROM t JOIN u ON u.a = t.a WHERE EXISTS (SELECT 1 FROM e WHERE e.a = t.a)",
        "SELECT t.a, COUNT(*) FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.a = t.a) GROUP BY t.a",
        "SELECT t.a, ROW_NUMBER() OVER (ORDER BY t.b) FROM t \
         WHERE EXISTS (SELECT 1 FROM u WHERE u.a = t.a)",
    ] {
        assert_eq!(refused(&db, sql), around, "{sql}");
    }
    // With the join or the groups first, in a WITH, it is read.
    assert_eq!(
        shown(
            &db,
            "WITH seen AS (SELECT t.a FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.a = t.a)) \
             SELECT a, COUNT(*) FROM seen GROUP BY a ORDER BY a"
        ),
        ["1|2", "2|2"]
    );
}

/// The rows of a query on a database that is in memory and not in pages,
/// each as its values with `|` between.
fn shown_in_memory(db: &ferrous_db::FerrousDB, sql: &str) -> Vec<String> {
    let cell = |value: &Option<DataType>| match value {
        None => "NULL".to_string(),
        Some(DataType::Integer(integer)) => integer.to_string(),
        Some(DataType::Real(real)) => format!("{:?}", real.get()),
        Some(DataType::Text(text)) => text.clone(),
        Some(DataType::Boolean(boolean)) => boolean.to_string(),
        Some(DataType::Blob(_)) => "blob".to_string(),
    };
    let row = |row: &Vec<Option<DataType>>| row.iter().map(cell).collect::<Vec<_>>().join("|");
    db.query(sql).unwrap().rows.iter().map(row).collect()
}

/// Numbers that are the same each time, for rows that no one has to write.
struct Dice(u64);

impl Dice {
    fn below(&mut self, most: u64) -> u64 {
        self.0 = (self.0)
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % most
    }
}

#[test]
fn a_with_named_as_a_table_is_not_looked_up_in_the_indexes_of_the_table() {
    let setup = [
        "CREATE TABLE o (id INTEGER PRIMARY KEY, c INTEGER, s TEXT)",
        "CREATE INDEX o_c ON o (c)",
        "INSERT INTO o VALUES (1, 10, 'a'), (2, 20, 'b'), (3, 10, 'c'), (4, 30, 'd'), (5, 10, 'e')",
    ];
    let paged = Database::in_memory();
    let mut conn = paged.connect();
    let mut in_memory = ferrous_db::FerrousDB::in_memory();
    for sql in setup {
        conn.execute(sql).unwrap();
        in_memory.execute(sql).unwrap();
    }
    // What SQLite gives for each. The first gave no row: the rows of the
    // WITH were looked for where the index of the table has those of `c = 10`.
    for (sql, rows) in [
        (
            "WITH o AS (SELECT id, c, s FROM o WHERE s <> 'a') \
             SELECT id, c, s FROM o WHERE c = 10 ORDER BY id",
            vec!["3|10|c", "5|10|e"],
        ),
        (
            "WITH o AS (SELECT id + 10 AS id, c FROM o) SELECT id FROM o WHERE id = 13",
            vec!["13"],
        ),
        (
            "WITH o AS (SELECT c, id FROM o ORDER BY id DESC) \
             SELECT id FROM o WHERE c = 10 ORDER BY id",
            vec!["1", "3", "5"],
        ),
        // When the WITH ends, the table is read again, and by its indexes.
        (
            "SELECT COUNT(*) FROM o WHERE c = 10 \
             UNION ALL \
             SELECT COUNT(*) FROM (WITH o AS (SELECT 10 AS c) SELECT c FROM o WHERE c = 10) \
             UNION ALL \
             SELECT COUNT(*) FROM o WHERE c = 10 \
             UNION ALL \
             SELECT id FROM o WHERE c = 30",
            vec!["3", "1", "3", "4"],
        ),
    ] {
        assert_eq!(shown(&paged, sql), rows, "in pages: {sql}");
        assert_eq!(shown_in_memory(&in_memory, sql), rows, "in memory: {sql}");
    }
}

#[test]
fn a_table_that_many_parts_of_a_query_read_gives_the_same_once_it_has_its_indexes() {
    // The indexes of a table kept in pages are made of its copy only when
    // enough parts of a query have read it: a subquery that is run for each
    // row, and the step of a recursive WITH, are run before and after.
    let mut dice = Dice(7);
    let customers: Vec<(i64, i64)> = (1..=40).map(|id| (id, dice.below(90) as i64)).collect();
    let orders: Vec<(i64, i64, i64)> = (1..=300)
        .map(|id| (id, 1 + dice.below(45) as i64, dice.below(100) as i64))
        .collect();
    let values = |rows: Vec<String>| rows.join(", ");
    let setup = [
        "CREATE TABLE c (id INTEGER PRIMARY KEY, most INTEGER)".to_string(),
        "CREATE TABLE o (id INTEGER PRIMARY KEY, cid INTEGER, total INTEGER)".to_string(),
        "CREATE INDEX o_cid ON o (cid)".to_string(),
        "CREATE INDEX o_total ON o (total)".to_string(),
        "CREATE TABLE step (src INTEGER PRIMARY KEY, dst INTEGER)".to_string(),
        "CREATE INDEX step_dst ON step (dst)".to_string(),
        format!(
            "INSERT INTO c VALUES {}",
            values(
                customers
                    .iter()
                    .map(|(id, most)| format!("({id}, {most})"))
                    .collect()
            )
        ),
        format!(
            "INSERT INTO o VALUES {}",
            values(
                (orders.iter())
                    .map(|(id, cid, total)| format!("({id}, {cid}, {total})"))
                    .collect()
            )
        ),
        format!(
            "INSERT INTO step VALUES {}",
            values((1..=30).map(|n| format!("({n}, {})", n + 1)).collect())
        ),
    ];
    let paged = Database::in_memory();
    let mut conn = paged.connect();
    let mut in_memory = ferrous_db::FerrousDB::in_memory();
    for sql in &setup {
        conn.execute(sql).unwrap();
        in_memory.execute(sql).unwrap();
    }

    // Not what is equal to a column of the row alone, so it is run for each
    // of the forty rows.
    let below = "SELECT c.id, (SELECT COUNT(*) FROM o WHERE o.cid = c.id AND o.total < c.most) \
                 FROM c ORDER BY c.id";
    let counted: Vec<String> = (customers.iter())
        .map(|(id, most)| {
            let orders = orders.iter();
            let orders = orders.filter(|(_, cid, total)| cid == id && total < most);
            format!("{id}|{}", orders.count())
        })
        .collect();
    assert_eq!(shown(&paged, below), counted);
    assert_eq!(shown_in_memory(&in_memory, below), counted);

    let dearest = "SELECT c.id FROM c WHERE EXISTS (SELECT 1 FROM o WHERE o.cid = c.id \
                   AND o.total >= c.most + 40) ORDER BY c.id";
    let found: Vec<String> = (customers.iter())
        .filter(|(id, most)| {
            let mut orders = orders.iter();
            orders.any(|(_, cid, total)| cid == id && *total >= most + 40)
        })
        .map(|(id, _)| id.to_string())
        .collect();
    assert!(!found.is_empty() && found.len() < customers.len());
    assert_eq!(shown(&paged, dearest), found);
    assert_eq!(shown_in_memory(&in_memory, dearest), found);

    // Thirty steps, each of which reads the table by the row before it.
    let walk = "WITH RECURSIVE walk (n) AS (SELECT 1 UNION ALL \
                SELECT step.dst FROM walk JOIN step ON step.src = walk.n) \
                SELECT COUNT(*), MIN(n), MAX(n), SUM(n) FROM walk";
    assert_eq!(shown(&paged, walk), ["31|1|31|496"]);
    assert_eq!(shown_in_memory(&in_memory, walk), ["31|1|31|496"]);

    // A part that an index answers, one that reads a table whole, the same
    // again, which reads the copy, and what the catalog counts.
    let parts = "SELECT COUNT(*) FROM o WHERE cid = 7 \
                 UNION ALL SELECT COUNT(*) FROM o WHERE total + 0 < 50 \
                 UNION ALL SELECT COUNT(*) FROM o WHERE total + 0 < 50 \
                 UNION ALL SELECT COUNT(*) FROM o WHERE cid = 7 \
                 UNION ALL SELECT COUNT(*) FROM o";
    let of_seven = orders.iter().filter(|(_, cid, _)| *cid == 7).count();
    let cheap = orders.iter().filter(|(_, _, total)| *total < 50).count();
    let counts = [of_seven, cheap, cheap, of_seven, orders.len()].map(|count| count.to_string());
    assert_eq!(shown(&paged, parts), counts);
    assert_eq!(shown_in_memory(&in_memory, parts), counts);
}

#[test]
fn an_aggregate_window_function_gives_for_each_row_what_its_frame_has() {
    // Rows in three partitions, with what they are ordered by repeated, so
    // that rows are equal in it, and with NULLs among what is added up.
    let mut dice = Dice(23);
    let rows: Vec<(i64, i64, i64, Option<i64>)> = (1..=90)
        .map(|id| {
            let value = (dice.below(5) > 0).then(|| dice.below(200) as i64 - 60);
            (id, dice.below(3) as i64, dice.below(6) as i64, value)
        })
        .collect();
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE w (id INTEGER PRIMARY KEY, g INTEGER, k INTEGER, v INTEGER)")
        .unwrap();
    let written = |value: &Option<i64>| value.map_or("NULL".to_string(), |value| value.to_string());
    let values: Vec<String> = (rows.iter())
        .map(|(id, g, k, v)| format!("({id}, {g}, {k}, {})", written(v)))
        .collect();
    conn.execute(&format!("INSERT INTO w VALUES {}", values.join(", ")))
        .unwrap();

    // Where a frame starts and ends among the rows of a partition in their
    // order, for the row at `at`, whose equals in the order are `peers`.
    type Frame = fn(at: usize, peers: (usize, usize), rows: usize) -> (usize, usize);
    let windows: [(&str, bool, bool, Frame); 9] = [
        ("PARTITION BY g", true, false, |_, _, rows| (0, rows)),
        ("PARTITION BY g ORDER BY k", true, true, |_, peers, _| {
            (0, peers.1)
        }),
        (
            "PARTITION BY g ORDER BY k ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW",
            true,
            true,
            |at, _, _| (0, at + 1),
        ),
        (
            "PARTITION BY g ORDER BY k ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING",
            true,
            true,
            |at, _, rows| (at.saturating_sub(2), (at + 2).min(rows)),
        ),
        (
            "PARTITION BY g ORDER BY k RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING",
            true,
            true,
            |_, peers, rows| (peers.0, rows),
        ),
        (
            "PARTITION BY g ORDER BY k ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING",
            true,
            true,
            |at, _, rows| (at, rows),
        ),
        ("ORDER BY k", false, true, |_, peers, _| (0, peers.1)),
        (
            "PARTITION BY g ORDER BY k ROWS BETWEEN 1 FOLLOWING AND 3 FOLLOWING",
            true,
            true,
            |at, _, rows| ((at + 1).min(rows), (at + 4).min(rows)),
        ),
        (
            "PARTITION BY g ORDER BY k RANGE BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING",
            true,
            true,
            |_, _, rows| (0, rows),
        ),
    ];
    // What each function gives of the values of a frame, in their order.
    type Given = fn(&[Option<i64>]) -> String;
    let functions: [(&str, Given); 8] = [
        ("COUNT(*)", |frame| frame.len().to_string()),
        ("COUNT(v)", |frame| {
            frame.iter().flatten().count().to_string()
        }),
        ("SUM(v)", |frame| {
            let values = frame.iter().flatten();
            match values.clone().count() {
                0 => "NULL".to_string(),
                _ => values.sum::<i64>().to_string(),
            }
        }),
        ("AVG(v)", |frame| {
            let values = frame.iter().flatten();
            let total = values
                .clone()
                .fold(0.0, |total, value| total + *value as f64);
            match values.count() {
                0 => "NULL".to_string(),
                count => format!("{:?}", total / count as f64),
            }
        }),
        ("MIN(v)", |frame| match frame.iter().flatten().min() {
            Some(least) => least.to_string(),
            None => "NULL".to_string(),
        }),
        ("MAX(v)", |frame| match frame.iter().flatten().max() {
            Some(most) => most.to_string(),
            None => "NULL".to_string(),
        }),
        ("FIRST_VALUE(v)", |frame| match frame.first() {
            Some(Some(first)) => first.to_string(),
            _ => "NULL".to_string(),
        }),
        ("LAST_VALUE(v)", |frame| match frame.last() {
            Some(Some(last)) => last.to_string(),
            _ => "NULL".to_string(),
        }),
    ];

    for (window, by_group, ordered, frame) in windows {
        for (function, given) in functions {
            let sql = format!("SELECT id, {function} OVER ({window}) FROM w ORDER BY id");
            let mut expected = vec![String::new(); rows.len()];
            let groups: &[i64] = if by_group { &[0, 1, 2] } else { &[0] };
            for group in groups {
                let mut partition: Vec<&(i64, i64, i64, Option<i64>)> = (rows.iter())
                    .filter(|(_, g, _, _)| !by_group || g == group)
                    .collect();
                if ordered {
                    partition.sort_by_key(|(id, _, k, _)| (*k, *id));
                }
                for (at, (id, _, k, _)) in partition.iter().enumerate() {
                    let equal = |other: &&&(i64, i64, i64, Option<i64>)| !ordered || other.2 == *k;
                    let first = partition.iter().position(|other| equal(&other)).unwrap();
                    let last = partition.iter().rposition(|other| equal(&other)).unwrap();
                    let (start, end) = frame(at, (first, last + 1), partition.len());
                    let values: Vec<Option<i64>> =
                        partition[start..end].iter().map(|row| row.3).collect();
                    expected[*id as usize - 1] = format!("{id}|{}", given(&values));
                }
            }
            assert_eq!(shown(&db, &sql), expected, "{sql}");
        }
    }
}

/// A part of a query that gives no rows, or a column of it that gives only
/// NULLs, has no value to tell its types by, and was read as TEXT: what joined
/// it to a number, or changed a table from it, failed until it had a row.
#[test]
fn a_part_of_a_query_has_its_types_whatever_the_rows_are() {
    let queries = [
        "SELECT x.id FROM (SELECT id FROM t) x JOIN u ON x.id = u.id",
        "SELECT x.id FROM (SELECT id FROM t) x CROSS JOIN u WHERE x.id = u.id",
        "WITH x AS (SELECT id, a FROM t) SELECT x.a FROM x JOIN u ON x.a = u.id",
        "SELECT a + 1 FROM (SELECT a FROM t) x",
        "SELECT SUM(a) FROM (SELECT a FROM t) x",
        "SELECT SUM(x.r) FROM (SELECT r FROM t) x CROSS JOIN u",
        "SELECT x.n + 1 FROM (SELECT COUNT(a) AS n FROM t GROUP BY a) x CROSS JOIN u",
        "SELECT x.id + 1 FROM (SELECT id FROM v) x JOIN u ON x.id = u.id",
        "SELECT x.id FROM (SELECT id FROM t UNION SELECT a FROM t) x JOIN u ON x.id = u.id",
        "SELECT x.n FROM (SELECT a, ROW_NUMBER() OVER (ORDER BY id) AS n FROM t) x \
         JOIN u ON x.a = u.id",
        "SELECT y.a + 1 FROM (SELECT x.a FROM (SELECT a FROM t) x) y JOIN u ON y.a = u.id",
        // One named as a table is not the table.
        "WITH t AS (SELECT a AS n FROM t) SELECT t.n + 1 FROM t JOIN u ON t.n = u.id",
        "WITH RECURSIVE x (i) AS (SELECT a FROM t UNION ALL SELECT i + 1 FROM x WHERE i < 3) \
         SELECT x.i + u.id FROM x JOIN u ON x.i = u.id",
    ];
    // No rows, one that has only a key, and one with everything.
    for row in ["", "(1, NULL, NULL)", "(1, 1, 0.5)"] {
        let db = Database::in_memory();
        let mut conn = db.connect();
        for sql in [
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, r REAL)",
            "CREATE TABLE u (id INTEGER PRIMARY KEY, a INTEGER)",
            "CREATE VIEW v AS SELECT id, a FROM t",
            "INSERT INTO u VALUES (1, 7), (2, NULL)",
        ] {
            conn.execute(sql).unwrap();
        }
        if !row.is_empty() {
            conn.execute(&format!("INSERT INTO t VALUES {row}"))
                .unwrap();
        }
        for sql in queries {
            if let Err(error) = conn.query(sql) {
                panic!("{sql}, with t of {row:?}: {error}");
            }
        }
        // What is refused with rows is refused without them.
        for sql in [
            "SELECT a || 'x' FROM (SELECT a FROM t) x",
            "SELECT x.a FROM (SELECT a FROM t) x JOIN u ON x.a = 'one'",
        ] {
            assert!(conn.query(sql).is_err(), "{sql}, with t of {row:?}");
        }

        let changed = usize::from(!row.is_empty());
        for sql in [
            "UPDATE t SET a = u.a FROM u WHERE t.id = u.id",
            "UPDATE t SET a = u.a + t.a, r = t.r + 1 FROM u WHERE t.id = u.id",
            "UPDATE t AS mine SET a = x.a FROM (SELECT * FROM u) AS x WHERE mine.id = x.id",
        ] {
            let done = conn.execute(sql).unwrap();
            let told = done.to_string();
            assert!(
                told.contains(&format!("{changed} row(s) updated")),
                "{sql}, with t of {row:?}: {told}"
            );
        }
        let found = rows(&db, "SELECT a FROM t");
        assert_eq!(found, vec![vec![Some(DataType::Integer(7))]; changed]);
    }
}

/// A step of a `WITH RECURSIVE` starts from the rows of the one before it, in
/// which a column may have only NULLs: that of the root of a tree, its parent.
#[test]
fn a_recursive_query_goes_up_a_tree_to_its_root() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, parent INTEGER)")
        .unwrap();
    conn.execute("INSERT INTO t VALUES (1, NULL), (2, 1), (3, 2), (4, 1)")
        .unwrap();
    for (from, expected) in [
        (3, vec![3, 2, 1]),
        (4, vec![4, 1]),
        (1, vec![1]),
        (9, vec![]),
    ] {
        let up = format!(
            "WITH RECURSIVE up AS (SELECT id, parent FROM t WHERE id = {from} \
             UNION ALL SELECT t.id, t.parent FROM t JOIN up ON t.id = up.parent) \
             SELECT id FROM up"
        );
        assert_eq!(ints(&db, &up), expected, "from {from}");
    }
}
