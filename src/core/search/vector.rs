//! Vector embeddings, distance metrics (`VEC_*`), and a pure-Rust persisted
//! HNSW (Hierarchical Navigable Small World) approximate nearest-neighbor index.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};

use ferrous_storage::{btree::TableBTree, pager::PageReader, PageId, RowId};
use serde::{Deserialize, Serialize};

use crate::core::{error_handling::FerrousDBError, paged::PagedWriteTx};

/// Chunk size (in bytes) when persisting an HNSW graph into a paged `TableBTree`.
const HNSW_CHUNK_BYTES: usize = 3072;

/// Distance metric supported by vector indexes.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum VectorMetric {
    Cosine,
    L2,
}

impl VectorMetric {
    pub fn parse(name: &str) -> Result<Self, FerrousDBError> {
        match name.to_ascii_lowercase().as_str() {
            "cosine" | "cos" => Ok(Self::Cosine),
            "l2" | "euclidean" => Ok(Self::L2),
            other => Err(FerrousDBError::ParseError(format!(
                "Unsupported vector distance metric '{other}'; expected 'cosine' or 'l2'"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cosine => "cosine",
            Self::L2 => "l2",
        }
    }
}

/// Metadata persisted in `CatalogEntry::sql` for `CatalogKind::VectorIndex`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VectorIndexMeta {
    pub(crate) object_id: u64,
    pub(crate) name: String,
    pub(crate) table: String,
    pub(crate) column: String,
    pub(crate) metric: VectorMetric,
    pub(crate) root_page: PageId,
    pub(crate) dirty: bool,
}

#[derive(Serialize, Deserialize)]
struct VectorSqlPayload {
    table: String,
    column: String,
    metric: VectorMetric,
}

impl VectorIndexMeta {
    pub(crate) fn encode_meta_blob(&self) -> Vec<u8> {
        serde_json::to_vec(&VectorSqlPayload {
            table: self.table.clone(),
            column: self.column.clone(),
            metric: self.metric,
        })
        .unwrap_or_default()
    }

    pub(crate) fn decode_catalog_entry(
        entry: ferrous_storage::CatalogEntry,
    ) -> Result<Self, FerrousDBError> {
        let payload: VectorSqlPayload = serde_json::from_slice(&entry.meta_blob).map_err(|e| {
            FerrousDBError::CorruptDatabase {
                path: "<catalog>".to_string(),
                reason: format!("corrupt vector index metadata: {e}"),
            }
        })?;
        Ok(Self {
            object_id: entry.object_id,
            name: entry.name,
            table: payload.table,
            column: payload.column,
            metric: payload.metric,
            root_page: entry.root_page,
            dirty: false,
        })
    }
}

/// Parses a vector literal such as `"[1.0, 2.5, -3.0]"` or `"1, 2, 3"`.
pub fn parse_vector_text(text: &str) -> Result<Vec<f32>, FerrousDBError> {
    let trimmed = text.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed)
        .trim();
    if inner.is_empty() {
        return Err(FerrousDBError::Evaluation(
            "VEC requires at least one numeric component".to_string(),
        ));
    }
    let mut out = Vec::new();
    for part in inner.split(',') {
        let val: f32 = part.trim().parse().map_err(|_| {
            FerrousDBError::Evaluation(format!("Invalid vector component '{}'", part.trim()))
        })?;
        if !val.is_finite() {
            return Err(FerrousDBError::Evaluation(
                "Vector components must be finite numbers".to_string(),
            ));
        }
        out.push(val);
    }
    Ok(out)
}

/// Encodes a slice of `f32` values into compact little-endian bytes for `BLOB`.
pub fn encode_vector(values: &[f32]) -> Box<[u8]> {
    let mut out = Vec::with_capacity(values.len() * 4);
    for &v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.into_boxed_slice()
}

/// Decodes compact little-endian `f32` bytes from a `BLOB`.
#[allow(clippy::manual_is_multiple_of, clippy::chunks_exact_to_as_chunks)]
pub fn decode_vector(bytes: &[u8]) -> Result<Vec<f32>, FerrousDBError> {
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return Err(FerrousDBError::Evaluation(format!(
            "Invalid vector BLOB length {} (must be a non-empty multiple of 4 bytes)",
            bytes.len()
        )));
    }
    let mut out = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.chunks_exact(4) {
        let val = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if !val.is_finite() {
            return Err(FerrousDBError::Evaluation(
                "Vector contains non-finite float".to_string(),
            ));
        }
        out.push(val);
    }
    Ok(out)
}

