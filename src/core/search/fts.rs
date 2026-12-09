//! Full-Text Search (FTS) with Unicode tokenization, Okapi BM25 ranking,
//! and a persisted inverted index stored in a paged `IndexBTree`.

use std::collections::{BTreeMap, BTreeSet};

use ferrous_storage::{btree::IndexBTree, pager::PageReader, PageId, RowId};
use serde::{Deserialize, Serialize};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

use crate::core::{
    error_handling::FerrousDBError,
    paged::{table_scan_all, PagedWriteTx, TableMeta},
    row::DataType,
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
    #[serde(default)]
    pub(crate) folded: bool,
    #[serde(skip)]
    pub(crate) dirty: bool,
}

#[derive(Serialize, Deserialize)]
struct FullTextSqlPayload {
    table: String,
    column: String,
    #[serde(default)]
    folded: bool,
}

impl FullTextIndexMeta {
    pub(crate) fn encode_meta_blob(&self) -> Vec<u8> {
        serde_json::to_vec(&FullTextSqlPayload {
            table: self.table.clone(),
            column: self.column.clone(),
            folded: self.folded,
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
            folded: payload.folded,
            dirty: false,
        })
    }
}

/// Splits `text` into lowercase alphanumeric tokens with diacritics folded.
pub fn tokenize(text: &str) -> Vec<String> {
    if text.is_ascii() {
        return alphanumeric_tokens(text.chars());
    }
    let normalized = text.nfd().filter(|&ch| !is_combining_mark(ch));
    alphanumeric_tokens(normalized.nfc())
}

fn alphanumeric_tokens(chars: impl Iterator<Item = char>) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in chars {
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
    frequencies(tokenize(text))
}

fn index_frequencies(text: &str, folded: bool) -> (BTreeMap<String, u32>, usize) {
    if folded {
        term_frequencies(text)
    } else {
        frequencies(alphanumeric_tokens(text.chars()))
    }
}

fn frequencies(tokens: Vec<String>) -> (BTreeMap<String, u32>, usize) {
    let len = tokens.len();
    let mut freq = BTreeMap::new();
    for tok in tokens {
        *freq.entry(tok).or_insert(0) += 1;
    }
    (freq, len)
}

/// Parses a search query into `(required_terms, required_prefixes, excluded_terms)`.
/// Supports `prefix*` wildcard matching and `-excluded` negation.
pub(crate) fn parse_fts_query(query: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut required = BTreeSet::new();
    let mut prefixes = BTreeSet::new();
    let mut excluded = BTreeSet::new();
    for raw in query.split_whitespace() {
        if let Some(rest) = raw.strip_prefix('-') {
            for tok in tokenize(rest) {
                excluded.insert(tok);
            }
        } else if let Some(rest) = raw.strip_suffix('*') {
            for tok in tokenize(rest) {
                prefixes.insert(tok);
            }
        } else {
            for tok in tokenize(raw) {
                required.insert(tok);
            }
        }
    }
    (
        required.into_iter().collect(),
        prefixes.into_iter().collect(),
        excluded.into_iter().collect(),
    )
}

/// Returns `true` if `text` matches `query` (supports plain terms, `prefix*`,
/// and `-excluded` negation).
pub fn fts_matches(text: &str, query: &str) -> bool {
    let (required, prefixes, excluded) = parse_fts_query(query);
    if required.is_empty() && prefixes.is_empty() {
        return false;
    }
    let doc_terms: BTreeSet<String> = tokenize(text).into_iter().collect();
    if excluded.iter().any(|t| doc_terms.contains(t)) {
        return false;
    }
    let req_ok = required.iter().all(|t| doc_terms.contains(t));
    let pref_ok = prefixes
        .iter()
        .all(|p| doc_terms.iter().any(|dt| dt.starts_with(p)));
    req_ok && pref_ok
}

