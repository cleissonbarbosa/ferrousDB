//! The list of an `IN`, which a value is looked for in.
//!
//! `x IN (a, b, c)` is `x = a OR x = b OR x = c`, and that is how a short list
//! is tested. A long one, as what a subquery gives is, has its values put in
//! order, or in a table by their hash, the first time that it is tested, and a
//! value is then looked up in them: a statement does not compare each row with
//! each value.
//!
//! What a subquery gives is not written in the text of the condition that it is
//! in either, to be read back from it each time that the text is. The text has
//! a mark in its place ([`Given`]).

use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashSet},
    fmt,
    ops::Deref,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
};

use crate::core::{
    error_handling::FerrousDBError,
    params::Marks,
    row::DataType,
    scalar::{Collation, Kind, Scalar},
};

/// The most values that are compared one by one.
const FEW: usize = 4;

/// The most values of a list that an error shows.
const SHOWN: usize = 10;

/// What is between the parentheses of an `IN`. A copy is the same list, until
/// one of the two is changed.
#[derive(Clone)]
pub(crate) struct List(Arc<Items>);

struct Items {
    scalars: Vec<Scalar>,
    /// The values that it begins with, once they were looked for, if they are
    /// enough.
    sorted: OnceLock<Option<Sorted>>,
    /// The number of its mark, if it was given one.
    mark: Option<u64>,
}

/// To be changed: what is known of the items is not of the copy.
impl Clone for Items {
    fn clone(&self) -> Self {
        Items::from(self.scalars.clone())
    }
}

impl From<Vec<Scalar>> for Items {
    fn from(scalars: Vec<Scalar>) -> Self {
        Items {
            scalars,
            sorted: OnceLock::new(),
            mark: None,
        }
    }
}

impl List {
    /// The items, to change them.
    pub(crate) fn iter_mut(&mut self) -> std::slice::IterMut<'_, Scalar> {
        let items = Arc::make_mut(&mut self.0);
        items.sorted = OnceLock::new();
        items.mark = None;
        items.scalars.iter_mut()
    }

    /// Whether `value` is equal to one of the values that the list begins
    /// with, `None` being "unknown", and the items after them, which are still
    /// to be compared with it unless it is.
    ///
    /// The values after one that has to be computed are among those left: it
    /// may fail, and does so for the rows that no item before it is equal to.
    #[inline]
    pub(crate) fn find(
        &self,
        collation: Option<Collation>,
        value: &DataType,
    ) -> (Option<bool>, &[Scalar]) {
        match self.sorted(collation) {
            Some(sorted) => (sorted.has(value), &self.0.scalars[sorted.items..]),
            None => (Some(false), &self.0.scalars),
        }
    }

    /// As [`List::find`] with a text, for a list that is known to be
    /// [all values](List::is_of) and is looked in as it is.
    #[inline]
    pub(crate) fn has_text(&self, text: &str) -> Option<bool> {
        match self.sorted(None) {
            Some(sorted) => match &sorted.values {
                Values::Texts(texts) => match texts.contains(text) {
                    true => Some(true),
                    false => (!sorted.has_null).then_some(false),
                },
                _ => sorted.has(&DataType::Text(text.to_string())),
            },
            None => None,
        }
    }

    /// The values that it begins with ready to be looked in, if they are
    /// enough.
    #[inline]
    fn sorted(&self, collation: Option<Collation>) -> Option<&Sorted> {
        let items = &*self.0;
        if items.scalars.len() <= FEW {
            return None;
        }
        let sorted = items.sorted.get_or_init(|| {
            let sorted = Sorted::of(&items.scalars, collation);
            (sorted.items > FEW).then_some(sorted)
        });
        // The collation is of what is looked for, and does not change.
        sorted.as_ref().filter(|one| one.collation == collation)
    }

    /// How many values are to be looked for in an index for something that is
    /// compared as it is: those written twice count once in a long list.
    pub(crate) fn sought(&self) -> usize {
        self.sorted(None).map_or(self.len(), |sorted| {
            sorted.values.len() + self.len() - sorted.items
        })
    }

    /// Whether it is known that all of it is values that can be compared with
    /// what is of type `kind`, as they are.
    pub(crate) fn is_of(&self, collation: Option<Collation>, kind: Kind) -> bool {
        self.sorted(collation).is_some_and(|sorted| {
            let class = |one| kind.is_none_or(|kind| class_of(kind) == Some(one));
            sorted.items == self.len() && sorted.classes().into_iter().flatten().all(class)
        })
    }

    /// The bytes that stand for it in a text, if it was given a mark.
    pub(crate) fn mark(&self) -> Option<DataType> {
        let number = self.0.mark?;
        Some(DataType::Blob(Marks::of_list(number)))
    }

    /// The list that some bytes are the mark of.
    pub(crate) fn marked(bytes: &[u8]) -> Option<List> {
        let number = Marks::number_of_list(bytes)?;
        given().1.get(&number).cloned()
    }
}

