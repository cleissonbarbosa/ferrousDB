//! Expressions that have a value, such as `price * 2` and `LOWER(name)`:
//! reading them from SQL and writing them back, checking them against a table
//! and computing them.
//!
//! Reading one takes two steps. [`Scalar::from_expr`] looks at how it is
//! written, and [`Scalar::bind`] at what it is about: the columns it names and
//! the types of what it is made of. Only then can it be computed.
//!
//! The parser nests a chain such as `a + b - c` one level per operator, up to
//! thousands of them. A [`Scalar`] keeps it as a list, so that nothing that
//! walks one ever recurses more than the brackets in it allow.

use std::{borrow::Cow, cmp::Ordering};

use sqlparser::ast::{self, BinaryOperator, CastKind, Expr, Ident, UnaryOperator};
use sqlparser::tokenizer::Token;

use super::{
    aggregate::{is_aggregate, Aggregate},
    clock,
    condition::{self, Condition},
    error_handling::FerrousDBError,
    json, names, params,
    parser::{
        limits::{parse_within_limits, parser_error},
        sql_parser::{literal, literal_error},
    },
    query::refuse,
    row::{hex, Real, Row, Slot},
    table::{canonical_type, Table},
};
use crate::DataType;

/// The stored type of an expression, or `None` where there is no telling, as
/// with NULL.
pub(crate) type Kind = Option<&'static str>;

pub(crate) const NUMBERS: &[&str] = &["INTEGER", "REAL"];

pub(crate) const CURRENT_TIMESTAMP: &str = "CURRENT_TIMESTAMP";

/// An expression with a value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Scalar {
    Column(Column),
    Value(DataType),
    Null,
    Negative(Box<Scalar>),
    /// Operators of one precedence, applied from left to right.
    Chain(Box<Scalar>, Vec<(Operator, Scalar)>),
    /// A value read as one of another stored type.
    Cast(Box<Scalar>, &'static str),
    Call(Function, Vec<Scalar>),
    Case(Case),
    /// Whether a condition is true.
    Condition(Box<Condition>),
    /// One that is for a group of rows.
    Aggregate(Aggregate),
}

/// A column that an expression names.
#[derive(Debug, Clone)]
pub(crate) struct Column {
    /// The name of its table, where that is written.
    pub(crate) qualifier: Option<String>,
    pub(crate) name: String,
    /// Where its values are, once that is known. Until then the expression is
    /// never computed.
    pub(crate) slot: Option<Slot>,
}

/// Two that are known to have their values at the same place are the same one,
/// however they are written.
impl PartialEq for Column {
    fn eq(&self, other: &Self) -> bool {
        match (self.slot, other.slot) {
            (Some(slot), Some(other)) => slot == other,
            _ => {
                let of = |column: &Column| column.slot;
                self.qualifier == other.qualifier
                    && self.name == other.name
                    && of(self) == of(other)
            }
        }
    }
}

impl Column {
    pub(crate) fn named(name: impl Into<String>) -> Self {
        Column {
            qualifier: None,
            name: name.into(),
            slot: None,
        }
    }

    #[inline]
    fn value<'a, R: Record<'a>>(&self, row: R) -> Option<Cow<'a, DataType>> {
        row.at(self.slot?)
    }

    /// Its name, without the quotes it may need in SQL.
    pub(crate) fn plain(&self) -> String {
        match &self.qualifier {
            Some(qualifier) => format!("{qualifier}.{}", self.name),
            None => self.name.clone(),
        }
    }

    pub(crate) fn not_found(&self) -> FerrousDBError {
        FerrousDBError::ColumnNotFound(self.plain())
    }
}

/// What keeps the values of columns, such as a row of a table.
pub(crate) trait Record<'a>: Copy {
    fn at(self, slot: Slot) -> Option<Cow<'a, DataType>>;
}

impl<'a> Record<'a> for &'a Row {
    #[inline]
    fn at(self, slot: Slot) -> Option<Cow<'a, DataType>> {
        Row::at(self, slot)
    }
}

