//! Direct paged DML (`INSERT`, `UPDATE`, `DELETE`, FK cascades, `edit_rows`,
//! and $O(\log N)$ constraint checking) operating on `TableBTree` and
//! `IndexBTree` inside a [`PagedWriteTx`].

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use ferrous_storage::{PageReader, RowId};

use crate::core::{
    advanced_sql::condition::{self as subqueries, Chosen},
    condition::Condition,
    constraints::references_to,
    database::choose_rows_paged,
    db::{fitted, fitted_row},
    defaults::Defaults,
    edits::{EditError, EditedRow, RowEdits},
    error_handling::FerrousDBError,
    filter,
    generated::Generated,
    index::{IndexType, Place},
    paged::{
        encode_place_key, encode_table_row, index_find_eq, index_find_eq_up_to, index_find_range,
        index_place_exists, key_place_for_row, table_get_row, table_scan_all, table_scan_lent,
        CatalogState, IndexMeta, PagedWriteTx, TableMeta,
    },
    row::{DataType, Row},
    stop,
    table::{Action, ColumnSchema, Constraint, Table, TableRule},
    trigger::Event,
};

const MAX_ROUNDS: usize = 100;

/// What a statement changed, for post-change constraint checks and triggers.
#[derive(Default)]
pub(crate) struct PagedDone {
    pub(crate) written: Vec<PagedWritten>,
    pub(crate) lost: BTreeMap<(String, String), HashSet<DataType>>,
    pub(crate) events: Vec<Event>,
    pub(crate) misplaced: Option<FerrousDBError>,
    pub(crate) record_all_events: bool,
    /// Asks [`paged_add_rows`] and [`paged_write_rows`] to leave the rows as
    /// they write them in `fresh`. Only for a statement that does nothing else
    /// to them before they are checked.
    pub(crate) keep_fresh: bool,
    /// The rows of the only entry of `written`, as they are in their table,
    /// so that checking them does not read them again.
    pub(crate) fresh: Option<Vec<Row>>,
}

impl PagedDone {
    pub(crate) fn with_cdc(record_all_events: bool) -> Self {
        Self {
            record_all_events,
            ..Self::default()
        }
    }
    fn placed<T>(&mut self, index: &str, result: Result<T, FerrousDBError>) -> Option<T> {
        match result {
            Ok(v) => Some(v),
            Err(err) => {
                self.misplaced.get_or_insert_with(|| match err {
                    FerrousDBError::Evaluation(msg) => {
                        FerrousDBError::Evaluation(format!("{msg} (in index '{index}')"))
                    }
                    other => other,
                });
                None
            }
        }
    }

    pub(crate) fn lose(&mut self, moved: Vec<MovedKeys>) -> Vec<MovedKeys> {
        for m in &moved {
            self.lost
                .entry((m.table.clone(), m.column.clone()))
                .or_default()
                .extend(m.keys.keys().cloned());
        }
        moved
    }
}

#[derive(Clone)]
pub(crate) struct PagedWritten {
    pub(crate) table: String,
    pub(crate) row_ids: Vec<RowId>,
    pub(crate) columns: Vec<usize>,
}

pub(crate) struct MovedKeys {
    pub(crate) table: String,
    pub(crate) column: String,
    pub(crate) deleted: bool,
    pub(crate) keys: HashMap<DataType, Option<DataType>>,
}

pub(crate) type RowValues = Vec<(usize, Option<DataType>)>;

/// The rows of a table that are about to be changed or deleted.
pub(crate) enum RowsToChange<'a> {
    Ids(&'a [RowId]),
    /// As they are in the table, where the statement read them already to find
    /// them. None is there twice.
    Read(Vec<Row>),
}

impl RowsToChange<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Ids(ids) => ids.len(),
            Self::Read(rows) => rows.len(),
        }
    }
}

/// Each row, or where it is to be read.
impl<'a> IntoIterator for RowsToChange<'a> {
    type Item = Result<Row, RowId>;
    type IntoIter = std::iter::Chain<
        std::iter::Map<std::vec::IntoIter<Row>, fn(Row) -> Self::Item>,
        std::iter::Map<std::iter::Copied<std::slice::Iter<'a, RowId>>, fn(RowId) -> Self::Item>,
    >;

    fn into_iter(self) -> Self::IntoIter {
        let (rows, ids): (Vec<Row>, &[RowId]) = match self {
            Self::Ids(ids) => (Vec::new(), ids),
            Self::Read(rows) => (rows, &[]),
        };
        let read = rows.into_iter().map(Ok as fn(Row) -> Self::Item);
        read.chain(ids.iter().copied().map(Err as fn(RowId) -> Self::Item))
    }
}

pub(crate) enum PagedNewValues {
    Same(RowValues),
    Each(Vec<RowValues>),
}

impl PagedNewValues {
    fn of(&self, n: usize) -> &[(usize, Option<DataType>)] {
        match self {
            Self::Same(v) => v,
            Self::Each(rows) => &rows[n],
        }
    }

    /// The columns that get a value, in order, and whether it is ever one other
    /// than NULL.
    fn columns(&self) -> Vec<(usize, bool)> {
        let rows = match self {
            Self::Same(v) => std::slice::from_ref(v),
            Self::Each(rows) => rows.as_slice(),
        };
        let mut columns: Vec<(usize, bool)> = Vec::new();
        for (col, val) in rows.iter().flatten() {
            match columns.iter_mut().find(|(found, _)| found == col) {
                Some((_, some)) => *some |= val.is_some(),
                None => columns.push((*col, val.is_some())),
            }
        }
        columns.sort_unstable();
        columns
    }
}

fn not_found(table: &str) -> FerrousDBError {
    FerrousDBError::TableNotFound(table.to_string())
}

fn violation(kind: &str, detail: impl std::fmt::Display) -> FerrousDBError {
    FerrousDBError::ConstraintViolation(format!("{kind} constraint failed: {detail}"))
}

// ===========================================================================
// Indexed & Full-Scan Row Matching
// ===========================================================================

/// Finds the best single-column index candidate `RowId`s for `filter` using
/// on-disk `IndexBTree`s. Returns `None` if a full `TableBTree` scan is required.
pub(crate) fn indexed_candidate_row_ids<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    table: &TableMeta,
    filter: &Condition,
) -> Result<Option<Vec<RowId>>, FerrousDBError> {
    if !filter.never_fails() {
        return Ok(None);
    }
    let candidates = catalog.single_column_indexes_of(&table.name);
    if candidates.is_empty() {
        return Ok(None);
    }
    let empty_table = table.shell();

    let find_index = |col: usize, ordered: bool| -> Option<&IndexMeta> {
        let col_name = table.schema.get(col)?.name.as_str();
        candidates.iter().copied().find(|idx| {
            idx.plain_column() == Some(col_name) && (!ordered || idx.index_type == IndexType::BTree)
        })
    };

    let mut best: Option<Vec<RowId>> = None;

    for (col, values) in filter::equalities(empty_table, table.row_count as usize, filter) {
        let Some(idx) = find_index(col, false) else {
            continue;
        };
        let mut ids = Vec::new();
        for v in &values {
            // A program can put a unique index over values that repeat in the
            // `indexes` of a `FerrousDB`, and then the file has it, so only a
            // key of the table is taken at its word.
            let most = if idx.is_internal_key { 1 } else { usize::MAX };
            let found = index_find_eq_up_to(reader, idx.root_page, v, most)?;
            match ids.is_empty() {
                true => ids = found,
                false => ids.extend(found),
            }
        }
        if values.len() > 1 {
            ids.sort_unstable();
            ids.dedup();
        }
        if best.as_ref().is_none_or(|b| ids.len() < b.len()) {
            best = Some(ids);
        }
    }

    let most = ((table.row_count / 2) as usize).max(32);
    for (col, bounds) in filter::ranges(empty_table, filter) {
        let Some(idx) = find_index(col, true) else {
            continue;
        };
        let cap = best.as_ref().map_or(most, |b| b.len().min(most));
        let mut ids = index_find_range(reader, idx.root_page, &bounds, false, cap + 1)?;
        if ids.len() > cap {
            continue;
        }
        ids.sort_unstable();
        best = Some(ids);
    }

    Ok(best)
}

