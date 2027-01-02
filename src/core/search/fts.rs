//! Full-Text Search (FTS) with Unicode tokenization, Okapi BM25 ranking,
//! and a persisted inverted index stored in a paged `IndexBTree`.

use std::collections::{BTreeMap, BTreeSet};

use ferrous_storage::{btree::IndexBTree, pager::PageReader, PageId, RowId};
use serde::{Deserialize, Serialize};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

use crate::core::{
    error_handling::FerrousDBError,
    paged::{table_get_row, table_scan_all, PagedWriteTx, TableMeta},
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

/// One thing that a query looks for: a word, or a phrase, which is the words
/// between two `"`, one right after the other.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Sought {
    /// There is at least one.
    words: Vec<String>,
    /// Whether the last of them is only how the word starts (`data*`).
    prefix: bool,
}

impl Sought {
    /// BM25 counts exact and prefix matches separately. Tokens contain
    /// neither spaces nor '*', so these separators cannot occur in a word.
    fn key(&self) -> String {
        let mut key = self.words.join(" ");
        if self.prefix {
            key.push('*');
        }
        key
    }

    /// How many times it is in a text, by its words.
    fn times_in(&self, text: &[String]) -> u32 {
        let Some((last, before)) = self.words.split_last() else {
            return 0;
        };
        let is_last = |word: &String| match self.prefix {
            true => word.starts_with(last),
            false => word == last,
        };
        let places = text.windows(self.words.len());
        let found = places
            .filter(|words| words.last().is_some_and(is_last) && words[..before.len()] == *before);
        u32::try_from(found.count()).unwrap_or(u32::MAX)
    }

    /// The word, if it is one alone. An index knows which rows have it, and
    /// of a phrase only which ones have all of its words.
    fn is_one_word(&self) -> bool {
        self.words.len() == 1
    }
}

/// What a query says, read by [`FtsQuery::read`].
#[derive(Debug, Default, PartialEq)]
struct FtsQuery {
    /// What a text has to have to match. None is there twice.
    required: BTreeSet<Sought>,
    /// What it must not have.
    excluded: BTreeSet<Sought>,
}

impl FtsQuery {
    /// Reads a query: words, phrases in `"`, either with a `-` before it if a
    /// text must not have it and with a `*` after it if its last word is only
    /// how one starts. A phrase that is not closed goes on to the end, as the
    /// query may be what a person typed in a search box.
    fn read(query: &str) -> Self {
        let mut read = Self::default();
        let mut left = query.trim_start();
        while !left.is_empty() {
            let after_sign = left.strip_prefix('-');
            let text = after_sign.unwrap_or(left);
            let (sought, rest) = match text.strip_prefix('"') {
                Some(quoted) => {
                    let (phrase, rest) = quoted.split_once('"').unwrap_or((quoted, ""));
                    let after_star = rest.strip_prefix('*');
                    let phrase = Sought {
                        words: tokenize(phrase),
                        prefix: after_star.is_some(),
                    };
                    (vec![phrase], after_star.unwrap_or(rest))
                }
                None => {
                    let end = text.find(|ch: char| ch.is_whitespace() || ch == '"');
                    let (word, rest) = text.split_at(end.unwrap_or(text.len()));
                    // There may be several words in it, as in `b-tree`.
                    let words = tokenize(word).into_iter().map(|word| vec![word]);
                    let prefix = word.ends_with('*');
                    (words.map(|words| Sought { words, prefix }).collect(), rest)
                }
            };
            let sought = sought.into_iter().filter(|sought| !sought.words.is_empty());
            match after_sign {
                Some(_) => read.excluded.extend(sought),
                None => read.required.extend(sought),
            }
            left = rest.trim_start();
        }
        read
    }

    /// Whether a text of these words has none of what it must not have.
    fn allows(&self, text: &[String]) -> bool {
        self.excluded
            .iter()
            .all(|sought| sought.times_in(text) == 0)
    }
}

/// Returns `true` if `text` matches `query`: it has all its words, phrases
/// (`"big red"`) and prefixes (`data*`), and none of those after a `-`.
pub fn fts_matches(text: &str, query: &str) -> bool {
    let query = FtsQuery::read(query);
    if query.required.is_empty() {
        return false;
    }
    let text = tokenize(text);
    query.allows(&text)
        && query
            .required
            .iter()
            .all(|sought| sought.times_in(&text) > 0)
}

