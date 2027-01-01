//! Indexes: where the rows of a table are, by what they have in some columns.
//!
//! An index has one key or more. A key is a column or an expression, and may
//! go from the highest value to the lowest. With a condition, the index is
//! only of the rows that it is true for.
//!
//! Expressions and conditions are kept as SQL text. Whatever changes rows
//! reads them against the table once, as a [`Reader`], and asks it where each
//! row goes.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap},
    ops::{Bound, RangeBounds},
};

use crate::core::{
    condition::{self, Condition},
    constraints::not_the_same,
    error_handling::FerrousDBError,
    generated,
    names::sql_name,
    row::{Row, Slot},
    scalar::{Column, Scalar},
};
use crate::{DataType, Table};

/// Finds the rows of a table by what they have in one column or more.
///
/// Rows are known by their position in the table. With a single key, a row
/// that has no value for it is not in the index; with several, it is. Nor are
/// those that the condition of the index is not true for. So what the index
/// lists can be fewer rows than the table has.
#[derive(Debug, Clone, PartialEq)]
pub struct Index {
    table_name: String,
    keys: Vec<IndexKey>,
    /// The rows it is of, as SQL. All of them without it.
    condition: Option<String>,
    index_type: IndexType,
    /// Whether no two rows may have the same in it.
    unique: bool,
    /// The rows holding each value: never an empty list, always in ascending
    /// order and without repeats.
    entries: Entries,
    /// How many rows it has.
    rows: usize,
}

/// What the rows are in the order of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexKey {
    pub on: IndexedValue,
    /// Whether the highest value comes first.
    pub descending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexedValue {
    Column(String),
    /// An expression on the columns of the row, as SQL.
    Expression(String),
}

#[derive(Debug, Clone, PartialEq)]
enum Entries {
    /// Of one key, in ascending order.
    One(BTreeMap<DataType, Vec<usize>>),
    Several(BTreeMap<Vec<Field>, Vec<usize>>),
}

/// One of several values, in the order of its key. NULL is lower than any
/// other.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Field {
    Ascending(Option<DataType>),
    Descending(Reverse<Option<DataType>>),
}

/// Where a row is in an index.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Place {
    One(DataType),
    Several(Vec<Field>),
}

/// What an index is asked to answer.
///
/// Both kinds are kept as an ordered map. A hash index still refuses the
/// questions about order, so that nothing comes to depend on an order it does
/// not promise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexType {
    /// Equality, ranges and ordered iteration.
    BTree,
    /// Equality only.
    Hash,
}

impl IndexKey {
    /// A column, in ascending order.
    pub fn column(name: impl Into<String>) -> Self {
        IndexKey {
            on: IndexedValue::Column(name.into()),
            descending: false,
        }
    }

    /// The key as it has to be written in a `CREATE INDEX`.
    pub fn to_sql(&self) -> String {
        let on = match &self.on {
            IndexedValue::Column(name) => sql_name(name),
            // Only a call can do without brackets.
            IndexedValue::Expression(text) => match Scalar::read(text) {
                Ok(Scalar::Call(..)) => text.clone(),
                _ => format!("({text})"),
            },
        };
        match self.descending {
            true => on + " DESC",
            false => on,
        }
    }
}

impl Index {
    /// An index on one column, of all the rows.
    pub fn new(table_name: String, column_name: String, index_type: IndexType) -> Self {
        let keys = vec![IndexKey::column(column_name)];
        Index::on(table_name, keys, None, index_type)
    }

    /// An index on some keys, of the rows that a condition is true for or,
    /// without one, of them all.
    pub fn on(
        table_name: String,
        keys: Vec<IndexKey>,
        condition: Option<String>,
        index_type: IndexType,
    ) -> Self {
        Index {
            entries: match keys.as_slice() {
                [_] => Entries::One(BTreeMap::new()),
                _ => Entries::Several(BTreeMap::new()),
            },
            table_name,
            keys,
            condition,
            index_type,
            unique: false,
            rows: 0,
        }
    }

    /// The index as one in which no two rows may have the same. A row that has
    /// NULL in one of the keys is like no other.
    ///
    /// It is what a statement checks of the rows it adds and changes. Putting
    /// rows in the index with [`Index::insert`] or [`Index::rebuild`] does not.
    pub fn unique(mut self) -> Self {
        self.unique = true;
        self
    }

