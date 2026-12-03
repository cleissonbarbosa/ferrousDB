//! Statements that are read once and run many times, with other values for
//! their parameters each time.
//!
//! The text of a statement is read when it is prepared, with a mark in the
//! place of each parameter ([`params::Marks`]). When it runs, each value takes
//! the place of its mark: at once where the statement keeps values, as an
//! `INSERT` does, and among the tokens of what it keeps as text, such as its
//! `WHERE`, when that is read, as [`FerrousDB::execute_with`] puts them there.
//! So a value is never read as SQL, and the statement does what it would do
//! with the values in it.
//!
//! What cannot be read without the values is read again each time, with them,
//! as `execute_with` does: a statement that computes something from a
//! parameter as it is read (`VALUES (? + 1)`), or that needs a number where a
//! parameter is (`LIMIT ?`).

use std::{fmt, sync::Arc};

use sqlparser::{dialect::GenericDialect, tokenizer::Tokenizer};

use crate::core::{
    database::Connection,
    db::FerrousDB,
    error_handling::FerrousDBError,
    params::{self, Marks, Param, Running, Shape},
    parser::{
        command::{Assignment, Inserted, SQLCommand},
        limits::parser_error,
        sql_parser::{check_written, parse_marked, parse_sql_with},
    },
    query::{Key, Output, ResultSet, Select, SelectItem, Term},
    row::DataType,
};

/// A statement that was read once, to be run many times with values for its
/// parameters: see [`FerrousDB::prepare`].
///
/// It is not of a database: it can be run on any, and goes on being right for
/// one whose tables change, since what it names is looked for each time.
#[derive(Clone)]
pub struct Statement {
    sql: String,
    shape: Shape,
    /// What it says, with marks for its parameters, unless it is read again
    /// each time.
    command: Option<SQLCommand>,
    /// The texts of `command` that have marks.
    texts: Arc<[String]>,
}

/// What it was read from, and not the marks of its parameters, which stand
/// for values that no SQL has.
impl fmt::Debug for Statement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Statement")
            .field("sql", &self.sql)
            .field("parameters", &self.parameter_count())
            .field("read_once", &self.command.is_some())
            .finish()
    }
}

impl FerrousDB {
    /// Reads a statement once, so that it can be run many times with values
    /// for its parameters, `?` or `?1`, as [`FerrousDB::execute_with`] takes
    /// them. Running it costs less than running its text each time.
    ///
    /// Fails if the statement is wrong whatever the values are: if it is not
    /// SQL, or has parameters where none can be. One that is wrong for some
    /// values, or names a table there is not, fails when it runs.
    ///
    /// ```
    /// # use ferrous_db::{params, FerrousDB};
    /// let mut db = FerrousDB::in_memory();
    /// db.execute("CREATE TABLE people (id INT PRIMARY KEY, name TEXT)")?;
    /// let insert = db.prepare("INSERT INTO people VALUES (?, ?)")?;
    /// for (id, name) in [(1, "Ana"), (2, "Bo")] {
    ///     insert.execute(&mut db, params![id, name])?;
    /// }
    /// let by_id = db.prepare("SELECT name FROM people WHERE id = ?")?;
    /// assert_eq!(by_id.query(&db, params![2])?.rows[0][0], Some("Bo".into()));
    /// # Ok::<(), ferrous_db::FerrousDBError>(())
    /// ```
    pub fn prepare(&self, sql: &str) -> Result<Statement, FerrousDBError> {
        Statement::new(sql)
    }
}

impl Statement {
    pub(crate) fn parse_prepared(sql: &str) -> Result<Statement, FerrousDBError> {
        Self::new(sql)
    }

    fn new(sql: &str) -> Result<Statement, FerrousDBError> {
        let shape = shape_of(sql)?;
        let command = match parse_marked(sql, &shape) {
            Ok(command) => Some(command),
            Err(err) if shape.is_empty() => return Err(err),
            // It may be right for some values, and is read with them.
            Err(_) => {
                check_written(sql, true)?;
                None
            }
        };
        let mut texts = Vec::new();
        if let Some(command) = &command {
            let mut copy = command.clone();
            each_text(&mut copy, &mut |text| {
                if Marks::are_in(text) {
                    texts.push(text.clone());
                }
            });
        }
        Ok(Statement {
            sql: sql.to_string(),
            shape,
            command,
            texts: texts.into(),
        })
    }