fn check_dims(a: &[f32], b: &[f32]) -> Result<(), FerrousDBError> {
    if a.len() != b.len() {
        return Err(FerrousDBError::Evaluation(format!(
            "Vector dimension mismatch ({} vs {})",
            a.len(),
            b.len()
        )));
    }
    Ok(())
}

/// Euclidean ($L_2$) norm of `v`.
pub fn l2_norm(v: &[f32]) -> f64 {
    let sum: f64 = v.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    sum.sqrt()
}

/// Inner (dot) product of `a` and `b`.
pub fn dot_product(a: &[f32], b: &[f32]) -> Result<f64, FerrousDBError> {
    check_dims(a, b)?;
    Ok(a.iter()
        .zip(b.iter())
        .map(|(&x, &y)| f64::from(x) * f64::from(y))
        .sum())
}

/// Euclidean ($L_2$) distance between `a` and `b`.
pub fn l2_distance(a: &[f32], b: &[f32]) -> Result<f64, FerrousDBError> {
    check_dims(a, b)?;
    let sum: f64 = a
        .iter()
        .zip(b.iter())
        .map(|(&x, &y)| {
            let d = f64::from(x) - f64::from(y);
            d * d
        })
        .sum();
    Ok(sum.sqrt())
}

/// Cosine distance $1 - \frac{a \cdot b}{\|a\|\|b\|}$ in `[0.0, 2.0]`.
pub fn cosine_distance(a: &[f32], b: &[f32]) -> Result<f64, FerrousDBError> {
    check_dims(a, b)?;
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = f64::from(x);
        let yf = f64::from(y);
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom == 0.0 {
        return Ok(1.0);
    }
    let sim = (dot / denom).clamp(-1.0, 1.0);
    Ok((1.0 - sim).clamp(0.0, 2.0))
}

#[inline]
fn distance_unchecked(metric: VectorMetric, a: &[f32], b: &[f32]) -> f64 {
    match metric {
        VectorMetric::Cosine => cosine_distance(a, b).unwrap_or(2.0),
        VectorMetric::L2 => l2_distance(a, b).unwrap_or(f64::MAX),
    }
}

/// Ordering wrapper for min-heap / max-heap candidate queues in HNSW.
#[derive(Clone, Copy, Debug)]
struct Candidate {
    dist: f64,
    id: u64,
}

impl PartialEq for Candidate {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.dist.to_bits() == other.dist.to_bits()
    }
}
impl Eq for Candidate {}

/// Max-heap ordering (largest distance at top — used to prune result window `W`).
impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist
            .partial_cmp(&other.dist)
            .unwrap_or(Ordering::Equal)
            .then_with(|| self.id.cmp(&other.id))
    }
}
impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Min-heap wrapper (smallest distance at top — used for candidate exploration `C`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MinCandidate(Candidate);

impl Ord for MinCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        other.0.cmp(&self.0)
    }
}
impl PartialOrd for MinCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HnswNode {
    vector: Vec<f32>,
    /// Adjacency lists per layer (`neighbors[0]` is the dense base layer).
    neighbors: Vec<Vec<u64>>,
}

/// Pure-Rust Hierarchical Navigable Small World (HNSW) graph index for fast
/// approximate nearest-neighbor (ANN) vector search.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HnswIndex {
    pub metric: VectorMetric,
    pub dims: Option<usize>,
    pub m: usize,
    pub ef_construction: usize,
    pub entry_point: Option<u64>,
    pub max_level: usize,
    nodes: HashMap<u64, HnswNode>,
}

