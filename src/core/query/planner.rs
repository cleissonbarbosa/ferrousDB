//! Modular Cost-Based Query Planner (`LogicalPlan` -> `CostModel` -> `PhysicalPlan`).
//!
//! Uses persisted [`TableStats`] (collected via `ANALYZE`) and on-disk
//! `IndexBTree` metadata (single-column and composite) to select the lowest-cost
//! physical access path for `SELECT` statements.

use std::{borrow::Cow, ops::Bound};

use ferrous_storage::{encode_index_prefix_high, encode_index_prefix_low, PageId, StorageValue};

use crate::core::{
    condition::{Comparison, Condition},
    error_handling::FerrousDBError,
    index::IndexType,
    join::{Source, Sources},
    paged::{to_storage_value, CatalogState, IndexMeta, TableMeta},
    query::{has_aggregates, JoinKind, Key, OrderBy, Select, SelectItem, Term},
    row::{DataType, Row, Slot},
    scalar::{AsWritten, Function, Scalar},
    stats::TableStats,
    table::{canonical_type, kept_as, Constraint, Table},
    vector::{decode_vector, VectorMetric},
};

/// Estimated I/O + CPU execution cost of a physical plan (lower is better).
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub struct PlanCost {
    pub estimated_rows: f64,
    pub total_cost: f64,
}

impl PlanCost {
    const PAGE_IO_COST: f64 = 1.0;
    const CPU_ROW_COST: f64 = 0.02;
    const INDEX_LOOKUP_ROW_COST: f64 = 0.15;

    pub fn table_scan(rows: u64) -> Self {
        let r = rows.max(1) as f64;
        let pages = (r / 40.0).max(1.0);
        Self {
            estimated_rows: r,
            total_cost: pages * Self::PAGE_IO_COST + r * Self::CPU_ROW_COST,
        }
    }

    pub fn index_only_count(est_rows: f64) -> Self {
        let pages = (est_rows / 120.0).max(1.0);
        Self {
            estimated_rows: 1.0,
            total_cost: pages * 0.25 + 0.05,
        }
    }

    pub fn index_scan(est_rows: f64, tree_height: f64) -> Self {
        Self {
            estimated_rows: est_rows,
            total_cost: tree_height * Self::PAGE_IO_COST
                + est_rows * (Self::INDEX_LOOKUP_ROW_COST + Self::CPU_ROW_COST),
        }
    }

    pub fn top_n_scan(rows: u64, limit: usize) -> Self {
        let r = rows.max(1) as f64;
        let k = (limit.max(1) as f64).log2().max(1.0);
        let pages = (r / 40.0).max(1.0);
        Self {
            estimated_rows: limit as f64,
            total_cost: pages * Self::PAGE_IO_COST + r * Self::CPU_ROW_COST * (0.5 + 0.05 * k),
        }
    }
}

/// High-level logical representation of a single-table or multi-table query
/// before cost-based physical access-path selection.
#[derive(Debug, Clone)]
pub enum LogicalPlan {
    SingleTable {
        table: String,
        qualifier: String,
        has_where: bool,
        is_count_star: Option<String>,
        order_col: Option<(usize, bool, Option<bool>)>,
        limit: Option<usize>,
        offset: usize,
    },
    General,
}

/// Range specification on an on-disk `IndexBTree` (encoded key bounds).
#[derive(Debug, Clone)]
pub struct IndexKeyRange {
    pub index_name: String,
    pub root_page: PageId,
    pub low: Option<Vec<u8>>,
    pub high: Option<Vec<u8>>,
    /// True when the index key range covers 100% of the `WHERE` predicate
    /// (zero residual filtering needed!).
    pub covers_all_predicates: bool,
    pub estimated_rows: f64,
    pub cost: PlanCost,
    /// How many of the first columns of the index are each equal to a value.
    pub equal: usize,
    /// What is asked of the column after those.
    pub then: Then,
}

/// What a range of an index asks of the column that comes after those that
/// are each equal to a value. `EXPLAIN QUERY PLAN` writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Then {
    /// Nothing: every entry with those values is read.
    Nothing,
    /// To be one of this many values.
    OneOf(usize),
    /// To be within bounds, each of them one that is itself within or not.
    Within(Bound<()>, Bound<()>),
}

impl Then {
    fn within((low, high): &ValueRange) -> Self {
        let shape = |bound: &Bound<DataType>| match bound {
            Bound::Included(_) => Bound::Included(()),
            Bound::Excluded(_) => Bound::Excluded(()),
            Bound::Unbounded => Bound::Unbounded,
        };
        Then::Within(shape(low), shape(high))
    }
}