/// The only row that `filter` can be true for, when it asks for one by its key
/// and the row has for id that same number. So it is where the keys are given
/// in order from 1, and then the index is not asked where the row is. `None`
/// says nothing.
fn row_with_its_key<R: PageReader>(
    reader: &R,
    table: &TableMeta,
    filter: &Condition,
) -> Result<Option<Row>, FerrousDBError> {
    if table.has_other_ids() || !filter.never_fails() {
        return Ok(None);
    }
    let is_key = |col: usize| {
        let mut constraints = table.schema[col].constraints.iter();
        constraints.any(|one| matches!(one, Constraint::PrimaryKey | Constraint::Unique))
    };
    for (col, values) in filter::equalities(table.shell(), table.row_count as usize, filter) {
        let [DataType::Integer(key)] = values[..] else {
            continue;
        };
        if !is_key(col) || !(1..table.next_id).contains(&key) {
            continue;
        }
        // One that is not there may have been deleted.
        let Some(row) = table_get_row(reader, table, key)? else {
            continue;
        };
        if row.get(col) == Some(&DataType::Integer(key)) {
            return Ok(Some(row));
        }
        table.found_other_ids();
    }
    Ok(None)
}

/// Finds all rows of `table_name` satisfying `condition` (or all rows if `None`),
/// using `IndexBTree` lookup whenever possible.
pub(crate) fn paged_matching_rows<R: PageReader + Sync>(
    reader: &R,
    catalog: &CatalogState,
    table_name: &str,
    condition: Option<&str>,
) -> Result<Vec<Row>, FerrousDBError> {
    let table = catalog
        .tables
        .get(table_name)
        .ok_or_else(|| not_found(table_name))?;
    let Some(cond_text) = condition else {
        return table_scan_all(reader, table);
    };
    let filter = match Condition::parse(table.shell().as_ref(), cond_text) {
        Err(_) if subqueries::has_subquery(cond_text) => {
            match choose_rows_paged(reader, catalog, table, cond_text)? {
                Chosen::Where(filter) => filter,
                Chosen::Rows(ids) => {
                    let rows = ids.into_iter().map(|id| table_get_row(reader, table, id));
                    return rows.filter_map(Result::transpose).collect();
                }
            }
        }
        read => read?,
    };
    if let Some(row) = row_with_its_key(reader, table, &filter)? {
        let matches = filter.matches(&row)?;
        return Ok(Vec::from_iter(matches.then_some(row)));
    }
    if let Some(ids) = indexed_candidate_row_ids(reader, catalog, table, &filter)? {
        let mut out = Vec::with_capacity(ids.len());
        for rid in ids {
            if let Some(row) = table_get_row(reader, table, rid)? {
                if filter.matches(&row)? {
                    out.push(row);
                }
            }
        }
        return Ok(out);
    }
    let mut out = Vec::new();
    table_scan_lent(reader, table, None, filter.quick().as_ref(), &mut |row| {
        if filter.matches(row)? {
            out.push(row.clone());
        }
        Ok(true)
    })?;
    Ok(out)
}

// ===========================================================================
// INSERT / UPDATE / DELETE on TableBTree + IndexBTrees
// ===========================================================================

fn has_triggers_on_insert(catalog: &CatalogState, table: &str) -> bool {
    catalog.triggers.values().any(|t| {
        t.trigger.table == table
            && matches!(t.trigger.event, crate::core::trigger::TriggerEvent::Insert)
    })
}

fn has_triggers_on_delete(catalog: &CatalogState, table: &str) -> bool {
    catalog.triggers.values().any(|t| {
        t.trigger.table == table
            && matches!(t.trigger.event, crate::core::trigger::TriggerEvent::Delete)
    })
}

fn has_triggers_on_update(catalog: &CatalogState, table: &str, set: &[usize]) -> bool {
    let Some(tmeta) = catalog.tables.get(table) else {
        return false;
    };
    catalog.triggers.values().any(|t| {
        if t.trigger.table != table {
            return false;
        }
        match &t.trigger.event {
            crate::core::trigger::TriggerEvent::Update(cols) => {
                cols.is_empty()
                    || cols
                        .iter()
                        .any(|c| tmeta.position(c).is_some_and(|p| set.contains(&p)))
            }
            _ => false,
        }
    })
}

fn keys_referenced_in(
    catalog: &CatalogState,
    table_name: &str,
    written: Option<&[usize]>,
    deleted: bool,
) -> Vec<(usize, MovedKeys)> {
    let Some(table) = catalog.tables.get(table_name) else {
        return Vec::new();
    };
    let mut cols: BTreeSet<usize> = BTreeSet::new();
    for other in catalog.tables.values() {
        for key in other.shell().foreign_keys() {
            if key.to.table == table_name {
                if let Some(pos) = table.position(&key.to.column) {
                    if written.is_none_or(|w| w.contains(&pos)) {
                        cols.insert(pos);
                    }
                }
            }
        }
    }
    cols.into_iter()
        .map(|pos| {
            (
                pos,
                MovedKeys {
                    table: table_name.to_string(),
                    column: table.schema[pos].name.clone(),
                    deleted,
                    keys: HashMap::new(),
                },
            )
        })
        .collect()
}

/// Only take a bound row when every value is already fitted, every constraint
/// is checked below and the only side effects are ordinary B-tree writes.
/// Check this against the current catalog, even when a statement is reused.
pub(crate) fn accepts_bound_row(
    catalog: &CatalogState,
    name: &str,
    columns: Option<&[String]>,
    values: &[Option<DataType>],
) -> bool {
    let Some(table) = catalog.tables.get(name) else {
        return false;
    };
    let fitted = |(column, value): (&ColumnSchema, &Option<DataType>)| {
        value.as_ref().is_some_and(|value| {
            column.data_type == value.get_type()
                || crate::core::table::canonical_type(&column.data_type) == Some(value.get_type())
        })
    };
    values.len() == table.schema.len()
        && table.schema.iter().zip(values).all(fitted)
        && takes_bound_rows(catalog, name, columns)
}

/// What [`accepts_bound_row`] asks of the schema, whatever the values are.
pub(crate) fn takes_bound_rows(
    catalog: &CatalogState,
    name: &str,
    columns: Option<&[String]>,
) -> bool {
    let Some(table) = catalog.tables.get(name) else {
        return false;
    };
    if !table.constraints.is_empty()
        || !catalog.fts_indexes.is_empty()
        || !catalog.vector_indexes.is_empty()
        || has_triggers_on_insert(catalog, name)
        || columns.is_some_and(|cols| !cols.iter().eq(table.schema.iter().map(|col| &col.name)))
    {
        return false;
    }
    for (at, column) in table.schema.iter().enumerate() {
        for constraint in &column.constraints {
            match constraint {
                Constraint::NotNull | Constraint::PrimaryKey | Constraint::Unique => {}
                Constraint::ForeignKey(to) if to.table != name => {}
                _ => return false,
            }
        }
        // No declared key can be left without its backing tree.
        if column
            .constraints
            .iter()
            .any(|c| matches!(c, Constraint::PrimaryKey | Constraint::Unique))
            && catalog.key_index_on(name, &[at]).is_none()
        {
            return false;
        }
    }
    catalog
        .indexes
        .values()
        .filter(|idx| idx.table_name == name)
        .all(|idx| {
            !idx.unique
                && idx
                    .plain_column()
                    .and_then(|col| table.position(col))
                    .is_some()
        })
}

