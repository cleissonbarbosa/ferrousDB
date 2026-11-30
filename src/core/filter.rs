//! Reading no more rows than a `WHERE` can be true for.
//!
//! A condition is true for the same rows whenever it is tested. So one that
//! says what a column is equal to can be answered by an index of that column,
//! and one that names a single table can be tested before the table is joined
//! with others ([`super::join`]).
//!
//! What can fail is another matter. `10 / n > 1` fails the statement on a row
//! where `n` is 0, and it has to do so for the rows that the statement tests
//! it on as it is written, no more and no fewer: `ok AND 10 / n > 1` never
//! divides where `ok` is false. So only what never fails
//! ([`Condition::never_fails`]) is tested early, and only when nothing that
//! may fail is left untested for the rows that are left out by it.

use super::{
    condition::Condition,
    index::Index,
    row::{Row, Slot},
    table::{canonical_type, Table},
};

/// The rows at some places of a table, with their places. An index may tell
/// of rows that are not there, if it was not made of this table.
pub(crate) fn rows_at<'a, 'p>(
    rows: &'a [Row],
    places: &'p [usize],
) -> impl Iterator<Item = (usize, &'a Row)> + use<'a, 'p> {
    let found = places.iter();
    found.filter_map(|&place| Some((place, rows.get(place)?)))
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
    // The parts of it are not tested on the rows that are left out.
    if indexes.is_empty() || !filter.never_fails() {
        return None;
    }
    let found = filter.parts().into_iter().filter_map(|part| {
        let (column, values) = part.one_of()?;
        let Some(Slot::Column(at)) = column.slot else {
            return None;
        };
        let schema = table.schema.get(at)?;
        // An index tells numbers of different types apart, which are equal
        // when they are compared: 2 and 2.0.
        let kind = canonical_type(&schema.data_type)?;
        if values.iter().any(|value| value.get_type() != kind) {
            return None;
        }
        let is_of = |index: &&&Index| index.column_name() == Some(schema.name.as_str());
        let index = indexes.iter().find(is_of)?;
        let rows = values.iter().filter_map(|value| index.find(value));
        let mut places: Vec<usize> = rows.flatten().copied().collect();
        // Those of one value are in order already.
        if values.len() > 1 {
            places.sort_unstable();
            places.dedup();
        }
        Some(places)
    });
    found.min_by_key(Vec::len)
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
            "n > 1",
            "n <> 1",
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
    fn numbers_of_another_type_are_not_looked_up() {
        // 2.0 is equal to 2, and is another key of an index.
        assert_eq!(found(&["n"], "n = 2.0"), None);
        assert_eq!(found(&["price"], "price = 2"), None);
        assert_eq!(found(&["price"], "price = 2.0"), Some(vec![0, 1]));
    }

    #[test]
    fn what_may_fail_is_tested_on_every_row() {
        // The row without `n` would be left out, and the division with it.
        assert_eq!(found(&["n"], "n = 1 AND 10 / price > 1"), None);
        assert_eq!(found(&["n"], "10 / price > 1 AND n = 1"), None);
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
