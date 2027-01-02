//! Going through the rows that a [`Plan`] puts together.

use std::{cell::OnceCell, ops::Range, slice};

use super::{
    places::{same, Places, Walk},
    plan::{Part, Plan, Stage},
    HowFound, Joined, JoinedRow, Sources,
};
use crate::core::{
    condition::converted,
    error_handling::FerrousDBError,
    filter,
    index::Index,
    row::{DataType, Row, Slot},
    scalar::Scalar,
    stop,
};

/// Finds the rows of a source that may go with those before it.
enum Finder<'s> {
    /// All of them may.
    All,
    /// All of these.
    Some(Vec<usize>),
    /// Those in a table of them by what they have to be equal to: where that
    /// is on the left, and the column of each.
    Hash(Vec<((usize, usize), usize)>, Places),
    Index((usize, usize), &'s Index, &'static str),
    /// By what is computed from those before it, in a column of INTEGERs.
    Computed(Scalar, usize, ByInteger<'s>),
}

enum ByInteger<'s> {
    Index(&'s Index),
    Hash(Places),
}

/// The rows that are still to be looked at of a source.
enum Cursor<'f> {
    All(Range<usize>),
    Some(slice::Iter<'f, usize>),
    Hash(&'f [((usize, usize), usize)], &'f Places, Walk),
    /// Those of a list whose column has to be equal to a number.
    Number(usize, DataType, &'f Places, Walk),
}

/// What is being done with one of the sources.
struct Turn<'f> {
    cursor: Cursor<'f>,
    /// Whether none of its rows went with those before it so far.
    is_alone: bool,
    /// Whether the rows are more than what was asked for, which has to be
    /// tested then, and so has what is said of each alone.
    asks: bool,
}

/// The rows that a plan makes of those of the sources, in the order of the
/// `FROM`, or in any if `in_order` is false. No more are looked for once there
/// are `most`.
pub(super) fn walk<'r>(
    sources: &'r Sources,
    plan: &Plan<'_, 'r>,
    most: usize,
    in_order: bool,
) -> Result<Joined<'r>, FerrousDBError> {
    let width = sources.sources.len();
    let mut joined = Joined {
        width,
        rows: Vec::new(),
        columns: &sources.columns,
    };
    let stages = plan.stages.as_slice();
    if plan.is_empty || stages.is_empty() {
        return Ok(joined);
    }
    let is_sorted = plan.is_as_written || !in_order && plan.rest.is_none();
    let most = if plan.is_as_written { most } else { usize::MAX };
    let mut sorted = Sorted::new(sources, !is_sorted);

    let finders: Vec<OnceCell<Finder>> = stages.iter().map(|_| OnceCell::new()).collect();
    let mut parts: Vec<Option<&Row>> = vec![None; width];
    let mut places = vec![0; width];
    let mut turns: Vec<Turn> = Vec::with_capacity(width);
    let mut count = 0;
    // Whether the row that there is so far is to be joined with the next
    // source. If not, the last one it has is to give another.
    let mut goes_on = true;
    while count < most {
        if goes_on {
            goes_on = false;
            let at = turns.len();
            let finder = match finders[at].get() {
                Some(finder) => finder,
                None => {
                    let made = Finder::new(sources, &stages[at])?;
                    finders[at].get_or_init(|| made)
                }
            };
            turns.push(finder.turn(sources, &stages[at], &parts)?);
        }
        let at = turns.len() - 1;
        let source = stages[at].source;
        match turns[at].next(sources, &stages[at], &mut parts)? {
            None => {
                turns.pop();
                if at == 0 {
                    break;
                }
            }
            Some(place) => {
                places[source] = place;
                if at + 1 < stages.len() {
                    goes_on = true;
                    continue;
                }
                if let Some(rest) = plan.rest.filter(|_| plan.is_as_written) {
                    let record = JoinedRow {
                        parts: &parts,
                        columns: &sources.columns,
                    };
                    if !rest.matches(record)? {
                        continue;
                    }
                }
                joined.rows.extend_from_slice(&parts);
                sorted.add(&places);
                count += 1;
            }
        }
    }
    if !is_sorted {
        joined.rows = sorted.sort(joined.rows, width);
    }
    if let Some(rest) = plan.rest.filter(|_| !plan.is_as_written) {
        let mut kept = Vec::new();
        for parts in joined.rows.chunks(width) {
            stop::tick()?;
            let record = JoinedRow {
                parts,
                columns: &sources.columns,
            };
            if rest.matches(record)? {
                kept.extend_from_slice(parts);
            }
        }
        joined.rows = kept;
    }
    Ok(joined)
}

