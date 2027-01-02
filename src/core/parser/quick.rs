//! Reading the expressions and the small statements that most SQL is made of,
//! in one pass over the text.
//!
//! The parser makes tokens of a text and a syntax tree of the tokens, and the
//! engine makes its own tree of that one. For `SELECT 1` the first two steps
//! alone take several times what SQLite takes for the whole statement. What is
//! here makes the engine's tree at once.
//!
//! It knows little, and says so: each function gives `None` for what it does
//! not know for certain, and the parser then reads the text, as it does for
//! all that is wrong, so that there is one place where errors are made. What it
//! does give is what the parser would: where the library is built with debug
//! assertions each text is read both ways and compared, so every test of the
//! engine is also a test of this.
//!
//! How tightly operators hold is as in [`super::dialect`].

use sqlparser::keywords::ALL_KEYWORDS;

use super::sql_parser::number;
use crate::core::{
    aggregate::{is_aggregate, Aggregate},
    condition::{Comparison, Condition},
    names,
    no_table::NoTable,
    row::DataType,
    scalar::{negative, Case, Column, Function, Operator, Scalar, Unary},
    table::canonical_type,
};

/// The longest text that is read here. One of this size has fewer operators in
/// a row than the limit of [`super::limits`], which this does not count.
const MOST_BYTES: usize = 16 * 1024;

/// How many expressions can be one inside the other, which are read by
/// recursion. The parser stops at 50.
const MOST_LEVELS: usize = 20;

/// How tightly each operator holds what is beside it.
const OR: u8 = 5;
const AND: u8 = 10;
const NOT: u8 = 15;
const IS: u8 = 17;
const COMPARISON: u8 = 20;
const SUM: u8 = 30;
const PRODUCT: u8 = 40;

/// Keywords of the parser that are a name where a value can be, as it reads
/// them, and that tables have columns of.
const NAMES: [&str; 14] = [
    "DATA", "DATE", "DAY", "ID", "KEY", "LEVEL", "MONTH", "NAME", "STATUS", "TEXT", "TYPE",
    "VALUE", "VERSION", "YEAR",
];

/// Functions whose names are those of types. With a word after it, such as
/// `CHAR(1) a`, one is the start of a value of that type for the parser.
const TYPE_FUNCTIONS: [&str; 5] = ["CHAR", "DATE", "DATETIME", "JSON", "TIME"];

/// The types that `CAST` is read with, of those that are one word.
const TYPES: [&str; 3] = ["INTEGER", "TEXT", "REAL"];

/// Reads all of `text` as an expression. Aggregates are read only for
/// `groups`.
pub(crate) fn scalar(text: &str, groups: bool) -> Option<Scalar> {
    whole(text, groups).map(Read::into_scalar)
}

/// Reads all of `text` as a condition.
pub(crate) fn condition(text: &str, groups: bool) -> Option<Condition> {
    whole(text, groups).map(Read::into_condition)
}

fn whole(text: &str, groups: bool) -> Option<Read> {
    let mut reader = Reader::new(text, &[])?;
    reader.names = true;
    reader.groups = groups;
    let read = reader.expression(0)?;
    reader.space();
    reader.is_at_end().then_some(read)
}

/// Reads `sql` as a `SELECT` of values, with nothing but a `WHERE` besides,
/// and with `values` in the place of its parameters.
pub(crate) fn no_table(sql: &str, values: &[Option<DataType>]) -> Option<NoTable> {
    let mut reader = Reader::new(sql, values)?;
    if !reader.take("SELECT") {
        return None;
    }
    let is_all = reader.take("ALL");
    // There is one row, which is equal to no other.
    if reader.take("DISTINCT") && is_all {
        return None;
    }
    reader.groups = true;
    let mut items = Vec::with_capacity(1);
    let has_filter = loop {
        let scalar = reader.expression(0)?.into_scalar();
        let (alias, next) = reader.alias()?;
        items.push((scalar, alias));
        match next {
            After::Item => {}
            After::Where => break true,
            After::End => break false,
        }
    };
    let filter = match has_filter {
        true => {
            reader.groups = false;
            let filter = reader.expression(0)?.into_condition();
            reader.ends_statement().then_some(())?;
            Some(filter)
        }
        false => None,
    };
    // Too many values, or too few, are told of by the parser.
    (reader.taken == values.len()).then_some(NoTable {
        items,
        filter,
        is_grouped: reader.found_aggregate,
        is_volatile: reader.found_volatile,
    })
}

/// What is after an item of a `SELECT`.
enum After {
    Item,
    Where,
    End,
}

/// What was read: as in the tree of the parser, there is a difference between
/// a condition and a value, and between one in brackets and one without.
enum Read {
    Scalar(Scalar, Written),
    Condition(Condition, Written),
}

#[derive(Clone, Copy, PartialEq)]
enum Written {
    Open,
    InBrackets,
}

impl Read {
    fn value(value: DataType) -> Read {
        Read::Scalar(Scalar::Value(value), Written::Open)
    }

    fn open(scalar: Scalar) -> Read {
        Read::Scalar(scalar, Written::Open)
    }

    fn test(condition: Condition) -> Read {
        Read::Condition(condition, Written::Open)
    }

    fn in_brackets(self) -> Read {
        match self {
            Read::Scalar(scalar, _) => Read::Scalar(scalar, Written::InBrackets),
            Read::Condition(condition, _) => Read::Condition(condition, Written::InBrackets),
        }
    }

