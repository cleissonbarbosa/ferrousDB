//! `SELECT` statements: reading them from the parsed SQL, running them over
//! tables and printing their result.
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

mod row_by_row;

use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::{HashMap, HashSet},
    fmt,
    ops::Bound,
};

use serde::{Deserialize, Serialize};
use sqlparser::{ast, keywords::ALL_KEYWORDS};

use crate::core::{
    advanced_sql,
    aggregate::{Aggregate, Total},
    condition::Condition,
    error_handling::FerrousDBError,
    explain::{Step, Told, Words},
    filter::{self, Found},
    index::Index,
    join::{HowFound, Joining, Source, Sources},
    names,
    row::{DataType, Row, Slot},
    scalar::{AsWritten, Collation, Column, Columns, Kind, Names, Record, Scalar},
    stop,
    table::{Constraint, Table},
    wanted::Wanted,
};

mod joined;

use joined::RankedGroups;
pub(crate) use joined::RankedSink;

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
        // By hand: the formatter panics on a width above 65535.
        let padding = widths[column].saturating_sub(cell.chars().count());
        let spaces = || " ".repeat(padding);
        if numeric[column] {
            f.write_str(&spaces())?;
            f.write_str(cell)?;
        } else if column + 1 < cells.len() {
            f.write_str(cell)?;
            f.write_str(&spaces())?;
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

/// A `SELECT`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Select {
    /// What it reads, if it reads something.
    pub from: Option<Relation>,
    pub joins: Vec<Join>,
    /// Text of the `WHERE` clause, if there is one.
    pub condition: Option<String>,
    pub distinct: bool,
    pub items: Vec<SelectItem>,
    pub group_by: Vec<Key>,
    /// Text of the `HAVING` clause, if there is one.
    pub having: Option<String>,
    pub order_by: Vec<OrderBy>,
    /// Number of rows to return at most, or `None` for all of them.
    pub limit: Option<usize>,
    /// Number of rows to skip before the first one returned.
    pub offset: usize,
}

/// A table or a view in the `FROM` of a `SELECT`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relation {
    pub table: String,
    /// What the `SELECT` calls it, if it is not its name.
    pub alias: Option<String>,
}

impl Relation {
    /// What its columns may be qualified with.
    pub(crate) fn qualifier(&self) -> &str {
        self.alias.as_ref().unwrap_or(&self.table)
    }
}

/// A relation that is put together with those before it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Join {
    pub kind: JoinKind,
    pub relation: Relation,
    /// Text of the `ON` clause, which a `CROSS JOIN` does not have.
    pub on: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinKind {
    Inner,
    Left,
    Cross,
    Right,
    Full,
}

impl JoinKind {
    /// Whether the relation that is joined gives its rows that go with none of
    /// those before it.
    pub(crate) fn keeps_the_right(self) -> bool {
        matches!(self, JoinKind::Right | JoinKind::Full)
    }
}

/// One item of the list between `SELECT` and `FROM`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SelectItem {
    /// `*`, every column in the order of the schema.
    Wildcard,
    /// `t.*`, every column of one of several relations.
    TableWildcard(String),
    Term {
        term: Term,
        alias: Option<String>,
    },
}

/// Something with a value for each row, or for each group of rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Term {
    Column(String),
    /// Anything else, such as `t.a` and `COUNT(*)`, as SQL.
    Expr(String),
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

/// Prints the term as SQL.
impl fmt::Display for Term {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Term::Column(name) => Name(name).fmt(f),
            Term::Expr(text) => f.write_str(text),
        }
    }
}

impl Term {
    fn of(scalar: &Scalar) -> Result<Term, FerrousDBError> {
        match scalar {
            Scalar::Column(Column {
                qualifier: None,
                name,
                ..
            }) => Ok(Term::Column(name.clone())),
            scalar => scalar.to_sql().map(Term::Expr),
        }
    }

    pub(crate) fn scalar(&self) -> Result<Scalar, FerrousDBError> {
        match self {
            Term::Column(name) => Ok(Scalar::Column(Column::named(name))),
            Term::Expr(text) => Scalar::read(text),
        }
    }
}

impl fmt::Display for Relation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Name(&self.table).fmt(f)?;
        match &self.alias {
            Some(alias) => write!(f, " AS {}", Name(alias)),
            None => Ok(()),
        }
    }
}