/// The first of some values for which something holds.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Case {
    /// What the `WHEN`s are compared with, if they are not conditions.
    operand: Option<Box<Scalar>>,
    /// The `WHEN`s and what each gives.
    branches: Vec<(Scalar, Scalar)>,
    otherwise: Option<Box<Scalar>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Operator {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    Concatenate,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Function {
    Lower,
    Upper,
    Length,
    Trim,
    Substr,
    Replace,
    Abs,
    Coalesce,
    NullIf,
    Hex,
    RandomBlob,
    CurrentTimestamp,
    JsonValid,
    JsonType,
    JsonExtract,
}

/// Says what the names in an expression stand for, when it is read.
pub(crate) trait Names {
    /// A name, in parts.
    fn column(&self, parts: &[Ident]) -> Result<Column, FerrousDBError>;

    /// Whether there are groups of rows, which aggregates such as `COUNT(*)`
    /// are for.
    fn has_groups(&self) -> bool {
        false
    }
}

/// Names of columns without the one of their table.
pub(crate) struct Unqualified;

impl Names for Unqualified {
    fn column(&self, parts: &[Ident]) -> Result<Column, FerrousDBError> {
        match parts {
            [name] => Ok(Column::named(&name.value)),
            _ => Err(parse_error(format!(
                "Unsupported name {}: name the column without its table",
                Expr::CompoundIdentifier(parts.to_vec())
            ))),
        }
    }
}

/// Any name, with the one of its table if that is written.
pub(crate) struct AsWritten {
    pub(crate) groups: bool,
}

impl Names for AsWritten {
    fn column(&self, parts: &[Ident]) -> Result<Column, FerrousDBError> {
        let (name, qualifier) = match parts {
            [qualifier @ .., name] => (name, qualifier),
            [] => return Err(parse_error("A name needs a part")),
        };
        Ok(Column {
            qualifier: (!qualifier.is_empty()).then(|| joined(qualifier)),
            ..Column::named(&name.value)
        })
    }

    fn has_groups(&self) -> bool {
        self.groups
    }
}

/// A name in parts, without the quotes it may be written with.
pub(crate) fn joined(parts: &[Ident]) -> String {
    let parts: Vec<&str> = parts.iter().map(|part| part.value.as_str()).collect();
    parts.join(".")
}

/// None: what is read has no rows to have columns.
pub(crate) struct NoNames;

impl Names for NoNames {
    fn column(&self, parts: &[Ident]) -> Result<Column, FerrousDBError> {
        Err(match parts {
            [name] if name.quote_style == Some('"') => parse_error(format!(
                "Unsupported value {name}: it is the name of a column, and text goes in single \
                 quotes"
            )),
            [name] => literal_error(&Expr::Identifier(name.clone())),
            _ => literal_error(&Expr::CompoundIdentifier(parts.to_vec())),
        })
    }
}

/// Where the values of columns are.
pub(crate) trait Columns {
    fn find(&self, column: &Column) -> Result<Slot, FerrousDBError>;

    fn kind(&self, slot: Slot) -> Kind;
}

pub(crate) struct NoColumns;

impl Columns for NoColumns {
    fn find(&self, column: &Column) -> Result<Slot, FerrousDBError> {
        Err(column.not_found())
    }

    fn kind(&self, _: Slot) -> Kind {
        None
    }
}

impl Columns for Table {
    fn find(&self, column: &Column) -> Result<Slot, FerrousDBError> {
        let slot = match column.qualifier {
            None => self.slot(&column.name),
            Some(_) => None,
        };
        slot.ok_or_else(|| column.not_found())
    }

    fn kind(&self, slot: Slot) -> Kind {
        self.type_at(slot)
    }
}

impl Operator {
    fn from_sql(operator: &BinaryOperator) -> Option<Self> {
        match operator {
            BinaryOperator::Plus => Some(Operator::Add),
            BinaryOperator::Minus => Some(Operator::Subtract),
            BinaryOperator::Multiply => Some(Operator::Multiply),
            BinaryOperator::Divide => Some(Operator::Divide),
            BinaryOperator::Modulo => Some(Operator::Remainder),
            BinaryOperator::StringConcat => Some(Operator::Concatenate),
            _ => None,
        }
    }

    /// Whether it is applied before `+` and `-`. The parser takes `||` for one
    /// that is.
    fn is_tight(self) -> bool {
        !matches!(self, Operator::Add | Operator::Subtract)
    }

    fn symbol(self) -> &'static str {
        match self {
            Operator::Add => "+",
            Operator::Subtract => "-",
            Operator::Multiply => "*",
            Operator::Divide => "/",
            Operator::Remainder => "%",
            Operator::Concatenate => "||",
        }
    }

    fn apply(self, left: &DataType, right: &DataType) -> Result<DataType, FerrousDBError> {
        use Operator::*;
        let failed = |why: &str| {
            let symbol = self.symbol();
            let (left, right) = (shown(left), shown(right));
            FerrousDBError::Evaluation(format!("{left} {symbol} {right} {why}"))
        };
        let (left, right) = match (left, right) {
            (DataType::Text(left), DataType::Text(right)) if self == Concatenate => {
                check_length("||", left.len() + right.len())?;
                return Ok(DataType::Text(format!("{left}{right}")));
            }
            (DataType::Integer(left), DataType::Integer(right)) if self != Concatenate => {
                let result = match self {
                    Add => left.checked_add(*right),
                    Subtract => left.checked_sub(*right),
                    Multiply => left.checked_mul(*right),
                    Divide | Remainder if *right == 0 => return Err(failed("divides by zero")),
                    Divide => left.checked_div(*right),
                    // What is left of the smallest number is zero too.
                    _ => Some(left.wrapping_rem(*right)),
                };
                let result = result.ok_or_else(|| failed("does not fit an INTEGER"))?;
                return Ok(DataType::Integer(result));
            }
            (left, right) if self != Concatenate => (number(left), number(right)),
            _ => (None, None),
        };
        let (Some(left), Some(right)) = (left, right) else {
            return Err(failed("has values of the wrong type"));
        };
        let result = match self {
            Add => left + right,
            Subtract => left - right,
            Multiply => left * right,
            Divide | Remainder if right == 0.0 => return Err(failed("divides by zero")),
            Divide => left / right,
            _ => left % right,
        };
        let result = Real::new(result).ok_or_else(|| failed("does not fit a REAL"))?;
        Ok(DataType::Real(result))
    }
}

fn number(value: &DataType) -> Option<f64> {
    match value {
        DataType::Integer(number) => Some(*number as f64),
        DataType::Real(number) => Some(number.get()),
        _ => None,
    }
}

