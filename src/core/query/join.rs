//! What a `SELECT` reads: one table, or the rows of several put together.

mod outer;
pub(crate) mod places;
mod plan;
pub(crate) mod sure;
mod walk;

use std::{borrow::Cow, collections::HashSet};

use places::Places;
use plan::Plan;

use crate::core::{
    condition::{Comparison, Condition},
    error_handling::FerrousDBError,
    filter::{self, Found},
    index::Index,
    query::{ambiguous, no_from, Join, JoinKind},
    row::{DataType, Row, Slot, ROW_ID},
    scalar::{Column, Columns, Kind, Record, Scalar},
    table::{canonical_type, Table},
};

/// A table or a view that is read, with what its columns are known by.
pub(crate) struct Source<'a> {
    pub(crate) qualifier: String,
    pub(crate) table: Cow<'a, Table>,
    /// Those of the table, which hold the positions of its rows.
    pub(crate) indexes: Vec<&'a Index>,
    /// Whether the table has its rows: a view has none until it is read.
    pub(crate) rows_known: bool,
}

/// How a source is put together with those before it.
pub(crate) struct Joining {
    pub(crate) kind: JoinKind,
    /// What its `ON` says, if it has one. One that is wrong is told when its
    /// turn comes, as the ones before it may fail first.
    pub(crate) on: Option<Result<Condition, FerrousDBError>>,
}

impl Joining {
    /// Its `ON`, unless it has none or a wrong one.
    pub(crate) fn condition(&self) -> Option<&Condition> {
        self.on.as_ref()?.as_ref().ok()
    }

    pub(crate) fn never_fails(&self) -> bool {
        match &self.on {
            Some(Ok(on)) => on.never_fails(),
            Some(Err(_)) => false,
            None => true,
        }
    }
}

/// All that a `SELECT` reads, in the order of its `FROM`.
pub(crate) struct Sources<'a> {
    sources: Vec<Source<'a>>,
    /// The source and the position there of each column, one source after the
    /// other.
    columns: Vec<(usize, usize)>,
    /// The types of the values of the parameters, where what is read has
    /// [`Slot::Given`] in their place.
    given: Vec<&'static str>,
}

impl<'a> Sources<'a> {
    pub(crate) fn new(sources: Vec<Source<'a>>) -> Self {
        let columns = sources.iter().enumerate().flat_map(|(at, source)| {
            let columns = source.table.schema.len();
            (0..columns).map(move |position| (at, position))
        });
        let columns = columns.collect();
        Sources {
            sources,
            columns,
            given: Vec::new(),
        }
    }

    /// The same, for what is read with the types of its parameters alone.
    pub(crate) fn with_given(mut self, given: &[&'static str]) -> Self {
        self.given = given.to_vec();
        self
    }

    /// The table, if it is all that is read, with its indexes.
    pub(crate) fn only(&self) -> Option<&Source<'a>> {
        match self.sources.as_slice() {
            [one] => Some(one),
            _ => None,
        }
    }

