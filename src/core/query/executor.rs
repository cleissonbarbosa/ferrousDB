//! Pull-based Streaming Executor (Volcano/Iterator model) operating directly
//! over `ferrous_storage::PageReader` (`TableCursor` and `IndexCursor`).
//!
//! Eliminates full-table in-memory materialization for metadata counts,
//! index-only range counts, composite/single-column index scans, indexed
//! `ORDER BY ... LIMIT`, unindexed Top-N heap scans, and streaming filter+limit.

use std::{borrow::Cow, cmp::Ordering, collections::BinaryHeap};

use ferrous_storage::{
    decode_index_entry_rowid, record::encode_lent_key_part, IndexBTree, IndexScan, PageReader,
    RowId, TableBTree,
};

use crate::core::{
    condition::{Condition, StoredFields},
    error_handling::FerrousDBError,
    generated::Generated,
    join::{Source, Sources},
    paged::{
        decode_table_row_with_gen, index_scan_raw_range, lent_value, table_get_row,
        table_scan_lent, CatalogState, IndexMeta, TableMeta,
    },
    paged_join::{self, JoinPlan},
    planner::{IndexKeyRange, PhysicalPlan, PlanCost},
    query::{Prepared, ResultSet, Select, Sink},
    row::{DataType, Row},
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

/// The first rows by the leading column of an index. A reverse scan reverses
/// the row ids too, and a composite index orders ties by its remaining keys.
/// Neither is the tie order of ORDER BY, which is the order of the table.
fn indexed_top_n<R: PageReader>(
    reader: &R,
    table: &TableMeta,
    index: &IndexMeta,
    backwards: bool,
    needed: usize,
    (column, column_desc): (usize, bool),
) -> Result<Vec<Row>, FerrousDBError> {
    let mut rows = Vec::with_capacity(needed.min(1024));
    if needed == 0 {
        return Ok(rows);
    }
    let mut cursor = if backwards {
        IndexBTree::cursor_last(reader, index.root_page)?
    } else {
        IndexBTree::cursor_first(reader, index.root_page)?
    };
    while rows.len() < needed {
        stop::tick()?;
        let Some(key) = cursor.current(reader)? else {
            break;
        };
        let id = decode_index_entry_rowid(&key)?;
        if let Some(row) = table_get_row(reader, table, id)? {
            rows.push(row);
        }
        if backwards {
            cursor.prev(reader)?;
        } else {
            cursor.next(reader)?;
        }
    }

    let single = index.keys.len() == 1;
    if single && (!backwards || index.unique) {
        return Ok(rows);
    }

    // Only the last group can straddle the cutoff. If it does, seek to
    // its first entry and take the lowest ids, including any we passed over.
    if let (Some(last), Some(next)) = (rows.last(), cursor.current(reader)?) {
        let value = last.get(column);
        let mut prefix = Vec::new();
        encode_lent_key_part(&mut prefix, lent_value(value), column_desc);
        if next.starts_with(&prefix) {
            let start = rows.partition_point(|row| row.get(column) != value);
            let take = needed - start;
            rows.truncate(start);
            for id in first_tied_ids(reader, index, &prefix, take)? {
                if let Some(row) = table_get_row(reader, table, id)? {
                    rows.push(row);
                }
            }
        }
    }
    // Keep the groups in index order for the final stable sort and slice.
    for group in rows.chunk_by_mut(|a, b| a.get(column) == b.get(column)) {
        if group.len() > 1 {
            stop::sort_by(group, |a, b| a.id.cmp(&b.id))?;
        }
    }
    Ok(rows)
}

/// The lowest row ids for a tie cut by LIMIT. A single-column index has them
/// first. For a composite index inspect the suffixes, keeping only `take` ids.
fn first_tied_ids<R: PageReader>(
    reader: &R,
    index: &IndexMeta,
    prefix: &[u8],
    take: usize,
) -> Result<Vec<RowId>, FerrousDBError> {
    let mut entries = IndexScan::new(reader, index.root_page, Some(prefix))?;
    let mut ids = Vec::with_capacity(take);
    while ids.len() < take {
        stop::tick()?;
        let Some(key) = entries.next()? else { break };
        if !key.starts_with(prefix) {
            return Ok(ids);
        }
        ids.push(decode_index_entry_rowid(key)?);
    }
    if index.keys.len() == 1 {
        return Ok(ids);
    }
    let mut ids = BinaryHeap::from(ids);
    while let Some(key) = entries.next()? {
        stop::tick()?;
        if !key.starts_with(prefix) {
            break;
        }
        let id = decode_index_entry_rowid(key)?;
        if let Some(mut last) = ids.peek_mut() {
            if id < *last {
                *last = id;
            }
        }
    }
    Ok(ids.into_vec())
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
            ranges,
            ..
        } => {
            let mut count = 0;
            for range in ranges {
                stop::tick()?;
                let (low, high) = (range.low.as_deref(), range.high.as_deref());
                count += IndexBTree::count_range(reader, range.root_page, low, high)?;
            }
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
            // What is asked of them is read and nothing else, if nothing of it
            // may fail.
            if let Some(plan) = JoinPlan::by_ranges(catalog, select, ranges) {
                if let Some(rows) = paged_join::run(reader, catalog, &plan)? {
                    return Ok(Some(rows));
                }
            }
            let tmeta = &catalog.tables[table];
            let mut rids: Vec<RowId> = Vec::new();
            for (read, range) in (1..).zip(ranges) {
                let mut part = index_scan_raw_range(
                    reader,
                    range.root_page,
                    range.low.as_deref(),
                    range.high.as_deref(),
                    false,
                    usize::MAX,
                )?;
                rids.append(&mut part);
                if IndexKeyRange::finds_too_many(ranges, read, rids.len(), tmeta.row_count) {
                    let scan = PhysicalPlan::StreamingTableScan {
                        table: table.clone(),
                        qualifier: qualifier.clone(),
                        grouped: false,
                        cost: PlanCost::table_scan(tmeta.row_count),
                    };
                    let sources = Sources::new(vec![Source {
                        qualifier: qualifier.clone(),
                        table: Cow::Borrowed(tmeta.shell()),
                        indexes: Vec::new(),
                        rows_known: true,
                    }]);
                    let filter = select.condition.as_ref();
                    let filter = filter.map(|sql| Condition::parse(&sources, sql));
                    let filter = filter.transpose()?;
                    return execute_physical_plan(reader, catalog, &scan, select, filter);
                }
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
            let Some(index) = catalog.index_at(*root_page) else {
                return Ok(None);
            };
            let Some(columns) = index.plain_columns() else {
                return Ok(None);
            };
            let (name, column_desc) = columns[0];
            let Some(column) = tmeta.position(name) else {
                return Ok(None);
            };
            let mut mini = tmeta.empty_table();
            mini.rows = indexed_top_n(
                reader,
                tmeta,
                index,
                *descending,
                *needed,
                (column, column_desc),
            )?;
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
            let filter = filter_sql
                .as_ref()
                .map(|sql| Condition::parse(&tmeta.empty_table(), sql))
                .transpose()?;
            let order = FirstBy {
                column: *order_col,
                ascending: *ascending,
                nulls_first: *nulls_first,
            };
            let rows = if tmeta.has_virtual() {
                let mut scan = TableScanStream::new(reader, tmeta)?;
                let mut first = TopN::new(order, *needed);
                while let Some(row) = scan.next_row()? {
                    if filter.as_ref().map_or(Ok(true), |one| one.matches(&row))? {
                        first.offer(row);
                    }
                }
                first.in_order()
            } else {
                stored_top_n(reader, tmeta, order, *needed, filter.as_ref())?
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

        PhysicalPlan::PagedJoin { plan } => paged_join::run(reader, catalog, plan),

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

/// The column that rows are sorted by, and which way.
#[derive(Clone, Copy)]
struct FirstBy {
    column: usize,
    ascending: bool,
    nulls_first: bool,
}

impl FirstBy {
    /// How a value compares with one that is kept, in the order asked for.
    fn compare(self, left: Option<&DataType>, right: Option<&DataType>) -> Ordering {
        match (left, right) {
            (Some(left), Some(right)) => self.directed(left.cmp(right)),
            _ => self.with_null(left.is_none(), right.is_none()),
        }
    }

    fn directed(self, ordering: Ordering) -> Ordering {
        match self.ascending {
            true => ordering,
            false => ordering.reverse(),
        }
    }

    /// The same when one of the two at least is NULL.
    fn with_null(self, left: bool, right: bool) -> Ordering {
        match self.nulls_first {
            true => right.cmp(&left),
            false => left.cmp(&right),
        }
    }

    /// The same for the value that is in a stored record, which is not copied
    /// from it. There is none when it cannot be read.
    fn compare_stored(self, record: &[u8], right: Option<&DataType>) -> Option<Ordering> {
        let mut stored = StoredFields::new(record)?;
        if let Some(DataType::Text(right)) = right {
            if let Some(left) = stored.text_at(self.column)? {
                return Some(self.directed(left.cmp(right.as_bytes())));
            }
        }
        Some(self.compare(stored.value_at(self.column)?.as_ref(), right))
    }
}

/// A row that is one of the first so far.
struct HeapItem {
    row: Row,
    order: FirstBy,
}

impl HeapItem {
    fn key(&self) -> Option<&DataType> {
        self.row.values.get(self.order.column)?.as_ref()
    }
}

impl PartialEq for HeapItem {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for HeapItem {}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapItem {
    /// A `BinaryHeap` has its largest on top: the last in the order asked for.
    fn cmp(&self, other: &Self) -> Ordering {
        let ordering = self.order.compare(self.key(), other.key());
        ordering.then_with(|| self.row.id.cmp(&other.row.id))
    }
}

/// The first rows in an order, of those it is offered in the order of their
/// ids.
struct TopN {
    order: FirstBy,
    most: usize,
    heap: BinaryHeap<HeapItem>,
}

impl TopN {
    fn new(order: FirstBy, most: usize) -> Self {
        Self {
            order,
            most,
            heap: BinaryHeap::with_capacity(most.saturating_add(1)),
        }
    }

    /// The last of those kept, once there are as many as are wanted: a row
    /// that does not come before it is not one of the first.
    fn last(&self) -> Option<&HeapItem> {
        self.heap.peek().filter(|_| self.heap.len() >= self.most)
    }

    fn offer(&mut self, row: Row) {
        let item = HeapItem {
            row,
            order: self.order,
        };
        if self.last().is_some_and(|last| item >= *last) {
            return;
        }
        self.heap.push(item);
        if self.heap.len() > self.most {
            self.heap.pop();
        }
    }

    fn in_order(self) -> Vec<Row> {
        let sorted = self.heap.into_sorted_vec();
        sorted.into_iter().map(|item| item.row).collect()
    }
}

/// The first rows of a table without `VIRTUAL` columns. What a row is sorted
/// by is looked at where it is stored, and only one that may be of the first is
/// read. `filter` never fails, so it is not asked of the others.
fn stored_top_n<R: PageReader>(
    reader: &R,
    meta: &TableMeta,
    order: FirstBy,
    most: usize,
    filter: Option<&Condition>,
) -> Result<Vec<Row>, FerrousDBError> {
    let mut first = TopN::new(order, most);
    let quick = filter.and_then(Condition::quick);
    let mut scan = ferrous_storage::TableScan::new(reader, meta.root_page)?;
    while let Some((id, record)) = scan.next()? {
        stop::tick()?;
        let late = first
            .last()
            .and_then(|last| order.compare_stored(record, last.key()))
            .is_some_and(Ordering::is_ge);
        if late || quick.as_ref().is_some_and(|test| !test.may_hold(record)) {
            continue;
        }
        let row = decode_table_row_with_gen(meta, id, record, None)?;
        if filter.map_or(Ok(true), |one| one.matches(&row))? {
            first.offer(row);
        }
    }
    Ok(first.in_order())
}
