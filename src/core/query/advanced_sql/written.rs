//! Queries, and parts of them, as text that is read again as the same.
//!
//! What this module runs is kept as text: a query from when it is parsed to
//! when it is run, and that of a view in the file. The parser prints its tree
//! without knowing whether the texts in it were escaped, and leaves two
//! quotes together, or one after a backslash, as they are. Read again, such a
//! text is another one, or ends where it did not: the value of a parameter
//! would be read as SQL. So the texts are written here, and the parser prints
//! the rest.

use sqlparser::ast::{
    Expr, Function, GroupByExpr, JoinConstraint, JoinOperator, Query, SelectItem, SetExpr,
    TableFactor, TableWithJoins, Value, WindowFrameBound, WindowType,
};

use super::inside_mut;
use crate::core::error_handling::FerrousDBError;

/// The text of a query.
pub(crate) fn query(query: &Query) -> Result<String, FerrousDBError> {
    let mut query = query.clone();
    in_query(&mut query);
    whole(query.to_string(), &query)
}

/// The text of an expression.
pub(crate) fn expression(expr: &Expr) -> Result<String, FerrousDBError> {
    let mut expr = expr.clone();
    in_expr(&mut expr);
    whole(expr.to_string(), &expr)
}

/// The text of what a `FROM` reads.
pub(crate) fn source(from: &TableWithJoins) -> Result<String, FerrousDBError> {
    let mut from = from.clone();
    in_source(&mut from);
    whole(from.to_string(), &from)
}

/// `text`, which was written of `tree`, unless the text of a parameter is
/// where nothing here looks: printed by the parser, it could end anywhere.
fn whole(text: String, tree: &impl std::fmt::Debug) -> Result<String, FerrousDBError> {
    let may_have_one = text.contains("'''");
    match may_have_one && format!("{tree:?}").contains("TripleSingleQuotedString(") {
        true => Err(FerrousDBError::ParseError(
            "A text parameter is not supported in this place of the statement".to_string(),
        )),
        false => Ok(text),
    }
}

/// Writes a text in the place of itself, as what the parser prints as it is.
/// So does it print NULL, TRUE and FALSE where a parameter gave them.
fn in_value(value: &mut Value) {
    // Those of parameters are in three quotes.
    if let Value::SingleQuotedString(text) | Value::TripleSingleQuotedString(text) = value {
        *value = Value::Placeholder(format!("'{}'", text.replace('\'', "''")));
    }
}

fn in_query(query: &mut Query) {
    if let Some(with) = &mut query.with {
        for cte in &mut with.cte_tables {
            in_query(&mut cte.query);
        }
    }
    in_body(&mut query.body);
    if let Some(order_by) = &mut query.order_by {
        order_by
            .exprs
            .iter_mut()
            .for_each(|by| in_expr(&mut by.expr));
    }
    query.limit.iter_mut().for_each(in_expr);
    if let Some(offset) = &mut query.offset {
        in_expr(&mut offset.value);
    }
}

fn in_body(body: &mut SetExpr) {
    // A chain of UNIONs is as deep as it is long.
    let mut bodies = vec![body];
    while let Some(body) = bodies.pop() {
        match body {
            SetExpr::Select(select) => {
                for item in &mut select.projection {
                    if let SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } =
                        item
                    {
                        in_expr(expr);
                    }
                }
                select.from.iter_mut().for_each(in_source);
                select.selection.iter_mut().for_each(in_expr);
                if let GroupByExpr::Expressions(keys, _) = &mut select.group_by {
                    keys.iter_mut().for_each(in_expr);
                }
                select.having.iter_mut().for_each(in_expr);
                select.qualify.iter_mut().for_each(in_expr);
            }
            SetExpr::Query(query) => in_query(query),
            SetExpr::SetOperation { left, right, .. } => {
                bodies.push(left);
                bodies.push(right);
            }
            SetExpr::Values(values) => values.rows.iter_mut().flatten().for_each(in_expr),
            _ => {}
        }
    }
}

fn in_source(from: &mut TableWithJoins) {
    in_table(&mut from.relation);
    for join in &mut from.joins {
        in_table(&mut join.relation);
        if let JoinOperator::Inner(JoinConstraint::On(on))
        | JoinOperator::LeftOuter(JoinConstraint::On(on))
        | JoinOperator::RightOuter(JoinConstraint::On(on))
        | JoinOperator::FullOuter(JoinConstraint::On(on)) = &mut join.join_operator
        {
            in_expr(on);
        }
    }
}

fn in_table(table: &mut TableFactor) {
    match table {
        TableFactor::Derived { subquery, .. } => in_query(subquery),
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => in_source(table_with_joins),
        _ => {}
    }
}

fn in_expr(expr: &mut Expr) {
    match expr {
        Expr::Value(value) => in_value(value),
        Expr::Subquery(query)
        | Expr::Exists {
            subquery: query, ..
        } => in_query(query),
        Expr::InSubquery {
            expr: one,
            subquery,
            ..
        } => {
            in_expr(one);
            in_query(subquery);
        }
        Expr::UnaryOp { expr: one, .. } => {
            in_expr(one);
            // After a minus, the sign of a number would start a comment.
            if matches!(one.as_ref(), Expr::Value(Value::Number(digits, _)) if digits.starts_with('-'))
            {
                let number = std::mem::replace(one.as_mut(), Expr::Value(Value::Null));
                **one = Expr::Nested(Box::new(number));
            }
        }
        // What the engine refuses, which is to be refused for what it is.
        Expr::Extract { expr: one, .. }
        | Expr::JsonAccess { value: one, .. }
        | Expr::AtTimeZone { timestamp: one, .. } => in_expr(one),
        Expr::SimilarTo {
            expr: one, pattern, ..
        }
        | Expr::RLike {
            expr: one, pattern, ..
        } => {
            in_expr(one);
            in_expr(pattern);
        }
        Expr::Position { expr: one, r#in } => {
            in_expr(one);
            in_expr(r#in);
        }
        Expr::Tuple(items) => items.iter_mut().for_each(in_expr),
        _ => {
            for one in inside_mut(expr).unwrap_or_default() {
                in_expr(one);
            }
            if let Expr::Function(function) = expr {
                in_frame(function);
            }
        }
    }
}

/// Writes how many rows the frame of a window function has, which
/// [`inside_mut`] does not give.
fn in_frame(function: &mut Function) {
    let Some(WindowType::WindowSpec(spec)) = &mut function.over else {
        return;
    };
    let Some(frame) = &mut spec.window_frame else {
        return;
    };
    for bound in std::iter::once(&mut frame.start_bound).chain(&mut frame.end_bound) {
        if let WindowFrameBound::Preceding(Some(rows)) | WindowFrameBound::Following(Some(rows)) =
            bound
        {
            in_expr(rows);
        }
    }
}