impl From<Vec<Scalar>> for List {
    fn from(scalars: Vec<Scalar>) -> Self {
        List(Arc::new(scalars.into()))
    }
}

impl FromIterator<Scalar> for List {
    fn from_iter<I: IntoIterator<Item = Scalar>>(items: I) -> Self {
        Vec::from_iter(items).into()
    }
}

impl Deref for List {
    type Target = [Scalar];

    fn deref(&self) -> &[Scalar] {
        &self.0.scalars
    }
}

/// Two are the same when what is written in them is.
impl PartialEq for List {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0.scalars == other.0.scalars
    }
}

impl fmt::Debug for List {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.scalars.fmt(f)
    }
}

/// The lists that have a mark, by its number, and the last number.
static GIVEN: Mutex<(u64, BTreeMap<u64, List>)> = Mutex::new((0, BTreeMap::new()));

fn given() -> MutexGuard<'static, (u64, BTreeMap<u64, List>)> {
    // Nothing that may panic is done with it.
    GIVEN.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A list that has a mark: a blob that no SQL has, and that a condition whose
/// text has it as the only item of an `IN` is read with the list in its place,
/// while this lives.
///
/// So the text of a condition with what a subquery gave is short, and reading
/// it takes no longer the more values there are.
pub(crate) struct Given(List);

impl Given {
    pub(crate) fn new(scalars: Vec<Scalar>) -> Given {
        let mut given = given();
        given.0 += 1;
        let number = given.0;
        let list = List(Arc::new(Items {
            mark: Some(number),
            ..scalars.into()
        }));
        given.1.insert(number, list.clone());
        Given(list)
    }

    /// The digits of its mark, as those of a blob are written.
    pub(crate) fn digits(&self) -> String {
        match self.0.mark() {
            Some(DataType::Blob(bytes)) => crate::core::row::hex::encode(&bytes),
            _ => String::new(),
        }
    }

    /// An error of reading a condition with the mark of one of `lists` in it,
    /// which says the values in its place, or the first of them.
    pub(crate) fn told(lists: &[Given], err: FerrousDBError) -> FerrousDBError {
        let FerrousDBError::ParseError(mut text) = err else {
            return err;
        };
        for list in lists {
            let mark = format!("X'{}'", list.digits());
            if text.contains(&mark) {
                let mut values: Vec<String> =
                    list.0.iter().take(SHOWN).map(Scalar::plain).collect();
                values.extend((list.0.len() > SHOWN).then(|| "...".to_string()));
                text = text.replace(&mark, &values.join(", "));
            }
        }
        FerrousDBError::ParseError(text)
    }
}

impl Drop for Given {
    fn drop(&mut self) {
        // It is let go of after the others are free to be asked for.
        let list = (self.0 .0.mark).and_then(|number| given().1.remove(&number));
        drop(list);
    }
}

/// The values that a list begins with.
struct Sorted {
    /// How many items of the list they are, with those that are NULL or
    /// written twice.
    items: usize,
    has_null: bool,
    /// How the texts are compared.
    collation: Option<Collation>,
    values: Values,
}

/// Values, each once.
enum Values {
    /// They are all integers, as the ids of rows are, in order.
    Integers {
        sorted: Box<[i64]>,
        /// A bit for each number from the first to the last, where those are
        /// not much more than there are values.
        bits: Option<Box<[u64]>>,
    },
    /// They are all texts, which are equal when their bytes are.
    Texts(HashSet<Box<str>>),
    /// Those that can be compared with each other are together.
    Any(Box<[DataType]>),
}