impl Function {
    fn named(name: &str) -> Option<Self> {
        Some(match name.to_uppercase().as_str() {
            "LOWER" => Function::Lower,
            "UPPER" => Function::Upper,
            "LENGTH" => Function::Length,
            "TRIM" => Function::Trim,
            "SUBSTR" => Function::Substr,
            "REPLACE" => Function::Replace,
            "ABS" => Function::Abs,
            "COALESCE" => Function::Coalesce,
            "NULLIF" => Function::NullIf,
            "HEX" => Function::Hex,
            "RANDOMBLOB" => Function::RandomBlob,
            "CURRENT_TIMESTAMP" => Function::CurrentTimestamp,
            "JSON_VALID" => Function::JsonValid,
            "JSON_TYPE" => Function::JsonType,
            "JSON_EXTRACT" => Function::JsonExtract,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Function::Lower => "LOWER",
            Function::Upper => "UPPER",
            Function::Length => "LENGTH",
            Function::Trim => "TRIM",
            Function::Substr => "SUBSTR",
            Function::Replace => "REPLACE",
            Function::Abs => "ABS",
            Function::Coalesce => "COALESCE",
            Function::NullIf => "NULLIF",
            Function::Hex => "HEX",
            Function::RandomBlob => "RANDOMBLOB",
            Function::CurrentTimestamp => CURRENT_TIMESTAMP,
            Function::JsonValid => "JSON_VALID",
            Function::JsonType => "JSON_TYPE",
            Function::JsonExtract => "JSON_EXTRACT",
        }
    }

    /// Whether it gives another value each time it is asked for one.
    fn is_random(self) -> bool {
        self == Function::RandomBlob
    }

    /// Whether what it gives depends on more than what it is given, so that it
    /// is not the same when it is computed again.
    fn is_volatile(self) -> bool {
        self.is_random() || self == Function::CurrentTimestamp
    }

    /// Whether it has a result for whatever values of the types it takes, so
    /// that a call fails only if one of `arguments` does.
    fn never_fails(self, arguments: &[Scalar]) -> bool {
        // A whole number that is written.
        let whole = |at: usize| match arguments.get(at) {
            Some(Scalar::Value(DataType::Integer(number))) => Some(*number),
            _ => None,
        };
        match self {
            Function::Lower | Function::Upper | Function::Length | Function::Trim => true,
            Function::Coalesce | Function::NullIf | Function::JsonValid => true,
            Function::CurrentTimestamp => true,
            // It counts from 1 or from the end, and takes no fewer than no
            // characters, which only what is written is known to keep to.
            Function::Substr => {
                let starts = whole(1).is_some_and(|start| start != 0);
                let takes = arguments.len() == 2 || whole(2).is_some_and(|count| count >= 0);
                starts && takes
            }
            // A text can get too long, a number may have no opposite that
            // fits, and a text may not be JSON.
            Function::Replace | Function::Hex | Function::Abs | Function::RandomBlob => false,
            Function::JsonType | Function::JsonExtract => false,
        }
    }

    /// The fewest and the most values it takes.
    fn takes(self) -> (usize, usize) {
        match self {
            Function::Lower | Function::Upper | Function::Length => (1, 1),
            Function::Trim | Function::Abs | Function::Hex | Function::RandomBlob => (1, 1),
            Function::CurrentTimestamp => (0, 0),
            Function::JsonValid => (1, 1),
            Function::JsonType => (1, 2),
            Function::JsonExtract => (2, 2),
            Function::Substr => (2, 3),
            Function::Replace => (3, 3),
            Function::Coalesce => (2, usize::MAX),
            Function::NullIf => (2, 2),
        }
    }

    /// A call of it, if it takes as many values.
    fn call(self, arguments: Vec<Scalar>) -> Result<Scalar, FerrousDBError> {
        let (fewest, most) = self.takes();
        if (fewest..=most).contains(&arguments.len()) {
            return Ok(Scalar::Call(self, arguments));
        }
        let takes = match (fewest, most) {
            (fewest, usize::MAX) => format!("at least {fewest} values"),
            (1, 1) => "1 value".to_string(),
            (fewest, most) if fewest == most => format!("{fewest} values"),
            (fewest, most) => format!("{fewest} or {most} values"),
        };
        Err(parse_error(format!(
            "{} takes {takes}, not {}",
            self.name(),
            arguments.len()
        )))
    }

    /// Checks the types of the values it is called with, and gives that of the
    /// result.
    fn bind(self, arguments: &mut [Scalar], columns: &dyn Columns) -> Result<Kind, FerrousDBError> {
        let kinds = arguments
            .iter_mut()
            .map(|argument| argument.bind(columns))
            .collect::<Result<Vec<Kind>, _>>()?;
        let needs = |at: usize, types: &[&str]| match (arguments.get(at), kinds.get(at)) {
            (Some(argument), Some(kind)) => needs(self.name(), argument, *kind, types),
            _ => Ok(()),
        };
        match self {
            Function::Lower | Function::Upper | Function::Trim => {
                needs(0, &["TEXT"])?;
                Ok(Some("TEXT"))
            }
            Function::Length => {
                needs(0, &["TEXT", "BLOB"])?;
                Ok(Some("INTEGER"))
            }
            Function::Hex => {
                needs(0, &["TEXT", "BLOB"])?;
                Ok(Some("TEXT"))
            }
            Function::RandomBlob => {
                needs(0, &["INTEGER"])?;
                Ok(Some("BLOB"))
            }
            Function::CurrentTimestamp => Ok(Some("TEXT")),
            Function::JsonValid => {
                needs(0, &["TEXT"])?;
                Ok(Some("BOOLEAN"))
            }
            Function::JsonType | Function::JsonExtract => {
                needs(0, &["TEXT"])?;
                needs(1, &["TEXT"])?;
                // The path hardly ever comes from a row.
                if let Some(Scalar::Value(DataType::Text(path))) = arguments.get(1) {
                    json_path(path).map_err(|err| match err {
                        FerrousDBError::Evaluation(why) => FerrousDBError::ParseError(why),
                        err => err,
                    })?;
                }
                Ok(Some("TEXT"))
            }
            Function::Substr => {
                needs(0, &["TEXT"])?;
                needs(1, &["INTEGER"])?;
                needs(2, &["INTEGER"])?;
                Ok(Some("TEXT"))
            }
            Function::Replace => {
                for at in 0..3 {
                    needs(at, &["TEXT"])?;
                }
                Ok(Some("TEXT"))
            }
            Function::Abs => {
                needs(0, &["INTEGER", "REAL"])?;
                Ok(kinds[0])
            }
            Function::Coalesce => same_kind(arguments.iter_mut().zip(kinds)),
            Function::NullIf => {
                let [left, right] = arguments else {
                    return Ok(None);
                };
                check_comparable(left, kinds[0], right, kinds[1])?;
                Ok(kinds[0])
            }
        }
    }

    fn value<'a, 'r: 'a, R: Record<'r>>(
        self,
        arguments: &'a [Scalar],
        row: R,
    ) -> Result<Option<Cow<'a, DataType>>, FerrousDBError> {
        if self == Function::Coalesce {
            for argument in arguments {
                if let Some(value) = argument.eval(row)? {
                    return Ok(Some(value));
                }
            }
            return Ok(None);
        }
        let values = arguments
            .iter()
            .map(|argument| argument.eval(row))
            .collect::<Result<Vec<_>, _>>()?;
        if self == Function::NullIf {
            let [left, right] = <[_; 2]>::try_from(values).unwrap_or_default();
            let are_equal = match (&left, &right) {
                (Some(left), Some(right)) => condition::compare(left, right),
                _ => None,
            };
            return Ok(left.filter(|_| are_equal != Some(Ordering::Equal)));
        }
        let mut known = Vec::with_capacity(values.len());
        for value in values {
            match value {
                Some(value) => known.push(value),
                None => return Ok(None),
            }
        }
        let known: Vec<&DataType> = known.iter().map(Cow::as_ref).collect();
        if let Function::JsonType | Function::JsonExtract = self {
            let value = self.of_json(&known)?;
            return Ok(value.map(Cow::Owned));
        }
        self.of_values(&known).map(|value| Some(Cow::Owned(value)))
    }

    /// Its result, for a text that is JSON and maybe a path in it.
    fn of_json(self, values: &[&DataType]) -> Result<Option<DataType>, FerrousDBError> {
        let name = self.name();
        let (text, path) = match values {
            [DataType::Text(text)] => (text, "$"),
            [DataType::Text(text), DataType::Text(path)] => (text, path.as_str()),
            _ => {
                return Err(FerrousDBError::Evaluation(format!(
                    "{name} was given values of the wrong type"
                )))
            }
        };
        let path = json_path(path)?;
        let found = match self {
            Function::JsonType => json::kind(text, &path).map(|kind| kind.map(String::from)),
            _ => json::extract(text, &path),
        };
        found
            .map(|found| found.map(DataType::Text))
            .map_err(|fault| {
                let text = cut(text);
                FerrousDBError::Evaluation(match fault {
                    json::Fault::NotJson => format!("{name} takes JSON, and '{text}' is not"),
                    json::Fault::HalfCharacter => {
                        format!("{name} found half of a character in '{text}'")
                    }
                })
            })
    }