    /// As [`Scalar::from_expr`].
    fn into_scalar(self) -> Scalar {
        match self {
            Read::Scalar(scalar, _) => scalar,
            Read::Condition(condition, _) => Scalar::Condition(condition.into()),
        }
    }

    /// As [`Scalar::operand`], which takes a condition only in brackets.
    fn into_operand(self) -> Option<Scalar> {
        match self {
            Read::Condition(_, Written::Open) => None,
            read => Some(read.into_scalar()),
        }
    }

    /// As [`Condition::from_expr`].
    fn into_condition(self) -> Condition {
        match self {
            Read::Scalar(scalar, _) => Condition::Test(scalar),
            Read::Condition(condition, _) => condition,
        }
    }
}

/// What is between two operands.
#[derive(Clone, Copy)]
enum Infix {
    Or,
    And,
    Is,
    In { negated: bool },
    Between { negated: bool },
    Compare(Comparison),
    Apply(Operator),
}

struct Reader<'a> {
    text: &'a str,
    bytes: &'a [u8],
    /// Where what was not read yet begins.
    at: usize,
    /// How many expressions are being read, one inside the other.
    level: usize,
    /// Whether there can be names of columns.
    names: bool,
    /// Whether there can be aggregates.
    groups: bool,
    /// Those of the parameters, and how many were taken.
    values: &'a [Option<DataType>],
    taken: usize,
    found_aggregate: bool,
    found_volatile: bool,
    /// One of [`TYPE_FUNCTIONS`].
    found_type: bool,
}

impl<'a> Reader<'a> {
    fn new(text: &'a str, values: &'a [Option<DataType>]) -> Option<Self> {
        (text.len() <= MOST_BYTES).then_some(Reader {
            text,
            bytes: text.as_bytes(),
            at: 0,
            level: 0,
            names: false,
            groups: false,
            values,
            taken: 0,
            found_aggregate: false,
            found_volatile: false,
            found_type: false,
        })
    }

    #[inline]
    fn byte(&self, at: usize) -> u8 {
        // No text that is read here has one that is zero.
        self.bytes.get(at).copied().unwrap_or(0)
    }

    #[inline]
    fn space(&mut self) {
        while matches!(self.byte(self.at), b' ' | b'\n' | b'\t' | b'\r') {
            self.at += 1;
        }
    }

    fn is_at_end(&self) -> bool {
        self.at == self.bytes.len()
    }

    /// Whether nothing else is in the statement, but what ends it.
    fn ends_statement(&mut self) -> bool {
        self.space();
        while self.byte(self.at) == b';' {
            self.at += 1;
            self.space();
        }
        self.is_at_end()
    }

    /// Goes past `byte`, if it is the next.
    #[inline]
    fn goes_past(&mut self, byte: u8) -> bool {
        self.space();
        let is_it = self.byte(self.at) == byte;
        self.at += usize::from(is_it);
        is_it
    }

