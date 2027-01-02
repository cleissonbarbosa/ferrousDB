//! The conditions of `WHERE` and `CHECK`: reading them from SQL and writing
//! them back, checking them against a table and testing rows.

use std::{borrow::Cow, cmp::Ordering, collections::HashMap};

use sqlparser::ast::{
    BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArgumentList, FunctionArguments,
    UnaryOperator, Value,
};
use sqlparser::tokenizer::Token;

use crate::core::{
    error_handling::FerrousDBError,
    known,
    like::{is_glob as is_glob_of, is_like},
    list::List,
    names,
    parser::{
        dialect::{is_written, GLOB},
        limits::{parse_within_limits, parser_error},
        quick,
    },
    row::{hex, Real, Slot},
    scalar::{
        self, AsWritten, Collation, Column, Columns, Kind, Names, Record, Scalar, Unqualified,
    },
};
use crate::DataType;

/// A condition that a row either satisfies or not.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Condition {
    Compare(Scalar, Comparison, Scalar),
    /// A BOOLEAN on its own, as in `WHERE active`.
    Test(Scalar),
    /// `operand IS NULL`, or `operand IS NOT NULL` when `negated`. A row has
    /// no value for a column that was left out when the row was inserted.
    IsNull {
        operand: Scalar,
        negated: bool,
    },
    /// `left IS right`: they are equal or both NULL. `IS NOT` when `negated`.
    /// It is never unknown. With `distinct` it is written `IS NOT DISTINCT
    /// FROM`, or `IS DISTINCT FROM` when `negated`.
    Is {
        left: Scalar,
        right: Scalar,
        negated: bool,
        distinct: bool,
    },
    /// `operand GLOB pattern`. It is negated with `NOT`.
    Glob {
        operand: Scalar,
        pattern: Scalar,
    },
    /// `LIKE`, or `ILIKE` when not of `case`.
    Like {
        operand: Scalar,
        pattern: Scalar,
        escape: Option<char>,
        case: bool,
        negated: bool,
    },
    In {
        operand: Scalar,
        list: List,
        negated: bool,
    },
    Between {
        operand: Scalar,
        low: Scalar,
        high: Scalar,
        negated: bool,
    },
    /// True when every part is true.
    And(Vec<Condition>),
    /// True when at least one part is true.
    Or(Vec<Condition>),
    Not(Box<Condition>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Comparison {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
}

impl Condition {
    /// Reads the text of a `WHERE` clause, such as
    /// `age >= 18 AND name != 'Bob'`, for use on rows with these columns.
    ///
    /// Fails if the text is not a condition this module supports, names a
    /// column there is not, or has an operator or a function that does not
    /// take values of the types it is given.
    pub(crate) fn parse(columns: &dyn Columns, text: &str) -> Result<Condition, FerrousDBError> {
        let mut condition = Condition::read(text, false)?;
        condition.bind(columns)?;
        Ok(condition)
    }

    /// The condition an already parsed expression stands for. It is not known
    /// which table it is for, so its columns and types are not checked.
    pub(crate) fn unqualified(expr: &Expr) -> Result<Condition, FerrousDBError> {
        Condition::from_expr(expr, &Unqualified)
    }

    /// Like [`Condition::unqualified`], with names that `names` knows.
    pub(crate) fn from_expr(expr: &Expr, names: &dyn Names) -> Result<Condition, FerrousDBError> {
        let operand = |expr| Scalar::operand(expr, names);
        match expr {
            Expr::Nested(inner) => Condition::from_expr(inner, names),
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                expr: inner,
            } => {
                let inner = Condition::from_expr(inner, names)?;
                Ok(Condition::Not(Box::new(inner)))
            }
            Expr::BinaryOp {
                op: op @ (BinaryOperator::And | BinaryOperator::Or),
                ..
            } => {
                let parts = chain_operands(expr, op)
                    .into_iter()
                    .map(|part| Condition::from_expr(part, names))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(match op {
                    BinaryOperator::And => Condition::And(parts),
                    _ => Condition::Or(parts),
                })
            }
            Expr::BinaryOp { left, op, right } if Comparison::from_operator(op).is_some() => {
                let comparison = Comparison::from_operator(op).ok_or_else(|| unsupported(expr))?;
                let (left, right) = (operand(left)?, operand(right)?);
                Ok(Condition::Compare(left, comparison, right))
            }
            Expr::IsNull(inner) | Expr::IsNotNull(inner) => Ok(Condition::IsNull {
                operand: operand(inner)?,
                negated: matches!(expr, Expr::IsNotNull(_)),
            }),
            Expr::BinaryOp {
                left,
                op: BinaryOperator::Custom(written),
                right,
            } if is_is(written) => {
                let negated = written == is_written(true);
                Ok(match (operand(left)?, operand(right)?) {
                    // As it is written, and as `a IS ?` is read with NULL.
                    (operand, Scalar::Null) => Condition::IsNull { operand, negated },
                    (left, right) => Condition::Is {
                        left,
                        right,
                        negated,
                        distinct: false,
                    },
                })
            }
            Expr::IsNotDistinctFrom(left, right) | Expr::IsDistinctFrom(left, right) => {
                Ok(Condition::Is {
                    left: operand(left)?,
                    right: operand(right)?,
                    negated: matches!(expr, Expr::IsDistinctFrom(..)),
                    distinct: true,
                })
            }
            Expr::Function(function) if is_glob(function) => {
                let wrong = || {
                    FerrousDBError::ParseError(format!(
                        "GLOB takes a text and a pattern, as in name GLOB 'a*': {function}"
                    ))
                };
                let sqlparser::ast::Function {
                    name: _,
                    parameters: FunctionArguments::None,
                    args: FunctionArguments::List(list),
                    filter: None,
                    null_treatment: None,
                    over: None,
                    within_group,
                } = function
                else {
                    return Err(wrong());
                };
                let (
                    FunctionArgumentList {
                        duplicate_treatment: None,
                        args,
                        clauses,
                    },
                    true,
                ) = (list, within_group.is_empty())
                else {
                    return Err(wrong());
                };
                let [FunctionArg::Unnamed(FunctionArgExpr::Expr(pattern)), FunctionArg::Unnamed(FunctionArgExpr::Expr(text))] =
                    args.as_slice()
                else {
                    return Err(wrong());
                };
                if !clauses.is_empty() {
                    return Err(wrong());
                }
                Ok(Condition::Glob {
                    operand: operand(text)?,
                    pattern: operand(pattern)?,
                })
            }
            Expr::Like {
                negated,
                expr: inner,
                pattern,
                escape_char,
            }
            | Expr::ILike {
                negated,
                expr: inner,
                pattern,
                escape_char,
            } => Ok(Condition::Like {
                operand: operand(inner)?,
                pattern: operand(pattern)?,
                escape: escape_char.as_deref().map(escape).transpose()?,
                case: matches!(expr, Expr::Like { .. }),
                negated: *negated,
            }),
            Expr::InList {
                expr: inner,
                list,
                negated,
            } if !list.is_empty() => Ok(Condition::In {
                operand: operand(inner)?,
                list: match marked(list) {
                    Some(list) => list,
                    None => list
                        .iter()
                        .map(|one| Scalar::from_expr(one, names))
                        .collect::<Result<_, _>>()?,
                },
                negated: *negated,
            }),
            Expr::Between {
                expr: inner,
                negated,
                low,
                high,
            } => Ok(Condition::Between {
                operand: operand(inner)?,
                low: operand(low)?,
                high: operand(high)?,
                negated: *negated,
            }),
            _ if is_condition(expr) => Err(unsupported(expr)),
            _ => Scalar::operand(expr, names).map(Condition::Test),
        }
    }

    /// Reads all of `text` as a condition, which may be for groups of rows.
    pub(crate) fn read(text: &str, groups: bool) -> Result<Condition, FerrousDBError> {
        let again = || Condition::read_again(text, groups);
        match groups {
            true => again(),
            false => known::condition(text, again).unwrap_or_else(again),
        }
    }

    /// Reads it from its text, whether or not it was read before.
    pub(crate) fn read_again(text: &str, groups: bool) -> Result<Condition, FerrousDBError> {
        let by_the_parser = || Condition::read_by_the_parser(text, groups);
        let Some(condition) = quick::condition(text, groups) else {
            return by_the_parser();
        };
        debug_assert_eq!(Some(&condition), by_the_parser().ok().as_ref(), "{text}");
        Ok(condition)
    }

    pub(crate) fn read_by_the_parser(
        text: &str,
        groups: bool,
    ) -> Result<Condition, FerrousDBError> {
        parse_within_limits(text, |parser| {
            let expr = parser.parse_expr().map_err(parser_error)?;
            let next = parser.peek_token();
            if next.token != Token::EOF {
                return Err(FerrousDBError::ParseError(format!(
                    "Unexpected {} after the condition \"{}\"",
                    next.token, expr
                )));
            }
            Condition::from_expr(&expr, &AsWritten { groups })
        })
    }

    /// Looks for the columns the condition names and checks the types in it.
    pub(crate) fn bind(&mut self, columns: &dyn Columns) -> Result<(), FerrousDBError> {
        match self {
            Condition::Compare(left, _, right) | Condition::Is { left, right, .. } => {
                let left_kind = left.bind_collated(columns)?;
                let right_kind = right.bind_collated(columns)?;
                let right_kind = read_as_column(right, right_kind, left, left_kind)?;
                let left_kind = read_as_column(left, left_kind, right, right_kind)?;
                // Values of different types are never equal nor ordered, so a
                // CHECK that compares them would accept every row.
                scalar::check_comparable(left, left_kind, right, right_kind)
            }
            Condition::Test(operand) => match operand.bind(columns)? {
                None | Some("BOOLEAN") => Ok(()),
                Some(kind) => Err(match operand {
                    Scalar::Column(_) | Scalar::Aggregate(_) => {
                        FerrousDBError::TypeMismatch(operand.plain())
                    }
                    _ => FerrousDBError::ParseError(format!(
                        "{} is {kind}, which is not a condition",
                        operand.brief()
                    )),
                }),
            },
            Condition::IsNull { operand, .. } => operand.bind(columns).map(|_| ()),
            Condition::Glob { operand, pattern } => {
                for operand in [operand, pattern] {
                    let kind = operand.bind(columns)?;
                    scalar::needs(GLOB, operand, kind, &["TEXT"])?;
                }
                Ok(())
            }
            Condition::Like {
                operand,
                pattern,
                case,
                ..
            } => {
                let name = if *case { "LIKE" } else { "ILIKE" };
                for operand in [operand, pattern] {
                    let kind = operand.bind(columns)?;
                    scalar::needs(name, operand, kind, &["TEXT"])?;
                }
                Ok(())
            }
            // What is looked for may have a collation, and not the list, as
            // in SQLite.
            Condition::In { operand, list, .. } => {
                let kind = operand.bind_collated(columns)?;
                if list.is_of(operand.collation(), kind) {
                    return Ok(());
                }
                let mut items = list.iter_mut();
                items.try_for_each(|item| bind_with(item, operand, kind, columns))
            }
            Condition::Between {
                operand, low, high, ..
            } => {
                let kind = operand.bind_collated(columns)?;
                for limit in [low, high] {
                    let own_kind = limit.bind_collated(columns)?;
                    let own_kind = read_as_column(limit, own_kind, operand, kind)?;
                    scalar::check_comparable(operand, kind, limit, own_kind)?;
                }
                Ok(())
            }
            Condition::And(parts) | Condition::Or(parts) => {
                parts.iter_mut().try_for_each(|part| part.bind(columns))
            }
            Condition::Not(inner) => inner.bind(columns),
        }
    }

    /// The text of the condition, which [`Condition::parse`] reads back as the
    /// same condition. The SQL parser does not promise that of the text it
    /// writes: `'a''''b'` comes out as `'a''b'`.
    pub(crate) fn to_sql(&self) -> Result<String, FerrousDBError> {
        // Some names are only read as names when quoted, such as `true`.
        for quote_all_names in [false, true] {
            let text = self.to_sql_with_names(&ToRead { quote_all_names });
            if Condition::read(&text, true).is_ok_and(|condition| condition == *self) {
                return Ok(text);
            }
        }
        Err(FerrousDBError::ParseError(
            "The condition cannot be written as text".to_string(),
        ))
    }

    /// The text of the condition, with the columns written as `sql_name` says.
    pub(crate) fn to_sql_with_names(&self, sql_name: &dyn Writer) -> String {
        let mut text = String::new();
        self.write(&mut text, sql_name);
        text
    }

    pub(crate) fn write(&self, text: &mut String, sql_name: &dyn Writer) {
        let not = |negated: bool| if negated { " NOT" } else { "" };
        match self {
            Condition::Compare(left, comparison, right) => {
                left.write(text, sql_name);
                text.push_str(comparison.symbol());
                right.write(text, sql_name);
            }
            Condition::Test(operand) => operand.write(text, sql_name),
            Condition::IsNull { operand, negated } => {
                operand.write(text, sql_name);
                text.push_str(if *negated { " IS NOT NULL" } else { " IS NULL" });
            }
            Condition::Is {
                left,
                right,
                negated,
                distinct,
            } => {
                left.write(text, sql_name);
                text.push_str(match (*distinct, *negated) {
                    (false, false) => " IS ",
                    (false, true) => " IS NOT ",
                    (true, false) => " IS NOT DISTINCT FROM ",
                    (true, true) => " IS DISTINCT FROM ",
                });
                // `IS TRUE` and `IS NULL` are other conditions.
                let mut written = String::new();
                right.write(&mut written, sql_name);
                let first = written
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .next();
                let is_word =
                    |word: &str| first.is_some_and(|first| first.eq_ignore_ascii_case(word));
                match ["NULL", "TRUE", "FALSE"].into_iter().any(is_word) {
                    true => text.push_str(&format!("({written})")),
                    false => text.push_str(&written),
                }
            }
            Condition::Glob { operand, pattern } => {
                operand.write(text, sql_name);
                text.push_str(" GLOB ");
                pattern.write(text, sql_name);
            }
            Condition::Like {
                operand,
                pattern,
                escape,
                case,
                negated,
            } => {
                operand.write(text, sql_name);
                text.push_str(not(*negated));
                text.push_str(if *case { " LIKE " } else { " ILIKE " });
                pattern.write(text, sql_name);
                match escape {
                    Some('\'') => text.push_str(" ESCAPE ''''"),
                    Some(escape) => text.push_str(&format!(" ESCAPE '{escape}'")),
                    None => {}
                }
            }
            Condition::In {
                operand,
                list,
                negated,
            } => {
                operand.write(text, sql_name);
                text.push_str(not(*negated));
                text.push_str(" IN (");
                let mark = list.mark().filter(|_| sql_name.marks());
                let items = match &mark {
                    Some(mark) => {
                        text.push_str(&mark.to_sql());
                        &[]
                    }
                    None => &list[..],
                };
                for (position, item) in items.iter().enumerate() {
                    if position > 0 {
                        text.push_str(", ");
                    }
                    item.write(text, sql_name);
                }
                text.push(')');
            }
            Condition::Between {
                operand,
                low,
                high,
                negated,
            } => {
                operand.write(text, sql_name);
                text.push_str(not(*negated));
                text.push_str(" BETWEEN ");
                low.write(text, sql_name);
                text.push_str(" AND ");
                high.write(text, sql_name);
            }
            Condition::And(parts) | Condition::Or(parts) => {
                let is_and = matches!(self, Condition::And(_));
                for (position, part) in parts.iter().enumerate() {
                    if position > 0 {
                        text.push_str(if is_and { " AND " } else { " OR " });
                    }
                    // AND binds tighter than OR, so it needs no parentheses there.
                    let grouped = match part {
                        Condition::And(_) => is_and,
                        Condition::Or(_) => true,
                        _ => false,
                    };
                    part.write_grouped(text, sql_name, grouped);
                }
            }
            Condition::Not(inner) => {
                text.push_str("NOT ");
                let grouped = matches!(**inner, Condition::And(_) | Condition::Or(_));
                inner.write_grouped(text, sql_name, grouped);
            }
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

    /// The names of the columns in the condition, in the order they are
    /// written.
    pub(crate) fn columns(&self) -> Vec<&str> {
        let mut columns = Vec::new();
        self.each_column(&mut |column| columns.push(column.name.as_str()));
        columns
    }

    /// Calls `visit` with each column, in the order they are written.
    pub(crate) fn each_column<'a>(&'a self, visit: &mut dyn FnMut(&'a Column)) {
        self.visit(&mut |scalar| {
            if let Scalar::Column(column) = scalar {
                visit(column);
            }
        });
    }

    /// Calls `visit` with each expression in it, as [`Scalar::visit`] does.
    pub(crate) fn visit<'a>(&'a self, visit: &mut dyn FnMut(&'a Scalar)) {
        match self {
            Condition::And(parts) | Condition::Or(parts) => {
                for part in parts {
                    part.visit(visit);
                }
            }
            Condition::Not(inner) => inner.visit(visit),
            Condition::Compare(left, _, right) | Condition::Is { left, right, .. } => {
                left.visit(visit);
                right.visit(visit);
            }
            Condition::Glob { operand, pattern } => {
                operand.visit(visit);
                pattern.visit(visit);
            }
            Condition::Test(operand) | Condition::IsNull { operand, .. } => operand.visit(visit),
            Condition::Like {
                operand, pattern, ..
            } => {
                operand.visit(visit);
                pattern.visit(visit);
            }
            Condition::In { operand, list, .. } => {
                operand.visit(visit);
                for item in list.iter() {
                    item.visit(visit);
                }
            }
            Condition::Between {
                operand, low, high, ..
            } => {
                for operand in [operand, low, high] {
                    operand.visit(visit);
                }
            }
        }
    }

    /// The name of a function in it that is not the same when it is computed
    /// again, if there is one.
    pub(crate) fn volatile(&self) -> Option<&'static str> {
        let mut found = None;
        // Each expression tells of those in it.
        self.visit(&mut |scalar| found = found.or_else(|| scalar.volatile()));
        found
    }

    /// Calls `change` with each expression in it, as [`Scalar::change`] does.
    pub(crate) fn change(
        &mut self,
        change: &mut dyn FnMut(&mut Scalar) -> Result<bool, FerrousDBError>,
    ) -> Result<(), FerrousDBError> {
        match self {
            Condition::And(parts) | Condition::Or(parts) => {
                parts.iter_mut().try_for_each(|part| part.change(change))
            }
            Condition::Not(inner) => inner.change(change),
            Condition::Compare(left, _, right) | Condition::Is { left, right, .. } => {
                left.change(change)?;
                right.change(change)
            }
            Condition::Glob { operand, pattern } => {
                operand.change(change)?;
                pattern.change(change)
            }
            Condition::Test(operand) | Condition::IsNull { operand, .. } => operand.change(change),
            Condition::Like {
                operand, pattern, ..
            } => {
                operand.change(change)?;
                pattern.change(change)
            }
            Condition::In { operand, list, .. } => {
                operand.change(change)?;
                list.iter_mut().try_for_each(|item| item.change(change))
            }
            Condition::Between {
                operand, low, high, ..
            } => {
                let mut operands = [operand, low, high].into_iter();
                operands.try_for_each(|operand| operand.change(change))
            }
        }
    }

    /// Gives columns other names, all at the same time.
    fn rename(&mut self, names: &HashMap<String, String>) -> Result<(), FerrousDBError> {
        self.change(&mut |scalar| {
            if let Scalar::Column(column) = scalar {
                if let Some(new) = names.get(&column.name) {
                    column.name.clone_from(new);
                }
            }
            Ok(false)
        })
    }

    /// The pairs of columns that have to be equal for it to be true.
    pub(crate) fn equal_columns(&self) -> Vec<(&Column, &Column)> {
        match self {
            Condition::Compare(Scalar::Column(left), Comparison::Eq, Scalar::Column(right)) => {
                vec![(left, right)]
            }
            Condition::And(parts) => parts.iter().flat_map(Condition::equal_columns).collect(),
            _ => Vec::new(),
        }
    }

    /// The conditions that all have to be true for this one to be, in the
    /// order they are written: what its `AND`s join, or itself.
    pub(crate) fn parts(&self) -> Vec<&Condition> {
        let mut parts = Vec::new();
        let mut left = vec![self];
        while let Some(one) = left.pop() {
            match one {
                Condition::And(inner) => left.extend(inner.iter().rev()),
                one => parts.push(one),
            }
        }
        parts
    }

    /// The condition that all of these are true, if there are any.
    pub(crate) fn all(parts: impl IntoIterator<Item = Condition>) -> Option<Condition> {
        let mut parts: Vec<Condition> = parts.into_iter().collect();
        match parts.len() {
            0 | 1 => parts.pop(),
            _ => Some(Condition::And(parts)),
        }
    }

    /// Whether it is true, false or unknown for every row there can be, and
    /// never fails as `1 / n > 0` does where `n` is 0. See
    /// [`Scalar::never_fails`].
    pub(crate) fn never_fails(&self) -> bool {
        match self {
            Condition::Compare(left, _, right) | Condition::Is { left, right, .. } => {
                left.never_fails() && right.never_fails()
            }
            // A pattern of a GLOB with a `[` that is not closed matches
            // nothing.
            Condition::Glob { operand, pattern } => operand.never_fails() && pattern.never_fails(),
            Condition::Test(operand) | Condition::IsNull { operand, .. } => operand.never_fails(),
            Condition::Like {
                operand,
                pattern,
                escape,
                case,
                ..
            } => {
                // A pattern cannot end with its ESCAPE, which is known of one
                // that is written.
                let is_whole = match (escape, pattern) {
                    (None, _) => true,
                    (Some(_), Scalar::Value(DataType::Text(pattern))) => {
                        is_like("", pattern, *escape, *case).is_some()
                    }
                    (Some(_), _) => false,
                };
                is_whole && operand.never_fails() && pattern.never_fails()
            }
            Condition::In { operand, list, .. } => {
                operand.never_fails() && list.iter().all(Scalar::never_fails)
            }
            Condition::Between {
                operand, low, high, ..
            } => [operand, low, high].into_iter().all(Scalar::never_fails),
            Condition::And(parts) | Condition::Or(parts) => {
                parts.iter().all(Condition::never_fails)
            }
            Condition::Not(inner) => inner.never_fails(),
        }
    }

    /// The column and the values that it has to be one of for the condition
    /// to be true, if that is all it says: `a = 1`, `1 = a` or `a IN (1, 2)`.
    /// NULL is not among them, as nothing is equal to it.
    pub(crate) fn one_of(&self) -> Option<(&Column, Vec<&DataType>)> {
        match self {
            Condition::Compare(Scalar::Column(column), Comparison::Eq, Scalar::Value(value))
            | Condition::Compare(Scalar::Value(value), Comparison::Eq, Scalar::Column(column)) => {
                Some((column, vec![value]))
            }
            Condition::In {
                operand: Scalar::Column(column),
                list,
                negated: false,
            } => {
                let mut values = Vec::with_capacity(list.len());
                for item in list.iter() {
                    match item {
                        Scalar::Value(value) => values.push(value),
                        Scalar::Null => {}
                        _ => return None,
                    }
                }
                Some((column, values))
            }
            _ => None,
        }
    }

    /// For what [`Condition::one_of`] tells of, how many values an index is
    /// asked for.
    pub(crate) fn sought(&self) -> usize {
        match self {
            Condition::In { list, .. } => list.sought(),
            _ => 1,
        }
    }

    /// Whether `row` satisfies the condition.
    ///
    /// As in SQL, a comparison with a value the row does not have is neither
    /// true nor false, and a row is selected only when the condition is true.
    pub(crate) fn matches<'r, R: Record<'r>>(&self, row: R) -> Result<bool, FerrousDBError> {
        Ok(self.test(row)? == Some(true))
    }

    /// Whether the condition is false for `row`, as opposed to true or
    /// unknown. A CHECK refuses only the rows it is false for.
    pub(crate) fn is_false<'r, R: Record<'r>>(&self, row: R) -> Result<bool, FerrousDBError> {
        Ok(self.test(row)? == Some(false))
    }

    /// The condition on `row`, where `None` stands for "unknown". Fails if
    /// something in it has no value, such as `1 / 0`.
    pub(crate) fn test<'r, R: Record<'r>>(&self, row: R) -> Result<Option<bool>, FerrousDBError> {
        Ok(match self {
            Condition::Compare(left, comparison, right) => {
                let collation = Collation::of(left, right);
                let (left, right) = match (left.simple(row), right.simple(row)) {
                    (Some(left), Some(right)) => (left, right),
                    _ => (left.eval(row)?, right.eval(row)?),
                };
                match (left, right) {
                    (Some(left), Some(right)) => Collation::compare(collation, &left, &right)
                        .map(|ordering| comparison.holds(ordering)),
                    _ => None,
                }
            }
            Condition::Is {
                left,
                right,
                negated,
                ..
            } => {
                let collation = Collation::of(left, right);
                let is_same = match (left.eval(row)?, right.eval(row)?) {
                    (None, None) => true,
                    (Some(left), Some(right)) => {
                        Collation::compare(collation, &left, &right) == Some(Ordering::Equal)
                    }
                    _ => false,
                };
                Some(is_same != *negated)
            }
            Condition::Glob { operand, pattern } => {
                match (operand.eval(row)?.as_deref(), pattern.eval(row)?.as_deref()) {
                    (Some(DataType::Text(text)), Some(DataType::Text(pattern))) => {
                        Some(is_glob_of(text, pattern))
                    }
                    _ => None,
                }
            }
            Condition::Test(operand) => match operand.eval(row)?.as_deref() {
                Some(DataType::Boolean(value)) => Some(*value),
                _ => None,
            },
            Condition::IsNull { operand, negated } => {
                Some(operand.eval(row)?.is_some() == *negated)
            }
            Condition::Like {
                operand,
                pattern,
                escape,
                case,
                negated,
            } => match (operand.eval(row)?.as_deref(), pattern.eval(row)?.as_deref()) {
                (Some(DataType::Text(text)), Some(DataType::Text(pattern))) => {
                    let is_like = is_like(text, pattern, *escape, *case).ok_or_else(|| {
                        FerrousDBError::Evaluation(
                            "a LIKE pattern ends with its ESCAPE and nothing after it".to_string(),
                        )
                    })?;
                    Some(is_like != *negated)
                }
                _ => None,
            },
            Condition::In {
                operand,
                list,
                negated,
            } => {
                let collation = operand.collation();
                let Some(value) = operand.eval(row)? else {
                    return Ok(None);
                };
                let (is_in, left) = list.find(collation, &value);
                if is_in == Some(true) {
                    return Ok(Some(!negated));
                }
                let mut unknown = is_in.is_none();
                for item in left {
                    let is_equal = item.eval(row)?;
                    let is_equal =
                        is_equal.and_then(|item| Collation::compare(collation, &value, &item));
                    match is_equal.map(Ordering::is_eq) {
                        Some(true) => return Ok(Some(!negated)),
                        Some(false) => {}
                        None => unknown = true,
                    }
                }
                (!unknown).then_some(*negated)
            }
            Condition::Between {
                operand,
                low,
                high,
                negated,
            } => {
                let simple = (operand.simple(row), low.simple(row), high.simple(row));
                let (value, low_value, high_value) = match simple {
                    (Some(value), Some(low), Some(high)) => (value, low, high),
                    _ => (operand.eval(row)?, low.eval(row)?, high.eval(row)?),
                };
                let holds = |limit: &Scalar, found: Option<Cow<DataType>>, wrong: Ordering| {
                    let (value, found) = (value.as_deref()?, found.as_deref()?);
                    let collation = match (value, found) {
                        (DataType::Text(_), DataType::Text(_)) => Collation::of(operand, limit),
                        _ => None,
                    };
                    let ordering = Collation::compare(collation, value, found)?;
                    Some(ordering != wrong)
                };
                let low = holds(low, low_value, Ordering::Less);
                let high = holds(high, high_value, Ordering::Greater);
                let within = match (low, high) {
                    (Some(false), _) | (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                };
                within.map(|within| within != *negated)
            }
            Condition::And(parts) => {
                let mut unknown = false;
                for part in parts {
                    match part.test(row)? {
                        Some(false) => return Ok(Some(false)),
                        Some(true) => {}
                        None => unknown = true,
                    }
                }
                (!unknown).then_some(true)
            }
            Condition::Or(parts) => {
                let mut unknown = false;
                for part in parts {
                    match part.test(row)? {
                        Some(true) => return Ok(Some(true)),
                        Some(false) => {}
                        None => unknown = true,
                    }
                }
                (!unknown).then_some(false)
            }
            Condition::Not(inner) => inner.test(row)?.map(|holds| !holds),
        })
    }
}

/// Whether an expression is a condition and not a value, also if it is one
/// that is not supported.
pub(crate) fn is_condition(expr: &Expr) -> bool {
    match expr {
        Expr::BinaryOp { op, .. } => {
            matches!(op, BinaryOperator::And | BinaryOperator::Or)
                || matches!(op, BinaryOperator::Custom(written) if is_is(written))
                || Comparison::from_operator(op).is_some()
        }
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            ..
        } => true,
        Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::IsTrue(_)
        | Expr::IsNotTrue(_)
        | Expr::IsFalse(_)
        | Expr::IsNotFalse(_)
        | Expr::IsUnknown(_)
        | Expr::IsNotUnknown(_)
        | Expr::IsDistinctFrom(..)
        | Expr::IsNotDistinctFrom(..)
        | Expr::Like { .. }
        | Expr::ILike { .. }
        | Expr::SimilarTo { .. }
        | Expr::RLike { .. }
        | Expr::InList { .. }
        | Expr::InSubquery { .. }
        | Expr::InUnnest { .. }
        | Expr::Between { .. }
        | Expr::AnyOp { .. }
        | Expr::AllOp { .. }
        | Expr::Exists { .. } => true,
        Expr::Function(function) => is_glob(function),
        _ => false,
    }
}

/// Whether an operator is `IS` or `IS NOT`, as the parser reads them.
fn is_is(written: &str) -> bool {
    written == is_written(false) || written == is_written(true)
}

/// Whether a call is of `GLOB`, as the parser reads `a GLOB b`.
fn is_glob(function: &sqlparser::ast::Function) -> bool {
    matches!(function.name.0.as_slice(), [name] if name.value.eq_ignore_ascii_case(GLOB))
}

fn escape(written: &str) -> Result<char, FerrousDBError> {
    let mut chars = written.chars();
    match (chars.next(), chars.next()) {
        (Some(escape), None) => Ok(escape),
        _ => Err(FerrousDBError::ParseError(format!(
            "ESCAPE takes one character, not '{written}'"
        ))),
    }
}

/// How what an expression is made of is written in its text.
pub(crate) trait Writer {
    /// What a column is called.
    fn column(&self, column: &Column) -> String;

    /// Whether a list that has a mark is written as its mark, for a text that
    /// only this process reads, and only while the list has it.
    fn marks(&self) -> bool {
        false
    }
}

impl<F: Fn(&Column) -> String> Writer for F {
    fn column(&self, column: &Column) -> String {
        self(column)
    }
}

/// For a text that is read back as the same.
struct ToRead {
    quote_all_names: bool,
}

impl Writer for ToRead {
    fn column(&self, column: &Column) -> String {
        sql_column(column, self.quote_all_names)
    }

    fn marks(&self) -> bool {
        true
    }
}

/// The list that is written as its mark, if this is one.
fn marked(items: &[Expr]) -> Option<List> {
    match items {
        [Expr::Value(Value::HexStringLiteral(digits))] => List::marked(&hex::decode(digits)?),
        _ => None,
    }
}

/// A column as it is written in SQL.
pub(crate) fn sql_column(column: &Column, always_quoted: bool) -> String {
    let name = sql_name(&column.name, always_quoted);
    match &column.qualifier {
        Some(qualifier) => format!("{}.{name}", sql_name(qualifier, always_quoted)),
        None => name,
    }
}

/// A name as it is written in SQL: between double quotes, unless it can do
/// without them.
fn sql_name(name: &str, always_quoted: bool) -> String {
    let is_plain = !name.is_empty()
        && name
            .chars()
            .enumerate()
            .all(|(position, c)| c == '_' || c.is_alphabetic() || (position > 0 && c.is_numeric()))
        && !names::is_operator(name);
    if is_plain && !always_quoted {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

impl Comparison {
    fn from_operator(operator: &BinaryOperator) -> Option<Self> {
        match operator {
            BinaryOperator::Eq => Some(Comparison::Eq),
            BinaryOperator::NotEq => Some(Comparison::NotEq),
            BinaryOperator::Lt => Some(Comparison::Lt),
            BinaryOperator::LtEq => Some(Comparison::LtEq),
            BinaryOperator::Gt => Some(Comparison::Gt),
            BinaryOperator::GtEq => Some(Comparison::GtEq),
            _ => None,
        }
    }

    fn symbol(self) -> &'static str {
        match self {
            Comparison::Eq => " = ",
            Comparison::NotEq => " <> ",
            Comparison::Lt => " < ",
            Comparison::LtEq => " <= ",
            Comparison::Gt => " > ",
            Comparison::GtEq => " >= ",
        }
    }

    /// What says the same with the sides the other way round.
    pub(crate) fn turned(self) -> Self {
        match self {
            Comparison::Lt => Comparison::Gt,
            Comparison::LtEq => Comparison::GtEq,
            Comparison::Gt => Comparison::Lt,
            Comparison::GtEq => Comparison::LtEq,
            other => other,
        }
    }

    pub(crate) fn holds(self, ordering: Ordering) -> bool {
        match self {
            Comparison::Eq => ordering == Ordering::Equal,
            Comparison::NotEq => ordering != Ordering::Equal,
            Comparison::Lt => ordering == Ordering::Less,
            Comparison::LtEq => ordering != Ordering::Greater,
            Comparison::Gt => ordering == Ordering::Greater,
            Comparison::GtEq => ordering != Ordering::Less,
        }
    }
}

/// What a row has to pass for a condition to be true of it, that can be told
/// from what is stored of the row, before any of it is read: the parts that
/// compare a column with a number or a text, or look for it in a list.
pub(crate) struct Quick {
    /// In the order of their columns.
    tests: Vec<QuickTest>,
    /// Every conjunct can be evaluated from the stored record.
    pub(crate) complete: bool,
}

struct QuickTest {
    column: usize,
    kind: QuickKind,
}

enum QuickKind {
    /// `column comparison number`, or `number comparison column` when
    /// `reversed`.
    Compare {
        comparison: Comparison,
        number: DataType,
        reversed: bool,
    },
    /// The same with a text, which is the bytes that it is stored as.
    Text {
        comparison: Comparison,
        text: Box<[u8]>,
        reversed: bool,
    },
    Between {
        low: DataType,
        high: DataType,
    },
    /// `column IN (values)`, or `column IS NULL OR column NOT IN (values)`
    /// when `or_null`.
    In {
        list: List,
        negated: bool,
        or_null: bool,
    },
}

impl QuickTest {
    fn of(part: &Condition) -> Option<QuickTest> {
        let column = |scalar: &Scalar| match scalar {
            Scalar::Column(column) => match column.slot {
                Some(Slot::Column(at)) => Some(at),
                _ => None,
            },
            _ => None,
        };
        let number = |scalar: &Scalar| match scalar {
            Scalar::Value(number @ (DataType::Integer(_) | DataType::Real(_))) => {
                Some(number.clone())
            }
            _ => None,
        };
        match part {
            Condition::Compare(left, comparison, right) => {
                let (column, value, reversed) = match (column(left), column(right)) {
                    (Some(column), None) => (column, right, false),
                    (None, Some(column)) => (column, left, true),
                    _ => return None,
                };
                let comparison = *comparison;
                let kind = match value {
                    Scalar::Value(DataType::Text(text)) => QuickKind::Text {
                        comparison,
                        text: text.as_bytes().into(),
                        reversed,
                    },
                    value => QuickKind::Compare {
                        comparison,
                        number: number(value)?,
                        reversed,
                    },
                };
                Some(QuickTest { column, kind })
            }
            Condition::Between {
                operand,
                low,
                high,
                negated: false,
            } => {
                let (low, high) = (number(low)?, number(high)?);
                let kind = QuickKind::Between { low, high };
                Some(QuickTest {
                    column: column(operand)?,
                    kind,
                })
            }
            Condition::In {
                operand,
                list,
                negated,
            } if list.is_of(None, None) => Some(QuickTest {
                column: column(operand)?,
                kind: QuickKind::In {
                    list: list.clone(),
                    negated: *negated,
                    or_null: false,
                },
            }),
            Condition::Or(parts) => {
                let [Condition::IsNull {
                    operand,
                    negated: false,
                }, not_in] = &parts[..]
                else {
                    return None;
                };
                let mut test = QuickTest::of(not_in)?;
                match &mut test.kind {
                    QuickKind::In {
                        negated: true,
                        or_null,
                        ..
                    } if column(operand) == Some(test.column) => *or_null = true,
                    _ => return None,
                }
                Some(test)
            }
            _ => None,
        }
    }

    /// Whether what is stored in its column passes it.
    #[inline(always)]
    fn holds(&self, stored: &mut StoredFields) -> Option<bool> {
        let value = match &self.kind {
            QuickKind::Text {
                comparison,
                text,
                reversed,
            } => {
                let ordering = stored.text_at(self.column)?.map(|value| match reversed {
                    true => (**text).cmp(value),
                    false => value.cmp(text),
                });
                return Some(ordering.is_some_and(|ordering| comparison.holds(ordering)));
            }
            QuickKind::In { list, negated, .. } => match stored.text_at(self.column)? {
                Some(text) => {
                    let is_in = list.has_text(std::str::from_utf8(text).ok()?);
                    return Some(is_in.is_some_and(|is_in| is_in != *negated));
                }
                None => stored.value_at(self.column)?,
            },
            QuickKind::Compare { .. } | QuickKind::Between { .. } => stored.at(self.column)?,
        };
        Some(self.passes(value.as_ref()))
    }

    /// Whether `value` passes it: `None` is NULL, or for what compares with a
    /// number, what has no order with one.
    fn passes(&self, value: Option<&DataType>) -> bool {
        let Some(value) = value else {
            return matches!(self.kind, QuickKind::In { or_null: true, .. });
        };
        match &self.kind {
            QuickKind::Compare {
                comparison,
                number,
                reversed,
            } => {
                let ordering = match reversed {
                    true => compare(number, value),
                    false => compare(value, number),
                };
                ordering.is_some_and(|ordering| comparison.holds(ordering))
            }
            QuickKind::Between { low, high } => {
                compare(value, low).is_some_and(Ordering::is_ge)
                    && compare(value, high).is_some_and(Ordering::is_le)
            }
            // It is looked at where it is stored.
            QuickKind::Text { .. } => false,
            // All of the list is values, and none is left to be compared.
            QuickKind::In { list, negated, .. } => list
                .find(None, value)
                .0
                .is_some_and(|is_in| is_in != *negated),
        }
    }
}

/// Reads stored fields in nondecreasing column order. The outer option
/// indicates a malformed record, which must go through the full decoder.
pub(crate) struct StoredFields<'a> {
    record: &'a [u8],
    count: usize,
    column: usize,
    cursor: usize,
}

impl<'a> StoredFields<'a> {
    #[inline]
    pub(crate) fn new(record: &'a [u8]) -> Option<Self> {
        let mut cursor = 0;
        let count = ferrous_storage::record::get_uvarint(record, &mut cursor).ok()? as usize;
        (count <= record.len()).then_some(Self {
            record,
            count,
            column: 0,
            cursor,
        })
    }

    /// Goes to a column, and gives what says of what type its value is.
    #[inline(always)]
    fn go_to(&mut self, column: usize) -> Option<u8> {
        if column < self.column || column >= self.count {
            return None;
        }
        while self.column < column {
            let tag = *self.record.get(self.cursor)?;
            self.cursor += 1;
            ferrous_storage::record::skip_record_value(tag, self.record, &mut self.cursor).ok()?;
            self.column += 1;
        }
        self.record.get(self.cursor).copied()
    }

    /// The value of a column whatever it is, which is `None` inside for NULL.
    #[inline(always)]
    pub(crate) fn value_at(&mut self, column: usize) -> Option<Option<DataType>> {
        use ferrous_storage::record::{REC_BLOB, REC_FALSE, REC_NULL, REC_TEXT, REC_TRUE};
        let value = match self.go_to(column)? {
            REC_NULL => return Some(None),
            REC_FALSE => DataType::Boolean(false),
            REC_TRUE => DataType::Boolean(true),
            REC_TEXT => DataType::Text(std::str::from_utf8(self.bytes()?).ok()?.to_string()),
            REC_BLOB => DataType::Blob(self.bytes()?.into()),
            _ => return self.at(column),
        };
        Some(Some(value))
    }

    /// The bytes of the text or blob where it is.
    #[inline(always)]
    fn bytes(&self) -> Option<&'a [u8]> {
        let mut at = self.cursor + 1;
        let len = ferrous_storage::record::get_uvarint(self.record, &mut at).ok()? as usize;
        self.record.get(at..at.checked_add(len)?)
    }

    /// The text in a column, which is `None` inside for any other value.
    #[inline(always)]
    pub(crate) fn text_at(&mut self, column: usize) -> Option<Option<&'a [u8]>> {
        use ferrous_storage::record::{
            REC_BLOB, REC_FALSE, REC_INT, REC_NULL, REC_REAL, REC_TEXT, REC_TRUE,
        };
        match self.go_to(column)? {
            REC_TEXT => self.bytes().map(Some),
            REC_NULL | REC_INT | REC_REAL | REC_FALSE | REC_TRUE | REC_BLOB => Some(None),
            _ => None,
        }
    }

    /// The number in a column, which is `None` inside for any other value.
    #[inline(always)]
    pub(crate) fn at(&mut self, column: usize) -> Option<Option<DataType>> {
        use ferrous_storage::record::{
            get_uvarint, zigzag_decode, REC_BLOB, REC_FALSE, REC_INT, REC_NULL, REC_REAL, REC_TEXT,
            REC_TRUE,
        };
        let tag = self.go_to(column)?;
        let mut at = self.cursor + 1;
        let value = match tag {
            REC_INT => DataType::Integer(zigzag_decode(get_uvarint(self.record, &mut at).ok()?)),
            REC_REAL => {
                let raw = self.record.get(at..at + 8)?.try_into().ok()?;
                DataType::Real(Real::new(f64::from_le_bytes(raw))?)
            }
            REC_NULL | REC_TEXT | REC_FALSE | REC_TRUE | REC_BLOB => return Some(None),
            _ => return None,
        };
        Some(Some(value))
    }
}