    /// Its result, for values that are not NULL.
    fn of_values(self, values: &[&DataType]) -> Result<DataType, FerrousDBError> {
        Ok(match (self, values) {
            (Function::Lower, [DataType::Text(text)]) => DataType::Text(text.to_lowercase()),
            (Function::Upper, [DataType::Text(text)]) => DataType::Text(text.to_uppercase()),
            (Function::Trim, [DataType::Text(text)]) => {
                DataType::Text(text.trim_matches(' ').to_string())
            }
            (Function::Length, [DataType::Text(text)]) => length(text.chars().count()),
            (Function::Length, [DataType::Blob(bytes)]) => length(bytes.len()),
            (Function::RandomBlob, [DataType::Integer(count)]) => random_blob(*count)?,
            (Function::JsonValid, [DataType::Text(text)]) => DataType::Boolean(json::is_json(text)),
            (Function::CurrentTimestamp, []) => DataType::Text(clock::now()),
            (Function::Hex, [DataType::Text(text)]) => hex_of(text.as_bytes())?,
            (Function::Hex, [DataType::Blob(bytes)]) => hex_of(bytes)?,
            (Function::Substr, [DataType::Text(text), DataType::Integer(start)]) => {
                DataType::Text(substr(text, *start, None)?)
            }
            (
                Function::Substr,
                [DataType::Text(text), DataType::Integer(start), DataType::Integer(count)],
            ) => DataType::Text(substr(text, *start, Some(*count))?),
            (
                Function::Replace,
                [DataType::Text(text), DataType::Text(from), DataType::Text(to)],
            ) => DataType::Text(match from.is_empty() {
                true => text.clone(),
                false => {
                    let found = text.matches(from.as_str()).count();
                    let added = found.saturating_mul(to.len());
                    let length = (text.len() - found * from.len()).saturating_add(added);
                    check_length("REPLACE", length)?;
                    text.replace(from.as_str(), to)
                }
            }),
            (Function::Abs, [DataType::Integer(number)]) => {
                DataType::Integer(number.checked_abs().ok_or_else(|| {
                    let why = format!("ABS({number}) does not fit an INTEGER");
                    FerrousDBError::Evaluation(why)
                })?)
            }
            (Function::Abs, [value @ DataType::Real(number)]) => {
                let positive = Real::new(number.get().abs());
                positive.map_or_else(|| (*value).clone(), DataType::Real)
            }
            _ => {
                let name = self.name();
                return Err(FerrousDBError::Evaluation(format!(
                    "{name} was given values of the wrong type"
                )));
            }
        })
    }
}

/// Longest text that is made, in bytes. A short expression could otherwise ask
/// for more memory than there is: `REPLACE` inside `REPLACE` multiplies.
const MAX_TEXT_BYTES: usize = 256 * 1024 * 1024;

fn check_length(what: &str, bytes: usize) -> Result<(), FerrousDBError> {
    if bytes > MAX_TEXT_BYTES {
        return Err(FerrousDBError::Evaluation(format!(
            "{what} would make a text of more than {MAX_TEXT_BYTES} bytes"
        )));
    }
    Ok(())
}

fn json_path(text: &str) -> Result<json::Path, FerrousDBError> {
    json::Path::parse(text).ok_or_else(|| {
        FerrousDBError::Evaluation(format!(
            "'{}' is not a path in JSON, such as $.name, $.\"a name\" or $.list[0]",
            cut(text)
        ))
    })
}

/// As many bytes as asked for, which nobody can tell beforehand.
fn random_blob(count: i64) -> Result<DataType, FerrousDBError> {
    let failed = |why: String| FerrousDBError::Evaluation(why);
    let length = match usize::try_from(count) {
        Ok(length) if length > 0 => length,
        _ => return Err(failed(format!("RANDOMBLOB cannot make {count} bytes"))),
    };
    check_length("RANDOMBLOB", length)?;
    let mut bytes = vec![0; length];
    getrandom::fill(&mut bytes)
        .map_err(|err| failed(format!("RANDOMBLOB got no bytes from the system: {err}")))?;
    Ok(DataType::Blob(bytes.into()))
}

/// The bytes as text, two digits each.
fn hex_of(bytes: &[u8]) -> Result<DataType, FerrousDBError> {
    check_length("HEX", bytes.len().saturating_mul(2))?;
    Ok(DataType::Text(hex::encode(bytes)))
}

fn length(count: usize) -> DataType {
    DataType::Integer(i64::try_from(count).unwrap_or(i64::MAX))
}

/// The characters of `text` from `start` on, which is 1 for the first and -1
/// for the last.
fn substr(text: &str, start: i64, count: Option<i64>) -> Result<String, FerrousDBError> {
    let characters = text.chars().count() as i128;
    let first = match start {
        0 => {
            return Err(FerrousDBError::Evaluation(
                "SUBSTR counts from 1, or from -1 at the end, so it cannot start at 0".to_string(),
            ))
        }
        1.. => i128::from(start) - 1,
        _ => characters + i128::from(start),
    };
    let end = match count {
        None => characters,
        Some(count @ 0..) => first + i128::from(count),
        Some(count) => {
            return Err(FerrousDBError::Evaluation(format!(
                "SUBSTR cannot take {count} characters"
            )))
        }
    };
    let within = |at: i128| usize::try_from(at.clamp(0, characters)).unwrap_or(0);
    let (first, end) = (within(first), within(end));
    let taken = text.chars().skip(first).take(end.saturating_sub(first));
    Ok(taken.collect())
}

/// Fails if an operator or a function takes other types than that of `scalar`.
pub(crate) fn needs(
    what: &str,
    scalar: &Scalar,
    kind: Kind,
    types: &[&str],
) -> Result<(), FerrousDBError> {
    match kind {
        Some(kind) if !types.contains(&kind) => Err(parse_error(format!(
            "{what} takes {}, and {} is {kind}",
            types.join(" or "),
            scalar.brief()
        ))),
        _ => Ok(()),
    }
}

/// Fails if two expressions are of types that cannot be compared.
pub(crate) fn check_comparable(
    left: &Scalar,
    left_kind: Kind,
    right: &Scalar,
    right_kind: Kind,
) -> Result<(), FerrousDBError> {
    match (left_kind, right_kind) {
        (Some(one), Some(other)) if !condition::comparable(one, other) => {
            Err(match (left, right) {
                (Scalar::Column(column), Scalar::Column(_) | Scalar::Value(_))
                | (Scalar::Value(_), Scalar::Column(column)) => {
                    FerrousDBError::TypeMismatch(column.plain())
                }
                (Scalar::Value(left), Scalar::Value(right)) => {
                    parse_error(format!("Cannot compare {left} with {right}"))
                }
                _ => parse_error(format!(
                    "Cannot compare {} with {}",
                    left.brief(),
                    right.brief()
                )),
            })
        }
        _ => Ok(()),
    }
}

/// The type that all of some expressions are of. Whole numbers become reals
/// among reals.
pub(crate) fn same_kind<'a>(
    scalars: impl Iterator<Item = (&'a mut Scalar, Kind)>,
) -> Result<Kind, FerrousDBError> {
    let mut scalars: Vec<(&mut Scalar, Kind)> = scalars.collect();
    let known = |(scalar, kind): &(&mut Scalar, Kind)| kind.map(|kind| (scalar.brief(), kind));
    let mut kinds = scalars.iter().filter_map(known);
    let Some((first, kind)) = kinds.next() else {
        return Ok(None);
    };
    if let Some((other, other_kind)) = kinds.find(|(_, other)| !condition::comparable(kind, other))
    {
        return Err(parse_error(format!(
            "{first} is {kind} and {other} is {other_kind}: they have to be of one type"
        )));
    }
    if !scalars.iter().any(|(_, kind)| *kind == Some("REAL")) {
        return Ok(Some(kind));
    }
    for (scalar, kind) in &mut scalars {
        if *kind == Some("INTEGER") {
            let whole = std::mem::replace(&mut **scalar, Scalar::Null);
            **scalar = Scalar::Cast(Box::new(whole), "REAL");
        }
    }
    Ok(Some("REAL"))
}

