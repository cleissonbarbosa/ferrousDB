//! Puts a query that only chooses rows and columns of tables, in a `WITH` or a
//! `FROM`, inside of the `SELECT` that reads it.
//!
//! `WITH big AS (SELECT id, customer FROM orders WHERE total > 9) SELECT b.id,
//! c.name FROM big b, customers c WHERE c.id = b.customer` is the same as
//! `SELECT b.id, c.name FROM orders b, customers c WHERE b.total > 9 AND c.id =
//! b.customer`, of which no table has to be made, and whose rows are found with
//! the indexes of the tables.
//!
//! It is done only where the two are the same to the last thing: the rows and
//! their order, the names of the columns, and what is refused and when it
//! fails. Where that is not known the query is left as it is written. The rest
//! of the query may then name columns of the tables that the one inside does
//! not give, so that each name is looked up in what it gives first.

use std::borrow::Cow;
use std::cell::RefCell;

use sqlparser::ast::{
    self, Expr, JoinConstraint, JoinOperator, Query, SelectItem, SetExpr, TableFactor,
};

use super::{
    any_table, condition::called, contains_window, inside_mut, is_advanced_query, one_chain,
    query_references_qualifier, select_of_values, subqueries_in, table_factor_qual,
};
use crate::core::{
    condition::Condition,
    error_handling::FerrousDBError,
    query::Select,
    row::ROW_ID,
    scalar::{AsWritten, Column, Names, Scalar},
};

/// The names of the columns of a table or view, where they are known.
pub(super) type Columns<'a> = &'a dyn Fn(&str) -> Option<Vec<String>>;

/// A query as one `SELECT` of tables, if all it has that is not that can be
/// put inside of it. Nothing is known of the tables: one that could hide a
/// mistake, as a column that is given and not read, is left as it is.
pub(crate) fn as_one_select(query: &Query) -> Option<Select> {
    let merged = merged(query, None)?;
    match is_advanced_query(&merged) {
        true => None,
        false => Select::from_ast(&merged).ok(),
    }
}

/// A query with those that it reads inside of it, if any can be.
pub(super) fn merged(query: &Query, columns: Option<Columns>) -> Option<Query> {
    if query.with.is_none() && !reads_a_query(&query.body) {
        return None;
    }
    let mut merged = query.clone();
    merge_query(&mut merged, &[], columns).then_some(merged)
}

/// Whether there is a query in a `FROM` of this one.
fn reads_a_query(body: &SetExpr) -> bool {
    let mut left = vec![body];
    while let Some(body) = left.pop() {
        match body {
            SetExpr::Select(select) => {
                if any_table(&select.from, &mut |table, _| {
                    matches!(table, TableFactor::Derived { .. })
                }) {
                    return true;
                }
            }
            SetExpr::Query(query) if query.with.is_some() => return true,
            SetExpr::Query(query) => left.push(&query.body),
            SetExpr::SetOperation {
                left: one, right, ..
            } => left.extend([one.as_ref(), right.as_ref()]),
            _ => {}
        }
    }
    false
}

/// What the table of a query without a name is called.
const NO_NAME: &str = "__ferrous_q";

/// What a name of a `WITH` stands for.
#[derive(Clone)]
struct Named {
    name: String,
    /// The query, if it may be put where the name is read, and the names that
    /// the `WITH` gives to its columns.
    query: Option<(Query, Vec<String>)>,
}

/// Merges what a query reads, and says whether anything was. `around` has the
/// names of the queries around it.
fn merge_query(query: &mut Query, around: &[Named], columns: Option<Columns>) -> bool {
    let mut is_changed = false;
    let mut known = around.to_vec();
    let mut was_read = Vec::new();
    if let Some(with) = &mut query.with {
        if with.recursive {
            return false;
        }
        was_read.extend(with.cte_tables.iter().enumerate().map(|(at, one)| {
            let name = &one.alias.name.value;
            let after = &with.cte_tables[at + 1..];
            reads_in(&query.body, name) || after.iter().any(|one| reads(&one.query, name))
        }));
        // What is read by a name of outside is left where it is.
        known.iter_mut().for_each(|named| named.query = None);
        let names = with
            .cte_tables
            .iter()
            .map(|one| one.alias.name.value.clone());
        let names: Vec<String> = names.collect();
        for (at, one) in with.cte_tables.iter_mut().enumerate() {
            is_changed |= merge_query(&mut one.query, &known, columns);
            // A table that has the name of this one or of one after it would
            // be another where this one is read.
            let is_apart = names[at..].iter().all(|name| !reads(&one.query, name));
            let renamed = one.alias.columns.iter().map(|name| name.value.clone());
            known.push(Named {
                name: names[at].clone(),
                query: is_apart.then(|| (one.query.as_ref().clone(), renamed.collect())),
            });
        }
    }

    // A chain of set operators is as deep as it is long.
    let mut order_by = query.order_by.as_mut();
    let mut left = Some(query.body.as_mut());
    while let Some(body) = left.take() {
        is_changed |= match body {
            SetExpr::Select(select) => {
                merge_select(select, order_by.as_deref_mut(), &known, columns)
            }
            SetExpr::Query(query) => merge_query(query, &known, columns),
            SetExpr::SetOperation {
                left: one, right, ..
            } => {
                order_by = None;
                left = Some(one.as_mut());
                match right.as_mut() {
                    SetExpr::Select(select) => merge_select(select, None, &known, columns),
                    SetExpr::Query(query) => merge_query(query, &known, columns),
                    _ => false,
                }
            }
            _ => false,
        };
    }

    // One that was read and that nothing reads any more is not to be run.
    if let Some(with) = &mut query.with {
        let keys = query.order_by.iter().flat_map(|by| &by.exprs);
        let in_order_by: Vec<&Query> = keys.flat_map(|by| subqueries_in(&by.expr)).collect();
        for at in (0..with.cte_tables.len()).rev() {
            let name = &with.cte_tables[at].alias.name.value;
            let after = with.cte_tables[at + 1..]
                .iter()
                .map(|one| one.query.as_ref());
            let mut others = after.chain(in_order_by.iter().copied());
            if was_read[at]
                && !reads_in(&query.body, name)
                && !others.any(|query| reads(query, name))
            {
                with.cte_tables.remove(at);
            }
        }
        if with.cte_tables.is_empty() {
            query.with = None;
        }
    }
    is_changed
}

