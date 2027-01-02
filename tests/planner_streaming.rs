//! Tests for P1.1: `ANALYZE` persistent statistics, Cost-Based Query Planner
//! (index-only range count, composite index prefix scans, indexed order+limit),
//! and Volcano pull-based streaming operators (Top-N heap, filter+limit).

mod common;

use ferrous_db::{DataType, Database, PhysicalPlan};

#[test]
fn analyze_persists_table_and_column_stats_across_reopen() {
    let dir = common::TempDir::new();
    let path = dir.db_file();
    {
        let db = Database::open(&path).unwrap();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE items (id INT PRIMARY KEY, cat TEXT, price REAL)")
            .unwrap();
        conn.begin().unwrap();
        for i in 1..=200i64 {
            let cat = if i % 10 == 0 {
                "NULL".to_string()
            } else {
                format!("'cat_{}'", i % 5)
            };
            conn.execute(&format!(
                "INSERT INTO items VALUES ({i}, {cat}, {}.5)",
                i * 2
            ))
            .unwrap();
        }
        conn.commit().unwrap();
        conn.execute("ANALYZE items").unwrap();

        let stats = conn.table_stats("items").unwrap().expect("stats created");
        assert_eq!(stats.row_count, 200);
        assert!(stats.avg_row_bytes > 0);
        let id_st = stats.column("id").unwrap();
        assert_eq!(id_st.distinct_count, 200);
        assert_eq!(id_st.null_count, 0);
        assert_eq!(id_st.min_value, Some(DataType::Integer(1)));
        assert_eq!(id_st.max_value, Some(DataType::Integer(200)));
        let cat_st = stats.column("cat").unwrap();
        assert_eq!(cat_st.null_count, 20);
        assert_eq!(cat_st.distinct_count, 5);
    }

    // Reopen from disk and verify stats survive & physical integrity is intact.
    let db = Database::open(&path).unwrap();
    let conn = db.connect();
    conn.check_physical_integrity().unwrap();
    let stats = conn.table_stats("items").unwrap().expect("stats persisted");
    assert_eq!(stats.row_count, 200);
}

#[test]
fn index_only_range_count_and_composite_index_prefix_scans() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE orders (id INT PRIMARY KEY, tenant INT NOT NULL, amount INT NOT NULL, note TEXT)")
        .unwrap();
    conn.execute("CREATE INDEX idx_amount ON orders (amount)")
        .unwrap();
    conn.execute("CREATE INDEX idx_tenant_amount ON orders (tenant, amount DESC)")
        .unwrap();
    conn.begin().unwrap();
    for i in 1..=500i64 {
        let tenant = (i % 5) + 1;
        let amount = (i * 7) % 1000;
        conn.execute(&format!(
            "INSERT INTO orders VALUES ({i}, {tenant}, {amount}, 'note-{i}')"
        ))
        .unwrap();
    }
    conn.commit().unwrap();
    conn.execute("ANALYZE").unwrap();

    // 1. Single-column Index-Only Range Count
    let sql_single = "SELECT COUNT(*) FROM orders WHERE amount BETWEEN 200 AND 400";
    let plan = conn.plan_select(sql_single).unwrap();
    assert!(
        matches!(plan, PhysicalPlan::IndexOnlyRangeCount { .. }),
        "expected IndexOnlyRangeCount, got {plan:?}"
    );
    let fast_cnt = conn.query(sql_single).unwrap().rows[0][0].clone();
    // Cross-check against unindexed expression scan
    let ref_cnt = conn
        .query("SELECT COUNT(*) FROM orders WHERE amount + 0 BETWEEN 200 AND 400")
        .unwrap()
        .rows[0][0]
        .clone();
    assert_eq!(fast_cnt, ref_cnt);

    // 2. Composite-index prefix Index-Only Range Count (with DESC trailing key!)
    let sql_comp_cnt =
        "SELECT COUNT(*) FROM orders WHERE tenant = 3 AND amount >= 100 AND amount < 500";
    let plan2 = conn.plan_select(sql_comp_cnt).unwrap();
    assert!(
        matches!(plan2, PhysicalPlan::IndexOnlyRangeCount { .. }),
        "expected IndexOnlyRangeCount on composite index, got {plan2:?}"
    );
    let comp_cnt = conn.query(sql_comp_cnt).unwrap().rows[0][0].clone();
    let ref_comp_cnt = conn
        .query("SELECT COUNT(*) FROM orders WHERE tenant + 0 = 3 AND amount + 0 >= 100 AND amount + 0 < 500")
        .unwrap()
        .rows[0][0]
        .clone();
    assert_eq!(comp_cnt, ref_comp_cnt);

    // 3. Composite-index prefix row lookup
    let sql_comp_rows =
        "SELECT id, amount FROM orders WHERE tenant = 2 AND amount BETWEEN 300 AND 350 ORDER BY id";
    let plan3 = conn.plan_select(sql_comp_rows).unwrap();
    assert!(
        matches!(plan3, PhysicalPlan::IndexPrefixScan { .. }),
        "expected IndexPrefixScan, got {plan3:?}"
    );
    let rows_fast = conn.query(sql_comp_rows).unwrap().rows;
    let rows_ref = conn
        .query("SELECT id, amount FROM orders WHERE tenant + 0 = 2 AND amount + 0 BETWEEN 300 AND 350 ORDER BY id")
        .unwrap()
        .rows;
    assert_eq!(rows_fast, rows_ref);
}