/// Whether some values of one type can be read as the other.
fn can_be_read_as(from: &str, to: &str) -> bool {
    from == to
        || matches!(
            (from, to),
            ("TEXT", "INTEGER" | "REAL" | "BOOLEAN")
                | ("REAL", "INTEGER" | "TEXT")
                | ("INTEGER", "REAL" | "TEXT")
                | ("BOOLEAN", "TEXT")
        )
}

impl Scalar {
    /// Reads an expression. What its names are about is left for
    /// [`Scalar::bind`].
    pub(crate) fn from_expr(expr: &Expr, names: &dyn Names) -> Result<Scalar, FerrousDBError> {
        match expr {
            Expr::Nested(inner) => Scalar::from_expr(inner, names),
            _ if condition::is_condition(expr) => Condition::from_expr(expr, names)
                .map(|condition| Scalar::Condition(condition.into())),
            _ => Scalar::operand(expr, names),
        }
    }

    /// Reads what an operator is applied to, where a condition has to be in
    /// brackets. Without them `a < b < c` and `a = b IS NULL` would be read as
    /// what few would take them for, and long chains of them would be as deep
    /// as they are long.
    pub(crate) fn operand(expr: &Expr, names: &dyn Names) -> Result<Scalar, FerrousDBError> {
        match expr {
            Expr::Nested(inner) => Scalar::from_expr(inner, names),
            _ if params::is_null(expr) => Ok(Scalar::Null),
            Expr::Identifier(name) => {
                let column = names.column(std::slice::from_ref(name))?;
                Ok(Scalar::Column(column))
            }
            Expr::CompoundIdentifier(parts) => names.column(parts).map(Scalar::Column),
            Expr::UnaryOp {
                op: UnaryOperator::Minus,
                expr: inner,
            } => match literal(expr) {
                Ok(value) => Ok(Scalar::Value(value)),
                // A number that does not fit.
                Err(err) if matches!(**inner, Expr::Value(ast::Value::Number(..))) => Err(err),
                Err(_) => negative(Scalar::operand(inner, names)?),
            },
            Expr::BinaryOp { op, .. } => {
                let last = Operator::from_sql(op).ok_or_else(|| unsupported(expr))?;
                Scalar::chain(expr, last.is_tight(), names)
            }
            Expr::Cast {
                kind: CastKind::Cast,
                expr: inner,
                data_type,
                format: None,
            } => {
                let written = data_type.to_string();
                let to =
                    canonical_type(&written).ok_or(FerrousDBError::UnsupportedType(written))?;
                Ok(Scalar::Cast(Scalar::from_expr(inner, names)?.into(), to))
            }
            Expr::Trim {
                expr: inner,
                trim_where: None,
                trim_what: None,
                trim_characters: None,
            } => Function::Trim.call(vec![Scalar::from_expr(inner, names)?]),
            Expr::Substring {
                expr: text,
                substring_from: Some(from),
                substring_for,
                special: _,
            } => {
                let arguments = [Some(text), Some(from), substring_for.as_ref()];
                let arguments = arguments.into_iter().flatten();
                let arguments = arguments.map(|argument| Scalar::from_expr(argument, names));
                Function::Substr.call(arguments.collect::<Result<_, _>>()?)
            }
            Expr::Function(function) => Scalar::call(function, names),
            Expr::Case {
                operand,
                conditions,
                results,
                else_result,
            } if !conditions.is_empty() && conditions.len() == results.len() => {
                let read = |expr: &Expr| Scalar::from_expr(expr, names);
                let boxed = |expr: &Option<Box<Expr>>| -> Result<_, FerrousDBError> {
                    let read = expr.as_deref().map(read).transpose()?;
                    Ok(read.map(Box::new))
                };
                let branches = conditions.iter().zip(results);
                let branches = branches.map(|(when, then)| Ok((read(when)?, read(then)?)));
                Ok(Scalar::Case(Case {
                    operand: boxed(operand)?,
                    branches: branches.collect::<Result<_, FerrousDBError>>()?,
                    otherwise: boxed(else_result)?,
                }))
            }
            Expr::Value(_) => literal(expr).map(Scalar::Value),
            _ => Err(unsupported(expr)),
        }
    }

    /// Reads operators of one precedence. They are nested to the left, so they
    /// are walked in a loop.
    fn chain(expr: &Expr, tight: bool, names: &dyn Names) -> Result<Scalar, FerrousDBError> {
        let mut links = Vec::new();
        let mut first = expr;
        while let Expr::BinaryOp { left, op, right } = first {
            match Operator::from_sql(op) {
                Some(operator) if operator.is_tight() == tight => {
                    links.push((operator, right));
                    first = left;
                }
                _ => break,
            }
        }
        let first = Scalar::operand(first, names)?;
        let links = links.into_iter().rev();
        let links = links.map(|(operator, right)| Ok((operator, Scalar::operand(right, names)?)));
        Ok(Scalar::Chain(
            Box::new(first),
            links.collect::<Result<_, FerrousDBError>>()?,
        ))
    }

