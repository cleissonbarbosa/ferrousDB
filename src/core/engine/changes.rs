//! What a statement does to rows.
//!
//! A statement is made in steps, each of which can be undone (see
//! [`Attempt`]). First come the changes it asks for, then those of the rows
//! whose foreign keys follow the keys that were changed, then the constraints
//! are checked on the rows as all of that leaves them, and in the end the
//! triggers are fired, whose statements are made in the same way.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::core::{
    constraints::{self, references_to},
    error_handling::FerrousDBError,
    generated::{Changed, Generated},
    index::{Index, Reader},
    row::DataType,
    table::{Action, Table},
    trigger::Event,
    undo::{Attempt, Scope},
};

/// Rows an UPDATE moves one by one in an index. Moving a row costs as much as
/// the number of rows with the same value, so for more rows than these the
/// index is built again, which costs less than the UPDATE has already spent
/// on looking for them.
const MAX_INDEX_MOVES: usize = 64;

/// Times that foreign keys can follow the changes of one another. It takes as
/// many tables, each pointing to the one before, to need them.
const MAX_ROUNDS: usize = 100;

/// New values of a row, each with the position of its column.
pub(crate) type RowValues = Vec<(usize, Option<DataType>)>;

/// What an UPDATE writes.
pub(crate) enum NewValues {
    /// The same for all the rows.
    Same(RowValues),
    /// Those of each row.
    Each(Vec<RowValues>),
}

impl NewValues {
    /// Those of the row that is the `n`th to be written.
    fn of(&self, n: usize) -> &[(usize, Option<DataType>)] {
        match self {
            NewValues::Same(values) => values,
            NewValues::Each(rows) => &rows[n],
        }
    }

    /// Where the columns that they are for are, and whether any of the values
    /// is not NULL.
    fn columns(&self) -> BTreeMap<usize, bool> {
        let mut columns = BTreeMap::new();
        let rows = match self {
            NewValues::Same(values) => std::slice::from_ref(values),
            NewValues::Each(rows) => rows.as_slice(),
        };
        for (column, value) in rows.iter().flatten() {
            *columns.entry(*column).or_default() |= value.is_some();
        }
        columns
    }
}

/// The rows that an UPDATE changes.
pub(crate) struct PlannedUpdate {
    /// Where they are, in ascending order.
    pub(crate) positions: Vec<usize>,
    pub(crate) new: NewValues,
    /// Where the columns that the statement names are.
    pub(crate) set: Vec<usize>,
}

/// What a statement did to the rows, for what comes after that.
#[derive(Default)]
pub(crate) struct Done {
    written: Vec<Written>,
    /// Those that whoever wrote them checks in another way.
    checked_apart: Vec<Written>,
    /// The values that rows had in columns that foreign keys point to, by
    /// table and column, and have no longer.
    lost: BTreeMap<(String, String), HashSet<DataType>>,
    /// What triggers are fired for.
    events: Vec<Event>,
    /// Why a row has no place in an index. What is wrong with the row itself is
    /// told before that.
    misplaced: Option<FerrousDBError>,
}

/// Rows that were added or changed, by their ids.
struct Written {
    table: String,
    ids: Vec<i64>,
    /// Where the columns that were given a value in them are.
    columns: Vec<usize>,
}

/// The values that a column that foreign keys point to had in some rows, and
/// what they have now. Those that were deleted have nothing.
pub(crate) struct Moved {
    table: String,
    column: String,
    deleted: bool,
    keys: HashMap<DataType, Option<DataType>>,
}

