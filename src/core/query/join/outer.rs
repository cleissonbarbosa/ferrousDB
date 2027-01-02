//! The rows of a chain of joins where one of them is a `RIGHT JOIN` or a
//! `FULL JOIN`.
//!
//! Such a join has rows with none of the sources before it, so those are all
//! put together first, and what comes after it is joined with all of that. A
//! [`super::plan::Plan`] takes what the sources before have one row at a time,
//! and knows nothing of a row that goes with none of them.

use super::{
    places::Places,
    plan,
    walk::{are_equal, value},
    HowFound, Joined, JoinedRow, Joining, Reached, Sources,
};
use crate::core::{
    condition::{Comparison, Condition},
    error_handling::FerrousDBError,
    filter,
    query::JoinKind,
    row::Row,
    scalar::Scalar,
    stop,
};

/// The parts of some rows that are put together, as many of each as there are
/// sources.
type Parts<'r> = Vec<Option<&'r Row>>;

/// Where what a column has to be equal to is on its left, and where it is in
/// its source.
type Equal = ((usize, usize), usize);

/// The rows that `joins` make of those of the sources, if `filter` is true for
/// them. No more are given once there are `most`.
///
/// They are in the order of what comes before each join, and for each row of
/// that in the one of the source that it joins. The rows of the source that go
/// with none come after all of those.
pub(super) fn walk<'r>(
    sources: &'r Sources,
    joins: &[Joining],
    filter: Option<&Condition>,
    most: usize,
) -> Result<Joined<'r>, FerrousDBError> {
    let width = sources.sources.len();
    // A row that is left out here is in no row of the result. Something that
    // may fail has to be tested on all the rows there are.
    let never_fails =
        filter.is_none_or(Condition::never_fails) && joins.iter().all(Joining::never_fails);
    let own = filter.filter(|_| never_fails);
    let own = own.map_or(Vec::new(), |filter| said_of_one(sources, filter));
    let is_kept = |at: usize, row: &'r Row, parts: &mut Parts<'r>| {
        stop::tick()?;
        filter::count_read(1);
        parts[at] = Some(row);
        for (_, condition) in own.iter().filter(|(of, _)| *of == at) {
            if !condition.matches(JoinedRow::of(sources, parts))? {
                return Ok(false);
            }
        }
        Ok::<bool, FerrousDBError>(true)
    };

    let mut alone = vec![None; width];
    let mut rows: Parts = Vec::new();
    for row in sources
        .sources
        .first()
        .map_or(&[][..], |one| &one.table.rows)
    {
        if is_kept(0, row, &mut alone)? {
            rows.push(Some(row));
            rows.resize(rows.len() + width - 1, None);
        }
    }
    for (at, join) in (1..).zip(joins) {
        let mut alone = vec![None; width];
        let of = sources
            .sources
            .get(at)
            .map_or(&[][..], |one| &one.table.rows);
        let mut kept = Vec::with_capacity(of.len());
        for (place, row) in of.iter().enumerate() {
            if is_kept(at, row, &mut alone)? {
                kept.push(place);
            }
        }
        rows = joined(sources, at, join, rows, of, &kept)?;
    }
    if filter.is_some() || rows.len() / width > most {
        let mut kept: Parts = Vec::new();
        for parts in rows.chunks(width) {
            stop::tick()?;
            if kept.len() / width >= most {
                break;
            }
            let record = JoinedRow::of(sources, parts);
            if filter.map_or(Ok(true), |filter| filter.matches(record))? {
                kept.extend_from_slice(parts);
            }
        }
        rows = kept;
    }
    Ok(Joined {
        width,
        rows,
        columns: &sources.columns,
    })
}

/// How [`walk`] finds the rows of each source.
pub(super) fn how<'s>(sources: &Sources<'s>, joins: &[Joining]) -> Vec<Reached<'s>> {
    let joined = (1..).zip(joins).map(|(at, join)| {
        let on = join.condition().filter(|on| on.never_fails());
        let equal = on.map_or(Vec::new(), |on| equal_columns(sources, at, on).0);
        (at, equal)
    });
    let all = std::iter::once((0, Vec::new())).chain(joined);
    let reached = all.map(|(source, equal)| Reached {
        source,
        found: None,
        how: match equal.is_empty() {
            true => HowFound::All,
            false => HowFound::Hash(equal),
        },
    });
    reached.collect()
}

