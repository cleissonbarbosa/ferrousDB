//! How a join is done: in which order the sources are put together, and how
//! the rows of each are found.

use super::{computed_key, last_to_fail, sure::fails_for_none, HowFound, Joining, Sources};
use crate::core::{
    condition::{comparable, Comparison, Condition},
    error_handling::FerrousDBError,
    filter::{self, Found},
    index::Index,
    join_order::{self, End, Link, Node},
    query::JoinKind,
    row::{DataType, Row, Slot},
    scalar::{Column, Record, Scalar},
    table::Constraint,
    wanted,
};

/// How many of the rows of a table are looked at to guess what is not known
/// of it without reading it all.
const SAMPLE: usize = 64;

/// How the rows of the sources are put together.
///
/// # What is tested early
///
/// A part of the `WHERE` (what its `AND`s join) that never fails is tested as
/// soon as a row has the sources it names, and the row goes no further if the
/// part is not true for it. So is a part of the `ON` of a `JOIN`, which says
/// the same there. Those that say that two columns are equal also tell where
/// the rows of one of the sources are.
///
/// A row that goes no further is not tested by what comes after, so nothing
/// of that may fail, or the statement would go through where it has to fail:
///
/// - An `ON` that may fail keeps the order of the `FROM`, and the parts for
///   when it has been tested.
/// - A part that may fail keeps those written after it for the end, as the
///   whole `WHERE` is then tested on the rows of all the sources, the way it is
///   written. The parts before it leave out only the rows they are false for:
///   `AND` goes past one that is unknown, to what may fail. One that is found
///   to fail for none of the rows that there are is as one that never does.
pub(super) struct Plan<'p, 's> {
    /// The sources in the order they are put together.
    pub(super) stages: Vec<Stage<'p, 's>>,
    /// Whether that is the order of the `FROM`. If it is not, the rows are not
    /// in the order that they have to be.
    pub(super) is_as_written: bool,
    /// The whole `WHERE`, to test in the end when the parts are not all of it.
    pub(super) rest: Option<&'p Condition>,
    /// Whether something that is the same for all the rows leaves none.
    pub(super) is_empty: bool,
}

/// How one of the sources is put together with those before it.
pub(super) struct Stage<'p, 's> {
    pub(super) source: usize,
    /// Whether a row that none of its rows goes with is kept without one.
    pub(super) is_left: bool,
    /// Where an index finds the rows that may be kept, before they are looked
    /// for by what those before it have.
    pub(super) found: Option<Found<'s>>,
    pub(super) how: HowFound<'s>,
    /// What `how` is the answer to. Its rows need no test of it, but where
    /// all of them are read instead.
    pub(super) asked: Vec<Part<'p>>,
    /// What is said of its rows alone. Those it leaves out go with nothing.
    pub(super) own: Vec<Part<'p>>,
    /// What tells whether one of its rows goes with those before it.
    pub(super) on: Vec<Part<'p>>,
    /// What is tested on what is put together.
    pub(super) tests: Vec<Part<'p>>,
}

/// A part of the `WHERE` or of an `ON`.
#[derive(Clone)]
pub(super) struct Part<'p> {
    pub(super) condition: &'p Condition,
    /// Whether a row needs it to be true. Otherwise it only must not be
    /// false.
    pub(super) is_strict: bool,
    /// The sources it names.
    of: Vec<usize>,
    /// The source and the position there of two columns, if it says that they
    /// are equal.
    equal: Option<[(usize, usize); 2]>,
}

impl<'p> Part<'p> {
    fn new(sources: &Sources, condition: &'p Condition, is_strict: bool) -> Self {
        let mut of = Vec::new();
        condition.each_column(&mut |column| match place(sources, column) {
            Some((source, _)) => of.push(source),
            // What is of none needs them all.
            None => of.extend(0..sources.sources.len()),
        });
        of.sort_unstable();
        of.dedup();
        let equal = match condition {
            Condition::Compare(Scalar::Column(one), Comparison::Eq, Scalar::Column(other)) => {
                equal(sources, one, other)
            }
            _ => None,
        };
        Part {
            condition,
            is_strict,
            of,
            equal,
        }
    }

    /// Whether a row goes on.
    #[inline]
    pub(super) fn keeps<'r, R: Record<'r>>(&self, row: R) -> Result<bool, FerrousDBError> {
        Ok(match self.condition.test(row)? {
            Some(holds) => holds,
            None => !self.is_strict,
        })
    }

