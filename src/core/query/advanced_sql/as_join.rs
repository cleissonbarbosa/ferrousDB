//! A `SELECT` of the rows that an `IN (SELECT ...)` has, as a join.
//!
//! `SELECT c.name FROM customers c WHERE c.id IN (SELECT o.customer FROM orders o
//! WHERE o.day = '2026-01-02')` gives the rows of `SELECT c.name FROM customers c,
//! orders o WHERE c.id = o.customer AND o.day = '2026-01-02'`, each of them once.
//! So no list is made, the tables are read in the order that costs least, and it
//! is all planned at once. See [`ForEach`](crate::core::paged_join::ForEach),
//! which runs it.
//!
//! Each name is looked up where it is written. One that is not found there, or
//! anything else that is not known to be the same, leaves it as it is written.

use sqlparser::ast::{self, Expr, Query, SelectItem as AstSelectItem, SetExpr, TableWithJoins};

use super::{
    condition::called,
    conjuncts, has_window_functions, inside_mut,
    merge::{all_of, plain_table},
    query_of, EvalCtx, Evaluated,
};
use crate::core::{
    join::{Source, Sources},
    paged_join::WithSubqueries,
    query::{Prepared, Select},
    table::{canonical_type, ColumnSchema, Table},
};

/// The tables of one `FROM`.
struct Scope<'s> {
    tables: Vec<Scoped<'s>>,
    /// The names that the `SELECT` gives to what it has.
    aliases: Vec<String>,
}

struct Scoped<'s> {
    /// What the table is, and what it is called there and where it is put.
    table: String,
    called: String,
    name: String,
    columns: &'s [ColumnSchema],
}

/// What a name that the `SELECT` gives to something stands for.
#[derive(Clone, Copy, PartialEq)]
enum Alias {
    /// That, as in an `ORDER BY`.
    Stays,
    /// It is not known which of the two it is.
    Refused,
}