/// What `filter` says of one source alone, with the place of that, and that is
/// not true of a row of NULLs.
///
/// A row that it is not true for may be left out before it is joined. Others
/// may then go with none, and the result has those with NULLs in the place of
/// this source: the filter leaves them out as well.
fn said_of_one<'c>(sources: &Sources, filter: &'c Condition) -> Vec<(usize, &'c Condition)> {
    let nothing = vec![None; sources.sources.len()];
    let parts = filter.parts().into_iter().filter_map(|part| {
        let mut of = None;
        let mut is_of_one = true;
        part.each_column(&mut |column| {
            let place = column.slot.and_then(|slot| sources.place(slot));
            let place = place.map(|(source, _)| source);
            is_of_one &= place.is_some() && of.is_none_or(|one| Some(one) == place);
            of = place;
        });
        let of = of.filter(|_| is_of_one)?;
        let says_nothing = part.matches(JoinedRow::of(sources, &nothing));
        matches!(says_nothing, Ok(false)).then_some((of, part))
    });
    parts.collect()
}

/// Joins what is put together so far with those of the `rows` of the source at
/// `at` that are `kept`.
fn joined<'r>(
    sources: &'r Sources,
    at: usize,
    join: &Joining,
    before: Parts<'r>,
    rows: &'r [Row],
    kept: &[usize],
) -> Result<Parts<'r>, FerrousDBError> {
    let width = sources.sources.len();
    let on = join.condition();
    let (equal, says_more) = match on {
        // One that may fail is tested on every pair.
        Some(on) if on.never_fails() && rows.len() < Places::MOST => equal_columns(sources, at, on),
        Some(_) => (Vec::new(), true),
        None => (Vec::new(), false),
    };
    let places = match equal.is_empty() {
        true => None,
        false => {
            let columns = equal.iter().map(|(_, column)| *column);
            Some(Places::new(rows, kept.iter().copied(), columns, |_| {
                Ok(true)
            })?)
        }
    };
    let keeps_left = matches!(join.kind, JoinKind::Left | JoinKind::Full);
    let keeps_right = matches!(join.kind, JoinKind::Right | JoinKind::Full);

    let mut made: Parts = Vec::with_capacity(before.len().max(kept.len() * width));
    let mut is_in_one = vec![false; if keeps_right { rows.len() } else { 0 }];
    for parts in before.chunks(width) {
        let start = made.len();
        let mut add = |place: usize| {
            stop::tick()?;
            let pair = made.len();
            made.extend_from_slice(parts);
            made[pair + at] = Some(&rows[place]);
            let on = on.filter(|_| says_more);
            let goes = on.map_or(Ok(true), |on| {
                on.matches(JoinedRow::of(sources, &made[pair..]))
            });
            match goes? {
                true if keeps_right => is_in_one[place] = true,
                true => {}
                false => made.truncate(pair),
            }
            Ok::<(), FerrousDBError>(())
        };
        match &places {
            Some(places) => {
                let values = equal.iter().map(|(left, _)| value(parts, *left));
                let mut walk = places.of(values, false);
                while let Some(place) = places.next(&mut walk) {
                    if are_equal(&equal, parts, &rows[place]) {
                        add(place)?;
                    }
                }
            }
            None => kept.iter().copied().try_for_each(&mut add)?,
        }
        if keeps_left && made.len() == start {
            made.extend_from_slice(parts);
        }
    }
    if keeps_right {
        for place in kept.iter().filter(|place| !is_in_one[**place]) {
            stop::tick()?;
            let start = made.len();
            made.resize(start + width, None);
            made[start + at] = Some(&rows[*place]);
        }
    }
    Ok(made)
}

/// What the columns of the source at `at` have to be equal to on its left, and
/// whether the condition says more than that.
fn equal_columns(sources: &Sources, at: usize, on: &Condition) -> (Vec<Equal>, bool) {
    let parts = on.parts();
    let equal = parts.iter().filter_map(|part| match part {
        Condition::Compare(Scalar::Column(one), Comparison::Eq, Scalar::Column(other)) => {
            match plan::equal(sources, one, other)? {
                [left, (of, column)] if of == at => Some((left, column)),
                [(of, column), left] if of == at => Some((left, column)),
                _ => None,
            }
        }
        _ => None,
    });
    let equal: Vec<_> = equal.collect();
    let says_more = equal.len() < parts.len();
    (equal, says_more)
}