impl fmt::Display for Join {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.kind {
            JoinKind::Inner => "JOIN",
            JoinKind::Left => "LEFT JOIN",
            JoinKind::Cross => "CROSS JOIN",
            JoinKind::Right => "RIGHT JOIN",
            JoinKind::Full => "FULL JOIN",
        };
        write!(f, "{kind} {}", self.relation)?;
        match &self.on {
            Some(on) => write!(f, " ON {on}"),
            None => Ok(()),
        }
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
        if let Some(from) = &self.from {
            write!(f, " FROM {from}")?;
        }
        for join in &self.joins {
            write!(f, " {join}")?;
        }
        if let Some(condition) = &self.condition {
            write!(f, " WHERE {}", condition)?;
        }
        if !self.group_by.is_empty() {
            f.write_str(" GROUP BY ")?;
            write_list(f, &self.group_by)?;
        }
        if let Some(having) = &self.having {
            write!(f, " HAVING {}", having)?;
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
            SelectItem::TableWildcard(qualifier) => write!(f, "{}.*", Name(qualifier)),
            SelectItem::Term { term, alias } => {
                term.fmt(f)?;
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
            Key::Term(term) => term.fmt(f),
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
                .is_err()
            && !names::is_operator(self.0);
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
            from: Some(Relation {
                table: table.into(),
                alias: None,
            }),
            joins: Vec::new(),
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

    /// Whether it makes sense without a `FROM`: it selects nothing that rows
    /// would have.
    pub fn is_of_no_rows(&self) -> bool {
        self.items.iter().all(|item| match item {
            SelectItem::Term { term, .. } => term.scalar().is_ok_and(|one| one.is_constant()),
            SelectItem::Wildcard | SelectItem::TableWildcard(_) => false,
        })
    }

    /// The tables and views it reads.
    pub fn relations(&self) -> impl Iterator<Item = &Relation> {
        let joined = self.joins.iter().map(|join| &join.relation);
        self.from.iter().chain(joined)
    }

    /// Reads a parsed query. Anything in it that [`run`] would not honour is
    /// an error, so that no clause is ever ignored.
    pub(crate) fn from_ast(query: &ast::Query) -> Result<Select, FerrousDBError> {
        let select = supported_select(query)?;
        let (from, joins) = relations(&select.from)?;
        let scope = Scope::new(from.iter().chain(joins.iter().map(|join| &join.relation)));

        let condition = select
            .selection
            .as_ref()
            .map(|expr| Condition::from_expr(expr, &scope)?.to_sql())
            .transpose()?;
        let items = select
            .projection
            .iter()
            .map(|item| select_item(item, &scope))
            .collect::<Result<_, _>>()?;
        let group_by = match &select.group_by {
            ast::GroupByExpr::Expressions(exprs, modifiers) => {
                refuse(!modifiers.is_empty(), "WITH ROLLUP, CUBE or TOTALS")?;
                exprs
                    .iter()
                    .map(|expr| key("GROUP BY", expr, &scope))
                    .collect::<Result<_, _>>()?
            }
            ast::GroupByExpr::All(_) => return Err(unsupported("GROUP BY ALL")),
        };
        let having = select
            .having
            .as_ref()
            .map(|expr| Condition::from_expr(expr, &Groups(&scope))?.to_sql())
            .transpose()?;
        let order_by = match &query.order_by {
            Some(ast::OrderBy { exprs, interpolate }) => {
                refuse(interpolate.is_some(), "INTERPOLATE")?;
                exprs
                    .iter()
                    .map(|order| order_by(order, &scope))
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

        // The alias of the only one is of no use to the rest, which does not
        // qualify its columns.
        let from = from.map(|relation| match joins.is_empty() {
            true => Relation {
                alias: None,
                ..relation
            },
            false => relation,
        });
        Ok(Select {
            from,
            joins,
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

pub(crate) fn unsupported(what: impl fmt::Display) -> FerrousDBError {
    parse_error(format!("SELECT does not support {}", what))
}

/// Fails if a clause that cannot be honoured is present.
pub(crate) fn refuse(present: bool, clause: &str) -> Result<(), FerrousDBError> {
    if present {
        return Err(unsupported(clause));
    }
    Ok(())
}

/// The `SELECT` a query consists of, if that is all there is to it.
///
/// Every field is named, so that a clause added by a newer parser is a
/// compile error here instead of being ignored.
pub(crate) fn supported_select(query: &ast::Query) -> Result<&ast::Select, FerrousDBError> {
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

/// What a `FROM` names.
fn relations(
    from: &[ast::TableWithJoins],
) -> Result<(Option<Relation>, Vec<Join>), FerrousDBError> {
    let chain = one_chain(from)?;
    let Some(ast::TableWithJoins { relation, joins }) = chain.as_deref() else {
        return Ok((None, Vec::new()));
    };
    let first = relation_of(relation)?;
    let mut known = vec![first.clone()];
    let mut read = Vec::with_capacity(joins.len());
    for join in joins {
        let ast::Join {
            relation,
            global,
            join_operator,
        } = join;
        refuse(*global, "GLOBAL JOIN")?;
        let relation = relation_of(relation)?;
        let name = relation.qualifier();
        if known.iter().any(|other| other.qualifier() == name) {
            return Err(parse_error(format!(
                "FROM has two tables called {name}: give one of them another name with AS"
            )));
        }
        known.push(relation.clone());
        let (kind, on) = join_of(join_operator, &known)?;
        read.push(Join { kind, relation, on });
    }
    Ok((Some(first), read))
}

/// The tables of a `FROM` as one chain of joins, or `None` if it has none.
///
/// A comma is a `CROSS JOIN` and, as in SQLite, comes before no other join:
/// they are all read from left to right, and in
/// `FROM a, b LEFT JOIN c ON c.x = a.y` the `ON` may name `a`.
///
/// Brackets around what would be read in that order anyway are taken away:
/// those of the first tables, and those after a comma or a `CROSS JOIN` around
/// tables whose rows are joined in the same way for each row before them. The
/// others are refused.
pub(crate) fn one_chain(
    from: &[ast::TableWithJoins],
) -> Result<Option<Cow<'_, ast::TableWithJoins>>, FerrousDBError> {
    let is_plain = |from: &ast::TableWithJoins| {
        let joined = from.joins.iter().map(|join| &join.relation);
        let mut tables = std::iter::once(&from.relation).chain(joined);
        !tables.any(|table| matches!(table, ast::TableFactor::NestedJoin { .. }))
    };
    match from {
        [] => return Ok(None),
        [one] if is_plain(one) => return Ok(Some(Cow::Borrowed(one))),
        _ => {}
    }
    let mut chain = Vec::new();
    for one in from {
        open(one, false, ast::JoinOperator::CrossJoin, &mut chain)?;
    }
    let mut chain = chain.into_iter();
    Ok(chain.next().map(|first| {
        Cow::Owned(ast::TableWithJoins {
            relation: first.relation,
            joins: chain.collect(),
        })
    }))
}

/// Puts tables at the end of a chain, joined with what is there by
/// `operator`.
fn open(
    tables: &ast::TableWithJoins,
    global: bool,
    operator: ast::JoinOperator,
    chain: &mut Vec<ast::Join>,
) -> Result<(), FerrousDBError> {
    let first = (&tables.relation, global, &operator);
    let others = tables.joins.iter();
    let others = others.map(|join| (&join.relation, join.global, &join.join_operator));
    for (table, global, operator) in std::iter::once(first).chain(others) {
        let ast::TableFactor::NestedJoin {
            table_with_joins: inner,
            alias,
        } = table
        else {
            chain.push(ast::Join {
                relation: table.clone(),
                global,
                join_operator: operator.clone(),
            });
            continue;
        };
        refuse(alias.is_some(), "a name for parentheses in FROM")?;
        let is_read_alike = chain.is_empty()
            || *operator == ast::JoinOperator::CrossJoin && is_the_same_after_any(inner);
        refuse(!is_read_alike, "parentheses in FROM around these tables")?;
        open(inner, global, operator.clone(), chain)?;
    }
    Ok(())
}

/// Whether tables in brackets, after a `CROSS JOIN`, give the same rows
/// without the brackets: none is joined in a way that gives rows of its own,
/// which would be there once and not for each row before them, and no `ON`
/// may name what is before the brackets, which SQLite does not find there. A
/// column without the name of its table may be of any.
fn is_the_same_after_any(tables: &ast::TableWithJoins) -> bool {
    let mut names = Vec::new();
    advanced_sql::any_table(std::slice::from_ref(tables), &mut |table, _| {
        names.extend(advanced_sql::table_factor_qual(table));
        false
    });
    let is_of_them = |column: &[ast::Ident]| match column {
        [table, _] => names.contains(&table.value),
        _ => false,
    };
    !advanced_sql::any_table(std::slice::from_ref(tables), &mut |_, operator| {
        let on = match operator {
            None | Some(ast::JoinOperator::CrossJoin) => return false,
            Some(
                ast::JoinOperator::Inner(ast::JoinConstraint::On(on))
                | ast::JoinOperator::LeftOuter(ast::JoinConstraint::On(on)),
            ) => on,
            Some(_) => return true,
        };
        !advanced_sql::names_only(on, &is_of_them)
    })
}

fn relation_of(relation: &ast::TableFactor) -> Result<Relation, FerrousDBError> {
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

    let alias = match alias {
        Some(ast::TableAlias { name, columns }) => {
            refuse(!columns.is_empty(), "renaming the columns of a table")?;
            Some(name.value.clone())
        }
        None => None,
    };
    Ok(Relation {
        table: names::plain(name, "a table")?,
        alias,
    })
}

/// The kind of a join, and the text of its condition, which may name the
/// tables that are `known` by then.
fn join_of(
    operator: &ast::JoinOperator,
    known: &[Relation],
) -> Result<(JoinKind, Option<String>), FerrousDBError> {
    let (kind, constraint) = match operator {
        ast::JoinOperator::Inner(constraint) => (JoinKind::Inner, constraint),
        ast::JoinOperator::LeftOuter(constraint) => (JoinKind::Left, constraint),
        ast::JoinOperator::CrossJoin => return Ok((JoinKind::Cross, None)),
        ast::JoinOperator::RightOuter(constraint) => (JoinKind::Right, constraint),
        ast::JoinOperator::FullOuter(constraint) => (JoinKind::Full, constraint),
        ast::JoinOperator::LeftSemi(_)
        | ast::JoinOperator::RightSemi(_)
        | ast::JoinOperator::LeftAnti(_)
        | ast::JoinOperator::RightAnti(_) => return Err(unsupported("SEMI JOIN or ANTI JOIN")),
        ast::JoinOperator::CrossApply | ast::JoinOperator::OuterApply => {
            return Err(unsupported("APPLY"))
        }
        ast::JoinOperator::AsOf { .. } => return Err(unsupported("ASOF JOIN")),
    };
    match constraint {
        ast::JoinConstraint::On(expr) => {
            let scope = Scope::new(known.iter());
            let on = Condition::from_expr(expr, &scope)?.to_sql()?;
            Ok((kind, Some(on)))
        }
        ast::JoinConstraint::Using(_) => Err(unsupported("USING in JOIN; use ON")),
        ast::JoinConstraint::Natural => Err(unsupported("NATURAL JOIN; use ON")),
        ast::JoinConstraint::None => Err(unsupported("JOIN without ON; use CROSS JOIN")),
    }
}

/// What the names in a statement may be qualified with.
struct Scope {
    qualifiers: Vec<String>,
}

impl Scope {
    fn new<'a>(relations: impl Iterator<Item = &'a Relation>) -> Self {
        let qualifiers = relations.map(|relation| relation.qualifier().to_string());
        Scope {
            qualifiers: qualifiers.collect(),
        }
    }

    fn has(&self, qualifier: &str) -> bool {
        self.qualifiers.iter().any(|one| one == qualifier)
    }

    fn is_single(&self) -> bool {
        self.qualifiers.len() == 1
    }
}

/// The columns of a relation that is the only one are named without it.
impl Names for Scope {
    fn column(&self, parts: &[ast::Ident]) -> Result<Column, FerrousDBError> {
        let column = AsWritten { groups: false }.column(parts)?;
        match &column.qualifier {
            Some(qualifier) if !self.has(qualifier) => Err(column.not_found()),
            Some(_) if self.is_single() => Ok(Column::named(column.name)),
            _ => Ok(column),
        }
    }
}

/// The same names, where there are groups of rows.
struct Groups<'a>(&'a Scope);

impl Names for Groups<'_> {
    fn column(&self, parts: &[ast::Ident]) -> Result<Column, FerrousDBError> {
        self.0.column(parts)
    }

    fn has_groups(&self) -> bool {
        true
    }
}

fn select_item(item: &ast::SelectItem, scope: &Scope) -> Result<SelectItem, FerrousDBError> {
    let (expr, alias) = match item {
        ast::SelectItem::UnnamedExpr(expr) => (expr, None),
        ast::SelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias.value.clone())),
        ast::SelectItem::Wildcard(options) => {
            refuse_wildcard_options(options)?;
            return Ok(SelectItem::Wildcard);
        }
        ast::SelectItem::QualifiedWildcard(name, options) => {
            refuse_wildcard_options(options)?;
            let qualifier = names::plain(name, "a table")?;
            return match scope.has(&qualifier) {
                true if scope.is_single() => Ok(SelectItem::Wildcard),
                true => Ok(SelectItem::TableWildcard(qualifier)),
                false => Err(FerrousDBError::TableNotFound(qualifier)),
            };
        }
    };
    let term = term(expr, scope)?;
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

fn term(expr: &ast::Expr, scope: &Scope) -> Result<Term, FerrousDBError> {
    Term::of(&Scalar::from_expr(expr, &Groups(scope))?)
}

/// An expression without the brackets around it.
fn bare(expr: &ast::Expr) -> &ast::Expr {
    let mut expr = expr;
    while let ast::Expr::Nested(inner) = expr {
        expr = inner;
    }
    expr
}

/// A key of the clause called `clause`.
fn key(clause: &str, expr: &ast::Expr, scope: &Scope) -> Result<Key, FerrousDBError> {
    match bare(expr) {
        ast::Expr::Identifier(name) => Ok(Key::Name(name.value.clone())),
        ast::Expr::Value(ast::Value::Number(digits, _)) => digits
            .parse()
            .map(Key::Position)
            .map_err(|_| parse_error(format!("{} is not a position in the select list", digits))),
        ast::Expr::Rollup(_) => Err(unsupported("ROLLUP")),
        ast::Expr::Cube(_) => Err(unsupported("CUBE")),
        ast::Expr::GroupingSets(_) => Err(unsupported("GROUPING SETS")),
        expr @ ast::Expr::Tuple(_) => Err(unsupported(expr)),
        expr => {
            let scalar = Scalar::from_expr(expr, &Groups(scope))?;
            // A position with a collation, as in `ORDER BY 1 COLLATE NOCASE`.
            let is_position = matches!(&scalar, Scalar::Collate(inner, _)
                if matches!(**inner, Scalar::Value(DataType::Integer(_))));
            // It would be read and make no difference.
            if scalar.is_constant() && !scalar.is_random() && !is_position {
                return Err(parse_error(format!(
                    "{clause} {} is the same for every row: use a column or a position",
                    scalar.brief()
                )));
            }
            Term::of(&scalar).map(Key::Term)
        }
    }
}

fn order_by(order: &ast::OrderByExpr, scope: &Scope) -> Result<OrderBy, FerrousDBError> {
    let ast::OrderByExpr {
        expr,
        asc,
        nulls_first,
        with_fill,
    } = order;
    refuse(with_fill.is_some(), "WITH FILL")?;
    let ascending = asc.unwrap_or(true);
    Ok(OrderBy {
        key: key("ORDER BY", expr, scope)?,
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

pub(crate) fn no_from(wanted: &str) -> FerrousDBError {
    parse_error(format!(
        "No FROM clause in SELECT statement: there is no table for {wanted}"
    ))
}

pub(crate) fn ambiguous(name: &str) -> FerrousDBError {
    parse_error(format!("The name '{}' is ambiguous", name))
}

/// The rows that satisfy `filter`, up to one that it has no value for, which
/// `failed` says.
pub(crate) fn matching<'a, 'f, I: Iterator<Item = &'a Row>>(
    rows: I,
    filter: Option<&'f Condition>,
    failed: &'f mut Result<(), FerrousDBError>,
) -> impl Iterator<Item = &'a Row> + use<'a, 'f, I> {
    let tested = rows.map_while(move |row| {
        let tested = stop::tick().map_err(FerrousDBError::from);
        let matches = tested.and_then(|()| filter.map_or(Ok(true), |filter| filter.matches(row)));
        match matches {
            Ok(matches) => Some(matches.then_some(row)),
            Err(err) => {
                *failed = Err(err);
                None
            }
        }
    });
    tested.flatten()
}

/// Runs `select` on `sources`, which are what it says it reads.
#[cfg(test)]
pub(crate) fn run(select: &Select, sources: Sources) -> Result<ResultSet, FerrousDBError> {
    Prepared::new(select, &sources)?.run(sources)
}

/// What a row is handed to, one at a time and only lent. It says whether
/// more rows are needed.
pub(crate) type Sink<'s> = dyn FnMut(&Row) -> Result<bool, FerrousDBError> + 's;

/// A `SELECT` that is ready to be run. What it names was found in what it
/// reads, of which no row has been looked at.
pub(crate) struct Prepared {
    pub(crate) joins: Vec<Joining>,
    /// The `WHERE`, if there is one.
    pub(crate) filter: Option<Condition>,
    /// What else is wanted of the rows that it reads, see [`crate::core::wanted`].
    pub(crate) wanted: Vec<Wanted>,
    query: Query,
}

impl Prepared {
    /// Makes `select` ready to be run on `sources`, which are what it says it
    /// reads. Their rows may still be missing.
    pub(crate) fn new(select: &Select, sources: &Sources) -> Result<Prepared, FerrousDBError> {
        let filter = select
            .condition
            .as_deref()
            .map(|condition| Condition::parse(sources, condition))
            .transpose()?;
        Prepared::with_filter(select, sources, filter)
    }

    /// As [`Prepared::new`], with the `WHERE` of `select` as it was already
    /// read on `sources`.
    pub(crate) fn with_filter(
        select: &Select,
        sources: &Sources,
        filter: Option<Condition>,
    ) -> Result<Prepared, FerrousDBError> {
        Ok(Prepared {
            query: Query::new(select, sources)?,
            joins: sources.joinings(&select.joins),
            filter,
            wanted: Vec::new(),
        })
    }

    /// The name of each column of the result, and its type where it has one.
    pub(crate) fn columns<'p>(
        &'p self,
        sources: &'p Sources,
    ) -> impl ExactSizeIterator<Item = (&'p str, Option<&'p str>)> {
        self.query.outputs.iter().map(|output| {
            let kind = match &output.scalar {
                // One that a table was given without being known.
                Scalar::Column(Column {
                    slot: Some(slot), ..
                }) if output.kind.is_none() => sources.declared(*slot),
                _ => output.kind,
            };
            (output.name.as_str(), kind)
        })
    }

    /// Runs it on `sources`, which are those it was made ready for.
    pub(crate) fn run(self, mut sources: Sources) -> Result<ResultSet, FerrousDBError> {
        let most = self.first_rows().filter(|_| self.reads_without_failing());
        let Prepared {
            joins,
            filter,
            wanted,
            query,
        } = self;
        let wanted = wanted.into_iter().map(|one| one.condition);
        let filter = Condition::all(filter.into_iter().chain(wanted));
        let taken = query.taken();
        let rows = match taken.and_then(|places| Some((places, sources.take_rows()?))) {
            Some((places, rows)) => query.plan.take(&places, rows, filter.as_ref())?,
            None => query.read(&sources, joins, filter.as_ref(), most)?,
        };
        let columns = query.outputs.into_iter().map(|output| output.name);
        let columns = columns.collect();
        Ok(ResultSet { columns, rows })
    }

    /// Allow a scan to discard rows by the leading sort column before
    /// materializing the projection. Ties still need all the sort keys.
    pub(super) fn top_by_column(
        &self,
        table: &Table,
        read: impl FnOnce(usize, &mut First<'_>) -> Result<(), FerrousDBError>,
    ) -> Result<Option<ResultSet>, FerrousDBError> {
        let plan = &self.query.plan;
        let Some(limit) = plan.limit else {
            return Ok(None);
        };
        if self.filter.is_some()
            || !self.wanted.is_empty()
            || self.query.grouping.is_some()
            || plan.distinct
            || !plan
                .order
                .iter()
                .all(|key| key.scalar.never_fails() && key.scalar.volatile().is_none())
        {
            return Ok(None);
        }
        let Some(Scalar::Column(Column {
            slot: Some(Slot::Column(at)),
            ..
        })) = plan.order.first().map(|key| &key.scalar)
        else {
            return Ok(None);
        };
        if !matches!(
            crate::core::table::canonical_type(&table.schema[*at].data_type),
            Some("INTEGER" | "REAL")
        ) {
            return Ok(None);
        }
        let mut first = First::new(&plan.order, limit.saturating_add(plan.offset));
        read(*at, &mut first)?;
        let records = first.in_order()?;
        Ok(Some(ResultSet {
            columns: self
                .query
                .outputs
                .iter()
                .map(|out| out.name.clone())
                .collect(),
            rows: plan.slice(records.iter())?,
        }))
    }

    /// Runs it over rows that are handed over one at a time: `feed` is given
    /// what to call with each row, which is only lent, and stops when that
    /// says no more are needed. The `WHERE`, `GROUP BY` / `HAVING`, `DISTINCT`,
    /// `ORDER BY`, `OFFSET` and `LIMIT` keep only what the result needs, so
    /// that neither the table nor its rows are copied.
    pub(crate) fn run_lent(
        self,
        feed: impl FnOnce(&mut Sink<'_>) -> Result<(), FerrousDBError>,
    ) -> Result<ResultSet, FerrousDBError> {
        let Prepared {
            filter,
            query,
            wanted,
            ..
        } = self;
        let columns = query
            .outputs
            .iter()
            .map(|output| output.name.clone())
            .collect();
        let wanted = wanted.into_iter().map(|one| one.condition);
        let filter = Condition::all(filter.into_iter().chain(wanted));
        let passes = |row: &Row| match &filter {
            Some(filter) => filter.matches(row),
            None => Ok(true),
        };

        let rows = match &query.grouping {
            Some(grouping) => {
                let mut groups = RankedGroups::new(grouping, 0, &[]);
                feed(&mut |row| {
                    if passes(row)? {
                        groups.add(row, &[])?;
                    }
                    Ok(true)
                })?;
                let groups = groups.finish()?;
                query.plan.rows(groups.iter().map(Vec::as_slice))?
            }
            None => query.plan.rows_lent(&passes, feed)?,
        };
        Ok(ResultSet { columns, rows })
    }

    /// Runs it over rows that are pulled one at a time, as [`Prepared::run_lent`]
    /// does.
    pub(crate) fn run_streaming_rows(
        self,
        mut next_row: impl FnMut() -> Result<Option<Row>, FerrousDBError>,
    ) -> Result<ResultSet, FerrousDBError> {
        self.run_lent(|sink| {
            while let Some(row) = next_row()? {
                if !sink(&row)? {
                    break;
                }
            }
            Ok(())
        })
    }

    /// Which columns of a source of `width` columns it may ask for, when that
    /// source is the only one.
    pub(crate) fn columns_wanted(&self, width: usize) -> Vec<bool> {
        let read = self.columns_read();
        (0..width).map(|at| read.contains(&at)).collect()
    }

    /// The steps that running it on `sources` takes, as `EXPLAIN QUERY PLAN`
    /// tells them. `views` has the steps of the sources that are views, by
    /// their places, which are part of the steps that read them. With `told`,
    /// the sources are read as that says, and not as they would be here.
    pub(crate) fn explain(
        &mut self,
        sources: &Sources,
        words: &Words,
        mut views: HashMap<usize, Vec<Step>>,
        told: Option<Told>,
    ) -> Result<Vec<Step>, FerrousDBError> {
        // One that is wrong is told when it would be read.
        for joining in &mut self.joins {
            if let Some(Err(_)) = &joining.on {
                if let Some(Err(err)) = joining.on.take() {
                    return Err(err);
                }
            }
        }
        let wanted = self.wanted.iter().map(|one| one.condition.clone());
        let filter = Condition::all(self.filter.iter().cloned().chain(wanted));
        let filter = filter.as_ref();
        let mut step =
            |at: usize, detail: String| Step::of(detail, views.remove(&at).unwrap_or_default());
        let mut steps = Vec::new();
        let mut sorted = !self.query.plan.order.is_empty();
        if let Some(told) = told {
            sorted &= !told.in_order;
            steps.extend(told.steps.into_iter().map(Step::new));
            if sorted {
                steps.push(Step::new("SORT FOR ORDER BY".to_string()));
            }
            return Ok(steps);
        }
        match sources.only() {
            Some(source) => {
                let (found, ordered) = self.query.how_read(source, filter);
                sorted &= ordered.is_none();
                let nulls = ordered
                    .as_ref()
                    .and_then(|ordered| words.nulls(source, ordered));
                steps.extend(nulls.map(Step::new));
                let detail = words.read(source, found.as_ref(), ordered.as_ref());
                steps.push(step(0, detail));
                if let Some(nulls) = ordered.as_ref().and_then(|ordered| {
                    ordered
                        .may_read_nulls_last(filter.is_some())
                        .then(|| words.nulls_last(source, ordered))
                }) {
                    steps.push(Step::new(nulls));
                }
            }
            None if sources.are_several() => {
                let most = self.first_rows().filter(|_| self.reads_without_failing());
                let most = most.unwrap_or(usize::MAX);
                for reached in sources.how_joined(&self.joins, filter, most)? {
                    let at = reached.source;
                    let detail = match (&reached.how, sources.get(at)) {
                        (HowFound::All, Some(source)) => {
                            words.read(source, reached.found.as_ref(), None)
                        }
                        (how, _) => words.joined(sources, at, how),
                    };
                    steps.push(step(at, detail));
                }
            }
            None => steps.push(Step::new("ONE ROW, OF NO TABLE".to_string())),
        }
        if sorted {
            steps.push(Step::new("SORT FOR ORDER BY".to_string()));
        }
        Ok(steps)
    }

    /// Whether telling which rows are in the result fails for none there can
    /// be.
    pub(crate) fn reads_without_failing(&self) -> bool {
        let filter = self.filter.as_ref();
        // What is wanted of them never fails, or it would not be there.
        filter.is_none_or(Condition::never_fails) && self.joins.iter().all(Joining::never_fails)
    }

    /// How many rows it needs, if those are the first ones that there are.
    fn first_rows(&self) -> Option<usize> {
        let plan = &self.query.plan;
        let are_first = self.query.grouping.is_none() && plan.order.is_empty() && !plan.distinct;
        let limit = plan.limit.filter(|_| are_first)?;
        Some(limit.saturating_add(plan.offset))
    }

    /// How many rows it needs of the source at `at`, if those are the first
    /// ones.
    pub(crate) fn first_rows_of(&self, sources: &Sources, at: usize) -> Option<usize> {
        let takes_all = self.filter.is_none() && self.wanted.is_empty();
        let is_only = at == 0 && sources.only().is_some();
        self.first_rows().filter(|_| takes_all && is_only)
    }

    /// Gives no more than the first `count` rows, unless something may fail
    /// for the others.
    pub(crate) fn stop_after(&mut self, count: usize) {
        if self.reads_without_failing() && self.query.plan.never_fails() {
            let limit = &mut self.query.plan.limit;
            *limit = Some(limit.map_or(count, |limit| limit.min(count)));
        }
    }

    /// The columns whose values it may ask for, by their places among those of
    /// the sources.
    pub(crate) fn columns_read(&self) -> HashSet<usize> {
        let mut read = HashSet::new();
        self.visit_slots(&mut |slot| {
            if let Slot::Column(at) = slot {
                read.insert(at);
            }
        });
        read
    }

    /// Whether it may ask for the id of a row.
    pub(crate) fn reads_ids(&self) -> bool {
        let mut reads = false;
        self.visit_slots(&mut |slot| reads |= slot == Slot::RowId);
        reads
    }

    /// What it may ask for of the rows of the sources.
    fn visit_slots(&self, slot: &mut dyn FnMut(Slot)) {
        let mut visit = |scalar: &Scalar| {
            if let Scalar::Column(Column { slot: Some(at), .. }) = scalar {
                slot(*at);
            }
        };
        let ons = self.joins.iter().filter_map(Joining::condition);
        let wanted = self.wanted.iter().map(|one| &one.condition);
        for condition in ons.chain(&self.filter).chain(wanted) {
            condition.visit(&mut visit);
        }
        let query = &self.query;
        match &query.grouping {
            // The rest is computed from these.
            Some(grouping) => {
                let aggregates = grouping.aggregates.iter().filter_map(Aggregate::on);
                for scalar in grouping.keys.iter().chain(aggregates) {
                    scalar.visit(&mut visit);
                }
                for filter in grouping.aggregates.iter().filter_map(Aggregate::filter) {
                    filter.visit(&mut visit);
                }
            }
            None => {
                let order = query.plan.order.iter().map(|key| &key.scalar);
                for scalar in query.plan.outputs.iter().chain(order) {
                    scalar.visit(&mut visit);
                }
            }
        }
    }

    /// Gives NULL in the columns of the result that are not `read`, unless
    /// computing them may fail.
    pub(crate) fn leave_out_columns(&mut self, read: impl Fn(usize) -> bool) {
        // They tell its rows apart.
        if self.query.plan.distinct {
            return;
        }
        for (at, output) in self.query.plan.outputs.iter_mut().enumerate() {
            if !read(at) && output.never_fails() {
                *output = Scalar::Null;
            }
        }
    }

    /// Whether the result is the same when it reads fewer rows, but for the
    /// rows that would come of the others.
    pub(crate) fn can_leave_out(&self) -> bool {
        let Query { grouping, plan, .. } = &self.query;
        // Without keys there is a group even of no rows.
        let in_groups = grouping
            .as_ref()
            .is_none_or(|grouping| !grouping.keys.is_empty() && grouping.never_fails());
        // The place of a row says whether a LIMIT has it.
        plan.limit.is_none() && plan.offset == 0 && plan.never_fails() && in_groups
    }

    /// Leaves out the rows of the result that what is `wanted` of them is not
    /// true for, without computing the rest of them, where that can be told
    /// from what they are made of.
    pub(crate) fn leave_out(&mut self, wanted: Vec<Wanted>) {
        if self.can_leave_out() {
            let wanted = wanted.into_iter();
            let traced = wanted.filter_map(|one| one.traced(&|at| self.query.origin(at)));
            let traced: Vec<Wanted> = traced.collect();
            self.wanted.extend(traced);
        }
    }
}

/// A column of the result.
struct OutputColumn {
    name: String,
    scalar: Scalar,
    kind: Kind,
}

/// A `SELECT` that is ready to be run.
struct Query {
    outputs: Vec<OutputColumn>,
    /// How rows are grouped, if they are.
    grouping: Option<Grouping>,
    plan: Plan,
}

impl Query {
    fn new(select: &Select, sources: &Sources) -> Result<Query, FerrousDBError> {
        let outputs = outputs(&select.items, sources)?;
        let mut order = Vec::with_capacity(select.order_by.len());
        for one in &select.order_by {
            order.push((order_scalar(&one.key, &outputs, sources)?, one));
        }
        let keys = select
            .group_by
            .iter()
            .map(|key| group_key(key, &outputs, sources))
            .collect::<Result<Vec<_>, _>>()?;
        let having = select
            .having
            .as_deref()
            .map(|text| having(text, &outputs, sources))
            .transpose()?;

        let is_grouped = !keys.is_empty()
            || having.is_some()
            || outputs
                .iter()
                .map(|output| &output.scalar)
                .chain(order.iter().map(|(scalar, _)| scalar))
                .any(Scalar::has_aggregate);
        let mut grouping = is_grouped.then(|| Grouping {
            keys,
            aggregates: Vec::new(),
            filter: None,
        });
        let mut of_record = |scalar: &Scalar| {
            let mut scalar = scalar.clone();
            if let Some(grouping) = &mut grouping {
                scalar.change(&mut |scalar| grouping.change(scalar))?;
            }
            Ok::<Scalar, FerrousDBError>(scalar)
        };
        let planned = outputs
            .iter()
            .map(|output| of_record(&output.scalar))
            .collect::<Result<Vec<_>, _>>()?;
        let mut sort_keys = Vec::with_capacity(order.len());
        for (scalar, order) in order {
            let key = of_record(&scalar)?;
            // One row of the result may come from several with different
            // values of the key, so there would be no telling its place.
            // What it sorts, which may be a selected text with a collation.
            let sorted = match &key {
                Scalar::Collate(inner, _) => inner,
                key => key,
            };
            if select.distinct && !planned.contains(sorted) {
                return Err(parse_error(format!(
                    "With DISTINCT, {} has to be selected to be used in ORDER BY",
                    scalar.plain()
                )));
            }
            sort_keys.push(SortKey {
                scalar: key,
                direction: Direction {
                    ascending: order.ascending,
                    nulls_first: order.nulls_first,
                    collation: scalar.collation(),
                },
            });
        }
        if let (Some(grouping), Some(mut having)) = (&mut grouping, having) {
            having.change(&mut |scalar| grouping.change(scalar))?;
            grouping.filter = Some(having);
        }
        Ok(Query {
            outputs,
            grouping,
            plan: Plan {
                outputs: planned,
                order: sort_keys,
                distinct: select.distinct,
                limit: select.limit,
                offset: select.offset,
            },
        })
    }

    /// The rows that those of `sources` give, if `filter` is true for them.
    /// Only the first `most` of those are needed, if it says so.
    fn read(
        &self,
        sources: &Sources,
        joins: Vec<Joining>,
        filter: Option<&Condition>,
        most: Option<usize>,
    ) -> Result<Vec<Vec<Option<DataType>>>, FerrousDBError> {
        match sources.only() {
            Some(source) => {
                let rows = &source.table.rows;
                let (found, ordered) = self.how_read(source, filter);
                if let Some(ordered) = ordered {
                    let first = ordered.first_rows(&source.table, filter)?;
                    return self.rows(first.into_iter());
                }
                let mut failed = Ok(());
                let rows = match &found {
                    // An index tells which rows to read.
                    Some(found) => {
                        let found = filter::rows_at(rows, &found.places).map(|(_, row)| row);
                        let found = found.inspect(|_| filter::count_read(1));
                        self.rows(matching(found, filter, &mut failed))?
                    }
                    None => {
                        let all = rows.iter().inspect(|_| filter::count_read(1));
                        self.rows(matching(all, filter, &mut failed))?
                    }
                };
                failed?;
                Ok(rows)
            }
            None if sources.are_several() => {
                let most = most.unwrap_or(usize::MAX);
                let grouping = self.grouping.as_ref();
                let in_order = !grouping.is_some_and(|one| one.is_of_any_order(sources));
                let joined = sources.joined(joins, filter, most, in_order)?;
                self.rows(joined.iter())
            }
            // Without a FROM there is one row, of no columns.
            None => {
                let row = Row {
                    id: 0,
                    values: Vec::new(),
                };
                let is_kept = filter.map_or(Ok(true), |filter| filter.matches(&row))?;
                self.rows(is_kept.then_some(&row).into_iter())
            }
        }
    }

    /// How the rows of `source`, the only one, are read for `filter`: those
    /// that an index finds, or all of them in the order of an index. An index
    /// that finds the rows for the `WHERE` reads fewer than the one of the
    /// `ORDER BY`, but for its bounds, which tell where to start and end.
    pub(crate) fn how_read<'i>(
        &self,
        source: &Source<'i>,
        filter: Option<&Condition>,
    ) -> (Option<Found<'i>>, Option<Ordered<'i>>) {
        let ordered = self.ordered(source, filter);
        let bounded = ordered.as_ref().map(|ordered| ordered.column);
        let table = &source.table;
        let found =
            filter.and_then(|filter| filter::found(table, &source.indexes, filter, bounded));
        match found {
            Some(found) => (Some(found), None),
            None => (None, ordered),
        }
    }

    /// How to read the rows of `source`, the only one, in the order of the
    /// first key of the `ORDER BY`, if an index of it can tell that order and
    /// only the first rows are needed. What `filter` says of the bounds of the
    /// column tells where to start and where to end.
    ///
    /// The rows that are not read are not tested, so nothing that tells which
    /// rows there are and in what order may fail.
    fn ordered<'i>(&self, source: &Source<'i>, filter: Option<&Condition>) -> Option<Ordered<'i>> {
        let Plan {
            order,
            distinct,
            limit,
            offset,
            ..
        } = &self.plan;
        let limit = limit.filter(|_| self.grouping.is_none() && !distinct)?;
        let first = order.first()?;
        let sure = order.iter().all(|key| key.scalar.never_fails());
        if !sure || !filter.is_none_or(Condition::never_fails) {
            return None;
        }
        let Scalar::Column(Column {
            slot: Some(Slot::Column(column)),
            ..
        }) = first.scalar
        else {
            return None;
        };
        let table = &source.table;
        let index = filter::index_of(table, &source.indexes, column, true)?;
        let ranges = filter
            .map(|filter| filter::ranges(table, filter))
            .unwrap_or_default();
        let bounds = ranges.into_iter().find(|(other, _)| *other == column);
        let bounds = bounds.map_or((Bound::Unbounded, Bound::Unbounded), |(_, bounds)| bounds);
        let schema = &table.schema.get(column)?;
        let present =
            |one: &Constraint| matches!(one, Constraint::NotNull | Constraint::PrimaryKey);
        Some(Ordered {
            index,
            column,
            descending: !first.direction.ascending,
            nulls_first: first.direction.nulls_first,
            // The index has all the rows but those without a value.
            nulls: !schema.constraints.iter().any(present) && index.len() < table.rows.len(),
            bounds,
            count: limit.saturating_add(*offset),
        })
    }

    /// Where the columns of the result are in the rows that are read, if its
    /// rows are those with nothing computed, so that their values can be taken
    /// from them. NULL is nowhere.
    fn taken(&self) -> Option<Vec<Option<usize>>> {
        let Plan {
            order, distinct, ..
        } = &self.plan;
        if self.grouping.is_some() || !order.is_empty() || *distinct {
            return None;
        }
        let mut seen = HashSet::new();
        let outputs = self.plan.outputs.iter().map(|output| match output {
            Scalar::Null => Some(None),
            Scalar::Column(Column {
                slot: Some(Slot::Column(at)),
                ..
            }) if seen.insert(*at) => Some(Some(*at)),
            _ => None,
        });
        outputs.collect()
    }

    /// What the column of the result at `at` is made of, if that tells it of
    /// each row that is read. In groups, what has no aggregate is made of what
    /// they are grouped by, which is the same for all their rows.
    fn origin(&self, at: usize) -> Option<&Scalar> {
        let scalar = &self.outputs.get(at)?.scalar;
        (!scalar.has_aggregate()).then_some(scalar)
    }

    fn rows<'r, R: Record<'r>>(
        &self,
        rows: impl Iterator<Item = R>,
    ) -> Result<Vec<Vec<Option<DataType>>>, FerrousDBError> {
        match &self.grouping {
            Some(grouping) => {
                let groups = grouping.groups(rows)?;
                self.plan.rows(groups.iter().map(Vec::as_slice))
            }
            None => self.plan.rows(rows),
        }
    }
}

/// The columns of the result, with `*` replaced by the columns it stands for.
/// Whether an item of `select` has an aggregate in it, which makes one row of
/// all the rows that are read. Items that cannot be read have none: they are
/// refused when the statement is run.
pub(crate) fn has_aggregates(select: &Select, sources: &Sources) -> bool {
    outputs(&select.items, sources)
        .is_ok_and(|outputs| outputs.iter().any(|output| output.scalar.has_aggregate()))
}

fn outputs(items: &[SelectItem], sources: &Sources) -> Result<Vec<OutputColumn>, FerrousDBError> {
    let mut outputs = Vec::new();
    // Whether the name of each was given to it.
    let mut named = Vec::new();
    for item in items {
        let mut add = |name: String, mut scalar: Scalar, is_named: bool| {
            let kind = scalar.bind(sources)?;
            outputs.push(OutputColumn { name, scalar, kind });
            named.push(is_named);
            Ok::<(), FerrousDBError>(())
        };
        match item {
            SelectItem::Wildcard => {
                if sources.are_none() {
                    return Err(no_from("*"));
                }
                for column in sources.columns(None) {
                    add(column.name.clone(), Scalar::Column(column), false)?;
                }
            }
            SelectItem::TableWildcard(qualifier) => {
                if !sources.has(qualifier) {
                    return Err(FerrousDBError::TableNotFound(qualifier.clone()));
                }
                for column in sources.columns(Some(qualifier)) {
                    add(column.name.clone(), Scalar::Column(column), false)?;
                }
            }
            SelectItem::Term { term, alias } => {
                let scalar = term.scalar()?;
                let name = match (alias, &scalar) {
                    (Some(alias), _) => alias.clone(),
                    (None, Scalar::Column(column)) => column.name.clone(),
                    (None, scalar) => scalar.plain(),
                };
                add(name, scalar, alias.is_some())?;
            }
        }
    }
    if sources.are_several() {
        tell_apart(&mut outputs, &named, sources);
    }
    Ok(outputs)
}

/// Puts the name of the relation before those of columns that have the name of
/// another column of the result.
fn tell_apart(outputs: &mut [OutputColumn], named: &[bool], sources: &Sources) {
    let mut times: HashMap<String, usize> = HashMap::new();
    for output in &*outputs {
        *times.entry(output.name.clone()).or_default() += 1;
    }
    let all: Vec<Column> = sources.columns(None).collect();
    for (output, is_named) in outputs.iter_mut().zip(named) {
        if *is_named || times[&output.name] == 1 {
            continue;
        }
        if let Scalar::Column(column) = &output.scalar {
            if let Some(column) = all.iter().find(|one| *one == column) {
                output.name = column.plain();
            }
        }
    }
}

fn output_at(position: usize, outputs: &[OutputColumn]) -> Result<&Scalar, FerrousDBError> {
    position
        .checked_sub(1)
        .and_then(|index| outputs.get(index))
        .map(|output| &output.scalar)
        .ok_or_else(|| parse_error(format!("Position {} is not in the select list", position)))
}

/// What a name of the select list stands for, if it is one.
fn output_named<'a>(
    name: &str,
    outputs: &'a [OutputColumn],
) -> Result<Option<&'a Scalar>, FerrousDBError> {
    let mut scalars = outputs
        .iter()
        .filter(|output| output.name == name)
        .map(|output| &output.scalar);
    let first = scalars.next();
    if scalars.any(|scalar| Some(scalar) != first) {
        return Err(ambiguous(name));
    }
    Ok(first)
}

/// Whether a name is that of a column.
fn is_column(column: &Column, sources: &Sources) -> Result<bool, FerrousDBError> {
    // Where nothing is read there are only the names of the select list.
    if sources.are_none() {
        return Ok(false);
    }
    match sources.find(column) {
        Ok(_) => Ok(true),
        Err(FerrousDBError::ColumnNotFound(_)) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Puts what names of the select list stand for in their place, where they are
/// not those of columns.
fn read_aliases(
    scalar: &mut Scalar,
    outputs: &[OutputColumn],
    sources: &Sources,
) -> Result<bool, FerrousDBError> {
    match scalar {
        Scalar::Column(column) if column.slot.is_none() => {
            if column.qualifier.is_none() && !is_column(column, sources)? {
                if let Some(output) = output_named(&column.name, outputs)? {
                    *scalar = output.clone();
                }
            }
            Ok(true)
        }
        // It is of rows, for which there is no select list.
        Scalar::Aggregate(_) => Ok(true),
        _ => Ok(false),
    }
}

/// What an `ORDER BY` key stands for. As in standard SQL, a bare name is one
/// of the select list before it is a column of the table.
fn order_scalar(
    key: &Key,
    outputs: &[OutputColumn],
    sources: &Sources,
) -> Result<Scalar, FerrousDBError> {
    let mut scalar = match key {
        Key::Position(position) => return output_at(*position, outputs).cloned(),
        Key::Name(name) => match output_named(name, outputs)? {
            Some(scalar) => return Ok(scalar.clone()),
            None => Scalar::Column(Column::named(name)),
        },
        Key::Term(term) => match term.scalar()? {
            Scalar::Collate(inner, collation) => match *inner {
                Scalar::Value(DataType::Integer(position)) => {
                    let position = usize::try_from(position).unwrap_or(0);
                    let output = output_at(position, outputs)?.clone();
                    Scalar::Collate(Box::new(output), collation)
                }
                inner => Scalar::Collate(Box::new(inner), collation),
            },
            scalar => scalar,
        },
    };
    scalar.change(&mut |scalar| read_aliases(scalar, outputs, sources))?;
    scalar.bind_collated(sources)?;
    Ok(scalar)
}

/// What a `GROUP BY` key stands for. As in standard SQL, a bare name is a
/// column of the table before it is one of the select list.
fn group_key(
    key: &Key,
    outputs: &[OutputColumn],
    sources: &Sources,
) -> Result<Scalar, FerrousDBError> {
    let mut scalar = match key {
        Key::Position(position) => output_at(*position, outputs)?.clone(),
        Key::Name(name) => Scalar::Column(Column::named(name)),
        Key::Term(term) => term.scalar()?,
    };
    scalar.change(&mut |scalar| read_aliases(scalar, outputs, sources))?;
    scalar.bind(sources)?;
    match scalar.has_aggregate() {
        true => Err(parse_error(format!(
            "{} cannot be used in GROUP BY",
            scalar.plain()
        ))),
        false => Ok(scalar),
    }
}

/// A `HAVING` clause, which can use names of the select list.
fn having(
    text: &str,
    outputs: &[OutputColumn],
    sources: &Sources,
) -> Result<Condition, FerrousDBError> {
    let mut condition = Condition::read(text, true)?;
    condition.change(&mut |scalar| read_aliases(scalar, outputs, sources))?;
    condition.bind(sources)?;
    Ok(condition)
}

/// A group, with a slot for each key and then one for each aggregate.
type Group<'a> = Vec<Option<Cow<'a, DataType>>>;

impl<'a> Record<'a> for &'a [Option<Cow<'_, DataType>>] {
    fn at(self, slot: Slot) -> Option<Cow<'a, DataType>> {
        match slot {
            Slot::Column(at) => self.get(at)?.as_deref().map(Cow::Borrowed),
            Slot::RowId | Slot::Given(_) => None,
        }
    }
}

/// How the rows of a table are read in the order of the first key of an
/// `ORDER BY`, through an index of its column, until there are enough.
pub(crate) struct Ordered<'i> {
    pub(crate) index: &'i Index,
    /// Where the column is in the table.
    pub(crate) column: usize,
    pub(crate) descending: bool,
    nulls_first: bool,
    /// Whether some rows have NULL in the column, which are in no index.
    nulls: bool,
    /// What the `WHERE` says of the values of the column, through the index.
    pub(crate) bounds: filter::Bounds,
    /// How many rows the result needs: those of its `LIMIT` and of its
    /// `OFFSET`.
    count: usize,
}

