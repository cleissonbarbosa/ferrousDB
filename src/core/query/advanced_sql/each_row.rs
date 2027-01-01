//! A `SELECT` whose subqueries read its row, run on the pages of a database.
//!
//! What a subquery gives for a row is a column of a table beside that of the
//! `SELECT`, and what it reads of the row is one of a table beside its own: each
//! is then a `SELECT` of tables, which is planned once. See
//! [`ForEach`](crate::core::paged_join::ForEach), which runs them.
//!
//! Where that is not known to give what running them one row after the other as
//! they are written does, or anything fails, this gives nothing, and they are run
//! in that way.

use std::collections::{HashMap, HashSet};

use sqlparser::ast::{
    self, Expr, Query, SelectItem as AstSelectItem, SetExpr, TableWithJoins, Value,
};

use super::{
    apply_result_order_by, condition::called, contains_aggregate, expr_has_advanced,
    has_correlated_subquery, has_window_functions, query_of, query_references_qualifier,
    single_from_target, subst_outer_in_query, ByKey, EvalCtx, Evaluated,
};
use crate::core::{
    join::{Source, Sources},
    list::Given,
    paged_join::{Around, Asks, WithSubqueries},
    query::{Prepared, ResultSet, Select, SelectItem, Term},
    table::{ColumnSchema, Table},
};

/// The subqueries of a `SELECT` that read its row.
struct Lifting<'a> {
    /// How its table is called.
    qualifier: &'a str,
    /// What the columns of the table are in a subquery.
    around: HashMap<String, Expr>,
    subqueries: Vec<Around>,
    /// The table that what they give is in.
    of: &'static str,
    /// Whether one of them has another, that was run.
    has_given: bool,
    /// Whether one is asked for its rows as what has a value that a column of
    /// the table has: those values can be listed.
    has_list: bool,
}

fn column(table: &str, name: &str) -> Expr {
    Expr::CompoundIdentifier(vec![ast::Ident::new(table), ast::Ident::new(name)])
}