/// The caller holds a statement savepoint. Validate in declaration order
/// before writing the table or any of its indexes.
pub(crate) fn insert_bound_row(
    tx: &mut PagedWriteTx,
    catalog: &mut CatalogState,
    name: &str,
    values: Vec<Option<DataType>>,
) -> Result<(), FerrousDBError> {
    let table = &catalog.tables[name];
    let row = Row {
        id: table.next_id,
        values,
    };
    let next = row
        .id
        .checked_add(1)
        .ok_or_else(|| FerrousDBError::Evaluation("Row id limit reached".into()))?;
    check_columns(tx, catalog, table, std::slice::from_ref(&row), None)?;

    let encoded = encode_table_row(&table.schema, &row);
    let table = catalog.tables.get_mut(name).unwrap();
    tx.table_put(&mut table.root_page, row.id, &encoded)?;
    table.row_count += 1;
    table.next_id = next;
    table.dirty = true;
    let of_table = |index: &IndexMeta| index.table_name == name;
    let named = catalog.indexes.those_mut(of_table);
    for index in catalog.key_indexes.those_mut(of_table).chain(named) {
        let at = if index.is_internal_key {
            index.key_columns[0]
        } else {
            table.position(index.plain_column().unwrap()).unwrap()
        };
        let value = crate::core::paged::to_storage_value(row.get(at));
        let key = ferrous_storage::StackKeyBuf::try_encode_single_entry(&value, false, row.id);
        let long;
        let bytes = match &key {
            Some(key) => key.as_slice(),
            None => {
                long = ferrous_storage::encode_index_entry(&[(&value, false)], row.id);
                &long
            }
        };
        if tx.index_insert(&mut index.root_page, bytes)? {
            index.entry_count += 1;
            index.dirty = true;
        }
    }
    Ok(())
}

/// Inserts rows into `TableBTree` and updates every derived and named `IndexBTree`.
pub(crate) fn paged_add_rows(
    tx: &mut PagedWriteTx,
    catalog: &mut CatalogState,
    table_name: &str,
    rows: Vec<Vec<Option<DataType>>>,
    done: &mut PagedDone,
) -> Result<Vec<RowId>, FerrousDBError> {
    let fires = done.record_all_events || has_triggers_on_insert(catalog, table_name);
    let key_places = catalog.key_index_places_of(table_name);

    let (shell, schema_len) = {
        let t = catalog
            .tables
            .get(table_name)
            .ok_or_else(|| not_found(table_name))?;
        (Arc::clone(t.shell()), t.schema.len())
    };
    let empty_table: &Table = &shell;

    // Prepare named index readers once for the batch, in the order of their
    // names, which is the order their trees are written in.
    let named_readers = catalog.named_readers_of(table_name, &shell);

    let mut added_rows = Vec::with_capacity(rows.len());
    let mut added_ids = Vec::with_capacity(rows.len());
    let mut col_has_value = vec![false; schema_len];

    {
        let table = catalog
            .tables
            .get_mut(table_name)
            .ok_or_else(|| not_found(table_name))?;
        let auto_col = table.schema.iter().position(|col| {
            col.constraints
                .iter()
                .any(|c| matches!(c, Constraint::AutoIncrement))
        });
        for mut values in rows {
            let row_id = table.next_id;
            table.next_id = row_id
                .checked_add(1)
                .ok_or_else(|| FerrousDBError::Evaluation("Row id limit reached".into()))?;
            if let Some(ai) = auto_col {
                if ai < values.len() {
                    match values[ai] {
                        None => values[ai] = Some(DataType::Integer(row_id)),
                        Some(DataType::Integer(explicit)) if explicit >= table.next_id => {
                            table.next_id = explicit.saturating_add(1);
                        }
                        _ => {}
                    }
                }
            }
            for (c, v) in values.iter().enumerate() {
                if v.is_some() && c < col_has_value.len() {
                    col_has_value[c] = true;
                }
            }
            let row = Row { id: row_id, values };
            let encoded = encode_table_row(&table.schema, &row);
            tx.table_put(&mut table.root_page, row_id, &encoded)?;
            table.row_count += 1;
            table.dirty = true;
            added_ids.push(row_id);
            added_rows.push(row);
        }
    }

    // Update derived PK/UNIQUE IndexBTrees.
    for place in key_places {
        if let Some(kidx) = catalog.key_indexes.at_mut(place) {
            for row in &added_rows {
                if let Some(place) = key_place_for_row(&kidx.key_columns, row) {
                    let k = encode_place_key(&place, row.id);
                    if tx.index_insert(&mut kidx.root_page, &k)? {
                        kidx.entry_count += 1;
                        kidx.dirty = true;
                    }
                }
            }
        }
    }

    // Update named IndexBTrees.
    for (at, reader) in &named_readers {
        if let Some(imeta) = catalog.indexes.at_mut(*at) {
            for row in &added_rows {
                if let Some(place) = done.placed(&imeta.name, reader.place(row)).flatten() {
                    let k = encode_place_key(&place, row.id);
                    if tx.index_insert(&mut imeta.root_page, &k)? {
                        imeta.entry_count += 1;
                        imeta.dirty = true;
                    }
                }
            }
        }
    }

    // Update persisted FTS & Vector indexes attached to this table.
    maintain_special_indexes_insert(tx, catalog, table_name, empty_table, &added_rows)?;

    let written_cols: Vec<usize> = col_has_value
        .iter()
        .enumerate()
        .filter_map(|(i, &has)| has.then_some(i))
        .collect();
    done.written.push(PagedWritten {
        table: table_name.to_string(),
        row_ids: added_ids.clone(),
        columns: written_cols,
    });

    if fires {
        for row in &added_rows {
            done.events.push(Event::insert(table_name, row));
        }
    }
    if done.keep_fresh && done.written.len() == 1 {
        done.fresh = Some(added_rows);
    }
    Ok(added_ids)
}