impl Sorted {
    fn of(items: &[Scalar], collation: Option<Collation>) -> Self {
        let is_known = |item: &&Scalar| matches!(item, Scalar::Value(_) | Scalar::Null);
        let known: Vec<&Scalar> = items.iter().take_while(is_known).collect();
        let values = known.iter().filter_map(|item| match item {
            Scalar::Value(value) => Some(value),
            _ => None,
        });
        let integers: Option<Vec<i64>> = (values.clone())
            .map(|value| match value {
                DataType::Integer(integer) => Some(*integer),
                _ => None,
            })
            .collect();
        Sorted {
            items: known.len(),
            has_null: known.iter().any(|item| matches!(item, Scalar::Null)),
            collation,
            values: match integers {
                Some(integers) => Values::of_integers(integers),
                None if collation.is_none() && (values.clone()).all(is_text) => {
                    let texts = values.filter_map(|value| match value {
                        DataType::Text(text) => Some(text.as_str().into()),
                        _ => None,
                    });
                    Values::Texts(texts.collect())
                }
                None => {
                    let mut values: Vec<DataType> = values.cloned().collect();
                    values.sort_unstable_by(|one, other| order(collation, one, other));
                    values.dedup_by(|one, other| order(collation, one, other).is_eq());
                    Values::Any(values.into())
                }
            },
        }
    }

    /// Whether one of them is equal to `value`. If none is, it is unknown when
    /// one is NULL or of a type that `value` cannot be compared with.
    #[inline]
    fn has(&self, value: &DataType) -> Option<bool> {
        let (is_there, is_unknown) = match (&self.values, value) {
            (Values::Integers { sorted, bits }, DataType::Integer(value)) => {
                (has_integer(sorted, bits.as_deref(), *value), false)
            }
            (Values::Integers { sorted, .. }, value) => {
                let found = |one: &i64| order(self.collation, &DataType::Integer(*one), value);
                let is_there = sorted.binary_search_by(found).is_ok();
                (is_there, !sorted.is_empty() && class(value) != NUMBER)
            }
            (Values::Texts(texts), DataType::Text(value)) => {
                (texts.contains(value.as_str()), false)
            }
            (Values::Texts(texts), _) => (false, !texts.is_empty()),
            (Values::Any(values), value) => {
                let found = |one: &DataType| order(self.collation, one, value);
                let is_there = values.binary_search_by(found).is_ok();
                let mut classes = self.classes().into_iter().flatten();
                (is_there, classes.any(|one| one != class(value)))
            }
        };
        match is_there {
            true => Some(true),
            false => (!is_unknown && !self.has_null).then_some(false),
        }
    }

    /// The classes of the first and of the last: all are of one if they are.
    fn classes(&self) -> [Option<u8>; 2] {
        match &self.values {
            Values::Integers { sorted, .. } => [sorted.first().map(|_| NUMBER), None],
            Values::Texts(texts) => [texts.iter().next().map(|_| TEXT), None],
            Values::Any(values) => [values.first(), values.last()].map(|one| one.map(class)),
        }
    }
}

impl Values {
    fn len(&self) -> usize {
        match self {
            Values::Integers { sorted, .. } => sorted.len(),
            Values::Texts(texts) => texts.len(),
            Values::Any(values) => values.len(),
        }
    }

    fn of_integers(mut integers: Vec<i64>) -> Values {
        integers.sort_unstable();
        integers.dedup();
        let bits = integers.first().zip(integers.last());
        let bits = bits.and_then(|(first, last)| {
            let words = last.abs_diff(*first) / 64 + 1;
            // They take no more than twice what the values do.
            let words = usize::try_from(words).ok()?;
            (words <= 2 * integers.len()).then(|| {
                let mut bits = vec![0_u64; words];
                for integer in &integers {
                    let at = integer.abs_diff(*first) as usize;
                    bits[at / 64] |= 1 << (at % 64);
                }
                bits.into()
            })
        });
        Values::Integers {
            sorted: integers.into(),
            bits,
        }
    }
}

#[inline]
fn has_integer(sorted: &[i64], bits: Option<&[u64]>, value: i64) -> bool {
    let (Some(bits), Some(first)) = (bits, sorted.first()) else {
        return sorted.binary_search(&value).is_ok();
    };
    let at = value.abs_diff(*first);
    let word = usize::try_from(at / 64).ok().and_then(|at| bits.get(at));
    value >= *first && word.is_some_and(|word| word >> (at % 64) & 1 == 1)
}

/// Orders values that can be compared as [`Collation::compare`] does, which is
/// what `=` goes by, and the others by what they are.
fn order(collation: Option<Collation>, left: &DataType, right: &DataType) -> Ordering {
    Collation::compare(collation, left, right).unwrap_or_else(|| class(left).cmp(&class(right)))
}

/// The class of the numbers.
const NUMBER: u8 = 0;

/// The class of the texts.
const TEXT: u8 = 1;

fn is_text(value: &DataType) -> bool {
    matches!(value, DataType::Text(_))
}