    /// Whether it leaves out every row that has no part of `source`: it is not
    /// true of a column that is NULL.
    fn needs(&self, sources: &Sources, source: usize) -> bool {
        let is_of_it = |scalar: &Scalar| match scalar {
            Scalar::Column(column) => place(sources, column).is_some_and(|(of, _)| of == source),
            _ => false,
        };
        let is_known = match self.condition {
            Condition::Compare(left, _, right) => is_of_it(left) || is_of_it(right),
            Condition::In { operand, .. } | Condition::Between { operand, .. } => is_of_it(operand),
            Condition::IsNull { operand, negated } => *negated && is_of_it(operand),
            _ => false,
        };
        self.is_strict && is_known
    }

    /// Where the column of `source` is there, and where the other one is, if
    /// it says that they are equal.
    fn equal_to(&self, source: usize) -> Option<(usize, (usize, usize))> {
        match self.equal? {
            [(one, position), other] if one == source => Some((position, other)),
            [other, (one, position)] if one == source => Some((position, other)),
            _ => None,
        }
    }
}

/// The source of a column, and where it is there.
fn place(sources: &Sources, column: &Column) -> Option<(usize, usize)> {
    sources.place(column.slot?)
}

/// Where two columns of different sources are, if their values can be equal.
pub(super) fn equal(
    sources: &Sources,
    one: &Column,
    other: &Column,
) -> Option<[(usize, usize); 2]> {
    let places = [place(sources, one)?, place(sources, other)?];
    let kind = |(source, position): (usize, usize)| {
        let table = &sources.sources.get(source)?.table;
        table.type_at(Slot::Column(position))
    };
    let can_be = comparable(kind(places[0])?, kind(places[1])?);
    (can_be && places[0].0 != places[1].0).then_some(places)
}

