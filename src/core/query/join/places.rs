//! Where the rows of a table are that have some values, made for a statement.

use std::hash::{BuildHasher, RandomState};

use crate::core::{
    error_handling::FerrousDBError,
    row::{DataType, Row},
};

/// The end of a list of rows.
const NONE: u32 = u32::MAX;

/// The rows of a table by what they have in some columns.
///
/// Each is in the list of those whose values have the same hash, in the order
/// of the table. A list has rows of other values too: who walks it looks at
/// what each has ([`same`]).
pub(crate) struct Places {
    /// The first row of each list.
    first: Vec<u32>,
    /// For each row of the table, the next one of its list.
    next: Vec<u32>,
    /// The first of those that are in no list, as they have NULL in one of
    /// the columns. They are a list of their own.
    unknown: u32,
    /// What the hashes are mixed with, so that nobody can choose values that
    /// are all in one list.
    random: RandomState,
    seed: u64,
}

/// A place in a list of rows, or in two of them that are walked as one.
#[derive(Clone, Copy)]
pub(crate) struct Walk {
    at: u32,
    unknown: u32,
}

impl Places {
    /// The most rows that there can be.
    pub(crate) const MOST: usize = NONE as usize;

    /// Those of the rows at `places`, in ascending order, that `is_kept`, by
    /// their values in `columns`.
    pub(crate) fn new<'r>(
        rows: &'r [Row],
        places: impl DoubleEndedIterator<Item = usize>,
        columns: impl Iterator<Item = usize> + Clone,
        mut is_kept: impl FnMut(&'r Row) -> Result<bool, FerrousDBError>,
    ) -> Result<Places, FerrousDBError> {
        let random = RandomState::new();
        let mut made = Places {
            first: vec![NONE; rows.len().next_power_of_two().max(2)],
            next: vec![NONE; rows.len()],
            unknown: NONE,
            seed: random.hash_one(0u8),
            random,
        };
        // From the last one, as each is put before those that are there.
        for at in places.rev() {
            let Some(row) = rows.get(at) else {
                continue;
            };
            if !is_kept(row)? {
                continue;
            }
            let values = columns.clone().map(|column| row.get(column));
            let list = match made.list_of(values) {
                Some(list) => &mut made.first[list],
                None => &mut made.unknown,
            };
            made.next[at] = std::mem::replace(list, at as u32);
        }
        Ok(made)
    }

    /// The list where the rows with these values are. None has NULL. With
    /// `unknown`, those that have it in one of the columns are there too.
    pub(crate) fn of<'v>(
        &self,
        values: impl Iterator<Item = Option<&'v DataType>>,
        unknown: bool,
    ) -> Walk {
        Walk {
            at: self.list_of(values).map_or(NONE, |list| self.first[list]),
            unknown: if unknown { self.unknown } else { NONE },
        }
    }

    /// The next row of a list, in the order of the table.
    #[inline]
    pub(crate) fn next(&self, walk: &mut Walk) -> Option<usize> {
        // The end is after every row.
        let at = walk.at.min(walk.unknown);
        let next = *self.next.get(at as usize)?;
        match at == walk.at {
            true => walk.at = next,
            false => walk.unknown = next,
        }
        Some(at as usize)
    }

    /// The list of some values, unless one of them is NULL, which is equal to
    /// nothing.
    #[inline]
    fn list_of<'v>(&self, values: impl Iterator<Item = Option<&'v DataType>>) -> Option<usize> {
        let mut hash = self.seed;
        for value in values {
            hash = mix(hash ^ self.number_of(value?), self.seed);
        }
        Some(hash as usize & (self.first.len() - 1))
    }

    /// A number that is the same for values that are equal. A whole number is,
    /// whether it is an INTEGER or a REAL.
    #[inline]
    fn number_of(&self, value: &DataType) -> u64 {
        match value {
            DataType::Integer(number) => *number as u64,
            DataType::Real(number) => match number.whole() {
                Some(number) => number as u64,
                None => number.get().to_bits(),
            },
            value => self.random.hash_one(value),
        }
    }
}