/// Which values can be compared with each other: those of one class.
fn class(value: &DataType) -> u8 {
    match value {
        DataType::Integer(_) | DataType::Real(_) => NUMBER,
        DataType::Text(_) => TEXT,
        DataType::Boolean(_) => 2,
        DataType::Blob(_) => 3,
    }
}

/// The class of the values of a type.
fn class_of(kind: &str) -> Option<u8> {
    match kind {
        "INTEGER" | "REAL" => Some(NUMBER),
        "TEXT" => Some(TEXT),
        "BOOLEAN" => Some(2),
        "BLOB" => Some(3),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Real;

    /// What comparing `value` with each of `items` in turn gives, and how many
    /// were not compared because they have to be computed.
    fn one_by_one(
        items: &[Scalar],
        collation: Option<Collation>,
        value: &DataType,
    ) -> (Option<bool>, usize) {
        let mut found = Some(false);
        for (at, item) in items.iter().enumerate() {
            let equal = match item {
                Scalar::Value(item) => Collation::compare(collation, value, item),
                Scalar::Null => None,
                _ => return (found, items.len() - at),
            };
            match equal.map(Ordering::is_eq) {
                Some(true) => return (Some(true), 0),
                Some(false) => {}
                None => found = None,
            }
        }
        (found, 0)
    }

    fn values() -> Vec<DataType> {
        let big = 1_i64 << 53;
        let integers = [
            i64::MIN,
            -big - 1,
            -big,
            -2,
            0,
            1,
            2,
            big,
            big + 1,
            i64::MAX,
        ];
        let reals = [
            -1e300,
            -(big as f64),
            -2.5,
            -0.0,
            0.5,
            1.0,
            2.0,
            big as f64,
            9_223_372_036_854_775_808.0,
        ];
        let texts = ["", " ", "a", "A", "a ", "A  ", "ab", "É", "é", "1"];
        let blobs: [&[u8]; 3] = [b"", b"a", b"ab"];
        let mut values: Vec<DataType> = integers.map(DataType::Integer).into();
        values.extend(reals.map(|real| DataType::Real(Real::new(real).unwrap())));
        values.extend(texts.map(|text| DataType::Text(text.to_string())));
        values.extend([true, false].map(DataType::Boolean));
        values.extend(blobs.map(|blob| DataType::Blob(blob.into())));
        values
    }

    /// Lists of every length around where they are put in order, of the values
    /// of one class or of all, with a NULL or an item that has to be computed.
    #[test]
    fn a_value_is_found_as_it_is_by_comparing_it_with_each() {
        let values = values();
        let mut next = 20_261_226_u64;
        let mut below = |n: usize| {
            next = next.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (next >> 33) as usize % n
        };
        let collations = [
            None,
            Some(Collation::Binary),
            Some(Collation::NoCase),
            Some(Collation::RTrim),
        ];
        let mut found = [0; 3];
        for round in 0..4_000 {
            let of = below(5) as u8;
            let some: Vec<&DataType> = values
                .iter()
                .filter(|value| of == 4 || class(value) == of)
                .collect();
            let mut items: Vec<Scalar> = (0..below(3 * FEW))
                .map(|_| Scalar::Value(some[below(some.len())].clone()))
                .collect();
            if below(3) == 0 {
                items.insert(below(items.len() + 1), Scalar::Null);
            }
            if below(3) == 0 {
                let computed = Scalar::Negative(Box::new(Scalar::Null));
                items.insert(below(items.len() + 1), computed);
            }
            let collation = collations[round % collations.len()];
            let list = List::from(items.clone());
            for value in &values {
                let (is_in, left) = list.find(collation, value);
                // What `Condition::test` does with the rest.
                let (rest, computed) = one_by_one(left, collation, value);
                let given = match (is_in, rest) {
                    (Some(true), _) | (_, Some(true)) => (Some(true), 0),
                    (Some(false), Some(false)) => (Some(false), computed),
                    _ => (None, computed),
                };
                let wanted = one_by_one(&items, collation, value);
                assert_eq!(given, wanted, "{value:?} in {items:?} with {collation:?}");
                found[wanted.0.map_or(2, usize::from)] += 1;
            }
        }
        assert!(found.iter().all(|&times| times > 1_000), "{found:?}");
    }

    #[test]
    fn a_long_list_is_put_in_order_once_and_again_after_a_change() {
        let integers = |many: i64| (1..=many).map(|n| Scalar::Value(DataType::Integer(2 * n)));
        let mut list: List = integers(100).collect();
        let (ten, eleven) = (DataType::Integer(10), DataType::Integer(11));
        assert_eq!(list.find(None, &ten), (Some(true), &[][..]));
        assert_eq!(list.find(None, &eleven), (Some(false), &[][..]));
        let same = list.clone();
        assert!(Arc::ptr_eq(&list.0, &same.0));
        assert!(same.0.sorted.get().is_some());

        for item in list.iter_mut() {
            if let Scalar::Value(DataType::Integer(n)) = item {
                *n += 1;
            }
        }
        assert_eq!(list.find(None, &ten), (Some(false), &[][..]));
        assert_eq!(list.find(None, &eleven), (Some(true), &[][..]));
        assert_eq!(same.find(None, &ten), (Some(true), &[][..]));
        assert_ne!(list, same);

        let short: List = integers(FEW as i64).collect();
        assert_eq!(short.find(None, &ten).1.len(), FEW);
    }

    #[test]
    fn a_list_with_a_mark_is_read_from_it_while_it_is_kept() {
        let integers = |many: i64| (1..=many).map(|n| Scalar::Value(DataType::Integer(3 * n)));
        let bytes = |list: &Given| match list.0.mark() {
            Some(DataType::Blob(bytes)) => bytes.to_vec(),
            other => panic!("{other:?}"),
        };
        let one = Given::new(integers(50).collect());
        let other = Given::new(integers(2).collect());
        let (of_one, of_other) = (bytes(&one), bytes(&other));
        let read = List::marked(&of_one).unwrap();
        assert!(Arc::ptr_eq(&read.0, &one.0 .0));
        assert_eq!(List::marked(&of_other).unwrap().len(), 2);
        assert!(List::marked(b"no mark").is_none());
        assert!(List::marked(&of_one[1..]).is_none());

        // What is changed is no longer what the mark is of.
        let mut changed = read.clone();
        changed.iter_mut().for_each(|item| *item = Scalar::Null);
        assert!(changed.mark().is_none() && read.mark().is_some());

        // An error has the values, or the first of them.
        let text = format!("X'{}' and X'{}'", one.digits(), other.digits());
        let kept = [one, other];
        let told = Given::told(&kept, FerrousDBError::ParseError(text)).to_string();
        let first = "3, 6, 9, 12, 15, 18, 21, 24, 27, 30, ... and 3, 6";
        assert!(told.contains(first), "{told}");

        drop(kept);
        assert!(List::marked(&of_one).is_none() && List::marked(&of_other).is_none());
        assert_eq!(read.find(None, &DataType::Integer(9)).0, Some(true));
    }

    #[test]
    fn what_a_long_list_has_is_told_as_a_whole() {
        let list =
            |values: &[DataType]| -> List { values.iter().cloned().map(Scalar::Value).collect() };
        let integers: Vec<DataType> = [5, 5, 9, -7, 5, 1 << 40].map(DataType::Integer).into();
        let texts: Vec<DataType> = ["a", "b", "b", "c", "d", "e"]
            .map(|text| DataType::Text(text.to_string()))
            .into();
        let (numbers, words) = (list(&integers), list(&texts));
        assert_eq!((numbers.sought(), words.sought()), (4, 5));
        assert!(numbers.is_of(None, Some("REAL")) && words.is_of(None, Some("TEXT")));
        assert!(!numbers.is_of(None, Some("TEXT")) && !words.is_of(None, Some("BLOB")));
        assert_eq!(words.has_text("b"), Some(true));
        assert_eq!(words.has_text("B"), Some(false));
        assert_eq!(numbers.has_text("5"), None);

        let both = list(&[integers.clone(), texts].concat());
        assert!(both.is_of(None, None) && !both.is_of(None, Some("INTEGER")));
        // It may be equal to the NULL.
        let with_null: List = integers
            .into_iter()
            .map(Scalar::Value)
            .chain([Scalar::Null])
            .collect();
        assert_eq!(with_null.find(None, &DataType::Integer(6)).0, None);
        // Too few to be looked at so.
        assert!(!list(&[DataType::Integer(1)]).is_of(None, None));
    }

    #[test]
    fn a_list_in_order_is_not_used_with_another_collation() {
        let texts = ('a'..='z').map(|text| Scalar::Value(DataType::Text(text.to_string())));
        let list: List = texts.collect();
        let text = DataType::Text("B".to_string());
        assert_eq!(list.find(None, &text), (Some(false), &[][..]));
        assert_eq!(list.find(Some(Collation::NoCase), &text).1.len(), 26);
    }
}
