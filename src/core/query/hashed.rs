//! Finding what was kept by its values, in memory: the rows of a table that is
//! joined, and the groups of a `GROUP BY`.
//!
//! [`HashMap`](std::collections::HashMap) is asked with a key that is as the
//! one it keeps, which would be a copy of the values for each row that is
//! looked up. Here who asks compares them where they are, and a whole number,
//! which most of what tables are joined by is, is looked up by itself.

use std::{
    hash::{BuildHasher, RandomState},
    sync::OnceLock,
};

use crate::core::row::DataType;

/// No row: the end of a chain.
pub(crate) const NONE: u32 = u32::MAX;

/// How many times more places than rows there may be in a table of whole
/// numbers that has a place for each number.
const SPARSE: u64 = 4;

/// A number that is not the same in two runs of the program, so that nobody
/// can choose values that all go to the same place.
fn seed() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    *SEED.get_or_init(|| RandomState::new().hash_one(0u8) | 1)
}

/// Mixes the bits of two numbers.
#[inline(always)]
fn mixed(one: u64, other: u64) -> u64 {
    let product = u128::from(one) * u128::from(other);
    (product as u64) ^ ((product >> 64) as u64)
}

/// A hash of some values, one after the other.
#[derive(Clone, Copy)]
pub(crate) struct Hash(u64);

impl Hash {
    #[inline]
    pub(crate) fn new() -> Self {
        Hash(seed())
    }

    #[inline(always)]
    pub(crate) fn add(&mut self, word: u64) {
        self.0 = mixed(self.0 ^ word, 0x9e37_79b9_7f4a_7c15);
    }

    fn add_bytes(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for word in words {
            self.add(u64::from_le_bytes(*word));
        }
        let mut last = [0u8; 8];
        last[..rest.len()].copy_from_slice(rest);
        self.add(u64::from_le_bytes(last));
        // What was added to fill the last one is told apart by the length.
        self.add(bytes.len() as u64);
    }

    /// Adds a value. Two that are equal add the same.
    #[inline]
    pub(crate) fn value(&mut self, value: Option<&DataType>) {
        match value {
            Some(DataType::Integer(number)) => self.add(*number as u64),
            Some(DataType::Text(text)) => self.add_bytes(text.as_bytes()),
            Some(DataType::Real(real)) => self.add(real.get().to_bits()),
            Some(DataType::Boolean(flag)) => self.add(u64::from(*flag)),
            Some(DataType::Blob(blob)) => self.add_bytes(blob),
            None => self.add(0x5bd1_e995),
        }
    }

    #[inline]
    pub(crate) fn finish(self) -> u64 {
        self.0
    }
}

/// Where the rows that were kept are, by what each is looked up by. They are
/// told by their places, and those with equal values come in order.
pub(crate) enum Chains {
    /// By a whole number, with a place for each there can be from `least` on.
    Dense {
        least: i64,
        heads: Vec<u32>,
        /// The next row with the same number. It is empty if there is none.
        next: Vec<u32>,
    },
    /// By a whole number.
    Numbers {
        keys: Vec<i64>,
        heads: Vec<u32>,
        next: Vec<u32>,
    },
    /// By the hash of some values, which are compared where they are kept.
    Hashes {
        hashes: Vec<u64>,
        heads: Vec<u32>,
        next: Vec<u32>,
    },
}

/// How many places there are for `rows`, which is a power of two.
fn places(rows: usize) -> usize {
    (rows.max(4) * 2).next_power_of_two()
}

/// The place of a hash among `count`, which is a power of two.
#[inline(always)]
fn place(hash: u64, count: usize) -> usize {
    (hash as usize) & (count - 1)
}

#[inline(always)]
fn hash_of(number: i64) -> u64 {
    mixed(number as u64 ^ seed(), 0x9e37_79b9_7f4a_7c15)
}