/// Concrete physical execution plan selected by `CostBasedPlanner`.
#[derive(Debug, Clone)]
pub enum PhysicalPlan {
    /// $O(1)$ metadata count: `SELECT COUNT(*) FROM t`.
    O1TableCount {
        table: String,
        output_column: String,
        row_count: u64,
    },
    /// Leaf-level index-only range count: `SELECT COUNT(*) FROM t WHERE <indexed>`.
    /// Never reads `TableBTree` pages.
    IndexOnlyRangeCount {
        table: String,
        output_column: String,
        range: IndexKeyRange,
    },
    /// Point or prefix/range lookup via single-column or composite `IndexBTree`
    /// followed by `TableBTree::get` and optional residual evaluation.
    IndexPrefixScan {
        table: String,
        qualifier: String,
        ranges: Vec<IndexKeyRange>,
        residual_needed: bool,
    },
    /// Ordered scan over a BTree index stopping after `offset + limit` entries.
    IndexOrderLimit {
        table: String,
        qualifier: String,
        index_name: String,
        root_page: PageId,
        descending: bool,
        needed: usize,
    },
    /// Single-pass streaming `TableCursor` into a bounded binary heap for
    /// unindexed `ORDER BY col [ASC|DESC] LIMIT k [OFFSET o]`.
    TopNTableScan {
        table: String,
        qualifier: String,
        order_col: usize,
        ascending: bool,
        nulls_first: bool,
        needed: usize,
        filter_sql: Option<String>,
        cost: PlanCost,
    },
    /// Single-pass streaming `TableCursor` stopping after `offset + limit` rows.
    StreamingFilterLimit {
        table: String,
        qualifier: String,
        needed: usize,
        filter_sql: Option<String>,
    },
    /// Streaming single-table scan (with optional `WHERE`, `GROUP BY`, `HAVING`,
    /// `DISTINCT`, `ORDER BY`, `LIMIT`, `OFFSET`) directly over `TableScanStream`
    /// without full-table materialization or in-memory index rebuilds.
    StreamingTableScan {
        table: String,
        qualifier: String,
        grouped: bool,
        cost: PlanCost,
    },
    /// Streaming 2-table equi-join using a hash table on the inner (right) table
    /// and a page-by-page `TableScanStream` on the outer (left) table, feeding
    /// joined rows directly into streaming `WHERE`/`GROUP BY`/projection.
    PagedHashJoin {
        left_table: String,
        left_qualifier: String,
        right_table: String,
        right_qualifier: String,
        left_col: usize,
        right_col: usize,
        is_left_join: bool,
        cost: PlanCost,
    },
    /// Streaming 2-table equi-join probing an on-disk `IndexBTree` on the inner
    /// (right) table for each streamed row of the outer (left) table.
    PagedIndexNestedLoopJoin {
        left_table: String,
        left_qualifier: String,
        right_table: String,
        right_qualifier: String,
        left_col: usize,
        right_index_name: String,
        right_index_root: PageId,
        right_index_desc: bool,
        is_left_join: bool,
        cost: PlanCost,
    },
    /// Persisted Full-Text Search inverted index probe for `WHERE FTS_MATCH(col, '...')`.
    FullTextIndexScan {
        table: String,
        qualifier: String,
        index_name: String,
        fts_root: PageId,
        query: String,
        cost: PlanCost,
    },
    /// Persisted HNSW vector index KNN search for
    /// `ORDER BY VEC_COSINE_DISTANCE(col, VEC('...')) [ASC] LIMIT k` (or `VEC_L2_DISTANCE`).
    VectorKnnScan {
        table: String,
        qualifier: String,
        index_name: String,
        vector_root: PageId,
        query_vec: Vec<f32>,
        needed: usize,
        nulls_first: bool,
        col_not_null: bool,
        cost: PlanCost,
    },
    /// General fallback (3+ table joins, non-equi joins, views, cross-type joins).
    GeneralFallback,
}

impl PhysicalPlan {
    /// Human-readable plan summary for `EXPLAIN` diagnostics and tests.
    pub fn describe(&self) -> String {
        match self {
            Self::O1TableCount { table, .. } => format!("COUNT(*) METADATA ON {table}"),
            Self::IndexOnlyRangeCount { table, range, .. } => format!(
                "INDEX-ONLY COUNT ON {table} USING {} (est_rows={:.0})",
                range.index_name, range.estimated_rows
            ),
            Self::IndexPrefixScan { table, ranges, .. } => {
                let name = ranges
                    .first()
                    .map(|r| r.index_name.as_str())
                    .unwrap_or("index");
                format!("INDEX SCAN ON {table} USING {name}")
            }
            Self::IndexOrderLimit {
                table,
                index_name,
                descending,
                needed,
                ..
            } => format!(
                "INDEX ORDER SCAN ON {table} USING {index_name} ({} LIMIT {needed})",
                if *descending { "DESC" } else { "ASC" }
            ),
            Self::TopNTableScan {
                table,
                needed,
                cost,
                ..
            } => format!(
                "STREAMING TOP-N HEAP SCAN ON {table} (k={needed}, cost={:.1})",
                cost.total_cost
            ),
            Self::StreamingFilterLimit { table, needed, .. } => {
                format!("STREAMING TABLE SCAN ON {table} (LIMIT {needed})")
            }
            Self::StreamingTableScan {
                table,
                grouped,
                cost,
                ..
            } => {
                if *grouped {
                    format!(
                        "STREAMING GROUP BY ON {table} (cost={:.1})",
                        cost.total_cost
                    )
                } else {
                    format!(
                        "STREAMING TABLE SCAN ON {table} (cost={:.1})",
                        cost.total_cost
                    )
                }
            }
            Self::PagedHashJoin {
                left_table,
                right_table,
                is_left_join,
                cost,
                ..
            } => format!(
                "PAGED HASH {}JOIN {left_table} -> {right_table} (cost={:.1})",
                if *is_left_join { "LEFT " } else { "" },
                cost.total_cost
            ),
            Self::PagedIndexNestedLoopJoin {
                left_table,
                right_table,
                right_index_name,
                is_left_join,
                cost,
                ..
            } => format!(
                "PAGED INDEX {}JOIN {left_table} -> {right_table} USING {right_index_name} (cost={:.1})",
                if *is_left_join { "LEFT " } else { "" },
                cost.total_cost
            ),
            Self::FullTextIndexScan {
                table,
                index_name,
                cost,
                ..
            } => format!(
                "FULLTEXT INDEX SCAN ON {table} USING {index_name} (cost={:.1})",
                cost.total_cost
            ),
            Self::VectorKnnScan {
                table,
                index_name,
                needed,
                cost,
                ..
            } => format!(
                "HNSW VECTOR KNN SCAN ON {table} USING {index_name} (k={needed}, cost={:.1})",
                cost.total_cost
            ),
            Self::GeneralFallback => "GENERAL PLAN".to_string(),
        }
    }
}

/// Cost-based planner for `SELECT` statements over the paged catalog.
pub struct CostBasedPlanner;

impl CostBasedPlanner {
    /// Builds a [`LogicalPlan`] and lowers it to the lowest-cost [`PhysicalPlan`].
    pub(crate) fn plan_select(
        catalog: &CatalogState,
        select: &Select,
    ) -> Result<PhysicalPlan, FerrousDBError> {
        Self::plan_select_keeping(catalog, select, &mut None)
    }

