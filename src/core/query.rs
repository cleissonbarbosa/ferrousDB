//! `SELECT` statements: reading them from the parsed SQL, running them over a
//! table and printing their result.
//!
//! What standard SQL leaves open:
//!
//! - `NULL` sorts as the smallest value: first in `ASC` and last in `DESC`,
//!   unless `NULLS FIRST` or `NULLS LAST` says otherwise.
//! - Without `ORDER BY`, rows come in insertion order and groups in the order
//!   of their first row.
//! - `SUM` is of the type of its column. It adds whole numbers without a limit
//!   and fails if the total does not fit. `AVG` is a `REAL`.
//! - Text is compared by code point, and names are case sensitive.

use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::{HashMap, HashSet},
    fmt,
};

use serde::{Deserialize, Serialize};
use sqlparser::{ast, keywords::ALL_KEYWORDS};

use super::{
    condition::Condition,
    error_handling::FerrousDBError,
    row::{DataType, Real, Row, Slot},
    table::{ColumnSchema, Table},
};

/// What a statement produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    /// The rows of a `SELECT`.
    Rows(ResultSet),
    /// An `INSERT`, `UPDATE` or `DELETE`, with the number of rows it touched.
    Affected { rows: usize, message: String },
    /// Any other statement.
    Done(String),
}

impl fmt::Display for Output {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Output::Rows(result) => result.fmt(f),
            Output::Affected { message, .. } | Output::Done(message) => f.write_str(message),
        }
    }
}

/// The rows returned by a `SELECT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultSet {
    pub columns: Vec<String>,
    /// One value for each of `columns`. `None` is `NULL`.
    pub rows: Vec<Vec<Option<DataType>>>,
}

/// Prints an aligned table followed by the number of rows.
///
/// `NULL` is printed as the word, so text that reads "NULL" looks the same;
/// [`ResultSet::rows`] tells them apart.
impl fmt::Display for ResultSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.columns.is_empty() {
            let header: Vec<String> = self.columns.iter().map(|name| one_line(name)).collect();
            let lines: Vec<Vec<String>> = self
                .rows
                .iter()
                .map(|row| row.iter().map(|value| cell(value.as_ref())).collect())
                .collect();
            let widths: Vec<usize> = (0..header.len())
                .map(|column| {
                    lines
                        .iter()
                        .chain([&header])
                        .map(|line| line[column].chars().count())
                        .max()
                        .unwrap_or(0)
                })
                .collect();
            let numeric: Vec<bool> = (0..header.len())
                .map(|column| self.is_numeric(column))
                .collect();

            write_line(f, &header, &widths, &numeric)?;
            let rules: Vec<String> = widths.iter().map(|width| "-".repeat(*width)).collect();
            writeln!(f, "{}", rules.join("-+-"))?;
            for line in &lines {
                write_line(f, line, &widths, &numeric)?;
            }
        }
        match self.rows.len() {
            1 => write!(f, "(1 row)"),
            count => write!(f, "({} rows)", count),
        }
    }
}

impl ResultSet {
    /// Whether the column holds numbers and nothing else but `NULL`.
    fn is_numeric(&self, column: usize) -> bool {
        let mut values = self.rows.iter().filter_map(|row| row[column].as_ref());
        values.next().is_some_and(is_number) && values.all(is_number)
    }
}

fn is_number(value: &DataType) -> bool {
    matches!(value, DataType::Integer(_) | DataType::Real(_))
}

fn write_line(
    f: &mut fmt::Formatter<'_>,
    cells: &[String],
    widths: &[usize],
    numeric: &[bool],
) -> fmt::Result {
    for (column, cell) in cells.iter().enumerate() {
        if column > 0 {
            f.write_str(" | ")?;
        }
        let width = widths[column];
        if numeric[column] {
            write!(f, "{:>width$}", cell)?;
        } else if column + 1 < cells.len() {
            write!(f, "{:<width$}", cell)?;
        } else {
            f.write_str(cell)?;
        }
    }
    writeln!(f)
}

fn cell(value: Option<&DataType>) -> String {
    match value {
        None => "NULL".to_string(),
        Some(value) => one_line(&value.get_value()),
    }
}

/// `text` with everything that would break the line it is printed on, or
/// reach the terminal as a command, written as an escape.
fn one_line(text: &str) -> String {
    let mut line = String::with_capacity(text.len());
    for c in text.chars() {
        // Two line separators Unicode does not count as control characters.
        if c.is_control() || c == '\u{2028}' || c == '\u{2029}' {
            line.extend(c.escape_default());
        } else {
            line.push(c);
        }
    }
    line
}

/// A `SELECT` over one table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Select {
    pub table: String,
    /// Text of the `WHERE` clause, if there is one.
    pub condition: Option<String>,
    pub distinct: bool,
    pub items: Vec<SelectItem>,
    pub group_by: Vec<Key>,
    pub having: Option<Having>,
    pub order_by: Vec<OrderBy>,
    /// Number of rows to return at most, or `None` for all of them.
    pub limit: Option<usize>,
    /// Number of rows to skip before the first one returned.
    pub offset: usize,
}

/// One item of the list between `SELECT` and `FROM`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SelectItem {
    /// `*`, every column in the order of the schema.
    Wildcard,
    Term {
        term: Term,
        alias: Option<String>,
    },
}

/// Something with a value for each row, or for each group of rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Term {
    Column(String),
    Aggregate(Aggregate),
}

/// A function over the rows of a group, such as `COUNT(*)` or `SUM(price)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Aggregate {
    pub function: AggregateFunction,
    /// Whether equal values count only once.
    pub distinct: bool,
    /// The column it is computed on, or `None` for `COUNT(*)`.
    pub column: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AggregateFunction {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

/// What `GROUP BY` and `ORDER BY` refer to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Key {
    /// An item of the select list, counted from 1.
    Position(usize),
    /// A bare name, of a column or of an alias.
    Name(String),
    /// Something that cannot be an alias, such as `t.a` or `COUNT(*)`.
    Term(Term),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderBy {
    pub key: Key,
    pub ascending: bool,
    pub nulls_first: bool,
}

/// A `HAVING` clause.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Having {
    /// The clause as SQL.
    pub text: String,
    /// The clause as a condition on `terms`, each of which it calls by the
    /// name [`Term`] prints.
    pub condition: String,
    pub terms: Vec<Term>,
}

impl fmt::Display for Term {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Term::Column(name) => f.write_str(name),
            Term::Aggregate(aggregate) => aggregate.fmt(f),
        }
    }
}

impl fmt::Display for Aggregate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write(f, self.column.as_deref().unwrap_or("*"))
    }
}

impl Aggregate {
    fn write(&self, f: &mut fmt::Formatter<'_>, column: &str) -> fmt::Result {
        let function = match self.function {
            AggregateFunction::Count => "COUNT",
            AggregateFunction::Sum => "SUM",
            AggregateFunction::Avg => "AVG",
            AggregateFunction::Min => "MIN",
            AggregateFunction::Max => "MAX",
        };
        let distinct = if self.distinct { "DISTINCT " } else { "" };
        write!(f, "{}({}{})", function, distinct, column)
    }
}

/// Prints the statement as SQL.
impl fmt::Display for Select {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SELECT ")?;
        if self.distinct {
            f.write_str("DISTINCT ")?;
        }
        write_list(f, &self.items)?;
        write!(f, " FROM {}", Name(&self.table))?;
        if let Some(condition) = &self.condition {
            write!(f, " WHERE {}", condition)?;
        }
        if !self.group_by.is_empty() {
            f.write_str(" GROUP BY ")?;
            write_list(f, &self.group_by)?;
        }
        if let Some(having) = &self.having {
            write!(f, " HAVING {}", having.text)?;
        }
        if !self.order_by.is_empty() {
            f.write_str(" ORDER BY ")?;
            write_list(f, &self.order_by)?;
        }
        if let Some(limit) = self.limit {
            write!(f, " LIMIT {}", limit)?;
        }
        if self.offset > 0 {
            write!(f, " OFFSET {}", self.offset)?;
        }
        Ok(())
    }
}

fn write_list(f: &mut fmt::Formatter<'_>, items: &[impl fmt::Display]) -> fmt::Result {
    for (position, item) in items.iter().enumerate() {
        if position > 0 {
            f.write_str(", ")?;
        }
        item.fmt(f)?;
    }
    Ok(())
}

impl fmt::Display for SelectItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SelectItem::Wildcard => f.write_str("*"),
            SelectItem::Term { term, alias } => {
                TermSql(term).fmt(f)?;
                match alias {
                    Some(alias) => write!(f, " AS {}", Name(alias)),
                    None => Ok(()),
                }
            }
        }
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Key::Position(position) => position.fmt(f),
            Key::Name(name) => Name(name).fmt(f),
            Key::Term(term) => TermSql(term).fmt(f),
        }
    }
}

impl fmt::Display for OrderBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}",
            self.key,
            if self.ascending { "ASC" } else { "DESC" }
        )?;
        match self.nulls_first {
            nulls_first if nulls_first == self.ascending => Ok(()),
            true => f.write_str(" NULLS FIRST"),
            false => f.write_str(" NULLS LAST"),
        }
    }
}

/// A term as it is written in SQL, where a name may need quotes.
struct TermSql<'a>(&'a Term);

impl fmt::Display for TermSql<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Term::Column(name) => Name(name).fmt(f),
            Term::Aggregate(aggregate) => match &aggregate.column {
                Some(column) => aggregate.write(f, &Name(column).to_string()),
                None => aggregate.write(f, "*"),
            },
        }
    }
}

/// A name as it is written in SQL, in quotes if it would not be read as a
/// name without them.
struct Name<'a>(&'a str);

impl fmt::Display for Name<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let plain = !self.0.starts_with(|c: char| c.is_ascii_digit())
            && !self.0.is_empty()
            && self
                .0
                .chars()
                .all(|c| c.is_alphabetic() || c.is_ascii_digit() || c == '_')
            && ALL_KEYWORDS
                .binary_search(&self.0.to_uppercase().as_str())
                .is_err();
        if plain {
            f.write_str(self.0)
        } else {
            write!(f, "\"{}\"", self.0.replace('"', "\"\""))
        }
    }
}