/// Whether a query reads a table by this name, in any part of it.
fn reads(query: &Query, name: &str) -> bool {
    let with = query.with.iter().flat_map(|with| &with.cte_tables);
    with.into_iter().any(|one| reads(&one.query, name)) || reads_in(&query.body, name)
}

fn reads_in(body: &SetExpr, name: &str) -> bool {
    let mut left = vec![body];
    while let Some(body) = left.pop() {
        let select = match body {
            SetExpr::Select(select) => select,
            SetExpr::Query(query) => {
                if reads(query, name) {
                    return true;
                }
                continue;
            }
            SetExpr::SetOperation {
                left: one, right, ..
            } => {
                left.extend([one.as_ref(), right.as_ref()]);
                continue;
            }
            SetExpr::Values(values) => {
                let mut all = values.rows.iter().flatten().flat_map(subqueries_in);
                if all.any(|query| reads(query, name)) {
                    return true;
                }
                continue;
            }
            _ => continue,
        };
        let mut expressions: Vec<&Expr> = Vec::new();
        let in_from = any_table(&select.from, &mut |table, join| {
            expressions.extend(join.and_then(on_of));
            match table {
                TableFactor::Table { name: read, .. } => {
                    read.0.last().is_some_and(|read| read.value == name)
                }
                TableFactor::Derived { subquery, .. } => reads(subquery, name),
                _ => false,
            }
        });
        expressions.extend(select.projection.iter().filter_map(|item| match item {
            SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => Some(expr),
            _ => None,
        }));
        expressions.extend(select.selection.iter().chain(&select.having));
        if let ast::GroupByExpr::Expressions(keys, _) = &select.group_by {
            expressions.extend(keys);
        }
        let mut inside = expressions.into_iter().flat_map(subqueries_in);
        if in_from || inside.any(|query| reads(query, name)) {
            return true;
        }
    }
    false
}

/// The condition that a join is made on, if it has one that is written so.
pub(super) fn on_of(join: &JoinOperator) -> Option<&Expr> {
    match join {
        JoinOperator::Inner(JoinConstraint::On(on))
        | JoinOperator::LeftOuter(JoinConstraint::On(on))
        | JoinOperator::RightOuter(JoinConstraint::On(on))
        | JoinOperator::FullOuter(JoinConstraint::On(on)) => Some(on),
        _ => None,
    }
}

/// Merges what a `SELECT` has in its `FROM`, and says whether anything was.
fn merge_select(
    select: &mut ast::Select,
    order_by: Option<&mut ast::OrderBy>,
    known: &[Named],
    columns: Option<Columns>,
) -> bool {
    let mut is_changed = false;
    let mut tables: Vec<&mut TableFactor> = Vec::new();
    for from in &mut select.from {
        tables.push(&mut from.relation);
        tables.extend(from.joins.iter_mut().map(|join| &mut join.relation));
    }
    while let Some(table) = tables.pop() {
        match table {
            TableFactor::Derived { subquery, .. } => {
                is_changed |= merge_query(subquery, known, columns);
            }
            TableFactor::NestedJoin {
                table_with_joins: inner,
                ..
            } => {
                tables.push(&mut inner.relation);
                tables.extend(inner.joins.iter_mut().map(|join| &mut join.relation));
            }
            _ => {}
        }
    }
    let order = order_by.as_deref().map(|by| by.exprs.as_slice());
    if let Some((merged, order)) = with_inner_queries(select, order.unwrap_or(&[]), known, columns)
    {
        *select = merged;
        if let Some(by) = order_by {
            by.exprs = order;
        }
        is_changed = true;
    }
    is_changed
}

/// A query that is read in a `FROM`, as what to write in its place.
struct Inner {
    /// Its tables, with the names that they have in the `SELECT` around it.
    tables: ast::TableWithJoins,
    /// The columns that it gives: the name of each, and what it is.
    columns: Vec<(String, Expr)>,
    /// What its rows have to be.
    condition: Option<Expr>,
    /// All the columns of its tables, if they are known.
    all: Option<Vec<String>>,
}

/// A table of a `FROM`.
struct Place<'a> {
    table: &'a TableFactor,
    join: Option<&'a JoinOperator>,
    qualifier: String,
    inner: Option<Inner>,
}