impl EvalCtx<'_> {
    /// What `sel` gives, if it is one of a table of a database that is kept in
    /// pages and can be run there.
    pub(super) fn eval_each_row(
        &mut self,
        sel: &ast::Select,
        outer_query: &Query,
    ) -> Option<Evaluated> {
        if !self.tables.may_run_each() {
            return None;
        }
        // Their values are in it only while they are here.
        let mut given = Vec::new();
        let asked = self.with_subqueries(sel, outer_query, &mut given)?;
        // What others gave is of this time that it is run.
        let is_all = self.depth == 1 && outer_query.with.is_none() && !asked.has_given;
        let found = self.tables.for_each(asked, is_all)?;
        Some(Evaluated::typed(found, Vec::new()))
    }

    fn with_subqueries(
        &mut self,
        sel: &ast::Select,
        outer_query: &Query,
        given: &mut Vec<Given>,
    ) -> Option<WithSubqueries> {
        let (table, alias) = single_from_target(sel)?;
        let (columns, _) = self.tables.stored_table(&table)?;
        let qualifier = alias.as_deref().unwrap_or(&table);
        // One that gives another value each time is run as it is written.
        if sel.to_string().to_ascii_uppercase().contains("RANDOM") {
            return None;
        }
        let around = columns.iter().enumerate();
        let around = around.map(|(at, one)| {
            let inside = column(Around::TABLE, &Around::column(at));
            (one.name.clone(), inside)
        });
        let mut lifting = Lifting {
            qualifier,
            around: around.collect(),
            subqueries: Vec::new(),
            of: WithSubqueries::TABLES[0],
            has_given: false,
            has_list: false,
        };
        let mut once = sel.clone();
        if let Some(condition) = &mut once.selection {
            self.lift(condition, &mut lifting, given)?;
        }
        let asked = std::mem::take(&mut lifting.subqueries);
        lifting.of = WithSubqueries::TABLES[1];
        for item in &mut once.projection {
            if let AstSelectItem::UnnamedExpr(expr) | AstSelectItem::ExprWithAlias { expr, .. } =
                item
            {
                self.lift(expr, &mut lifting, given)?;
            }
        }
        // One that is where nothing here looks is still to be run.
        let subqueries = [asked, lifting.subqueries];
        if subqueries.iter().all(Vec::is_empty) || has_correlated_subquery(&once) {
            return None;
        }
        let names = names_of(sel, qualifier, columns)?;
        if expr_of(sel).any(|expr| super::expr_has_correlated_subquery(expr, qualifier)) {
            if expr_of(sel).any(contains_aggregate) {
                return None;
            }
            // Its rows are ordered by what they have.
            let mut none = ResultSet {
                columns: names.clone(),
                rows: Vec::new(),
            };
            if let Some(order) = &outer_query.order_by {
                apply_result_order_by(&mut none, &order.exprs).ok()?;
            }
        }

        // The others give the same for every row.
        let all = once.selection.iter().chain(expr_of(&once));
        let mut has_given = all.into_iter().any(expr_has_advanced);
        if let Some(condition) = &mut once.selection {
            self.rewrite_subqueries_in_expr(condition, Some(given))
                .ok()?;
        }
        let mut projection = Vec::with_capacity(once.projection.len());
        for mut item in std::mem::take(&mut once.projection) {
            match &mut item {
                AstSelectItem::UnnamedExpr(expr) | AstSelectItem::ExprWithAlias { expr, .. } => {
                    self.rewrite_subqueries_in_expr(expr, None).ok()?;
                    projection.push(item);
                }
                // `*` is the columns of the table, and not those beside them.
                AstSelectItem::Wildcard(options) | AstSelectItem::QualifiedWildcard(_, options) => {
                    if *options != ast::WildcardAdditionalOptions::default() {
                        return None;
                    }
                    let all = columns.iter().map(|one| column(qualifier, &one.name));
                    projection.extend(all.map(AstSelectItem::UnnamedExpr));
                }
            }
        }
        once.projection = projection;
        for (list, name) in subqueries.iter().zip(WithSubqueries::TABLES) {
            if !list.is_empty() {
                once.from.push(table_called(name));
            }
        }
        let query = Query {
            order_by: outer_query.order_by.clone(),
            limit: outer_query.limit.clone(),
            offset: outer_query.offset.clone(),
            ..query_of(SetExpr::Select(Box::new(once)))
        };
        has_given |= lifting.has_given;
        Some(WithSubqueries {
            select: Select::from_ast(&query).ok()?,
            subqueries,
            names,
            has_given,
            has_list: lifting.has_list,
            once: None,
        })
    }

    /// Puts a column of what the subqueries give in the place of each of those
    /// in `expr` that reads the row. `None` if one is not run here.
    fn lift(
        &mut self,
        expr: &mut Expr,
        lifting: &mut Lifting,
        given: &mut Vec<Given>,
    ) -> Option<()> {
        let reads_row = |query: &Query| query_references_qualifier(query, lifting.qualifier);
        let subquery = match expr {
            Expr::Exists { subquery, negated } if reads_row(subquery) => {
                let negated = *negated;
                let names = lifting.around.keys().cloned().collect::<Vec<_>>();
                let by = ByKey::read(subquery, lifting.qualifier, &names, &[]);
                lifting.has_list |= !negated
                    && by.is_some_and(|by| by.keys.len() == 1 && by.gives_without_failing());
                self.around(subquery, Some(negated), lifting, given)?
            }
            Expr::Subquery(subquery) if reads_row(subquery) => {
                self.around(subquery, None, lifting, given)?
            }
            Expr::Exists { .. } | Expr::Subquery(_) => return Some(()),
            Expr::InSubquery { expr, subquery, .. } => {
                return match reads_row(subquery) {
                    true => None,
                    false => self.lift(expr, lifting, given),
                };
            }
            _ => {
                for one in super::inside_mut(expr).unwrap_or_default() {
                    self.lift(one, lifting, given)?;
                }
                return Some(());
            }
        };
        let name = WithSubqueries::column(lifting.subqueries.len());
        *expr = column(lifting.of, &name);
        lifting.subqueries.push(subquery);
        Some(())
    }

    /// A subquery as a `SELECT` of the row around it and its own tables: an
    /// `EXISTS`, which may be `negated`, or one that has a value.
    fn around(
        &mut self,
        subquery: &Query,
        exists: Option<bool>,
        lifting: &mut Lifting,
        given: &mut Vec<Given>,
    ) -> Option<Around> {
        let mut query = subquery.clone();
        subst_outer_in_query(&mut query, lifting.qualifier, &lifting.around);
        if query.with.is_some() || query_references_qualifier(&query, lifting.qualifier) {
            return None;
        }
        let SetExpr::Select(select) = query.body.as_mut() else {
            return None;
        };
        if has_window_functions(select) {
            return None;
        }
        let is_grouped = select.group_by != ast::GroupByExpr::Expressions(Vec::new(), Vec::new())
            || select.having.is_some()
            || expr_of(select).any(contains_aggregate);
        let gives_columns = select.projection.iter().all(|item| match item {
            AstSelectItem::Wildcard(_) | AstSelectItem::QualifiedWildcard(..) => true,
            AstSelectItem::UnnamedExpr(expr) | AstSelectItem::ExprWithAlias { expr, .. } => {
                matches!(expr, Expr::Value(_) | Expr::CompoundIdentifier(_))
            }
        });
        // What a row has is not asked, nor in which order they come.
        if exists.is_some() && !is_grouped && select.distinct.is_none() && gives_columns {
            let one = Expr::Value(Value::Number("1".to_string(), false));
            select.projection = vec![AstSelectItem::UnnamedExpr(one)];
            query.order_by = None;
        }
        let others = select.selection.iter().chain(&select.having);
        lifting.has_given |= others.chain(expr_of(select)).any(expr_has_advanced);
        for expr in select.selection.iter_mut().chain(&mut select.having) {
            self.rewrite_subqueries_in_expr(expr, Some(given)).ok()?;
        }
        for item in &mut select.projection {
            if let AstSelectItem::UnnamedExpr(expr) | AstSelectItem::ExprWithAlias { expr, .. } =
                item
            {
                self.rewrite_subqueries_in_expr(expr, None).ok()?;
            }
        }
        select.from.insert(0, table_called(Around::TABLE));
        let select = Select::from_ast(&query).ok()?;
        // The rows that it keeps are not of a row of the first tables.
        if select.joins.iter().any(|join| join.kind.keeps_the_right()) {
            return None;
        }
        // A table that the query made has the name before one of the database.
        let is_stored = |name: &str| self.tables.stored_table(name).is_some();
        if !select.relations().skip(1).all(|one| is_stored(&one.table)) {
            return None;
        }
        Some(Around {
            asks: match exists {
                Some(negated) => Asks::Exists { negated },
                None if only_counts(&select) => Asks::Count,
                None => Asks::Value,
            },
            columns: (0..lifting.around.len()).collect(),
            select,
        })
    }
}