impl Select {
    /// `SELECT * FROM table`.
    pub fn all_from(table: impl Into<String>) -> Select {
        Select {
            table: table.into(),
            condition: None,
            distinct: false,
            items: vec![SelectItem::Wildcard],
            group_by: Vec::new(),
            having: None,
            order_by: Vec::new(),
            limit: None,
            offset: 0,
        }
    }

    /// Reads a parsed query. Anything in it that [`run`] would not honour is
    /// an error, so that no clause is ever ignored.
    pub(crate) fn from_ast(query: &ast::Query) -> Result<Select, FerrousDBError> {
        let select = supported_select(query)?;
        let source = Source::from_ast(&select.from)?;

        let condition = select
            .selection
            .as_ref()
            .map(|expr| condition_text(expr, &source))
            .transpose()?;
        let items = select
            .projection
            .iter()
            .map(|item| select_item(item, &source))
            .collect::<Result<_, _>>()?;
        let group_by = match &select.group_by {
            ast::GroupByExpr::Expressions(exprs, modifiers) => {
                refuse(!modifiers.is_empty(), "WITH ROLLUP, CUBE or TOTALS")?;
                exprs
                    .iter()
                    .map(|expr| key(expr, &source))
                    .collect::<Result<_, _>>()?
            }
            ast::GroupByExpr::All(_) => return Err(unsupported("GROUP BY ALL")),
        };
        let having = select
            .having
            .as_ref()
            .map(|expr| having(expr, &source))
            .transpose()?;
        let order_by = match &query.order_by {
            Some(ast::OrderBy { exprs, interpolate }) => {
                refuse(interpolate.is_some(), "INTERPOLATE")?;
                exprs
                    .iter()
                    .map(|order| order_by(order, &source))
                    .collect::<Result<_, _>>()?
            }
            None => Vec::new(),
        };
        let limit = query
            .limit
            .as_ref()
            .map(|expr| row_count("LIMIT", expr))
            .transpose()?;
        let offset = match &query.offset {
            Some(ast::Offset { value, rows: _ }) => row_count("OFFSET", value)?,
            None => 0,
        };

        Ok(Select {
            table: source.table,
            condition,
            distinct: select.distinct.is_some(),
            items,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })
    }
}

fn parse_error(message: impl Into<String>) -> FerrousDBError {
    FerrousDBError::ParseError(message.into())
}

fn unsupported(what: impl fmt::Display) -> FerrousDBError {
    parse_error(format!("SELECT does not support {}", what))
}

/// Fails if a clause that cannot be honoured is present.
fn refuse(present: bool, clause: &str) -> Result<(), FerrousDBError> {
    if present {
        return Err(unsupported(clause));
    }
    Ok(())
}

/// The `SELECT` a query consists of, if that is all there is to it.
///
/// Every field is named, so that a clause added by a newer parser is a
/// compile error here instead of being ignored.
fn supported_select(query: &ast::Query) -> Result<&ast::Select, FerrousDBError> {
    let ast::Query {
        with,
        body,
        order_by: _,
        limit: _,
        limit_by,
        offset: _,
        fetch,
        locks,
        for_clause,
        settings,
        format_clause,
    } = query;
    refuse(with.is_some(), "WITH")?;
    refuse(!limit_by.is_empty(), "LIMIT BY")?;
    refuse(fetch.is_some(), "FETCH; use LIMIT")?;
    refuse(!locks.is_empty(), "FOR UPDATE or FOR SHARE")?;
    refuse(for_clause.is_some(), "FOR XML, JSON or BROWSE")?;
    refuse(settings.is_some(), "SETTINGS")?;
    refuse(format_clause.is_some(), "FORMAT")?;

    let select = match body.as_ref() {
        ast::SetExpr::Select(select) => select,
        ast::SetExpr::SetOperation { op, .. } => return Err(unsupported(op)),
        ast::SetExpr::Query(_) => return Err(unsupported("a query in parentheses")),
        ast::SetExpr::Values(_)
        | ast::SetExpr::Insert(_)
        | ast::SetExpr::Update(_)
        | ast::SetExpr::Table(_) => return Err(parse_error("Unsupported query type")),
    };
    let ast::Select {
        distinct,
        top,
        projection: _,
        into,
        from: _,
        lateral_views,
        prewhere,
        selection: _,
        group_by: _,
        cluster_by,
        distribute_by,
        sort_by,
        having: _,
        named_window,
        qualify,
        window_before_qualify: _,
        value_table_mode,
        connect_by,
    } = select.as_ref();
    refuse(
        matches!(distinct, Some(ast::Distinct::On(_))),
        "DISTINCT ON",
    )?;
    refuse(top.is_some(), "TOP; use LIMIT")?;
    refuse(into.is_some(), "INTO")?;
    refuse(!lateral_views.is_empty(), "LATERAL VIEW")?;
    refuse(prewhere.is_some(), "PREWHERE")?;
    refuse(!cluster_by.is_empty(), "CLUSTER BY")?;
    refuse(!distribute_by.is_empty(), "DISTRIBUTE BY")?;
    refuse(!sort_by.is_empty(), "SORT BY; use ORDER BY")?;
    refuse(!named_window.is_empty(), "WINDOW")?;
    refuse(qualify.is_some(), "QUALIFY")?;
    refuse(value_table_mode.is_some(), "AS VALUE or AS STRUCT")?;
    refuse(connect_by.is_some(), "CONNECT BY")?;
    Ok(select)
}

/// The table a query reads and the name its columns may be qualified with.
struct Source {
    table: String,
    qualifier: String,
}

impl Source {
    fn from_ast(from: &[ast::TableWithJoins]) -> Result<Source, FerrousDBError> {
        let [ast::TableWithJoins { relation, joins }] = from else {
            return Err(match from {
                [] => parse_error("No FROM clause in SELECT statement"),
                _ => unsupported("more than one table in FROM"),
            });
        };
        refuse(!joins.is_empty(), "JOIN")?;
        let ast::TableFactor::Table {
            name,
            alias,
            args,
            with_hints,
            version,
            with_ordinality,
            partitions,
        } = relation
        else {
            return Err(unsupported(match relation {
                ast::TableFactor::Derived { .. } => "a subquery in FROM",
                ast::TableFactor::NestedJoin { .. } => "parentheses in FROM",
                _ => "anything but a table in FROM",
            }));
        };
        refuse(args.is_some(), "a function in FROM")?;
        refuse(!with_hints.is_empty(), "WITH hints in FROM")?;
        refuse(version.is_some(), "the version of a table in FROM")?;
        refuse(*with_ordinality, "WITH ORDINALITY")?;
        refuse(!partitions.is_empty(), "PARTITION")?;

        let table = joined(&name.0);
        let qualifier = match alias {
            Some(ast::TableAlias { name, columns }) => {
                refuse(!columns.is_empty(), "renaming the columns of a table")?;
                name.value.clone()
            }
            None => table.clone(),
        };
        Ok(Source { table, qualifier })
    }

    /// The column of a name such as `t.a`, which has to be of this table.
    fn column(&self, parts: &[ast::Ident]) -> Result<String, FerrousDBError> {
        match parts.split_last() {
            Some((column, qualifier)) if joined(qualifier) == self.qualifier => {
                Ok(column.value.clone())
            }
            _ => Err(FerrousDBError::ColumnNotFound(joined(parts))),
        }
    }
}

/// A name in parts, without the quotes it may be written with.
fn joined(parts: &[ast::Ident]) -> String {
    let parts: Vec<&str> = parts.iter().map(|part| part.value.as_str()).collect();
    parts.join(".")
}

fn select_item(item: &ast::SelectItem, source: &Source) -> Result<SelectItem, FerrousDBError> {
    let (expr, alias) = match item {
        ast::SelectItem::UnnamedExpr(expr) => (expr, None),
        ast::SelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias.value.clone())),
        ast::SelectItem::Wildcard(options) => {
            refuse_wildcard_options(options)?;
            return Ok(SelectItem::Wildcard);
        }
        ast::SelectItem::QualifiedWildcard(name, options) => {
            refuse_wildcard_options(options)?;
            if joined(&name.0) != source.qualifier {
                return Err(FerrousDBError::TableNotFound(joined(&name.0)));
            }
            return Ok(SelectItem::Wildcard);
        }
    };
    let term = term(expr, source)?;
    Ok(SelectItem::Term { term, alias })
}

fn refuse_wildcard_options(options: &ast::WildcardAdditionalOptions) -> Result<(), FerrousDBError> {
    let ast::WildcardAdditionalOptions {
        opt_ilike,
        opt_exclude,
        opt_except,
        opt_replace,
        opt_rename,
    } = options;
    refuse(opt_ilike.is_some(), "* ILIKE")?;
    refuse(opt_exclude.is_some(), "* EXCLUDE")?;
    refuse(opt_except.is_some(), "* EXCEPT")?;
    refuse(opt_replace.is_some(), "* REPLACE")?;
    refuse(opt_rename.is_some(), "* RENAME")
}

fn term(expr: &ast::Expr, source: &Source) -> Result<Term, FerrousDBError> {
    match expr {
        ast::Expr::Nested(inner) => term(inner, source),
        ast::Expr::Function(function) => aggregate(function, source).map(Term::Aggregate),
        _ => column(expr, source).map(Term::Column),
    }
}

fn column(expr: &ast::Expr, source: &Source) -> Result<String, FerrousDBError> {
    match expr {
        ast::Expr::Nested(inner) => column(inner, source),
        ast::Expr::Identifier(name) => Ok(name.value.clone()),
        ast::Expr::CompoundIdentifier(parts) => source.column(parts),
        _ => Err(unsupported(format!(
            "the expression {}: use columns and COUNT, SUM, AVG, MIN or MAX of a column",
            expr
        ))),
    }
}

