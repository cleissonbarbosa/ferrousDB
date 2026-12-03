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
