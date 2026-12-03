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
    cmp::Ordering,
    collections::{HashMap, HashSet},
};

use sqlparser::ast::{
    self, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, JoinConstraint, JoinOperator,
    ObjectName, Query, SelectItem as AstSelectItem, SetExpr, SetOperator, SetQuantifier, Statement,
    TableAlias, TableFactor, Value, WindowFrame, WindowFrameBound, WindowFrameUnits, WindowSpec,
    WindowType,
};

use crate::core::{
    db::FerrousDB,
    error_handling::FerrousDBError,
    parser::limits,
    query::{ResultSet, Select},
    row::{DataType, Real},
    table::{ColumnSchema, Table},
};

const MAX_RECURSIVE_DEPTH: usize = 10_000;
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

fn set_expr_is_advanced(body: &SetExpr) -> bool {
    match body {
        SetExpr::SetOperation { .. } | SetExpr::Query(_) => true,
        SetExpr::Select(sel) => {
            for twj in &sel.from {
                if matches!(twj.relation, TableFactor::Derived { .. }) {
                    return true;
                }
                for j in &twj.joins {
                    if matches!(j.relation, TableFactor::Derived { .. }) {
                        return true;
                    }
                    if matches!(
                        j.join_operator,
                        JoinOperator::RightOuter(_) | JoinOperator::FullOuter(_)
                    ) {
                        return true;
                    }
                }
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

fn expr_has_advanced(expr: &Expr) -> bool {
    match expr {
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
        Expr::Function(f) => {
            if f.over.is_some() {
                return true;
            }
            if let FunctionArguments::List(list) = &f.args {
                for arg in &list.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                    | FunctionArg::Named {
                        arg: FunctionArgExpr::Expr(e),
                        ..
                    } = arg
                    {
                        if expr_has_advanced(e) {
                            return true;
                        }
                    }
                }
            }
            false
        }
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom(left, right)
        | Expr::IsNotDistinctFrom(left, right) => {
            expr_has_advanced(left) || expr_has_advanced(right)
        }
        Expr::UnaryOp { expr: e, .. }
        | Expr::Nested(e)
        | Expr::Cast { expr: e, .. }
        | Expr::IsNull(e)
        | Expr::IsNotNull(e)
        | Expr::IsTrue(e)
        | Expr::IsNotTrue(e)
        | Expr::IsFalse(e)
        | Expr::IsNotFalse(e) => expr_has_advanced(e),
        Expr::Between {
            expr, low, high, ..
        } => expr_has_advanced(expr) || expr_has_advanced(low) || expr_has_advanced(high),
        Expr::InList { expr, list, .. } => {
            expr_has_advanced(expr) || list.iter().any(expr_has_advanced)
        }
        Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            operand.as_deref().is_some_and(expr_has_advanced)
                || conditions.iter().any(expr_has_advanced)
                || results.iter().any(expr_has_advanced)
                || else_result.as_deref().is_some_and(expr_has_advanced)
        }
        Expr::Like { expr, pattern, .. } | Expr::ILike { expr, pattern, .. } => {
            expr_has_advanced(expr) || expr_has_advanced(pattern)
        }
        _ => false,
    }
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
        for cte in &with.cte_tables {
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
                for item in &sel.projection {
                    match item {
                        AstSelectItem::UnnamedExpr(e)
                        | AstSelectItem::ExprWithAlias { expr: e, .. } => {
                            validate_expr_windows(e)?;
                        }
                        _ => {}
                    }
                }
                for twj in &sel.from {
                    validate_table_factor(&twj.relation, depth)?;
                    for j in &twj.joins {
                        validate_table_factor(&j.relation, depth)?;
                    }
                }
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
            _ => {
                return Err(FerrousDBError::ParseError(
                    "Unsupported query body".to_string(),
                ));
            }
        }
    }
    Ok(())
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

/// Executes an advanced SQL query string against an in-memory [`FerrousDB`] snapshot.
pub(crate) fn execute_advanced_sql(db: &FerrousDB, sql: &str) -> Result<ResultSet, FerrousDBError> {
    #[cfg(not(target_arch = "wasm32"))]
    if sql.len() > 128 {
        return std::thread::scope(|s| {
            std::thread::Builder::new()
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(s, || execute_advanced_sql_inner(db, sql))
                .map_err(FerrousDBError::IoError)?
                .join()
                .unwrap_or_else(|_| {
                    Err(FerrousDBError::Evaluation(
                        "Advanced query evaluation aborted".to_string(),
                    ))
                })
        });
    }
    execute_advanced_sql_inner(db, sql)
}

/// Rewrites bound parameter tokens (`TripleSingleQuotedString` and synthetic
/// `Placeholder` values for `NULL`/`TRUE`/`FALSE`) into standard SQL AST values
/// so stringifying an advanced query never emits unescaped triple quotes or
/// breaks out of string literals.
pub(crate) fn normalize_bound_values_in_query(query: &mut Query) {
    if let Some(with) = &mut query.with {
        for cte in &mut with.cte_tables {
            normalize_bound_values_in_query(&mut cte.query);
        }
    }
    normalize_bound_values_in_set_expr(&mut query.body);
    if let Some(order_by) = &mut query.order_by {
        for ob in &mut order_by.exprs {
            normalize_bound_values_in_expr(&mut ob.expr);
        }
    }
    if let Some(limit) = &mut query.limit {
        normalize_bound_values_in_expr(limit);
    }
    if let Some(offset) = &mut query.offset {
        normalize_bound_values_in_expr(&mut offset.value);
    }
}

fn normalize_bound_values_in_set_expr(body: &mut SetExpr) {
    match body {
        SetExpr::Select(sel) => {
            for item in &mut sel.projection {
                match item {
                    AstSelectItem::UnnamedExpr(e)
                    | AstSelectItem::ExprWithAlias { expr: e, .. } => {
                        normalize_bound_values_in_expr(e);
                    }
                    _ => {}
                }
            }
            for twj in &mut sel.from {
                normalize_bound_values_in_table_factor(&mut twj.relation);
                for j in &mut twj.joins {
                    normalize_bound_values_in_table_factor(&mut j.relation);
                    match &mut j.join_operator {
                        JoinOperator::Inner(JoinConstraint::On(e))
                        | JoinOperator::LeftOuter(JoinConstraint::On(e))
                        | JoinOperator::RightOuter(JoinConstraint::On(e))
                        | JoinOperator::FullOuter(JoinConstraint::On(e)) => {
                            normalize_bound_values_in_expr(e);
                        }
                        _ => {}
                    }
                }
            }
            if let Some(w) = &mut sel.selection {
                normalize_bound_values_in_expr(w);
            }
            if let ast::GroupByExpr::Expressions(exprs, _) = &mut sel.group_by {
                for e in exprs {
                    normalize_bound_values_in_expr(e);
                }
            }
            if let Some(h) = &mut sel.having {
                normalize_bound_values_in_expr(h);
            }
            if let Some(q) = &mut sel.qualify {
                normalize_bound_values_in_expr(q);
            }
        }
        SetExpr::Query(q) => normalize_bound_values_in_query(q),
        SetExpr::SetOperation { left, right, .. } => {
            normalize_bound_values_in_set_expr(left);
            normalize_bound_values_in_set_expr(right);
        }
        SetExpr::Values(vals) => {
            for row in &mut vals.rows {
                for e in row {
                    normalize_bound_values_in_expr(e);
                }
            }
        }
        _ => {}
    }
}

fn normalize_bound_values_in_table_factor(tf: &mut TableFactor) {
    match tf {
        TableFactor::Derived { subquery, .. } => normalize_bound_values_in_query(subquery),
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => {
            normalize_bound_values_in_table_factor(&mut table_with_joins.relation);
            for j in &mut table_with_joins.joins {
                normalize_bound_values_in_table_factor(&mut j.relation);
                match &mut j.join_operator {
                    JoinOperator::Inner(JoinConstraint::On(e))
                    | JoinOperator::LeftOuter(JoinConstraint::On(e))
                    | JoinOperator::RightOuter(JoinConstraint::On(e))
                    | JoinOperator::FullOuter(JoinConstraint::On(e)) => {
                        normalize_bound_values_in_expr(e);
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn normalize_bound_values_in_expr(expr: &mut Expr) {
    match expr {
        Expr::Value(val) => match val {
            Value::TripleSingleQuotedString(s) => {
                let text = std::mem::take(s);
                *val = Value::SingleQuotedString(text);
            }
            Value::Placeholder(name) => match name.as_str() {
                "NULL" => *val = Value::Null,
                "TRUE" => *val = Value::Boolean(true),
                "FALSE" => *val = Value::Boolean(false),
                _ => {}
            },
            _ => {}
        },
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom(left, right)
        | Expr::IsNotDistinctFrom(left, right) => {
            normalize_bound_values_in_expr(left);
            normalize_bound_values_in_expr(right);
        }
        Expr::UnaryOp { expr: e, .. }
        | Expr::Nested(e)
        | Expr::Cast { expr: e, .. }
        | Expr::IsNull(e)
        | Expr::IsNotNull(e)
        | Expr::IsTrue(e)
        | Expr::IsNotTrue(e)
        | Expr::IsFalse(e)
        | Expr::IsNotFalse(e)
        | Expr::Collate { expr: e, .. }
        | Expr::Extract { expr: e, .. }
        | Expr::JsonAccess { value: e, .. } => normalize_bound_values_in_expr(e),
        Expr::Between {
            expr: e, low, high, ..
        } => {
            normalize_bound_values_in_expr(e);
            normalize_bound_values_in_expr(low);
            normalize_bound_values_in_expr(high);
        }
        Expr::InList { expr: e, list, .. } => {
            normalize_bound_values_in_expr(e);
            for item in list {
                normalize_bound_values_in_expr(item);
            }
        }
        Expr::InSubquery {
            expr: e, subquery, ..
        } => {
            normalize_bound_values_in_expr(e);
            normalize_bound_values_in_query(subquery);
        }
        Expr::Subquery(q) | Expr::Exists { subquery: q, .. } => {
            normalize_bound_values_in_query(q);
        }
        Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            if let Some(op) = operand {
                normalize_bound_values_in_expr(op);
            }
            for c in conditions {
                normalize_bound_values_in_expr(c);
            }
            for r in results {
                normalize_bound_values_in_expr(r);
            }
            if let Some(er) = else_result {
                normalize_bound_values_in_expr(er);
            }
        }
        Expr::Like {
            expr: e, pattern, ..
        }
        | Expr::ILike {
            expr: e, pattern, ..
        }
        | Expr::SimilarTo {
            expr: e, pattern, ..
        } => {
            normalize_bound_values_in_expr(e);
            normalize_bound_values_in_expr(pattern);
        }
        Expr::Function(f) => {
            if let FunctionArguments::List(list) = &mut f.args {
                for arg in &mut list.args {
                    match arg {
                        FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                        | FunctionArg::Named {
                            arg: FunctionArgExpr::Expr(e),
                            ..
                        } => normalize_bound_values_in_expr(e),
                        _ => {}
                    }
                }
            }
            if let Some(filter) = &mut f.filter {
                normalize_bound_values_in_expr(filter);
            }
            if let Some(WindowType::WindowSpec(spec)) = &mut f.over {
                for p in &mut spec.partition_by {
                    normalize_bound_values_in_expr(p);
                }
                for ob in &mut spec.order_by {
                    normalize_bound_values_in_expr(&mut ob.expr);
                }
                if let Some(frame) = &mut spec.window_frame {
                    if let WindowFrameBound::Preceding(Some(e))
                    | WindowFrameBound::Following(Some(e)) = &mut frame.start_bound
                    {
                        normalize_bound_values_in_expr(e);
                    }
                    if let Some(
                        WindowFrameBound::Preceding(Some(e)) | WindowFrameBound::Following(Some(e)),
                    ) = &mut frame.end_bound
                    {
                        normalize_bound_values_in_expr(e);
                    }
                }
            }
        }
        Expr::Trim {
            expr: e,
            trim_what,
            trim_characters,
            ..
        } => {
            normalize_bound_values_in_expr(e);
            if let Some(w) = trim_what {
                normalize_bound_values_in_expr(w);
            }
            if let Some(chars) = trim_characters {
                for c in chars {
                    normalize_bound_values_in_expr(c);
                }
            }
        }
        Expr::Substring {
            expr: e,
            substring_from,
            substring_for,
            ..
        } => {
            normalize_bound_values_in_expr(e);
            if let Some(from) = substring_from {
                normalize_bound_values_in_expr(from);
            }
            if let Some(for_) = substring_for {
                normalize_bound_values_in_expr(for_);
            }
        }
        Expr::Position { expr: e, r#in } => {
            normalize_bound_values_in_expr(e);
            normalize_bound_values_in_expr(r#in);
        }
        Expr::Tuple(items) => {
            for item in items {
                normalize_bound_values_in_expr(item);
            }
        }
        _ => {}
    }
}

fn execute_advanced_sql_inner(db: &FerrousDB, sql: &str) -> Result<ResultSet, FerrousDBError> {
    let mut stmts = limits::parse_within_limits(sql, |parser| {
        parser
            .parse_statements()
            .map_err(|e| FerrousDBError::ParseError(e.to_string()))
    })?;
    let [Statement::Query(query)] = stmts.as_mut_slice() else {
        return Err(FerrousDBError::ParseError(
            "Expected a single SELECT query".to_string(),
        ));
    };
    normalize_bound_values_in_query(query);
    validate_query(query)?;
    let mut ctx = EvalCtx {
        db: db.clone(),
        temp_seq: 0,
        depth: 0,
    };
    ctx.eval_query(query)
}

struct EvalCtx {
    db: FerrousDB,
    temp_seq: usize,
    depth: usize,
}

impl EvalCtx {
    fn next_temp_name(&mut self, prefix: &str) -> String {
        self.temp_seq += 1;
        format!("__ferrous_{prefix}_{}", self.temp_seq)
    }

    fn insert_temp_table(
        &mut self,
        name: &str,
        rs: &ResultSet,
        col_aliases: Option<&[String]>,
    ) -> Result<(), FerrousDBError> {
        let cols: Vec<String> = match col_aliases {
            Some(aliases) if !aliases.is_empty() => {
                if aliases.len() != rs.columns.len() {
                    return Err(FerrousDBError::ParseError(format!(
                        "CTE '{name}' specifies {} column(s), but query returns {}",
                        aliases.len(),
                        rs.columns.len()
                    )));
                }
                aliases.to_vec()
            }
            _ => rs.columns.clone(),
        };
        let schema: Vec<ColumnSchema> = cols
            .iter()
            .enumerate()
            .map(|(i, cname)| {
                let dtype = infer_col_type(&rs.rows, i);
                ColumnSchema::new(cname.clone(), dtype.to_string())
            })
            .collect();
        let mut table = Table::new(name.to_string(), schema);
        for row_vals in &rs.rows {
            table.add_row(row_vals.clone())?;
        }
        self.db.tables.insert(name.to_string(), table);
        Ok(())
    }

    fn eval_query(&mut self, query: &Query) -> Result<ResultSet, FerrousDBError> {
        if self.depth > MAX_QUERY_DEPTH {
            return Err(FerrousDBError::ParseError(
                "Query nesting depth limit exceeded".to_string(),
            ));
        }
        self.depth += 1;
        let res = self.eval_query_inner(query);
        self.depth -= 1;
        res
    }

    fn eval_query_inner(&mut self, query: &Query) -> Result<ResultSet, FerrousDBError> {
        // Save shadowed tables if a CTE overrides an existing table name.
        let mut saved_tables: Vec<(String, Option<Table>)> = Vec::new();
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                let name = cte.alias.name.value.clone();
                let aliases: Vec<String> =
                    cte.alias.columns.iter().map(|c| c.value.clone()).collect();
                let prev = self.db.tables.get(&name).cloned();
                saved_tables.push((name.clone(), prev));

                let rs = if with.recursive {
                    self.eval_recursive_cte(&name, &aliases, &cte.query)?
                } else {
                    self.eval_query(&cte.query)?
                };
                self.insert_temp_table(&name, &rs, Some(&aliases))?;
            }
        }

        let mut base = match query.body.as_ref() {
            SetExpr::SetOperation { .. } => self.eval_set_operation_chain(&query.body)?,
            SetExpr::Query(inner) => self.eval_query(inner)?,
            SetExpr::Select(sel) => self.eval_select_block(sel, query)?,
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

        // Restore any CTE-shadowed tables.
        for (name, prev) in saved_tables.into_iter().rev() {
            match prev {
                Some(t) => {
                    self.db.tables.insert(name, t);
                }
                None => {
                    self.db.tables.remove(&name);
                }
            }
        }

        Ok(base)
    }

    /// Evaluates an arbitrarily long left-associative chain of set operations
    /// (`UNION`, `INTERSECT`, `EXCEPT`) iteratively in $O(1)$ stack frames.
    fn eval_set_operation_chain(&mut self, root: &SetExpr) -> Result<ResultSet, FerrousDBError> {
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
            acc = combine_set_op(op, quantifier, acc, rrs)?;
        }
        Ok(acc)
    }

    fn eval_set_expr(&mut self, expr: &SetExpr) -> Result<ResultSet, FerrousDBError> {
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

    fn eval_recursive_cte(
        &mut self,
        name: &str,
        aliases: &[String],
        cte_query: &Query,
    ) -> Result<ResultSet, FerrousDBError> {
        let SetExpr::SetOperation {
            op: SetOperator::Union,
            set_quantifier,
            left,
            right,
        } = cte_query.body.as_ref()
        else {
            // Non-recursive query inside a WITH RECURSIVE block.
            return self.eval_query(cte_query);
        };
        let union_all = matches!(set_quantifier, SetQuantifier::All);
        let anchor = self.eval_set_expr(left)?;
        let cols = if !aliases.is_empty() {
            aliases.to_vec()
        } else {
            anchor.columns.clone()
        };
        let mut accumulated = anchor.rows.clone();
        let mut seen: HashSet<Vec<Option<DataType>>> = if union_all {
            HashSet::new()
        } else {
            accumulated.iter().cloned().collect()
        };
        let mut working = anchor.rows;

        for _ in 0..MAX_RECURSIVE_DEPTH {
            if working.is_empty() {
                break;
            }
            let work_rs = ResultSet {
                columns: cols.clone(),
                rows: working,
            };
            self.insert_temp_table(name, &work_rs, Some(aliases))?;
            let next_rs = self.eval_set_expr(right)?;
            if next_rs.columns.len() != cols.len() {
                return Err(FerrousDBError::ParseError(format!(
                    "Recursive CTE '{name}' column count mismatch: {} vs {}",
                    cols.len(),
                    next_rs.columns.len()
                )));
            }
            let mut next_working = Vec::new();
            for row in next_rs.rows {
                if union_all || seen.insert(row.clone()) {
                    accumulated.push(row.clone());
                    next_working.push(row);
                }
            }
            working = next_working;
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
        Ok(out)
    }

    fn eval_select_block(
        &mut self,
        sel: &ast::Select,
        outer_query: &Query,
    ) -> Result<ResultSet, FerrousDBError> {
        let mut sel = sel.clone();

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
            return self.eval_correlated_select(&sel, outer_query);
        }

        // 2. Rewrite uncorrelated subqueries (`EXISTS`, `IN (SELECT ...)`, scalar `(SELECT ...)`)
        //    in WHERE, HAVING, and projection.
        if let Some(w) = &mut sel.selection {
            self.rewrite_subqueries_in_expr(w)?;
        }
        if let Some(h) = &mut sel.having {
            self.rewrite_subqueries_in_expr(h)?;
        }
        for item in &mut sel.projection {
            match item {
                AstSelectItem::UnnamedExpr(e) | AstSelectItem::ExprWithAlias { expr: e, .. } => {
                    self.rewrite_subqueries_in_expr(e)?;
                }
                _ => {}
            }
        }

        // 3. Handle RIGHT JOIN / FULL OUTER JOIN by materializing the joined relation
        //    into a temporary table and running the rest of the SELECT on top!
        let mut outer_order_by = outer_query.order_by.clone();
        if has_right_or_full_join(&sel) {
            self.materialize_right_or_full_joins(&mut sel, &mut outer_order_by)?;
        }

        // 4. Handle Window Functions (`OVER (...)`) if present in projection!
        if has_window_functions(&sel) {
            let mut win_outer = outer_query.clone();
            win_outer.order_by = outer_order_by;
            return self.eval_window_select(&sel, &win_outer);
        }

        // 5. Lower to standard `Select` and execute against `self.db`!
        let plain_q = Query {
            with: None,
            body: Box::new(SetExpr::Select(Box::new(sel))),
            order_by: outer_order_by,
            limit: outer_query.limit.clone(),
            limit_by: Vec::new(),
            offset: outer_query.offset.clone(),
            fetch: None,
            locks: Vec::new(),
            for_clause: None,
            settings: None,
            format_clause: None,
        };
        let parsed = Select::from_ast(&plain_q)?;
        self.db.select(&parsed)
    }

    fn rewrite_table_factor(&mut self, tf: &mut TableFactor) -> Result<(), FerrousDBError> {
        if let TableFactor::Derived {
            subquery, alias, ..
        } = tf
        {
            let rs = self.eval_query(subquery)?;
            let temp = self.next_temp_name("subq");
            let col_aliases: Vec<String> = alias
                .as_ref()
                .map(|a| a.columns.iter().map(|c| c.value.clone()).collect())
                .unwrap_or_default();
            self.insert_temp_table(&temp, &rs, Some(&col_aliases))?;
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

    fn rewrite_subqueries_in_expr(&mut self, expr: &mut Expr) -> Result<(), FerrousDBError> {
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
                self.rewrite_subqueries_in_expr(lhs)?;
                let rs = self.eval_query(subquery)?;
                if rs.columns.len() != 1 {
                    return Err(FerrousDBError::ParseError(
                        "IN subquery must return exactly 1 column".to_string(),
                    ));
                }
                if rs.rows.is_empty() {
                    // SQL: `x IN ()` is FALSE; `x NOT IN ()` is TRUE.
                    *expr = Expr::Value(Value::Boolean(*negated));
                } else {
                    let list: Vec<Expr> = rs
                        .rows
                        .into_iter()
                        .map(|mut r| datum_to_ast_expr(r.pop().flatten()))
                        .collect();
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
                let val = rs
                    .rows
                    .into_iter()
                    .next()
                    .and_then(|mut r| r.pop())
                    .flatten();
                *expr = datum_to_ast_expr(val);
            }
            Expr::BinaryOp { left, right, .. }
            | Expr::IsDistinctFrom(left, right)
            | Expr::IsNotDistinctFrom(left, right) => {
                self.rewrite_subqueries_in_expr(left)?;
                self.rewrite_subqueries_in_expr(right)?;
            }
            Expr::UnaryOp { expr: e, .. }
            | Expr::Nested(e)
            | Expr::Cast { expr: e, .. }
            | Expr::IsNull(e)
            | Expr::IsNotNull(e)
            | Expr::IsTrue(e)
            | Expr::IsNotTrue(e)
            | Expr::IsFalse(e)
            | Expr::IsNotFalse(e) => {
                self.rewrite_subqueries_in_expr(e)?;
            }
            Expr::Between {
                expr: e, low, high, ..
            } => {
                self.rewrite_subqueries_in_expr(e)?;
                self.rewrite_subqueries_in_expr(low)?;
                self.rewrite_subqueries_in_expr(high)?;
            }
            Expr::InList { expr: e, list, .. } => {
                self.rewrite_subqueries_in_expr(e)?;
                for item in list {
                    self.rewrite_subqueries_in_expr(item)?;
                }
            }
            Expr::Case {
                operand,
                conditions,
                results,
                else_result,
            } => {
                if let Some(op) = operand {
                    self.rewrite_subqueries_in_expr(op)?;
                }
                for c in conditions {
                    self.rewrite_subqueries_in_expr(c)?;
                }
                for r in results {
                    self.rewrite_subqueries_in_expr(r)?;
                }
                if let Some(el) = else_result {
                    self.rewrite_subqueries_in_expr(el)?;
                }
            }
            Expr::Function(f) => {
                if let FunctionArguments::List(list) = &mut f.args {
                    for arg in &mut list.args {
                        if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                        | FunctionArg::Named {
                            arg: FunctionArgExpr::Expr(e),
                            ..
                        } = arg
                        {
                            self.rewrite_subqueries_in_expr(e)?;
                        }
                    }
                }
            }
            Expr::Like {
                expr: e, pattern, ..
            }
            | Expr::ILike {
                expr: e, pattern, ..
            } => {
                self.rewrite_subqueries_in_expr(e)?;
                self.rewrite_subqueries_in_expr(pattern)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Materializes `A RIGHT JOIN B ON cond` and `A FULL OUTER JOIN B ON cond`
    /// into a temporary flat table while preserving column qualification.
    fn materialize_right_or_full_joins(
        &mut self,
        sel: &mut ast::Select,
        outer_order_by: &mut Option<ast::OrderBy>,
    ) -> Result<(), FerrousDBError> {
        if sel.from.len() != 1 {
            return Err(FerrousDBError::ParseError(
                "RIGHT/FULL JOIN requires a single FROM chain".to_string(),
            ));
        }
        let twj = sel.from.remove(0);
        let (mut cur_table, cur_qual) = self.table_factor_to_table(&twj.relation)?;
        // Track `(qualifier, col_name) -> flat_col_name` for rewriting qualified references.
        let mut qual_map: Vec<(String, String, String)> = cur_table
            .schema
            .iter()
            .map(|c| (cur_qual.clone(), c.name.clone(), c.name.clone()))
            .collect();

        for join in twj.joins {
            let (right_table, right_qual) = self.table_factor_to_table(&join.relation)?;
            let left_len = cur_table.schema.len();
            let right_len = right_table.schema.len();

            // Build unique flat column names for the combined table.
            let mut combined_schema = Vec::with_capacity(left_len + right_len);
            let mut used_names: HashSet<String> = HashSet::new();
            let mut new_qual_map = Vec::with_capacity(left_len + right_len);

            for (i, (q, orig, _)) in qual_map.iter().enumerate() {
                let mut flat = orig.clone();
                if !used_names.insert(flat.clone()) {
                    flat = format!("{q}__{orig}");
                    while !used_names.insert(flat.clone()) {
                        flat.push('_');
                    }
                }
                let mut col = cur_table.schema[i].clone();
                col.name = flat.clone();
                col.constraints.clear();
                combined_schema.push(col);
                new_qual_map.push((q.clone(), orig.clone(), flat));
            }
            for col_in in &right_table.schema {
                let orig = col_in.name.clone();
                let mut flat = orig.clone();
                if !used_names.insert(flat.clone()) {
                    flat = format!("{right_qual}__{orig}");
                    while !used_names.insert(flat.clone()) {
                        flat.push('_');
                    }
                }
                let mut col = col_in.clone();
                col.name = flat.clone();
                col.constraints.clear();
                combined_schema.push(col);
                new_qual_map.push((right_qual.clone(), orig, flat));
            }

            // Prepare temp pair-evaluation table for ON condition.
            let on_expr = match &join.join_operator {
                JoinOperator::Inner(JoinConstraint::On(e))
                | JoinOperator::LeftOuter(JoinConstraint::On(e))
                | JoinOperator::RightOuter(JoinConstraint::On(e))
                | JoinOperator::FullOuter(JoinConstraint::On(e)) => Some(e.clone()),
                JoinOperator::CrossJoin => None,
                _ => {
                    return Err(FerrousDBError::ParseError(
                        "RIGHT/FULL JOIN requires an ON condition".to_string(),
                    ));
                }
            };
            let is_left = matches!(
                join.join_operator,
                JoinOperator::LeftOuter(_) | JoinOperator::FullOuter(_)
            );
            let is_right = matches!(
                join.join_operator,
                JoinOperator::RightOuter(_) | JoinOperator::FullOuter(_)
            );

            let eval_tbl_name = self.next_temp_name("join_eval");
            let mut eval_tbl = Table::new(eval_tbl_name.clone(), combined_schema.clone());
            let mut rewritten_on = on_expr.clone();
            if let Some(e) = &mut rewritten_on {
                rewrite_qualified_cols(e, &new_qual_map);
            }
            let cond_opt = match &rewritten_on {
                Some(e) => Some(crate::core::condition::Condition::parse(
                    &eval_tbl,
                    &e.to_string(),
                )?),
                None => None,
            };

            let mut right_matched = vec![false; right_table.rows.len()];
            for lrow in &cur_table.rows {
                let mut lmatched = false;
                for (ri, rrow) in right_table.rows.iter().enumerate() {
                    let mut vals = Vec::with_capacity(left_len + right_len);
                    vals.extend_from_slice(&lrow.values);
                    vals.extend_from_slice(&rrow.values);
                    let probe = crate::core::row::Row {
                        id: 0,
                        values: vals,
                    };
                    let ok = match &cond_opt {
                        Some(c) => c.matches(&probe)?,
                        None => true,
                    };
                    if ok {
                        lmatched = true;
                        right_matched[ri] = true;
                        eval_tbl.add_row(probe.values)?;
                    }
                }
                if is_left && !lmatched {
                    let mut vals = Vec::with_capacity(left_len + right_len);
                    vals.extend_from_slice(&lrow.values);
                    vals.resize(left_len + right_len, None);
                    eval_tbl.add_row(vals)?;
                }
            }
            if is_right {
                for (ri, rrow) in right_table.rows.iter().enumerate() {
                    if !right_matched[ri] {
                        let mut vals = vec![None; left_len];
                        vals.extend_from_slice(&rrow.values);
                        eval_tbl.add_row(vals)?;
                    }
                }
            }

            cur_table = eval_tbl;
            qual_map = new_qual_map;
        }

        let final_name = self.next_temp_name("joined");
        cur_table.name = final_name.clone();
        self.db.tables.insert(final_name.clone(), cur_table);

        // Rewrite qualified references in projection, WHERE, GROUP BY, HAVING, ORDER BY.
        for item in &mut sel.projection {
            match item {
                AstSelectItem::UnnamedExpr(e) | AstSelectItem::ExprWithAlias { expr: e, .. } => {
                    rewrite_qualified_cols(e, &qual_map);
                }
                _ => {}
            }
        }
        if let Some(w) = &mut sel.selection {
            rewrite_qualified_cols(w, &qual_map);
        }
        if let ast::GroupByExpr::Expressions(exprs, _) = &mut sel.group_by {
            for e in exprs {
                rewrite_qualified_cols(e, &qual_map);
            }
        }
        if let Some(h) = &mut sel.having {
            rewrite_qualified_cols(h, &qual_map);
        }
        if let Some(ob) = outer_order_by {
            for o in &mut ob.exprs {
                rewrite_qualified_cols(&mut o.expr, &qual_map);
            }
        }

        sel.from = vec![ast::TableWithJoins {
            relation: TableFactor::Table {
                name: ObjectName(vec![ast::Ident::new(final_name)]),
                alias: None,
                args: None,
                with_hints: Vec::new(),
                version: None,
                with_ordinality: false,
                partitions: Vec::new(),
            },
            joins: Vec::new(),
        }];
        Ok(())
    }

    fn table_factor_to_table(&self, tf: &TableFactor) -> Result<(Table, String), FerrousDBError> {
        let TableFactor::Table { name, alias, .. } = tf else {
            return Err(FerrousDBError::ParseError(
                "Unsupported table factor in join".to_string(),
            ));
        };
        let tname = crate::core::names::plain(name, "a table")?;
        let qual = alias
            .as_ref()
            .map(|a| a.name.value.clone())
            .unwrap_or_else(|| tname.clone());
        if let Some(t) = self.db.tables.get(&tname) {
            Ok((t.clone(), qual))
        } else if self.db.views.contains_key(&tname) {
            Ok((self.db.view_table(&tname)?, qual))
        } else {
            Err(FerrousDBError::TableNotFound(tname))
        }
    }

    /// Evaluates a `SELECT` containing one or more window functions (`OVER (...)`).
    fn eval_window_select(
        &mut self,
        sel: &ast::Select,
        outer_query: &Query,
    ) -> Result<ResultSet, FerrousDBError> {
        // Build a base SELECT that evaluates every non-window projection item AND
        // every expression referenced inside window PARTITION BY / ORDER BY / args!
        let mut base_items: Vec<AstSelectItem> = Vec::new();
        let mut plan_cols: Vec<WindowColPlan> = Vec::new();

        for (idx, item) in sel.projection.iter().enumerate() {
            match item {
                AstSelectItem::Wildcard(_) => {
                    base_items.push(item.clone());
                    plan_cols.push(WindowColPlan::Wildcard);
                }
                AstSelectItem::UnnamedExpr(e) => {
                    let out_name = e.to_string();
                    if let Some(spec) = extract_window_func(e)? {
                        let wplan = register_window_exprs(spec, &mut base_items);
                        plan_cols.push(WindowColPlan::Window {
                            alias: out_name,
                            spec: wplan,
                        });
                    } else {
                        let base_idx = base_items.len();
                        base_items.push(AstSelectItem::ExprWithAlias {
                            expr: e.clone(),
                            alias: ast::Ident::new(format!("__wbase_{idx}")),
                        });
                        plan_cols.push(WindowColPlan::BaseCol {
                            alias: out_name,
                            base_idx,
                        });
                    }
                }
                AstSelectItem::ExprWithAlias { expr: e, alias } => {
                    let out_name = alias.value.clone();
                    if let Some(spec) = extract_window_func(e)? {
                        let wplan = register_window_exprs(spec, &mut base_items);
                        plan_cols.push(WindowColPlan::Window {
                            alias: out_name,
                            spec: wplan,
                        });
                    } else {
                        let base_idx = base_items.len();
                        base_items.push(AstSelectItem::ExprWithAlias {
                            expr: e.clone(),
                            alias: ast::Ident::new(format!("__wbase_{idx}")),
                        });
                        plan_cols.push(WindowColPlan::BaseCol {
                            alias: out_name,
                            base_idx,
                        });
                    }
                }
                _ => {
                    return Err(FerrousDBError::ParseError(
                        "Unsupported projection item with window functions".to_string(),
                    ));
                }
            }
        }

        // If ALL columns were window functions (e.g. `SELECT ROW_NUMBER() OVER () FROM t`),
        // add a dummy constant `1` so the base SELECT produces 1 row per input row.
        if base_items.is_empty() {
            base_items.push(AstSelectItem::ExprWithAlias {
                expr: Expr::Value(Value::Number("1".to_string(), false)),
                alias: ast::Ident::new("__wdummy"),
            });
        }

        let mut base_sel = sel.clone();
        base_sel.projection = base_items;
        base_sel.distinct = None;
        let base_q = Query {
            with: None,
            body: Box::new(SetExpr::Select(Box::new(base_sel))),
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
        let parsed_base = Select::from_ast(&base_q)?;
        let base_rs = self.db.select(&parsed_base)?;
        let nrows = base_rs.rows.len();

        // Compute every window column across all `nrows`.
        let mut computed_windows: Vec<Vec<Option<DataType>>> = Vec::new();
        for col in &plan_cols {
            if let WindowColPlan::Window { spec, .. } = col {
                computed_windows.push(compute_window_column(&base_rs.rows, spec)?);
            }
        }

        // Assemble final output columns & rows.
        let mut out_cols: Vec<String> = Vec::new();
        let mut out_rows: Vec<Vec<Option<DataType>>> = vec![Vec::new(); nrows];
        let mut win_cursor = 0usize;
        // Count how many columns Wildcard expanded to if present at index 0.
        let non_wildcard_count = plan_cols
            .iter()
            .filter(|c| !matches!(c, WindowColPlan::Wildcard))
            .count();
        let _ = non_wildcard_count;

        for col in &plan_cols {
            match col {
                WindowColPlan::Wildcard => {
                    // Take all columns from `base_rs` that don't have internal `__w` prefix.
                    for (ci, cname) in base_rs.columns.iter().enumerate() {
                        if !cname.starts_with("__w") {
                            out_cols.push(cname.clone());
                            for r in 0..nrows {
                                out_rows[r].push(base_rs.rows[r][ci].clone());
                            }
                        }
                    }
                }
                WindowColPlan::BaseCol { alias, base_idx } => {
                    // Find actual column index accounting for any preceding Wildcard.
                    let actual_idx = find_base_col(&base_rs.columns, *base_idx);
                    out_cols.push(alias.clone());
                    for r in 0..nrows {
                        out_rows[r].push(base_rs.rows[r][actual_idx].clone());
                    }
                }
                WindowColPlan::Window { alias, .. } => {
                    out_cols.push(alias.clone());
                    let vals = &computed_windows[win_cursor];
                    win_cursor += 1;
                    for r in 0..nrows {
                        out_rows[r].push(vals[r].clone());
                    }
                }
            }
        }

        // Apply DISTINCT if requested.
        if sel.distinct.is_some() {
            let mut seen = HashSet::new();
            out_rows.retain(|r| seen.insert(r.clone()));
        }

        let mut out = ResultSet {
            columns: out_cols,
            rows: out_rows,
        };
        if let Some(ob) = &outer_query.order_by {
            apply_result_order_by(&mut out, &ob.exprs)?;
        }
        apply_limit_offset(
            &mut out,
            outer_query.limit.as_ref(),
            outer_query.offset.as_ref(),
        )?;
        Ok(out)
    }
}

fn find_base_col(columns: &[String], base_idx: usize) -> usize {
    let target = format!("__wbase_{base_idx}");
    columns
        .iter()
        .position(|c| c == &target)
        .unwrap_or(base_idx.min(columns.len().saturating_sub(1)))
}

fn has_right_or_full_join(sel: &ast::Select) -> bool {
    sel.from.iter().any(|twj| {
        twj.joins.iter().any(|j| {
            matches!(
                j.join_operator,
                JoinOperator::RightOuter(_) | JoinOperator::FullOuter(_)
            )
        })
    })
}

fn has_window_functions(sel: &ast::Select) -> bool {
    sel.projection.iter().any(|item| match item {
        AstSelectItem::UnnamedExpr(e) | AstSelectItem::ExprWithAlias { expr: e, .. } => {
            matches!(e, Expr::Function(f) if f.over.is_some())
        }
        _ => false,
    })
}

fn rewrite_qualified_cols(expr: &mut Expr, qual_map: &[(String, String, String)]) {
    match expr {
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
            let q = &parts[0].value;
            let c = &parts[1].value;
            if let Some((_, _, flat)) = qual_map.iter().find(|(mq, mc, _)| mq == q && mc == c) {
                *expr = Expr::Identifier(ast::Ident::new(flat.clone()));
            }
        }
        Expr::Identifier(ident) => {
            let matches: Vec<&str> = qual_map
                .iter()
                .filter(|(_, mc, _)| mc == &ident.value)
                .map(|(_, _, flat)| flat.as_str())
                .collect();
            if matches.len() == 1 {
                ident.value = matches[0].to_string();
            }
        }
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom(left, right)
        | Expr::IsNotDistinctFrom(left, right) => {
            rewrite_qualified_cols(left, qual_map);
            rewrite_qualified_cols(right, qual_map);
        }
        Expr::UnaryOp { expr: e, .. }
        | Expr::Nested(e)
        | Expr::Cast { expr: e, .. }
        | Expr::IsNull(e)
        | Expr::IsNotNull(e) => rewrite_qualified_cols(e, qual_map),
        Expr::Between {
            expr: e, low, high, ..
        } => {
            rewrite_qualified_cols(e, qual_map);
            rewrite_qualified_cols(low, qual_map);
            rewrite_qualified_cols(high, qual_map);
        }
        Expr::InList { expr: e, list, .. } => {
            rewrite_qualified_cols(e, qual_map);
            for i in list {
                rewrite_qualified_cols(i, qual_map);
            }
        }
        Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            if let Some(op) = operand {
                rewrite_qualified_cols(op, qual_map);
            }
            for c in conditions {
                rewrite_qualified_cols(c, qual_map);
            }
            for r in results {
                rewrite_qualified_cols(r, qual_map);
            }
            if let Some(el) = else_result {
                rewrite_qualified_cols(el, qual_map);
            }
        }
        Expr::Function(f) => {
            if let FunctionArguments::List(list) = &mut f.args {
                for arg in &mut list.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                    | FunctionArg::Named {
                        arg: FunctionArgExpr::Expr(e),
                        ..
                    } = arg
                    {
                        rewrite_qualified_cols(e, qual_map);
                    }
                }
            }
        }
        _ => {}
    }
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

fn infer_col_type(rows: &[Vec<Option<DataType>>], col: usize) -> &'static str {
    for r in rows {
        if let Some(Some(v)) = r.get(col) {
            return match v {
                DataType::Integer(_) => "INTEGER",
                DataType::Real(_) => "REAL",
                DataType::Text(_) => "TEXT",
                DataType::Boolean(_) => "BOOLEAN",
                DataType::Blob(_) => "BLOB",
            };
        }
    }
    "TEXT"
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
                let mut seen = HashSet::new();
                let mut out = Vec::new();
                for r in left.rows.into_iter().chain(right.rows) {
                    if seen.insert(r.clone()) {
                        out.push(r);
                    }
                }
                out
            }
        }
        SetOperator::Intersect => {
            let mut right_counts: HashMap<Vec<Option<DataType>>, usize> = HashMap::new();
            for r in right.rows {
                *right_counts.entry(r).or_insert(0) += 1;
            }
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for r in left.rows {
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
                *right_counts.entry(r).or_insert(0) += 1;
            }
            let mut seen = HashSet::new();
            let mut out = Vec::new();
            for r in left.rows {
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
                .ok_or_else(|| FerrousDBError::ColumnNotFound(id.value.clone()))?,
            Expr::CompoundIdentifier(parts) => {
                let last = &parts.last().unwrap().value;
                rs.columns
                    .iter()
                    .position(|c| c == last)
                    .ok_or_else(|| FerrousDBError::ColumnNotFound(last.clone()))?
            }
            other => {
                return Err(FerrousDBError::ParseError(format!(
                    "Unsupported ORDER BY expression in set/window query: {other}"
                )));
            }
        };
        keys.push((col_idx, asc, nulls_first));
    }

    rs.rows.sort_by(|a, b| {
        for &(col, asc, nf) in &keys {
            let ord = cmp_opt_datum(a[col].as_ref(), b[col].as_ref(), asc, nf);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        Ordering::Equal
    });
    Ok(())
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

enum WindowColPlan {
    Wildcard,
    BaseCol {
        alias: String,
        base_idx: usize,
    },
    Window {
        alias: String,
        spec: BoundWindowSpec,
    },
}

fn extract_window_func(expr: &Expr) -> Result<Option<ParsedWindowSpec>, FerrousDBError> {
    let Expr::Function(func) = expr else {
        return Ok(None);
    };
    let Some(over) = &func.over else {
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

    let name = func.name.to_string().to_uppercase();
    let args: Vec<&FunctionArg> = match &func.args {
        FunctionArguments::List(list) => list.args.iter().collect(),
        FunctionArguments::None => Vec::new(),
        _ => {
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

fn register_window_exprs(
    spec: ParsedWindowSpec,
    base_items: &mut Vec<AstSelectItem>,
) -> BoundWindowSpec {
    let mut push = |e: Expr| -> usize {
        let idx = base_items.len();
        base_items.push(AstSelectItem::ExprWithAlias {
            expr: e,
            alias: ast::Ident::new(format!("__warg_{idx}")),
        });
        idx
    };
    let arg_col = spec.arg_expr.map(&mut push);
    let default_col = spec.default_expr.map(&mut push);
    let partition_cols = spec.partition_by.into_iter().map(&mut push).collect();
    let order_cols = spec
        .order_by
        .into_iter()
        .map(|(e, asc, nf)| (push(e), asc, nf))
        .collect();
    BoundWindowSpec {
        kind: spec.kind,
        arg_col,
        default_col,
        partition_cols,
        order_cols,
        frame: spec.frame,
    }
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
            part.sort_by(|&a, &b| {
                for &(ci, asc, nf) in &spec.order_cols {
                    let ord = cmp_opt_datum(rows[a][ci].as_ref(), rows[b][ci].as_ref(), asc, nf);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                a.cmp(&b)
            });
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
                    out[ri] = Some(DataType::Integer((pos + 1) as i64));
                }
            }
            WindowKind::Rank => {
                let mut rank = 1i64;
                for (pos, &ri) in part.iter().enumerate() {
                    if pos > 0 && !is_peer(part[pos - 1], ri) {
                        rank = (pos + 1) as i64;
                    }
                    out[ri] = Some(DataType::Integer(rank));
                }
            }
            WindowKind::DenseRank => {
                let mut rank = 1i64;
                for (pos, &ri) in part.iter().enumerate() {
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
                for (pos, &ri) in part.iter().enumerate() {
                    out[ri] =
                        match compute_frame_slice(frame, pos, &part, &spec.order_cols, is_peer) {
                            Some((s, e)) if s < e => rows[part[s]][ac].clone(),
                            _ => None,
                        };
                }
            }
            WindowKind::LastValue => {
                let ac = spec.arg_col.unwrap();
                let frame = effective_window_frame(spec);
                for (pos, &ri) in part.iter().enumerate() {
                    out[ri] =
                        match compute_frame_slice(frame, pos, &part, &spec.order_cols, is_peer) {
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
                for (pos, &ri) in part.iter().enumerate() {
                    let slice =
                        match compute_frame_slice(frame, pos, &part, &spec.order_cols, is_peer) {
                            Some((s, e)) => &part[s..e],
                            None => &[],
                        };
                    out[ri] = eval_window_agg(&spec.kind, spec.arg_col, rows, slice)?;
                }
            }
        }
    }

    Ok(out)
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

fn compute_frame_slice(
    frame: ParsedWindowFrame,
    pos: usize,
    part: &[usize],
    order_cols: &[(usize, bool, bool)],
    is_peer: impl Fn(usize, usize) -> bool,
) -> Option<(usize, usize)> {
    let plen = part.len();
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
            let (peer_start, peer_end) = if order_cols.is_empty() {
                (0, plen)
            } else {
                let mut s = pos;
                while s > 0 && is_peer(part[pos], part[s - 1]) {
                    s -= 1;
                }
                let mut e = pos + 1;
                while e < plen && is_peer(part[pos], part[e]) {
                    e += 1;
                }
                (s, e)
            };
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

fn eval_window_agg(
    kind: &WindowKind,
    arg_col: Option<usize>,
    rows: &[Vec<Option<DataType>>],
    slice: &[usize],
) -> Result<Option<DataType>, FerrousDBError> {
    match kind {
        WindowKind::CountStar => Ok(Some(DataType::Integer(slice.len() as i64))),
        WindowKind::Count => {
            let ac = arg_col.unwrap();
            let c = slice.iter().filter(|&&ri| rows[ri][ac].is_some()).count();
            Ok(Some(DataType::Integer(c as i64)))
        }
        WindowKind::Sum => {
            let ac = arg_col.unwrap();
            let mut int_acc: i128 = 0;
            let mut real_acc: f64 = 0.0;
            let mut is_real = false;
            let mut any = false;
            for &ri in slice {
                if let Some(v) = &rows[ri][ac] {
                    any = true;
                    match v {
                        DataType::Integer(n) => {
                            if is_real {
                                real_acc += *n as f64;
                            } else {
                                int_acc += i128::from(*n);
                            }
                        }
                        DataType::Real(r) => {
                            if !is_real {
                                real_acc = int_acc as f64;
                                is_real = true;
                            }
                            real_acc += r.get();
                        }
                        _ => {
                            return Err(FerrousDBError::TypeMismatch(
                                "SUM requires numeric values".to_string(),
                            ));
                        }
                    }
                }
            }
            if !any {
                return Ok(None);
            }
            if is_real {
                let r = Real::new(real_acc)
                    .ok_or_else(|| FerrousDBError::Evaluation("SUM overflow".into()))?;
                Ok(Some(DataType::Real(r)))
            } else {
                let n = i64::try_from(int_acc)
                    .map_err(|_| FerrousDBError::Evaluation("SUM integer overflow".into()))?;
                Ok(Some(DataType::Integer(n)))
            }
        }
        WindowKind::Avg => {
            let ac = arg_col.unwrap();
            let mut sum = 0.0f64;
            let mut count = 0u64;
            for &ri in slice {
                if let Some(v) = &rows[ri][ac] {
                    match v {
                        DataType::Integer(n) => {
                            sum += *n as f64;
                            count += 1;
                        }
                        DataType::Real(r) => {
                            sum += r.get();
                            count += 1;
                        }
                        _ => {
                            return Err(FerrousDBError::TypeMismatch(
                                "AVG requires numeric values".to_string(),
                            ));
                        }
                    }
                }
            }
            if count == 0 {
                return Ok(None);
            }
            let r = Real::new(sum / count as f64)
                .ok_or_else(|| FerrousDBError::Evaluation("AVG overflow".into()))?;
            Ok(Some(DataType::Real(r)))
        }
        WindowKind::Min => {
            let ac = arg_col.unwrap();
            let mut best: Option<&DataType> = None;
            for &ri in slice {
                if let Some(v) = &rows[ri][ac] {
                    if best.is_none_or(|b| v < b) {
                        best = Some(v);
                    }
                }
            }
            Ok(best.cloned())
        }
        WindowKind::Max => {
            let ac = arg_col.unwrap();
            let mut best: Option<&DataType> = None;
            for &ri in slice {
                if let Some(v) = &rows[ri][ac] {
                    if best.is_none_or(|b| v > b) {
                        best = Some(v);
                    }
                }
            }
            Ok(best.cloned())
        }
        _ => unreachable!(),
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
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom(left, right)
        | Expr::IsNotDistinctFrom(left, right) => {
            expr_has_correlated_subquery(left, outer_qual)
                || expr_has_correlated_subquery(right, outer_qual)
        }
        Expr::UnaryOp { expr: e, .. }
        | Expr::Nested(e)
        | Expr::Cast { expr: e, .. }
        | Expr::IsNull(e)
        | Expr::IsNotNull(e)
        | Expr::IsTrue(e)
        | Expr::IsNotTrue(e)
        | Expr::IsFalse(e)
        | Expr::IsNotFalse(e) => expr_has_correlated_subquery(e, outer_qual),
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_has_correlated_subquery(expr, outer_qual)
                || expr_has_correlated_subquery(low, outer_qual)
                || expr_has_correlated_subquery(high, outer_qual)
        }
        Expr::InList { expr, list, .. } => {
            expr_has_correlated_subquery(expr, outer_qual)
                || list
                    .iter()
                    .any(|e| expr_has_correlated_subquery(e, outer_qual))
        }
        Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expr_has_correlated_subquery(e, outer_qual))
                || conditions
                    .iter()
                    .any(|e| expr_has_correlated_subquery(e, outer_qual))
                || results
                    .iter()
                    .any(|e| expr_has_correlated_subquery(e, outer_qual))
                || else_result
                    .as_deref()
                    .is_some_and(|e| expr_has_correlated_subquery(e, outer_qual))
        }
        Expr::Function(f) => {
            if let FunctionArguments::List(list) = &f.args {
                for arg in &list.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                    | FunctionArg::Named {
                        arg: FunctionArgExpr::Expr(e),
                        ..
                    } = arg
                    {
                        if expr_has_correlated_subquery(e, outer_qual) {
                            return true;
                        }
                    }
                }
            }
            false
        }
        _ => false,
    }
}

fn query_references_qualifier(q: &Query, outer_qual: &str) -> bool {
    match q.body.as_ref() {
        SetExpr::Select(sel) => {
            // If inner FROM re-declares the exact same qualifier, it shadows the outer one.
            for twj in &sel.from {
                if table_factor_qual(&twj.relation).as_deref() == Some(outer_qual) {
                    return false;
                }
                for j in &twj.joins {
                    if table_factor_qual(&j.relation).as_deref() == Some(outer_qual) {
                        return false;
                    }
                }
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

fn table_factor_qual(tf: &TableFactor) -> Option<String> {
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
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom(left, right)
        | Expr::IsNotDistinctFrom(left, right) => {
            expr_references_qual(left, outer_qual) || expr_references_qual(right, outer_qual)
        }
        Expr::UnaryOp { expr: e, .. }
        | Expr::Nested(e)
        | Expr::Cast { expr: e, .. }
        | Expr::IsNull(e)
        | Expr::IsNotNull(e)
        | Expr::IsTrue(e)
        | Expr::IsNotTrue(e)
        | Expr::IsFalse(e)
        | Expr::IsNotFalse(e) => expr_references_qual(e, outer_qual),
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_references_qual(expr, outer_qual)
                || expr_references_qual(low, outer_qual)
                || expr_references_qual(high, outer_qual)
        }
        Expr::InList { expr, list, .. } => {
            expr_references_qual(expr, outer_qual)
                || list.iter().any(|e| expr_references_qual(e, outer_qual))
        }
        Expr::Like { expr, pattern, .. } | Expr::ILike { expr, pattern, .. } => {
            expr_references_qual(expr, outer_qual) || expr_references_qual(pattern, outer_qual)
        }
        Expr::Exists { subquery, .. } | Expr::Subquery(subquery) => {
            query_references_qualifier(subquery, outer_qual)
        }
        Expr::InSubquery { expr, subquery, .. } => {
            expr_references_qual(expr, outer_qual)
                || query_references_qualifier(subquery, outer_qual)
        }
        Expr::Function(f) => {
            if let FunctionArguments::List(list) = &f.args {
                for arg in &list.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                    | FunctionArg::Named {
                        arg: FunctionArgExpr::Expr(e),
                        ..
                    } = arg
                    {
                        if expr_references_qual(e, outer_qual) {
                            return true;
                        }
                    }
                }
            }
            false
        }
        Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expr_references_qual(e, outer_qual))
                || conditions
                    .iter()
                    .any(|e| expr_references_qual(e, outer_qual))
                || results.iter().any(|e| expr_references_qual(e, outer_qual))
                || else_result
                    .as_deref()
                    .is_some_and(|e| expr_references_qual(e, outer_qual))
        }
        _ => false,
    }
}

fn subst_outer_in_query(
    q: &mut Query,
    outer_qual: &str,
    row_map: &HashMap<String, Option<DataType>>,
) {
    if let SetExpr::Select(sel) = q.body.as_mut() {
        for twj in &sel.from {
            if table_factor_qual(&twj.relation).as_deref() == Some(outer_qual) {
                return;
            }
            for j in &twj.joins {
                if table_factor_qual(&j.relation).as_deref() == Some(outer_qual) {
                    return;
                }
            }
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

fn subst_outer_in_expr(
    expr: &mut Expr,
    outer_qual: &str,
    row_map: &HashMap<String, Option<DataType>>,
) {
    match expr {
        Expr::CompoundIdentifier(parts) if parts.len() == 2 && parts[0].value == outer_qual => {
            if let Some(val) = row_map.get(&parts[1].value) {
                *expr = datum_to_ast_expr(val.clone());
            }
        }
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom(left, right)
        | Expr::IsNotDistinctFrom(left, right) => {
            subst_outer_in_expr(left, outer_qual, row_map);
            subst_outer_in_expr(right, outer_qual, row_map);
        }
        Expr::UnaryOp { expr: e, .. }
        | Expr::Nested(e)
        | Expr::Cast { expr: e, .. }
        | Expr::IsNull(e)
        | Expr::IsNotNull(e)
        | Expr::IsTrue(e)
        | Expr::IsNotTrue(e)
        | Expr::IsFalse(e)
        | Expr::IsNotFalse(e) => subst_outer_in_expr(e, outer_qual, row_map),
        Expr::Between {
            expr: e, low, high, ..
        } => {
            subst_outer_in_expr(e, outer_qual, row_map);
            subst_outer_in_expr(low, outer_qual, row_map);
            subst_outer_in_expr(high, outer_qual, row_map);
        }
        Expr::InList { expr: e, list, .. } => {
            subst_outer_in_expr(e, outer_qual, row_map);
            for item in list {
                subst_outer_in_expr(item, outer_qual, row_map);
            }
        }
        Expr::Like {
            expr: e, pattern, ..
        }
        | Expr::ILike {
            expr: e, pattern, ..
        } => {
            subst_outer_in_expr(e, outer_qual, row_map);
            subst_outer_in_expr(pattern, outer_qual, row_map);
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
        Expr::Function(f) => {
            if let FunctionArguments::List(list) = &mut f.args {
                for arg in &mut list.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                    | FunctionArg::Named {
                        arg: FunctionArgExpr::Expr(e),
                        ..
                    } = arg
                    {
                        subst_outer_in_expr(e, outer_qual, row_map);
                    }
                }
            }
        }
        Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            if let Some(op) = operand {
                subst_outer_in_expr(op, outer_qual, row_map);
            }
            for c in conditions {
                subst_outer_in_expr(c, outer_qual, row_map);
            }
            for r in results {
                subst_outer_in_expr(r, outer_qual, row_map);
            }
            if let Some(el) = else_result {
                subst_outer_in_expr(el, outer_qual, row_map);
            }
        }
        _ => {}
    }
}

impl EvalCtx {
    fn eval_correlated_select(
        &mut self,
        sel: &ast::Select,
        outer_query: &Query,
    ) -> Result<ResultSet, FerrousDBError> {
        let (outer_table, outer_alias) = single_from_target(sel).ok_or_else(|| {
            FerrousDBError::ParseError("Correlated subquery requires a table in FROM".to_string())
        })?;
        let outer_qual = outer_alias.as_deref().unwrap_or(&outer_table).to_string();

        // Read all rows of the outer table (or view).
        let outer_rs = if let Some(tbl) = self.db.tables.get(&outer_table) {
            ResultSet {
                columns: tbl.schema.iter().map(|c| c.name.clone()).collect(),
                rows: tbl.rows.iter().map(|r| r.values.clone()).collect(),
            }
        } else {
            let scan_q = format!(
                "SELECT * FROM {}",
                crate::core::expr::names::sql_name(&outer_table)
            );
            let parsed = crate::core::parser::sql_parser::parse_sql(&scan_q)?;
            if let crate::core::parser::command::SQLCommand::SelectFrom(s) = parsed {
                self.db.select(&s)?
            } else {
                return Err(FerrousDBError::TableNotFound(outer_table));
            }
        };

        let mut out_cols: Option<Vec<String>> = None;
        let mut out_rows: Vec<Vec<Option<DataType>>> = Vec::new();
        let single_row_table = self.next_temp_name("corr");

        // Build column schema for the single-row ephemeral table.
        let schema: Vec<ColumnSchema> = if let Some(tbl) = self.db.tables.get(&outer_table) {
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

        // Determine output column names from projection if zero outer rows exist.
        if outer_rs.rows.is_empty() {
            let mut cols = Vec::new();
            for item in &sel.projection {
                match item {
                    AstSelectItem::Wildcard(_) | AstSelectItem::QualifiedWildcard(_, _) => {
                        cols.extend(outer_rs.columns.iter().cloned());
                    }
                    AstSelectItem::UnnamedExpr(e) => cols.push(e.to_string()),
                    AstSelectItem::ExprWithAlias { alias, .. } => cols.push(alias.value.clone()),
                }
            }
            return Ok(ResultSet {
                columns: cols,
                rows: Vec::new(),
            });
        }

        for row_vals in &outer_rs.rows {
            let mut row_map: HashMap<String, Option<DataType>> = HashMap::new();
            for (cname, val) in outer_rs.columns.iter().zip(row_vals.iter()) {
                row_map.insert(cname.clone(), val.clone());
            }

            let mut row_sel = sel.clone();
            // Point outer FROM to our 1-row temp table while keeping its alias!
            row_sel.from[0].relation = TableFactor::Table {
                name: ObjectName(vec![ast::Ident::new(single_row_table.clone())]),
                alias: Some(TableAlias {
                    name: ast::Ident::new(outer_qual.clone()),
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
                subst_subqueries_outer(w, &outer_qual, &row_map);
                self.rewrite_subqueries_in_expr(w)?;
            }
            for item in &mut row_sel.projection {
                match item {
                    AstSelectItem::UnnamedExpr(e)
                    | AstSelectItem::ExprWithAlias { expr: e, .. } => {
                        subst_subqueries_outer(e, &outer_qual, &row_map);
                        self.rewrite_subqueries_in_expr(e)?;
                    }
                    _ => {}
                }
            }

            let mut tmp_tbl = Table::new(single_row_table.clone(), schema.clone());
            tmp_tbl.add_row(row_vals.clone())?;
            self.db.tables.insert(single_row_table.clone(), tmp_tbl);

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
            let parsed = Select::from_ast(&plain_q)?;
            let row_rs = self.db.select(&parsed)?;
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
        self.db.tables.remove(&single_row_table);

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
        Ok(out)
    }
}

/// Substitutes outer-row references ONLY inside nested subqueries within `expr`
/// (leaving references in the outer expression itself intact for normal binding).
fn subst_subqueries_outer(
    expr: &mut Expr,
    outer_qual: &str,
    row_map: &HashMap<String, Option<DataType>>,
) {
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
        Expr::BinaryOp { left, right, .. }
        | Expr::IsDistinctFrom(left, right)
        | Expr::IsNotDistinctFrom(left, right) => {
            subst_subqueries_outer(left, outer_qual, row_map);
            subst_subqueries_outer(right, outer_qual, row_map);
        }
        Expr::UnaryOp { expr: e, .. }
        | Expr::Nested(e)
        | Expr::Cast { expr: e, .. }
        | Expr::IsNull(e)
        | Expr::IsNotNull(e)
        | Expr::IsTrue(e)
        | Expr::IsNotTrue(e)
        | Expr::IsFalse(e)
        | Expr::IsNotFalse(e) => subst_subqueries_outer(e, outer_qual, row_map),
        Expr::Between {
            expr: e, low, high, ..
        } => {
            subst_subqueries_outer(e, outer_qual, row_map);
            subst_subqueries_outer(low, outer_qual, row_map);
            subst_subqueries_outer(high, outer_qual, row_map);
        }
        Expr::InList { expr: e, list, .. } => {
            subst_subqueries_outer(e, outer_qual, row_map);
            for item in list {
                subst_subqueries_outer(item, outer_qual, row_map);
            }
        }
        Expr::Function(f) => {
            if let FunctionArguments::List(list) = &mut f.args {
                for arg in &mut list.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                    | FunctionArg::Named {
                        arg: FunctionArgExpr::Expr(e),
                        ..
                    } = arg
                    {
                        subst_subqueries_outer(e, outer_qual, row_map);
                    }
                }
            }
        }
        Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            if let Some(op) = operand {
                subst_subqueries_outer(op, outer_qual, row_map);
            }
            for c in conditions {
                subst_subqueries_outer(c, outer_qual, row_map);
            }
            for r in results {
                subst_subqueries_outer(r, outer_qual, row_map);
            }
            if let Some(el) = else_result {
                subst_subqueries_outer(el, outer_qual, row_map);
            }
        }
        _ => {}
    }
}
