//! Reading no more rows than a `WHERE` can be true for.
//!
//! A condition is true for the same rows whenever it is tested. So one that
//! says what a column is equal to, or between which values it is, can be
//! answered by an index of that column, and one that names a single table can
//! be tested before the table is joined with others ([`crate::core::join`]).
//!
//! What can fail is another matter. `10 / n > 1` fails the statement on a row
//! where `n` is 0, and it has to do so for the rows that the statement tests
//! it on as it is written, no more and no fewer: `ok AND 10 / n > 1` never
//! divides where `ok` is false. So only what never fails
//! ([`Condition::never_fails`]) is tested early, and only when nothing that
//! may fail is left untested for the rows that are left out by it.

use std::ops::Bound;

use crate::core::{
    condition::{Comparison, Condition},
    index::{Index, IndexType},
    row::{DataType, Row, Slot},
    scalar::{Column, Scalar},
    table::{canonical_type, Table},
};

#[cfg(test)]
thread_local! {
    static READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Counts the rows of tables that a statement looks at, for tests to tell
/// whether it read what its plan says. It is nothing otherwise.
#[inline]
pub(crate) fn count_read(rows: usize) {
    #[cfg(test)]
    READ.with(|read| read.set(read.get() + rows));
    #[cfg(not(test))]
    let _ = rows;
}

/// What `run` gives, and how many rows of tables it looked at.
#[cfg(test)]
pub(crate) fn rows_read<T>(run: impl FnOnce() -> T) -> (T, usize) {
    READ.with(|read| read.set(0));
    let given = run();
    (given, READ.with(std::cell::Cell::get))
}

/// The rows at some places of a table, with their places. An index may tell
/// of rows that are not there, if it was not made of this table.
pub(crate) fn rows_at<'a, 'p>(
    rows: &'a [Row],
    places: &'p [usize],
) -> impl Iterator<Item = (usize, &'a Row)> + use<'a, 'p> {
    let found = places.iter();
    found.filter_map(|&place| Some((place, rows.get(place)?)))
}

/// The lowest and the highest values that a column is asked to have.
pub(crate) type Bounds = (Bound<DataType>, Bound<DataType>);

/// Rows that a range may have in any table, however few rows that has.
const FEW_ROWS: usize = 32;

/// How many rows are tested in the time that a value is looked for in an
/// index.
const ROWS_PER_VALUE: usize = 8;

/// The rows of a table that an index found for a `WHERE`.
pub(crate) struct Found<'i> {
    pub(crate) index: &'i Index,
    /// Where the column of the index is in the table.
    pub(crate) column: usize,
    pub(crate) by: Lookup,
    /// Where the rows are, in ascending order.
    pub(crate) places: Vec<usize>,
}

/// What a column is asked to have.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Lookup {
    /// One of these values: `a = 1` or `a IN (1, 2)`.
    Values(Vec<DataType>),
    /// A value within these bounds: `a > 1`, `a BETWEEN 1 AND 5`, or what
    /// several of them say together.
    Range(Bound<DataType>, Bound<DataType>),
}

/// Where the rows of `table` that `filter` can be true for are, in ascending
/// order, if an index of it tells; otherwise every row has to be read. No row
/// that it is true for is left out, so testing it on these gives the rows it
/// selects. Of the parts of it that an index answers, it is the one with the
/// fewest rows.
///
/// `filter` is of rows that have the columns of `table` first, as the first
/// table of a `FROM` does. `indexes` are those of the table.
pub(crate) fn places(table: &Table, indexes: &[&Index], filter: &Condition) -> Option<Vec<usize>> {
    found(table, indexes, filter, None).map(|found| found.places)
}

