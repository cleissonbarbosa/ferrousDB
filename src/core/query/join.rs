//! What a `SELECT` reads: one table, or the rows of several put together.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use crate::core::{
    condition::{Comparison, Condition},
    error_handling::FerrousDBError,
    filter::{self, Found},
    index::Index,
    query::{ambiguous, no_from, Join, JoinKind},
    row::{DataType, Row, Slot, ROW_ID},
    scalar::{Column, Columns, Kind, Record, Scalar},
    stop,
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

    /// The source of the column at `slot`, and where it is there.
    pub(crate) fn place(&self, slot: Slot) -> Option<(usize, usize)> {
        match slot {
            Slot::Column(at) => self.columns.get(at).copied(),
            Slot::RowId => None,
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
    /// for them. Only the first `most` are needed, and there may be more.
    ///
    /// The parts of `filter` are tested as soon as a row has what they name,
    /// so that the rows they leave out are not joined with anything. See
    /// [`Tests`] for which parts can be. They are tested as rows are joined,
    /// so there have to be several sources.
    pub(crate) fn joined(
        &self,
        joins: Vec<Joining>,
        filter: Option<&Condition>,
        most: usize,
    ) -> Result<Joined<'_>, FerrousDBError> {
        debug_assert!(self.are_several());
        let Some(first) = self.sources.first() else {
            return Ok(Joined {
                width: 0,
                rows: Vec::new(),
                columns: &self.columns,
            });
        };
        let last_to_fail = last_to_fail(&joins);
        let tests = Tests::new(self, filter, last_to_fail);
        let found = self.found_first(&tests, last_to_fail, filter);
        let rows = &first.table.rows;
        let mut joined = Joined {
            width: 1,
            rows: match &found {
                Some(found) => {
                    let rows = filter::rows_at(rows, &found.places);
                    rows.map(|(_, row)| Some(row)).collect()
                }
                None => rows.iter().map(Some).collect(),
            },
            columns: &self.columns,
        };
        filter::count_read(joined.rows.len());
        // What comes after the last one takes the rows as they are.
        let last = joins.len();
        for (at, Joining { kind, on }) in (1..).zip(joins) {
            let most = if at == last { most } else { usize::MAX };
            joined = self.join(joined, at, kind, on.transpose()?, &tests, most)?;
        }
        Ok(joined)
    }

    /// What an index of the first source finds of its rows for `filter`, if
    /// one does and there is nothing that may fail for the rows it leaves out.
    /// The others are tested when they are joined: a row is read once, for
    /// all that is asked of it.
    fn found_first(
        &self,
        tests: &Tests,
        last_to_fail: usize,
        filter: Option<&Condition>,
    ) -> Option<Found<'a>> {
        let first = self.sources.first()?;
        let looked_up = filter.filter(|_| tests.whole && last_to_fail == 0)?;
        filter::found(&first.table, &first.indexes, looked_up, None)
    }

    /// How the rows of each source are found when they are joined: those of
    /// the first by an index or by reading them all, and those of each of the
    /// others by what its `ON` says they are equal to.
    pub(crate) fn how_joined(
        &self,
        joins: &[Joining],
        filter: Option<&Condition>,
    ) -> (Option<Found<'a>>, Vec<HowFound<'a>>) {
        let last_to_fail = last_to_fail(joins);
        let tests = Tests::new(self, filter, last_to_fail);
        let first = self.found_first(&tests, last_to_fail, filter);
        let mut others = Vec::with_capacity(joins.len());
        for (at, joining) in (1..).zip(joins) {
            others.push(HowFound::of(self, at, joining.condition()));
        }
        (first, others)
    }

    /// The last of the sources that a condition names, or the first if it
    /// names none. One that names what is of no source needs them all.
    fn last_source(&self, condition: &Condition) -> usize {
        let mut last = 0;
        condition.each_column(&mut |column| {
            let source = match column.slot {
                Some(Slot::Column(at)) => self.columns.get(at).map(|(source, _)| *source),
                _ => None,
            };
            last = last.max(source.unwrap_or(self.sources.len().saturating_sub(1)));
        });
        last
    }

    /// The rows of `left` with those of the source at `at`, as `on` says they
    /// go together. No more are looked for once there are `most`.
    ///
    /// As a part of the function that calls it, it was measured to take 15%
    /// longer to join two tables by an index.
    #[inline(never)]
    fn join<'r>(
        &'r self,
        left: Joined<'r>,
        at: usize,
        kind: JoinKind,
        on: Option<Condition>,
        tests: &Tests,
        most: usize,
    ) -> Result<Joined<'r>, FerrousDBError> {
        let right = &self.sources[at];
        let rows = &right.table.rows;
        let finder = Finder::new(self, at, on.as_ref());
        let tests = (tests.of(at - 1), tests.of(at));
        // The rows of the first source were not tested when they were found.
        let (first, tests) = (tests.0.filter(|_| at == 1), tests.1);
        let keeps = |row: JoinedRow| tests.as_ref().map_or(Ok(true), |tests| tests.keeps(row));

        let mut joined = Vec::new();
        let mut one: Vec<Option<&Row>> = Vec::with_capacity(left.width + 1);
        let columns = self.columns.as_slice();
        let enough = most.saturating_mul(left.width + 1);
        for row in left.rows.chunks(left.width) {
            if joined.len() >= enough {
                break;
            }
            stop::tick()?;
            let record = JoinedRow {
                parts: row,
                columns,
            };
            if matches!(&first, Some(first) if !first.keeps(record)?) {
                continue;
            }
            let mut is_alone = true;
            finder.each(row, rows.len(), &mut |position| {
                stop::tick()?;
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
                if keeps(record)? {
                    joined.extend(&one);
                }
                Ok::<(), FerrousDBError>(())
            })?;
            if is_alone && kind == JoinKind::Left {
                one.clear();
                one.extend(row);
                one.push(None);
                let record = JoinedRow {
                    parts: &one,
                    columns,
                };
                if keeps(record)? {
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

/// When the parts of a `WHERE` are tested, as rows are put together.
///
/// A part that never fails is tested when a row has the last source that it
/// names, and the row goes no further if the part is not true for it. What is
/// put together afterwards, from left to right, are only the rows that are
/// left, which have the same order as they would.
///
/// A row that goes no further is not tested by what comes after, so nothing
/// of that may fail, or the statement would go through where it has to fail:
///
/// - An `ON` that may fail keeps the parts for when it has been tested.
/// - A part that may fail keeps those written after it for the end, as the
///   whole `WHERE` is then tested on the rows of all the sources, the way it is
///   written. The parts before it leave out only the rows they are false for:
///   `AND` goes past one that is unknown, to what may fail.
struct Tests<'c> {
    /// The parts to test on a row once it has each source, in the order they
    /// are written.
    parts: Vec<Vec<&'c Condition>>,
    /// Whether the parts are the whole `WHERE`, so that a row needs them all
    /// to be true.
    whole: bool,
    /// The whole `WHERE`, to test in the end when the parts are not all of it.
    rest: Option<&'c Condition>,
}

impl<'c> Tests<'c> {
    /// Those of `filter` on `sources`, the last of whose `ON`s that may fail
    /// is that of the source at `last_to_fail`. It is 0 if none may.
    fn new(sources: &Sources, filter: Option<&'c Condition>, last_to_fail: usize) -> Self {
        let count = sources.sources.len();
        let mut parts = vec![Vec::new(); count];
        let Some(filter) = filter else {
            return Tests {
                parts,
                whole: true,
                rest: None,
            };
        };
        let written = filter.parts();
        let sure = written.iter().take_while(|part| part.never_fails()).count();
        let whole = sure == written.len();
        for part in &written[..sure] {
            let at = sources.last_source(part).max(last_to_fail);
            // The whole of it tests the rows of all the sources anyway.
            if whole || at + 1 < count {
                parts[at].push(*part);
            }
        }
        // With nothing to test before the rows have all the sources, the
        // whole of it is tested on them as it is written.
        let last = count.saturating_sub(1);
        if parts[..last].iter().all(Vec::is_empty) {
            parts[last].clear();
            return Tests {
                parts,
                whole,
                rest: Some(filter),
            };
        }
        Tests {
            parts,
            whole,
            rest: (!whole).then_some(filter),
        }
    }

    /// What is tested on the rows that have the sources up to the one at
    /// `at`, if anything is.
    fn of(&self, at: usize) -> Option<Step<'_, 'c>> {
        let step = Step {
            parts: &self.parts[at],
            whole: self.whole,
            rest: self.rest.filter(|_| at + 1 == self.parts.len()),
        };
        (!step.parts.is_empty() || step.rest.is_some()).then_some(step)
    }
}

/// The tests of the rows that have the sources up to one of them.
struct Step<'t, 'c> {
    parts: &'t [&'c Condition],
    whole: bool,
    /// The whole `WHERE`, if these are the rows of all the sources and the
    /// parts are not all of it.
    rest: Option<&'c Condition>,
}

impl Step<'_, '_> {
    /// Whether a row goes on to be joined with more, or is in the result if
    /// it has all the sources.
    #[inline]
    fn keeps(&self, row: JoinedRow) -> Result<bool, FerrousDBError> {
        for part in self.parts {
            match part.test(row)? {
                Some(true) => {}
                Some(false) => return Ok(false),
                None if self.whole => return Ok(false),
                None => {}
            }
        }
        match self.rest {
            Some(rest) => rest.matches(row),
            None => Ok(true),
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
    fn of(sources: &Sources<'s>, at: usize, on: Option<&Condition>) -> Self {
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
        for (left, position) in &pairs {
            let table = &source.table;
            if let Some(index) = filter::index_of(table, &source.indexes, *position, false) {
                return HowFound::Index(*left, *position, index);
            }
        }
        if !pairs.is_empty() {
            return HowFound::Hash(pairs);
        }
        match on.and_then(|on| computed_key(sources, at, on)) {
            Some((key, position)) => {
                let index = filter::index_of(&source.table, &source.indexes, position, false);
                HowFound::Computed(key, position, index)
            }
            None => HowFound::All,
        }
    }
}

/// A column of the source at `at` whose stored type is INTEGER, and what `on`
/// says it has to be equal to, when that is computed from the sources before
/// it alone and is the same each time it is computed: `p.id = o.id % 100`.
///
/// Only an INTEGER: a text has a collation and a REAL can be equal to an
/// INTEGER, which a table of the values would tell apart.
///
/// And only when no other part of `on` may fail: the rows that are not looked
/// up are not tested, and `ON 1 / a.n > 0 AND b.id = a.id + 1` has to fail for
/// a row of `a` that goes with none of `b`. What the column is equal to may
/// fail, as the [`Finder`] then asks the `ON` of every row.
fn computed_key(sources: &Sources, at: usize, on: &Condition) -> Option<(Scalar, usize)> {
    let source_of = |column: &Column| match column.slot {
        Some(Slot::Column(place)) => sources.columns.get(place).copied(),
        _ => None,
    };
    let is_key = |key: &Scalar| {
        let mut is_before = true;
        key.visit(&mut |scalar| match scalar {
            Scalar::Column(column) => {
                is_before &= source_of(column).is_some_and(|(source, _)| source < at);
            }
            Scalar::Aggregate(_) => is_before = false,
            _ => {}
        });
        is_before && key.volatile().is_none() && !key.is_random()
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

/// Finds the rows of a source that may go with one of those before it.
enum Finder<'s> {
    /// All of them may.
    All,
    /// The columns on the left, and the rows by what they have to be equal to.
    Hash(Vec<(usize, usize)>, HashMap<Vec<&'s DataType>, Vec<usize>>),
    /// The same for one column that has an index.
    Index((usize, usize), &'s Index),
    /// What is computed from the row on the left, and the rows by the INTEGER
    /// that it has to be equal to.
    Computed(Scalar, ByInteger<'s>, &'s [(usize, usize)]),
}

/// Where the rows of each value of an INTEGER column are.
enum ByInteger<'s> {
    Index(&'s Index),
    Hash(HashMap<i64, Vec<usize>>),
}

impl<'s> Finder<'s> {
    fn new(sources: &'s Sources, at: usize, on: Option<&Condition>) -> Self {
        let source = &sources.sources[at];
        match HowFound::of(sources, at, on) {
            HowFound::All => Finder::All,
            HowFound::Index(left, _, index) => Finder::Index(left, index),
            HowFound::Hash(pairs) => {
                let mut found: HashMap<Vec<&DataType>, Vec<usize>> = HashMap::new();
                for (at, row) in source.table.rows.iter().enumerate() {
                    let key = pairs.iter().map(|(_, position)| row.get(*position));
                    // NULL is equal to nothing.
                    if let Some(key) = key.collect() {
                        found.entry(key).or_default().push(at);
                    }
                }
                Finder::Hash(pairs.into_iter().map(|(left, _)| left).collect(), found)
            }
            HowFound::Computed(key, _, Some(index)) => {
                Finder::Computed(key, ByInteger::Index(index), &sources.columns)
            }
            HowFound::Computed(key, position, None) => {
                let mut found: HashMap<i64, Vec<usize>> = HashMap::new();
                for (at, row) in source.table.rows.iter().enumerate() {
                    match row.get(position) {
                        Some(DataType::Integer(number)) => {
                            found.entry(*number).or_default().push(at)
                        }
                        // NULL is equal to nothing.
                        None => {}
                        // Not what the type of the column says: the ON is
                        // asked of every row.
                        Some(_) => return Finder::All,
                    }
                }
                Finder::Computed(key, ByInteger::Hash(found), &sources.columns)
            }
        }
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
        let mut all = || {
            filter::count_read(count);
            (0..count).try_for_each(&mut *visit)
        };
        let found = match self {
            Finder::All => return all(),
            Finder::Computed(key, by, columns) => {
                let record = JoinedRow {
                    parts: left,
                    columns,
                };
                match key.eval(record) {
                    Ok(Some(value)) => match (value.as_ref(), by) {
                        (DataType::Integer(_), ByInteger::Index(index)) => index.find(&value),
                        (DataType::Integer(number), ByInteger::Hash(found)) => found.get(number),
                        // A number of another type can be equal to an INTEGER.
                        _ => return all(),
                    },
                    // NULL is equal to nothing.
                    Ok(None) => None,
                    // What fails is for the ON to say, as it is written: of
                    // every row, and of none if there is none.
                    Err(_) => return all(),
                }
            }
            Finder::Hash(columns, positions) => {
                let key: Option<Vec<&DataType>> = columns.iter().map(value).collect();
                key.and_then(|key| positions.get(&key))
            }
            Finder::Index(column, index) => value(column).and_then(|value| index.find(value)),
        };
        let mut found = found.into_iter().flatten();
        found.try_for_each(|position| {
            filter::count_read(1);
            visit(*position)
        })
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