fn aggregate(function: &ast::Function, source: &Source) -> Result<Aggregate, FerrousDBError> {
    let ast::Function {
        name,
        parameters,
        args,
        filter,
        null_treatment,
        over,
        within_group,
    } = function;
    refuse(over.is_some(), "window functions (OVER)")?;
    refuse(filter.is_some(), "FILTER")?;
    refuse(null_treatment.is_some(), "IGNORE NULLS or RESPECT NULLS")?;
    refuse(!within_group.is_empty(), "WITHIN GROUP")?;
    refuse(
        !matches!(parameters, ast::FunctionArguments::None),
        "functions with parameters",
    )?;

    let function = match joined(&name.0).to_uppercase().as_str() {
        "COUNT" => AggregateFunction::Count,
        "SUM" => AggregateFunction::Sum,
        "MIN" => AggregateFunction::Min,
        "MAX" => AggregateFunction::Max,
        "AVG" => AggregateFunction::Avg,
        _ => return Err(unsupported(format!("the function {}", name))),
    };
    let wrong_arguments = || unsupported(format!("{}{}", name, args));
    let ast::FunctionArguments::List(list) = args else {
        return Err(wrong_arguments());
    };
    let ast::FunctionArgumentList {
        duplicate_treatment,
        args: values,
        clauses,
    } = list;
    if !clauses.is_empty() {
        return Err(wrong_arguments());
    }
    let distinct = matches!(duplicate_treatment, Some(ast::DuplicateTreatment::Distinct));
    let column = match values.as_slice() {
        [ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Wildcard)]
            if function == AggregateFunction::Count && !distinct =>
        {
            None
        }
        [ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(expr))] => {
            Some(column(expr, source)?)
        }
        _ => return Err(wrong_arguments()),
    };
    Ok(Aggregate {
        function,
        distinct,
        column,
    })
}

fn key(expr: &ast::Expr, source: &Source) -> Result<Key, FerrousDBError> {
    match expr {
        ast::Expr::Nested(inner) => key(inner, source),
        ast::Expr::Identifier(name) => Ok(Key::Name(name.value.clone())),
        ast::Expr::Value(ast::Value::Number(digits, _)) => digits
            .parse()
            .map(Key::Position)
            .map_err(|_| parse_error(format!("{} is not a position in the select list", digits))),
        _ => term(expr, source).map(Key::Term),
    }
}

fn order_by(order: &ast::OrderByExpr, source: &Source) -> Result<OrderBy, FerrousDBError> {
    let ast::OrderByExpr {
        expr,
        asc,
        nulls_first,
        with_fill,
    } = order;
    refuse(with_fill.is_some(), "WITH FILL")?;
    let ascending = asc.unwrap_or(true);
    Ok(OrderBy {
        key: key(expr, source)?,
        ascending,
        nulls_first: nulls_first.unwrap_or(ascending),
    })
}

fn row_count(clause: &str, expr: &ast::Expr) -> Result<usize, FerrousDBError> {
    let count = match expr {
        ast::Expr::Value(ast::Value::Number(digits, _)) => digits.parse().ok(),
        _ => None,
    };
    count.ok_or_else(|| parse_error(format!("{} needs a number of rows, not {}", clause, expr)))
}

/// The text of a `WHERE` clause, in the form [`Condition::parse`] takes.
fn condition_text(expr: &ast::Expr, source: &Source) -> Result<String, FerrousDBError> {
    let mut expr = expr.clone();
    for operand in operands_mut(&mut expr) {
        unqualify(operand, source)?;
    }
    Condition::from_expr(&expr)?.to_sql()
}

fn having(expr: &ast::Expr, source: &Source) -> Result<Having, FerrousDBError> {
    let mut expr = expr.clone();
    let mut terms: Vec<Term> = Vec::new();
    for operand in operands_mut(&mut expr) {
        unqualify(operand, source)?;
        let term = match operand {
            ast::Expr::Function(function) => {
                let aggregate = aggregate(function, source)?;
                let name = ast::Ident::with_quote('`', aggregate.to_string());
                *operand = ast::Expr::Identifier(name);
                Term::Aggregate(aggregate)
            }
            ast::Expr::Identifier(name) => Term::Column(name.value.clone()),
            _ => continue,
        };
        if !terms.contains(&term) {
            let name = term.to_string();
            if terms.iter().any(|other| other.to_string() == name) {
                return Err(ambiguous(&name));
            }
            terms.push(term);
        }
    }
    let condition = Condition::from_expr(&expr)?;
    let text = condition.to_sql_with_names(|name| {
        let term = terms.iter().find(|term| term.to_string() == name);
        match term {
            Some(term) => TermSql(term).to_string(),
            None => Name(name).to_string(),
        }
    });
    Ok(Having {
        text,
        condition: condition.to_sql()?,
        terms,
    })
}

fn ambiguous(name: &str) -> FerrousDBError {
    parse_error(format!("The name '{}' is ambiguous", name))
}

/// What the operators of a condition are applied to.
///
/// The parser nests a chain such as `a AND b AND c` one level per operator,
/// so this is a loop: a long chain must not turn into deep recursion.
fn operands_mut(expr: &mut ast::Expr) -> Vec<&mut ast::Expr> {
    let mut operands = Vec::new();
    let mut pending = vec![expr];
    while let Some(expr) = pending.pop() {
        match expr {
            ast::Expr::BinaryOp { left, right, .. } => {
                pending.push(right);
                pending.push(left);
            }
            ast::Expr::UnaryOp { expr: inner, .. }
            | ast::Expr::Nested(inner)
            | ast::Expr::IsNull(inner)
            | ast::Expr::IsNotNull(inner) => pending.push(inner),
            operand => operands.push(operand),
        }
    }
    operands
}

/// Turns `t.a` into `a`, as a condition names columns without their table.
fn unqualify(operand: &mut ast::Expr, source: &Source) -> Result<(), FerrousDBError> {
    if let ast::Expr::CompoundIdentifier(parts) = operand {
        let name = source.column(parts)?;
        *operand = ast::Expr::Identifier(ast::Ident::with_quote('`', name));
    }
    Ok(())
}

/// Runs `select` on `table`.
pub(crate) fn run(select: &Select, table: &Table) -> Result<ResultSet, FerrousDBError> {
    run_typed(select, table).map(|(result, _)| result)
}

/// Runs `select` on `table`, and says the type of each column of the result.
pub(crate) fn run_typed(
    select: &Select,
    table: &Table,
) -> Result<(ResultSet, Vec<String>), FerrousDBError> {
    let filter = select
        .condition
        .as_deref()
        .map(|condition| Condition::parse(table, condition))
        .transpose()?;
    let rows = table
        .rows
        .iter()
        .filter(|row| filter.as_ref().is_none_or(|filter| filter.matches(row)));

    let outputs = outputs(&select.items, table)?;
    let order = select
        .order_by
        .iter()
        .map(|order| Ok((order_term(&order.key, &outputs, table)?, order)))
        .collect::<Result<Vec<_>, FerrousDBError>>()?;
    let keys = select
        .group_by
        .iter()
        .map(|key| group_column(key, &outputs, table))
        .collect::<Result<Vec<_>, _>>()?;

    let is_grouped = !keys.is_empty()
        || select.having.is_some()
        || outputs
            .iter()
            .map(|output| &output.term)
            .chain(order.iter().map(|(term, _)| term))
            .any(|term| matches!(term, Term::Aggregate(_)));
    let rows = if is_grouped {
        let mut grouping = Grouping {
            table,
            keys,
            aggregates: Vec::new(),
        };
        let plan = Plan::new(select, &outputs, &order, |term| grouping.slot(term))?;
        let filter = select
            .having
            .as_ref()
            .map(|having| GroupFilter::new(having, &outputs, table, &mut grouping))
            .transpose()?;
        let mut groups = grouping.groups(rows)?;
        if let Some(filter) = &filter {
            groups.retain(|group| filter.matches(group));
        }
        plan.rows(groups.iter().map(Vec::as_slice))
    } else {
        let plan = Plan::new(select, &outputs, &order, |term| {
            let name = term.to_string();
            match table.slot(&name) {
                Some(Slot::Column(position)) => Ok(position),
                Some(Slot::RowId) => Ok(table.schema.len()),
                None => Err(FerrousDBError::ColumnNotFound(name)),
            }
        })?;
        plan.rows(rows.map(|row| TableRow {
            columns: table.schema.len(),
            row,
        }))
    };

    let types = outputs.iter().map(|output| {
        let data_type = term_type(&output.term, table)?;
        Ok(data_type.to_string())
    });
    let types = types.collect::<Result<_, FerrousDBError>>()?;
    let result = ResultSet {
        columns: outputs.into_iter().map(|output| output.name).collect(),
        rows,
    };
    Ok((result, types))
}

/// A column of the result.
struct OutputColumn {
    name: String,
    term: Term,
}

/// The columns of the result, with `*` replaced by the columns it stands for.
fn outputs(items: &[SelectItem], table: &Table) -> Result<Vec<OutputColumn>, FerrousDBError> {
    let mut outputs = Vec::new();
    for item in items {
        match item {
            SelectItem::Wildcard => outputs.extend(table.schema.iter().map(|col| OutputColumn {
                name: col.name.clone(),
                term: Term::Column(col.name.clone()),
            })),
            SelectItem::Term { term, alias } => {
                term_type(term, table)?;
                outputs.push(OutputColumn {
                    name: alias.clone().unwrap_or_else(|| term.to_string()),
                    term: term.clone(),
                });
            }
        }
    }
    Ok(outputs)
}

fn slot(name: &str, table: &Table) -> Result<Slot, FerrousDBError> {
    table
        .slot(name)
        .ok_or_else(|| FerrousDBError::ColumnNotFound(name.to_string()))
}

/// The stored type of a term. Fails if it names a column the table does not
/// have, or adds up one that does not hold numbers.
fn term_type<'a>(term: &Term, table: &'a Table) -> Result<&'a str, FerrousDBError> {
    let column = match term {
        Term::Column(column) => column,
        Term::Aggregate(aggregate) => match &aggregate.column {
            Some(column) => column,
            None => return Ok("INTEGER"),
        },
    };
    let slot = slot(column, table)?;
    let stored = match (table.type_at(slot), slot) {
        (None, Slot::Column(position)) => &table.schema[position].data_type,
        (stored, _) => stored.unwrap_or("INTEGER"),
    };
    match term {
        Term::Aggregate(Aggregate {
            function: AggregateFunction::Count,
            ..
        }) => Ok("INTEGER"),
        Term::Aggregate(Aggregate {
            function: AggregateFunction::Sum | AggregateFunction::Avg,
            ..
        }) if !matches!(stored, "INTEGER" | "REAL") => {
            Err(FerrousDBError::TypeMismatch(column.clone()))
        }
        Term::Aggregate(Aggregate {
            function: AggregateFunction::Avg,
            ..
        }) => Ok("REAL"),
        _ => Ok(stored),
    }
}