    /// As [`CostBasedPlanner::plan_select`]. Where the plan is a
    /// [`PhysicalPlan::StreamingTableScan`], the `WHERE` of `select` is left
    /// in `read` as it was read on the table alone, for
    /// [`execute_physical_plan`](crate::core::executor::execute_physical_plan)
    /// not to read its text again.
    pub(crate) fn plan_select_keeping(
        catalog: &CatalogState,
        select: &Select,
        read: &mut Option<Condition>,
    ) -> Result<PhysicalPlan, FerrousDBError> {
        let Some(rel) = &select.from else {
            return Ok(PhysicalPlan::GeneralFallback);
        };
        let Some(tmeta) = catalog.tables.get(&rel.table) else {
            return Ok(PhysicalPlan::GeneralFallback);
        };

        // 0. Two-table equi-join planning (PagedIndexNestedLoopJoin / PagedHashJoin).
        if !select.joins.is_empty() {
            if let Some(join_plan) = plan_two_table_join(catalog, select, rel, tmeta) {
                return Ok(join_plan);
            }
            return Ok(PhysicalPlan::GeneralFallback);
        }

        let qualifier = rel.qualifier().to_string();
        let stats = catalog.stats.get(&tmeta.name);

        let is_count_star = detect_count_star(select);

        // 1. O(1) COUNT(*) without WHERE.
        if let Some(col_name) = &is_count_star {
            if select.condition.is_none() {
                return Ok(PhysicalPlan::O1TableCount {
                    table: tmeta.name.clone(),
                    output_column: col_name.clone(),
                    row_count: tmeta.row_count,
                });
            }
        }

        let empty_table: &Table = tmeta.shell();
        let single_sources = Sources::new(vec![Source {
            qualifier: qualifier.clone(),
            table: Cow::Borrowed(empty_table),
            indexes: Vec::new(),
            rows_known: true,
        }]);
        let parsed_filter = match &select.condition {
            Some(sql) => Some(Condition::parse(&single_sources, sql)?),
            None => None,
        };

        // 2. Analyze WHERE predicates against ALL single-column, composite, and FTS indexes.
        if let Some(filter) = &parsed_filter {
            if filter.never_fails() {
                if let Some(plan) = plan_indexed_where(
                    catalog,
                    tmeta,
                    empty_table,
                    &qualifier,
                    stats,
                    filter,
                    is_count_star.as_deref(),
                ) {
                    return Ok(plan);
                }
                if let Some(plan) =
                    plan_fts_where(catalog, tmeta, &single_sources, &qualifier, filter)
                {
                    return Ok(plan);
                }
            }
        }

        // 3. ORDER BY col [ASC|DESC] LIMIT k (without GROUP BY / HAVING / DISTINCT).
        if let Some(limit) = select.limit {
            if select.group_by.is_empty()
                && select.having.is_none()
                && !select.distinct
                && select.order_by.len() == 1
            {
                let needed = select.offset.saturating_add(limit);
                let OrderBy {
                    key,
                    ascending,
                    nulls_first,
                } = &select.order_by[0];
                // 3v. Vector HNSW KNN scan: ORDER BY VEC_COSINE_DISTANCE / VEC_L2_DISTANCE ASC LIMIT k.
                if *ascending && select.condition.is_none() && needed > 0 && needed <= 4096 {
                    if let Some(plan) = plan_vector_knn(
                        catalog,
                        tmeta,
                        select,
                        &single_sources,
                        &qualifier,
                        key,
                        needed,
                        *nulls_first,
                    ) {
                        return Ok(plan);
                    }
                }
                if let Key::Name(name) = key {
                    let col_name = name.rsplit('.').next().unwrap_or(name);
                    if let Some(col_idx) = tmeta.position(col_name) {
                        // 3a. Indexed ORDER BY LIMIT k when there is no WHERE and column has no NULLs.
                        if select.condition.is_none() && *nulls_first == *ascending {
                            let col_not_null = tmeta.schema[col_idx]
                                .constraints
                                .iter()
                                .any(|c| matches!(c, Constraint::NotNull | Constraint::PrimaryKey));
                            if let Some((idx, idx_desc)) =
                                find_leading_order_index(catalog, &tmeta.name, col_name)
                            {
                                if (col_not_null && idx.has_the_rows_with(tmeta, 1))
                                    || idx.entry_count == tmeta.row_count
                                {
                                    // Scan forward if index direction matches requested direction.
                                    let scan_desc = (*ascending) == idx_desc;
                                    return Ok(PhysicalPlan::IndexOrderLimit {
                                        table: tmeta.name.clone(),
                                        qualifier,
                                        index_name: idx.name.clone(),
                                        root_page: idx.root_page,
                                        descending: scan_desc,
                                        needed,
                                    });
                                }
                            }
                        }

                        // 3b. Unindexed ORDER BY col LIMIT k -> Streaming Top-N Heap!
                        let safe_filter = parsed_filter.as_ref().is_none_or(Condition::never_fails);
                        if safe_filter && needed > 0 && needed <= 4096 {
                            return Ok(PhysicalPlan::TopNTableScan {
                                table: tmeta.name.clone(),
                                qualifier,
                                order_col: col_idx,
                                ascending: *ascending,
                                nulls_first: *nulls_first,
                                needed,
                                filter_sql: select.condition.clone(),
                                cost: PlanCost::top_n_scan(tmeta.row_count, needed),
                            });
                        }
                    }
                }
            }

            // 4. Streaming filter + LIMIT (no ORDER BY / GROUP BY / HAVING / DISTINCT).
            //    An aggregate makes one row of all the rows, and the LIMIT is
            //    of that row: the rows it is made of are all read.
            if select.group_by.is_empty()
                && select.having.is_none()
                && !select.distinct
                && select.order_by.is_empty()
                && parsed_filter.as_ref().is_none_or(Condition::never_fails)
                && !has_aggregates(select, &single_sources)
            {
                let needed = select.offset.saturating_add(limit);
                return Ok(PhysicalPlan::StreamingFilterLimit {
                    table: tmeta.name.clone(),
                    qualifier,
                    needed,
                    filter_sql: select.condition.clone(),
                });
            }
        }

        // 5. General single-table streaming scan (handles GROUP BY, HAVING,
        //    DISTINCT, ORDER BY, projections & filters directly over `PageReader`
        //    without materializing the table or rebuilding indexes in memory!).
        let grouped = !select.group_by.is_empty() || select.having.is_some();
        *read = parsed_filter;
        Ok(PhysicalPlan::StreamingTableScan {
            table: tmeta.name.clone(),
            qualifier,
            grouped,
            cost: PlanCost::table_scan(tmeta.row_count),
        })
    }
}