impl<'p, 's> Plan<'p, 's> {
    /// How `joins` put the sources together for `filter`. Only the first
    /// `most` rows are needed.
    pub(super) fn new(
        sources: &Sources<'s>,
        joins: &'p [Joining],
        filter: Option<&'p Condition>,
        most: usize,
    ) -> Result<Self, FerrousDBError> {
        let count = sources.sources.len();
        let last_to_fail = last_to_fail(joins);
        let join = |source: usize| joins.get(source.wrapping_sub(1));
        let on = |source: usize| join(source).and_then(Joining::condition);
        let mut is_left: Vec<bool> = (0..count)
            .map(|source| join(source).is_some_and(|join| join.kind == JoinKind::Left))
            .collect();

        let written = filter.map(Condition::parts).unwrap_or_default();
        let mut sure = written.iter().take_while(|part| part.never_fails()).count();
        // Where those after one that may fail say what goes together, it is
        // worth looking at whether that does for the rows that there are.
        let joins_some = |part: &&Condition| Part::new(sources, part, true).of.len() > 1;
        if written[sure..].iter().any(joins_some) {
            let after = written[sure..].iter();
            sure += after
                .take_while(|part| fails_for_none(sources, part))
                .count();
        }
        let whole = sure == written.len();
        let parts = written[..sure].iter();
        let mut parts: Vec<Part> = parts.map(|part| Part::new(sources, part, whole)).collect();
        // From the last one, as those after a source may say what needs it to
        // have a row, and then it is joined as with a JOIN.
        for source in (last_to_fail + 1..count).rev() {
            is_left[source] &= !parts.iter().any(|part| part.needs(sources, source));
            if !is_left[source] {
                let said = on(source).map(Condition::parts).unwrap_or_default();
                parts.extend(said.into_iter().map(|part| Part::new(sources, part, true)));
            }
        }

        let mut is_empty = false;
        if last_to_fail == 0 {
            let mut failed = Ok(());
            parts.retain(|part| {
                if part.of.is_empty() {
                    let nothing = Row {
                        id: 0,
                        values: Vec::new(),
                    };
                    match part.keeps(&nothing) {
                        Ok(keeps) => is_empty |= !keeps,
                        Err(err) => failed = Err(err),
                    }
                }
                !part.of.is_empty()
            });
            failed?;
        }

        let mut lefts: Vec<Vec<Part>> = vec![Vec::new(); count];
        for source in last_to_fail + 1..count {
            if is_left[source] {
                let said = on(source).map(Condition::parts).unwrap_or_default();
                let said = said.into_iter().map(|part| Part::new(sources, part, true));
                lefts[source] = said.collect();
            }
        }

        // What is said of each source alone, and what an index finds for it.
        let own = (0..count).map(|source| {
            let said = match is_left[source] {
                true => &lefts[source],
                false => &parts,
            };
            let own = said.iter().filter(|part| part.of == [source]);
            own.filter(|_| source > last_to_fail || last_to_fail == 0)
                .cloned()
                .collect()
        });
        let own: Vec<Vec<Part>> = own.collect();
        let found = own.iter().enumerate();
        let mut found: Vec<Option<Found>> = found
            .map(|(source, own)| found_of(sources, source, own))
            .collect();

        let order = match last_to_fail == 0 && count <= join_order::MOST && !is_empty {
            true => {
                let pairs = parts.iter().chain(lefts.iter().flatten());
                let pairs: Vec<_> = pairs.filter_map(|part| part.equal).collect();
                let known = Known {
                    own: &own,
                    found: &found,
                    after: (lefts.iter().enumerate())
                        .map(|(source, said)| {
                            let of = said.iter().flat_map(|part| &part.of);
                            let of = of.filter(|other| **other != source);
                            of.fold(0, |after, other| after | 1 << other)
                        })
                        .collect(),
                    is_left: &is_left,
                };
                ordered(sources, &pairs, &known, most)?
            }
            false => (0..count).collect(),
        };
        let is_as_written = order.iter().enumerate().all(|(at, source)| at == *source);
        let mut stage_of = vec![0; count];
        for (at, source) in order.iter().enumerate() {
            stage_of[*source] = at;
        }
        // The parts that are tested once a row has each of the sources.
        let mut tested: Vec<Vec<Part>> = vec![Vec::new(); count];
        for part in parts {
            let last = part.of.iter().map(|source| stage_of[*source]).max();
            tested[last.unwrap_or(0).max(last_to_fail)].push(part);
        }

        let mut stages = Vec::with_capacity(count);
        for (at, (&source, parts)) in order.iter().zip(tested).enumerate() {
            let mut stage = Stage {
                source,
                is_left: is_left[source],
                found: found[source].take(),
                how: HowFound::All,
                asked: Vec::new(),
                own: Vec::new(),
                on: Vec::new(),
                tests: Vec::new(),
            };
            let may_fail = at > 0 && at <= last_to_fail;
            if may_fail {
                if let Some(on) = on(source) {
                    stage.how = HowFound::of(sources, source, on);
                    stage.on.push(Part::new(sources, on, true));
                }
                stage.tests = parts;
            } else {
                let said = match stage.is_left {
                    true => {
                        stage.tests = parts;
                        std::mem::take(&mut lefts[source])
                    }
                    false => parts,
                };
                stage.find(sources, said);
            }
            // Without an index its rows are gone through once, and tested then.
            if at == 0 && stage.found.is_none() {
                stage.tests.append(&mut stage.own);
            }
            stages.push(stage);
        }
        // The whole of it is tested on the rows of all the sources anyway.
        if let Some(last) = stages.last_mut().filter(|_| !whole && is_as_written) {
            last.tests.retain(|part| part.is_strict);
        }
        Ok(Plan {
            stages,
            is_as_written,
            rest: filter.filter(|_| !whole),
            is_empty,
        })
    }
}