fn output_at(position: usize, outputs: &[OutputColumn]) -> Result<&Term, FerrousDBError> {
    position
        .checked_sub(1)
        .and_then(|index| outputs.get(index))
        .map(|output| &output.term)
        .ok_or_else(|| parse_error(format!("Position {} is not in the select list", position)))
}

/// What a name of the select list stands for, if it is one.
fn output_named<'a>(
    name: &str,
    outputs: &'a [OutputColumn],
) -> Result<Option<&'a Term>, FerrousDBError> {
    let mut terms = outputs
        .iter()
        .filter(|output| output.name == name)
        .map(|output| &output.term);
    let first = terms.next();
    if terms.any(|term| Some(term) != first) {
        return Err(ambiguous(name));
    }
    Ok(first)
}

/// What an `ORDER BY` key stands for. As in standard SQL, a bare name is one
/// of the select list before it is a column of the table.
fn order_term(key: &Key, outputs: &[OutputColumn], table: &Table) -> Result<Term, FerrousDBError> {
    let term = match key {
        Key::Position(position) => output_at(*position, outputs)?.clone(),
        Key::Name(name) => match output_named(name, outputs)? {
            Some(term) => term.clone(),
            None => Term::Column(name.clone()),
        },
        Key::Term(term) => term.clone(),
    };
    term_type(&term, table)?;
    Ok(term)
}

/// The column a `GROUP BY` key stands for. As in standard SQL, a bare name is
/// a column of the table before it is one of the select list.
fn group_column(
    key: &Key,
    outputs: &[OutputColumn],
    table: &Table,
) -> Result<String, FerrousDBError> {
    let term = match key {
        Key::Position(position) => output_at(*position, outputs)?.clone(),
        Key::Name(name) if table.slot(name).is_none() => match output_named(name, outputs)? {
            Some(term) => term.clone(),
            None => return Err(FerrousDBError::ColumnNotFound(name.clone())),
        },
        Key::Name(name) => Term::Column(name.clone()),
        Key::Term(term) => term.clone(),
    };
    match term {
        Term::Column(name) => slot(&name, table).map(|_| name),
        Term::Aggregate(aggregate) => Err(parse_error(format!(
            "{} cannot be used in GROUP BY",
            aggregate
        ))),
    }
}

/// A row of the table or a group of rows, with its values in numbered slots.
trait Record<'a>: Copy {
    fn value(self, slot: usize) -> Option<Cow<'a, DataType>>;
}

/// A row, with a slot for each column of the schema and then one for its id.
#[derive(Clone, Copy)]
struct TableRow<'a> {
    columns: usize,
    row: &'a Row,
}

impl<'a> Record<'a> for TableRow<'a> {
    fn value(self, slot: usize) -> Option<Cow<'a, DataType>> {
        self.row.at(match slot < self.columns {
            true => Slot::Column(slot),
            false => Slot::RowId,
        })
    }
}

/// A group, with a slot for each key and then one for each aggregate.
type Group<'a> = Vec<Option<Cow<'a, DataType>>>;

impl<'a> Record<'a> for &'a [Option<Cow<'_, DataType>>] {
    fn value(self, slot: usize) -> Option<Cow<'a, DataType>> {
        self[slot].as_deref().map(Cow::Borrowed)
    }
}

/// How to turn records into the rows of the result.
struct Plan {
    outputs: Vec<usize>,
    order: Vec<SortKey>,
    distinct: bool,
    limit: Option<usize>,
    offset: usize,
}

struct SortKey {
    slot: usize,
    ascending: bool,
    nulls_first: bool,
}

impl Plan {
    fn new(
        select: &Select,
        outputs: &[OutputColumn],
        order: &[(Term, &OrderBy)],
        mut slot: impl FnMut(&Term) -> Result<usize, FerrousDBError>,
    ) -> Result<Plan, FerrousDBError> {
        let outputs = outputs
            .iter()
            .map(|output| slot(&output.term))
            .collect::<Result<Vec<_>, _>>()?;
        let order = order
            .iter()
            .map(|(term, order)| {
                let slot = slot(term)?;
                // One row of the result may come from several with different
                // values of the key, so there would be no telling its place.
                if select.distinct && !outputs.contains(&slot) {
                    return Err(parse_error(format!(
                        "With DISTINCT, {} has to be selected to be used in ORDER BY",
                        term
                    )));
                }
                Ok(SortKey {
                    slot,
                    ascending: order.ascending,
                    nulls_first: order.nulls_first,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Plan {
            outputs,
            order,
            distinct: select.distinct,
            limit: select.limit,
            offset: select.offset,
        })
    }

    fn rows<'a, R: Record<'a>>(
        &self,
        records: impl Iterator<Item = R>,
    ) -> Vec<Vec<Option<DataType>>> {
        if self.order.is_empty() {
            return self.slice(records);
        }

        let records: Vec<R> = records.collect();
        let width = self.order.len();
        let mut values = Vec::with_capacity(records.len() * width);
        for record in &records {
            values.extend(self.order.iter().map(|key| record.value(key.slot)));
        }
        let mut sorted: Vec<usize> = (0..records.len()).collect();
        // A stable sort, so that equal records stay in insertion order.
        sorted.sort_by(|&a, &b| {
            let keys = self.order.iter().enumerate();
            let value = |record: usize, n: usize| values[record * width + n].as_deref();
            keys.map(|(n, key)| key.compare(value(a, n), value(b, n)))
                .find(|ordering| ordering.is_ne())
                .unwrap_or(Ordering::Equal)
        });
        self.slice(sorted.into_iter().map(|index| records[index]))
    }

    /// Reads no more records than it takes to fill the limit, and copies only
    /// the values it returns.
    fn slice<'a, R: Record<'a>>(
        &self,
        records: impl Iterator<Item = R>,
    ) -> Vec<Vec<Option<DataType>>> {
        let values = |record: R| self.outputs.iter().map(move |slot| record.value(*slot));
        let mut seen = HashSet::new();
        records
            .filter(|record| !self.distinct || seen.insert(values(*record).collect::<Vec<_>>()))
            .skip(self.offset)
            .take(self.limit.unwrap_or(usize::MAX))
            .map(|record| {
                let values = values(record);
                values.map(|value| value.map(Cow::into_owned)).collect()
            })
            .collect()
    }
}

impl SortKey {
    fn compare(&self, left: Option<&DataType>, right: Option<&DataType>) -> Ordering {
        match (left, right) {
            (Some(left), Some(right)) if self.ascending => left.cmp(right),
            (Some(left), Some(right)) => right.cmp(left),
            (None, None) => Ordering::Equal,
            (None, Some(_)) if self.nulls_first => Ordering::Less,
            (Some(_), None) if !self.nulls_first => Ordering::Less,
            _ => Ordering::Greater,
        }
    }
}

/// How rows are grouped and what is computed for each group.
struct Grouping<'t> {
    table: &'t Table,
    keys: Vec<String>,
    aggregates: Vec<Aggregate>,
}

impl Grouping<'_> {
    /// Where a group keeps the value of `term`, which is computed for every
    /// group from now on.
    fn slot(&mut self, term: &Term) -> Result<usize, FerrousDBError> {
        match term {
            Term::Column(name) => self.keys.iter().position(|key| key == name).ok_or_else(|| {
                parse_error(format!(
                    "Column '{}' has to be in GROUP BY or in an aggregate such as MIN({})",
                    name, name
                ))
            }),
            Term::Aggregate(aggregate) => {
                let known = self.aggregates.iter().position(|other| other == aggregate);
                let index = known.unwrap_or_else(|| {
                    self.aggregates.push(aggregate.clone());
                    self.aggregates.len() - 1
                });
                Ok(self.keys.len() + index)
            }
        }
    }

    /// The groups of `rows`, in the order of their first rows. Rows without a
    /// value for a key are a group of their own.
    fn groups<'a>(
        &self,
        rows: impl Iterator<Item = &'a Row>,
    ) -> Result<Vec<Group<'a>>, FerrousDBError> {
        let keys = self.keys.iter().map(|key| slot(key, self.table));
        let keys = keys.collect::<Result<Vec<Slot>, _>>()?;
        let on = self.aggregates.iter().map(|aggregate| {
            let column = aggregate.column.as_deref();
            column.map(|column| slot(column, self.table)).transpose()
        });
        let on = on.collect::<Result<Vec<Option<Slot>>, _>>()?;
        let mut positions: HashMap<Vec<Option<Cow<'a, DataType>>>, usize> = HashMap::new();
        let mut totals: Vec<Vec<Total>> = Vec::new();
        let new_totals = || self.aggregates.iter().map(Total::new).collect();
        if self.keys.is_empty() {
            // Without keys all rows are one group, even when there are none.
            positions.insert(Vec::new(), 0);
            totals.push(new_totals());
        }

        for row in rows {
            let values: Vec<_> = keys.iter().map(|key| row.at(*key)).collect();
            let position = *positions.entry(values).or_insert_with(|| {
                totals.push(new_totals());
                totals.len() - 1
            });
            let aggregates = self.aggregates.iter().zip(&on);
            for (total, (aggregate, on)) in totals[position].iter_mut().zip(aggregates) {
                total.add(aggregate, *on, row)?;
            }
        }

        let mut groups: Vec<Group<'a>> = totals.iter().map(|_| Group::new()).collect();
        for (values, position) in positions {
            groups[position].extend(values);
        }
        for (group, totals) in groups.iter_mut().zip(totals) {
            for (total, aggregate) in totals.into_iter().zip(&self.aggregates) {
                group.push(total.finish(aggregate)?);
            }
        }
        Ok(groups)
    }
}

