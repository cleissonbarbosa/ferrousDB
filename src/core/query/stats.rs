//! Persistent table and column statistics for Cost-Based Query Optimization
//! (`ANALYZE [table]`).
//!
//! Statistics are stored in the `SystemCatalog` under [`CatalogKind::Stats`]
//! (`root_page = NO_PAGE`) and loaded alongside table metadata so the planner
//! can estimate predicate selectivity, index lookup costs, and join build/probe
//! cardinalities without scanning tables at query-planning time.

use std::collections::HashSet;

use ferrous_storage::{
    decode_record, encode_record,
    record::{get_uvarint, put_uvarint},
    CatalogEntry, CatalogKind, PageReader, StorageError, StorageValue, TableBTree, NO_PAGE,
};

use crate::core::{
    error_handling::FerrousDBError,
    paged::{decode_table_row, from_storage_value, to_storage_value, TableMeta},
    row::DataType,
};

/// Maximum number of distinct sample hashes tracked per column during `ANALYZE`
/// to keep memory bounded even on multi-million-row tables.
const MAX_DISTINCT_TRACK: usize = 65_536;

/// Statistics for one column of a table.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnStats {
    pub name: String,
    /// Estimated number of distinct non-NULL values (exact up to `MAX_DISTINCT_TRACK`).
    pub distinct_count: u64,
    /// Number of `NULL` values observed in this column.
    pub null_count: u64,
    /// Minimum non-NULL value observed (if any).
    pub min_value: Option<DataType>,
    /// Maximum non-NULL value observed (if any).
    pub max_value: Option<DataType>,
}

/// Persisted statistics for one table.
#[derive(Debug, Clone, PartialEq)]
pub struct TableStats {
    pub object_id: u64,
    pub table_name: String,
    pub row_count: u64,
    pub avg_row_bytes: u64,
    pub columns: Vec<ColumnStats>,
    pub(crate) dirty: bool,
}

impl TableStats {
    /// Looks up statistics for a column by name (case-insensitive fallback).
    pub fn column(&self, name: &str) -> Option<&ColumnStats> {
        self.columns
            .iter()
            .find(|c| c.name == name || c.name.eq_ignore_ascii_case(name))
    }

    /// Estimates the fraction of rows (`0.0..=1.0`) matching `col = value`.
    pub fn estimate_eq_selectivity(&self, col_name: &str) -> f64 {
        if self.row_count == 0 {
            return 0.0;
        }
        let Some(col) = self.column(col_name) else {
            return 0.1;
        };
        let non_null = self.row_count.saturating_sub(col.null_count);
        if non_null == 0 || col.distinct_count == 0 {
            return 0.0;
        }
        let non_null_ratio = non_null as f64 / self.row_count as f64;
        (non_null_ratio / (col.distinct_count as f64)).clamp(1.0 / (self.row_count as f64), 1.0)
    }

    /// Estimates the fraction of rows (`0.0..=1.0`) matching a range `[low, high]`.
    pub fn estimate_range_selectivity(
        &self,
        col_name: &str,
        low: Option<&DataType>,
        high: Option<&DataType>,
    ) -> f64 {
        if self.row_count == 0 {
            return 0.0;
        }
        let Some(col) = self.column(col_name) else {
            return 0.25;
        };
        let non_null_ratio =
            self.row_count.saturating_sub(col.null_count) as f64 / self.row_count as f64;
        if non_null_ratio <= 0.0 {
            return 0.0;
        }
        // Numeric linear interpolation when min & max are known.
        if let (Some(cmin), Some(cmax)) = (&col.min_value, &col.max_value) {
            if let (Some(min_f), Some(max_f)) = (as_f64(cmin), as_f64(cmax)) {
                let span = max_f - min_f;
                if span > 0.0 {
                    let lo_f = low.and_then(as_f64).unwrap_or(min_f).clamp(min_f, max_f);
                    let hi_f = high.and_then(as_f64).unwrap_or(max_f).clamp(min_f, max_f);
                    if hi_f < lo_f {
                        return 0.0;
                    }
                    let frac = ((hi_f - lo_f) / span).clamp(0.01, 1.0);
                    return (non_null_ratio * frac).clamp(0.0, 1.0);
                }
            }
        }
        // Fallback heuristic: bounded range = 25%, one-sided range = 33%.
        let base = if low.is_some() && high.is_some() {
            0.25
        } else {
            0.33
        };
        (non_null_ratio * base).clamp(0.0, 1.0)
    }
}

fn as_f64(v: &DataType) -> Option<f64> {
    match v {
        DataType::Integer(n) => Some(*n as f64),
        DataType::Real(r) => Some(r.get()),
        _ => None,
    }
}