/// Updates specific rows by `RowId` in `TableBTree` and updates affected `IndexBTree`s.
pub(crate) fn paged_write_rows(
    tx: &mut PagedWriteTx,
    catalog: &mut CatalogState,
    table_name: &str,
    rows: RowsToChange<'_>,
    new: &PagedNewValues,
    set: &[usize],
    done: &mut PagedDone,
) -> Result<Vec<MovedKeys>, FerrousDBError> {
    let columns = new.columns();
    let written: Vec<usize> = columns.iter().map(|&(col, _)| col).collect();
    let fires = done.record_all_events || has_triggers_on_update(catalog, table_name, set);
    let mut moved = keys_referenced_in(catalog, table_name, Some(&written), false);

    let empty_table = match catalog.tables.get(table_name) {
        Some(table) => Arc::clone(table.shell()),
        None => return Err(not_found(table_name)),
    };

    let mut affected_keys = catalog.key_index_places_of(table_name);
    affected_keys.retain(|&place| {
        let kidx = catalog.key_indexes.at(place);
        kidx.is_some_and(|k| k.key_columns.iter().any(|c| written.contains(c)))
    });
    let mut affected_named = catalog.named_readers_of(table_name, &empty_table);
    affected_named.retain(|(_, reader)| reader.is_on(&written));

    // Only these look at a row as it was once it is written.
    let keeps_old = fires || !catalog.fts_indexes.is_empty() || !catalog.vector_indexes.is_empty();
    let keeps = done.keep_fresh && done.written.is_empty();
    let mut written_rows = Vec::with_capacity(if keeps { rows.len() } else { 0 });
    let mut row_ids = Vec::with_capacity(rows.len());
    for (n, row) in rows.into_iter().enumerate() {
        let old_row = match row {
            Ok(row) => row,
            Err(row_id) => {
                let table = catalog
                    .tables
                    .get(table_name)
                    .ok_or_else(|| not_found(table_name))?;
                table_get_row(tx, table, row_id)?.ok_or_else(|| {
                    FerrousDBError::ParseError(format!("Row {row_id} not found in '{table_name}'"))
                })?
            }
        };
        let row_id = old_row.id;
        row_ids.push(row_id);
        let updates = new.of(n);

        // Record moved parent keys for FK cascades.
        for (col, mk) in &mut moved {
            if let Some((_, new_val)) = updates.iter().find(|(at, _)| at == col) {
                if let Some(old_val) = old_row.get(*col) {
                    if new_val.as_ref() != Some(old_val) {
                        mk.keys.insert(old_val.clone(), new_val.clone());
                    }
                }
            }
        }

        // Capture old index places before mutation.
        let old_key_places: Vec<(usize, Option<Place>)> = affected_keys
            .iter()
            .filter_map(|&at| {
                let kidx = catalog.key_indexes.at(at)?;
                Some((at, key_place_for_row(&kidx.key_columns, &old_row)))
            })
            .collect();
        let old_named_places: Vec<Option<Place>> = affected_named
            .iter()
            .map(|(_, reader)| reader.place(&old_row).ok().flatten())
            .collect();

        // Build mutated row.
        let (old_row, mut new_row) = match keeps_old {
            true => (Some(old_row.clone()), old_row),
            false => (None, old_row),
        };
        new_row.values.resize(empty_table.schema.len(), None);
        for (col, val) in updates {
            new_row.values[*col].clone_from(val);
        }

        // Persist updated row to TableBTree.
        {
            let table = catalog.tables.get_mut(table_name).unwrap();
            let encoded = encode_table_row(&table.schema, &new_row);
            let root = table.root_page;
            tx.table_put(&mut table.root_page, row_id, &encoded)?;
            table.dirty |= table.root_page != root;
            table.rows_changed = true;
        }

        // Move entries in affected derived PK/UNIQUE IndexBTrees.
        for (at, old_place) in old_key_places {
            if let Some(kidx) = catalog.key_indexes.at_mut(at) {
                let new_place = key_place_for_row(&kidx.key_columns, &new_row);
                if old_place != new_place {
                    if let Some(old_p) = old_place {
                        let k = encode_place_key(&old_p, row_id);
                        if tx.index_delete(&mut kidx.root_page, &k)? {
                            kidx.entry_count = kidx.entry_count.saturating_sub(1);
                            kidx.dirty = true;
                        }
                    }
                    if let Some(new_p) = new_place {
                        let k = encode_place_key(&new_p, row_id);
                        if tx.index_insert(&mut kidx.root_page, &k)? {
                            kidx.entry_count += 1;
                            kidx.dirty = true;
                        }
                    }
                }
            }
        }

        // Move entries in affected named IndexBTrees.
        for ((at, reader), old_place) in affected_named.iter().zip(old_named_places) {
            if let Some(imeta) = catalog.indexes.at_mut(*at) {
                let new_place = done.placed(&imeta.name, reader.place(&new_row)).flatten();
                if old_place != new_place {
                    if let Some(old_p) = old_place {
                        let k = encode_place_key(&old_p, row_id);
                        if tx.index_delete(&mut imeta.root_page, &k)? {
                            imeta.entry_count = imeta.entry_count.saturating_sub(1);
                            imeta.dirty = true;
                        }
                    }
                    if let Some(new_p) = new_place {
                        let k = encode_place_key(&new_p, row_id);
                        if tx.index_insert(&mut imeta.root_page, &k)? {
                            imeta.entry_count += 1;
                            imeta.dirty = true;
                        }
                    }
                }
            }
        }

        // Update persisted FTS & Vector indexes attached to this table.
        if let Some(old_row) = old_row {
            maintain_special_indexes_update(
                tx,
                catalog,
                table_name,
                &empty_table,
                row_id,
                &old_row,
                &new_row,
            )?;
            if fires {
                done.events
                    .push(Event::update(table_name, old_row, &new_row, set));
            }
        }
        if keeps {
            written_rows.push(new_row);
        }
    }
    if keeps {
        done.fresh = Some(written_rows);
    }

    let with_value: Vec<usize> = columns
        .into_iter()
        .filter_map(|(col, has_val)| has_val.then_some(col))
        .collect();
    done.written.push(PagedWritten {
        table: table_name.to_string(),
        row_ids,
        columns: with_value,
    });

    let moved: Vec<MovedKeys> = moved
        .into_iter()
        .map(|(_, m)| m)
        .filter(|m| !m.keys.is_empty())
        .collect();
    Ok(done.lose(moved))
}

/// Entries of an index, one after the other: a statement may have many, and
/// each is short.
#[derive(Default, Clone)]
struct Entries {
    bytes: Vec<u8>,
    /// Where each ends.
    ends: Vec<usize>,
}

impl Entries {
    fn push(&mut self, entry: &[u8]) {
        self.bytes.extend_from_slice(entry);
        self.ends.push(self.bytes.len());
    }

    /// Them in their order.
    fn sorted(&self) -> Vec<&[u8]> {
        let starts = std::iter::once(&0).chain(&self.ends);
        let each = starts.zip(&self.ends);
        let mut entries: Vec<&[u8]> = each.map(|(from, to)| &self.bytes[*from..*to]).collect();
        entries.sort_unstable();
        entries
    }
}

/// Takes entries out of an index.
fn take_entries(
    tx: &mut PagedWriteTx,
    index: &mut IndexMeta,
    entries: &Entries,
) -> Result<(), FerrousDBError> {
    let entries = entries.sorted();
    if entries.is_empty() {
        return Ok(());
    }
    let taken = tx.index_delete_in_order(&mut index.root_page, &entries)?;
    if taken > 0 {
        index.entry_count = index.entry_count.saturating_sub(taken as u64);
        index.dirty = true;
    }
    Ok(())
}