#[test]
fn streaming_top_n_heap_and_filter_limit_match_full_sort() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE scores (id INT PRIMARY KEY, score INT, label TEXT)")
        .unwrap();
    conn.begin().unwrap();
    for i in 1..=300i64 {
        let score = if i % 15 == 0 {
            "NULL".to_string()
        } else {
            ((i * 37) % 100).to_string()
        };
        conn.execute(&format!("INSERT INTO scores VALUES ({i}, {score}, 's{i}')"))
            .unwrap();
    }
    conn.commit().unwrap();

    // Unindexed ORDER BY score DESC LIMIT 7 OFFSET 3 -> TopNTableScan
    let sql_top = "SELECT id, score FROM scores ORDER BY score DESC LIMIT 7 OFFSET 3";
    let plan = conn.plan_select(sql_top).unwrap();
    assert!(
        matches!(plan, PhysicalPlan::TopNTableScan { .. }),
        "expected TopNTableScan, got {plan:?}"
    );
    let fast = conn.query(sql_top).unwrap().rows;
    let reference = conn
        .query("SELECT id, score FROM scores ORDER BY score + 0 DESC LIMIT 7 OFFSET 3")
        .unwrap()
        .rows;
    assert_eq!(fast, reference);

    // NULLS FIRST variant
    let sql_nf = "SELECT id, score FROM scores ORDER BY score DESC NULLS FIRST LIMIT 10";
    let plan_nf = conn.plan_select(sql_nf).unwrap();
    assert!(matches!(plan_nf, PhysicalPlan::TopNTableScan { .. }));
    assert_eq!(
        conn.query(sql_nf).unwrap().rows,
        conn.query("SELECT id, score FROM scores ORDER BY score + 0 DESC NULLS FIRST LIMIT 10")
            .unwrap()
            .rows
    );

    // Streaming Filter + Limit
    let sql_lim = "SELECT id FROM scores WHERE score >= 80 LIMIT 5 OFFSET 2";
    let plan_lim = conn.plan_select(sql_lim).unwrap();
    assert!(matches!(
        plan_lim,
        PhysicalPlan::StreamingFilterLimit { .. }
    ));
    let fast_lim = conn.query(sql_lim).unwrap().rows;
    let ref_lim = conn
        .query("SELECT id FROM scores WHERE score >= 80")
        .unwrap()
        .rows;
    assert_eq!(fast_lim, ref_lim[2..7]);
}