/// Computes a standalone BM25-inspired relevance score for a single document
/// text against `query` (used by SQL `FTS_SCORE(text, query)`).
pub fn fts_relevance_score(text: &str, query: &str) -> f64 {
    let query = FtsQuery::read(query);
    let text = tokenize(text);
    if text.is_empty() || !query.allows(&text) {
        return 0.0;
    }
    let avg_dl = 32.0;
    let dl = text.len() as f64;
    let mut matched = 0usize;
    let mut score = 0.0f64;
    for sought in &query.required {
        let tf = sought.times_in(&text);
        if tf > 0 {
            matched += 1;
            let tf_f = f64::from(tf);
            let denom = tf_f + BM25_K1 * (1.0 - BM25_B + BM25_B * (dl / avg_dl));
            score += (tf_f * (BM25_K1 + 1.0)) / denom;
        }
    }
    if matched == 0 {
        0.0
    } else {
        let coverage = (matched as f64) / (query.required.len() as f64);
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

/// The rows whose text has a word, or one that starts with it if `prefix`,
/// and how many times each has it.
fn postings<R: PageReader>(
    reader: &R,
    fts_root: PageId,
    word: &str,
    prefix: bool,
) -> Result<BTreeMap<RowId, u32>, FerrousDBError> {
    let start = match prefix {
        true => posting_wildcard_prefix(word),
        false => posting_exact_prefix(word),
    };
    let mut cursor = IndexBTree::cursor_seek_ge(reader, fts_root, &start)?;
    let mut rows = BTreeMap::new();
    while let Some(key) = cursor.current(reader)? {
        if !key.starts_with(&start) {
            break;
        }
        if let Some((row_id, tf)) = decode_posting_tail(&key) {
            *rows.entry(row_id).or_insert(0) += tf;
        }
        if !cursor.next(reader)? {
            break;
        }
    }
    Ok(rows)
}

/// The rows whose text has all the words of `sought`. Of a word alone they are
/// those that have what is sought, with how many times; of a phrase, only
/// those that may.
fn rows_with_the_words<R: PageReader>(
    reader: &R,
    fts_root: PageId,
    sought: &Sought,
) -> Result<BTreeMap<RowId, u32>, FerrousDBError> {
    let mut found: Option<BTreeMap<RowId, u32>> = None;
    for (at, word) in sought.words.iter().enumerate() {
        let prefix = sought.prefix && at + 1 == sought.words.len();
        let mut rows = postings(reader, fts_root, word, prefix)?;
        if let Some(found) = &found {
            rows.retain(|row_id, _| found.contains_key(row_id));
        }
        found = Some(rows);
    }
    Ok(found.unwrap_or_default())
}

/// Probes the persisted FTS inverted `IndexBTree` and returns the `RowId`s
/// that may match a query (used by `CostBasedPlanner` for
/// `WHERE FTS_MATCH(col, '...')`).
///
/// The index does not know where in a text a word is. All the rows that match
/// are there, but a row may have the words of a phrase, one to look for or one
/// to leave out, apart from each other: the `WHERE` is to be tested on them.
pub(crate) fn match_fts_index_row_ids<R: PageReader>(
    reader: &R,
    fts_root: PageId,
    query: &str,
) -> Result<Vec<RowId>, FerrousDBError> {
    let query = FtsQuery::read(query);
    let mut matched: Option<BTreeMap<RowId, u32>> = None;
    for sought in &query.required {
        let mut rows = rows_with_the_words(reader, fts_root, sought)?;
        if let Some(matched) = &matched {
            rows.retain(|row_id, _| matched.contains_key(row_id));
        }
        matched = Some(rows);
    }
    let mut matched = matched.unwrap_or_default();
    for sought in query.excluded.iter().filter(|sought| sought.is_one_word()) {
        if matched.is_empty() {
            break;
        }
        for row_id in rows_with_the_words(reader, fts_root, sought)?.keys() {
            matched.remove(row_id);
        }
    }
    Ok(matched.into_keys().collect())
}

/// Queries a persisted FTS inverted `IndexBTree` and ranks the rows that have
/// anything that is sought by Okapi BM25 descending. The scores come from the
/// index (`df`, `tf`, `doc_len`), and a text is read only to find a phrase in
/// it.
pub(crate) fn search_fts_index<R: PageReader>(
    reader: &R,
    index: &FullTextIndexMeta,
    table: &TableMeta,
    col_idx: usize,
    query: &str,
    limit: usize,
) -> Result<Vec<(RowId, f64)>, FerrousDBError> {
    let query = FtsQuery::read(query);
    if query.required.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    if !index.folded {
        return search_legacy_index(reader, table, col_idx, &query, limit);
    }
    let fts_root = index.root_page;
    let times_in_row = |sought: &Sought, row_id: RowId| -> Result<u32, FerrousDBError> {
        let row = table_get_row(reader, table, row_id)?;
        Ok(match row.as_ref().and_then(|row| row.get(col_idx)) {
            Some(DataType::Text(text)) => sought.times_in(&tokenize(text)),
            _ => 0,
        })
    };

    // 1. Probe persisted inverted B+Tree for each thing that is sought to
    //    collect `(row_id -> sought -> tf)` and `df`.
    let mut df_map: BTreeMap<String, usize> = BTreeMap::new();
    let mut per_doc_tf: BTreeMap<RowId, BTreeMap<String, u32>> = BTreeMap::new();
    let mut query_keys: Vec<String> = Vec::new();
    for sought in &query.required {
        let mut rows = rows_with_the_words(reader, fts_root, sought)?;
        if !sought.is_one_word() {
            for (row_id, tf) in &mut rows {
                *tf = times_in_row(sought, *row_id)?;
            }
            rows.retain(|_, tf| *tf > 0);
        }
        df_map.insert(sought.key(), rows.len());
        query_keys.push(sought.key());
        for (row_id, tf) in rows {
            let of_row = per_doc_tf.entry(row_id).or_default();
            *of_row.entry(sought.key()).or_insert(0) += tf;
        }
    }

    // Remove excluded documents directly via inverted index probe.
    for sought in &query.excluded {
        for row_id in rows_with_the_words(reader, fts_root, sought)?.into_keys() {
            if per_doc_tf.contains_key(&row_id)
                && (sought.is_one_word() || times_in_row(sought, row_id)? > 0)
            {
                per_doc_tf.remove(&row_id);
            }
        }
    }

    if per_doc_tf.is_empty() {
        return Ok(Vec::new());
    }

    let total_docs = (table.row_count as usize).max(per_doc_tf.len());

    // 2. Read persisted per-document token lengths from `[0x00, row_id, len]`
    //    entries in the FTS B+Tree.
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
    query: &FtsQuery,
    limit: usize,
) -> Result<Vec<(RowId, f64)>, FerrousDBError> {
    let query_keys: Vec<String> = query.required.iter().map(Sought::key).collect();
    let mut docs = Vec::new();
    let mut df = BTreeMap::new();
    for row in table_scan_all(reader, table)? {
        let Some(DataType::Text(text)) = &row.values[col_idx] else {
            continue;
        };
        let text = tokenize(text);
        let mut matches = BTreeMap::new();
        for sought in &query.required {
            let tf = sought.times_in(&text);
            if tf > 0 {
                *matches.entry(sought.key()).or_insert(0) += tf;
                *df.entry(sought.key()).or_insert(0) += 1;
            }
        }
        if !matches.is_empty() && query.allows(&text) {
            docs.push((row.id, matches, text.len()));
        }
    }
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

    #[test]
    fn a_query_is_words_phrases_and_prefixes() {
        let sought = |words: &[&str], prefix| Sought {
            words: words.iter().map(|word| word.to_string()).collect(),
            prefix,
        };
        let read = FtsQuery::read(
            "Rust \"Big  Red\" b-tree data* -python -\"old, slow\" \"big re\"* -jav* \"one\"",
        );
        assert_eq!(
            read.required,
            BTreeSet::from([
                sought(&["rust"], false),
                sought(&["big", "red"], false),
                sought(&["b"], false),
                sought(&["tree"], false),
                sought(&["data"], true),
                sought(&["big", "re"], true),
                sought(&["one"], false),
            ])
        );
        assert_eq!(
            read.excluded,
            BTreeSet::from([
                sought(&["python"], false),
                sought(&["old", "slow"], false),
                sought(&["jav"], true),
            ])
        );
        // One that is not closed goes on to the end, and one of nothing is
        // nothing.
        let read = FtsQuery::read("5\" steel pipe");
        let expected = [sought(&["5"], false), sought(&["steel", "pipe"], false)];
        assert_eq!(read.required, BTreeSet::from(expected));
        for nothing in ["", "  ", "\"\"", "\"", "-", "*", "-\"\"*", "\" - \" !"] {
            assert_eq!(FtsQuery::read(nothing), FtsQuery::default(), "{nothing:?}");
        }
    }

    #[test]
    fn a_phrase_is_its_words_one_right_after_the_other() {
        for (text, query, expected) in [
            ("a big red dog", "\"big red\"", true),
            ("a BIG, réd dog", "\"big red\"", true),
            ("red big dogs", "\"big red\"", false),
            ("big and red", "\"big red\"", false),
            ("big big red", "\"big red\"", true),
            ("big", "\"big red\"", false),
            ("a big red dog", "\"big re\"*", true),
            ("a big red dog", "\"big re\"", false),
            ("a big red dog", "dog \"big red\"", true),
            ("a big red dog", "cat \"big red\"", false),
            ("a big red dog", "dog -\"big red\"", false),
            ("a red big dog", "dog -\"big red\"", true),
            ("a big red dog", "dog -re*", false),
            ("a big red dog", "-\"big red\"", false),
        ] {
            assert_eq!(fts_matches(text, query), expected, "{text:?}, {query:?}");
            let scores = fts_relevance_score(text, query) > 0.0;
            assert!(scores || !expected, "{text:?}, {query:?}");
        }
        // It says how much of what is sought there is.
        let all = fts_relevance_score("big red dog", "dog \"big red\"");
        let some = fts_relevance_score("red big dog", "dog \"big red\"");
        assert!(all > some && some > 0.0);
        assert!(fts_relevance_score("databases", "data*") > 0.0);
    }
}