    /// The index without any rows.
    pub fn emptied(&self) -> Self {
        Index {
            unique: self.unique,
            ..Index::on(
                self.table_name.clone(),
                self.keys.clone(),
                self.condition.clone(),
                self.index_type,
            )
        }
    }

    /// Adds a row to an index on one key. Rows added in ascending order, as
    /// new rows are, cost O(log values).
    pub fn insert(&mut self, value: DataType, row_index: usize) {
        self.add(Place::One(value), row_index);
    }

    /// The rows holding `value`, in ascending order, if the index is on one
    /// key.
    pub fn find(&self, value: &DataType) -> Option<&Vec<usize>> {
        match &self.entries {
            Entries::One(entries) => entries.get(value),
            Entries::Several(_) => None,
        }
    }

    /// The rows holding `values`, one for each key, in ascending order. `None`
    /// among them is NULL.
    pub fn find_all(&self, values: &[Option<DataType>]) -> Option<&Vec<usize>> {
        match (&self.entries, values) {
            (Entries::One(entries), [value]) => entries.get(value.as_ref()?),
            (Entries::Several(entries), values) if values.len() == self.keys.len() => {
                let fields = self.keys.iter().zip(values.iter().cloned());
                let fields: Vec<Field> = fields.map(|(key, value)| Field::of(key, value)).collect();
                entries.get(&fields)
            }
            _ => None,
        }
    }

    /// The rows at a place, in ascending order.
    pub(crate) fn rows_at(&self, place: &Place) -> &[usize] {
        let rows = match (&self.entries, place) {
            (Entries::One(entries), Place::One(value)) => entries.get(value),
            (Entries::Several(entries), Place::Several(fields)) => entries.get(fields),
            // A place is of the index it was asked for.
            _ => None,
        };
        rows.map_or(&[], Vec::as_slice)
    }

    /// The rows of each value that more than one has, in ascending order: what
    /// there is none of in a sound unique index.
    pub(crate) fn repeated(&self) -> impl Iterator<Item = &[usize]> {
        let (one, several) = match &self.entries {
            Entries::One(entries) => (Some(entries.values()), None),
            Entries::Several(entries) => {
                let whole = entries.iter().filter(|(fields, _)| !any_null(fields));
                (None, Some(whole.map(|(_, rows)| rows)))
            }
        };
        let rows = (one.into_iter().flatten()).chain(several.into_iter().flatten());
        rows.map(Vec::as_slice).filter(|rows| rows.len() > 1)
    }

    /// Takes a row out of an index on one key. The row is found in O(log
    /// rows), but the rows after it in the list of `value` then move down one
    /// place, so to take thousands of rows off one value a single
    /// [`Index::rebuild`] is much faster.
    pub fn remove(&mut self, value: &DataType, row_index: usize) {
        if let Entries::One(entries) = &mut self.entries {
            self.rows -= usize::from(take_row(entries, value, row_index));
        }
    }

    /// Moves a row from one value to another, at the cost of
    /// [`Index::remove`].
    pub fn update(&mut self, old_value: &DataType, new_value: DataType, row_index: usize) {
        if *old_value != new_value {
            self.remove(old_value, row_index);
        }
        self.insert(new_value, row_index);
    }

    pub(crate) fn add(&mut self, place: Place, row_index: usize) {
        let added = match (&mut self.entries, place) {
            (Entries::One(entries), Place::One(value)) => {
                add_row(entries.entry(value).or_default(), row_index)
            }
            (Entries::Several(entries), Place::Several(fields)) => {
                add_row(entries.entry(fields).or_default(), row_index)
            }
            // A place is of the index it was asked for.
            _ => false,
        };
        self.rows += usize::from(added);
    }

    pub(crate) fn take(&mut self, place: &Place, row_index: usize) {
        let taken = match (&mut self.entries, place) {
            (Entries::One(entries), Place::One(value)) => take_row(entries, value, row_index),
            (Entries::Several(entries), Place::Several(fields)) => {
                take_row(entries, fields, row_index)
            }
            _ => false,
        };
        self.rows -= usize::from(taken);
    }

    /// Moves a row from one place to another, at the cost of
    /// [`Index::remove`]. `None` is that of a row that is not in the index.
    pub(crate) fn move_row(&mut self, old: Option<Place>, new: Option<Place>, row_index: usize) {
        if old == new {
            return;
        }
        if let Some(old) = old {
            self.take(&old, row_index);
        }
        if let Some(new) = new {
            self.add(new, row_index);
        }
    }

