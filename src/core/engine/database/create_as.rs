//! `CREATE TABLE ... AS SELECT`: a table of what a query gives.
//!
//! A column has the type that the query tells: that of the column that it
//! shows, or of the expression that it is. So a table made of a query that
//! gives no row takes the same rows as one made of a query that gives many.
//! What the values are tells the type only where the query does not, as with a
//! `NULL` alone, or where a value is not of the type that it tells. With no
//! value either, it is TEXT.
//!
//! The rows go to the leaves of the tree of the new table as they are found,
//! see [`TableLoad`]: nobody else reads it yet, and it has no index, no
//! constraint and no trigger. Those of a `SELECT` that gives a row for each of
//! a table are not even made: what is stored of a column is stored again.

mod numbers;
mod rows;

use std::borrow::Cow;

use ferrous_storage::{record::ValueRef, PageReader, TableLoad};
use sqlparser::ast::{Query, SetExpr, SetOperator, SetQuantifier, Statement};

use self::rows::{NewRows, RowByRow};
use super::{
    check_free_name, copies_for, extended::execute_extended_paged, materialize_schema_only,
    Connection,
};
use crate::core::{
    advanced_sql::written,
    clock,
    condition::Condition,
    db::FerrousDB,
    error_handling::FerrousDBError,
    executor::execute_physical_plan,
    join::{Source, Sources},
    paged::{lent_value, CatalogState, PagedWriteTx},
    parser::{
        command::{Inserted, SQLCommand, SourceQuery},
        limits,
        sql_parser::parse_sql,
    },
    planner::{CostBasedPlanner, PhysicalPlan},
    query::{Output, Prepared, Relation, ResultSet, Select},
    row::{DataType, Real},
    table::{canonical_type, ColumnSchema},
};

// ---------------------------------------------------------------------------
// The types of the columns
// ---------------------------------------------------------------------------

/// The type of the values of a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Type {
    Integer,
    Text,
    Real,
    Blob,
    Boolean,
}

