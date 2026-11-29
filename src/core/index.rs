use std::collections::BTreeMap;
use std::ops::{Bound, RangeBounds};

use serde::{Deserialize, Deserializer, Serialize};

use crate::{DataType, Row};

/// Finds the rows of a table by the value of one column.
///
/// Rows are known by their position in the table. A row with no value in the
/// column is not in the index, so what the index lists can be fewer rows than
/// the table has.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct Index {
    table_name: String,
    column_name: String,
    index_type: IndexType,
    /// The rows holding each value: never an empty list, always in ascending
    /// order and without repeats. In the database file this reads the same as
    /// the `HashMap` it once was.
    #[serde(deserialize_with = "sorted_entries")]
    entries: BTreeMap<DataType, Vec<usize>>,
}

/// What an index is asked to answer.
///
/// Both kinds are kept as an ordered map. A hash index still refuses the
/// questions about order, so that nothing comes to depend on an order it does
/// not promise.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub enum IndexType {
    /// Equality, ranges and ordered iteration.
    BTree,
    /// Equality only.
    Hash,
}

impl Index {
    pub fn new(table_name: String, column_name: String, index_type: IndexType) -> Self {
        Index {
            table_name,
            column_name,
            index_type,
            entries: BTreeMap::new(),
        }
    }

    /// Adds a row. Rows added in ascending order, as new rows are, cost
    /// O(log values).
    pub fn insert(&mut self, value: DataType, row_index: usize) {
        add_row(self.entries.entry(value).or_default(), row_index);
    }

    /// The rows holding `value`, in ascending order.
    pub fn find(&self, value: &DataType) -> Option<&Vec<usize>> {
        self.entries.get(value)
    }

    /// Takes a row out. The row is found in O(log rows), but the rows after it
    /// in the list of `value` then move down one place, so to take thousands
    /// of rows off one value a single [`Index::rebuild`] is much faster.
    pub fn remove(&mut self, value: &DataType, row_index: usize) {
        let Some(rows) = self.entries.get_mut(value) else {
            return;
        };
        if let Ok(position) = rows.binary_search(&row_index) {
            rows.remove(position);
        }
        if rows.is_empty() {
            self.entries.remove(value);
        }
    }

    /// Moves a row from one value to another, at the cost of
    /// [`Index::remove`].
    pub fn update(&mut self, old_value: &DataType, new_value: DataType, row_index: usize) {
        if *old_value != new_value {
            self.remove(old_value, row_index);
        }
        self.insert(new_value, row_index);
    }

    /// Name of the table the index belongs to.
    pub fn table_name(&self) -> &str {
        &self.table_name
    }

    /// Name of the column the index is on.
    pub fn column_name(&self) -> &str {
        &self.column_name
    }

    /// Whether it answers about order or only about equality.
    pub fn index_type(&self) -> &IndexType {
        &self.index_type
    }

    /// Follows the column it is on to other names. The rows do not change.
    pub(crate) fn rename(&mut self, table_name: &str, column_name: &str) {
        self.table_name = table_name.to_string();
        self.column_name = column_name.to_string();
    }

    /// Builds the entries again from `rows`, for when rows changed position.
    pub fn rebuild(&mut self, rows: &[Row]) {
        self.entries.clear();
        for (row_index, row) in rows.iter().enumerate() {
            let Some(value) = row.data.get(&self.column_name) else {
                continue;
            };
            // Only the first row with a value needs a copy of it.
            match self.entries.get_mut(value) {
                Some(rows) => add_row(rows, row_index),
                None => self.insert(value.clone(), row_index),
            }
        }
    }

    /// Whether any row holds `value`: what UNIQUE asks of a new row.
    pub fn contains(&self, value: &DataType) -> bool {
        self.entries.contains_key(value)
    }