    /// Takes out the rows at some positions, in ascending order, which were
    /// deleted. Those after them move up.
    pub(crate) fn rows_deleted(&mut self, deleted: &[usize]) {
        let mut left = 0;
        let mut keep = |rows: &mut Vec<usize>| {
            rows.retain_mut(|row| match deleted.binary_search(row) {
                Ok(_) => false,
                Err(before) => {
                    *row -= before;
                    true
                }
            });
            left += rows.len();
            !rows.is_empty()
        };
        match &mut self.entries {
            Entries::One(entries) => entries.retain(|_, rows| keep(rows)),
            Entries::Several(entries) => entries.retain(|_, rows| keep(rows)),
        }
        self.rows = left;
    }

    /// Makes room for rows that are put back at some positions, in ascending
    /// order, as they were before they were deleted. Those after them move
    /// down. The rows put back are not in it.
    pub(crate) fn rows_put_back(&mut self, positions: &[usize]) {
        // Where each would be among the rows that stayed.
        let among: Vec<usize> = positions.iter().enumerate().map(|(n, at)| at - n).collect();
        let shift = |rows: &mut Vec<usize>| {
            for row in rows {
                *row += among.partition_point(|at| at <= row);
            }
        };
        match &mut self.entries {
            Entries::One(entries) => entries.values_mut().for_each(shift),
            Entries::Several(entries) => entries.values_mut().for_each(shift),
        }
    }

    /// How many rows it has.
    pub(crate) fn len(&self) -> usize {
        self.rows
    }

    /// How many values its rows have.
    pub(crate) fn distinct(&self) -> usize {
        match &self.entries {
            Entries::One(entries) => entries.len(),
            Entries::Several(entries) => entries.len(),
        }
    }

    /// Name of the table the index belongs to.
    pub fn table_name(&self) -> &str {
        &self.table_name
    }

    /// Name of the column the index is on, if it is on one alone and of all
    /// the rows.
    pub fn column_name(&self) -> Option<&str> {
        match (self.keys.as_slice(), &self.condition) {
            ([key], None) => match &key.on {
                IndexedValue::Column(name) => Some(name),
                IndexedValue::Expression(_) => None,
            },
            _ => None,
        }
    }

    /// What the rows are in the order of.
    pub fn keys(&self) -> &[IndexKey] {
        &self.keys
    }

    /// The condition that is true for the rows it is of, if it is not of them
    /// all.
    pub fn condition(&self) -> Option<&str> {
        self.condition.as_deref()
    }

    /// Whether it answers about order or only about equality.
    pub fn index_type(&self) -> &IndexType {
        &self.index_type
    }

    /// Whether no two rows may have the same in it.
    pub fn is_unique(&self) -> bool {
        self.unique
    }

    /// What it is on, as it is written in a `CREATE INDEX` after the name of
    /// the table: the keys and the condition.
    pub fn on_sql(&self) -> String {
        let keys: Vec<String> = self.keys.iter().map(IndexKey::to_sql).collect();
        let condition = match &self.condition {
            Some(condition) => format!(" WHERE {condition}"),
            None => String::new(),
        };
        format!("({}){condition}", keys.join(", "))
    }

    /// The statement that creates it under a name.
    pub fn to_sql(&self, name: &str) -> String {
        let method = match self.index_type {
            IndexType::BTree => "",
            IndexType::Hash => " USING HASH",
        };
        let unique = if self.unique { "UNIQUE " } else { "" };
        format!(
            "CREATE {unique}INDEX {} ON {}{method} {}",
            sql_name(name),
            sql_name(&self.table_name),
            self.on_sql()
        )
    }

    /// The columns it names, in its keys and in its condition.
    pub fn columns(&self) -> Vec<String> {
        let keys = self.keys.iter().flat_map(|key| match &key.on {
            IndexedValue::Column(name) => vec![name.clone()],
            IndexedValue::Expression(text) => generated::columns_in_expression(text),
        });
        let condition = self.condition.iter();
        let condition = condition.flat_map(|text| condition::columns_in_condition(text));
        let mut columns: Vec<String> = keys.chain(condition).collect();
        columns.sort_unstable();
        columns.dedup();
        columns
    }