impl HnswIndex {
    /// Creates an empty HNSW index with production defaults (`M = 16`, `ef_construction = 64`).
    pub fn new(metric: VectorMetric) -> Self {
        Self {
            metric,
            dims: None,
            m: 16,
            ef_construction: 64,
            entry_point: None,
            max_level: 0,
            nodes: HashMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Deterministic geometric level assignment from `row_id` so persisted
    /// index bytes are reproducible across runs.
    fn assign_level(&self, row_id: u64) -> usize {
        let mut x = row_id.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xBF58_476D_1CE4_E5B9;
        x ^= x >> 30;
        x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^= x >> 31;
        // Uniform in (0, 1].
        let u = ((x >> 11) as f64 + 1.0) / ((1u64 << 53) as f64 + 1.0);
        let ml = 1.0 / (self.m as f64).ln();
        let lvl = (-u.ln() * ml).floor() as usize;
        lvl.min(16)
    }

    /// Inserts or replaces a vector for `row_id`.
    pub fn insert(&mut self, row_id: u64, vector: Vec<f32>) -> Result<(), FerrousDBError> {
        if vector.is_empty() {
            return Err(FerrousDBError::Evaluation(
                "Cannot index an empty vector".to_string(),
            ));
        }
        if let Some(d) = self.dims {
            if d != vector.len() {
                return Err(FerrousDBError::Evaluation(format!(
                    "Vector index expects {d} dimensions, got {}",
                    vector.len()
                )));
            }
        } else {
            self.dims = Some(vector.len());
        }

        if self.nodes.contains_key(&row_id) {
            self.remove(row_id);
        }

        let level = self.assign_level(row_id);
        self.nodes.insert(
            row_id,
            HnswNode {
                vector: vector.clone(),
                neighbors: vec![Vec::new(); level + 1],
            },
        );

        let Some(mut ep) = self.entry_point else {
            self.entry_point = Some(row_id);
            self.max_level = level;
            return Ok(());
        };

        let mut curr_dist = distance_unchecked(self.metric, &vector, &self.nodes[&ep].vector);

        // Phase 1: Greedy descent from top layer down to `level + 1`.
        for lc in (level + 1..=self.max_level).rev() {
            let mut improved = true;
            while improved {
                improved = false;
                let nbrs = self
                    .nodes
                    .get(&ep)
                    .and_then(|n| n.neighbors.get(lc))
                    .cloned()
                    .unwrap_or_default();
                for nb in nbrs {
                    if let Some(nb_node) = self.nodes.get(&nb) {
                        let d = distance_unchecked(self.metric, &vector, &nb_node.vector);
                        if d < curr_dist {
                            curr_dist = d;
                            ep = nb;
                            improved = true;
                        }
                    }
                }
            }
        }

        // Phase 2: Search & link neighbors at layers `min(level, max_level)` down to 0.
        let top_connect = level.min(self.max_level);
        for lc in (0..=top_connect).rev() {
            let candidates = self.search_layer(&vector, ep, self.ef_construction, lc);
            if let Some(best) = candidates.first() {
                ep = best.id;
            }
            let max_conn = if lc == 0 { self.m * 2 } else { self.m };
            let chosen: Vec<u64> = candidates
                .into_iter()
                .filter(|c| c.id != row_id)
                .take(self.m)
                .map(|c| c.id)
                .collect();

            if let Some(node) = self.nodes.get_mut(&row_id) {
                node.neighbors[lc] = chosen.clone();
            }

            // Connect reverse edges and prune to `max_conn` closest neighbors.
            for nb_id in chosen {
                let mut needs_prune = false;
                if let Some(nb) = self.nodes.get_mut(&nb_id) {
                    if lc < nb.neighbors.len() && !nb.neighbors[lc].contains(&row_id) {
                        nb.neighbors[lc].push(row_id);
                        needs_prune = nb.neighbors[lc].len() > max_conn;
                    }
                }
                if needs_prune {
                    let nb_vec = self.nodes[&nb_id].vector.clone();
                    let mut scored: Vec<(f64, u64)> = self.nodes[&nb_id].neighbors[lc]
                        .iter()
                        .filter_map(|&other_id| {
                            self.nodes.get(&other_id).map(|o| {
                                (
                                    distance_unchecked(self.metric, &nb_vec, &o.vector),
                                    other_id,
                                )
                            })
                        })
                        .collect();
                    scored.sort_by(|a, b| {
                        a.0.partial_cmp(&b.0)
                            .unwrap_or(Ordering::Equal)
                            .then_with(|| a.1.cmp(&b.1))
                    });
                    scored.truncate(max_conn);
                    if let Some(nb) = self.nodes.get_mut(&nb_id) {
                        nb.neighbors[lc] = scored.into_iter().map(|(_, id)| id).collect();
                    }
                }
            }
        }

        if level > self.max_level {
            self.max_level = level;
            self.entry_point = Some(row_id);
        }
        Ok(())
    }

    /// Removes `row_id` from the graph and cleans up inbound links.
    pub fn remove(&mut self, row_id: u64) -> bool {
        let Some(removed) = self.nodes.remove(&row_id) else {
            return false;
        };
        for (lc, nbrs) in removed.neighbors.iter().enumerate() {
            for nb_id in nbrs {
                if let Some(nb) = self.nodes.get_mut(nb_id) {
                    if let Some(list) = nb.neighbors.get_mut(lc) {
                        list.retain(|&id| id != row_id);
                    }
                }
            }
        }
        if self.entry_point == Some(row_id) {
            if let Some((&new_ep, new_node)) = self
                .nodes
                .iter()
                .max_by_key(|(&id, node)| (node.neighbors.len(), std::cmp::Reverse(id)))
            {
                self.entry_point = Some(new_ep);
                self.max_level = new_node.neighbors.len().saturating_sub(1);
            } else {
                self.entry_point = None;
                self.max_level = 0;
                self.dims = None;
            }
        }
        true
    }

    /// Finds the top-`k` approximate nearest neighbors to `query`, sorted by
    /// ascending distance.
    pub fn search(
        &self,
        query: &[f32],
        k: usize,
        ef_search: usize,
    ) -> Result<Vec<(u64, f64)>, FerrousDBError> {
        if k == 0 || self.nodes.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(d) = self.dims {
            if d != query.len() {
                return Err(FerrousDBError::Evaluation(format!(
                    "Vector search expects {d} dimensions, got {}",
                    query.len()
                )));
            }
        }
        let Some(mut ep) = self.entry_point else {
            return Ok(Vec::new());
        };
        let mut curr_dist = distance_unchecked(self.metric, query, &self.nodes[&ep].vector);

        for lc in (1..=self.max_level).rev() {
            let mut improved = true;
            while improved {
                improved = false;
                if let Some(nbrs) = self.nodes.get(&ep).and_then(|n| n.neighbors.get(lc)) {
                    for &nb in nbrs {
                        if let Some(nb_node) = self.nodes.get(&nb) {
                            let d = distance_unchecked(self.metric, query, &nb_node.vector);
                            if d < curr_dist {
                                curr_dist = d;
                                ep = nb;
                                improved = true;
                            }
                        }
                    }
                }
            }
        }

        let ef = ef_search.max(k);
        let candidates = self.search_layer(query, ep, ef, 0);
        Ok(candidates
            .into_iter()
            .take(k)
            .map(|c| (c.id, c.dist))
            .collect())
    }

    fn search_layer(&self, query: &[f32], ep: u64, ef: usize, layer: usize) -> Vec<Candidate> {
        let mut visited: HashSet<u64> = HashSet::with_capacity(ef * 2);
        let mut candidates: BinaryHeap<MinCandidate> = BinaryHeap::new();
        let mut results: BinaryHeap<Candidate> = BinaryHeap::new();

        let ep_dist = distance_unchecked(self.metric, query, &self.nodes[&ep].vector);
        let start = Candidate {
            dist: ep_dist,
            id: ep,
        };
        visited.insert(ep);
        candidates.push(MinCandidate(start));
        results.push(start);

        while let Some(MinCandidate(curr)) = candidates.pop() {
            let worst = results.peek().copied().unwrap_or(curr);
            if curr.dist > worst.dist && results.len() >= ef {
                break;
            }
            if let Some(nbrs) = self
                .nodes
                .get(&curr.id)
                .and_then(|n| n.neighbors.get(layer))
            {
                for &nb_id in nbrs {
                    if !visited.insert(nb_id) {
                        continue;
                    }
                    let Some(nb_node) = self.nodes.get(&nb_id) else {
                        continue;
                    };
                    let d = distance_unchecked(self.metric, query, &nb_node.vector);
                    let worst_dist = results.peek().map_or(f64::INFINITY, |c| c.dist);
                    if d < worst_dist || results.len() < ef {
                        let cand = Candidate { dist: d, id: nb_id };
                        candidates.push(MinCandidate(cand));
                        results.push(cand);
                        if results.len() > ef {
                            results.pop();
                        }
                    }
                }
            }
        }

        let mut out: Vec<Candidate> = results.into_vec();
        out.sort();
        out
    }

    /// Serializes the HNSW graph into deterministic JSON bytes.
    pub fn encode_bytes(&self) -> Result<Vec<u8>, FerrousDBError> {
        serde_json::to_vec(self).map_err(|e| FerrousDBError::CorruptDatabase {
            path: "<vector-index>".to_string(),
            reason: format!("failed to encode HNSW index: {e}"),
        })
    }

    /// Deserializes an HNSW graph from bytes.
    pub fn decode_bytes(bytes: &[u8]) -> Result<Self, FerrousDBError> {
        serde_json::from_slice(bytes).map_err(|e| FerrousDBError::CorruptDatabase {
            path: "<vector-index>".to_string(),
            reason: format!("failed to decode HNSW index: {e}"),
        })
    }
}

/// Loads a persisted [`HnswIndex`] from its chunked `TableBTree`.
pub(crate) fn load_hnsw_from_btree<R: PageReader>(
    reader: &R,
    root: PageId,
) -> Result<HnswIndex, FerrousDBError> {
    let mut chunks = Vec::new();
    let mut cur = TableBTree::cursor_first(reader, root)?;
    while let Some((_chunk_id, payload)) = cur.current(reader)? {
        chunks.extend_from_slice(&payload);
        if !cur.next(reader)? {
            break;
        }
    }
    if chunks.is_empty() {
        return Ok(HnswIndex::new(VectorMetric::Cosine));
    }
    HnswIndex::decode_bytes(&chunks)
}

/// Saves an [`HnswIndex`] into a fresh chunked `TableBTree` and returns the new root page.
pub(crate) fn save_hnsw_to_btree(
    tx: &mut PagedWriteTx,
    old_root: Option<PageId>,
    index: &HnswIndex,
) -> Result<PageId, FerrousDBError> {
    if let Some(old) = old_root {
        tx.drop_table_tree(old)?;
    }
    let bytes = index.encode_bytes()?;
    let mut root = tx.create_table_tree()?;
    for (idx, chunk) in bytes.chunks(HNSW_CHUNK_BYTES).enumerate() {
        let _ = tx.table_put(&mut root, (idx as RowId) + 1, chunk)?;
    }
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_math_and_codec_roundtrip() {
        let a = parse_vector_text("[1.0, 0.0, 0.0]").unwrap();
        let b = parse_vector_text("[0.0, 1.0, 0.0]").unwrap();
        let c = parse_vector_text("[1.0, 1.0, 0.0]").unwrap();
        assert!((cosine_distance(&a, &a).unwrap()).abs() < 1e-6);
        assert!((cosine_distance(&a, &b).unwrap() - 1.0).abs() < 1e-6);
        assert!((l2_distance(&a, &b).unwrap() - std::f64::consts::SQRT_2).abs() < 1e-6);
        assert!((dot_product(&a, &c).unwrap() - 1.0).abs() < 1e-6);

        let encoded = encode_vector(&c);
        assert_eq!(decode_vector(&encoded).unwrap(), c);
    }

    #[test]
    fn hnsw_achieves_high_recall_on_200_vectors() {
        let mut hnsw = HnswIndex::new(VectorMetric::Cosine);
        let mut raw = Vec::new();
        for i in 1..=200u64 {
            // Deterministic pseudo-random 8-dim vectors.
            let mut v = Vec::with_capacity(8);
            let mut state = i.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x1234_5678;
            for _ in 0..8 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                v.push(((state as i32) as f32) / (i32::MAX as f32));
            }
            hnsw.insert(i, v.clone()).unwrap();
            raw.push((i, v));
        }

        let query = raw[41].1.clone(); // row_id = 42
        let ann = hnsw.search(&query, 5, 64).unwrap();
        assert_eq!(ann[0].0, 42);
        assert!(ann[0].1 < 1e-5);

        // Compare top-5 against brute-force ground truth.
        let mut exact: Vec<(u64, f64)> = raw
            .iter()
            .map(|(id, v)| (*id, cosine_distance(&query, v).unwrap()))
            .collect();
        exact.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
        let truth: HashSet<u64> = exact.iter().take(5).map(|(id, _)| *id).collect();
        let hits = ann.iter().filter(|(id, _)| truth.contains(id)).count();
        assert!(hits >= 4, "expected >= 80% top-5 recall, got {hits}/5");
    }
}