#[test]
fn a_limit_is_of_the_one_row_that_aggregates_make() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE t (n INT)").unwrap();
    conn.execute("INSERT INTO t (n) VALUES (1), (2), (3), (4), (5)")
        .unwrap();
    let integer = |value| Some(DataType::Integer(value));

    // Every row is counted, however few rows the statement may give.
    let sql = "SELECT COUNT(n), MAX(n) FROM t LIMIT 2";
    let plan = conn.plan_select(sql).unwrap();
    assert!(
        matches!(plan, PhysicalPlan::StreamingTableScan { .. }),
        "expected StreamingTableScan, got {plan:?}"
    );
    assert_eq!(conn.query(sql).unwrap().rows, [[integer(5), integer(5)]]);
    assert_eq!(
        conn.query("SELECT SUM(n) FROM t WHERE n > 1 LIMIT 1")
            .unwrap()
            .rows,
        [[integer(14)]]
    );
    let none = conn.query("SELECT COUNT(n) FROM t LIMIT 1 OFFSET 1");
    assert!(none.unwrap().rows.is_empty());
    let none = conn.query("SELECT COUNT(n) FROM t LIMIT 0");
    assert!(none.unwrap().rows.is_empty());

    // Without an aggregate the rows are read only until there are enough.
    let plan = conn.plan_select("SELECT n FROM t LIMIT 2").unwrap();
    assert!(matches!(plan, PhysicalPlan::StreamingFilterLimit { .. }));
}

/// The first values of the rows that a statement gives, as integers.
fn integers(conn: &ferrous_db::Connection, sql: &str) -> Vec<i64> {
    let rows = conn.query(sql).unwrap().rows;
    rows.iter()
        .map(|row| match row[0] {
            Some(DataType::Integer(value)) => value,
            ref other => panic!("{sql}: {other:?}"),
        })
        .collect()
}

#[test]
fn an_index_of_one_descending_column_is_read_in_the_order_it_is_kept() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a INT NOT NULL)")
        .unwrap();
    conn.execute("CREATE INDEX t_a ON t (a DESC)").unwrap();
    conn.execute("INSERT INTO t VALUES (22, 5), (17, 7), (30, 9)")
        .unwrap();

    let sql = "SELECT id FROM t WHERE a <= 7 ORDER BY id";
    let plan = conn.plan_select(sql).unwrap();
    assert!(
        matches!(plan, PhysicalPlan::IndexPrefixScan { .. }),
        "expected IndexPrefixScan, got {plan:?}"
    );
    assert_eq!(integers(&conn, sql), [17, 22]);
    assert_eq!(integers(&conn, "SELECT id FROM t WHERE a < 7"), [22]);
    assert_eq!(integers(&conn, "SELECT id FROM t WHERE a = 7"), [17]);
    assert_eq!(
        integers(&conn, "SELECT id FROM t WHERE 6 < a ORDER BY id"),
        [17, 30]
    );
    assert_eq!(
        integers(&conn, "SELECT id FROM t WHERE a IN (5, 9) ORDER BY id"),
        [22, 30]
    );
    assert_eq!(integers(&conn, "SELECT COUNT(*) FROM t WHERE a <= 7"), [2]);
    assert_eq!(
        integers(&conn, "SELECT id FROM t ORDER BY a LIMIT 2"),
        [22, 17]
    );
    assert_eq!(
        integers(&conn, "SELECT id FROM t ORDER BY a DESC LIMIT 2"),
        [30, 17]
    );
}

#[test]
fn indexed_order_keeps_ties_in_insertion_order_before_limit_and_offset() {
    let mut conn = Database::in_memory().connect();
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, score INT NOT NULL)")
        .unwrap();
    // Neither the primary key nor the suffix of a composite index breaks a tie.
    conn.execute(
        "INSERT INTO t VALUES (22,5), (31,9), (17,5), (8,9), (24,7), (42,5), (16,9), (15,7)",
    )
    .unwrap();
    let desc = "SELECT id FROM t ORDER BY score DESC";
    let asc = "SELECT id FROM t ORDER BY score ASC";
    let descending = integers(&conn, desc);
    let ascending = integers(&conn, asc);
    assert_eq!(descending, [31, 8, 16, 24, 15, 22, 17, 42]);
    for keys in ["score", "score DESC", "score, id DESC", "score DESC, id"] {
        conn.execute(&format!("CREATE INDEX by_score ON t ({keys})"))
            .unwrap();
        for (order, expected) in [(desc, &descending), (asc, &ascending)] {
            if keys == "score" && order == desc {
                let plan = conn.plan_select(&format!("{order} LIMIT 1")).unwrap();
                assert!(
                    matches!(
                        plan,
                        PhysicalPlan::IndexOrderLimit {
                            descending: true,
                            ..
                        }
                    ),
                    "{plan:?}"
                );
            }
            for (limit, offset) in [(1, 0), (2, 1), (3, 2), (1, 6), (9, 0), (2, 8), (0, 0)] {
                let sql = format!("{order} LIMIT {limit} OFFSET {offset}");
                let end = (offset + limit).min(expected.len());
                assert_eq!(
                    integers(&conn, &sql),
                    expected[offset..end],
                    "{keys}: {sql}"
                );
            }
        }
        conn.execute("DROP INDEX by_score").unwrap();
    }
}