    /// The word that begins at `at`, if one does, and it is of letters that
    /// every dialect has in names. One that a quote follows may be the start
    /// of a text, as in `x'00'`.
    #[inline]
    fn word(&self, at: usize) -> Option<&'a str> {
        let is_start = |byte: u8| byte.is_ascii_alphabetic() || byte == b'_';
        if !is_start(self.byte(at)) {
            return None;
        }
        let mut end = at + 1;
        while is_start(self.byte(end)) || self.byte(end).is_ascii_digit() {
            end += 1;
        }
        let after = self.byte(end);
        let goes_on =
            !after.is_ascii() || matches!(after, b'\'' | b'"' | b'`' | b'@' | b'$' | b'#');
        (!goes_on).then(|| &self.text[at..end])
    }

    /// Goes past a word, if it is the next.
    fn take(&mut self, word: &str) -> bool {
        self.space();
        let is_it = self
            .word(self.at)
            .is_some_and(|next| next.eq_ignore_ascii_case(word));
        self.at += if is_it { word.len() } else { 0 };
        is_it
    }

    /// The name that an item of a `SELECT` is given, if it is given one, and
    /// what is after it.
    fn alias(&mut self) -> Option<(Option<String>, After)> {
        self.space();
        let alias = match self.byte(self.at) {
            b',' | b';' | 0 => None,
            _ => {
                let word = self.word(self.at)?;
                if word.eq_ignore_ascii_case("WHERE") {
                    self.at += word.len();
                    return Some((None, After::Where));
                }
                if word.eq_ignore_ascii_case("AS") {
                    self.at += word.len();
                    self.space();
                    // Here any word is a name.
                    let word = self.word(self.at)?;
                    self.at += word.len();
                    Some(word)
                } else {
                    if is_keyword(word) || names::is_operator(word) || self.found_type {
                        return None;
                    }
                    self.at += word.len();
                    Some(word)
                }
            }
        };
        let after = if self.goes_past(b',') {
            After::Item
        } else if self.take("WHERE") {
            After::Where
        } else {
            self.ends_statement().then_some(After::End)?
        };
        Some((alias.map(str::to_string), after))
    }

    /// Reads an expression up to an operator that holds no tighter than
    /// `above`.
    fn expression(&mut self, above: u8) -> Option<Read> {
        if self.level == MOST_LEVELS {
            return None;
        }
        self.level += 1;
        let mut left = self.start()?;
        while let Some((infix, holds, end)) = self.infix()? {
            if holds <= above {
                break;
            }
            self.at = end;
            left = self.apply(left, infix, holds)?;
        }
        self.level -= 1;
        Some(left)
    }

    /// The operator that is next, if one is, how tightly it holds and where it
    /// ends. What is no operator is for who asked to look at.
    #[inline]
    #[allow(clippy::type_complexity)]
    fn infix(&mut self) -> Option<Option<(Infix, u8, usize)>> {
        self.space();
        let at = self.at;
        let next = self.byte(at + 1);
        let (infix, holds, length) = match self.byte(at) {
            0 | b')' | b',' | b';' => return Some(None),
            b'+' => (Infix::Apply(Operator::Add), SUM, 1),
            b'-' if next != b'-' && next != b'>' => (Infix::Apply(Operator::Subtract), SUM, 1),
            b'*' => (Infix::Apply(Operator::Multiply), PRODUCT, 1),
            b'/' if next != b'*' && next != b'/' => (Infix::Apply(Operator::Divide), PRODUCT, 1),
            b'%' => (Infix::Apply(Operator::Remainder), PRODUCT, 1),
            b'|' if next == b'|' && self.byte(at + 2) != b'/' => {
                (Infix::Apply(Operator::Concatenate), PRODUCT, 2)
            }
            b'=' if next != b'>' && next != b'=' => (Infix::Compare(Comparison::Eq), COMPARISON, 1),
            b'!' if next == b'=' => (Infix::Compare(Comparison::NotEq), COMPARISON, 2),
            b'<' if next == b'>' => (Infix::Compare(Comparison::NotEq), COMPARISON, 2),
            b'<' if next == b'=' && self.byte(at + 2) != b'>' => {
                (Infix::Compare(Comparison::LtEq), COMPARISON, 2)
            }
            b'<' if !matches!(next, b'=' | b'@' | b'<') => {
                (Infix::Compare(Comparison::Lt), COMPARISON, 1)
            }
            b'>' if next == b'=' => (Infix::Compare(Comparison::GtEq), COMPARISON, 2),
            b'>' if next != b'>' => (Infix::Compare(Comparison::Gt), COMPARISON, 1),
            b'a'..=b'z' | b'A'..=b'Z' => return Some(self.infix_word()),
            _ => return None,
        };
        Some(Some((infix, holds, at + length)))
    }

    fn infix_word(&self) -> Option<(Infix, u8, usize)> {
        let word = self.word(self.at)?;
        let end = self.at + word.len();
        let is = |one: &str| word.eq_ignore_ascii_case(one);
        let of = |word: &str, negated: bool, end: usize| {
            let is = |one: &str| word.eq_ignore_ascii_case(one);
            if is("IN") {
                Some((Infix::In { negated }, COMPARISON, end))
            } else if is("BETWEEN") {
                Some((Infix::Between { negated }, COMPARISON, end))
            } else {
                None
            }
        };
        match word.len() {
            2 if is("OR") => Some((Infix::Or, OR, end)),
            2 if is("IS") => Some((Infix::Is, IS, end)),
            3 if is("AND") => Some((Infix::And, AND, end)),
            3 if is("NOT") => {
                let mut ahead = end;
                while matches!(self.byte(ahead), b' ' | b'\n' | b'\t' | b'\r') {
                    ahead += 1;
                }
                let word = self.word(ahead)?;
                of(word, true, ahead + word.len())
            }
            2 | 7 => of(word, false, end),
            _ => None,
        }
    }

    /// Reads what is on the right of an operator and applies it.
    fn apply(&mut self, left: Read, infix: Infix, holds: u8) -> Option<Read> {
        Some(match infix {
            Infix::Apply(operator) => {
                let right = self.expression(holds)?.into_operand()?;
                Read::open(match left {
                    // One of the same level goes on the chain it is beside.
                    Read::Scalar(Scalar::Chain(first, mut links), Written::Open)
                        if links
                            .last()
                            .is_some_and(|(last, _)| last.level() == operator.level()) =>
                    {
                        links.push((operator, right));
                        Scalar::Chain(first, links)
                    }
                    left => Scalar::Chain(left.into_operand()?.into(), vec![(operator, right)]),
                })
            }
            Infix::Compare(comparison) => {
                let left = left.into_operand()?;
                let right = self.expression(holds)?.into_operand()?;
                Read::test(Condition::Compare(left, comparison, right))
            }
            Infix::And => {
                let right = self.expression(holds)?.into_condition();
                Read::test(match left {
                    Read::Condition(Condition::And(mut parts), Written::Open) => {
                        parts.push(right);
                        Condition::And(parts)
                    }
                    left => Condition::And(vec![left.into_condition(), right]),
                })
            }
            Infix::Or => {
                let right = self.expression(holds)?.into_condition();
                Read::test(match left {
                    Read::Condition(Condition::Or(mut parts), Written::Open) => {
                        parts.push(right);
                        Condition::Or(parts)
                    }
                    left => Condition::Or(vec![left.into_condition(), right]),
                })
            }
            Infix::Is => {
                let negated = self.take("NOT");
                if !self.take("NULL") {
                    return None;
                }
                let operand = left.into_operand()?;
                Read::test(Condition::IsNull { operand, negated })
            }
            Infix::Between { negated } => {
                let operand = left.into_operand()?;
                let low = self.expression(holds)?.into_operand()?;
                if !self.take("AND") {
                    return None;
                }
                let high = self.expression(holds)?.into_operand()?;
                Read::test(Condition::Between {
                    operand,
                    low,
                    high,
                    negated,
                })
            }
            Infix::In { negated } => {
                let operand = left.into_operand()?;
                if !self.goes_past(b'(') {
                    return None;
                }
                let list = self.list()?;
                Read::test(Condition::In {
                    operand,
                    list: list.into(),
                    negated,
                })
            }
        })
    }

    /// Reads expressions with commas between them, up to the bracket that
    /// closes them. There is at least one.
    fn list(&mut self) -> Option<Vec<Scalar>> {
        let mut list = Vec::with_capacity(1);
        loop {
            list.push(self.expression(0)?.into_scalar());
            if self.goes_past(b')') {
                return Some(list);
            }
            if !self.goes_past(b',') {
                return None;
            }
        }
    }

    /// Reads what an expression begins with: a value, a name, a call, or what
    /// an operator before it is applied to.
    fn start(&mut self) -> Option<Read> {
        self.space();
        let next = self.byte(self.at + 1);
        Some(match self.byte(self.at) {
            b'0'..=b'9' | b'.' => {
                let digits = self.digits()?;
                Read::value(number(digits)?)
            }
            b'\'' => Read::value(DataType::Text(self.string()?)),
            b'(' => {
                self.at += 1;
                let inside = self.expression(0)?;
                if !self.goes_past(b')') {
                    return None;
                }
                inside.in_brackets()
            }
            b'-' if next != b'-' && next != b'>' => {
                self.at += 1;
                self.space();
                match self.byte(self.at) {
                    // The sign is part of the number, and of the smallest one
                    // there is no opposite.
                    b'0'..=b'9' | b'.' => {
                        let digits = self.digits()?;
                        Read::value(match self.byte(self.at - digits.len() - 1) {
                            b'-' => number(&self.text[self.at - digits.len() - 1..self.at])?,
                            _ => number(&format!("-{digits}"))?,
                        })
                    }
                    // Nor is there a number whose sign is that of a parameter.
                    b'?' => return None,
                    _ => {
                        let inner = self.expression(PRODUCT)?.into_operand()?;
                        Read::open(negative(inner).ok()?)
                    }
                }
            }
            b'+' => {
                self.at += 1;
                let inner = self.expression(PRODUCT)?.into_operand()?;
                Read::open(Scalar::Unary(Unary::Plus, inner.into()))
            }
            b'?' if !next.is_ascii_alphanumeric() && next != b'?' => {
                self.at += 1;
                let value = self.values.get(self.taken)?;
                self.taken += 1;
                match value {
                    None => Read::open(Scalar::Null),
                    // Some bytes are marks: see [`crate::core::params::Marks`].
                    Some(DataType::Blob(_)) => return None,
                    Some(value) => Read::value(value.clone()),
                }
            }
            _ => {
                let word = self.word(self.at)?;
                self.at += word.len();
                self.start_word(word)?
            }
        })
    }

    /// The digits of a number, which begins at the next byte.
    fn digits(&mut self) -> Option<&'a str> {
        let start = self.at;
        let mut end = start;
        while self.byte(end).is_ascii_digit() {
            end += 1;
        }
        if self.byte(end) == b'.' {
            end += 1;
            while self.byte(end).is_ascii_digit() {
                end += 1;
            }
            if end == start + 1 {
                return None;
            }
        }
        // What is stuck to it may make another thing of it, as in `0x10` and
        // `1e5`.
        let after = self.byte(end);
        if after.is_ascii_alphanumeric()
            || !after.is_ascii()
            || matches!(
                after,
                b'_' | b'.' | b'\'' | b'"' | b'`' | b'@' | b'$' | b'#'
            )
        {
            return None;
        }
        self.at = end;
        Some(&self.text[start..end])
    }

    /// A text in single quotes, which begins at the next byte.
    fn string(&mut self) -> Option<String> {
        let mut start = self.at + 1;
        let mut text = String::new();
        loop {
            let end = start + self.text[start..].find('\'')?;
            text.push_str(&self.text[start..end]);
            self.at = end + 1;
            // Two quotes are one of the text.
            if self.byte(self.at) != b'\'' {
                return Some(text);
            }
            text.push('\'');
            start = self.at + 1;
        }
    }

    /// What begins with `word`, which was read.
    fn start_word(&mut self, word: &'a str) -> Option<Read> {
        let is = |one: &str| word.eq_ignore_ascii_case(one);
        match word.len() {
            3 if is("NOT") => {
                let inner = self.expression(NOT)?.into_condition();
                return Some(Read::test(Condition::Not(inner.into())));
            }
            4 if is("NULL") => return Some(Read::open(Scalar::Null)),
            4 if is("TRUE") => return Some(Read::value(DataType::Boolean(true))),
            5 if is("FALSE") => return Some(Read::value(DataType::Boolean(false))),
            4 if is("CASE") => return self.case(),
            4 if is("CAST") => return self.cast(),
            _ => {}
        }
        self.space();
        if self.byte(self.at) == b'(' {
            self.at += 1;
            return self.call(word);
        }
        let is_name = self.names && (!is_keyword(word) || NAMES.iter().any(|name| is(name)));
        if is_name {
            // The parser has no such keyword, and the dialect does.
            return match names::is_operator(word) {
                true => None,
                false => self.column(word),
            };
        }
        let function = Function::named(word).filter(|function| function.is_bare())?;
        self.found_volatile = true;
        function.call(Vec::new()).ok().map(Read::open)
    }

    /// The column called `name`, or the one of the table `name` whose own name
    /// is next.
    fn column(&mut self, name: &'a str) -> Option<Read> {
        self.space();
        let mut column = Column::named(name);
        if self.byte(self.at) == b'.' {
            self.at += 1;
            let name = self.word(self.at)?;
            self.at += name.len();
            column.qualifier = Some(std::mem::replace(&mut column.name, name.to_string()));
            self.space();
        }
        // It has a third part, or is the name of a function.
        if matches!(self.byte(self.at), b'.' | b'(') {
            return None;
        }
        Some(Read::open(Scalar::Column(column)))
    }

    /// A call of the function `name`, whose bracket was read.
    fn call(&mut self, name: &str) -> Option<Read> {
        if is_aggregate(name) {
            return self.aggregate(name);
        }
        let function = Function::named(name).filter(|function| !function.is_bare())?;
        self.found_volatile |= function.may_be_volatile();
        self.found_type |= TYPE_FUNCTIONS
            .iter()
            .any(|one| name.eq_ignore_ascii_case(one));
        let arguments = match self.goes_past(b')') {
            true => Vec::new(),
            false => self.list()?,
        };
        function.call(arguments).ok().map(Read::open)
    }

    /// A call of the aggregate `name`, whose bracket was read, or of the
    /// function of values that has the same name.
    fn aggregate(&mut self, name: &str) -> Option<Read> {
        if self.goes_past(b'*') {
            let count = Aggregate::read(name, false, Vec::new())?;
            return (self.groups && self.goes_past(b')')).then(|| {
                self.found_aggregate = true;
                Read::open(Scalar::Aggregate(count))
            });
        }
        let is_all = self.take("ALL");
        let is_distinct = !is_all && self.take("DISTINCT");
        let had_one = self.found_aggregate;
        let arguments = self.list()?;
        if arguments.len() > 1 {
            // MAX and MIN of several values are of those values.
            if let Some(function) = Function::named(name) {
                if is_all || is_distinct {
                    return None;
                }
                return function.call(arguments).ok().map(Read::open);
            }
        }
        // There is none inside another.
        if !self.groups || (self.found_aggregate && !had_one) {
            return None;
        }
        if had_one && arguments.iter().any(Scalar::has_aggregate) {
            return None;
        }
        self.found_aggregate = true;
        let aggregate = Aggregate::read(name, is_distinct, arguments)?;
        Some(Read::open(Scalar::Aggregate(aggregate)))
    }

    /// `CASE`, which was read, up to its `END`.
    fn case(&mut self) -> Option<Read> {
        let mut operand = None;
        if !self.take("WHEN") {
            operand = Some(Box::new(self.expression(0)?.into_scalar()));
            self.take("WHEN").then_some(())?;
        }
        let mut branches = Vec::with_capacity(1);
        loop {
            let when = self.expression(0)?.into_scalar();
            self.take("THEN").then_some(())?;
            branches.push((when, self.expression(0)?.into_scalar()));
            if !self.take("WHEN") {
                break;
            }
        }
        let mut otherwise = None;
        if self.take("ELSE") {
            otherwise = Some(Box::new(self.expression(0)?.into_scalar()));
        }
        self.take("END").then_some(())?;
        Some(Read::open(Scalar::Case(Case {
            operand,
            branches,
            otherwise,
        })))
    }

    /// `CAST`, which was read, up to the bracket that closes it.
    fn cast(&mut self) -> Option<Read> {
        self.goes_past(b'(').then_some(())?;
        let inner = self.expression(0)?.into_scalar();
        self.take("AS").then_some(())?;
        self.space();
        let word = self.word(self.at)?;
        self.at += word.len();
        let written = TYPES.iter().find(|one| word.eq_ignore_ascii_case(one))?;
        self.goes_past(b')').then_some(())?;
        let to = canonical_type(written)?;
        Some(Read::open(Scalar::Cast(inner.into(), to)))
    }
}

