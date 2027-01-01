//! What a `SELECT` wants of the rows of a view that it reads.
//!
//! A view is read as a table of all the rows its own `SELECT` gives. Most of
//! them may be left out right away, as `SELECT * FROM v WHERE id = 1` does. So
//! the view is told what is wanted of its rows, as conditions on the columns it
//! gives. Those become conditions on what the columns are made of, and then the
//! view is as good as if its `WHERE` said so too: an index may answer them, and
//! the rows they are not true for are not joined, grouped or sorted.
//!
//! This changes neither the rows nor what fails. The `SELECT` still tests all
//! that it says on the rows it is given, so it is enough to leave out only rows
//! that it would. And a row is left out only where nothing that may fail is
//! left untested or not computed for it, neither in the `SELECT` nor in the
//! view. See [`crate::core::filter`].

use std::collections::BTreeSet;

use crate::core::{
    condition::{Comparison, Condition},
    filter,
    join::{computed_key, sure::fails_for_none, Joining, Sources},
    query::{JoinKind, Prepared},
    row::{DataType, Row, Slot},
    scalar::{Column, Columns, Scalar},
};

/// How much longer a condition may get, as text, by putting what columns are
/// made of in their place. A view of a view of others could otherwise make it
/// as long and as deep as it likes.
const ROOM: usize = 1000;

/// The most values that a column of a view is looked up by for a join. Each row
/// of the view may be compared with all of them.
pub(crate) const FEW: usize = 32;

/// How many rows are read to look for those values when there may be no need
/// for them.
const LITTLE: usize = 1000;

/// Something that has to be true of the rows of a view, and never fails.
pub(crate) struct Wanted {
    pub(crate) condition: Condition,
    /// How much longer it may get.
    room: usize,
}

impl Wanted {
    fn new(condition: Condition) -> Self {
        Wanted {
            condition,
            room: ROOM,
        }
    }

    /// The same with what its columns are made of in their place, as `origin`
    /// tells by where they are, if all of them are known and it fits.
    pub(crate) fn traced<'s>(
        mut self,
        origin: &dyn Fn(usize) -> Option<&'s Scalar>,
    ) -> Option<Wanted> {
        let mut room = Some(self.room);
        let traced = self.condition.change(&mut |scalar| {
            let Scalar::Column(Column { slot, .. }) = scalar else {
                return Ok(false);
            };
            let made_of = match slot {
                Some(Slot::Column(at)) => origin(*at),
                _ => None,
            };
            room = match (room, made_of) {
                (Some(room), Some(Scalar::Column(_))) => Some(room),
                (Some(room), Some(made_of)) => room.checked_sub(made_of.plain().len()),
                _ => None,
            };
            if let (Some(_), Some(made_of)) = (room, made_of) {
                *scalar = made_of.clone();
            }
            Ok(true)
        });
        traced.ok()?;
        self.room = room?;
        self.condition.never_fails().then_some(self)
    }
}

impl Prepared {
    /// What is wanted of the rows of the source at `at`, which reads `cost` rows
    /// if nothing is. It is not looked up by more than `few` values. Where
    /// something may fail, nothing is known to be wanted, unless `looks`: then
    /// it is computed for the rows that are known, to tell whether it does.
    pub(crate) fn wanted_of(
        &self,
        sources: &Sources,
        at: usize,
        cost: usize,
        few: usize,
        looks: bool,
    ) -> Vec<Wanted> {
        let is_safe = self.reads_without_failing() || looks && self.fails_for_none(sources);
        let mut wanted = match is_safe {
            true => self.always_true_of(sources, at),
            false => Vec::new(),
        };
        // A row that its `ON` is not true for goes with none. What comes after
        // it is not tested on that, so it may fail or not. A RIGHT JOIN and a
        // FULL JOIN give the row all the same.
        let own = at.checked_sub(1).and_then(|before| self.joins.get(before));
        let own = own.filter(|join| match join.kind {
            JoinKind::Left => true,
            JoinKind::Inner | JoinKind::Cross => !is_safe || self.may_have_none_of_any(),
            JoinKind::Right | JoinKind::Full => false,
        });
        let own = own.and_then(Joining::condition);
        if let Some(on) = own.filter(|on| on.never_fails()) {
            let parts = on.parts().into_iter();
            wanted.extend(parts.filter_map(|part| of_one(sources, part, at).map(Wanted::new)));
        }
        if is_safe {
            // An index may tell the few rows that it reads by now.
            let is_sought = |one: &Wanted| one.condition.one_of().is_some();
            let cost = match wanted.iter().any(is_sought) {
                true => cost.min(LITTLE),
                false => cost,
            };
            wanted.extend(self.few_values(sources, at, cost, few));
        }
        wanted
    }