#[test]
fn indexed_order_keeps_ties_that_span_several_leaves() {
    let mut conn = Database::in_memory().connect();
    conn.execute("CREATE TABLE t (id INT, label TEXT NOT NULL)")
        .unwrap();
    conn.execute("CREATE INDEX by_label ON t (label)").unwrap();
    conn.execute(
        "INSERT INTO t WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL
         SELECT i + 1 FROM seq WHERE i < 768) SELECT i, 'zz' FROM seq",
    )
    .unwrap();
    conn.execute("INSERT INTO t VALUES (769, 'z'), (770, 'z')")
        .unwrap();
    let sorted = "SELECT id FROM t ORDER BY label DESC";
    for offset in [0, 350, 767, 768] {
        let sql = format!("{sorted} LIMIT 2 OFFSET {offset}");
        assert_eq!(integers(&conn, &sql), [offset + 1, offset + 2], "{sql}");
    }
}

#[test]
fn indexed_order_keeps_ties_for_nulls_and_binary_prefixes_after_reopen() {
    let dir = common::TempDir::new();
    let path = dir.db_file();
    {
        let mut conn = Database::open(&path).unwrap().connect();
        conn.execute("CREATE TABLE t (id INT, k BLOB)").unwrap();
        conn.execute(
            "INSERT INTO t VALUES (7,x'01'), (5,NULL), (3,x'0100'), (1,x'01'), \
             (8,NULL), (2,x'0100'), (6,NULL), (4,x'01')",
        )
        .unwrap();
        conn.execute("CREATE INDEX by_k ON t (k DESC, id)").unwrap();
    }
    let conn = Database::open(&path).unwrap().connect();
    // The extra zero byte belongs to the value. The second column of the
    // index must not decide which rows are kept, even for a NULL first key.
    let sorted = "SELECT id FROM t ORDER BY k DESC";
    assert_eq!(integers(&conn, sorted), [3, 2, 7, 1, 4, 5, 8, 6]);
    for (offset, expected) in [(0, 3), (2, 7), (3, 1), (5, 5), (6, 8)] {
        let sql = format!("{sorted} LIMIT 1 OFFSET {offset}");
        let plan = conn.plan_select(&sql).unwrap();
        assert!(
            matches!(plan, PhysicalPlan::IndexOrderLimit { .. }),
            "{plan:?}"
        );
        assert_eq!(integers(&conn, &sql), [expected], "{sql}");
    }
}

