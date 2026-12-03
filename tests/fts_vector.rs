mod common;

use common::TempDir;
use ferrous_db::{DataType, Database};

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