/// A `SELECT` and the keys of its `ORDER BY`, with the queries of its `FROM`
/// that can be inside of it there.
fn with_inner_queries(
    select: &ast::Select,
    order_by: &[ast::OrderByExpr],
    known: &[Named],
    columns: Option<Columns>,
) -> Option<(ast::Select, Vec<ast::OrderByExpr>)> {
    let chain = one_chain(&select.from).ok()??;
    let joined = chain.joins.iter();
    let joined = joined.map(|join| (&join.relation, Some(&join.join_operator)));
    let mut places = Vec::new();
    for (table, join) in std::iter::once((&chain.relation, None)).chain(joined) {
        match join {
            None | Some(JoinOperator::CrossJoin) => {}
            Some(JoinOperator::Inner(JoinConstraint::On(_)))
            | Some(JoinOperator::LeftOuter(JoinConstraint::On(_))) => {}
            Some(_) => return None,
        }
        // One without a name cannot be named, unless it is not alone, where it
        // is before the names of columns that another table has too.
        let qualifier = match table_factor_qual(table) {
            None if chain.joins.is_empty() => NO_NAME.to_string(),
            qualifier => qualifier?,
        };
        let inner = match table {
            TableFactor::Derived {
                lateral: false,
                subquery,
                alias,
            } => {
                let renamed = alias.iter().flat_map(|alias| &alias.columns);
                let renamed = renamed.map(|name| name.value.clone());
                let renamed: Vec<String> = renamed.collect();
                Inner::read(subquery, &renamed, &qualifier, known, columns)
            }
            TableFactor::Table { .. } => {
                let name = plain_table(table).map(|(name, _)| name);
                let named = known.iter().rfind(|one| Some(one.name.as_str()) == name);
                let query = named.and_then(|named| named.query.as_ref());
                query.and_then(|(query, renamed)| {
                    Inner::read(query, renamed, &qualifier, known, columns)
                })
            }
            _ => None,
        };
        places.push(Place {
            table,
            join,
            qualifier,
            inner,
        });
    }
    leave_what_may_fail(select, &mut places);
    if places.iter().all(|place| place.inner.is_none()) {
        return None;
    }

    let merging = Merging {
        is_single: places.len() == 1,
        is_still_single: places.len() == 1
            && (places[0].inner.as_ref()).is_some_and(|inner| inner.tables.joins.is_empty()),
        read: RefCell::new(vec![Vec::new(); places.len()]),
        known,
        columns,
        places: &places,
    };
    let mut merged = select.clone();
    let names = merging.items(&mut merged.projection)?;
    if let ast::GroupByExpr::Expressions(keys, _) = &mut merged.group_by {
        for key in keys {
            merging.replace(key, true)?;
        }
    } else {
        return None;
    }
    if let Some(having) = &mut merged.having {
        merging.replace(having, true)?;
    }
    let mut order = order_by.to_vec();
    for by in &mut order {
        // As in standard SQL, a bare name is one of the select list first.
        let is_of_list = match &by.expr {
            Expr::Identifier(name) => names.has(&name.value)?,
            _ => false,
        };
        if contains_window(&by.expr) {
            return None;
        }
        if !is_of_list {
            merging.replace(&mut by.expr, true)?;
        }
    }

    let mut conditions = Vec::new();
    let mut tables: Vec<ast::Join> = Vec::new();
    for place in &places {
        let mut on = match place.join.and_then(on_of) {
            Some(on) => {
                let mut on = on.clone();
                merging.replace(&mut on, false)?;
                Some(on)
            }
            None => None,
        };
        let is_left = matches!(place.join, Some(JoinOperator::LeftOuter(_)));
        let (first, others, condition) = match &place.inner {
            None => (Cow::Borrowed(place.table), [].as_slice(), None),
            Some(inner) => (
                Cow::Borrowed(&inner.tables.relation),
                inner.tables.joins.as_slice(),
                inner.condition.clone(),
            ),
        };
        if is_left {
            on = all_of(condition.into_iter().chain(on));
        } else {
            conditions.extend(condition);
            if !others.is_empty() {
                conditions.extend(on.take());
            }
        }
        tables.push(ast::Join {
            relation: first.into_owned(),
            global: false,
            join_operator: match (on, is_left) {
                (Some(on), true) => JoinOperator::LeftOuter(JoinConstraint::On(on)),
                (Some(on), false) => JoinOperator::Inner(JoinConstraint::On(on)),
                (None, _) => JoinOperator::CrossJoin,
            },
        });
        tables.extend(others.iter().cloned());
    }
    if let Some(condition) = &mut merged.selection {
        merging.replace(condition, false)?;
        conditions.push(condition.clone());
    }
    merged.selection = all_of(conditions);
    let mut tables = tables.into_iter();
    merged.from = vec![ast::TableWithJoins {
        relation: tables.next()?.relation,
        joins: tables.collect(),
    }];

    // A column that is given and never read may be of no table, which is told
    // when the query is run as it is written.
    let read = merging.read.into_inner();
    let mut all = places.iter().zip(&read).filter_map(|(place, read)| {
        let columns = &place.inner.as_ref()?.columns;
        Some((0..columns.len()).all(|at| read.contains(&at)))
    });
    if columns.is_none() && !all.all(|is_read| is_read) {
        return None;
    }
    Some((merged, order))
}

/// Leaves as they are the queries whose condition would be tested after what
/// may fail, or beside it: a statement fails for the same rows as it is
/// written, and those that the query leaves out are not among them.
fn leave_what_may_fail(select: &ast::Select, places: &mut [Place]) {
    let ons = places.iter().filter_map(|place| place.join.and_then(on_of));
    let on_may_fail = ons.into_iter().any(may_fail);
    let where_may_fail = select.selection.as_ref().is_some_and(may_fail);
    for place in places {
        let Some(inner) = &place.inner else {
            continue;
        };
        let is_several = !inner.tables.joins.is_empty();
        let is_left = matches!(place.join, Some(JoinOperator::LeftOuter(_)));
        let has_on = place.join.and_then(on_of).is_some();
        let is_left_as_it_is = (is_left && is_several)
            || (on_may_fail && (is_several || inner.condition.is_some()))
            || (where_may_fail && !is_left && (inner.condition.is_some() || is_several && has_on));
        if is_left_as_it_is {
            place.inner = None;
        }
    }
}

/// Whether a condition may fail for some row, or is not known not to. A
/// subquery in it is run before any row is looked at.
fn may_fail(condition: &Expr) -> bool {
    let mut condition = condition.clone();
    let mut left = vec![&mut condition];
    while let Some(expr) = left.pop() {
        match expr {
            Expr::Subquery(_) | Expr::Exists { .. } => {
                *expr = Expr::Value(ast::Value::Null);
            }
            Expr::InSubquery { expr: of, .. } => {
                let of = of.as_ref().clone();
                *expr = Expr::IsNull(Box::new(of));
                left.push(expr);
            }
            _ => match inside_mut(expr) {
                Some(inside) => left.extend(inside),
                None => return true,
            },
        }
    }
    !is_sure(&condition)
}

/// Whether a condition without subqueries gives the same whenever it is
/// computed, and never fails.
fn is_sure(condition: &Expr) -> bool {
    Condition::from_expr(condition, &AsWritten { groups: false })
        .is_ok_and(|condition| condition.never_fails() && condition.volatile().is_none())
}

/// The name and the alias of a table with nothing else written of it.
pub(super) fn plain_table(table: &TableFactor) -> Option<(&str, Option<&str>)> {
    let TableFactor::Table { name, alias, .. } = table else {
        return None;
    };
    let [name] = name.0.as_slice() else {
        return None;
    };
    let alias = alias.as_ref().map(|alias| alias.name.value.as_str());
    let mut same = called(&name.value, alias.unwrap_or_default());
    if let TableFactor::Table {
        name: written,
        alias: named,
        ..
    } = &mut same
    {
        written.0[0] = name.clone();
        match (named, table) {
            (
                Some(named),
                TableFactor::Table {
                    alias: Some(of), ..
                },
            ) => {
                named.name = of.name.clone();
            }
            (named, _) => *named = None,
        }
    }
    (same == *table).then_some((name.value.as_str(), alias))
}