/// Deletes rows by `RowId` from `TableBTree` and removes ONLY their entries from
/// every derived and named `IndexBTree` (zero cascading reindexing!).
///
/// What goes from each tree is found out first, and then taken out of it in its
/// order: many rows are of few pages, and each page is changed once.
pub(crate) fn paged_delete_rows(
    tx: &mut PagedWriteTx,
    catalog: &mut CatalogState,
    table_name: &str,
    rows: RowsToChange<'_>,
    done: &mut PagedDone,
) -> Result<Vec<MovedKeys>, FerrousDBError> {
    if rows.len() == 0 {
        return Ok(Vec::new());
    }
    let fires = done.record_all_events || has_triggers_on_delete(catalog, table_name);
    let mut moved = keys_referenced_in(catalog, table_name, None, true);
    let key_places = catalog.key_index_places_of(table_name);
    let empty_table = match catalog.tables.get(table_name) {
        Some(table) => Arc::clone(table.shell()),
        None => return Err(not_found(table_name)),
    };
    let named_readers = catalog.named_readers_of(table_name, &empty_table);

    let mut row_ids: Vec<RowId> = Vec::with_capacity(rows.len());
    let mut key_entries = vec![Entries::default(); key_places.len()];
    let mut named_entries = vec![Entries::default(); named_readers.len()];
    // An id may be asked for twice, and its row is deleted once.
    let mut asked = HashSet::new();
    let may_repeat = match &rows {
        RowsToChange::Ids(ids) => !ids.is_sorted_by(|one, next| one < next),
        RowsToChange::Read(_) => false,
    };

    for row in rows {
        stop::tick()?;
        let row = match row {
            Ok(row) => row,
            Err(row_id) if may_repeat && !asked.insert(row_id) => continue,
            Err(row_id) => match table_get_row(tx, &catalog.tables[table_name], row_id)? {
                Some(row) => row,
                None => continue,
            },
        };
        let row_id = row.id;

        for (col, mk) in &mut moved {
            if let Some(old_val) = row.get(*col) {
                mk.keys.insert(old_val.clone(), None);
            }
        }

        for (&at, entries) in key_places.iter().zip(&mut key_entries) {
            if let Some(kidx) = catalog.key_indexes.at(at) {
                if let Some(place) = key_place_for_row(&kidx.key_columns, &row) {
                    entries.push(&encode_place_key(&place, row_id));
                }
            }
        }
        for ((_, reader), entries) in named_readers.iter().zip(&mut named_entries) {
            if let Ok(Some(place)) = reader.place(&row) {
                entries.push(&encode_place_key(&place, row_id));
            }
        }
        row_ids.push(row_id);

        // Remove entries from persisted FTS & Vector indexes attached to this table.
        maintain_special_indexes_delete(tx, catalog, table_name, &empty_table, row_id, &row)?;

        if fires {
            done.events.push(Event::delete(table_name, &row));
        }
    }

    // Delete from derived PK/UNIQUE IndexBTrees and from named ones.
    let of_keys = key_places.iter().copied().zip(key_entries);
    for (at, entries) in of_keys {
        if let Some(kidx) = catalog.key_indexes.at_mut(at) {
            take_entries(tx, kidx, &entries)?;
        }
    }
    let of_named = named_readers.iter().map(|(at, _)| *at).zip(named_entries);
    for (at, entries) in of_named {
        if let Some(imeta) = catalog.indexes.at_mut(at) {
            take_entries(tx, imeta, &entries)?;
        }
    }

    // Delete from TableBTree.
    row_ids.sort_unstable();
    let table = catalog.tables.get_mut(table_name).unwrap();
    let deleted = tx.table_delete_in_order(&mut table.root_page, &row_ids)?;
    if deleted > 0 {
        table.row_count = table.row_count.saturating_sub(deleted as u64);
        table.dirty = true;
    }

    let moved: Vec<MovedKeys> = moved
        .into_iter()
        .map(|(_, m)| m)
        .filter(|m| !m.keys.is_empty())
        .collect();
    Ok(done.lose(moved))
}

fn maintain_special_indexes_insert(
    tx: &mut PagedWriteTx,
    catalog: &mut CatalogState,
    table_name: &str,
    table: &Table,
    rows: &[Row],
) -> Result<(), FerrousDBError> {
    if rows.is_empty() || (catalog.fts_indexes.is_empty() && catalog.vector_indexes.is_empty()) {
        return Ok(());
    }
    for fts in catalog.fts_indexes.values_mut() {
        if fts.table != table_name {
            continue;
        }
        let Some(col_idx) = table.schema.iter().position(|c| c.name == fts.column) else {
            continue;
        };
        for row in rows {
            if let Some(Some(DataType::Text(text))) = row.values.get(col_idx) {
                crate::core::fts::index_document(tx, &mut fts.root_page, row.id, text, fts.folded)?;
                fts.dirty = true;
            }
        }
    }
    for vidx in catalog.vector_indexes.values_mut() {
        if vidx.table != table_name {
            continue;
        }
        let Some(col_idx) = table.schema.iter().position(|c| c.name == vidx.column) else {
            continue;
        };
        for row in rows {
            if let Some(Some(DataType::Blob(bytes))) = row.values.get(col_idx) {
                let vec = crate::core::vector::decode_vector(bytes)?;
                crate::core::vector::hnsw_insert_paged(
                    tx,
                    &mut vidx.root_page,
                    row.id as u64,
                    vec,
                )?;
                vidx.dirty = true;
            }
        }
    }
    Ok(())
}

fn maintain_special_indexes_update(
    tx: &mut PagedWriteTx,
    catalog: &mut CatalogState,
    table_name: &str,
    table: &Table,
    row_id: RowId,
    old_row: &Row,
    new_row: &Row,
) -> Result<(), FerrousDBError> {
    if catalog.fts_indexes.is_empty() && catalog.vector_indexes.is_empty() {
        return Ok(());
    }
    for fts in catalog.fts_indexes.values_mut() {
        if fts.table != table_name {
            continue;
        }
        let Some(col_idx) = table.schema.iter().position(|c| c.name == fts.column) else {
            continue;
        };
        let old_val = old_row.values.get(col_idx);
        let new_val = new_row.values.get(col_idx);
        if old_val == new_val {
            continue;
        }
        if let Some(Some(DataType::Text(old_text))) = old_val {
            crate::core::fts::remove_document(
                tx,
                &mut fts.root_page,
                row_id,
                old_text,
                fts.folded,
            )?;
            fts.dirty = true;
        }
        if let Some(Some(DataType::Text(new_text))) = new_val {
            crate::core::fts::index_document(tx, &mut fts.root_page, row_id, new_text, fts.folded)?;
            fts.dirty = true;
        }
    }
    for vidx in catalog.vector_indexes.values_mut() {
        if vidx.table != table_name {
            continue;
        }
        let Some(col_idx) = table.schema.iter().position(|c| c.name == vidx.column) else {
            continue;
        };
        let old_val = old_row.values.get(col_idx);
        let new_val = new_row.values.get(col_idx);
        if old_val == new_val {
            continue;
        }
        let _ = crate::core::vector::hnsw_remove_paged(tx, &mut vidx.root_page, row_id as u64)?;
        if let Some(Some(DataType::Blob(bytes))) = new_val {
            let vec = crate::core::vector::decode_vector(bytes)?;
            crate::core::vector::hnsw_insert_paged(tx, &mut vidx.root_page, row_id as u64, vec)?;
        }
        vidx.dirty = true;
    }
    Ok(())
}

fn maintain_special_indexes_delete(
    tx: &mut PagedWriteTx,
    catalog: &mut CatalogState,
    table_name: &str,
    table: &Table,
    row_id: RowId,
    row: &Row,
) -> Result<(), FerrousDBError> {
    if catalog.fts_indexes.is_empty() && catalog.vector_indexes.is_empty() {
        return Ok(());
    }
    for fts in catalog.fts_indexes.values_mut() {
        if fts.table != table_name {
            continue;
        }
        let Some(col_idx) = table.schema.iter().position(|c| c.name == fts.column) else {
            continue;
        };
        if let Some(Some(DataType::Text(text))) = row.values.get(col_idx) {
            crate::core::fts::remove_document(tx, &mut fts.root_page, row_id, text, fts.folded)?;
            fts.dirty = true;
        }
    }
    for vidx in catalog.vector_indexes.values_mut() {
        if vidx.table != table_name {
            continue;
        }
        let Some(col_idx) = table.schema.iter().position(|c| c.name == vidx.column) else {
            continue;
        };
        if matches!(row.values.get(col_idx), Some(Some(DataType::Blob(_))))
            && crate::core::vector::hnsw_remove_paged(tx, &mut vidx.root_page, row_id as u64)?
        {
            vidx.dirty = true;
        }
    }
    Ok(())
}

// ===========================================================================
// Foreign Key Cascades (ON DELETE / ON UPDATE CASCADE & SET NULL)
// ===========================================================================

/// Finds all rows of `child_table` whose `child_col` holds one of `keys`, using
/// a single-column `IndexBTree` on `child_col` if present, else scanning `TableBTree`.
fn find_child_rows_pointing_to<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    child_table: &TableMeta,
    child_col: usize,
    keys: &HashMap<DataType, Option<DataType>>,
) -> Result<Vec<Row>, FerrousDBError> {
    let col_name = child_table.schema[child_col].name.as_str();
    let idx = catalog
        .single_column_indexes_of(&child_table.name)
        .into_iter()
        .find(|i| i.plain_column() == Some(col_name));

    if let Some(idx) = idx {
        let mut rids = Vec::new();
        for key_val in keys.keys() {
            rids.extend(index_find_eq(reader, idx.root_page, key_val)?);
        }
        rids.sort_unstable();
        rids.dedup();
        let mut rows = Vec::with_capacity(rids.len());
        for rid in rids {
            if let Some(row) = table_get_row(reader, child_table, rid)? {
                if row.get(child_col).is_some_and(|v| keys.contains_key(v)) {
                    rows.push(row);
                }
            }
        }
        Ok(rows)
    } else {
        let all = table_scan_all(reader, child_table)?;
        Ok(all
            .into_iter()
            .filter(|row| row.get(child_col).is_some_and(|v| keys.contains_key(v)))
            .collect())
    }
}