    fn call(function: &ast::Function, names: &dyn Names) -> Result<Scalar, FerrousDBError> {
        let name = names::plain(&function.name);
        if is_aggregate(&name) {
            return match names.has_groups() {
                true => Aggregate::from_function(function, names).map(Scalar::Aggregate),
                false => Err(parse_error(format!(
                    "The aggregate {function} cannot be used here"
                ))),
            };
        }
        refuse(function.over.is_some(), "window functions (OVER)")?;
        let Some(known) = Function::named(&name) else {
            return Err(parse_error(format!("Unknown function {name}")));
        };
        let wrong = || parse_error(format!("Unsupported call {function}"));
        let ast::Function {
            name: _,
            parameters: ast::FunctionArguments::None,
            args,
            filter: None,
            null_treatment: None,
            over: None,
            within_group,
        } = function
        else {
            return Err(wrong());
        };
        let list = match (known, args) {
            // The one that is written without brackets.
            (Function::CurrentTimestamp, ast::FunctionArguments::None)
                if within_group.is_empty() =>
            {
                return known.call(Vec::new())
            }
            (Function::CurrentTimestamp, _) => return Err(wrong()),
            (_, ast::FunctionArguments::List(list)) => list,
            _ => return Err(wrong()),
        };
        let ast::FunctionArgumentList {
            duplicate_treatment: None,
            args,
            clauses,
        } = list
        else {
            return Err(wrong());
        };
        if !within_group.is_empty() || !clauses.is_empty() {
            return Err(wrong());
        }
        let arguments = args.iter().map(|argument| match argument {
            ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(expr)) => {
                Scalar::from_expr(expr, names)
            }
            _ => Err(wrong()),
        });
        known.call(arguments.collect::<Result<_, _>>()?)
    }

    /// Looks for the columns it names and checks the types in it. Gives that of
    /// its value.
    pub(crate) fn bind(&mut self, columns: &dyn Columns) -> Result<Kind, FerrousDBError> {
        match self {
            Scalar::Column(column) => {
                let slot = columns.find(column)?;
                column.slot = Some(slot);
                Ok(columns.kind(slot))
            }
            Scalar::Value(value) => Ok(Some(value.get_type())),
            Scalar::Null => Ok(None),
            Scalar::Negative(inner) => {
                let kind = inner.bind(columns)?;
                needs("-", inner, kind, NUMBERS)?;
                Ok(kind)
            }
            Scalar::Chain(first, links) => {
                let mut kind = first.bind(columns)?;
                let mut before = Some(&**first);
                for (operator, right) in links {
                    let right_kind = right.bind(columns)?;
                    let types = match operator {
                        Operator::Concatenate => &["TEXT"],
                        _ => NUMBERS,
                    };
                    let symbol = operator.symbol();
                    match before.take() {
                        Some(left) => needs(symbol, left, kind, types)?,
                        None => needs_result(symbol, kind, types)?,
                    }
                    needs(symbol, right, right_kind, types)?;
                    kind = match (operator, kind, right_kind) {
                        (Operator::Concatenate, ..) => Some("TEXT"),
                        (_, Some("REAL"), _) | (_, _, Some("REAL")) => Some("REAL"),
                        (_, Some("INTEGER"), Some("INTEGER")) => Some("INTEGER"),
                        _ => None,
                    };
                }
                Ok(kind)
            }
            Scalar::Cast(inner, to) => {
                let kind = inner.bind(columns)?;
                if let Some(from) = kind.filter(|from| !can_be_read_as(from, to)) {
                    return Err(parse_error(format!(
                        "{} is {from}, which is never read as {to}",
                        inner.brief()
                    )));
                }
                Ok(Some(to))
            }
            Scalar::Call(function, arguments) => function.bind(arguments, columns),
            Scalar::Case(case) => case.bind(columns),
            Scalar::Condition(condition) => {
                condition.bind(columns)?;
                Ok(Some("BOOLEAN"))
            }
            Scalar::Aggregate(aggregate) => aggregate.bind(columns),
        }
    }

    /// Its value for a row, if it is just that of a column or one that was
    /// written.
    #[inline(always)]
    pub(crate) fn simple<'a, 'r: 'a, R: Record<'r>>(
        &'a self,
        row: R,
    ) -> Option<Option<Cow<'a, DataType>>> {
        match self {
            Scalar::Column(column) => Some(column.value(row)),
            Scalar::Value(value) => Some(Some(Cow::Borrowed(value))),
            _ => None,
        }
    }

    /// Its value for a row, where `None` is NULL.
    #[inline(always)]
    pub(crate) fn eval<'a, 'r: 'a, R: Record<'r>>(
        &'a self,
        row: R,
    ) -> Result<Option<Cow<'a, DataType>>, FerrousDBError> {
        // Most are one of these, for every row there is.
        match self {
            Scalar::Column(column) => Ok(column.value(row)),
            Scalar::Value(value) => Ok(Some(Cow::Borrowed(value))),
            _ => self.compute(row),
        }
    }

    #[inline(never)]
    fn compute<'a, 'r: 'a, R: Record<'r>>(
        &'a self,
        row: R,
    ) -> Result<Option<Cow<'a, DataType>>, FerrousDBError> {
        Ok(match self {
            Scalar::Column(column) => column.value(row),
            Scalar::Value(value) => Some(Cow::Borrowed(value)),
            Scalar::Null => None,
            Scalar::Negative(inner) => match inner.eval(row)? {
                Some(value) => Some(Cow::Owned(negated(&value).ok_or_else(|| {
                    FerrousDBError::Evaluation(format!("-({}) has no value", shown(&value)))
                })?)),
                None => None,
            },
            Scalar::Chain(first, links) => {
                let mut result = first.eval(row)?;
                for (operator, right) in links {
                    result = match (result, right.eval(row)?) {
                        (Some(left), Some(right)) => {
                            Some(Cow::Owned(operator.apply(&left, &right)?))
                        }
                        _ => None,
                    };
                }
                result
            }
            Scalar::Cast(inner, to) => match inner.eval(row)? {
                Some(value) if value.get_type() == *to => Some(value),
                Some(value) => {
                    let converted = condition::converted(to, value.clone().into_owned());
                    Some(Cow::Owned(converted.ok_or_else(|| {
                        let value = shown(&value);
                        FerrousDBError::Evaluation(format!("{value} cannot be read as {to}"))
                    })?))
                }
                None => None,
            },
            Scalar::Call(function, arguments) => function.value(arguments, row)?,
            Scalar::Case(case) => match case.chosen(row)? {
                Some(chosen) => chosen.eval(row)?,
                None => None,
            },
            Scalar::Condition(condition) => {
                let holds = condition.test(row)?;
                holds.map(|holds| Cow::Owned(DataType::Boolean(holds)))
            }
            // Where there are groups, it has become where they keep its value.
            Scalar::Aggregate(aggregate) => {
                let name = aggregate.plain();
                return Err(parse_error(format!(
                    "The aggregate {name} cannot be used here"
                )));
            }
        })
    }

    /// Writes it as SQL, with the columns as `sql_name` says.
    pub(crate) fn write(&self, text: &mut String, sql_name: &dyn Fn(&Column) -> String) {
        match self {
            Scalar::Column(column) => text.push_str(&sql_name(column)),
            Scalar::Value(value) => text.push_str(&value.to_sql()),
            Scalar::Null => text.push_str("NULL"),
            Scalar::Negative(inner) => {
                text.push('-');
                // Two signs would start a comment.
                let is_negative = match &**inner {
                    Scalar::Value(value) => value.get_value().starts_with('-'),
                    Scalar::Negative(_) => true,
                    _ => false,
                };
                let grouped = is_negative || matches!(**inner, Scalar::Chain(..));
                inner.write_grouped(text, sql_name, grouped);
            }
            Scalar::Chain(first, links) => {
                let tight = links.iter().any(|(operator, _)| operator.is_tight());
                // Those of the other precedence need no brackets if they are
                // applied first.
                let grouped = |operand: &Scalar| match operand {
                    Scalar::Chain(_, links) => {
                        tight || !links.iter().any(|(operator, _)| operator.is_tight())
                    }
                    _ => false,
                };
                first.write_grouped(text, sql_name, grouped(first));
                for (operator, right) in links {
                    text.push(' ');
                    text.push_str(operator.symbol());
                    text.push(' ');
                    right.write_grouped(text, sql_name, grouped(right));
                }
            }
            Scalar::Cast(inner, to) => {
                text.push_str("CAST(");
                inner.write(text, sql_name);
                text.push_str(" AS ");
                text.push_str(to);
                text.push(')');
            }
            Scalar::Call(Function::CurrentTimestamp, _) => text.push_str(CURRENT_TIMESTAMP),
            Scalar::Call(function, arguments) => {
                text.push_str(function.name());
                text.push('(');
                for (position, argument) in arguments.iter().enumerate() {
                    if position > 0 {
                        text.push_str(", ");
                    }
                    argument.write(text, sql_name);
                }
                text.push(')');
            }
            Scalar::Case(case) => case.write(text, sql_name),
            Scalar::Condition(condition) => {
                text.push('(');
                condition.write(text, sql_name);
                text.push(')');
            }
            Scalar::Aggregate(aggregate) => aggregate.write(text, sql_name),
        }
    }

    fn write_grouped(
        &self,
        text: &mut String,
        sql_name: &dyn Fn(&Column) -> String,
        grouped: bool,
    ) {
        if grouped {
            text.push('(');
        }
        self.write(text, sql_name);
        if grouped {
            text.push(')');
        }
    }

    /// It as SQL for a message, cut if it is long.
    pub(crate) fn brief(&self) -> String {
        let mut text = String::new();
        self.write(&mut text, &|column| condition::sql_column(column, false));
        cut(&text)
    }

    /// It as it is called in the result and in messages.
    pub(crate) fn plain(&self) -> String {
        let mut text = String::new();
        match self {
            Scalar::Condition(condition) => condition.write(&mut text, &Column::plain),
            scalar => scalar.write(&mut text, &Column::plain),
        }
        text
    }

    /// Calls `visit` with it and with all that it is made of, in the order it
    /// is written.
    pub(crate) fn visit<'a>(&'a self, visit: &mut dyn FnMut(&'a Scalar)) {
        visit(self);
        match self {
            Scalar::Column(_) | Scalar::Value(_) | Scalar::Null => {}
            Scalar::Negative(inner) | Scalar::Cast(inner, _) => inner.visit(visit),
            Scalar::Chain(first, links) => {
                first.visit(visit);
                for (_, right) in links {
                    right.visit(visit);
                }
            }
            Scalar::Call(_, arguments) => {
                for argument in arguments {
                    argument.visit(visit);
                }
            }
            Scalar::Case(case) => {
                for scalar in case.parts() {
                    scalar.visit(visit);
                }
            }
            Scalar::Condition(condition) => condition.visit(visit),
            Scalar::Aggregate(aggregate) => {
                if let Some(on) = aggregate.on() {
                    on.visit(visit);
                }
            }
        }
    }

    /// Calls `change` with it, and then with what it is made of unless that
    /// says that it is done.
    pub(crate) fn change(
        &mut self,
        change: &mut dyn FnMut(&mut Scalar) -> Result<bool, FerrousDBError>,
    ) -> Result<(), FerrousDBError> {
        if change(self)? {
            return Ok(());
        }
        match self {
            Scalar::Column(_) | Scalar::Value(_) | Scalar::Null => Ok(()),
            Scalar::Negative(inner) | Scalar::Cast(inner, _) => inner.change(change),
            Scalar::Chain(first, links) => {
                first.change(change)?;
                let mut links = links.iter_mut();
                links.try_for_each(|(_, right)| right.change(change))
            }
            Scalar::Call(_, arguments) => {
                let mut arguments = arguments.iter_mut();
                arguments.try_for_each(|argument| argument.change(change))
            }
            Scalar::Case(case) => {
                let mut parts = case.parts_mut();
                parts.try_for_each(|scalar| scalar.change(change))
            }
            Scalar::Condition(condition) => condition.change(change),
            Scalar::Aggregate(aggregate) => match aggregate.on_mut() {
                Some(on) => on.change(change),
                None => Ok(()),
            },
        }
    }

    /// Its value, which needs no row.
    pub(crate) fn constant(mut self) -> Result<Option<DataType>, FerrousDBError> {
        self.bind(&NoColumns)?;
        let row = Row {
            id: 0,
            values: Vec::new(),
        };
        let value = self.eval(&row)?;
        Ok(value.map(Cow::into_owned))
    }

    /// The name of a function in it that is not the same when it is computed
    /// again, if there is one.
    pub(crate) fn volatile(&self) -> Option<&'static str> {
        let mut found = None;
        self.visit(&mut |scalar| match scalar {
            Scalar::Call(function, _) if function.is_volatile() => {
                found = found.or(Some(function.name()));
            }
            _ => {}
        });
        found
    }

    /// Whether it has a value, or NULL, for every row there can be. One that
    /// may fail has to be computed for the rows it is written for and no
    /// others: computing it for more could fail a statement that has nothing
    /// wrong, and for fewer could let one through.
    pub(crate) fn never_fails(&self) -> bool {
        match self {
            Scalar::Column(_) | Scalar::Value(_) | Scalar::Null => true,
            // A number may not fit, a division may be by zero, a text may not
            // be a number.
            Scalar::Negative(_) | Scalar::Chain(..) | Scalar::Cast(..) => false,
            Scalar::Call(function, arguments) => {
                function.never_fails(arguments) && arguments.iter().all(Scalar::never_fails)
            }
            Scalar::Case(case) => case.parts().all(Scalar::never_fails),
            Scalar::Condition(condition) => condition.never_fails(),
            // It is of a group, and has no value for a row.
            Scalar::Aggregate(_) => false,
        }
    }

    /// Whether it is another each time, also in one statement.
    pub(crate) fn is_random(&self) -> bool {
        let mut is_one = false;
        self.visit(&mut |scalar| {
            is_one |= matches!(scalar, Scalar::Call(function, _) if function.is_random());
        });
        is_one
    }

    /// Whether it needs no row to have a value.
    pub(crate) fn is_constant(&self) -> bool {
        let mut is_one = true;
        self.visit(&mut |scalar| {
            is_one &= !matches!(scalar, Scalar::Column(_) | Scalar::Aggregate(_))
        });
        is_one
    }

    /// Whether it needs a group of rows.
    pub(crate) fn has_aggregate(&self) -> bool {
        let mut has_one = false;
        self.visit(&mut |scalar| has_one |= matches!(scalar, Scalar::Aggregate(_)));
        has_one
    }

    /// Its text, which [`Scalar::read`] reads back as the same expression.
    pub(crate) fn to_sql(&self) -> Result<String, FerrousDBError> {
        let mut text = String::new();
        self.write(&mut text, &|column| condition::sql_column(column, true));
        // With only the quotes that it needs, if that is read as the same.
        let mut short = String::new();
        self.write(&mut short, &|column| {
            let name = names::sql_name(&column.name);
            match &column.qualifier {
                Some(qualifier) => format!("{}.{name}", names::sql_name(qualifier)),
                None => name,
            }
        });
        [short, text]
            .into_iter()
            .find(|text| Scalar::read(text).is_ok_and(|scalar| scalar == *self))
            .ok_or_else(|| parse_error("The expression cannot be written as text"))
    }

    /// Reads all of `text` as an expression, which may be for groups of rows.
    pub(crate) fn read(text: &str) -> Result<Scalar, FerrousDBError> {
        Scalar::read_with(text, &AsWritten { groups: true })
    }

    /// Reads all of `text` as an expression, with the names that `names` knows.
    pub(crate) fn read_with(
        text: &str,
        names: &(dyn Names + Sync),
    ) -> Result<Scalar, FerrousDBError> {
        parse_within_limits(text, |parser| {
            let expr = parser.parse_expr().map_err(parser_error)?;
            let next = parser.peek_token();
            if next.token != Token::EOF {
                return Err(parse_error(format!(
                    "Unexpected {} after the expression \"{expr}\"",
                    next.token
                )));
            }
            Scalar::from_expr(&expr, names)
        })
    }
}