impl Ordered<'_> {
    /// Whether every row of the table is read first, for those without a
    /// value, which come before the others.
    pub(crate) fn reads_nulls_first(&self) -> bool {
        let unbounded = self.bounds == (Bound::Unbounded, Bound::Unbounded);
        self.nulls && self.nulls_first && unbounded && self.count > 0
    }

    /// Whether reading the first values may leave room for trailing NULLs.
    pub(crate) fn may_read_nulls_last(&self, filtered: bool) -> bool {
        let unbounded = self.bounds == (Bound::Unbounded, Bound::Unbounded);
        self.nulls
            && !self.nulls_first
            && unbounded
            && self.count > 0
            && (filtered || self.index.len() < self.count)
    }

    /// The first rows of `table` that `filter` is true for, in the order of
    /// the column, with all the others that have the same value as the last
    /// one: what comes of sorting them is what comes of sorting all the rows,
    /// as far as they go. Rows of one value are in the order of the table.
    fn first_rows<'r>(
        &self,
        table: &'r Table,
        filter: Option<&Condition>,
    ) -> Result<Vec<&'r Row>, FerrousDBError> {
        let mut first = Vec::new();
        let is_kept = |row: &Row| filter.map_or(Ok(true), |filter| filter.matches(row));
        // Of the rows without a value, which a range leaves out anyway.
        let unbounded = self.bounds == (Bound::Unbounded, Bound::Unbounded);
        let nulls = |first: &mut Vec<&'r Row>| {
            if self.nulls && unbounded && first.len() < self.count {
                filter::count_read(table.rows.len());
                for row in table
                    .rows
                    .iter()
                    .filter(|row| row.get(self.column).is_none())
                {
                    stop::tick()?;
                    if is_kept(row)? {
                        first.push(row);
                    }
                }
            }
            Ok::<(), FerrousDBError>(())
        };
        if self.nulls_first {
            nulls(&mut first)?;
        }
        let Some(values) = self.index.range(self.bounds.clone()) else {
            return Ok(first);
        };
        let mut values: Box<dyn Iterator<Item = (&DataType, &[usize])>> = match self.descending {
            true => Box::new(values.rev()),
            false => Box::new(values),
        };
        while first.len() < self.count {
            let Some((value, positions)) = values.next() else {
                break;
            };
            for row in filter::rows_at(&table.rows, positions).map(|(_, row)| row) {
                filter::count_read(1);
                stop::tick()?;
                // An index that is out of date may tell of another row.
                if row.get(self.column) == Some(value) && is_kept(row)? {
                    first.push(row);
                }
            }
        }
        if !self.nulls_first {
            nulls(&mut first)?;
        }
        Ok(first)
    }
}