impl Quick {
    /// Whether the condition may be true of the row that is stored as
    /// `record`, where the place of a column among those stored is its place
    /// in the schema. It is not when a test fails, and it may be when what is
    /// stored cannot be read: reading the row then says what is wrong.
    pub(crate) fn may_hold(&self, record: &[u8]) -> bool {
        self.holds(record).unwrap_or(true)
    }

    pub(crate) fn holds(&self, record: &[u8]) -> Option<bool> {
        let mut stored = StoredFields::new(record)?;
        for test in &self.tests {
            if !test.holds(&mut stored)? {
                return Some(false);
            }
        }
        Some(true)
    }
}

impl Condition {
    /// What can be told of a row before it is read, see [`Quick`]. There is
    /// none when the condition may fail: a row that is left out would not
    /// say so.
    pub(crate) fn quick(&self) -> Option<Quick> {
        if !self.never_fails() {
            return None;
        }
        let parts = match self {
            Condition::And(parts) => parts.as_slice(),
            one => std::slice::from_ref(one),
        };
        let mut tests: Vec<QuickTest> = parts.iter().filter_map(QuickTest::of).collect();
        tests.sort_by_key(|test| test.column);
        let complete = tests.len() == parts.len();
        (!tests.is_empty()).then_some(Quick { tests, complete })
    }
}

