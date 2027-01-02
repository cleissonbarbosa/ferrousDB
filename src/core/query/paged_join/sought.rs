//! The entries of an index that have the rows of a table, for values that are
//! not known until the statement runs (see [`any_values`](super::any_values)).
//!
//! The planner says which index it is and of what shape the range is, from some
//! values. Here is what each end of it is made of, so that the range is made
//! again for others without planning.

use std::ops::Bound;

use ferrous_storage::PageId;

use crate::core::{
    condition::{Comparison, Condition},
    paged::to_storage_value,
    planner::{build_prefix_range_keys, EncodedKeyBounds, IndexKeyRange, Then},
    row::{DataType, Slot},
    scalar::{Column, Scalar},
};

/// Where a value is.
#[derive(Clone)]
enum From {
    Here(DataType),
    /// Among those that are given.
    Given(usize),
}

pub(super) struct Sought {
    pub(super) root: PageId,
    /// What each of the first columns of the index is equal to, and whether it
    /// is descending.
    equal: Vec<(From, bool)>,
    /// What the one after those is within, and whether it is descending.
    within: Option<(Bound<From>, Bound<From>, bool)>,
    /// Whether that is all that is asked of a row.
    pub(super) is_all: bool,
}

/// What a condition says of a column.
enum Said {
    Equal(From),
    Within(Bound<From>, Bound<From>),
}

impl Sought {
    /// The same range as `range`, which was made of some values, made of any
    /// `given` of these types. `columns` are those of the index, by their place
    /// in the row, and `asked` is all that is said of the table alone. `None`
    /// if it is not clear what each end is made of.
    pub(super) fn new(
        range: &IndexKeyRange,
        columns: &[(usize, &'static str, bool)],
        asked: &[Condition],
        given: &[&'static str],
    ) -> Option<Sought> {
        let mut used = 0;
        let mut equal = Vec::with_capacity(range.equal);
        for &(place, kind, descending) in columns.get(..range.equal)? {
            let mut said = said_of(asked, place, kind, given);
            let (Some(Said::Equal(from)), None) = (said.next(), said.next()) else {
                return None;
            };
            used += 1;
            equal.push((from, descending));
        }
        let within = match range.then {
            Then::Nothing => None,
            Then::OneOf(_) => return None,
            Then::Within(low, high) => {
                let &(place, kind, descending) = columns.get(range.equal)?;
                let (mut from, mut to) = (Bound::Unbounded, Bound::Unbounded);
                for said in said_of(asked, place, kind, given) {
                    let Said::Within(above, below) = said else {
                        return None;
                    };
                    used += 1;
                    for (end, new) in [(&mut from, above), (&mut to, below)] {
                        match (&end, &new) {
                            (_, Bound::Unbounded) => {}
                            (Bound::Unbounded, _) => *end = new,
                            // Which one leaves fewer is for their values to say.
                            _ => return None,
                        }
                    }
                }
                let shape = |end: &Bound<From>| end.as_ref().map(|_| ());
                if (shape(&from), shape(&to)) != (low, high) {
                    return None;
                }
                Some((from, to, descending))
            }
        };
        Some(Sought {
            root: range.root_page,
            equal,
            within,
            is_all: used == asked.len(),
        })
    }

    /// The first and the last key, with the values that are given. `None` if
    /// there is no telling.
    pub(super) fn range(&self, given: &[Option<DataType>]) -> Option<EncodedKeyBounds> {
        let value = |from: &From| match from {
            From::Here(value) => Some(value.clone()),
            From::Given(at) => given.get(*at)?.clone(),
        };
        let end = |end: &Bound<From>| {
            Some(match end {
                Bound::Included(from) => Bound::Included(value(from)?),
                Bound::Excluded(from) => Bound::Excluded(value(from)?),
                Bound::Unbounded => Bound::Unbounded,
            })
        };
        let equal = self.equal.iter().map(|(from, descending)| {
            let value = value(from)?;
            Some((to_storage_value(Some(&value)), *descending))
        });
        let equal: Vec<_> = equal.collect::<Option<_>>()?;
        match &self.within {
            None => build_prefix_range_keys(&equal, None),
            Some((from, to, descending)) => {
                let within = (end(from)?, end(to)?);
                build_prefix_range_keys(&equal, Some((0, &within, *descending)))
            }
        }
    }
}

/// What the conditions say of the column at `place`, each that an index can be
/// asked for.
fn said_of<'a>(
    asked: &'a [Condition],
    place: usize,
    kind: &'static str,
    given: &'a [&'static str],
) -> impl Iterator<Item = Said> + 'a {
    let is_it = move |scalar: &Scalar| matches!(scalar, Scalar::Column(Column { slot: Some(Slot::Column(at)), .. }) if *at == place);
    let from = move |scalar: &Scalar| match scalar {
        Scalar::Value(value) if value.get_type() == kind => Some(From::Here(value.clone())),
        Scalar::Column(Column {
            slot: Some(Slot::Given(at)),
            ..
        }) if given.get(*at) == Some(&kind) => Some(From::Given(*at)),
        _ => None,
    };
    asked.iter().filter_map(move |condition| match condition {
        Condition::Compare(left, comparison, right) => {
            let (comparison, from) = match (is_it(left), is_it(right)) {
                (true, false) => (*comparison, from(right)?),
                (false, true) => (comparison.turned(), from(left)?),
                _ => return None,
            };
            Some(match comparison {
                Comparison::Eq => Said::Equal(from),
                Comparison::NotEq => return None,
                Comparison::Lt => Said::Within(Bound::Unbounded, Bound::Excluded(from)),
                Comparison::LtEq => Said::Within(Bound::Unbounded, Bound::Included(from)),
                Comparison::Gt => Said::Within(Bound::Excluded(from), Bound::Unbounded),
                Comparison::GtEq => Said::Within(Bound::Included(from), Bound::Unbounded),
            })
        }
        Condition::Between {
            operand,
            low,
            high,
            negated: false,
        } if is_it(operand) => Some(Said::Within(
            Bound::Included(from(low)?),
            Bound::Included(from(high)?),
        )),
        _ => None,
    })
}
