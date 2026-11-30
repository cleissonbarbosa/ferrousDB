//! What a `SELECT` reads: one table, or the rows of several put together.

use std::{borrow::Cow, collections::HashMap};

use super::{
    condition::Condition,
    error_handling::FerrousDBError,
    index::Index,
    query::{ambiguous, no_from, Join, JoinKind},
    row::{DataType, Row, Slot, ROW_ID},
    scalar::{Column, Columns, Kind, Record},
    table::{canonical_type, Table},
};

/// A table or a view that is read, with what its columns are known by.
pub(crate) struct Source<'a> {
    pub(crate) qualifier: String,
    pub(crate) table: Cow<'a, Table>,
    /// Those of the table, which hold the positions of its rows.
    pub(crate) indexes: Vec<&'a Index>,
}

/// All that a `SELECT` reads, in the order of its `FROM`.
pub(crate) struct Sources<'a> {
    sources: Vec<Source<'a>>,
    /// The source and the position there of each column, one source after the
    /// other.
    columns: Vec<(usize, usize)>,
}

impl<'a> Sources<'a> {
    pub(crate) fn new(sources: Vec<Source<'a>>) -> Self {
        let columns = sources.iter().enumerate().flat_map(|(at, source)| {
            let columns = source.table.schema.len();
            (0..columns).map(move |position| (at, position))
        });
        let columns = columns.collect();
        Sources { sources, columns }
    }

    /// The table, if it is all that is read.
    pub(crate) fn only(&self) -> Option<&Table> {
        match self.sources.as_slice() {
            [one] => Some(&one.table),
            _ => None,
        }
    }

    pub(crate) fn are_none(&self) -> bool {
        self.sources.is_empty()
    }

    pub(crate) fn are_several(&self) -> bool {
        self.sources.len() > 1
    }