impl Type {
    fn named(name: &str) -> Option<Self> {
        Some(match canonical_type(name)? {
            "INTEGER" => Self::Integer,
            "TEXT" => Self::Text,
            "REAL" => Self::Real,
            "BLOB" => Self::Blob,
            "BOOLEAN" => Self::Boolean,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Integer => "INTEGER",
            Self::Text => "TEXT",
            Self::Real => "REAL",
            Self::Blob => "BLOB",
            Self::Boolean => "BOOLEAN",
        }
    }

    fn of(value: ValueRef<'_>) -> Option<Self> {
        Some(match value {
            ValueRef::Null => return None,
            ValueRef::Integer(_) => Self::Integer,
            ValueRef::Text(_) => Self::Text,
            ValueRef::Real(_) => Self::Real,
            ValueRef::Blob(_) => Self::Blob,
            ValueRef::Boolean(_) => Self::Boolean,
        })
    }

    /// That of a column with values of both, if there is one.
    fn with(self, other: Self) -> Option<Self> {
        match (self, other) {
            (Self::Integer, Self::Real) | (Self::Real, Self::Integer) => Some(Self::Real),
            _ => (self == other).then_some(self),
        }
    }

    /// `value` as a column of this type has it, if it can.
    #[inline]
    fn keeps(self, value: ValueRef<'_>) -> Option<ValueRef<'_>> {
        match (self, value) {
            (Self::Real, ValueRef::Integer(number)) => {
                Real::exact(number).map(|number| ValueRef::Real(number.get()))
            }
            (kind, value) => Self::of(value).is_none_or(|is| is == kind).then_some(value),
        }
    }
}

/// The type that a query tells of each of its columns. None at all if it
/// tells nothing, as when it is wrong, which running it says.
///
/// `db` has the tables and views that it reads, whose rows are not looked at.
pub(crate) fn told_types(db: &FerrousDB, query: &SourceQuery) -> Vec<Option<Type>> {
    let _running = clock::start();
    let told = db.types_of_query(query);
    let told = told.map_or_else(|_| Vec::new(), named_types);
    let SourceQuery::Extended(sql) = query else {
        return told;
    };
    if !told.is_empty() && told.iter().all(Option::is_some) {
        return told;
    }
    // A view of a UNION of more than one type is refused. Here whole numbers
    // go with those that are not, and a type with what is NULL.
    let Some(sides) = sides_of(sql) else {
        return told;
    };
    let sides = sides.queries.iter();
    let sides = sides.map(|sql| Ok(named_types(db.types_of_query(&read_query(sql)?)?)));
    sides
        .collect::<Result<Vec<_>, FerrousDBError>>()
        .map_or(told, together)
}

fn named_types(names: Vec<Option<String>>) -> Vec<Option<Type>> {
    let named = |name: Option<String>| name.and_then(|name| Type::named(&name));
    names.into_iter().map(named).collect()
}

/// The types of the columns that have the rows of several queries.
fn together(sides: Vec<Vec<Option<Type>>>) -> Vec<Option<Type>> {
    let width = sides.iter().map(Vec::len).min().unwrap_or(0);
    let column = |at: usize| {
        let mut told = sides.iter().filter_map(|types| types[at]);
        let first = told.next()?;
        told.try_fold(first, Type::with)
    };
    (0..width).map(column).collect()
}

/// The columns of a table that has the rows of `result`, which comes of a query
/// that tells these types.
pub(crate) fn columns_for(result: &ResultSet, told: &[Option<Type>]) -> Vec<ColumnSchema> {
    let column = |(at, name): (usize, &String)| {
        let values = || {
            let values = result.rows.iter().filter_map(|row| row.get(at));
            values.map(|value| lent_value(value.as_ref()))
        };
        let told = told.get(at).copied().flatten();
        let told = told.filter(|told| values().all(|value| told.keeps(value).is_some()));
        let is = told.or_else(|| {
            let mut types = values().filter_map(Type::of);
            let first = types.next()?;
            types.try_fold(first, Type::with)
        });
        ColumnSchema::new(name.clone(), is.unwrap_or(Type::Text).name().to_string())
    };
    result.columns.iter().enumerate().map(column).collect()
}

// ---------------------------------------------------------------------------
// The queries
// ---------------------------------------------------------------------------

/// The queries that a set operation has the rows of.
struct Sides {
    queries: Vec<String>,
    /// Whether it has all the rows of each, one after the other, and that is
    /// all it does.
    all: bool,
}

fn sides_of(sql: &str) -> Option<Sides> {
    let read = limits::parse_within_limits(sql, |parser| {
        let statements = parser.parse_statements().map_err(limits::parser_error)?;
        match <[Statement; 1]>::try_from(statements) {
            Ok([Statement::Query(query)]) => split(*query),
            _ => Ok(None),
        }
    });
    read.ok().flatten()
}

fn split(query: Query) -> Result<Option<Sides>, FerrousDBError> {
    let side = |body: SetExpr, with| Query {
        with,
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
    };
    // What comes after the body, and what is before it.
    let Query { with, body, .. } = &query;
    let mut all = with.is_none() && query == side((**body).clone(), None);
    let Query { with, body, .. } = query;
    let mut queries = Vec::new();
    let mut left = vec![*body];
    while let Some(body) = left.pop() {
        match body {
            SetExpr::SetOperation {
                op,
                set_quantifier,
                left: first,
                right: second,
            } => {
                all &= op == SetOperator::Union && set_quantifier == SetQuantifier::All;
                // The rows of the others are all of the first.
                if op == SetOperator::Union {
                    left.push(*second);
                }
                left.push(*first);
            }
            body => queries.push(written::query(&side(body, with.clone()))?),
        }
    }
    Ok((queries.len() > 1).then_some(Sides { queries, all }))
}

pub(crate) fn read_query(sql: &str) -> Result<SourceQuery, FerrousDBError> {
    match parse_sql(sql)? {
        SQLCommand::SelectFrom(select) => Ok(SourceQuery::Select(select)),
        SQLCommand::ExtendedQuery(sql) => Ok(SourceQuery::Extended(sql)),
        _ => Err(FerrousDBError::ParseError(
            "A table is made AS a SELECT".to_string(),
        )),
    }
}

/// A query whose rows are those of the new table, or some of them.
struct Part<'c> {
    told: Vec<Option<Type>>,
    rows: PartRows<'c>,
}

enum PartRows<'c> {
    /// Each comes of a row of this table, and of nothing else.
    OfTable(Vec<String>, Box<RowByRow<'c>>),
    Planned(Box<Planned<'c>>),
    Extended(&'c str),
}

/// A `SELECT` whose rows are found as `plan` has it.
struct Planned<'c> {
    select: Cow<'c, Select>,
    plan: PhysicalPlan,
    /// Its `WHERE`, if the planner read it.
    filter: Option<Condition>,
}

enum Found<'c> {
    OfTable(Box<RowByRow<'c>>),
    Made(Vec<Vec<Option<DataType>>>),
}

impl<'c> PartRows<'c> {
    /// The names of the columns and the rows, or where those are to be read.
    fn find<R: PageReader + Sync>(
        self,
        reader: &R,
        catalog: &CatalogState,
    ) -> Result<(Vec<String>, Found<'c>), FerrousDBError> {
        let found = match self {
            PartRows::OfTable(names, rows) => return Ok((names, Found::OfTable(rows))),
            PartRows::Planned(planned) => {
                let Planned {
                    select,
                    plan,
                    filter,
                } = *planned;
                match execute_physical_plan(reader, catalog, &plan, &select, filter)? {
                    Some(found) => found,
                    None => copies_for(reader, catalog, &select, true)?.select(&select)?,
                }
            }
            PartRows::Extended(sql) => execute_extended_paged(reader, catalog, sql)?,
        };
        Ok((found.columns, Found::Made(found.rows)))
    }
}

impl<'c> Part<'c> {
    fn of<R: PageReader>(
        reader: &R,
        catalog: &'c CatalogState,
        select: Cow<'c, Select>,
    ) -> Result<Self, FerrousDBError> {
        let mut filter = None;
        let plan = CostBasedPlanner::plan_select_keeping(catalog, &select, &mut filter)?;
        let Some(sources) = stored_sources(catalog, &select) else {
            let schema = copies_for(reader, catalog, &select, false)?;
            let types = schema.types_of_query(&SourceQuery::Select(select.clone().into_owned()));
            return Ok(Part {
                told: types.map_or_else(|_| Vec::new(), named_types),
                rows: PartRows::Planned(Box::new(Planned {
                    select,
                    plan,
                    filter,
                })),
            });
        };
        // The planner read the WHERE on these same sources.
        let prepared = match &filter {
            Some(filter) => Prepared::with_filter(&select, &sources, Some(filter.clone())),
            None => Prepared::new(&select, &sources),
        };
        // Where it is wrong, running it says so.
        let mut row_by_row = None;
        let (names, told) = prepared.map_or_else(
            |_| Default::default(),
            |prepared| {
                let columns = prepared.columns(&sources);
                let columns = columns
                    .map(|(name, told)| (name.to_string(), told.and_then(Type::named)))
                    .unzip();
                row_by_row = prepared.row_by_row();
                columns
            },
        );
        let rows = match (&plan, row_by_row) {
            (PhysicalPlan::StreamingTableScan { table, .. }, Some((filter, values)))
                // What is computed of a row is not stored with it.
                if !catalog.tables[table].has_virtual() =>
            {
                let table = &catalog.tables[table];
                PartRows::OfTable(
                    names,
                    Box::new(RowByRow {
                        table,
                        filter,
                        values,
                    }),
                )
            }
            _ => PartRows::Planned(Box::new(Planned {
                select,
                plan,
                filter,
            })),
        };
        Ok(Part { told, rows })
    }
}

/// The tables that a `SELECT` reads, without their rows, if each is a table of
/// the database and not a view.
fn stored_sources<'c>(catalog: &'c CatalogState, select: &Select) -> Option<Sources<'c>> {
    let joined = select.joins.iter().map(|join| &join.relation);
    let source = |relation: &Relation| {
        Some(Source {
            qualifier: relation.qualifier().to_string(),
            table: Cow::Borrowed(catalog.tables.get(&relation.table)?.shell()),
            indexes: Vec::new(),
            rows_known: true,
        })
    };
    let sources = std::iter::once(select.from.as_ref()?).chain(joined);
    Some(Sources::new(sources.map(source).collect::<Option<_>>()?))
}

