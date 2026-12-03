//! Modern search workloads: Full-Text Search (Okapi BM25 inverted index) and
//! Vector Search (`VEC_*` functions and persisted HNSW graph index).

pub(crate) mod fts;
pub(crate) mod vector;
