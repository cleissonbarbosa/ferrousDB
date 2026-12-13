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

use sqlparser::{
    ast::{self, BinaryOperator, Expr},
    parser::Parser,
    tokenizer::Tokenizer,
};

use crate::core::{
    database::Connection,
    db::FerrousDB,
    error_handling::FerrousDBError,
    params::{self, Marks, Param, Running, Shape},
    parser::{
        command::{Assignment, ConflictAction, Inserted, SQLCommand, SourceQuery},
        dialect::FerrousDialect,
        limits::parser_error,
        sql_parser::{check_written, parse_marked, parse_sql_with},
    },
    query::{Key, Output, ResultSet, Select, SelectItem, Term},
    row::DataType,
};

/// Pre-analyzed projection item for zero-parse prepared point lookups.
#[derive(Debug, Clone)]
pub(crate) enum FastProjItem {
    All,
    Column { name: String, alias: Option<String> },
}

/// Pre-analyzed single-table point lookup (`SELECT <cols|*> FROM t WHERE col = ?`).
#[derive(Debug, Clone)]
pub(crate) struct FastPointSpec {
    pub(crate) table: String,
    pub(crate) filter_col: String,
    pub(crate) param_idx: usize,
    pub(crate) projections: Vec<FastProjItem>,
}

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
    /// each time. Wrapped in `Arc` so cloning `Statement` or executing queries
    /// avoids deep-cloning the AST.
    command: Option<Arc<SQLCommand>>,
    /// The texts of `command` that have marks.
    texts: Arc<[String]>,
    /// Pre-analyzed point lookup fast path for `SELECT <cols|*> FROM t WHERE col = ?`.
    fast_point: Option<FastPointSpec>,
    /// One VALUES tuple made of the parameters in binding order.
    direct_insert: bool,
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
        let mut fast_point = None;
        if let Some(command) = &command {
            let mut copy = command.clone();
            each_text(&mut copy, &mut |text| {
                if Marks::are_in(text) {
                    texts.push(text.clone());
                }
            });
            if let SQLCommand::SelectFrom(select) = command {
                fast_point = detect_fast_point(select);
            }
        }
        let direct_insert = match &command {
            Some(SQLCommand::InsertInto { rows, .. }) if rows.len() == 1 => {
                rows[0].iter().enumerate().all(|(at, value)| {
                    matches!(value, Inserted::Value(Some(DataType::Blob(mark)))
                        if Marks::number(mark) == Some(at + 1))
                })
            }
            _ => false,
        };
        Ok(Statement {
            sql: sql.to_string(),
            shape,
            command: command.map(Arc::new),
            texts: texts.into(),
            fast_point,
            direct_insert,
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
            return conn.run_audited(&self.sql, parse_sql_with(&self.sql, &values)?);
        };
        if conn.audits(command) {
            let refused = conn.limits().check_command(command).err();
            return conn.audited(&self.sql, refused, |conn| {
                self.run_on(conn, command, values)
            });
        }
        self.run_on(conn, command, values)
    }

    /// Runs this statement, read once, with `values`.
    fn run_on(
        &self,
        conn: &mut Connection,
        command: &Arc<SQLCommand>,
        mut values: Vec<Option<DataType>>,
    ) -> Result<Output, FerrousDBError> {
        self.shape.check(values.len())?;
        if let (Some(spec), SQLCommand::SelectFrom(_)) = (&self.fast_point, command.as_ref()) {
            if let Some(rs) = conn.try_fast_point_select(spec, &values)? {
                return Ok(Output::Rows(rs));
            }
        }
        // The rows of an INSERT are made with their values in them, and the
        // rest of the statement is not copied.
        if let SQLCommand::InsertInto {
            table,
            columns,
            rows,
        } = command.as_ref()
        {
            if self.direct_insert {
                if let Some(output) =
                    conn.try_insert_bound(command, table, columns.as_deref(), &mut values)?
                {
                    return Ok(output);
                }
            }
            let filled = |one: &Inserted| match one {
                Inserted::Value(Some(DataType::Blob(bytes))) => {
                    let number = Marks::number(bytes).and_then(|number| number.checked_sub(1));
                    match number.and_then(|at| values.get(at)) {
                        Some(given) => Inserted::Value(given.clone()),
                        None => one.clone(),
                    }
                }
                other => other.clone(),
            };
            let rows = rows.iter().map(|row| row.iter().map(filled).collect());
            let rows = rows.collect();
            let _running = Running::with(Arc::clone(&self.texts), values);
            return conn.run_insert_values(command, table, columns.as_deref(), rows);
        }
        let mut command = (**command).clone();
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
        if let Some(spec) = &self.fast_point {
            if let Some(rs) = conn.try_fast_point_select(spec, &values)? {
                return Ok(rs);
            }
        }
        let _running = Running::with(Arc::clone(&self.texts), values);
        conn.run_query_command_ref(command)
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
        let mut command = (**command).clone();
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
        match command.as_ref() {
            SQLCommand::SelectFrom(select) => db.select(select),
            // One with parameters is not kept as a command: see `new`.
            SQLCommand::ExtendedQuery(sql) => {
                crate::core::advanced_sql::execute_advanced_sql(db, sql)
            }
            SQLCommand::ExplainQueryPlan(select) => db.explain(select),
            _ => Err(FerrousDBError::ParseError(
                "Only SELECT can be run as a query".to_string(),
            )),
        }
    }
}

