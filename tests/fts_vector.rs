mod common;

use common::TempDir;
use ferrous_db::{DataType, Database, PhysicalPlan};

#[test]
fn fulltext_index_bm25_and_sql_functions_persist_and_track_dml() {
    let dir = TempDir::new();
    let path = dir.db_file();

    {
        let db = Database::open(&path).unwrap();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE articles (id INTEGER PRIMARY KEY, body TEXT NOT NULL)")
            .unwrap();
        conn.execute(
            "INSERT INTO articles VALUES \
             (1, 'Rust embedded database with WAL and B+Tree pages'), \
             (2, 'Python web framework tutorial for beginners'), \
             (3, 'Rust Rust systems programming and Rust database internals')",
        )
        .unwrap();
        conn.execute("CREATE FULLTEXT INDEX idx_articles_body ON articles (body)")
            .unwrap();

        // SQL scalar functions work in WHERE and ORDER BY.
        let rs = conn
            .query(
                "SELECT id FROM articles \
                 WHERE FTS_MATCH(body, 'rust database') \
                 ORDER BY FTS_SCORE(body, 'rust database') DESC",
            )
            .unwrap();
        assert_eq!(
            rs.rows,
            vec![
                vec![Some(DataType::Integer(3))],
                vec![Some(DataType::Integer(1))],
            ]
        );

        // Persisted inverted index Okapi BM25 search ranks row 3 ahead of row 1.
        let hits = conn
            .fts_search("idx_articles_body", "rust database", 5)
            .unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0, 3);
        assert_eq!(hits[1].0, 1);
        assert!(hits[0].1 > hits[1].1);

        // DML updates & deletes keep the inverted index synchronized!
        conn.execute("INSERT INTO articles VALUES (4, 'Database WAL checkpointing in Rust')")
            .unwrap();
        conn.execute("DELETE FROM articles WHERE id = 3").unwrap();
        conn.execute("UPDATE articles SET body = 'Java enterprise server' WHERE id = 1")
            .unwrap();

        let hits2 = conn.fts_search("idx_articles_body", "rust", 5).unwrap();
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].0, 4);
    }

    // Reopen from disk and verify FTS index survived persistence + physical integrity.
    let db = Database::open(&path).unwrap();
    let mut conn = db.connect();
    let hits = conn
        .fts_search("idx_articles_body", "checkpointing", 5)
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].0, 4);
    let report = conn.check_physical_integrity().unwrap();
    assert!(report.total_pages >= 2);

    conn.execute("DROP INDEX idx_articles_body").unwrap();
    assert!(conn.fts_search("idx_articles_body", "rust", 5).is_err());
}

#[test]
fn vector_sql_functions_and_persisted_hnsw_index_recall_and_dml() {
    let dir = TempDir::new();
    let path = dir.db_file();

    {
        let db = Database::open(&path).unwrap();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT, emb VECTOR)")
            .unwrap();
        conn.execute(
            "INSERT INTO items VALUES \
             (1, 'north', VEC('[1.0, 0.0, 0.0]')), \
             (2, 'east',  VEC('[0.0, 1.0, 0.0]')), \
             (3, 'up',    VEC('[0.0, 0.0, 1.0]')), \
             (4, 'ne',    VEC('[0.9, 0.1, 0.0]'))",
        )
        .unwrap();

        // Scalar vector SQL functions: VEC_DIMS, VEC_NORM, VEC_DOT, VEC_COSINE_DISTANCE, VEC_L2_DISTANCE.
        let dims = conn
            .query("SELECT VEC_DIMS(emb), VEC_DOT(emb, VEC('[1, 0, 0]')) FROM items WHERE id = 1")
            .unwrap();
        assert_eq!(dims.rows[0][0], Some(DataType::Integer(3)));

        let nearest_sql = conn
            .query(
                "SELECT label FROM items \
                 ORDER BY VEC_COSINE_DISTANCE(emb, VEC('[0.95, 0.05, 0.0]')) ASC LIMIT 2",
            )
            .unwrap();
        assert_eq!(
            nearest_sql.rows,
            vec![
                vec![Some(DataType::Text("north".into()))],
                vec![Some(DataType::Text("ne".into()))],
            ]
        );

        // Build persisted HNSW index.
        conn.execute("CREATE VECTOR INDEX idx_items_emb ON items (emb) USING cosine")
            .unwrap();

        let ann = conn
            .vector_search("idx_items_emb", &[0.95, 0.05, 0.0], 2)
            .unwrap();
        assert_eq!(ann.len(), 2);
        let ids: Vec<i64> = ann.iter().map(|(id, _)| *id).collect();
        assert!(ids.contains(&1) && ids.contains(&4));

        // DML updates & deletes maintain the persisted HNSW graph.
        conn.execute("INSERT INTO items VALUES (5, 'exact', VEC('[0.95, 0.05, 0.0]'))")
            .unwrap();
        conn.execute("DELETE FROM items WHERE id = 1").unwrap();
    }

    // Reopen from disk and verify persisted HNSW index & physical integrity!
    let db = Database::open(&path).unwrap();
    let mut conn = db.connect();
    let ann = conn
        .vector_search("idx_items_emb", &[0.95, 0.05, 0.0], 2)
        .unwrap();
    assert_eq!(ann[0].0, 5);
    assert!(ann[0].1 < 1e-5);
    let report = conn.check_physical_integrity().unwrap();
    assert!(report.total_pages >= 2);

    conn.execute("DROP TABLE items").unwrap();
    let report2 = conn.check_physical_integrity().unwrap();
    assert!(report2.total_pages >= 2);
}

