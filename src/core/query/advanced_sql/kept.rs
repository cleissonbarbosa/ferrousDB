//! A query with `WITH`, `UNION`, a subquery or a window function that is read
//! once and run many times.
//!
//! Running one that finds a few rows by their keys takes less time than its
//! text takes to read, so a connection keeps what it read of it. What it then
//! knows of the database, which another change of the database makes another,
//! is kept beside it: the [`Parts`] of the query, each with how it is run.

use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex, PoisonError},
};

use sqlparser::ast::{
    self, Expr, JoinOperator, ObjectName, Query, SelectItem, SetExpr, Statement, TableAlias,
    TableFactor,
};
use sqlparser::tokenizer::Token;

use super::{
    any_table, expr_has_advanced, inside, is_advanced_query, limits,
    merge::{self, on_of},
    one_chain, query_of, validate_query, EvalCtx, Evaluated, Stored, Tables,
};
use crate::core::{
    error_handling::FerrousDBError,
    paged_join::Again,
    query::{ResultSet, Select},
    view::View,
};

/// The most levels that an expression has in a query that is kept, and the
/// most queries that are inside one another there.
const LEVELS: (usize, usize) = (12, 3);
const PART_PREFIX: &str = "__ferrous_part_";

/// A query that was read, and is run on the stack of the caller: starting a
/// thread for another takes longer than most queries.
pub(crate) struct ReadQuery {
    query: Query,
    /// Names in the statement that a derived table must not take.
    reserved: HashSet<String>,
}

impl ReadQuery {
    /// Reads `sql`, which has to be one query. There is `None` of one that may
    /// not fit the stack of the caller, where it would be dropped as well.
    pub(crate) fn of(sql: &str) -> Result<Option<ReadQuery>, FerrousDBError> {
        let mut reserved = HashSet::new();
        let query = limits::parse_tokens(
            sql,
            |tokens| {
                for token in &tokens {
                    if let Token::Word(word) = &token.token {
                        if word.value.starts_with(PART_PREFIX) {
                            reserved.insert(word.value.clone());
                        }
                    }
                }
                Ok(tokens)
            },
            |parser| {
                let statements = parser.parse_statements();
                let statements =
                    statements.map_err(|err| FerrousDBError::ParseError(err.to_string()));
                let mut statements = statements?.into_iter();
                let (Some(Statement::Query(query)), None) = (statements.next(), statements.next())
                else {
                    return Err(FerrousDBError::ParseError(
                        "Expected a single SELECT query".to_string(),
                    ));
                };
                validate_query(&query)?;
                Ok(is_small(&query).then_some(*query))
            },
        )?;
        Ok(query.map(|query| ReadQuery { query, reserved }))
    }

    /// What it is in a database, for as long as that has the same tables.
    pub(crate) fn parts(&self, stored: &dyn Stored) -> Parts {
        let names = |name: &str| {
            let columns = stored.columns(name)?.iter();
            Some(columns.map(|column| column.name.clone()).collect())
        };
        let query = merge::merged(&self.query, Some(&names));
        let query = Box::new(query.unwrap_or_else(|| self.query.clone()));
        let mut reader = PartReader {
            parts: HashMap::new(),
            reserved: &self.reserved,
            next: 0,
        };
        read_parts(&query, &mut reader);
        Parts {
            only: !is_advanced_query(&query),
            query,
            parts: reader.parts,
        }
    }
}

/// All nested parts share one set of temporary tables. A table takes its
/// name before its plan is added to `parts`, even if the plan is not kept.
struct PartReader<'a> {
    parts: HashMap<usize, Box<Part>>,
    reserved: &'a HashSet<String>,
    next: usize,
}

impl PartReader<'_> {
    fn next_name(&mut self) -> String {
        loop {
            let name = format!("{PART_PREFIX}{}", self.next);
            self.next += 1;
            if !self.reserved.contains(&name) {
                return name;
            }
        }
    }
}

/// A query as one is run in a database, with the parts of it that are one
/// `SELECT` of tables.
pub(crate) struct Parts {
    query: Box<Query>,
    /// Whether it is one `SELECT` with nothing made for it.
    only: bool,
    /// By where each is in the query. Nothing else is there while it is kept.
    parts: HashMap<usize, Box<Part>>,
}

/// A part of a query that is one `SELECT` of tables, those of the database and
/// those that other parts of the query make.
pub(super) struct Part {
    pub(super) select: Select,
    /// The queries in its `FROM`, each with the name of the table that is made
    /// of it and with those of its columns, if it is given any.
    pub(super) made: Vec<(String, Box<Query>, Vec<String>)>,
    /// How it was run, and what the pages that it left at hand are as of.
    again: Mutex<Kept>,
}

type Kept = (Option<(u64, u32)>, Again);

fn place_of<T>(part: &T) -> usize {
    std::ptr::from_ref(part).addr()
}