impl Attempt<'_> {
    /// Inserts rows of values in the order of the schema. Returns how many
    /// they are.
    pub(crate) fn insert(
        &mut self,
        table: &str,
        rows: Vec<Vec<Option<DataType>>>,
    ) -> Result<usize, FerrousDBError> {
        let count = rows.len();
        let mut done = Done::default();
        self.add_rows(table, rows, &mut done)?;
        self.finish(done)?;
        Ok(count)
    }

    /// Writes new values to rows. Returns how many they are.
    pub(crate) fn update(
        &mut self,
        table: &str,
        planned: &PlannedUpdate,
    ) -> Result<usize, FerrousDBError> {
        let PlannedUpdate {
            positions,
            new,
            set,
        } = planned;
        let mut done = Done::default();
        let moved = self.write_rows(table, positions, new, set, &mut done)?;
        self.follow(moved, &mut done)?;
        self.finish(done)?;
        Ok(positions.len())
    }

    /// Deletes the rows at some positions, in ascending order.
    pub(crate) fn delete(
        &mut self,
        table: &str,
        positions: Vec<usize>,
    ) -> Result<usize, FerrousDBError> {
        let count = positions.len();
        let mut done = Done::default();
        let moved = self.take_rows(vec![(table, positions)], &mut done)?;
        self.follow(moved, &mut done)?;
        self.finish(done)?;
        Ok(count)
    }

    /// Checks the rows as they were left, and fires the triggers.
    pub(crate) fn finish(&mut self, done: Done) -> Result<(), FerrousDBError> {
        self.check(&done)?;
        if let Some(misplaced) = done.misplaced {
            return Err(misplaced);
        }
        self.fire(done.events)
    }

    /// Adds rows at the end of a table, without checking anything.
    pub(crate) fn add_rows(
        &mut self,
        table_name: &str,
        rows: Vec<Vec<Option<DataType>>>,
        done: &mut Done,
    ) -> Result<(), FerrousDBError> {
        self.about_to_change(Scope::NewRows(table_name));
        let fires = self.db.has_triggers_on_insert(table_name);
        let table = (self.db.tables.get_mut(table_name)).ok_or_else(|| not_found(table_name))?;
        let first = table.rows.len();
        for row in rows {
            table.add_row(row)?;
        }
        let added = &table.rows[first..];
        for (name, index) in &mut self.db.indexes {
            if index.table_name() != table_name {
                continue;
            }
            // One that is on nothing is told when the integrity is checked.
            let Ok(reader) = Reader::of(index, table) else {
                continue;
            };
            for (n, row) in added.iter().enumerate() {
                if let Some(place) = done.placed(name, reader.place(row)).flatten() {
                    index.add(place, first + n);
                }
            }
        }
        let has_value = |at: usize| added.iter().any(|row| row.get(at).is_some());
        done.written.push(Written {
            table: table_name.to_string(),
            ids: added.iter().map(|row| row.id).collect(),
            // The columns that any of the rows has a value in.
            columns: (0..table.schema.len())
                .filter(|at| has_value(*at))
                .collect(),
        });
        if fires {
            let events = added.iter().map(|row| Event::insert(table_name, row));
            done.events.extend(events);
        }
        Ok(())
    }

    /// Writes new values to rows, as a [`PlannedUpdate`] says, without checking
    /// anything. Gives the keys that other rows may point to.
    pub(crate) fn write_rows(
        &mut self,
        table_name: &str,
        positions: &[usize],
        new: &NewValues,
        set: &[usize],
        done: &mut Done,
    ) -> Result<Vec<Moved>, FerrousDBError> {
        self.about_to_change(Scope::Rows(table_name, positions));
        let columns = new.columns();
        let written: Vec<usize> = columns.keys().copied().collect();
        let fires = self.db.has_triggers_on_update(table_name, set);
        let mut moved = self.keys_of(table_name, Some(&written), false);
        let table = (self.db.tables.get_mut(table_name)).ok_or_else(|| not_found(table_name))?;
        let mut indexes: Vec<(&String, &mut Index, Reader)> = (self.db.indexes.iter_mut())
            .filter(|(_, index)| index.table_name() == table_name)
            .filter_map(|(name, index)| {
                let reader = Reader::of(index, table).ok()?;
                reader.is_on(&written).then_some((name, index, reader))
            })
            .collect();
        let one_by_one = positions.len() <= MAX_INDEX_MOVES;
        // A key has a row or two for each value, so its rows are always moved
        // one by one.
        let keys = table.keys.moving(&written);
        for (n, &position) in positions.iter().enumerate() {
            let row = &mut table.rows[position];
            let values = new.of(n);
            let in_keys = table.keys.places(&keys, row);
            for (column, keys) in &mut moved {
                let value = values.iter().find(|(at, _)| at == column);
                if let (Some((_, value)), Some(old)) = (value, row.get(*column)) {
                    if value.as_ref() != Some(old) {
                        keys.keys.insert(old.clone(), value.clone());
                    }
                }
            }
            let mut places = Vec::new();
            if one_by_one {
                // A row that has no place in an index is not in it.
                let of = |reader: &Reader| reader.place(row).ok().flatten();
                places.extend(indexes.iter().map(|(_, _, reader)| of(reader)));
            }
            let old = fires.then(|| row.clone());
            row.values.resize(table.schema.len(), None);
            for (column, value) in values {
                row.values[*column].clone_from(value);
            }
            for ((name, index, reader), old) in indexes.iter_mut().zip(places) {
                let new = done.placed(name, reader.place(row)).flatten();
                index.move_row(old, new, position);
            }
            table.keys.moved(&keys, in_keys, row, position);
            if let Some(old) = old {
                done.events.push(Event::update(table_name, old, row, set));
            }
        }
        if !one_by_one {
            for (name, index, _) in indexes {
                done.placed(name, index.try_rebuild(table));
            }
        }
        let with_value = columns.into_iter().filter(|(_, has_value)| *has_value);
        let with_value = with_value.map(|(column, _)| column);
        done.written.push(Written {
            table: table_name.to_string(),
            ids: positions.iter().map(|at| table.rows[*at].id).collect(),
            columns: with_value.collect(),
        });
        Ok(done.lose(moved))
    }

    /// Deletes rows of some tables, and with them those whose foreign keys say
    /// so, without checking anything. Gives the keys that other rows may point
    /// to.
    pub(crate) fn take_rows(
        &mut self,
        rows: Vec<(&str, Vec<usize>)>,
        done: &mut Done,
    ) -> Result<Vec<Moved>, FerrousDBError> {
        let first: Vec<String> = rows.iter().map(|(table, _)| table.to_string()).collect();
        let mut doomed = doomed_with(&self.db.tables, rows);
        let mut moved = Vec::new();
        // Those that were asked for, and then those that go with them.
        for name in &first {
            if let Some(positions) = doomed.remove(name) {
                moved.extend(self.take_rows_of(name, positions, done)?);
            }
        }
        for (name, positions) in doomed {
            moved.extend(self.take_rows_of(&name, positions, done)?);
        }
        Ok(moved)
    }

    fn take_rows_of(
        &mut self,
        table_name: &str,
        positions: BTreeSet<usize>,
        done: &mut Done,
    ) -> Result<Vec<Moved>, FerrousDBError> {
        let positions: Vec<usize> = positions.into_iter().collect();
        self.about_to_change(Scope::Rows(table_name, &positions));
        let fires = self.db.has_triggers_on_delete(table_name);
        let mut moved = self.keys_of(table_name, None, true);
        let table = (self.db.tables.get_mut(table_name)).ok_or_else(|| not_found(table_name))?;
        for &position in &positions {
            let row = &table.rows[position];
            for (column, keys) in &mut moved {
                if let Some(old) = row.get(*column) {
                    keys.keys.insert(old.clone(), None);
                }
            }
            if fires {
                done.events.push(Event::delete(table_name, row));
            }
        }
        let mut position = 0;
        let mut next = positions.iter().copied().peekable();
        table.rows.retain(|_| {
            let keep = next.next_if_eq(&position).is_none();
            position += 1;
            keep
        });
        table.keys.deleted(&positions);
        for index in self.db.indexes.values_mut() {
            if index.table_name() == table_name {
                index.rows_deleted(&positions);
            }
        }
        Ok(done.lose(moved))
    }

    /// The columns of a table that foreign keys point to, with no keys yet.
    /// Only those among `written`, if that is given.
    fn keys_of(
        &self,
        table_name: &str,
        written: Option<&[usize]>,
        deleted: bool,
    ) -> Vec<(usize, Moved)> {
        let Some(table) = self.db.tables.get(table_name) else {
            return Vec::new();
        };
        let mut columns: Vec<(usize, &str)> = references_to(&self.db.tables, table_name)
            .filter_map(|(_, key)| Some((table.position(&key.to.column)?, key.to.column.as_str())))
            .filter(|(at, _)| written.is_none_or(|written| written.contains(at)))
            .collect();
        columns.sort_unstable();
        columns.dedup();
        let keys = columns.into_iter().map(|(at, column)| {
            let keys = Moved {
                table: table_name.to_string(),
                column: column.to_string(),
                deleted,
                keys: HashMap::new(),
            };
            (at, keys)
        });
        keys.collect()
    }

    /// Changes the rows whose foreign keys follow the keys that were moved, and
    /// those that follow these.
    pub(crate) fn follow(
        &mut self,
        mut moved: Vec<Moved>,
        done: &mut Done,
    ) -> Result<(), FerrousDBError> {
        for _ in 0..MAX_ROUNDS {
            moved.retain(|one| !one.keys.is_empty());
            if moved.is_empty() {
                return Ok(());
            }
            let mut next = Vec::new();
            for one in &moved {
                for (table, column, sets_null) in followers(&self.db.tables, one) {
                    next.extend(self.follow_one(&table, &column, one, sets_null, done)?);
                }
            }
            moved = next;
        }
        Err(FerrousDBError::ConstraintViolation(format!(
            "FOREIGN KEY constraint failed: the changes are followed by others more than \
             {MAX_ROUNDS} times"
        )))
    }

    /// Changes the rows of a table whose foreign key in `column` was one of the
    /// keys that were moved, also when another row has that key now. One that
    /// was given its key by this statement, or followed another to it, is where
    /// it should be already if there is such a key.
    fn follow_one(
        &mut self,
        table_name: &str,
        column: &str,
        moved: &Moved,
        sets_null: bool,
        done: &mut Done,
    ) -> Result<Vec<Moved>, FerrousDBError> {
        let table = self.db.table(table_name)?;
        let Some(at) = table.position(column) else {
            return Ok(Vec::new());
        };
        let generated = Generated::of(table)?;
        let computed = generated.following(&[at], &[]);
        let given = done.given(table_name, at);
        let parent = self.db.table(&moved.table)?;
        let mut positions = Vec::new();
        let mut rows = Vec::new();
        for (position, row) in table.rows.iter().enumerate() {
            let Some(old) = row.get(at) else {
                continue;
            };
            let Some(new) = moved.keys.get(old) else {
                continue;
            };
            if given.contains(&row.id) && has_key(parent, &moved.column, old) {
                continue;
            }
            let mut values = vec![(at, new.clone().filter(|_| !sets_null))];
            let mut made = Vec::with_capacity(computed.len());
            for one in &computed {
                let changed = Changed { row, new: &values };
                made.push((one.position(), one.value(changed)?));
            }
            values.append(&mut made);
            positions.push(position);
            rows.push(values);
        }
        if positions.is_empty() {
            return Ok(Vec::new());
        }
        let new = NewValues::Each(rows);
        self.write_rows(table_name, &positions, &new, &[at], done)
    }

    /// Checks the rows that were added and changed, and those that point to
    /// keys that are no longer there.
    fn check(&self, done: &Done) -> Result<(), FerrousDBError> {
        self.check_each(done, &mut |_| {})
    }

    /// The same, telling `about` which table is looked at.
    pub(crate) fn check_each(
        &self,
        done: &Done,
        about: &mut dyn FnMut(&str),
    ) -> Result<(), FerrousDBError> {
        let tables = &self.db.tables;
        for written in &done.written {
            about(&written.table);
            let table = self.db.table(&written.table)?;
            // What came after may have deleted some.
            let positions = (written.ids.iter()).filter_map(|id| table.row_with_id(*id));
            let positions: Vec<usize> = positions.collect();
            let name = |at: &usize| table.schema[*at].name.as_str();
            let columns = written.columns.iter().map(name).collect();
            constraints::check_rows(tables, &written.table, &positions, &columns)?;
            constraints::check_unique_indexes(table, &self.db.indexes, &positions)?;
        }
        for ((table, column), keys) in &done.lost {
            about(table);
            constraints::check_lost(tables, &self.db.indexes, table, column, keys)?;
        }
        Ok(())
    }
}

