//! Phase 6 example: Hybrid agent memory combining Full-Text (BM25) and Vector
//! (cosine distance) search in a single Reciprocal Rank Fusion (RRF) ranking.
//!
//! Demonstrates both:
//! 1. Pure SQL RRF recipe using `FTS_MATCH`, `FTS_SCORE`, `VEC_COSINE_DISTANCE`,
//!    CTEs, and `ROW_NUMBER() OVER (...)`.
//! 2. Indexed `Connection::hybrid_search` combining persisted `FULLTEXT` (BM25)
//!    and `VECTOR` (HNSW) indexes directly.
//!
//! Run with: `cargo run --release --example hybrid_search`

use std::time::Instant;

use ferrous_db::{DataType, Database, Param};

fn make_embedding(topic_idx: usize, noise: f32) -> [f32; 4] {
    let mut v = [noise * 0.05; 4];
    v[topic_idx % 4] = 1.0;
    let norm = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2] + v[3] * v[3]).sqrt();
    [v[0] / norm, v[1] / norm, v[2] / norm, v[3] / norm]
}

fn fmt_vec(v: &[f32; 4]) -> String {
    format!("[{:.4}, {:.4}, {:.4}, {:.4}]", v[0], v[1], v[2], v[3])
}

fn main() {
    let db = Database::in_memory();
    let mut conn = db.connect();

    conn.execute(
        "CREATE TABLE memories (\
            id INTEGER PRIMARY KEY, \
            topic TEXT NOT NULL, \
            body TEXT NOT NULL, \
            embedding VECTOR NOT NULL\
        )",
    )
    .unwrap();
    conn.execute("CREATE FULLTEXT INDEX idx_mem_fts ON memories (body)")
        .unwrap();
    conn.execute("CREATE VECTOR INDEX idx_mem_vec ON memories (embedding) USING cosine")
        .unwrap();

    let topics = [
        ("storage", "paged btree wal checksum snapshot isolation"),
        ("sql", "strict types parser planner window functions"),
        ("mcp", "jsonrpc stdio agent schema preview undo"),
        ("branch", "copy branch diff restore point rollback"),
    ];

    conn.begin().unwrap();
    for i in 1..=500i64 {
        let tid = (i as usize) % topics.len();
        let (topic, keywords) = topics[tid];
        let body = if i == 42 {
            "FerrousDB paged WAL snapshot isolation with safe agent preview and MCP".to_string()
        } else {
            format!("memory entry {i} about {topic}: {keywords}")
        };
        let emb = make_embedding(tid, ((i % 7) as f32) - 3.0);
        let emb_str = fmt_vec(&emb);
        conn.execute_with(
            "INSERT INTO memories VALUES (?, ?, ?, VEC(?))",
            [
                Param::from(i),
                Param::from(topic),
                Param::from(body.as_str()),
                Param::from(emb_str.as_str()),
            ],
        )
        .unwrap();
    }
    conn.commit().unwrap();

    let query_text = "snapshot isolation agent";
    let query_vec = make_embedding(0, 0.0);
    let query_vec_str = fmt_vec(&query_vec);

    // 1. Pure SQL Reciprocal Rank Fusion (RRF) recipe
    let rrf_sql = format!(
        "WITH \
           fts_scores AS ( \
             SELECT id, FTS_SCORE(body, '{query_text}') AS s_fts \
             FROM memories \
             WHERE FTS_MATCH(body, '{query_text}') \
           ), \
           fts_ranked AS ( \
             SELECT id, ROW_NUMBER() OVER (ORDER BY s_fts DESC) AS r_fts \
             FROM fts_scores \
           ), \
           vec_top AS ( \
             SELECT id, VEC_COSINE_DISTANCE(embedding, VEC('{query_vec_str}')) AS dist \
             FROM memories \
             ORDER BY VEC_COSINE_DISTANCE(embedding, VEC('{query_vec_str}')) ASC \
             LIMIT 20 \
           ), \
           vec_ranked AS ( \
             SELECT id, ROW_NUMBER() OVER (ORDER BY dist ASC) AS r_vec \
             FROM vec_top \
           ) \
         SELECT \
           m.id, \
           m.body, \
           COALESCE(1.0 / (60.0 + f.r_fts), 0.0) + COALESCE(1.0 / (60.0 + v.r_vec), 0.0) AS rrf_score \
         FROM memories AS m \
         LEFT JOIN fts_ranked AS f ON f.id = m.id \
         LEFT JOIN vec_ranked AS v ON v.id = m.id \
         WHERE f.id IS NOT NULL OR v.id IS NOT NULL \
         ORDER BY rrf_score DESC, m.id ASC \
         LIMIT 5"
    );

    let t_sql = Instant::now();
    let rs = conn.query(&rrf_sql).unwrap();
    let sql_ms = t_sql.elapsed().as_secs_f64() * 1000.0;
    println!("Pure SQL RRF (500 docs): {:.2} ms", sql_ms);
    for row in &rs.rows {
        println!("  id={:?} score={:?} body={:?}", row[0], row[2], row[1]);
    }
    assert!(!rs.rows.is_empty());

    // 2. Indexed Connection::hybrid_search (persisted FTS + HNSW)
    let t_idx = Instant::now();
    let hits = conn
        .hybrid_search(
            "idx_mem_fts",
            "idx_mem_vec",
            query_text,
            &query_vec,
            5,
            60.0,
        )
        .unwrap();
    let idx_ms = t_idx.elapsed().as_secs_f64() * 1000.0;
    println!("Indexed hybrid_search (500 docs): {:.2} ms", idx_ms);
    for (row_id, score) in &hits {
        println!("  row_id={row_id} rrf_score={score:.6}");
    }
    assert!(!hits.is_empty());
    // Document 42 matches BOTH the text query ("snapshot isolation agent") and storage vector.
    assert!(
        rs.rows.iter().any(|r| r[0] == Some(DataType::Integer(42)))
            || hits.iter().any(|(id, _)| *id == 42),
        "expected hybrid hit #42 in top results"
    );
}
