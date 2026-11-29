use std::{collections::HashMap, fmt::Display, str::FromStr};

use serde::{Deserialize, Serialize};

/// A value stored in a column.
///
/// Values are totally ordered, as sorting and indexes need: integers by their
/// numeric value, text by its content (code point by code point, so `B` comes
/// before `a`) and `false` before `true`. Values of different types, which a
/// column never mixes, sort as text, then integers, then booleans.
///
/// The variants must stay in this order: it is the order of the types above
/// and it is also how the database file tells the types apart.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DataType {
    Text(String),
    Integer(i64),
    Boolean(bool),
}

impl DataType {
    pub fn get_type(&self) -> &'static str {
        match self {
            DataType::Integer(_) => "INTEGER",
            DataType::Text(_) => "TEXT",
            DataType::Boolean(_) => "BOOLEAN",
        }
    }

    pub fn get_value(&self) -> String {
        match self {
            DataType::Integer(value) => value.to_string(),
            DataType::Text(value) => value.clone(),
            DataType::Boolean(value) => value.to_string(),
        }
    }
}

impl Display for DataType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DataType::Integer(value) => write!(f, "{}", value),
            DataType::Text(value) => write!(f, "\"{}\"", value),
            DataType::Boolean(value) => write!(f, "{}", value),
        }
    }
}

impl FromStr for DataType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.parse::<i64>() {
            Ok(value) => Ok(DataType::Integer(value)),
            Err(_) => match s.parse::<bool>() {
                Ok(value) => Ok(DataType::Boolean(value)),
                Err(_) => Ok(DataType::Text(s.to_string())),
            },
        }
    }
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
/// Represents a row in a database table.
pub struct Row {
    /// The data in the row.
    pub data: HashMap<String, DataType>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashSet};

    fn text(value: &str) -> DataType {
        DataType::Text(value.to_string())
    }

    #[test]
    fn integers_sort_by_value_and_not_by_their_digits() {
        let mut values: Vec<DataType> = [100, 9, -1, 10, i64::MAX, 0, -10, i64::MIN]
            .into_iter()
            .map(DataType::Integer)
            .collect();
        values.sort();

        let expected = [i64::MIN, -10, -1, 0, 9, 10, 100, i64::MAX].map(DataType::Integer);
        assert_eq!(values, expected);
    }

    #[test]
    fn text_sorts_by_content_and_false_comes_before_true() {
        let mut values = [
            text("b"),
            DataType::Boolean(true),
            text("ab"),
            text(""),
            DataType::Boolean(false),
            text("a"),
            text("B"),
            text("é"),
        ];
        values.sort();

        let expected = [
            text(""),
            text("B"),
            text("a"),
            text("ab"),
            text("b"),
            text("é"),
            DataType::Boolean(false),
            DataType::Boolean(true),
        ];
        assert_eq!(values, expected);
    }

    #[test]
    fn values_of_different_types_never_interleave() {
        let types = [
            [text(""), text("zzz")],
            [DataType::Integer(i64::MIN), DataType::Integer(i64::MAX)],
            [DataType::Boolean(false), DataType::Boolean(true)],
        ];
        for (position, earlier) in types.iter().enumerate() {
            for later in &types[position + 1..] {
                assert!(earlier.iter().max() < later.iter().min());
            }
        }
    }

    #[test]
    fn the_order_agrees_with_equality_and_hashing() {
        let values = [
            text("1"),
            text("true"),
            text("01"),
            DataType::Integer(1),
            DataType::Integer(0),
            DataType::Boolean(true),
            DataType::Boolean(false),
        ];
        for a in &values {
            for b in &values {
                assert_eq!(a.cmp(b).is_eq(), a == b, "{:?} and {:?}", a, b);
                assert_eq!(a.cmp(b), b.cmp(a).reverse(), "{:?} and {:?}", a, b);
                assert_eq!(a.partial_cmp(b), Some(a.cmp(b)));
            }
        }
        let hashed: HashSet<_> = values.iter().collect();
        let ordered: BTreeSet<_> = values.iter().collect();
        assert_eq!(hashed.len(), ordered.len());
    }

    #[test]
    fn every_64_bit_integer_is_read_as_an_integer() {
        for (written, value) in [
            ("9999999999", 9_999_999_999),
            ("-9999999999", -9_999_999_999),
            ("2147483648", 2_147_483_648),
            ("-2147483649", -2_147_483_649),
            ("9223372036854775807", i64::MAX),
            ("-9223372036854775808", i64::MIN),
        ] {
            assert_eq!(written.parse(), Ok(DataType::Integer(value)));
        }
    }

    #[test]
    fn other_values_are_read_as_before() {
        for (written, value) in [
            ("42", DataType::Integer(42)),
            ("-42", DataType::Integer(-42)),
            ("+42", DataType::Integer(42)),
            ("007", DataType::Integer(7)),
            ("2147483647", DataType::Integer(2_147_483_647)),
            ("true", DataType::Boolean(true)),
            ("false", DataType::Boolean(false)),
            ("TRUE", text("TRUE")),
            ("1.5", text("1.5")),
            (" 1", text(" 1")),
            ("", text("")),
            ("Ana", text("Ana")),
            // One past the largest integer: kept whole, as text.
            ("9223372036854775808", text("9223372036854775808")),
        ] {
            assert_eq!(written.parse(), Ok(value));
        }
    }
}