impl Parts {
    /// The whole query, if it is one `SELECT` of tables of the database, with
    /// what it gives if it joins them.
    pub(crate) fn only_select(&self, stored: &dyn Stored) -> Option<(&Select, Option<ResultSet>)> {
        let part = self.only.then(|| self.at(self.query.as_ref())).flatten()?;
        if part.select.joins.is_empty() {
            return Some((&part.select, None));
        }
        let version = stored.version();
        let mut again = part.take(version);
        let found = stored.select_beside(&part.select, &[], true, &mut again);
        part.leave(version, again);
        Some((&part.select, found))
    }

    /// Runs it on a database that is kept in pages, as
    /// [`super::execute_advanced_sql_stored`] does.
    pub(crate) fn run(
        &self,
        views: HashMap<String, View>,
        stored: &dyn Stored,
    ) -> Result<ResultSet, FerrousDBError> {
        let mut tables = Tables::stored(views, stored);
        tables.parts = Some(self);
        let mut ctx = EvalCtx::new(tables);
        ctx.eval_query(&self.query).map(|found| found.result)
    }

    /// The part that is a query or what a `UNION` puts together.
    pub(super) fn at<T>(&self, part: &T) -> Option<&Part> {
        self.parts.get(&place_of(part)).map(Box::as_ref)
    }

    /// Whether what a query reads was put inside of it where that can be.
    pub(super) fn is_merged(&self, query: &Query) -> bool {
        std::ptr::eq(self.query.as_ref(), query) || self.at(query).is_some()
    }
}

impl Part {
    /// How it was run the last time, for who runs it next. Who comes in the
    /// meantime finds nothing and does without.
    pub(super) fn take(&self, version: Option<(u64, u32)>) -> Again {
        let mut kept = self.again.lock().unwrap_or_else(PoisonError::into_inner);
        let (of, mut again) = std::mem::take(&mut *kept);
        if of.is_none() || of != version {
            again.forget_pages();
        }
        again
    }

    pub(super) fn leave(&self, version: Option<(u64, u32)>, mut again: Again) {
        again.rest();
        let mut kept = self.again.lock().unwrap_or_else(PoisonError::into_inner);
        *kept = (version, again);
    }
}

/// Reads the parts of a query, and of those inside of it, that are one
/// `SELECT` of tables. One that cannot be read is told of when it is run.
fn read_parts(query: &Query, reader: &mut PartReader<'_>) {
    for one in query.with.iter().flat_map(|with| &with.cte_tables) {
        read_parts(&one.query, reader);
    }
    match query.body.as_ref() {
        SetExpr::Select(_) => {
            let bare = without_with(query);
            read_part(bare, place_of(query), reader);
        }
        SetExpr::Query(query) => read_parts(query, reader),
        body => {
            let mut left = vec![body];
            while let Some(body) = left.pop() {
                match body {
                    SetExpr::SetOperation {
                        left: one, right, ..
                    } => left.extend([one.as_ref(), right.as_ref()]),
                    SetExpr::Query(query) => read_parts(query, reader),
                    SetExpr::Select(_) => {
                        read_part(query_of(body.clone()), place_of(body), reader);
                    }
                    _ => {}
                }
            }
        }
    }
}

/// A query without its `WITH`.
fn without_with(query: &Query) -> Query {
    let Query {
        with: _,
        body,
        order_by,
        limit,
        limit_by,
        offset,
        fetch,
        locks,
        for_clause,
        settings,
        format_clause,
    } = query;
    Query {
        with: None,
        body: body.clone(),
        order_by: order_by.clone(),
        limit: limit.clone(),
        limit_by: limit_by.clone(),
        offset: offset.clone(),
        fetch: fetch.clone(),
        locks: locks.clone(),
        for_clause: for_clause.clone(),
        settings: settings.clone(),
        format_clause: format_clause.clone(),
    }
}

/// Reads a part, which is at this place, if it is one `SELECT` of tables.
fn read_part(mut query: Query, place: usize, reader: &mut PartReader<'_>) {
    let SetExpr::Select(select) = query.body.as_mut() else {
        return;
    };
    let mut expressions = Vec::new();
    expressions_of(select, &mut expressions);
    let joined = |join: &JoinOperator| {
        matches!(
            join,
            JoinOperator::CrossJoin | JoinOperator::Inner(_) | JoinOperator::LeftOuter(_)
        )
    };
    let is_more = expressions.into_iter().any(expr_has_advanced)
        || any_table(&select.from, &mut |_, join| {
            join.is_some_and(|join| !joined(join) || on_of(join).is_some_and(expr_has_advanced))
        });
    let Ok(chain) = one_chain(&select.from) else {
        return;
    };
    if is_more {
        return;
    }
    if let Some(chain) = chain {
        select.from = vec![chain.into_owned()];
    }
    let mut made = Vec::new();
    for from in &mut select.from {
        let joined = from.joins.iter_mut().map(|join| &mut join.relation);
        for table in std::iter::once(&mut from.relation).chain(joined) {
            let TableFactor::Derived {
                subquery, alias, ..
            } = table
            else {
                continue;
            };
            // It may be put inside of this one once it is known what the
            // tables that it reads have, which those of a `WITH` tell then.
            if picks_rows(subquery) {
                return;
            }
            let name = reader.next_name();
            let alias = alias.take();
            let columns = alias.iter().flat_map(|alias| &alias.columns);
            let columns = columns.map(|column| column.value.clone()).collect();
            let called = alias.map(|alias| TableAlias {
                name: alias.name,
                columns: Vec::new(),
            });
            let of = TableFactor::Table {
                name: ObjectName(vec![ast::Ident::new(name.clone())]),
                alias: called,
                args: None,
                with_hints: Vec::new(),
                version: None,
                with_ordinality: false,
                partitions: Vec::new(),
            };
            if let TableFactor::Derived { subquery, .. } = std::mem::replace(table, of) {
                made.push((name, subquery, columns));
            }
        }
    }
    let Ok(select) = Select::from_ast(&query) else {
        return;
    };
    for (_, query, _) in &made {
        read_parts(query, reader);
    }
    let part = Part {
        select,
        made,
        again: Mutex::default(),
    };
    reader.parts.insert(place, Box::new(part));
}

