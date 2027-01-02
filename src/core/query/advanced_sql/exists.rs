//! `EXISTS` and `NOT EXISTS` of rows that have in a column what a column of the
//! row around has.
//!
//! `EXISTS (SELECT 1 FROM a WHERE a.id = n.a_id AND a.old)` is true of the rows
//! of `n` whose `a_id` is among what `SELECT id FROM a WHERE old` gives. So the
//! subquery is run once, and the rest is a condition of `n` alone, which is
//! tested on its rows where they are: neither table is copied for it.
//!
//! Where only a few rows of `n` are looked at, and `a` has many, what those
//! have in `a_id` is found out first, and the subquery is asked for no other:
//! `SELECT id FROM a WHERE old AND id IN (7, 9)`, which an index answers.

use std::collections::HashMap;

use sqlparser::ast::{
    self, Expr, Ident, Query, Select, SelectItem, SetExpr, TableWithJoins, Value,
};

use super::{
    condition::called, conjuncts, datum_to_ast_expr, give, inside, inside_mut, query_of,
    query_references_qualifier, select_of_values, single_from_target, subst_outer_in_query, ByKey,
    EvalCtx,
};
use crate::core::{
    condition::comparable,
    list::Given,
    row::{DataType, Real},
    table::canonical_type,
};

/// How many rows the table of a subquery has for each value that it is asked
/// for alone. With more values, it is read whole.
const ROWS_PER_VALUE: usize = 64;

/// The table around a subquery, whose row it reads.
struct Around<'a> {
    name: &'a str,
    /// How it is called in the subquery.
    qualifier: &'a str,
    rows: usize,
    /// The parts of its `WHERE` that no row is left without being true for,
    /// and that are the same whenever they are looked at.
    others: Option<Expr>,
    columns: Vec<String>,
    /// The types of those, where they have one that is known.
    kinds: Vec<Option<&'static str>>,
}

impl EvalCtx<'_> {
    /// Puts, in the place of each `EXISTS` of the `WHERE` of `table` whose
    /// subquery reads the row only as what one column of its own is equal to,
    /// what is as true for the same rows and reads the row alone. The values
    /// that it looks for are left in `given`.
    ///
    /// One that this is not known of, or whose subquery fails, stays: it is run
    /// for the rows, and is refused or fails as it does there.
    pub(super) fn exists_as_lists(
        &mut self,
        condition: &mut Expr,
        table: &str,
        qualifier: &str,
        given: &mut Vec<Given>,
    ) {
        if !self.run_once {
            return;
        }
        let Some((columns, rows)) = self.tables.stored_table(table) else {
            return;
        };
        let others = conjuncts(condition.clone()).into_iter();
        let around = Around {
            name: table,
            qualifier,
            rows,
            others: others.filter(is_plain).reduce(and),
            columns: columns.iter().map(|column| column.name.clone()).collect(),
            kinds: (columns.iter())
                .map(|column| canonical_type(&column.data_type))
                .collect(),
        };
        // What the `WHERE` is made of with `AND` between leaves a row out
        // whether it is false or unknown.
        let mut parts = vec![(condition, true)];
        while let Some((expr, is_part)) = parts.pop() {
            match expr {
                Expr::Exists { subquery, negated } => {
                    let found = match query_references_qualifier(subquery, qualifier) {
                        true => self.exists_as_list(subquery, *negated, is_part, &around, given),
                        false => None,
                    };
                    if let Some(found) = found {
                        *expr = found;
                    }
                }
                Expr::Subquery(_) => {}
                Expr::Nested(inner) => parts.push((inner, is_part)),
                Expr::BinaryOp {
                    left,
                    op: ast::BinaryOperator::And,
                    right,
                } => parts.extend([(&mut **left, is_part), (&mut **right, is_part)]),
                Expr::InSubquery { expr: of, .. } => parts.push((of, false)),
                _ => {
                    let inside = inside_mut(expr).unwrap_or_default();
                    parts.extend(inside.into_iter().map(|one| (one, false)));
                }
            }
        }
    }

    fn exists_as_list(
        &mut self,
        subquery: &Query,
        negated: bool,
        is_part: bool,
        around: &Around,
        given: &mut Vec<Given>,
    ) -> Option<Expr> {
        let by = ByKey::read(subquery, around.qualifier, &around.columns, &[])?;
        let [(key, at)] = by.keys.as_slice() else {
            return None;
        };
        if !by.gives_without_failing() {
            return None;
        }
        let kind = around.kinds[*at]?;
        let name = &around.columns[*at];

        // With a value in the place of the column it is refused as it is for a
        // row, where it is. No row is asked for.
        let any = HashMap::from([(name.clone(), datum_to_ast_expr(Some(any_of(kind)?)))]);
        let mut for_a_row = subquery.clone();
        subst_outer_in_query(&mut for_a_row, around.qualifier, &any);
        for_a_row.limit = Some(Expr::Value(Value::Number("0".to_string(), false)));
        self.eval_query(&for_a_row).ok()?;

        let mut keys = by.rest.clone();
        keys.projection = vec![SelectItem::UnnamedExpr(key.clone())];
        // What is asked for has to be there until it was.
        let mut asked = Vec::new();
        if let Some(only) = self.values_around(around, *at, &by.rest) {
            if only.is_empty() {
                return Some(Expr::Value(Value::Boolean(negated)));
            }
            let is_asked = Expr::InList {
                expr: Box::new(key.clone()),
                list: vec![give(only.into_iter().map(Some), &mut asked)],
                negated: false,
            };
            keys.selection = Some(match keys.selection.take() {
                Some(rest) => and(Expr::Nested(Box::new(rest)), is_asked),
                None => is_asked,
            });
        }
        let keys = query_of(SetExpr::Select(Box::new(keys)));
        let keys = self.eval_query(&keys).ok()?.result.rows;
        // Nothing is equal to NULL.
        let values: Vec<DataType> = (keys.into_iter())
            .filter_map(|mut row| row.pop().flatten())
            .collect();
        // One of another type is compared as what it can be read as.
        if !(values.iter()).all(|value| comparable(kind, value.get_type())) {
            return None;
        }
        if values.is_empty() {
            return Some(Expr::Value(Value::Boolean(negated)));
        }

        let column = Expr::Identifier(ast::Ident::with_quote('"', name.as_str()));
        let is_in = Expr::InList {
            expr: Box::new(column.clone()),
            list: vec![give(values.into_iter().map(Some), given)],
            negated,
        };
        // `IN` is unknown for a row with NULL, which there is no row for.
        let (null, op) = match negated {
            true => (Expr::IsNull(Box::new(column)), ast::BinaryOperator::Or),
            false if is_part => return Some(is_in),
            false => (Expr::IsNotNull(Box::new(column)), ast::BinaryOperator::And),
        };
        Some(Expr::Nested(Box::new(Expr::BinaryOp {
            left: Box::new(null),
            op,
            right: Box::new(is_in),
        })))
    }
}

