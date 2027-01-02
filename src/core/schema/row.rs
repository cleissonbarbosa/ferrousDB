use std::{
    borrow::Cow,
    cmp::Ordering,
    fmt::{Display, Write},
    hash::{Hash, Hasher},
    str::FromStr,
};

use serde::{Deserialize, Serialize};

/// A value stored in a column.
///
/// Values are totally ordered, as sorting and indexes need: integers by their
/// numeric value, text by its content (code point by code point, so `B` comes
/// before `a`), `false` before `true`, and blobs byte by byte. Values of
/// different types, which a column never mixes, sort as text, then integers,
/// booleans, reals and blobs.
///
/// The variants must stay in this order, which is the order of the types above.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DataType {
    Text(String),
    Integer(i64),
    Boolean(bool),
    Real(Real),
    Blob(#[serde(with = "hex")] Box<[u8]>),
}

/// A number that can have a fraction: an IEEE 754 double that is neither
/// infinite nor "not a number", and whose zero has no sign. Two of them are
/// equal exactly when they are the same number.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct Real(f64);

impl Real {
    /// The number, if it can be one.
    pub fn new(number: f64) -> Option<Self> {
        // Adding zero takes the sign from it.
        number.is_finite().then_some(Real(number + 0.0))
    }

    /// The whole number, if it is one that can be told from the next.
    pub fn exact(number: i64) -> Option<Self> {
        let real = number as f64;
        (real as i128 == i128::from(number)).then_some(Real(real))
    }

    /// The number written as SQL, or as `f64` reads it.
    pub fn parse(text: &str) -> Option<Self> {
        Real::new(text.parse().ok()?)
    }

    pub fn get(self) -> f64 {
        self.0
    }

    /// The whole number it is, if it is one that fits.
    pub fn whole(self) -> Option<i64> {
        // The first that does not fit is 2 to the power of 63.
        let fits =
            self.0.fract() == 0.0 && (-(2.0_f64.powi(63))..2.0_f64.powi(63)).contains(&self.0);
        fits.then_some(self.0 as i64)
    }

    /// Compares with a whole number, without rounding either.
    pub(crate) fn cmp_integer(self, number: i64) -> Ordering {
        // A whole number this small is the same as a real one.
        const EXACT: i64 = 1 << 53;
        if (-EXACT..=EXACT).contains(&number) {
            let ordering = self.0.partial_cmp(&(number as f64));
            return ordering.unwrap_or(Ordering::Equal);
        }
        // Two to the power of 63, past which no whole number of 64 bits is.
        const LIMIT: f64 = 9_223_372_036_854_775_808.0;
        if self.0 >= LIMIT {
            return Ordering::Greater;
        }
        if self.0 < -LIMIT {
            return Ordering::Less;
        }
        let whole = self.0.trunc();
        let fraction = self.0 - whole;
        (whole as i64)
            .cmp(&number)
            .then(fraction.partial_cmp(&0.0).unwrap_or(Ordering::Equal))
    }
}

impl Eq for Real {}

impl Ord for Real {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl PartialOrd for Real {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Hash for Real {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.to_bits().hash(state);
    }
}

impl TryFrom<f64> for Real {
    type Error = String;

    fn try_from(number: f64) -> Result<Self, String> {
        Real::new(number).ok_or_else(|| format!("{number} is not a number that can be kept"))
    }
}

impl From<Real> for f64 {
    fn from(real: Real) -> f64 {
        real.0
    }
}

/// Writes the fewest digits that are read as the same number, always with a
/// point or an exponent.
impl Display for Real {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.0)
    }
}

/// Blobs as text, two digits for each byte.
pub mod hex {
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn encode(bytes: &[u8]) -> String {
        let mut text = String::with_capacity(bytes.len() * 2);
        encode_into(bytes, &mut text);
        text
    }

    pub(crate) fn encode_into(bytes: &[u8], text: &mut String) {
        const DIGITS: [u8; 16] = *b"0123456789ABCDEF";
        let digits = bytes.iter().flat_map(|byte| [byte >> 4, byte & 0xf]);
        text.extend(digits.map(|digit| char::from(DIGITS[usize::from(digit)])));
    }

