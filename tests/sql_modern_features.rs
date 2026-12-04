//! Integration tests for modern SQLite/ORM SQL features:
//! - `INTEGER PRIMARY KEY AUTOINCREMENT`
//! - Composite `PRIMARY KEY (a, b)`
//! - `CREATE TABLE ... AS SELECT` (CTAS)
//! - `CREATE TEMP TABLE` / `CREATE TEMPORARY TABLE`
//! - `UPDATE ... FROM`
//! - Aggregate `FILTER (WHERE ...)`
//! - Strict type aliases (`DATE`, `DATETIME`, `TIMESTAMP`, `TINYINT`, `CHARACTER`, `NVARCHAR`, `CLOB`)

use ferrous_db::{DataType, Database};

#[test]
fn autoincrement_generates_monotonic_ids_and_tracks_explicit_inserts() {
    let db = Database::in_memory();
    let mut conn = db.connect();

    conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL)")
        .unwrap();
    conn.execute("INSERT INTO items (name) VALUES ('a'), ('b')")
        .unwrap();
    conn.execute("INSERT INTO items (id, name) VALUES (NULL, 'c')")
        .unwrap();
    conn.execute("DELETE FROM items WHERE id = 3").unwrap();
    // Next id must NOT reuse 3 (AUTOINCREMENT monotonicity).
    conn.execute("INSERT INTO items (name) VALUES ('d')")
        .unwrap();
    // Explicit higher id advances high-water mark.
    conn.execute("INSERT INTO items (id, name) VALUES (10, 'e')")
        .unwrap();
    conn.execute("INSERT INTO items (name) VALUES ('f')")
        .unwrap();

    let rs = conn
        .query("SELECT id, name FROM items ORDER BY id")
        .unwrap();
    assert_eq!(
        rs.rows,
        vec![
            vec![Some(DataType::Integer(1)), Some(DataType::Text("a".into()))],
            vec![Some(DataType::Integer(2)), Some(DataType::Text("b".into()))],
            vec![Some(DataType::Integer(4)), Some(DataType::Text("d".into()))],
            vec![
                Some(DataType::Integer(10)),
                Some(DataType::Text("e".into()))
            ],
            vec![
                Some(DataType::Integer(11)),
                Some(DataType::Text("f".into()))
            ],
        ]
    );

    // AUTOINCREMENT on non-INTEGER PRIMARY KEY is still refused.
    assert!(conn
        .execute("CREATE TABLE bad (id TEXT PRIMARY KEY AUTOINCREMENT)")
        .is_err());
}

#[test]
fn composite_primary_key_enforces_uniqueness_and_not_null() {
    let db = Database::in_memory();
    let mut conn = db.connect();

    conn.execute(
        "CREATE TABLE user_roles (user_id INTEGER, role_id INTEGER, PRIMARY KEY (user_id, role_id))",
    )
    .unwrap();
    conn.execute("INSERT INTO user_roles VALUES (1, 10), (1, 20), (2, 10)")
        .unwrap();

    // Duplicate composite key refused.
    assert!(conn
        .execute("INSERT INTO user_roles VALUES (1, 10)")
        .is_err());
    // NULL in any PK column refused.
    assert!(conn
        .execute("INSERT INTO user_roles VALUES (1, NULL)")
        .is_err());
    assert!(conn
        .execute("INSERT INTO user_roles VALUES (NULL, 30)")
        .is_err());

    let cnt = conn.query("SELECT COUNT(*) FROM user_roles").unwrap();
    assert_eq!(cnt.rows[0][0], Some(DataType::Integer(3)));
}