    /// Whether a row other than `row_index` holds `value`: what UNIQUE asks of
    /// a row that is changing, which may keep the value it has.
    pub fn contains_besides(&self, value: &DataType, row_index: usize) -> bool {
        self.entries
            .get(value)
            .is_some_and(|rows| rows.iter().any(|&row| row != row_index))
    }

    /// The values within `bounds` and the rows holding each one, from the
    /// lowest value to the highest; `rev()` goes the other way. The rows of
    /// one value are in ascending order.
    ///
    /// Bounds that nothing can be within, as in `x > 5 AND x < 3`, give no
    /// values. An open end reaches into the types that sort after the bound's
    /// own, which a column never mixes.
    ///
    /// `None` if this is a hash index.
    pub fn range(
        &self,
        bounds: impl RangeBounds<DataType>,
    ) -> Option<impl DoubleEndedIterator<Item = (&DataType, &[usize])>> {
        if self.index_type == IndexType::Hash {
            return None;
        }
        // `BTreeMap::range` panics on bounds that cross.
        let within = match (bounds.start_bound(), bounds.end_bound()) {
            (Bound::Included(start), Bound::Included(end)) if start > end => None,
            (Bound::Included(start), Bound::Excluded(end))
            | (Bound::Excluded(start), Bound::Included(end))
            | (Bound::Excluded(start), Bound::Excluded(end))
                if start >= end =>
            {
                None
            }
            limits => Some(self.entries.range::<DataType, _>(limits)),
        };
        Some(
            within
                .into_iter()
                .flatten()
                .map(|(value, rows)| (value, rows.as_slice())),
        )
    }

    /// Every value and the rows holding it, from the lowest value to the
    /// highest. See [`Index::range`].
    ///
    /// `None` if this is a hash index.
    pub fn iter_ordered(&self) -> Option<impl DoubleEndedIterator<Item = (&DataType, &[usize])>> {
        self.range(..)
    }
}

/// Adds a row to the rows holding a value, keeping them in order.
fn add_row(rows: &mut Vec<usize>, row_index: usize) {
    if rows.last().is_none_or(|&last| last < row_index) {
        rows.push(row_index);
    } else if let Err(position) = rows.binary_search(&row_index) {
        rows.insert(position, row_index);
    }
}