/// Plans a 2-table `INNER JOIN` or `LEFT JOIN` with a pure equi-join `ON`
/// predicate (`a.col = b.col`, same canonical type) into either
/// [`PhysicalPlan::PagedIndexNestedLoopJoin`] or [`PhysicalPlan::PagedHashJoin`].
fn plan_two_table_join(
    catalog: &CatalogState,
    select: &Select,
    left_rel: &crate::core::query::Relation,
    left_meta: &TableMeta,
) -> Option<PhysicalPlan> {
    if select.joins.len() != 1 {
        return None;
    }
    let join = &select.joins[0];
    let is_left_join = match join.kind {
        JoinKind::Inner => false,
        JoinKind::Left => true,
        JoinKind::Cross => return None,
    };
    let on_sql = join.on.as_deref()?;
    let right_meta = catalog.tables.get(&join.relation.table)?;

    let left_empty: &Table = left_meta.shell();
    let right_empty: &Table = right_meta.shell();
    let left_qual = left_rel.qualifier().to_string();
    let right_qual = join.relation.qualifier().to_string();
    let sources = Sources::new(vec![
        Source {
            qualifier: left_qual.clone(),
            table: Cow::Borrowed(left_empty),
            indexes: Vec::new(),
            rows_known: true,
        },
        Source {
            qualifier: right_qual.clone(),
            table: Cow::Borrowed(right_empty),
            indexes: Vec::new(),
            rows_known: true,
        },
    ]);

    let on_cond = Condition::parse(&sources, on_sql).ok()?;
    if !on_cond.never_fails() {
        return None;
    }
    let Condition::Compare(Scalar::Column(c1), Comparison::Eq, Scalar::Column(c2)) = on_cond else {
        return None;
    };
    let (s1, p1) = sources.place(c1.slot?)?;
    let (s2, p2) = sources.place(c2.slot?)?;
    let (left_col, right_col) = match (s1, s2) {
        (0, 1) => (p1, p2),
        (1, 0) => (p2, p1),
        _ => return None,
    };

    // Require identical canonical column types so Rust `DataType` equality/hash
    // matches SQL equality exactly without cross-type coercion ambiguity.
    let left_kind = canonical_type(&left_meta.schema[left_col].data_type)?;
    let right_kind = canonical_type(&right_meta.schema[right_col].data_type)?;
    if left_kind != right_kind {
        return None;
    }

    let left_rows = left_meta.row_count;
    let right_rows = right_meta.row_count;
    let right_col_name = &right_meta.schema[right_col].name;

    // Choose between Index Nested Loop Join (when right has an on-disk index
    // and probing it is cheaper than hashing the entire right table) and
    // Paged Hash Join (when building a hash table on right is cheaper).
    let hash_cost = PlanCost::table_scan(left_rows).total_cost
        + PlanCost::table_scan(right_rows).total_cost * 1.15;

    if let Some((idx, idx_desc)) = find_leading_eq_index(catalog, &right_meta.name, right_col_name)
    {
        let tree_h = ((right_rows.max(2) as f64).log2() / 6.0).clamp(1.0, 5.0);
        let inlj_cost = PlanCost::table_scan(left_rows).total_cost
            + (left_rows as f64) * (tree_h * 0.35 + 0.15);
        // Prefer Index Nested Loop Join when outer table is smaller than inner
        // or the estimated index probe cost beats building the right hash table.
        if inlj_cost < hash_cost && left_rows * 4 <= right_rows.max(1) {
            return Some(PhysicalPlan::PagedIndexNestedLoopJoin {
                left_table: left_meta.name.clone(),
                left_qualifier: left_qual,
                right_table: right_meta.name.clone(),
                right_qualifier: right_qual,
                left_col,
                right_index_name: idx.name.clone(),
                right_index_root: idx.root_page,
                right_index_desc: idx_desc,
                is_left_join,
                cost: PlanCost {
                    estimated_rows: left_rows.max(1) as f64,
                    total_cost: inlj_cost,
                },
            });
        }
    }

    Some(PhysicalPlan::PagedHashJoin {
        left_table: left_meta.name.clone(),
        left_qualifier: left_qual,
        right_table: right_meta.name.clone(),
        right_qualifier: right_qual,
        left_col,
        right_col,
        is_left_join,
        cost: PlanCost {
            estimated_rows: left_rows.max(1) as f64,
            total_cost: hash_cost,
        },
    })
}

/// Finds a non-partial BTree or Hash index whose leading column is `col_name`.
fn find_leading_eq_index<'a>(
    catalog: &'a CatalogState,
    table: &str,
    col_name: &str,
) -> Option<(&'a IndexMeta, bool)> {
    let tmeta = catalog.tables.get(table)?;
    for idx in catalog.key_indexes.values().chain(catalog.indexes.values()) {
        // What is equal to a value is not NULL: the index must have every row
        // that has a value in its first column.
        if idx.table_name != table || !idx.has_the_rows_with(tmeta, 1) {
            continue;
        }
        if let Some(cols) = idx.plain_columns() {
            if let Some(&(first, desc)) = cols.first() {
                if first == col_name {
                    return Some((idx, desc));
                }
            }
        }
    }
    None
}

/// Checks if `select` is a pure `SELECT COUNT(*) FROM ...` (with optional alias).
pub(super) fn detect_count_star(select: &Select) -> Option<String> {
    if !select.joins.is_empty()
        || !select.group_by.is_empty()
        || select.having.is_some()
        || !select.order_by.is_empty()
        || select.limit.is_some()
        || select.offset != 0
        || select.distinct
        || select.items.len() != 1
    {
        return None;
    }
    if let SelectItem::Term {
        term: Term::Expr(expr),
        alias,
    } = &select.items[0]
    {
        if expr.eq_ignore_ascii_case("COUNT(*)") {
            return Some(alias.clone().unwrap_or_else(|| expr.clone()));
        }
    }
    None
}

/// Finds a non-partial BTree index (single-column OR composite) whose leading
/// key column is `col_name`. Returns `(index, leading_key_descending)`.
fn find_leading_order_index<'a>(
    catalog: &'a CatalogState,
    table: &str,
    col_name: &str,
) -> Option<(&'a IndexMeta, bool)> {
    for idx in catalog.indexes.values().chain(catalog.key_indexes.values()) {
        if idx.table_name != table || idx.index_type != IndexType::BTree {
            continue;
        }
        if let Some(cols) = idx.plain_columns() {
            if let Some(&(first, desc)) = cols.first() {
                if first == col_name {
                    return Some((idx, desc));
                }
            }
        }
    }
    None
}

// ===========================================================================
// Predicate Extraction & Composite-Index Prefix Matching
// ===========================================================================

#[derive(Debug, Clone)]
enum ColPred {
    Eq(DataType),
    In(Vec<DataType>),
    Range(Bound<DataType>, Bound<DataType>),
}

/// Flattens top-level `AND` conjuncts.
fn flatten_and<'a>(cond: &'a Condition, out: &mut Vec<&'a Condition>) {
    match cond {
        Condition::And(parts) => {
            for p in parts {
                flatten_and(p, out);
            }
        }
        other => out.push(other),
    }
}