impl Case {
    fn parts(&self) -> impl Iterator<Item = &Scalar> {
        let branches = self.branches.iter().flat_map(|(when, then)| [when, then]);
        let operand = self.operand.as_deref().into_iter();
        operand.chain(branches).chain(self.otherwise.as_deref())
    }

    fn parts_mut(&mut self) -> impl Iterator<Item = &mut Scalar> {
        let branches = self.branches.iter_mut();
        let branches = branches.flat_map(|(when, then)| [when, then]);
        let operand = self.operand.as_deref_mut().into_iter();
        operand.chain(branches).chain(self.otherwise.as_deref_mut())
    }

    fn bind(&mut self, columns: &dyn Columns) -> Result<Kind, FerrousDBError> {
        let operand_kind = match &mut self.operand {
            Some(operand) => operand.bind(columns)?,
            None => None,
        };
        for (when, _) in &mut self.branches {
            match &self.operand {
                Some(operand) => condition::bind_with(when, operand, operand_kind, columns)?,
                None => {
                    let kind = when.bind(columns)?;
                    needs("WHEN", when, kind, &["BOOLEAN"])?;
                }
            }
        }
        let mut results = Vec::with_capacity(self.branches.len() + 1);
        let thens = self.branches.iter_mut().map(|(_, then)| then);
        for result in thens.chain(self.otherwise.as_deref_mut()) {
            let kind = result.bind(columns)?;
            results.push((result, kind));
        }
        same_kind(results.into_iter())
    }