    /// Whether telling which rows are in the result fails for none that there
    /// can be of these sources.
    fn fails_for_none(&self, sources: &Sources) -> bool {
        let ons = self.joins.iter().filter_map(Joining::condition);
        let mut all = ons.chain(&self.filter);
        all.all(|one| fails_for_none(sources, one))
    }

    /// Whether the result may have no row of the source at `at`.
    fn is_left(&self, at: usize) -> bool {
        let join = at.checked_sub(1).and_then(|before| self.joins.get(before));
        join.is_some_and(|join| join.kind == JoinKind::Left) || self.may_have_none_of_any()
    }

    /// Whether there may be rows with none of what comes before a source: a
    /// `RIGHT JOIN` and a `FULL JOIN` have those, whatever the `ON`s before
    /// them say. Then only the `WHERE` is true of every row.
    fn may_have_none_of_any(&self) -> bool {
        self.joins.iter().any(|join| join.kind.keeps_the_right())
    }

    /// The conditions that are true of every row of the result, in parts.
    fn always_true(&self) -> Vec<(&Condition, usize)> {
        let is_inner = |join: &&Joining| matches!(join.kind, JoinKind::Inner | JoinKind::Cross);
        let inner = self.joins.iter().filter(is_inner);
        let inner = inner.filter(|_| !self.may_have_none_of_any());
        let ons = inner.filter_map(Joining::condition);
        let written = ons.chain(&self.filter).map(|one| (one, ROOM));
        let wanted = self.wanted.iter().map(|one| (&one.condition, one.room));
        let parts = written.chain(wanted).flat_map(|(condition, room)| {
            let parts = condition.parts().into_iter();
            parts.map(move |part| (part, room))
        });
        parts.collect()
    }

    /// Those of them that are of the source at `at` alone, so that its rows
    /// that they are not true for come to nothing.
    ///
    /// Where a `LEFT JOIN` finds no row of the source it has one of NULLs, and
    /// that would come of leaving out those it finds. So a condition that is
    /// true for it says nothing.
    fn always_true_of(&self, sources: &Sources, at: usize) -> Vec<Wanted> {
        let no_row = Row {
            id: 0,
            values: Vec::new(),
        };
        let is_left = self.is_left(at);
        let parts = self.always_true().into_iter().filter_map(|(part, room)| {
            let condition = of_one(sources, part, at)?;
            let says_nothing = is_left && !matches!(condition.matches(&no_row), Ok(false));
            (!says_nothing).then_some(Wanted { condition, room })
        });
        parts.collect()
    }

    /// The values that columns of the source at `at` can have, where one has to
    /// be equal to one of another source whose rows are known, and those of
    /// them that can be in the result have few. They are not looked for among
    /// more than `cost` rows.
    ///
    /// With `FROM a JOIN v ON v.x = a.x WHERE a.n = 1`, they are the `x`s of
    /// the rows of `a` with that `n`. A row of the result has one of those in `a`,
    /// and in `v` the same value. It may have no row of `v`, if that is joined
    /// with a `LEFT JOIN`, and then it has none either way: what is left out
    /// goes only with rows of `a` that the `WHERE` leaves out.
    fn few_values(&self, sources: &Sources, at: usize, cost: usize, few: usize) -> Vec<Wanted> {
        let pairs = self.equal_columns(sources).into_iter();
        let found = pairs.filter_map(|(one, other)| {
            // Numbers of different types can be equal and yet be told apart by
            // an index.
            if sources.kind(one).is_none() || sources.kind(one) != sources.kind(other) {
                return None;
            }
            let (position, known) = match (sources.place(one)?, sources.place(other)?) {
                ((of, position), known) if of == at && known.0 != at => (position, known),
                (known, (of, position)) if of == at && known.0 != at => (position, known),
                _ => return None,
            };
            let (of, other) = known;
            let values =
                self.values_of(sources, of, cost, few, |row| Some(row.get(other).cloned()))?;
            Some(one_of(position, values))
        });
        // Or to what is computed from one of them.
        let computed = self.always_true().into_iter().filter_map(|(part, _)| {
            let (key, position) = computed_key(sources, at, part)?;
            if matches!(key, Scalar::Column(_)) {
                return None;
            }
            let mut of = None;
            key.visit(&mut |scalar| {
                if let Scalar::Column(column) = scalar {
                    let place = column.slot.and_then(|slot| sources.place(slot));
                    of = match (of, place) {
                        (None, Some((source, _))) => Some(Some(source)),
                        (Some(Some(before)), Some((source, _))) if before == source => of,
                        _ => Some(None),
                    };
                }
            });
            let of = of??;
            let values = self.values_of(sources, of, cost, few, |row| {
                sources.computed(&key, of, row).ok()
            })?;
            // An index may tell a REAL from the number that it is equal to.
            let are_whole = values.iter().all(|one| matches!(one, DataType::Integer(_)));
            are_whole.then(|| one_of(position, values))
        });
        found.chain(computed).collect()
    }