    /// The text it was read from.
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// How many values it takes.
    pub fn parameter_count(&self) -> usize {
        self.shape.count()
    }

    /// Runs this prepared statement on a [`Connection`] with parameter values.
    pub fn execute_on<P: Into<Param>>(
        &self,
        conn: &mut Connection,
        params: impl IntoIterator<Item = P>,
    ) -> Result<Output, FerrousDBError> {
        let values = params::values_of(params)?;
        let Some(command) = &self.command else {
            return conn.run_command(parse_sql_with(&self.sql, &values)?);
        };
        self.shape.check(values.len())?;
        let mut command = command.clone();
        fill_values(&mut command, &values);
        let _running = Running::with(Arc::clone(&self.texts), values);
        conn.run_command(command)
    }

    /// Runs this prepared `SELECT` / `EXPLAIN QUERY PLAN` statement on a
    /// read-only [`Connection`].
    pub fn query_on<P: Into<Param>>(
        &self,
        conn: &Connection,
        params: impl IntoIterator<Item = P>,
    ) -> Result<ResultSet, FerrousDBError> {
        let values = params::values_of(params)?;
        let Some(command) = &self.command else {
            return conn.query_with(&self.sql, values);
        };
        self.shape.check(values.len())?;
        let _running = Running::with(Arc::clone(&self.texts), values);
        conn.run_query_command(command.clone())
    }

    /// Runs it on `db` with these values for its parameters, as
    /// [`FerrousDB::execute_with`] runs its text.
    pub fn execute<P: Into<Param>>(
        &self,
        db: &mut FerrousDB,
        params: impl IntoIterator<Item = P>,
    ) -> Result<Output, FerrousDBError> {
        let values = params::values_of(params)?;
        let Some(command) = &self.command else {
            return db.run(parse_sql_with(&self.sql, &values)?);
        };
        self.shape.check(values.len())?;
        let mut command = command.clone();
        fill_values(&mut command, &values);
        // The log has the statement with its values, as it has the others.
        let logged = db
            .path()
            .is_some()
            .then(|| with_values_written(&command, &values));
        let _running = Running::with(Arc::clone(&self.texts), values);
        db.run_logging(command, logged.as_ref())
    }

    /// Runs it on `db`, which it does not change, as [`FerrousDB::query_with`]
    /// runs its text: it has to be a `SELECT`.
    pub fn query<P: Into<Param>>(
        &self,
        db: &FerrousDB,
        params: impl IntoIterator<Item = P>,
    ) -> Result<ResultSet, FerrousDBError> {
        let values = params::values_of(params)?;
        let Some(command) = &self.command else {
            return db.query_with(&self.sql, values);
        };
        self.shape.check(values.len())?;
        let _running = Running::with(Arc::clone(&self.texts), values);
        match command {
            SQLCommand::SelectFrom(select) => db.select(select),
            SQLCommand::ExplainQueryPlan(select) => db.explain(select),
            _ => Err(FerrousDBError::ParseError(
                "Only SELECT can be run as a query".to_string(),
            )),
        }
    }
}

/// The parameters in `sql`.
fn shape_of(sql: &str) -> Result<Shape, FerrousDBError> {
    let tokens = Tokenizer::new(&GenericDialect {}, sql).tokenize_with_location();
    Shape::of(&tokens.map_err(|err| parser_error(err.into()))?)
}

/// Puts `values` in the place of the marks that the command keeps as values.
fn fill_values(command: &mut SQLCommand, values: &[Option<DataType>]) {
    let fill = |value: &mut Option<DataType>| {
        let Some(DataType::Blob(bytes)) = value else {
            return;
        };
        let number = Marks::number(bytes).and_then(|number| number.checked_sub(1));
        if let Some(given) = number.and_then(|at| values.get(at)) {
            value.clone_from(given);
        }
    };
    match command {
        SQLCommand::InsertInto { rows, .. } => {
            for value in rows.iter_mut().flatten() {
                if let Inserted::Value(value) = value {
                    fill(value);
                }
            }
        }
        SQLCommand::Update { assignments, .. } => {
            for assignment in assignments.values_mut() {
                if let Assignment::Value(value) = assignment {
                    fill(value);
                }
            }
        }
        _ => {}
    }
}