/// Whether a query only says which rows and columns of its tables it gives.
fn picks_rows(query: &Query) -> bool {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return false;
    };
    let mut expressions = Vec::new();
    expressions_of(select, &mut expressions);
    let is_grouped = select.group_by != ast::GroupByExpr::Expressions(Vec::new(), Vec::new())
        || select.having.is_some()
        || select.distinct.is_some()
        || expressions.into_iter().any(super::contains_aggregate);
    !is_grouped && query.with.is_none() && query.limit.is_none() && query.offset.is_none()
}

impl EvalCtx<'_> {
    /// What a part that was read before gives.
    pub(super) fn eval_part(&mut self, part: &Part) -> Result<Evaluated, FerrousDBError> {
        for (name, query, columns) in &part.made {
            let mut found = self.eval_query(query)?;
            self.type_columns(&mut found, |ctx| ctx.eval_query(query));
            self.insert_temp_table(name, found, Some(columns))?;
        }
        self.tables.evaluate_part(part)
    }
}

/// Whether a query has few levels. The measure of its text, which there is
/// before there is a tree, is only how many it may have: it counts each word
/// that is no name.
fn is_small(query: &Query) -> bool {
    let (most_levels, most_queries) = LEVELS;
    let mut queries = vec![(query, 1)];
    while let Some((query, depth)) = queries.pop() {
        if depth > most_queries {
            return false;
        }
        let with = query.with.iter().flat_map(|with| &with.cte_tables);
        queries.extend(with.map(|one| (one.query.as_ref(), depth + 1)));
        let keys = query.order_by.iter().flat_map(|by| &by.exprs);
        let mut expressions: Vec<&Expr> = keys.map(|by| &by.expr).collect();
        let mut bodies = vec![(query.body.as_ref(), 1)];
        while let Some((body, parts)) = bodies.pop() {
            if parts > most_levels {
                return false;
            }
            match body {
                SetExpr::Select(select) => {
                    any_table(&select.from, &mut |table, join| {
                        expressions.extend(join.and_then(on_of));
                        if let TableFactor::Derived { subquery, .. } = table {
                            queries.push((subquery, depth + 1));
                        }
                        false
                    });
                    expressions_of(select, &mut expressions);
                }
                SetExpr::Query(query) => queries.push((query, depth + 1)),
                SetExpr::SetOperation { left, right, .. } => {
                    bodies.extend([(left.as_ref(), parts + 1), (right.as_ref(), parts + 1)]);
                }
                SetExpr::Values(values) => expressions.extend(values.rows.iter().flatten()),
                _ => return false,
            }
        }
        let mut left: Vec<(&Expr, usize)> = expressions.into_iter().map(|one| (one, 1)).collect();
        while let Some((expr, level)) = left.pop() {
            if level > most_levels {
                return false;
            }
            match expr {
                Expr::Subquery(subquery) | Expr::Exists { subquery, .. } => {
                    queries.push((subquery, depth + 1));
                }
                Expr::InSubquery {
                    expr: of, subquery, ..
                } => {
                    queries.push((subquery, depth + 1));
                    left.push((of, level + 1));
                }
                _ => match inside(expr) {
                    Some(inside) => left.extend(inside.into_iter().map(|one| (one, level + 1))),
                    None => return false,
                },
            }
        }
    }
    true
}

/// The expressions of a `SELECT`, but for those of its `FROM`.
fn expressions_of<'a>(select: &'a ast::Select, expressions: &mut Vec<&'a Expr>) {
    expressions.extend(select.projection.iter().filter_map(|item| match item {
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => Some(expr),
        _ => None,
    }));
    expressions.extend(select.selection.iter().chain(&select.having));
    if let ast::GroupByExpr::Expressions(keys, _) = &select.group_by {
        expressions.extend(keys);
    }
}
