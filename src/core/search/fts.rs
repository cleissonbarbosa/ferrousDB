//! Full-Text Search (FTS) with Unicode tokenization, Okapi BM25 ranking,
//! and a persisted inverted index stored in a paged `IndexBTree`.

use std::collections::{BTreeMap, BTreeSet};

use ferrous_storage::{btree::IndexBTree, pager::PageReader, PageId, RowId};
use serde::{Deserialize, Serialize};

use crate::{
    core::{
        error_handling::FerrousDBError,
        paged::{table_get_row, PagedWriteTx, TableMeta},
    },
    DataType,
};

/// Okapi BM25 tuning constants (Lucene / Tantivy standard defaults).
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;

/// Metadata persisted in `CatalogEntry::sql` for `CatalogKind::FullTextIndex`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct FullTextIndexMeta {
    pub(crate) object_id: u64,
    pub(crate) name: String,
    pub(crate) table: String,
    pub(crate) column: String,
    pub(crate) root_page: PageId,
    #[serde(skip)]
    pub(crate) dirty: bool,
}

#[derive(Serialize, Deserialize)]
struct FullTextSqlPayload {
    table: String,
    column: String,
}

impl FullTextIndexMeta {
    pub(crate) fn encode_meta_blob(&self) -> Vec<u8> {
        serde_json::to_vec(&FullTextSqlPayload {
            table: self.table.clone(),
            column: self.column.clone(),
        })
        .unwrap_or_default()
    }

    pub(crate) fn decode_catalog_entry(
        entry: ferrous_storage::CatalogEntry,
    ) -> Result<Self, FerrousDBError> {
        let payload: FullTextSqlPayload =
            serde_json::from_slice(&entry.meta_blob).map_err(|e| {
                FerrousDBError::CorruptDatabase {
                    path: "<catalog>".to_string(),
                    reason: format!("corrupt fulltext index metadata: {e}"),
                }
            })?;
        Ok(Self {
            object_id: entry.object_id,
            name: entry.name,
            table: payload.table,
            column: payload.column,
            root_page: entry.root_page,
            dirty: false,
        })
    }
}

/// Splits `text` into lowercase alphanumeric tokens.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Returns per-term frequencies and total token length for `text`.
pub(crate) fn term_frequencies(text: &str) -> (BTreeMap<String, u32>, usize) {
    let tokens = tokenize(text);
    let len = tokens.len();
    let mut freq = BTreeMap::new();
    for tok in tokens {
        *freq.entry(tok).or_insert(0) += 1;
    }
    (freq, len)
}

/// Returns `true` if `text` contains every distinct token of `query`.
pub fn fts_matches(text: &str, query: &str) -> bool {
    let q_tokens = tokenize(query);
    if q_tokens.is_empty() {
        return false;
    }
    let doc_terms: BTreeSet<String> = tokenize(text).into_iter().collect();
    q_tokens.iter().all(|t| doc_terms.contains(t))
}

/// Computes a standalone BM25-inspired relevance score for a single document
/// text against `query` (used by SQL `FTS_SCORE(text, query)`).
pub fn fts_relevance_score(text: &str, query: &str) -> f64 {
    let q_terms: BTreeSet<String> = tokenize(query).into_iter().collect();
    if q_terms.is_empty() {
        return 0.0;
    }
    let (tf_map, doc_len) = term_frequencies(text);
    if doc_len == 0 {
        return 0.0;
    }
    let avg_dl = 32.0;
    let dl = doc_len as f64;
    let mut matched = 0usize;
    let mut score = 0.0f64;
    for term in &q_terms {
        if let Some(&tf) = tf_map.get(term) {
            matched += 1;
            let tf_f = f64::from(tf);
            let denom = tf_f + BM25_K1 * (1.0 - BM25_B + BM25_B * (dl / avg_dl));
            score += (tf_f * (BM25_K1 + 1.0)) / denom;
        }
    }
    if matched == 0 {
        0.0
    } else {
        let coverage = (matched as f64) / (q_terms.len() as f64);
        score * (0.5 + 0.5 * coverage)
    }
}

/// Standard Okapi BM25 score for one document inside a corpus of `total_docs`.
pub(crate) fn bm25_score_doc(
    query_terms: &[String],
    doc_tf: &BTreeMap<String, u32>,
    doc_len: usize,
    avg_dl: f64,
    total_docs: usize,
    df_map: &BTreeMap<String, usize>,
) -> f64 {
    if total_docs == 0 || doc_len == 0 || query_terms.is_empty() {
        return 0.0;
    }
    let n = total_docs as f64;
    let dl = doc_len as f64;
    let avg = avg_dl.max(1.0);
    let mut total = 0.0f64;
    for term in query_terms {
        let Some(&tf) = doc_tf.get(term) else {
            continue;
        };
        let df = *df_map.get(term).unwrap_or(&0) as f64;
        let idf = (((n - df + 0.5) / (df + 0.5)) + 1.0).ln();
        let tf_f = f64::from(tf);
        let denom = tf_f + BM25_K1 * (1.0 - BM25_B + BM25_B * (dl / avg));
        total += idf * ((tf_f * (BM25_K1 + 1.0)) / denom);
    }
    total
}