impl Done {
    /// Keeps the keys that were moved, to be checked in the end.
    fn lose(&mut self, moved: Vec<(usize, Moved)>) -> Vec<Moved> {
        let mut kept = Vec::with_capacity(moved.len());
        for (_, one) in moved {
            if !one.keys.is_empty() {
                let of = (one.table.clone(), one.column.clone());
                let lost = self.lost.entry(of).or_default();
                lost.extend(one.keys.keys().cloned());
                kept.push(one);
            }
        }
        kept
    }

    /// Leaves the last rows that were written to whoever checks them in
    /// another way.
    pub(crate) fn forget_last_written(&mut self) {
        self.checked_apart.extend(self.written.pop());
    }

    /// The rows of a table that were given a value in a column so far.
    fn given(&self, table: &str, column: usize) -> HashSet<i64> {
        let written = self.written.iter().chain(&self.checked_apart);
        let written = written.filter(|one| one.table == table && one.columns.contains(&column));
        written.flat_map(|one| one.ids.iter().copied()).collect()
    }

    /// It without what there is to check, for whoever did.
    pub(crate) fn checked(self) -> Self {
        Done {
            events: self.events,
            misplaced: self.misplaced,
            ..Done::default()
        }
    }

    /// What an index said of a row. Keeps the reason, for when the rows have
    /// been checked, if it said that the row has no place in it.
    fn placed<T>(&mut self, index: &str, place: Result<T, FerrousDBError>) -> Option<T> {
        match placed(index, place) {
            Ok(place) => Some(place),
            Err(err) => {
                self.misplaced.get_or_insert(err);
                None
            }
        }
    }
}