// ---------------------------------------------------------------------------
// The table
// ---------------------------------------------------------------------------

/// The rows of what `query` gives and the columns of the table they are for,
/// or `None` if they are not all of the types that it tells.
fn load(
    tx: &PagedWriteTx,
    catalog: &CatalogState,
    query: &SourceQuery,
) -> Result<Option<(Vec<ColumnSchema>, TableLoad)>, FerrousDBError> {
    let _running = clock::start();
    let selects = match query {
        SourceQuery::Select(select) => Some(vec![Cow::Borrowed(select)]),
        SourceQuery::Extended(sql) => selects_of(sql),
    };
    let parts = match (selects, query) {
        (None, SourceQuery::Extended(sql)) => vec![Part {
            told: told_types(&materialize_schema_only(catalog), query),
            rows: PartRows::Extended(sql),
        }],
        (selects, _) => {
            let selects = selects.into_iter().flatten();
            let parts = selects.map(|select| Part::of(tx, catalog, select));
            parts.collect::<Result<_, _>>()?
        }
    };
    let told = together(parts.iter().map(|part| part.told.clone()).collect());
    let mut new: Option<(Vec<String>, NewRows)> = None;
    for part in parts {
        let (of_part, found) = part.rows.find(tx, catalog)?;
        let (names, rows) = new.get_or_insert_with(|| {
            let width = of_part.len();
            let told = Some(told.clone()).filter(|told| told.len() == width);
            let told = told.unwrap_or_else(|| vec![None; width]);
            (of_part.clone(), NewRows::new(tx, told))
        });
        // A UNION of what has not as many columns is refused as such.
        if of_part.len() != names.len() {
            return Ok(None);
        }
        let kept = match found {
            Found::OfTable(part) => rows.add_of_table(tx, &part)?,
            Found::Made(made) => rows.add_all(made)?,
        };
        if !kept {
            return Ok(None);
        }
    }
    Ok(new.map(|(names, rows)| {
        let columns = names.into_iter().zip(&rows.types).map(|(name, is)| {
            let is = is.unwrap_or(Type::Text);
            ColumnSchema::new(name, is.name().to_string())
        });
        (columns.collect(), rows.load)
    }))
}