impl<'f> Turn<'f> {
    /// The place of the next row of the source that goes with those in
    /// `parts`, where it is put, or `None` after the last one. The place of no
    /// row is 0.
    #[inline]
    fn next<'r>(
        &mut self,
        sources: &'r Sources,
        stage: &Stage,
        parts: &mut [Option<&'r Row>],
    ) -> Result<Option<usize>, FerrousDBError> {
        let rows = sources.sources[stage.source].table.rows.as_slice();
        loop {
            let place = match &mut self.cursor {
                Cursor::All(range) => range.next(),
                Cursor::Some(places) => places.next().copied(),
                Cursor::Hash(pairs, places, walk) => loop {
                    let Some(place) = places.next(walk) else {
                        break None;
                    };
                    // Those that are not known to be equal are tested.
                    if self.asks || are_equal(pairs, parts, &rows[place]) {
                        break Some(place);
                    }
                },
                Cursor::Number(column, number, places, walk) => loop {
                    let Some(place) = places.next(walk) else {
                        break None;
                    };
                    let value = rows[place].get(*column);
                    if value.is_some_and(|value| same(value, number)) {
                        break Some(place);
                    }
                },
            };
            let Some(place) = place else {
                if !(stage.is_left && self.is_alone) {
                    return Ok(None);
                }
                self.is_alone = false;
                parts[stage.source] = None;
                return match keep(&stage.tests, sources, parts)? {
                    true => Ok(Some(0)),
                    false => Ok(None),
                };
            };
            stop::tick()?;
            filter::count_read(1);
            parts[stage.source] = rows.get(place);
            if self.asks {
                let is_kept = keep(&stage.asked, sources, parts)?;
                if !is_kept || !keep(&stage.own, sources, parts)? {
                    continue;
                }
            }
            if !keep(&stage.on, sources, parts)? {
                continue;
            }
            self.is_alone = false;
            if keep(&stage.tests, sources, parts)? {
                return Ok(Some(place));
            }
        }
    }
}

/// Whether what is put together goes on.
#[inline]
fn keep(tests: &[Part], sources: &Sources, parts: &[Option<&Row>]) -> Result<bool, FerrousDBError> {
    for test in tests {
        let record = JoinedRow {
            parts,
            columns: &sources.columns,
        };
        if !test.keeps(record)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// What a row so far has in a column.
#[inline]
pub(super) fn value<'r>(
    parts: &[Option<&'r Row>],
    (source, position): (usize, usize),
) -> Option<&'r DataType> {
    parts[source]?.get(position)
}

#[inline]
pub(super) fn are_equal(
    pairs: &[((usize, usize), usize)],
    parts: &[Option<&Row>],
    row: &Row,
) -> bool {
    pairs.iter().all(
        |(left, position)| match (value(parts, *left), row.get(*position)) {
            (Some(left), Some(right)) => same(left, right),
            _ => false,
        },
    )
}

impl<'s> Finder<'s> {
    fn new<'r>(sources: &'r Sources, stage: &Stage<'_, 's>) -> Result<Self, FerrousDBError> {
        let table = &sources.sources[stage.source].table;
        let rows = table.rows.as_slice();
        let mut parts = vec![None; stage.source + 1];
        let mut is_kept = |row: &'r Row| {
            stop::tick()?;
            if stage.own.is_empty() {
                return Ok(true);
            }
            // As a row of the join, of which it is the only part.
            parts[stage.source] = Some(row);
            keep(&stage.own, sources, &parts)
        };
        let found = stage.found.as_ref().map(|found| found.places.as_slice());
        let mut places = |columns: &[usize]| {
            let columns = columns.iter().copied();
            match found {
                Some(found) => Places::new(rows, found.iter().copied(), columns, &mut is_kept),
                None => Places::new(rows, 0..rows.len(), columns, &mut is_kept),
            }
        };
        Ok(match &stage.how {
            HowFound::All => {
                if stage.own.is_empty() && found.is_none() {
                    return Ok(Finder::All);
                }
                let mut kept = Vec::new();
                let mut add = |at: usize| {
                    if is_kept(&rows[at])? {
                        kept.push(at);
                    }
                    Ok::<(), FerrousDBError>(())
                };
                match found {
                    Some(found) => found.iter().try_for_each(|at| add(*at))?,
                    None => (0..rows.len()).try_for_each(add)?,
                }
                Finder::Some(kept)
            }
            HowFound::Hash(pairs) => {
                let columns: Vec<usize> = pairs.iter().map(|(_, position)| *position).collect();
                Finder::Hash(pairs.clone(), places(&columns)?)
            }
            HowFound::Index(left, position, index) => {
                let kind = table.type_at(Slot::Column(*position));
                Finder::Index(*left, index, kind.unwrap_or_default())
            }
            HowFound::Computed(key, position, index) => {
                let by = match index {
                    Some(index) => ByInteger::Index(index),
                    None => ByInteger::Hash(places(&[*position])?),
                };
                Finder::Computed(key.clone(), *position, by)
            }
        })
    }

    /// The rows that may go with what there is so far.
    fn turn<'f>(
        &'f self,
        sources: &Sources,
        stage: &Stage,
        parts: &[Option<&Row>],
    ) -> Result<Turn<'f>, FerrousDBError> {
        let count = sources.sources[stage.source].table.rows.len();
        // Whether those that are not known to be equal are to be kept.
        let is_loose = stage.asked.iter().any(|part| !part.is_strict);
        let found = |places: Option<&'f Vec<usize>>| {
            Cursor::Some(places.map(Vec::as_slice).unwrap_or_default().iter())
        };
        let (cursor, asks) = match self {
            Finder::All => (Cursor::All(0..count), false),
            Finder::Some(places) => (Cursor::Some(places.iter()), false),
            Finder::Hash(pairs, places) => {
                let values = pairs.iter().map(|(left, _)| value(parts, *left));
                match is_loose && values.clone().any(|value| value.is_none()) {
                    true => (Cursor::All(0..count), true),
                    false => {
                        let walk = places.of(values, is_loose);
                        (Cursor::Hash(pairs, places, walk), is_loose)
                    }
                }
            }
            Finder::Index(left, index, kind) => match value(parts, *left) {
                Some(value) if value.get_type() == *kind => (found(index.find(value)), false),
                // Equal to a number of another type, if that can be it.
                Some(value) => {
                    let value = Some(value).filter(|value| {
                        matches!(value, DataType::Integer(_) | DataType::Real(_))
                            && matches!(*kind, "INTEGER" | "REAL")
                    });
                    let value = value.and_then(|value| converted(kind, value.clone()));
                    (found(value.and_then(|value| index.find(&value))), false)
                }
                None if is_loose => (Cursor::All(0..count), true),
                None => (found(None), false),
            },
            Finder::Computed(key, position, by) => {
                let record = JoinedRow {
                    parts,
                    columns: &sources.columns,
                };
                match (
                    key.eval(record).map(|key| key.map(|key| key.into_owned())),
                    by,
                ) {
                    (Ok(Some(number @ DataType::Integer(_))), ByInteger::Index(index)) => {
                        (found(index.find(&number)), false)
                    }
                    (Ok(Some(number @ DataType::Integer(_))), ByInteger::Hash(places)) => {
                        let walk = places.of(std::iter::once(Some(&number)), false);
                        (Cursor::Number(*position, number, places, walk), false)
                    }
                    // NULL is equal to nothing.
                    (Ok(None), _) => (found(None), false),
                    // A number of another type can be equal to an INTEGER. And
                    // what fails is for the condition to say, as it is
                    // written: of every row, and of none if there is none.
                    _ => (Cursor::All(0..count), true),
                }
            }
        };
        Ok(Turn {
            cursor,
            is_alone: true,
            asks,
        })
    }
}

