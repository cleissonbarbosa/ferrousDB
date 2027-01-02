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

use sqlparser::ast::{
    self, BinaryOperator, CastKind, CeilFloorKind, DateTimeField, Expr, Ident, UnaryOperator,
};
use sqlparser::tokenizer::Token;

use crate::core::{
    aggregate::{is_aggregate, Aggregate},
    clock,
    condition::{self, Condition, Writer},
    dates,
    error_handling::FerrousDBError,
    format, json, known, names, params,
    parser::{
        limits::{parse_within_limits, parser_error},
        quick,
        sql_parser::{literal, literal_error},
    },
    row::{hex, Real, Row, Slot},
    stop,
    table::{canonical_type, Table},
};
use crate::DataType;

/// The stored type of an expression, or `None` where there is no telling, as
/// with NULL.
pub(crate) type Kind = Option<&'static str>;

pub(crate) const NUMBERS: &[&str] = &["INTEGER", "REAL"];

pub(crate) const CURRENT_TIMESTAMP: &str = "CURRENT_TIMESTAMP";

const TEXT: &[&str] = &["TEXT"];

/// What JSON can hold.
const JSON_VALUES: &[&str] = &["TEXT", "INTEGER", "REAL", "BOOLEAN"];

/// An expression with a value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Scalar {
    Column(Column),
    Value(DataType),
    Null,
    Negative(Box<Scalar>),
    /// `+a` and `~a`.
    Unary(Unary, Box<Scalar>),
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
    /// A text that is compared or sorted as a collation says. It is only
    /// where something is compared or sorted, which tells it apart.
    Collate(Box<Scalar>, Collation),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Unary {
    /// `+a`, which is `a`.
    Plus,
    /// `~a`, the bits of `a` turned over.
    Complement,
}

impl Unary {
    fn symbol(self) -> &'static str {
        match self {
            Unary::Plus => "+",
            Unary::Complement => "~",
        }
    }

    fn takes(self) -> &'static [&'static str] {
        match self {
            Unary::Plus => NUMBERS,
            Unary::Complement => &["INTEGER"],
        }
    }
}

/// How texts are compared, as SQLite's collations of these names do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Collation {
    /// Character by character, which is how texts are compared without one.
    Binary,
    /// The same, but for capitals of the 26 letters of ASCII, which are the
    /// same as small ones.
    NoCase,
    /// The same as `Binary`, but for spaces at the end, which are left out.
    RTrim,
}

impl Collation {
    fn named(name: &ast::ObjectName) -> Result<Self, FerrousDBError> {
        let plain = names::plain(name, "a collation")?;
        Ok(match plain.to_uppercase().as_str() {
            "BINARY" => Collation::Binary,
            "NOCASE" => Collation::NoCase,
            "RTRIM" => Collation::RTrim,
            _ => {
                return Err(parse_error(format!(
                    "Unknown collation {plain}: use BINARY, NOCASE or RTRIM"
                )))
            }
        })
    }

    fn name(self) -> &'static str {
        match self {
            Collation::Binary => "BINARY",
            Collation::NoCase => "NOCASE",
            Collation::RTrim => "RTRIM",
        }
    }

    /// Orders two texts.
    pub(crate) fn order(self, left: &str, right: &str) -> Ordering {
        match self {
            Collation::Binary => left.cmp(right),
            Collation::NoCase => {
                let left = left.bytes().map(|byte| byte.to_ascii_lowercase());
                left.cmp(right.bytes().map(|byte| byte.to_ascii_lowercase()))
            }
            Collation::RTrim => left.trim_end_matches(' ').cmp(right.trim_end_matches(' ')),
        }
    }

    /// Orders two values as `compare` does, but texts as it says.
    pub(crate) fn compare(
        collation: Option<Collation>,
        left: &DataType,
        right: &DataType,
    ) -> Option<Ordering> {
        match (collation, left, right) {
            (Some(collation), DataType::Text(left), DataType::Text(right)) => {
                Some(collation.order(left, right))
            }
            _ => condition::compare(left, right),
        }
    }

    /// Orders any two values, as `ORDER BY` does.
    pub(crate) fn sort(
        collation: Option<Collation>,
        left: &DataType,
        right: &DataType,
    ) -> Ordering {
        match (collation, left, right) {
            (Some(collation), DataType::Text(left), DataType::Text(right)) => {
                collation.order(left, right)
            }
            _ => left.cmp(right),
        }
    }

    /// The collation that two operands are compared with: that of the first
    /// if it has one, as in SQLite.
    pub(crate) fn of(left: &Scalar, right: &Scalar) -> Option<Collation> {
        left.collation().or_else(|| right.collation())
    }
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
    pub(crate) operand: Option<Box<Scalar>>,
    /// The `WHEN`s and what each gives.
    pub(crate) branches: Vec<(Scalar, Scalar)>,
    pub(crate) otherwise: Option<Box<Scalar>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Operator {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    Concatenate,
    /// `->`: the JSON at a path of a JSON.
    Json,
    /// `->>`: the value at a path of a JSON, as `JSON_EXTRACT` gives it.
    JsonValue,
    BitAnd,
    BitOr,
    ShiftLeft,
    ShiftRight,
}