/// The same, with the index that tells and what it was asked. What is said of
/// the bounds of the column at `bounded` is left to whoever reads its index in
/// order.
///
/// A range with half the rows of the table or more is not read in an index:
/// finding them all and putting them in order takes longer than reading the
/// table.
pub(crate) fn found<'i>(
    table: &Table,
    indexes: &[&'i Index],
    filter: &Condition,
    bounded: Option<usize>,
) -> Option<Found<'i>> {
    // The parts of it are not tested on the rows that are left out.
    if indexes.is_empty() || !filter.never_fails() {
        return None;
    }
    let mut best: Option<Found<'i>> = None;
    let fewer = |best: &Option<Found>| best.as_ref().map_or(usize::MAX, |one| one.places.len());
    for (column, values) in equalities(table, table.rows.len(), filter) {
        let Some(index) = index_of(table, indexes, column, false) else {
            continue;
        };
        let rows = values.iter().filter_map(|value| index.find(value));
        let mut places: Vec<usize> = rows.flatten().copied().collect();
        // Those of one value are in order already.
        if values.len() > 1 {
            places.sort_unstable();
            places.dedup();
        }
        if places.len() < fewer(&best) {
            let by = Lookup::Values(values);
            best = Some(Found {
                index,
                column,
                by,
                places,
            });
        }
    }
    let most = (table.rows.len() / 2).max(FEW_ROWS);
    for (column, (low, high)) in ranges(table, filter) {
        let Some(index) = index_of(table, indexes, column, true) else {
            continue;
        };
        if Some(column) == bounded {
            continue;
        }
        // One with more rows than the best so far is not looked at further.
        let most = most.min(fewer(&best));
        let Some(places) = within(index, (low.clone(), high.clone()), most) else {
            continue;
        };
        best = Some(Found {
            index,
            column,
            by: Lookup::Range(low, high),
            places,
        });
    }
    best
}

/// The positions of the rows within `bounds` in an index, in ascending order,
/// unless there are `most` of them or more.
fn within(index: &Index, bounds: Bounds, most: usize) -> Option<Vec<usize>> {
    let mut places = Vec::new();
    for (_, rows) in index.range(bounds)? {
        places.extend_from_slice(rows);
        if places.len() >= most {
            return None;
        }
    }
    if places.len() >= most {
        return None;
    }
    places.sort_unstable();
    Some(places)
}

/// An index of one column of `table`, of all its rows, that can tell where the
/// rows of a value are; or, with `ordered`, those within bounds.
pub(crate) fn index_of<'i>(
    table: &Table,
    indexes: &[&'i Index],
    column: usize,
    ordered: bool,
) -> Option<&'i Index> {
    let name = &table.schema.get(column)?.name;
    let is_of = |index: &&&'i Index| {
        index.column_name() == Some(name.as_str())
            && (!ordered || *index.index_type() == IndexType::BTree)
    };
    indexes.iter().find(is_of).copied()
}

/// The parts of `filter` that say which values a column of `table` is one of,
/// with where the column is and the values as its index keeps them.
///
/// One with many values for the `rows` that the table has is left out: looking
/// for each in an index takes longer than testing every row.
pub(crate) fn equalities(
    table: &Table,
    rows: usize,
    filter: &Condition,
) -> Vec<(usize, Vec<DataType>)> {
    let most = (rows / ROWS_PER_VALUE).max(FEW_ROWS);
    let parts = filter.parts().into_iter();
    let parts = parts.filter_map(|part| {
        if part.sought() > most {
            return None;
        }
        let (column, values) = part.one_of()?;
        let (at, kind) = column_of(table, column)?;
        let values = values.into_iter().map(|value| key_of(kind, value));
        Some((at, values.collect::<Option<Vec<DataType>>>()?))
    });
    parts.collect()
}

/// What the parts of `filter` say together of the values of the columns of
/// `table` that they compare with values, by column, in the order of the
/// first part about each.
pub(crate) fn ranges(table: &Table, filter: &Condition) -> Vec<(usize, Bounds)> {
    let mut ranges: Vec<(usize, Bounds)> = Vec::new();
    for part in filter.parts() {
        let Some((column, low, high)) = bounds_of(part) else {
            continue;
        };
        let Some((at, kind)) = column_of(table, column) else {
            continue;
        };
        let key = |bound: Bound<&DataType>| match bound {
            Bound::Included(value) => key_of(kind, value).map(Bound::Included),
            Bound::Excluded(value) => key_of(kind, value).map(Bound::Excluded),
            Bound::Unbounded => Some(Bound::Unbounded),
        };
        let (Some(low), Some(high)) = (key(low), key(high)) else {
            continue;
        };
        match ranges.iter_mut().find(|(column, _)| *column == at) {
            Some((_, (lowest, highest))) => {
                *lowest = tighter(lowest.clone(), low, true);
                *highest = tighter(highest.clone(), high, false);
            }
            None => ranges.push((at, (low, high))),
        }
    }
    ranges
}

