//! Extended SQL query engine implementing P1.2 relational features:
//! - Common Table Expressions (`WITH [RECURSIVE] name [(cols)] AS (...)`)
//! - Set operations (`UNION`, `UNION ALL`, `INTERSECT`, `EXCEPT`)
//! - Subqueries: derived tables `FROM (SELECT ...)`, `IN (SELECT ...)`,
//!   `EXISTS (SELECT ...)`, and scalar subqueries `(SELECT ...)`
//! - `RIGHT [OUTER] JOIN` and `FULL [OUTER] JOIN`
//! - Window functions (`ROW_NUMBER`, `RANK`, `DENSE_RANK`, `LAG`, `LEAD`,
//!   `FIRST_VALUE`, `LAST_VALUE`, and window `SUM`/`COUNT`/`AVG`/`MIN`/`MAX`
//!   with `OVER ([PARTITION BY ...] [ORDER BY ...])`).

use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::{BTreeSet, HashMap, HashSet},
    ops::{Deref, DerefMut},
};

use sqlparser::ast::{
    self, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, JoinOperator, ObjectName, Query,
    SelectItem as AstSelectItem, SetExpr, SetOperator, SetQuantifier, Statement, TableAlias,
    TableFactor, Value, WindowFrame, WindowFrameBound, WindowFrameUnits, WindowSpec, WindowType,
};

mod as_join;
pub(crate) mod condition;
mod each_row;
mod exists;
pub(crate) mod kept;
pub(crate) mod merge;
mod tables;
pub(crate) mod written;

use self::tables::Tables;
use crate::core::{
    aggregate::is_aggregate,
    condition::Condition,
    db::FerrousDB,
    error_handling::FerrousDBError,
    hashed::{Hash, Numbered},
    index::Index,
    list::Given,
    paged_join::{Again, WithSubqueries},
    parser::limits,
    query::{one_chain, refuse, ResultSet, Select},
    row::{DataType, Real, Row, ROW_ID},
    scalar::Scalar,
    scalar::{Column, Names, Unqualified},
    stop,
    table::{ColumnSchema, Table},
    view::View,
};

/// Most steps of a recursive WITH, each of which reads the rows that the step
/// before it added. One that never ends is an error after this many, in a few
/// seconds, where it would otherwise take all the memory there is.
const MAX_RECURSIVE_STEPS: usize = 1_000_000;
const MAX_QUERY_DEPTH: usize = 32;

/// Returns `true` if `query` uses any advanced SQL feature handled by this
/// module rather than the plain single-block [`Select`] path.
pub(crate) fn is_advanced_query(query: &Query) -> bool {
    if matches!(
        query.body.as_ref(),
        SetExpr::Insert(_) | SetExpr::Update(_) | SetExpr::Values(_) | SetExpr::Table(_)
    ) {
        return false;
    }
    if query.with.is_some() {
        return true;
    }
    set_expr_is_advanced(&query.body)
}

pub(crate) fn query_words(sql: &str) -> Vec<String> {
    use crate::core::parser::dialect::FerrousDialect;
    use sqlparser::tokenizer::{Token, Tokenizer};

    Tokenizer::new(&FerrousDialect, sql)
        .tokenize()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|token| match token {
            Token::Word(word) => Some(word.value),
            _ => None,
        })
        .collect()
}