/// The text of a condition with other names for its columns, all changed at
/// the same time. Fails if it is not a condition.
pub fn rename_in_condition(
    text: &str,
    names: &HashMap<String, String>,
) -> Result<String, FerrousDBError> {
    let mut condition = read(text)?;
    condition.rename(names)?;
    condition.to_sql()
}

/// The columns a condition names, or none if it is not a condition.
pub fn columns_in_condition(text: &str) -> Vec<String> {
    let condition = read(text);
    condition.map_or_else(
        |_| Vec::new(),
        |condition| condition.columns().into_iter().map(String::from).collect(),
    )
}

fn read(text: &str) -> Result<Condition, FerrousDBError> {
    Condition::read(text, false)
}

/// Orders two values of the same type, or two numbers. Other values of
/// different types have no order, and no equality either.
pub(crate) fn compare(left: &DataType, right: &DataType) -> Option<Ordering> {
    match (left, right) {
        (DataType::Real(left), DataType::Integer(right)) => Some(left.cmp_integer(*right)),
        (DataType::Integer(left), DataType::Real(right)) => {
            Some(right.cmp_integer(*left).reverse())
        }
        (DataType::Real(left), DataType::Real(right)) => Some(left.cmp(right)),
        (DataType::Blob(left), DataType::Blob(right)) => Some(left.cmp(right)),
        (DataType::Integer(left), DataType::Integer(right)) => Some(left.cmp(right)),
        (DataType::Text(left), DataType::Text(right)) => Some(left.cmp(right)),
        (DataType::Boolean(left), DataType::Boolean(right)) => Some(left.cmp(right)),
        _ => None,
    }
}