impl EvalCtx<'_> {
    /// What `sel` gives, if that is the rows of tables of a database that is
    /// kept in pages which an `IN` has, and they are best read as a join.
    pub(super) fn eval_as_join(
        &mut self,
        sel: &ast::Select,
        outer_query: &Query,
    ) -> Option<Evaluated> {
        let parts = conjuncts(sel.selection.clone()?);
        if !parts.iter().any(is_in) || !self.tables.may_run_each() {
            return None;
        }
        let asked = self.as_join(sel, parts, outer_query)?;
        let is_all = self.depth == 1 && outer_query.with.is_none();
        let found = self.tables.for_each(asked, is_all)?;
        Some(Evaluated::typed(found, Vec::new()))
    }

    fn as_join(
        &self,
        sel: &ast::Select,
        parts: Vec<Expr>,
        outer_query: &Query,
    ) -> Option<WithSubqueries> {
        // One that gives another value each time is run as it is written.
        if has_window_functions(sel) || sel.to_string().to_ascii_uppercase().contains("RANDOM") {
            return None;
        }
        let [from] = sel.from.as_slice() else {
            return None;
        };
        let mut scope = self.scope_of(std::slice::from_ref(from), "")?;
        for item in &sel.projection {
            if let AstSelectItem::ExprWithAlias { alias, .. } = item {
                scope.aliases.push(alias.value.clone());
            }
        }
        let names = scope.names_of(sel)?;

        let mut once = sel.clone();
        once.from = vec![scope.put(from)?];
        // The scopes, of which the last ones are those of the subqueries.
        let tables = scope.tables.len();
        let mut scopes = vec![scope];
        let mut left: Vec<(usize, Expr)> = parts.into_iter().map(|part| (0, part)).collect();
        let mut conditions = Vec::with_capacity(left.len());
        while let Some((of, mut part)) = left.pop() {
            let Expr::InSubquery {
                expr,
                subquery,
                negated: false,
            } = &mut part
            else {
                scopes[of].qualify(&mut part, Alias::Refused)?;
                conditions.push(part);
                continue;
            };
            let kind = scopes[of].kind_of(expr)?;
            scopes[of].qualify(expr, Alias::Refused)?;
            let called = format!("__ferrous_in{}_", scopes.len());
            let inner = self.scope_of(from_of(subquery)?, &called)?;
            // An `ORDER BY` may say the name of one of its columns.
            let called = |name: &String| {
                let mut columns = inner.tables.iter().flat_map(|one| one.columns);
                columns.any(|column| column.name.eq_ignore_ascii_case(name))
            };
            if scopes[0].aliases.iter().any(called) {
                return None;
            }
            let SetExpr::Select(select) = subquery.body.as_mut() else {
                return None;
            };
            let (AstSelectItem::UnnamedExpr(given)
            | AstSelectItem::ExprWithAlias { expr: given, .. }) = select.projection.first_mut()?
            else {
                return None;
            };
            // An `=` says of two values of one type what an `IN` does.
            if inner.kind_of(given)? != kind {
                return None;
            }
            inner.qualify(given, Alias::Refused)?;
            conditions.push(Expr::BinaryOp {
                left: expr.clone(),
                op: ast::BinaryOperator::Eq,
                right: Box::new(given.clone()),
            });
            for from in &select.from {
                once.from.push(inner.put(from)?);
            }
            let inside = select.selection.take().map(conjuncts);
            left.extend(
                inside
                    .into_iter()
                    .flatten()
                    .map(|part| (scopes.len(), part)),
            );
            scopes.push(inner);
        }
        let scope = &scopes[0];
        once.selection = all_of(conditions);
        once.projection = scope.projection(std::mem::take(&mut once.projection))?;
        if let ast::GroupByExpr::Expressions(keys, _) = &mut once.group_by {
            for key in keys {
                scope.qualify(key, Alias::Refused)?;
            }
        }
        if let Some(having) = &mut once.having {
            scope.qualify(having, Alias::Refused)?;
        }
        let mut order_by = outer_query.order_by.clone();
        for key in order_by.iter_mut().flat_map(|order| &mut order.exprs) {
            scope.qualify(&mut key.expr, Alias::Stays)?;
        }
        let query = Query {
            order_by,
            limit: outer_query.limit.clone(),
            offset: outer_query.offset.clone(),
            ..query_of(SetExpr::Select(Box::new(once)))
        };
        Some(WithSubqueries {
            select: Select::from_ast(&query).ok()?,
            subqueries: Default::default(),
            names,
            has_given: false,
            has_list: false,
            once: Some(tables),
        })
    }

    /// The tables of a `FROM`, which are all of the database. Where they are put
    /// they are called what they are there, or `called` and their number.
    fn scope_of(&self, from: &[TableWithJoins], called: &str) -> Option<Scope<'_>> {
        let mut tables: Vec<Scoped> = Vec::new();
        for from in from {
            let joined = from.joins.iter().map(|join| &join.relation);
            for relation in std::iter::once(&from.relation).chain(joined) {
                let (table, alias) = plain_table(relation)?;
                let name = alias.unwrap_or(table);
                if tables.iter().any(|one| one.called == name) {
                    return None;
                }
                tables.push(Scoped {
                    table: table.to_string(),
                    called: name.to_string(),
                    name: match called {
                        "" => name.to_string(),
                        _ => format!("{called}{}", tables.len()),
                    },
                    columns: self.tables.stored_table(table)?.0,
                });
            }
        }
        Some(Scope {
            tables,
            aliases: Vec::new(),
        })
    }
}

/// Whether a part of a condition is that something is in what a query gives.
fn is_in(part: &Expr) -> bool {
    matches!(part, Expr::InSubquery { negated: false, .. })
}

/// The `FROM` of a query that only chooses the rows of tables and gives one
/// value of each.
fn from_of(query: &Query) -> Option<&[TableWithJoins]> {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return None;
    };
    // The values are the same however often each comes.
    let distinct = match &select.distinct {
        None => None,
        Some(ast::Distinct::Distinct) => Some(ast::Distinct::Distinct),
        Some(_) => return None,
    };
    let chooses = ast::Select {
        distinct,
        projection: select.projection.clone(),
        from: select.from.clone(),
        selection: select.selection.clone(),
        ..super::select_of_values(&[])
    };
    let same = query_of(SetExpr::Select(Box::new(chooses)));
    (select.projection.len() == 1 && same == *query).then_some(select.from.as_slice())
}