    /// Follows the table and the columns it is on to other names. The rows do
    /// not change.
    pub(crate) fn rename(
        &mut self,
        table_name: &str,
        names: &HashMap<String, String>,
    ) -> Result<(), FerrousDBError> {
        self.table_name = table_name.to_string();
        for key in &mut self.keys {
            match &mut key.on {
                IndexedValue::Column(name) => {
                    if let Some(new) = names.get(name) {
                        name.clone_from(new);
                    }
                }
                IndexedValue::Expression(text) => {
                    *text = generated::rename_in_expression(text, names)?;
                }
            }
        }
        if let Some(text) = &mut self.condition {
            *text = condition::rename_in_condition(text, names)?;
        }
        Ok(())
    }

    /// Builds the entries again from the rows of `table`, for when rows
    /// changed position. There are none if it is on nothing that the table
    /// has.
    pub fn rebuild(&mut self, table: &Table) {
        // It is told when the integrity of the database is checked.
        let _ = self.try_rebuild(table);
    }

    /// The same, but fails if a row has no place in it, as when its expression
    /// has no value for the row. It has no rows then.
    pub(crate) fn try_rebuild(&mut self, table: &Table) -> Result<(), FerrousDBError> {
        self.clear();
        let reader = Reader::of(self, table)?;
        let filled = self.fill(&reader, table);
        if filled.is_err() {
            self.clear();
        }
        filled
    }

    fn clear(&mut self) {
        match &mut self.entries {
            Entries::One(entries) => entries.clear(),
            Entries::Several(entries) => entries.clear(),
        }
        self.rows = 0;
    }

    fn fill(&mut self, reader: &Reader, table: &Table) -> Result<(), FerrousDBError> {
        if let (Entries::One(entries), Some(column)) = (&mut self.entries, reader.only_column()) {
            for (row_index, row) in table.rows.iter().enumerate() {
                let Some(value) = row.get(column) else {
                    continue;
                };
                // Only the first row with a value needs a copy of it.
                let added = match entries.get_mut(value) {
                    Some(rows) => add_row(rows, row_index),
                    None => add_row(entries.entry(value.clone()).or_default(), row_index),
                };
                self.rows += usize::from(added);
            }
            return Ok(());
        }
        for (row_index, row) in table.rows.iter().enumerate() {
            if let Some(place) = reader.place(row)? {
                self.add(place, row_index);
            }
        }
        Ok(())
    }

    /// Makes its entries again of the places of some rows, in the order of
    /// the rows. All are made at once, which takes less time than adding the
    /// rows one by one when their values are many.
    pub(crate) fn fill_with(&mut self, places: impl Iterator<Item = (Place, usize)>) {
        match &mut self.entries {
            Entries::One(entries) => {
                let places = places.filter_map(|(place, row)| match place {
                    Place::One(value) => Some((value, row)),
                    Place::Several(_) => None,
                });
                *entries = grouped(places.collect());
                self.rows = entries.values().map(Vec::len).sum();
            }
            Entries::Several(entries) => {
                let places = places.filter_map(|(place, row)| match place {
                    Place::Several(fields) => Some((fields, row)),
                    Place::One(_) => None,
                });
                *entries = grouped(places.collect());
                self.rows = entries.values().map(Vec::len).sum();
            }
        }
    }

    /// Whether any row holds `value`: what UNIQUE asks of a new row.
    pub fn contains(&self, value: &DataType) -> bool {
        self.find(value).is_some()
    }

    /// Whether a row other than `row_index` holds `value`: what UNIQUE asks of
    /// a row that is changing, which may keep the value it has.
    pub fn contains_besides(&self, value: &DataType, row_index: usize) -> bool {
        self.find(value)
            .is_some_and(|rows| rows.iter().any(|&row| row != row_index))
    }

    /// The values within `bounds` and the rows holding each one, from the
    /// lowest value to the highest; `rev()` goes the other way. The rows of
    /// one value are in ascending order.
    ///
    /// Bounds that nothing can be within, as in `x > 5 AND x < 3`, give no
    /// values. An open end reaches into the types that sort after the bound's
    /// own, which a column never mixes.
    ///
    /// `None` if this is a hash index, or one on several keys.
    pub fn range(
        &self,
        bounds: impl RangeBounds<DataType>,
    ) -> Option<impl DoubleEndedIterator<Item = (&DataType, &[usize])>> {
        let entries = match &self.entries {
            Entries::One(entries) if self.index_type == IndexType::BTree => entries,
            _ => return None,
        };
        // `BTreeMap::range` panics on bounds that cross.
        let within = match (bounds.start_bound(), bounds.end_bound()) {
            (Bound::Included(start), Bound::Included(end)) if start > end => None,
            (Bound::Included(start), Bound::Excluded(end))
            | (Bound::Excluded(start), Bound::Included(end))
            | (Bound::Excluded(start), Bound::Excluded(end))
                if start >= end =>
            {
                None
            }
            limits => Some(entries.range::<DataType, _>(limits)),
        };
        Some(
            within
                .into_iter()
                .flatten()
                .map(|(value, rows)| (value, rows.as_slice())),
        )
    }