/// Whether a row has `value` in a column that foreign keys point to.
fn has_key(table: &Table, column: &str, value: &DataType) -> bool {
    let Some(at) = table.position(column) else {
        return false;
    };
    match table.keys.on(&table.schema, &[at]) {
        Some(key) => table.has_at(key.find(value), at, value),
        None => table.rows.iter().any(|row| row.get(at) == Some(value)),
    }
}

/// The foreign keys that follow the keys that were moved: their table, their
/// column, and whether they become NULL.
fn followers(tables: &HashMap<String, Table>, moved: &Moved) -> Vec<(String, String, bool)> {
    let mut followers: Vec<(String, String, bool)> = references_to(tables, &moved.table)
        .filter(|(_, key)| key.to.column == moved.column)
        .filter_map(|(child, key)| {
            let action = match moved.deleted {
                true => key.to.on_delete,
                false => key.to.on_update,
            };
            let sets_null = match action {
                Action::Refuse => return None,
                // The rows went with those they pointed to.
                Action::Cascade if moved.deleted => return None,
                Action::Cascade => false,
                Action::SetNull => true,
            };
            Some((child.name.clone(), key.column.to_string(), sets_null))
        })
        .collect();
    // Always in the same order.
    followers.sort_unstable();
    followers.dedup();
    followers
}