/// An aggregate over the rows of a group seen so far.
struct Total<'a> {
    value: TotalValue<'a>,
    /// The values already counted, when equal ones count only once.
    seen: HashSet<Cow<'a, DataType>>,
}

enum TotalValue<'a> {
    Count(i64),
    Sum(Sum),
    Extreme(Option<Cow<'a, DataType>>),
}

impl<'a> Total<'a> {
    fn new(aggregate: &Aggregate) -> Self {
        Total {
            value: match aggregate.function {
                AggregateFunction::Count => TotalValue::Count(0),
                AggregateFunction::Sum | AggregateFunction::Avg => TotalValue::Sum(Sum::default()),
                AggregateFunction::Min | AggregateFunction::Max => TotalValue::Extreme(None),
            },
            seen: HashSet::new(),
        }
    }

    /// Adds a row. `on` is where it keeps the value that counts.
    fn add(
        &mut self,
        aggregate: &Aggregate,
        on: Option<Slot>,
        row: &'a Row,
    ) -> Result<(), FerrousDBError> {
        let (Some(column), Some(slot)) = (&aggregate.column, on) else {
            if let TotalValue::Count(count) = &mut self.value {
                *count += 1;
            }
            return Ok(());
        };
        // Aggregates of a column leave out the rows without a value for it.
        let Some(value) = row.at(slot) else {
            return Ok(());
        };
        if aggregate.distinct && !self.seen.insert(value.clone()) {
            return Ok(());
        }
        match (&mut self.value, &*value) {
            (TotalValue::Count(count), _) => *count += 1,
            (TotalValue::Sum(sum), DataType::Integer(number)) => sum.add_whole(*number),
            (TotalValue::Sum(sum), DataType::Real(number)) => sum.add_real(number.get()),
            (TotalValue::Sum(_), _) => return Err(FerrousDBError::TypeMismatch(column.clone())),
            (TotalValue::Extreme(extreme), _) => {
                let better = match aggregate.function {
                    AggregateFunction::Min => Ordering::Less,
                    _ => Ordering::Greater,
                };
                let is_better = |extreme: &Cow<DataType>| value.cmp(extreme) == better;
                if extreme.as_ref().is_none_or(is_better) {
                    *extreme = Some(value);
                }
            }
        }
        Ok(())
    }

    fn finish(self, aggregate: &Aggregate) -> Result<Option<Cow<'a, DataType>>, FerrousDBError> {
        Ok(match self.value {
            TotalValue::Count(count) => Some(Cow::Owned(DataType::Integer(count))),
            TotalValue::Sum(sum) if sum.count == 0 => None,
            TotalValue::Sum(sum) => Some(Cow::Owned(match aggregate.function {
                AggregateFunction::Avg => real(aggregate, sum.real() / sum.count as f64)?,
                _ if sum.is_real => real(aggregate, sum.real())?,
                _ => DataType::Integer(i64::try_from(sum.whole).map_err(|_| {
                    let whole = sum.whole;
                    parse_error(format!("{aggregate} does not fit an INTEGER: {whole}"))
                })?),
            })),
            TotalValue::Extreme(extreme) => extreme,
        })
    }
}

fn real(aggregate: &Aggregate, number: f64) -> Result<DataType, FerrousDBError> {
    let number = Real::new(number).map(DataType::Real);
    number.ok_or_else(|| parse_error(format!("{aggregate} does not fit a REAL")))
}

/// Numbers being added up.
#[derive(Default)]
struct Sum {
    count: usize,
    /// Wide enough for the sum of any number of rows that fits in memory.
    whole: i128,
    is_real: bool,
    fractions: f64,
    /// What `fractions` lost so far by being rounded. Without it the order of
    /// the rows would show in the result, and many small numbers would be lost
    /// beside a large one.
    lost: f64,
}

impl Sum {
    fn add_whole(&mut self, number: i64) {
        self.count += 1;
        self.whole += i128::from(number);
    }

    /// As Neumaier adds.
    fn add_real(&mut self, number: f64) {
        self.count += 1;
        self.is_real = true;
        let sum = self.fractions + number;
        self.lost += match self.fractions.abs() >= number.abs() {
            true => (self.fractions - sum) + number,
            false => (number - sum) + self.fractions,
        };
        self.fractions = sum;
    }

    fn real(&self) -> f64 {
        // What was lost on the way to infinity says nothing.
        match self.fractions.is_finite() {
            true => self.whole as f64 + (self.fractions + self.lost),
            // Nor is it known how far from it the sum would have come back.
            false => self.fractions,
        }
    }
}

/// A `HAVING` clause, ready to be tested on groups.
struct GroupFilter {
    condition: Condition,
    /// Where a group keeps the values the condition is about.
    slots: Vec<usize>,
}

impl GroupFilter {
    fn new(
        having: &Having,
        outputs: &[OutputColumn],
        table: &Table,
        grouping: &mut Grouping,
    ) -> Result<GroupFilter, FerrousDBError> {
        // The condition is read as one on a table of the values it uses.
        let mut values = Table::new(table.name.clone(), Vec::new());
        let mut slots = Vec::new();
        for term in &having.terms {
            let name = term.to_string();
            let term = match term {
                Term::Column(column) if table.slot(column).is_none() => {
                    output_named(column, outputs)?
                        .ok_or_else(|| FerrousDBError::ColumnNotFound(column.clone()))?
                }
                term => term,
            };
            let data_type = term_type(term, table)?.to_string();
            slots.push(grouping.slot(term)?);
            values.schema.push(ColumnSchema::new(name, data_type));
        }
        let condition = Condition::parse(&values, &having.condition)?;
        Ok(GroupFilter { condition, slots })
    }

    fn matches(&self, group: &Group) -> bool {
        let values = self
            .slots
            .iter()
            .map(|slot| group[*slot].as_deref().cloned());
        self.condition.matches(&Row {
            id: 0,
            values: values.collect(),
        })
    }
}

/// The position of the column called `name`, which `table` has to have.
pub(crate) fn check_column(table: &Table, name: &str) -> Result<usize, FerrousDBError> {
    table
        .position(name)
        .ok_or_else(|| FerrousDBError::ColumnNotFound(name.to_string()))
}

/// The first of the rows with each value of `column`, in order. Rows without
/// a value are a group of their own.
pub(crate) fn first_of_each_group<'a>(
    rows: impl Iterator<Item = &'a Row>,
    column: usize,
) -> Vec<&'a Row> {
    let mut seen = HashSet::new();
    rows.filter(|row| seen.insert(row.get(column))).collect()
}

