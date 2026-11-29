//! The conditions of `WHERE` and `CHECK`: reading them from SQL and writing
//! them back, checking them against a table and testing rows.

use std::{borrow::Cow, cmp::Ordering, collections::HashMap};

use sqlparser::ast::{BinaryOperator, Expr, UnaryOperator};
use sqlparser::tokenizer::Token;

use super::{
    error_handling::FerrousDBError,
    params,
    parser::{
        limits::{parse_within_limits, parser_error},
        sql_parser::literal,
    },
    row::{Real, Row, Slot},
    table::Table,
};
use crate::DataType;

/// A condition that a row either satisfies or not.
#[derive(Debug, PartialEq)]
pub(crate) enum Condition {
    Compare(Operand, Comparison, Operand),
    /// A BOOLEAN column on its own, as in `WHERE active`.
    Column(Column),
    /// `operand IS NULL`, or `operand IS NOT NULL` when `negated`. A row has
    /// no value for a column that was left out when the row was inserted.
    IsNull {
        operand: Operand,
        negated: bool,
    },
    /// True when every part is true.
    And(Vec<Condition>),
    /// True when at least one part is true.
    Or(Vec<Condition>),
    Not(Box<Condition>),
}

/// One side of a comparison.
#[derive(Debug, PartialEq)]
pub(crate) enum Operand {
    Column(Column),
    Value(DataType),
    Null,
}

/// A column that a condition names.
#[derive(Debug, PartialEq)]
pub(crate) struct Column {
    name: String,
    /// Where its values are, in a condition that is for a table. Without one
    /// the condition is never tested.
    slot: Option<Slot>,
}