/// The `SELECT`s that a query has all the rows of, one after the other, if that
/// is all it is.
fn selects_of<'q>(sql: &str) -> Option<Vec<Cow<'q, Select>>> {
    let sides = sides_of(sql).filter(|sides| sides.all)?;
    let selects = sides.queries.iter().map(|sql| match read_query(sql).ok()? {
        SourceQuery::Select(select) => Some(Cow::Owned(select)),
        SourceQuery::Extended(_) => None,
    });
    selects.collect()
}

impl Connection {
    /// Makes a table of what a query gives. It is one statement: if anything
    /// fails, there is no table.
    pub(super) fn exec_create_table_as(
        &mut self,
        name: String,
        if_not_exists: bool,
        query_sql: &str,
    ) -> Result<Output, FerrousDBError> {
        let already = |name: &str| Output::Done(format!("Table '{name}' already exists"));
        if if_not_exists && self.table_schema(&name)?.is_some() {
            return Ok(already(&name));
        }
        let made = self.with_atomic_write(|conn| {
            let active = conn.active_tx.as_ref().expect("it was just begun");
            if if_not_exists && active.catalog.tables.contains_key(&name) {
                return Ok(None);
            }
            check_free_name(&active.catalog, &name)?;
            let query = read_query(query_sql)?;
            // Who asks for each row that is added is told by an INSERT.
            if !conn.should_record_events() {
                if let Some((columns, rows)) = load(&active.tx, &active.catalog, &query)? {
                    conn.exec_create_table(name.clone(), columns, Vec::new(), false)?;
                    return conn.fill_new_table(&name, rows).map(Some);
                }
            }
            let result = match &query {
                SourceQuery::Select(select) => conn.run_select(select),
                SourceQuery::Extended(sql) => conn.run_extended_query(sql),
            }?;
            let active = conn.active_tx.as_ref().expect("it is still open");
            let told = told_types(&materialize_schema_only(&active.catalog), &query);
            let columns = columns_for(&result, &told);
            let count = result.rows.len();
            conn.exec_create_table(name.clone(), columns, Vec::new(), false)?;
            if count > 0 {
                let values = |row: Vec<_>| row.into_iter().map(Inserted::Value).collect();
                let rows = result.rows.into_iter().map(values).collect();
                conn.exec_insert_values(&name, Some(&result.columns), rows)?;
            }
            Ok(Some(count))
        })?;
        Ok(match made {
            None => already(&name),
            Some(rows) => Output::Affected {
                rows,
                message: format!("Table '{name}' created with {rows} row(s)"),
            },
        })
    }

    /// Gives `rows` to a table that was just made, and says how many they are.
    fn fill_new_table(&mut self, name: &str, rows: TableLoad) -> Result<usize, FerrousDBError> {
        let active = self.active_tx.as_mut().expect("the table was made in it");
        let table = active.catalog.tables.get_mut(name).expect("it was made");
        let count = rows.rows();
        table.root_page = active.tx.load_table_tree(table.root_page, rows)?;
        table.row_count = count;
        table.next_id = count as i64 + 1;
        table.dirty = true;
        Ok(count as usize)
    }
}