/// How to turn records into the rows of the result.
struct Plan {
    outputs: Vec<Scalar>,
    order: Vec<SortKey>,
    distinct: bool,
    limit: Option<usize>,
    offset: usize,
}

struct SortKey {
    scalar: Scalar,
    direction: Direction,
}

struct Direction {
    ascending: bool,
    nulls_first: bool,
    /// How texts are ordered, if not as they are without one.
    collation: Option<Collation>,
}

impl Plan {
    /// Whether what it computes has a value, or NULL, for every record there
    /// can be.
    fn never_fails(&self) -> bool {
        let order = self.order.iter().map(|key| &key.scalar);
        self.outputs.iter().chain(order).all(Scalar::never_fails)
    }

    fn rows<'r, R: Record<'r>>(
        &self,
        records: impl Iterator<Item = R>,
    ) -> Result<Vec<Vec<Option<DataType>>>, FerrousDBError> {
        if self.order.is_empty() {
            return self.slice(records);
        }

        let records: Vec<R> = records.collect();
        let width = self.order.len();
        let mut values = Vec::with_capacity(records.len() * width);
        for record in &records {
            stop::tick()?;
            for key in &self.order {
                values.push(key.scalar.eval(*record)?);
            }
        }
        let mut sorted: Vec<usize> = (0..records.len()).collect();
        // A stable sort, so that equal records stay in insertion order.
        stop::sort_by(&mut sorted, |&a, &b| {
            let keys = self.order.iter().enumerate();
            let value = |record: usize, n: usize| values[record * width + n].as_deref();
            keys.map(|(n, key)| key.direction.compare(value(a, n), value(b, n)))
                .find(|ordering| ordering.is_ne())
                .unwrap_or(Ordering::Equal)
        })?;
        self.slice(sorted.into_iter().map(|index| records[index]))
    }