    /// Every column, or those of one source, in order.
    pub(crate) fn columns(&self, of: Option<&str>) -> impl Iterator<Item = Column> + use<'_> {
        let of = of.map(str::to_string);
        let columns = self.columns.iter().enumerate();
        columns.filter_map(move |(at, &(source, position))| {
            let source = &self.sources[source];
            let is_wanted = of.as_ref().is_none_or(|of| *of == source.qualifier);
            is_wanted.then(|| Column {
                qualifier: self.are_several().then(|| source.qualifier.clone()),
                name: source.table.schema[position].name.clone(),
                slot: Some(Slot::Column(at)),
            })
        })
    }

    pub(crate) fn has(&self, qualifier: &str) -> bool {
        self.sources
            .iter()
            .any(|source| source.qualifier == qualifier)
    }

    /// The type that the column at `slot` was declared with.
    pub(crate) fn declared(&self, slot: Slot) -> Option<&str> {
        match slot {
            Slot::Column(at) => {
                let (source, position) = *self.columns.get(at)?;
                Some(&self.sources[source].table.schema[position].data_type)
            }
            Slot::RowId => None,
        }
    }

    /// Where a column of one of the first `count` sources is.
    fn find_in(&self, count: usize, column: &Column) -> Result<Slot, FerrousDBError> {
        let is_of = |source: usize| {
            source < count
                && (column.qualifier.as_ref())
                    .is_none_or(|qualifier| *qualifier == self.sources[source].qualifier)
        };
        let columns = self.columns.iter().enumerate();
        let mut found = columns.filter(|(_, &(source, position))| {
            is_of(source) && self.sources[source].table.schema[position].name == column.name
        });
        match (found.next(), found.next()) {
            (Some((at, _)), None) => Ok(Slot::Column(at)),
            (Some(_), Some(_)) => Err(ambiguous(&column.plain())),
            (None, _) if column.name == ROW_ID && !self.are_none() => {
                let mut with_ids = (0..count)
                    .filter(|source| is_of(*source) && !self.sources[*source].table.is_view);
                match with_ids.next() {
                    Some(_) if self.are_several() => Err(FerrousDBError::ParseError(
                        "The rows of a JOIN have no rowid".to_string(),
                    )),
                    Some(_) => Ok(Slot::RowId),
                    None => Err(column.not_found()),
                }
            }
            (None, _) if self.are_none() => Err(no_from(&format!("column '{}'", column.plain()))),
            (None, _) => Err(column.not_found()),
        }
    }

    /// The rows that `joins` make of those of the sources, if `filter` is true
    /// for them.
    pub(crate) fn joined(
        &self,
        joins: &[Join],
        filter: Option<&Condition>,
    ) -> Result<Joined<'_>, FerrousDBError> {
        let mut joined = Joined {
            width: 0,
            rows: Vec::new(),
            columns: &self.columns,
        };
        for (at, source) in self.sources.iter().enumerate() {
            let is_last = at + 1 == self.sources.len();
            let filter = filter.filter(|_| is_last);
            joined = match at.checked_sub(1).and_then(|before| joins.get(before)) {
                None => Joined {
                    width: 1,
                    rows: source.table.rows.iter().map(Some).collect(),
                    columns: &self.columns,
                },
                Some(join) => self.join(joined, at, join, filter)?,
            };
        }
        Ok(joined)
    }

    /// The rows of `left` with those of the source at `at`.
    fn join<'r>(
        &'r self,
        left: Joined<'r>,
        at: usize,
        join: &Join,
        filter: Option<&Condition>,
    ) -> Result<Joined<'r>, FerrousDBError> {
        // What it can name is what is on its left, and itself.
        let on = (join.on.as_deref())
            .map(|text| Condition::parse(&First(self, at + 1), text))
            .transpose()?;
        let right = &self.sources[at];
        let rows = &right.table.rows;
        let finder = Finder::new(self, at, on.as_ref());

        let mut joined = Vec::new();
        let mut one: Vec<Option<&Row>> = Vec::with_capacity(left.width + 1);
        let columns = self.columns.as_slice();
        for row in left.rows.chunks(left.width) {
            let mut is_alone = true;
            finder.each(row, rows.len(), &mut |position| {
                one.clear();
                one.extend(row);
                one.push(rows.get(position));
                let record = JoinedRow {
                    parts: &one,
                    columns,
                };
                if matches!(&on, Some(on) if !on.matches(record)?) {
                    return Ok(());
                }
                is_alone = false;
                if filter.map_or(Ok(true), |filter| filter.matches(record))? {
                    joined.extend(&one);
                }
                Ok::<(), FerrousDBError>(())
            })?;
            if is_alone && join.kind == JoinKind::Left {
                one.clear();
                one.extend(row);
                one.push(None);
                let record = JoinedRow {
                    parts: &one,
                    columns,
                };
                if filter.map_or(Ok(true), |filter| filter.matches(record))? {
                    joined.extend(&one);
                }
            }
        }
        Ok(Joined {
            width: left.width + 1,
            rows: joined,
            columns: left.columns,
        })
    }
}

impl Columns for Sources<'_> {
    fn find(&self, column: &Column) -> Result<Slot, FerrousDBError> {
        self.find_in(self.sources.len(), column)
    }

    fn kind(&self, slot: Slot) -> Kind {
        match slot {
            Slot::Column(_) => canonical_type(self.declared(slot)?),
            Slot::RowId => Some("INTEGER"),
        }
    }
}

/// The columns of the first sources.
struct First<'s, 'a>(&'s Sources<'a>, usize);

impl Columns for First<'_, '_> {
    fn find(&self, column: &Column) -> Result<Slot, FerrousDBError> {
        self.0.find_in(self.1, column)
    }

    fn kind(&self, slot: Slot) -> Kind {
        self.0.kind(slot)
    }
}