/// Whether a row of `table` has `value` in the column at `col`, which foreign
/// keys point to.
fn has_key<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    table: &TableMeta,
    col: usize,
    value: &DataType,
) -> Result<bool, FerrousDBError> {
    if let Some(key) = catalog.key_index_on(&table.name, &[col]) {
        return index_place_exists(reader, key.root_page, &Place::One(value.clone()), None);
    }
    let rows = table_scan_all(reader, table)?;
    Ok(rows.iter().any(|row| row.get(col) == Some(value)))
}

/// Follows foreign key `CASCADE` and `SET NULL` actions triggered by `moved`.
///
/// A row follows the key it had, also when another row has that key now. One
/// that was given its key by this statement, or followed another to it, is
/// where it should be already if there is such a key.
pub(crate) fn paged_follow_fks(
    tx: &mut PagedWriteTx,
    catalog: &mut CatalogState,
    mut moved: Vec<MovedKeys>,
    done: &mut PagedDone,
) -> Result<(), FerrousDBError> {
    // What is there already is what the statement itself wrote.
    let by_statement = done.written.len();
    // The rows that were given a value in each foreign key that is followed.
    let mut given: HashMap<(String, usize), HashSet<RowId>> = HashMap::new();
    let mut round = 0usize;
    while !moved.is_empty() {
        round += 1;
        if round > MAX_ROUNDS {
            return Err(violation(
                "FOREIGN KEY",
                format!("the changes are followed by others more than {MAX_ROUNDS} times"),
            ));
        }

        let mut deletes: BTreeMap<String, BTreeSet<RowId>> = BTreeMap::new();
        let mut updates: BTreeMap<String, BTreeMap<RowId, BTreeMap<usize, Option<DataType>>>> =
            BTreeMap::new();

        // Snapshot schema references to avoid borrow conflict while scanning.
        let child_names: Vec<String> = {
            let mut names: Vec<String> = catalog.tables.keys().cloned().collect();
            names.sort();
            names
        };

        for m in &moved {
            let parent = &catalog.tables[&m.table];
            let Some(parent_col) = parent.position(&m.column) else {
                continue;
            };
            for child_name in &child_names {
                let child = &catalog.tables[child_name];
                let mut followers: Vec<(usize, Action)> = (child.shell().foreign_keys())
                    .filter(|key| key.to.table == m.table && key.to.column == m.column)
                    .filter_map(|key| {
                        let action = match m.deleted {
                            true => key.to.on_delete,
                            false => key.to.on_update,
                        };
                        Some((child.position(key.column)?, action))
                    })
                    .filter(|(_, action)| *action != Action::Refuse)
                    .collect();
                // Of two that say what a column becomes, the first is taken.
                followers.sort_by_key(|(col, action)| (*col, *action == Action::SetNull));
                for (child_col, action) in followers {
                    let matched =
                        find_child_rows_pointing_to(tx, catalog, child, child_col, &m.keys)?;
                    if matched.is_empty() {
                        continue;
                    }
                    let given = given
                        .entry((child_name.clone(), child_col))
                        .or_insert_with(|| {
                            let wrote = done.written[..by_statement].iter().filter(|one| {
                                one.table == *child_name && one.columns.contains(&child_col)
                            });
                            wrote.flat_map(|one| one.row_ids.iter().copied()).collect()
                        });
                    for row in matched {
                        let Some(old) = row.get(child_col) else {
                            continue;
                        };
                        if given.contains(&row.id) && has_key(tx, catalog, parent, parent_col, old)?
                        {
                            continue;
                        }
                        if m.deleted && action == Action::Cascade {
                            let deletes = deletes.entry(child_name.clone()).or_default();
                            deletes.insert(row.id);
                            continue;
                        }
                        let new = match action {
                            Action::Cascade => m.keys.get(old).cloned().flatten(),
                            _ => None,
                        };
                        let updates = updates.entry(child_name.clone()).or_default();
                        let columns = updates.entry(row.id).or_default();
                        columns.entry(child_col).or_insert(new);
                        given.insert(row.id);
                    }
                }
            }
        }

        let mut next_moved = Vec::new();

        // Apply cascade deletes first (and don't update rows that are being deleted).
        for (tname, ids) in &deletes {
            if let Some(u) = updates.get_mut(tname) {
                for id in ids {
                    u.remove(id);
                }
            }
            let rids: Vec<RowId> = ids.iter().copied().collect();
            next_moved.extend(paged_delete_rows(
                tx,
                catalog,
                tname,
                RowsToChange::Ids(&rids),
                done,
            )?);
        }

        // Apply cascade / set-null updates (recomputing dependent generated columns!).
        for (tname, row_map) in updates {
            if row_map.is_empty() {
                continue;
            }
            let empty_table = Arc::clone(catalog.tables[&tname].shell());
            let generated = Generated::of(&empty_table)?;
            let mut rids = Vec::with_capacity(row_map.len());
            let mut each = Vec::with_capacity(row_map.len());
            let mut set_cols: BTreeSet<usize> = BTreeSet::new();

            for (rid, col_map) in row_map {
                let mut row_vals: RowValues = col_map.into_iter().collect();
                let written_cols: Vec<usize> = row_vals.iter().map(|(c, _)| *c).collect();
                set_cols.extend(&written_cols);
                if !generated.is_empty() {
                    if let Some(existing) = table_get_row(tx, &catalog.tables[&tname], rid)? {
                        let mut merged = existing.values.clone();
                        for (c, v) in &row_vals {
                            merged[*c].clone_from(v);
                        }
                        let mut temp = Row {
                            id: existing.id,
                            values: merged,
                        };
                        let mut computed = Vec::new();
                        for one in generated.following(&written_cols, &[]) {
                            let val = one.value(&temp)?;
                            temp.values[one.position()].clone_from(&val);
                            computed.push((one.position(), val));
                        }
                        row_vals.extend(computed);
                    }
                }
                rids.push(rid);
                each.push(row_vals);
            }
            let set_vec: Vec<usize> = set_cols.into_iter().collect();
            next_moved.extend(paged_write_rows(
                tx,
                catalog,
                &tname,
                RowsToChange::Ids(&rids),
                &PagedNewValues::Each(each),
                &set_vec,
                done,
            )?);
        }

        moved = next_moved;
    }
    Ok(())
}

// ===========================================================================
// Post-Statement $O(\log N)$ Constraint Checking
// ===========================================================================