fn mix(number: u64, seed: u64) -> u64 {
    let product = u128::from(number) * u128::from(seed | 1);
    let folded = (product >> 64) as u64 ^ product as u64;
    // The lowest bits tell the list.
    folded.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(26)
}

/// Whether two values are equal, as a comparison of two columns says.
#[inline]
pub(super) fn same(one: &DataType, other: &DataType) -> bool {
    match (one, other) {
        (DataType::Integer(one), DataType::Integer(other)) => one == other,
        (DataType::Real(real), DataType::Integer(number))
        | (DataType::Integer(number), DataType::Real(real)) => real.cmp_integer(*number).is_eq(),
        (one, other) => one == other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Real;

    fn rows(values: &[Option<DataType>]) -> Vec<Row> {
        let rows = values.iter().zip(1..);
        rows.map(|(value, id)| Row {
            id,
            values: vec![value.clone()],
        })
        .collect()
    }

    fn places(rows: &[Row], is_kept: impl Fn(&Row) -> bool) -> Places {
        let all = 0..rows.len();
        Places::new(rows, all, std::iter::once(0), |row| Ok(is_kept(row))).unwrap()
    }

    fn found(rows: &[Row], places: &Places, value: &DataType) -> Vec<usize> {
        let mut walk = places.of(std::iter::once(Some(value)), false);
        let found = std::iter::from_fn(|| places.next(&mut walk));
        let is_it = |at: &usize| rows[*at].get(0).is_some_and(|one| same(one, value));
        found.filter(is_it).collect()
    }

    #[test]
    fn the_rows_of_a_value_are_found_in_their_order() {
        let real = |number: f64| DataType::Real(Real::new(number).unwrap());
        let values: Vec<Option<DataType>> = (0..1000)
            .map(|at| match at % 5 {
                0 => None,
                1 => Some(real((at % 7) as f64)),
                2 => Some(real((at % 7) as f64 + 0.5)),
                3 => Some(DataType::Text((at % 7).to_string())),
                _ => Some(DataType::Integer(at % 7)),
            })
            .collect();
        let rows = rows(&values);
        let all = places(&rows, |_| true);
        for value in [
            DataType::Integer(3),
            real(3.0),
            real(3.5),
            DataType::Text("3".to_string()),
            DataType::Integer(9),
        ] {
            let is_it = |one: &Option<DataType>| one.as_ref().is_some_and(|one| same(one, &value));
            let expected: Vec<usize> = (0..values.len()).filter(|&at| is_it(&values[at])).collect();
            assert_eq!(found(&rows, &all, &value), expected, "{value}");
        }
        let odd = places(&rows, |row| row.id % 2 == 1);
        let of_all = found(&rows, &all, &DataType::Integer(2));
        let of_odd: Vec<usize> = of_all.into_iter().filter(|at| at % 2 == 0).collect();
        assert_eq!(found(&rows, &odd, &DataType::Integer(2)), of_odd);
    }

    #[test]
    fn null_is_found_only_by_who_asks_for_what_is_not_known() {
        let values = [None, Some(1), Some(2), None, Some(1)];
        let rows = rows(&values.map(|value| value.map(DataType::Integer)));
        let places = places(&rows, |_| true);
        let one = DataType::Integer(1);
        let walked = |value: Option<&DataType>, unknown: bool| {
            let mut walk = places.of(std::iter::once(value), unknown);
            let found = std::iter::from_fn(|| places.next(&mut walk));
            let is_it = |at: &usize| rows[*at].get(0).is_none_or(|other| same(other, &one));
            found.filter(is_it).collect::<Vec<usize>>()
        };
        assert_eq!(walked(Some(&one), false), [1, 4]);
        assert_eq!(walked(Some(&one), true), [0, 1, 3, 4]);
        assert_eq!(walked(None, false), [0; 0]);
    }

    #[test]
    fn whole_numbers_past_what_a_real_can_hold_are_told_apart() {
        let big = 1i64 << 53;
        let rows = rows(&[
            Some(DataType::Integer(big)),
            Some(DataType::Integer(big + 1)),
        ]);
        let places = places(&rows, |_| true);
        let real = DataType::Real(Real::new(big as f64).unwrap());
        assert_eq!(found(&rows, &places, &real), [0]);
    }
}