    /// The rows of the result of records that are handed over one at a time
    /// and only lent, of which `passes` says which are read. Keeps no more of
    /// them than the result needs.
    fn rows_lent(
        &self,
        passes: &dyn Fn(&Row) -> Result<bool, FerrousDBError>,
        feed: impl FnOnce(&mut Sink<'_>) -> Result<(), FerrousDBError>,
    ) -> Result<Vec<Vec<Option<DataType>>>, FerrousDBError> {
        if self.order.is_empty() {
            let limit = self.limit.unwrap_or(usize::MAX);
            let mut rows = Vec::new();
            if limit == 0 {
                return Ok(rows);
            }
            let mut left_out = self.offset;
            let mut seen: HashSet<Vec<Option<DataType>>> = HashSet::new();
            feed(&mut |record| {
                if !passes(record)? {
                    return Ok(true);
                }
                // Only to tell equal rows are those that are left out computed.
                if !self.distinct && left_out > 0 {
                    left_out -= 1;
                    return Ok(true);
                }
                let mut values = Vec::with_capacity(self.outputs.len());
                for output in &self.outputs {
                    values.push(output.eval(record)?.map(Cow::into_owned));
                }
                if self.distinct {
                    if !seen.insert(values.clone()) {
                        return Ok(true);
                    }
                    if left_out > 0 {
                        left_out -= 1;
                        return Ok(true);
                    }
                }
                rows.push(values);
                Ok(rows.len() < limit)
            })?;
            return Ok(rows);
        }

        // With a LIMIT only the first rows in order are of use. They are told
        // as the rows come only where that computes nothing that may fail, or
        // not be the same twice, for a row that sorting them all would not.
        let steady = |key: &SortKey| key.scalar.never_fails() && key.scalar.volatile().is_none();
        let most = self
            .limit
            .filter(|_| !self.distinct && self.order.iter().all(steady));
        let Some(most) = most.map(|limit| limit.saturating_add(self.offset)) else {
            let mut records = Vec::new();
            feed(&mut |record| {
                if passes(record)? {
                    records.push(record.clone());
                }
                Ok(true)
            })?;
            return self.rows(records.iter());
        };
        let mut first = First::new(&self.order, most);
        feed(&mut |record| {
            if passes(record)? {
                first.offer(record)?;
            }
            Ok(true)
        })?;
        let records = first.in_order()?;
        self.slice(records.iter())
    }

    /// The rows with the values that are at `places` of those that satisfy
    /// `filter`, which are not copied. Reads no more than it takes to fill the
    /// limit.
    fn take(
        &self,
        places: &[Option<usize>],
        rows: Vec<Row>,
        filter: Option<&Condition>,
    ) -> Result<Vec<Vec<Option<DataType>>>, FerrousDBError> {
        let limit = self.limit.unwrap_or(usize::MAX);
        let mut left_out = self.offset;
        let width = rows.first().map_or(0, |row| row.values.len());
        let are_all = places.iter().copied().eq((0..width).map(Some));
        let mut taken = Vec::new();
        let mut rows = rows.into_iter();
        while taken.len() < limit {
            let Some(mut row) = rows.next() else {
                break;
            };
            stop::tick()?;
            if matches!(filter, Some(filter) if !filter.matches(&row)?) {
                continue;
            }
            if left_out > 0 {
                left_out -= 1;
                continue;
            }
            let mut take = |at: &Option<usize>| row.values.get_mut((*at)?)?.take();
            taken.push(match are_all {
                true => row.values,
                false => places.iter().map(&mut take).collect(),
            });
        }
        Ok(taken)
    }

    /// Reads no more records than it takes to fill the limit, and copies only
    /// the values it returns.
    fn slice<'r, R: Record<'r>>(
        &self,
        mut records: impl Iterator<Item = R>,
    ) -> Result<Vec<Vec<Option<DataType>>>, FerrousDBError> {
        let limit = self.limit.unwrap_or(usize::MAX);
        let mut left_out = self.offset;
        let mut seen = HashSet::new();
        let mut rows = Vec::new();
        while rows.len() < limit {
            let Some(record) = records.next() else {
                break;
            };
            stop::tick()?;
            // Only to tell equal rows are those that are left out computed.
            if !self.distinct && left_out > 0 {
                left_out -= 1;
                continue;
            }
            if !self.distinct {
                let mut row = Vec::with_capacity(self.outputs.len());
                for output in &self.outputs {
                    row.push(output.eval(record)?.map(Cow::into_owned));
                }
                rows.push(row);
                continue;
            }
            let mut values = Vec::with_capacity(self.outputs.len());
            for output in &self.outputs {
                values.push(output.eval(record)?);
            }
            if seen.contains(&values) {
                continue;
            }
            if left_out > 0 {
                left_out -= 1;
            } else {
                rows.push(
                    values
                        .iter()
                        .map(|value| value.as_deref().cloned())
                        .collect(),
                );
            }
            seen.insert(values);
        }
        Ok(rows)
    }
}

/// The first rows in an order, of those offered one at a time: no more than
/// `most` are kept.
pub(super) struct First<'p> {
    order: &'p [SortKey],
    most: usize,
    /// A heap: the one at the front is the last of them in the order, and
    /// each is after the two that are at twice its place and one more.
    kept: Vec<Kept>,
    /// How many were offered.
    offered: usize,
}