#[test]
fn create_table_as_select_and_temp_tables_work() {
    let db = Database::in_memory();
    {
        let mut conn = db.connect();
        conn.execute("CREATE TABLE src (id INTEGER PRIMARY KEY, val REAL, label TEXT)")
            .unwrap();
        conn.execute("INSERT INTO src VALUES (1, 1.5, 'x'), (2, 2.5, 'y')")
            .unwrap();

        conn.execute("CREATE TABLE copy_src AS SELECT id, val, label FROM src WHERE id >= 1")
            .unwrap();
        let rs = conn
            .query("SELECT id, val, label FROM copy_src ORDER BY id")
            .unwrap();
        assert_eq!(rs.rows.len(), 2);
        assert_eq!(rs.rows[0][0], Some(DataType::Integer(1)));
        assert_eq!(rs.rows[1][2], Some(DataType::Text("y".into())));

        conn.execute("CREATE TEMP TABLE scratch (k INTEGER, v TEXT)")
            .unwrap();
        conn.execute("INSERT INTO scratch VALUES (1, 'tmp')")
            .unwrap();
        let trs = conn.query("SELECT v FROM scratch").unwrap();
        assert_eq!(trs.rows[0][0], Some(DataType::Text("tmp".into())));
    }
    // After the connection drops, the TEMP table is cleaned up while copy_src remains.
    let conn2 = db.connect();
    assert!(conn2.query("SELECT * FROM scratch").is_err());
    assert_eq!(
        conn2.query("SELECT COUNT(*) FROM copy_src").unwrap().rows[0][0],
        Some(DataType::Integer(2))
    );
}

#[test]
fn update_from_updates_matching_rows_with_expressions() {
    let db = Database::in_memory();
    let mut conn = db.connect();

    conn.execute("CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER NOT NULL)")
        .unwrap();
    conn.execute("CREATE TABLE deltas (account_id INTEGER PRIMARY KEY, delta INTEGER NOT NULL)")
        .unwrap();
    conn.execute("INSERT INTO accounts VALUES (1, 100), (2, 200), (3, 300)")
        .unwrap();
    conn.execute("INSERT INTO deltas VALUES (1, 50), (3, -25)")
        .unwrap();

    conn.execute(
        "UPDATE accounts SET balance = accounts.balance + d.delta FROM deltas AS d WHERE accounts.id = d.account_id",
    )
    .unwrap();

    let rs = conn
        .query("SELECT id, balance FROM accounts ORDER BY id")
        .unwrap();
    assert_eq!(
        rs.rows,
        vec![
            vec![Some(DataType::Integer(1)), Some(DataType::Integer(150))],
            vec![Some(DataType::Integer(2)), Some(DataType::Integer(200))],
            vec![Some(DataType::Integer(3)), Some(DataType::Integer(275))],
        ]
    );
}

#[test]
fn aggregate_filter_where_and_strict_type_aliases_work() {
    let db = Database::in_memory();
    let mut conn = db.connect();

    conn.execute(
        "CREATE TABLE events (
            id TINYINT PRIMARY KEY,
            kind NVARCHAR(32) NOT NULL,
            amount INTEGER NOT NULL,
            occurred_on DATE NOT NULL,
            created_at TIMESTAMP
        )",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO events VALUES
            (1, 'sale', 100, '2026-01-01', '2026-01-01T10:00:00Z'),
            (2, 'refund', 30, '2026-01-02', '2026-01-02T11:00:00Z'),
            (3, 'sale', 250, '2026-01-03', '2026-01-03T12:00:00Z')",
    )
    .unwrap();

    // Strict typing still enforced on DATE/TINYINT aliases.
    assert!(conn
        .execute("INSERT INTO events VALUES (4, 'sale', 10, 20260104, NULL)")
        .is_err());

    let rs = conn
        .query(
            "SELECT
                COUNT(*) FILTER (WHERE kind = 'sale') AS sales_n,
                SUM(amount) FILTER (WHERE kind = 'sale') AS sales_total,
                SUM(amount) FILTER (WHERE kind = 'refund') AS refund_total
             FROM events",
        )
        .unwrap();
    assert_eq!(
        rs.rows[0],
        vec![
            Some(DataType::Integer(2)),
            Some(DataType::Integer(350)),
            Some(DataType::Integer(30)),
        ]
    );
}