/// The places of rows that were not put together in the order of the `FROM`,
/// to put them in it.
struct Sorted {
    /// How many bits the place of each source takes, if they all fit in one
    /// number.
    bits: Option<Vec<u32>>,
    keys: Vec<u64>,
    places: Vec<u32>,
    is_needed: bool,
}

impl Sorted {
    fn new(sources: &Sources, is_needed: bool) -> Self {
        let sizes = sources.sources.iter().map(|one| one.table.rows.len());
        let bits: Vec<u32> = sizes
            .map(|rows| usize::BITS - rows.leading_zeros())
            .collect();
        Sorted {
            bits: (bits.iter().sum::<u32>() <= u64::BITS).then_some(bits),
            keys: Vec::new(),
            places: Vec::new(),
            is_needed,
        }
    }

    #[inline]
    fn add(&mut self, places: &[usize]) {
        if !self.is_needed {
            return;
        }
        match &self.bits {
            Some(bits) => {
                let places = places.iter().zip(bits);
                let key = places.fold(0u64, |key, (&place, &bits)| {
                    // One source alone can need them all.
                    key.checked_shl(bits).unwrap_or(0) | place as u64
                });
                self.keys.push(key);
            }
            None => self.places.extend(places.iter().map(|place| *place as u32)),
        }
    }

    /// The same rows, each of `width` parts, in the order of their places.
    fn sort(self, rows: Vec<Option<&Row>>, width: usize) -> Vec<Option<&Row>> {
        let count = rows.len() / width.max(1);
        let order: Vec<usize> = match self.bits {
            Some(_) => {
                let mut keys: Vec<(u64, usize)> = self.keys.into_iter().zip(0..).collect();
                // Rows that are in order in part are put in order faster so.
                keys.sort();
                keys.into_iter().map(|(_, at)| at).collect()
            }
            None => {
                let places = |at: usize| &self.places[at * width..(at + 1) * width];
                let mut order: Vec<usize> = (0..count).collect();
                order.sort_by(|one, other| places(*one).cmp(places(*other)));
                order
            }
        };
        let mut sorted = Vec::with_capacity(rows.len());
        for at in order {
            sorted.extend_from_slice(&rows[at * width..(at + 1) * width]);
        }
        sorted
    }
}