/// A row that is kept, with what it is ordered by.
struct Kept {
    keys: Vec<Option<DataType>>,
    /// Which of those offered it is: of equal rows, the one that came first
    /// stays first.
    at: usize,
    row: Row,
}

impl<'p> First<'p> {
    fn new(order: &'p [SortKey], most: usize) -> Self {
        First {
            order,
            most,
            kept: Vec::new(),
            offered: 0,
        }
    }

    fn compare(order: &[SortKey], left: &Kept, right: &Kept) -> Ordering {
        let keys = order.iter().zip(left.keys.iter().zip(&right.keys));
        keys.map(|(key, (left, right))| key.direction.compare(left.as_ref(), right.as_ref()))
            .find(|ordering| ordering.is_ne())
            .unwrap_or_else(|| left.at.cmp(&right.at))
    }

    pub(super) fn past_limit(&self, value: Option<&DataType>) -> bool {
        self.kept.len() == self.most
            && self.kept.first().is_some_and(|last| {
                self.order[0]
                    .direction
                    .compare(value, last.keys[0].as_ref())
                    .is_gt()
            })
    }

    /// Keeps `record` if it is one of the first so far.
    pub(super) fn offer(&mut self, record: &Row) -> Result<(), FerrousDBError> {
        let at = self.offered;
        self.offered += 1;
        if self.most == 0 {
            return Ok(());
        }
        if let Some(last) = self.kept.first().filter(|_| self.kept.len() == self.most) {
            // One that is equal to the last came after it.
            let mut ordering = Ordering::Equal;
            for (key, held) in self.order.iter().zip(&last.keys) {
                let value = match key.scalar.simple(record) {
                    Some(value) => value,
                    None => key.scalar.eval(record)?,
                };
                ordering = key.direction.compare(value.as_deref(), held.as_ref());
                if ordering.is_ne() {
                    break;
                }
            }
            if ordering.is_ge() {
                return Ok(());
            }
        }
        let mut keys = Vec::with_capacity(self.order.len());
        for key in self.order {
            keys.push(key.scalar.eval(record)?.map(Cow::into_owned));
        }
        let kept = Kept {
            keys,
            at,
            row: record.clone(),
        };
        let order = self.order;
        let after = |left: &Kept, right: &Kept| Self::compare(order, left, right).is_gt();
        if self.kept.len() < self.most {
            // It goes up while it is after the one above it.
            self.kept.push(kept);
            let mut place = self.kept.len() - 1;
            while place > 0 {
                let above = (place - 1) / 2;
                if !after(&self.kept[place], &self.kept[above]) {
                    break;
                }
                self.kept.swap(place, above);
                place = above;
            }
            return Ok(());
        }
        // It takes the place of the last, and goes down while one below it is
        // after it.
        self.kept[0] = kept;
        let mut place = 0;
        loop {
            let mut last = place;
            for below in [2 * place + 1, 2 * place + 2] {
                if below < self.kept.len() && after(&self.kept[below], &self.kept[last]) {
                    last = below;
                }
            }
            if last == place {
                return Ok(());
            }
            self.kept.swap(place, last);
            place = last;
        }
    }

