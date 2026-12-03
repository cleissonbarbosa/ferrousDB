//! Pull-based Streaming Executor (Volcano/Iterator model) operating directly
//! over `ferrous_storage::PageReader` (`TableCursor` and `IndexCursor`).
//!
//! Eliminates full-table in-memory materialization for metadata counts,
//! index-only range counts, composite/single-column index scans, indexed
//! `ORDER BY ... LIMIT`, unindexed Top-N heap scans, and streaming filter+limit.

use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::{BinaryHeap, HashMap},
};

use ferrous_storage::{
    decode_index_entry_rowid, encode_index_prefix_high, encode_index_prefix_low, IndexBTree,
    PageId, PageReader, RowId, TableBTree,
};

use crate::core::{
    condition::Condition,
    error_handling::FerrousDBError,
    generated::Generated,
    join::{Source, Sources},
    paged::{
        decode_table_row_with_gen, index_scan_raw_range, table_get_row, to_storage_value,
        CatalogState, TableMeta,
    },
    planner::PhysicalPlan,
    query::{Prepared, ResultSet, Select},
    row::{DataType, Row},
};

/// Pull-based streaming row operator (Volcano iterator interface).
pub(crate) trait RowStream {
    fn next_row(&mut self) -> Result<Option<Row>, FerrousDBError>;
}

/// Streaming sequential scan over an on-disk `TableBTree`.
pub(crate) struct TableScanStream<'a, R: PageReader> {
    reader: &'a R,
    meta: &'a TableMeta,
    cursor: ferrous_storage::TableCursor,
    virtual_gen: Option<Generated>,
}

impl<'a, R: PageReader> TableScanStream<'a, R> {
    pub(crate) fn new(reader: &'a R, meta: &'a TableMeta) -> Result<Self, FerrousDBError> {
        let cursor = TableBTree::cursor_first(reader, meta.root_page)?;
        let virtual_gen = if meta.has_virtual() {
            Some(Generated::virtual_of(&meta.empty_table())?)
        } else {
            None
        };
        Ok(Self {
            reader,
            meta,
            cursor,
            virtual_gen,
        })
    }
}

impl<R: PageReader> RowStream for TableScanStream<'_, R> {
    fn next_row(&mut self) -> Result<Option<Row>, FerrousDBError> {
        let Some((row_id, bytes)) = self.cursor.current(self.reader)? else {
            return Ok(None);
        };
        let row = decode_table_row_with_gen(self.meta, row_id, &bytes, self.virtual_gen.as_ref())?;
        self.cursor.next(self.reader)?;
        Ok(Some(row))
    }
}

/// Streaming filtered scan over any upstream [`RowStream`].
pub(crate) struct FilterStream<S> {
    input: S,
    condition: Condition,
}

impl<S: RowStream> FilterStream<S> {
    pub(crate) fn new(input: S, condition: Condition) -> Self {
        Self { input, condition }
    }
}