/// The command with `values` written in its texts in the place of their marks,
/// to be logged.
fn with_values_written(command: &SQLCommand, values: &[Option<DataType>]) -> SQLCommand {
    let mut logged = command.clone();
    each_text(&mut logged, &mut |text| {
        if !Marks::are_in(text) {
            return;
        }
        for (at, value) in values.iter().enumerate() {
            let mark = DataType::Blob(Marks::of(at + 1)).to_sql();
            let written = match value {
                None => "NULL".to_string(),
                // After a minus, a sign of its own would start a comment.
                Some(value @ (DataType::Integer(_) | DataType::Real(_)))
                    if value.to_sql().starts_with('-') =>
                {
                    format!("({})", value.to_sql())
                }
                Some(value) => value.to_sql(),
            };
            *text = text.replace(&mark, &written);
        }
    });
    logged
}

/// Calls `visit` with each text of the command, which is read as SQL when it
/// runs: conditions and expressions.
fn each_text(command: &mut SQLCommand, visit: &mut dyn FnMut(&mut String)) {
    match command {
        SQLCommand::SelectFrom(select)
        | SQLCommand::ExplainQueryPlan(select)
        | SQLCommand::InsertSelect { query: select, .. } => texts_of_select(select, visit),
        SQLCommand::InsertInto { rows, .. } => {
            for value in rows.iter_mut().flatten() {
                if let Inserted::Expr(text) = value {
                    visit(text);
                }
            }
        }
        SQLCommand::Update {
            assignments,
            condition,
            ..
        } => {
            for assignment in assignments.values_mut() {
                if let Assignment::Expr(text) = assignment {
                    visit(text);
                }
            }
            condition.iter_mut().for_each(visit);
        }
        SQLCommand::DeleteFrom { condition, .. } => condition.iter_mut().for_each(visit),
        _ => {}
    }
}

fn texts_of_select(select: &mut Select, visit: &mut dyn FnMut(&mut String)) {
    let Select {
        from: _,
        joins,
        condition,
        distinct: _,
        items,
        group_by,
        having,
        order_by,
        limit: _,
        offset: _,
    } = select;
    for join in joins {
        join.on.iter_mut().for_each(&mut *visit);
    }
    condition.iter_mut().for_each(&mut *visit);
    for item in items {
        if let SelectItem::Term {
            term: Term::Expr(text),
            ..
        } = item
        {
            visit(text);
        }
    }
    let keys = group_by
        .iter_mut()
        .chain(order_by.iter_mut().map(|one| &mut one.key));
    for key in keys {
        if let Key::Term(Term::Expr(text)) = key {
            visit(text);
        }
    }
    having.iter_mut().for_each(visit);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params;

    /// The mark of a parameter, were it in a row, is a value as any other: what
    /// the statements of a trigger are given of the row is left as it is.
    #[test]
    fn only_the_texts_of_the_statement_take_its_values() {
        let mut db = FerrousDB::in_memory();
        for sql in [
            "CREATE TABLE t (id INT, raw BLOB)",
            "CREATE TABLE copy (raw BLOB)",
            "CREATE TRIGGER copied AFTER INSERT ON t BEGIN \
             INSERT INTO copy VALUES (NEW.raw); UPDATE copy SET raw = NEW.raw WHERE raw = NEW.raw; END",
        ] {
            db.execute(sql).unwrap();
        }
        let mark = Marks::of(1).to_vec();
        let insert = db.prepare("INSERT INTO t VALUES (?, ?)").unwrap();
        insert.execute(&mut db, params![42, mark.clone()]).unwrap();
        let kept = db.query("SELECT raw FROM copy").unwrap().rows;
        assert_eq!(kept, [[Some(DataType::Blob(mark.clone().into()))]]);
        let found = db
            .prepare("SELECT id FROM t WHERE raw = ?2 AND id = ?1")
            .unwrap();
        let found = found.query(&db, params![42, mark]).unwrap().rows;
        assert_eq!(found, [[Some(DataType::Integer(42))]]);
    }
}