/// A function, called by the name it was written with: `CEIL` and `CEILING`
/// are the same function with two names.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Function {
    Lower,
    Upper,
    Length,
    Trim,
    LTrim,
    RTrim,
    Substr,
    Replace,
    Instr,
    Char,
    Unicode,
    Quote,
    Concat,
    ConcatWs,
    Printf,
    Format,
    Abs,
    Round,
    Sign,
    Ceil,
    Ceiling,
    Floor,
    Sqrt,
    Power,
    Pow,
    Mod,
    /// `MAX` and `MIN` of two values or more, which are no aggregates.
    Max,
    Min,
    Coalesce,
    IfNull,
    NullIf,
    Iif,
    TypeOf,
    Hex,
    RandomBlob,
    Random,
    CurrentTimestamp,
    CurrentDate,
    CurrentTime,
    Date,
    Time,
    DateTime,
    StrFTime,
    JulianDay,
    UnixEpoch,
    /// The time `'now'`, as it is written for one of those: it is the time of
    /// the statement, which no row has.
    Now,
    Json,
    JsonObject,
    JsonArray,
    JsonArrayLength,
    JsonValid,
    JsonType,
    JsonExtract,
    FtsMatch,
    FtsScore,
    VecFromText,
    VecDims,
    VecNorm,
    VecCosineDistance,
    VecL2Distance,
    VecDot,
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
            [name] => (name, None),
            [qualifier, name] => (name, Some(qualifier.value.clone())),
            [] => return Err(parse_error("A name needs a part")),
            _ => {
                let written = Expr::CompoundIdentifier(parts.to_vec());
                return Err(names::schema_before("a table", written));
            }
        };
        Ok(Column {
            qualifier,
            ..Column::named(&name.value)
        })
    }

    fn has_groups(&self) -> bool {
        self.groups
    }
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
            BinaryOperator::Arrow => Some(Operator::Json),
            BinaryOperator::LongArrow => Some(Operator::JsonValue),
            BinaryOperator::BitwiseAnd => Some(Operator::BitAnd),
            BinaryOperator::BitwiseOr => Some(Operator::BitOr),
            BinaryOperator::PGBitwiseShiftLeft => Some(Operator::ShiftLeft),
            BinaryOperator::PGBitwiseShiftRight => Some(Operator::ShiftRight),
            _ => None,
        }
    }

    /// How early it is applied: those of a higher level before those of a
    /// lower one, as the parser reads them (see [`crate::core::parser::dialect`]).
    pub(crate) fn level(self) -> u8 {
        match self {
            Operator::BitAnd | Operator::BitOr | Operator::ShiftLeft | Operator::ShiftRight => 1,
            Operator::Add | Operator::Subtract => 2,
            _ => 3,
        }
    }

    fn symbol(self) -> &'static str {
        match self {
            Operator::Add => "+",
            Operator::Subtract => "-",
            Operator::Multiply => "*",
            Operator::Divide => "/",
            Operator::Remainder => "%",
            Operator::Concatenate => "||",
            Operator::Json => "->",
            Operator::JsonValue => "->>",
            Operator::BitAnd => "&",
            Operator::BitOr => "|",
            Operator::ShiftLeft => "<<",
            Operator::ShiftRight => ">>",
        }
    }

    /// The types of what is on its left and on its right.
    fn takes(self) -> (&'static [&'static str], &'static [&'static str]) {
        match self {
            Operator::Concatenate => (TEXT, TEXT),
            // A path, a key or the place of an element.
            Operator::Json | Operator::JsonValue => (TEXT, &["TEXT", "INTEGER"]),
            Operator::BitAnd | Operator::BitOr | Operator::ShiftLeft | Operator::ShiftRight => {
                (&["INTEGER"], &["INTEGER"])
            }
            _ => (NUMBERS, NUMBERS),
        }
    }

    /// The type of what it gives.
    fn gives(self, left: Kind, right: Kind) -> Kind {
        match self {
            Operator::Concatenate | Operator::Json | Operator::JsonValue => Some("TEXT"),
            Operator::BitAnd | Operator::BitOr | Operator::ShiftLeft | Operator::ShiftRight => {
                Some("INTEGER")
            }
            _ => match (left, right) {
                (Some("REAL"), _) | (_, Some("REAL")) => Some("REAL"),
                (Some("INTEGER"), Some("INTEGER")) => Some("INTEGER"),
                _ => None,
            },
        }
    }

    /// Whether it has a value for all values of the types it takes. See
    /// [`Scalar::never_fails`].
    fn never_fails(self) -> bool {
        // The others may not fit, divide by zero, make too long a text or be
        // given a text that is not JSON.
        matches!(
            self,
            Operator::BitAnd | Operator::BitOr | Operator::ShiftLeft | Operator::ShiftRight
        )
    }

    /// What it gives for two values, which is NULL where a JSON has nothing
    /// at a path.
    fn apply(self, left: &DataType, right: &DataType) -> Result<Option<DataType>, FerrousDBError> {
        use Operator::*;
        let failed = |why: &str| {
            let symbol = self.symbol();
            let (left, right) = (shown(left), shown(right));
            FerrousDBError::Evaluation(format!("{left} {symbol} {right} {why}"))
        };
        let (left, right) = match (self, left, right) {
            (Concatenate, DataType::Text(left), DataType::Text(right)) => {
                check_length("||", left.len() + right.len())?;
                let mut text = String::with_capacity(left.len() + right.len());
                text.push_str(left);
                text.push_str(right);
                return Ok(Some(DataType::Text(text)));
            }
            (Json | JsonValue, DataType::Text(json), at) => return self.json_at(json, at),
            (
                BitAnd | BitOr | ShiftLeft | ShiftRight,
                DataType::Integer(left),
                DataType::Integer(right),
            ) => {
                return Ok(Some(DataType::Integer(match self {
                    BitAnd => left & right,
                    BitOr => left | right,
                    ShiftLeft => shifted(*left, *right),
                    _ => shifted(*left, right.checked_neg().unwrap_or(i64::MAX)),
                })))
            }
            (
                Add | Subtract | Multiply | Divide | Remainder,
                DataType::Integer(left),
                DataType::Integer(right),
            ) => {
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
                return Ok(Some(DataType::Integer(result)));
            }
            (Add | Subtract | Multiply | Divide | Remainder, left, right) => {
                (number(left), number(right))
            }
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
        Ok(Some(DataType::Real(result)))
    }

    /// What `->` and `->>` give for a JSON and a path, a key or the place of
    /// an element, which is the last one for -1.
    fn json_at(self, json: &str, at: &DataType) -> Result<Option<DataType>, FerrousDBError> {
        let path = match at {
            DataType::Text(path) if path.starts_with('$') => json_path(path)?,
            DataType::Text(path) if path.starts_with('[') && path.ends_with(']') => {
                json_path(&format!("${path}"))?
            }
            // As SQLite, which says "bad JSON path".
            DataType::Text(key) if key.is_empty() => return Err(empty_path(self.symbol())),
            DataType::Text(key) => json::Path::key(key),
            DataType::Integer(at) => json::Path::element(*at),
            _ => {
                return Err(FerrousDBError::Evaluation(format!(
                    "{} was given values of the wrong type",
                    self.symbol()
                )))
            }
        };
        let found = match self {
            Operator::Json => json::found(json, &path),
            _ => json::extract(json, &path),
        };
        let found = found.map_err(|fault| json_fault(self.symbol(), json, fault))?;
        Ok(found.map(DataType::Text))
    }
}

/// The bits of a number moved left by `by`, or right if it is negative, as
/// SQLite moves them: what is moved out is lost, and a negative number that
/// is moved right keeps its sign.
fn shifted(number: i64, by: i64) -> i64 {
    match by {
        0.. if by >= 64 => 0,
        0.. => ((number as u64) << by) as i64,
        _ if by <= -64 => number >> 63,
        _ => number >> -by,
    }
}

/// Says that `->` or `->>` was given '' for a path.
fn empty_path(symbol: &str) -> FerrousDBError {
    FerrousDBError::Evaluation(format!(
        "{symbol} takes a path, a key or the place of an element, and '' is none of them"
    ))
}

/// Says what was wrong with a text that was given as JSON.
fn json_fault(name: &str, text: &str, fault: json::Fault) -> FerrousDBError {
    let text = cut(text);
    FerrousDBError::Evaluation(match fault {
        json::Fault::NotJson => format!("{name} takes JSON, and '{text}' is not"),
        json::Fault::HalfCharacter => format!("{name} found half of a character in '{text}'"),
    })
}

fn number(value: &DataType) -> Option<f64> {
    match value {
        DataType::Integer(number) => Some(*number as f64),
        DataType::Real(number) => Some(number.get()),
        _ => None,
    }
}

impl Function {
    pub(crate) fn named(name: &str) -> Option<Self> {
        names::in_capitals(name, Function::named_in_capitals)
    }