/// Scans `table` via a streaming `TableCursor` and computes fresh [`TableStats`].
pub(crate) fn collect_table_stats<R: PageReader>(
    reader: &R,
    meta: &TableMeta,
    object_id: u64,
) -> Result<TableStats, FerrousDBError> {
    let ncols = meta.schema.len();
    let mut null_counts = vec![0u64; ncols];
    let mut mins: Vec<Option<DataType>> = vec![None; ncols];
    let mut maxs: Vec<Option<DataType>> = vec![None; ncols];
    let mut seen: Vec<HashSet<u64>> = (0..ncols).map(|_| HashSet::new()).collect();
    let mut overflowed = vec![false; ncols];

    let mut cursor = TableBTree::cursor_first(reader, meta.root_page)?;
    let mut row_count = 0u64;
    let mut total_bytes = 0u64;

    while let Some((row_id, bytes)) = cursor.current(reader)? {
        row_count += 1;
        total_bytes += bytes.len() as u64;
        let row = decode_table_row(meta, row_id, &bytes)?;
        for (i, slot) in row.values.iter().enumerate() {
            match slot {
                None => null_counts[i] += 1,
                Some(val) => {
                    if !overflowed[i] {
                        let h = fnv1a_value(val);
                        seen[i].insert(h);
                        if seen[i].len() >= MAX_DISTINCT_TRACK {
                            overflowed[i] = true;
                        }
                    }
                    match &mins[i] {
                        None => mins[i] = Some(val.clone()),
                        Some(cur) if val < cur => mins[i] = Some(val.clone()),
                        _ => {}
                    }
                    match &maxs[i] {
                        None => maxs[i] = Some(val.clone()),
                        Some(cur) if val > cur => maxs[i] = Some(val.clone()),
                        _ => {}
                    }
                }
            }
        }
        cursor.next(reader)?;
    }

    let columns = meta
        .schema
        .iter()
        .enumerate()
        .map(|(i, col)| {
            let distinct_count = if overflowed[i] {
                row_count.saturating_sub(null_counts[i])
            } else {
                seen[i].len() as u64
            };
            ColumnStats {
                name: col.name.clone(),
                distinct_count,
                null_count: null_counts[i],
                min_value: mins[i].take(),
                max_value: maxs[i].take(),
            }
        })
        .collect();

    Ok(TableStats {
        object_id,
        table_name: meta.name.clone(),
        row_count,
        avg_row_bytes: total_bytes.checked_div(row_count).unwrap_or(0),
        columns,
        dirty: true,
    })
}

fn fnv1a_value(v: &DataType) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    };
    match v {
        DataType::Integer(n) => {
            mix(&[1]);
            mix(&n.to_le_bytes());
        }
        DataType::Text(s) => {
            mix(&[2]);
            mix(s.as_bytes());
        }
        DataType::Boolean(b) => {
            mix(&[3, *b as u8]);
        }
        DataType::Real(r) => {
            mix(&[4]);
            let bits = if r.get() == 0.0 {
                0.0f64.to_bits()
            } else {
                r.get().to_bits()
            };
            mix(&bits.to_le_bytes());
        }
        DataType::Blob(b) => {
            mix(&[5]);
            mix(b);
        }
    }
    h
}

/// Encodes [`TableStats`] into a [`CatalogEntry`] (`CatalogKind::Stats`).
pub(crate) fn encode_stats_entry(stats: &TableStats) -> CatalogEntry {
    let mut out = Vec::new();
    put_uvarint(&mut out, stats.row_count);
    put_uvarint(&mut out, stats.avg_row_bytes);
    put_uvarint(&mut out, stats.columns.len() as u64);
    for col in &stats.columns {
        put_uvarint(&mut out, col.name.len() as u64);
        out.extend_from_slice(col.name.as_bytes());
        put_uvarint(&mut out, col.distinct_count);
        put_uvarint(&mut out, col.null_count);
        let bounds: [StorageValue; 2] = [
            to_storage_value(col.min_value.as_ref()),
            to_storage_value(col.max_value.as_ref()),
        ];
        let enc = encode_record(&bounds);
        put_uvarint(&mut out, enc.len() as u64);
        out.extend_from_slice(&enc);
    }
    CatalogEntry {
        object_id: stats.object_id,
        kind: CatalogKind::Stats,
        name: stats.table_name.clone(),
        root_page: NO_PAGE,
        meta_blob: out,
    }
}

/// Decodes a [`CatalogEntry`] (`CatalogKind::Stats`) back into [`TableStats`].
pub(crate) fn decode_stats_entry(entry: CatalogEntry) -> Result<TableStats, FerrousDBError> {
    let b = &entry.meta_blob;
    let mut cur = 0usize;
    let row_count = get_uvarint(b, &mut cur)?;
    let avg_row_bytes = get_uvarint(b, &mut cur)?;
    let col_n = get_uvarint(b, &mut cur)? as usize;
    let mut columns = Vec::with_capacity(col_n.min(1024));
    for _ in 0..col_n {
        let name_len = get_uvarint(b, &mut cur)? as usize;
        let name_end = cur
            .checked_add(name_len)
            .ok_or_else(|| StorageError::Corrupt("stats column name overflow".into()))?;
        if name_end > b.len() {
            return Err(StorageError::Corrupt("truncated stats column name".into()).into());
        }
        let name = std::str::from_utf8(&b[cur..name_end])
            .map_err(|_| StorageError::Corrupt("invalid UTF-8 in stats column name".into()))?
            .to_string();
        cur = name_end;
        let distinct_count = get_uvarint(b, &mut cur)?;
        let null_count = get_uvarint(b, &mut cur)?;
        let rec_len = get_uvarint(b, &mut cur)? as usize;
        let rec_end = cur
            .checked_add(rec_len)
            .ok_or_else(|| StorageError::Corrupt("stats bounds overflow".into()))?;
        if rec_end > b.len() {
            return Err(StorageError::Corrupt("truncated stats bounds".into()).into());
        }
        let rec = decode_record(&b[cur..rec_end])?;
        cur = rec_end;
        let min_value = rec
            .first()
            .cloned()
            .map(from_storage_value)
            .transpose()?
            .flatten();
        let max_value = rec
            .get(1)
            .cloned()
            .map(from_storage_value)
            .transpose()?
            .flatten();
        columns.push(ColumnStats {
            name,
            distinct_count,
            null_count,
            min_value,
            max_value,
        });
    }
    Ok(TableStats {
        object_id: entry.object_id,
        table_name: entry.name,
        row_count,
        avg_row_bytes,
        columns,
        dirty: false,
    })
}