#[test]
fn a_key_of_several_columns_is_not_read_for_the_rows_it_does_not_have() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    // A row with a NULL in a column of a UNIQUE has no entry in its index.
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a REAL, c TEXT NOT NULL, UNIQUE (c, a))")
        .unwrap();
    conn.execute("INSERT INTO t VALUES (4, NULL, 'x'), (5, 1.5, 'x'), (6, NULL, 'y')")
        .unwrap();
    conn.execute("CREATE TABLE u (c TEXT)").unwrap();
    conn.execute("INSERT INTO u VALUES ('x')").unwrap();
    // A primary key has no NULL in it, and its index has every row.
    conn.execute("CREATE TABLE p (a INT, b INT, n INT, PRIMARY KEY (a, b))")
        .unwrap();
    conn.execute("INSERT INTO p VALUES (1, 1, 10), (1, 2, 20), (2, 1, 30)")
        .unwrap();

    let by_id = |sql: &str| {
        let mut ids = integers(&conn, sql);
        ids.sort_unstable();
        ids
    };
    assert_eq!(by_id("SELECT id FROM t WHERE c = 'x'"), [4, 5]);
    assert_eq!(by_id("SELECT id FROM t WHERE c >= 'x'"), [4, 5, 6]);
    assert_eq!(by_id("SELECT id FROM t WHERE c IN ('y', 'z')"), [6]);
    assert_eq!(by_id("SELECT id FROM t WHERE c = 'x' AND a = 1.5"), [5]);
    assert_eq!(by_id("SELECT COUNT(*) FROM t WHERE c = 'x'"), [2]);
    assert_eq!(by_id("SELECT id FROM t WHERE id <= 5 GROUP BY id"), [4, 5]);
    assert_eq!(by_id("SELECT t.id FROM u JOIN t ON u.c = t.c"), [4, 5]);
    assert_eq!(by_id("SELECT id FROM t ORDER BY c LIMIT 3"), [4, 5, 6]);

    let sql = "SELECT n FROM p WHERE a = 1";
    let plan = conn.plan_select(sql).unwrap();
    assert!(
        matches!(plan, PhysicalPlan::IndexPrefixScan { .. }),
        "expected IndexPrefixScan, got {plan:?}"
    );
    assert_eq!(by_id(sql), [10, 20]);
}

/// The range of a column after others that are equal to a value does not have
/// the rows without a value there, which an index keeps beside it.
#[test]
fn a_range_after_what_is_equal_has_no_row_without_a_value() {
    for (b, c) in [("", ""), ("", " DESC"), (" DESC", ""), (" DESC", " DESC")] {
        let mut conn = Database::in_memory().connect();
        let mut plain = Database::in_memory().connect();
        for conn in [&mut conn, &mut plain] {
            conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c REAL)")
                .unwrap();
            // Each value of `b`, and none, goes with each of `c` in two of `a`.
            let value = |at: i64, of: &str| match at {
                0 => "NULL".to_string(),
                at => format!("{}{of}", at - 3),
            };
            let rows: Vec<String> = (0..3 * 5 * 5)
                .map(|at| {
                    let (a, b, c) = (at % 3, at / 3 % 5, at / 15);
                    format!(
                        "({at}, {}, {}, {})",
                        value(a, ""),
                        value(b, ""),
                        value(c, ".5")
                    )
                })
                .collect();
            conn.execute(&format!("INSERT INTO t VALUES {}", rows.join(", ")))
                .unwrap();
        }
        conn.execute(&format!("CREATE INDEX t_abc ON t (a, b{b}, c{c})"))
            .unwrap();
        for range in [
            "a = -1 AND b < 1",
            "a = -1 AND b <= 1",
            "a = -1 AND b > -1",
            "a = -1 AND b >= -1",
            "a = -1 AND b > -2 AND b < 1",
            "a = -1 AND b BETWEEN -2 AND 0",
            "a = -1 AND b < -2",
            "a = -1 AND b > 1",
            "a = -1 AND b = 0 AND c < 0.5",
            "a = -1 AND b = 0 AND c <= 0.5",
            "a = -1 AND b = 0 AND c > -1.5",
            "a = -1 AND b = 0 AND c >= -1.5",
            "a = -1 AND b IS NULL",
            "a = -1",
            "a < -1",
            "a > -2",
        ] {
            let count = format!("SELECT COUNT(*) FROM t WHERE {range}");
            let ids = format!("SELECT id FROM t WHERE {range} ORDER BY id");
            let found = integers(&conn, &ids);
            assert_eq!(found, integers(&plain, &ids), "b{b}, c{c}: {ids}");
            let count = integers(&conn, &count);
            assert_eq!(count, [found.len() as i64], "b{b}, c{c}: {range}");
        }
    }
}