    fn named_in_capitals(name: &str) -> Option<Self> {
        use Function::*;
        Some(match name {
            "LOWER" => Lower,
            "UPPER" => Upper,
            "LENGTH" => Length,
            "TRIM" => Trim,
            "LTRIM" => LTrim,
            "RTRIM" => RTrim,
            "SUBSTR" => Substr,
            "REPLACE" => Replace,
            "INSTR" => Instr,
            "CHAR" => Char,
            "UNICODE" => Unicode,
            "QUOTE" => Quote,
            "CONCAT" => Concat,
            "CONCAT_WS" => ConcatWs,
            "PRINTF" => Printf,
            "FORMAT" => Format,
            "ABS" => Abs,
            "ROUND" => Round,
            "SIGN" => Sign,
            "CEIL" => Ceil,
            "CEILING" => Ceiling,
            "FLOOR" => Floor,
            "SQRT" => Sqrt,
            "POWER" => Power,
            "POW" => Pow,
            "MOD" => Mod,
            "MAX" => Max,
            "MIN" => Min,
            "COALESCE" => Coalesce,
            "IFNULL" => IfNull,
            "NULLIF" => NullIf,
            "IIF" => Iif,
            "TYPEOF" => TypeOf,
            "HEX" => Hex,
            "RANDOMBLOB" => RandomBlob,
            "RANDOM" => Random,
            "CURRENT_TIMESTAMP" => CurrentTimestamp,
            "CURRENT_DATE" => CurrentDate,
            "CURRENT_TIME" => CurrentTime,
            "DATE" => Date,
            "TIME" => Time,
            "DATETIME" => DateTime,
            "STRFTIME" => StrFTime,
            "JULIANDAY" => JulianDay,
            "UNIXEPOCH" => UnixEpoch,
            "JSON" => Json,
            "JSON_OBJECT" => JsonObject,
            "JSON_ARRAY" => JsonArray,
            "JSON_ARRAY_LENGTH" => JsonArrayLength,
            "JSON_VALID" => JsonValid,
            "JSON_TYPE" => JsonType,
            "JSON_EXTRACT" => JsonExtract,
            "FTS_MATCH" => FtsMatch,
            "FTS_SCORE" => FtsScore,
            "VEC" => VecFromText,
            "VEC_DIMS" => VecDims,
            "VEC_NORM" => VecNorm,
            "VEC_COSINE_DISTANCE" => VecCosineDistance,
            "VEC_L2_DISTANCE" => VecL2Distance,
            "VEC_DOT" => VecDot,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        use Function::*;
        match self {
            Lower => "LOWER",
            Upper => "UPPER",
            Length => "LENGTH",
            Trim => "TRIM",
            LTrim => "LTRIM",
            RTrim => "RTRIM",
            Substr => "SUBSTR",
            Replace => "REPLACE",
            Instr => "INSTR",
            Char => "CHAR",
            Unicode => "UNICODE",
            Quote => "QUOTE",
            Concat => "CONCAT",
            ConcatWs => "CONCAT_WS",
            Printf => "PRINTF",
            Format => "FORMAT",
            Abs => "ABS",
            Round => "ROUND",
            Sign => "SIGN",
            Ceil => "CEIL",
            Ceiling => "CEILING",
            Floor => "FLOOR",
            Sqrt => "SQRT",
            Power => "POWER",
            Pow => "POW",
            Mod => "MOD",
            Max => "MAX",
            Min => "MIN",
            Coalesce => "COALESCE",
            IfNull => "IFNULL",
            NullIf => "NULLIF",
            Iif => "IIF",
            TypeOf => "TYPEOF",
            Hex => "HEX",
            RandomBlob => "RANDOMBLOB",
            Random => "RANDOM",
            CurrentTimestamp => CURRENT_TIMESTAMP,
            CurrentDate => "CURRENT_DATE",
            CurrentTime => "CURRENT_TIME",
            Date => "DATE",
            Time => "TIME",
            DateTime => "DATETIME",
            StrFTime => "STRFTIME",
            JulianDay => "JULIANDAY",
            UnixEpoch => "UNIXEPOCH",
            Now => "'now'",
            Json => "JSON",
            JsonObject => "JSON_OBJECT",
            JsonArray => "JSON_ARRAY",
            JsonArrayLength => "JSON_ARRAY_LENGTH",
            JsonValid => "JSON_VALID",
            JsonType => "JSON_TYPE",
            JsonExtract => "JSON_EXTRACT",
            FtsMatch => "FTS_MATCH",
            FtsScore => "FTS_SCORE",
            VecFromText => "VEC",
            VecDims => "VEC_DIMS",
            VecNorm => "VEC_NORM",
            VecCosineDistance => "VEC_COSINE_DISTANCE",
            VecL2Distance => "VEC_L2_DISTANCE",
            VecDot => "VEC_DOT",
        }
    }

    /// Whether it is written without brackets, as `CURRENT_TIMESTAMP` is.
    pub(crate) fn is_bare(self) -> bool {
        use Function::*;
        matches!(self, CurrentTimestamp | CurrentDate | CurrentTime | Now)
    }

    /// Whether it gives another value each time it is asked for one.
    fn is_random(self) -> bool {
        matches!(self, Function::RandomBlob | Function::Random)
    }

    /// Whether what it gives depends on more than what it is given, so that it
    /// is not the same when it is computed again.
    fn is_volatile(self) -> bool {
        use Function::*;
        self.is_random() || matches!(self, CurrentTimestamp | CurrentDate | CurrentTime | Now)
    }

    /// Whether a call of it may be volatile, whatever it is given: one of the
    /// functions of dates is when it is given `'now'`, or no time.
    pub(crate) fn may_be_volatile(self) -> bool {
        self.is_volatile() || self.time_at().is_some()
    }

    /// Where the time that it reads is among its values, if it is one of the
    /// functions of dates.
    fn time_at(self) -> Option<usize> {
        use Function::*;
        match self {
            Date | Time | DateTime | JulianDay | UnixEpoch => Some(0),
            StrFTime => Some(1),
            _ => None,
        }
    }

    /// Whether it gives a text that is JSON, which `JSON_OBJECT` and
    /// `JSON_ARRAY` put in as JSON and not as a string.
    fn gives_json(self) -> bool {
        matches!(
            self,
            Function::Json | Function::JsonObject | Function::JsonArray
        )
    }

    /// Whether it has a result for whatever values of the types it takes, so
    /// that a call fails only if one of `arguments` does.
    fn never_fails(self, arguments: &[Scalar]) -> bool {
        use Function::*;
        // A whole number that is written.
        let whole = |at: usize| match arguments.get(at) {
            Some(Scalar::Value(DataType::Integer(number))) => Some(*number),
            _ => None,
        };
        match self {
            Lower | Upper | Length | Trim | LTrim | RTrim | Instr | TypeOf => true,
            Coalesce | IfNull | NullIf | Iif | Max | Min | JsonValid => true,
            Sign | Ceil | Ceiling | Floor => true,
            CurrentTimestamp | CurrentDate | CurrentTime | Now => true,
            // It keeps no fewer than no decimals.
            Round => arguments.len() == 1 || whole(1).is_some_and(|digits| digits >= 0),
            // It counts from 1 or from the end, and takes no fewer than no
            // characters, which only what is written is known to keep to.
            Substr => {
                let starts = whole(1).is_some_and(|start| start != 0);
                let takes = arguments.len() == 2 || whole(2).is_some_and(|count| count >= 0);
                starts && takes
            }
            // A text can get too long, a number may have no opposite that
            // fits, and a text may not be JSON.
            Replace | Hex | Quote | Concat | ConcatWs | Abs | RandomBlob => false,
            // The system may have no random bytes to give.
            Random => false,
            // A number may be no character, a text may have none, and a
            // format may not be for the values it is given.
            Char | Unicode | Printf | Format => false,
            // A root of a negative number, a power that is no number and a
            // division by zero.
            Sqrt | Power | Pow | Mod => false,
            // A text that is no time and a modifier that is none.
            Date | Time | DateTime | StrFTime | JulianDay | UnixEpoch => false,
            Json | JsonObject | JsonArray | JsonArrayLength | JsonType | JsonExtract => false,
            FtsMatch | FtsScore => true,
            VecFromText | VecDims | VecNorm | VecCosineDistance | VecL2Distance | VecDot => false,
        }
    }

    /// The fewest and the most values it takes.
    fn takes(self) -> (usize, usize) {
        use Function::*;
        match self {
            Lower | Upper | Length | Abs | Hex | RandomBlob | Unicode | Quote | TypeOf => (1, 1),
            Sign | Ceil | Ceiling | Floor | Sqrt | Json | JsonValid => (1, 1),
            VecFromText | VecDims | VecNorm => (1, 1),
            Trim | LTrim | RTrim | Round | JsonType | JsonArrayLength => (1, 2),
            Random | CurrentTimestamp | CurrentDate | CurrentTime | Now => (0, 0),
            JsonExtract | Instr | Power | Pow | Mod | NullIf | IfNull => (2, 2),
            FtsMatch | FtsScore | VecCosineDistance | VecL2Distance | VecDot => (2, 2),
            Substr | Iif => (2, 3),
            Replace => (3, 3),
            Coalesce | Max | Min | ConcatWs => (2, usize::MAX),
            Concat | Printf | Format | StrFTime => (1, usize::MAX),
            Char | Date | Time | DateTime | JulianDay | UnixEpoch => (0, usize::MAX),
            JsonObject | JsonArray => (0, usize::MAX),
        }
    }

    /// A call of it, if it takes as many values.
    pub(crate) fn call(self, mut arguments: Vec<Scalar>) -> Result<Scalar, FerrousDBError> {
        let (fewest, most) = self.takes();
        let most = most.min(MAX_ARGUMENTS);
        let count = arguments.len();
        if !(fewest..=most).contains(&count) {
            let takes = match (fewest, most) {
                (_, MAX_ARGUMENTS) if count > most => format!("at most {most} values"),
                (fewest, MAX_ARGUMENTS) => format!("at least {fewest} values"),
                (1, 1) => "1 value".to_string(),
                (fewest, most) if fewest == most => format!("{fewest} values"),
                (fewest, most) => format!("{fewest} or {most} values"),
            };
            let name = self.name();
            return Err(parse_error(format!("{name} takes {takes}, not {count}")));
        }
        if self == Function::JsonObject && count % 2 == 1 {
            return Err(parse_error(format!(
                "JSON_OBJECT takes a name and a value for each key, and it is given {count} values"
            )));
        }
        // The time of the statement, which is written as 'now' and is what
        // there is without a time.
        if let Some(at) = self.time_at() {
            let now = Scalar::Call(Function::Now, Vec::new());
            match arguments.get_mut(at) {
                Some(argument @ Scalar::Value(DataType::Text(_))) if is_now(argument) => {
                    *argument = now;
                }
                // 'subsec' is 'now', with milliseconds.
                Some(Scalar::Value(DataType::Text(text))) if dates::is_subsec(text) => {
                    let subsec = Scalar::Value(DataType::Text(std::mem::take(text)));
                    arguments[at] = now;
                    arguments.insert(at + 1, subsec);
                }
                None => arguments.push(now),
                Some(_) => {}
            }
        }
        Ok(Scalar::Call(self, arguments))
    }

    /// Checks the types of the values it is called with, and gives that of the
    /// result.
    fn bind(self, arguments: &mut [Scalar], columns: &dyn Columns) -> Result<Kind, FerrousDBError> {
        use Function::*;
        let kinds = arguments
            .iter_mut()
            .map(|argument| argument.bind(columns))
            .collect::<Result<Vec<Kind>, _>>()?;
        let name = self.name();
        let needs_as =
            |what: &str, at: usize, types: &[&str]| match (arguments.get(at), kinds.get(at)) {
                (Some(argument), Some(kind)) => needs(what, argument, *kind, types),
                _ => Ok(()),
            };
        let needs = |at: usize, types: &[&str]| needs_as(name, at, types);
        let all =
            |from: usize, types: &[&str]| (from..kinds.len()).try_for_each(|at| needs(at, types));
        // What is written, which is checked before it is computed.
        let written = |at: usize| match arguments.get(at) {
            Some(Scalar::Value(DataType::Text(text))) => Some(text.as_str()),
            _ => None,
        };
        let kind = match self {
            Lower | Upper | Trim | LTrim | RTrim | Concat | ConcatWs => {
                all(0, TEXT)?;
                "TEXT"
            }
            Length => {
                needs(0, &["TEXT", "BLOB"])?;
                "INTEGER"
            }
            Hex => {
                needs(0, &["TEXT", "BLOB"])?;
                "TEXT"
            }
            Instr => {
                all(0, &["TEXT", "BLOB"])?;
                if let [Some(one), Some(other)] = kinds.as_slice() {
                    if one != other {
                        return Err(parse_error(format!(
                            "INSTR takes two TEXTs or two BLOBs, and {} is {one} and {} is {other}",
                            arguments[0].brief(),
                            arguments[1].brief()
                        )));
                    }
                }
                "INTEGER"
            }
            Char => {
                all(0, &["INTEGER"])?;
                "TEXT"
            }
            Unicode => {
                needs(0, TEXT)?;
                "INTEGER"
            }
            Quote | TypeOf | Now | CurrentTimestamp | CurrentDate | CurrentTime => "TEXT",
            Printf | Format => {
                needs(0, TEXT)?;
                if let Some(text) = written(0) {
                    let pieces = format::pieces(text).map_err(parse_error)?;
                    let specs: Vec<format::Spec> = format::specs(&pieces).collect();
                    if specs.len() != arguments.len() - 1 {
                        let counted = format::counted(specs.len(), arguments.len() - 1);
                        return Err(parse_error(counted.replace("PRINTF", name)));
                    }
                    for (at, spec) in specs.iter().enumerate() {
                        let what = format!("{name} {}", spec.name());
                        needs_as(&what, at + 1, spec.conversion.takes())?;
                    }
                }
                "TEXT"
            }
            RandomBlob => {
                needs(0, &["INTEGER"])?;
                "BLOB"
            }
            Random => "INTEGER",
            JsonValid => {
                needs(0, TEXT)?;
                "BOOLEAN"
            }
            Json => {
                needs(0, TEXT)?;
                "TEXT"
            }
            JsonType | JsonExtract | JsonArrayLength => {
                all(0, TEXT)?;
                // The path hardly ever comes from a row.
                if let Some(path) = written(1) {
                    json_path(path).map_err(evaluation_to_parse)?;
                }
                match self {
                    JsonArrayLength => "INTEGER",
                    _ => "TEXT",
                }
            }
            JsonObject => {
                for at in 0..kinds.len() {
                    match at % 2 {
                        0 => needs_as("JSON_OBJECT, for a name,", at, TEXT)?,
                        _ => needs(at, JSON_VALUES)?,
                    }
                }
                "TEXT"
            }
            JsonArray => {
                all(0, JSON_VALUES)?;
                "TEXT"
            }
            Substr => {
                needs(0, TEXT)?;
                needs(1, &["INTEGER"])?;
                needs(2, &["INTEGER"])?;
                "TEXT"
            }
            Replace => {
                all(0, TEXT)?;
                "TEXT"
            }
            Abs | Ceil | Ceiling | Floor => {
                needs(0, NUMBERS)?;
                return Ok(kinds[0]);
            }
            Sign => {
                needs(0, NUMBERS)?;
                "INTEGER"
            }
            Round => {
                needs(0, NUMBERS)?;
                needs(1, &["INTEGER"])?;
                if let Some(Scalar::Value(DataType::Integer(digits))) = arguments.get(1) {
                    if *digits < 0 {
                        return Err(parse_error(fewer_decimals(*digits)));
                    }
                }
                "REAL"
            }
            Sqrt | Power | Pow | Mod => {
                all(0, NUMBERS)?;
                "REAL"
            }
            Date | Time | DateTime | StrFTime | JulianDay | UnixEpoch => {
                let at = self.time_at().unwrap_or(0);
                if self == StrFTime {
                    needs(0, TEXT)?;
                    if let Some(format) = written(0) {
                        dates::check_format(format).map_err(parse_error)?;
                    }
                }
                needs(at, &["TEXT", "INTEGER", "REAL"])?;
                all(at + 1, TEXT)?;
                for modifier in at + 1..arguments.len() {
                    if let Some(modifier) = written(modifier) {
                        dates::check_modifier(modifier).map_err(parse_error)?;
                    }
                }
                let subsec = (at + 1..arguments.len())
                    .any(|modifier| written(modifier).is_some_and(dates::is_subsec));
                match self {
                    JulianDay => "REAL",
                    // With milliseconds, as in SQLite.
                    UnixEpoch if subsec => "REAL",
                    UnixEpoch => "INTEGER",
                    _ => "TEXT",
                }
            }
            Coalesce | IfNull | Max | Min => return same_kind(arguments.iter_mut().zip(kinds)),
            Iif => {
                needs(0, &["BOOLEAN"])?;
                let results = arguments.iter_mut().zip(kinds).skip(1);
                return same_kind(results);
            }
            NullIf => {
                let [left, right] = arguments else {
                    return Ok(None);
                };
                check_comparable(left, kinds[0], right, kinds[1])?;
                return Ok(kinds[0]);
            }
            FtsMatch => {
                all(0, TEXT)?;
                "BOOLEAN"
            }
            FtsScore => {
                all(0, TEXT)?;
                "REAL"
            }
            VecFromText => {
                needs(0, TEXT)?;
                "BLOB"
            }
            VecDims => {
                needs(0, &["BLOB"])?;
                "INTEGER"
            }
            VecNorm => {
                needs(0, &["BLOB"])?;
                "REAL"
            }
            VecCosineDistance | VecL2Distance | VecDot => {
                all(0, &["BLOB"])?;
                "REAL"
            }
        };
        Ok(Some(kind))
    }

    fn value<'a, 'r: 'a, R: Record<'r>>(
        self,
        arguments: &'a [Scalar],
        row: R,
    ) -> Result<Option<Cow<'a, DataType>>, FerrousDBError> {
        use Function::*;
        match self {
            // Only what is needed is computed.
            Coalesce | IfNull => {
                for argument in arguments {
                    if let Some(value) = argument.eval(row)? {
                        return Ok(Some(value));
                    }
                }
                return Ok(None);
            }
            Iif => {
                let holds = arguments[0].eval(row)?;
                let chosen = match holds.as_deref() == Some(&DataType::Boolean(true)) {
                    true => arguments.get(1),
                    false => arguments.get(2),
                };
                return match chosen {
                    Some(chosen) => chosen.eval(row),
                    None => Ok(None),
                };
            }
            _ => {}
        }
        // What is kept for a call is no more than a text may be, so that one
        // of many large values cannot ask for more memory than there is.
        let mut values = Vec::with_capacity(arguments.len());
        let mut kept: usize = 0;
        for argument in arguments {
            let value = argument.eval(row)?;
            kept = kept.saturating_add(match value.as_deref() {
                Some(DataType::Text(text)) => text.len(),
                Some(DataType::Blob(bytes)) => bytes.len(),
                _ => 0,
            });
            if kept > MAX_TEXT_BYTES {
                return Err(FerrousDBError::Evaluation(format!(
                    "{} was given more than {MAX_TEXT_BYTES} bytes",
                    self.name()
                )));
            }
            values.push(value);
        }
        match self {
            NullIf => {
                let [left, right] = <[_; 2]>::try_from(values).unwrap_or_default();
                let are_equal = match (&left, &right) {
                    (Some(left), Some(right)) => condition::compare(left, right),
                    _ => None,
                };
                return Ok(left.filter(|_| are_equal != Some(Ordering::Equal)));
            }
            // What is made of NULL too.
            TypeOf | Quote | Concat | ConcatWs | JsonObject | JsonArray => {
                let values: Vec<Option<&DataType>> = values.iter().map(|v| v.as_deref()).collect();
                return self
                    .of_nullable(arguments, &values)
                    .map(|value| value.map(Cow::Owned));
            }
            _ => {}
        }
        let mut known = Vec::with_capacity(values.len());
        for value in &values {
            match value {
                Some(value) => known.push(value.as_ref()),
                None => return Ok(None),
            }
        }
        let value = match self {
            JsonType | JsonExtract | JsonArrayLength => self.of_json(&known)?,
            Date | Time | DateTime | StrFTime | JulianDay | UnixEpoch => {
                Some(self.of_time(arguments, &known)?)
            }
            _ => Some(self.of_values(&known)?),
        };
        Ok(value.map(Cow::Owned))
    }

    /// Its result, for a text that is JSON and maybe a path in it.
    fn of_json(self, values: &[&DataType]) -> Result<Option<DataType>, FerrousDBError> {
        let name = self.name();
        let (text, path) = match values {
            [DataType::Text(text)] => (text, "$"),
            [DataType::Text(text), DataType::Text(path)] => (text, path.as_str()),
            _ => return Err(wrong_types(name)),
        };
        let path = json_path(path)?;
        let found = match self {
            Function::JsonType => json::kind(text, &path).map(|kind| kind.map(String::from)),
            Function::JsonArrayLength => {
                let count = json::array_length(text, &path);
                let count = count.map_err(|fault| json_fault(name, text, fault))?;
                return Ok(count.map(length));
            }
            _ => json::extract(text, &path),
        };
        found
            .map(|found| found.map(DataType::Text))
            .map_err(|fault| json_fault(name, text, fault))
    }

    /// Its result for a time and the modifiers after it.
    fn of_time(
        self,
        arguments: &[Scalar],
        values: &[&DataType],
    ) -> Result<DataType, FerrousDBError> {
        let at = self.time_at().unwrap_or(0);
        let time = match (arguments.get(at), values.get(at)) {
            (Some(Scalar::Call(Function::Now, _)), _) => dates::Time::Now,
            (_, Some(DataType::Text(text))) if is_now_text(text) => {
                return Err(FerrousDBError::Evaluation(format!(
                    "{} cannot read the time '{text}' from a row: write 'now' in the statement",
                    self.name()
                )))
            }
            (_, Some(DataType::Text(text))) => dates::Time::Text(text),
            (_, Some(DataType::Integer(number))) => dates::Time::Number(*number as f64),
            (_, Some(DataType::Real(number))) => dates::Time::Number(number.get()),
            _ => return Err(wrong_types(self.name())),
        };
        let modifiers = values[at + 1..].iter().map(|value| match value {
            DataType::Text(text) => Ok(text.as_str()),
            _ => Err(wrong_types(self.name())),
        });
        let modifiers = modifiers.collect::<Result<Vec<&str>, _>>()?;
        // What UNIXEPOCH is, an INTEGER or a REAL, is known before a row is.
        if self == Function::UnixEpoch {
            let from_a_row = modifiers.iter().enumerate().find(|(place, text)| {
                dates::is_subsec(text)
                    && !matches!(arguments.get(at + 1 + place), Some(Scalar::Value(_)))
            });
            if let Some((_, text)) = from_a_row {
                return Err(FerrousDBError::Evaluation(format!(
                    "UNIXEPOCH cannot take '{text}' from a row: write it in the statement"
                )));
            }
        }
        let moment = dates::moment(time, &modifiers).map_err(FerrousDBError::Evaluation)?;
        Ok(match self {
            Function::Date => DataType::Text(dates::date(moment)),
            Function::Time => DataType::Text(dates::time(moment)),
            Function::JulianDay => DataType::Real(
                Real::new(dates::julian_days(moment)).ok_or_else(|| wrong_types(self.name()))?,
            ),
            Function::UnixEpoch => match dates::unix_seconds(moment) {
                Ok(seconds) => DataType::Integer(seconds),
                Err(seconds) => {
                    DataType::Real(Real::new(seconds).ok_or_else(|| wrong_types(self.name()))?)
                }
            },
            Function::StrFTime => {
                let Some(DataType::Text(format)) = values.first() else {
                    return Err(wrong_types(self.name()));
                };
                let text = dates::strftime(format, moment).map_err(FerrousDBError::Evaluation)?;
                check_length("STRFTIME", text.len())?;
                DataType::Text(text)
            }
            _ => DataType::Text(dates::datetime(moment)),
        })
    }

    /// Its result for values of which some may be NULL.
    fn of_nullable<'v>(
        self,
        arguments: &[Scalar],
        values: &[Option<&'v DataType>],
    ) -> Result<Option<DataType>, FerrousDBError> {
        let text = |text: String| -> Result<Option<DataType>, FerrousDBError> {
            check_length(self.name(), text.len())?;
            Ok(Some(DataType::Text(text)))
        };
        let texts = |values: &[Option<&'v DataType>]| texts_of(self.name(), values);
        let joined = |texts: &[&str], between: &str| -> Result<Option<DataType>, FerrousDBError> {
            let length = texts.iter().map(|text| text.len()).sum::<usize>();
            let length = length.saturating_add(between.len().saturating_mul(texts.len()));
            check_length(self.name(), length)?;
            Ok(Some(DataType::Text(texts.join(between))))
        };
        match (self, values) {
            (Function::TypeOf, [value]) => Ok(Some(DataType::Text(
                match value {
                    None => "null",
                    Some(DataType::Integer(_)) => "integer",
                    Some(DataType::Real(_)) => "real",
                    Some(DataType::Text(_)) => "text",
                    Some(DataType::Blob(_)) => "blob",
                    Some(DataType::Boolean(_)) => "boolean",
                }
                .to_string(),
            ))),
            (Function::Quote, [value]) => {
                let length = match value {
                    Some(DataType::Text(text)) => text.len().saturating_mul(2),
                    Some(DataType::Blob(bytes)) => bytes.len().saturating_mul(2),
                    _ => 0,
                };
                check_length("QUOTE", length)?;
                text(format::quote(*value))
            }
            (Function::Concat, values) => joined(&texts(values)?, ""),
            (Function::ConcatWs, [None, ..]) => Ok(None),
            (Function::ConcatWs, [between, values @ ..]) => {
                let between = texts(&[*between])?.concat();
                joined(&texts(values)?, &between)
            }
            (Function::JsonArray, values) => {
                let mut json = Vec::with_capacity(values.len());
                for (argument, value) in arguments.iter().zip(values) {
                    json.push(json_of(argument, *value)?);
                }
                text(format!("[{}]", json.join(",")))
            }
            (Function::JsonObject, values) => {
                let mut json = Vec::with_capacity(values.len() / 2);
                let pairs = arguments.chunks(2).zip(values.chunks(2));
                for (arguments, pair) in pairs {
                    let (Some(value), [Some(DataType::Text(key)), found]) =
                        (arguments.get(1), pair)
                    else {
                        return Err(FerrousDBError::Evaluation(
                            "JSON_OBJECT takes a text for each name, not NULL".to_string(),
                        ));
                    };
                    json.push(format!("{}:{}", json::quoted(key), json_of(value, *found)?));
                }
                text(format!("{{{}}}", json.join(",")))
            }
            _ => Err(wrong_types(self.name())),
        }
    }

    /// Its result, for values that are not NULL.
    fn of_values(self, values: &[&DataType]) -> Result<DataType, FerrousDBError> {
        use Function::*;
        let name = self.name();
        let failed = |why: String| FerrousDBError::Evaluation(why);
        let real =
            |number: f64, written: &dyn Fn() -> String| -> Result<DataType, FerrousDBError> {
                match Real::new(number) {
                    Some(number) => Ok(DataType::Real(number)),
                    None if number.is_nan() => Err(failed(format!("{} has no value", written()))),
                    None => Err(failed(format!("{} does not fit a REAL", written()))),
                }
            };
        let called = || {
            let values: Vec<String> = values.iter().map(|value| shown(value)).collect();
            format!("{name}({})", values.join(", "))
        };
        Ok(match (self, values) {
            (Lower, [DataType::Text(text)]) => DataType::Text(text.to_lowercase()),
            (Upper, [DataType::Text(text)]) => DataType::Text(text.to_uppercase()),
            (Trim | LTrim | RTrim, [DataType::Text(text), rest @ ..]) => {
                let set: Vec<char> = match rest {
                    [DataType::Text(set)] => set.chars().collect(),
                    _ => vec![' '],
                };
                let is_one = |c: char| set.contains(&c);
                DataType::Text(
                    match self {
                        LTrim => text.trim_start_matches(is_one),
                        RTrim => text.trim_end_matches(is_one),
                        _ => text.trim_matches(is_one),
                    }
                    .to_string(),
                )
            }
            (Length, [DataType::Text(text)]) => length(text.chars().count()),
            (Length, [DataType::Blob(bytes)]) => length(bytes.len()),
            (Instr, [DataType::Text(text), DataType::Text(part)]) => {
                DataType::Integer(match text.find(part.as_str()) {
                    Some(at) => text[..at].chars().count() as i64 + 1,
                    None => 0,
                })
            }
            (Instr, [DataType::Blob(bytes), DataType::Blob(part)]) => {
                let at = match part.is_empty() {
                    true => Some(0),
                    false => bytes
                        .windows(part.len())
                        .position(|bytes| bytes == &part[..]),
                };
                DataType::Integer(at.map_or(0, |at| at as i64 + 1))
            }
            (Char, codes) => {
                let mut text = String::with_capacity(codes.len());
                for code in codes {
                    let DataType::Integer(code) = code else {
                        return Err(wrong_types(name));
                    };
                    let character = u32::try_from(*code).ok().and_then(char::from_u32);
                    let character =
                        character.ok_or_else(|| failed(format!("CHAR({code}) is no character")))?;
                    text.push(character);
                }
                DataType::Text(text)
            }
            (Unicode, [DataType::Text(text)]) => match text.chars().next() {
                Some(first) => DataType::Integer(i64::from(u32::from(first))),
                None => {
                    return Err(failed(
                        "UNICODE('') has no value: the text has no character".to_string(),
                    ))
                }
            },
            (Printf | Format, [DataType::Text(written), values @ ..]) => {
                let pieces =
                    format::pieces(written).map_err(|why| failed(why.replace("PRINTF", name)))?;
                let text = format::printf(&pieces, values, MAX_TEXT_BYTES)
                    .map_err(|why| failed(why.replace("PRINTF", name)))?;
                DataType::Text(text)
            }
            (RandomBlob, [DataType::Integer(count)]) => random_blob(*count)?,
            (Random, []) => {
                let mut bytes = [0; 8];
                fill_random_bytes(&mut bytes, "RANDOM")?;
                DataType::Integer(i64::from_le_bytes(bytes))
            }
            (JsonValid, [DataType::Text(text)]) => DataType::Boolean(json::is_json(text)),
            (Json, [DataType::Text(text)]) => {
                DataType::Text(json::minified(text).map_err(|fault| json_fault(name, text, fault))?)
            }
            (FtsMatch, [DataType::Text(text), DataType::Text(query)]) => {
                DataType::Boolean(crate::core::fts::fts_matches(text, query))
            }
            (FtsScore, [DataType::Text(text), DataType::Text(query)]) => {
                real(crate::core::fts::fts_relevance_score(text, query), &called)?
            }
            (VecFromText, [DataType::Text(text)]) => {
                let v = crate::core::vector::parse_vector_text(text)?;
                DataType::Blob(crate::core::vector::encode_vector(&v))
            }
            (VecDims, [DataType::Blob(bytes)]) => {
                let v = crate::core::vector::decode_vector(bytes)?;
                DataType::Integer(v.len() as i64)
            }
            (VecNorm, [DataType::Blob(bytes)]) => {
                let v = crate::core::vector::decode_vector(bytes)?;
                real(crate::core::vector::l2_norm(&v), &called)?
            }
            (VecCosineDistance, [DataType::Blob(a), DataType::Blob(b)]) => {
                let va = crate::core::vector::decode_vector(a)?;
                let vb = crate::core::vector::decode_vector(b)?;
                real(crate::core::vector::cosine_distance(&va, &vb)?, &called)?
            }
            (VecL2Distance, [DataType::Blob(a), DataType::Blob(b)]) => {
                let va = crate::core::vector::decode_vector(a)?;
                let vb = crate::core::vector::decode_vector(b)?;
                real(crate::core::vector::l2_distance(&va, &vb)?, &called)?
            }
            (VecDot, [DataType::Blob(a), DataType::Blob(b)]) => {
                let va = crate::core::vector::decode_vector(a)?;
                let vb = crate::core::vector::decode_vector(b)?;
                real(crate::core::vector::dot_product(&va, &vb)?, &called)?
            }
            (CurrentTimestamp, []) => DataType::Text(clock::now()),
            (CurrentDate, []) => DataType::Text(clock::now()[..10].to_string()),
            (CurrentTime, []) => DataType::Text(clock::now()[11..].to_string()),
            (Now, []) => DataType::Text("now".to_string()),
            (Hex, [DataType::Text(text)]) => hex_of(text.as_bytes())?,
            (Hex, [DataType::Blob(bytes)]) => hex_of(bytes)?,
            (Substr, [DataType::Text(text), DataType::Integer(start)]) => {
                DataType::Text(substr(text, *start, None)?)
            }
            (
                Substr,
                [DataType::Text(text), DataType::Integer(start), DataType::Integer(count)],
            ) => DataType::Text(substr(text, *start, Some(*count))?),
            (Replace, [DataType::Text(text), DataType::Text(from), DataType::Text(to)]) => {
                DataType::Text(match from.is_empty() {
                    true => text.clone(),
                    false => {
                        let found = text.matches(from.as_str()).count();
                        let added = found.saturating_mul(to.len());
                        let length = (text.len() - found * from.len()).saturating_add(added);
                        check_length("REPLACE", length)?;
                        text.replace(from.as_str(), to)
                    }
                })
            }
            (Abs, [DataType::Integer(number)]) => {
                DataType::Integer(number.checked_abs().ok_or_else(|| {
                    let why = format!("ABS({number}) does not fit an INTEGER");
                    FerrousDBError::Evaluation(why)
                })?)
            }
            (Abs, [value @ DataType::Real(number)]) => {
                let positive = Real::new(number.get().abs());
                positive.map_or_else(|| (*value).clone(), DataType::Real)
            }
            (Sign, [DataType::Integer(number)]) => DataType::Integer(number.signum()),
            (Sign, [DataType::Real(number)]) => {
                let number = number.get();
                DataType::Integer(i64::from(number > 0.0) - i64::from(number < 0.0))
            }
            (Ceil | Ceiling | Floor, [whole @ DataType::Integer(_)]) => (*whole).clone(),
            (Ceil | Ceiling, [DataType::Real(number)]) => real(number.get().ceil(), &called)?,
            (Floor, [DataType::Real(number)]) => real(number.get().floor(), &called)?,
            (Round, [value, rest @ ..]) => {
                let digits = match rest {
                    [] => 0,
                    [DataType::Integer(digits)] => *digits,
                    _ => return Err(wrong_types(name)),
                };
                let digits = u64::try_from(digits).map_err(|_| failed(fewer_decimals(digits)))?;
                let number = number(value).ok_or_else(|| wrong_types(name))?;
                real(format::round(number, digits), &called)?
            }
            (Sqrt, [value]) => {
                let number = number(value).ok_or_else(|| wrong_types(name))?;
                real(number.sqrt(), &called)?
            }
            (Power | Pow | Mod, [left, right]) => {
                let (Some(left), Some(right)) = (number(left), number(right)) else {
                    return Err(wrong_types(name));
                };
                let result = match self {
                    Mod if right == 0.0 => {
                        return Err(failed(format!("{} divides by zero", called())))
                    }
                    Mod => left % right,
                    _ => left.powf(right),
                };
                real(result, &called)?
            }
            (Max | Min, [first, rest @ ..]) => {
                let better = match self {
                    Max => Ordering::Greater,
                    _ => Ordering::Less,
                };
                let mut chosen = *first;
                for value in rest {
                    if condition::compare(value, chosen) == Some(better) {
                        chosen = value;
                    }
                }
                chosen.clone()
            }
            _ => return Err(wrong_types(name)),
        })
    }
}

/// The texts of some values, but for those that are NULL.
fn texts_of<'v>(
    name: &str,
    values: &[Option<&'v DataType>],
) -> Result<Vec<&'v str>, FerrousDBError> {
    let mut texts = Vec::with_capacity(values.len());
    for value in values.iter().flatten() {
        match value {
            DataType::Text(text) => texts.push(text.as_str()),
            _ => return Err(wrong_types(name)),
        }
    }
    Ok(texts)
}

/// Whether a value is the time `'now'` as it is written.
fn is_now(scalar: &Scalar) -> bool {
    matches!(scalar, Scalar::Value(DataType::Text(text)) if is_now_text(text))
}

fn is_now_text(text: &str) -> bool {
    text.eq_ignore_ascii_case("now")
}

fn fewer_decimals(digits: i64) -> String {
    format!("ROUND cannot keep {digits} decimals: give it 0 or more")
}

fn wrong_types(name: &str) -> FerrousDBError {
    FerrousDBError::Evaluation(format!("{name} was given values of the wrong type"))
}

/// An error in what was written, which was found when it was computed.
fn evaluation_to_parse(err: FerrousDBError) -> FerrousDBError {
    match err {
        FerrousDBError::Evaluation(why) => FerrousDBError::ParseError(why),
        err => err,
    }
}

/// A value as `JSON_OBJECT` and `JSON_ARRAY` put it in a JSON: a text that
/// a JSON function gave is JSON, and any other is a string.
fn json_of(scalar: &Scalar, value: Option<&DataType>) -> Result<String, FerrousDBError> {
    let is_json = match scalar {
        Scalar::Call(function, _) => function.gives_json(),
        Scalar::Chain(_, links) => links
            .last()
            .is_some_and(|(operator, _)| *operator == Operator::Json),
        _ => false,
    };
    Ok(match value {
        None => "null".to_string(),
        Some(DataType::Text(text)) if is_json => text.clone(),
        Some(DataType::Text(text)) => json::quoted(text),
        Some(DataType::Integer(number)) => number.to_string(),
        Some(DataType::Real(number)) => number.to_string(),
        Some(DataType::Boolean(flag)) => flag.to_string(),
        Some(DataType::Blob(_)) => {
            return Err(FerrousDBError::Evaluation(format!(
                "JSON cannot hold {}, which is a BLOB",
                scalar.brief()
            )))
        }
    })
}

/// Longest text that is made, in bytes. A short expression could otherwise ask
/// for more memory than there is: `REPLACE` inside `REPLACE` multiplies.
pub(crate) const MAX_TEXT_BYTES: usize = 256 * 1024 * 1024;

/// Most values that a function takes, as in SQLite.
const MAX_ARGUMENTS: usize = 1000;

pub(crate) fn check_length(what: &str, bytes: usize) -> Result<(), FerrousDBError> {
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

fn fill_random_bytes(out: &mut [u8], caller: &str) -> Result<(), FerrousDBError> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        getrandom::fill(out).map_err(|err| {
            FerrousDBError::Evaluation(format!("{caller} got no bytes from the system: {err}"))
        })
    }
    #[cfg(target_arch = "wasm32")]
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        let _ = caller;
        static STATE: AtomicU64 = AtomicU64::new(0xA076_1D64_78BD_642F);
        for chunk in out.chunks_mut(8) {
            let mut x = STATE.fetch_add(0xE703_7ED1_A0B4_28DB, Ordering::Relaxed);
            x ^= x >> 30;
            x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x ^= x >> 27;
            x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
            x ^= x >> 31;
            let b = x.to_le_bytes();
            chunk.copy_from_slice(&b[..chunk.len()]);
        }
        Ok(())
    }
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
    // Large scalars may be the only work done by a statement.
    let chunk = if stop::is_watched() {
        64 * 1024
    } else {
        length
    };
    for part in bytes.chunks_mut(chunk) {
        stop::tick()?;
        fill_random_bytes(part, "RANDOMBLOB")?;
    }
    Ok(DataType::Blob(bytes.into()))
}