    /// The rows that were kept, in the order.
    fn in_order(mut self) -> Result<Vec<Row>, FerrousDBError> {
        let order = self.order;
        stop::sort_by(&mut self.kept, |left, right| {
            Self::compare(order, left, right)
        })?;
        Ok(self.kept.into_iter().map(|kept| kept.row).collect())
    }
}

impl Direction {
    fn compare(&self, left: Option<&DataType>, right: Option<&DataType>) -> Ordering {
        match (left, right) {
            (Some(left), Some(right)) if self.ascending => {
                Collation::sort(self.collation, left, right)
            }
            (Some(left), Some(right)) => Collation::sort(self.collation, right, left),
            (None, None) => Ordering::Equal,
            (None, Some(_)) if self.nulls_first => Ordering::Less,
            (Some(_), None) if !self.nulls_first => Ordering::Less,
            _ => Ordering::Greater,
        }
    }
}

/// How rows are grouped and what is computed for each group.
struct Grouping {
    keys: Vec<Scalar>,
    aggregates: Vec<Aggregate>,
    /// Which groups are kept.
    filter: Option<Condition>,
}

impl Grouping {
    /// Whether it gives the same for the same rows in another order, which
    /// tells the groups apart and what texts and REALs add up to.
    fn is_of_any_order(&self, sources: &Sources) -> bool {
        let mut aggregates = self.aggregates.iter();
        self.keys.is_empty() && !aggregates.any(|one| one.tells_order(sources))
    }