/// Extracts simple column predicates from one `AND` conjunct.
/// Returns `(column_index, predicate)` if the conjunct is fully represented by
/// that single-column equality, `IN (...)`, or range bound.
fn extract_conjunct_pred(table: &Table, cond: &Condition) -> Option<(usize, ColPred)> {
    match cond {
        Condition::Compare(Scalar::Column(col), cmp, Scalar::Value(val)) => {
            let (idx, kind) = col_slot_kind(table, col)?;
            let typed = coerce_for_index(val, kind)?;
            match cmp {
                Comparison::Eq => Some((idx, ColPred::Eq(typed))),
                Comparison::Lt => Some((
                    idx,
                    ColPred::Range(Bound::Unbounded, Bound::Excluded(typed)),
                )),
                Comparison::LtEq => Some((
                    idx,
                    ColPred::Range(Bound::Unbounded, Bound::Included(typed)),
                )),
                Comparison::Gt => Some((
                    idx,
                    ColPred::Range(Bound::Excluded(typed), Bound::Unbounded),
                )),
                Comparison::GtEq => Some((
                    idx,
                    ColPred::Range(Bound::Included(typed), Bound::Unbounded),
                )),
                Comparison::NotEq => None,
            }
        }
        Condition::Compare(Scalar::Value(val), cmp, Scalar::Column(col)) => {
            let (idx, kind) = col_slot_kind(table, col)?;
            let typed = coerce_for_index(val, kind)?;
            match cmp {
                Comparison::Eq => Some((idx, ColPred::Eq(typed))),
                Comparison::Lt => Some((
                    idx,
                    ColPred::Range(Bound::Excluded(typed), Bound::Unbounded),
                )),
                Comparison::LtEq => Some((
                    idx,
                    ColPred::Range(Bound::Included(typed), Bound::Unbounded),
                )),
                Comparison::Gt => Some((
                    idx,
                    ColPred::Range(Bound::Unbounded, Bound::Excluded(typed)),
                )),
                Comparison::GtEq => Some((
                    idx,
                    ColPred::Range(Bound::Unbounded, Bound::Included(typed)),
                )),
                Comparison::NotEq => None,
            }
        }
        Condition::Between {
            operand: Scalar::Column(col),
            low: Scalar::Value(lo),
            high: Scalar::Value(hi),
            negated: false,
        } => {
            let (idx, kind) = col_slot_kind(table, col)?;
            let lo_t = coerce_for_index(lo, kind)?;
            let hi_t = coerce_for_index(hi, kind)?;
            Some((
                idx,
                ColPred::Range(Bound::Included(lo_t), Bound::Included(hi_t)),
            ))
        }
        Condition::In {
            operand: Scalar::Column(col),
            list,
            negated: false,
        } => {
            let (idx, kind) = col_slot_kind(table, col)?;
            if list.is_empty() {
                return None;
            }
            let mut vals = Vec::with_capacity(list.len());
            for item in list.iter() {
                let Scalar::Value(v) = item else {
                    return None;
                };
                vals.push(coerce_for_index(v, kind)?);
            }
            vals.sort();
            vals.dedup();
            Some((idx, ColPred::In(vals)))
        }
        _ => None,
    }
}

fn col_slot_kind(
    table: &Table,
    col: &crate::core::scalar::Column,
) -> Option<(usize, &'static str)> {
    let Slot::Column(at) = col.slot? else {
        return None;
    };
    let kind = canonical_type(&table.schema.get(at)?.data_type)?;
    Some((at, kind))
}

/// Only coerce values that preserve exact equality/ordering with the column's
/// stored index representation (avoiding integer/real cross-type index mismatch).
fn coerce_for_index(val: &DataType, kind: &str) -> Option<DataType> {
    match (kind, val) {
        ("INTEGER", DataType::Integer(_))
        | ("REAL", DataType::Real(_))
        | ("TEXT", DataType::Text(_))
        | ("BOOLEAN", DataType::Boolean(_))
        | ("BLOB", DataType::Blob(_)) => Some(val.clone()),
        ("REAL", DataType::Integer(n)) => kept_as("REAL", DataType::Integer(*n)),
        _ => None,
    }
}

fn intersect_bounds(
    a: (Bound<DataType>, Bound<DataType>),
    b: (Bound<DataType>, Bound<DataType>),
) -> (Bound<DataType>, Bound<DataType>) {
    let lo = tighten_bound(a.0, b.0, true);
    let hi = tighten_bound(a.1, b.1, false);
    (lo, hi)
}

fn bound_val(bd: &Bound<DataType>) -> Option<&DataType> {
    match bd {
        Bound::Included(v) | Bound::Excluded(v) => Some(v),
        Bound::Unbounded => None,
    }
}

fn tighten_bound(a: Bound<DataType>, b: Bound<DataType>, is_low: bool) -> Bound<DataType> {
    match (bound_val(&a), bound_val(&b)) {
        (None, _) => b,
        (_, None) => a,
        (Some(va), Some(vb)) if va == vb => {
            if matches!(a, Bound::Excluded(_)) {
                a
            } else {
                b
            }
        }
        (Some(va), Some(vb)) if (va > vb) == is_low => a,
        _ => b,
    }
}

fn decrement_bytes(bytes: &mut [u8]) -> bool {
    for b in bytes.iter_mut().rev() {
        if *b > 0 {
            *b -= 1;
            return true;
        }
        *b = 0xFF;
    }
    false
}