    /// Every value and the rows holding it, from the lowest value to the
    /// highest. See [`Index::range`].
    ///
    /// `None` if this is a hash index, or one on several keys.
    pub fn iter_ordered(&self) -> Option<impl DoubleEndedIterator<Item = (&DataType, &[usize])>> {
        self.range(..)
    }
}

impl Field {
    fn of(key: &IndexKey, value: Option<DataType>) -> Self {
        match key.descending {
            false => Field::Ascending(value),
            true => Field::Descending(Reverse(value)),
        }
    }

    fn is_null(&self) -> bool {
        match self {
            Field::Ascending(value) | Field::Descending(Reverse(value)) => value.is_none(),
        }
    }
}

fn any_null(fields: &[Field]) -> bool {
    fields.iter().any(Field::is_null)
}

impl Place {
    /// Whether NULL is in one of the keys, which makes the row like no other.
    /// One that has NULL in the only key is not in the index.
    pub(crate) fn has_null(&self) -> bool {
        match self {
            Place::One(_) => false,
            Place::Several(fields) => any_null(fields),
        }
    }
}

/// An index on a table, ready to tell where its rows go.
pub(crate) struct Reader {
    keys: Vec<(IndexKey, KeyReader)>,
    condition: Option<Condition>,
    /// Where the columns it names are.
    columns: Vec<usize>,
}

enum KeyReader {
    Column(usize),
    Expression(Scalar),
}

impl Reader {
    /// Reads what an index is on. Fails if the table does not have that.
    pub(crate) fn of(index: &Index, table: &Table) -> Result<Self, FerrousDBError> {
        Reader::of_keys(&index.keys, index.condition.as_deref(), table)
    }

    /// [`Reader::of`] an index of these keys and this `WHERE`.
    pub(crate) fn of_keys(
        index_keys: &[IndexKey],
        index_condition: Option<&str>,
        table: &Table,
    ) -> Result<Self, FerrousDBError> {
        let mut columns = Vec::new();
        let mut keys = Vec::with_capacity(index_keys.len());
        for key in index_keys {
            let reader = match &key.on {
                IndexedValue::Column(name) => {
                    let position = table.position(name);
                    let position =
                        position.ok_or_else(|| FerrousDBError::ColumnNotFound(name.clone()))?;
                    columns.push(position);
                    KeyReader::Column(position)
                }
                IndexedValue::Expression(text) => {
                    let mut expression = Scalar::read(text)?;
                    expression.bind(table)?;
                    let mut named = Vec::new();
                    expression.visit(&mut |scalar| {
                        if let Scalar::Column(column) = scalar {
                            named.push(column);
                        }
                    });
                    let fault = match expression.volatile() {
                        _ if expression.has_aggregate() => Some(FerrousDBError::ParseError(
                            "An index is not on groups of rows".to_string(),
                        )),
                        Some(function) => Some(not_the_same("An index", function)),
                        None if named.is_empty() => Some(FerrousDBError::ParseError(format!(
                            "An index on {text} is the same for every row: name a column"
                        ))),
                        None => None,
                    };
                    if let Some(fault) = fault {
                        return Err(fault);
                    }
                    add_columns(&mut columns, named)?;
                    KeyReader::Expression(expression)
                }
            };
            keys.push((key.clone(), reader));
        }
        let condition = match index_condition {
            Some(text) => {
                let condition = Condition::parse(table, text)?;
                if let Some(function) = condition.volatile() {
                    return Err(not_the_same("The WHERE of an index", function));
                }
                let mut named = Vec::new();
                condition.each_column(&mut |column| named.push(column));
                if named.is_empty() {
                    return Err(FerrousDBError::ParseError(
                        "The WHERE of an index has to name a column".to_string(),
                    ));
                }
                add_columns(&mut columns, named)?;
                Some(condition)
            }
            None => None,
        };
        columns.sort_unstable();
        columns.dedup();
        Ok(Reader {
            keys,
            condition,
            columns,
        })
    }