/// All of some conditions, if there are any.
pub(super) fn all_of(conditions: impl IntoIterator<Item = Expr>) -> Option<Expr> {
    let in_brackets = |expr: Expr| match expr {
        Expr::BinaryOp {
            op: ast::BinaryOperator::Or | ast::BinaryOperator::Xor,
            ..
        } => Expr::Nested(Box::new(expr)),
        expr => expr,
    };
    let mut conditions = conditions.into_iter().peekable();
    let first = conditions.next()?;
    if conditions.peek().is_none() {
        return Some(first);
    }
    Some(
        conditions.fold(in_brackets(first), |before, one| Expr::BinaryOp {
            left: Box::new(before),
            op: ast::BinaryOperator::And,
            right: Box::new(in_brackets(one)),
        }),
    )
}

fn column_of(qualifier: &str, name: &ast::Ident) -> Expr {
    let qualifier = match qualifier.contains('.') {
        true => ast::Ident::with_quote('"', qualifier),
        false => ast::Ident::new(qualifier),
    };
    Expr::CompoundIdentifier(vec![qualifier, name.clone()])
}

impl Inner {
    /// Reads a query that is called `qualifier` where it is read, if it is a
    /// `SELECT` with nothing but columns, tables and a `WHERE` that never
    /// fails.
    fn read(
        query: &Query,
        renamed: &[String],
        qualifier: &str,
        known: &[Named],
        schema: Option<Columns>,
    ) -> Option<Inner> {
        let Query {
            with: None,
            body,
            order_by: None,
            limit: None,
            limit_by,
            offset: None,
            fetch: None,
            locks,
            for_clause: None,
            settings: None,
            format_clause: None,
        } = query
        else {
            return None;
        };
        let SetExpr::Select(select) = body.as_ref() else {
            return None;
        };
        if !limit_by.is_empty() || !locks.is_empty() {
            return None;
        }
        let mut rest = select.as_ref().clone();
        let projection = std::mem::take(&mut rest.projection);
        let from = std::mem::take(&mut rest.from);
        let condition = rest.selection.take();
        if rest != select_of_values(&[]) {
            return None;
        }

        let mut tables = one_chain(&from).ok()??.into_owned();
        let is_single = tables.joins.is_empty();
        // Each table: how it is called inside, how it is after, its columns.
        let mut names: Vec<(String, String, Option<Vec<String>>)> = Vec::new();
        let joined = tables.joins.iter_mut().map(|join| &mut join.relation);
        for table in std::iter::once(&mut tables.relation).chain(joined) {
            let (name, alias) = plain_table(table)?;
            let called_inside = alias.unwrap_or(name).to_string();
            let called_after = match is_single {
                true => qualifier.to_string(),
                false => format!("{qualifier}.{called_inside}"),
            };
            if names.iter().any(|(name, ..)| *name == called_inside) {
                return None;
            }
            let columns = columns_of(name, known, schema);
            let TableFactor::Table { alias, .. } = table else {
                return None;
            };
            let quoted = match called_after.contains('.') {
                true => ast::Ident::with_quote('"', &called_after),
                false => ast::Ident::new(&called_after),
            };
            *alias = Some(ast::TableAlias {
                name: quoted,
                columns: Vec::new(),
            });
            names.push((called_inside, called_after, columns));
        }

        let find = |column: &[ast::Ident]| -> Option<Expr> {
            let (of, name) = match column {
                [name] if is_single => (names.first()?, name),
                [name] => {
                    let mut of = None;
                    for one in &names {
                        if one.2.as_ref()?.contains(&name.value) {
                            match of {
                                None => of = Some(one),
                                Some(_) => return None,
                            }
                        }
                    }
                    (of?, name)
                }
                [table, name] => (names.iter().find(|one| one.0 == table.value)?, name),
                _ => return None,
            };
            let is_there = match &of.2 {
                Some(columns) => columns.contains(&name.value),
                None => schema.is_none(),
            };
            (is_there && name.value != ROW_ID).then(|| column_of(&of.1, name))
        };
        let of_tables = |expr: &mut Expr| -> Option<()> {
            let mut left = vec![&mut *expr];
            while let Some(expr) = left.pop() {
                match expr {
                    Expr::Identifier(name) => *expr = find(std::slice::from_ref(name))?,
                    Expr::CompoundIdentifier(parts) => *expr = find(parts)?,
                    _ => left.extend(inside_mut(expr)?),
                }
            }
            is_sure(expr).then_some(())
        };

        for join in &mut tables.joins {
            match &mut join.join_operator {
                JoinOperator::CrossJoin => {}
                JoinOperator::Inner(JoinConstraint::On(on))
                | JoinOperator::LeftOuter(JoinConstraint::On(on)) => of_tables(on)?,
                _ => return None,
            }
        }
        let condition = match condition {
            Some(mut condition) => {
                of_tables(&mut condition)?;
                Some(condition)
            }
            None => None,
        };

        let mut columns: Vec<(String, Expr)> = Vec::new();
        for item in projection {
            let (name, of) = match &item {
                SelectItem::UnnamedExpr(Expr::Identifier(name)) => {
                    (name, find(std::slice::from_ref(name))?)
                }
                SelectItem::UnnamedExpr(Expr::CompoundIdentifier(parts)) => {
                    (parts.last()?, find(parts)?)
                }
                SelectItem::ExprWithAlias { expr, alias } => match expr {
                    Expr::Identifier(name) => (alias, find(std::slice::from_ref(name))?),
                    Expr::CompoundIdentifier(parts) => (alias, find(parts)?),
                    _ => return None,
                },
                SelectItem::Wildcard(options) => {
                    if *options != ast::WildcardAdditionalOptions::default() {
                        return None;
                    }
                    for (_, after, all) in &names {
                        columns.extend(all.as_ref()?.iter().map(|name| {
                            let of = column_of(after, &ast::Ident::with_quote('"', name));
                            (name.clone(), of)
                        }));
                    }
                    continue;
                }
                _ => return None,
            };
            columns.push((name.value.clone(), of));
        }
        if !renamed.is_empty() {
            if renamed.len() != columns.len() {
                return None;
            }
            for ((name, _), renamed) in columns.iter_mut().zip(renamed) {
                name.clone_from(renamed);
            }
        }
        // A name that is given twice is ambiguous where it is read, and one
        // that is that of the ids of a table would be of none.
        let is_twice = |(at, (name, _)): (usize, &(String, Expr))| {
            name == ROW_ID || columns[..at].iter().any(|(before, _)| before == name)
        };
        if columns.iter().enumerate().any(is_twice) {
            return None;
        }
        let all = names.iter().map(|(_, _, columns)| columns.clone());
        let all: Option<Vec<Vec<String>>> = all.collect();
        Some(Inner {
            tables,
            columns,
            condition,
            all: all.map(|all| all.concat()),
        })
    }
}

