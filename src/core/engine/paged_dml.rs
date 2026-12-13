//! Direct paged DML (`INSERT`, `UPDATE`, `DELETE`, FK cascades, `edit_rows`,
//! and $O(\log N)$ constraint checking) operating on `TableBTree` and
//! `IndexBTree` inside a [`PagedWriteTx`].

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use ferrous_storage::{PageReader, RowId};

use crate::core::{
    condition::Condition,
    constraints::references_to,
    db::{fitted, fitted_row},
    defaults::Defaults,
    edits::{EditError, EditedRow, RowEdits},
    error_handling::FerrousDBError,
    filter,
    generated::Generated,
    index::{IndexType, Place, Reader as IndexReader},
    paged::{
        encode_place_key, encode_table_row, index_find_eq, index_find_range, index_place_exists,
        key_place_for_row, table_get_row, table_scan_all, CatalogState, IndexMeta, PagedWriteTx,
        TableMeta,
    },
    row::{DataType, Row},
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
    /// Asks [`paged_add_rows`] to leave the rows it adds in `fresh`. Only for
    /// a statement that does nothing else to them before they are checked.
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

    fn columns(&self) -> BTreeMap<usize, bool> {
        let mut columns = BTreeMap::new();
        let rows = match self {
            Self::Same(v) => std::slice::from_ref(v),
            Self::Each(rows) => rows.as_slice(),
        };
        for (col, val) in rows.iter().flatten() {
            *columns.entry(*col).or_default() |= val.is_some();
        }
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
    let empty_table = table.empty_table();

    let find_index = |col: usize, ordered: bool| -> Option<&IndexMeta> {
        let col_name = table.schema.get(col)?.name.as_str();
        candidates.iter().copied().find(|idx| {
            idx.plain_column() == Some(col_name) && (!ordered || idx.index_type == IndexType::BTree)
        })
    };

    let mut best: Option<Vec<RowId>> = None;

    for (col, values) in filter::equalities(&empty_table, filter) {
        let Some(idx) = find_index(col, false) else {
            continue;
        };
        let mut ids = Vec::new();
        for v in &values {
            ids.extend(index_find_eq(reader, idx.root_page, v)?);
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
    for (col, bounds) in filter::ranges(&empty_table, filter) {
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

/// Finds all rows of `table_name` satisfying `condition` (or all rows if `None`),
/// using `IndexBTree` lookup whenever possible.
pub(crate) fn paged_matching_rows<R: PageReader>(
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
    let empty_table = table.empty_table();
    let filter = Condition::parse(&empty_table, cond_text)?;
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
    let all = table_scan_all(reader, table)?;
    let mut out = Vec::new();
    for row in all {
        if filter.matches(&row)? {
            out.push(row);
        }
    }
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
        for (_, fk) in other.to_schema().foreign_keys() {
            if fk.table == table_name {
                if let Some(pos) = table.position(&fk.column) {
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
    for index in catalog
        .key_indexes
        .values_mut()
        .chain(catalog.indexes.values_mut())
    {
        if index.table_name != name {
            continue;
        }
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
    let key_ids = catalog.key_index_ids_of(table_name);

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
    let mut named_readers: Vec<(String, IndexReader)> = catalog
        .indexes
        .values()
        .filter(|imeta| imeta.table_name == table_name)
        .filter_map(|imeta| {
            let reader =
                IndexReader::of_keys(&imeta.keys, imeta.condition.as_deref(), empty_table).ok()?;
            Some((imeta.name.clone(), reader))
        })
        .collect();
    named_readers.sort_by(|(left, _), (right, _)| left.cmp(right));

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
    for kid in key_ids {
        if let Some(kidx) = catalog.key_indexes.get_mut(&kid) {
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
    for (name, reader) in &named_readers {
        if let Some(imeta) = catalog.indexes.get_mut(name) {
            for row in &added_rows {
                if let Some(place) = done.placed(name, reader.place(row)).flatten() {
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
    row_ids: &[RowId],
    new: &PagedNewValues,
    set: &[usize],
    done: &mut PagedDone,
) -> Result<Vec<MovedKeys>, FerrousDBError> {
    let columns_map = new.columns();
    let written: Vec<usize> = columns_map.keys().copied().collect();
    let fires = done.record_all_events || has_triggers_on_update(catalog, table_name, set);
    let mut moved = keys_referenced_in(catalog, table_name, Some(&written), false);

    let key_ids = catalog.key_index_ids_of(table_name);
    let named_names = catalog.named_index_names_of(table_name);
    let empty_table = catalog
        .tables
        .get(table_name)
        .ok_or_else(|| not_found(table_name))?
        .empty_table();

    let affected_keys: Vec<u64> = key_ids
        .into_iter()
        .filter(|kid| {
            catalog
                .key_indexes
                .get(kid)
                .is_some_and(|k| k.key_columns.iter().any(|c| written.contains(c)))
        })
        .collect();

    let affected_named: Vec<(String, IndexReader)> = named_names
        .iter()
        .filter_map(|name| {
            let imeta = catalog.indexes.get(name)?;
            let reader = IndexReader::of(&imeta.empty_index(), &empty_table).ok()?;
            reader.is_on(&written).then_some((name.clone(), reader))
        })
        .collect();

    for (n, &row_id) in row_ids.iter().enumerate() {
        let old_row = {
            let table = catalog
                .tables
                .get(table_name)
                .ok_or_else(|| not_found(table_name))?;
            table_get_row(tx, table, row_id)?.ok_or_else(|| {
                FerrousDBError::ParseError(format!("Row {row_id} not found in '{table_name}'"))
            })?
        };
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
        let old_key_places: Vec<(u64, Option<Place>)> = affected_keys
            .iter()
            .filter_map(|&kid| {
                let kidx = catalog.key_indexes.get(&kid)?;
                Some((kid, key_place_for_row(&kidx.key_columns, &old_row)))
            })
            .collect();
        let old_named_places: Vec<Option<Place>> = affected_named
            .iter()
            .map(|(_, reader)| reader.place(&old_row).ok().flatten())
            .collect();

        // Build mutated row.
        let mut new_row = old_row.clone();
        new_row.values.resize(empty_table.schema.len(), None);
        for (col, val) in updates {
            new_row.values[*col].clone_from(val);
        }

        // Persist updated row to TableBTree.
        {
            let table = catalog.tables.get_mut(table_name).unwrap();
            let encoded = encode_table_row(&table.schema, &new_row);
            tx.table_put(&mut table.root_page, row_id, &encoded)?;
            table.dirty = true;
        }

        // Move entries in affected derived PK/UNIQUE IndexBTrees.
        for (kid, old_place) in old_key_places {
            if let Some(kidx) = catalog.key_indexes.get_mut(&kid) {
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
        for ((name, reader), old_place) in affected_named.iter().zip(old_named_places) {
            if let Some(imeta) = catalog.indexes.get_mut(name) {
                let new_place = done.placed(name, reader.place(&new_row)).flatten();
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

    let with_value: Vec<usize> = columns_map
        .into_iter()
        .filter_map(|(col, has_val)| has_val.then_some(col))
        .collect();
    done.written.push(PagedWritten {
        table: table_name.to_string(),
        row_ids: row_ids.to_vec(),
        columns: with_value,
    });

    let moved: Vec<MovedKeys> = moved
        .into_iter()
        .map(|(_, m)| m)
        .filter(|m| !m.keys.is_empty())
        .collect();
    Ok(done.lose(moved))
}

/// Deletes rows by `RowId` from `TableBTree` and removes ONLY their entries from
/// every derived and named `IndexBTree` (zero cascading reindexing!).
pub(crate) fn paged_delete_rows(
    tx: &mut PagedWriteTx,
    catalog: &mut CatalogState,
    table_name: &str,
    row_ids: &[RowId],
    done: &mut PagedDone,
) -> Result<Vec<MovedKeys>, FerrousDBError> {
    if row_ids.is_empty() {
        return Ok(Vec::new());
    }
    let fires = done.record_all_events || has_triggers_on_delete(catalog, table_name);
    let mut moved = keys_referenced_in(catalog, table_name, None, true);
    let key_ids = catalog.key_index_ids_of(table_name);
    let named_names = catalog.named_index_names_of(table_name);
    let empty_table = catalog
        .tables
        .get(table_name)
        .ok_or_else(|| not_found(table_name))?
        .empty_table();

    let named_readers: Vec<(String, IndexReader)> = named_names
        .iter()
        .filter_map(|name| {
            let imeta = catalog.indexes.get(name)?;
            let reader = IndexReader::of(&imeta.empty_index(), &empty_table).ok()?;
            Some((name.clone(), reader))
        })
        .collect();

    for &row_id in row_ids {
        let Some(row) = ({
            let table = catalog.tables.get(table_name).unwrap();
            table_get_row(tx, table, row_id)?
        }) else {
            continue;
        };

        for (col, mk) in &mut moved {
            if let Some(old_val) = row.get(*col) {
                mk.keys.insert(old_val.clone(), None);
            }
        }

        // Delete from derived PK/UNIQUE IndexBTrees.
        for &kid in &key_ids {
            if let Some(kidx) = catalog.key_indexes.get_mut(&kid) {
                if let Some(place) = key_place_for_row(&kidx.key_columns, &row) {
                    let k = encode_place_key(&place, row_id);
                    if tx.index_delete(&mut kidx.root_page, &k)? {
                        kidx.entry_count = kidx.entry_count.saturating_sub(1);
                        kidx.dirty = true;
                    }
                }
            }
        }

        // Delete from named IndexBTrees.
        for (name, reader) in &named_readers {
            if let Some(imeta) = catalog.indexes.get_mut(name) {
                if let Ok(Some(place)) = reader.place(&row) {
                    let k = encode_place_key(&place, row_id);
                    if tx.index_delete(&mut imeta.root_page, &k)? {
                        imeta.entry_count = imeta.entry_count.saturating_sub(1);
                        imeta.dirty = true;
                    }
                }
            }
        }

        // Delete from TableBTree.
        {
            let table = catalog.tables.get_mut(table_name).unwrap();
            if tx.table_delete(&mut table.root_page, row_id)? {
                table.row_count = table.row_count.saturating_sub(1);
                table.dirty = true;
            }
        }

        // Remove entries from persisted FTS & Vector indexes attached to this table.
        maintain_special_indexes_delete(tx, catalog, table_name, &empty_table, row_id, &row)?;

        if fires {
            done.events.push(Event::delete(table_name, &row));
        }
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

/// Follows foreign key `CASCADE` and `SET NULL` actions triggered by `moved`.
pub(crate) fn paged_follow_fks(
    tx: &mut PagedWriteTx,
    catalog: &mut CatalogState,
    mut moved: Vec<MovedKeys>,
    done: &mut PagedDone,
) -> Result<(), FerrousDBError> {
    let mut round = 0usize;
    while !moved.is_empty() {
        round += 1;
        if round > MAX_ROUNDS {
            return Err(FerrousDBError::ConstraintViolation(
                "Foreign key actions went in a circle".to_string(),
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
            // Check which keys are genuinely gone from the parent (some may still exist
            // on another parent row, or were re-assigned to another row).
            let mut gone = m.keys.clone();
            if let Some(parent) = catalog.tables.get(&m.table) {
                if let Some(pcol) = parent.position(&m.column) {
                    if let Some(pk_idx) = catalog.key_index_on(&m.table, &[pcol]) {
                        gone.retain(|k, _| {
                            !index_place_exists(tx, pk_idx.root_page, &Place::One(k.clone()), None)
                                .unwrap_or(false)
                        });
                    }
                }
            }
            if gone.is_empty() {
                continue;
            }

            for child_name in &child_names {
                let child = &catalog.tables[child_name];
                let fks = child.to_schema().foreign_keys();
                for (fk_col_name, fk_ref) in fks {
                    if fk_ref.table != m.table || fk_ref.column != m.column {
                        continue;
                    }
                    let action = if m.deleted {
                        fk_ref.on_delete
                    } else {
                        fk_ref.on_update
                    };
                    if action == Action::Refuse {
                        continue;
                    }
                    let Some(child_col) = child.position(&fk_col_name) else {
                        continue;
                    };
                    let matched =
                        find_child_rows_pointing_to(tx, catalog, child, child_col, &gone)?;
                    for row in matched {
                        match action {
                            Action::Cascade if m.deleted => {
                                deletes
                                    .entry(child_name.clone())
                                    .or_default()
                                    .insert(row.id);
                            }
                            Action::Cascade => {
                                if let Some(old_val) = row.get(child_col) {
                                    if let Some(new_val) = gone.get(old_val) {
                                        updates
                                            .entry(child_name.clone())
                                            .or_default()
                                            .entry(row.id)
                                            .or_default()
                                            .insert(child_col, new_val.clone());
                                    }
                                }
                            }
                            Action::SetNull => {
                                updates
                                    .entry(child_name.clone())
                                    .or_default()
                                    .entry(row.id)
                                    .or_default()
                                    .insert(child_col, None);
                            }
                            Action::Refuse => {}
                        }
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
            next_moved.extend(paged_delete_rows(tx, catalog, tname, &rids, done)?);
        }

        // Apply cascade / set-null updates (recomputing dependent generated columns!).
        for (tname, row_map) in updates {
            if row_map.is_empty() {
                continue;
            }
            let empty_table = catalog.tables[&tname].empty_table();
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
                &rids,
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
    written_cols: Option<&BTreeSet<usize>>,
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

/// Verifies all constraints on touched rows and checks that no remaining child
/// row references a deleted/changed parent key.
pub(crate) fn paged_check_constraints<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    done: &PagedDone,
) -> Result<(), FerrousDBError> {
    // Merge written rows & columns per table.
    let mut by_table: BTreeMap<&str, (BTreeSet<RowId>, BTreeSet<usize>)> = BTreeMap::new();
    for w in &done.written {
        let entry = by_table.entry(&w.table).or_default();
        entry.0.extend(&w.row_ids);
        entry.1.extend(&w.columns);
    }

    // The rows that were only added are as they were written: nothing of
    // theirs is computed when they are read.
    let fresh = match (&done.fresh, done.written.as_slice()) {
        (Some(rows), [_]) => Some(rows.as_slice()),
        _ => None,
    };
    for (table_name, (rid_set, written_cols)) in by_table {
        let Some(table) = catalog.tables.get(table_name) else {
            continue;
        };
        let read;
        let rows: &[Row] = match fresh.filter(|_| !table.has_virtual()) {
            Some(rows) => rows,
            None => {
                let mut rows = Vec::with_capacity(rid_set.len());
                for rid in rid_set {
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

        check_columns(reader, catalog, table, rows, Some(&written_cols))?;

        // 2. Table constraints.
        for tc in &table.constraints {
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
            if imeta.table_name != table_name || !imeta.unique {
                continue;
            }
            let idx_reader = crate::core::index::Reader::of_keys(
                &imeta.keys,
                imeta.condition.as_deref(),
                empty_table,
            )?;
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
        let empty_table = catalog.tables[name].empty_table();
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
                &[upd.row],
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
            let m = paged_delete_rows(tx, catalog, name, &table_edits.deletes, done).map_err(
                |error| EditError {
                    table: Some(name.to_string()),
                    row: None,
                    error,
                },
            )?;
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
