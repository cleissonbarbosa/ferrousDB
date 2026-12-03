//! Pull-based Streaming Executor (Volcano/Iterator model) operating directly
//! over `ferrous_storage::PageReader` (`TableCursor` and `IndexCursor`).
//!
//! Eliminates full-table in-memory materialization for metadata counts,
//! index-only range counts, composite/single-column index scans, indexed
//! `ORDER BY ... LIMIT`, unindexed Top-N heap scans, and streaming filter+limit.

use std::{borrow::Cow, cmp::Ordering, collections::BinaryHeap};

use ferrous_storage::{
    decode_index_entry_rowid, IndexBTree, PageId, PageReader, RowId, TableBTree,
};

use crate::core::{
    condition::Condition,
    error_handling::FerrousDBError,
    generated::Generated,
    join::{Source, Sources},
    paged::{
        decode_table_row_with_gen, index_scan_raw_range, table_get_row, CatalogState, TableMeta,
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