fn set_expr_is_advanced(body: &SetExpr) -> bool {
    match body {
        SetExpr::SetOperation { .. } | SetExpr::Query(_) => true,
        SetExpr::Select(sel) => {
            let is_derived = |table: &TableFactor| matches!(table, TableFactor::Derived { .. });
            if any_table(&sel.from, &mut |table, _| is_derived(table)) {
                return true;
            }
            for item in &sel.projection {
                match item {
                    AstSelectItem::UnnamedExpr(e)
                    | AstSelectItem::ExprWithAlias { expr: e, .. }
                        if expr_has_advanced(e) =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
            if let Some(w) = &sel.selection {
                if expr_has_advanced(w) {
                    return true;
                }
            }
            if let Some(h) = &sel.having {
                if expr_has_advanced(h) {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

/// Whether `test` is true for one of the tables of a `FROM`, which it is given
/// from left to right, each with what joins it with those before it, if that is
/// written. Those in brackets are given and not the brackets.
pub(crate) fn any_table<'a>(
    from: &'a [ast::TableWithJoins],
    test: &mut dyn FnMut(&'a TableFactor, Option<&'a JoinOperator>) -> bool,
) -> bool {
    fn any<'a>(
        table: &'a TableFactor,
        join: Option<&'a JoinOperator>,
        test: &mut dyn FnMut(&'a TableFactor, Option<&'a JoinOperator>) -> bool,
    ) -> bool {
        match table {
            TableFactor::NestedJoin {
                table_with_joins: inner,
                ..
            } => {
                any(&inner.relation, join, test)
                    || (inner.joins.iter())
                        .any(|one| any(&one.relation, Some(&one.join_operator), test))
            }
            _ => test(table, join),
        }
    }
    from.iter().any(|from| {
        any(&from.relation, None, test)
            || (from.joins.iter()).any(|one| any(&one.relation, Some(&one.join_operator), test))
    })
}

/// Whether `is_known` is true for each column that an expression names, which
/// it is given in the parts it is written in. It is `false` of a kind of
/// expression that the engine does not compute.
pub(crate) fn names_only(expr: &Expr, is_known: &dyn Fn(&[ast::Ident]) -> bool) -> bool {
    let mut left = vec![expr];
    while let Some(expr) = left.pop() {
        let is_known = match expr {
            Expr::Identifier(name) => is_known(std::slice::from_ref(name)),
            Expr::CompoundIdentifier(parts) => is_known(parts),
            _ => true,
        };
        match inside(expr) {
            Some(inside) if is_known => left.extend(inside),
            _ => return false,
        }
    }
    true
}

fn expr_has_advanced(expr: &Expr) -> bool {
    match expr {
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
        Expr::Function(function) if function.over.is_some() => true,
        _ => inside(expr).is_some_and(|inside| inside.into_iter().any(expr_has_advanced)),
    }
}

/// Whether there is a window function (`OVER`) in an expression, itself or
/// inside it.
fn contains_window(expr: &Expr) -> bool {
    matches!(expr, Expr::Function(function) if function.over.is_some())
        || inside(expr).is_some_and(|inside| inside.into_iter().any(contains_window))
}

/// The expressions that `expr` is computed on, for the kinds of expression
/// that the engine computes. There is `None` for any other kind, which nothing
/// here looks into: it goes whole to the engine, which refuses it.
fn inside(expr: &Expr) -> Option<Vec<&Expr>> {
    Some(match expr {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Value(_) => Vec::new(),
        Expr::Nested(one)
        | Expr::UnaryOp { expr: one, .. }
        | Expr::Cast { expr: one, .. }
        | Expr::Collate { expr: one, .. }
        | Expr::Ceil { expr: one, .. }
        | Expr::Floor { expr: one, .. }
        | Expr::IsNull(one)
        | Expr::IsNotNull(one)
        | Expr::IsTrue(one)
        | Expr::IsNotTrue(one)
        | Expr::IsFalse(one)
        | Expr::IsNotFalse(one)
        | Expr::IsUnknown(one)
        | Expr::IsNotUnknown(one) => vec![one.as_ref()],
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom(left, right)
        | Expr::IsNotDistinctFrom(left, right) => vec![left.as_ref(), right.as_ref()],
        Expr::Like {
            expr: one, pattern, ..
        }
        | Expr::ILike {
            expr: one, pattern, ..
        } => vec![one.as_ref(), pattern.as_ref()],
        Expr::Between {
            expr: one,
            low,
            high,
            ..
        } => vec![one.as_ref(), low.as_ref(), high.as_ref()],
        Expr::InList {
            expr: one, list, ..
        } => std::iter::once(one.as_ref()).chain(list).collect(),
        Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => (operand.as_deref().into_iter())
            .chain(conditions)
            .chain(results)
            .chain(else_result.as_deref())
            .collect(),
        Expr::Substring {
            expr: one,
            substring_from,
            substring_for,
            ..
        } => std::iter::once(one.as_ref())
            .chain(substring_from.as_deref())
            .chain(substring_for.as_deref())
            .collect(),
        Expr::Trim {
            expr: one,
            trim_what,
            trim_characters,
            ..
        } => std::iter::once(one.as_ref())
            .chain(trim_what.as_deref())
            .chain(trim_characters.iter().flatten())
            .collect(),
        Expr::Function(function) => {
            let mut all: Vec<&Expr> = Vec::new();
            if let FunctionArguments::List(list) = &function.args {
                for argument in &list.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(one))
                    | FunctionArg::Named {
                        arg: FunctionArgExpr::Expr(one),
                        ..
                    } = argument
                    {
                        all.push(one);
                    }
                }
            }
            all.extend(function.filter.as_deref());
            all.extend(function.within_group.iter().map(|by| &by.expr));
            if let Some(WindowType::WindowSpec(spec)) = &function.over {
                all.extend(&spec.partition_by);
                all.extend(spec.order_by.iter().map(|by| &by.expr));
            }
            all
        }
        _ => return None,
    })
}

/// [`inside`], to change what is there.
fn inside_mut(expr: &mut Expr) -> Option<Vec<&mut Expr>> {
    Some(match expr {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Value(_) => Vec::new(),
        Expr::Nested(one)
        | Expr::UnaryOp { expr: one, .. }
        | Expr::Cast { expr: one, .. }
        | Expr::Collate { expr: one, .. }
        | Expr::Ceil { expr: one, .. }
        | Expr::Floor { expr: one, .. }
        | Expr::IsNull(one)
        | Expr::IsNotNull(one)
        | Expr::IsTrue(one)
        | Expr::IsNotTrue(one)
        | Expr::IsFalse(one)
        | Expr::IsNotFalse(one)
        | Expr::IsUnknown(one)
        | Expr::IsNotUnknown(one) => vec![one.as_mut()],
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom(left, right)
        | Expr::IsNotDistinctFrom(left, right) => vec![left.as_mut(), right.as_mut()],
        Expr::Like {
            expr: one, pattern, ..
        }
        | Expr::ILike {
            expr: one, pattern, ..
        } => vec![one.as_mut(), pattern.as_mut()],
        Expr::Between {
            expr: one,
            low,
            high,
            ..
        } => vec![one.as_mut(), low.as_mut(), high.as_mut()],
        Expr::InList {
            expr: one, list, ..
        } => std::iter::once(one.as_mut()).chain(list).collect(),
        Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => (operand.as_deref_mut().into_iter())
            .chain(conditions)
            .chain(results)
            .chain(else_result.as_deref_mut())
            .collect(),
        Expr::Substring {
            expr: one,
            substring_from,
            substring_for,
            ..
        } => std::iter::once(one.as_mut())
            .chain(substring_from.as_deref_mut())
            .chain(substring_for.as_deref_mut())
            .collect(),
        Expr::Trim {
            expr: one,
            trim_what,
            trim_characters,
            ..
        } => std::iter::once(one.as_mut())
            .chain(trim_what.as_deref_mut())
            .chain(trim_characters.iter_mut().flatten())
            .collect(),
        Expr::Function(function) => {
            let mut all: Vec<&mut Expr> = Vec::new();
            if let FunctionArguments::List(list) = &mut function.args {
                for argument in &mut list.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(one))
                    | FunctionArg::Named {
                        arg: FunctionArgExpr::Expr(one),
                        ..
                    } = argument
                    {
                        all.push(one);
                    }
                }
            }
            all.extend(function.filter.as_deref_mut());
            all.extend(function.within_group.iter_mut().map(|by| &mut by.expr));
            if let Some(WindowType::WindowSpec(spec)) = &mut function.over {
                all.extend(&mut spec.partition_by);
                all.extend(spec.order_by.iter_mut().map(|by| &mut by.expr));
            }
            all
        }
        _ => return None,
    })
}

/// Validates an advanced query's syntax & supported clauses before execution.
pub(crate) fn validate_query(query: &Query) -> Result<(), FerrousDBError> {
    validate_query_depth(query, 0)
}

fn validate_query_depth(query: &Query, depth: usize) -> Result<(), FerrousDBError> {
    if depth > MAX_QUERY_DEPTH {
        return Err(FerrousDBError::ParseError(
            "Query nesting depth limit exceeded".to_string(),
        ));
    }
    if let Some(with) = &query.with {
        for (at, cte) in with.cte_tables.iter().enumerate() {
            let name = &cte.alias.name.value;
            // The second would take the place of the first, without a word.
            let is_it = |other: &ast::Cte| other.alias.name.value.eq_ignore_ascii_case(name);
            if with.cte_tables[..at].iter().any(is_it) {
                return Err(FerrousDBError::ParseError(format!(
                    "WITH has two tables named '{name}'"
                )));
            }
            validate_query_depth(&cte.query, depth + 1)?;
        }
    }
    if query.fetch.is_some() {
        return Err(FerrousDBError::ParseError(
            "FETCH is not supported".to_string(),
        ));
    }
    if !query.locks.is_empty() {
        return Err(FerrousDBError::ParseError(
            "FOR UPDATE / FOR SHARE is not supported".to_string(),
        ));
    }
    refuse(!query.limit_by.is_empty(), "SELECT LIMIT BY")?;
    refuse(query.for_clause.is_some(), "SELECT FOR")?;
    refuse(query.settings.is_some(), "SELECT SETTINGS")?;
    refuse(query.format_clause.is_some(), "SELECT FORMAT")?;
    validate_set_expr(&query.body, depth)
}

fn validate_set_expr(body: &SetExpr, depth: usize) -> Result<(), FerrousDBError> {
    if depth > MAX_QUERY_DEPTH {
        return Err(FerrousDBError::ParseError(
            "Query nesting depth limit exceeded".to_string(),
        ));
    }
    // Flatten chained SetOperations iteratively so long `UNION` chains never overflow the stack.
    let mut stack = vec![body];
    let mut ops_count = 0usize;
    while let Some(cur) = stack.pop() {
        match cur {
            SetExpr::Select(sel) => {
                if let ast::GroupByExpr::Expressions(_, mods) = &sel.group_by {
                    if !mods.is_empty() {
                        return Err(FerrousDBError::ParseError(
                            "WITH ROLLUP, CUBE or TOTALS is not supported".to_string(),
                        ));
                    }
                }
                if sel.from.is_empty() {
                    refuse_aggregates_of_outer_rows(sel)?;
                }
                for item in &sel.projection {
                    match item {
                        AstSelectItem::UnnamedExpr(e)
                        | AstSelectItem::ExprWithAlias { expr: e, .. } => {
                            validate_expr_windows(e)?;
                            validate_subqueries_in(e, depth)?;
                        }
                        _ => {}
                    }
                }
                for condition in sel.selection.iter().chain(&sel.having) {
                    validate_subqueries_in(condition, depth)?;
                }
                one_chain(&sel.from)?;
                let mut valid = Ok(());
                any_table(&sel.from, &mut |table, _| {
                    valid = validate_table_factor(table, depth);
                    valid.is_err()
                });
                valid?;
            }
            SetExpr::Query(q) => validate_query_depth(q, depth + 1)?,
            SetExpr::SetOperation {
                op, left, right, ..
            } => {
                ops_count += 1;
                if ops_count > 512 {
                    return Err(FerrousDBError::ParseError(
                        "Too many chained set operations in one query".to_string(),
                    ));
                }
                match op {
                    SetOperator::Union | SetOperator::Intersect | SetOperator::Except => {}
                }
                stack.push(right);
                stack.push(left);
            }
            SetExpr::Values(values) => {
                validate_values(values)?;
                for value in values.rows.iter().flatten() {
                    validate_subqueries_in(value, depth)?;
                }
            }
            _ => {
                return Err(FerrousDBError::ParseError(
                    "Unsupported query body".to_string(),
                ));
            }
        }
    }
    Ok(())
}

/// Fails if a SELECT without a FROM has an aggregate that names a column, as
/// in `SELECT (SELECT MAX(t.n)) FROM t`. The column is of a SELECT around it,
/// and so is the aggregate, which is over all the rows of that one. Here the
/// subquery is run for each of those rows, and would give another answer.
fn refuse_aggregates_of_outer_rows(sel: &ast::Select) -> Result<(), FerrousDBError> {
    fn outer_column(expr: &Expr) -> Option<&Expr> {
        match expr {
            Expr::CompoundIdentifier(_) => Some(expr),
            _ => inside(expr)?.into_iter().find_map(outer_column),
        }
    }
    fn check(expr: &Expr) -> Result<(), FerrousDBError> {
        if let Expr::Function(function) = expr {
            if let Some(column) = outer_column(expr).filter(|_| is_aggregate_call(function)) {
                return Err(FerrousDBError::ParseError(format!(
                    "No FROM clause in SELECT statement: there is no table for column '{column}' \
                     in {function}: an aggregate over the rows of an outer SELECT goes in that \
                     SELECT, outside of the subquery"
                )));
            }
        }
        inside(expr)
            .unwrap_or_default()
            .into_iter()
            .try_for_each(check)
    }
    let items = sel.projection.iter().filter_map(|item| match item {
        AstSelectItem::UnnamedExpr(expr) | AstSelectItem::ExprWithAlias { expr, .. } => Some(expr),
        _ => None,
    });
    items.chain(&sel.having).try_for_each(check)
}

/// Validates the subqueries of an expression in a query at `depth`. One that
/// is run has no clause that is not looked at.
fn validate_subqueries_in(expr: &Expr, depth: usize) -> Result<(), FerrousDBError> {
    let mut subqueries = subqueries_in(expr).into_iter();
    subqueries.try_for_each(|subquery| validate_query_depth(subquery, depth + 1))
}

/// The subqueries of an expression, but for those inside one of them, in no
/// order. What is inside a kind of expression that the engine does not compute
/// is not looked at: it is refused whole.
fn subqueries_in(expr: &Expr) -> Vec<&Query> {
    let mut found = Vec::new();
    // A chain of operators is as deep as it is long.
    let mut left = vec![expr];
    while let Some(expr) = left.pop() {
        match expr {
            Expr::Subquery(subquery) | Expr::Exists { subquery, .. } => found.push(&**subquery),
            Expr::InSubquery { expr, subquery, .. } => {
                found.push(&**subquery);
                left.push(expr);
            }
            _ => left.extend(inside(expr).unwrap_or_default()),
        }
    }
    found
}

/// VALUES where a query can be: in a WITH, in FROM, or beside a UNION.
fn validate_values(values: &ast::Values) -> Result<(), FerrousDBError> {
    let ast::Values { explicit_row, rows } = values;
    if *explicit_row {
        return Err(FerrousDBError::ParseError(
            "VALUES ROW is not supported".to_string(),
        ));
    }
    let width = rows.first().map_or(0, Vec::len);
    if let Some(other) = rows.iter().find(|row| row.len() != width) {
        return Err(FerrousDBError::ParseError(format!(
            "Every row of VALUES needs as many values as the first, which has {width}: one has {}",
            other.len()
        )));
    }
    rows.iter().flatten().try_for_each(validate_expr_windows)
}

/// The SELECT that gives one row of a VALUES. SQLite calls its columns
/// `column1`, `column2` and so on.
fn select_of_values(row: &[Expr]) -> ast::Select {
    let named = |(at, value): (usize, &Expr)| AstSelectItem::ExprWithAlias {
        expr: value.clone(),
        alias: ast::Ident::new(format!("column{}", at + 1)),
    };
    ast::Select {
        distinct: None,
        top: None,
        projection: row.iter().enumerate().map(named).collect(),
        into: None,
        from: Vec::new(),
        lateral_views: Vec::new(),
        prewhere: None,
        selection: None,
        group_by: ast::GroupByExpr::Expressions(Vec::new(), Vec::new()),
        cluster_by: Vec::new(),
        distribute_by: Vec::new(),
        sort_by: Vec::new(),
        having: None,
        named_window: Vec::new(),
        qualify: None,
        window_before_qualify: false,
        value_table_mode: None,
        connect_by: None,
    }
}

/// Whether a SELECT of `body` has the table `name` in its FROM. One inside a
/// subquery does not count: SQLite refuses a table of a WITH that reads itself
/// from there.
fn reads_in_from(body: &SetExpr, name: &str) -> bool {
    let mut bodies = vec![body];
    while let Some(body) = bodies.pop() {
        match body {
            SetExpr::Select(select) => {
                let is_it = |table: &TableFactor| match table {
                    TableFactor::Table {
                        name: ObjectName(parts),
                        ..
                    } => matches!(parts.as_slice(), [only] if only.value == name),
                    _ => false,
                };
                if any_table(&select.from, &mut |table, _| is_it(table)) {
                    return true;
                }
            }
            SetExpr::SetOperation { left, right, .. } => {
                bodies.push(left);
                bodies.push(right);
            }
            SetExpr::Query(query) => bodies.push(&query.body),
            _ => {}
        }
    }
    false
}

/// `body` as a query of its own, with nothing before or after it.
fn query_of(body: SetExpr) -> Query {
    Query {
        with: None,
        body: Box::new(body),
        order_by: None,
        limit: None,
        limit_by: Vec::new(),
        offset: None,
        fetch: None,
        locks: Vec::new(),
        for_clause: None,
        settings: None,
        format_clause: None,
    }
}

fn validate_expr_windows(expr: &Expr) -> Result<(), FerrousDBError> {
    match expr {
        Expr::Function(f) => {
            if let Some(over) = &f.over {
                match over {
                    WindowType::WindowSpec(WindowSpec {
                        window_name,
                        window_frame,
                        ..
                    }) => {
                        if window_name.is_some() {
                            return Err(FerrousDBError::ParseError(
                                "Named WINDOW references are not supported".to_string(),
                            ));
                        }
                        if let Some(frame) = window_frame {
                            let _ = parse_window_frame(frame)?;
                        }
                    }
                    WindowType::NamedWindow(_) => {
                        return Err(FerrousDBError::ParseError(
                            "Named WINDOW references are not supported".to_string(),
                        ));
                    }
                }
            }
            if let FunctionArguments::List(list) = &f.args {
                for arg in &list.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                    | FunctionArg::Named {
                        arg: FunctionArgExpr::Expr(e),
                        ..
                    } = arg
                    {
                        validate_expr_windows(e)?;
                    }
                }
            }
            Ok(())
        }
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom(left, right)
        | Expr::IsNotDistinctFrom(left, right) => {
            validate_expr_windows(left)?;
            validate_expr_windows(right)
        }
        Expr::UnaryOp { expr: e, .. }
        | Expr::Nested(e)
        | Expr::Cast { expr: e, .. }
        | Expr::IsNull(e)
        | Expr::IsNotNull(e) => validate_expr_windows(e),
        Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            if let Some(op) = operand {
                validate_expr_windows(op)?;
            }
            for c in conditions {
                validate_expr_windows(c)?;
            }
            for r in results {
                validate_expr_windows(r)?;
            }
            if let Some(er) = else_result {
                validate_expr_windows(er)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_table_factor(tf: &TableFactor, depth: usize) -> Result<(), FerrousDBError> {
    match tf {
        TableFactor::Table {
            with_hints,
            with_ordinality,
            ..
        } => {
            if !with_hints.is_empty() {
                return Err(FerrousDBError::ParseError(
                    "WITH hints in FROM are not supported".to_string(),
                ));
            }
            if *with_ordinality {
                return Err(FerrousDBError::ParseError(
                    "WITH ORDINALITY is not supported".to_string(),
                ));
            }
            Ok(())
        }
        TableFactor::Derived {
            lateral, subquery, ..
        } => {
            if *lateral {
                return Err(FerrousDBError::ParseError(
                    "LATERAL subqueries are not supported".to_string(),
                ));
            }
            validate_query_depth(subquery, depth + 1)
        }
        _ => Err(FerrousDBError::ParseError(
            "Unsupported table source in FROM".to_string(),
        )),
    }
}

/// Runs an extended query on a database that is in memory.
pub(crate) fn execute_advanced_sql(db: &FerrousDB, sql: &str) -> Result<ResultSet, FerrousDBError> {
    on_a_deep_stack(sql, || {
        execute_advanced_sql_inner(Tables::lent(db), sql).map(|found| found.result)
    })
}

pub(crate) fn execute_view_query(
    db: &FerrousDB,
    sql: &str,
    depth: usize,
) -> Result<ResultSet, FerrousDBError> {
    on_a_deep_stack_at(depth, sql, || {
        execute_advanced_sql_inner(Tables::view(db, depth, false), sql).map(|found| found.result)
    })
}

pub(crate) fn describe_view_query(
    db: &FerrousDB,
    sql: &str,
    depth: usize,
) -> Result<Evaluated, FerrousDBError> {
    on_a_deep_stack_at(depth, sql, || {
        execute_advanced_sql_inner(Tables::view(db, depth, true), sql)
    })
}

/// The tables of a database, for a query that reads them only where it has to:
/// of one that is kept in pages, or of one that is in memory and lent.
pub(crate) trait Stored: Sync {
    /// The columns of the table of this name, if there is one.
    fn columns(&self, name: &str) -> Option<&[ColumnSchema]>;

    /// How many rows that table has.
    fn rows(&self, name: &str) -> Option<usize>;

    /// The names of the tables.
    fn names(&self) -> Vec<&str>;

    /// Whether there is a table of this name.
    fn has(&self, name: &str) -> bool {
        self.columns(name).is_some()
    }

    /// The indexes of the table of this name, without its rows, and not those
    /// of its keys.
    fn indexes(&self, name: &str) -> Vec<(String, Index)>;

    /// Whether one of those is on a column alone, and of all the rows.
    fn is_indexed(&self, name: &str, column: &str) -> bool;

    /// The table of this name and its indexes, if it is in memory, so that
    /// nothing of it has to be copied.
    fn lent(&self, _name: &str) -> Option<(&Table, Vec<&Index>)> {
        None
    }

    /// The table of this name with all its rows and without the indexes of
    /// its keys, or `None` if the database has no such table.
    fn table(&self, name: &str) -> Result<Option<Table>, FerrousDBError>;

    /// What a `SELECT` of tables and views of the database gives, where it is
    /// read from the pages without reading a whole table: a count that the
    /// catalog has, or rows that an index or a `LIMIT` tells. `None` where it
    /// is not, which a failure is too: the `SELECT` is then run on copies of
    /// its tables, and fails there as it is to fail.
    fn select_part(&self, select: &Select) -> Option<ResultSet>;

    /// The same, where it is read from the pages by reading its tables
    /// whole, a row at a time, without a copy of them being made.
    fn select_whole(&self, select: &Select) -> Option<ResultSet>;

    /// What its pages are as of, if nothing but what it is called for changes
    /// when they do.
    fn version(&self) -> Option<(u64, u32)> {
        None
    }

    /// What a `SELECT` gives that reads tables that the query made, those in
    /// `made`, and maybe some of the database, where nothing of the database
    /// has to be copied for it. `None` is as in [`Stored::select_part`], and
    /// of one that would read a table of the database whole when it may not.
    fn select_beside(
        &self,
        _select: &Select,
        _made: &[&Table],
        _may_read_whole: bool,
        _again: &mut Again,
    ) -> Option<ResultSet> {
        None
    }

    /// What a `SELECT` with subqueries that read its row gives, where it is run
    /// on the pages, if it does not fail. It may be all of the statement.
    ///
    /// [`Self::may_run_each`] says whether to ask.
    fn for_each(&self, _asked: WithSubqueries, _is_all: bool) -> Option<ResultSet> {
        None
    }

    fn may_run_each(&self) -> bool {
        false
    }
}

/// Its rows are in memory: what a part of the query reads of the database
/// alone is read there, with its indexes.
impl Stored for FerrousDB {
    fn columns(&self, name: &str) -> Option<&[ColumnSchema]> {
        self.tables.get(name).map(|table| table.schema.as_slice())
    }

    fn rows(&self, name: &str) -> Option<usize> {
        self.tables.get(name).map(|table| table.rows.len())
    }

    fn names(&self) -> Vec<&str> {
        self.tables.keys().map(String::as_str).collect()
    }

    fn indexes(&self, name: &str) -> Vec<(String, Index)> {
        let indexes = self.indexes.iter();
        let indexes = indexes.filter(|(_, index)| index.table_name() == name);
        let indexes = indexes.map(|(name, index)| (name.clone(), index.emptied()));
        indexes.collect()
    }

    fn is_indexed(&self, name: &str, column: &str) -> bool {
        let mut indexes = self.indexes.values();
        indexes.any(|index| index.table_name() == name && index.column_name() == Some(column))
    }

    fn lent(&self, name: &str) -> Option<(&Table, Vec<&Index>)> {
        let table = self.tables.get(name)?;
        Some((table, self.indexes_on(name)))
    }

    fn table(&self, name: &str) -> Result<Option<Table>, FerrousDBError> {
        Ok(self.tables.get(name).map(|table| {
            let mut copy = Table::new(table.name.clone(), table.schema.clone());
            copy.constraints.clone_from(&table.constraints);
            copy.rows.clone_from(&table.rows);
            copy.next_id = table.next_id;
            copy.is_view = table.is_view;
            copy
        }))
    }

    fn select_part(&self, select: &Select) -> Option<ResultSet> {
        self.select(select).ok()
    }

    fn select_whole(&self, _: &Select) -> Option<ResultSet> {
        None
    }
}

/// As [`execute_advanced_sql`], on a database that is kept in pages.
///
/// `views` are those of the database. The rows of a table are taken from
/// `stored` when a part of the query reads them, once for the query, and not
/// at all for a part that `stored` runs on the pages.
pub(crate) fn execute_advanced_sql_stored(
    views: HashMap<String, View>,
    stored: &dyn Stored,
    sql: &str,
) -> Result<ResultSet, FerrousDBError> {
    on_a_deep_stack(sql, move || {
        execute_advanced_sql_inner(Tables::stored(views, stored), sql).map(|found| found.result)
    })
}

/// What a `SELECT` of several tables of a database that is kept in pages gives,
/// reading of each only the columns that it needs, and only the rows that may be
/// in the result where its `WHERE` tells which.
pub(crate) fn select_stored(
    stored: &dyn Stored,
    select: &Select,
) -> Result<ResultSet, FerrousDBError> {
    Tables::stored(HashMap::new(), stored).select(select)
}

/// The stack for a query, or `None` to run it on that of the caller: starting a
/// thread takes longer than most small queries. A view read through others, as
/// many as `depth`, is run inside of what runs them, so every few have one.
#[cfg(not(target_arch = "wasm32"))]
fn stack_bytes(depth: usize, sql: &str) -> Result<Option<usize>, FerrousDBError> {
    const BYTES: usize = 16 * 1024 * 1024;
    const VIEWS: usize = 6;

    let bytes = match sql.len() {
        0..=128 => None,
        _ => limits::stack_bytes(sql)?,
    };
    let is_deep = depth != 0 && depth.is_multiple_of(VIEWS);
    Ok(bytes
        .map(|bytes| bytes.max(BYTES))
        .or(is_deep.then_some(BYTES)))
}

/// Runs a query on a stack that fits the tree of a long one, at the moment of
/// the statement that it is a part of, and for as long as that may run.
fn on_a_deep_stack<T: Send>(
    sql: &str,
    run: impl FnOnce() -> Result<T, FerrousDBError> + Send,
) -> Result<T, FerrousDBError> {
    on_a_deep_stack_at(0, sql, run)
}

/// As [`on_a_deep_stack`], for a view that is read through `depth` others.
#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
fn on_a_deep_stack_at<T: Send>(
    depth: usize,
    sql: &str,
    run: impl FnOnce() -> Result<T, FerrousDBError> + Send,
) -> Result<T, FerrousDBError> {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(stack_bytes) = stack_bytes(depth, sql)? {
        use crate::core::clock;

        let moment = clock::moment();
        let watch = stop::watch();
        return std::thread::scope(|s| {
            std::thread::Builder::new()
                .stack_size(stack_bytes)
                .spawn_scoped(s, move || {
                    let _running = clock::start_at(moment);
                    stop::go_on(watch).ended(run())
                })
                .map_err(FerrousDBError::IoError)?
                .join()
                .unwrap_or_else(|_| {
                    Err(FerrousDBError::Evaluation(
                        "Advanced query evaluation aborted".to_string(),
                    ))
                })
        });
    }
    run()
}

fn execute_advanced_sql_inner<'s>(
    tables: Tables<'s>,
    sql: &str,
) -> Result<Evaluated, FerrousDBError> {
    let stmts = limits::parse_within_limits(sql, |parser| {
        parser
            .parse_statements()
            .map_err(|e| FerrousDBError::ParseError(e.to_string()))
    })?;
    let [Statement::Query(query)] = stmts.as_slice() else {
        return Err(FerrousDBError::ParseError(
            "Expected a single SELECT query".to_string(),
        ));
    };
    validate_query(query)?;
    let mut ctx = EvalCtx::new(tables);
    let mut found = ctx.eval_query(query)?;
    found.dependencies = ctx.tables.take_dependencies();
    Ok(found)
}

type WindowExpressions = (Vec<Vec<Option<DataType>>>, Vec<Option<String>>);

/// The rows and, when binding a view, the declared types of its columns.
pub(crate) struct Evaluated {
    pub(crate) result: ResultSet,
    pub(crate) kinds: Vec<Option<String>>,
    pub(crate) dependencies: Vec<String>,
}

impl Evaluated {
    fn typed(result: ResultSet, kinds: Vec<Option<String>>) -> Self {
        Self {
            result,
            kinds,
            dependencies: Vec::new(),
        }
    }
}
impl Deref for Evaluated {
    type Target = ResultSet;

    fn deref(&self) -> &ResultSet {
        &self.result
    }
}

impl DerefMut for Evaluated {
    fn deref_mut(&mut self) -> &mut ResultSet {
        &mut self.result
    }
}

fn merge_view_kinds(
    left: &mut [Option<String>],
    right: Vec<Option<String>>,
) -> Result<(), FerrousDBError> {
    for (left, right) in left.iter_mut().zip(right) {
        match (left.as_ref(), right.as_ref()) {
            (Some(a), Some(b)) if a != b => {
                return Err(FerrousDBError::TypeMismatch(format!(
                "View query combines {a} and {b} in one column: use CAST to give both the same type"
            )))
            }
            (None, _) => *left = right,
            _ => {}
        }
    }
    Ok(())
}

struct EvalCtx<'s> {
    /// The tables that the query reads, and those that its parts give.
    tables: Tables<'s>,
    temp_seq: usize,
    depth: usize,
    /// [`MAX_RECURSIVE_STEPS`], which a test makes fewer.
    max_recursive_steps: usize,
    /// Whether correlated subqueries are run once for all the rows of the
    /// outer table where they can be. A test turns it off, to compare.
    run_once: bool,
    /// Whether a query in a `FROM` is put inside of the one that reads it
    /// where it can be. A test turns it off, to compare.
    merges: bool,
    /// For how many rows of an outer table correlated subqueries were run one
    /// by one, which a test counts.
    rows_one_by_one: usize,
}

impl<'s> EvalCtx<'s> {
    fn new(tables: Tables<'s>) -> Self {
        EvalCtx {
            tables,
            temp_seq: 0,
            depth: 0,
            max_recursive_steps: MAX_RECURSIVE_STEPS,
            run_once: true,
            merges: true,
            rows_one_by_one: 0,
        }
    }
}

impl EvalCtx<'_> {
    fn next_temp_name(&mut self, prefix: &str) -> String {
        self.temp_seq += 1;
        format!("__ferrous_{prefix}_{}", self.temp_seq)
    }

    fn insert_temp_table(
        &mut self,
        name: &str,
        rs: Evaluated,
        col_aliases: Option<&[String]>,
    ) -> Result<(), FerrousDBError> {
        let ResultSet { columns, rows } = rs.result;
        let columns = match col_aliases {
            Some(aliases) if !aliases.is_empty() => {
                if aliases.len() != columns.len() {
                    return Err(FerrousDBError::ParseError(format!(
                        "CTE '{name}' specifies {} column(s), but query returns {}",
                        aliases.len(),
                        columns.len()
                    )));
                }
                aliases
            }
            _ => columns.as_slice(),
        };
        self.put_rows(name, columns, &rs.kinds, rows);
        Ok(())
    }

    /// Makes a table of these rows, whose columns are of these types or, where
    /// there is none, of the type of their first value.
    fn put_rows(
        &mut self,
        name: &str,
        columns: &[String],
        kinds: &[Option<String>],
        rows: Vec<Vec<Option<DataType>>>,
    ) {
        let mut table = table_for(name, columns, kinds, &rows);
        fill(&mut table, rows);
        self.tables.put(name.to_string(), table);
    }

    /// Gives a type to the columns of `found` that have no value to tell it
    /// by, as all do when there are no rows: the one that how it is written
    /// says. A table made of it then refuses what it refuses with rows, and
    /// nothing else. What `describe` evaluates is what gave `found`.
    fn type_columns(
        &self,
        found: &mut Evaluated,
        describe: impl FnOnce(&mut EvalCtx) -> Result<Evaluated, FerrousDBError>,
    ) {
        // There all columns have their types.
        if self.tables.view_mode() {
            return;
        }
        let untyped = columns_without_values(&found.result.rows, found.result.columns.len());
        if untyped.is_empty() {
            return;
        }
        let described = self.kinds(describe);
        found.kinds.resize(found.result.columns.len(), None);
        for column in untyped {
            found.kinds[column] = described.get(column).cloned().flatten();
        }
    }

    /// The types of the columns that a part of the query gives, whatever the
    /// rows are. There are none if it is not read without its rows.
    fn kinds(
        &self,
        describe: impl FnOnce(&mut EvalCtx) -> Result<Evaluated, FerrousDBError>,
    ) -> Vec<Option<String>> {
        let mut ctx = EvalCtx {
            temp_seq: self.temp_seq,
            depth: self.depth,
            ..EvalCtx::new(self.tables.without_rows())
        };
        describe(&mut ctx).map_or_else(|_| Vec::new(), |described| described.kinds)
    }

    fn eval_query(&mut self, query: &Query) -> Result<Evaluated, FerrousDBError> {
        if self.depth > MAX_QUERY_DEPTH {
            return Err(FerrousDBError::ParseError(
                "Query nesting depth limit exceeded".to_string(),
            ));
        }
        if self.tables.schema_only() {
            validate_query_depth(query, self.depth)?;
        }
        self.depth += 1;
        let res = self.eval_query_inner(query);
        self.depth -= 1;
        res
    }

    fn eval_query_inner(&mut self, query: &Query) -> Result<Evaluated, FerrousDBError> {
        let parts = self.tables.parts;
        let is_merged = parts.is_some_and(|parts| parts.is_merged(query));
        let merges = self.merges && !is_merged;
        let merged = match merges && !self.tables.view_mode() && !self.tables.schema_only() {
            true => merge::merged(query, Some(&|name| self.tables.columns_of(name))),
            false => None,
        };
        let query = merged.as_ref().unwrap_or(query);
        // What a WITH of an outer query made with the same name is put back
        // when this one ends, and a table of the database is seen again.
        let mut saved_tables: Vec<(String, Option<Table>)> = Vec::new();
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                let name = cte.alias.name.value.clone();
                let aliases: Vec<String> =
                    cte.alias.columns.iter().map(|c| c.value.clone()).collect();
                let prev = self.tables.made(&name);
                saved_tables.push((name.clone(), prev));

                let mut rs = self.eval_cte(&name, &aliases, &cte.query)?;
                self.type_columns(&mut rs, |ctx| ctx.eval_cte(&name, &aliases, &cte.query));
                self.insert_temp_table(&name, rs, Some(&aliases))?;
            }
        }

        let mut base = match query.body.as_ref() {
            SetExpr::SetOperation { .. } => self.eval_set_operation_chain(&query.body)?,
            SetExpr::Query(inner) => self.eval_query(inner)?,
            SetExpr::Select(sel) => match parts.and_then(|parts| parts.at(query)) {
                Some(part) => self.eval_part(part)?,
                None => self.eval_select_block(sel, query)?,
            },
            SetExpr::Values(values) => self.eval_values(values)?,
            _ => {
                return Err(FerrousDBError::ParseError(
                    "Unsupported query body".to_string(),
                ));
            }
        };

        // For SetOperation or wrapped Query, apply outer ORDER BY / LIMIT / OFFSET here.
        if !matches!(query.body.as_ref(), SetExpr::Select(_)) {
            if let Some(ob) = &query.order_by {
                apply_result_order_by(&mut base, &ob.exprs)?;
            }
            apply_limit_offset(&mut base, query.limit.as_ref(), query.offset.as_ref())?;
        }

        for (name, prev) in saved_tables.into_iter().rev() {
            match prev {
                Some(t) => self.tables.put(name, t),
                None => self.tables.take(&name),
            }
        }

        Ok(base)
    }

    /// Evaluates an arbitrarily long left-associative chain of set operations
    /// (`UNION`, `INTERSECT`, `EXCEPT`) iteratively in $O(1)$ stack frames.
    fn eval_set_operation_chain(&mut self, root: &SetExpr) -> Result<Evaluated, FerrousDBError> {
        let mut ops: Vec<(SetOperator, SetQuantifier, &SetExpr)> = Vec::new();
        let mut cur = root;
        while let SetExpr::SetOperation {
            op,
            set_quantifier,
            left,
            right,
        } = cur
        {
            ops.push((*op, *set_quantifier, right.as_ref()));
            cur = left.as_ref();
        }
        let mut acc = self.eval_set_expr(cur)?;
        for (op, quantifier, rhs) in ops.into_iter().rev() {
            let rrs = self.eval_set_expr(rhs)?;
            merge_view_kinds(&mut acc.kinds, rrs.kinds)?;
            acc.result = combine_set_op(op, quantifier, acc.result, rrs.result)?;
        }
        Ok(acc)
    }

    fn eval_set_expr(&mut self, expr: &SetExpr) -> Result<Evaluated, FerrousDBError> {
        if let Some(part) = self.tables.parts.and_then(|parts| parts.at(expr)) {
            return self.eval_part(part);
        }
        let q = Query {
            with: None,
            body: Box::new(expr.clone()),
            order_by: None,
            limit: None,
            limit_by: Vec::new(),
            offset: None,
            fetch: None,
            locks: Vec::new(),
            for_clause: None,
            settings: None,
            format_clause: None,
        };
        self.eval_query(&q)
    }

    /// The rows of a VALUES, each computed as a SELECT without FROM.
    fn eval_values(&mut self, values: &ast::Values) -> Result<Evaluated, FerrousDBError> {
        let mut rows = values.rows.iter();
        let first = rows.next().ok_or_else(|| {
            FerrousDBError::ParseError("VALUES needs at least one row".to_string())
        })?;
        let mut out = self.eval_query(&query_of(SetExpr::Select(Box::new(select_of_values(
            first,
        )))))?;
        for row in rows {
            stop::tick()?;
            let select = SetExpr::Select(Box::new(select_of_values(row)));
            let found = self.eval_query(&query_of(select))?;
            merge_view_kinds(&mut out.kinds, found.kinds)?;
            out.rows.extend(found.result.rows);
        }
        Ok(out)
    }

    /// The rows of a table of a WITH. It is recursive if it is a UNION whose
    /// second part reads the table itself, whether RECURSIVE is written or
    /// not: SQLite goes by that too, and takes the word for nothing.
    fn eval_cte(
        &mut self,
        name: &str,
        aliases: &[String],
        cte_query: &Query,
    ) -> Result<Evaluated, FerrousDBError> {
        let (set_quantifier, left, right) = match cte_query.body.as_ref() {
            SetExpr::SetOperation {
                op: SetOperator::Union,
                set_quantifier,
                left,
                right,
            } if reads_in_from(right, name) => (set_quantifier, left, right),
            _ => return self.eval_query(cte_query),
        };
        if reads_in_from(left, name) {
            return Err(FerrousDBError::ParseError(format!(
                "Recursive WITH '{name}' reads itself before its last UNION: \
                 only the SELECT after it can"
            )));
        }
        let union_all = matches!(set_quantifier, SetQuantifier::All);
        let anchor = self.eval_set_expr(left)?;
        let cols = if !aliases.is_empty() {
            aliases.to_vec()
        } else {
            anchor.columns.clone()
        };
        let mut seen: HashSet<Vec<Option<DataType>>> = HashSet::new();
        // Those that the last step gave are not among these yet: the next one
        // reads them first.
        let mut accumulated: Vec<Vec<Option<DataType>>> = Vec::new();
        let mut working = anchor.result.rows;
        if !union_all {
            working.retain(|row| seen.insert(row.clone()));
        }
        let mut kinds = anchor.kinds;

        // A LIMIT ends the recursion, as in SQLite, and is the usual way to
        // end one that has no WHERE. With an ORDER BY the rows it keeps are
        // not the first ones made.
        let enough = match (&cte_query.order_by, &cte_query.limit) {
            (None, Some(limit)) => {
                let skipped = match &cte_query.offset {
                    Some(offset) => parse_usize_expr("OFFSET", &offset.value)?,
                    None => 0,
                };
                Some(parse_usize_expr("LIMIT", limit)?.saturating_add(skipped))
            }
            _ => None,
        };
        // A step that is one SELECT of tables is read once and run for each
        // step. Any other is read again each time, which it needs: what stands
        // for its subqueries depends on the rows of the step.
        let part = self.tables.parts.and_then(|parts| parts.at(right.as_ref()));
        let part = part.filter(|part| part.made.is_empty());
        let step = match (right.as_ref(), part) {
            (_, Some(part)) => Some(Cow::Borrowed(&part.select)),
            (SetExpr::Select(_), None) if !set_expr_is_advanced(right) => {
                let select = Select::from_ast(&query_of(right.as_ref().clone()))?;
                Some(Cow::Owned(select))
            }
            _ => None,
        };
        let version = self.tables.version();
        let mut again = part.map_or_else(Again::default, |part| part.take(version));
        again.will_repeat();

        // The types of its columns, once a step starts from rows that do not
        // tell them all: one that goes up a tree reaches its root.
        let mut described: Option<Vec<Option<String>>> = None;
        let describe = |ctx: &Self, described: &mut Option<Vec<Option<String>>>, column: usize| {
            let kinds = described
                .get_or_insert_with(|| ctx.kinds(|ctx| ctx.eval_cte(name, aliases, cte_query)));
            kinds.get(column).cloned().flatten()
        };
        let max_steps = self.max_recursive_steps;
        let mut steps = 0usize;
        let mut begin_step = || -> Result<(), FerrousDBError> {
            steps += 1;
            stop::tick()?;
            if steps > max_steps {
                return Err(FerrousDBError::ParseError(format!(
                    "Recursive WITH '{name}' did not end after {max_steps} steps"
                )));
            }
            Ok(())
        };
        let is_short = |rows: usize| -> bool { enough.is_none_or(|enough| rows < enough) };

        // Where the step is read from the pages, its rows need not be put with
        // the tables of the query each time.
        let beside = step
            .as_ref()
            .and_then(|step| self.tables.beside(step, name));
        if let (Some(beside), Some(step)) = (beside, &step) {
            let mut table: Option<Table> = None;
            while !working.is_empty() && is_short(accumulated.len() + working.len()) {
                let mut work_kinds = Vec::new();
                for column in columns_without_values(&working, cols.len()) {
                    work_kinds.resize(cols.len(), None);
                    work_kinds[column] = describe(self, &mut described, column);
                }
                let held = match &mut table {
                    Some(held) if has_columns(held, &cols, &work_kinds, &working) => held,
                    other => other.insert(table_for(name, &cols, &work_kinds, &working)),
                };
                fill(held, working);
                let Some(next) = beside.select(step, held, &mut again) else {
                    // The step is run in another way, from the same rows.
                    working = held.rows.drain(..).map(|row| row.values).collect();
                    break;
                };
                begin_step()?;
                if next.columns.len() != cols.len() {
                    return Err(unlike_columns(name, cols.len(), next.columns.len()));
                }
                accumulated.extend(held.rows.drain(..).map(|row| row.values));
                working = next.rows;
                if !union_all {
                    working.retain(|row| seen.insert(row.clone()));
                }
            }
        }

        let mut is_first = true;
        while (self.tables.schema_only() && is_first)
            || (!working.is_empty() && is_short(accumulated.len() + working.len()))
        {
            is_first = false;
            begin_step()?;
            let mut work_kinds = kinds.clone();
            if !self.tables.view_mode() {
                work_kinds = vec![None; cols.len()];
                for column in columns_without_values(&working, cols.len()) {
                    work_kinds[column] = describe(self, &mut described, column);
                }
            }
            accumulated.extend(working.iter().cloned());
            self.put_rows(name, &cols, &work_kinds, working);
            let next_rs = match &step {
                Some(step) => self.tables.evaluate_again(step, &mut again)?,
                None => self.eval_set_expr(right)?,
            };
            if next_rs.columns.len() != cols.len() {
                return Err(unlike_columns(name, cols.len(), next_rs.columns.len()));
            }
            merge_view_kinds(&mut kinds, next_rs.kinds)?;
            working = next_rs.result.rows;
            if !union_all {
                working.retain(|row| seen.insert(row.clone()));
            }
        }
        accumulated.append(&mut working);
        if let Some(part) = part {
            part.leave(version, again);
        }

        let mut out = ResultSet {
            columns: cols,
            rows: accumulated,
        };
        if let Some(ob) = &cte_query.order_by {
            apply_result_order_by(&mut out, &ob.exprs)?;
        }
        apply_limit_offset(
            &mut out,
            cte_query.limit.as_ref(),
            cte_query.offset.as_ref(),
        )?;
        Ok(Evaluated::typed(out, kinds))
    }

    fn eval_select_block(
        &mut self,
        sel: &ast::Select,
        outer_query: &Query,
    ) -> Result<Evaluated, FerrousDBError> {
        let mut sel = sel.clone();
        let mut given = Vec::new();

        // What follows knows of joins alone, from left to right.
        let chain = one_chain(&sel.from)?;
        if let Some(Cow::Owned(chain)) = chain {
            sel.from = vec![chain];
        }

        // 1. Materialize derived tables (`FROM (SELECT ...)`) into temp tables.
        for twj in &mut sel.from {
            self.rewrite_table_factor(&mut twj.relation)?;
            for j in &mut twj.joins {
                self.rewrite_table_factor(&mut j.relation)?;
            }
        }

        // 1b. Handle correlated subqueries (`EXISTS`, `IN (SELECT ...)`, scalar
        //     subqueries referencing an outer FROM qualifier) per outer row!
        if sel.from.len() == 1
            && sel.from[0].joins.is_empty()
            && !has_window_functions(&sel)
            && sel.group_by == ast::GroupByExpr::Expressions(Vec::new(), Vec::new())
            && sel.having.is_none()
            && has_correlated_subquery(&sel)
        {
            if let Some(found) = self.eval_each_row(&sel, outer_query) {
                return Ok(found);
            }
            if let (Some(condition), TableFactor::Table { name, .. }, Some(qualifier)) = (
                &mut sel.selection,
                &sel.from[0].relation,
                table_factor_qual(&sel.from[0].relation),
            ) {
                let table = name.0.last().map_or("", |name| &name.value);
                self.exists_as_lists(condition, table, &qualifier, &mut given);
            }
            if has_correlated_subquery(&sel) {
                return match rows_come_first(&sel, outer_query) {
                    true => self.eval_on_rows_where(sel, outer_query),
                    false => self.eval_correlated_select(&sel, outer_query),
                };
            }
        }
        // Elsewhere, a subquery knows nothing of the row around it.
        if let Some(qualifier) = row_read_by_subquery(&sel) {
            return Err(FerrousDBError::ParseError(format!(
                "A subquery reads the row of {qualifier} around it, which is done only where the \
                 SELECT around it has one table in FROM and no GROUP BY, HAVING or window function"
            )));
        }

        // The rows that an `IN (SELECT ...)` has may be those of a join.
        if let Some(found) = self.eval_as_join(&sel, outer_query) {
            return Ok(found);
        }

        // 2. Rewrite uncorrelated subqueries (`EXISTS`, `IN (SELECT ...)`, scalar `(SELECT ...)`)
        //    in WHERE, HAVING, and projection.
        if let Some(w) = &mut sel.selection {
            self.rewrite_subqueries_in_expr(w, Some(&mut given))?;
        }
        if let Some(h) = &mut sel.having {
            self.rewrite_subqueries_in_expr(h, Some(&mut given))?;
        }
        for item in &mut sel.projection {
            self.rewrite_projection(item)?;
        }

        // 3. Handle Window Functions (`OVER (...)`) if present in projection!
        if has_window_functions(&sel) {
            return self.eval_window_select(&sel, outer_query);
        }

        // 4. Lower to standard `Select` and run it on the tables.
        let plain_q = Query {
            with: None,
            body: Box::new(SetExpr::Select(Box::new(sel))),
            order_by: outer_query.order_by.clone(),
            limit: outer_query.limit.clone(),
            limit_by: Vec::new(),
            offset: outer_query.offset.clone(),
            fetch: None,
            locks: Vec::new(),
            for_clause: None,
            settings: None,
            format_clause: None,
        };
        let parsed = Select::from_ast(&plain_q).map_err(|err| Given::told(&given, err))?;
        self.tables.evaluate(&parsed)
    }

    fn rewrite_projection(&mut self, item: &mut AstSelectItem) -> Result<(), FerrousDBError> {
        match item {
            AstSelectItem::UnnamedExpr(expr) => {
                let name =
                    (self.tables.view_mode() && expr_has_advanced(expr)).then(|| expr.to_string());
                self.rewrite_subqueries_in_expr(expr, None)?;
                if let Some(name) = name {
                    *item = AstSelectItem::ExprWithAlias {
                        expr: expr.clone(),
                        alias: ast::Ident::with_quote('"', name),
                    };
                }
            }
            AstSelectItem::ExprWithAlias { expr, .. } => {
                self.rewrite_subqueries_in_expr(expr, None)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn rewrite_table_factor(&mut self, tf: &mut TableFactor) -> Result<(), FerrousDBError> {
        if let TableFactor::Derived {
            subquery, alias, ..
        } = tf
        {
            let mut rs = self.eval_query(subquery)?;
            self.type_columns(&mut rs, |ctx| ctx.eval_query(subquery));
            let temp = self.next_temp_name("subq");
            let col_aliases: Vec<String> = alias
                .as_ref()
                .map(|a| a.columns.iter().map(|c| c.value.clone()).collect())
                .unwrap_or_default();
            self.insert_temp_table(&temp, rs, Some(&col_aliases))?;
            let new_alias = alias.as_ref().map(|a| TableAlias {
                name: a.name.clone(),
                columns: Vec::new(),
            });
            *tf = TableFactor::Table {
                name: ObjectName(vec![ast::Ident::new(temp)]),
                alias: new_alias,
                args: None,
                with_hints: Vec::new(),
                version: None,
                with_ordinality: false,
                partitions: Vec::new(),
            };
        }
        Ok(())
    }

    /// Runs the subqueries of an expression, and puts what they give in their
    /// place. The values of an `IN` are kept in `given`, if there is one, with
    /// their mark in the expression, which is then read only while they are
    /// there. Without, they are written in it.
    fn rewrite_subqueries_in_expr(
        &mut self,
        expr: &mut Expr,
        mut given: Option<&mut Vec<Given>>,
    ) -> Result<(), FerrousDBError> {
        match expr {
            Expr::Exists { subquery, negated } => {
                let rs = self.eval_query(subquery)?;
                let truth = if *negated {
                    rs.rows.is_empty()
                } else {
                    !rs.rows.is_empty()
                };
                *expr = Expr::Value(Value::Boolean(truth));
            }
            Expr::InSubquery {
                expr: lhs,
                subquery,
                negated,
            } => {
                self.rewrite_subqueries_in_expr(lhs, given.as_deref_mut())?;
                let rs = self.eval_query(subquery)?;
                if rs.columns.len() != 1 {
                    return Err(FerrousDBError::ParseError(
                        "IN subquery must return exactly 1 column".to_string(),
                    ));
                }
                if self.tables.schema_only() {
                    *expr = Expr::InList {
                        expr: lhs.clone(),
                        list: vec![typed_null(rs.kinds.first().and_then(Option::as_deref))],
                        negated: *negated,
                    };
                } else if rs.rows.is_empty() {
                    // SQL: `x IN ()` is FALSE; `x NOT IN ()` is TRUE.
                    *expr = Expr::Value(Value::Boolean(*negated));
                } else {
                    let values = rs.result.rows.into_iter().map(|mut r| r.pop().flatten());
                    // The columns of a view are called what is written.
                    let given = given.filter(|_| !self.tables.view_mode());
                    let list = match given {
                        Some(given) => vec![give(values, given)],
                        None => values.map(datum_to_ast_expr).collect(),
                    };
                    *expr = Expr::InList {
                        expr: lhs.clone(),
                        list,
                        negated: *negated,
                    };
                }
            }
            Expr::Subquery(subquery) => {
                let rs = self.eval_query(subquery)?;
                if rs.columns.len() != 1 {
                    return Err(FerrousDBError::ParseError(
                        "Scalar subquery must return exactly 1 column".to_string(),
                    ));
                }
                if rs.rows.len() > 1 {
                    return Err(FerrousDBError::Evaluation(
                        "Scalar subquery returned more than one row".to_string(),
                    ));
                }
                let kind = rs.kinds.first().and_then(Option::as_deref);
                let val = rs
                    .result
                    .rows
                    .into_iter()
                    .next()
                    .and_then(|mut r| r.pop())
                    .flatten();
                *expr = match val {
                    Some(val) => datum_to_ast_expr(Some(val)),
                    None => typed_null(kind),
                };
            }
            _ => {
                for one in inside_mut(expr).unwrap_or_default() {
                    self.rewrite_subqueries_in_expr(one, given.as_deref_mut())?;
                }
            }
        }
        Ok(())
    }

    /// Evaluates a `SELECT` with window functions (`OVER (...)`) among what it
    /// gives, each alone or inside another expression.
    ///
    /// A first SELECT, which has none of them, gives the rows there are, with
    /// what each window function is computed on and what the rest reads. The
    /// window functions are computed on those rows. An expression around some
    /// of them is computed last, by a SELECT on a table of what it reads.
    fn eval_window_select(
        &mut self,
        sel: &ast::Select,
        outer_query: &Query,
    ) -> Result<Evaluated, FerrousDBError> {
        let mut plan = WindowPlan::default();
        if let ast::GroupByExpr::Expressions(grouped, _) = &sel.group_by {
            plan.grouped = grouped.iter().map(ToString::to_string).collect();
        }
        let mut given: Vec<WindowColPlan> = Vec::new();
        for item in &sel.projection {
            let (expr, name) = match item {
                AstSelectItem::Wildcard(_) | AstSelectItem::QualifiedWildcard(..) => {
                    given.push(WindowColPlan::Star(plan.star(item.clone())));
                    continue;
                }
                AstSelectItem::UnnamedExpr(expr) => (expr, None),
                AstSelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias.value.clone())),
            };
            given.push(if is_window(expr) {
                let name = name.unwrap_or_else(|| expr.to_string());
                WindowColPlan::Window(name, plan.window(expr)?)
            } else if contains_window(expr) {
                let name = name.unwrap_or_else(|| expr.to_string());
                let mut around = expr.clone();
                plan.around(&mut around)?;
                WindowColPlan::Around(name, Box::new(around))
            } else {
                // Without a name of its own, it has the one that the first
                // SELECT gives it, as in a SELECT without window functions.
                match name {
                    Some(name) => WindowColPlan::Item(Some(name), plan.item(expr.clone())),
                    None => WindowColPlan::Item(None, plan.unnamed(expr.clone())),
                }
            });
        }
        // Without an item, the first SELECT would give no row to number.
        if plan.items.is_empty() {
            plan.item(Expr::Value(Value::Number("1".to_string(), false)));
        }

        let mut first = sel.clone();
        first.projection = plan.items.clone();
        first.distinct = None;
        let first = Select::from_ast(&query_of(SetExpr::Select(Box::new(first))))?;
        let (first, kinds) = self.tables.select_with_kinds(&first)?;
        let places = plan.places(&first.columns)?;
        if kinds.len() != first.columns.len() {
            return Err(lost_columns());
        }
        for window in &mut plan.windows {
            window.place(&places);
        }
        let mut windows: Vec<Vec<Option<DataType>>> = Vec::with_capacity(plan.windows.len());
        for window in &plan.windows {
            windows.push(compute_window_column(&first.rows, window)?);
        }
        let around: Vec<&Expr> = (given.iter())
            .filter_map(|one| match one {
                WindowColPlan::Around(_, expr) => Some(expr.as_ref()),
                _ => None,
            })
            .collect();
        let (around, around_kinds) = match around.is_empty() {
            true => (Vec::new(), Vec::new()),
            false => self.eval_around(&plan, &around, &first, &kinds, &places, &windows)?,
        };

        // Where the values of each column of the result are.
        enum Values<'a> {
            First(usize),
            Computed(&'a [Option<DataType>]),
        }
        let mut columns: Vec<String> = Vec::new();
        let mut values: Vec<Values> = Vec::new();
        let mut computed = around.iter();
        let mut computed_kinds = around_kinds.into_iter();
        let mut output_kinds = Vec::new();
        for one in &given {
            match one {
                WindowColPlan::Star(item) => {
                    for column in places[*item].clone() {
                        columns.push(first.columns[column].clone());
                        values.push(Values::First(column));
                        output_kinds.push(kinds[column].clone());
                    }
                }
                WindowColPlan::Item(name, item) => {
                    let column = places[*item].start;
                    columns.push(
                        name.clone()
                            .unwrap_or_else(|| first.columns[column].clone()),
                    );
                    values.push(Values::First(column));
                    output_kinds.push(kinds[column].clone());
                }
                WindowColPlan::Window(name, window) => {
                    columns.push(name.clone());
                    values.push(Values::Computed(&windows[*window]));
                    output_kinds.push(plan.windows[*window].gives(&kinds));
                }
                WindowColPlan::Around(name, _) => {
                    columns.push(name.clone());
                    values.push(Values::Computed(computed.next().ok_or_else(lost_columns)?));
                    output_kinds.push(computed_kinds.next().flatten());
                }
            }
        }
        let mut rows: Vec<Vec<Option<DataType>>> = (first.rows.iter().enumerate())
            .map(|(row, of_first)| {
                let value = |values: &Values| match values {
                    Values::First(column) => of_first[*column].clone(),
                    Values::Computed(computed) => computed[row].clone(),
                };
                values.iter().map(value).collect()
            })
            .collect();

        // Apply DISTINCT if requested.
        if sel.distinct.is_some() {
            let mut seen = HashSet::new();
            rows.retain(|r| seen.insert(r.clone()));
        }

        let mut out = ResultSet { columns, rows };
        if let Some(ob) = &outer_query.order_by {
            apply_result_order_by(&mut out, &ob.exprs)?;
        }
        apply_limit_offset(
            &mut out,
            outer_query.limit.as_ref(),
            outer_query.offset.as_ref(),
        )?;
        if !self.tables.view_mode() {
            output_kinds.clear();
        }
        Ok(Evaluated::typed(out, output_kinds))
    }

    /// Computes the expressions that are around window functions, for each row
    /// of the first SELECT: `around` are those that [`WindowPlan::around`]
    /// made, which read a table of what `plan.read` says, a row for each row.
    /// The table has the types that the first SELECT says, so that what is
    /// refused of a type is refused whatever the rows are.
    fn eval_around(
        &mut self,
        plan: &WindowPlan,
        around: &[&Expr],
        first: &ResultSet,
        kinds: &[Option<String>],
        places: &[std::ops::Range<usize>],
        windows: &[Vec<Option<DataType>>],
    ) -> Result<WindowExpressions, FerrousDBError> {
        const ROW: &str = "__ferrous_row";
        let count = first.rows.len();
        let value = |read: Read, row: usize| -> &Option<DataType> {
            match read {
                Read::Item(item) => &first.rows[row][places[item].start],
                Read::Window(window) => &windows[window][row],
            }
        };
        let mut schema = vec![ColumnSchema::new(ROW.to_string(), "INTEGER".to_string())];
        for (name, read) in &plan.read {
            let declared = match *read {
                Read::Item(item) => kinds[places[item].start].clone(),
                Read::Window(window) => plan.windows[window].gives(kinds),
            };
            let kind = match declared {
                Some(kind) => kind,
                None => kind_of_values(name, (0..count).map(|row| value(*read, row)))?,
            };
            schema.push(ColumnSchema::new(name.clone(), kind));
        }
        let name = self.next_temp_name("win");
        let mut table = Table::new(name.clone(), schema);
        for row in 0..count {
            stop::tick()?;
            let mut values = Vec::with_capacity(plan.read.len() + 1);
            values.push(Some(DataType::Integer(row as i64)));
            values.extend(plan.read.iter().map(|(_, read)| value(*read, row).clone()));
            table.add_row(values)?;
        }

        // Each row says which it is, so the order they come in does not matter.
        let mut select = select_of_values(&[]);
        select
            .projection
            .push(AstSelectItem::UnnamedExpr(Expr::Identifier(
                ast::Ident::new(ROW),
            )));
        for (at, expr) in around.iter().enumerate() {
            select.projection.push(AstSelectItem::ExprWithAlias {
                expr: (*expr).clone(),
                alias: ast::Ident::new(format!("{ROW}_{at}")),
            });
        }
        select.from = vec![ast::TableWithJoins {
            relation: TableFactor::Table {
                name: ObjectName(vec![ast::Ident::new(name.clone())]),
                alias: None,
                args: None,
                with_hints: Vec::new(),
                version: None,
                with_ordinality: false,
                partitions: Vec::new(),
            },
            joins: Vec::new(),
        }];
        self.tables.put(name.clone(), table);
        let computed = Select::from_ast(&query_of(SetExpr::Select(Box::new(select))))
            .and_then(|select| self.tables.evaluate(&select));
        self.tables.take(&name);
        let computed = computed?;

        let mut out: Vec<Vec<Option<DataType>>> = vec![vec![None; count]; around.len()];
        let mut seen = vec![false; count];
        for values in computed.result.rows {
            let mut values = values.into_iter();
            let row = match values.next() {
                Some(Some(DataType::Integer(row))) => usize::try_from(row).ok(),
                _ => None,
            };
            let row = row.filter(|row| seen.get(*row) == Some(&false));
            let row = row.ok_or_else(lost_columns)?;
            seen[row] = true;
            for (column, value) in out.iter_mut().zip(values) {
                column[row] = value;
            }
        }
        match seen.into_iter().all(|seen| seen) {
            true => Ok((out, computed.kinds.into_iter().skip(1).collect())),
            false => Err(lost_columns()),
        }
    }
}