/// Check column constraints in declaration order. A complete bound row
/// supplies every column, so it needs no set of changed positions.
fn check_columns<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    table: &TableMeta,
    rows: &[Row],
    written_cols: Option<&[usize]>,
) -> Result<(), FerrousDBError> {
    for (col_idx, col) in table.schema.iter().enumerate() {
        let col_written = written_cols.is_none_or(|cols| cols.contains(&col_idx));
        for constraint in &col.constraints {
            match constraint {
                Constraint::NotNull => {
                    if rows.iter().any(|r| r.get(col_idx).is_none()) {
                        return Err(violation("NOT NULL", &col.name));
                    }
                }
                Constraint::PrimaryKey => {
                    if rows.iter().any(|r| r.get(col_idx).is_none()) {
                        return Err(violation("PRIMARY KEY", &col.name));
                    }
                    if col_written && !check_unique_paged(reader, catalog, table, &[col_idx], rows)?
                    {
                        return Err(violation("PRIMARY KEY", &col.name));
                    }
                }
                Constraint::Unique => {
                    if col_written && !check_unique_paged(reader, catalog, table, &[col_idx], rows)?
                    {
                        return Err(violation("UNIQUE", &col.name));
                    }
                }
                Constraint::ForeignKey(to) => {
                    if col_written && !check_fk_paged(reader, catalog, to, rows, col_idx)? {
                        return Err(violation(
                            "FOREIGN KEY",
                            format!("{} references {}.{}", col.name, to.table, to.column),
                        ));
                    }
                }
                Constraint::Check(text) => {
                    let cond = Condition::parse(table.shell().as_ref(), text)?;
                    for row in rows {
                        stop::tick()?;
                        if cond.is_false(row)? {
                            return Err(violation("CHECK", text));
                        }
                    }
                }
                Constraint::Default(_)
                | Constraint::DefaultExpression(_)
                | Constraint::Generated(_)
                | Constraint::Virtual(_)
                | Constraint::AutoIncrement => {}
            }
        }
    }

    Ok(())
}

/// The rows and the columns that were written of each table, each once and in
/// order, as those of a statement that only does what it says are already.
fn written_by_table(written: &[PagedWritten]) -> Cow<'_, [PagedWritten]> {
    let once = |one: &PagedWritten| {
        one.row_ids.is_sorted_by(|left, right| left < right)
            && one.columns.is_sorted_by(|left, right| left < right)
    };
    if written.len() < 2 && written.iter().all(once) {
        return Cow::Borrowed(written);
    }
    let mut by_table: BTreeMap<&str, (BTreeSet<RowId>, BTreeSet<usize>)> = BTreeMap::new();
    for one in written {
        let entry = by_table.entry(&one.table).or_default();
        entry.0.extend(&one.row_ids);
        entry.1.extend(&one.columns);
    }
    let by_table = by_table.into_iter();
    let by_table = by_table.map(|(table, (row_ids, columns))| PagedWritten {
        table: table.to_string(),
        row_ids: row_ids.into_iter().collect(),
        columns: columns.into_iter().collect(),
    });
    Cow::Owned(by_table.collect())
}

/// Verifies all constraints on touched rows and checks that no remaining child
/// row references a deleted/changed parent key.
pub(crate) fn paged_check_constraints<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    done: &PagedDone,
) -> Result<(), FerrousDBError> {
    // The rows that were written once are as they were written: nothing of
    // theirs is computed when they are read.
    let fresh = match (&done.fresh, done.written.as_slice()) {
        (Some(rows), [_]) => Some(rows.as_slice()),
        _ => None,
    };
    for PagedWritten {
        table: table_name,
        row_ids,
        columns: written_cols,
    } in &*written_by_table(&done.written)
    {
        let Some(table) = catalog.tables.get(table_name) else {
            continue;
        };
        let read;
        let rows: &[Row] = match fresh.filter(|_| !table.has_virtual()) {
            Some(rows) => rows,
            None => {
                let mut rows = Vec::with_capacity(row_ids.len());
                for &rid in row_ids {
                    if let Some(row) = table_get_row(reader, table, rid)? {
                        rows.push(row);
                    }
                }
                read = rows;
                &read
            }
        };
        if rows.is_empty() {
            continue;
        }
        let empty_table: &Table = table.shell();

        check_columns(reader, catalog, table, rows, Some(written_cols))?;

        // 2. Table constraints.
        for tc in table.constraints.iter() {
            match &tc.rule {
                TableRule::Unique(col_names) => {
                    let cols: Vec<usize> = col_names
                        .iter()
                        .map(|n| {
                            table
                                .position(n)
                                .ok_or_else(|| FerrousDBError::ColumnNotFound(n.clone()))
                        })
                        .collect::<Result<_, _>>()?;
                    if cols.iter().any(|c| written_cols.contains(c))
                        && !check_unique_paged(reader, catalog, table, &cols, rows)?
                    {
                        return Err(violation("UNIQUE", tc.told()));
                    }
                }
                TableRule::PrimaryKey(col_names) => {
                    let cols: Vec<usize> = col_names
                        .iter()
                        .map(|n| {
                            table
                                .position(n)
                                .ok_or_else(|| FerrousDBError::ColumnNotFound(n.clone()))
                        })
                        .collect::<Result<_, _>>()?;
                    for row in rows {
                        if cols.iter().any(|&c| row.get(c).is_none()) {
                            return Err(violation("PRIMARY KEY", tc.told()));
                        }
                    }
                    if cols.iter().any(|c| written_cols.contains(c))
                        && !check_unique_paged(reader, catalog, table, &cols, rows)?
                    {
                        return Err(violation("PRIMARY KEY", tc.told()));
                    }
                }
                TableRule::Check(text) => {
                    let cond = Condition::parse(empty_table, text)?;
                    for row in rows {
                        stop::tick()?;
                        if cond.is_false(row)? {
                            return Err(violation("CHECK", tc.told()));
                        }
                    }
                }
                TableRule::ForeignKey(col_name, to) => {
                    let col_idx = table
                        .position(col_name)
                        .ok_or_else(|| FerrousDBError::ColumnNotFound(col_name.clone()))?;
                    if written_cols.contains(&col_idx)
                        && !check_fk_paged(reader, catalog, to, rows, col_idx)?
                    {
                        return Err(violation("FOREIGN KEY", tc.told()));
                    }
                }
            }
        }

        // 2b. Named UNIQUE indexes (`CREATE UNIQUE INDEX`).
        for imeta in catalog.indexes.values() {
            if imeta.table_name != *table_name || !imeta.unique {
                continue;
            }
            let idx_reader = imeta.reader(table.shell())?;
            for row in rows {
                if let Some(place) = idx_reader.place(row)? {
                    if crate::core::paged::place_has_no_nulls(&place)
                        && index_place_exists(reader, imeta.root_page, &place, Some(row.id))?
                    {
                        return Err(violation("UNIQUE", &imeta.name));
                    }
                }
            }
        }
    }

    // 3. Check lost parent keys against every referencing child table.
    let empty_tables: HashMap<String, Table> = match done.lost.is_empty() {
        true => HashMap::new(),
        false => catalog
            .tables
            .iter()
            .map(|(k, v)| (k.clone(), v.empty_table()))
            .collect(),
    };

    for ((parent_name, parent_col), lost_vals) in &done.lost {
        let mut still_lost: HashSet<DataType> = lost_vals.clone();
        if let Some(parent) = catalog.tables.get(parent_name) {
            if let Some(pcol) = parent.position(parent_col) {
                if let Some(pk_idx) = catalog.key_index_on(parent_name, &[pcol]) {
                    still_lost.retain(|v| {
                        !index_place_exists(reader, pk_idx.root_page, &Place::One(v.clone()), None)
                            .unwrap_or(false)
                    });
                } else {
                    for row in table_scan_all(reader, parent)? {
                        if let Some(v) = row.get(pcol) {
                            still_lost.remove(v);
                        }
                    }
                }
            }
        }
        if still_lost.is_empty() {
            continue;
        }
        let key_map: HashMap<DataType, Option<DataType>> =
            still_lost.into_iter().map(|v| (v, None)).collect();

        for (child_table, fk) in references_to(&empty_tables, parent_name) {
            if fk.to.column != *parent_col {
                continue;
            }
            let child = &catalog.tables[&child_table.name];
            let Some(child_col) = child.position(fk.column) else {
                continue;
            };
            let pointing =
                find_child_rows_pointing_to(reader, catalog, child, child_col, &key_map)?;
            if !pointing.is_empty() {
                return Err(violation(
                    "FOREIGN KEY",
                    format!(
                        "{}.{} references {parent_name}.{parent_col}",
                        child_table.name, fk.column
                    ),
                ));
            }
        }
    }

    if let Some(err) = &done.misplaced {
        return Err(match err {
            FerrousDBError::Evaluation(m) => FerrousDBError::Evaluation(m.clone()),
            other => FerrousDBError::ParseError(other.to_string()),
        });
    }

    Ok(())
}