    /// The pairs of columns that are equal in every row of the result, unless
    /// it has no row of the source that comes last of the two.
    fn equal_columns(&self, sources: &Sources) -> Vec<(Slot, Slot)> {
        let slots = |condition: &Condition| {
            let pairs = condition.equal_columns().into_iter();
            let slots = pairs.filter_map(|(one, other)| Some((one.slot?, other.slot?)));
            slots.collect::<Vec<_>>()
        };
        let parts = self.always_true().into_iter();
        let mut pairs: Vec<_> = parts.flat_map(|(part, _)| slots(part)).collect();
        for (at, join) in (1..).zip(&self.joins) {
            if join.kind != JoinKind::Left && !self.may_have_none_of_any() {
                continue;
            }
            // Where it finds no row, its `ON` says nothing of the others.
            let is_of_it = |slot: Slot| sources.place(slot).is_some_and(|(of, _)| of == at);
            let on = join.condition().into_iter().flat_map(slots);
            pairs.extend(on.filter(|(one, other)| is_of_it(*one) || is_of_it(*other)));
        }
        pairs
    }

    /// The values that `value` gives for those rows of the source at `of` that
    /// can be in the result, if it is few. The source has to have its rows: a
    /// view has them only once it has been read.
    fn values_of(
        &self,
        sources: &Sources,
        of: usize,
        cost: usize,
        few: usize,
        value: impl Fn(&Row) -> Option<Option<DataType>>,
    ) -> Option<BTreeSet<DataType>> {
        let source = sources.get(of)?;
        if !source.rows_known {
            return None;
        }
        let rows = &source.table.rows;
        let known = self.always_true_of(sources, of);
        let filter = Condition::all(known.into_iter().map(|one| one.condition));
        // What is true of its row also says that there is one: no row of NULLs
        // stands for none. Otherwise it has to be one that always has.
        if filter.is_none() && (self.is_left(of) || rows.len() > few) {
            return None;
        }
        let places = filter
            .as_ref()
            .and_then(|filter| filter::places(&source.table, &source.indexes, filter));
        let mut values = BTreeSet::new();
        let mut add = |row: &Row| {
            let is_kept = filter.as_ref().map_or(Ok(true), |one| one.matches(row));
            let is_kept = is_kept.ok()?;
            if is_kept {
                values.extend(value(row)?);
            }
            (values.len() <= few).then_some(())
        };
        match places {
            Some(places) => filter::rows_at(rows, &places).try_for_each(|(_, row)| add(row))?,
            None if rows.len() <= cost => rows.iter().try_for_each(add)?,
            None => return None,
        }
        Some(values)
    }
}

/// That a column of a source is one of some values.
fn one_of(position: usize, values: BTreeSet<DataType>) -> Wanted {
    let column = Scalar::Column(Column {
        slot: Some(Slot::Column(position)),
        ..Column::named("")
    });
    let mut values: Vec<Scalar> = values.into_iter().map(Scalar::Value).collect();
    Wanted::new(match values.len() {
        1 => Condition::Compare(column, Comparison::Eq, values.remove(0)),
        _ => Condition::In {
            operand: column,
            list: values.into(),
            negated: false,
        },
    })
}

/// A condition as one on the rows of the source at `at`, if it names only its
/// columns, and some.
pub(crate) fn of_one(sources: &Sources, condition: &Condition, at: usize) -> Option<Condition> {
    let position = |column: &Column| match sources.place(column.slot?)? {
        (source, position) if source == at => Some(position),
        _ => None,
    };
    let (mut names_some, mut is_of_one) = (false, true);
    condition.each_column(&mut |column| {
        names_some = true;
        is_of_one &= position(column).is_some();
    });
    if !names_some || !is_of_one {
        return None;
    }
    let mut condition = condition.clone();
    let changed = condition.change(&mut |scalar| {
        if let Scalar::Column(column) = scalar {
            column.slot = position(column).map(Slot::Column);
        }
        Ok(false)
    });
    changed.ok().map(|()| condition)
}
