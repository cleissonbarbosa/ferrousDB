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