    /// Puts where a group keeps the value of an expression in the place of the
    /// expression. Says whether it did.
    fn change(&mut self, scalar: &mut Scalar) -> Result<bool, FerrousDBError> {
        let slot = match &*scalar {
            scalar if self.keys.contains(scalar) => {
                self.keys.iter().position(|key| key == scalar).unwrap_or(0)
            }
            Scalar::Aggregate(aggregate) => {
                let known = self.aggregates.iter().position(|other| other == aggregate);
                let index = known.unwrap_or_else(|| {
                    self.aggregates.push(aggregate.clone());
                    self.aggregates.len() - 1
                });
                self.keys.len() + index
            }
            Scalar::Column(column) => {
                let name = column.plain();
                return Err(parse_error(format!(
                    "Column '{name}' has to be in GROUP BY or in an aggregate such as MIN({name})"
                )));
            }
            _ => return Ok(false),
        };
        *scalar = Scalar::Column(Column {
            slot: Some(Slot::Column(slot)),
            ..Column::named(scalar.plain())
        });
        Ok(true)
    }

    /// Whether there is nothing to fail in telling the groups apart, in what
    /// is computed of them and in telling which are kept.
    fn never_fails(&self) -> bool {
        self.keeps_without_failing() && self.aggregates.iter().all(Aggregate::never_fails)
    }

    /// The same with the types of the columns.
    fn never_fails_with(&self, sources: &Sources) -> bool {
        let mut aggregates = self.aggregates.iter();
        self.keeps_without_failing() && aggregates.all(|one| one.never_fails_with(sources))
    }

    fn keeps_without_failing(&self) -> bool {
        self.keys.iter().all(Scalar::never_fails)
            && self.filter.as_ref().is_none_or(Condition::never_fails)
    }

    /// The groups of `rows` that are kept, in the order of their first rows.
    /// Rows without a value for a key are a group of their own.
    fn groups<'a, 'r: 'a, R: Record<'r>>(
        &'a self,
        rows: impl Iterator<Item = R>,
    ) -> Result<Vec<Group<'a>>, FerrousDBError> {
        let mut positions: HashMap<Group<'a>, usize> = HashMap::new();
        let mut totals: Vec<Vec<Total<'a>>> = Vec::new();
        let new_totals = || self.aggregates.iter().map(Total::new).collect();
        if self.keys.is_empty() {
            // Without keys all rows are one group, even when there are none.
            positions.insert(Vec::new(), 0);
            totals.push(new_totals());
        }

        for row in rows {
            stop::tick()?;
            let mut values = Group::with_capacity(self.keys.len() + self.aggregates.len());
            for key in &self.keys {
                values.push(match key.simple(row) {
                    Some(value) => value,
                    None => key.eval(row)?,
                });
            }
            let position = *positions.entry(values).or_insert_with(|| {
                totals.push(new_totals());
                totals.len() - 1
            });
            for total in &mut totals[position] {
                total.add(row)?;
            }
        }

        let mut groups: Vec<Group<'a>> = totals.iter().map(|_| Group::new()).collect();
        for (values, position) in positions {
            groups[position].extend(values);
        }
        for (group, totals) in groups.iter_mut().zip(totals) {
            for total in totals {
                group.push(total.finish()?);
            }
        }
        let Some(filter) = &self.filter else {
            return Ok(groups);
        };
        let mut kept = Vec::with_capacity(groups.len());
        for group in groups {
            if filter.matches(group.as_slice())? {
                kept.push(group);
            }
        }
        Ok(kept)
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
    let direction = Direction {
        ascending,
        nulls_first: ascending,
        collation: None,
    };
    rows.sort_by(|a, b| direction.compare(a.get(column), b.get(column)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::{
            join::Source,
            parser::{command::SQLCommand, sql_parser::parse_sql},
        },
        ColumnSchema,
    };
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
        let source = Source {
            qualifier: table.name.clone(),
            table: Cow::Borrowed(table),
            indexes: Vec::new(),
            rows_known: true,
        };
        run(&read(sql)?, Sources::new(vec![source]))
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
        assert_eq!(
            rows("SELECT city FROM items GROUP BY city HAVING COUNT(*) BETWEEN 1 AND 1"),
            ["Lisboa"]
        );
        assert_eq!(
            rows(
                "SELECT city FROM items GROUP BY items.city HAVING SUM(items.price) / COUNT(*) = 5"
            ),
            ["Porto"]
        );
        assert_eq!(
            rows(
                "SELECT city FROM items GROUP BY city HAVING LENGTH(MIN(city)) IN (6, MAX(price))"
            ),
            ["Lisboa"]
        );

        // Not a name of the aggregate, which has none.
        let sql = "SELECT city FROM items GROUP BY city HAVING COUNT(*) > 1 AND `COUNT(*)` = 'x'";
        assert!(matches!(error(sql), FerrousDBError::ColumnNotFound(_)));
        for sql in [
            "SELECT city FROM items HAVING city = 'Porto'",
            "SELECT city FROM items GROUP BY city HAVING price = 1",
            "SELECT city FROM items GROUP BY city HAVING price BETWEEN 1 AND 2",
            "SELECT city FROM items GROUP BY city HAVING MEDIAN(price) > 1",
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
        ] {
            assert!(
                matches!(error(sql), FerrousDBError::ColumnNotFound(_)),
                "{}",
                sql
            );
        }
        for sql in [
            "SELECT db.items.name FROM items",
            "SELECT name FROM items WHERE db.items.price > 10",
        ] {
            assert!(
                error(sql)
                    .to_string()
                    .contains("A schema before the name of a table, as in db.items."),
                "{sql}"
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
                read(&format!("SELECT * FROM {}", table)).unwrap().from,
                Select::all_from("items").from
            );
        }
        assert_eq!(
            read("SELECT * FROM \"shop.my items\"").unwrap().from,
            Select::all_from("shop.my items").from
        );
        let err = read("SELECT * FROM shop.\"my items\"").unwrap_err();
        assert!(
            err.to_string().contains("as in shop.\"my items\","),
            "{err}"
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
            ("SELECT name FROM items JOIN o", "JOIN without ON"),
            ("SELECT name FROM items LEFT JOIN o", "JOIN without ON"),
            ("SELECT name FROM items JOIN o USING (name)", "USING"),
            ("SELECT name FROM items NATURAL JOIN o", "NATURAL"),
            (
                "SELECT name FROM items LEFT SEMI JOIN o ON true",
                "SEMI JOIN",
            ),
            (
                "SELECT name FROM items GLOBAL JOIN o ON true",
                "GLOBAL JOIN",
            ),
            ("SELECT name FROM items CROSS APPLY o", "APPLY"),
            ("SELECT name FROM items JOIN o(1) ON true", "a function"),
            (
                "SELECT name FROM items JOIN o AS x (a) ON true",
                "renaming the columns",
            ),
            ("SELECT name FROM items JOIN u, o", "JOIN without ON"),
            (
                "SELECT name FROM items JOIN (u JOIN o ON true) ON true",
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
        for (sql, words) in [
            ("VALUES (1)", "Unsupported query type"),
            // A WITH before INSERT is read, for the SELECT that gives the rows.
            (
                "WITH x AS (SELECT 1) INSERT INTO items (name) VALUES ('x')",
                "WITH before INSERT needs a SELECT",
            ),
            (
                "SELECT SOUNDEX(name) FROM items",
                "Unknown function SOUNDEX",
            ),
            ("SELECT price::TEXT FROM items", "CAST(value AS type)"),
            ("SELECT price ^ 2 FROM items", "Unsupported expression"),
            ("SELECT SUM(COUNT(*)) FROM items", "COUNT(*) cannot be used"),
            (
                "SELECT name FROM items ORDER BY 'name'",
                "'name' is the same",
            ),
            ("SELECT name FROM items ORDER BY -1", "-1 is the same"),
            ("SELECT name FROM items GROUP BY 1 + 1", "1 + 1 is the same"),
            ("SELECT name FROM items GROUP BY NULL", "NULL is the same"),
            ("SELECT name", "No FROM clause"),
            ("SELECT *", "No FROM clause"),
            ("SELECT rowid", "No FROM clause"),
            ("SELECT 1 WHERE name = 'x'", "No FROM clause"),
            ("SELECT COUNT(name)", "No FROM clause"),
            ("SELECT COUNT(*) HAVING name = 'x'", "No FROM clause"),
            ("SELECT COUNT(*) GROUP BY name", "No FROM clause"),
        ] {
            let sources = || Sources::new(Vec::new());
            let result = match sql.contains("FROM items") {
                true => run_on(&items(), sql),
                false => read(sql).and_then(|select| run(&select, sources())),
            };
            let err = result.expect_err(sql).to_string();
            assert!(err.contains(words), "{sql}: {err}");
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
            "SELECT \"a \"\"quoted\"\" name\", \"1st\", `x``y` FROM \"shop.items\" LIMIT 0",
            "SELECT name ISNULL AS ISNULL, price NOTNULL AS NOTNULL, city AS GLOB FROM items",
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
            let rows = table.rows.iter().cycle().take(1000);
            rows.inspect(|_| read.set(read.get() + 1))
        };
        let mut name = Scalar::Column(Column::named("name"));
        name.bind(&table).unwrap();
        let mut plan = Plan {
            outputs: vec![name],
            order: Vec::new(),
            distinct: false,
            limit: Some(3),
            offset: 2,
        };
        assert_eq!(plan.rows(many()).unwrap().len(), 3);
        assert_eq!(read.get(), 5);

        plan.limit = Some(0);
        assert!(plan.rows(many()).unwrap().is_empty());
        assert_eq!(read.get(), 0);

        plan.limit = Some(1);
        plan.distinct = true;
        assert_eq!(plan.rows(many()).unwrap().len(), 1);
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