/// The operands of a chain such as `a AND b AND c`, in the order written.
///
/// The parser nests such a chain to the left, one level per operator, so it
/// is walked in a loop: a long chain must not turn into deep recursion.
fn chain_operands<'a>(expr: &'a Expr, operator: &BinaryOperator) -> Vec<&'a Expr> {
    let mut operands = Vec::new();
    let mut current = expr;
    while let Expr::BinaryOp { left, op, right } = current {
        if op != operator {
            break;
        }
        operands.push(right.as_ref());
        current = left;
    }
    operands.push(current);
    operands.reverse();
    operands
}

/// Gives a value that is compared with a column the type of that column, so
/// that `age = '30'` finds the integer 30, and returns that type. A number
/// that is compared with numbers is left as it is.
fn read_as_column(
    scalar: &mut Scalar,
    kind: Kind,
    other: &Scalar,
    other_kind: Kind,
) -> Result<Kind, FerrousDBError> {
    let (Scalar::Value(value), Scalar::Column(_) | Scalar::Aggregate(_), Some(declared)) =
        (&mut *scalar, other, other_kind)
    else {
        return Ok(kind);
    };
    if !comparable(declared, value.get_type()) {
        *value = converted(declared, value.clone())
            .ok_or_else(|| FerrousDBError::TypeMismatch(other.plain()))?;
    }
    Ok(Some(value.get_type()))
}

/// Binds what `operand`, which is of type `kind`, is compared with.
pub(crate) fn bind_with(
    scalar: &mut Scalar,
    operand: &Scalar,
    kind: Kind,
    columns: &dyn Columns,
) -> Result<(), FerrousDBError> {
    let own_kind = scalar.bind(columns)?;
    let own_kind = read_as_column(scalar, own_kind, operand, kind)?;
    scalar::check_comparable(operand, kind, scalar, own_kind)
}

/// Whether values of these types can be compared: they are of the same one or
/// numbers.
pub(crate) fn comparable(left: &str, right: &str) -> bool {
    let is_number = |one: &str| matches!(one, "INTEGER" | "REAL");
    left == right || (is_number(left) && is_number(right))
}

/// A value as one of the stored type `declared`, if it can be read as one.
pub(crate) fn converted(declared: &str, value: DataType) -> Option<DataType> {
    match (declared, value) {
        ("INTEGER", DataType::Text(text)) => text.trim().parse().ok().map(DataType::Integer),
        ("BOOLEAN", DataType::Text(text)) => text.trim().parse().ok().map(DataType::Boolean),
        ("INTEGER", DataType::Real(number)) => number.whole().map(DataType::Integer),
        ("REAL", DataType::Integer(number)) => Real::exact(number).map(DataType::Real),
        ("REAL", DataType::Text(text)) => Real::parse(text.trim()).map(DataType::Real),
        ("TEXT", DataType::Real(number)) => Some(DataType::Text(number.to_string())),
        ("TEXT", DataType::Integer(number)) => Some(DataType::Text(number.to_string())),
        ("TEXT", DataType::Boolean(flag)) => Some(DataType::Text(flag.to_string())),
        (declared, value) if value.get_type() == declared => Some(value),
        _ => None,
    }
}