/// The bytes as text, two digits each.
fn hex_of(bytes: &[u8]) -> Result<DataType, FerrousDBError> {
    check_length("HEX", bytes.len().saturating_mul(2))?;
    let mut text = String::with_capacity(bytes.len() * 2);
    for part in stop::parts(bytes) {
        stop::tick()?;
        hex::encode_into(part, &mut text);
    }
    Ok(DataType::Text(text))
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
            // A GLOB is a call to the parser.
            _ if condition::is_condition(expr) => Err(unsupported(expr)),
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
            Expr::UnaryOp {
                op: op @ (UnaryOperator::Plus | UnaryOperator::PGBitwiseNot),
                expr: inner,
            } => {
                let unary = match op {
                    UnaryOperator::Plus => Unary::Plus,
                    _ => Unary::Complement,
                };
                Ok(Scalar::Unary(unary, Scalar::operand(inner, names)?.into()))
            }
            Expr::Collate {
                expr: inner,
                collation,
            } => {
                let collation = Collation::named(collation)?;
                Ok(Scalar::Collate(
                    Scalar::operand(inner, names)?.into(),
                    collation,
                ))
            }
            Expr::Ceil {
                expr: inner,
                field: CeilFloorKind::DateTimeField(DateTimeField::NoDateTime),
            } => Function::Ceil.call(vec![Scalar::from_expr(inner, names)?]),
            Expr::Floor {
                expr: inner,
                field: CeilFloorKind::DateTimeField(DateTimeField::NoDateTime),
            } => Function::Floor.call(vec![Scalar::from_expr(inner, names)?]),
            Expr::BinaryOp { op, .. } => {
                let last = Operator::from_sql(op).ok_or_else(|| unsupported(expr))?;
                Scalar::chain(expr, last.level(), names)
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
            Expr::Trim {
                expr: inner,
                trim_where: None,
                trim_what: None,
                trim_characters: Some(characters),
            } if characters.len() == 1 => {
                let text = Scalar::from_expr(inner, names)?;
                Function::Trim.call(vec![text, Scalar::from_expr(&characters[0], names)?])
            }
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
    fn chain(expr: &Expr, level: u8, names: &dyn Names) -> Result<Scalar, FerrousDBError> {
        let mut links = Vec::new();
        let mut first = expr;
        while let Expr::BinaryOp { left, op, right } = first {
            match Operator::from_sql(op) {
                Some(operator) if operator.level() == level => {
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
        let name = names::plain(&function.name, "a function")?;
        // MAX and MIN of several values are of those values.
        let is_of_values = name.eq_ignore_ascii_case("MAX") || name.eq_ignore_ascii_case("MIN");
        let several =
            matches!(&function.args, ast::FunctionArguments::List(list) if list.args.len() > 1);
        if is_aggregate(&name) && !(is_of_values && several) {
            return match names.has_groups() {
                true => Aggregate::from_function(function, names).map(Scalar::Aggregate),
                false => Err(parse_error(format!(
                    "The aggregate {function} cannot be used here"
                ))),
            };
        }
        // One that a SELECT gives is computed before any of it gets here.
        if function.over.is_some() {
            return Err(parse_error(format!(
                "The window function {function} cannot be used here"
            )));
        }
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
            // Those that are written without brackets.
            (_, ast::FunctionArguments::None) if known.is_bare() && within_group.is_empty() => {
                return known.call(Vec::new())
            }
            (_, _) if known.is_bare() => return Err(wrong()),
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
            Scalar::Unary(unary, inner) => {
                let kind = inner.bind(columns)?;
                needs(unary.symbol(), inner, kind, unary.takes())?;
                Ok(kind)
            }
            Scalar::Chain(first, links) => {
                let mut kind = first.bind(columns)?;
                let mut before = Some(&**first);
                for (operator, right) in links {
                    let right_kind = right.bind(columns)?;
                    let (left_types, right_types) = operator.takes();
                    let symbol = operator.symbol();
                    match before.take() {
                        Some(left) => needs(symbol, left, kind, left_types)?,
                        None => needs_result(symbol, kind, left_types)?,
                    }
                    needs(symbol, right, right_kind, right_types)?;
                    // The path hardly ever comes from a row.
                    if let (
                        Operator::Json | Operator::JsonValue,
                        Scalar::Value(DataType::Text(path)),
                    ) = (*operator, &*right)
                    {
                        if path.is_empty() {
                            return Err(evaluation_to_parse(empty_path(operator.symbol())));
                        }
                        if path.starts_with('$') {
                            json_path(path).map_err(evaluation_to_parse)?;
                        }
                    }
                    kind = operator.gives(kind, right_kind);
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
            Scalar::Collate(..) => Err(parse_error(format!(
                "COLLATE is for what =, <, IN, BETWEEN and IS compare and for ORDER BY, and not \
                 for {}",
                self.brief()
            ))),
        }
    }

    /// Like [`Scalar::bind`], for what is compared or sorted, which may have a
    /// collation.
    pub(crate) fn bind_collated(&mut self, columns: &dyn Columns) -> Result<Kind, FerrousDBError> {
        let Scalar::Collate(inner, _) = self else {
            return self.bind(columns);
        };
        let kind = inner.bind(columns)?;
        needs("COLLATE", inner, kind, TEXT)?;
        Ok(kind)
    }

    /// The collation it is compared or sorted with, if it has one.
    pub(crate) fn collation(&self) -> Option<Collation> {
        match self {
            Scalar::Collate(_, collation) => Some(*collation),
            _ => None,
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
                    FerrousDBError::Evaluation(format!(
                        "-({}) does not fit an INTEGER",
                        shown(&value)
                    ))
                })?)),
                None => None,
            },
            Scalar::Unary(unary, inner) => match (unary, inner.eval(row)?) {
                (Unary::Complement, Some(value)) => match value.as_ref() {
                    DataType::Integer(number) => Some(Cow::Owned(DataType::Integer(!number))),
                    _ => {
                        let value = shown(&value);
                        return Err(FerrousDBError::Evaluation(format!("~{value} has no value")));
                    }
                },
                (_, value) => value,
            },
            Scalar::Collate(inner, _) => inner.eval(row)?,
            Scalar::Chain(first, links) => {
                let mut result = first.eval(row)?;
                for (operator, right) in links {
                    result = match (result, right.eval(row)?) {
                        (Some(left), Some(right)) => operator.apply(&left, &right)?.map(Cow::Owned),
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
    pub(crate) fn write(&self, text: &mut String, sql_name: &dyn Writer) {
        match self {
            Scalar::Column(column) => text.push_str(&sql_name.column(column)),
            Scalar::Value(value) => value.write_sql(text),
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
            Scalar::Unary(unary, inner) => {
                text.push_str(unary.symbol());
                // `~~` is another operator, and brackets would make it deeper.
                if *unary == Unary::Complement
                    && matches!(**inner, Scalar::Unary(Unary::Complement, _))
                {
                    text.push(' ');
                }
                let grouped = matches!(**inner, Scalar::Chain(..));
                inner.write_grouped(text, sql_name, grouped);
            }
            Scalar::Collate(inner, collation) => {
                // A sign is applied after it, and two of them one after the
                // other are not read.
                let grouped = match &**inner {
                    Scalar::Value(value) => value.get_value().starts_with('-'),
                    inner => matches!(
                        inner,
                        Scalar::Chain(..)
                            | Scalar::Negative(_)
                            | Scalar::Unary(..)
                            | Scalar::Collate(..)
                    ),
                };
                inner.write_grouped(text, sql_name, grouped);
                text.push_str(" COLLATE ");
                text.push_str(collation.name());
            }
            Scalar::Chain(first, links) => {
                let level = chain_level(links);
                // Those of a higher level need no brackets: they are applied
                // first.
                let grouped = |operand: &Scalar| match operand {
                    Scalar::Chain(_, links) => chain_level(links) <= level,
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
            Scalar::Call(function, _) if function.is_bare() => text.push_str(function.name()),
            Scalar::Call(function, arguments) => {
                text.push_str(function.name());
                text.push('(');
                for (position, argument) in arguments.iter().enumerate() {
                    if position > 0 {
                        text.push_str(", ");
                    }
                    // What is between commas needs no brackets.
                    match argument {
                        Scalar::Condition(condition) => condition.write(text, sql_name),
                        argument => argument.write(text, sql_name),
                    }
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

    fn write_grouped(&self, text: &mut String, sql_name: &dyn Writer, grouped: bool) {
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
        self.write(&mut text, &|column: &Column| {
            condition::sql_column(column, false)
        });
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
            Scalar::Negative(inner)
            | Scalar::Unary(_, inner)
            | Scalar::Cast(inner, _)
            | Scalar::Collate(inner, _) => inner.visit(visit),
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
                if let Some(filter) = aggregate.filter() {
                    filter.visit(visit);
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
            Scalar::Negative(inner)
            | Scalar::Unary(_, inner)
            | Scalar::Cast(inner, _)
            | Scalar::Collate(inner, _) => inner.change(change),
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
            Scalar::Aggregate(aggregate) => {
                if let Some(on) = aggregate.on_mut() {
                    on.change(change)?;
                }
                if let Some(filter) = aggregate.filter_mut() {
                    filter.change(change)?;
                }
                Ok(())
            }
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
            Scalar::Unary(_, inner) | Scalar::Collate(inner, _) => inner.never_fails(),
            Scalar::Chain(first, links) => {
                let operators = links.iter().all(|(operator, operand)| match operand {
                    // What a whole number is divided by, other than zero, leaves
                    // one that fits. Only the smallest divided by -1 does not.
                    Scalar::Value(DataType::Integer(by)) => match operator {
                        Operator::Divide => !matches!(by, 0 | -1),
                        Operator::Remainder => *by != 0,
                        _ => operator.never_fails(),
                    },
                    _ => operator.never_fails(),
                });
                let operands = links.iter().map(|(_, operand)| operand);
                operators && first.never_fails() && operands.into_iter().all(Scalar::never_fails)
            }
            // A number may not fit, a text may not be a number.
            Scalar::Negative(_) | Scalar::Cast(..) => false,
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
        self.write(&mut text, &|column: &Column| {
            condition::sql_column(column, true)
        });
        // With only the quotes that it needs, if that is read as the same.
        let mut short = String::new();
        self.write(&mut short, &|column: &Column| {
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
        let again = || Scalar::read_again(text);
        known::scalar(text, again).unwrap_or_else(again)
    }

    /// Reads it from its text, whether or not it was read before.
    pub(crate) fn read_again(text: &str) -> Result<Scalar, FerrousDBError> {
        let by_the_parser = || Scalar::read_by_the_parser(text, true);
        let Some(scalar) = quick::scalar(text, true) else {
            return by_the_parser();
        };
        debug_assert_eq!(Some(&scalar), by_the_parser().ok().as_ref(), "{text}");
        Ok(scalar)
    }

    pub(crate) fn read_by_the_parser(text: &str, groups: bool) -> Result<Scalar, FerrousDBError> {
        Scalar::read_with(text, &AsWritten { groups })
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

    fn write(&self, text: &mut String, sql_name: &dyn Writer) {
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

/// The level of the operators of a chain, which are all of one.
fn chain_level(links: &[(Operator, Scalar)]) -> u8 {
    links
        .iter()
        .map(|(operator, _)| operator.level())
        .max()
        .unwrap_or(3)
}

/// The opposite of `scalar`, which is a value if that one is.
pub(crate) fn negative(scalar: Scalar) -> Result<Scalar, FerrousDBError> {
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
            "Unsupported expression, use values, columns, the operators + - * / % || & | << >> ~ \
             -> ->>, CASE, CAST and the functions of docs/sql.md:"
        }
    };
    parse_error(format!("{what} {}", cut(&expr.to_string())))
}

fn parse_error(message: impl Into<String>) -> FerrousDBError {
    FerrousDBError::ParseError(message.into())
}
