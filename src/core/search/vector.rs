//! Vector embeddings, distance metrics (`VEC_*`), and a pure-Rust persisted
//! HNSW (Hierarchical Navigable Small World) approximate nearest-neighbor index.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};

use ferrous_storage::{btree::TableBTree, pager::PageReader, PageId, RowId};
use serde::{Deserialize, Serialize};

use crate::core::{error_handling::FerrousDBError, paged::PagedWriteTx};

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

// ===========================================================================
// Incremental Binary Paged HNSW Persistence (`TableBTree`: RowId 0 = header,
// RowId = node_id -> compact binary node record)
// ===========================================================================

const HNSW_BIN_MAGIC: [u8; 4] = *b"FHNW";
const HNSW_BIN_VERSION: u8 = 2;

#[derive(Debug, Clone)]
struct PagedHnswHeader {
    metric: VectorMetric,
    dims: Option<usize>,
    m: usize,
    ef_construction: usize,
    entry_point: Option<u64>,
    max_level: usize,
    count: u64,
}

impl PagedHnswHeader {
    fn new(metric: VectorMetric) -> Self {
        Self {
            metric,
            dims: None,
            m: 16,
            ef_construction: 64,
            entry_point: None,
            max_level: 0,
            count: 0,
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32);
        out.extend_from_slice(&HNSW_BIN_MAGIC);
        out.push(HNSW_BIN_VERSION);
        out.push(match self.metric {
            VectorMetric::Cosine => 0,
            VectorMetric::L2 => 1,
        });
        out.extend_from_slice(&(self.dims.unwrap_or(0) as u32).to_le_bytes());
        out.extend_from_slice(&(self.m as u16).to_le_bytes());
        out.extend_from_slice(&(self.ef_construction as u16).to_le_bytes());
        match self.entry_point {
            Some(ep) => {
                out.push(1);
                out.extend_from_slice(&ep.to_le_bytes());
            }
            None => {
                out.push(0);
                out.extend_from_slice(&0u64.to_le_bytes());
            }
        }
        out.extend_from_slice(&(self.max_level as u16).to_le_bytes());
        out.extend_from_slice(&self.count.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Result<Self, FerrousDBError> {
        if bytes.len() < 33 || bytes[0..4] != HNSW_BIN_MAGIC || bytes[4] != HNSW_BIN_VERSION {
            return Err(FerrousDBError::CorruptDatabase {
                path: "<vector-index>".to_string(),
                reason: "invalid binary HNSW header".to_string(),
            });
        }
        let metric = match bytes[5] {
            0 => VectorMetric::Cosine,
            1 => VectorMetric::L2,
            other => {
                return Err(FerrousDBError::CorruptDatabase {
                    path: "<vector-index>".to_string(),
                    reason: format!("unknown HNSW metric code {other}"),
                });
            }
        };
        let dims_raw = u32::from_le_bytes(bytes[6..10].try_into().unwrap()) as usize;
        let m = u16::from_le_bytes(bytes[10..12].try_into().unwrap()) as usize;
        let ef_construction = u16::from_le_bytes(bytes[12..14].try_into().unwrap()) as usize;
        let has_ep = bytes[14] != 0;
        let ep_val = u64::from_le_bytes(bytes[15..23].try_into().unwrap());
        let max_level = u16::from_le_bytes(bytes[23..25].try_into().unwrap()) as usize;
        let count = u64::from_le_bytes(bytes[25..33].try_into().unwrap());
        Ok(Self {
            metric,
            dims: (dims_raw > 0).then_some(dims_raw),
            m: m.max(2),
            ef_construction: ef_construction.max(8),
            entry_point: has_ep.then_some(ep_val),
            max_level,
            count,
        })
    }
}

fn encode_hnsw_node(node: &HnswNode) -> Vec<u8> {
    let mut out = Vec::with_capacity(6 + node.vector.len() * 4 + node.neighbors.len() * 32);
    out.extend_from_slice(&(node.vector.len() as u32).to_le_bytes());
    for &v in &node.vector {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&(node.neighbors.len() as u16).to_le_bytes());
    for layer in &node.neighbors {
        out.extend_from_slice(&(layer.len() as u16).to_le_bytes());
        for &nb in layer {
            out.extend_from_slice(&nb.to_le_bytes());
        }
    }
    out
}

#[allow(clippy::chunks_exact_to_as_chunks)]
fn decode_hnsw_node(bytes: &[u8]) -> Result<HnswNode, FerrousDBError> {
    if bytes.len() < 6 {
        return Err(FerrousDBError::CorruptDatabase {
            path: "<vector-index>".to_string(),
            reason: "truncated binary HNSW node".to_string(),
        });
    }
    let dims = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
    let mut cur = 4usize;
    // Besides the dimensions, of four bytes each, there are the six of the two counts.
    // What the file says is not multiplied before it is compared: where a `usize` is
    // of 32 bits the product can pass its end.
    if dims > (bytes.len() - 6) / 4 {
        return Err(FerrousDBError::CorruptDatabase {
            path: "<vector-index>".to_string(),
            reason: "truncated HNSW node vector".to_string(),
        });
    }
    let vec_bytes = dims * 4;
    let mut vector = Vec::with_capacity(dims);
    for chunk in bytes[cur..cur + vec_bytes].chunks_exact(4) {
        vector.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    cur += vec_bytes;
    let num_layers = u16::from_le_bytes(bytes[cur..cur + 2].try_into().unwrap()) as usize;
    cur += 2;
    let mut neighbors = Vec::with_capacity(num_layers);
    for _ in 0..num_layers {
        if cur + 2 > bytes.len() {
            return Err(FerrousDBError::CorruptDatabase {
                path: "<vector-index>".to_string(),
                reason: "truncated HNSW layer header".to_string(),
            });
        }
        let deg = u16::from_le_bytes(bytes[cur..cur + 2].try_into().unwrap()) as usize;
        cur += 2;
        if cur + deg * 8 > bytes.len() {
            return Err(FerrousDBError::CorruptDatabase {
                path: "<vector-index>".to_string(),
                reason: "truncated HNSW neighbor list".to_string(),
            });
        }
        let mut layer = Vec::with_capacity(deg);
        for chunk in bytes[cur..cur + deg * 8].chunks_exact(8) {
            layer.push(u64::from_le_bytes(chunk.try_into().unwrap()));
        }
        cur += deg * 8;
        neighbors.push(layer);
    }
    Ok(HnswNode { vector, neighbors })
}

fn assign_level_for_m(m: usize, row_id: u64) -> usize {
    let mut x = row_id.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xBF58_476D_1CE4_E5B9;
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    let u = ((x >> 11) as f64 + 1.0) / ((1u64 << 53) as f64 + 1.0);
    let ml = 1.0 / (m as f64).ln();
    let lvl = (-u.ln() * ml).floor() as usize;
    lvl.min(16)
}

fn load_paged_node<'a, R: PageReader>(
    reader: &R,
    root: PageId,
    cache: &'a mut HashMap<u64, HnswNode>,
    id: u64,
) -> Result<Option<&'a HnswNode>, FerrousDBError> {
    if let std::collections::hash_map::Entry::Vacant(e) = cache.entry(id) {
        let Some(raw) = TableBTree::get(reader, root, id as RowId)? else {
            return Ok(None);
        };
        e.insert(decode_hnsw_node(&raw)?);
    }
    Ok(cache.get(&id))
}

#[allow(clippy::too_many_arguments)]
fn search_layer_paged<R: PageReader>(
    reader: &R,
    root: PageId,
    metric: VectorMetric,
    cache: &mut HashMap<u64, HnswNode>,
    query: &[f32],
    ep: u64,
    ef: usize,
    layer: usize,
) -> Result<Vec<Candidate>, FerrousDBError> {
    let Some(ep_node) = load_paged_node(reader, root, cache, ep)? else {
        return Ok(Vec::new());
    };
    let ep_dist = distance_unchecked(metric, query, &ep_node.vector);
    let start = Candidate {
        dist: ep_dist,
        id: ep,
    };

    let mut visited: HashSet<u64> = HashSet::with_capacity(ef * 2);
    let mut candidates: BinaryHeap<MinCandidate> = BinaryHeap::new();
    let mut results: BinaryHeap<Candidate> = BinaryHeap::new();
    visited.insert(ep);
    candidates.push(MinCandidate(start));
    results.push(start);

    while let Some(MinCandidate(curr)) = candidates.pop() {
        let worst = results.peek().copied().unwrap_or(curr);
        if curr.dist > worst.dist && results.len() >= ef {
            break;
        }
        let nbrs = load_paged_node(reader, root, cache, curr.id)?
            .and_then(|n| n.neighbors.get(layer))
            .cloned()
            .unwrap_or_default();
        for nb_id in nbrs {
            if !visited.insert(nb_id) {
                continue;
            }
            let Some(nb_node) = load_paged_node(reader, root, cache, nb_id)? else {
                continue;
            };
            let d = distance_unchecked(metric, query, &nb_node.vector);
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

    let mut out: Vec<Candidate> = results.into_vec();
    out.sort();
    Ok(out)
}

/// Initializes a brand-new binary paged HNSW `TableBTree` with header at `RowId = 0`.
pub(crate) fn hnsw_init_paged(
    tx: &mut PagedWriteTx,
    metric: VectorMetric,
) -> Result<PageId, FerrousDBError> {
    let mut root = tx.create_table_tree()?;
    let hdr = PagedHnswHeader::new(metric);
    tx.table_put(&mut root, 0, &hdr.encode())?;
    Ok(root)
}

/// Returns the number of indexed vectors stored in a binary paged HNSW header,
/// or `None` if the tree is empty / legacy JSON format.
pub(crate) fn hnsw_paged_node_count<R: PageReader>(
    reader: &R,
    root: PageId,
) -> Result<Option<u64>, FerrousDBError> {
    let Some(hdr_bytes) = TableBTree::get(reader, root, 0)? else {
        return Ok(None);
    };
    let hdr = PagedHnswHeader::decode(&hdr_bytes)?;
    Ok(Some(hdr.count))
}

/// Lazily traverses the persisted binary HNSW graph directly via `TableBTree::get`
/// (reading only $O(\log N + ef)$ nodes from the buffer pool, never loading the
/// full graph into RAM).
pub(crate) fn hnsw_search_paged<R: PageReader>(
    reader: &R,
    root: PageId,
    query: &[f32],
    k: usize,
    ef_search: usize,
) -> Result<Vec<(RowId, f64)>, FerrousDBError> {
    if k == 0 {
        return Ok(Vec::new());
    }
    let Some(hdr_bytes) = TableBTree::get(reader, root, 0)? else {
        // Legacy JSON-chunked fallback if an older DB file exists.
        let hnsw = load_hnsw_from_btree(reader, root)?;
        let hits = hnsw.search(query, k, ef_search)?;
        return Ok(hits.into_iter().map(|(id, d)| (id as RowId, d)).collect());
    };
    let hdr = PagedHnswHeader::decode(&hdr_bytes)?;
    if hdr.count == 0 {
        return Ok(Vec::new());
    }
    if let Some(d) = hdr.dims {
        if d != query.len() {
            return Err(FerrousDBError::Evaluation(format!(
                "Vector search expects {d} dimensions, got {}",
                query.len()
            )));
        }
    }
    let Some(mut ep) = hdr.entry_point else {
        return Ok(Vec::new());
    };
    let mut cache: HashMap<u64, HnswNode> = HashMap::with_capacity(ef_search.max(64) * 2);
    let Some(ep_node) = load_paged_node(reader, root, &mut cache, ep)? else {
        return Ok(Vec::new());
    };
    let mut curr_dist = distance_unchecked(hdr.metric, query, &ep_node.vector);

    for lc in (1..=hdr.max_level).rev() {
        let mut improved = true;
        while improved {
            improved = false;
            let nbrs = load_paged_node(reader, root, &mut cache, ep)?
                .and_then(|n| n.neighbors.get(lc))
                .cloned()
                .unwrap_or_default();
            for nb in nbrs {
                if let Some(nb_node) = load_paged_node(reader, root, &mut cache, nb)? {
                    let d = distance_unchecked(hdr.metric, query, &nb_node.vector);
                    if d < curr_dist {
                        curr_dist = d;
                        ep = nb;
                        improved = true;
                    }
                }
            }
        }
    }

    let ef = ef_search.max(k);
    let candidates = search_layer_paged(reader, root, hdr.metric, &mut cache, query, ep, ef, 0)?;
    Ok(candidates
        .into_iter()
        .take(k)
        .map(|c| (c.id as RowId, c.dist))
        .collect())
}

/// Incrementally inserts (or replaces) a single vector `row_id` into the
/// persisted binary HNSW `TableBTree`, touching only $O(M \cdot \log N)$ nodes!
pub(crate) fn hnsw_insert_paged(
    tx: &mut PagedWriteTx,
    root: &mut PageId,
    row_id: u64,
    vector: Vec<f32>,
) -> Result<(), FerrousDBError> {
    if vector.is_empty() {
        return Err(FerrousDBError::Evaluation(
            "Cannot index an empty vector".to_string(),
        ));
    }
    let Some(hdr_bytes) = TableBTree::get(tx, *root, 0)? else {
        // Legacy format migration path.
        let mut hnsw = load_hnsw_from_btree(tx, *root)?;
        hnsw.insert(row_id, vector)?;
        *root = save_hnsw_to_btree(tx, Some(*root), &hnsw)?;
        return Ok(());
    };
    let mut hdr = PagedHnswHeader::decode(&hdr_bytes)?;
    if let Some(d) = hdr.dims {
        if d != vector.len() {
            return Err(FerrousDBError::Evaluation(format!(
                "Vector index expects {d} dimensions, got {}",
                vector.len()
            )));
        }
    } else {
        hdr.dims = Some(vector.len());
    }

    // If replacing an existing node, remove it cleanly first.
    if TableBTree::get(tx, *root, row_id as RowId)?.is_some() {
        let _ = hnsw_remove_paged(tx, root, row_id)?;
        hdr = PagedHnswHeader::decode(&TableBTree::get(tx, *root, 0)?.unwrap())?;
        if hdr.dims.is_none() {
            hdr.dims = Some(vector.len());
        }
    }

    let level = assign_level_for_m(hdr.m, row_id);
    let mut new_node = HnswNode {
        vector: vector.clone(),
        neighbors: vec![Vec::new(); level + 1],
    };

    let Some(mut ep) = hdr.entry_point else {
        hdr.entry_point = Some(row_id);
        hdr.max_level = level;
        hdr.count = 1;
        tx.table_put(root, row_id as RowId, &encode_hnsw_node(&new_node))?;
        tx.table_put(root, 0, &hdr.encode())?;
        return Ok(());
    };

    let mut cache: HashMap<u64, HnswNode> = HashMap::new();
    let mut dirty_nodes: HashSet<u64> = HashSet::new();

    let mut curr_dist = {
        let ep_node = load_paged_node(tx, *root, &mut cache, ep)?.ok_or_else(|| {
            FerrousDBError::CorruptDatabase {
                path: "<vector-index>".to_string(),
                reason: "HNSW entry point missing".to_string(),
            }
        })?;
        distance_unchecked(hdr.metric, &vector, &ep_node.vector)
    };

    // Phase 1: Greedy descent above `level`.
    for lc in (level + 1..=hdr.max_level).rev() {
        let mut improved = true;
        while improved {
            improved = false;
            let nbrs = load_paged_node(tx, *root, &mut cache, ep)?
                .and_then(|n| n.neighbors.get(lc))
                .cloned()
                .unwrap_or_default();
            for nb in nbrs {
                if let Some(nb_node) = load_paged_node(tx, *root, &mut cache, nb)? {
                    let d = distance_unchecked(hdr.metric, &vector, &nb_node.vector);
                    if d < curr_dist {
                        curr_dist = d;
                        ep = nb;
                        improved = true;
                    }
                }
            }
        }
    }

    // Phase 2: Search & link neighbors from `min(level, max_level)` down to 0.
    let top_connect = level.min(hdr.max_level);
    for lc in (0..=top_connect).rev() {
        let candidates = search_layer_paged(
            tx,
            *root,
            hdr.metric,
            &mut cache,
            &vector,
            ep,
            hdr.ef_construction,
            lc,
        )?;
        if let Some(best) = candidates.first() {
            ep = best.id;
        }
        let max_conn = if lc == 0 { hdr.m * 2 } else { hdr.m };
        let chosen: Vec<u64> = candidates
            .into_iter()
            .filter(|c| c.id != row_id)
            .take(hdr.m)
            .map(|c| c.id)
            .collect();
        new_node.neighbors[lc] = chosen.clone();

        for nb_id in chosen {
            // Ensure neighbor is in cache before mutating.
            let _ = load_paged_node(tx, *root, &mut cache, nb_id)?;
            let mut needs_prune = false;
            if let Some(nb) = cache.get_mut(&nb_id) {
                if lc < nb.neighbors.len() && !nb.neighbors[lc].contains(&row_id) {
                    nb.neighbors[lc].push(row_id);
                    dirty_nodes.insert(nb_id);
                    needs_prune = nb.neighbors[lc].len() > max_conn;
                }
            }
            if needs_prune {
                let (nb_vec, nb_list) = {
                    let nb = &cache[&nb_id];
                    (nb.vector.clone(), nb.neighbors[lc].clone())
                };
                let mut scored: Vec<(f64, u64)> = Vec::with_capacity(nb_list.len());
                for other_id in nb_list {
                    if other_id == row_id {
                        scored.push((distance_unchecked(hdr.metric, &nb_vec, &vector), other_id));
                    } else if let Some(o) = load_paged_node(tx, *root, &mut cache, other_id)? {
                        scored.push((distance_unchecked(hdr.metric, &nb_vec, &o.vector), other_id));
                    }
                }
                scored.sort_by(|a, b| {
                    a.0.partial_cmp(&b.0)
                        .unwrap_or(Ordering::Equal)
                        .then_with(|| a.1.cmp(&b.1))
                });
                scored.truncate(max_conn);
                if let Some(nb) = cache.get_mut(&nb_id) {
                    nb.neighbors[lc] = scored.into_iter().map(|(_, id)| id).collect();
                }
            }
        }
    }

    if level > hdr.max_level {
        hdr.max_level = level;
        hdr.entry_point = Some(row_id);
    }
    hdr.count += 1;

    // Persist ONLY the new node, its modified neighbors, and the 33-byte header!
    tx.table_put(root, row_id as RowId, &encode_hnsw_node(&new_node))?;
    let mut dirty_sorted: Vec<u64> = dirty_nodes.into_iter().collect();
    dirty_sorted.sort_unstable();
    for nid in dirty_sorted {
        if let Some(node) = cache.get(&nid) {
            tx.table_put(root, nid as RowId, &encode_hnsw_node(node))?;
        }
    }
    tx.table_put(root, 0, &hdr.encode())?;
    Ok(())
}

/// Incrementally removes `row_id` from the persisted binary HNSW `TableBTree`.
pub(crate) fn hnsw_remove_paged(
    tx: &mut PagedWriteTx,
    root: &mut PageId,
    row_id: u64,
) -> Result<bool, FerrousDBError> {
    let Some(hdr_bytes) = TableBTree::get(tx, *root, 0)? else {
        let mut hnsw = load_hnsw_from_btree(tx, *root)?;
        if hnsw.remove(row_id) {
            *root = save_hnsw_to_btree(tx, Some(*root), &hnsw)?;
            return Ok(true);
        }
        return Ok(false);
    };
    let mut hdr = PagedHnswHeader::decode(&hdr_bytes)?;
    let Some(raw) = TableBTree::get(tx, *root, row_id as RowId)? else {
        return Ok(false);
    };
    let removed = decode_hnsw_node(&raw)?;
    let _ = tx.table_delete(root, row_id as RowId)?;
    hdr.count = hdr.count.saturating_sub(1);

    // Clean up inbound neighbor references only in directly adjacent nodes.
    let mut touched: HashMap<u64, HnswNode> = HashMap::new();
    for (lc, nbrs) in removed.neighbors.iter().enumerate() {
        for &nb_id in nbrs {
            if let std::collections::hash_map::Entry::Vacant(e) = touched.entry(nb_id) {
                if let Some(nb_raw) = TableBTree::get(tx, *root, nb_id as RowId)? {
                    e.insert(decode_hnsw_node(&nb_raw)?);
                }
            }
            if let Some(nb) = touched.get_mut(&nb_id) {
                if let Some(list) = nb.neighbors.get_mut(lc) {
                    list.retain(|&id| id != row_id);
                }
            }
        }
    }
    let mut touched_ids: Vec<u64> = touched.keys().copied().collect();
    touched_ids.sort_unstable();
    for nid in touched_ids {
        let node = &touched[&nid];
        tx.table_put(root, nid as RowId, &encode_hnsw_node(node))?;
    }

    if hdr.entry_point == Some(row_id) {
        if hdr.count == 0 {
            hdr.entry_point = None;
            hdr.max_level = 0;
            hdr.dims = None;
        } else {
            // Pick highest-layer remaining node via B+Tree scan (rare: only when entry_point deleted).
            let mut best: Option<(u64, usize)> = None;
            let mut cur = TableBTree::cursor_seek_ge(tx, *root, 1)?;
            while let Some((rid, payload)) = cur.current(tx)? {
                let node = decode_hnsw_node(&payload)?;
                let lvl = node.neighbors.len().saturating_sub(1);
                if best.is_none_or(|(_, bl)| lvl > bl) {
                    best = Some((rid as u64, lvl));
                }
                if !cur.next(tx)? {
                    break;
                }
            }
            if let Some((new_ep, new_max)) = best {
                hdr.entry_point = Some(new_ep);
                hdr.max_level = new_max;
            } else {
                hdr.entry_point = None;
                hdr.max_level = 0;
                hdr.dims = None;
            }
        }
    }
    tx.table_put(root, 0, &hdr.encode())?;
    Ok(true)
}

/// The most nodes that room is made for before any is read. An index with more makes
/// the rest of its room as they are read.
const NODES_ROOM: u64 = 1 << 16;

/// Loads a persisted [`HnswIndex`] from its `TableBTree` (supports both binary
/// per-node v2 format and legacy JSON chunks).
pub(crate) fn load_hnsw_from_btree<R: PageReader>(
    reader: &R,
    root: PageId,
) -> Result<HnswIndex, FerrousDBError> {
    if let Some(hdr_bytes) = TableBTree::get(reader, root, 0)? {
        let hdr = PagedHnswHeader::decode(&hdr_bytes)?;
        // The count is whatever the file says: it only says how much room to make
        // before the nodes are read, and never more than `NODES_ROOM`.
        let mut nodes = HashMap::with_capacity(hdr.count.min(NODES_ROOM) as usize);
        let mut cur = TableBTree::cursor_seek_ge(reader, root, 1)?;
        while let Some((rid, payload)) = cur.current(reader)? {
            nodes.insert(rid as u64, decode_hnsw_node(&payload)?);
            if !cur.next(reader)? {
                break;
            }
        }
        return Ok(HnswIndex {
            metric: hdr.metric,
            dims: hdr.dims,
            m: hdr.m,
            ef_construction: hdr.ef_construction,
            entry_point: hdr.entry_point,
            max_level: hdr.max_level,
            nodes,
        });
    }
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

/// Saves an [`HnswIndex`] into a compact binary per-node `TableBTree` (`RowId = 0`
/// header + `RowId = node_id` per node) and returns the new root page.
pub(crate) fn save_hnsw_to_btree(
    tx: &mut PagedWriteTx,
    old_root: Option<PageId>,
    index: &HnswIndex,
) -> Result<PageId, FerrousDBError> {
    if let Some(old) = old_root {
        tx.drop_table_tree(old)?;
    }
    let mut root = tx.create_table_tree()?;
    let hdr = PagedHnswHeader {
        metric: index.metric,
        dims: index.dims,
        m: index.m,
        ef_construction: index.ef_construction,
        entry_point: index.entry_point,
        max_level: index.max_level,
        count: index.nodes.len() as u64,
    };
    tx.table_put(&mut root, 0, &hdr.encode())?;
    let mut ids: Vec<u64> = index.nodes.keys().copied().collect();
    ids.sort_unstable();
    for id in ids {
        tx.table_put(&mut root, id as RowId, &encode_hnsw_node(&index.nodes[&id]))?;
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

    #[test]
    fn a_count_of_nodes_that_the_index_does_not_have_makes_no_room() {
        use crate::core::paged::PagedBackend;
        use ferrous_storage::OpenOptions;

        let backend = PagedBackend::open_memory(OpenOptions::default()).unwrap();
        let mut tx = backend.begin_write().unwrap();
        let mut index = HnswIndex::new(VectorMetric::L2);
        index.insert(1, vec![1.0, 0.0]).unwrap();
        index.insert(2, vec![0.0, 1.0]).unwrap();
        let mut root = save_hnsw_to_btree(&mut tx, None, &index).unwrap();
        // The header says how many nodes follow it, and a file may say anything. The
        // largest first: room for that many cannot even be asked for, so before the
        // count was bounded this was a panic and not the end of the process.
        for count in [u64::MAX, 1 << 40] {
            let written = TableBTree::get(&tx, root, 0).unwrap().unwrap();
            let mut hdr = PagedHnswHeader::decode(&written).unwrap();
            hdr.count = count;
            tx.table_put(&mut root, 0, &hdr.encode()).unwrap();
            let read = load_hnsw_from_btree(&tx, root).unwrap();
            assert_eq!(read.nodes.len(), 2, "with a count of {count}");
        }
    }

    #[test]
    fn a_node_with_more_dimensions_than_its_bytes_is_refused() {
        let mut node = encode_hnsw_node(&HnswNode {
            vector: vec![1.0],
            neighbors: Vec::new(),
        });
        assert_eq!(decode_hnsw_node(&node).unwrap().vector, vec![1.0]);
        // The bytes of one dimension, and a count of more. Four times the last three
        // does not fit 32 bits, which is the size of a `usize` in WebAssembly.
        for dims in [2u32, 0x4000_0000, 0x4000_0001, u32::MAX] {
            node[0..4].copy_from_slice(&dims.to_le_bytes());
            assert!(
                decode_hnsw_node(&node).is_err(),
                "{dims} dimensions were read from the bytes of one"
            );
        }
    }
}