fn unsupported(expr: &Expr) -> FerrousDBError {
    FerrousDBError::ParseError(format!(
        "Unsupported condition \"{}\": use =, !=, <, <=, >, >=, LIKE, ILIKE, IN, BETWEEN, \
         IS NULL, IS, IS NOT, GLOB, AND, OR, NOT and parentheses",
        expr
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::{
            row::{Row, Slot},
            table::Table,
        },
        ColumnSchema,
    };

    /// Alice (30, active), Bob (25, inactive), Carol (41, active) and Dave
    /// (no age, inactive).
    fn people() -> Table {
        let mut table = Table::new(
            "people".to_string(),
            vec![
                ColumnSchema::new("name".to_string(), "TEXT".to_string()),
                ColumnSchema::new("age".to_string(), "INTEGER".to_string()),
                ColumnSchema::new("active".to_string(), "BOOLEAN".to_string()),
            ],
        );
        let people = [
            ("Alice", Some(30), true),
            ("Bob", Some(25), false),
            ("Carol", Some(41), true),
            ("Dave", None, false),
        ];
        for (name, age, active) in people {
            let data = [
                ("name", Some(DataType::Text(name.to_string()))),
                ("active", Some(DataType::Boolean(active))),
                ("age", age.map(DataType::Integer)),
            ];
            let data = data.map(|(name, value)| Some((name.to_string(), value?)));
            let values = table.listed(data.into_iter().flatten()).unwrap();
            table.add_row(values).unwrap();
        }
        table
    }

    /// Names of the people `condition` selects, in table order.
    fn select(condition: &str) -> Vec<String> {
        let table = people();
        let parsed = Condition::parse(&table, condition)
            .unwrap_or_else(|err| panic!("{}: {}", condition, err));
        table
            .rows
            .iter()
            .filter(|row| parsed.matches(*row).unwrap())
            .map(|row| table.value(row, "name").unwrap().get_value())
            .collect()
    }

    fn error(condition: &str) -> FerrousDBError {
        match Condition::parse(&people(), condition) {
            Ok(parsed) => panic!("{} was accepted as {:?}", condition, parsed),
            Err(err) => err,
        }
    }

    #[test]
    fn comparisons_use_every_operator() {
        assert_eq!(select("age = 30"), ["Alice"]);
        assert_eq!(select("age != 30"), ["Bob", "Carol"]);
        assert_eq!(select("age <> 30"), ["Bob", "Carol"]);
        assert_eq!(select("age < 30"), ["Bob"]);
        assert_eq!(select("age <= 30"), ["Alice", "Bob"]);
        assert_eq!(select("age > 30"), ["Carol"]);
        assert_eq!(select("age >= 30"), ["Alice", "Carol"]);
        assert_eq!(select("30 < age"), ["Carol"]);
        assert_eq!(select("name = 'Alice'"), ["Alice"]);
        assert_eq!(select("name > 'Bob'"), ["Carol", "Dave"]);
        assert_eq!(select("active = false"), ["Bob", "Dave"]);
        assert_eq!(select("1 = 1"), ["Alice", "Bob", "Carol", "Dave"]);
        assert_eq!(select("1 = 2"), Vec::<String>::new());
    }

    #[test]
    fn and_or_not_and_parentheses_combine_conditions() {
        assert_eq!(select("age > 26 AND active = true"), ["Alice", "Carol"]);
        assert_eq!(select("age < 26 OR name = 'Carol'"), ["Bob", "Carol"]);
        // AND binds tighter than OR.
        assert_eq!(
            select("name = 'Alice' OR name = 'Bob' AND age > 100"),
            ["Alice"]
        );
        assert_eq!(
            select("(name = 'Alice' OR name = 'Bob') AND age > 100"),
            Vec::<String>::new()
        );
        assert_eq!(select("NOT age = 30"), ["Bob", "Carol"]);
        assert_eq!(select("NOT (age = 30 OR age = 25)"), ["Carol"]);
        assert_eq!(select("active"), ["Alice", "Carol"]);
        assert_eq!(select("NOT active"), ["Bob", "Dave"]);
        assert_eq!(select("active AND age > 30"), ["Carol"]);
    }

    #[test]
    fn a_missing_value_makes_a_comparison_unknown() {
        assert_eq!(select("age IS NULL"), ["Dave"]);
        assert_eq!(select("age IS NOT NULL"), ["Alice", "Bob", "Carol"]);
        // Neither `age = 30` nor its opposite is true of someone with no age.
        assert_eq!(select("age = 30 OR age != 30"), ["Alice", "Bob", "Carol"]);
        assert_eq!(select("NOT age = 30"), ["Bob", "Carol"]);
        // Unknown OR true is true; unknown AND true stays unknown.
        assert_eq!(select("age > 100 OR active = false"), ["Bob", "Dave"]);
        assert_eq!(select("age > 0 AND active = false"), ["Bob"]);
    }

    #[test]
    fn a_value_takes_the_type_of_the_column_it_is_compared_with() {
        assert_eq!(select("age = '30'"), ["Alice"]);
        assert_eq!(select("'41' = age"), ["Carol"]);
        assert_eq!(select("active = 'true'"), ["Alice", "Carol"]);
        assert_eq!(select("name = 30"), Vec::<String>::new());
        assert_eq!(select("name = 30.5"), Vec::<String>::new());

        for condition in [
            "age = 'abc'",
            "age = '30.0'",
            "age = true",
            "age = x'00'",
            "name = x'00'",
            "active = 1",
            "active = 1.0",
            "age",
        ] {
            assert!(
                matches!(error(condition), FerrousDBError::TypeMismatch(_)),
                "{}",
                condition
            );
        }
    }

    #[test]
    fn numbers_are_compared_whatever_their_types() {
        assert_eq!(select("age > 29.5 AND age < 30.5"), ["Alice"]);
        assert_eq!(select("30.0 = age"), ["Alice"]);
        assert_eq!(select("age = 30.5"), Vec::<String>::new());
        assert_eq!(select("1 < 1.5 AND 2 = 2.0 AND age = 41"), ["Carol"]);
        assert_eq!(select("rowid = 2 OR rowid > 3.5"), ["Bob", "Dave"]);
    }

    #[test]
    fn values_of_different_types_are_not_compared() {
        assert!(matches!(
            error("age < name"),
            FerrousDBError::TypeMismatch(column) if column == "age"
        ));
        assert!(matches!(
            error("active = active AND 1 = 'x'"),
            FerrousDBError::ParseError(_)
        ));
        assert_eq!(select("age = age"), ["Alice", "Bob", "Carol"]);
    }

    #[test]
    fn false_is_told_apart_from_unknown() {
        let table = people();
        let condition = Condition::parse(&table, "age > 30").unwrap();

        // Dave has no age, so the condition is unknown for him.
        let is_false: Vec<bool> = table
            .rows
            .iter()
            .map(|row| condition.is_false(row).unwrap())
            .collect();
        assert_eq!(is_false, [true, true, false, false]);
    }

    #[test]
    fn unknown_columns_and_unsupported_conditions_are_errors() {
        for condition in ["height > 1", "name = Alice", "height IS NULL", "tall"] {
            assert!(
                matches!(error(condition), FerrousDBError::ColumnNotFound(_)),
                "{}",
                condition
            );
        }
        for condition in [
            "",
            "age =",
            "age = 30 OR",
            "age = 30 garbage",
            "age = 30; DROP TABLE people",
            "age = 1e999",
            "age = x'0'",
            "age + 1",
            "age IS TRUE",
            "age IN ()",
            "age IN (SELECT 1)",
            "age = (SELECT 1)",
            "EXISTS (SELECT 1)",
            "name SIMILAR TO 'a'",
            "name RLIKE 'a'",
            "name LIKE 'a' ESCAPE 'ab'",
            "name LIKE 'a' ESCAPE ''",
            "age = ANY (1)",
            "age ^ 2 = 1",
            "age::TEXT = '1'",
            "TRY_CAST(age AS TEXT) = '1'",
            "CAST(age AS DATE) = 1",
            "nothing(age) = 1",
            "LOWER() = 'a'",
            "LOWER(name, name) = 'a'",
            "LOWER(DISTINCT name) = 'a'",
            "LOWER(*) = 'a'",
            "SUBSTR(name) = 'a'",
            "COALESCE(name) = 'a'",
            "TRIM(LEADING 'a' FROM name) = 'a'",
            "COUNT(*) = 1",
            "SUM(age) = 1",
            // What is applied to a condition has to be told apart from it.
            "age = 1 = active",
            "age < 1 < 2",
            "age = 1 IS NULL",
            "age IS NULL IS NULL",
            "name LIKE 'a' LIKE 'b'",
            "name LIKE 'a' = active",
            "age BETWEEN 1 AND 2 = active",
        ] {
            assert!(
                matches!(
                    error(condition),
                    FerrousDBError::ParseError(_) | FerrousDBError::UnsupportedType(_)
                ),
                "{}",
                condition
            );
        }
    }

    #[test]
    fn values_can_be_computed() {
        assert_eq!(select("age + 1 = 31"), ["Alice"]);
        assert_eq!(select("age * 2 - 10 > 50 AND age % 2 = 1"), ["Carol"]);
        assert_eq!(select("-age < -30"), ["Carol"]);
        assert_eq!(select("1 + age / 2 = 16"), ["Alice"]);
        assert_eq!(select("(1 + age) / 2 = 15"), ["Alice"]);
        assert_eq!(select("age / 2.0 = 12.5"), ["Bob"]);
        assert_eq!(select("rowid + age = 31"), ["Alice"]);
        assert_eq!(select("name || '!' = 'Bob!'"), ["Bob"]);
        assert_eq!(select("LOWER(name) = 'alice'"), ["Alice"]);
        assert_eq!(select("lower(name) = 'x' OR Upper(name) = 'BOB'"), ["Bob"]);
    }

    #[test]
    fn like_in_and_between_select_rows() {
        assert_eq!(select("name LIKE '%o%'"), ["Bob", "Carol"]);
        assert_eq!(select("name NOT LIKE '_____'"), ["Bob", "Dave"]);
        assert_eq!(select("name LIKE 'a%'"), Vec::<String>::new());
        assert_eq!(select("name ILIKE 'a%'"), ["Alice"]);
        assert_eq!(select("name NOT ILIKE '%A%'"), ["Bob"]);
        assert_eq!(select("name LIKE 'A!lice' ESCAPE '!'"), ["Alice"]);
        assert_eq!(select("name LIKE LOWER(name)"), Vec::<String>::new());
        assert_eq!(select("age IN (25, 30)"), ["Alice", "Bob"]);
        assert_eq!(select("age IN ('25', 30.0)"), ["Alice", "Bob"]);
        assert_eq!(select("age NOT IN (25, 30)"), ["Carol"]);
        assert_eq!(select("30 IN (age, age + 5)"), ["Alice", "Bob"]);
        assert_eq!(select("name IN (LOWER(name), 'Dave')"), ["Dave"]);
        assert_eq!(select("age BETWEEN 25 AND 30"), ["Alice", "Bob"]);
        assert_eq!(select("age NOT BETWEEN 25 AND '30'"), ["Carol"]);
        assert_eq!(select("age BETWEEN 30 AND 25"), Vec::<String>::new());
        assert_eq!(select("name BETWEEN 'B' AND 'C'"), ["Bob"]);
        assert_eq!(select("NOT age BETWEEN 25 AND 30 AND active"), ["Carol"]);
        assert_eq!(select("(age > 26) = active"), ["Alice", "Bob", "Carol"]);
        assert_eq!(select("(age > 26) IS NULL"), ["Dave"]);
        assert_eq!(
            select("COALESCE(age > 26, true)"),
            ["Alice", "Carol", "Dave"]
        );
        assert_eq!(select("true"), ["Alice", "Bob", "Carol", "Dave"]);
        assert_eq!(select("NULL"), Vec::<String>::new());
    }

    /// Conditions that need no row, as true, false or unknown.
    fn value_of(condition: &str) -> Option<bool> {
        let parsed = Condition::parse(&people(), condition);
        let parsed = parsed.unwrap_or_else(|err| panic!("{condition}: {err}"));
        let row = Row {
            id: 1,
            values: Vec::new(),
        };
        let value = parsed.test(&row);
        value.unwrap_or_else(|err| panic!("{condition}: {err}"))
    }

    #[test]
    fn null_makes_a_condition_unknown_unless_the_rest_decides_it() {
        for (condition, value) in [
            ("1 IN (1)", Some(true)),
            ("1 IN (2)", Some(false)),
            ("1 IN (1, NULL)", Some(true)),
            ("1 IN (2, NULL)", None),
            ("NULL IN (1)", None),
            ("NULL IN (NULL)", None),
            ("1 NOT IN (1, NULL)", Some(false)),
            ("1 NOT IN (2, NULL)", None),
            ("1 NOT IN (2)", Some(true)),
            ("NULL NOT IN (1)", None),
            ("2 BETWEEN 1 AND 3", Some(true)),
            ("0 BETWEEN 1 AND 3", Some(false)),
            ("4 BETWEEN 1 AND 3", Some(false)),
            ("2 BETWEEN NULL AND 3", None),
            ("4 BETWEEN NULL AND 3", Some(false)),
            ("2 BETWEEN 1 AND NULL", None),
            ("0 BETWEEN 1 AND NULL", Some(false)),
            ("NULL BETWEEN 1 AND 3", None),
            ("4 NOT BETWEEN NULL AND 3", Some(true)),
            ("2 NOT BETWEEN NULL AND 3", None),
            ("2 NOT BETWEEN 1 AND 3", Some(false)),
            ("'a' LIKE 'a'", Some(true)),
            ("'a' NOT LIKE 'a'", Some(false)),
            ("NULL LIKE 'a'", None),
            ("'a' LIKE NULL", None),
            ("'a' NOT LIKE NULL", None),
            ("NULL NOT ILIKE NULL", None),
            ("1 + NULL = 1", None),
            ("(1 + NULL) IS NULL", Some(true)),
            ("NULL || 'a' = 'a'", None),
            ("-NULL = 1", None),
            ("NULL", None),
            ("NOT NULL", None),
            ("NULL AND false", Some(false)),
            ("NULL OR true", Some(true)),
        ] {
            assert_eq!(value_of(condition), value, "{condition}");
        }
    }

    #[test]
    fn functions_give_what_is_documented() {
        for condition in [
            "LOWER('AÇÃO') = 'ação' AND UPPER('ß') = 'SS'",
            "LENGTH('😀é') = 2 AND LENGTH('') = 0 AND LENGTH(x'00FF') = 2",
            "TRIM('  a b ') = 'a b'",
            "SUBSTR('abc', 2) = 'bc' AND SUBSTR('abc', 2, 1) = 'b'",
            "SUBSTR('abc', -2) = 'bc' AND SUBSTR('abc', -2, 1) = 'b'",
            "SUBSTR('abc', 4) = '' AND SUBSTR('abc', 9, 9) = '' AND SUBSTR('abc', 1, 0) = ''",
            "SUBSTR('abc', -5, 3) = 'a' AND SUBSTR('😀é', 2, 5) = 'é'",
            "SUBSTR('abc', 2, 9223372036854775807) = 'bc'",
            "SUBSTR('abc', -9223372036854775808) = 'abc'",
            "SUBSTRING('abc', 2, 1) = 'b' AND SUBSTRING('abc' FROM 2 FOR 1) = 'b'",
            "REPLACE('a-b-c', '-', '') = 'abc' AND REPLACE('abc', '', 'x') = 'abc'",
            "ABS(-5) = 5 AND ABS(-2.5) = 2.5 AND ABS(3) = 3",
            "COALESCE(NULL, 1, 2) = 1 AND COALESCE(NULL, NULL) IS NULL",
            "COALESCE(NULL, 1, 2.5) = 1 AND COALESCE(age, 0.5) IS NOT NULL",
            "COALESCE(1, 1 / 0) = 1",
            "NULLIF(1, 1) IS NULL AND NULLIF(1, 2) = 1 AND NULLIF(1, NULL) = 1",
            "NULLIF(NULL, 1) IS NULL AND NULLIF(1, 1.0) IS NULL",
            "CAST('12' AS INT) = 12 AND CAST(' 1.5 ' AS REAL) = 1.5",
            "CAST(12 AS TEXT) || '!' = '12!' AND CAST(2.0 AS INTEGER) = 2",
            "CAST(true AS VARCHAR(9)) = 'true' AND CAST('false' AS BOOLEAN) = false",
            "CAST(NULL AS INTEGER) IS NULL AND CAST(3 AS REAL) / 2 = 1.5",
            "LOWER(NULL) IS NULL AND REPLACE('a', NULL, 'b') IS NULL",
            "7 / 2 = 3 AND -7 / 2 = -3 AND 7 % 3 = 1 AND -7 % 3 = -1",
            "7.5 % 2 = 1.5 AND 1 - 2 - 3 = -4 AND 2 * 3 % 4 = 2 AND 8 / 2 / 2 = 2",
            "1 + 2 * 3 = 7 AND (1 + 2) * 3 = 9 AND 1 + 1.5 = 2.5",
            "-(5) = -5 AND - -5 = 5 AND 1 - -1 = 2 AND -(-5) = 5",
            "9223372036854775807 + 0.0 > 9e18",
            "-9223372036854775808 % -1 = 0",
            "'a' || 'b' || 'c' = 'abc' AND 'a' || CAST(1 + 1 AS TEXT) = 'a2'",
        ] {
            assert_eq!(value_of(condition), Some(true), "{condition}");
        }
    }

    #[test]
    fn what_has_no_value_is_an_error() {
        let table = people();
        for (condition, expected) in [
            ("1 / 0 = 1", "1 / 0 divides by zero"),
            ("1 % 0 = 1", "1 % 0 divides by zero"),
            ("1.5 / 0 = 1", "1.5 / 0 divides by zero"),
            ("1 % 0.0 = 1", "1 % 0.0 divides by zero"),
            (
                "9223372036854775807 + 1 = 1",
                "9223372036854775807 + 1 does not fit an INTEGER",
            ),
            ("-9223372036854775808 - 1 = 1", "does not fit an INTEGER"),
            ("4611686018427387904 * 2 = 1", "does not fit an INTEGER"),
            ("-9223372036854775808 / -1 = 1", "does not fit an INTEGER"),
            ("-(-9223372036854775808) = 1", "does not fit an INTEGER"),
            ("ABS(-9223372036854775808) = 1", "does not fit an INTEGER"),
            ("1e308 * 10 = 1", "does not fit a REAL"),
            ("1e-300 / 1e300 + 1e308 * 100 = 1", "does not fit a REAL"),
            (
                "CAST('abc' AS INTEGER) = 1",
                "\"abc\" cannot be read as INTEGER",
            ),
            ("CAST(2.5 AS INTEGER) = 1", "2.5 cannot be read as INTEGER"),
            ("CAST('x' AS BOOLEAN)", "cannot be read as BOOLEAN"),
            ("SUBSTR('a', 0) = 'a'", "cannot start at 0"),
            ("SUBSTR('a', 1, -1) = 'a'", "cannot take -1 characters"),
            ("'a' LIKE 'a!' ESCAPE '!'", "ends with its ESCAPE"),
            ("'b' NOT ILIKE 'a!' ESCAPE '!'", "ends with its ESCAPE"),
            (
                "COALESCE(9007199254740993, 0.5) = 1",
                "cannot be read as REAL",
            ),
            ("1 / (age - age) = 1 AND active", "1 / 0"),
        ] {
            let parsed = Condition::parse(&table, condition).unwrap();
            let err = parsed.matches(&table.rows[0]).expect_err(condition);
            assert!(matches!(err, FerrousDBError::Evaluation(_)), "{condition}");
            let err = err.to_string();
            assert!(err.contains(expected), "{condition}: {err}");
        }
        // What already decides it comes before what has no value.
        let decided = "active OR age < 30 OR age IS NULL OR 1 / 0 = 1";
        assert_eq!(select(decided).len(), 4);
        assert_eq!(value_of("false AND 1 / 0 = 1"), Some(false));
        assert_eq!(value_of("true OR 1 / 0 = 1"), Some(true));
        assert_eq!(value_of("1 IN (1, 1 / 0)"), Some(true));
    }

    #[test]
    fn operators_and_functions_refuse_the_wrong_types() {
        for (condition, expected) in [
            ("name + 1 = 2", "+ takes INTEGER or REAL, and name is TEXT"),
            ("1 + name = 2", "+ takes INTEGER or REAL, and name is TEXT"),
            ("1 + 2 + active = 2", "and active is BOOLEAN"),
            (
                "1 * age || 'x' = 'x'",
                "|| takes TEXT, and what is before it is INTEGER",
            ),
            ("age || 'x' = 'x'", "|| takes TEXT, and age is INTEGER"),
            ("'1' * 2 = 2", "* takes INTEGER or REAL, and '1' is TEXT"),
            ("-name = 1", "- takes INTEGER or REAL, and name is TEXT"),
            ("LOWER(age) = 'a'", "LOWER takes TEXT, and age is INTEGER"),
            ("LENGTH(age) = 1", "LENGTH takes TEXT or BLOB"),
            ("ABS(name) = 1", "ABS takes INTEGER or REAL"),
            ("SUBSTR(name, 'a') = 'a'", "SUBSTR takes INTEGER"),
            (
                "REPLACE(name, 'a', 1) = 'a'",
                "REPLACE takes TEXT, and 1 is INTEGER",
            ),
            (
                "COALESCE(name, age) = 'a'",
                "name is TEXT and age is INTEGER",
            ),
            (
                "NULLIF(age + 1, 'a') = 1",
                "Cannot compare age + 1 with 'a'",
            ),
            ("age LIKE '3%'", "LIKE takes TEXT, and age is INTEGER"),
            ("name ILIKE 3", "ILIKE takes TEXT, and 3 is INTEGER"),
            ("age + 1 = 'a'", "Cannot compare age + 1 with 'a'"),
            ("LOWER(name) = 5", "Cannot compare LOWER(name) with 5"),
            ("age + 1 IN (2, 'a')", "Cannot compare age + 1 with 'a'"),
            (
                "age + 1 BETWEEN 2 AND 'a'",
                "Cannot compare age + 1 with 'a'",
            ),
            ("(age = 1) = 1", "Cannot compare (age = 1) with 1"),
            (
                "CAST(active AS INTEGER) = 1",
                "active is BOOLEAN, which is never read as INTEGER",
            ),
            (
                "CAST(x'00' AS TEXT) = 'a'",
                "x'00' is BLOB, which is never read as TEXT",
            ),
            ("age + 1", "age + 1 is INTEGER, which is not a condition"),
            ("1", "1 is INTEGER, which is not a condition"),
            (
                "NOT name || 'a'",
                "name || 'a' is TEXT, which is not a condition",
            ),
            ("1 IN ('a')", "Cannot compare 1 with \"a\""),
        ] {
            let err = error(condition).to_string();
            assert!(err.contains(expected), "{condition}: {err}");
        }
        for condition in [
            "age IN ('abc')",
            "active IN (1)",
            "age BETWEEN 1 AND 'x'",
            "name IN (age)",
        ] {
            assert!(
                matches!(error(condition), FerrousDBError::TypeMismatch(_)),
                "{condition}"
            );
        }
        for condition in [
            "LOWER(height) = 'a'",
            "age + height = 1",
            "1 IN (height)",
            "t.age = 1",
        ] {
            assert!(
                matches!(error(condition), FerrousDBError::ColumnNotFound(_)),
                "{condition}"
            );
        }
    }

    #[test]
    fn long_chains_of_operators_are_computed_without_deep_recursion() {
        let sum = format!("age{} = 8030", " + 1 - 1 + 1".repeat(8000));
        assert_eq!(select(&sum), ["Alice"]);
        let product = format!("age{} = 30", " * 2 / 2 % 100".repeat(2000));
        assert_eq!(select(&product), ["Alice"]);
        let text = format!("LENGTH(name{}) = 5003", " || 'x'".repeat(5000));
        assert_eq!(select(&text), ["Bob"]);
        let list: Vec<String> = (0..20_000).map(|n| format!("{n} + 1")).collect();
        assert_eq!(select(&format!("age IN ({})", list.join(", "))).len(), 3);
    }

    /// A small generator of repeatable pseudo-random numbers (xorshift64).
    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % limit as u64) as usize
        }

        fn pick<'a>(&mut self, options: &[&'a str]) -> &'a str {
            options[self.below(options.len())]
        }

        fn name(&mut self) -> String {
            self.pick(&[
                "a", "b", "_c1", "é", "a b", "", "true", "NULL", "not", "select", "interval",
                "case", "any", "exists", "date", "x\"y", "\"", "'", "`", "a.b", "1a", "--", "\n",
            ])
            .to_string()
        }

        fn value(&mut self) -> DataType {
            const PIECES: [&str; 14] = [
                "'", "''", "\"", "\\", "\n", "\r", "\0", " ", "a", "é", "😀", "--", "/*", ";",
            ];
            match self.below(6) {
                0 => DataType::Boolean(self.below(2) == 0),
                1 => DataType::Integer([i64::MIN, -1, 0, 1, i64::MAX][self.below(5)]),
                _ => {
                    let pieces: Vec<&str> =
                        (0..self.below(5)).map(|_| self.pick(&PIECES)).collect();
                    DataType::Text(pieces.concat())
                }
            }
        }

        fn column(&mut self) -> Column {
            let qualifier = (self.below(6) == 0).then(|| self.name());
            Column {
                qualifier,
                ..Column::named(self.name())
            }
        }

        fn scalar(&mut self, depth: usize) -> Scalar {
            use scalar::{Collation, Function, Operator::*, Unary};
            match self.below(if depth == 0 { 8 } else { 17 }) {
                0 => Scalar::Null,
                1..=4 => Scalar::Column(self.column()),
                5..=7 => Scalar::Value(self.value()),
                8 => match self.scalar(depth - 1) {
                    // A number with a sign is a number.
                    Scalar::Value(DataType::Integer(number)) if number != i64::MIN => {
                        Scalar::Value(DataType::Integer(-number))
                    }
                    Scalar::Value(DataType::Text(_) | DataType::Boolean(_)) => Scalar::Null,
                    inner => Scalar::Negative(Box::new(inner)),
                },
                9 | 10 => {
                    let operators = match self.below(3) {
                        0 => vec![Add, Subtract],
                        1 => vec![Multiply, Divide, Remainder, Concatenate, Json, JsonValue],
                        _ => vec![BitAnd, BitOr, ShiftLeft, ShiftRight],
                    };
                    let first = Box::new(self.scalar(depth - 1));
                    let links = (0..1 + self.below(3)).map(|_| {
                        let operator = operators[self.below(operators.len())];
                        (operator, self.scalar(depth - 1))
                    });
                    Scalar::Chain(first, links.collect())
                }
                11 => {
                    let to = self.pick(&["INTEGER", "TEXT", "REAL", "BOOLEAN", "BLOB"]);
                    let to = crate::core::table::canonical_type(to).unwrap();
                    Scalar::Cast(Box::new(self.scalar(depth - 1)), to)
                }
                12 => {
                    let (function, most) = [
                        (Function::Lower, 1),
                        (Function::Upper, 1),
                        (Function::Length, 1),
                        (Function::Trim, 1),
                        (Function::Substr, 2),
                        (Function::Substr, 3),
                        (Function::Replace, 3),
                        (Function::Abs, 1),
                        (Function::Coalesce, 2),
                        (Function::Coalesce, 4),
                        (Function::NullIf, 2),
                        (Function::LTrim, 2),
                        (Function::Instr, 2),
                        (Function::Max, 3),
                        (Function::IfNull, 2),
                        (Function::Iif, 3),
                        (Function::TypeOf, 1),
                        (Function::Quote, 1),
                        (Function::Concat, 2),
                        (Function::Round, 2),
                        (Function::Char, 2),
                        (Function::JsonObject, 2),
                        (Function::Date, 2),
                    ][self.below(23)];
                    let arguments = (0..most).map(|_| self.scalar(depth - 1));
                    Scalar::Call(function, arguments.collect())
                }
                13 => {
                    let unary = [Unary::Plus, Unary::Complement][self.below(2)];
                    Scalar::Unary(unary, Box::new(self.scalar(depth - 1)))
                }
                14 => {
                    let collation = [Collation::Binary, Collation::NoCase, Collation::RTrim];
                    let collation = collation[self.below(3)];
                    Scalar::Collate(Box::new(self.scalar(depth - 1)), collation)
                }
                _ => match self.condition(depth - 1) {
                    // One on its own is the value itself.
                    Condition::Test(inner) => inner,
                    condition => Scalar::Condition(Box::new(condition)),
                },
            }
        }

        fn condition(&mut self, depth: usize) -> Condition {
            let parts = |random: &mut Self| {
                (0..2 + random.below(3))
                    .map(|_| random.condition(depth - 1))
                    .collect()
            };
            let inside = depth.saturating_sub(1);
            let negated = self.below(2) == 0;
            match self.below(if depth == 0 { 9 } else { 14 }) {
                0 => match self.scalar(inside) {
                    Scalar::Condition(condition) => *condition,
                    scalar => Condition::Test(scalar),
                },
                1 => Condition::IsNull {
                    operand: self.scalar(inside),
                    negated,
                },
                2 | 3 => {
                    use Comparison::*;
                    let comparison = [Eq, NotEq, Lt, LtEq, Gt, GtEq][self.below(6)];
                    let left = self.scalar(inside);
                    Condition::Compare(left, comparison, self.scalar(inside))
                }
                4 => Condition::Like {
                    operand: self.scalar(inside),
                    pattern: self.scalar(inside),
                    escape: [None, Some('!'), Some('\''), Some('"'), Some('é')][self.below(5)],
                    case: self.below(2) == 0,
                    negated,
                },
                5 => Condition::In {
                    operand: self.scalar(inside),
                    list: (0..1 + self.below(3))
                        .map(|_| self.scalar(inside))
                        .collect(),
                    negated,
                },
                6 => Condition::Between {
                    operand: self.scalar(inside),
                    low: self.scalar(inside),
                    high: self.scalar(inside),
                    negated,
                },
                // `a IS NULL` is read as what it is.
                7 => match (self.scalar(inside), self.scalar(inside), self.below(2) == 0) {
                    (operand, Scalar::Null, false) => Condition::IsNull { operand, negated },
                    (left, right, distinct) => Condition::Is {
                        left,
                        right,
                        negated,
                        distinct,
                    },
                },
                8 => Condition::Glob {
                    operand: self.scalar(inside),
                    pattern: self.scalar(inside),
                },
                9 | 10 => Condition::And(parts(self)),
                11 | 12 => Condition::Or(parts(self)),
                _ => Condition::Not(Box::new(self.condition(depth - 1))),
            }
        }

        fn row(&mut self, columns: usize) -> Row {
            let values = (0..columns).map(|_| (self.below(4) > 0).then(|| self.value()));
            Row {
                id: 1,
                values: values.collect(),
            }
        }
    }

    /// Says where the columns are, each at the place of its name.
    fn place(condition: &mut Condition, names: &[String]) {
        let placed = condition.change(&mut |scalar| {
            if let Scalar::Column(column) = scalar {
                let place = names.iter().position(|name| *name == column.name);
                column.slot = place.map(Slot::Column);
            }
            Ok(false)
        });
        placed.unwrap();
    }

    #[test]
    fn any_condition_is_read_back_the_way_it_was_written() {
        let mut random = Random(0x0dd_ba11);
        for _ in 0..3000 {
            let condition = random.condition(4);
            let text = condition
                .to_sql()
                .unwrap_or_else(|err| panic!("{:?}: {}", condition, err));
            let mut condition = condition;
            let mut read = read(&text).unwrap();
            assert_eq!(read, condition, "{}", text);

            let names: Vec<String> = condition.columns().into_iter().map(String::from).collect();
            for condition in [&mut read, &mut condition] {
                place(condition, &names);
            }
            for _ in 0..5 {
                let row = random.row(names.len());
                let values = [&read, &condition].map(|condition| {
                    let value = condition.test(&row);
                    value.map_err(|err| err.to_string())
                });
                assert_eq!(values[0], values[1], "{}", text);
            }
        }
    }

    #[test]
    fn a_condition_is_written_with_no_more_quotes_and_parentheses_than_needed() {
        for (written, kept) in [
            ("a>0 and b!=''", "a > 0 AND b <> ''"),
            ("((a = 1) OR ((b = 2 AND c)))", "a = 1 OR b = 2 AND c"),
            ("(a OR b) AND c", "(a OR b) AND c"),
            ("a AND (b AND c)", "a AND (b AND c)"),
            ("NOT (a = 1)", "NOT a = 1"),
            ("NOT (a OR NOT b)", "NOT (a OR NOT b)"),
            ("\"a\" = \"b c\"", "a = \"b c\""),
            ("`a` = 'it''s' ", "a = 'it''s'"),
            ("'a''''b' = \"x\"\"y\"", "'a''''b' = \"x\"\"y\""),
            ("\"true\" = true", "\"true\" = true"),
            ("a = -9223372036854775808", "a = -9223372036854775808"),
            ("(a) IS NOT NULL", "a IS NOT NULL"),
            ("null is null", "NULL IS NULL"),
            ("((a + b)) * (c - 1)", "(a + b) * (c - 1)"),
            ("(a * b) + (c / 1)", "a * b + c / 1"),
            ("a - (b - c) - d", "a - (b - c) - d"),
            ("(a - b) - c", "(a - b) - c"),
            ("a || (b || c)", "a || (b || c)"),
            ("-(a) + -(a * b) - -1", "-a + -(a * b) - -1"),
            ("- - a = - (5)", "-(-a) = -5"),
            (
                "lower( a )=Substring(b from 2 for 1)",
                "LOWER(a) = SUBSTR(b, 2, 1)",
            ),
            (
                "trim(a) = cast(b as varchar(3))",
                "TRIM(a) = CAST(b AS TEXT)",
            ),
            ("a not in (1,(2),b)", "a NOT IN (1, 2, b)"),
            ("a between (1) and 2 and b", "a BETWEEN 1 AND 2 AND b"),
            ("a not like 'x' escape '!'", "a NOT LIKE 'x' ESCAPE '!'"),
            ("a ilike '''' escape ''''", "a ILIKE '''' ESCAPE ''''"),
            ("not (a like 'x')", "NOT a LIKE 'x'"),
            ("(a) = ((b = c))", "a = (b = c)"),
            ("coalesce(a = 1, (b or c))", "COALESCE(a = 1, b OR c)"),
            ("((a + 1) is null)", "a + 1 IS NULL"),
            ("\"lower\" = lower(\"lower\")", "lower = LOWER(lower)"),
            ("t.a = \"t u\".b", "t.a = \"t u\".b"),
        ] {
            assert_eq!(read(written).unwrap().to_sql().unwrap(), kept);
        }
    }

    #[test]
    fn a_long_chain_is_handled_without_deep_recursion() {
        let terms: Vec<String> = (0..500).map(|n| format!("age = {}", n)).collect();

        assert_eq!(select(&terms.join(" OR ")), ["Alice", "Bob", "Carol"]);
        assert_eq!(select(&terms.join(" AND ")), Vec::<String>::new());
    }

    /// A table with a column or two of each type, and rows of what expressions
    /// fail on: nothing, zero, the largest numbers and texts that are no
    /// number.
    fn extremes() -> Table {
        let column = |name: &str, kind: &str| ColumnSchema::new(name.to_string(), kind.to_string());
        let schema = vec![
            column("n", "INTEGER"),
            column("m", "INTEGER"),
            column("s", "TEXT"),
            column("t", "TEXT"),
            column("b", "BOOLEAN"),
            column("x", "REAL"),
        ];
        let mut table = Table::new("extremes".to_string(), schema);
        let int = |number: i64| Some(DataType::Integer(number));
        let text = |text: &str| Some(DataType::Text(text.to_string()));
        let flag = |flag: bool| Some(DataType::Boolean(flag));
        let real = |number: f64| Real::new(number).map(DataType::Real);
        let (most, least) = (i64::MAX, i64::MIN);
        let rows = [
            vec![int(0), int(0), text(""), text(""), flag(true), real(0.0)],
            vec![
                int(1),
                int(-1),
                text("a"),
                text("A%"),
                flag(false),
                real(1.5),
            ],
            vec![
                int(most),
                int(least),
                text("1"),
                text("a!"),
                flag(true),
                real(1e308),
            ],
            vec![
                int(least),
                int(0),
                text("abc"),
                text("!"),
                flag(false),
                real(-1e308),
            ],
            vec![None, None, None, None, None, None],
            vec![
                int(-1),
                int(most),
                text("{\"a\": 1}"),
                text("$.a"),
                None,
                real(-0.5),
            ],
            vec![int(2), None, text(" 12 "), text("é😀"), flag(false), None],
        ];
        for values in rows {
            table.add_row(values).unwrap();
        }
        table
    }

    #[test]
    fn what_never_fails_is_told_from_what_may() {
        let table = extremes();
        let never_fails = |condition: &str| {
            let parsed = Condition::parse(&table, condition);
            let parsed = parsed.unwrap_or_else(|err| panic!("{condition}: {err}"));
            parsed.never_fails()
        };
        for condition in [
            // What a number that is written divides.
            "n IS m / 2",
            "n / 7 = 1",
            "n / -7 = 1",
            "n % 2 = 1",
            "n % -1 = 0",
            "x / 2 > 1.0",
            "x % 2 > 1.0",
            "n = 1",
            "x > n",
            "true",
            "1 = 2",
            "b",
            "NOT b",
            "s IS NULL",
            "s LIKE 'a%'",
            "s NOT ILIKE t",
            "s LIKE 'a!%' ESCAPE '!'",
            "n IN (1, m, NULL)",
            "n BETWEEN 1 AND m",
            "LENGTH(s) > 2",
            "LOWER(s) = UPPER(TRIM(t))",
            "SUBSTR(s, 1, 2) = 'ab'",
            "SUBSTR(s, -2) = 'ab'",
            "SUBSTR(s, 3, 0) = ''",
            "COALESCE(n, m, 0) = 1",
            "NULLIF(s, t) IS NULL",
            "CASE WHEN b THEN n ELSE m END = 1",
            "CASE n WHEN 1 THEN s ELSE t END = 'a'",
            "(n > 1) = b",
            "JSON_VALID(s)",
            "s < CURRENT_TIMESTAMP",
            "n = 1 AND (s = 'a' OR NOT b)",
            "n & m = 1",
            "n | m << 2 >> n = 0",
            "~n = 1",
            "+n = 1 AND +x > 1",
            "s GLOB 'a*'",
            "s NOT GLOB t",
            "s GLOB '['",
            "n IS m",
            "s IS NOT t",
            "NULL IS n",
            "s COLLATE NOCASE = 'a'",
            "s = t COLLATE RTRIM",
            "s COLLATE NOCASE IN ('a', t)",
            "s BETWEEN 'a' COLLATE NOCASE AND t",
            "LTRIM(s) = RTRIM(t, 'x') AND TRIM(s, t) = ''",
            "INSTR(s, t) = 1",
            "TYPEOF(n) = 'integer' AND TYPEOF(NULL) = 'null'",
            "IFNULL(n, m) = 1",
            "IIF(b, n, m) = 1 AND IIF(b, s) = 'a'",
            "MAX(n, m, 1) = 1 AND MIN(s, t) = 'a'",
            "SIGN(x) = 1 AND SIGN(n) = 0",
            "CEIL(x) > 1 AND CEILING(n) = 1 AND FLOOR(x) < 1",
            "ROUND(x) = 1 AND ROUND(n, 2) = 1",
            "CURRENT_DATE < s AND CURRENT_TIME < t",
        ] {
            assert!(never_fails(condition), "{condition}");
        }
        for condition in [
            "n + 1 = 2",
            "n / m = 1",
            "n % m = 0",
            "-n = 1",
            "(n + 1) IS NULL",
            "CAST(s AS INTEGER) = 1",
            "ABS(n) = 1",
            "s || t = 'a'",
            "LENGTH(s || t) = 1",
            "REPLACE(s, 'a', 'b') = 'b'",
            "HEX(s) = '61'",
            "SUBSTR(s, 0) = 'a'",
            "SUBSTR(s, n) = 'a'",
            "SUBSTR(s, 1, -1) = ''",
            "SUBSTR(s, 1, n) = ''",
            "s LIKE 'a!' ESCAPE '!'",
            "s LIKE t ESCAPE '!'",
            "JSON_EXTRACT(s, '$.a') = '1'",
            "JSON_TYPE(s) = 'object'",
            "RANDOMBLOB(n) = x'00'",
            "COALESCE(n, 0.5) = 1",
            "n IN (1, m + 1)",
            "n BETWEEN 1 AND m * 2",
            "n = 1 AND m / n = 1",
            "n = 1 OR 1 / m = 1",
            "NOT (n / m = 1)",
            "(n / m = 1) = b",
            "CASE WHEN n / m = 1 THEN 1 END = 1",
            "n + m & 1 = 1",
            "n & (m + 1) = 1",
            "~(n * 2) = 1",
            "s -> '$.a' = '1'",
            "s ->> 'a' = '1'",
            "ROUND(x, n) = 1",
            "SQRT(x) = 1",
            "POWER(n, m) = 1",
            "POW(n, 2) = 1",
            "MOD(n, m) = 1",
            "CHAR(n) = 'a'",
            "UNICODE(s) = 1",
            "QUOTE(s) = 'a'",
            "CONCAT(s, t) = 'a'",
            "CONCAT_WS(s, t) = 'a'",
            "PRINTF('%d', n) = '1'",
            "FORMAT(s) = '1'",
            "DATE(s) = 'a'",
            "STRFTIME('%Y', s) = '2024'",
            "JULIANDAY(x) > 1",
            "UNIXEPOCH(s) > 1",
            "TIME(s, t) = 'a'",
            "DATETIME('2024-01-01') = s",
            "JSON(s) = '{}'",
            "JSON_OBJECT('a', s) = '{}'",
            "JSON_ARRAY(s) = '[]'",
            "JSON_ARRAY_LENGTH(s) = 1",
            "IIF(b, n / m, 1) = 1",
            "MAX(n, m + 1) = 1",
            "s GLOB t || 'a'",
            "n IS m / n",
            "n / 0 = 1",
            "n % 0 = 1",
            "n / -1 = 1",
            "s COLLATE NOCASE = t || 'a'",
            "RANDOM() = 1",
        ] {
            assert!(!never_fails(condition), "{condition}");
        }
    }

    /// Expressions of the columns of [`extremes`] as SQL: a whole number, a
    /// text and a condition. Most are of the right types.
    impl Random {
        fn whole(&mut self, depth: usize) -> String {
            const LEAVES: [&str; 8] =
                ["n", "m", "0", "1", "-1", "2", "9223372036854775807", "NULL"];
            let Some(depth) = depth.checked_sub(1) else {
                return self.pick(&LEAVES).to_string();
            };
            match self.below(12) {
                0 => {
                    let operator = self.pick(&["+", "-", "*", "/", "%"]);
                    let left = self.whole(depth);
                    format!("({left}) {operator} ({})", self.whole(depth))
                }
                1 => format!("-({})", self.whole(depth)),
                2 => format!("ABS({})", self.whole(depth)),
                3 => format!("LENGTH({})", self.words(depth)),
                4 => format!("CAST({} AS INTEGER)", self.words(depth)),
                5 => {
                    let first = self.whole(depth);
                    format!("COALESCE({first}, {})", self.whole(depth))
                }
                6 => {
                    let first = self.whole(depth);
                    format!("NULLIF({first}, {})", self.whole(depth))
                }
                7 => {
                    let (when, then) = (self.holds(depth), self.whole(depth));
                    format!(
                        "CASE WHEN {when} THEN {then} ELSE {} END",
                        self.whole(depth)
                    )
                }
                8 => {
                    let operator = self.pick(&["&", "|", "<<", ">>"]);
                    let left = self.whole(depth);
                    format!("({left}) {operator} ({})", self.whole(depth))
                }
                9 => {
                    let unary = self.pick(&["~", "+"]);
                    format!("{unary}({})", self.whole(depth))
                }
                10 => match self.below(8) {
                    0 => format!("INSTR({}, {})", self.words(depth), self.words(depth)),
                    1 => format!("UNICODE({})", self.words(depth)),
                    2 => format!("MAX({}, {})", self.whole(depth), self.whole(depth)),
                    3 => format!("IFNULL({}, {})", self.whole(depth), self.whole(depth)),
                    4 => {
                        let when = self.holds(depth);
                        format!("IIF({when}, {}, {})", self.whole(depth), self.whole(depth))
                    }
                    5 => format!("SIGN({}) + CEIL({})", self.whole(depth), self.whole(depth)),
                    6 => format!("UNIXEPOCH({})", self.words(depth)),
                    _ => format!("JSON_ARRAY_LENGTH({})", self.words(depth)),
                },
                _ => self.pick(&LEAVES).to_string(),
            }
        }

        fn words(&mut self, depth: usize) -> String {
            const LEAVES: [&str; 8] = ["s", "t", "''", "'a'", "'A%'", "'1'", "'a!'", "NULL"];
            let Some(depth) = depth.checked_sub(1) else {
                return self.pick(&LEAVES).to_string();
            };
            match self.below(18) {
                0 => {
                    let function = self.pick(&["LOWER", "UPPER", "TRIM", "HEX"]);
                    format!("{function}({})", self.words(depth))
                }
                16 => match self.below(8) {
                    0 => {
                        let function = self.pick(&["LTRIM", "RTRIM", "TRIM"]);
                        format!("{function}({}, {})", self.words(depth), self.words(depth))
                    }
                    1 => format!("QUOTE({})", self.whole(depth)),
                    2 => format!("TYPEOF({})", self.whole(depth)),
                    3 => format!("CONCAT({}, {})", self.words(depth), self.words(depth)),
                    4 => {
                        let (between, first) = (self.words(depth), self.words(depth));
                        format!("CONCAT_WS({between}, {first}, {})", self.words(depth))
                    }
                    5 => format!("CHAR({})", self.whole(depth)),
                    6 => format!("PRINTF('%d', {})", self.whole(depth)),
                    _ => format!("DATE({})", self.words(depth)),
                },
                17 => match self.below(4) {
                    0 => format!("({}) -> '$.a'", self.words(depth)),
                    1 => format!("({}) ->> 'a'", self.words(depth)),
                    2 => format!("JSON({})", self.words(depth)),
                    _ => format!("JSON_OBJECT({}, {})", self.words(depth), self.words(depth)),
                },
                1 => {
                    let start = self.pick(&["1", "2", "-1", "-3", "0"]);
                    format!("SUBSTR({}, {start})", self.words(depth))
                }
                2 => {
                    let start = self.pick(&["1", "2", "-1", "0"]);
                    let count = self.pick(&["0", "1", "5", "-1"]);
                    format!("SUBSTR({}, {start}, {count})", self.words(depth))
                }
                3 => {
                    let text = self.words(depth);
                    format!("SUBSTR({text}, {})", self.whole(depth))
                }
                4 => {
                    let left = self.words(depth);
                    format!("({left}) || ({})", self.words(depth))
                }
                5 => {
                    let (text, from) = (self.words(depth), self.words(depth));
                    format!("REPLACE({text}, {from}, {})", self.words(depth))
                }
                6 => {
                    let first = self.words(depth);
                    format!("COALESCE({first}, {})", self.words(depth))
                }
                7 => format!("CAST({} AS TEXT)", self.whole(depth)),
                8 => format!("JSON_EXTRACT({}, '$.a')", self.words(depth)),
                9 => "CURRENT_TIMESTAMP".to_string(),
                10 => {
                    let when = self.holds(depth);
                    format!("CASE WHEN {when} THEN {} END", self.words(depth))
                }
                _ => self.pick(&LEAVES).to_string(),
            }
        }

        fn holds(&mut self, depth: usize) -> String {
            const LEAVES: [&str; 6] = ["b", "true", "n = 1", "s = 'a'", "n IS NULL", "x > 1"];
            let Some(depth) = depth.checked_sub(1) else {
                return self.pick(&LEAVES).to_string();
            };
            let compared = self.pick(&["=", "<>", "<", "<=", ">", ">="]);
            match self.below(21) {
                0 | 1 => {
                    let left = self.whole(depth);
                    format!("{left} {compared} {}", self.whole(depth))
                }
                18 => {
                    let glob = self.pick(&["GLOB", "NOT GLOB"]);
                    format!("({}) {glob} ({})", self.words(depth), self.words(depth))
                }
                19 => {
                    let is = self.pick(&["IS", "IS NOT"]);
                    match self.below(2) {
                        0 => format!("({}) {is} ({})", self.whole(depth), self.whole(depth)),
                        _ => format!("({}) {is} ({})", self.words(depth), self.words(depth)),
                    }
                }
                20 => {
                    let collation = self.pick(&["NOCASE", "RTRIM", "BINARY"]);
                    let left = self.words(depth);
                    format!(
                        "({left}) COLLATE {collation} {compared} {}",
                        self.words(depth)
                    )
                }
                2 | 3 => {
                    let left = self.words(depth);
                    format!("{left} {compared} {}", self.words(depth))
                }
                4 => format!("x {compared} {}", self.whole(depth)),
                5 | 6 => {
                    let like = self.pick(&["LIKE", "NOT LIKE", "ILIKE"]);
                    let escape = self.pick(&["", "", " ESCAPE '!'"]);
                    let text = self.words(depth);
                    format!("{text} {like} {}{escape}", self.words(depth))
                }
                7 => {
                    let (value, first) = (self.whole(depth), self.whole(depth));
                    format!("{value} IN ({first}, {})", self.whole(depth))
                }
                8 => {
                    let (value, low) = (self.whole(depth), self.whole(depth));
                    format!("{value} NOT BETWEEN {low} AND {}", self.whole(depth))
                }
                9 => format!("({}) IS NULL", self.words(depth)),
                10 => format!("({}) IS NOT NULL", self.whole(depth)),
                11 | 12 => {
                    let word = self.pick(&["AND", "OR"]);
                    let left = self.holds(depth);
                    format!("({left}) {word} ({})", self.holds(depth))
                }
                13 => format!("NOT ({})", self.holds(depth)),
                14 => format!("({}) = b", self.holds(depth)),
                15 => format!("JSON_VALID({})", self.words(depth)),
                _ => self.pick(&LEAVES).to_string(),
            }
        }
    }

    /// The rows that are left out by what never fails are not tested by the
    /// rest of a `WHERE`, so it must be true that it never fails.
    #[test]
    fn what_is_said_never_to_fail_has_a_value_for_every_row() {
        let table = extremes();
        let mut random = Random(0x5afe_5afe);
        let (mut sure, mut failed) = (0, 0);
        for _ in 0..8000 {
            let text = random.holds(3);
            // Not all of them are of the right types.
            let Ok(condition) = Condition::parse(&table, &text) else {
                continue;
            };
            let fails = table.rows.iter().any(|row| condition.test(row).is_err());
            if condition.never_fails() {
                assert!(!fails, "{text}");
                sure += 1;
            } else {
                failed += usize::from(fails);
            }
        }
        // Enough of both to tell.
        assert!(sure > 1500 && failed > 800, "{sure} {failed}");
    }
}