/// Evaluates every non-partial index (single-column & composite) against `filter`
/// using the cost model and returns either `IndexOnlyRangeCount` or `IndexPrefixScan`
/// if cheaper than a full table scan.
fn plan_indexed_where(
    catalog: &CatalogState,
    tmeta: &TableMeta,
    empty_table: &Table,
    qualifier: &str,
    stats: Option<&TableStats>,
    filter: &Condition,
    count_star_col: Option<&str>,
) -> Option<PhysicalPlan> {
    let mut conjuncts = Vec::new();
    flatten_and(filter, &mut conjuncts);
    if conjuncts.is_empty() {
        return None;
    }

    let table_rows = tmeta.row_count;
    let scan_cost = PlanCost::table_scan(table_rows);
    let tree_height = ((table_rows.max(2) as f64).log2() / 6.0).clamp(1.0, 5.0);

    // Track per-column predicates + which conjunct indices contributed to them.
    let mut eq_map: std::collections::HashMap<usize, (DataType, Vec<usize>)> =
        std::collections::HashMap::new();
    let mut in_map: std::collections::HashMap<usize, (Vec<DataType>, Vec<usize>)> =
        std::collections::HashMap::new();
    let mut range_map: std::collections::HashMap<usize, (ValueRange, Vec<usize>)> =
        std::collections::HashMap::new();

    for (ci, c) in conjuncts.iter().enumerate() {
        // Looking for so many values costs more than reading the table.
        if tree_height * c.sought() as f64 >= scan_cost.total_cost.max(tree_height * 2.0) {
            continue;
        }
        if let Some((col_idx, pred)) = extract_conjunct_pred(empty_table, c) {
            match pred {
                ColPred::Eq(v) => match eq_map.entry(col_idx) {
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert((v, vec![ci]));
                    }
                    std::collections::hash_map::Entry::Occupied(mut e) => {
                        if e.get().0 == v {
                            e.get_mut().1.push(ci);
                        } else {
                            // Contradictory equality `col = 1 AND col = 2`: never matches.
                            return None;
                        }
                    }
                },
                ColPred::In(vals) => {
                    in_map.entry(col_idx).or_insert((vals, vec![ci]));
                }
                ColPred::Range(lo, hi) => {
                    range_map
                        .entry(col_idx)
                        .and_modify(|(cur, idxs)| {
                            *cur = intersect_bounds(cur.clone(), (lo.clone(), hi.clone()));
                            idxs.push(ci);
                        })
                        .or_insert(((lo, hi), vec![ci]));
                }
            }
        }
    }

    let mut best_count: Option<IndexKeyRange> = None;
    let mut best_scan: Option<(Vec<IndexKeyRange>, bool, PlanCost)> = None;

    for idx in catalog.indexes.values().chain(catalog.key_indexes.values()) {
        if idx.table_name != tmeta.name {
            continue;
        }
        let Some(key_cols) = idx.plain_columns() else {
            continue;
        };

        // Match the longest leading equality prefix of `idx`, plus an optional
        // trailing range (or single-column `IN`) on the next key column!
        let mut prefix_svs: Vec<(StorageValue, bool)> = Vec::new();
        let mut consumed: std::collections::HashSet<usize> = std::collections::HashSet::new();
        let mut selectivity = 1.0f64;
        let mut matched_any = false;
        let mut trailing_range: Option<TrailingRange<'_>> = None;
        let mut trailing_in: Option<(usize, &[DataType], bool)> = None;

        for (pos, &(cname, desc)) in key_cols.iter().enumerate() {
            let Some(col_idx) = tmeta.position(cname) else {
                break;
            };
            if let Some((eq_val, cidxs)) = eq_map.get(&col_idx) {
                prefix_svs.push((to_storage_value(Some(eq_val)), desc));
                consumed.extend(cidxs.iter().copied());
                matched_any = true;
                let col_sel = if idx.is_internal_key && key_cols.len() == pos + 1 {
                    1.0 / (table_rows.max(1) as f64)
                } else if let Some(st) = stats {
                    st.estimate_eq_selectivity(cname)
                } else {
                    0.05
                };
                selectivity *= col_sel;
            } else if idx.index_type == IndexType::BTree {
                if let Some((bounds, cidxs)) = range_map.get(&col_idx) {
                    trailing_range = Some((col_idx, bounds, desc));
                    consumed.extend(cidxs.iter().copied());
                    matched_any = true;
                    let lo_ref = match &bounds.0 {
                        Bound::Included(v) | Bound::Excluded(v) => Some(v),
                        Bound::Unbounded => None,
                    };
                    let hi_ref = match &bounds.1 {
                        Bound::Included(v) | Bound::Excluded(v) => Some(v),
                        Bound::Unbounded => None,
                    };
                    let col_sel = if let Some(st) = stats {
                        st.estimate_range_selectivity(cname, lo_ref, hi_ref)
                    } else {
                        0.25
                    };
                    selectivity *= col_sel;
                } else if pos == 0 {
                    if let Some((vals, cidxs)) = in_map.get(&col_idx) {
                        trailing_in = Some((col_idx, vals.as_slice(), desc));
                        consumed.extend(cidxs.iter().copied());
                        matched_any = true;
                        let eq_sel = match idx.is_internal_key && key_cols.len() == 1 {
                            true => 1.0 / (table_rows.max(1) as f64),
                            false => stats
                                .map(|st| st.estimate_eq_selectivity(cname))
                                .unwrap_or(0.05),
                        };
                        selectivity *= (eq_sel * vals.len() as f64).min(1.0);
                    }
                }
                break;
            } else {
                // Hash index only supports equality / IN on its columns.
                if pos == 0 {
                    if let Some((vals, cidxs)) = in_map.get(&col_idx) {
                        trailing_in = Some((col_idx, vals.as_slice(), desc));
                        consumed.extend(cidxs.iter().copied());
                        matched_any = true;
                        selectivity *= (0.05 * vals.len() as f64).min(1.0);
                    }
                }
                break;
            }
        }

        if !matched_any {
            continue;
        }
        // The rows that are looked for have a value in each column that was
        // matched: the index must have them all.
        let ranged = trailing_range.is_some() || trailing_in.is_some();
        if !idx.has_the_rows_with(tmeta, prefix_svs.len() + usize::from(ranged)) {
            continue;
        }
        let covers_all = consumed.len() == conjuncts.len();
        let est_rows = (table_rows as f64 * selectivity).max(1.0);

        // Build concrete encoded key range(s).
        if let Some((_, vals, desc)) = trailing_in {
            let mut ranges = Vec::with_capacity(vals.len());
            for v in vals {
                let sv = to_storage_value(Some(v));
                let low = encode_index_prefix_low(&[(&sv, desc)]);
                let high = encode_index_prefix_high(&[(&sv, desc)]);
                ranges.push(IndexKeyRange {
                    index_name: idx.name.clone(),
                    root_page: idx.root_page,
                    low: Some(low),
                    high: Some(high),
                    covers_all_predicates: covers_all,
                    estimated_rows: est_rows / (vals.len().max(1) as f64),
                    cost: PlanCost::index_scan(est_rows, tree_height),
                    equal: 0,
                    then: Then::OneOf(vals.len()),
                });
            }
            let total_cost = PlanCost::index_scan(est_rows, tree_height * vals.len() as f64);
            if total_cost.total_cost < scan_cost.total_cost
                && best_scan
                    .as_ref()
                    .is_none_or(|b| total_cost.total_cost < b.2.total_cost)
            {
                best_scan = Some((ranges, !covers_all, total_cost));
            }
            continue;
        }

        let equal = prefix_svs.len();
        let then = trailing_range.map_or(Then::Nothing, |(_, bounds, _)| Then::within(bounds));
        let (low_key, high_key) = build_prefix_range_keys(&prefix_svs, trailing_range)?;

        // Option A: Index-Only Range Count for `SELECT COUNT(*) FROM t WHERE ...`!
        if count_star_col.is_some() && covers_all {
            let c_cost = PlanCost::index_only_count(est_rows);
            let candidate = IndexKeyRange {
                index_name: idx.name.clone(),
                root_page: idx.root_page,
                low: low_key.clone(),
                high: high_key.clone(),
                covers_all_predicates: true,
                estimated_rows: est_rows,
                cost: c_cost,
                equal,
                then,
            };
            if best_count
                .as_ref()
                .is_none_or(|b| candidate.cost.total_cost < b.cost.total_cost)
            {
                best_count = Some(candidate);
            }
        }

        // Option B: Index Prefix/Range Scan + Table Lookup.
        let i_cost = PlanCost::index_scan(est_rows, tree_height);
        // For equality lookups or selective ranges (< 50% of table or cost < table scan).
        let is_point_or_eq = trailing_range.is_none();
        let worth_it = is_point_or_eq
            || i_cost.total_cost < scan_cost.total_cost
            || est_rows < (table_rows as f64 * 0.45).max(32.0);
        if worth_it
            && best_scan
                .as_ref()
                .is_none_or(|b| i_cost.total_cost < b.2.total_cost)
        {
            let range = IndexKeyRange {
                index_name: idx.name.clone(),
                root_page: idx.root_page,
                low: low_key,
                high: high_key,
                covers_all_predicates: covers_all,
                estimated_rows: est_rows,
                cost: i_cost,
                equal,
                then,
            };
            best_scan = Some((vec![range], !covers_all, i_cost));
        }
    }

    if let (Some(col_name), Some(range)) = (count_star_col, best_count) {
        return Some(PhysicalPlan::IndexOnlyRangeCount {
            table: tmeta.name.clone(),
            output_column: col_name.to_string(),
            range,
        });
    }

    best_scan.map(
        |(ranges, residual_needed, _)| PhysicalPlan::IndexPrefixScan {
            table: tmeta.name.clone(),
            qualifier: qualifier.to_string(),
            ranges,
            residual_needed,
        },
    )
}