    /// What it gives for a row, if that is not NULL.
    fn chosen<'a, 'r: 'a, R: Record<'r>>(
        &'a self,
        row: R,
    ) -> Result<Option<&'a Scalar>, FerrousDBError> {
        let operand = match &self.operand {
            Some(operand) => operand.eval(row)?,
            None => None,
        };
        for (when, then) in &self.branches {
            let holds = match (&self.operand, &operand) {
                (None, _) => when.eval(row)?.as_deref() == Some(&DataType::Boolean(true)),
                (Some(_), Some(operand)) => match when.eval(row)? {
                    Some(when) => condition::compare(operand, &when) == Some(Ordering::Equal),
                    None => false,
                },
                // NULL is equal to nothing.
                (Some(_), None) => false,
            };
            if holds {
                return Ok(Some(then));
            }
        }
        Ok(self.otherwise.as_deref())
    }

    fn write(&self, text: &mut String, sql_name: &dyn Fn(&Column) -> String) {
        text.push_str("CASE");
        // What is between keywords needs no brackets.
        let mut part = |word: &str, scalar: &Scalar| {
            text.push_str(word);
            match scalar {
                Scalar::Condition(condition) => condition.write(text, sql_name),
                scalar => scalar.write(text, sql_name),
            }
        };
        if let Some(operand) = &self.operand {
            part(" ", operand);
        }
        for (when, then) in &self.branches {
            part(" WHEN ", when);
            part(" THEN ", then);
        }
        if let Some(otherwise) = &self.otherwise {
            part(" ELSE ", otherwise);
        }
        text.push_str(" END");
    }
}

/// The opposite of `scalar`, which is a value if that one is.
fn negative(scalar: Scalar) -> Result<Scalar, FerrousDBError> {
    let Scalar::Value(value) = scalar else {
        return Ok(Scalar::Negative(scalar.into()));
    };
    if let Some(value) = negated(&value) {
        return Ok(Scalar::Value(value));
    }
    let kind = Some(value.get_type());
    let scalar = Scalar::Value(value);
    needs("-", &scalar, kind, NUMBERS)?;
    Ok(Scalar::Negative(scalar.into()))
}

/// The opposite of a number, if there is one.
fn negated(value: &DataType) -> Option<DataType> {
    match value {
        DataType::Integer(number) => number.checked_neg().map(DataType::Integer),
        DataType::Real(number) => Real::new(-number.get()).map(DataType::Real),
        _ => None,
    }
}

/// Like [`needs`], for what operators before this one give.
fn needs_result(what: &str, kind: Kind, types: &[&str]) -> Result<(), FerrousDBError> {
    match kind {
        Some(kind) if !types.contains(&kind) => Err(parse_error(format!(
            "{what} takes {}, and what is before it is {kind}",
            types.join(" or ")
        ))),
        _ => Ok(()),
    }
}

/// A value for a message, cut if it is long.
fn shown(value: &DataType) -> String {
    cut(&value.to_string())
}

fn cut(text: &str) -> String {
    const MOST: usize = 60;
    match text.char_indices().nth(MOST) {
        Some((end, _)) => format!("{}...", &text[..end]),
        None => text.to_string(),
    }
}

fn unsupported(expr: &Expr) -> FerrousDBError {
    let what = match expr {
        Expr::Subquery(_) | Expr::Exists { .. } => "Subqueries are not supported, as in",
        Expr::Cast { .. } => "Unsupported conversion, use CAST(value AS type):",
        _ if condition::is_condition(expr) => {
            "A condition that something is applied to needs brackets:"
        }
        _ => {
            "Unsupported expression, use values, columns, + - * / % ||, CASE, CAST and the functions \
             LOWER, UPPER, LENGTH, TRIM, SUBSTR, REPLACE, ABS, COALESCE, NULLIF, HEX, RANDOMBLOB, \
             JSON_VALID, JSON_TYPE, JSON_EXTRACT and CURRENT_TIMESTAMP:"
        }
    };
    parse_error(format!("{what} {}", cut(&expr.to_string())))
}

fn parse_error(message: impl Into<String>) -> FerrousDBError {
    FerrousDBError::ParseError(message.into())
}