/// Prefix-free posting key `[term_utf8..., 0x00, row_id_sortable_be_8bytes]`.
fn posting_key(term: &str, row_id: RowId) -> Vec<u8> {
    let mut key = Vec::with_capacity(term.len() + 9);
    key.extend_from_slice(term.as_bytes());
    key.push(0x00);
    let sortable = (row_id as u64) ^ (1u64 << 63);
    key.extend_from_slice(&sortable.to_be_bytes());
    key
}

fn posting_prefix(term: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(term.len() + 1);
    key.extend_from_slice(term.as_bytes());
    key.push(0x00);
    key
}

fn decode_posting_row_id(key: &[u8], prefix_len: usize) -> Option<RowId> {
    if key.len() != prefix_len + 8 {
        return None;
    }
    let sortable = u64::from_be_bytes(key[prefix_len..prefix_len + 8].try_into().ok()?);
    Some((sortable ^ (1u64 << 63)) as RowId)
}

/// Inserts all unique tokens of `text` for `row_id` into a persisted FTS `IndexBTree`.
pub(crate) fn index_document(
    tx: &mut PagedWriteTx,
    root: &mut PageId,
    row_id: RowId,
    text: &str,
) -> Result<(), FerrousDBError> {
    let unique_terms: BTreeSet<String> = tokenize(text).into_iter().collect();
    for term in unique_terms {
        let key = posting_key(&term, row_id);
        let _ = tx.index_insert(root, &key)?;
    }
    Ok(())
}

/// Removes all unique tokens of `text` for `row_id` from a persisted FTS `IndexBTree`.
pub(crate) fn remove_document(
    tx: &mut PagedWriteTx,
    root: &mut PageId,
    row_id: RowId,
    text: &str,
) -> Result<(), FerrousDBError> {
    let unique_terms: BTreeSet<String> = tokenize(text).into_iter().collect();
    for term in unique_terms {
        let key = posting_key(&term, row_id);
        let _ = tx.index_delete(root, &key)?;
    }
    Ok(())
}

/// Queries a persisted FTS inverted `IndexBTree` and ranks matching rows by
/// Okapi BM25 descending.
pub(crate) fn search_fts_index<R: PageReader>(
    reader: &R,
    fts_root: PageId,
    table: &TableMeta,
    col_idx: usize,
    query: &str,
    limit: usize,
) -> Result<Vec<(RowId, f64)>, FerrousDBError> {
    let unique_query: Vec<String> = {
        let set: BTreeSet<String> = tokenize(query).into_iter().collect();
        set.into_iter().collect()
    };
    if unique_query.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }

    // 1. Probe the persisted inverted B+Tree for each query term to collect
    //    posting lists and exact document frequencies (DF).
    let mut df_map: BTreeMap<String, usize> = BTreeMap::new();
    let mut candidate_rows: BTreeSet<RowId> = BTreeSet::new();
    for term in &unique_query {
        let prefix = posting_prefix(term);
        let mut cursor = IndexBTree::cursor_seek_ge(reader, fts_root, &prefix)?;
        let mut df = 0usize;
        while let Some(key) = cursor.current(reader)? {
            if !key.starts_with(&prefix) {
                break;
            }
            if let Some(row_id) = decode_posting_row_id(&key, prefix.len()) {
                df += 1;
                candidate_rows.insert(row_id);
            }
            if !cursor.next(reader)? {
                break;
            }
        }
        df_map.insert(term.clone(), df);
    }

    if candidate_rows.is_empty() {
        return Ok(Vec::new());
    }

    let total_docs = (table.row_count as usize).max(candidate_rows.len());

    // 2. Fetch candidate rows directly by row_id from the table B+Tree.
    let mut docs: Vec<(RowId, BTreeMap<String, u32>, usize)> =
        Vec::with_capacity(candidate_rows.len());
    let mut total_len = 0usize;
    for row_id in candidate_rows {
        let Some(row) = table_get_row(reader, table, row_id)? else {
            continue;
        };
        if let Some(Some(DataType::Text(text))) = row.values.get(col_idx) {
            let (tf, len) = term_frequencies(text);
            total_len += len;
            docs.push((row_id, tf, len));
        }
    }

    if docs.is_empty() {
        return Ok(Vec::new());
    }
    let avg_dl = (total_len as f64) / (docs.len() as f64);

    // 3. Score each candidate with Okapi BM25 and return top-limit.
    let mut scored: Vec<(RowId, f64)> = docs
        .into_iter()
        .map(|(row_id, tf, len)| {
            let score = bm25_score_doc(&unique_query, &tf, len, avg_dl, total_docs, &df_map);
            (row_id, score)
        })
        .filter(|(_, s)| *s > 0.0)
        .collect();

    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    scored.truncate(limit);
    Ok(scored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_and_bm25_ranks_more_relevant_doc_higher() {
        assert_eq!(tokenize("Hello, Rust-2026!"), vec!["hello", "rust", "2026"]);
        assert!(fts_matches("Rust database engine with WAL", "rust wal"));
        assert!(!fts_matches("Rust database engine", "python"));

        let s1 = fts_relevance_score("rust rust embedded database", "rust database");
        let s2 = fts_relevance_score("python script with rust mention", "rust database");
        assert!(s1 > s2 && s2 > 0.0);
    }
}