/// Rows to delete, by table and position, with those whose foreign keys say
/// that they go with them.
fn doomed_with(
    tables: &HashMap<String, Table>,
    rows: Vec<(&str, Vec<usize>)>,
) -> BTreeMap<String, BTreeSet<usize>> {
    let mut doomed: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    let mut pending: Vec<(&str, usize)> = Vec::new();
    for (name, positions) in rows {
        // The name that is kept lives as long as the tables.
        if let Some((name, _)) = tables.get_key_value(name) {
            pending.extend(positions.iter().map(|position| (name.as_str(), *position)));
        }
        doomed
            .entry(name.to_string())
            .or_default()
            .extend(positions);
    }
    // Where the rows with each key are, for each foreign key that was asked.
    type Found<'a> = HashMap<&'a DataType, Vec<usize>>;
    let mut found: HashMap<(&str, &str), Found> = HashMap::new();
    // What points to a table and goes with it: the column that is pointed to,
    // and the table and the column of the foreign key.
    let mut cascades: HashMap<&str, Vec<(usize, &Table, &str)>> = HashMap::new();
    while let Some((name, position)) = pending.pop() {
        let Some(table) = tables.get(name) else {
            continue;
        };
        let cascades = cascades.entry(name).or_insert_with(|| {
            let keys = references_to(tables, name);
            let keys = keys.filter(|(_, key)| key.to.on_delete == Action::Cascade);
            let keys = keys.filter_map(|(child, key)| {
                Some((table.position(&key.to.column)?, child, key.column))
            });
            keys.collect()
        });
        for (at, child, column) in cascades.iter() {
            let Some(value) = table.rows[position].get(*at) else {
                continue;
            };
            let found = found.entry((&child.name, column)).or_insert_with(|| {
                let mut found: Found = HashMap::new();
                let at = child.position(column);
                for (position, row) in child.rows.iter().enumerate() {
                    if let Some(value) = at.and_then(|at| row.get(at)) {
                        found.entry(value).or_default().push(position);
                    }
                }
                found
            });
            for &position in found.get(value).into_iter().flatten() {
                let of_child = doomed.entry(child.name.clone()).or_default();
                if of_child.insert(position) {
                    pending.push((&child.name, position));
                }
            }
        }
    }
    doomed
}

/// What an index said of a row, with the name of the index if it said that the
/// row has no place in it.
pub(crate) fn placed<T>(
    index: &str,
    place: Result<T, FerrousDBError>,
) -> Result<T, FerrousDBError> {
    place.map_err(|err| {
        let reason = match err {
            FerrousDBError::Evaluation(reason) => reason,
            other => other.to_string(),
        };
        FerrousDBError::Evaluation(format!("Index '{index}' has no place for a row: {reason}"))
    })
}

fn not_found(table: &str) -> FerrousDBError {
    FerrousDBError::TableNotFound(table.to_string())
}