impl Chains {
    /// Of rows that are looked up by a whole number, which are given in the
    /// order of the rows.
    pub(crate) fn of_numbers(keys: Vec<i64>) -> Self {
        let (Some(&least), Some(&most)) = (keys.iter().min(), keys.iter().max()) else {
            return Chains::Dense {
                least: 0,
                heads: Vec::new(),
                next: Vec::new(),
            };
        };
        let span = most.abs_diff(least);
        if span < (keys.len() as u64).saturating_mul(SPARSE) + 64 {
            let mut heads = vec![NONE; span as usize + 1];
            let mut next = Vec::new();
            // From the last one, so that each is put before those after it.
            for (row, key) in keys.iter().enumerate().rev() {
                let head = &mut heads[key.abs_diff(least) as usize];
                if *head != NONE && next.is_empty() {
                    next = vec![NONE; keys.len()];
                }
                if let Some(next) = next.get_mut(row) {
                    *next = *head;
                }
                *head = row as u32;
            }
            return Chains::Dense { least, heads, next };
        }
        let mut heads = vec![NONE; places(keys.len())];
        let mut next = vec![NONE; keys.len()];
        for (row, key) in keys.iter().enumerate().rev() {
            let at = place(hash_of(*key), heads.len());
            next[row] = heads[at];
            heads[at] = row as u32;
        }
        Chains::Numbers { keys, heads, next }
    }

    /// Of rows that are looked up by the hash of their values.
    pub(crate) fn of_hashes(hashes: Vec<u64>) -> Self {
        let mut heads = vec![NONE; places(hashes.len())];
        let mut next = vec![NONE; hashes.len()];
        for (row, hash) in hashes.iter().enumerate().rev() {
            let at = place(*hash, heads.len());
            next[row] = heads[at];
            heads[at] = row as u32;
        }
        Chains::Hashes {
            hashes,
            heads,
            next,
        }
    }

    /// The first row of a whole number.
    #[inline(always)]
    pub(crate) fn of_number(&self, number: i64) -> u32 {
        match self {
            Chains::Dense { least, heads, .. } => match number.checked_sub(*least) {
                Some(at) if at >= 0 => heads.get(at as usize).copied().unwrap_or(NONE),
                _ => NONE,
            },
            Chains::Numbers { keys, heads, next } => {
                let mut row = heads[place(hash_of(number), heads.len())];
                while row != NONE && keys[row as usize] != number {
                    row = next[row as usize];
                }
                row
            }
            Chains::Hashes { .. } => NONE,
        }
    }

    /// The row after one with the same whole number.
    #[inline(always)]
    pub(crate) fn after(&self, row: u32) -> u32 {
        match self {
            Chains::Dense { next, .. } => next.get(row as usize).copied().unwrap_or(NONE),
            Chains::Numbers { keys, next, .. } => {
                let number = keys[row as usize];
                let mut row = next[row as usize];
                while row != NONE && keys[row as usize] != number {
                    row = next[row as usize];
                }
                row
            }
            Chains::Hashes { .. } => NONE,
        }
    }

    /// The first row with this hash, or the one after `row` if there is one.
    /// Its values are still to be compared.
    #[inline]
    pub(crate) fn of_hash(&self, hash: u64, row: Option<u32>) -> u32 {
        let Chains::Hashes {
            hashes,
            heads,
            next,
        } = self
        else {
            return NONE;
        };
        let mut row = match row {
            Some(row) => next[row as usize],
            None => heads[place(hash, heads.len())],
        };
        while row != NONE && hashes[row as usize] != hash {
            row = next[row as usize];
        }
        row
    }
}

/// Numbers things by their values, in the order that they come in.
pub(crate) struct Numbered {
    hashes: Vec<u64>,
    /// The number of each, where its hash says: or after it, if that is taken.
    spots: Vec<u32>,
}