#[test]
fn count_on_stored_values_matches_filtering_rows() {
    let mut conn = Database::in_memory().connect();
    conn.execute("CREATE TABLE measures (label TEXT, a INTEGER, b REAL)")
        .unwrap();
    conn.execute("INSERT INTO measures VALUES ('x', NULL, 1.0), ('y', -1, 2.5), ('x', 3, NULL), ('y', 3, 3.0), ('x', 9007199254740993, 4.0)").unwrap();
    for predicate in [
        "a BETWEEN -1 AND 3",
        "a > 9007199254740992.0",
        "b BETWEEN 2 AND 3",
        "a >= 0 AND 4 > a AND b >= 1",
        "a = 3 AND label = 'y'",
        "b > 7",
        "a IS NULL OR b < 3",
    ] {
        let count = conn
            .query(&format!(
                "SELECT COUNT(*) AS n FROM measures WHERE {predicate}"
            ))
            .unwrap();
        let matching = conn
            .query(&format!("SELECT a FROM measures WHERE {predicate}"))
            .unwrap();
        assert_eq!(count.columns, ["n"]);
        assert_eq!(
            count.rows,
            [vec![Some(DataType::Integer(matching.rows.len() as i64))]],
            "{predicate}"
        );
    }
    assert!(conn
        .query("SELECT COUNT(*) FROM measures WHERE a > 0 AND 1 / 0 = 1")
        .is_err());
}

#[test]
fn prepared_integer_lookup_verifies_the_key_and_respects_index_cardinality() {
    let mut conn = Database::in_memory().connect();
    conn.execute("CREATE TABLE entries (id INTEGER PRIMARY KEY, tag INTEGER, value TEXT)")
        .unwrap();
    conn.execute("CREATE INDEX by_tag ON entries(tag)").unwrap();
    conn.execute("INSERT INTO entries VALUES (1, 1, 'first'), (3, 1, 'third'), (2, 1, 'second'), (9, 2, 'last')").unwrap();
    let select = conn
        .prepare("SELECT value, id AS k, value FROM entries WHERE id = ?")
        .unwrap();
    for id in [1, 2, 3, 4, 0, 9] {
        let result = select.query_on(&conn, [id]).unwrap();
        assert_eq!(result.columns, ["value", "k", "value"]);
        assert_eq!(
            result.rows,
            conn.query_with(select.sql(), [id]).unwrap().rows
        );
    }
    let by_tag = conn.prepare("SELECT * FROM entries WHERE tag = ?").unwrap();
    assert_eq!(by_tag.query_on(&conn, [1]).unwrap().rows.len(), 3);
    conn.begin().unwrap();
    conn.execute("UPDATE entries SET id = 8 WHERE id = 1")
        .unwrap();
    assert!(select.query_on(&conn, [1]).unwrap().rows.is_empty());
    assert_eq!(select.query_on(&conn, [8]).unwrap().rows.len(), 1);
    conn.rollback().unwrap();
    assert_eq!(select.query_on(&conn, [1]).unwrap().rows.len(), 1);
}

#[test]
fn a_limited_sort_uses_the_result_name_before_the_table_column() {
    let mut conn = Database::in_memory().connect();
    conn.execute("CREATE TABLE a (id INTEGER, price INTEGER)")
        .unwrap();
    conn.execute("INSERT INTO a VALUES (1,3), (2,2), (3,1)")
        .unwrap();

    // The column hidden by the alias would put the rows in the opposite order.
    for index in [None, Some("price"), Some("id")] {
        if let Some(column) = index {
            conn.execute(&format!("CREATE INDEX by_{column} ON a ({column})"))
                .unwrap();
        }
        for select in [
            "SELECT id AS price FROM a",
            "SELECT id AS price FROM (SELECT id FROM a) t",
            "WITH t AS (SELECT id FROM a) SELECT id AS price FROM t",
            "SELECT id AS price FROM a WHERE id > 0",
            "SELECT id + 0 AS price FROM a",
        ] {
            let sql = format!("{select} ORDER BY price LIMIT 1");
            assert_eq!(integers(&conn, &sql), [1], "{sql}, index {index:?}");
            let sql = format!("{select} ORDER BY price DESC LIMIT 2 OFFSET 1");
            assert_eq!(integers(&conn, &sql), [2, 1], "{sql}, index {index:?}");
        }
        // A limit on the aggregate is not a limit on its input.
        let sql = "SELECT COUNT(*) AS price FROM a ORDER BY price LIMIT 1";
        assert_eq!(integers(&conn, sql), [3]);
    }

    // Ties keep their insertion order even when an index is read backwards.
    conn.execute("INSERT INTO a VALUES (3,4)").unwrap();
    let sql = "SELECT price, id AS price_key FROM a ORDER BY price_key DESC LIMIT 1";
    assert!(matches!(
        conn.plan_select(sql).unwrap(),
        PhysicalPlan::IndexOrderLimit { .. }
    ));
    assert_eq!(integers(&conn, sql), [1]);
}

