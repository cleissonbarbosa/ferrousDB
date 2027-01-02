//! A `SELECT` that reads no table, such as `SELECT 1` and
//! `SELECT MAX(4) WHERE 1 = 1`.
//!
//! It gives one row, or none where its `WHERE` is not true, and with an
//! aggregate there is always one. It needs neither the tables nor a snapshot of
//! them, and what programs ask most often of it, as to see that a connection
//! works, is small. So it is read by [`quick`] and run here.
//!
//! What is here does nothing but give the rows. Where there is anything to
//! tell, as that a text has no `SUM`, it gives `None`, and the statement is
//! then read and run as any other, which tells it.

use crate::core::{
    clock,
    condition::Condition,
    error_handling::FerrousDBError,
    parser::quick,
    query::ResultSet,
    row::{DataType, Row},
    scalar::{NoColumns, Scalar},
    stop,
};
use std::borrow::Cow;

/// A `SELECT` of values, with a `WHERE` at most.
pub(crate) struct NoTable {
    /// What it gives, each with its name where that is written.
    pub(crate) items: Vec<(Scalar, Option<String>)>,
    pub(crate) filter: Option<Condition>,
    /// Whether there is an aggregate among `items`.
    pub(crate) is_grouped: bool,
    /// Whether it may give something else the next time, as with `RANDOM()`.
    pub(crate) is_volatile: bool,
}

impl NoTable {
    /// The one that `sql` is, with `values` for its parameters, if it is one.
    pub(crate) fn read(sql: &str, values: &[Option<DataType>]) -> Option<NoTable> {
        let read = quick::no_table(sql, values)?;
        #[cfg(debug_assertions)]
        read.check(sql, values);
        Some(read)
    }

    /// The rows it gives, or why it was stopped. There is `None` where it
    /// fails.
    pub(crate) fn run(self) -> Option<Result<ResultSet, FerrousDBError>> {
        if let Err(stopped) = stop::tick() {
            return Some(Err(stopped.into()));
        }
        let _running = self.is_volatile.then(clock::start);
        self.rows().ok().map(Ok)
    }

    fn rows(self) -> Result<ResultSet, FerrousDBError> {
        let row = Row {
            id: 0,
            values: Vec::new(),
        };
        let is_kept = match self.filter {
            Some(mut filter) => {
                filter.bind(&NoColumns)?;
                filter.matches(&row)?
            }
            None => true,
        };
        let mut columns = Vec::with_capacity(self.items.len());
        let mut values = Vec::with_capacity(self.items.len());
        for (mut scalar, name) in self.items {
            // Before the types are looked at, which may change what is written.
            columns.push(name.unwrap_or_else(|| scalar.plain()));
            scalar.bind(&NoColumns)?;
            if self.is_grouped {
                scalar.change(&mut |scalar| {
                    let Scalar::Aggregate(aggregate) = scalar else {
                        return Ok(false);
                    };
                    let value = aggregate.of_one(is_kept.then_some(&row))?;
                    *scalar = value.map_or(Scalar::Null, Scalar::Value);
                    Ok(true)
                })?;
            } else if !is_kept {
                continue;
            }
            values.push(match scalar {
                Scalar::Value(value) => Some(value),
                scalar => scalar.eval(&row)?.map(Cow::into_owned),
            });
        }
        let rows = match self.is_grouped || is_kept {
            true => vec![values],
            false => Vec::new(),
        };
        Ok(ResultSet { columns, rows })
    }

    /// Fails if the parser does not read `sql` as this.
    #[cfg(any(test, debug_assertions))]
    pub(crate) fn check(&self, sql: &str, values: &[Option<DataType>]) {
        use crate::core::{
            parser::{command::SQLCommand, sql_parser::parse_sql_with},
            query::SelectItem,
        };

        let command = parse_sql_with(sql, values);
        let Ok(SQLCommand::SelectFrom(select)) = command else {
            panic!("{sql} is read as a SELECT of values, and the parser gives {command:?}");
        };
        assert!(
            select.relations().next().is_none()
                && select.group_by.is_empty()
                && select.having.is_none()
                && select.order_by.is_empty()
                && (select.limit, select.offset) == (None, 0),
            "{sql}"
        );
        let item = |item: &SelectItem| match item {
            SelectItem::Term { term, alias } => term.scalar().ok().map(|one| (one, alias.clone())),
            _ => None,
        };
        let items: Option<Vec<_>> = select.items.iter().map(item).collect();
        assert_eq!(Some(&self.items), items.as_ref(), "{sql}");
        let filter = select.condition.as_deref();
        let filter = filter.map(|text| Condition::read(text, false).unwrap());
        assert_eq!(self.filter, filter, "{sql}");
    }
}