impl<S: RowStream> RowStream for FilterStream<S> {
    fn next_row(&mut self) -> Result<Option<Row>, FerrousDBError> {
        while let Some(row) = self.input.next_row()? {
            if self.condition.matches(&row)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

/// Streaming range scan over an on-disk `IndexBTree`, yielding decoded table rows
/// on demand without buffering all candidate `RowId`s in memory.
pub(crate) struct IndexScanStream<'a, R: PageReader> {
    reader: &'a R,
    meta: &'a TableMeta,
    cursor: ferrous_storage::IndexCursor,
    high: Option<Vec<u8>>,
    descending: bool,
    low: Option<Vec<u8>>,
    done: bool,
}

impl<'a, R: PageReader> IndexScanStream<'a, R> {
    pub(crate) fn new(
        reader: &'a R,
        meta: &'a TableMeta,
        index_root: PageId,
        low: Option<Vec<u8>>,
        high: Option<Vec<u8>>,
        descending: bool,
    ) -> Result<Self, FerrousDBError> {
        let cursor = if !descending {
            match &low {
                Some(lo) => IndexBTree::cursor_seek_ge(reader, index_root, lo)?,
                None => IndexBTree::cursor_first(reader, index_root)?,
            }
        } else {
            match &high {
                Some(hi) => IndexBTree::cursor_seek_le(reader, index_root, hi)?,
                None => IndexBTree::cursor_last(reader, index_root)?,
            }
        };
        Ok(Self {
            reader,
            meta,
            cursor,
            high,
            descending,
            low,
            done: false,
        })
    }
}

impl<R: PageReader> RowStream for IndexScanStream<'_, R> {
    fn next_row(&mut self) -> Result<Option<Row>, FerrousDBError> {
        while !self.done {
            let Some(k) = self.cursor.current(self.reader)? else {
                self.done = true;
                return Ok(None);
            };
            if !self.descending {
                if let Some(hi) = &self.high {
                    if k.as_slice() > hi.as_slice() {
                        self.done = true;
                        return Ok(None);
                    }
                }
            } else if let Some(lo) = &self.low {
                if k.as_slice() < lo.as_slice() {
                    self.done = true;
                    return Ok(None);
                }
            }
            let rid = decode_index_entry_rowid(&k)?;
            if !self.descending {
                self.cursor.next(self.reader)?;
            } else {
                self.cursor.prev(self.reader)?;
            }
            if let Some(row) = table_get_row(self.reader, self.meta, rid)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

/// Executes a [`PhysicalPlan`] directly on `reader`. Returns `Ok(None)` when the
/// plan is [`PhysicalPlan::GeneralFallback`] so the caller can invoke the full
/// relational engine.
pub(crate) fn execute_physical_plan<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    plan: &PhysicalPlan,
    select: &Select,
) -> Result<Option<ResultSet>, FerrousDBError> {
    match plan {
        PhysicalPlan::O1TableCount {
            output_column,
            row_count,
            ..
        } => Ok(Some(ResultSet {
            columns: vec![output_column.clone()],
            rows: vec![vec![Some(DataType::Integer(*row_count as i64))]],
        })),

        PhysicalPlan::IndexOnlyRangeCount {
            output_column,
            range,
            ..
        } => {
            let count = IndexBTree::count_range(
                reader,
                range.root_page,
                range.low.as_deref(),
                range.high.as_deref(),
            )?;
            Ok(Some(ResultSet {
                columns: vec![output_column.clone()],
                rows: vec![vec![Some(DataType::Integer(count as i64))]],
            }))
        }

        PhysicalPlan::IndexPrefixScan {
            table,
            qualifier,
            ranges,
            ..
        } => {
            let tmeta = &catalog.tables[table];
            let mut rids: Vec<RowId> = Vec::new();
            for range in ranges {
                let mut part = index_scan_raw_range(
                    reader,
                    range.root_page,
                    range.low.as_deref(),
                    range.high.as_deref(),
                    false,
                    usize::MAX,
                )?;
                rids.append(&mut part);
            }
            rids.sort_unstable();
            rids.dedup();
            let mut mini = tmeta.empty_table();
            mini.rows.reserve(rids.len());
            for rid in rids {
                if let Some(row) = table_get_row(reader, tmeta, rid)? {
                    mini.rows.push(row);
                }
            }
            Ok(Some(finish_single_table(select, qualifier, mini)?))
        }

        PhysicalPlan::IndexOrderLimit {
            table,
            qualifier,
            root_page,
            descending,
            needed,
            ..
        } => {
            let tmeta = &catalog.tables[table];
            let mut stream =
                IndexScanStream::new(reader, tmeta, *root_page, None, None, *descending)?;
            let mut mini = tmeta.empty_table();
            mini.rows.reserve((*needed).min(1024));
            while mini.rows.len() < *needed {
                let Some(row) = stream.next_row()? else {
                    break;
                };
                mini.rows.push(row);
            }
            Ok(Some(finish_single_table(select, qualifier, mini)?))
        }

        PhysicalPlan::TopNTableScan {
            table,
            qualifier,
            order_col,
            ascending,
            nulls_first,
            needed,
            filter_sql,
            ..
        } => {
            let tmeta = &catalog.tables[table];
            let scan = TableScanStream::new(reader, tmeta)?;
            let rows = if let Some(sql) = filter_sql {
                let cond = Condition::parse(&tmeta.empty_table(), sql)?;
                collect_top_n(
                    FilterStream::new(scan, cond),
                    *order_col,
                    *ascending,
                    *nulls_first,
                    *needed,
                )?
            } else {
                collect_top_n(scan, *order_col, *ascending, *nulls_first, *needed)?
            };
            let mut mini = tmeta.empty_table();
            mini.rows = rows;
            Ok(Some(finish_single_table(select, qualifier, mini)?))
        }

        PhysicalPlan::StreamingFilterLimit {
            table,
            qualifier,
            needed,
            filter_sql,
        } => {
            let tmeta = &catalog.tables[table];
            let mut mini = tmeta.empty_table();
            mini.rows.reserve((*needed).min(1024));
            if let Some(sql) = filter_sql {
                let cond = Condition::parse(&tmeta.empty_table(), sql)?;
                let mut stream = FilterStream::new(TableScanStream::new(reader, tmeta)?, cond);
                while mini.rows.len() < *needed {
                    let Some(row) = stream.next_row()? else {
                        break;
                    };
                    mini.rows.push(row);
                }
            } else {
                let mut stream = TableScanStream::new(reader, tmeta)?;
                while mini.rows.len() < *needed {
                    let Some(row) = stream.next_row()? else {
                        break;
                    };
                    mini.rows.push(row);
                }
            }
            Ok(Some(finish_single_table(select, qualifier, mini)?))
        }

        PhysicalPlan::StreamingTableScan {
            table, qualifier, ..
        } => {
            let tmeta = &catalog.tables[table];
            let sources = Sources::new(vec![Source {
                qualifier: qualifier.clone(),
                table: Cow::Owned(tmeta.empty_table()),
                indexes: Vec::new(),
                rows_known: true,
            }]);
            let prepared = Prepared::new(select, &sources)?;
            let mut stream = TableScanStream::new(reader, tmeta)?;
            Ok(Some(prepared.run_streaming_rows(|| stream.next_row())?))
        }

        PhysicalPlan::PagedHashJoin {
            left_table,
            left_qualifier,
            right_table,
            right_qualifier,
            left_col,
            right_col,
            is_left_join,
            ..
        } => {
            let left_meta = &catalog.tables[left_table];
            let right_meta = &catalog.tables[right_table];
            let sources = Sources::new(vec![
                Source {
                    qualifier: left_qualifier.clone(),
                    table: Cow::Owned(left_meta.empty_table()),
                    indexes: Vec::new(),
                    rows_known: true,
                },
                Source {
                    qualifier: right_qualifier.clone(),
                    table: Cow::Owned(right_meta.empty_table()),
                    indexes: Vec::new(),
                    rows_known: true,
                },
            ]);
            let prepared = Prepared::new(select, &sources)?;

            // Build hash table on the inner (right) table by streaming pages once.
            let mut build: HashMap<DataType, Vec<Vec<Option<DataType>>>> = HashMap::new();
            let mut right_stream = TableScanStream::new(reader, right_meta)?;
            while let Some(rrow) = right_stream.next_row()? {
                if let Some(Some(key)) = rrow.values.get(*right_col) {
                    build.entry(key.clone()).or_default().push(rrow.values);
                }
            }

            let right_width = right_meta.schema.len();
            let mut left_stream = TableScanStream::new(reader, left_meta)?;
            let mut cur_left: Option<Vec<Option<DataType>>> = None;
            let mut cur_matches: Vec<Vec<Option<DataType>>> = Vec::new();
            let mut match_idx: usize = 0;

            let rs = prepared.run_streaming_rows(|| loop {
                if match_idx < cur_matches.len() {
                    let lvals = cur_left.as_ref().unwrap();
                    let rvals = &cur_matches[match_idx];
                    match_idx += 1;
                    let mut combined = Vec::with_capacity(lvals.len() + right_width);
                    combined.extend(lvals.iter().cloned());
                    combined.extend(rvals.iter().cloned());
                    return Ok(Some(Row {
                        id: 0,
                        values: combined,
                    }));
                }
                let Some(lrow) = left_stream.next_row()? else {
                    return Ok(None);
                };
                if let Some(Some(key)) = lrow.values.get(*left_col) {
                    if let Some(hits) = build.get(key) {
                        cur_matches = hits.clone();
                        cur_left = Some(lrow.values);
                        match_idx = 0;
                        continue;
                    }
                }
                if *is_left_join {
                    let mut combined = Vec::with_capacity(lrow.values.len() + right_width);
                    combined.extend(lrow.values);
                    combined.resize(combined.len() + right_width, None);
                    return Ok(Some(Row {
                        id: 0,
                        values: combined,
                    }));
                }
            })?;
            Ok(Some(rs))
        }

        PhysicalPlan::PagedIndexNestedLoopJoin {
            left_table,
            left_qualifier,
            right_table,
            right_qualifier,
            left_col,
            right_index_root,
            right_index_desc,
            is_left_join,
            ..
        } => {
            let left_meta = &catalog.tables[left_table];
            let right_meta = &catalog.tables[right_table];
            let sources = Sources::new(vec![
                Source {
                    qualifier: left_qualifier.clone(),
                    table: Cow::Owned(left_meta.empty_table()),
                    indexes: Vec::new(),
                    rows_known: true,
                },
                Source {
                    qualifier: right_qualifier.clone(),
                    table: Cow::Owned(right_meta.empty_table()),
                    indexes: Vec::new(),
                    rows_known: true,
                },
            ]);
            let prepared = Prepared::new(select, &sources)?;

            let right_width = right_meta.schema.len();
            let mut left_stream = TableScanStream::new(reader, left_meta)?;
            let mut cur_left: Option<Vec<Option<DataType>>> = None;
            let mut cur_rids: Vec<RowId> = Vec::new();
            let mut rid_idx: usize = 0;

            let rs = prepared.run_streaming_rows(|| loop {
                while rid_idx < cur_rids.len() {
                    let rid = cur_rids[rid_idx];
                    rid_idx += 1;
                    if let Some(rrow) = table_get_row(reader, right_meta, rid)? {
                        let lvals = cur_left.as_ref().unwrap();
                        let mut combined = Vec::with_capacity(lvals.len() + right_width);
                        combined.extend(lvals.iter().cloned());
                        combined.extend(rrow.values);
                        return Ok(Some(Row {
                            id: 0,
                            values: combined,
                        }));
                    }
                }
                let Some(lrow) = left_stream.next_row()? else {
                    return Ok(None);
                };
                if let Some(Some(key)) = lrow.values.get(*left_col) {
                    let sv = to_storage_value(Some(key));
                    let lo = encode_index_prefix_low(&[(&sv, *right_index_desc)]);
                    let hi = encode_index_prefix_high(&[(&sv, *right_index_desc)]);
                    let mut rids = index_scan_raw_range(
                        reader,
                        *right_index_root,
                        Some(&lo),
                        Some(&hi),
                        false,
                        usize::MAX,
                    )?;
                    if !rids.is_empty() {
                        rids.sort_unstable();
                        rids.dedup();
                        cur_rids = rids;
                        cur_left = Some(lrow.values);
                        rid_idx = 0;
                        continue;
                    }
                }
                if *is_left_join {
                    let mut combined = Vec::with_capacity(lrow.values.len() + right_width);
                    combined.extend(lrow.values);
                    combined.resize(combined.len() + right_width, None);
                    return Ok(Some(Row {
                        id: 0,
                        values: combined,
                    }));
                }
            })?;
            Ok(Some(rs))
        }

        PhysicalPlan::FullTextIndexScan {
            table,
            qualifier,
            fts_root,
            query,
            ..
        } => {
            let tmeta = &catalog.tables[table];
            let rids = crate::core::fts::match_fts_index_row_ids(reader, *fts_root, query)?;
            let mut mini = tmeta.empty_table();
            mini.rows.reserve(rids.len());
            for rid in rids {
                if let Some(row) = table_get_row(reader, tmeta, rid)? {
                    mini.rows.push(row);
                }
            }
            Ok(Some(finish_single_table(select, qualifier, mini)?))
        }

        PhysicalPlan::VectorKnnScan {
            table,
            qualifier,
            vector_root,
            query_vec,
            needed,
            nulls_first,
            col_not_null,
            ..
        } => {
            let tmeta = &catalog.tables[table];
            if *nulls_first && !*col_not_null {
                let indexed = crate::core::vector::hnsw_paged_node_count(reader, *vector_root)?;
                if indexed != Some(tmeta.row_count) {
                    let sources = Sources::new(vec![Source {
                        qualifier: qualifier.clone(),
                        table: Cow::Owned(tmeta.empty_table()),
                        indexes: Vec::new(),
                        rows_known: true,
                    }]);
                    let prepared = Prepared::new(select, &sources)?;
                    let mut stream = TableScanStream::new(reader, tmeta)?;
                    return Ok(Some(prepared.run_streaming_rows(|| stream.next_row())?));
                }
            }
            let ef = needed.saturating_mul(4).max(64);
            let hits = crate::core::vector::hnsw_search_paged(
                reader,
                *vector_root,
                query_vec,
                *needed,
                ef,
            )?;
            let mut mini = tmeta.empty_table();
            mini.rows.reserve(hits.len());
            for (rid, _) in hits {
                if let Some(row) = table_get_row(reader, tmeta, rid)? {
                    mini.rows.push(row);
                }
            }
            Ok(Some(finish_single_table(select, qualifier, mini)?))
        }

        PhysicalPlan::GeneralFallback => Ok(None),
    }
}

fn finish_single_table(
    select: &Select,
    qualifier: &str,
    mini: crate::core::table::Table,
) -> Result<ResultSet, FerrousDBError> {
    let sources = Sources::new(vec![Source {
        qualifier: qualifier.to_string(),
        table: Cow::Owned(mini),
        indexes: Vec::new(),
        rows_known: true,
    }]);
    let prepared = Prepared::new(select, &sources)?;
    prepared.run(sources)
}

/// Entry stored inside the bounded Top-N max-heap (evicts the *worst* element
/// whenever `heap.len() > k`, preserving exact SQL ordering & `row_id` tie-break).
struct HeapItem {
    key: Option<DataType>,
    row: Row,
    ascending: bool,
    nulls_first: bool,
}

impl HeapItem {
    fn cmp_sql(&self, other: &Self) -> Ordering {
        let ord = match (&self.key, &other.key) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => {
                if self.nulls_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (Some(_), None) => {
                if self.nulls_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (Some(a), Some(b)) => {
                let base = a.cmp(b);
                if self.ascending {
                    base
                } else {
                    base.reverse()
                }
            }
        };
        ord.then_with(|| self.row.id.cmp(&other.row.id))
    }
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_sql(other) == Ordering::Equal
    }
}
impl Eq for HeapItem {}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // BinaryHeap is a max-heap: the *worst* (largest in SQL order) sits at the top.
        self.cmp_sql(other)
    }
}

fn collect_top_n<S: RowStream>(
    mut stream: S,
    order_col: usize,
    ascending: bool,
    nulls_first: bool,
    k: usize,
) -> Result<Vec<Row>, FerrousDBError> {
    if k == 0 {
        return Ok(Vec::new());
    }
    let mut heap: BinaryHeap<HeapItem> = BinaryHeap::with_capacity(k.saturating_add(1));
    while let Some(row) = stream.next_row()? {
        let key = row.values.get(order_col).cloned().flatten();
        let item = HeapItem {
            key,
            row,
            ascending,
            nulls_first,
        };
        if heap.len() < k {
            heap.push(item);
        } else if let Some(worst) = heap.peek() {
            if item.cmp_sql(worst) == Ordering::Less {
                heap.pop();
                heap.push(item);
            }
        }
    }
    let mut sorted = heap.into_sorted_vec();
    Ok(sorted.drain(..).map(|it| it.row).collect())
}