    /// The bytes, if `text` is nothing but an even number of digits.
    pub fn decode(text: &str) -> Option<Vec<u8>> {
        let digit = |c: &u8| char::from(*c).to_digit(16).map(|digit| digit as u8);
        let pairs = text.as_bytes().chunks(2).map(|pair| match pair {
            [high, low] => Some(digit(high)? << 4 | digit(low)?),
            _ => None,
        });
        pairs.collect()
    }

    pub(crate) fn serialize<S: Serializer>(bytes: &[u8], to: S) -> Result<S::Ok, S::Error> {
        to.serialize_str(&encode(bytes))
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Box<[u8]>, D::Error> {
        let text = String::deserialize(from)?;
        let bytes = decode(&text).ok_or_else(|| D::Error::custom("not a list of bytes"))?;
        Ok(bytes.into())
    }
}

impl DataType {
    pub fn get_type(&self) -> &'static str {
        match self {
            DataType::Integer(_) => "INTEGER",
            DataType::Text(_) => "TEXT",
            DataType::Boolean(_) => "BOOLEAN",
            DataType::Real(_) => "REAL",
            DataType::Blob(_) => "BLOB",
        }
    }

    /// The value as text. But for a text, it is how it is written in SQL.
    pub fn get_value(&self) -> String {
        match self {
            DataType::Integer(value) => value.to_string(),
            DataType::Text(value) => value.clone(),
            DataType::Boolean(value) => value.to_string(),
            DataType::Real(value) => value.to_string(),
            DataType::Blob(value) => format!("x'{}'", hex::encode(value)),
        }
    }
}

impl DataType {
    /// The value as it is written in SQL.
    pub fn to_sql(&self) -> String {
        let mut text = String::new();
        self.write_sql(&mut text);
        text
    }

    /// Writes the value as SQL has it at the end of `text`.
    pub(crate) fn write_sql(&self, text: &mut String) {
        match self {
            DataType::Integer(value) => {
                let _ = write!(text, "{value}");
            }
            DataType::Text(value) => {
                text.reserve(value.len() + 2);
                text.push('\'');
                // A quote is written twice.
                for (at, part) in value.split('\'').enumerate() {
                    text.push_str(if at > 0 { "''" } else { "" });
                    text.push_str(part);
                }
                text.push('\'');
            }
            other => text.push_str(&other.get_value()),
        }
    }
}

impl Display for DataType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DataType::Text(value) => write!(f, "\"{}\"", value),
            other => f.write_str(&other.get_value()),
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
                // A whole number that is too large is kept whole, as text.
                Err(_) if s.contains(['.', 'e', 'E']) => Ok(match Real::parse(s) {
                    Some(value) => DataType::Real(value),
                    None => DataType::Text(s.to_string()),
                }),
                Err(_) => Ok(DataType::Text(s.to_string())),
            },
        }
    }
}

/// The name a statement calls the id of a row by, in a table that has no
/// column of that name.
pub(crate) const ROW_ID: &str = "rowid";

/// A row of a table.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Row {
    /// Tells the row from every other that its table has or ever had, but for
    /// those that a rollback took back. It is never changed, and the rows of a
    /// table are in the order of their ids.
    pub id: i64,
    /// A value for each column, in the order of the schema. `None` is NULL.
    pub values: Vec<Option<DataType>>,
}

/// Where a row keeps what a name stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Slot {
    Column(usize),
    RowId,
    /// The value of a parameter, by its place among them, in what is planned
    /// once for any values. A plan puts them after the columns that it reads,
    /// so nothing that is run has one.
    Given(usize),
}

/// Puts a copy of `value` in `held`. A text takes the place of the one that
/// was there, where there was one, instead of a place of its own.
#[inline]
pub(crate) fn keep(held: &mut Option<DataType>, value: Option<&DataType>) {
    match (held, value) {
        (Some(DataType::Text(held)), Some(DataType::Text(text))) => {
            held.clear();
            held.push_str(text);
        }
        (held, value) => *held = value.cloned(),
    }
}

impl Row {
    /// The value of the column at `position` of the schema, unless it is NULL.
    #[inline]
    pub fn get(&self, position: usize) -> Option<&DataType> {
        self.values.get(position)?.as_ref()
    }