impl<'p, 's> Stage<'p, 's> {
    /// Chooses how the rows of the source are found, from what is said of it
    /// and of those before it.
    fn find(&mut self, sources: &Sources<'s>, said: Vec<Part<'p>>) {
        let source = &sources.sources[self.source];
        let mut others = Vec::new();
        for part in said {
            match part.of.as_slice() {
                [one] if *one == self.source => self.own.push(part),
                _ => others.push(part),
            }
        }

        // Two that are equal where that has to be true tell more than where
        // it only must not be false.
        // An ON may also say that of two columns of the sources before it.
        let at = self.source;
        let is_of_it = |part: &Part| part.equal_to(at).is_some();
        let is_strict = (others.iter()).any(|part| part.is_strict && is_of_it(part));
        let is_equal = |part: &Part| is_of_it(part) && part.is_strict == is_strict;
        let (equal, mut others): (Vec<_>, Vec<_>) = others.into_iter().partition(is_equal);
        let mut best: Option<(f64, usize, &'s Index)> = None;
        for (at, part) in equal.iter().enumerate() {
            let Some((position, _)) = part.equal_to(self.source) else {
                continue;
            };
            let index = filter::index_of(&source.table, &source.indexes, position, false);
            // An index has no row that has NULL.
            let index = index.filter(|index| is_strict || index.len() == source.table.rows.len());
            if let Some(index) = index {
                let each = index.len() as f64 / index.distinct().max(1) as f64;
                if best.as_ref().is_none_or(|(fewest, ..)| each < *fewest) {
                    best = Some((each, at, index));
                }
            }
        }
        // With more that is equal, a table of all of it finds fewer rows than
        // an index of one, if that has many for each value.
        let best = best.filter(|(each, ..)| equal.len() == 1 || *each <= 8.0);
        let pairs = |part: &Part| part.equal_to(self.source);
        if let Some((_, at, index)) = best {
            for (other, part) in equal.into_iter().enumerate() {
                match pairs(&part) {
                    Some((position, left)) if other == at => {
                        self.how = HowFound::Index(left, position, index);
                        self.asked.push(part);
                    }
                    _ => others.push(part),
                }
            }
        } else if !equal.is_empty() && source.table.rows.len() < super::Places::MOST {
            let asked = equal.iter().filter_map(pairs);
            self.how = HowFound::Hash(asked.map(|(position, left)| (left, position)).collect());
            self.asked = equal;
        } else {
            others.extend(equal);
            let key = others.iter().enumerate().find_map(|(at, part)| {
                let (key, position) = computed_key(sources, self.source, part.condition)?;
                part.is_strict.then_some((at, key, position))
            });
            if let Some((at, key, position)) = key {
                let index = filter::index_of(&source.table, &source.indexes, position, false);
                self.how = HowFound::Computed(key, position, index);
                self.asked.push(others.remove(at));
            }
        }
        // An index finds rows that what is said of them alone leaves out.
        if let HowFound::Index(..) | HowFound::Computed(_, _, Some(_)) = self.how {
            others.append(&mut self.own);
        }
        match self.is_left {
            true => self.on = others,
            false => self.tests = others,
        }
    }
}

/// What an index finds of the rows of a source for what is said of it alone.
fn found_of<'s>(sources: &Sources<'s>, at: usize, own: &[Part]) -> Option<Found<'s>> {
    let source = &sources.sources[at];
    if source.indexes.is_empty() || own.is_empty() {
        return None;
    }
    // Where a part only must not be false, an index can only tell of one that
    // is true or false for every row: with no NULL in it.
    let is_known = |part: &&Part| {
        let mut is_known = true;
        part.condition.visit(&mut |scalar| {
            is_known &= match scalar {
                Scalar::Value(_) => true,
                Scalar::Column(column) => {
                    let index = place(sources, column).and_then(|(_, position)| {
                        filter::index_of(&source.table, &source.indexes, position, false)
                    });
                    index.is_some_and(|index| index.len() == source.table.rows.len())
                }
                _ => false,
            };
        });
        part.is_strict || is_known
    };
    let own = own.iter().filter(is_known);
    let own = own.filter_map(|part| wanted::of_one(sources, part.condition, at));
    let own = Condition::all(own)?;
    filter::found(&source.table, &source.indexes, &own, None)
}

/// What is known of the sources before their order is.
struct Known<'k, 'p, 's> {
    /// What is said of each alone, and what an index finds for it.
    own: &'k [Vec<Part<'p>>],
    found: &'k [Option<Found<'s>>],
    /// Those that have to come before each, a bit for each of them.
    after: Vec<u64>,
    is_left: &'k [bool],
}

/// How many rows a view is taken to have, and how many of them for each value
/// of a column. It is the same before it is read, for an `EXPLAIN`, as after.
const OF_A_VIEW: (f64, f64) = (1000.0, 10.0);