/// Finds the rows of a source that may go with one of those before it.
enum Finder<'s> {
    /// All of them may.
    All,
    /// The columns on the left, and the rows by what they have to be equal to.
    Hash(Vec<(usize, usize)>, HashMap<Vec<&'s DataType>, Vec<usize>>),
    /// The same for one column that has an index.
    Index((usize, usize), &'s Index),
}

impl<'s> Finder<'s> {
    fn new(sources: &'s Sources, at: usize, on: Option<&Condition>) -> Self {
        let mut pairs: Vec<((usize, usize), usize)> = Vec::new();
        for (one, other) in on.into_iter().flat_map(Condition::equal_columns) {
            let place = |column: &Column| match column.slot {
                Some(slot @ Slot::Column(at)) => Some((sources.columns[at], sources.kind(slot)?)),
                _ => None,
            };
            let (Some((one, one_kind)), Some((other, other_kind))) = (place(one), place(other))
            else {
                continue;
            };
            // Numbers of different types can be equal and yet be told apart
            // by a table of them.
            if one_kind != other_kind {
                continue;
            }
            match (one, other) {
                (left, (source, position)) if source == at && left.0 < at => {
                    pairs.push((left, position))
                }
                ((source, position), left) if source == at && left.0 < at => {
                    pairs.push((left, position))
                }
                _ => {}
            }
        }
        let source = &sources.sources[at];
        let schema = &source.table.schema;
        for (left, position) in &pairs {
            let name = schema[*position].name.as_str();
            let is_of = |index: &&&'s Index| index.column_name() == Some(name);
            if let Some(index) = source.indexes.iter().find(is_of) {
                return Finder::Index(*left, index);
            }
        }
        if pairs.is_empty() {
            return Finder::All;
        }
        let mut positions: HashMap<Vec<&DataType>, Vec<usize>> = HashMap::new();
        for (at, row) in source.table.rows.iter().enumerate() {
            let key = pairs.iter().map(|(_, position)| row.get(*position));
            // NULL is equal to nothing.
            if let Some(key) = key.collect() {
                positions.entry(key).or_default().push(at);
            }
        }
        Finder::Hash(pairs.into_iter().map(|(left, _)| left).collect(), positions)
    }

    /// Calls `visit` with the positions of the rows that may go with `left`, in
    /// order, of the `count` that there are.
    fn each(
        &self,
        left: &[Option<&Row>],
        count: usize,
        visit: &mut dyn FnMut(usize) -> Result<(), FerrousDBError>,
    ) -> Result<(), FerrousDBError> {
        let value = |&(source, position): &(usize, usize)| left[source]?.get(position);
        let found = match self {
            Finder::All => return (0..count).try_for_each(visit),
            Finder::Hash(columns, positions) => {
                let key: Option<Vec<&DataType>> = columns.iter().map(value).collect();
                key.and_then(|key| positions.get(&key))
            }
            Finder::Index(column, index) => value(column).and_then(|value| index.find(value)),
        };
        let mut found = found.into_iter().flatten();
        found.try_for_each(|position| visit(*position))
    }
}

/// Rows put together, as many from each source as there are sources.
pub(crate) struct Joined<'a> {
    width: usize,
    /// A row has no part of a source that a `LEFT JOIN` found none in.
    rows: Vec<Option<&'a Row>>,
    columns: &'a [(usize, usize)],
}

impl Joined<'_> {
    pub(crate) fn iter(&self) -> impl Iterator<Item = JoinedRow<'_>> {
        self.rows.chunks(self.width).map(|parts| JoinedRow {
            parts,
            columns: self.columns,
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct JoinedRow<'a> {
    parts: &'a [Option<&'a Row>],
    columns: &'a [(usize, usize)],
}

impl<'a> Record<'a> for JoinedRow<'a> {
    fn at(self, slot: Slot) -> Option<Cow<'a, DataType>> {
        match slot {
            Slot::Column(at) => {
                let (source, position) = *self.columns.get(at)?;
                self.parts
                    .get(source)?
                    .as_ref()?
                    .get(position)
                    .map(Cow::Borrowed)
            }
            Slot::RowId => None,
        }
    }
}