/// The columns of a table that is read by this name, unless it is one of a
/// `WITH`, which there is no table of.
fn columns_of(name: &str, known: &[Named], schema: Option<Columns>) -> Option<Vec<String>> {
    match known.iter().any(|one| one.name == name) {
        true => None,
        false => schema?(name),
    }
}

/// What puts names of columns of the tables in the place of those that the
/// queries gave.
struct Merging<'a> {
    places: &'a [Place<'a>],
    known: &'a [Named],
    columns: Option<Columns<'a>>,
    /// Whether the `FROM` has one table, as it is written and after.
    is_single: bool,
    is_still_single: bool,
    /// The columns that were read of each query.
    read: RefCell<Vec<Vec<usize>>>,
}

/// The names of the columns of a result.
struct Given {
    names: Vec<String>,
    /// Those that have the one of their table before them if another column,
    /// which is not known, has the same.
    maybe: Vec<String>,
}

impl Given {
    /// Whether a column has this name, if that is known.
    fn has(&self, name: &str) -> Option<bool> {
        match self.names.iter().any(|one| one == name) {
            true => Some(true),
            false if self.maybe.iter().any(|one| one == name) => None,
            false => Some(false),
        }
    }
}

/// The names as [`Select`] reads them: of a table that is alone, without it.
struct NamesOf {
    is_single: bool,
}

impl Names for NamesOf {
    fn column(&self, parts: &[ast::Ident]) -> Result<Column, FerrousDBError> {
        let column = AsWritten { groups: true }.column(parts)?;
        Ok(match self.is_single {
            true => Column::named(column.name),
            false => column,
        })
    }

    fn has_groups(&self) -> bool {
        true
    }
}

impl Merging<'_> {
    /// Replaces the names in an expression. `None` if what one of them stands
    /// for is not known, or is nothing. `has_list` says whether it may also be
    /// one of the select list, which then is left as it is.
    fn replace(&self, expr: &mut Expr, has_list: bool) -> Option<()> {
        let mut left = vec![expr];
        while let Some(expr) = left.pop() {
            match expr {
                Expr::Identifier(name) => {
                    if let Some(column) = self.unqualified(name, has_list)? {
                        *expr = column;
                    }
                }
                Expr::CompoundIdentifier(parts) => {
                    let [table, name] = parts.as_slice() else {
                        return None;
                    };
                    let mut places = self.places.iter();
                    let at = places.position(|one| one.qualifier == table.value)?;
                    if self.places[at].inner.is_some() {
                        *expr = self.given(at, &name.value)?;
                    }
                }
                Expr::Subquery(subquery) | Expr::Exists { subquery, .. } => {
                    self.reads_nothing_merged(subquery)?;
                }
                Expr::InSubquery {
                    expr: of, subquery, ..
                } => {
                    self.reads_nothing_merged(subquery)?;
                    left.push(of);
                }
                _ if matches!(expr, Expr::Function(function) if function.over.is_some()) => {
                    return None;
                }
                _ => left.extend(inside_mut(expr)?),
            }
        }
        Some(())
    }

    fn reads_nothing_merged(&self, subquery: &Query) -> Option<()> {
        let mut merged = self.places.iter().filter(|place| place.inner.is_some());
        (!merged.any(|place| query_references_qualifier(subquery, &place.qualifier))).then_some(())
    }

    /// What a column that the query at `at` gives is.
    fn given(&self, at: usize, name: &str) -> Option<Expr> {
        let inner = self.places[at].inner.as_ref()?;
        let column = inner.columns.iter().position(|(given, _)| given == name)?;
        self.read.borrow_mut()[at].push(column);
        Some(inner.columns[column].1.clone())
    }

    /// What a name without that of a table is, or `Some(None)` if it is one of
    /// the select list.
    fn unqualified(&self, name: &ast::Ident, has_list: bool) -> Option<Option<Expr>> {
        let mut found = None;
        for (at, place) in self.places.iter().enumerate() {
            let has = match &place.inner {
                Some(inner) => inner.columns.iter().any(|(given, _)| *given == name.value),
                None => self.columns_of(place)?.contains(&name.value),
            };
            if has && found.replace(at).is_some() {
                return None;
            }
        }
        if let Some(at) = found {
            return Some(Some(match self.places[at].inner {
                Some(_) => self.given(at, &name.value)?,
                None => column_of(&self.places[at].qualifier, name),
            }));
        }
        // One of the select list would be a column of a table that the query
        // does not give, if there is one with its name.
        let mut inner = self.places.iter().filter_map(|place| place.inner.as_ref());
        let is_hidden = inner.any(|inner| match &inner.all {
            Some(all) => all.contains(&name.value),
            None => true,
        });
        (has_list && !is_hidden && name.value != ROW_ID).then_some(None)
    }

    fn columns_of(&self, place: &Place) -> Option<Vec<String>> {
        let (name, _) = plain_table(place.table)?;
        columns_of(name, self.known, self.columns)
    }

    /// Replaces the names in a select list, in which the columns keep the
    /// names that they had. It gives those.
    fn items(&self, items: &mut Vec<SelectItem>) -> Option<Given> {
        // What each is, the name that it had, and whether it was given one.
        let mut all: Vec<(SelectItem, String, bool)> = Vec::new();
        let mut is_known = true;
        for item in std::mem::take(items) {
            match item {
                SelectItem::Wildcard(ref options) => {
                    if *options != ast::WildcardAdditionalOptions::default() {
                        return None;
                    }
                    for at in 0..self.places.len() {
                        is_known &= self.all_of(at, &mut all)?;
                    }
                }
                SelectItem::QualifiedWildcard(ref name, ref options) => {
                    let [name] = name.0.as_slice() else {
                        return None;
                    };
                    if *options != ast::WildcardAdditionalOptions::default() {
                        return None;
                    }
                    let mut places = self.places.iter();
                    let at = places.position(|one| one.qualifier == name.value)?;
                    is_known &= self.all_of(at, &mut all)?;
                }
                SelectItem::UnnamedExpr(mut expr) => {
                    let name = self.name_of(&expr, self.is_single)?;
                    self.replace(&mut expr, false)?;
                    all.push((SelectItem::UnnamedExpr(expr), name, false));
                }
                SelectItem::ExprWithAlias { mut expr, alias } => {
                    self.replace(&mut expr, false)?;
                    let name = alias.value.clone();
                    all.push((SelectItem::ExprWithAlias { expr, alias }, name, true));
                }
            }
        }

        // A name that is there twice has that of its table before it, which
        // only one that was given to it can have when the table is another.
        let names: Vec<String> = all.iter().map(|(_, name, _)| name.clone()).collect();
        let mut given = Given {
            names: Vec::new(),
            maybe: Vec::new(),
        };
        for (item, name, is_named) in all {
            let SelectItem::UnnamedExpr(expr) = item else {
                items.push(item);
                given.names.push(name);
                continue;
            };
            let is_column = matches!(expr, Expr::Identifier(_) | Expr::CompoundIdentifier(_));
            let times = names.iter().filter(|one| **one == name).count();
            match is_column && !self.is_single {
                true if times > 1 => {}
                true if !is_known => given.maybe.push(name.clone()),
                _ => given.names.push(name.clone()),
            }
            let is_same = match is_column {
                true => {
                    let table = match &expr {
                        Expr::CompoundIdentifier(parts) => parts.first().map(|one| &one.value),
                        _ => None,
                    };
                    let mut tables = self.places.iter();
                    column_name(&expr) == Some(name.as_str())
                        && self.is_single == self.is_still_single
                        && tables.any(|place| Some(&place.qualifier) == table)
                }
                false => self.name_of(&expr, self.is_still_single)? == name,
            };
            if is_same || is_named {
                items.push(SelectItem::UnnamedExpr(expr));
                continue;
            }
            if is_column && !self.is_single && (!is_known || times > 1) {
                return None;
            }
            items.push(SelectItem::ExprWithAlias {
                expr,
                alias: ast::Ident::with_quote('"', name),
            });
        }
        Some(given)
    }

    /// The name that the result gives to an expression.
    fn name_of(&self, expr: &Expr, is_single: bool) -> Option<String> {
        if let Some(name) = column_name(expr) {
            return Some(name.to_string());
        }
        // The name of one with a subquery is how that is written.
        if !subqueries_in(expr).is_empty() {
            return Some(expr.to_string());
        }
        let scalar = Scalar::from_expr(expr, &NamesOf { is_single }).ok()?;
        Some(scalar.plain())
    }

    /// Adds the columns of the table at `at` to a select list, and says whether
    /// it is known which they are.
    fn all_of(&self, at: usize, items: &mut Vec<(SelectItem, String, bool)>) -> Option<bool> {
        let place = &self.places[at];
        if let Some(inner) = &place.inner {
            for (name, _) in &inner.columns {
                let item = SelectItem::UnnamedExpr(self.given(at, name)?);
                items.push((item, name.clone(), false));
            }
            return Some(true);
        }
        let all = self.columns_of(place);
        let Some(all) = all else {
            let qualifier = ast::ObjectName(vec![ast::Ident::new(&place.qualifier)]);
            let options = ast::WildcardAdditionalOptions::default();
            let star = SelectItem::QualifiedWildcard(qualifier, options);
            items.push((star, String::new(), true));
            return Some(false);
        };
        items.extend(all.into_iter().map(|name| {
            let column = column_of(&place.qualifier, &ast::Ident::with_quote('"', &name));
            (SelectItem::UnnamedExpr(column), name, false)
        }));
        Some(true)
    }
}