/// The parameters in `sql`.
fn shape_of(sql: &str) -> Result<Shape, FerrousDBError> {
    let tokens = Tokenizer::new(&FerrousDialect {}, sql).tokenize_with_location();
    Shape::of(&tokens.map_err(|err| parser_error(err.into()))?)
}

/// Detects whether `select` is a simple single-table point lookup
/// `SELECT <cols|*> FROM t WHERE col = ?` suitable for direct BTree execution
/// without re-parsing `WHERE` on every call.
#[allow(clippy::chunks_exact_to_as_chunks)]
fn detect_fast_point(select: &Select) -> Option<FastPointSpec> {
    let rel = select.from.as_ref()?;
    if !select.joins.is_empty()
        || !select.group_by.is_empty()
        || select.having.is_some()
        || !select.order_by.is_empty()
        || select.distinct
        || select.limit.is_some()
        || select.offset != 0
    {
        return None;
    }
    let cond_sql = select.condition.as_deref()?;
    let mut projections = Vec::with_capacity(select.items.len());
    for item in &select.items {
        match item {
            SelectItem::Wildcard => projections.push(FastProjItem::All),
            SelectItem::Term {
                term: Term::Column(name),
                alias,
            } => projections.push(FastProjItem::Column {
                name: name.clone(),
                alias: alias.clone(),
            }),
            _ => return None,
        }
    }

    let mut parser = Parser::new(&FerrousDialect {})
        .try_with_sql(cond_sql)
        .ok()?;
    let expr = parser.parse_expr().ok()?;
    // Must consume the entire WHERE expression.
    if parser.peek_token().token != sqlparser::tokenizer::Token::EOF {
        return None;
    }
    let Expr::BinaryOp {
        left,
        op: BinaryOperator::Eq,
        right,
    } = expr
    else {
        return None;
    };

    let qualifier = rel.qualifier();
    let extract_col = |e: &Expr| -> Option<String> {
        match e {
            Expr::Identifier(id) => Some(id.value.clone()),
            Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
                if parts[0].value == qualifier {
                    Some(parts[1].value.clone())
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    let extract_mark = |e: &Expr| -> Option<usize> {
        let Expr::Value(ast::Value::HexStringLiteral(hex_str)) = e else {
            return None;
        };
        if hex_str.len() & 1 != 0 {
            return None;
        }
        let mut bytes = Vec::with_capacity(hex_str.len() / 2);
        for chunk in hex_str.as_bytes().chunks_exact(2) {
            let hi = (chunk[0] as char).to_digit(16)?;
            let lo = (chunk[1] as char).to_digit(16)?;
            bytes.push(((hi << 4) | lo) as u8);
        }
        Marks::number(&bytes)?.checked_sub(1)
    };

    let (filter_col, param_idx) =
        if let (Some(c), Some(p)) = (extract_col(&left), extract_mark(&right)) {
            (c, p)
        } else if let (Some(p), Some(c)) = (extract_mark(&left), extract_col(&right)) {
            (c, p)
        } else {
            return None;
        };

    Some(FastPointSpec {
        table: rel.table.clone(),
        filter_col,
        param_idx,
        projections,
    })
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
        SQLCommand::InsertUpsert { rows, conflict, .. } => {
            for value in rows.iter_mut().flatten() {
                if let Inserted::Value(value) = value {
                    fill(value);
                }
            }
            if let Some(ConflictAction::DoUpdate { assignments, .. }) = conflict {
                for assignment in assignments.values_mut() {
                    if let Assignment::Value(value) = assignment {
                        fill(value);
                    }
                }
            }
        }
        SQLCommand::Update { assignments, .. }
        | SQLCommand::UpdateReturning { assignments, .. } => {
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
        | SQLCommand::InsertSelect {
            query: SourceQuery::Select(select),
            ..
        } => texts_of_select(select, visit),
        SQLCommand::ExtendedQuery(sql)
        | SQLCommand::InsertSelect {
            query: SourceQuery::Extended(sql),
            ..
        } => visit(sql),
        SQLCommand::InsertInto { rows, .. } => {
            for value in rows.iter_mut().flatten() {
                if let Inserted::Expr(text) = value {
                    visit(text);
                }
            }
        }
        SQLCommand::InsertUpsert {
            rows,
            conflict,
            returning,
            ..
        } => {
            for value in rows.iter_mut().flatten() {
                if let Inserted::Expr(text) = value {
                    visit(text);
                }
            }
            if let Some(ConflictAction::DoUpdate { assignments, .. }) = conflict {
                for assignment in assignments.values_mut() {
                    if let Assignment::Expr(text) = assignment {
                        visit(text);
                    }
                }
            }
            for item in returning.iter_mut().flatten() {
                if let SelectItem::Term {
                    term: Term::Expr(text),
                    ..
                } = item
                {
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
        SQLCommand::UpdateReturning {
            assignments,
            condition,
            returning,
            ..
        } => {
            for assignment in assignments.values_mut() {
                if let Assignment::Expr(text) = assignment {
                    visit(text);
                }
            }
            condition.iter_mut().for_each(&mut *visit);
            for item in returning {
                if let SelectItem::Term {
                    term: Term::Expr(text),
                    ..
                } = item
                {
                    visit(text);
                }
            }
        }
        SQLCommand::DeleteFrom { condition, .. } => condition.iter_mut().for_each(visit),
        SQLCommand::DeleteReturning {
            condition,
            returning,
            ..
        } => {
            condition.iter_mut().for_each(&mut *visit);
            for item in returning {
                if let SelectItem::Term {
                    term: Term::Expr(text),
                    ..
                } = item
                {
                    visit(text);
                }
            }
        }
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

    #[test]
    fn prepared_fast_point_select_and_upsert_returning_on_connection() {
        let db = crate::Database::in_memory();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE kv (id INT PRIMARY KEY, val TEXT NOT NULL)")
            .unwrap();

        let upsert = conn
            .prepare(
                "INSERT INTO kv (id, val) VALUES (?, ?) \
                 ON CONFLICT (id) DO UPDATE SET val = ? \
                 RETURNING id, val",
            )
            .unwrap();
        let out1 = upsert
            .execute_on(&mut conn, params![1, "first", "updated"])
            .unwrap();
        assert_eq!(
            out1,
            Output::Rows(ResultSet {
                columns: vec!["id".into(), "val".into()],
                rows: vec![vec![
                    Some(DataType::Integer(1)),
                    Some(DataType::Text("first".into())),
                ]],
            })
        );
        let out2 = upsert
            .execute_on(&mut conn, params![1, "ignored", "second"])
            .unwrap();
        assert_eq!(
            out2,
            Output::Rows(ResultSet {
                columns: vec!["id".into(), "val".into()],
                rows: vec![vec![
                    Some(DataType::Integer(1)),
                    Some(DataType::Text("second".into())),
                ]],
            })
        );

        let point = conn
            .prepare("SELECT val AS v FROM kv WHERE id = ?")
            .unwrap();
        assert!(point.fast_point.is_some());
        let rs = point.query_on(&conn, params![1]).unwrap();
        assert_eq!(rs.columns, vec!["v"]);
        assert_eq!(rs.rows, vec![vec![Some(DataType::Text("second".into()))]]);
        let empty = point.query_on(&conn, params![Option::<i64>::None]).unwrap();
        assert!(empty.rows.is_empty());

        let del = conn
            .prepare("DELETE FROM kv WHERE id = ? RETURNING val")
            .unwrap();
        let dout = del.execute_on(&mut conn, params![1]).unwrap();
        assert_eq!(
            dout,
            Output::Rows(ResultSet {
                columns: vec!["val".into()],
                rows: vec![vec![Some(DataType::Text("second".into()))]],
            })
        );
    }
}