type ValueRange = (Bound<DataType>, Bound<DataType>);
type TrailingRange<'a> = (usize, &'a ValueRange, bool);
type EncodedKeyBounds = (Option<Vec<u8>>, Option<Vec<u8>>);

/// Builds encoded `(low, high)` byte bounds for an equality prefix plus an
/// optional trailing range bound (handling both `ASC` and `DESC` key columns).
fn build_prefix_range_keys(
    prefix: &[(StorageValue, bool)],
    trailing_range: Option<TrailingRange<'_>>,
) -> Option<EncodedKeyBounds> {
    match trailing_range {
        None => {
            let refs: Vec<(&StorageValue, bool)> = prefix.iter().map(|(v, d)| (v, *d)).collect();
            Some((
                Some(encode_index_prefix_low(&refs)),
                Some(encode_index_prefix_high(&refs)),
            ))
        }
        Some((_, (lo, hi), desc)) => {
            // In a DESC column, SQL low bound becomes the upper encoded key and
            // SQL high bound becomes the lower encoded key.
            let (enc_lo_bd, enc_hi_bd) = if desc { (hi, lo) } else { (lo, hi) };

            let low_key = match enc_lo_bd {
                Bound::Unbounded => {
                    if prefix.is_empty() {
                        // Exclude leading NULLs (`0x00` tag in ASC, `0xFF` in DESC).
                        if !desc {
                            Some(vec![0x01])
                        } else {
                            None
                        }
                    } else {
                        let refs: Vec<(&StorageValue, bool)> =
                            prefix.iter().map(|(v, d)| (v, *d)).collect();
                        Some(encode_index_prefix_low(&refs))
                    }
                }
                Bound::Included(v) => {
                    let mut all = prefix.to_vec();
                    all.push((to_storage_value(Some(v)), desc));
                    let refs: Vec<(&StorageValue, bool)> =
                        all.iter().map(|(sv, d)| (sv, *d)).collect();
                    Some(encode_index_prefix_low(&refs))
                }
                Bound::Excluded(v) => {
                    let mut all = prefix.to_vec();
                    all.push((to_storage_value(Some(v)), desc));
                    let refs: Vec<(&StorageValue, bool)> =
                        all.iter().map(|(sv, d)| (sv, *d)).collect();
                    let mut k = encode_index_prefix_high(&refs);
                    k.push(0x00);
                    Some(k)
                }
            };

            let high_key = match enc_hi_bd {
                Bound::Unbounded => {
                    if prefix.is_empty() {
                        if desc {
                            // Exclude NULLs encoded at 0xFF in DESC.
                            Some(vec![0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF])
                        } else {
                            None
                        }
                    } else {
                        let refs: Vec<(&StorageValue, bool)> =
                            prefix.iter().map(|(v, d)| (v, *d)).collect();
                        Some(encode_index_prefix_high(&refs))
                    }
                }
                Bound::Included(v) => {
                    let mut all = prefix.to_vec();
                    all.push((to_storage_value(Some(v)), desc));
                    let refs: Vec<(&StorageValue, bool)> =
                        all.iter().map(|(sv, d)| (sv, *d)).collect();
                    Some(encode_index_prefix_high(&refs))
                }
                Bound::Excluded(v) => {
                    let mut all = prefix.to_vec();
                    all.push((to_storage_value(Some(v)), desc));
                    let refs: Vec<(&StorageValue, bool)> =
                        all.iter().map(|(sv, d)| (sv, *d)).collect();
                    let mut k = encode_index_prefix_low(&refs);
                    if !decrement_bytes(&mut k) {
                        return None;
                    }
                    Some(k)
                }
            };

            Some((low_key, high_key))
        }
    }
}

