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
    IndexScan, PageId, PageReader, RowId, TableBTree,
};

use crate::core::{
    condition::{Condition, StoredFields},
    error_handling::FerrousDBError,
    generated::Generated,
    join::{Source, Sources},
    paged::{
        decode_table_row_with_gen, index_scan_raw_range, table_get_row, table_get_row_into,
        table_scan_lent, to_storage_value, CatalogState, TableMeta,
    },
    planner::PhysicalPlan,
    query::{Prepared, ResultSet, Select, Sink},
    row::{keep, DataType, Row},
    stop,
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
/// relational engine. `read` is what
/// [`CostBasedPlanner::plan_select_keeping`](crate::core::planner::CostBasedPlanner::plan_select_keeping)
/// left of the `WHERE` of `select` when it made `plan`.
pub(crate) fn execute_physical_plan<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    plan: &PhysicalPlan,
    select: &Select,
    read: Option<Condition>,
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
            let quick = read.as_ref().and_then(Condition::quick);
            if let Some(test) = quick
                .as_ref()
                .filter(|q| q.complete && !tmeta.has_virtual())
            {
                if let Some(name) = super::planner::detect_count_star(select) {
                    // No projection needs a decoded row. If the record cannot
                    // be read, let the ordinary decoder report the error.
                    let mut scan = ferrous_storage::TableScan::new(reader, tmeta.root_page)?;
                    let mut count = 0i64;
                    loop {
                        let Some((_, record)) = scan.next()? else {
                            return Ok(Some(ResultSet {
                                columns: vec![name],
                                rows: vec![vec![Some(DataType::Integer(count))]],
                            }));
                        };
                        let Some(matches) = test.holds(record) else {
                            break;
                        };
                        count += i64::from(matches);
                    }
                }
            }
            let sources = Sources::new(vec![Source {
                qualifier: qualifier.clone(),
                table: Cow::Borrowed(tmeta.shell()),
                indexes: Vec::new(),
                rows_known: true,
            }]);
            // The planner read the WHERE on these same sources.
            let prepared = match read {
                Some(filter) => Prepared::with_filter(select, &sources, Some(filter))?,
                None => Prepared::new(select, &sources)?,
            };
            let wanted = until_last(prepared.columns_wanted(tmeta.schema.len()));
            if select.limit.is_some() && !select.order_by.is_empty() && !tmeta.has_virtual() {
                let top = prepared.top_by_column(tmeta.shell(), |column, first| {
                    let mut scan = ferrous_storage::TableScan::new(reader, tmeta.root_page)?;
                    let mut row = Row {
                        id: 0,
                        values: Vec::new(),
                    };
                    while let Some((id, bytes)) = scan.next()? {
                        if StoredFields::new(bytes)
                            .and_then(|mut fields| fields.at(column))
                            .flatten()
                            .is_some_and(|v| first.past_limit(Some(&v)))
                        {
                            continue;
                        }
                        crate::core::paged::decode_table_row_into(
                            tmeta,
                            id,
                            bytes,
                            Some(&wanted),
                            None,
                            &mut row,
                        )?;
                        first.offer(&row)?;
                    }
                    Ok(())
                })?;
                if top.is_some() {
                    return Ok(top);
                }
            }
            // What is in the WHERE alone leaves rows out: nothing else may
            // fail for them.
            let quick = quick.filter(|_| prepared.reads_without_failing());
            let rows = |sink: &mut Sink<'_>| {
                table_scan_lent(reader, tmeta, Some(&wanted), quick.as_ref(), sink)
            };
            Ok(Some(prepared.run_lent(rows)?))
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
                    table: Cow::Borrowed(left_meta.shell()),
                    indexes: Vec::new(),
                    rows_known: true,
                },
                Source {
                    qualifier: right_qualifier.clone(),
                    table: Cow::Borrowed(right_meta.shell()),
                    indexes: Vec::new(),
                    rows_known: true,
                },
            ]);
            let prepared = Prepared::new(select, &sources)?;
            let left_width = left_meta.schema.len();
            let right_width = right_meta.schema.len();
            // The columns that are read of each side, and those they are
            // joined by.
            let mut wanted = prepared.columns_wanted(left_width + right_width);
            let mut right_wanted = wanted.split_off(left_width);
            for (wanted, joined) in [(&mut wanted, left_col), (&mut right_wanted, right_col)] {
                if let Some(wanted) = wanted.get_mut(*joined) {
                    *wanted = true;
                }
            }
            let (wanted, right_wanted) = (until_last(wanted), until_last(right_wanted));

            // Build hash table on the inner (right) table by streaming pages once.
            let mut build: HashMap<DataType, Vec<Vec<Option<DataType>>>> = HashMap::new();
            table_scan_lent(
                reader,
                right_meta,
                Some(&right_wanted),
                None,
                &mut |right| {
                    if let Some(Some(key)) = right.values.get(*right_col) {
                        match build.get_mut(key) {
                            Some(rows) => rows.push(right.values.clone()),
                            None => {
                                build.insert(key.clone(), vec![right.values.clone()]);
                            }
                        }
                    }
                    Ok(true)
                },
            )?;

            // The row of both sides, which is the same one for every pair.
            let mut both = Row {
                id: 0,
                values: vec![None; left_width + right_width],
            };
            let rs = prepared.run_lent(|sink| {
                table_scan_lent(reader, left_meta, Some(&wanted), None, &mut |left| {
                    let key = left.values.get(*left_col).and_then(Option::as_ref);
                    let hits = key.and_then(|key| build.get(key));
                    if hits.is_none() && !*is_left_join {
                        return Ok(true);
                    }
                    let (left_values, right_values) = both.values.split_at_mut(left_width);
                    for (held, value) in left_values.iter_mut().zip(&left.values) {
                        keep(held, value.as_ref());
                    }
                    let Some(hits) = hits else {
                        right_values.fill(None);
                        return sink(&both);
                    };
                    for hit in hits {
                        stop::tick()?;
                        let right_values = &mut both.values[left_width..];
                        for (held, value) in right_values.iter_mut().zip(hit) {
                            keep(held, value.as_ref());
                        }
                        if !sink(&both)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                })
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
                    table: Cow::Borrowed(left_meta.shell()),
                    indexes: Vec::new(),
                    rows_known: true,
                },
                Source {
                    qualifier: right_qualifier.clone(),
                    table: Cow::Borrowed(right_meta.shell()),
                    indexes: Vec::new(),
                    rows_known: true,
                },
            ]);
            let prepared = Prepared::new(select, &sources)?;
            let left_width = left_meta.schema.len();
            let right_width = right_meta.schema.len();
            let mut wanted = prepared.columns_wanted(left_width + right_width);
            let right_wanted = until_last(wanted.split_off(left_width));
            if let Some(wanted) = wanted.get_mut(*left_col) {
                *wanted = true;
            }
            let wanted = until_last(wanted);
            let right_gen = if right_meta.has_virtual() {
                Some(Generated::virtual_of(right_meta.shell())?)
            } else {
                None
            };

            // The row of both sides, which is the same one for every pair, and
            // the one of the right side that is copied into it.
            let mut both = Row {
                id: 0,
                values: vec![None; left_width + right_width],
            };
            let mut right = Row {
                id: 0,
                values: Vec::with_capacity(right_width),
            };
            let mut rids: Vec<RowId> = Vec::new();
            let rs = prepared.run_lent(|sink| {
                table_scan_lent(reader, left_meta, Some(&wanted), None, &mut |left| {
                    rids.clear();
                    if let Some(Some(key)) = left.values.get(*left_col) {
                        let sv = to_storage_value(Some(key));
                        let lo = encode_index_prefix_low(&[(&sv, *right_index_desc)]);
                        let hi = encode_index_prefix_high(&[(&sv, *right_index_desc)]);
                        let mut keys = IndexScan::new(reader, *right_index_root, Some(&lo))?;
                        while let Some(key) = keys.next()? {
                            if key > hi.as_slice() {
                                break;
                            }
                            rids.push(decode_index_entry_rowid(key)?);
                        }
                        rids.sort_unstable();
                        rids.dedup();
                    }
                    if rids.is_empty() && !*is_left_join {
                        return Ok(true);
                    }
                    for (held, value) in both.values.iter_mut().zip(&left.values) {
                        keep(held, value.as_ref());
                    }
                    for rid in &rids {
                        let read = table_get_row_into(
                            reader,
                            right_meta,
                            *rid,
                            Some(&right_wanted),
                            right_gen.as_ref(),
                            &mut right,
                        )?;
                        if !read {
                            continue;
                        }
                        let right_values = &mut both.values[left_width..];
                        for (held, value) in right_values.iter_mut().zip(&right.values) {
                            keep(held, value.as_ref());
                        }
                        if !sink(&both)? {
                            return Ok(false);
                        }
                    }
                    if !rids.is_empty() {
                        return Ok(true);
                    }
                    both.values[left_width..].fill(None);
                    sink(&both)
                })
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
            ..
        } => {
            let tmeta = &catalog.tables[table];
            if !vector_index_has_the_first(reader, tmeta, plan)? {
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

/// Whether the vector index of a [`PhysicalPlan::VectorKnnScan`] has the rows
/// that come first. Where a row without a vector comes before the others and
/// the column may have none, it has them only if it has every row of the
/// table: the rows are otherwise all read and sorted. Any other plan reads
/// what it says.
pub(crate) fn vector_index_has_the_first<R: PageReader>(
    reader: &R,
    tmeta: &TableMeta,
    plan: &PhysicalPlan,
) -> Result<bool, FerrousDBError> {
    let PhysicalPlan::VectorKnnScan {
        vector_root,
        nulls_first: true,
        col_not_null: false,
        ..
    } = plan
    else {
        return Ok(true);
    };
    let indexed = crate::core::vector::hnsw_paged_node_count(reader, *vector_root)?;
    Ok(indexed == Some(tmeta.row_count))
}

/// Which columns are wanted, without those after the last that is: what is
/// stored of a row after it is not read.
fn until_last(mut wanted: Vec<bool>) -> Vec<bool> {
    while wanted.last() == Some(&false) {
        wanted.pop();
    }
    wanted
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