impl Scope<'_> {
    /// The table and the column that a name stands for.
    fn find(&self, expr: &Expr) -> Option<(&Scoped<'_>, &ColumnSchema)> {
        let (called, name) = match expr {
            Expr::Identifier(name) => (None, name),
            Expr::CompoundIdentifier(parts) => match parts.as_slice() {
                [called, name] => (Some(called), name),
                _ => return None,
            },
            _ => return None,
        };
        let tables = self.tables.iter();
        let mut found = tables
            .filter(|one| called.is_none_or(|called| one.called == called.value))
            .flat_map(|one| one.columns.iter().map(move |column| (one, column)))
            .filter(|(_, column)| column.name == name.value);
        let first = found.next()?;
        found.next().is_none().then_some(first)
    }

    /// The type of a column.
    fn kind_of(&self, expr: &Expr) -> Option<&'static str> {
        let (_, column) = self.find(expr)?;
        canonical_type(&column.data_type)
    }

    /// Writes the table of each column that `expr` names, as it is called where
    /// it is put.
    fn qualify(&self, expr: &mut Expr, alias: Alias) -> Option<()> {
        // A chain of operators is as deep as it is long.
        let mut left = vec![expr];
        while let Some(one) = left.pop() {
            match one {
                Expr::Identifier(name)
                    if (self.aliases.iter()).any(|one| one.eq_ignore_ascii_case(&name.value)) =>
                {
                    if alias == Alias::Refused {
                        return None;
                    }
                }
                Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
                    let (table, column) = self.find(one)?;
                    *one = column_of(&table.name, &column.name);
                }
                _ => left.extend(inside_mut(one)?),
            }
        }
        Some(())
    }

    /// A `FROM` with its tables called as they are where it is put.
    fn put(&self, from: &TableWithJoins) -> Option<TableWithJoins> {
        let mut from = from.clone();
        self.rename(&mut from.relation)?;
        for join in &mut from.joins {
            self.rename(&mut join.relation)?;
            let (ast::JoinOperator::Inner(on) | ast::JoinOperator::LeftOuter(on)) =
                &mut join.join_operator
            else {
                match join.join_operator {
                    ast::JoinOperator::CrossJoin => continue,
                    _ => return None,
                }
            };
            match on {
                ast::JoinConstraint::On(condition) => self.qualify(condition, Alias::Refused)?,
                ast::JoinConstraint::None => {}
                _ => return None,
            }
        }
        Some(from)
    }

    fn rename(&self, relation: &mut ast::TableFactor) -> Option<()> {
        let (table, alias) = plain_table(relation)?;
        let name = alias.unwrap_or(table);
        let one = self.tables.iter().find(|one| one.called == name)?;
        *relation = called(&one.table, &one.name);
        Some(())
    }

    /// What is given, where `*` is the columns of these tables alone.
    fn projection(&self, items: Vec<AstSelectItem>) -> Option<Vec<AstSelectItem>> {
        let mut projection = Vec::with_capacity(items.len());
        for mut item in items {
            let called = match &mut item {
                AstSelectItem::UnnamedExpr(expr) | AstSelectItem::ExprWithAlias { expr, .. } => {
                    self.qualify(expr, Alias::Refused)?;
                    projection.push(item);
                    continue;
                }
                AstSelectItem::Wildcard(options) if *options == Default::default() => None,
                AstSelectItem::QualifiedWildcard(name, options)
                    if *options == Default::default() =>
                {
                    match name.0.as_slice() {
                        [name] => Some(name.value.clone()),
                        _ => return None,
                    }
                }
                _ => return None,
            };
            let is_it = |one: &&Scoped| called.as_ref().is_none_or(|called| one.called == *called);
            let tables = self.tables.iter().filter(is_it);
            let all = tables.flat_map(|one| {
                let columns = one.columns.iter();
                columns.map(|column| column_of(&one.name, &column.name))
            });
            projection.extend(all.map(AstSelectItem::UnnamedExpr));
        }
        Some(projection)
    }

    /// How the columns are called of what `sel` gives of these tables.
    fn names_of(&self, sel: &ast::Select) -> Option<Vec<String>> {
        let plain = ast::Select {
            selection: None,
            ..sel.clone()
        };
        let plain = Select::from_ast(&query_of(SetExpr::Select(Box::new(plain)))).ok()?;
        let sources = self.tables.iter().map(|one| Source {
            qualifier: one.called.clone(),
            table: std::borrow::Cow::Owned(Table::new(one.table.clone(), one.columns.to_vec())),
            indexes: Vec::new(),
            rows_known: true,
        });
        let sources = Sources::new(sources.collect());
        let prepared = Prepared::new(&plain, &sources).ok()?;
        let names = prepared.columns(&sources);
        Some(names.map(|(name, _)| name.to_string()).collect())
    }
}

fn column_of(table: &str, name: &str) -> Expr {
    Expr::CompoundIdentifier(vec![ast::Ident::new(table), ast::Ident::new(name)])
}