impl Column {
    fn value<'a>(&self, row: &'a Row) -> Option<Cow<'a, DataType>> {
        row.at(self.slot?)
    }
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
    /// `age >= 18 AND name != 'Bob'`, for use on the rows of `table`.
    ///
    /// Fails if the text is not a condition this module supports, names a
    /// column the table does not have, or compares a column with a value that
    /// cannot be read as the column's type.
    pub(crate) fn parse(table: &Table, text: &str) -> Result<Condition, FerrousDBError> {
        read(text, Some(table))
    }

    /// The condition an already parsed expression stands for. It is not known
    /// which table it is for, so its columns and types are not checked.
    pub(crate) fn from_expr(expr: &Expr) -> Result<Condition, FerrousDBError> {
        build(expr, None)
    }

    /// The text of the condition, which [`Condition::parse`] reads back as the
    /// same condition. The SQL parser does not promise that of the text it
    /// writes: `'a''''b'` comes out as `'a''b'`.
    pub(crate) fn to_sql(&self) -> Result<String, FerrousDBError> {
        // Some names are only read as names when quoted, such as `true`.
        for quote_all_names in [false, true] {
            let text = self.to_sql_with_names(|name| sql_name(name, quote_all_names));
            if read(&text, None).is_ok_and(|condition| condition == *self) {
                return Ok(text);
            }
        }
        Err(FerrousDBError::ParseError(
            "The condition cannot be written as text".to_string(),
        ))
    }

    /// The text of the condition, with the columns written as `sql_name` says.
    pub(crate) fn to_sql_with_names(&self, sql_name: impl Fn(&str) -> String) -> String {
        let mut text = String::new();
        self.write(&mut text, &sql_name);
        text
    }

    fn write(&self, text: &mut String, sql_name: &dyn Fn(&str) -> String) {
        match self {
            Condition::Compare(left, comparison, right) => {
                left.write(text, sql_name);
                text.push_str(comparison.symbol());
                right.write(text, sql_name);
            }
            Condition::Column(column) => text.push_str(&sql_name(&column.name)),
            Condition::IsNull { operand, negated } => {
                operand.write(text, sql_name);
                text.push_str(if *negated { " IS NOT NULL" } else { " IS NULL" });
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

    fn write_grouped(&self, text: &mut String, sql_name: &dyn Fn(&str) -> String, grouped: bool) {
        if grouped {
            text.push('(');
        }
        self.write(text, sql_name);
        if grouped {
            text.push(')');
        }
    }

    /// The columns the condition names, in the order they are written.
    pub(crate) fn columns(&self) -> Vec<&str> {
        match self {
            Condition::Compare(left, _, right) => {
                left.column().into_iter().chain(right.column()).collect()
            }
            Condition::Column(column) => vec![&column.name],
            Condition::IsNull { operand, .. } => operand.column().into_iter().collect(),
            Condition::And(parts) | Condition::Or(parts) => {
                parts.iter().flat_map(Condition::columns).collect()
            }
            Condition::Not(inner) => inner.columns(),
        }
    }

    /// Gives columns other names, all at the same time.
    fn rename(&mut self, names: &HashMap<String, String>) {
        self.change_columns(&mut |column| {
            if let Some(new) = names.get(&column.name) {
                column.name.clone_from(new);
            }
        });
    }

    fn change_columns(&mut self, change: &mut dyn FnMut(&mut Column)) {
        match self {
            Condition::Compare(left, _, right) => {
                for operand in [left, right] {
                    if let Operand::Column(column) = operand {
                        change(column);
                    }
                }
            }
            Condition::IsNull {
                operand: Operand::Column(column),
                ..
            }
            | Condition::Column(column) => change(column),
            Condition::IsNull { .. } => {}
            Condition::And(parts) | Condition::Or(parts) => {
                for part in parts {
                    part.change_columns(change);
                }
            }
            Condition::Not(inner) => inner.change_columns(change),
        }
    }

    /// Whether `row` satisfies the condition.
    ///
    /// As in SQL, a comparison with a value the row does not have is neither
    /// true nor false, and a row is selected only when the condition is true.
    pub(crate) fn matches(&self, row: &Row) -> bool {
        self.test(row) == Some(true)
    }

    /// Whether the condition is false for `row`, as opposed to true or
    /// unknown. A CHECK refuses only the rows it is false for.
    pub(crate) fn is_false(&self, row: &Row) -> bool {
        self.test(row) == Some(false)
    }

    /// The condition on `row`, where `None` stands for "unknown".
    fn test(&self, row: &Row) -> Option<bool> {
        match self {
            Condition::Compare(left, comparison, right) => {
                let (left, right) = (left.value(row)?, right.value(row)?);
                let ordering = compare(&left, &right)?;
                Some(comparison.holds(ordering))
            }
            Condition::Column(column) => match *column.value(row)? {
                DataType::Boolean(value) => Some(value),
                _ => None,
            },
            Condition::IsNull { operand, negated } => {
                Some(operand.value(row).is_some() == *negated)
            }
            Condition::And(parts) => {
                let mut unknown = false;
                for part in parts {
                    match part.test(row) {
                        Some(false) => return Some(false),
                        Some(true) => {}
                        None => unknown = true,
                    }
                }
                if unknown {
                    None
                } else {
                    Some(true)
                }
            }
            Condition::Or(parts) => {
                let mut unknown = false;
                for part in parts {
                    match part.test(row) {
                        Some(true) => return Some(true),
                        Some(false) => {}
                        None => unknown = true,
                    }
                }
                if unknown {
                    None
                } else {
                    Some(false)
                }
            }
            Condition::Not(inner) => inner.test(row).map(|holds| !holds),
        }
    }
}

impl Operand {
    fn value<'a>(&'a self, row: &'a Row) -> Option<Cow<'a, DataType>> {
        match self {
            Operand::Column(column) => column.value(row),
            Operand::Value(value) => Some(Cow::Borrowed(value)),
            Operand::Null => None,
        }
    }

    fn column(&self) -> Option<&str> {
        match self {
            Operand::Column(column) => Some(&column.name),
            Operand::Value(_) | Operand::Null => None,
        }
    }

    fn write(&self, text: &mut String, sql_name: &dyn Fn(&str) -> String) {
        match self {
            Operand::Column(column) => text.push_str(&sql_name(&column.name)),
            Operand::Value(DataType::Text(value)) => {
                text.push('\'');
                text.push_str(&value.replace('\'', "''"));
                text.push('\'');
            }
            Operand::Value(value) => text.push_str(&value.get_value()),
            Operand::Null => text.push_str("NULL"),
        }
    }
}

/// A name as it is written in SQL: between double quotes, unless it can do
/// without them.
fn sql_name(name: &str, always_quoted: bool) -> String {
    let is_plain = !name.is_empty()
        && name
            .chars()
            .enumerate()
            .all(|(position, c)| c == '_' || c.is_alphabetic() || (position > 0 && c.is_numeric()));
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

    fn holds(self, ordering: Ordering) -> bool {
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

/// The text of a condition with other names for its columns, all changed at
/// the same time. Fails if it is not a condition.
pub fn rename_in_condition(
    text: &str,
    names: &HashMap<String, String>,
) -> Result<String, FerrousDBError> {
    let mut condition = read(text, None)?;
    condition.rename(names);
    condition.to_sql()
}

/// The columns a condition names, or none if it is not a condition.
pub fn columns_in_condition(text: &str) -> Vec<String> {
    let condition = read(text, None);
    condition.map_or_else(
        |_| Vec::new(),
        |condition| condition.columns().into_iter().map(String::from).collect(),
    )
}

/// Reads all of `text` as a condition, for `table` if there is one.
fn read(text: &str, table: Option<&Table>) -> Result<Condition, FerrousDBError> {
    parse_within_limits(text, |parser| {
        let expr = parser.parse_expr().map_err(parser_error)?;
        let next = parser.peek_token();
        if next.token != Token::EOF {
            return Err(FerrousDBError::ParseError(format!(
                "Unexpected {} after the condition \"{}\"",
                next.token, expr
            )));
        }
        build(&expr, table)
    })
}

/// Orders two values of the same type, or two numbers. Other values of
/// different types have no order, and no equality either.
fn compare(left: &DataType, right: &DataType) -> Option<Ordering> {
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

/// Turns the parsed expression into a condition. With a `table`, the columns
/// it names have to exist there and the values compared with them have to
/// fit their types.
fn build(expr: &Expr, table: Option<&Table>) -> Result<Condition, FerrousDBError> {
    match expr {
        Expr::Nested(inner) => build(inner, table),
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr: inner,
        } => Ok(Condition::Not(Box::new(build(inner, table)?))),
        Expr::BinaryOp {
            op: op @ (BinaryOperator::And | BinaryOperator::Or),
            ..
        } => {
            let parts = chain_operands(expr, op)
                .into_iter()
                .map(|part| build(part, table))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(match op {
                BinaryOperator::And => Condition::And(parts),
                _ => Condition::Or(parts),
            })
        }
        Expr::BinaryOp { left, op, right } => {
            let comparison = Comparison::from_operator(op).ok_or_else(|| unsupported(expr))?;
            let left = operand(left, table)?;
            let right = operand(right, table)?;
            let (left, right) = with_matching_types(left, right, table)?;
            Ok(Condition::Compare(left, comparison, right))
        }
        Expr::IsNull(inner) | Expr::IsNotNull(inner) => Ok(Condition::IsNull {
            operand: operand(inner, table)?,
            negated: matches!(expr, Expr::IsNotNull(_)),
        }),
        _ => {
            let name = column_name(expr).ok_or_else(|| unsupported(expr))?;
            let column = column(name, table)?;
            if column_type(table, &column).is_some_and(|declared| declared != "BOOLEAN") {
                return Err(FerrousDBError::TypeMismatch(column.name));
            }
            Ok(Condition::Column(column))
        }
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

/// The column an expression names, if it is a name. In a condition that is
/// what double quotes mark, unlike in the values of an `INSERT` or an
/// `UPDATE`: see [`literal`].
fn column_name(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Identifier(name) => Some(&name.value),
        _ => None,
    }
}

/// The column called `name`, which `table` has to have if there is one.
fn column(name: &str, table: Option<&Table>) -> Result<Column, FerrousDBError> {
    let slot = table.map(|table| {
        let slot = table.slot(name);
        slot.ok_or_else(|| FerrousDBError::ColumnNotFound(name.to_string()))
    });
    Ok(Column {
        name: name.to_string(),
        slot: slot.transpose()?,
    })
}

/// The stored type of `column`, when there is a table to look it up in.
fn column_type(table: Option<&Table>, column: &Column) -> Option<&'static str> {
    table?.type_at(column.slot?)
}

fn operand(expr: &Expr, table: Option<&Table>) -> Result<Operand, FerrousDBError> {
    match expr {
        Expr::Nested(inner) => operand(inner, table),
        _ if params::is_null(expr) => Ok(Operand::Null),
        _ => match column_name(expr) {
            Some(name) => Ok(Operand::Column(column(name, table)?)),
            None => literal(expr).map(Operand::Value),
        },
    }
}

/// Gives a value that is compared with a column the type of that column, so
/// that `age = '30'` finds the integer 30.
fn with_matching_types(
    left: Operand,
    right: Operand,
    table: Option<&Table>,
) -> Result<(Operand, Operand), FerrousDBError> {
    match (left, right) {
        (Operand::Column(column), Operand::Value(value)) => {
            let value = value_for_column(&column, value, table)?;
            Ok((Operand::Column(column), Operand::Value(value)))
        }
        (Operand::Value(value), Operand::Column(column)) => {
            let value = value_for_column(&column, value, table)?;
            Ok((Operand::Value(value), Operand::Column(column)))
        }
        // Values of different types are never equal nor ordered, so a CHECK
        // that compares them would accept every row.
        (Operand::Column(left), Operand::Column(right)) => {
            let types = (column_type(table, &left), column_type(table, &right));
            match types {
                (Some(left_type), Some(right_type)) if !comparable(left_type, right_type) => {
                    Err(FerrousDBError::TypeMismatch(left.name))
                }
                _ => Ok((Operand::Column(left), Operand::Column(right))),
            }
        }
        (Operand::Value(left), Operand::Value(right)) => {
            if !comparable(left.get_type(), right.get_type()) {
                return Err(FerrousDBError::ParseError(format!(
                    "Cannot compare {} with {}",
                    left, right
                )));
            }
            Ok((Operand::Value(left), Operand::Value(right)))
        }
        // A comparison with NULL is unknown whatever it is compared with.
        operands @ ((Operand::Null, _) | (_, Operand::Null)) => Ok(operands),
    }
}

/// Whether values of these types can be compared: they are of the same one or
/// numbers.
fn comparable(left: &str, right: &str) -> bool {
    let is_number = |one: &str| matches!(one, "INTEGER" | "REAL");
    left == right || (is_number(left) && is_number(right))
}

/// Reads `value` as the type of `column`, failing if it cannot be. A number
/// that is compared with numbers is left as it is.
fn value_for_column(
    column: &Column,
    value: DataType,
    table: Option<&Table>,
) -> Result<DataType, FerrousDBError> {
    let Some(declared) = column_type(table, column) else {
        return Ok(value);
    };
    if comparable(declared, value.get_type()) {
        return Ok(value);
    }
    converted(declared, value).ok_or_else(|| FerrousDBError::TypeMismatch(column.name.clone()))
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
        "Unsupported condition \"{}\": use =, !=, <, <=, >, >=, IS NULL, AND, OR, NOT and parentheses",
        expr
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ColumnSchema;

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
            .filter(|row| parsed.matches(row))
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
            .map(|row| condition.is_false(row))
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
            "name LIKE 'A%'",
            "age IN (25, 30)",
            "age BETWEEN 1 AND 50",
            "age + 1 = 31",
            "age = 1e999",
            "age = x'0'",
            "lower(name) = 'alice'",
            "true",
        ] {
            assert!(
                matches!(error(condition), FerrousDBError::ParseError(_)),
                "{}",
                condition
            );
        }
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
            Column {
                name: self.name(),
                slot: None,
            }
        }

        fn operand(&mut self) -> Operand {
            match self.below(8) {
                0 => Operand::Null,
                1..=4 => Operand::Column(self.column()),
                _ => Operand::Value(self.value()),
            }
        }

        fn condition(&mut self, depth: usize) -> Condition {
            let parts = |random: &mut Self| {
                (0..2 + random.below(3))
                    .map(|_| random.condition(depth - 1))
                    .collect()
            };
            match self.below(if depth == 0 { 4 } else { 9 }) {
                0 => Condition::Column(self.column()),
                1 => Condition::IsNull {
                    operand: self.operand(),
                    negated: self.below(2) == 0,
                },
                2 | 3 => {
                    use Comparison::*;
                    let comparison = [Eq, NotEq, Lt, LtEq, Gt, GtEq][self.below(6)];
                    loop {
                        // Values of different types cannot be compared.
                        match (self.operand(), self.operand()) {
                            (Operand::Value(left), Operand::Value(right))
                                if !comparable(left.get_type(), right.get_type()) => {}
                            (left, right) => break Condition::Compare(left, comparison, right),
                        }
                    }
                }
                4 | 5 => Condition::And(parts(self)),
                6 | 7 => Condition::Or(parts(self)),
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
        condition.change_columns(&mut |column| {
            let place = names.iter().position(|name| *name == column.name);
            column.slot = place.map(Slot::Column);
        });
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
            let mut read = read(&text, None).unwrap();
            assert_eq!(read, condition, "{}", text);

            let names: Vec<String> = condition.columns().into_iter().map(String::from).collect();
            for condition in [&mut read, &mut condition] {
                place(condition, &names);
            }
            for _ in 0..5 {
                let row = random.row(names.len());
                assert_eq!(read.test(&row), condition.test(&row), "{}", text);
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
        ] {
            assert_eq!(read(written, None).unwrap().to_sql().unwrap(), kept);
        }
    }

    #[test]
    fn a_long_chain_is_handled_without_deep_recursion() {
        let terms: Vec<String> = (0..500).map(|n| format!("age = {}", n)).collect();

        assert_eq!(select(&terms.join(" OR ")), ["Alice", "Bob", "Carol"]);
        assert_eq!(select(&terms.join(" AND ")), Vec::<String>::new());
    }
}