fn column_name(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Identifier(name) => Some(&name.value),
        Expr::CompoundIdentifier(parts) => parts.last().map(|name| name.value.as_str()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{EvalCtx, Tables};
    use super::*;
    use crate::core::{db::FerrousDB, parser::limits, query::ResultSet};

    fn query_in(sql: &str) -> Query {
        limits::parse_within_limits(sql, |parser| {
            let statements = parser.parse_statements();
            statements.map_err(|err| FerrousDBError::ParseError(err.to_string()))
        })
        .map(|mut statements| match statements.pop() {
            Some(ast::Statement::Query(query)) => *query,
            other => panic!("{sql}: {other:?}"),
        })
        .unwrap_or_else(|err| panic!("{sql}: {err}"))
    }

    fn shop() -> FerrousDB {
        let mut db = FerrousDB::in_memory();
        for sql in [
            "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER, t TEXT)",
            "CREATE TABLE b (id INTEGER PRIMARY KEY, x INTEGER, y INTEGER)",
            "CREATE TABLE c (k INTEGER, y INTEGER, n INTEGER)",
            "INSERT INTO a VALUES (1, 5, 'p'), (2, NULL, 'q'), (3, 0, NULL), (4, 2, 'p')",
            "INSERT INTO b VALUES (1, 1, 2), (2, 5, NULL), (3, NULL, 0), (5, 2, 9223372036854775807)",
            "INSERT INTO c VALUES (1, 2, 0), (2, 2, 3), (NULL, 0, 1), (4, NULL, 5), (2, 5, NULL)",
            "CREATE INDEX b_x ON b (x)",
        ] {
            db.execute(sql).unwrap();
        }
        db
    }

    fn run(db: &FerrousDB, query: &Query, merges: bool) -> Result<ResultSet, String> {
        let mut ctx = EvalCtx::new(Tables::lent(db));
        ctx.merges = merges;
        let found = ctx.eval_query(query);
        found
            .map(|found| found.result)
            .map_err(|err| err.to_string())
    }

    /// Runs a query as it is written and merged, and says whether it could be
    /// made one `SELECT`.
    fn same_both_ways(db: &FerrousDB, sql: &str) -> (bool, bool) {
        let query = query_in(sql);
        super::super::validate_query(&query).unwrap_or_else(|err| panic!("{sql}: {err}"));
        let written = run(db, &query, false);
        let check = |found: Result<ResultSet, String>, how: &str| match (&written, found) {
            (Ok(written), Ok(found)) => assert_eq!(
                (&written.columns, &written.rows),
                (&found.columns, &found.rows),
                "{how}: {sql}"
            ),
            (Err(_), Err(_)) => {}
            (written, found) => panic!("{how}: {sql}\n{written:?}\n{found:?}"),
        };
        check(run(db, &query, true), "merged");
        let one = as_one_select(&query);
        if let Some(select) = &one {
            check(
                db.select(select).map_err(|err| err.to_string()),
                "one SELECT",
            );
        }
        let schema = |name: &str| {
            let columns = &db.tables.get(name)?.schema;
            Some(columns.iter().map(|column| column.name.clone()).collect())
        };
        (one.is_some(), merged(&query, Some(&schema)).is_some())
    }

    #[test]
    fn a_query_that_only_chooses_rows_and_columns_is_put_inside() {
        let db = shop();
        for sql in [
            "WITH w AS (SELECT id, x FROM a WHERE x > 1) SELECT id, x + 1 FROM w",
            "WITH w AS (SELECT id, x FROM a WHERE x > 1) SELECT w.id, b.y FROM w, b WHERE b.x = w.x",
            "WITH w (p, q) AS (SELECT id, x FROM a) SELECT q, p FROM w ORDER BY p DESC LIMIT 2",
            "WITH v AS (SELECT id, x FROM a), w AS (SELECT id AS i, x FROM v) SELECT i, x FROM w",
            "WITH w AS (SELECT id, x FROM a) SELECT l.id, r.x, r.id, l.x FROM w l JOIN w r ON r.x = l.id",
            "SELECT COUNT(*), SUM(x) FROM (SELECT x FROM a WHERE x IS NOT NULL)",
            "SELECT * FROM (SELECT id AS i, x AS z FROM a) q",
            "SELECT b.id, q.z FROM b LEFT JOIN (SELECT id, x AS z FROM a WHERE x > 1) q ON q.id = b.id",
            "SELECT q.n, COUNT(*) FROM b, (SELECT a.id, c.n FROM a JOIN c ON c.k = a.id WHERE c.y = 2) q \
             WHERE q.id = b.id GROUP BY q.n HAVING COUNT(*) > 0 ORDER BY q.n",
            "SELECT z + 1 FROM (SELECT x AS z FROM (SELECT x FROM a WHERE x > 0) p) q WHERE z < 9",
        ] {
            assert!(same_both_ways(&db, sql).0, "{sql}");
        }
        // What the tables have is known only when it is run.
        for sql in [
            "WITH w AS (SELECT * FROM a WHERE x > 1) SELECT COUNT(*) FROM w",
            "WITH w AS (SELECT id, x FROM a) SELECT id FROM w",
            "SELECT t, y FROM (SELECT id, t FROM a) p, c WHERE id = k",
            "WITH w AS (SELECT id, x FROM a WHERE x > 1) SELECT id, x FROM w WHERE id IN (SELECT k FROM c)",
        ] {
            assert_eq!(same_both_ways(&db, sql), (false, true), "{sql}");
        }
    }

    #[test]
    fn a_query_that_another_would_be_is_left_as_it_is() {
        let db = shop();
        for sql in [
            // A column that is not there, which only the query says.
            "WITH w AS (SELECT id, zz FROM a) SELECT id FROM w",
            "SELECT id, t FROM (SELECT id FROM a) q",
            // What fails only for rows that the query leaves out.
            "SELECT y + 1 FROM (SELECT y FROM b WHERE id < 5) q WHERE y + 1 > 0",
            "SELECT q.id FROM c JOIN (SELECT id, y FROM b WHERE id < 5) q ON q.y + 1 > c.k",
            "SELECT id, x FROM (SELECT id, x FROM a WHERE x + 1 > 0) q",
            // A name of the select list that the table has a column of.
            "SELECT id AS t, COUNT(*) FROM (SELECT id FROM a) q GROUP BY t",
            // Rows that are not those of the table.
            "SELECT id FROM (SELECT DISTINCT id FROM a) q",
            "SELECT id FROM (SELECT id FROM a LIMIT 1) q",
            "SELECT x FROM (SELECT x FROM a GROUP BY x) q",
            "SELECT q.id FROM b RIGHT JOIN (SELECT id FROM a) q ON q.id = b.id",
            "SELECT b.id, q.id, q.n FROM b LEFT JOIN (SELECT a.id, c.n FROM a, c WHERE a.id = c.k) q \
             ON q.id = b.id",
            "SELECT rowid FROM (SELECT x FROM a) q",
            "WITH a AS (SELECT id FROM a WHERE id > 1) SELECT id FROM a",
        ] {
            assert_eq!(same_both_ways(&db, sql), (false, false), "{sql}");
        }
    }

    /// Random queries with others inside. The seed is in the message of one
    /// that fails.
    #[test]
    fn merged_queries_give_what_they_give_as_they_are_written() {
        let db = shop();
        let from_env = |name: &str| std::env::var(name).ok().and_then(|text| text.parse().ok());
        let seed: u64 = from_env("FERROUS_TEST_SEED").unwrap_or(20270101);
        let rounds: u64 = from_env("FERROUS_TEST_ROUNDS").unwrap_or(1);
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut below = move |most: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 33) as usize % most
        };
        let (mut ones, mut partly) = (0, 0);
        for _ in 0..1500 * rounds {
            let sql = random_query(&mut below);
            let (one, any) = same_both_ways(&db, &sql);
            ones += usize::from(one);
            partly += usize::from(any);
        }
        assert!(
            ones > 100 && partly > 400,
            "{ones} and {partly}, seed {seed}"
        );
    }

    fn random_query(below: &mut dyn FnMut(usize) -> usize) -> String {
        const TABLES: [(&str, [&str; 3]); 3] = [
            ("a", ["id", "x", "t"]),
            ("b", ["id", "x", "y"]),
            ("c", ["k", "y", "n"]),
        ];
        type Below<'a> = &'a mut dyn FnMut(usize) -> usize;
        fn pick<'t, T: ?Sized>(below: Below, of: &[&'t T]) -> &'t T {
            of[below(of.len())]
        }
        // A condition on a column, which fails for some value now and then.
        fn test(below: Below, column: &str) -> String {
            if column.ends_with('t') {
                let tests = ["= 'p'", "IS NULL", "<> 'q'", "LIKE 'p%'"];
                return format!("{column} {}", pick(below, &tests));
            }
            let tests = [
                "= 2",
                "> 1",
                "< 5",
                "IS NULL",
                "IS NOT NULL",
                "IN (1, 2, 5)",
                "BETWEEN 0 AND 2",
                "<> 0",
                "+ 1 > 2",
                "* 3 < 9",
                "= 2 OR 1 = 0",
            ];
            format!("{column} {}", pick(below, &tests))
        }
        // A query of one or two tables, and the names that it gives.
        fn inner(below: Below) -> (String, Vec<String>) {
            let first = TABLES[below(3)];
            let second = (below(3) == 0).then(|| TABLES[below(3)]);
            let all: Vec<String> = match second {
                None => first.1.iter().map(|name| name.to_string()).collect(),
                Some(second) => (first.1.iter().map(|name| format!("l.{name}")))
                    .chain(second.1.iter().map(|name| format!("r.{name}")))
                    .collect(),
            };
            let mut names: Vec<String> = Vec::new();
            let mut items = Vec::new();
            for column in &all {
                if below(3) == 0 {
                    continue;
                }
                let plain = column.rsplit('.').next().unwrap().to_string();
                if names.contains(&plain) || below(5) == 0 {
                    let name = format!("z{}", names.len());
                    items.push(format!("{column} AS {name}"));
                    names.push(name);
                } else {
                    items.push(column.clone());
                    names.push(plain);
                }
            }
            if items.is_empty() || second.is_none() && below(6) == 0 {
                match second {
                    None => {
                        items = vec!["*".to_string()];
                        names = all.clone();
                    }
                    Some(_) => {
                        items = vec![format!("{} AS z", all[0])];
                        names = vec!["z".to_string()];
                    }
                }
            }
            let from = match second {
                None => first.0.to_string(),
                Some(second) => {
                    let on = format!("l.{} = r.{}", first.1[below(2)], second.1[below(2)]);
                    match below(3) {
                        0 => format!("{} l, {} r", first.0, second.0),
                        1 => format!("{} l JOIN {} r ON {on}", first.0, second.0),
                        _ => format!("{} l LEFT JOIN {} r ON {on}", first.0, second.0),
                    }
                }
            };
            let mut sql = format!("SELECT {} FROM {from}", items.join(", "));
            if below(2) == 0 {
                let column = all[below(all.len())].clone();
                sql += &format!(" WHERE {}", test(below, &column));
            }
            if below(12) == 0 {
                sql += " LIMIT 3";
            }
            (sql, names)
        }

        let mut with = Vec::new();
        let mut tables: Vec<(String, Vec<String>)> = Vec::new();
        for at in 0..1 + below(3) {
            let (sql, names) = inner(below);
            let qualifier = format!("q{at}");
            tables.push(match below(4) {
                0 | 1 => {
                    with.push(format!("w{at} AS ({sql})"));
                    (format!("w{at} AS {qualifier}"), names)
                }
                2 => (format!("({sql}) AS {qualifier}"), names),
                _ => {
                    let table = TABLES[below(3)];
                    let names = table.1.iter().map(|name| name.to_string());
                    (format!("{} AS {qualifier}", table.0), names.collect())
                }
            });
        }
        let is_alone = tables.len() == 1;
        let mut columns = Vec::new();
        for (at, (_, names)) in tables.iter().enumerate() {
            for name in names {
                let others = tables.iter().filter(|(_, names)| names.contains(name));
                let bare = below(4) == 0 && (is_alone || others.count() == 1);
                columns.push(match bare {
                    true => name.clone(),
                    false => format!("q{at}.{name}"),
                });
            }
        }
        let number = |column: &String| !column.ends_with('t');
        let numbers: Vec<String> = columns.iter().filter(|one| number(one)).cloned().collect();
        let mut from = tables[0].0.clone();
        for (at, (table, names)) in tables.iter().enumerate().skip(1) {
            let on = match below(8) {
                0 => format!("q{at}.{} IS NOT NULL", names[0]),
                1 => format!("q{at}.{} + 1 > 0 OR 1 = 1", names[0]),
                _ => {
                    let before = &tables[at - 1].1;
                    let before = &before[below(before.len())];
                    let this = &names[below(names.len())];
                    match (number(before), number(this)) {
                        (true, true) => format!("q{}.{before} = q{at}.{this}", at - 1),
                        _ => "1 = 1".to_string(),
                    }
                }
            };
            from += &match below(4) {
                0 | 1 => format!(", {table}"),
                2 => format!(" JOIN {table} ON {on}"),
                _ => format!(" LEFT JOIN {table} ON {on}"),
            };
        }

        let mut sql = match with.is_empty() {
            true => String::new(),
            false => format!("WITH {} ", with.join(", ")),
        };
        let mut tail = String::new();
        if below(2) == 0 {
            let column = columns[below(columns.len())].clone();
            tail += &format!(" WHERE {}", test(below, &column));
            if below(3) == 0 && !numbers.is_empty() {
                let column = numbers[below(numbers.len())].clone();
                tail += &match below(3) {
                    0 => format!(" AND {column} IN (SELECT k FROM c)"),
                    1 => format!(" AND NOT {}", test(below, &column).replace(" OR 1 = 0", "")),
                    _ => format!(" AND {}", test(below, &column)),
                };
            }
        }
        if below(4) == 0 && !numbers.is_empty() {
            let key = columns[below(columns.len())].clone();
            let sum = numbers[below(numbers.len())].clone();
            let (name, by) = match below(3) {
                0 => (" AS g", "g"),
                1 => (" AS t", "t"),
                _ => ("", "1"),
            };
            sql += &format!("SELECT {key}{name}, COUNT(*), MAX({sum}) FROM {from}{tail}");
            sql += &format!(
                " GROUP BY {} ORDER BY {by}, 2, 3",
                if below(2) == 0 { &key } else { by }
            );
            return sql;
        }
        let mut items = Vec::new();
        for _ in 0..1 + below(3) {
            let column = columns[below(columns.len())].clone();
            items.push(match below(8) {
                0 => "*".to_string(),
                1 => format!("q{}.*", below(tables.len())),
                2 if number(&column) => format!("{column} + 1"),
                3 => format!("{column} AS n"),
                4 => format!("COALESCE({column}, NULL)"),
                _ => column,
            });
        }
        let distinct = if below(8) == 0 { "DISTINCT " } else { "" };
        sql += &format!("SELECT {distinct}{} FROM {from}{tail}", items.join(", "));
        if below(4) == 0 {
            let by = match below(3) {
                0 => "1".to_string(),
                1 => "n".to_string(),
                _ => columns[below(columns.len())].clone(),
            };
            sql += &format!(" ORDER BY {by}");
        }
        if below(6) == 0 {
            sql += " LIMIT 4";
        }
        sql
    }
}