#[test]
fn limited_numeric_order_keeps_ties_nulls_aliases_and_offsets() {
    let mut conn = Database::in_memory().connect();
    conn.execute("CREATE TABLE scores (label TEXT, points REAL, seq INTEGER)")
        .unwrap();
    conn.execute("INSERT INTO scores VALUES ('z',2.5,1), ('y',2.5,3), ('a',2.5,2), ('b',0.5,4), ('c',NULL,5), ('d',NULL,6), ('e',3.0,7)").unwrap();
    for order in [
        "p DESC, label",
        "p NULLS LAST, seq DESC",
        "seq DESC, p",
        "p DESC NULLS FIRST, label DESC",
    ] {
        let sql = format!("SELECT label, points AS p, seq FROM scores ORDER BY {order}");
        let all = conn.query(&sql).unwrap();
        for offset in 0..=7 {
            let limited = conn
                .query(&format!("{sql} LIMIT 2 OFFSET {offset}"))
                .unwrap();
            assert_eq!(limited.columns, all.columns);
            assert_eq!(
                limited.rows,
                all.rows[offset..(offset + 2).min(7)],
                "{sql} offset {offset}"
            );
        }
    }
}

/// The key of a row is looked at where it is stored, and only a row that may
/// be of the first is read: it has to be the same as all of them sorted.
#[test]
fn the_first_rows_are_those_of_the_whole_table_in_order() {
    let mut rng = common::Rng::new(common::seed(0x70b0));
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute("CREATE TABLE t (id INT PRIMARY KEY, s TEXT, n INT, r REAL, b BOOLEAN, x BLOB)")
        .unwrap();
    conn.execute("CREATE TABLE v (id INT PRIMARY KEY, s TEXT, u TEXT AS (UPPER(s)) VIRTUAL)")
        .unwrap();
    conn.begin().unwrap();
    for id in 1..=400 {
        let mut one = |value: String| match rng.below(6) {
            0 => "NULL".to_string(),
            _ => value,
        };
        let s = one(format!(
            "'{}'",
            ["", "a", "ab", "B", "é", "z"][id % 6].repeat(id % 4)
        ));
        let n = one(format!("{}", (id as i64 * 7919) % 41 - 20));
        let r = one(format!("{}.5", (id as i64 * 31) % 23 - 11));
        let b = one(["TRUE", "FALSE"][id % 2].to_string());
        let x = one(format!("x'{:02x}'", id * 13 % 29));
        conn.execute(&format!(
            "INSERT INTO t VALUES ({id}, {s}, {n}, {r}, {b}, {x})"
        ))
        .unwrap();
        conn.execute(&format!("INSERT INTO v (id, s) VALUES ({id}, {s})"))
            .unwrap();
    }
    conn.commit().unwrap();

    for (table, column) in [
        ("t", "s"),
        ("t", "n"),
        ("t", "r"),
        ("t", "b"),
        ("t", "x"),
        ("v", "s"),
        ("v", "u"),
    ] {
        for way in ["", "DESC", "NULLS LAST", "DESC NULLS FIRST"] {
            for filter in ["", "WHERE s > 'a'", "WHERE s IS NULL OR id > 200"] {
                let sorted = format!("SELECT * FROM {table} {filter} ORDER BY {column} {way}");
                let all = conn.query(&sorted).unwrap().rows;
                for (limit, offset) in [(1, 0), (10, 0), (7, 30), (4000, 3)] {
                    let sql = format!("{sorted} LIMIT {limit} OFFSET {offset}");
                    let plan = conn.plan_select(&sql).unwrap();
                    assert!(matches!(plan, PhysicalPlan::TopNTableScan { .. }), "{sql}");
                    let first: Vec<_> = all.iter().skip(offset).take(limit).cloned().collect();
                    assert_eq!(conn.query(&sql).unwrap().rows, first, "{sql}");
                }
            }
        }
    }
}