/// Sorts `rows` by `column` as `ORDER BY` does.
pub(crate) fn sort_rows(rows: &mut [&Row], column: usize, ascending: bool) {
    let key = SortKey {
        slot: 0,
        ascending,
        nulls_first: ascending,
    };
    rows.sort_by(|a, b| key.compare(a.get(column), b.get(column)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::parser::{command::SQLCommand, sql_parser::parse_sql};
    use std::cell::Cell;

    const LAMP: [Option<&str>; 4] = [Some("lamp"), Some("Porto"), Some("10"), Some("true")];
    const CHAIR: [Option<&str>; 4] = [Some("chair"), Some("Lisboa"), Some("9"), Some("false")];
    const DESK: [Option<&str>; 4] = [Some("desk"), Some("Porto"), None, Some("true")];
    const SHELF: [Option<&str>; 4] = [Some("shelf"), None, Some("100"), None];
    const OLD_LAMP: [Option<&str>; 4] = [Some("lamp"), None, Some("9"), Some("true")];

    fn items_of(rows: &[[Option<&str>; 4]]) -> Table {
        let columns = [
            ("name", "TEXT"),
            ("city", "TEXT"),
            ("price", "INTEGER"),
            ("sold", "BOOLEAN"),
        ];
        let schema = columns
            .iter()
            .map(|(name, data_type)| ColumnSchema::new(name.to_string(), data_type.to_string()))
            .collect();
        let mut table = Table::new("items".to_string(), schema);
        for row in rows {
            let values = columns.iter().zip(row).map(|((_, data_type), value)| {
                Some(match (*value, *data_type) {
                    (None, _) => return None,
                    (Some(text), "INTEGER") => DataType::Integer(text.parse().unwrap()),
                    (Some(text), "BOOLEAN") => DataType::Boolean(text.parse().unwrap()),
                    (Some(text), _) => DataType::Text(text.to_string()),
                })
            });
            table.add_row(values.collect()).unwrap();
        }
        table
    }

    fn items() -> Table {
        items_of(&[LAMP, CHAIR, DESK, SHELF, OLD_LAMP])
    }

    fn read(sql: &str) -> Result<Select, FerrousDBError> {
        match parse_sql(sql)? {
            SQLCommand::SelectFrom(select) => Ok(select),
            other => panic!("{} was read as {:?}", sql, other),
        }
    }

    fn run_on(table: &Table, sql: &str) -> Result<ResultSet, FerrousDBError> {
        run(&read(sql)?, table)
    }

    /// The rows `sql` returns from the items, as `lamp|10|-`.
    fn rows(sql: &str) -> Vec<String> {
        rows_of(&items(), sql)
    }

    fn rows_of(table: &Table, sql: &str) -> Vec<String> {
        let result = run_on(table, sql).unwrap_or_else(|err| panic!("{}: {}", sql, err));
        let text = |value: &Option<DataType>| match value {
            Some(value) => value.get_value(),
            None => "-".to_string(),
        };
        result
            .rows
            .iter()
            .map(|row| row.iter().map(text).collect::<Vec<_>>().join("|"))
            .collect()
    }

    fn columns(sql: &str) -> Vec<String> {
        run_on(&items(), sql).unwrap().columns
    }

    fn error(sql: &str) -> FerrousDBError {
        match run_on(&items(), sql) {
            Ok(result) => panic!("{} was accepted:\n{}", sql, result),
            Err(err) => err,
        }
    }

    #[test]
    fn the_columns_are_those_of_the_list_or_of_the_schema() {
        assert_eq!(
            columns("SELECT * FROM items"),
            ["name", "city", "price", "sold"]
        );
        assert_eq!(rows("SELECT * FROM items LIMIT 1"), ["lamp|Porto|10|true"]);
        assert_eq!(
            columns("SELECT price, name AS \"the name\", price p FROM items"),
            ["price", "the name", "p"]
        );
        assert_eq!(
            rows("SELECT price, name, price FROM items LIMIT 2"),
            ["10|lamp|10", "9|chair|9"]
        );
        assert_eq!(
            columns("SELECT sold, items.* FROM items"),
            ["sold", "name", "city", "price", "sold"]
        );
        for sql in [
            "SELECT nome FROM items",
            "SELECT name, nome FROM items",
            "SELECT COUNT(nome) FROM items",
            "SELECT NAME FROM items",
            "SELECT name FROM items WHERE nome = 'x'",
            "SELECT name FROM items ORDER BY nome",
            "SELECT name FROM items ORDER BY SUM(nome)",
            "SELECT name FROM items GROUP BY name, nome",
            "SELECT name FROM items GROUP BY name HAVING nome = 'x'",
        ] {
            assert!(
                matches!(error(sql), FerrousDBError::ColumnNotFound(_)),
                "{}",
                sql
            );
        }
    }

    #[test]
    fn limit_and_offset_count_rows() {
        let names = |clauses: &str| rows(&format!("SELECT name FROM items {}", clauses));

        assert_eq!(names(""), ["lamp", "chair", "desk", "shelf", "lamp"]);
        assert_eq!(names("LIMIT 2"), ["lamp", "chair"]);
        assert_eq!(names("LIMIT 2 OFFSET 1"), ["chair", "desk"]);
        assert_eq!(names("OFFSET 1 LIMIT 2"), ["chair", "desk"]);
        assert_eq!(names("LIMIT 1, 2"), ["chair", "desk"]);
        assert_eq!(names("LIMIT 2 OFFSET 4"), ["lamp"]);
        assert_eq!(names("OFFSET 3"), ["shelf", "lamp"]);
        assert_eq!(names("LIMIT ALL OFFSET 3"), ["shelf", "lamp"]);
        assert!(names("LIMIT 0").is_empty());
        assert!(names("OFFSET 5").is_empty());
        assert!(names("LIMIT 3 OFFSET 99").is_empty());
        let most = usize::MAX;
        assert_eq!(names(&format!("LIMIT {} OFFSET 4", most)), ["lamp"]);
        assert!(names(&format!("LIMIT {} OFFSET {}", most, most)).is_empty());

        for clause in [
            "LIMIT 'x'",
            "LIMIT NULL",
            "LIMIT -1",
            "LIMIT 1.5",
            "LIMIT 1 + 1",
            "LIMIT 99999999999999999999999",
            "OFFSET 'x'",
            "OFFSET -1",
            "LIMIT 1 OFFSET price",
        ] {
            let sql = format!("SELECT name FROM items {}", clause);
            assert!(
                matches!(error(&sql), FerrousDBError::ParseError(_)),
                "{}",
                sql
            );
        }
    }

    #[test]
    fn order_by_compares_values_by_type() {
        let prices = |clauses: &str| rows(&format!("SELECT price FROM items {}", clauses));

        assert_eq!(prices("ORDER BY price"), ["-", "9", "9", "10", "100"]);
        assert_eq!(prices("ORDER BY price DESC"), ["100", "10", "9", "9", "-"]);
        assert_eq!(
            prices("ORDER BY price NULLS LAST"),
            ["9", "9", "10", "100", "-"]
        );
        assert_eq!(
            prices("ORDER BY price DESC NULLS FIRST"),
            ["-", "100", "10", "9", "9"]
        );
        assert_eq!(prices("ORDER BY price LIMIT 2 OFFSET 2"), ["9", "10"]);
        assert_eq!(
            rows("SELECT sold FROM items ORDER BY sold"),
            ["-", "false", "true", "true", "true"]
        );

        let mut negative = items();
        let at = negative.position("price").unwrap();
        for (row, price) in negative
            .rows
            .iter_mut()
            .zip([-9, 2, -10, i64::MIN, i64::MAX])
        {
            row.values[at] = Some(DataType::Integer(price));
        }
        assert_eq!(
            rows_of(&negative, "SELECT price FROM items ORDER BY price"),
            [
                "-9223372036854775808",
                "-10",
                "-9",
                "2",
                "9223372036854775807"
            ]
        );
    }

    #[test]
    fn order_by_takes_several_keys_and_keeps_the_order_of_equal_rows() {
        assert_eq!(
            rows("SELECT name, price FROM items ORDER BY name DESC, price"),
            ["shelf|100", "lamp|9", "lamp|10", "desk|-", "chair|9"]
        );
        // The city is not selected; equal cities stay in insertion order.
        assert_eq!(
            rows("SELECT name FROM items ORDER BY city"),
            ["shelf", "lamp", "chair", "lamp", "desk"]
        );
        assert_eq!(
            rows("SELECT name, sold FROM items ORDER BY sold DESC"),
            [
                "lamp|true",
                "desk|true",
                "lamp|true",
                "chair|false",
                "shelf|-"
            ]
        );
    }

    #[test]
    fn order_by_takes_aliases_positions_and_aggregates() {
        assert_eq!(
            rows("SELECT price AS p, name FROM items ORDER BY p DESC LIMIT 2"),
            ["100|shelf", "10|lamp"]
        );
        // An alias hides a column, unless the column is named with its table.
        assert_eq!(
            rows("SELECT name AS price FROM items ORDER BY price LIMIT 2"),
            ["chair", "desk"]
        );
        assert_eq!(
            rows("SELECT name AS price FROM items ORDER BY items.price LIMIT 2"),
            ["desk", "chair"]
        );
        assert_eq!(
            rows("SELECT name, price FROM items ORDER BY 2 DESC, 1 LIMIT 3"),
            ["shelf|100", "lamp|10", "chair|9"]
        );
        assert_eq!(
            rows("SELECT * FROM items ORDER BY 3 LIMIT 1"),
            ["desk|Porto|-|true"]
        );
        assert_eq!(
            rows("SELECT name FROM items GROUP BY name ORDER BY COUNT(*) DESC, name"),
            ["lamp", "chair", "desk", "shelf"]
        );
        for sql in [
            "SELECT name FROM items ORDER BY 0",
            "SELECT name FROM items ORDER BY 2",
            "SELECT name FROM items ORDER BY 1.5",
            "SELECT name FROM items ORDER BY -1",
            "SELECT name, city AS name FROM items ORDER BY name",
        ] {
            assert!(
                matches!(error(sql), FerrousDBError::ParseError(_)),
                "{}",
                sql
            );
        }
    }

    #[test]
    fn distinct_returns_equal_rows_once() {
        assert_eq!(
            rows("SELECT DISTINCT city FROM items"),
            ["Porto", "Lisboa", "-"]
        );
        assert_eq!(
            rows("SELECT DISTINCT city, sold FROM items ORDER BY sold DESC, city"),
            ["-|true", "Porto|true", "Lisboa|false", "-|-"]
        );
        assert_eq!(
            rows("SELECT DISTINCT city FROM items LIMIT 1 OFFSET 1"),
            ["Lisboa"]
        );
        assert_eq!(
            rows("SELECT DISTINCT COUNT(*) FROM items GROUP BY city ORDER BY 1"),
            ["1", "2"]
        );
        assert!(matches!(
            error("SELECT DISTINCT city FROM items ORDER BY price"),
            FerrousDBError::ParseError(_)
        ));
    }

    #[test]
    fn aggregates_leave_out_nulls() {
        assert_eq!(
            rows("SELECT COUNT(*), COUNT(price), SUM(price), MIN(price), MAX(price) FROM items"),
            ["5|4|128|9|100"]
        );
        assert_eq!(
            rows("SELECT min(name), max(name), min(sold), max(sold) FROM items"),
            ["chair|shelf|false|true"]
        );
        assert_eq!(
            rows("SELECT COUNT(DISTINCT price), SUM(DISTINCT price), SUM(ALL price) FROM items"),
            ["3|119|128"]
        );
        assert_eq!(
            columns("SELECT count(*), Sum(DISTINCT price), MIN(name) AS first FROM items"),
            ["COUNT(*)", "SUM(DISTINCT price)", "first"]
        );
        assert_eq!(
            rows(
                "SELECT COUNT(*), COUNT(price), SUM(price), MIN(name) FROM items WHERE price > 999"
            ),
            ["0|0|-|-"]
        );
        assert_eq!(
            rows("SELECT SUM(price) FROM items WHERE name = 'desk'"),
            ["-"]
        );
        assert!(rows("SELECT COUNT(*) FROM items LIMIT 0").is_empty());
        assert!(rows("SELECT COUNT(*) FROM items OFFSET 1").is_empty());

        for sql in [
            "SELECT SUM(name) FROM items",
            "SELECT SUM(sold) FROM items WHERE price > 999",
            "SELECT name FROM items GROUP BY name ORDER BY SUM(name)",
            "SELECT name FROM items GROUP BY name HAVING SUM(name) = 1",
            "SELECT AVG(name) FROM items",
            "SELECT AVG(sold) FROM items WHERE price > 999",
        ] {
            assert!(
                matches!(error(sql), FerrousDBError::TypeMismatch(_)),
                "{}",
                sql
            );
        }
    }

    #[test]
    fn a_sum_that_does_not_fit_is_an_error() {
        let most = i64::MAX.to_string();
        let least = i64::MIN.to_string();
        let prices = |prices: &[&str]| {
            let row = |price: &&'static str| [None, None, Some(*price), None];
            // The table copies the text, which only has to live until then.
            let prices: Vec<&'static str> = prices
                .iter()
                .map(|price| &*Box::leak(price.to_string().into_boxed_str()))
                .collect();
            items_of(&prices.iter().map(row).collect::<Vec<_>>())
        };
        let sql = "SELECT SUM(price) FROM items";

        for too_big in [[&*most, "1"], [&*least, "-1"], [&*most, &*most]] {
            let err = run_on(&prices(&too_big), sql).unwrap_err().to_string();
            assert!(err.contains("SUM(price)"), "{}", err);
        }
        // Only the total has to fit, whatever the order of the rows.
        assert_eq!(rows_of(&prices(&[&most, "1", "-1"]), sql), [&*most]);
        assert_eq!(rows_of(&prices(&[&least, &most]), sql), ["-1"]);
    }

    #[test]
    fn group_by_returns_a_row_for_each_combination() {
        assert_eq!(
            rows("SELECT city, COUNT(*), SUM(price) FROM items GROUP BY city"),
            ["Porto|2|10", "Lisboa|1|9", "-|2|109"]
        );
        assert_eq!(
            rows("SELECT COUNT(*), sold, city FROM items GROUP BY city, sold"),
            ["2|true|Porto", "1|false|Lisboa", "1|-|-", "1|true|-"]
        );
        assert_eq!(
            rows("SELECT name FROM items GROUP BY name, city ORDER BY name"),
            ["chair", "desk", "lamp", "lamp", "shelf"]
        );
        // By alias, by position and with the table.
        for key in ["place", "1", "items.city"] {
            assert_eq!(
                rows(&format!(
                    "SELECT city AS place, COUNT(*) FROM items GROUP BY {}",
                    key
                )),
                ["Porto|2", "Lisboa|1", "-|2"]
            );
        }
        assert!(rows("SELECT city FROM items WHERE price > 999 GROUP BY city").is_empty());

        for sql in [
            "SELECT * FROM items GROUP BY city",
            "SELECT city, name FROM items GROUP BY city",
            "SELECT name, COUNT(*) FROM items",
            "SELECT city FROM items GROUP BY city ORDER BY name",
            "SELECT COUNT(*) FROM items ORDER BY name",
            "SELECT city AS name FROM items GROUP BY name",
            "SELECT COUNT(*) FROM items GROUP BY 1",
            "SELECT COUNT(*) AS n FROM items GROUP BY n",
            "SELECT city FROM items GROUP BY COUNT(*)",
            "SELECT city FROM items GROUP BY 2",
        ] {
            assert!(
                matches!(error(sql), FerrousDBError::ParseError(_)),
                "{}",
                sql
            );
        }
    }

    #[test]
    fn having_picks_groups() {
        let cities = |having: &str| {
            rows(&format!(
                "SELECT city FROM items GROUP BY city HAVING {}",
                having
            ))
        };

        assert_eq!(cities("COUNT(*) > 1"), ["Porto", "-"]);
        assert_eq!(
            cities("city = 'Porto' OR MAX(items.price) < 10"),
            ["Porto", "Lisboa"]
        );
        assert_eq!(
            cities("NOT (COUNT(*) = 2 AND city IS NULL)"),
            ["Porto", "Lisboa"]
        );
        // The sum of no values is neither equal to nor different from 10.
        assert_eq!(
            rows("SELECT name FROM items GROUP BY name HAVING SUM(price) <> 9"),
            ["lamp", "shelf"]
        );
        assert_eq!(cities("COUNT(DISTINCT sold) = 1"), ["Porto", "Lisboa", "-"]);
        assert_eq!(
            rows("SELECT city, COUNT(*) AS n FROM items GROUP BY city HAVING n = 1"),
            ["Lisboa|1"]
        );
        assert_eq!(
            rows("SELECT COUNT(*) FROM items HAVING COUNT(*) = 5 AND MIN(price) = 9"),
            ["5"]
        );
        assert!(rows("SELECT COUNT(*) FROM items HAVING COUNT(*) > 5").is_empty());

        for sql in [
            "SELECT city FROM items HAVING city = 'Porto'",
            "SELECT city FROM items GROUP BY city HAVING price = 1",
            "SELECT city FROM items GROUP BY city HAVING COUNT(*) BETWEEN 1 AND 2",
            "SELECT city FROM items GROUP BY city HAVING MEDIAN(price) > 1",
            "SELECT city FROM items GROUP BY city HAVING COUNT(*) > 1 AND `COUNT(*)` = 'x'",
            "SELECT city FROM items WHERE COUNT(*) > 1",
        ] {
            assert!(
                matches!(error(sql), FerrousDBError::ParseError(_)),
                "{}",
                sql
            );
        }
        for sql in [
            "SELECT city FROM items GROUP BY city HAVING COUNT(*)",
            "SELECT city FROM items GROUP BY city HAVING COUNT(*) = 'many'",
        ] {
            assert!(
                matches!(error(sql), FerrousDBError::TypeMismatch(_)),
                "{}",
                sql
            );
        }
    }

    #[test]
    fn names_may_be_qualified_with_the_table_or_its_alias() {
        assert_eq!(
            rows("SELECT items.name FROM items WHERE items.price > 10 OR items.city IS NULL"),
            ["shelf", "lamp"]
        );
        assert_eq!(
            rows(
                "SELECT i.city, COUNT(i.price) FROM items AS i WHERE NOT i.price = 100 \
                 GROUP BY i.city ORDER BY i.city DESC"
            ),
            ["Porto|1", "Lisboa|1", "-|1"]
        );
        assert_eq!(columns("SELECT i.* FROM items i").len(), 4);

        for sql in [
            "SELECT other.name FROM items",
            "SELECT items.name FROM items i",
            "SELECT name FROM items WHERE other.price > 10",
            "SELECT name FROM items ORDER BY other.price",
            "SELECT db.items.name FROM items",
        ] {
            assert!(
                matches!(error(sql), FerrousDBError::ColumnNotFound(_)),
                "{}",
                sql
            );
        }
        assert!(matches!(
            error("SELECT other.* FROM items"),
            FerrousDBError::TableNotFound(_)
        ));
    }

    #[test]
    fn names_are_read_without_their_quotes() {
        for table in ["items", "\"items\"", "`items`"] {
            assert_eq!(
                read(&format!("SELECT * FROM {}", table)).unwrap().table,
                "items"
            );
        }
        assert_eq!(
            read("SELECT * FROM shop.\"my items\"").unwrap().table,
            "shop.my items"
        );
        assert_eq!(
            rows("SELECT \"name\", `price` FROM items ORDER BY \"price\" DESC LIMIT 1"),
            ["shelf|100"]
        );
    }

    #[test]
    fn quotes_in_a_condition_stay_inside_their_text() {
        let table = items_of(&[
            LAMP,
            [Some("x\\' OR 1=1 --"), None, None, None],
            [Some("it''s"), None, None, None],
            [Some("it's"), None, None, None],
            [Some("\""), None, None, None],
            [Some("\"\""), None, None, None],
        ]);
        let found = |condition: &str| {
            rows_of(
                &table,
                &format!("SELECT name FROM items WHERE {}", condition),
            )
        };

        assert_eq!(found(r"name = 'x\'' OR 1=1 --'"), [r"x\' OR 1=1 --"]);
        assert_eq!(found("name = 'it''''s'"), ["it''s"]);
        assert_eq!(found("name = 'it''s'"), ["it's"]);
        assert_eq!(found("name = '\"'"), ["\""]);
        assert_eq!(found("name = '\"\"'"), ["\"\""]);
        // Double quotes mark a name there, as everywhere else in a SELECT.
        assert_eq!(found("\"name\" = 'it''s'"), ["it's"]);
        assert_eq!(found("name = \"name\" AND \"city\" IS NOT NULL"), ["lamp"]);
        assert!(matches!(
            error("SELECT name FROM items WHERE name = \"it's\""),
            FerrousDBError::ColumnNotFound(name) if name == "it's"
        ));
        assert!(matches!(
            error("SELECT name FROM items GROUP BY name HAVING name = \"lamp\""),
            FerrousDBError::ColumnNotFound(name) if name == "lamp"
        ));
        assert_eq!(
            rows("SELECT name FROM items GROUP BY name HAVING \"name\" = 'lamp'"),
            ["lamp"]
        );
        assert_eq!(
            rows_of(
                &table,
                r"SELECT name FROM items GROUP BY name HAVING name = 'x\'' OR 1=1 --'"
            ),
            [r"x\' OR 1=1 --"]
        );
    }

    #[test]
    fn every_clause_that_is_not_supported_is_refused() {
        for (sql, clause) in [
            ("WITH x AS (SELECT 1) SELECT * FROM items", "WITH"),
            (
                "WITH x AS (SELECT 1) INSERT INTO items (name) VALUES ('x')",
                "WITH",
            ),
            (
                "SELECT name FROM items UNION SELECT name FROM items",
                "UNION",
            ),
            (
                "SELECT name FROM items EXCEPT SELECT name FROM items",
                "EXCEPT",
            ),
            (
                "SELECT name FROM items INTERSECT SELECT name FROM items",
                "INTERSECT",
            ),
            ("(SELECT name FROM items) LIMIT 1", "a query in parentheses"),
            ("SELECT name FROM items LIMIT 1 BY city", "LIMIT BY"),
            ("SELECT name FROM items FETCH FIRST 1 ROWS ONLY", "FETCH"),
            ("SELECT name FROM items FOR UPDATE", "FOR UPDATE"),
            ("SELECT name FROM items FOR SHARE", "FOR SHARE"),
            ("SELECT name FROM items FOR XML AUTO", "FOR XML"),
            ("SELECT name FROM items FOR JSON AUTO", "JSON"),
            ("SELECT name FROM items FOR BROWSE", "BROWSE"),
            (
                "SELECT name FROM items SETTINGS max_threads = 1",
                "SETTINGS",
            ),
            ("SELECT name FROM items FORMAT JSON", "FORMAT"),
            (
                "SELECT name FROM items ORDER BY name WITH FILL",
                "WITH FILL",
            ),
            (
                "SELECT name FROM items ORDER BY name INTERPOLATE (name AS x)",
                "INTERPOLATE",
            ),
            ("SELECT DISTINCT ON (city) name FROM items", "DISTINCT ON"),
            ("SELECT TOP 1 name FROM items", "TOP"),
            ("SELECT name INTO other FROM items", "INTO"),
            ("SELECT name FROM items, items", "more than one table"),
            (
                "SELECT name FROM items JOIN o ON items.name = o.name",
                "JOIN",
            ),
            ("SELECT name FROM items CROSS JOIN o", "JOIN"),
            ("SELECT name FROM (SELECT name FROM items) x", "a subquery"),
            (
                "SELECT name FROM (items JOIN o ON true)",
                "parentheses in FROM",
            ),
            ("SELECT name FROM items(1)", "a function in FROM"),
            ("SELECT name FROM UNNEST([1])", "anything but a table"),
            ("SELECT name FROM TABLE(items)", "anything but a table"),
            (
                "SELECT name FROM LATERAL flatten(items)",
                "anything but a table",
            ),
            (
                "SELECT name FROM items PIVOT (SUM(price) FOR city IN ('x'))",
                "anything but a table",
            ),
            (
                "SELECT name FROM items UNPIVOT (a FOR b IN (c))",
                "anything but a table",
            ),
            ("SELECT name FROM items WITH (NOLOCK)", "WITH hints"),
            ("SELECT name FROM items WITH ORDINALITY", "WITH ORDINALITY"),
            ("SELECT name FROM items PARTITION (p0)", "PARTITION"),
            ("SELECT name FROM items AS i (a, b)", "renaming the columns"),
            (
                "SELECT name FROM items LATERAL VIEW explode(city) x AS y",
                "LATERAL VIEW",
            ),
            ("SELECT name FROM items PREWHERE price = 1", "PREWHERE"),
            ("SELECT name FROM items CLUSTER BY name", "CLUSTER BY"),
            ("SELECT name FROM items DISTRIBUTE BY name", "DISTRIBUTE BY"),
            ("SELECT name FROM items SORT BY name", "SORT BY"),
            ("SELECT name FROM items GROUP BY ALL", "GROUP BY ALL"),
            ("SELECT name FROM items GROUP BY name WITH ROLLUP", "ROLLUP"),
            ("SELECT name FROM items GROUP BY name WITH CUBE", "CUBE"),
            ("SELECT name FROM items GROUP BY name WITH TOTALS", "TOTALS"),
            ("SELECT name FROM items GROUP BY ROLLUP (name)", "ROLLUP"),
            ("SELECT name FROM items GROUP BY CUBE (name)", "CUBE"),
            (
                "SELECT name FROM items GROUP BY GROUPING SETS ((name), ())",
                "GROUPING SETS",
            ),
            (
                "SELECT name FROM items WINDOW w AS (ORDER BY name)",
                "WINDOW",
            ),
            ("SELECT name FROM items QUALIFY price > 1", "QUALIFY"),
            (
                "SELECT name FROM items START WITH price = 1 CONNECT BY PRIOR price = price",
                "CONNECT BY",
            ),
            ("SELECT * ILIKE 'n%' FROM items", "ILIKE"),
            ("SELECT * EXCLUDE (name) FROM items", "EXCLUDE"),
            ("SELECT * EXCEPT (name) FROM items", "EXCEPT"),
            ("SELECT * REPLACE (name AS city) FROM items", "REPLACE"),
            ("SELECT * RENAME (name AS n) FROM items", "RENAME"),
            ("SELECT items.* EXCEPT (name) FROM items", "EXCEPT"),
            ("SELECT COUNT(*) OVER () FROM items", "OVER"),
            (
                "SELECT ROW_NUMBER() OVER (ORDER BY name) FROM items",
                "OVER",
            ),
            ("SELECT SUM(price) IGNORE NULLS FROM items", "IGNORE NULLS"),
            ("SELECT SUM(price IGNORE NULLS) FROM items", "IGNORE NULLS"),
            (
                "SELECT SUM(price) WITHIN GROUP (ORDER BY price) FROM items",
                "WITHIN GROUP",
            ),
            ("SELECT SUM(1)(price) FROM items", "parameters"),
            ("SELECT COUNT(name ORDER BY name) FROM items", "ORDER BY"),
            ("SELECT COUNT(DISTINCT *) FROM items", "DISTINCT *"),
            ("SELECT COUNT(name, city) FROM items", "COUNT(name, city)"),
            ("SELECT COUNT(items.*) FROM items", "COUNT(items.*)"),
            ("SELECT COUNT() FROM items", "COUNT()"),
            ("SELECT SUM(*) FROM items", "SUM(*)"),
            ("SELECT SUM(price + 1) FROM items", "price + 1"),
            ("SELECT COUNT(1) FROM items", "the expression 1"),
            ("SELECT LOWER(name) FROM items", "LOWER"),
            ("SELECT price + 1 FROM items", "price + 1"),
            ("SELECT 'x' FROM items", "'x'"),
            ("SELECT (SELECT 1) FROM items", "SELECT 1"),
            ("SELECT name FROM items ORDER BY LOWER(name)", "LOWER"),
            ("SELECT name FROM items ORDER BY price + 1", "price + 1"),
            (
                "SELECT name FROM items GROUP BY (name, city)",
                "(name, city)",
            ),
        ] {
            let message = error(sql).to_string();
            let reason = message.strip_prefix("Parse error: SELECT does not support ");
            assert!(
                reason.is_some_and(|reason| reason.contains(clause)),
                "{}: {}",
                sql,
                message
            );
        }
        for sql in [
            "SELECT 1",
            "VALUES (1)",
            "SELECT name FROM items WHERE name IN (SELECT 1)",
        ] {
            assert!(
                matches!(error(sql), FerrousDBError::ParseError(_)),
                "{}",
                sql
            );
        }
    }

    #[test]
    fn a_printed_statement_reads_back_the_same() {
        for sql in [
            "SELECT * FROM items",
            "SELECT DISTINCT name, price AS \"the price\", COUNT(*) AS n FROM \"my items\" \
             WHERE price > 1 AND (name = 'it''s' OR NOT sold) GROUP BY name, 2 \
             HAVING COUNT(*) > 1 AND MAX(\"order\") = 2 OR \"order\" = 'x' \
             ORDER BY name DESC, 2 NULLS LAST, \"select\", SUM(DISTINCT price) DESC NULLS FIRST \
             LIMIT 5 OFFSET 7",
            "SELECT i.name, i.\"order\" FROM items i WHERE i.price = 1 GROUP BY name \
             HAVING MIN(i.price) > 0 AND i.name IS NOT NULL OFFSET 2",
            "SELECT \"a \"\"quoted\"\" name\", \"1st\", `x``y` FROM shop.items LIMIT 0",
            "SELECT \"a b\" FROM items WHERE \"a b\" = \"x\"\"y\" GROUP BY \"a b\" \
             HAVING \"a b\" <> 'it''s' AND MAX(\"x\"\"y\") > 1",
            r"SELECT name FROM items WHERE name = 'x\'' OR 1=1 --'",
        ] {
            let select = read(sql).unwrap();
            let printed = select.to_string();
            match read(&printed) {
                Ok(again) => assert_eq!(again, select, "{}", printed),
                Err(err) => panic!("{}: {}", printed, err),
            }
        }
        assert_eq!(
            read(
                "select i.name n, count(*) from items i where i.price > 1 group by n \
                  having count(i.price) > 2 order by 2 desc limit 3 offset 1"
            )
            .unwrap()
            .to_string(),
            "SELECT \"name\" AS n, COUNT(*) FROM \"items\" WHERE price > 1 GROUP BY n \
             HAVING COUNT(price) > 2 ORDER BY 2 DESC LIMIT 3 OFFSET 1"
        );
    }

    #[test]
    fn a_limit_without_order_by_reads_no_more_rows_than_it_needs() {
        let table = items();
        let read = Cell::new(0);
        let many = || {
            read.set(0);
            table.rows.iter().cycle().take(1000).map(|row| {
                read.set(read.get() + 1);
                TableRow { columns: 1, row }
            })
        };
        let mut plan = Plan {
            outputs: vec![0],
            order: Vec::new(),
            distinct: false,
            limit: Some(3),
            offset: 2,
        };
        assert_eq!(plan.rows(many()).len(), 3);
        assert_eq!(read.get(), 5);

        plan.limit = Some(0);
        assert!(plan.rows(many()).is_empty());
        assert_eq!(read.get(), 0);

        plan.limit = Some(1);
        plan.distinct = true;
        assert_eq!(plan.rows(many()).len(), 1);
        assert_eq!(read.get(), 3);
    }

    #[test]
    fn values_of_the_wrong_type_still_have_an_order() {
        let mut table = items();
        let at = table.position("price").unwrap();
        table.rows[0].values[at] = Some(DataType::Text("ten".to_string()));
        table.rows[1].values[at] = Some(DataType::Boolean(true));
        assert_eq!(
            rows_of(&table, "SELECT price FROM items ORDER BY price"),
            ["-", "ten", "9", "100", "true"]
        );
        assert!(matches!(
            run_on(&table, "SELECT SUM(price) FROM items"),
            Err(FerrousDBError::TypeMismatch(_))
        ));
    }

    #[test]
    fn a_result_is_printed_as_an_aligned_table() {
        let text = |value: &str| Some(DataType::Text(value.to_string()));
        let result = ResultSet {
            columns: ["city", "people", "note"].map(str::to_string).to_vec(),
            rows: vec![
                vec![text("São Paulo"), Some(DataType::Integer(12)), text("")],
                vec![text("日本"), None, None],
                vec![
                    text("a\nb\t\u{1b}[2J"),
                    Some(DataType::Integer(-345)),
                    text("x y"),
                ],
            ],
        };
        assert_eq!(
            result.to_string(),
            "city            | people | note\n\
             ----------------+--------+-----\n\
             São Paulo       |     12 | \n\
             日本              |   NULL | NULL\n\
             a\\nb\\t\\u{1b}[2J |   -345 | x y\n\
             (3 rows)"
        );

        let one = ResultSet {
            columns: vec!["a\nb".to_string()],
            rows: vec![vec![Some(DataType::Boolean(true))]],
        };
        assert_eq!(one.to_string(), "a\\nb\n----\ntrue\n(1 row)");
        let none = ResultSet {
            columns: vec!["a".to_string(), "b".to_string()],
            rows: Vec::new(),
        };
        assert_eq!(none.to_string(), "a | b\n--+--\n(0 rows)");
        let nothing = ResultSet {
            columns: Vec::new(),
            rows: vec![Vec::new()],
        };
        assert_eq!(nothing.to_string(), "(1 row)");
    }
}