impl EvalCtx<'_> {
    /// What the rows around that may be left have in the column at `at`, if
    /// they are few next to those of the table that the subquery reads.
    fn values_around(
        &mut self,
        around: &Around,
        at: usize,
        subquery: &Select,
    ) -> Option<Vec<DataType>> {
        let (table, _) = single_from_target(subquery)?;
        let (_, rows) = self.tables.stored_table(&table)?;
        let most = rows / ROWS_PER_VALUE;
        // To look for them takes no longer than reading that table does.
        let are_few = around.rows <= most;
        if most == 0 || !are_few && (around.others.is_none() || around.rows > 2 * rows) {
            return None;
        }
        let column = Expr::CompoundIdentifier(vec![
            Ident::with_quote('"', around.qualifier),
            Ident::with_quote('"', around.columns[at].as_str()),
        ]);
        let mut select = select_of_values(&[column]);
        select.from = vec![TableWithJoins {
            relation: called(around.name, around.qualifier),
            joins: Vec::new(),
        }];
        select.selection.clone_from(&around.others);
        let mut query = query_of(SetExpr::Select(Box::new(select)));
        query.limit = Some(Expr::Value(Value::Number((most + 1).to_string(), false)));
        let found = self.eval_query(&query).ok()?.result.rows;
        if found.len() > most {
            return None;
        }
        let values = found.into_iter().filter_map(|mut row| row.pop().flatten());
        Some(values.collect())
    }
}

fn and(left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp {
        left: Box::new(left),
        op: ast::BinaryOperator::And,
        right: Box::new(right),
    }
}

/// Whether an expression reads the row alone and has no function in it, which
/// may give another value each time.
fn is_plain(expr: &Expr) -> bool {
    let mut left = vec![expr];
    while let Some(expr) = left.pop() {
        match expr {
            Expr::Function(_)
            | Expr::Exists { .. }
            | Expr::Subquery(_)
            | Expr::InSubquery { .. } => return false,
            _ => match inside(expr) {
                Some(inside) => left.extend(inside),
                None => return false,
            },
        }
    }
    true
}

/// A value of a type. For a text, it is one that can be read as no other type.
fn any_of(kind: &str) -> Option<DataType> {
    Some(match kind {
        "INTEGER" => DataType::Integer(0),
        "REAL" => DataType::Real(Real::new(0.5)?),
        "TEXT" => DataType::Text(String::new()),
        "BOOLEAN" => DataType::Boolean(false),
        "BLOB" => DataType::Blob([].into()),
        _ => return None,
    })
}