/// Whether a word in ASCII is a keyword of the parser.
fn is_keyword(word: &str) -> bool {
    // The longest there is has fewer letters than this.
    let mut capitals = [0u8; 40];
    let Some(capitals) = capitals.get_mut(..word.len()) else {
        return false;
    };
    capitals.copy_from_slice(word.as_bytes());
    capitals.make_ascii_uppercase();
    ALL_KEYWORDS
        .binary_search_by(|keyword| keyword.as_bytes().cmp(capitals))
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        db::FerrousDB,
        parser::{command::SQLCommand, sql_parser::parse_sql_with},
    };

    /// How many texts there were, and how many of them were read here, as each
    /// of the things that are read.
    #[derive(Default, Debug)]
    struct Known {
        texts: usize,
        selects: usize,
        scalars: usize,
        conditions: usize,
    }

    impl Known {
        /// Fails if anything that is here gives for `text` is not what the
        /// parser gives, or if the parser gives nothing.
        fn check(&mut self, text: &str) {
            self.texts += 1;
            self.check_select(&format!("SELECT {text}"));
            for groups in [false, true] {
                if let Some(read) = scalar(text, groups) {
                    self.scalars += 1;
                    let parser = Scalar::read_by_the_parser(text, groups);
                    assert_eq!(Some(read), parser.ok(), "{text:?}, groups: {groups}");
                }
                if let Some(read) = condition(text, groups) {
                    self.conditions += 1;
                    let parser = Condition::read_by_the_parser(text, groups);
                    assert_eq!(Some(read), parser.ok(), "{text:?}, groups: {groups}");
                }
            }
        }

        /// The same for a whole statement, and for the rows that it gives.
        fn check_select(&mut self, sql: &str) {
            let given = [
                Some(DataType::Integer(-7)),
                None,
                Some(DataType::Text("it's ?".into())),
                Some(DataType::Boolean(true)),
                Some("2.50".parse().unwrap()),
                Some(DataType::Blob([0, 1].into())),
            ];
            // As many values as it may take, the same from the other end, and
            // one, which are too many or too few for some.
            let marks = sql.matches('?').count().min(given.len());
            for values in [&given[..marks], &given[given.len() - marks..], &given[..1]] {
                let Some(read) = no_table(sql, values) else {
                    continue;
                };
                self.selects += 1;
                read.check(sql, values);
                let is_volatile = read.is_volatile;
                let rows = match read.run() {
                    Some(rows) => rows.unwrap(),
                    // It fails, which is told by what runs all the others.
                    None => continue,
                };
                let Ok(SQLCommand::SelectFrom(select)) = parse_sql_with(sql, values) else {
                    panic!("{sql:?}");
                };
                let parser = FerrousDB::in_memory().select(&select);
                let parser = parser.unwrap_or_else(|err| panic!("{sql:?}: {err}"));
                assert_eq!(rows.columns, parser.columns, "{sql:?}");
                if !is_volatile {
                    assert_eq!(rows.rows, parser.rows, "{sql:?}");
                }
            }
        }
    }

    /// SplitMix64, as in the tests of `tests/`.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, limit: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((z ^ (z >> 31)) % limit as u64) as usize
        }

        fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
            of[self.below(of.len())]
        }
    }

    fn from_env(name: &str, default: u64) -> u64 {
        let text = std::env::var(name).ok();
        text.map_or(default, |text| text.parse().unwrap())
    }

    #[rustfmt::skip]
    const OPERANDS: &[&str] = &[
        "0", "1", "42", "007", "1.5", ".5", "5.", "1e3", "1E-2", "1.5e+2", "0x1F", "1_000",
        "9223372036854775807", "9223372036854775808", "99999999999999999999", "1e400",
        "0.1234567890123456789", "'a'", "''", "'it''s'", "'a -- b'", "'/* c */'",
        "'\u{e9}\u{1F600}'", "'a\nb'", "'\0'", "'\\'", "x'00ff'", "X'0g'", "E'a\\n'", "N'a'",
        "U&'\\0041'", "B'01'", "$$a$$", "NULL", "null", "TRUE", "False", "CURRENT_TIMESTAMP",
        "current_date", "a", "t.a", "main.t.a", "id", "Name", "\"a b\"", "\"A\"", "`a`", "[a]",
        "\"a\".\"b\"", "t.\"a\"", "\u{e9}", "a\u{e9}", "_x1", "a$b", "#a", "@a", "$1", ":a", "?",
        "?", "?1", "?2", "??", "*", "t.*", "rowid", "rownum", "DATE '2020-01-01'",
        "INTERVAL '1' DAY", "(SELECT 1)", "EXISTS (SELECT 1)", "ARRAY[1]", "{'a': 1}", "(1, 2)",
        "()", "(NULL)",
    ];

    #[rustfmt::skip]
    const INFIX: &[&str] = &[
        "+", "-", "*", "/", "%", "||", "|", "&", "<<", ">>", "=", "==", "!=", "<>", "<", "<=",
        ">", ">=", "<=>", "AND", "and", "OR", "XOR", "IS", "IS NOT", "IS DISTINCT FROM", "LIKE",
        "NOT LIKE", "ILIKE", "GLOB", "REGEXP", "MATCH", "IN", "NOT IN", "BETWEEN", "NOT BETWEEN",
        "COLLATE", "DIV", "->", "->>", "::", "^", "//", "**", ":=", "@>", "~", "!~", "&&", ",",
        "AT TIME ZONE", "OVERLAPS", "ESCAPE", "AS", ".", ";", "--", "/**/", "\u{a0}", "\u{b}",
    ];

    #[rustfmt::skip]
    const PREFIX: &[&str] = &[
        "-", "- ", "+", "~", "NOT ", "not ", "!", "- -", "--", "-(", "@", "PRIOR ", "DISTINCT ",
        "ALL ", "CAST", "BINARY ",
    ];

    #[rustfmt::skip]
    const POSTFIX: &[&str] = &[
        " IS NULL", " IS NOT NULL", " ISNULL", " NOTNULL", " NOT NULL", " IS TRUE", " IS NOT 1",
        " COLLATE NOCASE", "::INT", " AS x", " x", " AS \"x y\"", " AS 'x'", " AS from", " from",
        " FROM t", " WHERE 1 = 1", " WHERE COUNT(*) = 1", " GROUP BY 1", " HAVING 1", " LIMIT 1",
        " ORDER BY 1", " UNION SELECT 1", ";", ";;", "; SELECT 1", " -- c", " /* c */", "[1]",
        " FILTER (WHERE 1 = 1)", " OVER ()", "!",
    ];

    #[rustfmt::skip]
    const TYPE_NAMES: &[&str] = &[
        "INTEGER", "integer", "TEXT", "REAL", "INT", "BLOB", "BOOLEAN", "VARCHAR(3)", "SIGNED",
        "DOUBLE PRECISION", "INTEGER(3)", "NUMERIC", "foo", "TEXT[]",
    ];

    #[rustfmt::skip]
    const FUNCTIONS: &[&str] = &[
        "LOWER", "UPPER", "LENGTH", "TRIM", "LTRIM", "RTRIM", "SUBSTR", "SUBSTRING", "REPLACE",
        "INSTR", "CHAR", "UNICODE", "QUOTE", "CONCAT", "CONCAT_WS", "PRINTF", "FORMAT", "ABS",
        "ROUND", "SIGN", "CEIL", "CEILING", "FLOOR", "SQRT", "POWER", "POW", "MOD", "MAX", "MIN",
        "COALESCE", "IFNULL", "NULLIF", "IIF", "IF", "TYPEOF", "HEX", "RANDOMBLOB", "RANDOM",
        "CURRENT_TIMESTAMP", "CURRENT_DATE", "CURRENT_TIME", "NOW", "DATE", "TIME", "DATETIME",
        "STRFTIME", "JULIANDAY", "UNIXEPOCH", "JSON", "JSON_OBJECT", "JSON_ARRAY",
        "JSON_ARRAY_LENGTH", "JSON_VALID", "JSON_TYPE", "JSON_EXTRACT", "FTS_MATCH", "VEC",
        "VEC_DIMS", "COUNT", "SUM", "AVG", "TOTAL", "GROUP_CONCAT", "STRING_AGG", "count", "Max",
        "EXTRACT", "POSITION", "LEFT", "ROW_NUMBER", "nothing", "t.f", "\"max\"",
    ];

    /// A text made as SQL is, or nearly.
    fn text(rng: &mut Rng, depth: usize) -> String {
        // Mostly what is read here, so that whole texts of it are made too.
        let common = [
            "1", "42", "1.5", "'a'", "NULL", "?", "a", "t.a", "COUNT(*)", "0",
        ];
        if depth == 0 {
            return match rng.below(3) {
                0 => rng.pick(OPERANDS).to_string(),
                _ => rng.pick(&common).to_string(),
            };
        }
        let next = depth - 1;
        let space =
            |rng: &mut Rng| rng.pick(&[" ", " ", " ", " ", " ", "", "\n", "  ", "\t", "/* c */"]);
        match rng.below(24) {
            0..=5 => rng.pick(&common).to_string(),
            6..=10 => {
                let common = [
                    "+", "-", "*", "/", "%", "||", "=", "<", ">=", "<>", "AND", "OR",
                ];
                let operator = match rng.below(4) {
                    0 => rng.pick(INFIX),
                    _ => rng.pick(&common),
                };
                let (left, right) = (text(rng, next), text(rng, next));
                let (before, after) = (space(rng), space(rng));
                format!("{left}{before}{operator}{after}{right}")
            }
            11 => format!("{}{}", rng.pick(PREFIX), text(rng, next)),
            12 | 13 => format!("{}{}", rng.pick(&["- ", "+ ", "NOT "]), text(rng, next)),
            14 => format!("{}{}", text(rng, next), rng.pick(POSTFIX)),
            15 | 16 => format!("({})", text(rng, next)),
            17 => {
                let to = rng.pick(TYPE_NAMES);
                format!("CAST({} AS {to})", text(rng, next))
            }
            18 => {
                let operand = match rng.below(2) {
                    0 => String::new(),
                    _ => text(rng, next),
                };
                let (when, then) = (text(rng, next), text(rng, next));
                let otherwise = match rng.below(2) {
                    0 => String::new(),
                    _ => format!("ELSE {}", text(rng, next)),
                };
                format!("CASE {operand} WHEN {when} THEN {then} {otherwise} END")
            }
            19 => {
                let word = rng.pick(&["BETWEEN", "NOT BETWEEN"]);
                let (one, low, high) = (text(rng, next), text(rng, next), text(rng, next));
                format!("{one} {word} {low} AND {high}")
            }
            20 => {
                let word = rng.pick(&["IN", "NOT IN"]);
                let (one, other) = (text(rng, next), text(rng, next));
                format!("{one} {word} ({other}, {})", text(rng, next))
            }
            _ => {
                let arguments: Vec<String> = (0..rng.below(4)).map(|_| text(rng, next)).collect();
                let arguments = arguments.join(", ");
                let (name, before) = (rng.pick(FUNCTIONS), rng.pick(&["", "", "", " "]));
                let first = rng.pick(&["", "", "", "DISTINCT ", "ALL ", "* "]);
                format!("{name}{before}({first}{arguments})")
            }
        }
    }

    /// `text` with something in it changed, by which it is often no SQL.
    fn broken(rng: &mut Rng, text: &str) -> String {
        const ODD: &str = "'\"`()[]{};,.?*-+/|&<>=!~@#$%^:\\ \n\0\u{a0}\u{2212}\u{e9}eExX0aN_";
        let odd: Vec<char> = ODD.chars().collect();
        let mut letters: Vec<char> = text.chars().collect();
        for _ in 0..1 + rng.below(3) {
            let at = rng.below(letters.len() + 1);
            match rng.below(4) {
                0 if at < letters.len() => {
                    letters.remove(at);
                }
                1 if at < letters.len() => {
                    let other = rng.below(letters.len());
                    letters.swap(at, other);
                }
                2 => letters = letters[..at].to_vec(),
                _ => letters.insert(at, odd[rng.below(odd.len())]),
            }
        }
        letters.into_iter().collect()
    }

    #[test]
    fn what_is_read_is_what_the_parser_reads_in_random_texts() {
        let seed = from_env("FERROUS_TEST_SEED", 7);
        let rounds = from_env("FERROUS_TEST_ROUNDS", 1) * 12_000;
        println!("seed {seed}");
        let (mut rng, mut known) = (Rng(seed), Known::default());
        for _ in 0..rounds {
            let depth = rng.below(5);
            let mut sql = text(&mut rng, depth);
            if rng.below(4) == 0 {
                sql = format!("{sql}, {} AS b", text(&mut rng, 1));
            }
            if rng.below(4) == 0 {
                sql = format!("{sql} WHERE {}", text(&mut rng, 2));
            }
            known.check(&sql);
            let sql = broken(&mut rng, &sql);
            known.check(&sql);
        }
        println!("{known:?}");
        // Most are of what is not read here, and the others are not few.
        let few = known.texts / 20;
        assert!(
            known.selects > few && known.scalars > few && known.conditions > few,
            "{known:?}"
        );
    }

    /// What stands beside what, with a space between and without one: each
    /// mark that begins as another one does, such as `<` and `<=>`.
    #[test]
    fn what_is_read_is_what_the_parser_reads_in_all_short_texts() {
        let mut known = Known::default();
        for left in ["1", "a", "'a'", "?", "(1)", "1.", "NULL", "COUNT(*)"] {
            for operator in INFIX {
                for right in OPERANDS.iter().chain(PREFIX) {
                    known.check(&format!("{left}{operator}{right}"));
                    known.check(&format!("{left} {operator} {right}"));
                }
            }
        }
        for one in OPERANDS {
            for before in PREFIX {
                known.check(&format!("{before}{one}"));
                known.check(&format!("{before} {one} + 1"));
            }
            for after in POSTFIX {
                known.check(&format!("{one}{after}"));
                known.check(&format!("1 + {one}{after}"));
            }
            for function in FUNCTIONS {
                known.check(&format!("{function}({one})"));
                known.check(&format!("{function}({one}, 1)"));
                known.check(&format!("{function}({one}, 'now', 1)"));
                known.check(&format!("{function}({one}) x"));
            }
            for to in TYPE_NAMES {
                known.check(&format!("CAST({one} AS {to})"));
            }
        }
        for function in FUNCTIONS {
            for before in ["", "- ", "1 + ", "1, ", "COUNT(*), "] {
                for after in POSTFIX {
                    for arguments in ["", "1", "'a'", "1, 2", "COUNT(*)"] {
                        known.check(&format!("{before}{function}({arguments}){after}"));
                    }
                }
            }
        }
        println!("{known:?}");
        assert!(known.selects > 2_000, "{known:?}");
    }

    #[test]
    fn a_keyword_is_a_name_where_it_is_one_for_the_parser() {
        #[rustfmt::skip]
        const PLACES: &[&str] = &[
            "{}", "{} = 1", "1 = {}", "{} + 1", "- {}", "{} AND 1 = 1", "{}.a", "t.{}", "t.{} = 1",
            "{}, 1", "1 {}", "1 {}, 2", "1 AS {}", "1 AS {}, 2", "1 {} 2", "1 {} (2)",
            "1 NOT {} 2", "{}(1)", "{} (1)", "{}()", "{}(*)", "{} 1", "{} 'a'", "{} a", "({})",
            "COUNT({})", "COUNT({} 1)", "CASE {} WHEN 1 THEN 2 END", "CASE WHEN {} THEN 2 END",
            "CASE WHEN 1 = 1 THEN 1 {} END", "1 {} WHERE 1 = 1", "1 WHERE {}", "CAST(1 AS {})",
            "1 IS {}", "1 IN ({})",
        ];
        let mut known = Known::default();
        let more = ["GLOB", "ISNULL", "NOTNULL", "x"];
        for word in ALL_KEYWORDS.iter().chain(FUNCTIONS).chain(&more) {
            for place in PLACES {
                known.check(&place.replace("{}", word));
            }
            known.check_select(&format!("{word} 1"));
            known.check_select(&format!("SELECT {word} 1, 2"));
        }
        println!("{known:?}");
        assert!(known.scalars > 2_000, "{known:?}");
    }

    #[test]
    fn long_and_deep_texts_are_read_as_by_the_parser() {
        let mut known = Known::default();
        for times in [1, 9, 18, 19, 20, 21, 49, 50, 51, 52, 200] {
            for (before, after) in [
                ("(", ")"),
                ("- ", ""),
                ("-(", ")"),
                ("+", ""),
                ("NOT ", ""),
                ("ABS(", ")"),
                ("MAX(", ")"),
                ("1 + (", ")"),
                ("1 IN (", ")"),
                ("CAST(", " AS TEXT)"),
                ("CASE WHEN 1 = 1 THEN ", " END"),
                ("CASE ", " WHEN 1 THEN 1 END"),
                ("1 BETWEEN 1 AND ", ""),
                ("1 = ", ""),
            ] {
                let (before, after) = (before.repeat(times), after.repeat(times));
                known.check(&format!("{before}1{after}"));
            }
        }
        // As long as it is read here, and longer.
        for operator in ["+", "*", "||", "=", " AND ", " OR ", ","] {
            for length in [MOST_BYTES - 64, MOST_BYTES + 64] {
                let times = length / (operator.len() + 1);
                known.check(&format!("1{}", format!("{operator}1").repeat(times)));
            }
        }
        known.check(&format!("'{}'", "a".repeat(MOST_BYTES)));
        println!("{known:?}");
        assert!(known.selects > 50, "{known:?}");
    }

    #[test]
    fn no_keyword_is_longer_than_what_is_looked_for() {
        assert!(ALL_KEYWORDS.iter().all(|keyword| keyword.len() < 40));
        assert!(is_keyword("Select") && is_keyword("NAME") && !is_keyword("price"));
        // What the dialect adds is no keyword.
        assert!(!is_keyword("GLOB"));
    }
}
