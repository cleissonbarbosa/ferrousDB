//! What a statement does to rows.
//!
//! A statement is made in steps, each of which can be undone (see
//! [`Attempt`]). First come the changes it asks for, then those of the rows
//! whose foreign keys follow the keys that were changed, then the constraints
//! are checked on the rows as all of that leaves them, and in the end the
//! triggers are fired, whose statements are made in the same way.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use crate::core::{
    constraints::{self, references_to},
    error_handling::FerrousDBError,
    generated::{Changed, Generated},
    index::{Index, Reader},
    row::{DataType, Row},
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
    /// The id of the first row that was added to each table.
    added: HashMap<String, i64>,
    /// The values that rows had in columns that foreign keys point to, by
    /// table and column, and have no longer.
    lost: BTreeMap<(String, String), HashSet<DataType>>,
    /// What triggers are fired for.
    events: Vec<Event>,
    /// The same for the rows that were added, which are told last.
    added_events: Vec<Event>,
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
    pub(crate) fn finish(&mut self, mut done: Done) -> Result<(), FerrousDBError> {
        self.check(&done)?;
        if let Some(misplaced) = done.misplaced {
            return Err(misplaced);
        }
        done.events.append(&mut done.added_events);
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
        (done.added.entry(table_name.to_string())).or_insert(table.next_id);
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
            done.added_events.extend(events);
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
    /// so, without checking anything. Those that were given their key by this
    /// statement are left to [`Attempt::follow`]. Gives the keys that other rows
    /// may point to.
    pub(crate) fn take_rows(
        &mut self,
        rows: Vec<(&str, Vec<usize>)>,
        done: &mut Done,
    ) -> Result<Vec<Moved>, FerrousDBError> {
        let first: Vec<String> = rows.iter().map(|(table, _)| table.to_string()).collect();
        let mut doomed = doomed_with(&self.db.tables, rows, done);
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
        // The keys that this statement sent something to, and those of rows that
        // were deleted, where others may still follow them. Another row may come
        // to have one, so they are looked at when there is nothing else to
        // follow.
        let mut awaited: VecDeque<Moved> = VecDeque::new();
        for _ in 0..MAX_ROUNDS {
            while moved.is_empty() {
                let Some(one) = awaited.pop_front() else {
                    return Ok(());
                };
                (moved, _) = self.follow_round(&[one], true, done)?;
            }
            let (next, awaits) = self.follow_round(&moved, false, done)?;
            for (one, awaits) in moved.into_iter().zip(awaits) {
                // What was sent to a key is of the last row that had it.
                let same = |old: &&mut Moved| old.table == one.table && old.column == one.column;
                for old in awaited.iter_mut().filter(same) {
                    old.keys.retain(|key, _| !one.keys.contains_key(key));
                }
                if awaits || one.deleted {
                    awaited.push_back(one);
                }
            }
            moved = next;
        }
        Err(FerrousDBError::ConstraintViolation(format!(
            "FOREIGN KEY constraint failed: the changes are followed by others more than \
             {MAX_ROUNDS} times"
        )))
    }

    /// Changes the rows whose foreign keys follow the keys that were moved, all
    /// as they are before any of them is. Gives the keys that move with them,
    /// and whether each of `moved` has rows that wait until all is `settled`.
    fn follow_round(
        &mut self,
        moved: &[Moved],
        settled: bool,
        done: &mut Done,
    ) -> Result<(Vec<Moved>, Vec<bool>), FerrousDBError> {
        let mut doomed: Vec<(String, Vec<usize>)> = Vec::new();
        let mut changed: Vec<(String, usize, Vec<Following>)> = Vec::new();
        let mut awaits = vec![false; moved.len()];
        for (one, awaits) in moved.iter().zip(&mut awaits) {
            for follower in followers(&self.db.tables, one) {
                let table = self.db.table(&follower.table)?;
                let Some(at) = table.position(&follower.column) else {
                    continue;
                };
                let given = done.given(&follower.table, at);
                let rows = match settled {
                    true => self.that_were_sent(table, at, one, &follower, &given)?,
                    false => {
                        let (rows, some_wait) =
                            that_follow(table, at, one, &follower, &given, done);
                        *awaits |= some_wait;
                        rows
                    }
                };
                if rows.is_empty() {
                    continue;
                }
                if one.deleted && follower.action == Action::Cascade {
                    let positions = rows.into_iter().map(|(position, _)| position);
                    doomed.push((follower.table, positions.collect()));
                } else {
                    changed.push((follower.table, at, rows));
                }
            }
        }
        let mut next = Vec::new();
        for (n, (table_name, at, rows)) in changed.iter().enumerate() {
            // Of two that say what a column becomes, the first is taken, and
            // what is deleted is not changed before that.
            let first = changed[..n].iter();
            let first = first.filter(|(table, column, _)| table == table_name && column == at);
            let first: Vec<&Vec<Following>> = first.map(|(_, _, rows)| rows).collect();
            let goes = doomed.iter().filter(|(table, _)| table == table_name);
            let goes: Vec<&Vec<usize>> = goes.map(|(_, positions)| positions).collect();
            let is_left = |position: &usize| {
                let in_first = |rows: &&Vec<Following>| {
                    (rows.binary_search_by_key(position, |(position, _)| *position)).is_ok()
                };
                !first.iter().any(in_first)
                    && !goes.iter().any(|rows| rows.binary_search(position).is_ok())
            };
            let table = self.db.table(table_name)?;
            let generated = Generated::of(table)?;
            let computed = generated.following(&[*at], &[]);
            let mut positions = Vec::with_capacity(rows.len());
            let mut each = Vec::with_capacity(rows.len());
            for (position, new) in rows.iter().filter(|(position, _)| is_left(position)) {
                let row = &table.rows[*position];
                let mut values = vec![(*at, new.clone())];
                let mut made = Vec::with_capacity(computed.len());
                for one in &computed {
                    let changed = Changed { row, new: &values };
                    made.push((one.position(), one.value(changed)?));
                }
                values.append(&mut made);
                positions.push(*position);
                each.push(values);
            }
            if !positions.is_empty() {
                let new = NewValues::Each(each);
                next.extend(self.write_rows(table_name, &positions, &new, &[*at], done)?);
            }
        }
        if !doomed.is_empty() {
            let doomed = doomed
                .iter()
                .map(|(table, at)| (table.as_str(), at.clone()));
            next.extend(self.take_rows(doomed.collect(), done)?);
        }
        Ok((next, awaits))
    }

    /// The rows of a table among those that this statement `given` their key, at
    /// `at`, whose key is one of those that were moved and nothing has now. Where
    /// there is such a key, they are where they should be already.
    fn that_were_sent(
        &self,
        table: &Table,
        at: usize,
        moved: &Moved,
        follower: &Follower,
        given: &HashSet<i64>,
    ) -> Result<Vec<Following>, FerrousDBError> {
        let parent = self.db.table(&moved.table)?;
        let mut positions: Vec<usize> = (given.iter())
            .filter_map(|id| table.row_with_id(*id))
            .collect();
        positions.sort_unstable();
        let rows = positions.into_iter().filter_map(|position| {
            let key = table.rows[position].get(at)?;
            let new = moved.keys.get(key)?;
            let gone = !has_key(parent, &moved.column, key);
            gone.then(|| (position, follower.new_key(new)))
        });
        Ok(rows.collect())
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

    /// The rows that a table had which were given a value in a column so far.
    fn given(&self, table: &str, column: usize) -> HashSet<i64> {
        let written = self.written.iter().chain(&self.checked_apart);
        let written = written.filter(|one| one.table == table && one.columns.contains(&column));
        let ids = written.flat_map(|one| one.ids.iter().copied());
        match self.added.get(table) {
            Some(first) => ids.filter(|id| id < first).collect(),
            None => ids.collect(),
        }
    }

    /// Whether a row of a table was added.
    fn is_new(&self, table: &str, row: &Row) -> bool {
        self.added.get(table).is_some_and(|first| row.id >= *first)
    }

    /// It without what there is to check, for whoever did.
    pub(crate) fn checked(self) -> Self {
        Done {
            events: self.events,
            added_events: self.added_events,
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

/// Where a row is that follows a key, and what its foreign key becomes.
type Following = (usize, Option<DataType>);

/// A foreign key that follows the key it points to.
struct Follower {
    table: String,
    column: String,
    /// Never [`Action::Refuse`].
    action: Action,
}

impl Follower {
    /// What it becomes where the key it had is `new` now.
    fn new_key(&self, new: &Option<DataType>) -> Option<DataType> {
        new.clone().filter(|_| self.action == Action::Cascade)
    }
}

/// The rows of a table whose foreign key, at `at`, was one of the keys that were
/// moved, also when another row has that key now, and whether some have to wait:
/// those that were `given` it by this statement, or followed another to it, are
/// looked at when it is known who has it. Rows that this statement added follow
/// nothing: they never had another key.
fn that_follow(
    table: &Table,
    at: usize,
    moved: &Moved,
    follower: &Follower,
    given: &HashSet<i64>,
    done: &Done,
) -> (Vec<Following>, bool) {
    // The others went with the rows they pointed to.
    let went = moved.deleted && follower.action == Action::Cascade;
    let mut some_wait = false;
    let mut rows = Vec::new();
    if went && given.is_empty() {
        return (rows, some_wait);
    }
    for (position, row) in table.rows.iter().enumerate() {
        let new = row.get(at).and_then(|key| moved.keys.get(key));
        let Some(new) = new.filter(|_| !done.is_new(&table.name, row)) else {
            continue;
        };
        if !given.is_empty() && given.contains(&row.id) {
            some_wait = true;
        } else if !went {
            rows.push((position, follower.new_key(new)));
        }
    }
    (rows, some_wait)
}

/// The foreign keys that follow the keys that were moved.
fn followers(tables: &HashMap<String, Table>, moved: &Moved) -> Vec<Follower> {
    let mut followers: Vec<Follower> = references_to(tables, &moved.table)
        .filter(|(_, key)| key.to.column == moved.column)
        .filter_map(|(child, key)| {
            let action = match moved.deleted {
                true => key.to.on_delete,
                false => key.to.on_update,
            };
            (action != Action::Refuse).then(|| Follower {
                table: child.name.clone(),
                column: key.column.to_string(),
                action,
            })
        })
        .collect();
    // Always in the same order.
    let order = |one: &Follower| {
        let sets_null = one.action == Action::SetNull;
        (one.table.clone(), one.column.clone(), sets_null)
    };
    followers.sort_by_cached_key(order);
    followers.dedup_by_key(|one| order(one));
    followers
}

/// Rows to delete, by table and position, with those whose foreign keys say
/// that they go with them, but for those that this statement gave their key or
/// added.
fn doomed_with(
    tables: &HashMap<String, Table>,
    rows: Vec<(&str, Vec<usize>)>,
    done: &Done,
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
    // the rows that this statement gave their key in it, and the table and the
    // column of the foreign key.
    type Cascade<'a> = (usize, HashSet<i64>, &'a Table, &'a str);
    let mut cascades: HashMap<&str, Vec<Cascade>> = HashMap::new();
    while let Some((name, position)) = pending.pop() {
        let Some(table) = tables.get(name) else {
            continue;
        };
        let cascades = cascades.entry(name).or_insert_with(|| {
            let keys = references_to(tables, name);
            let keys = keys.filter(|(_, key)| key.to.on_delete == Action::Cascade);
            let keys = keys.filter_map(|(child, key)| {
                let at = table.position(&key.to.column)?;
                Some((at, done.given(name, at), child, key.column))
            });
            keys.collect()
        });
        for (at, given, child, column) in cascades.iter() {
            let row = &table.rows[position];
            // What has a key that the row was given pointed to another row.
            let Some(value) = row.get(*at).filter(|_| !given.contains(&row.id)) else {
                continue;
            };
            let found = found.entry((&child.name, column)).or_insert_with(|| {
                let mut found: Found = HashMap::new();
                let Some(at) = child.position(column) else {
                    return found;
                };
                let given = done.given(&child.name, at);
                for (position, row) in child.rows.iter().enumerate() {
                    if given.contains(&row.id) || done.is_new(&child.name, row) {
                        continue;
                    }
                    if let Some(value) = row.get(at) {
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