    pub(crate) fn get(&self, at: usize) -> Option<&Source<'a>> {
        self.sources.get(at)
    }

    /// Adds rows to the source at `at`.
    pub(crate) fn fill(
        &mut self,
        at: usize,
        rows: Vec<Vec<Option<DataType>>>,
    ) -> Result<(), FerrousDBError> {
        let Some(source) = self.sources.get_mut(at) else {
            return Ok(());
        };
        source.rows_known = true;
        let table = source.table.to_mut();
        rows.into_iter()
            .try_for_each(|values| table.add_row(values).map(|_| ()))
    }

    /// Gives the source at `at` its rows, as what was read of a table: of each
    /// of them, the values of the columns at `columns`, and of the others
    /// none.
    pub(crate) fn fill_columns(
        &mut self,
        at: usize,
        columns: &[usize],
        rows: Vec<Vec<Option<DataType>>>,
    ) {
        let Some(source) = self.sources.get_mut(at) else {
            return;
        };
        source.rows_known = true;
        let table = source.table.to_mut();
        let width = table.schema.len();
        let is_whole = columns.iter().copied().eq(0..width);
        let rows = rows.into_iter().zip(1..).map(|(read, id)| {
            if is_whole {
                return Row { id, values: read };
            }
            let mut values = vec![None; width];
            for (column, value) in columns.iter().zip(read) {
                values[*column] = value;
            }
            Row { id, values }
        });
        table.rows = rows.collect();
    }

    /// Takes the rows of what is read, if it is a view alone, whose rows are for
    /// nothing else.
    pub(crate) fn take_rows(&mut self) -> Option<Vec<Row>> {
        match self.sources.as_mut_slice() {
            [Source {
                table: Cow::Owned(table),
                ..
            }] => Some(std::mem::take(&mut table.rows)),
            _ => None,
        }
    }

    /// How many rows they have.
    pub(crate) fn rows(&self) -> usize {
        self.sources.iter().map(|one| one.table.rows.len()).sum()
    }

    /// Where those of some columns that are of the source at `at` are there.
    pub(crate) fn positions(&self, at: usize, columns: &HashSet<usize>) -> HashSet<usize> {
        let places = columns
            .iter()
            .filter_map(|&column| self.columns.get(column));
        let of_it = places.filter(|(source, _)| *source == at);
        of_it.map(|(_, position)| *position).collect()
    }

    /// What a scalar of the source at `of` alone is for a row of it.
    pub(crate) fn computed(
        &self,
        scalar: &Scalar,
        of: usize,
        row: &Row,
    ) -> Result<Option<DataType>, FerrousDBError> {
        let mut parts = vec![None; of + 1];
        parts[of] = Some(row);
        let record = JoinedRow {
            parts: &parts,
            columns: &self.columns,
        };
        Ok(scalar.eval(record)?.map(Cow::into_owned))
    }

    /// The source of the column at `slot`, and where it is there.
    pub(crate) fn place(&self, slot: Slot) -> Option<(usize, usize)> {
        match slot {
            Slot::Column(at) => self.columns.get(at).copied(),
            Slot::RowId | Slot::Given(_) => None,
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
        let (source, position) = self.place(slot)?;
        Some(&self.sources[source].table.schema[position].data_type)
    }

    /// Where a column of one of the first `count` sources is.
    fn find_in(&self, count: usize, column: &Column) -> Result<Slot, FerrousDBError> {
        if let Some(given @ Slot::Given(_)) = column.slot {
            return Ok(given);
        }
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

    /// How the sources after the first are joined with those before them. What
    /// an `ON` can name is what is on its left, and itself.
    pub(crate) fn joinings(&self, joins: &[Join]) -> Vec<Joining> {
        let joinings = (1..self.sources.len()).map(|at| {
            let join = joins.get(at - 1);
            let on = join.and_then(|join| join.on.as_deref());
            Joining {
                kind: join.map_or(JoinKind::Cross, |join| join.kind),
                on: on.map(|text| Condition::parse(&First(self, at + 1), text)),
            }
        });
        joinings.collect()
    }

    /// The rows that `joins` make of those of the sources, if `filter` is true
    /// for them. Only the first `most` are needed.
    ///
    /// They are in the order of the rows of the first source, and for each of
    /// them in that of the next, unless they are needed in no order.
    pub(crate) fn joined(
        &self,
        joins: Vec<Joining>,
        filter: Option<&Condition>,
        most: usize,
        in_order: bool,
    ) -> Result<Joined<'_>, FerrousDBError> {
        let joins = joins.into_iter().map(|Joining { kind, on }| {
            let on = on.transpose()?.map(Ok);
            Ok(Joining { kind, on })
        });
        let joins = joins.collect::<Result<Vec<Joining>, FerrousDBError>>()?;
        if joins.iter().any(|join| join.kind.keeps_the_right()) {
            return outer::walk(self, &joins, filter, most);
        }
        let plan = Plan::new(self, &joins, filter, most)?;
        walk::walk(self, &plan, most, in_order)
    }

    /// How the rows of each source are found, in the order in which they are
    /// put together for the first `most` rows.
    pub(crate) fn how_joined(
        &self,
        joins: &[Joining],
        filter: Option<&Condition>,
        most: usize,
    ) -> Result<Vec<Reached<'a>>, FerrousDBError> {
        if joins.iter().any(|join| join.kind.keeps_the_right()) {
            return Ok(outer::how(self, joins));
        }
        let plan = Plan::new(self, joins, filter, most)?;
        let reached = plan.stages.into_iter().map(|stage| Reached {
            source: stage.source,
            found: stage.found,
            how: stage.how,
        });
        Ok(reached.collect())
    }
}

/// How a join comes to the rows of one of its sources.
pub(crate) struct Reached<'s> {
    pub(crate) source: usize,
    /// Where an index finds those that what is said of it alone leaves.
    pub(crate) found: Option<Found<'s>>,
    pub(crate) how: HowFound<'s>,
}