/// A table for these rows, without them. Its columns are of the types in
/// `kinds` or, where there is none, of the type of their first value.
fn table_for(
    name: &str,
    columns: &[String],
    kinds: &[Option<String>],
    rows: &[Vec<Option<DataType>>],
) -> Table {
    let schema = columns.iter().enumerate().map(|(at, name)| {
        let kind = kind_of(at, kinds, rows);
        ColumnSchema::new(name.clone(), kind.to_string())
    });
    Table::new(name.to_string(), schema.collect())
}

/// Whether a table has the columns that [`table_for`] gives one.
fn has_columns(
    table: &Table,
    columns: &[String],
    kinds: &[Option<String>],
    rows: &[Vec<Option<DataType>>],
) -> bool {
    let mut schema = table.schema.iter().enumerate();
    table.schema.len() == columns.len()
        && schema.all(|(at, one)| one.data_type == kind_of(at, kinds, rows))
}

fn kind_of<'k>(
    column: usize,
    kinds: &'k [Option<String>],
    rows: &[Vec<Option<DataType>>],
) -> &'k str {
    match kinds.get(column) {
        Some(Some(kind)) => kind,
        _ => infer_col_type(rows, column),
    }
}

/// Puts these rows in a table that was made for them, in the place of those
/// that it has.
fn fill(table: &mut Table, rows: Vec<Vec<Option<DataType>>>) {
    table.next_id = 1 + rows.len() as i64;
    table.rows.clear();
    let rows = rows.into_iter().zip(1..);
    (table.rows).extend(rows.map(|(values, id)| Row { id, values }));
}

