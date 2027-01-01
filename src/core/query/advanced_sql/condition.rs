//! The `WHERE` of an `UPDATE` or a `DELETE` that has subqueries.
//!
//! It is kept as text, as any other is, and read when the statement runs. The
//! subqueries that do not read the row around them are then run once, before
//! any row is changed, and what they give takes their place: what is left is
//! a condition as any other, which an index may answer. So is an `EXISTS` that
//! reads the row only as what a column of its own is equal to. Another that
//! reads the row is run as it is in the `WHERE` of a `SELECT` of the same table.

use std::{collections::HashSet, mem};

use sqlparser::{
    ast::{self, Expr, ObjectName, Query, SetExpr, TableAlias, TableFactor, TableWithJoins, Value},
    tokenizer::Token,
};

use super::{
    expr_has_correlated_subquery, inside_mut, on_a_deep_stack, query_of, select_of_values,
    subqueries_in, typed_null, validate_subqueries_in, written, EvalCtx, Stored, Tables,
};
use crate::core::{
    condition::Condition,
    db::FerrousDB,
    error_handling::FerrousDBError,
    list::Given,
    parser::limits::{parse_within_limits, parser_error},
    row::{DataType, Row},
    table::{ColumnSchema, Table},
};

/// The rows of a table that a `WHERE` with subqueries is true for.
pub(crate) enum Chosen {
    /// Those that this condition is true for, bound to the table.
    Where(Condition),
    /// Those with these ids, in their order.
    Rows(Vec<i64>),
}

/// The text of the `WHERE` of an `UPDATE` or a `DELETE`, if it has a subquery.
///
/// Fails if the engine cannot compute it, as far as is known without the
/// tables: which columns there are, and of what types, is seen when it runs.
pub(crate) fn text_of(expr: &Expr) -> Result<Option<String>, FerrousDBError> {
    if subqueries_in(expr).is_empty() {
        return Ok(None);
    }
    around_subqueries(expr)?;
    written::expression(expr).map(Some)
}

/// Whether the text of a condition has a subquery.
pub(crate) fn has_subquery(text: &str) -> bool {
    read(text, |expr| Ok(!subqueries_in(expr).is_empty())).unwrap_or(false)
}

/// The rows of a table of `db` that a condition with subqueries is true for.
pub(crate) fn choose(db: &FerrousDB, table: &Table, text: &str) -> Result<Chosen, FerrousDBError> {
    on_a_deep_stack(text, || choose_among(Tables::lent(db), table, text))
}

/// As [`choose`], in a database that is kept in pages, of which `schema`,
/// `stored` and `names` are what [`super::execute_advanced_sql_stored`] takes.
/// The table is one of `names`.
pub(crate) fn choose_stored(
    schema: FerrousDB,
    stored: &dyn Stored,
    names: HashSet<String>,
    table: &Table,
    text: &str,
) -> Result<Chosen, FerrousDBError> {
    on_a_deep_stack(text, move || {
        choose_among(Tables::stored(schema, stored, names), table, text)
    })
}

fn choose_among(tables: Tables, table: &Table, text: &str) -> Result<Chosen, FerrousDBError> {
    let mut expr = read(text, |expr| Ok(expr.clone()))?;
    // What is not of the table is told of before anything is run.
    around_subqueries(&expr)?.bind(table)?;
    let mut ctx = EvalCtx::new(tables);
    let mut given = Vec::new();
    let reads_the_row = |expr: &Expr| expr_has_correlated_subquery(expr, &table.name);
    if reads_the_row(&expr) {
        ctx.exists_as_lists(&mut expr, &table.name, &table.name, &mut given);
    }
    if reads_the_row(&expr) {
        return ctx
            .rows_where(&table.name, &table.name, expr)
            .map(Chosen::Rows);
    }
    ctx.rewrite_subqueries_in_expr(&mut expr, Some(&mut given))?;
    let condition = Condition::unqualified(&expr);
    let mut condition = condition.map_err(|err| Given::told(&given, err))?;
    condition.bind(table)?;
    Ok(Chosen::Where(condition))
}