/// Computes a standalone BM25-inspired relevance score for a single document
/// text against `query` (used by SQL `FTS_SCORE(text, query)`).
pub fn fts_relevance_score(text: &str, query: &str) -> f64 {
    let (required, prefixes, excluded) = parse_fts_query(query);
    let q_terms: BTreeSet<String> = required.into_iter().chain(prefixes).collect();
    if q_terms.is_empty() {
        return 0.0;
    }
    let (tf_map, doc_len) = term_frequencies(text);
    if doc_len == 0 || excluded.iter().any(|t| tf_map.contains_key(t)) {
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

/// Document-length index entry: `[0x00, row_id_sortable_be_8B, doc_len_be_4B]`.
fn doc_len_key(row_id: RowId, doc_len: u32) -> Vec<u8> {
    let mut key = Vec::with_capacity(13);
    key.push(0x00);
    let sortable = (row_id as u64) ^ (1u64 << 63);
    key.extend_from_slice(&sortable.to_be_bytes());
    key.extend_from_slice(&doc_len.to_be_bytes());
    key
}

fn doc_len_prefix(row_id: RowId) -> [u8; 9] {
    let mut key = [0u8; 9];
    key[0] = 0x00;
    let sortable = (row_id as u64) ^ (1u64 << 63);
    key[1..9].copy_from_slice(&sortable.to_be_bytes());
    key
}

/// Prefix-free posting key with inline term frequency:
/// `[0x01, term_utf8..., 0x00, row_id_sortable_be_8B, tf_be_4B]`.
fn posting_key(term: &str, row_id: RowId, tf: u32) -> Vec<u8> {
    let mut key = Vec::with_capacity(term.len() + 14);
    key.push(0x01);
    key.extend_from_slice(term.as_bytes());
    key.push(0x00);
    let sortable = (row_id as u64) ^ (1u64 << 63);
    key.extend_from_slice(&sortable.to_be_bytes());
    key.extend_from_slice(&tf.to_be_bytes());
    key
}

fn posting_exact_prefix(term: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(term.len() + 2);
    key.push(0x01);
    key.extend_from_slice(term.as_bytes());
    key.push(0x00);
    key
}

fn posting_wildcard_prefix(prefix: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(prefix.len() + 1);
    key.push(0x01);
    key.extend_from_slice(prefix.as_bytes());
    key
}

fn decode_posting_tail(key: &[u8]) -> Option<(RowId, u32)> {
    // Expect `[0x01, term..., 0x00, row_id(8), tf(4)]`
    if key.len() < 14 || key[0] != 0x01 {
        return None;
    }
    let tail = key.len() - 12;
    if key[tail - 1] != 0x00 {
        return None;
    }
    let sortable = u64::from_be_bytes(key[tail..tail + 8].try_into().ok()?);
    let tf = u32::from_be_bytes(key[tail + 8..tail + 12].try_into().ok()?);
    Some(((sortable ^ (1u64 << 63)) as RowId, tf))
}

fn lookup_doc_len<R: PageReader>(
    reader: &R,
    fts_root: PageId,
    row_id: RowId,
) -> Result<Option<usize>, FerrousDBError> {
    let pref = doc_len_prefix(row_id);
    let cursor = IndexBTree::cursor_seek_ge(reader, fts_root, &pref)?;
    if let Some(key) = cursor.current(reader)? {
        if key.len() == 13 && key.starts_with(&pref) {
            let dl = u32::from_be_bytes(key[9..13].try_into().unwrap()) as usize;
            return Ok(Some(dl));
        }
    }
    Ok(None)
}

/// Inserts all `(term, tf)` postings and document length for `row_id` into a
/// persisted FTS `IndexBTree`.
pub(crate) fn index_document(
    tx: &mut PagedWriteTx,
    root: &mut PageId,
    row_id: RowId,
    text: &str,
    folded: bool,
) -> Result<(), FerrousDBError> {
    let (tf_map, doc_len) = index_frequencies(text, folded);
    let dl_key = doc_len_key(row_id, doc_len.min(u32::MAX as usize) as u32);
    let _ = tx.index_insert(root, &dl_key)?;
    for (term, tf) in tf_map {
        let key = posting_key(&term, row_id, tf);
        let _ = tx.index_insert(root, &key)?;
    }
    Ok(())
}

/// Removes all `(term, tf)` postings and document length for `row_id` from a
/// persisted FTS `IndexBTree`.
pub(crate) fn remove_document(
    tx: &mut PagedWriteTx,
    root: &mut PageId,
    row_id: RowId,
    text: &str,
    folded: bool,
) -> Result<(), FerrousDBError> {
    let (tf_map, doc_len) = index_frequencies(text, folded);
    let dl_key = doc_len_key(row_id, doc_len.min(u32::MAX as usize) as u32);
    let _ = tx.index_delete(root, &dl_key)?;
    for (term, tf) in tf_map {
        let key = posting_key(&term, row_id, tf);
        let _ = tx.index_delete(root, &key)?;
    }
    Ok(())
}

/// Probes the persisted FTS inverted `IndexBTree` and returns all matching
/// `RowId`s that satisfy every required term/prefix and contain no excluded
/// term (used by `CostBasedPlanner` for `WHERE FTS_MATCH(col, '...')`).
pub(crate) fn match_fts_index_row_ids<R: PageReader>(
    reader: &R,
    fts_root: PageId,
    query: &str,
) -> Result<Vec<RowId>, FerrousDBError> {
    let (required, prefixes, excluded) = parse_fts_query(query);
    if required.is_empty() && prefixes.is_empty() {
        return Ok(Vec::new());
    }

    let mut matched: Option<BTreeSet<RowId>> = None;
    for term in &required {
        let pref = posting_exact_prefix(term);
        let mut cursor = IndexBTree::cursor_seek_ge(reader, fts_root, &pref)?;
        let mut set = BTreeSet::new();
        while let Some(key) = cursor.current(reader)? {
            if !key.starts_with(&pref) {
                break;
            }
            if let Some((rid, _)) = decode_posting_tail(&key) {
                set.insert(rid);
            }
            if !cursor.next(reader)? {
                break;
            }
        }
        matched = Some(match matched {
            None => set,
            Some(prev) => prev.intersection(&set).copied().collect(),
        });
    }

    for p in &prefixes {
        let pref = posting_wildcard_prefix(p);
        let mut cursor = IndexBTree::cursor_seek_ge(reader, fts_root, &pref)?;
        let mut set = BTreeSet::new();
        while let Some(key) = cursor.current(reader)? {
            if !key.starts_with(&pref) {
                break;
            }
            if let Some((rid, _)) = decode_posting_tail(&key) {
                set.insert(rid);
            }
            if !cursor.next(reader)? {
                break;
            }
        }
        matched = Some(match matched {
            None => set,
            Some(prev) => prev.intersection(&set).copied().collect(),
        });
    }

    let mut result = matched.unwrap_or_default();
    if !result.is_empty() && !excluded.is_empty() {
        for term in &excluded {
            let pref = posting_exact_prefix(term);
            let mut cursor = IndexBTree::cursor_seek_ge(reader, fts_root, &pref)?;
            while let Some(key) = cursor.current(reader)? {
                if !key.starts_with(&pref) {
                    break;
                }
                if let Some((rid, _)) = decode_posting_tail(&key) {
                    result.remove(&rid);
                }
                if !cursor.next(reader)? {
                    break;
                }
            }
        }
    }
    Ok(result.into_iter().collect())
}

/// Queries a persisted FTS inverted `IndexBTree` and ranks matching rows by
/// Okapi BM25 descending — **scoring 100% from index postings (`df`, `tf`,
/// `doc_len`) without fetching or re-tokenizing table rows!**
pub(crate) fn search_fts_index<R: PageReader>(
    reader: &R,
    index: &FullTextIndexMeta,
    table: &TableMeta,
    col_idx: usize,
    query: &str,
    limit: usize,
) -> Result<Vec<(RowId, f64)>, FerrousDBError> {
    let (required, prefixes, excluded) = parse_fts_query(query);
    if (required.is_empty() && prefixes.is_empty()) || limit == 0 {
        return Ok(Vec::new());
    }
    if !index.folded {
        return search_legacy_index(
            reader, table, col_idx, &required, &prefixes, &excluded, limit,
        );
    }
    let fts_root = index.root_page;

    // 1. Probe persisted inverted B+Tree for each term/prefix to collect exact
    //    `(row_id -> term -> tf)` and `df` directly from index keys!
    let mut df_map: BTreeMap<String, usize> = BTreeMap::new();
    let mut per_doc_tf: BTreeMap<RowId, BTreeMap<String, u32>> = BTreeMap::new();
    let mut query_keys: Vec<String> = Vec::new();

    for term in &required {
        let pref = posting_exact_prefix(term);
        let mut cursor = IndexBTree::cursor_seek_ge(reader, fts_root, &pref)?;
        let mut df = 0usize;
        while let Some(key) = cursor.current(reader)? {
            if !key.starts_with(&pref) {
                break;
            }
            if let Some((row_id, tf)) = decode_posting_tail(&key) {
                df += 1;
                *per_doc_tf
                    .entry(row_id)
                    .or_default()
                    .entry(term.clone())
                    .or_insert(0) += tf;
            }
            if !cursor.next(reader)? {
                break;
            }
        }
        df_map.insert(term.clone(), df);
        query_keys.push(term.clone());
    }

    for p in &prefixes {
        let pref = posting_wildcard_prefix(p);
        let mut cursor = IndexBTree::cursor_seek_ge(reader, fts_root, &pref)?;
        let mut seen_docs = BTreeSet::new();
        while let Some(key) = cursor.current(reader)? {
            if !key.starts_with(&pref) {
                break;
            }
            if let Some((row_id, tf)) = decode_posting_tail(&key) {
                seen_docs.insert(row_id);
                *per_doc_tf
                    .entry(row_id)
                    .or_default()
                    .entry(p.clone())
                    .or_insert(0) += tf;
            }
            if !cursor.next(reader)? {
                break;
            }
        }
        df_map.insert(p.clone(), seen_docs.len());
        query_keys.push(p.clone());
    }

    // Remove excluded documents directly via inverted index probe.
    for ex in &excluded {
        let pref = posting_exact_prefix(ex);
        let mut cursor = IndexBTree::cursor_seek_ge(reader, fts_root, &pref)?;
        while let Some(key) = cursor.current(reader)? {
            if !key.starts_with(&pref) {
                break;
            }
            if let Some((row_id, _)) = decode_posting_tail(&key) {
                per_doc_tf.remove(&row_id);
            }
            if !cursor.next(reader)? {
                break;
            }
        }
    }

    if per_doc_tf.is_empty() {
        return Ok(Vec::new());
    }

    let total_docs = (table.row_count as usize).max(per_doc_tf.len());

    // 2. Read persisted per-document token lengths from `[0x00, row_id, len]`
    //    entries in the FTS B+Tree (zero TableBTree reads or re-tokenization!).
    let mut doc_lens: Vec<(RowId, BTreeMap<String, u32>, usize)> =
        Vec::with_capacity(per_doc_tf.len());
    for (row_id, tf_map) in per_doc_tf {
        let dl = lookup_doc_len(reader, fts_root, row_id)?.unwrap_or(1);
        doc_lens.push((row_id, tf_map, dl));
    }

    Ok(rank_documents(
        doc_lens,
        &query_keys,
        &df_map,
        total_docs,
        limit,
    ))
}

/// Legacy postings cannot represent folding across combining marks. Read the
/// original text until the index is rebuilt with the current tokenizer.
fn search_legacy_index<R: PageReader>(
    reader: &R,
    table: &TableMeta,
    col_idx: usize,
    required: &[String],
    prefixes: &[String],
    excluded: &[String],
    limit: usize,
) -> Result<Vec<(RowId, f64)>, FerrousDBError> {
    let query_keys: Vec<_> = required.iter().chain(prefixes).cloned().collect();
    let mut docs = Vec::new();
    let mut df = BTreeMap::new();
    let mut prefix_df = BTreeMap::new();
    for row in table_scan_all(reader, table)? {
        let Some(DataType::Text(text)) = &row.values[col_idx] else {
            continue;
        };
        let (terms, len) = term_frequencies(text);
        let mut matches = BTreeMap::new();
        for term in required {
            if let Some(tf) = terms.get(term) {
                *matches.entry(term.clone()).or_insert(0) += tf;
                *df.entry(term.clone()).or_insert(0) += 1;
            }
        }
        for prefix in prefixes {
            let tf = terms
                .range(prefix.clone()..)
                .take_while(|(term, _)| term.starts_with(prefix))
                .map(|(_, tf)| tf)
                .sum::<u32>();
            if tf > 0 {
                *matches.entry(prefix.clone()).or_insert(0) += tf;
                *prefix_df.entry(prefix.clone()).or_insert(0) += 1;
            }
        }
        if !matches.is_empty() && !excluded.iter().any(|term| terms.contains_key(term)) {
            docs.push((row.id, matches, len));
        }
    }
    df.extend(prefix_df);
    Ok(rank_documents(
        docs,
        &query_keys,
        &df,
        table.row_count as usize,
        limit,
    ))
}

type DocumentTerms = (RowId, BTreeMap<String, u32>, usize);

fn rank_documents(
    doc_lens: Vec<DocumentTerms>,
    query_keys: &[String],
    df_map: &BTreeMap<String, usize>,
    total_docs: usize,
    limit: usize,
) -> Vec<(RowId, f64)> {
    let total_len: usize = doc_lens.iter().map(|(_, _, len)| len).sum();
    let avg_dl = (total_len as f64) / (doc_lens.len().max(1) as f64);

    // 3. Score each candidate with Okapi BM25 and return top-limit.
    let mut scored: Vec<(RowId, f64)> = doc_lens
        .into_iter()
        .map(|(row_id, tf, len)| {
            let score = bm25_score_doc(query_keys, &tf, len, avg_dl, total_docs, df_map);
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
    scored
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