fn unlike_columns(name: &str, columns: usize, given: usize) -> FerrousDBError {
    FerrousDBError::ParseError(format!(
        "Recursive CTE '{name}' column count mismatch: {columns} vs {given}"
    ))
}

fn lost_columns() -> FerrousDBError {
    FerrousDBError::ParseError(
        "A SELECT with window functions did not find the columns it is computed from".to_string(),
    )
}

/// Whether an expression is a window function, with nothing around it.
fn is_window(expr: &Expr) -> bool {
    matches!(expr, Expr::Function(function) if function.over.is_some())
}

/// The type that values have which have none by how they are written: that of
/// the first, which the others have to be of.
fn kind_of_values<'a>(
    name: &str,
    values: impl Iterator<Item = &'a Option<DataType>>,
) -> Result<String, FerrousDBError> {
    let mut kind: Option<&'static str> = None;
    for value in values.flatten() {
        let this = kind_name(value);
        match kind {
            None => kind = Some(this),
            Some(first) if first != this => {
                return Err(FerrousDBError::ParseError(format!(
                    "{name} gives {first} and {this} values, and inside an expression it has to give one type"
                )));
            }
            Some(_) => {}
        }
    }
    Ok(kind.unwrap_or("TEXT").to_string())
}

fn has_window_functions(sel: &ast::Select) -> bool {
    sel.projection.iter().any(|item| match item {
        AstSelectItem::UnnamedExpr(e) | AstSelectItem::ExprWithAlias { expr: e, .. } => {
            contains_window(e)
        }
        _ => false,
    })
}

/// Keeps values in `given` as a list, and gives the only item of the `IN` that
/// is read with it.
fn give(values: impl Iterator<Item = Option<DataType>>, given: &mut Vec<Given>) -> Expr {
    let list = values.map(|value| value.map_or(Scalar::Null, Scalar::Value));
    let list = Given::new(list.collect());
    let mark = Expr::Value(Value::HexStringLiteral(list.digits()));
    given.push(list);
    mark
}

fn datum_to_ast_expr(v: Option<DataType>) -> Expr {
    match v {
        None => Expr::Value(Value::Null),
        Some(DataType::Integer(n)) => {
            if n < 0 {
                Expr::UnaryOp {
                    op: ast::UnaryOperator::Minus,
                    expr: Box::new(Expr::Value(Value::Number(
                        n.unsigned_abs().to_string(),
                        false,
                    ))),
                }
            } else {
                Expr::Value(Value::Number(n.to_string(), false))
            }
        }
        Some(DataType::Real(r)) => {
            let f = r.get();
            if f < 0.0 {
                Expr::UnaryOp {
                    op: ast::UnaryOperator::Minus,
                    expr: Box::new(Expr::Value(Value::Number(format!("{:?}", -f), false))),
                }
            } else {
                Expr::Value(Value::Number(format!("{f:?}"), false))
            }
        }
        Some(DataType::Text(s)) => Expr::Value(Value::SingleQuotedString(s)),
        Some(DataType::Boolean(b)) => Expr::Value(Value::Boolean(b)),
        Some(DataType::Blob(b)) => {
            let mut hex = String::with_capacity(b.len() * 2);
            for byte in b.iter() {
                use std::fmt::Write;
                let _ = write!(&mut hex, "{byte:02x}");
            }
            Expr::Value(Value::HexStringLiteral(hex))
        }
    }
}

/// The columns, of as many as there are, in which no row has a value.
fn columns_without_values(rows: &[Vec<Option<DataType>>], columns: usize) -> Vec<usize> {
    let has_value = |column: &usize| {
        rows.iter()
            .any(|row| matches!(row.get(*column), Some(Some(_))))
    };
    (0..columns).filter(|column| !has_value(column)).collect()
}

fn infer_col_type(rows: &[Vec<Option<DataType>>], col: usize) -> &'static str {
    for r in rows {
        if let Some(Some(v)) = r.get(col) {
            return kind_name(v);
        }
    }
    "TEXT"
}

/// The name of the type of a value.
fn kind_name(value: &DataType) -> &'static str {
    match value {
        DataType::Integer(_) => "INTEGER",
        DataType::Real(_) => "REAL",
        DataType::Text(_) => "TEXT",
        DataType::Boolean(_) => "BOOLEAN",
        DataType::Blob(_) => "BLOB",
    }
}

fn typed_null(kind: Option<&str>) -> Expr {
    let null = Expr::Value(Value::Null);
    match kind {
        Some(kind) => Expr::Cast {
            kind: ast::CastKind::Cast,
            expr: Box::new(null),
            data_type: ast::DataType::Custom(ObjectName(vec![ast::Ident::new(kind)]), Vec::new()),
            format: None,
        },
        None => null,
    }
}

// ===========================================================================
// Set Operations (UNION / INTERSECT / EXCEPT)
// ===========================================================================

fn combine_set_op(
    op: SetOperator,
    quantifier: SetQuantifier,
    left: ResultSet,
    right: ResultSet,
) -> Result<ResultSet, FerrousDBError> {
    if left.columns.len() != right.columns.len() {
        return Err(FerrousDBError::ParseError(format!(
            "Set operation requires matching column counts ({} vs {})",
            left.columns.len(),
            right.columns.len()
        )));
    }
    let all = matches!(quantifier, SetQuantifier::All);
    let rows = match op {
        SetOperator::Union => {
            if all {
                let mut out = left.rows;
                out.extend(right.rows);
                out
            } else {
                let mut told = Numbered::new();
                let mut out: Vec<Vec<Option<DataType>>> = Vec::new();
                for r in left.rows.into_iter().chain(right.rows) {
                    stop::tick()?;
                    let mut hash = Hash::new();
                    r.iter().for_each(|value| hash.value(value.as_ref()));
                    let (_, is_new) = told.of(hash.finish(), |at| out[at] == r);
                    if is_new {
                        out.push(r);
                    }
                }
                out
            }
        }
        SetOperator::Intersect => {
            let mut right_counts: HashMap<Vec<Option<DataType>>, usize> = HashMap::new();
            for r in right.rows {
                stop::tick()?;
                *right_counts.entry(r).or_insert(0) += 1;
            }
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for r in left.rows {
                stop::tick()?;
                if let Some(cnt) = right_counts.get_mut(&r) {
                    if *cnt > 0 {
                        if all {
                            *cnt -= 1;
                            out.push(r);
                        } else if seen.insert(r.clone()) {
                            out.push(r);
                        }
                    }
                }
            }
            out
        }
        SetOperator::Except => {
            let mut right_counts: HashMap<Vec<Option<DataType>>, usize> = HashMap::new();
            for r in right.rows {
                stop::tick()?;
                *right_counts.entry(r).or_insert(0) += 1;
            }
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for r in left.rows {
                stop::tick()?;
                if let Some(cnt) = right_counts.get_mut(&r) {
                    if *cnt > 0 {
                        if all {
                            *cnt -= 1;
                        }
                        continue;
                    }
                }
                if all || seen.insert(r.clone()) {
                    out.push(r);
                }
            }
            out
        }
    };
    Ok(ResultSet {
        columns: left.columns,
        rows,
    })
}

