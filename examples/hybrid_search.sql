-- Phase 6: Hybrid full-text (BM25) + vector (cosine distance) search in one
-- Reciprocal Rank Fusion (RRF) query.
-- Run with: ferrousdb :memory: < examples/hybrid_search.sql (or a file path)

CREATE TABLE memories (
    id INTEGER PRIMARY KEY,
    body TEXT NOT NULL,
    embedding VECTOR NOT NULL
);

CREATE FULLTEXT INDEX idx_mem_fts ON memories (body);
CREATE VECTOR INDEX idx_mem_vec ON memories (embedding) USING cosine;

INSERT INTO memories VALUES
    (1, 'FerrousDB uses a paged B+Tree with WAL snapshot isolation', VEC('[0.95, 0.05, 0.0]')),
    (2, 'MCP server exposes schema, query, preview, undo, branch, and diff', VEC('[0.10, 0.90, 0.0]')),
    (3, 'Safe agent memory combines full-text BM25 with vector embeddings', VEC('[0.70, 0.70, 0.1]')),
    (4, 'Branches copy the database file and compare schema and rows', VEC('[0.05, 0.15, 0.98]'));

WITH
  fts_scores AS (
    SELECT id, FTS_SCORE(body, 'agent memory vector') AS s_fts
    FROM memories
    WHERE FTS_MATCH(body, 'agent memory vector')
  ),
  fts_ranked AS (
    SELECT id, ROW_NUMBER() OVER (ORDER BY s_fts DESC) AS r_fts
    FROM fts_scores
  ),
  vec_top AS (
    SELECT id, VEC_COSINE_DISTANCE(embedding, VEC('[0.75, 0.65, 0.1]')) AS dist
    FROM memories
    ORDER BY VEC_COSINE_DISTANCE(embedding, VEC('[0.75, 0.65, 0.1]')) ASC
    LIMIT 10
  ),
  vec_ranked AS (
    SELECT id, ROW_NUMBER() OVER (ORDER BY dist ASC) AS r_vec
    FROM vec_top
  )
SELECT
  m.id,
  m.body,
  COALESCE(1.0 / (60.0 + f.r_fts), 0.0) + COALESCE(1.0 / (60.0 + v.r_vec), 0.0) AS rrf_score
FROM memories AS m
LEFT JOIN fts_ranked AS f ON f.id = m.id
LEFT JOIN vec_ranked AS v ON v.id = m.id
WHERE f.id IS NOT NULL OR v.id IS NOT NULL
ORDER BY rrf_score DESC, m.id ASC
LIMIT 5;