/// The column that a part of a `WHERE` compares with values, and the lowest
/// and highest values it can be true for.
fn bounds_of(part: &Condition) -> Option<(&Column, Bound<&DataType>, Bound<&DataType>)> {
    match part {
        Condition::Compare(Scalar::Column(column), comparison, Scalar::Value(value)) => {
            let (low, high) = bounds(*comparison, value)?;
            Some((column, low, high))
        }
        Condition::Compare(Scalar::Value(value), comparison, Scalar::Column(column)) => {
            let flipped = match comparison {
                Comparison::Lt => Comparison::Gt,
                Comparison::LtEq => Comparison::GtEq,
                Comparison::Gt => Comparison::Lt,
                Comparison::GtEq => Comparison::LtEq,
                _ => return None,
            };
            let (low, high) = bounds(flipped, value)?;
            Some((column, low, high))
        }
        Condition::Between {
            operand: Scalar::Column(column),
            low: Scalar::Value(low),
            high: Scalar::Value(high),
            negated: false,
        } => Some((column, Bound::Included(low), Bound::Included(high))),
        _ => None,
    }
}

/// The bounds of `column <comparison> value`.
fn bounds(
    comparison: Comparison,
    value: &DataType,
) -> Option<(Bound<&DataType>, Bound<&DataType>)> {
    Some(match comparison {
        Comparison::Lt => (Bound::Unbounded, Bound::Excluded(value)),
        Comparison::LtEq => (Bound::Unbounded, Bound::Included(value)),
        Comparison::Gt => (Bound::Excluded(value), Bound::Unbounded),
        Comparison::GtEq => (Bound::Included(value), Bound::Unbounded),
        Comparison::Eq | Comparison::NotEq => return None,
    })
}

/// The bound of two that leaves out more: the higher of two lowest values, or
/// the lower of two highest.
fn tighter(one: Bound<DataType>, other: Bound<DataType>, lowest: bool) -> Bound<DataType> {
    let value = |bound: &Bound<DataType>| match bound {
        Bound::Included(value) | Bound::Excluded(value) => Some(value.clone()),
        Bound::Unbounded => None,
    };
    match (value(&one), value(&other)) {
        (None, _) => other,
        (_, None) => one,
        (Some(a), Some(b)) if a == b => match one {
            // The same value, which only one of them takes.
            Bound::Excluded(_) => one,
            _ => other,
        },
        (Some(a), Some(b)) if (a > b) == lowest => one,
        _ => other,
    }
}

/// Where a column that a part names is in `table`, and its stored type.
fn column_of(table: &Table, column: &Column) -> Option<(usize, &'static str)> {
    let Some(Slot::Column(at)) = column.slot else {
        return None;
    };
    let kind = canonical_type(&table.schema.get(at)?.data_type)?;
    Some((at, kind))
}