    /// Whether the place of a row depends on one of the columns at `written`.
    pub(crate) fn is_on(&self, written: &[usize]) -> bool {
        self.columns.iter().any(|column| written.contains(column))
    }

    /// The column it is on, if that is all it is on.
    fn only_column(&self) -> Option<usize> {
        match (self.keys.as_slice(), &self.condition) {
            ([(_, KeyReader::Column(position))], None) => Some(*position),
            _ => None,
        }
    }

    /// Where a row goes, unless it is not in the index. Fails if an expression
    /// has no value for it.
    pub(crate) fn place(&self, row: &Row) -> Result<Option<Place>, FerrousDBError> {
        if let Some(condition) = &self.condition {
            if !condition.matches(row)? {
                return Ok(None);
            }
        }
        let value = |reader: &KeyReader| match reader {
            KeyReader::Column(position) => Ok(row.get(*position).cloned()),
            KeyReader::Expression(expression) => {
                let value = expression.eval(row)?;
                Ok::<_, FerrousDBError>(value.map(|value| value.into_owned()))
            }
        };
        if let [(_, reader)] = self.keys.as_slice() {
            return Ok(value(reader)?.map(Place::One));
        }
        let fields = (self.keys.iter()).map(|(key, reader)| Ok(Field::of(key, value(reader)?)));
        fields
            .collect::<Result<_, FerrousDBError>>()
            .map(|fields| Some(Place::Several(fields)))
    }
}

/// Adds where the columns that an index names are. The id of a row is not one
/// of its values.
fn add_columns(columns: &mut Vec<usize>, named: Vec<&Column>) -> Result<(), FerrousDBError> {
    for column in named {
        match column.slot {
            Some(Slot::Column(position)) => columns.push(position),
            _ => return Err(column.not_found()),
        }
    }
    Ok(())
}

/// The rows of each value, of rows in their order.
fn grouped<K: Ord>(mut places: Vec<(K, usize)>) -> BTreeMap<K, Vec<usize>> {
    // Stable, so that the rows of a value stay in their order.
    places.sort_by(|one, other| one.0.cmp(&other.0));
    let mut grouped: Vec<(K, Vec<usize>)> = Vec::new();
    for (key, row) in places {
        match grouped.last_mut() {
            Some((last, rows)) if *last == key => {
                add_row(rows, row);
            }
            _ => grouped.push((key, vec![row])),
        }
    }
    // In order already, which it is quicker to make a map of.
    grouped.into_iter().collect()
}

/// Adds a row to the rows holding a value, keeping them in order. Says whether
/// it was not there.
fn add_row(rows: &mut Vec<usize>, row_index: usize) -> bool {
    if rows.last().is_none_or(|&last| last < row_index) {
        rows.push(row_index);
        return true;
    }
    match rows.binary_search(&row_index) {
        Ok(_) => false,
        Err(position) => {
            rows.insert(position, row_index);
            true
        }
    }
}