fn apply_result_order_by(
    rs: &mut ResultSet,
    order_exprs: &[ast::OrderByExpr],
) -> Result<(), FerrousDBError> {
    if order_exprs.is_empty() {
        return Ok(());
    }
    let mut keys: Vec<(usize, bool, bool)> = Vec::with_capacity(order_exprs.len());
    for ob in order_exprs {
        let asc = ob.asc.unwrap_or(true);
        let nulls_first = ob.nulls_first.unwrap_or(asc);
        let col_idx = match &ob.expr {
            Expr::Value(Value::Number(digits, _)) => {
                let pos: usize = digits.parse().map_err(|_| {
                    FerrousDBError::ParseError(format!("Invalid ORDER BY position {digits}"))
                })?;
                if pos == 0 || pos > rs.columns.len() {
                    return Err(FerrousDBError::ParseError(format!(
                        "ORDER BY position {pos} is out of range"
                    )));
                }
                pos - 1
            }
            Expr::Identifier(id) => rs
                .columns
                .iter()
                .position(|c| c == &id.value)
                .ok_or_else(|| not_of_result(&ob.expr, &rs.columns))?,
            Expr::CompoundIdentifier(parts) => {
                let last = &parts.last().unwrap().value;
                rs.columns
                    .iter()
                    .position(|c| c == last)
                    .ok_or_else(|| not_of_result(&ob.expr, &rs.columns))?
            }
            other => return Err(not_of_result(other, &rs.columns)),
        };
        keys.push((col_idx, asc, nulls_first));
    }

    stop::sort_by(&mut rs.rows, |a, b| {
        for &(col, asc, nf) in &keys {
            let ord = cmp_opt_datum(a[col].as_ref(), b[col].as_ref(), asc, nf);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        Ordering::Equal
    })?;
    Ok(())
}

/// What is wrong with an `ORDER BY` that is not by a column of the result,
/// where that is all it can be by: the rows are sorted after they are made,
/// when what they were made from is no longer there.
fn not_of_result(by: &Expr, columns: &[String]) -> FerrousDBError {
    FerrousDBError::ParseError(format!(
        "ORDER BY {by} is not a column of the result, which has {}",
        columns.join(", ")
    ))
}

fn apply_limit_offset(
    rs: &mut ResultSet,
    limit: Option<&Expr>,
    offset: Option<&ast::Offset>,
) -> Result<(), FerrousDBError> {
    let off = match offset {
        Some(o) => parse_usize_expr("OFFSET", &o.value)?,
        None => 0,
    };
    let lim = match limit {
        Some(l) => Some(parse_usize_expr("LIMIT", l)?),
        None => None,
    };
    if off >= rs.rows.len() {
        rs.rows.clear();
        return Ok(());
    }
    if off > 0 {
        rs.rows.drain(0..off);
    }
    if let Some(lim) = lim {
        rs.rows.truncate(lim);
    }
    Ok(())
}

fn parse_usize_expr(clause: &str, expr: &Expr) -> Result<usize, FerrousDBError> {
    match expr {
        Expr::Value(Value::Number(d, _)) => d.parse::<usize>().map_err(|_| {
            FerrousDBError::ParseError(format!("{clause} requires a non-negative integer"))
        }),
        _ => Err(FerrousDBError::ParseError(format!(
            "{clause} requires a non-negative integer"
        ))),
    }
}

fn cmp_opt_datum(
    a: Option<&DataType>,
    b: Option<&DataType>,
    asc: bool,
    nulls_first: bool,
) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => {
            if nulls_first {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (Some(_), None) => {
            if nulls_first {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        (Some(va), Some(vb)) => {
            let ord = va.cmp(vb);
            if asc {
                ord
            } else {
                ord.reverse()
            }
        }
    }
}

// ===========================================================================
// Window Functions
// ===========================================================================

#[derive(Debug, Clone)]
enum WindowKind {
    RowNumber,
    Rank,
    DenseRank,
    Lag { offset: usize, has_default: bool },
    Lead { offset: usize, has_default: bool },
    FirstValue,
    LastValue,
    CountStar,
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameUnit {
    Rows,
    Range,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameBound {
    UnboundedPreceding,
    Preceding(usize),
    CurrentRow,
    Following(usize),
    UnboundedFollowing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ParsedWindowFrame {
    units: FrameUnit,
    start: FrameBound,
    end: FrameBound,
}

fn parse_window_frame(frame: &WindowFrame) -> Result<ParsedWindowFrame, FerrousDBError> {
    let WindowFrame {
        units,
        start_bound,
        end_bound,
    } = frame;
    let unit = match units {
        WindowFrameUnits::Rows => FrameUnit::Rows,
        WindowFrameUnits::Range => FrameUnit::Range,
        WindowFrameUnits::Groups => {
            return Err(FerrousDBError::ParseError(
                "GROUPS window frames are not supported".to_string(),
            ));
        }
    };
    let parse_bound = |b: &WindowFrameBound| -> Result<FrameBound, FerrousDBError> {
        match b {
            WindowFrameBound::CurrentRow => Ok(FrameBound::CurrentRow),
            WindowFrameBound::Preceding(None) => Ok(FrameBound::UnboundedPreceding),
            WindowFrameBound::Preceding(Some(expr)) => {
                if unit == FrameUnit::Range {
                    return Err(FerrousDBError::ParseError(
                        "Numeric offsets in RANGE window frames are not supported".to_string(),
                    ));
                }
                Ok(FrameBound::Preceding(parse_usize_expr(
                    "window frame",
                    expr,
                )?))
            }
            WindowFrameBound::Following(None) => Ok(FrameBound::UnboundedFollowing),
            WindowFrameBound::Following(Some(expr)) => {
                if unit == FrameUnit::Range {
                    return Err(FerrousDBError::ParseError(
                        "Numeric offsets in RANGE window frames are not supported".to_string(),
                    ));
                }
                Ok(FrameBound::Following(parse_usize_expr(
                    "window frame",
                    expr,
                )?))
            }
        }
    };
    let start = parse_bound(start_bound)?;
    let end = match end_bound {
        Some(b) => parse_bound(b)?,
        None => FrameBound::CurrentRow,
    };
    if matches!(start, FrameBound::UnboundedFollowing) {
        return Err(FerrousDBError::ParseError(
            "Window frame start cannot be UNBOUNDED FOLLOWING".to_string(),
        ));
    }
    if matches!(end, FrameBound::UnboundedPreceding) {
        return Err(FerrousDBError::ParseError(
            "Window frame end cannot be UNBOUNDED PRECEDING".to_string(),
        ));
    }
    if matches!(
        (start, end),
        (FrameBound::CurrentRow, FrameBound::Preceding(_))
            | (
                FrameBound::Following(_),
                FrameBound::CurrentRow | FrameBound::Preceding(_)
            )
    ) {
        return Err(FerrousDBError::ParseError(
            "Window frame end cannot precede start".to_string(),
        ));
    }
    Ok(ParsedWindowFrame {
        units: unit,
        start,
        end,
    })
}

struct ParsedWindowSpec {
    kind: WindowKind,
    arg_expr: Option<Expr>,
    default_expr: Option<Expr>,
    partition_by: Vec<Expr>,
    order_by: Vec<(Expr, bool, bool)>,
    frame: Option<ParsedWindowFrame>,
}

struct BoundWindowSpec {
    kind: WindowKind,
    arg_col: Option<usize>,
    default_col: Option<usize>,
    partition_cols: Vec<usize>,
    order_cols: Vec<(usize, bool, bool)>,
    frame: Option<ParsedWindowFrame>,
}

impl BoundWindowSpec {
    /// Turns where each of its expressions is among the items of the first
    /// SELECT into where its column is in the rows: `*` gives several columns,
    /// so the two are not the same.
    fn place(&mut self, places: &[std::ops::Range<usize>]) {
        let place = |item: &mut usize| *item = places[*item].start;
        self.arg_col.iter_mut().for_each(place);
        self.default_col.iter_mut().for_each(place);
        self.partition_cols.iter_mut().for_each(place);
        self.order_cols
            .iter_mut()
            .for_each(|(item, _, _)| place(item));
    }

    /// The type of what it gives, where that is known without looking at the
    /// rows. `kinds` are the types of the columns of the first SELECT, and it
    /// has been [placed](BoundWindowSpec::place) among them.
    fn gives(&self, kinds: &[Option<String>]) -> Option<String> {
        let of = |column: Option<usize>| column.and_then(|column| kinds.get(column)?.clone());
        match &self.kind {
            WindowKind::RowNumber
            | WindowKind::Rank
            | WindowKind::DenseRank
            | WindowKind::CountStar
            | WindowKind::Count => Some("INTEGER".to_string()),
            WindowKind::Avg => Some("REAL".to_string()),
            WindowKind::Sum
            | WindowKind::Min
            | WindowKind::Max
            | WindowKind::FirstValue
            | WindowKind::LastValue => of(self.arg_col),
            WindowKind::Lag { has_default, .. } | WindowKind::Lead { has_default, .. } => {
                let kind = of(self.arg_col);
                match *has_default && of(self.default_col) != kind {
                    true => None,
                    false => kind,
                }
            }
        }
    }
}

/// Where a column that a SELECT with window functions gives comes from.
enum WindowColPlan {
    /// `*` or `t.*`: every column of an item of the first SELECT.
    Star(usize),
    /// What has no window function in it: an item of the first SELECT, under
    /// the name it is given with `AS`, or else the name it has there.
    Item(Option<String>, usize),
    /// A window function, by its place among those of the [`WindowPlan`].
    Window(String, usize),
    /// An expression around window functions, as [`WindowPlan::around`] made
    /// it.
    Around(String, Box<Expr>),
}

/// What an expression around window functions reads.
#[derive(Clone, Copy)]
enum Read {
    /// An item of the first SELECT.
    Item(usize),
    /// A window function.
    Window(usize),
}

/// What a SELECT with window functions is computed from.
#[derive(Default)]
struct WindowPlan {
    /// The items of the SELECT that is run first, which has no window
    /// function. Most have a name that says which they are, and what follows
    /// `*` or `t.*` always has one, so that the columns of each can be told
    /// from those of the next.
    items: Vec<AstSelectItem>,
    /// The window functions, in the order they are written.
    windows: Vec<BoundWindowSpec>,
    /// What the expressions around window functions read, each under the name
    /// that they read it by, which is how it is written: an error that names
    /// it says what the statement says.
    read: Vec<(String, Read)>,
    /// What the SELECT groups by, as it is written.
    grouped: Vec<String>,
}

impl WindowPlan {
    /// The name of an item of the first SELECT, by its place among them.
    fn name(item: usize) -> String {
        format!("__ferrous_w{item}")
    }

    /// Adds an expression to the first SELECT, and says where it is.
    fn item(&mut self, expr: Expr) -> usize {
        let item = self.items.len();
        self.items.push(AstSelectItem::ExprWithAlias {
            expr,
            alias: ast::Ident::new(Self::name(item)),
        });
        item
    }

    /// Adds `*` or `t.*` to the first SELECT, and says where it is.
    fn star(&mut self, star: AstSelectItem) -> usize {
        self.end_star();
        self.items.push(star);
        self.items.len() - 1
    }

    /// Adds an expression to the first SELECT under the name that the SELECT
    /// gives it, and says where it is.
    fn unnamed(&mut self, expr: Expr) -> usize {
        self.end_star();
        self.items.push(AstSelectItem::UnnamedExpr(expr));
        self.items.len() - 1
    }

    /// After `*` or `t.*`, adds an item that says where its columns end.
    fn end_star(&mut self) {
        if self.items.last().is_some_and(is_star) {
            self.item(Expr::Value(Value::Number("1".to_string(), false)));
        }
    }

    /// Where the columns of each item of the first SELECT are among `columns`,
    /// which are those of its rows.
    fn places(&self, columns: &[String]) -> Result<Vec<std::ops::Range<usize>>, FerrousDBError> {
        let mut places = Vec::with_capacity(self.items.len());
        let mut next = 0;
        for (item, written) in self.items.iter().enumerate() {
            let end = if !is_star(written) {
                let named = matches!(written, AstSelectItem::ExprWithAlias { .. });
                if named && columns.get(next) != Some(&Self::name(item)) {
                    return Err(lost_columns());
                }
                next + 1
            } else if item + 1 == self.items.len() {
                columns.len()
            } else {
                // Up to the item after it, which has a name.
                let after = Self::name(item + 1);
                let found = columns[next..].iter().position(|column| *column == after);
                next + found.ok_or_else(lost_columns)?
            };
            places.push(next..end);
            next = end;
        }
        match next == columns.len() {
            true => Ok(places),
            false => Err(lost_columns()),
        }
    }

    /// Adds a window function, with what it is computed on, and says which it
    /// is.
    fn window(&mut self, expr: &Expr) -> Result<usize, FerrousDBError> {
        let spec = extract_window_func(expr)?.ok_or_else(lost_columns)?;
        let ParsedWindowSpec {
            kind,
            arg_expr,
            default_expr,
            partition_by,
            order_by,
            frame,
        } = spec;
        let on = (arg_expr.iter().chain(&default_expr))
            .chain(&partition_by)
            .chain(order_by.iter().map(|(by, _, _)| by));
        if on.into_iter().any(contains_window) {
            return Err(FerrousDBError::ParseError(format!(
                "The window function {expr} is computed on another window function"
            )));
        }
        let bound = BoundWindowSpec {
            kind,
            arg_col: arg_expr.map(|on| self.item(on)),
            default_col: default_expr.map(|on| self.item(on)),
            partition_cols: (partition_by.into_iter()).map(|by| self.item(by)).collect(),
            order_cols: (order_by.into_iter())
                .map(|(by, asc, nulls_first)| (self.item(by), asc, nulls_first))
                .collect(),
            frame,
        };
        self.windows.push(bound);
        Ok(self.windows.len() - 1)
    }

    /// Makes of an expression around window functions one that is computed
    /// afterwards, on a table of what it reads: each window function in it,
    /// and each column, aggregate and expression that is grouped by, becomes
    /// the name of a column of that table. The rest stays as it is written, so
    /// it is computed for the rows it is written for and no other: a branch of
    /// a `CASE` that would fail fails only where it is taken.
    fn around(&mut self, expr: &mut Expr) -> Result<(), FerrousDBError> {
        let text = expr.to_string();
        let read = match expr {
            Expr::Value(_) => return Ok(()),
            Expr::Function(function) if function.over.is_some() => Read::Window(self.window(expr)?),
            Expr::Function(function) if is_aggregate_call(function) => {
                if inside(expr).is_some_and(|inside| inside.into_iter().any(contains_window)) {
                    return Err(FerrousDBError::ParseError(format!(
                        "The aggregate {text} is computed on a window function"
                    )));
                }
                Read::Item(self.item(expr.clone()))
            }
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                Read::Item(self.item(expr.clone()))
            }
            _ if self.grouped.contains(&text) => Read::Item(self.item(expr.clone())),
            _ => match inside_mut(expr) {
                Some(inside) => {
                    for one in inside {
                        self.around(one)?;
                    }
                    return Ok(());
                }
                // What the engine does not compute, which it says of the whole.
                None => Read::Item(self.item(expr.clone())),
            },
        };
        let mut name = text.clone();
        let mut copies = 1;
        while (self.read.iter()).any(|(used, _)| used.eq_ignore_ascii_case(&name)) {
            copies += 1;
            name = format!("{text} ({copies})");
        }
        self.read.push((name.clone(), read));
        *expr = Expr::Identifier(ast::Ident::with_quote('"', name));
        Ok(())
    }
}

/// Whether an item of a SELECT is `*` or `t.*`.
fn is_star(item: &AstSelectItem) -> bool {
    matches!(
        item,
        AstSelectItem::Wildcard(_) | AstSelectItem::QualifiedWildcard(..)
    )
}

/// Whether a call is one of an aggregate, as the engine reads it: `MAX` and
/// `MIN` of several values are of those values.
fn is_aggregate_call(function: &ast::Function) -> bool {
    let name = function.name.to_string();
    let of_values = name.eq_ignore_ascii_case("MAX") || name.eq_ignore_ascii_case("MIN");
    let several = matches!(&function.args, FunctionArguments::List(list) if list.args.len() > 1);
    function.over.is_none() && is_aggregate(&name) && !(of_values && several)
}

fn extract_window_func(expr: &Expr) -> Result<Option<ParsedWindowSpec>, FerrousDBError> {
    let Expr::Function(func) = expr else {
        return Ok(None);
    };
    let ast::Function {
        name,
        parameters,
        args,
        filter,
        null_treatment,
        over,
        within_group,
    } = func;
    let Some(over) = over else {
        return Ok(None);
    };
    let WindowType::WindowSpec(WindowSpec {
        window_name,
        partition_by,
        order_by: raw_order_by,
        window_frame,
    }) = over
    else {
        return Err(FerrousDBError::ParseError(
            "Named WINDOW references are not supported".to_string(),
        ));
    };
    if window_name.is_some() {
        return Err(FerrousDBError::ParseError(
            "Named WINDOW references are not supported".to_string(),
        ));
    }
    let frame = window_frame.as_ref().map(parse_window_frame).transpose()?;
    refuse(null_treatment.is_some(), "IGNORE NULLS or RESPECT NULLS")?;
    refuse(!within_group.is_empty(), "WITHIN GROUP")?;
    refuse(
        !matches!(parameters, FunctionArguments::None),
        "functions with parameters",
    )?;

    let name = name.to_string().to_uppercase();
    let args: Vec<&FunctionArg> = match args {
        FunctionArguments::List(ast::FunctionArgumentList {
            duplicate_treatment,
            args,
            clauses,
        }) => {
            refuse(
                matches!(duplicate_treatment, Some(ast::DuplicateTreatment::Distinct)),
                "DISTINCT in a window function",
            )?;
            if !clauses.is_empty() {
                return Err(FerrousDBError::ParseError(
                    "Unsupported window function arguments".to_string(),
                ));
            }
            args.iter().collect()
        }
        FunctionArguments::None => Vec::new(),
        FunctionArguments::Subquery(_) => {
            return Err(FerrousDBError::ParseError(
                "Unsupported window function arguments".to_string(),
            ));
        }
    };

    let extract_expr = |arg: &FunctionArg| -> Result<Option<Expr>, FerrousDBError> {
        match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Ok(Some(e.clone())),
            FunctionArg::Unnamed(FunctionArgExpr::Wildcard) => Ok(None),
            _ => Err(FerrousDBError::ParseError(
                "Unsupported window argument".to_string(),
            )),
        }
    };

    let (kind, arg_expr, default_expr) = match name.as_str() {
        "ROW_NUMBER" => (WindowKind::RowNumber, None, None),
        "RANK" => (WindowKind::Rank, None, None),
        "DENSE_RANK" => (WindowKind::DenseRank, None, None),
        "FIRST_VALUE" => {
            let e = args
                .first()
                .and_then(|a| extract_expr(a).transpose())
                .transpose()?
                .ok_or_else(|| {
                    FerrousDBError::ParseError("FIRST_VALUE requires 1 argument".into())
                })?;
            (WindowKind::FirstValue, Some(e), None)
        }
        "LAST_VALUE" => {
            let e = args
                .first()
                .and_then(|a| extract_expr(a).transpose())
                .transpose()?
                .ok_or_else(|| {
                    FerrousDBError::ParseError("LAST_VALUE requires 1 argument".into())
                })?;
            (WindowKind::LastValue, Some(e), None)
        }
        "LAG" | "LEAD" => {
            let e = args
                .first()
                .and_then(|a| extract_expr(a).transpose())
                .transpose()?
                .ok_or_else(|| {
                    FerrousDBError::ParseError(format!("{name} requires an expression"))
                })?;
            let offset = match args.get(1) {
                Some(a) => match extract_expr(a)? {
                    Some(oe) => parse_usize_expr(&name, &oe)?,
                    None => 1,
                },
                None => 1,
            };
            let def = match args.get(2) {
                Some(a) => extract_expr(a)?,
                None => None,
            };
            let k = if name == "LAG" {
                WindowKind::Lag {
                    offset,
                    has_default: def.is_some(),
                }
            } else {
                WindowKind::Lead {
                    offset,
                    has_default: def.is_some(),
                }
            };
            (k, Some(e), def)
        }
        "COUNT" => match args.first() {
            Some(a) => match extract_expr(a)? {
                None => (WindowKind::CountStar, None, None),
                Some(e) => (WindowKind::Count, Some(e), None),
            },
            None => (WindowKind::CountStar, None, None),
        },
        "SUM" | "AVG" | "MIN" | "MAX" => {
            let e = args
                .first()
                .and_then(|a| extract_expr(a).transpose())
                .transpose()?
                .ok_or_else(|| FerrousDBError::ParseError(format!("{name} requires 1 argument")))?;
            let k = match name.as_str() {
                "SUM" => WindowKind::Sum,
                "AVG" => WindowKind::Avg,
                "MIN" => WindowKind::Min,
                _ => WindowKind::Max,
            };
            (k, Some(e), None)
        }
        other => {
            return Err(FerrousDBError::ParseError(format!(
                "Unsupported window function: {other}"
            )));
        }
    };

    // FILTER leaves rows out of what an aggregate is computed on: it is the
    // aggregate of what there is in the rows where the condition is true.
    let (kind, arg_expr) = match filter {
        None => (kind, arg_expr),
        Some(filter) => {
            let on = match (&kind, arg_expr) {
                (WindowKind::CountStar, _) => Expr::Value(Value::Number("1".to_string(), false)),
                (
                    WindowKind::Count
                    | WindowKind::Sum
                    | WindowKind::Avg
                    | WindowKind::Min
                    | WindowKind::Max,
                    Some(on),
                ) => on,
                _ => {
                    return Err(FerrousDBError::ParseError(format!(
                        "{name} is not an aggregate, and FILTER is only for aggregates"
                    )));
                }
            };
            let kind = match kind {
                WindowKind::CountStar => WindowKind::Count,
                kind => kind,
            };
            let only = Expr::Case {
                operand: None,
                conditions: vec![filter.as_ref().clone()],
                results: vec![on],
                else_result: None,
            };
            (kind, Some(only))
        }
    };

    // None of them is given a value that it would not look at.
    let most = match name.as_str() {
        "ROW_NUMBER" | "RANK" | "DENSE_RANK" => 0,
        "LAG" | "LEAD" => 3,
        _ => 1,
    };
    if args.len() > most {
        let takes = match most {
            0 => "no value".to_string(),
            1 => "1 value".to_string(),
            most => format!("at most {most} values"),
        };
        return Err(FerrousDBError::ParseError(format!(
            "The window function {name} takes {takes}, not {}",
            args.len()
        )));
    }

    let order_by = raw_order_by
        .iter()
        .map(|ob| {
            let asc = ob.asc.unwrap_or(true);
            let nf = ob.nulls_first.unwrap_or(asc);
            (ob.expr.clone(), asc, nf)
        })
        .collect();

    Ok(Some(ParsedWindowSpec {
        kind,
        arg_expr,
        default_expr,
        partition_by: partition_by.clone(),
        order_by,
        frame,
    }))
}

fn compute_window_column(
    rows: &[Vec<Option<DataType>>],
    spec: &BoundWindowSpec,
) -> Result<Vec<Option<DataType>>, FerrousDBError> {
    let n = rows.len();
    let mut out: Vec<Option<DataType>> = vec![None; n];
    if n == 0 {
        return Ok(out);
    }

    // Group row indices by PARTITION BY values (preserving deterministic partition order).
    let mut part_map: HashMap<Vec<Option<DataType>>, usize> = HashMap::new();
    let mut partitions: Vec<Vec<usize>> = Vec::new();
    for (ri, row) in rows.iter().enumerate() {
        stop::tick()?;
        let key: Vec<Option<DataType>> = spec
            .partition_cols
            .iter()
            .map(|&ci| row[ci].clone())
            .collect();
        if let Some(&pi) = part_map.get(&key) {
            partitions[pi].push(ri);
        } else {
            let pi = partitions.len();
            part_map.insert(key, pi);
            partitions.push(vec![ri]);
        }
    }

    for mut part in partitions {
        if !spec.order_cols.is_empty() {
            stop::sort_by(&mut part, |&a, &b| {
                for &(ci, asc, nf) in &spec.order_cols {
                    let ord = cmp_opt_datum(rows[a][ci].as_ref(), rows[b][ci].as_ref(), asc, nf);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                a.cmp(&b)
            })?;
        }

        let is_peer = |a: usize, b: usize| -> bool {
            spec.order_cols
                .iter()
                .all(|&(ci, _, _)| rows[a][ci] == rows[b][ci])
        };

        let plen = part.len();
        match &spec.kind {
            WindowKind::RowNumber => {
                for (pos, &ri) in part.iter().enumerate() {
                    stop::tick()?;
                    out[ri] = Some(DataType::Integer((pos + 1) as i64));
                }
            }
            WindowKind::Rank => {
                let mut rank = 1i64;
                for (pos, &ri) in part.iter().enumerate() {
                    stop::tick()?;
                    if pos > 0 && !is_peer(part[pos - 1], ri) {
                        rank = (pos + 1) as i64;
                    }
                    out[ri] = Some(DataType::Integer(rank));
                }
            }
            WindowKind::DenseRank => {
                let mut rank = 1i64;
                for (pos, &ri) in part.iter().enumerate() {
                    stop::tick()?;
                    if pos > 0 && !is_peer(part[pos - 1], ri) {
                        rank += 1;
                    }
                    out[ri] = Some(DataType::Integer(rank));
                }
            }
            WindowKind::Lag {
                offset,
                has_default,
            } => {
                let ac = spec.arg_col.unwrap();
                for (pos, &ri) in part.iter().enumerate() {
                    stop::tick()?;
                    if pos >= *offset {
                        out[ri] = rows[part[pos - *offset]][ac].clone();
                    } else if *has_default {
                        out[ri] = rows[ri][spec.default_col.unwrap()].clone();
                    }
                }
            }
            WindowKind::Lead {
                offset,
                has_default,
            } => {
                let ac = spec.arg_col.unwrap();
                for (pos, &ri) in part.iter().enumerate() {
                    stop::tick()?;
                    if pos + *offset < plen {
                        out[ri] = rows[part[pos + *offset]][ac].clone();
                    } else if *has_default {
                        out[ri] = rows[ri][spec.default_col.unwrap()].clone();
                    }
                }
            }
            WindowKind::FirstValue => {
                let ac = spec.arg_col.unwrap();
                let frame = effective_window_frame(spec);
                let mut peers = Peers::new(frame, !spec.order_cols.is_empty());
                for (pos, &ri) in part.iter().enumerate() {
                    stop::tick()?;
                    let peers = peers.of(pos, &part, is_peer);
                    out[ri] = match compute_frame_slice(frame, pos, plen, peers) {
                        Some((s, e)) if s < e => rows[part[s]][ac].clone(),
                        _ => None,
                    };
                }
            }
            WindowKind::LastValue => {
                let ac = spec.arg_col.unwrap();
                let frame = effective_window_frame(spec);
                let mut peers = Peers::new(frame, !spec.order_cols.is_empty());
                for (pos, &ri) in part.iter().enumerate() {
                    stop::tick()?;
                    let peers = peers.of(pos, &part, is_peer);
                    out[ri] = match compute_frame_slice(frame, pos, plen, peers) {
                        Some((s, e)) if s < e => rows[part[e - 1]][ac].clone(),
                        _ => None,
                    };
                }
            }
            WindowKind::CountStar
            | WindowKind::Count
            | WindowKind::Sum
            | WindowKind::Avg
            | WindowKind::Min
            | WindowKind::Max => {
                let frame = effective_window_frame(spec);
                let mut peers = Peers::new(frame, !spec.order_cols.is_empty());
                // What is computed of the rows of a frame, and which they are.
                let mut fold = WindowFold::new(&spec.kind);
                let mut folded = (0, 0);
                for (pos, &ri) in part.iter().enumerate() {
                    stop::tick()?;
                    let peers = peers.of(pos, &part, is_peer);
                    let (start, end) =
                        compute_frame_slice(frame, pos, plen, peers).unwrap_or((0, 0));
                    // A frame that starts where the one before it did, and
                    // ends no sooner, has the rows of that one first: the
                    // whole partition for each of its rows, or a total up to
                    // each row, is not computed again from its first row.
                    if folded.0 != start || folded.1 > end {
                        fold = WindowFold::new(&spec.kind);
                        folded = (start, start);
                    }
                    for &at in &part[folded.1.min(end)..end] {
                        stop::tick()?;
                        fold.add(spec.arg_col.and_then(|ac| rows[at][ac].as_ref()))?;
                    }
                    folded = (start, end);
                    out[ri] = fold.value()?;
                }
            }
        }
    }

    Ok(out)
}

/// The rows of a partition that are equal to one of them in what the window
/// is ordered by, for the rows of the partition asked in their order: each
/// run of equal rows is looked for once.
struct Peers {
    /// Whether a frame says where it starts and ends by them.
    asked: bool,
    start: usize,
    end: usize,
}

impl Peers {
    fn new(frame: ParsedWindowFrame, ordered: bool) -> Self {
        Peers {
            asked: ordered && frame.units == FrameUnit::Range,
            start: 0,
            end: 0,
        }
    }

    /// Where the rows equal to the one at `pos` start and end in `part`.
    /// Without an order they are all equal.
    fn of(
        &mut self,
        pos: usize,
        part: &[usize],
        is_peer: impl Fn(usize, usize) -> bool,
    ) -> (usize, usize) {
        if !self.asked {
            return (0, part.len());
        }
        if pos >= self.end {
            let mut end = pos + 1;
            while end < part.len() && is_peer(part[pos], part[end]) {
                end += 1;
            }
            (self.start, self.end) = (pos, end);
        }
        (self.start, self.end)
    }
}

fn effective_window_frame(spec: &BoundWindowSpec) -> ParsedWindowFrame {
    if let Some(frame) = spec.frame {
        return frame;
    }
    if spec.order_cols.is_empty() {
        ParsedWindowFrame {
            units: FrameUnit::Range,
            start: FrameBound::UnboundedPreceding,
            end: FrameBound::UnboundedFollowing,
        }
    } else {
        ParsedWindowFrame {
            units: FrameUnit::Range,
            start: FrameBound::UnboundedPreceding,
            end: FrameBound::CurrentRow,
        }
    }
}

/// Where the frame of the row at `pos` starts and ends, in a partition of
/// `plen` rows. `peers` is where the rows equal to it in what the window is
/// ordered by start and end, which a `RANGE` frame is told by.
fn compute_frame_slice(
    frame: ParsedWindowFrame,
    pos: usize,
    plen: usize,
    peers: (usize, usize),
) -> Option<(usize, usize)> {
    if plen == 0 {
        return None;
    }
    match frame.units {
        FrameUnit::Rows => {
            let p = pos as isize;
            let last = (plen - 1) as isize;
            let start = match frame.start {
                FrameBound::UnboundedPreceding => 0,
                FrameBound::Preceding(n) => p.saturating_sub(n as isize),
                FrameBound::CurrentRow => p,
                FrameBound::Following(n) => p.saturating_add(n as isize),
                FrameBound::UnboundedFollowing => last,
            };
            let end = match frame.end {
                FrameBound::UnboundedPreceding => 0,
                FrameBound::Preceding(n) => p.saturating_sub(n as isize),
                FrameBound::CurrentRow => p,
                FrameBound::Following(n) => p.saturating_add(n as isize),
                FrameBound::UnboundedFollowing => last,
            };
            if end < 0 || start > last || start > end {
                return None;
            }
            let s = start.max(0) as usize;
            let e = (end.min(last) as usize) + 1;
            Some((s, e))
        }
        FrameUnit::Range => {
            let (peer_start, peer_end) = peers;
            let start = match frame.start {
                FrameBound::UnboundedPreceding => 0,
                FrameBound::CurrentRow => peer_start,
                FrameBound::UnboundedFollowing => plen,
                FrameBound::Preceding(_) | FrameBound::Following(_) => unreachable!(),
            };
            let end = match frame.end {
                FrameBound::UnboundedPreceding => 0,
                FrameBound::CurrentRow => peer_end,
                FrameBound::UnboundedFollowing => plen,
                FrameBound::Preceding(_) | FrameBound::Following(_) => unreachable!(),
            };
            if start >= end {
                None
            } else {
                Some((start, end))
            }
        }
    }
}

/// What an aggregate window function has of the rows of a frame that it was
/// given so far, in their order.
struct WindowFold<'r> {
    kind: &'r WindowKind,
    /// How many rows, and how many of them have a value.
    rows: i64,
    values: u64,
    /// The total of SUM, in whole numbers until one of them is not.
    whole: i128,
    real: f64,
    is_real: bool,
    /// The total of AVG.
    total: f64,
    /// The least or the greatest, of MIN and MAX.
    best: Option<&'r DataType>,
}

impl<'r> WindowFold<'r> {
    fn new(kind: &'r WindowKind) -> Self {
        WindowFold {
            kind,
            rows: 0,
            values: 0,
            whole: 0,
            real: 0.0,
            is_real: false,
            total: 0.0,
            best: None,
        }
    }

    /// Takes the next row of the frame: what it has of the column that the
    /// function is of, which `COUNT(*)` has none.
    fn add(&mut self, value: Option<&'r DataType>) -> Result<(), FerrousDBError> {
        self.rows += 1;
        let Some(value) = value else {
            return Ok(());
        };
        self.values += 1;
        match self.kind {
            WindowKind::Sum => match value {
                DataType::Integer(n) => {
                    if self.is_real {
                        self.real += *n as f64;
                    } else {
                        self.whole += i128::from(*n);
                    }
                }
                DataType::Real(r) => {
                    if !self.is_real {
                        self.real = self.whole as f64;
                        self.is_real = true;
                    }
                    self.real += r.get();
                }
                _ => {
                    return Err(FerrousDBError::TypeMismatch(
                        "SUM requires numeric values".to_string(),
                    ));
                }
            },
            WindowKind::Avg => match value {
                DataType::Integer(n) => self.total += *n as f64,
                DataType::Real(r) => self.total += r.get(),
                _ => {
                    return Err(FerrousDBError::TypeMismatch(
                        "AVG requires numeric values".to_string(),
                    ));
                }
            },
            WindowKind::Min if self.best.is_none_or(|best| value < best) => {
                self.best = Some(value);
            }
            WindowKind::Max if self.best.is_none_or(|best| value > best) => {
                self.best = Some(value);
            }
            _ => {}
        }
        Ok(())
    }

    /// What the function gives for the rows taken.
    fn value(&self) -> Result<Option<DataType>, FerrousDBError> {
        match self.kind {
            WindowKind::CountStar => Ok(Some(DataType::Integer(self.rows))),
            WindowKind::Count => Ok(Some(DataType::Integer(self.values as i64))),
            WindowKind::Sum => {
                if self.values == 0 {
                    return Ok(None);
                }
                if self.is_real {
                    let r = Real::new(self.real)
                        .ok_or_else(|| FerrousDBError::Evaluation("SUM overflow".into()))?;
                    Ok(Some(DataType::Real(r)))
                } else {
                    let n = i64::try_from(self.whole)
                        .map_err(|_| FerrousDBError::Evaluation("SUM integer overflow".into()))?;
                    Ok(Some(DataType::Integer(n)))
                }
            }
            WindowKind::Avg => {
                if self.values == 0 {
                    return Ok(None);
                }
                let r = Real::new(self.total / self.values as f64)
                    .ok_or_else(|| FerrousDBError::Evaluation("AVG overflow".into()))?;
                Ok(Some(DataType::Real(r)))
            }
            WindowKind::Min | WindowKind::Max => Ok(self.best.cloned()),
            _ => unreachable!(),
        }
    }
}

// ===========================================================================
// Correlated Subquery Support (`EXISTS`, `IN (SELECT ...)`, Scalar)
// ===========================================================================

/// Returns `true` if `sel` contains a subquery (`EXISTS`, `IN (SELECT ...)`,
/// or scalar `(SELECT ...)`) in its `WHERE` or projection that references the
/// outer `FROM` qualifier (or an outer table column not defined inside the
/// subquery's own `FROM`).
fn has_correlated_subquery(sel: &ast::Select) -> bool {
    let Some((outer_table, outer_alias)) = single_from_target(sel) else {
        return false;
    };
    let outer_qual = outer_alias.as_deref().unwrap_or(&outer_table);
    let check_expr = |e: &Expr| expr_has_correlated_subquery(e, outer_qual);
    if sel.selection.as_ref().is_some_and(check_expr) {
        return true;
    }
    for item in &sel.projection {
        match item {
            AstSelectItem::UnnamedExpr(e) | AstSelectItem::ExprWithAlias { expr: e, .. }
                if check_expr(e) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

/// How a table in the `FROM` of a SELECT is called of which a subquery of the
/// SELECT reads the row, if there is one.
fn row_read_by_subquery(sel: &ast::Select) -> Option<String> {
    let items = sel.projection.iter().filter_map(|item| match item {
        AstSelectItem::UnnamedExpr(expr) | AstSelectItem::ExprWithAlias { expr, .. } => Some(expr),
        _ => None,
    });
    let exprs: Vec<&Expr> = (sel.selection.iter())
        .chain(&sel.having)
        .chain(items)
        .collect();
    let is_read = |qualifier: &String| {
        (exprs.iter()).any(|expr| expr_has_correlated_subquery(expr, qualifier))
    };
    let mut found = None;
    any_table(&sel.from, &mut |table, _| {
        found = table_factor_qual(table).filter(is_read);
        found.is_some()
    });
    found
}

fn single_from_target(sel: &ast::Select) -> Option<(String, Option<String>)> {
    if sel.from.len() != 1 || !sel.from[0].joins.is_empty() {
        return None;
    }
    if let TableFactor::Table { name, alias, .. } = &sel.from[0].relation {
        let tname = name.0.last()?.value.clone();
        let aname = alias.as_ref().map(|a| a.name.value.clone());
        return Some((tname, aname));
    }
    None
}

fn expr_has_correlated_subquery(expr: &Expr, outer_qual: &str) -> bool {
    match expr {
        Expr::Exists { subquery, .. } | Expr::Subquery(subquery) => {
            query_references_qualifier(subquery, outer_qual)
        }
        Expr::InSubquery { expr, subquery, .. } => {
            expr_has_correlated_subquery(expr, outer_qual)
                || query_references_qualifier(subquery, outer_qual)
        }
        _ => (inside(expr).unwrap_or_default().into_iter())
            .any(|one| expr_has_correlated_subquery(one, outer_qual)),
    }
}

fn query_references_qualifier(q: &Query, outer_qual: &str) -> bool {
    match q.body.as_ref() {
        SetExpr::Select(sel) => {
            // If inner FROM re-declares the exact same qualifier, it shadows the outer one.
            if has_table_called(sel, outer_qual) {
                return false;
            }
            if sel
                .selection
                .as_ref()
                .is_some_and(|e| expr_references_qual(e, outer_qual))
            {
                return true;
            }
            if sel
                .having
                .as_ref()
                .is_some_and(|e| expr_references_qual(e, outer_qual))
            {
                return true;
            }
            for item in &sel.projection {
                match item {
                    AstSelectItem::UnnamedExpr(e)
                    | AstSelectItem::ExprWithAlias { expr: e, .. }
                        if expr_references_qual(e, outer_qual) =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
            false
        }
        SetExpr::Query(inner) => query_references_qualifier(inner, outer_qual),
        SetExpr::SetOperation { left, right, .. } => {
            let lq = Query {
                with: None,
                body: left.clone(),
                order_by: None,
                limit: None,
                limit_by: Vec::new(),
                offset: None,
                fetch: None,
                locks: Vec::new(),
                for_clause: None,
                settings: None,
                format_clause: None,
            };
            let rq = Query {
                with: None,
                body: right.clone(),
                order_by: None,
                limit: None,
                limit_by: Vec::new(),
                offset: None,
                fetch: None,
                locks: Vec::new(),
                for_clause: None,
                settings: None,
                format_clause: None,
            };
            query_references_qualifier(&lq, outer_qual)
                || query_references_qualifier(&rq, outer_qual)
        }
        _ => false,
    }
}

/// Whether the `FROM` of a SELECT has a table that it calls `qualifier`.
fn has_table_called(sel: &ast::Select, qualifier: &str) -> bool {
    any_table(&sel.from, &mut |table, _| {
        table_factor_qual(table).as_deref() == Some(qualifier)
    })
}

/// What the columns of a table in `FROM` may be qualified with.
pub(crate) fn table_factor_qual(tf: &TableFactor) -> Option<String> {
    match tf {
        TableFactor::Table { name, alias, .. } => alias
            .as_ref()
            .map(|a| a.name.value.clone())
            .or_else(|| name.0.last().map(|i| i.value.clone())),
        TableFactor::Derived { alias, .. } => alias.as_ref().map(|a| a.name.value.clone()),
        _ => None,
    }
}

fn expr_references_qual(expr: &Expr, outer_qual: &str) -> bool {
    match expr {
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => parts[0].value == outer_qual,
        Expr::Exists { subquery, .. } | Expr::Subquery(subquery) => {
            query_references_qualifier(subquery, outer_qual)
        }
        Expr::InSubquery { expr, subquery, .. } => {
            expr_references_qual(expr, outer_qual)
                || query_references_qualifier(subquery, outer_qual)
        }
        _ => (inside(expr).unwrap_or_default().into_iter())
            .any(|one| expr_references_qual(one, outer_qual)),
    }
}

fn subst_outer_in_query(q: &mut Query, outer_qual: &str, row_map: &HashMap<String, Expr>) {
    if let SetExpr::Select(sel) = q.body.as_mut() {
        if has_table_called(sel, outer_qual) {
            return;
        }
        if let Some(w) = &mut sel.selection {
            subst_outer_in_expr(w, outer_qual, row_map);
        }
        if let Some(h) = &mut sel.having {
            subst_outer_in_expr(h, outer_qual, row_map);
        }
        for item in &mut sel.projection {
            match item {
                AstSelectItem::UnnamedExpr(e) | AstSelectItem::ExprWithAlias { expr: e, .. } => {
                    subst_outer_in_expr(e, outer_qual, row_map);
                }
                _ => {}
            }
        }
    }
}

fn subst_outer_in_expr(expr: &mut Expr, outer_qual: &str, row_map: &HashMap<String, Expr>) {
    match expr {
        Expr::CompoundIdentifier(parts) if parts.len() == 2 && parts[0].value == outer_qual => {
            if let Some(val) = row_map.get(&parts[1].value) {
                *expr = val.clone();
            }
        }
        Expr::Exists { subquery, .. } | Expr::Subquery(subquery) => {
            subst_outer_in_query(subquery, outer_qual, row_map);
        }
        Expr::InSubquery {
            expr: e, subquery, ..
        } => {
            subst_outer_in_expr(e, outer_qual, row_map);
            subst_outer_in_query(subquery, outer_qual, row_map);
        }
        _ => {
            for one in inside_mut(expr).unwrap_or_default() {
                subst_outer_in_expr(one, outer_qual, row_map);
            }
        }
    }
}

impl EvalCtx<'_> {
    fn eval_correlated_select(
        &mut self,
        sel: &ast::Select,
        outer_query: &Query,
    ) -> Result<Evaluated, FerrousDBError> {
        let (outer_table, outer_alias) = single_from_target(sel).ok_or_else(|| {
            FerrousDBError::ParseError("Correlated subquery requires a table in FROM".to_string())
        })?;
        let outer_qual = outer_alias.as_deref().unwrap_or(&outer_table).to_string();

        // Read all rows of the outer table (or view).
        let view_table = if self.tables.view_mode() && self.tables.is_view(&outer_table) {
            self.tables.view_table(&outer_table).map(Some)?
        } else {
            None
        };
        let schema_only = self.tables.schema_only();
        // The rows of a table keep their ids, which its `rowid` is.
        let mut ids: Option<Vec<i64>> = None;
        let outer_rs = if let Some(tbl) = self.tables.table(&outer_table)?.or(view_table.as_ref()) {
            let said = said_first(sel, &outer_qual, &tbl.schema);
            let mut rows = Vec::new();
            for row in tbl.rows.iter().filter(|_| !schema_only) {
                let is_left_out = said.as_ref().map_or(Ok(false), |said| said.is_false(row))?;
                if !is_left_out {
                    rows.push(row);
                }
            }
            if !tbl.is_view {
                ids = Some(rows.iter().map(|row| row.id).collect());
            }
            ResultSet {
                columns: tbl.schema.iter().map(|c| c.name.clone()).collect(),
                rows: rows.into_iter().map(|row| row.values.clone()).collect(),
            }
        } else {
            let scan_q = format!(
                "SELECT * FROM {}",
                crate::core::expr::names::sql_name(&outer_table)
            );
            let parsed = crate::core::parser::sql_parser::parse_sql(&scan_q)?;
            if let crate::core::parser::command::SQLCommand::SelectFrom(s) = parsed {
                self.tables.select(&s)?
            } else {
                return Err(FerrousDBError::TableNotFound(outer_table));
            }
        };

        let mut out_cols: Option<Vec<String>> = None;
        let mut out_rows: Vec<Vec<Option<DataType>>> = Vec::new();
        let single_row_table = self.next_temp_name("corr");

        // Build column schema for the single-row ephemeral table.
        let schema: Vec<ColumnSchema> =
            if let Some(tbl) = self.tables.table(&outer_table)?.or(view_table.as_ref()) {
                tbl.schema.clone()
            } else {
                outer_rs
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        ColumnSchema::new(c.clone(), infer_col_type(&outer_rs.rows, i).to_string())
                    })
                    .collect()
            };

        // A table made of its rows has those ids, or none, as a view has none.
        let table_of_rows = |name: &str, schema: Vec<ColumnSchema>| {
            let mut table = Table::new(name.to_string(), schema);
            table.is_view = ids.is_none();
            table
        };
        let has_row_id = ids.is_some() && !outer_rs.columns.iter().any(|name| name == ROW_ID);

        let mut kinds = Vec::new();
        if self.tables.view_mode() {
            let mut nulls: HashMap<String, Expr> = schema
                .iter()
                .map(|col| {
                    let kind = crate::core::table::canonical_type(&col.data_type);
                    (col.name.clone(), typed_null(kind))
                })
                .collect();
            if has_row_id {
                nulls.insert(ROW_ID.to_string(), typed_null(Some("INTEGER")));
            }
            let only = self.tables.replace_schema_only(true);
            self.tables.put(
                single_row_table.clone(),
                table_of_rows(&single_row_table, schema.clone()),
            );
            let mut given = Vec::new();
            let result = self
                .lower_correlated_row(sel, &outer_qual, &single_row_table, &nulls, &mut given)
                .and_then(|select| self.tables.evaluate(&select));
            self.tables.take(&single_row_table);
            self.tables.replace_schema_only(only);
            let mut described = result?;
            if let Some(ob) = &outer_query.order_by {
                apply_result_order_by(&mut described, &ob.exprs)?;
            }
            apply_limit_offset(
                &mut described,
                outer_query.limit.as_ref(),
                outer_query.offset.as_ref(),
            )?;
            if only || outer_rs.rows.is_empty() {
                return Ok(described);
            }
            kinds = described.kinds;
        }

        // Determine output column names from projection if zero outer rows exist.
        if outer_rs.rows.is_empty() {
            let mut cols = Vec::new();
            for item in &sel.projection {
                match item {
                    AstSelectItem::Wildcard(_) | AstSelectItem::QualifiedWildcard(_, _) => {
                        cols.extend(outer_rs.columns.iter().cloned());
                    }
                    AstSelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts)) => {
                        cols.extend(parts.last().map(|name| name.value.clone()));
                    }
                    AstSelectItem::UnnamedExpr(Expr::Identifier(name)) => {
                        cols.push(name.value.clone());
                    }
                    AstSelectItem::UnnamedExpr(e) => cols.push(e.to_string()),
                    AstSelectItem::ExprWithAlias { alias, .. } => cols.push(alias.value.clone()),
                }
            }
            return Ok(Evaluated::typed(
                ResultSet {
                    columns: cols,
                    rows: Vec::new(),
                },
                kinds,
            ));
        }

        // Where each subquery can be run once for all the rows, it is: there
        // is then no row left to run them for.
        let mut left: &[Vec<Option<DataType>>] = &outer_rs.rows;
        let once = match self.run_once {
            true => self.eval_decorrelated(sel, &outer_qual, &outer_rs, ids.as_deref(), &schema),
            false => None,
        };
        if let Some((columns, rows)) = once {
            out_cols = Some(columns);
            out_rows = rows;
            left = &[];
        }

        // Of each row alone it would give an aggregate of that row.
        let mut computed = sel.projection.iter();
        if !left.is_empty()
            && computed.any(|item| match item {
                AstSelectItem::UnnamedExpr(expr) | AstSelectItem::ExprWithAlias { expr, .. } => {
                    contains_aggregate(expr)
                }
                _ => false,
            })
        {
            return Err(FerrousDBError::ParseError(format!(
                "A subquery that reads the row of {outer_qual} around it is not computed beside or \
                 inside an aggregate, unless all it says of the row is what columns of its own are \
                 equal to"
            )));
        }

        for (at, row_vals) in left.iter().enumerate() {
            self.rows_one_by_one += 1;
            stop::tick()?;
            let id = ids.as_ref().map(|ids| ids[at]);
            let mut row_map = HashMap::new();
            for (cname, val) in outer_rs.columns.iter().zip(row_vals.iter()) {
                row_map.insert(cname.clone(), datum_to_ast_expr(val.clone()));
            }
            if let Some(id) = id.filter(|_| has_row_id) {
                let id = datum_to_ast_expr(Some(DataType::Integer(id)));
                row_map.insert(ROW_ID.to_string(), id);
            }

            let mut given = Vec::new();
            let parsed = self.lower_correlated_row(
                sel,
                &outer_qual,
                &single_row_table,
                &row_map,
                &mut given,
            )?;
            let mut tmp_tbl = table_of_rows(&single_row_table, schema.clone());
            tmp_tbl.next_id = id.unwrap_or(tmp_tbl.next_id);
            tmp_tbl.add_row(row_vals.clone())?;
            self.tables.put(single_row_table.clone(), tmp_tbl);

            let row_rs = self.tables.select(&parsed)?;
            if out_cols.is_none() {
                // Use original SQL text for unnamed subquery columns for SQLite compatibility.
                let mut cols = Vec::with_capacity(row_rs.columns.len());
                let mut col_idx = 0usize;
                for item in &sel.projection {
                    match item {
                        AstSelectItem::Wildcard(_) | AstSelectItem::QualifiedWildcard(_, _) => {
                            for c in &outer_rs.columns {
                                cols.push(c.clone());
                                col_idx += 1;
                            }
                        }
                        AstSelectItem::UnnamedExpr(e) if expr_has_advanced(e) => {
                            cols.push(e.to_string());
                            col_idx += 1;
                        }
                        _ => {
                            if let Some(c) = row_rs.columns.get(col_idx) {
                                cols.push(c.clone());
                            }
                            col_idx += 1;
                        }
                    }
                }
                out_cols = Some(cols);
            }
            out_rows.extend(row_rs.rows);
        }
        self.tables.take(&single_row_table);

        let mut out = ResultSet {
            columns: out_cols.unwrap_or_default(),
            rows: out_rows,
        };
        if sel.distinct.is_some() {
            let mut seen = HashSet::new();
            out.rows.retain(|r| seen.insert(r.clone()));
        }
        if let Some(ob) = &outer_query.order_by {
            apply_result_order_by(&mut out, &ob.exprs)?;
        }
        apply_limit_offset(
            &mut out,
            outer_query.limit.as_ref(),
            outer_query.offset.as_ref(),
        )?;
        Ok(Evaluated::typed(out, kinds))
    }

    /// Computes a SELECT whose `WHERE` has correlated subqueries on a table of
    /// the rows that it is true for.
    fn eval_on_rows_where(
        &mut self,
        mut sel: ast::Select,
        outer_query: &Query,
    ) -> Result<Evaluated, FerrousDBError> {
        let of_select = single_from_target(&sel).zip(sel.selection.take());
        let Some(((table, alias), condition)) = of_select else {
            return Err(FerrousDBError::ParseError(
                "Correlated subquery requires a table in FROM".to_string(),
            ));
        };
        let qualifier = alias.unwrap_or_else(|| table.clone());
        let view = match self.tables.is_view(&table) {
            true => Some(self.tables.view_table(&table)?),
            false => None,
        };
        let source = self.next_temp_name("rows");
        let table = match view {
            // It is computed once.
            Some(view) => {
                self.tables.put(source.clone(), view);
                source.clone()
            }
            None => table,
        };
        let chosen = self.rows_where(&table, &qualifier, condition);
        let chosen = chosen.and_then(|ids| {
            let stored = self.tables.table(&table)?;
            let stored = stored.ok_or_else(|| FerrousDBError::TableNotFound(table.clone()))?;
            let mut chosen = Table::new(source.clone(), stored.schema.clone());
            chosen.is_view = stored.is_view;
            chosen.next_id = stored.next_id;
            let is_chosen = |row: &&crate::core::row::Row| ids.binary_search(&row.id).is_ok();
            chosen.rows = stored.rows.iter().filter(is_chosen).cloned().collect();
            Ok(chosen)
        });
        let found = chosen.and_then(|chosen| {
            self.tables.put(source.clone(), chosen);
            sel.from[0].relation = condition::called(&source, &qualifier);
            self.eval_select_block(&sel, outer_query)
        });
        self.tables.take(&source);
        found
    }

    fn lower_correlated_row(
        &mut self,
        sel: &ast::Select,
        outer_qual: &str,
        single_row_table: &str,
        row_map: &HashMap<String, Expr>,
        given: &mut Vec<Given>,
    ) -> Result<Select, FerrousDBError> {
        let mut row_sel = sel.clone();
        // Point outer FROM to our 1-row temp table while keeping its alias!
        row_sel.from[0].relation = TableFactor::Table {
            name: ObjectName(vec![ast::Ident::new(single_row_table)]),
            alias: Some(TableAlias {
                name: ast::Ident::new(outer_qual),
                columns: Vec::new(),
            }),
            args: None,
            with_hints: Vec::new(),
            version: None,
            with_ordinality: false,
            partitions: Vec::new(),
        };

        // Substitute outer references inside every subquery in WHERE and projection,
        // then evaluate those subqueries!
        if let Some(w) = &mut row_sel.selection {
            subst_subqueries_outer(w, outer_qual, row_map);
            self.rewrite_subqueries_in_expr(w, Some(given))?;
        }
        for item in &mut row_sel.projection {
            if self.tables.view_mode() {
                if let AstSelectItem::UnnamedExpr(expr) = item {
                    if expr_has_advanced(expr) {
                        *item = AstSelectItem::ExprWithAlias {
                            alias: ast::Ident::with_quote('"', expr.to_string()),
                            expr: expr.clone(),
                        };
                    }
                }
            }
            match item {
                AstSelectItem::UnnamedExpr(e) | AstSelectItem::ExprWithAlias { expr: e, .. } => {
                    subst_subqueries_outer(e, outer_qual, row_map);
                    self.rewrite_subqueries_in_expr(e, None)?;
                }
                _ => {}
            }
        }

        let plain_q = Query {
            with: None,
            body: Box::new(SetExpr::Select(Box::new(row_sel))),
            order_by: None,
            limit: None,
            limit_by: Vec::new(),
            offset: None,
            fetch: None,
            locks: Vec::new(),
            for_clause: None,
            settings: None,
            format_clause: None,
        };
        Select::from_ast(&plain_q).map_err(|err| Given::told(given, err))
    }
}

/// What the first parts of the `WHERE` of a SELECT say of a row of its table,
/// where that has no subquery and never fails. The others are not asked of a
/// row that it is false for, and nothing is computed of it.
fn said_first(sel: &ast::Select, qualifier: &str, schema: &[ColumnSchema]) -> Option<Condition> {
    let table = Table::new(qualifier.to_string(), schema.to_vec());
    let parts = conjuncts(sel.selection.clone()?).into_iter();
    let said = parts.map_while(|part| {
        if expr_has_advanced(&part) {
            return None;
        }
        let mut said = Condition::from_expr(&part, &Called(qualifier)).ok()?;
        said.bind(&table).ok()?;
        said.never_fails().then_some(said)
    });
    Condition::all(said)
}

/// The names of the columns of one table, with its own or without it.
struct Called<'a>(&'a str);

impl Names for Called<'_> {
    fn column(&self, parts: &[ast::Ident]) -> Result<Column, FerrousDBError> {
        match parts {
            [table, name] if table.value == self.0 => {
                Unqualified.column(std::slice::from_ref(name))
            }
            _ => Unqualified.column(parts),
        }
    }
}

/// Whether a SELECT with correlated subqueries in its `WHERE` alone gives what
/// is not told from one row: an aggregate, or rows in the order of something.
fn rows_come_first(sel: &ast::Select, outer_query: &Query) -> bool {
    let mut computed = sel.projection.iter().filter_map(|item| match item {
        AstSelectItem::UnnamedExpr(expr) | AstSelectItem::ExprWithAlias { expr, .. } => Some(expr),
        _ => None,
    });
    let of_rows = |expr: &Expr| {
        single_from_target(sel).is_some_and(|(table, alias)| {
            expr_has_correlated_subquery(expr, alias.as_deref().unwrap_or(&table))
        })
    };
    (outer_query.order_by.is_some() || computed.clone().any(contains_aggregate))
        && !computed.any(of_rows)
}

/// Whether there is an aggregate function in an expression.
fn contains_aggregate(expr: &Expr) -> bool {
    matches!(expr, Expr::Function(function) if is_aggregate_call(function))
        || inside(expr).is_some_and(|inside| inside.into_iter().any(contains_aggregate))
}

/// The rows of a SELECT with correlated subqueries, and the names of their
/// columns.
type Correlated = (Vec<String>, Vec<Vec<Option<DataType>>>);

/// The correlated subqueries of a SELECT that were each run once for all the
/// rows of the outer table, as columns to put beside its own.
struct Lifted<'a> {
    /// How the outer table is called in the SELECT.
    qualifier: &'a str,
    /// The rows of the outer table.
    outer: &'a ResultSet,
    /// Each column: its name, its type and its value for each row.
    columns: Vec<(String, String, Vec<Option<DataType>>)>,
}

/// A correlated subquery that reads the outer row only as what some of its own
/// columns are equal to.
struct ByKey {
    /// Each of those columns, with the place of the column of the outer table
    /// that it is equal to.
    keys: Vec<(Expr, usize)>,
    /// The SELECT of the subquery, without those comparisons.
    rest: ast::Select,
}

impl ByKey {
    /// Reads a subquery as one, if it is one: a SELECT with nothing but what
    /// it gives, what it reads and a `WHERE`, whose `WHERE` says of the outer
    /// table only that a column of it is equal to a column of the subquery.
    ///
    /// Where `rows`, those of the outer table, have few values in that column,
    /// the SELECT keeps what it says of it as the column having one of those: it
    /// reads no more rows than running it for each would, and fails for the
    /// same ones.
    fn read(
        query: &Query,
        qualifier: &str,
        outer: &[String],
        rows: &[Vec<Option<DataType>>],
    ) -> Option<ByKey> {
        let SetExpr::Select(select) = query.body.as_ref() else {
            return None;
        };
        if *query != query_of(query.body.as_ref().clone()) {
            return None;
        }
        let mut rest = select.as_ref().clone();
        let projection = std::mem::take(&mut rest.projection);
        let from = std::mem::take(&mut rest.from);
        let selection = rest.selection.take()?;
        if rest != select_of_values(&[]) {
            return None;
        }
        // One that gives another value each time is run for each row.
        if query.to_string().to_ascii_uppercase().contains("RANDOM") {
            return None;
        }

        let mut keys = Vec::new();
        for part in conjuncts(selection) {
            let left = match key_of(&part, qualifier) {
                Some((column, of_outer)) => {
                    let of_outer = outer.iter().position(|name| *name == of_outer)?;
                    let values = few_keys(rows, of_outer);
                    keys.push((column.clone(), of_outer));
                    values.map(|values| Expr::InList {
                        expr: Box::new(column),
                        list: values,
                        negated: false,
                    })
                }
                None => Some(part),
            };
            if let Some(part) = left {
                rest.selection = Some(match rest.selection.take() {
                    None => part,
                    Some(before) => Expr::BinaryOp {
                        left: Box::new(before),
                        op: ast::BinaryOperator::And,
                        right: Box::new(part),
                    },
                });
            }
        }
        if keys.is_empty() {
            return None;
        }
        rest.projection = projection;
        rest.from = from;
        let left = query_of(SetExpr::Select(Box::new(rest.clone())));
        match query_references_qualifier(&left, qualifier) {
            true => None,
            false => Some(ByKey { keys, rest }),
        }
    }

    /// Whether what it gives, which `EXISTS` does not compute, is what cannot
    /// fail.
    fn gives_without_failing(&self) -> bool {
        self.rest.projection.iter().all(|item| match item {
            AstSelectItem::Wildcard(_) | AstSelectItem::QualifiedWildcard(..) => true,
            AstSelectItem::UnnamedExpr(expr) | AstSelectItem::ExprWithAlias { expr, .. } => {
                matches!(
                    expr,
                    Expr::Value(_) | Expr::Identifier(_) | Expr::CompoundIdentifier(_)
                )
            }
        })
    }

    /// The SELECT that gives, for each value that the columns compared have,
    /// that value and then `value` of the rows that have it.
    fn grouped(&self, value: Option<Expr>) -> Query {
        let mut grouped = self.rest.clone();
        let named = |(at, expr): (usize, Expr)| AstSelectItem::ExprWithAlias {
            expr,
            alias: ast::Ident::new(format!("__ferrous_k{at}")),
        };
        let keys = self.keys.iter().map(|(column, _)| column.clone());
        grouped.projection = keys.clone().chain(value).enumerate().map(named).collect();
        grouped.group_by = ast::GroupByExpr::Expressions(keys.collect(), Vec::new());
        query_of(SetExpr::Select(Box::new(grouped)))
    }

    /// The SELECT that gives, for each row, what the columns compared have in
    /// it and then `value`.
    fn of_each_row(&self, value: Expr) -> Query {
        let mut query = self.grouped(Some(value));
        if let SetExpr::Select(select) = query.body.as_mut() {
            select.group_by = ast::GroupByExpr::Expressions(Vec::new(), Vec::new());
        }
        query
    }

    /// What the columns of the outer table that are compared have in a row,
    /// as [`KeyTypes::key`] gives it.
    fn key_of_outer(
        &self,
        row: &[Option<DataType>],
        types: &mut KeyTypes,
    ) -> Result<Option<Vec<DataType>>, NotByKey> {
        types.key(self.keys.iter().map(|(_, of_outer)| &row[*of_outer]))
    }
}

/// How many values of a column are few enough to look for each.
const FEW_KEYS: usize = 100;

/// The values that the rows of the outer table have in a column, if they are
/// few whole numbers. Those of a text depend on its collation, and with NULL
/// what comes after the comparison is asked of every row.
fn few_keys(rows: &[Vec<Option<DataType>>], column: usize) -> Option<Vec<Expr>> {
    let mut values = BTreeSet::new();
    for row in rows {
        match row.get(column)? {
            Some(DataType::Integer(value)) => values.insert(*value),
            _ => return None,
        };
        if values.len() > FEW_KEYS {
            return None;
        }
    }
    let listed = values.iter().map(|value| DataType::Integer(*value));
    let listed = listed.map(|value| datum_to_ast_expr(Some(value))).collect();
    (!values.is_empty()).then_some(listed)
}

/// What says that a subquery cannot be run once for all the rows.
struct NotByKey;

/// The type that each value of the keys of both sides has, once one was seen.
#[derive(Default)]
struct KeyTypes(Vec<Option<std::mem::Discriminant<DataType>>>);

impl KeyTypes {
    /// The values of a key. There is none if one of them is NULL, which is
    /// equal to nothing. It fails where they are not known to be equal only
    /// when they are the same: where one is a real, which an integer may be
    /// equal to, or is not of the type of those before.
    fn key<'a>(
        &mut self,
        values: impl Iterator<Item = &'a Option<DataType>>,
    ) -> Result<Option<Vec<DataType>>, NotByKey> {
        let mut key = Vec::new();
        for (at, value) in values.enumerate() {
            let Some(value) = value else {
                return Ok(None);
            };
            if self.0.len() <= at {
                self.0.resize(at + 1, None);
            }
            let this = std::mem::discriminant(value);
            if matches!(value, DataType::Real(_)) || *self.0[at].get_or_insert(this) != this {
                return Err(NotByKey);
            }
            key.push(value.clone());
        }
        Ok(Some(key))
    }
}