/// The order in which the sources are put together, of which `pairs` are
/// equal.
fn ordered(
    sources: &Sources,
    pairs: &[[(usize, usize); 2]],
    known: &Known,
    most: usize,
) -> Result<Vec<usize>, FerrousDBError> {
    let count = sources.sources.len();
    // Where the order of the FROM joins no source with all that is before it,
    // it is good enough if only the first rows are needed, which are then the
    // first there are, and if it is not known how many a view has.
    let is_joined = |at: usize| {
        let mut pairs = pairs.iter();
        sources.sources[at].table.rows.len() <= 1
            || pairs.any(|[one, other]| one.0.max(other.0) == at)
    };
    let mut tables = sources.sources.iter().map(|source| &source.table);
    let has_view = tables.any(|table| table.is_view);
    if (most < usize::MAX || has_view) && (1..count).all(is_joined) {
        return Ok((0..count).collect());
    }
    let mut nodes = Vec::with_capacity(count);
    for (at, source) in sources.sources.iter().enumerate() {
        let own = &known.own[at];
        let found = known.found[at].as_ref();
        let rows = match source.table.is_view {
            true => OF_A_VIEW.0,
            false => source.table.rows.len() as f64,
        };
        let read = found.map_or(rows, |found| found.places.len() as f64);
        nodes.push(Node {
            rows,
            kept: match own.is_empty() || source.table.is_view {
                true => read,
                false => kept(sources, at, found, own)?,
            },
            read,
            after: known.after[at],
            optional: known.is_left[at],
        });
    }
    let end = |(table, position): (usize, usize)| {
        let source = &sources.sources[table];
        let index = filter::index_of(&source.table, &source.indexes, position, false);
        End {
            table,
            each: match source.table.is_view {
                true => OF_A_VIEW.1,
                false => each(source, position, index),
            },
            indexed: index.is_some(),
        }
    };
    let links = pairs.iter().map(|[one, other]| Link {
        ends: [end(*one), end(*other)],
    });
    Ok(join_order::order(&nodes, &links.collect::<Vec<Link>>()))
}

/// Some of `count` places, none of them twice, from all over them.
fn sample(count: usize) -> impl Iterator<Item = usize> {
    // A prime, so that it only comes back to a place after all the others,
    // unless it is a divisor of the count.
    const STEP: usize = 2_654_435_761;
    let step = if count.is_multiple_of(STEP) { 1 } else { STEP };
    (0..count.min(SAMPLE)).map(move |at| at.wrapping_mul(step) % count)
}

/// How many rows what is said of a source alone leaves, as a few of those that
/// an index finds tell, or a few of all.
fn kept(
    sources: &Sources,
    at: usize,
    found: Option<&Found>,
    own: &[Part],
) -> Result<f64, FerrousDBError> {
    let rows = &sources.sources[at].table.rows;
    let count = found.map_or(rows.len(), |found| found.places.len());
    let mut parts = vec![None; at + 1];
    let (mut read, mut kept) = (0, 0);
    for place in sample(count) {
        let place = found.map_or(place, |found| found.places[place]);
        parts[at] = rows.get(place);
        let record = super::JoinedRow {
            parts: &parts,
            columns: &sources.columns,
        };
        let mut is_kept = true;
        for part in own {
            is_kept = is_kept && part.keeps(record)?;
        }
        read += 1;
        kept += usize::from(is_kept);
    }
    // None of a few is not none of all.
    let share = (kept as f64).max(0.5) / (read as f64).max(1.0);
    Ok(if read == count {
        kept as f64
    } else {
        share * count as f64
    })
}

/// How many rows of a source have each value of one of its columns.
fn each(source: &super::Source, position: usize, index: Option<&Index>) -> f64 {
    let table = &source.table;
    let is_key = table.schema.get(position).is_some_and(|column| {
        let mut constraints = column.constraints.iter();
        constraints.any(|one| matches!(one, Constraint::PrimaryKey | Constraint::Unique))
    });
    if is_key {
        return 1.0;
    }
    let count = table.rows.len();
    if let Some(index) = index {
        return index.len() as f64 / index.distinct().max(1) as f64;
    }
    // How often two of a few rows have the same value says how often any two
    // have.
    let value = |at: usize| table.rows.get(at).and_then(|row| row.get(position));
    let mut values: Vec<&DataType> = sample(count).filter_map(value).collect();
    values.sort_unstable();
    let mut pairs = 0;
    let mut same = 0;
    for two in values.windows(2) {
        same = if two[0] == two[1] { same + 1 } else { 0 };
        pairs += same;
    }
    let all = (values.len() * values.len().saturating_sub(1) / 2).max(1);
    (pairs as f64 / all as f64 * count as f64).max(1.0)
}