/// Checks uniqueness of `cols` for `rows` in $O(|rows| \cdot \log N)$ via the
/// table's persisted derived `IndexBTree`.
fn check_unique_paged<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    table: &TableMeta,
    cols: &[usize],
    rows: &[Row],
) -> Result<bool, FerrousDBError> {
    if let Some(kidx) = catalog.key_index_on(&table.name, cols) {
        for row in rows {
            if let Some(place) = key_place_for_row(cols, row) {
                if index_place_exists(reader, kidx.root_page, &place, Some(row.id))? {
                    return Ok(false);
                }
            }
        }
        return Ok(true);
    }
    // Fallback if no derived key index exists (should never happen for valid schema).
    let all = table_scan_all(reader, table)?;
    let mut seen: HashSet<Vec<DataType>> = HashSet::new();
    for r in all {
        let mut tuple = Vec::with_capacity(cols.len());
        let mut has_null = false;
        for &c in cols {
            match r.get(c) {
                Some(v) => tuple.push(v.clone()),
                None => {
                    has_null = true;
                    break;
                }
            }
        }
        if !has_null && !seen.insert(tuple) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Checks that every non-NULL value in `rows[col_idx]` exists in `to.table.to.column`
/// in $O(|rows| \cdot \log N)$ via the parent's persisted `IndexBTree`.
fn check_fk_paged<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    to: &crate::core::table::Reference,
    rows: &[Row],
    col_idx: usize,
) -> Result<bool, FerrousDBError> {
    let parent = catalog
        .tables
        .get(&to.table)
        .ok_or_else(|| FerrousDBError::TableNotFound(to.table.clone()))?;
    let pcol = parent
        .position(&to.column)
        .ok_or_else(|| FerrousDBError::ColumnNotFound(format!("{}.{}", to.table, to.column)))?;

    if let Some(pk_idx) = catalog.key_index_on(&to.table, &[pcol]) {
        for row in rows {
            if let Some(val) = row.get(col_idx) {
                if !index_place_exists(reader, pk_idx.root_page, &Place::One(val.clone()), None)? {
                    return Ok(false);
                }
            }
        }
        return Ok(true);
    }
    let parent_rows = table_scan_all(reader, parent)?;
    let parent_vals: HashSet<&DataType> = parent_rows.iter().filter_map(|r| r.get(pcol)).collect();
    Ok(rows
        .iter()
        .filter_map(|r| r.get(col_idx))
        .all(|v| parent_vals.contains(v)))
}

// ===========================================================================
// Batch Atomic Row Edits (`Connection::edit_rows`, used by GUI)
// ===========================================================================

pub(crate) fn paged_edit_rows(
    tx: &mut PagedWriteTx,
    catalog: &mut CatalogState,
    edits: &[(&str, &RowEdits)],
    done: &mut PagedDone,
) -> Result<(), EditError> {
    let mut seen = HashSet::new();
    for (name, _) in edits {
        if !seen.insert(*name) {
            return Err(EditError {
                table: Some((*name).to_string()),
                row: None,
                error: FerrousDBError::ParseError(format!(
                    "Table '{name}' is listed more than once"
                )),
            });
        }
        if !catalog.tables.contains_key(*name) {
            return Err(EditError {
                table: Some((*name).to_string()),
                row: None,
                error: FerrousDBError::TableNotFound((*name).to_string()),
            });
        }
    }

    let mut moved = Vec::new();

    for &(name, table_edits) in edits {
        let empty_table = Arc::clone(catalog.tables[name].shell());
        let generated = Generated::of(&empty_table).map_err(|error| EditError {
            table: Some(name.to_string()),
            row: None,
            error,
        })?;
        let defaults = Defaults::of(&empty_table).map_err(|error| EditError {
            table: Some(name.to_string()),
            row: None,
            error,
        })?;

        // 1. Updates
        for (idx, upd) in table_edits.updates.iter().enumerate() {
            let existing = table_get_row(tx, &catalog.tables[name], upd.row)
                .map_err(|error| EditError {
                    table: Some(name.to_string()),
                    row: Some(EditedRow::Update(idx)),
                    error,
                })?
                .ok_or_else(|| EditError {
                    table: Some(name.to_string()),
                    row: Some(EditedRow::Update(idx)),
                    error: FerrousDBError::ParseError(format!(
                        "Row {} not found in table '{name}'",
                        upd.row
                    )),
                })?;

            let mut values = Vec::with_capacity(upd.values.len());
            let mut written_cols = Vec::with_capacity(upd.values.len());
            for (col_name, val) in &upd.values {
                let (pos, fitted_val) =
                    fitted(&empty_table, col_name, val.clone()).map_err(|error| EditError {
                        table: Some(name.to_string()),
                        row: Some(EditedRow::Update(idx)),
                        error,
                    })?;
                values.push((pos, fitted_val));
                written_cols.push(pos);
            }
            if !generated.is_empty() {
                let mut merged = existing.values.clone();
                for (c, v) in &values {
                    merged[*c].clone_from(v);
                }
                let mut temp = Row {
                    id: existing.id,
                    values: merged,
                };
                for one in generated.following(&written_cols, &[]) {
                    let val = one.value(&temp).map_err(|error| EditError {
                        table: Some(name.to_string()),
                        row: Some(EditedRow::Update(idx)),
                        error,
                    })?;
                    temp.values[one.position()].clone_from(&val);
                    values.push((one.position(), val));
                }
            }
            let m = paged_write_rows(
                tx,
                catalog,
                name,
                RowsToChange::Ids(&[upd.row]),
                &PagedNewValues::Same(values),
                &written_cols,
                done,
            )
            .map_err(|error| EditError {
                table: Some(name.to_string()),
                row: Some(EditedRow::Update(idx)),
                error,
            })?;
            moved.extend(m);
        }

        // 2. Deletes
        if !table_edits.deletes.is_empty() {
            let m = paged_delete_rows(
                tx,
                catalog,
                name,
                RowsToChange::Ids(&table_edits.deletes),
                done,
            )
            .map_err(|error| EditError {
                table: Some(name.to_string()),
                row: None,
                error,
            })?;
            moved.extend(m);
        }

        // 3. Inserts
        if !table_edits.inserts.is_empty() {
            let mut new_rows = Vec::with_capacity(table_edits.inserts.len());
            for (idx, map) in table_edits.inserts.iter().enumerate() {
                let mut row_vals =
                    fitted_row(&empty_table, &defaults, map.clone()).map_err(|error| {
                        EditError {
                            table: Some(name.to_string()),
                            row: Some(EditedRow::Insert(idx)),
                            error,
                        }
                    })?;
                if !generated.is_empty() {
                    generated.fill(&mut row_vals).map_err(|error| EditError {
                        table: Some(name.to_string()),
                        row: Some(EditedRow::Insert(idx)),
                        error,
                    })?;
                }
                new_rows.push(row_vals);
            }
            paged_add_rows(tx, catalog, name, new_rows, done).map_err(|error| EditError {
                table: Some(name.to_string()),
                row: None,
                error,
            })?;
        }
    }

    paged_follow_fks(tx, catalog, moved, done).map_err(|error| EditError {
        table: None,
        row: None,
        error,
    })?;
    paged_check_constraints(tx, catalog, done).map_err(|error| EditError {
        table: None,
        row: None,
        error,
    })?;
    Ok(())
}