/// Reads the entries from a database file. Files from before the rows were
/// kept in order can list them in any order, and looking up a row would then
/// miss it.
fn sorted_entries<'de, D>(deserializer: D) -> Result<BTreeMap<DataType, Vec<usize>>, D::Error>
where
    D: Deserializer<'de>,
{
    let mut entries = BTreeMap::<DataType, Vec<usize>>::deserialize(deserializer)?;
    entries.retain(|_, rows| {
        rows.sort_unstable();
        rows.dedup();
        !rows.is_empty()
    });
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// The index as it was before its entries were ordered, for reading and
    /// writing the files of that time.
    #[derive(Debug, Serialize, Deserialize, PartialEq)]
    struct UnorderedIndex {
        table_name: String,
        column_name: String,
        index_type: IndexType,
        entries: HashMap<DataType, Vec<usize>>,
    }

    /// Written by the code of that time. The index is on column `c` of table
    /// `t` and its entries are, in this order, `true: [2]`, `-7: [0]`,
    /// `'\u{e7}': [5]` and `300: [3, 4, 1]`, that last list out of order
    /// because of an update.
    #[rustfmt::skip]
    const UNORDERED_BYTES: [u8; 153] = [
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x74, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x63, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00,
        0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xf9, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc3, 0xa7, 0x01, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x00, 0x2c, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    fn int(value: i64) -> DataType {
        DataType::Integer(value)
    }

    fn text(value: &str) -> DataType {
        DataType::Text(value.to_string())
    }

    fn index(index_type: IndexType, entries: &[(i64, usize)]) -> Index {
        let mut index = Index::new("t".to_string(), "c".to_string(), index_type);
        for (value, row) in entries {
            index.insert(int(*value), *row);
        }
        index
    }

    fn btree(entries: &[(i64, usize)]) -> Index {
        index(IndexType::BTree, entries)
    }

    /// The rows of a range, or of the whole index, one list per value.
    fn rows<'a>(
        values: Option<impl Iterator<Item = (&'a DataType, &'a [usize])>>,
    ) -> Vec<(DataType, Vec<usize>)> {
        values
            .expect("a B-tree index answers questions about order")
            .map(|(value, rows)| (value.clone(), rows.to_vec()))
            .collect()
    }

    /// Checks what the rest of the index counts on.
    fn assert_well_formed(index: &Index) {
        for (value, rows) in &index.entries {
            assert!(!rows.is_empty(), "no rows for {:?}", value);
            assert!(rows.is_sorted_by(|a, b| a < b), "{:?}: {:?}", value, rows);
        }
    }

    #[test]
    fn iteration_follows_the_values_in_both_directions() {
        let index = btree(&[(100, 0), (9, 1), (10, 2), (-1, 3), (9, 4)]);

        let mut expected = vec![
            (int(-1), vec![3]),
            (int(9), vec![1, 4]),
            (int(10), vec![2]),
            (int(100), vec![0]),
        ];
        assert_eq!(rows(index.iter_ordered()), expected);
        expected.reverse();
        assert_eq!(rows(index.iter_ordered().map(|all| all.rev())), expected);
    }

    #[test]
    fn a_range_holds_the_values_between_its_bounds() {
        let index = btree(&[(10, 0), (20, 1), (30, 2), (20, 3)]);
        let values = |bounds: (Bound<DataType>, Bound<DataType>)| -> Vec<i64> {
            rows(index.range(bounds))
                .into_iter()
                .map(|(value, _)| match value {
                    DataType::Integer(value) => value,
                    other => panic!("unexpected {:?}", other),
                })
                .collect()
        };
        use Bound::{Excluded, Included, Unbounded};

        assert_eq!(values((Included(int(10)), Included(int(20)))), [10, 20]);
        assert_eq!(values((Excluded(int(10)), Included(int(20)))), [20]);
        assert_eq!(values((Included(int(10)), Excluded(int(20)))), [10]);
        assert!(values((Excluded(int(10)), Excluded(int(20)))).is_empty());
        assert_eq!(values((Excluded(int(10)), Unbounded)), [20, 30]);
        assert_eq!(values((Unbounded, Excluded(int(30)))), [10, 20]);
        assert_eq!(values((Included(int(11)), Included(int(29)))), [20]);
        assert!(values((Included(int(31)), Unbounded)).is_empty());
        assert_eq!(
            rows(index.range(int(20)..)),
            [(int(20), vec![1, 3]), (int(30), vec![2])]
        );
    }

    #[test]
    fn bounds_that_cross_give_no_values_instead_of_panicking() {
        let index = btree(&[(3, 0), (4, 1), (5, 2)]);
        use Bound::{Excluded, Included};

        for bounds in [
            (Included(int(5)), Included(int(3))),
            (Excluded(int(5)), Excluded(int(3))),
            (Included(int(5)), Excluded(int(3))),
            (Excluded(int(5)), Included(int(3))),
            (Excluded(int(4)), Excluded(int(4))),
            (Included(int(4)), Excluded(int(4))),
            (Excluded(int(4)), Included(int(4))),
            (Included(int(4)), Included(text("4"))),
        ] {
            assert_eq!(rows(index.range(bounds.clone())), [], "{:?}", bounds);
        }
        let bounds = (Included(int(4)), Included(int(4)));
        assert_eq!(rows(index.range(bounds)), [(int(4), vec![1])]);
    }

    #[test]
    fn a_hash_index_answers_equality_but_not_order() {
        let index = index(IndexType::Hash, &[(2, 0), (1, 1)]);

        assert_eq!(index.find(&int(2)), Some(&vec![0]));
        assert!(index.contains(&int(1)));
        assert!(index.range(int(1)..).is_none());
        assert!(index.iter_ordered().is_none());
    }

    #[test]
    fn rows_of_a_value_stay_in_order_whatever_order_they_come_in() {
        let mut index = btree(&[(1, 5), (1, 0), (1, 3), (1, 3), (1, 9)]);
        assert_eq!(index.find(&int(1)), Some(&vec![0, 3, 5, 9]));

        index.remove(&int(1), 3);
        index.remove(&int(1), 4);
        index.remove(&int(2), 0);
        assert_eq!(index.find(&int(1)), Some(&vec![0, 5, 9]));

        index.update(&int(1), int(2), 5);
        index.update(&int(1), int(2), 0);
        assert_eq!(index.find(&int(1)), Some(&vec![9]));
        assert_eq!(index.find(&int(2)), Some(&vec![0, 5]));

        index.update(&int(1), int(2), 9);
        assert_eq!(index.find(&int(1)), None);
        assert_eq!(rows(index.iter_ordered()), [(int(2), vec![0, 5, 9])]);
    }

    #[test]
    fn an_update_to_the_value_a_row_already_has_changes_nothing() {
        let mut index = btree(&[(1, 0), (1, 1), (1, 2)]);
        let before = index.clone();
        index.update(&int(1), int(1), 0);
        assert_eq!(index, before);
    }

    #[test]
    fn unique_checks_tell_a_new_row_from_one_that_keeps_its_value() {
        let index = btree(&[(1, 0), (2, 1), (2, 5)]);

        assert!(index.contains(&int(1)));
        assert!(!index.contains(&int(3)));

        assert!(!index.contains_besides(&int(1), 0));
        assert!(index.contains_besides(&int(1), 1));
        assert!(index.contains_besides(&int(2), 1));
        assert!(index.contains_besides(&int(2), 5));
        assert!(index.contains_besides(&int(2), 7));
        assert!(!index.contains_besides(&int(3), 0));
    }

    #[test]
    fn rebuilding_lists_every_row_that_has_a_value() {
        let row = |value: Option<DataType>| Row {
            data: value
                .map(|value| ("c".to_string(), value))
                .into_iter()
                .collect(),
        };
        let mut index = btree(&[(8, 0), (9, 50)]);

        index.rebuild(&[
            row(Some(text("b"))),
            row(None),
            row(Some(text("a"))),
            row(Some(text("b"))),
        ]);

        assert_eq!(index.column_name(), "c");
        assert_eq!(index.table_name(), "t");
        assert_eq!(
            rows(index.iter_ordered()),
            [(text("a"), vec![2]), (text("b"), vec![0, 3])]
        );
        index.rebuild(&[]);
        assert_eq!(rows(index.iter_ordered()), []);
    }

    /// Runs the same random changes on an index and on the plainest model of
    /// one: the value of each row.
    #[test]
    fn random_changes_keep_the_index_like_a_scan_of_the_table() {
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut random = |limit: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % limit
        };
        let mut index = btree(&[]);
        let mut table: Vec<Option<i64>> = vec![None; 60];

        for step in 0..5_000 {
            let row = random(60) as usize;
            let value = random(12) as i64;
            match (table[row], random(3)) {
                (Some(old), 0) => {
                    index.remove(&int(old), row);
                    table[row] = None;
                }
                (Some(old), _) => {
                    index.update(&int(old), int(value), row);
                    table[row] = Some(value);
                }
                (None, _) => {
                    index.insert(int(value), row);
                    table[row] = Some(value);
                }
            }

            assert_well_formed(&index);
            let mut expected: Vec<(i64, usize)> = table
                .iter()
                .enumerate()
                .filter_map(|(row, value)| value.map(|value| (value, row)))
                .collect();
            expected.sort();
            let listed: Vec<(DataType, usize)> = rows(index.iter_ordered())
                .into_iter()
                .flat_map(|(value, rows)| rows.into_iter().map(move |row| (value.clone(), row)))
                .collect();
            let expected: Vec<(DataType, usize)> = expected
                .into_iter()
                .map(|(value, row)| (int(value), row))
                .collect();
            assert_eq!(listed, expected, "after step {}", step);
        }
    }

    #[test]
    fn bytes_of_the_unordered_format_open_as_an_ordered_index() {
        let index: Index = bincode::deserialize(&UNORDERED_BYTES).unwrap();

        assert_eq!(index.table_name(), "t");
        assert_eq!(index.column_name(), "c");
        assert_eq!(
            rows(index.iter_ordered()),
            [
                (text("\u{e7}"), vec![5]),
                (int(-7), vec![0]),
                (int(300), vec![1, 3, 4]),
                (DataType::Boolean(true), vec![2]),
            ]
        );

        // Every row can still be taken out, even those listed out of order.
        let mut index = index;
        for row in [3, 4, 1] {
            index.remove(&int(300), row);
        }
        assert!(!index.contains(&int(300)));
    }

    #[test]
    fn bytes_of_the_ordered_format_open_in_the_unordered_one() {
        let index: Index = bincode::deserialize(&UNORDERED_BYTES).unwrap();
        let bytes = bincode::serialize(&index).unwrap();
        assert_eq!(bytes.len(), UNORDERED_BYTES.len());

        // The struct below stands for the old code only if it reads what the
        // old code wrote.
        let mut written_then: UnorderedIndex = bincode::deserialize(&UNORDERED_BYTES).unwrap();
        for rows in written_then.entries.values_mut() {
            rows.sort();
        }
        let read_back: UnorderedIndex = bincode::deserialize(&bytes).unwrap();
        assert_eq!(read_back, written_then);
    }

    #[test]
    fn both_formats_hold_the_same_entries_for_many_values() {
        for index_type in [IndexType::BTree, IndexType::Hash] {
            let mut old = UnorderedIndex {
                table_name: "t".to_string(),
                column_name: "c".to_string(),
                index_type: index_type.clone(),
                entries: HashMap::new(),
            };
            let mut new = Index::new("t".to_string(), "c".to_string(), index_type);
            for row in 0..1_000 {
                let value = match row % 3 {
                    0 => int(row as i64 % 40 - 20),
                    1 => text(&format!("value {}", row % 70)),
                    _ => DataType::Boolean(row % 2 == 0),
                };
                old.entries.entry(value.clone()).or_default().push(row);
                new.insert(value, row);
            }

            let old_bytes = bincode::serialize(&old).unwrap();
            let new_bytes = bincode::serialize(&new).unwrap();
            assert_eq!(old_bytes.len(), new_bytes.len());
            assert_eq!(bincode::deserialize::<Index>(&old_bytes).unwrap(), new);
            assert_eq!(
                bincode::deserialize::<UnorderedIndex>(&new_bytes).unwrap(),
                old
            );
        }
    }

    #[test]
    fn opening_drops_repeated_rows_and_values_without_rows() {
        let old = UnorderedIndex {
            table_name: "t".to_string(),
            column_name: "c".to_string(),
            index_type: IndexType::BTree,
            entries: HashMap::from([(int(1), vec![4, 2, 4]), (int(2), vec![])]),
        };
        let bytes = bincode::serialize(&old).unwrap();

        let index: Index = bincode::deserialize(&bytes).unwrap();
        assert_well_formed(&index);
        assert_eq!(index.find(&int(1)), Some(&vec![2, 4]));
        assert!(!index.contains(&int(2)));
    }

    #[test]
    fn a_damaged_index_is_an_error_and_not_a_panic() {
        for length in 0..UNORDERED_BYTES.len() {
            assert!(bincode::deserialize::<Index>(&UNORDERED_BYTES[..length]).is_err());
        }
    }
}