/// What a condition says with `AND` between, in the order it is written.
fn conjuncts(condition: Expr) -> Vec<Expr> {
    let mut parts = Vec::new();
    let mut left = vec![condition];
    while let Some(one) = left.pop() {
        match one {
            Expr::BinaryOp {
                left: first,
                op: ast::BinaryOperator::And,
                right: second,
            } => {
                left.push(*second);
                left.push(*first);
            }
            Expr::Nested(inside)
                if matches!(
                    *inside,
                    Expr::BinaryOp {
                        op: ast::BinaryOperator::And,
                        ..
                    }
                ) =>
            {
                left.push(*inside);
            }
            one => parts.push(one),
        }
    }
    parts
}

/// The column of a subquery and the column of the outer table that a part of
/// its `WHERE` says are equal, if that is what it says.
fn key_of(part: &Expr, qualifier: &str) -> Option<(Expr, String)> {
    let Expr::BinaryOp {
        left,
        op: ast::BinaryOperator::Eq,
        right,
    } = part
    else {
        return None;
    };
    let of_outer = |expr: &Expr| match expr {
        Expr::CompoundIdentifier(parts) if parts.len() == 2 && parts[0].value == qualifier => {
            Some(parts[1].value.clone())
        }
        _ => None,
    };
    let is_column = |expr: &Expr| match expr {
        Expr::Identifier(_) => true,
        Expr::CompoundIdentifier(parts) => parts.len() == 2 && parts[0].value != qualifier,
        _ => false,
    };
    [(left, right), (right, left)]
        .into_iter()
        .find_map(|(column, outer)| {
            let outer = of_outer(outer)?;
            is_column(column).then(|| (column.as_ref().clone(), outer))
        })
}