impl Columns for Sources<'_> {
    fn find(&self, column: &Column) -> Result<Slot, FerrousDBError> {
        self.find_in(self.sources.len(), column)
    }

    fn kind(&self, slot: Slot) -> Kind {
        match slot {
            Slot::Column(_) => canonical_type(self.declared(slot)?),
            Slot::RowId => Some("INTEGER"),
            Slot::Given(at) => self.given.get(at).copied(),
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

/// The position of the source after the last `ON` that may fail, or 0 if none
/// may.
fn last_to_fail(joins: &[Joining]) -> usize {
    let last = joins.iter().rposition(|join| !join.never_fails());
    last.map_or(0, |before| before + 1)
}

/// How the rows of a source that may go with one of those before it are
/// found.
pub(crate) enum HowFound<'s> {
    /// All of them are read.
    All,
    /// By the values of some of its columns, in a table of all its rows made
    /// for the statement: the place of what each is equal to on the left, and
    /// where it is in the source.
    Hash(Vec<((usize, usize), usize)>),
    /// By the value of one column, in an index of it.
    Index((usize, usize), usize, &'s Index),
    /// By the value of one INTEGER column, which has to be equal to what is
    /// computed from the sources before it: in an index of the column if it
    /// has one, or else in a table of all its rows made for the statement.
    Computed(Scalar, usize, Option<&'s Index>),
}

impl<'s> HowFound<'s> {
    /// By what an `ON` that may fail says of the source at `at` and of those
    /// before it.
    fn of(sources: &Sources<'s>, at: usize, on: &Condition) -> Self {
        let source = &sources.sources[at];
        if source.table.rows.len() >= Places::MOST {
            return HowFound::All;
        }
        let pairs = on.equal_columns().into_iter().filter_map(|(one, other)| {
            match plan::equal(sources, one, other)? {
                [left, (source, position)] if source == at && left.0 < at => Some((left, position)),
                [(source, position), left] if source == at && left.0 < at => Some((left, position)),
                _ => None,
            }
        });
        let pairs: Vec<((usize, usize), usize)> = pairs.collect();
        for (left, position) in &pairs {
            let table = &source.table;
            if let Some(index) = filter::index_of(table, &source.indexes, *position, false) {
                return HowFound::Index(*left, *position, index);
            }
        }
        if !pairs.is_empty() {
            return HowFound::Hash(pairs);
        }
        match computed_key(sources, at, on) {
            Some((key, position)) => {
                let index = filter::index_of(&source.table, &source.indexes, position, false);
                HowFound::Computed(key, position, index)
            }
            None => HowFound::All,
        }
    }
}

/// A column of the source at `at` whose stored type is INTEGER, and what `on`
/// says it has to be equal to, when that is computed from others alone and is
/// the same each time it is computed: `p.id = o.id % 100`.
///
/// Only an INTEGER: a text has a collation.
///
/// And only when no other part of `on` may fail: the rows that are not looked
/// up are not tested, and `ON 1 / a.n > 0 AND b.id = a.id + 1` has to fail for
/// a row of `a` that goes with none of `b`. What the column is equal to may
/// fail, as the `ON` is then asked of every row.
pub(crate) fn computed_key(
    sources: &Sources,
    at: usize,
    on: &Condition,
) -> Option<(Scalar, usize)> {
    let source_of = |column: &Column| match column.slot {
        Some(Slot::Column(place)) => sources.columns.get(place).copied(),
        _ => None,
    };
    let is_key = |key: &Scalar| {
        let mut is_other = true;
        key.visit(&mut |scalar| match scalar {
            Scalar::Column(column) => {
                is_other &= source_of(column).is_some_and(|(source, _)| source != at);
            }
            Scalar::Aggregate(_) => is_other = false,
            _ => {}
        });
        is_other && key.volatile().is_none() && !key.is_random()
    };
    let parts = on.parts();
    let unsure: Vec<usize> = (0..parts.len())
        .filter(|&part| !parts[part].never_fails())
        .collect();
    parts.iter().enumerate().find_map(|(place, part)| {
        let Condition::Compare(left, Comparison::Eq, right) = part else {
            return None;
        };
        if unsure.iter().any(|&other| other != place) {
            return None;
        }
        [(left, right), (right, left)]
            .into_iter()
            .find_map(|(column, key)| {
                let Scalar::Column(column) = column else {
                    return None;
                };
                let (source, position) = source_of(column)?;
                let is_integer = sources.kind(column.slot?) == Some("INTEGER");
                (source == at && is_integer && is_key(key)).then(|| (key.clone(), position))
            })
    })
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

impl<'a> JoinedRow<'a> {
    fn of(sources: &'a Sources, parts: &'a [Option<&'a Row>]) -> Self {
        JoinedRow {
            parts,
            columns: &sources.columns,
        }
    }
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
            Slot::RowId | Slot::Given(_) => None,
        }
    }
}