fn table_called(name: &str) -> TableWithJoins {
    TableWithJoins {
        relation: called(name, name),
        joins: Vec::new(),
    }
}

/// What a `SELECT` computes for what it gives.
fn expr_of(sel: &ast::Select) -> impl Iterator<Item = &Expr> {
    sel.projection.iter().filter_map(|item| match item {
        AstSelectItem::UnnamedExpr(expr) | AstSelectItem::ExprWithAlias { expr, .. } => Some(expr),
        _ => None,
    })
}

/// Whether all that a `SELECT` gives is how many rows its tables have for it.
fn only_counts(select: &Select) -> bool {
    let counts = |item: &SelectItem| match item {
        SelectItem::Term {
            term: Term::Expr(expr),
            ..
        } => expr.eq_ignore_ascii_case("COUNT(*)"),
        _ => false,
    };
    matches!(select.items.as_slice(), [item] if counts(item))
        && select.group_by.is_empty()
        && select.having.is_none()
        && select.order_by.is_empty()
        && !select.distinct
        && select.limit.is_none()
        && select.offset == 0
}

/// How the columns of what `sel` gives are called: those with a subquery as
/// they are written, if they are given no name, and the others as they are in a
/// `SELECT` of its table without the first.
fn names_of(sel: &ast::Select, qualifier: &str, columns: &[ColumnSchema]) -> Option<Vec<String>> {
    let is_written = |item: &AstSelectItem| match item {
        AstSelectItem::UnnamedExpr(expr) => expr_has_advanced(expr).then(|| expr.to_string()),
        AstSelectItem::ExprWithAlias { expr, alias } => {
            expr_has_advanced(expr).then(|| alias.value.clone())
        }
        _ => None,
    };
    // Most often each column has a name of its own.
    let own = |expr: &Expr| {
        let name = match expr {
            Expr::Identifier(name) => name,
            Expr::CompoundIdentifier(parts) => parts.last()?,
            _ => return None,
        };
        let called = |column: &&ColumnSchema| column.name.eq_ignore_ascii_case(&name.value);
        columns.iter().find(called).map(|one| one.name.clone())
    };
    let mut simple = Vec::with_capacity(sel.projection.len());
    for item in &sel.projection {
        simple.push(match item {
            AstSelectItem::ExprWithAlias { alias, .. } => Some(alias.value.clone()),
            AstSelectItem::UnnamedExpr(expr) => is_written(item).or_else(|| own(expr)),
            _ => None,
        });
    }
    let simple: Option<Vec<String>> = simple.into_iter().collect();
    if let Some(names) = simple {
        let mut told = HashSet::new();
        if names.iter().all(|name| told.insert(name.to_lowercase())) {
            return Some(names);
        }
    }
    let others = sel
        .projection
        .iter()
        .filter(|one| is_written(one).is_none());
    let others: Vec<AstSelectItem> = others.cloned().collect();
    let mut found = Vec::new();
    if !others.is_empty() {
        let plain = ast::Select {
            projection: others,
            selection: None,
            distinct: None,
            ..sel.clone()
        };
        let plain = Select::from_ast(&query_of(SetExpr::Select(Box::new(plain)))).ok()?;
        let table = Table::new(qualifier.to_string(), columns.to_vec());
        let sources = Sources::new(vec![Source {
            qualifier: qualifier.to_string(),
            table: std::borrow::Cow::Owned(table),
            indexes: Vec::new(),
            rows_known: true,
        }]);
        let prepared = Prepared::new(&plain, &sources).ok()?;
        let named = prepared.columns(&sources);
        found.extend(named.map(|(name, _)| name.to_string()));
    }
    let mut found = found.into_iter();
    let mut names = Vec::new();
    for item in &sel.projection {
        match (is_written(item), item) {
            (Some(name), _) => names.push(name),
            (None, AstSelectItem::Wildcard(_) | AstSelectItem::QualifiedWildcard(..)) => {
                names.extend(found.by_ref().take(columns.len()));
            }
            _ => names.extend(found.next()),
        }
    }
    Some(names)
}