impl EvalCtx<'_> {
    /// Computes a SELECT with correlated subqueries without running them for
    /// each row of the outer table: each is run once, grouped by what it
    /// compares with the outer row, and what it gives for each row is a column
    /// beside those of the outer table, on which the SELECT is then run once.
    ///
    /// There is `None` wherever that is not known to give what running them
    /// row by row gives, and on any error: what is refused and what fails is
    /// then refused and fails as [`EvalCtx::eval_correlated_select`] has it.
    fn eval_decorrelated(
        &mut self,
        sel: &ast::Select,
        qualifier: &str,
        outer: &ResultSet,
        ids: Option<&[i64]>,
        schema: &[ColumnSchema],
    ) -> Option<Correlated> {
        let table = self.next_temp_name("corr");
        let found = self.try_decorrelated(sel, qualifier, outer, ids, schema, &table);
        self.tables.take(&table);
        found.ok().flatten()
    }

    fn try_decorrelated(
        &mut self,
        sel: &ast::Select,
        qualifier: &str,
        outer: &ResultSet,
        ids: Option<&[i64]>,
        schema: &[ColumnSchema],
        table: &str,
    ) -> Result<Option<Correlated>, FerrousDBError> {
        let mut once = sel.clone();
        let mut lifted = Lifted {
            qualifier,
            outer,
            columns: Vec::new(),
        };
        if let Some(condition) = &mut once.selection {
            if !self.lift_correlated(condition, &mut lifted)? {
                return Ok(None);
            }
        }
        for item in &mut once.projection {
            if let AstSelectItem::UnnamedExpr(expr) | AstSelectItem::ExprWithAlias { expr, .. } =
                item
            {
                if !self.lift_correlated(expr, &mut lifted)? {
                    return Ok(None);
                }
            }
        }
        // One that is where nothing here looks is still to be run for each row.
        if lifted.columns.is_empty() || has_correlated_subquery(&once) {
            return Ok(None);
        }

        // The others give the same for every row.
        let mut given = Vec::new();
        if let Some(condition) = &mut once.selection {
            self.rewrite_subqueries_in_expr(condition, Some(&mut given))?;
        }
        let mut projection = Vec::with_capacity(once.projection.len());
        for item in std::mem::take(&mut once.projection) {
            match item {
                AstSelectItem::UnnamedExpr(mut expr) => {
                    self.rewrite_subqueries_in_expr(&mut expr, None)?;
                    projection.push(AstSelectItem::UnnamedExpr(expr));
                }
                AstSelectItem::ExprWithAlias { mut expr, alias } => {
                    self.rewrite_subqueries_in_expr(&mut expr, None)?;
                    projection.push(AstSelectItem::ExprWithAlias { expr, alias });
                }
                // `*` is the columns of the outer table, and not those beside
                // them.
                AstSelectItem::Wildcard(options) | AstSelectItem::QualifiedWildcard(_, options) => {
                    if options != ast::WildcardAdditionalOptions::default() {
                        return Ok(None);
                    }
                    projection.extend(outer.columns.iter().map(|column| {
                        AstSelectItem::UnnamedExpr(Expr::CompoundIdentifier(vec![
                            ast::Ident::new(qualifier),
                            ast::Ident::new(column.as_str()),
                        ]))
                    }));
                }
            }
        }
        once.projection = projection;
        once.from[0].relation = TableFactor::Table {
            name: ObjectName(vec![ast::Ident::new(table)]),
            alias: Some(TableAlias {
                name: ast::Ident::new(qualifier),
                columns: Vec::new(),
            }),
            args: None,
            with_hints: Vec::new(),
            version: None,
            with_ordinality: false,
            partitions: Vec::new(),
        };

        let mut schema = schema.to_vec();
        for (name, kind, _) in &lifted.columns {
            schema.push(ColumnSchema::new(name.clone(), kind.clone()));
        }
        let mut beside = Table::new(table.to_string(), schema);
        beside.is_view = ids.is_none();
        for (at, row) in outer.rows.iter().enumerate() {
            stop::tick()?;
            let mut values = row.clone();
            values.extend(lifted.columns.iter().map(|(_, _, of)| of[at].clone()));
            beside.next_id = ids.map_or(beside.next_id, |ids| ids[at]);
            beside.add_row(values)?;
        }
        self.tables.put(table.to_string(), beside);
        let parsed = Select::from_ast(&query_of(SetExpr::Select(Box::new(once))))?;
        let found = self.tables.select(&parsed)?;

        // The names are those that running it for each row gives.
        let mut columns = Vec::with_capacity(found.columns.len());
        for item in &sel.projection {
            match item {
                AstSelectItem::Wildcard(_) | AstSelectItem::QualifiedWildcard(_, _) => {
                    columns.extend(outer.columns.iter().cloned());
                }
                AstSelectItem::UnnamedExpr(expr) if expr_has_advanced(expr) => {
                    columns.push(expr.to_string());
                }
                _ => match found.columns.get(columns.len()) {
                    Some(column) => columns.push(column.clone()),
                    None => return Ok(None),
                },
            }
        }
        match columns.len() == found.columns.len() {
            true => Ok(Some((columns, found.rows))),
            false => Ok(None),
        }
    }

    /// Puts a column of `lifted` in the place of each correlated subquery of
    /// an expression. It is `false` if one of them cannot be run once for all
    /// the rows.
    fn lift_correlated(
        &mut self,
        expr: &mut Expr,
        lifted: &mut Lifted,
    ) -> Result<bool, FerrousDBError> {
        let values = match expr {
            Expr::Exists { subquery, negated }
                if query_references_qualifier(subquery, lifted.qualifier) =>
            {
                self.exists_by_key(subquery, *negated, lifted)?
                    .map(|values| ("BOOLEAN".to_string(), values))
            }
            Expr::Subquery(subquery) if query_references_qualifier(subquery, lifted.qualifier) => {
                match self.value_by_key(subquery, lifted)? {
                    Some(values) => Some((kind_of_values("A subquery", values.iter())?, values)),
                    None => None,
                }
            }
            // Those that are not correlated are run once, afterwards.
            Expr::Exists { .. } | Expr::Subquery(_) => return Ok(true),
            Expr::InSubquery {
                expr: of, subquery, ..
            } => {
                return match query_references_qualifier(subquery, lifted.qualifier) {
                    true => Ok(false),
                    false => self.lift_correlated(of, lifted),
                };
            }
            _ => {
                for one in inside_mut(expr).unwrap_or_default() {
                    if !self.lift_correlated(one, lifted)? {
                        return Ok(false);
                    }
                }
                return Ok(true);
            }
        };
        let Some((kind, values)) = values else {
            return Ok(false);
        };
        let name = format!("__ferrous_s{}", lifted.columns.len());
        *expr = Expr::CompoundIdentifier(vec![
            ast::Ident::new(lifted.qualifier),
            ast::Ident::new(name.as_str()),
        ]);
        lifted.columns.push((name, kind, values));
        Ok(true)
    }

    /// Whether a correlated `EXISTS` is true, or `NOT EXISTS` if `negated`,
    /// for each row of the outer table. There is `None` if it cannot be known
    /// by running the subquery once.
    fn exists_by_key(
        &mut self,
        subquery: &Query,
        negated: bool,
        lifted: &Lifted,
    ) -> Result<Option<Vec<Option<DataType>>>, FerrousDBError> {
        let Some(by) = ByKey::read(
            subquery,
            lifted.qualifier,
            &lifted.outer.columns,
            &lifted.outer.rows,
        ) else {
            return Ok(None);
        };
        if !by.gives_without_failing() {
            return Ok(None);
        }
        // With no row of the outer table it is refused as it is for each row,
        // and it has no row, unless it has one whatever the rows are.
        if !self
            .eval_query(&without_outer(subquery, lifted))?
            .result
            .rows
            .is_empty()
        {
            return Ok(None);
        }
        let mut types = KeyTypes::default();
        let mut found: HashSet<Vec<DataType>> = HashSet::new();
        for row in self.eval_query(&by.grouped(None))?.result.rows {
            match types.key(row.iter()) {
                Ok(Some(key)) => found.insert(key),
                Ok(None) => continue,
                Err(NotByKey) => return Ok(None),
            };
        }
        let mut values = Vec::with_capacity(lifted.outer.rows.len());
        for row in &lifted.outer.rows {
            let exists = match by.key_of_outer(row, &mut types) {
                Ok(Some(key)) => found.contains(&key),
                Ok(None) => false,
                Err(NotByKey) => return Ok(None),
            };
            values.push(Some(DataType::Boolean(exists != negated)));
        }
        Ok(Some(values))
    }

    /// What a correlated subquery that is an aggregate, or that finds no more
    /// than one row, gives for each row of the outer table. There is `None` if
    /// it cannot be known by running the subquery once.
    fn value_by_key(
        &mut self,
        subquery: &Query,
        lifted: &Lifted,
    ) -> Result<Option<Vec<Option<DataType>>>, FerrousDBError> {
        let Some(by) = ByKey::read(
            subquery,
            lifted.qualifier,
            &lifted.outer.columns,
            &lifted.outer.rows,
        ) else {
            return Ok(None);
        };
        let value = match by.rest.projection.as_slice() {
            [AstSelectItem::UnnamedExpr(value)
            | AstSelectItem::ExprWithAlias { expr: value, .. }]
                if !contains_window(value) =>
            {
                value.clone()
            }
            _ => return Ok(None),
        };
        // With no row of the outer table it is refused as it is for each row.
        // An aggregate then gives one row, of no rows, which is what it gives
        // for an outer row that nothing is equal to; what is no aggregate
        // gives none, which is NULL.
        let none = self.eval_query(&without_outer(subquery, lifted))?;
        let (none, is_aggregate) = match none.rows.as_slice() {
            [] if !contains_aggregate(&value) => (&None, false),
            [row] => match row.as_slice() {
                [none] => (none, true),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let values = match is_aggregate {
            true => by.grouped(Some(value)),
            false => by.of_each_row(value),
        };
        let mut types = KeyTypes::default();
        let mut found: HashMap<Vec<DataType>, Option<DataType>> = HashMap::new();
        for mut row in self.eval_query(&values)?.result.rows {
            let Some(value) = row.pop() else {
                return Ok(None);
            };
            let before = match types.key(row.iter()) {
                Ok(Some(key)) => found.insert(key, value),
                Ok(None) => continue,
                Err(NotByKey) => return Ok(None),
            };
            // More than one row is refused, for an outer row that has them.
            if before.is_some() {
                return Ok(None);
            }
        }
        let mut values = Vec::with_capacity(lifted.outer.rows.len());
        for row in &lifted.outer.rows {
            let key = match by.key_of_outer(row, &mut types) {
                Ok(key) => key,
                Err(NotByKey) => return Ok(None),
            };
            let value = key.and_then(|key| found.get(&key));
            values.push(value.unwrap_or(none).clone());
        }
        Ok(Some(values))
    }
}

/// A correlated subquery as it is for an outer row that has NULL in every
/// column.
fn without_outer(subquery: &Query, lifted: &Lifted) -> Query {
    let nulls = (lifted.outer.columns.iter())
        .map(|column| (column.clone(), Expr::Value(Value::Null)))
        .collect();
    let mut without = subquery.clone();
    subst_outer_in_query(&mut without, lifted.qualifier, &nulls);
    without
}

/// Substitutes outer-row references ONLY inside nested subqueries within `expr`
/// (leaving references in the outer expression itself intact for normal binding).
fn subst_subqueries_outer(expr: &mut Expr, outer_qual: &str, row_map: &HashMap<String, Expr>) {
    match expr {
        Expr::Exists { subquery, .. } | Expr::Subquery(subquery) => {
            subst_outer_in_query(subquery, outer_qual, row_map);
        }
        Expr::InSubquery {
            expr: e, subquery, ..
        } => {
            subst_subqueries_outer(e, outer_qual, row_map);
            subst_outer_in_query(subquery, outer_qual, row_map);
        }
        _ => {
            for one in inside_mut(expr).unwrap_or_default() {
                subst_subqueries_outer(one, outer_qual, row_map);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::parser::dialect::FerrousDialect;

    /// Runs `sql` with `most` steps for a recursive WITH.
    fn run(sql: &str, most: usize) -> Result<ResultSet, FerrousDBError> {
        let statements = sqlparser::parser::Parser::parse_sql(&FerrousDialect, sql).unwrap();
        let [Statement::Query(query)] = statements.as_slice() else {
            panic!("{sql} is not a query");
        };
        let db = FerrousDB::in_memory();
        let mut ctx = EvalCtx {
            tables: Tables::lent(&db),
            temp_seq: 0,
            depth: 0,
            max_recursive_steps: most,
            run_once: true,
            merges: true,
            rows_one_by_one: 0,
        };
        ctx.eval_query(query).map(|found| found.result)
    }

    /// Customers, their orders and the payments of those. Some customers have
    /// no order, some orders are of nobody or of a customer there is not, and
    /// the orders of customer 40 add up to nothing.
    fn shop() -> FerrousDB {
        let mut db = FerrousDB::in_memory();
        for table in [
            "CREATE TABLE cust (id INTEGER PRIMARY KEY, name TEXT, active INTEGER, ref INTEGER, \
             score REAL)",
            "CREATE TABLE ord (id INTEGER PRIMARY KEY, customer_id INTEGER, status TEXT, \
             total INTEGER)",
            "CREATE TABLE pay (id INTEGER PRIMARY KEY, order_id INTEGER, amount INTEGER, \
             status TEXT)",
            "CREATE VIEW active AS SELECT id, name FROM cust WHERE active = 1",
        ] {
            db.execute(table).unwrap();
        }
        let mut rows = Vec::new();
        for id in 1..=40 {
            let reference = match id % 6 {
                0 => "NULL".to_string(),
                _ => (id * 3 % 50).to_string(),
            };
            let (active, score) = (id % 4 != 0, id as f64 / 2.0);
            rows.push(format!(
                "INSERT INTO cust VALUES ({id}, 'c{}', {}, {reference}, {score:?})",
                id % 9,
                i32::from(active)
            ));
        }
        for id in 1..=150 {
            let customer = match (id * 7) % 47 {
                0 => "NULL".to_string(),
                // Nobody else has an order of customer 40.
                40 => "44".to_string(),
                customer => customer.to_string(),
            };
            let status = ["completed", "open", "cancelled"][id % 3];
            let total = id * 13 % 50;
            rows.push(format!(
                "INSERT INTO ord VALUES ({id}, {customer}, '{status}', {total})"
            ));
            if id % 4 != 1 {
                let amount = id * 37 % 1000;
                let status = ["approved", "refused"][id % 5 / 4];
                rows.push(format!(
                    "INSERT INTO pay VALUES ({}, {id}, {amount}, '{status}')",
                    id + 1000
                ));
            }
        }
        rows.push("INSERT INTO ord VALUES (900, 40, 'completed', 0)".to_string());
        for row in rows {
            db.execute(&row).unwrap();
        }
        db
    }

    /// Runs `sql` on `db`, with correlated subqueries run once for all the
    /// rows where they can be if `once`. Gives what it gives, and for how many
    /// rows they were run one by one.
    fn correlated(db: &FerrousDB, sql: &str, once: bool) -> (Result<ResultSet, String>, usize) {
        let statements = sqlparser::parser::Parser::parse_sql(&FerrousDialect, sql).unwrap();
        let [Statement::Query(query)] = statements.as_slice() else {
            panic!("{sql} is not a query");
        };
        let mut ctx = EvalCtx {
            tables: Tables::lent(db),
            temp_seq: 0,
            depth: 0,
            max_recursive_steps: MAX_RECURSIVE_STEPS,
            run_once: once,
            merges: true,
            rows_one_by_one: 0,
        };
        let found = ctx
            .eval_query(query)
            .map(|found| found.result)
            .map_err(|error| error.to_string());
        (found, ctx.rows_one_by_one)
    }

    /// Checks that `sql` gives the same with its correlated subqueries run
    /// once and run for each row, and says for how many rows they were run
    /// one by one where they could be run once.
    fn same_both_ways(db: &FerrousDB, sql: &str) -> usize {
        let (once, one_by_one) = correlated(db, sql, true);
        let (each, for_each) = correlated(db, sql, false);
        assert!(for_each > 0, "{sql}: has nothing run for each row");
        match (once, each) {
            (Ok(once), Ok(each)) => {
                assert_eq!(once.columns, each.columns, "{sql}");
                assert_eq!(once.rows, each.rows, "{sql}");
            }
            (once, each) => assert_eq!(once.err(), each.err(), "{sql}"),
        }
        one_by_one
    }

    #[test]
    fn correlated_subqueries_run_once_give_what_running_them_for_each_row_gives() {
        let db = shop();
        for sql in [
            // The query of the benchmark that did not end.
            "SELECT c.id, c.name, (SELECT COUNT(*) FROM ord o WHERE o.customer_id = c.id \
             AND o.status = 'completed') AS completed FROM cust c WHERE c.active = 1 AND EXISTS \
             (SELECT 1 FROM ord o JOIN pay p ON p.order_id = o.id WHERE o.customer_id = c.id \
             AND p.amount > 500 AND p.status = 'approved') ORDER BY completed DESC, c.id LIMIT 10",
            "SELECT c.id, (SELECT SUM(o.total) FROM ord o WHERE o.customer_id = c.id) AS total, \
             (SELECT MAX(o.total) - MIN(o.total) FROM ord o WHERE c.id = o.customer_id \
             AND o.total > 0) AS spread FROM cust c",
            "SELECT c.name FROM cust c WHERE NOT EXISTS (SELECT * FROM ord o \
             WHERE o.customer_id = c.id AND o.status = 'completed')",
            "SELECT c.id, EXISTS (SELECT o.id FROM ord o WHERE o.customer_id = c.id) AS has, \
             (SELECT COUNT(*) FROM cust) AS everyone FROM cust c",
            "SELECT * FROM cust c WHERE (SELECT COUNT(*) FROM ord o WHERE o.customer_id = c.id) \
             >= 4 OR c.id IN (SELECT customer_id FROM ord WHERE total = 0)",
            "SELECT c.*, (SELECT AVG(o.total) FROM ord o WHERE o.customer_id = c.id \
             AND o.total = c.ref) AS two FROM cust c",
            "SELECT c.id, (SELECT COUNT(*) FROM ord o WHERE o.total = c.ref) AS by_ref FROM cust c",
            "SELECT DISTINCT (SELECT COUNT(*) FROM ord o WHERE o.customer_id = c.id) AS n \
             FROM cust c ORDER BY n DESC LIMIT 3 OFFSET 1",
            "SELECT c.id, COALESCE((SELECT SUM(o.total) FROM ord o WHERE (o.customer_id = c.id \
             AND o.status <> 'open')), 0) + 1 AS more FROM cust c WHERE c.ref IS NOT NULL",
            "SELECT c.id, (SELECT COUNT(DISTINCT o.status) FROM ord o WHERE o.customer_id = c.id) \
             AS kinds, (SELECT GROUP_CONCAT(o.status) FROM ord o WHERE o.customer_id = c.id \
             AND o.total > 40) AS names FROM cust c",
            "SELECT c.id, (SELECT COUNT(*) FROM (SELECT * FROM ord WHERE total > 9) o \
             WHERE o.customer_id = c.id) AS n FROM cust c",
            "SELECT v.name, (SELECT MIN(o.total) FROM ord o WHERE o.customer_id = v.id) AS least \
             FROM active v WHERE EXISTS (SELECT 1 FROM pay p WHERE p.order_id = v.id)",
            "SELECT cust.id FROM cust WHERE (SELECT COUNT(*) FROM ord o \
             WHERE o.customer_id = cust.id) = 0 ORDER BY 1 DESC",
            // Texts are equal when they are the same.
            "SELECT c.id, (SELECT COUNT(*) FROM cust o WHERE o.name = c.name) AS n FROM cust c",
            "SELECT c.id, (SELECT COUNT(*) FROM ord o WHERE o.status = c.name) AS n FROM cust c",
            "SELECT c.id FROM cust c WHERE NOT EXISTS (SELECT 1 FROM active a \
             WHERE a.name = c.name AND a.id < 9)",
            // What is no aggregate gives a row or none.
            "SELECT c.id, (SELECT o.status FROM ord o WHERE o.customer_id = c.id \
             AND o.total = 49) AS status FROM cust c",
            "SELECT c.id, (SELECT o.name FROM cust o WHERE o.id = c.ref) AS name FROM cust c",
            // Where an EXISTS is a part of the WHERE and where it is not, for
            // rows that have NULL in what it reads.
            "SELECT c.id FROM cust c WHERE EXISTS (SELECT 1 FROM ord o WHERE o.total = c.ref)",
            "SELECT c.id FROM cust c WHERE NOT EXISTS (SELECT 1 FROM ord o WHERE o.total = c.ref)",
            "SELECT c.id FROM cust c WHERE NOT (EXISTS (SELECT 1 FROM ord o \
             WHERE o.total = c.ref) AND c.active = 1)",
            "SELECT c.id FROM cust c WHERE (NOT EXISTS (SELECT 1 FROM ord o \
             WHERE o.total = c.ref)) = (c.active = 1) OR c.id = 3",
            "SELECT c.id FROM cust c WHERE EXISTS (SELECT 1 FROM ord o WHERE o.total = c.ref \
             AND o.total < 0) OR NOT EXISTS (SELECT 1 FROM ord o WHERE o.total = c.ref \
             AND o.total < 0) AND c.id > 30",
            // Few rows are looked at, and only what they have is asked for.
            "SELECT c.id FROM cust c WHERE c.id = 7 AND EXISTS (SELECT 1 FROM ord o \
             WHERE o.customer_id = c.id AND o.total > 5)",
            "SELECT c.id FROM cust c WHERE NOT EXISTS (SELECT 1 FROM ord o \
             WHERE o.customer_id = c.id AND o.total > 5) AND id IN (39, 40)",
            "SELECT c.id FROM cust c WHERE c.id = 6 AND NOT EXISTS (SELECT 1 FROM ord o \
             WHERE o.customer_id = c.ref)",
            "SELECT c.id FROM cust c WHERE EXISTS (SELECT 1 FROM ord o \
             WHERE o.customer_id = c.id) AND c.id = 99",
            // What is of all the rows.
            "SELECT COUNT(*) FROM cust c WHERE EXISTS (SELECT 1 FROM ord o \
             WHERE o.customer_id = c.id AND o.total = c.ref)",
            "SELECT COUNT(*), MAX(c.id), SUM(c.ref) + 1 AS more FROM cust c \
             WHERE c.ref < (SELECT MAX(o.total) FROM ord o WHERE o.customer_id = c.id)",
            "SELECT COUNT(*) FROM active c WHERE (SELECT COUNT(*) FROM ord o \
             WHERE o.customer_id = c.id) > 3",
            "SELECT c.id FROM cust c WHERE (SELECT COUNT(*) FROM ord o \
             WHERE o.customer_id = c.id) > 3 ORDER BY c.name DESC, c.score LIMIT 5",
        ] {
            assert_eq!(same_both_ways(&db, sql), 0, "{sql}: was not run once");
        }
    }

    #[test]
    fn a_correlated_subquery_that_cannot_be_run_once_is_run_for_each_row() {
        let db = shop();
        for sql in [
            // An integer may be equal to a real, which it is not the same as.
            "SELECT c.id, (SELECT COUNT(*) FROM ord o WHERE o.customer_id = c.score) AS n \
             FROM cust c",
            // Nor are they said to be equal.
            "SELECT c.id, (SELECT COUNT(*) FROM ord o WHERE o.customer_id > c.id) AS n FROM cust c",
            "SELECT c.id, (SELECT COUNT(*) FROM ord o WHERE o.customer_id = c.id + 1) AS n \
             FROM cust c",
            "SELECT c.id FROM cust c WHERE EXISTS (SELECT 1 FROM ord o WHERE o.customer_id = c.id \
             OR o.total = c.ref)",
            "SELECT c.id FROM cust c WHERE c.id IN (SELECT o.customer_id FROM ord o \
             WHERE o.total > c.ref)",
            "SELECT c.id, (SELECT COUNT(*) FROM ord o WHERE o.customer_id = c.id LIMIT 1) AS n \
             FROM cust c",
            "SELECT c.id, (SELECT o.customer_id FROM ord o WHERE o.customer_id = c.id \
             GROUP BY o.customer_id) AS n FROM cust c",
            // What an EXISTS gives may fail, and does where there is a row.
            "SELECT c.id FROM cust c WHERE EXISTS (SELECT 1 / o.total FROM ord o \
             WHERE o.customer_id = c.id AND o.id < 3)",
            // It fails for one customer, as it does for each row.
            "SELECT c.id, (SELECT 100 / SUM(o.total) FROM ord o WHERE o.customer_id = c.id) AS n \
             FROM cust c",
            "SELECT c.id, (SELECT COUNT(*) + ABS(RANDOM()) * 0 FROM ord o \
             WHERE o.customer_id = c.id) AS n FROM cust c",
        ] {
            assert_eq!(same_both_ways(&db, sql), 40, "{sql}: was run once");
        }

        // One row is too many for the customers that have two, and only if
        // they are asked about: then only the orders of those are read.
        for (which, fails) in [("c.id < 9", true), ("c.id = 40", false)] {
            let sql = format!(
                "SELECT c.id, (SELECT o.status FROM ord o WHERE o.customer_id = c.id) AS status \
                 FROM (SELECT * FROM cust c WHERE {which}) c"
            );
            assert_eq!(same_both_ways(&db, &sql) > 0, fails, "{sql}");
            let (found, _) = correlated(&db, &sql, true);
            assert_eq!(found.is_err(), fails, "{sql}: {found:?}");
        }

        // The orders of customer 40 add up to nothing, which is divided by.
        let (failed, _) = correlated(
            &db,
            "SELECT c.id, (SELECT 100 / SUM(o.total) FROM ord o WHERE o.customer_id = c.id) AS n \
             FROM cust c",
            true,
        );
        assert!(failed.unwrap_err().contains("divides by zero"));
    }

    #[test]
    fn what_is_left_out_before_a_subquery_is_not_asked_of_it() {
        let db = shop();
        let many = "(SELECT o.status FROM ord o WHERE o.customer_id = c.id)";
        let found = |sql: &str| correlated(&db, sql, true).0;
        // Customers that have two orders are not the ones asked about.
        let few = format!("SELECT c.id, {many} AS status FROM cust c WHERE c.id = 40");
        assert_eq!(found(&few).unwrap().rows.len(), 1);
        // They are where what comes before it is not known to leave them out.
        for condition in [
            format!("{many} = 'new' AND c.id = 40"),
            format!("c.id / -1 = -40 AND {many} = 'new'"),
        ] {
            let sql = format!("SELECT c.id FROM cust c WHERE {condition}");
            let failed = found(&sql).unwrap_err();
            assert!(failed.contains("more than one row"), "{sql}: {failed}");
        }
        // The names are the same where no row is left.
        let sql =
            "SELECT c.id, c.ref AS r, (SELECT COUNT(*) FROM ord o WHERE o.customer_id = c.id) \
                   FROM cust c WHERE c.id ";
        let (none, some) = (format!("{sql} = 99"), format!("{sql} = 40"));
        let (none, some) = (found(&none).unwrap(), found(&some).unwrap());
        assert_eq!(none.columns, some.columns);
        assert!(none.rows.is_empty());
    }

    #[test]
    fn a_subquery_looked_up_by_a_few_keys_fails_for_the_rows_that_it_is_written_for() {
        let db = shop();
        for outer in [
            "c.id < 5",
            "c.id > 38",
            "c.id IN (3, 40)",
            "c.ref IS NULL",
            "true",
        ] {
            for inner in [
                "o.customer_id = c.id AND 10 / o.total > 0",
                "10 / o.total > 0 AND o.customer_id = c.id",
                "o.customer_id = c.ref AND 10 / o.total > 0",
                "10 / o.total > 0 AND c.ref = o.customer_id",
                "o.customer_id = c.id AND o.id = c.ref AND 10 / o.total > 0",
                "o.customer_id = c.id AND o.status <> 'new'",
            ] {
                for sql in [
                    format!(
                        "SELECT c.id, (SELECT COUNT(*) FROM ord o WHERE {inner}) AS n FROM cust c \
                         WHERE {outer}"
                    ),
                    format!(
                        "SELECT c.id FROM cust c WHERE {outer} \
                         AND EXISTS (SELECT 1 FROM ord o WHERE {inner})"
                    ),
                ] {
                    same_both_ways(&db, &sql);
                }
            }
        }
    }

    #[test]
    fn an_aggregate_is_never_of_one_row_at_a_time() {
        let db = shop();
        let one = |sql: &str| correlated(&db, sql, true).0.map(|found| found.rows);
        let counted =
            "SELECT SUM((SELECT COUNT(*) FROM ord o WHERE o.customer_id = c.id)) FROM cust c";
        let orders = "SELECT COUNT(*) FROM ord WHERE customer_id BETWEEN 1 AND 40";
        assert_eq!(one(counted), one(orders));

        let of_each =
            "SELECT SUM((SELECT COUNT(*) FROM ord o WHERE o.customer_id > c.id)) FROM cust c";
        let refused = one(of_each).unwrap_err();
        assert!(
            refused.contains("beside or inside an aggregate"),
            "{refused}"
        );

        let nobody = "SELECT COUNT(*), MAX(id) FROM cust c WHERE c.id > 100 \
                      AND EXISTS (SELECT 1 FROM ord o WHERE o.customer_id > c.id)";
        assert_eq!(one(nobody).unwrap(), [[Some(DataType::Integer(0)), None]]);
    }

    #[test]
    fn a_recursive_with_that_does_not_end_is_an_error_and_not_fewer_rows() {
        for endless in [
            "WITH RECURSIVE a(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM a) SELECT COUNT(*) FROM a",
            // The same rows again and again, which UNION ALL keeps.
            "WITH a(n) AS (SELECT 1 UNION ALL SELECT n FROM a) SELECT COUNT(*) FROM a",
            // A step with a subquery is read again each time.
            "WITH a(n) AS (SELECT 1 UNION ALL SELECT n + (SELECT 1) FROM a) SELECT COUNT(*) FROM a",
        ] {
            let error = run(endless, 50).unwrap_err().to_string();
            assert!(
                error.contains("Recursive WITH 'a' did not end after 50 steps"),
                "{endless}: {error}"
            );
        }

        // The step that finds nothing more is the fiftieth.
        let ended = "WITH RECURSIVE a(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM a WHERE n < 50) \
                     SELECT COUNT(*), MAX(n) FROM a";
        let fifty = Some(DataType::Integer(50));
        assert_eq!(run(ended, 50).unwrap().rows, [[fifty.clone(), fifty]]);
        assert!(run(ended, 49).is_err());

        // UNION leaves out what it has, so the same rows end it.
        let repeated = "WITH a(n) AS (SELECT 1 UNION SELECT n FROM a) SELECT COUNT(*) FROM a";
        assert_eq!(
            run(repeated, 50).unwrap().rows,
            [[Some(DataType::Integer(1))]]
        );
        // And a LIMIT ends what has no end of its own.
        let limited = "WITH a(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM a LIMIT 7) \
                       SELECT COUNT(*) FROM a";
        assert_eq!(
            run(limited, 50).unwrap().rows,
            [[Some(DataType::Integer(7))]]
        );
    }
}