/// Checks whether `WHERE` contains a top-level `AND` conjunct of the form
/// `FTS_MATCH(col, 'literal')` (or `FTS_MATCH(col, 'literal') = TRUE`) where
/// `col` has a persisted `CREATE FULLTEXT INDEX`.
fn plan_fts_where(
    catalog: &CatalogState,
    tmeta: &TableMeta,
    sources: &Sources,
    qualifier: &str,
    filter: &Condition,
) -> Option<PhysicalPlan> {
    if catalog.fts_indexes.is_empty() {
        return None;
    }
    let mut conjuncts = Vec::new();
    flatten_and(filter, &mut conjuncts);

    for cond in conjuncts {
        let call = match cond {
            Condition::Test(s) => Some(s),
            Condition::Compare(s, Comparison::Eq, Scalar::Value(DataType::Boolean(true)))
            | Condition::Compare(Scalar::Value(DataType::Boolean(true)), Comparison::Eq, s) => {
                Some(s)
            }
            _ => None,
        };
        let Some(Scalar::Call(Function::FtsMatch, args)) = call else {
            continue;
        };
        if args.len() != 2 {
            continue;
        }
        let Scalar::Column(col) = &args[0] else {
            continue;
        };
        let Some((_, col_idx)) = col.slot.and_then(|s| sources.place(s)) else {
            continue;
        };
        let col_name = &tmeta.schema[col_idx].name;
        let query = match &args[1] {
            Scalar::Value(DataType::Text(q)) => q.clone(),
            other if scalar_is_constant(other) => {
                let empty_row = Row {
                    id: 0,
                    values: Vec::new(),
                };
                match other.eval(&empty_row).ok().flatten().map(Cow::into_owned) {
                    Some(DataType::Text(q)) => q,
                    _ => continue,
                }
            }
            _ => continue,
        };
        if let Some(fts) = catalog
            .fts_indexes
            .values()
            .find(|f| f.folded && f.table == tmeta.name && f.column == *col_name)
        {
            let est_rows = ((tmeta.row_count as f64) * 0.1).max(1.0);
            return Some(PhysicalPlan::FullTextIndexScan {
                table: tmeta.name.clone(),
                qualifier: qualifier.to_string(),
                index_name: fts.name.clone(),
                fts_root: fts.root_page,
                query,
                cost: PlanCost::index_scan(est_rows, 2.0),
            });
        }
    }
    None
}

/// Checks whether `ORDER BY expr [ASC] LIMIT k` computes `VEC_COSINE_DISTANCE`
/// or `VEC_L2_DISTANCE` between an HNSW-indexed column and a constant vector.
#[allow(clippy::too_many_arguments)]
fn plan_vector_knn(
    catalog: &CatalogState,
    tmeta: &TableMeta,
    select: &Select,
    sources: &Sources,
    qualifier: &str,
    order_key: &Key,
    needed: usize,
    nulls_first: bool,
) -> Option<PhysicalPlan> {
    if catalog.vector_indexes.is_empty() {
        return None;
    }
    let expr_sql: &str = match order_key {
        Key::Term(Term::Expr(sql)) => sql.as_str(),
        Key::Name(alias) => select.items.iter().find_map(|item| match item {
            SelectItem::Term {
                term: Term::Expr(sql),
                alias: Some(a),
            } if a == alias => Some(sql.as_str()),
            _ => None,
        })?,
        Key::Position(pos) => {
            if *pos == 0 {
                return None;
            }
            match select.items.get(pos - 1)? {
                SelectItem::Term {
                    term: Term::Expr(sql),
                    ..
                } => sql.as_str(),
                _ => return None,
            }
        }
        _ => return None,
    };

    let mut scalar = Scalar::read_with(expr_sql, &AsWritten { groups: false }).ok()?;
    scalar.bind(sources).ok()?;

    let Scalar::Call(func, args) = &scalar else {
        return None;
    };
    let metric = match func {
        Function::VecCosineDistance => VectorMetric::Cosine,
        Function::VecL2Distance => VectorMetric::L2,
        _ => return None,
    };
    if args.len() != 2 {
        return None;
    }

    let (col_idx, const_expr) = match (&args[0], &args[1]) {
        (Scalar::Column(c), other) if scalar_is_constant(other) => {
            let (_, idx) = c.slot.and_then(|s| sources.place(s))?;
            (idx, other)
        }
        (other, Scalar::Column(c)) if scalar_is_constant(other) => {
            let (_, idx) = c.slot.and_then(|s| sources.place(s))?;
            (idx, other)
        }
        _ => return None,
    };

    let col_name = &tmeta.schema[col_idx].name;
    let vidx = catalog
        .vector_indexes
        .values()
        .find(|v| v.table == tmeta.name && v.column == *col_name && v.metric == metric)?;

    let empty_row = Row {
        id: 0,
        values: Vec::new(),
    };
    let Some(DataType::Blob(bytes)) = const_expr
        .eval(&empty_row)
        .ok()
        .flatten()
        .map(Cow::into_owned)
    else {
        return None;
    };
    let query_vec = decode_vector(&bytes).ok()?;
    let col_not_null = tmeta.schema[col_idx]
        .constraints
        .iter()
        .any(|c| matches!(c, Constraint::NotNull | Constraint::PrimaryKey));

    let log_n = (tmeta.row_count.max(2) as f64).log2().max(1.0);
    Some(PhysicalPlan::VectorKnnScan {
        table: tmeta.name.clone(),
        qualifier: qualifier.to_string(),
        index_name: vidx.name.clone(),
        vector_root: vidx.root_page,
        query_vec,
        needed,
        nulls_first,
        col_not_null,
        cost: PlanCost::index_scan(needed as f64, log_n),
    })
}

/// Returns `true` when `scalar` references no columns or aggregates and can be
/// evaluated independently of any row.
fn scalar_is_constant(scalar: &Scalar) -> bool {
    match scalar {
        Scalar::Value(_) | Scalar::Null => true,
        Scalar::Column(_) | Scalar::Aggregate(_) | Scalar::Condition(_) => false,
        Scalar::Negative(inner)
        | Scalar::Unary(_, inner)
        | Scalar::Cast(inner, _)
        | Scalar::Collate(inner, _) => scalar_is_constant(inner),
        Scalar::Chain(head, tail) => {
            scalar_is_constant(head) && tail.iter().all(|(_, rhs)| scalar_is_constant(rhs))
        }
        Scalar::Call(func, args) => {
            !matches!(
                func,
                Function::Random
                    | Function::CurrentTimestamp
                    | Function::CurrentDate
                    | Function::CurrentTime
                    | Function::Now
            ) && args.iter().all(scalar_is_constant)
        }
        Scalar::Case(_) => false,
    }
}