impl Numbered {
    pub(crate) fn new() -> Self {
        Numbered {
            hashes: Vec::new(),
            spots: vec![NONE; 16],
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.hashes.len()
    }

    /// The number of what has this hash and `is_it` says is the same, and
    /// whether it is a new one.
    #[inline]
    pub(crate) fn of(&mut self, hash: u64, mut is_it: impl FnMut(usize) -> bool) -> (usize, bool) {
        let mut at = place(hash, self.spots.len());
        loop {
            let number = self.spots[at];
            if number == NONE {
                break;
            }
            if self.hashes[number as usize] == hash && is_it(number as usize) {
                return (number as usize, false);
            }
            at = place(at as u64 + 1, self.spots.len());
        }
        let number = self.hashes.len();
        self.hashes.push(hash);
        self.spots[at] = number as u32;
        if self.hashes.len() * 2 > self.spots.len() {
            self.grow();
        }
        (number, true)
    }

    fn grow(&mut self) {
        let count = self.spots.len() * 2;
        self.spots.clear();
        self.spots.resize(count, NONE);
        for (number, hash) in self.hashes.iter().enumerate() {
            let mut at = place(*hash, count);
            while self.spots[at] != NONE {
                at = place(at as u64 + 1, count);
            }
            self.spots[at] = number as u32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::row::Real;

    fn rows_of(chains: &Chains, number: i64) -> Vec<u32> {
        let mut rows = Vec::new();
        let mut row = chains.of_number(number);
        while row != NONE {
            rows.push(row);
            row = chains.after(row);
        }
        rows
    }

    #[test]
    fn the_rows_of_a_number_come_in_order_however_far_apart_the_numbers_are() {
        for step in [1, 3, 1_000_003, i64::MAX / 200] {
            let keys: Vec<i64> = (0..300).map(|row| (row * 7 % 90 - 40) * step).collect();
            let chains = Chains::of_numbers(keys.clone());
            assert_eq!(matches!(chains, Chains::Dense { .. }), step < 10);
            for number in (-60..60).map(|number| number * step) {
                let expected = (0..300u32).filter(|&row| keys[row as usize] == number);
                assert_eq!(rows_of(&chains, number), expected.collect::<Vec<_>>());
            }
            // The keys are the multiples of the step from -40 to 49 times it.
            for number in [i64::MIN, i64::MAX, -40 * step - 1, 49 * step + 1] {
                assert!(rows_of(&chains, number).is_empty());
            }
        }
        assert!(rows_of(&Chains::of_numbers(Vec::new()), 0).is_empty());
        let far = Chains::of_numbers(vec![i64::MIN, i64::MAX, i64::MIN]);
        assert_eq!(rows_of(&far, i64::MIN), [0, 2]);
        assert_eq!(rows_of(&far, i64::MAX), [1]);
    }

    #[test]
    fn rows_are_found_by_the_hash_of_their_values() {
        let chains = Chains::of_hashes(vec![5, 9, 5, 5 + (1 << 40), 9]);
        let first = chains.of_hash(5, None);
        let second = chains.of_hash(5, Some(first));
        assert_eq!((first, second), (0, 2));
        assert_eq!(chains.of_hash(5, Some(second)), NONE);
        assert_eq!(chains.of_hash(7, None), NONE);
    }

    #[test]
    fn values_that_are_not_equal_have_other_hashes() {
        let hash = |values: &[Option<DataType>]| {
            let mut hash = Hash::new();
            for value in values {
                hash.value(value.as_ref());
            }
            hash.finish()
        };
        let text = |text: &str| Some(DataType::Text(text.to_string()));
        let all = [
            vec![None],
            vec![Some(DataType::Integer(0))],
            vec![Some(DataType::Integer(1))],
            vec![Some(DataType::Real(Real::new(1.5).unwrap()))],
            vec![text("")],
            vec![text("a")],
            vec![text("a\0")],
            vec![text("12345678")],
            vec![text("123456789")],
            vec![text("ab"), text("c")],
            vec![text("a"), text("bc")],
            vec![None, None],
        ];
        for (at, one) in all.iter().enumerate() {
            for (other_at, other) in all.iter().enumerate() {
                assert_eq!(
                    hash(one) == hash(other),
                    at == other_at,
                    "{one:?} {other:?}"
                );
            }
        }
    }

    #[test]
    fn things_are_numbered_as_they_come() {
        let mut numbered = Numbered::new();
        let mut known: Vec<u64> = Vec::new();
        for turn in 0..3u64 {
            for one in 0..500u64 {
                // Many have the same hash, and are told apart by what they are.
                let (number, is_new) = numbered.of(one % 7, |number| known[number] == one);
                assert_eq!((number as u64, is_new), (one, turn == 0));
                if is_new {
                    known.push(one);
                }
            }
        }
        assert_eq!(numbered.len(), 500);
    }
}