    #[inline]
    pub(crate) fn at(&self, slot: Slot) -> Option<Cow<'_, DataType>> {
        match slot {
            Slot::Column(position) => self.get(position).map(Cow::Borrowed),
            Slot::RowId => Some(Cow::Owned(DataType::Integer(self.id))),
            Slot::Given(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashSet};

    fn real(value: f64) -> DataType {
        DataType::Real(Real::new(value).unwrap())
    }

    fn blob(bytes: &[u8]) -> DataType {
        DataType::Blob(bytes.into())
    }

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
            [real(f64::MIN), real(f64::MAX)],
            [blob(b""), blob(&[0xff; 9])],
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
            real(1.0),
            real(-0.0),
            real(f64::MIN_POSITIVE),
            blob(b"1"),
            blob(b""),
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
    fn a_real_is_a_number_with_one_zero() {
        assert_eq!(real(-0.0), real(0.0));
        assert_eq!(real(-0.0).to_string(), "0.0");
        for none in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(Real::new(none), None);
        }
        for (number, written) in [
            (0.1 + 0.2, "0.30000000000000004"),
            (10.0, "10.0"),
            (1e16, "1e16"),
            (-2.5e-9, "-2.5e-9"),
            (f64::MAX, "1.7976931348623157e308"),
            (5e-324, "5e-324"),
        ] {
            assert_eq!(real(number).to_string(), written);
            assert_eq!(Real::parse(written), Real::new(number));
        }
        assert!(real(f64::MIN) < real(-1.0) && real(-1.0) < real(0.0));
    }

    #[test]
    fn whole_numbers_and_reals_are_compared_without_rounding() {
        let limit = 1_i64 << 53;
        assert_eq!(Real::exact(limit).map(Real::get), Some(9007199254740992.0));
        assert_eq!(Real::exact(limit + 1), None);
        assert_eq!(Real::exact(i64::MAX), None);
        assert_eq!(Real::exact(i64::MIN).and_then(Real::whole), Some(i64::MIN));
        let compare = |real: f64, number| Real::new(real).unwrap().cmp_integer(number);
        assert_eq!(compare(9007199254740992.0, limit + 1), Ordering::Less);
        assert_eq!(compare(9223372036854775808.0, i64::MAX), Ordering::Greater);
        assert_eq!(compare(-9223372036854775808.0, i64::MIN), Ordering::Equal);
        assert_eq!(compare(-9223372036854777856.0, i64::MIN), Ordering::Less);
        assert_eq!(compare(1e300, 5), Ordering::Greater);
        assert_eq!(compare(-1e300, -5), Ordering::Less);
        assert_eq!(compare(2.5, 2), Ordering::Greater);
        assert_eq!(compare(2.5, 3), Ordering::Less);
        assert_eq!(compare(-2.5, -2), Ordering::Less);
        assert_eq!(compare(-2.5, -3), Ordering::Greater);
        assert_eq!(compare(-0.5, 0), Ordering::Less);
        assert_eq!(compare(0.5, 0), Ordering::Greater);
        let whole = |real: f64| Real::new(real).unwrap().whole();
        assert_eq!(whole(3.0), Some(3));
        assert_eq!(whole(3.5), None);
        assert_eq!(whole(9223372036854775808.0), None);
        assert_eq!(whole(-9223372036854775808.0), Some(i64::MIN));
    }

    #[test]
    fn blobs_are_written_as_digits() {
        assert_eq!(blob(&[0, 10, 255]).get_value(), "x'000AFF'");
        assert_eq!(blob(b"").to_string(), "x''");
        assert_eq!(hex::decode("000aFf"), Some(vec![0, 10, 255]));
        for wrong in ["0", "0g", "é", " 00", "000"] {
            assert_eq!(hex::decode(wrong), None, "{wrong}");
        }
        // As the log writes it.
        for (value, written) in [
            (blob(&[0xab]), "{\"Blob\":\"AB\"}"),
            (real(2.5), "{\"Real\":2.5}"),
        ] {
            assert_eq!(serde_json::to_string(&value).unwrap(), written);
            assert_eq!(serde_json::from_str::<DataType>(written).unwrap(), value);
        }
        assert!(serde_json::from_str::<DataType>("{\"Blob\":\"A\"}").is_err());
        assert!(serde_json::from_str::<DataType>("{\"Real\":1e999}").is_err());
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
            ("1.5", real(1.5)),
            ("-.5", real(-0.5)),
            ("1e3", real(1000.0)),
            ("1e999", text("1e999")),
            ("inf", text("inf")),
            ("nan", text("nan")),
            ("e", text("e")),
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