/// A value as an index of a column of the stored type `kind` keeps the values
/// it is equal to, if they are all one: an index tells numbers of different
/// types apart, which are equal when they are compared, as 2 and 2.0 are. A
/// number of the other type is one only when it is exactly the same.
fn key_of(kind: &str, value: &DataType) -> Option<DataType> {
    match value {
        DataType::Integer(number) if kind == "REAL" => {
            crate::core::row::Real::exact(*number).map(DataType::Real)
        }
        DataType::Real(number) if kind == "INTEGER" => number.whole().map(DataType::Integer),
        value => (value.get_type() == kind).then(|| value.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{core::index::IndexType, ColumnSchema, DataType, Real};

    /// A table of `(n INTEGER, name TEXT, price REAL)`, with the indexes that
    /// are asked for.
    fn stock(indexed: &[&str]) -> (Table, Vec<Index>) {
        let column = |name: &str, kind: &str| ColumnSchema::new(name.to_string(), kind.to_string());
        let schema = vec![
            column("n", "INTEGER"),
            column("name", "TEXT"),
            column("price", "REAL"),
        ];
        let mut table = Table::new("stock".to_string(), schema);
        let rows: [(Option<i64>, &str, i64); 6] = [
            (Some(1), "pen", 2),
            (Some(2), "ink", 2),
            (None, "pen", 3),
            (Some(1), "cup", 4),
            (Some(3), "pen", 5),
            (Some(2), "pen", 6),
        ];
        for (n, name, price) in rows {
            let values = vec![
                n.map(DataType::Integer),
                Some(DataType::Text(name.to_string())),
                Real::new(price as f64).map(DataType::Real),
            ];
            table.add_row(values).unwrap();
        }
        let indexes = indexed.iter().map(|column| {
            let mut index = Index::new("stock".to_string(), column.to_string(), IndexType::BTree);
            index.rebuild(&table);
            index
        });
        let indexes = indexes.collect();
        (table, indexes)
    }

    /// The positions an index gives for a `WHERE`, or `None` if all the rows
    /// are read.
    fn found(indexed: &[&str], condition: &str) -> Option<Vec<usize>> {
        let (table, indexes) = stock(indexed);
        let indexes: Vec<&Index> = indexes.iter().collect();
        let filter = Condition::parse(&table, condition).unwrap();
        places(&table, &indexes, &filter)
    }

    #[test]
    fn an_index_tells_the_rows_of_a_value() {
        assert_eq!(found(&["n"], "n = 1"), Some(vec![0, 3]));
        assert_eq!(found(&["n"], "2 = n"), Some(vec![1, 5]));
        assert_eq!(found(&["n"], "n = 9"), Some(vec![]));
        assert_eq!(
            found(&["name"], "name = 'pen' AND price > 2"),
            Some(vec![0, 2, 4, 5])
        );
        assert_eq!(
            found(&["n"], "n = '3'"),
            Some(vec![4]),
            "a text read as the number"
        );
    }

    #[test]
    fn the_rows_of_several_values_come_in_the_order_of_the_table() {
        assert_eq!(found(&["n"], "n IN (3, 1)"), Some(vec![0, 3, 4]));
        assert_eq!(found(&["n"], "n IN (2, 2, NULL)"), Some(vec![1, 5]));
        assert_eq!(found(&["n"], "n IN (NULL)"), Some(vec![]));
    }

    #[test]
    fn the_part_with_the_fewest_rows_is_the_one_looked_up() {
        assert_eq!(
            found(&["n", "name"], "name = 'pen' AND n = 3"),
            Some(vec![4])
        );
        assert_eq!(
            found(&["n", "name"], "n = 1 AND name = 'pen'"),
            Some(vec![0, 3])
        );
        assert_eq!(
            found(&["n", "name"], "(n = 2 AND price > 0) AND name = 'ink'"),
            Some(vec![1])
        );
    }

    #[test]
    fn every_row_is_read_when_no_index_answers() {
        for condition in [
            "name = 'pen'",
            "n <> 1",
            "n NOT BETWEEN 1 AND 2",
            "n > price",
            "n BETWEEN 1 AND price",
            "n NOT IN (1, 2)",
            "n = 1 OR n = 2",
            "NOT n = 1",
            "n IS NULL",
            "n = NULL",
            "n + 0 = 1",
            "n IN (1, price)",
        ] {
            assert_eq!(found(&["n"], condition), None, "{condition}");
        }
        assert_eq!(found(&[], "n = 1"), None);
    }

    #[test]
    fn numbers_of_another_type_are_looked_up_as_the_type_of_the_column() {
        // 2.0 is equal to 2, and is another key of an index.
        assert_eq!(found(&["n"], "n = 2.0"), Some(vec![1, 5]));
        assert_eq!(found(&["price"], "price = 2"), Some(vec![0, 1]));
        assert_eq!(found(&["price"], "price = 2.0"), Some(vec![0, 1]));
        assert_eq!(
            found(&["price"], "price BETWEEN 3 AND 5"),
            Some(vec![2, 3, 4])
        );
        // No integer is equal to it.
        assert_eq!(found(&["n"], "n = 2.5"), None);
        assert_eq!(found(&["n"], "n < 2.5"), None);
        assert_eq!(found(&["price"], "price > 9007199254740993"), None);
    }

    #[test]
    fn an_index_tells_the_rows_within_bounds() {
        assert_eq!(found(&["n"], "n > 1"), Some(vec![1, 4, 5]));
        assert_eq!(found(&["n"], "n >= 2"), Some(vec![1, 4, 5]));
        assert_eq!(found(&["n"], "n < 2"), Some(vec![0, 3]));
        assert_eq!(found(&["n"], "2 > n"), Some(vec![0, 3]));
        assert_eq!(found(&["n"], "n <= 1"), Some(vec![0, 3]));
        assert_eq!(found(&["n"], "n BETWEEN 2 AND 3"), Some(vec![1, 4, 5]));
        assert_eq!(found(&["n"], "n > 1 AND n < 3"), Some(vec![1, 5]));
        assert_eq!(found(&["n"], "n >= 2 AND n > 2"), Some(vec![4]));
        assert_eq!(found(&["n"], "n <= 2 AND n < 2"), Some(vec![0, 3]));
        assert_eq!(found(&["n"], "n > 2 AND n < 2"), Some(vec![]));
        assert_eq!(found(&["n"], "n BETWEEN 3 AND 1"), Some(vec![]));
        assert_eq!(found(&["name"], "name >= 'o'"), Some(vec![0, 2, 4, 5]));
        assert_eq!(
            found(&["n"], "n > '2'"),
            Some(vec![4]),
            "a text read as the number"
        );
    }

    #[test]
    fn a_range_takes_a_btree_index() {
        let (table, _) = stock(&[]);
        let mut hash = Index::new("stock".to_string(), "n".to_string(), IndexType::Hash);
        hash.rebuild(&table);
        let filter = Condition::parse(&table, "n > 1").unwrap();
        assert_eq!(places(&table, &[&hash], &filter), None);
        let filter = Condition::parse(&table, "n = 1").unwrap();
        assert_eq!(places(&table, &[&hash], &filter), Some(vec![0, 3]));
    }

    #[test]
    fn the_range_with_the_fewest_rows_is_the_one_looked_up() {
        assert_eq!(found(&["n", "price"], "n > 0 AND price > 5"), Some(vec![5]));
        assert_eq!(found(&["n", "price"], "price > 0 AND n = 3"), Some(vec![4]));
        assert_eq!(
            found(&["n", "price"], "n = 1 AND price < 10"),
            Some(vec![0, 3])
        );
    }

    #[test]
    fn what_may_fail_is_tested_on_every_row() {
        // The row without `n` would be left out, and the division with it.
        assert_eq!(found(&["n"], "n = 1 AND 10 / price > 1"), None);
        assert_eq!(found(&["n"], "10 / price > 1 AND n = 1"), None);
        assert_eq!(found(&["n"], "n > 1 AND 10 / price > 1"), None);
    }

    #[test]
    fn rows_that_are_not_there_are_left_out() {
        let (table, _) = stock(&[]);
        let mut index = Index::new("stock".to_string(), "n".to_string(), IndexType::BTree);
        index.insert(DataType::Integer(1), 3);
        index.insert(DataType::Integer(1), 60);
        let filter = Condition::parse(&table, "n = 1").unwrap();
        let places = places(&table, &[&index], &filter).unwrap();
        assert_eq!(places, [3, 60]);
        let rows: Vec<usize> = rows_at(&table.rows, &places)
            .map(|(place, _)| place)
            .collect();
        assert_eq!(rows, [3]);
    }
}