#[test]
fn planner_routes_sql_fts_match_and_vector_knn_and_supports_prefix_negation() {
    let dir = TempDir::new();
    let path = dir.db_file();
    let db = Database::open(&path).unwrap();
    let mut conn = db.connect();

    // 1. FTS prefix (`rust*`) & exclusion (`-java`) routed through FullTextIndexScan.
    conn.execute("CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT NOT NULL)")
        .unwrap();
    conn.execute("CREATE FULLTEXT INDEX idx_docs_fts ON docs (body)")
        .unwrap();
    conn.execute(
        "INSERT INTO docs VALUES \
         (1, 'Rustacean storage engine with BTree'), \
         (2, 'Rusty Java bridge for legacy apps'), \
         (3, 'Rust database with WAL and MVCC'), \
         (4, 'Python scripting guide')",
    )
    .unwrap();

    let fts_sql = "SELECT id FROM docs WHERE FTS_MATCH(body, 'rust* -java') ORDER BY id";
    let plan = conn.plan_select(fts_sql).unwrap();
    assert!(
        matches!(plan, PhysicalPlan::FullTextIndexScan { .. }),
        "expected FullTextIndexScan, got: {}",
        plan.describe()
    );
    let rs = conn.query(fts_sql).unwrap();
    assert_eq!(
        rs.rows,
        vec![
            vec![Some(DataType::Integer(1))],
            vec![Some(DataType::Integer(3))],
        ]
    );

    // BM25 index search also supports prefix and negation with zero table row fetches.
    let bm25_hits = conn.fts_search("idx_docs_fts", "rust* -java", 10).unwrap();
    let hit_ids: Vec<i64> = bm25_hits.iter().map(|(id, _)| *id).collect();
    assert_eq!(hit_ids.len(), 2);
    assert!(hit_ids.contains(&1) && hit_ids.contains(&3));

    // 2. Vector HNSW incremental build on empty table + SQL VectorKnnScan routing.
    conn.execute(
        "CREATE TABLE emb_items (id INTEGER PRIMARY KEY, label TEXT, emb VECTOR NOT NULL)",
    )
    .unwrap();
    conn.execute("CREATE VECTOR INDEX idx_emb ON emb_items (emb) USING cosine")
        .unwrap();
    conn.execute(
        "INSERT INTO emb_items VALUES \
         (1, 'x_axis', VEC('[1.0, 0.0, 0.0]')), \
         (2, 'y_axis', VEC('[0.0, 1.0, 0.0]')), \
         (3, 'z_axis', VEC('[0.0, 0.0, 1.0]')), \
         (4, 'near_x', VEC('[0.98, 0.02, 0.0]'))",
    )
    .unwrap();

    let knn_sql = "SELECT label FROM emb_items \
                   ORDER BY VEC_COSINE_DISTANCE(emb, VEC('[0.98, 0.02, 0.0]')) ASC LIMIT 2";
    let knn_plan = conn.plan_select(knn_sql).unwrap();
    assert!(
        matches!(knn_plan, PhysicalPlan::VectorKnnScan { .. }),
        "expected VectorKnnScan, got: {}",
        knn_plan.describe()
    );
    let knn_rs = conn.query(knn_sql).unwrap();
    assert_eq!(
        knn_rs.rows,
        vec![
            vec![Some(DataType::Text("near_x".into()))],
            vec![Some(DataType::Text("x_axis".into()))],
        ]
    );

    // Aliased distance expression in ORDER BY also routes to HNSW VectorKnnScan.
    let alias_sql = "SELECT label, VEC_COSINE_DISTANCE(emb, VEC('[0.0, 0.99, 0.01]')) AS dist \
                     FROM emb_items ORDER BY dist ASC LIMIT 1";
    let alias_plan = conn.plan_select(alias_sql).unwrap();
    assert!(
        matches!(alias_plan, PhysicalPlan::VectorKnnScan { .. }),
        "expected VectorKnnScan for aliased ORDER BY, got: {}",
        alias_plan.describe()
    );
    let alias_rs = conn.query(alias_sql).unwrap();
    assert_eq!(alias_rs.rows[0][0], Some(DataType::Text("y_axis".into())));

    // Incremental UPDATE & DELETE on binary paged HNSW remain accurate.
    conn.execute("UPDATE emb_items SET emb = VEC('[0.0, 0.0, 1.0]') WHERE id = 4")
        .unwrap();
    conn.execute("DELETE FROM emb_items WHERE id = 1").unwrap();
    let after_rs = conn.query(knn_sql).unwrap();
    assert_eq!(after_rs.rows.len(), 2);
    assert_ne!(after_rs.rows[0][0], Some(DataType::Text("x_axis".into())));
}