/// Takes a row out of the rows holding a value. Says whether it was there.
fn take_row<K: Ord>(entries: &mut BTreeMap<K, Vec<usize>>, key: &K, row_index: usize) -> bool {
    let Some(rows) = entries.get_mut(key) else {
        return false;
    };
    let taken = match rows.binary_search(&row_index) {
        Ok(position) => {
            rows.remove(position);
            true
        }
        Err(_) => false,
    };
    if rows.is_empty() {
        entries.remove(key);
    }
    taken
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ColumnSchema;

    fn int(value: i64) -> DataType {
        DataType::Integer(value)
    }

    fn text(value: &str) -> DataType {
        DataType::Text(value.to_string())
    }

    fn index(index_type: IndexType, entries: &[(i64, usize)]) -> Index {
        let mut index = Index::new("t".to_string(), "c".to_string(), index_type);
        for (value, row) in entries {
            index.insert(int(*value), *row);
        }
        index
    }

    fn btree(entries: &[(i64, usize)]) -> Index {
        index(IndexType::BTree, entries)
    }

    /// The rows of a range, or of the whole index, one list per value.
    fn rows<'a>(
        values: Option<impl Iterator<Item = (&'a DataType, &'a [usize])>>,
    ) -> Vec<(DataType, Vec<usize>)> {
        values
            .expect("a B-tree index answers questions about order")
            .map(|(value, rows)| (value.clone(), rows.to_vec()))
            .collect()
    }

    /// Checks what the rest of the index counts on.
    fn assert_well_formed(index: &Index) {
        let Entries::One(entries) = &index.entries else {
            panic!("{index:?} is on several keys");
        };
        for (value, rows) in entries {
            assert!(!rows.is_empty(), "no rows for {:?}", value);
            assert!(rows.is_sorted_by(|a, b| a < b), "{:?}: {:?}", value, rows);
        }
    }

    #[test]
    fn rows_that_are_put_back_go_where_they_were() {
        let mut index = btree(&[(1, 0), (2, 1), (1, 2), (3, 3), (2, 4), (4, 5)]);
        assert_eq!(index.len(), 6);
        let before = index.clone();
        index.rows_deleted(&[1, 3, 4]);
        assert_eq!(index.len(), 3);
        assert_eq!(index.find(&int(4)), Some(&vec![2]));
        index.rows_put_back(&[1, 3, 4]);
        for (value, row) in [(2, 1), (3, 3), (2, 4)] {
            index.insert(int(value), row);
        }
        assert_eq!(index, before);
        index.insert(int(4), 5);
        index.remove(&int(9), 0);
        assert_eq!(index.len(), 6, "neither is a row more or less");
    }

    #[test]
    fn iteration_follows_the_values_in_both_directions() {
        let index = btree(&[(100, 0), (9, 1), (10, 2), (-1, 3), (9, 4)]);

        let mut expected = vec![
            (int(-1), vec![3]),
            (int(9), vec![1, 4]),
            (int(10), vec![2]),
            (int(100), vec![0]),
        ];
        assert_eq!(rows(index.iter_ordered()), expected);
        expected.reverse();
        assert_eq!(rows(index.iter_ordered().map(|all| all.rev())), expected);
    }

    #[test]
    fn a_range_holds_the_values_between_its_bounds() {
        let index = btree(&[(10, 0), (20, 1), (30, 2), (20, 3)]);
        let values = |bounds: (Bound<DataType>, Bound<DataType>)| -> Vec<i64> {
            rows(index.range(bounds))
                .into_iter()
                .map(|(value, _)| match value {
                    DataType::Integer(value) => value,
                    other => panic!("unexpected {:?}", other),
                })
                .collect()
        };
        use Bound::{Excluded, Included, Unbounded};

        assert_eq!(values((Included(int(10)), Included(int(20)))), [10, 20]);
        assert_eq!(values((Excluded(int(10)), Included(int(20)))), [20]);
        assert_eq!(values((Included(int(10)), Excluded(int(20)))), [10]);
        assert!(values((Excluded(int(10)), Excluded(int(20)))).is_empty());
        assert_eq!(values((Excluded(int(10)), Unbounded)), [20, 30]);
        assert_eq!(values((Unbounded, Excluded(int(30)))), [10, 20]);
        assert_eq!(values((Included(int(11)), Included(int(29)))), [20]);
        assert!(values((Included(int(31)), Unbounded)).is_empty());
        assert_eq!(
            rows(index.range(int(20)..)),
            [(int(20), vec![1, 3]), (int(30), vec![2])]
        );
    }

    #[test]
    fn bounds_that_cross_give_no_values_instead_of_panicking() {
        let index = btree(&[(3, 0), (4, 1), (5, 2)]);
        use Bound::{Excluded, Included};

        for bounds in [
            (Included(int(5)), Included(int(3))),
            (Excluded(int(5)), Excluded(int(3))),
            (Included(int(5)), Excluded(int(3))),
            (Excluded(int(5)), Included(int(3))),
            (Excluded(int(4)), Excluded(int(4))),
            (Included(int(4)), Excluded(int(4))),
            (Excluded(int(4)), Included(int(4))),
            (Included(int(4)), Included(text("4"))),
        ] {
            assert_eq!(rows(index.range(bounds.clone())), [], "{:?}", bounds);
        }
        let bounds = (Included(int(4)), Included(int(4)));
        assert_eq!(rows(index.range(bounds)), [(int(4), vec![1])]);
    }

    #[test]
    fn a_hash_index_answers_equality_but_not_order() {
        let index = index(IndexType::Hash, &[(2, 0), (1, 1)]);

        assert_eq!(index.find(&int(2)), Some(&vec![0]));
        assert!(index.contains(&int(1)));
        assert!(index.range(int(1)..).is_none());
        assert!(index.iter_ordered().is_none());
    }

    #[test]
    fn rows_of_a_value_stay_in_order_whatever_order_they_come_in() {
        let mut index = btree(&[(1, 5), (1, 0), (1, 3), (1, 3), (1, 9)]);
        assert_eq!(index.find(&int(1)), Some(&vec![0, 3, 5, 9]));

        index.remove(&int(1), 3);
        index.remove(&int(1), 4);
        index.remove(&int(2), 0);
        assert_eq!(index.find(&int(1)), Some(&vec![0, 5, 9]));

        index.update(&int(1), int(2), 5);
        index.update(&int(1), int(2), 0);
        assert_eq!(index.find(&int(1)), Some(&vec![9]));
        assert_eq!(index.find(&int(2)), Some(&vec![0, 5]));

        index.update(&int(1), int(2), 9);
        assert_eq!(index.find(&int(1)), None);
        assert_eq!(rows(index.iter_ordered()), [(int(2), vec![0, 5, 9])]);
    }

    #[test]
    fn an_update_to_the_value_a_row_already_has_changes_nothing() {
        let mut index = btree(&[(1, 0), (1, 1), (1, 2)]);
        let before = index.clone();
        index.update(&int(1), int(1), 0);
        assert_eq!(index, before);
    }

    #[test]
    fn unique_checks_tell_a_new_row_from_one_that_keeps_its_value() {
        let index = btree(&[(1, 0), (2, 1), (2, 5)]);

        assert!(index.contains(&int(1)));
        assert!(!index.contains(&int(3)));

        assert!(!index.contains_besides(&int(1), 0));
        assert!(index.contains_besides(&int(1), 1));
        assert!(index.contains_besides(&int(2), 1));
        assert!(index.contains_besides(&int(2), 5));
        assert!(index.contains_besides(&int(2), 7));
        assert!(!index.contains_besides(&int(3), 0));
    }

    #[test]
    fn rebuilding_lists_every_row_that_has_a_value() {
        let columns = ["x", "c"].map(|name| ColumnSchema::new(name.into(), "TEXT".into()));
        let mut table = Table::new("t".to_string(), columns.to_vec());
        for value in [Some("b"), None, Some("a"), Some("b")] {
            let values = vec![Some(text("x")), value.map(text)];
            table.add_row(values).unwrap();
        }
        let mut index = btree(&[(8, 0), (9, 50)]);

        index.rebuild(&table);

        assert_eq!(index.column_name(), Some("c"));
        assert_eq!(index.table_name(), "t");
        assert_eq!(
            rows(index.iter_ordered()),
            [(text("a"), vec![2]), (text("b"), vec![0, 3])]
        );
        table.schema[1].name = "d".to_string();
        index.rebuild(&table);
        assert_eq!(rows(index.iter_ordered()), [], "it has no such column");
    }

    /// Runs the same random changes on an index and on the plainest model of
    /// one: the value of each row.
    #[test]
    fn random_changes_keep_the_index_like_a_scan_of_the_table() {
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut random = |limit: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % limit
        };
        let mut index = btree(&[]);
        let mut table: Vec<Option<i64>> = vec![None; 60];

        for step in 0..5_000 {
            let row = random(60) as usize;
            let value = random(12) as i64;
            match (table[row], random(3)) {
                (Some(old), 0) => {
                    index.remove(&int(old), row);
                    table[row] = None;
                }
                (Some(old), _) => {
                    index.update(&int(old), int(value), row);
                    table[row] = Some(value);
                }
                (None, _) => {
                    index.insert(int(value), row);
                    table[row] = Some(value);
                }
            }

            assert_well_formed(&index);
            let mut expected: Vec<(i64, usize)> = table
                .iter()
                .enumerate()
                .filter_map(|(row, value)| value.map(|value| (value, row)))
                .collect();
            expected.sort();
            let listed: Vec<(DataType, usize)> = rows(index.iter_ordered())
                .into_iter()
                .flat_map(|(value, rows)| rows.into_iter().map(move |row| (value.clone(), row)))
                .collect();
            let expected: Vec<(DataType, usize)> = expected
                .into_iter()
                .map(|(value, row)| (int(value), row))
                .collect();
            assert_eq!(listed, expected, "after step {}", step);
        }
    }
}