/// Reads the text of a condition.
fn read<T: Send>(
    text: &str,
    with: impl FnOnce(&Expr) -> Result<T, FerrousDBError> + Send,
) -> Result<T, FerrousDBError> {
    parse_within_limits(text, |parser| {
        let expr = parser.parse_expr().map_err(parser_error)?;
        match parser.peek_token().token {
            Token::EOF => with(&expr),
            next => Err(FerrousDBError::ParseError(format!(
                "Unexpected {next} after the condition \"{expr}\""
            ))),
        }
    })
}

/// The condition with a value in the place of each subquery, of the kind that
/// it gives where that is known. Fails if one of the subqueries has a clause
/// that is not supported, or if what is around them is not a condition of one
/// table.
fn around_subqueries(expr: &Expr) -> Result<Condition, FerrousDBError> {
    validate_subqueries_in(expr, 0)?;
    let mut around = expr.clone();
    let mut left = vec![&mut around];
    while let Some(expr) = left.pop() {
        match expr {
            Expr::Exists { .. } => *expr = Expr::Value(Value::Boolean(true)),
            Expr::Subquery(_) => *expr = typed_null(None),
            Expr::InSubquery { .. } => {
                let of = mem::replace(expr, typed_null(None));
                if let Expr::InSubquery {
                    expr: one, negated, ..
                } = of
                {
                    *expr = Expr::InList {
                        expr: one,
                        list: vec![typed_null(None)],
                        negated,
                    };
                }
                left.extend(inside_mut(expr).unwrap_or_default());
            }
            _ => left.extend(inside_mut(expr).unwrap_or_default()),
        }
    }
    Condition::unqualified(&around)
}

impl EvalCtx<'_> {
    /// The ids of the rows of a table that a condition is true for whose
    /// subqueries read the row, in order. They call the table `qualifier`.
    ///
    /// They are asked for in a `SELECT` of a copy of the table that has the
    /// ids in a column of its own, as a table may call one of its columns
    /// `rowid`. The subqueries read the table itself.
    pub(super) fn rows_where(
        &mut self,
        table: &str,
        qualifier: &str,
        condition: Expr,
    ) -> Result<Vec<i64>, FerrousDBError> {
        let copy = self.next_temp_name("target");
        let mut id = "__ferrous_id".to_string();
        let stored = self.tables.table(table)?;
        let stored = stored.ok_or_else(|| FerrousDBError::TableNotFound(table.to_string()))?;
        while stored.position(&id).is_some() {
            id.push('_');
        }
        let mut schema = stored.schema.clone();
        schema.push(ColumnSchema::new(id.clone(), "INTEGER".to_string()));
        let mut with_ids = Table::new(copy.clone(), schema);
        with_ids.next_id = stored.next_id;
        with_ids.rows = (stored.rows.iter())
            .map(|row| {
                let mut values = row.values.clone();
                values.resize(stored.schema.len(), None);
                values.push(Some(DataType::Integer(row.id)));
                Row { id: row.id, values }
            })
            .collect();
        self.tables.put(copy.clone(), with_ids);

        let mut select = select_of_values(&[Expr::Identifier(ast::Ident::new(id))]);
        select.from = vec![TableWithJoins {
            relation: called(&copy, qualifier),
            joins: Vec::new(),
        }];
        select.selection = Some(condition);
        let query: Query = query_of(SetExpr::Select(Box::new(select)));
        let found = self.eval_query(&query);
        self.tables.take(&copy);

        let ids = found?
            .result
            .rows
            .into_iter()
            .filter_map(|row| match row[..] {
                [Some(DataType::Integer(id))] => Some(id),
                _ => None,
            });
        let mut ids: Vec<i64> = ids.collect();
        ids.sort_unstable();
        Ok(ids)
    }
}

/// A table in `FROM`, with another name.
pub(super) fn called(table: &str, name: &str) -> TableFactor {
    TableFactor::Table {
        name: ObjectName(vec![ast::Ident::new(table)]),
        alias: Some(TableAlias {
            name: ast::Ident::new(name),
            columns: Vec::new(),
        }),
        args: None,
        with_hints: Vec::new(),
        version: None,
        with_ordinality: false,
        partitions: Vec::new(),
    }
}
