use crate::{
    core::error_handling::FerrousDBError,
    core::parser::command::{SQLCommand, SourceQuery},
    DataType,
};
use sqlparser::ast::{
    DescribeAlias, Expr, Insert, Query, SetExpr, Statement, UnaryOperator, Value, With,
};

use super::statements::{self, Words};
use super::triggers;
use crate::core::advanced_sql::{self, written};
use crate::core::condition::Condition;
use crate::core::constraints::table_from_sql;
use crate::core::names;
use crate::core::params::{self, Marks, Shape};
use crate::core::parser::limits::{parse_tokens, parse_with_values, parser_error};
use crate::core::query::{supported_select, Select};
use crate::core::row::{hex, Real};
use crate::core::trigger::{bind_row, RowValues};
use sqlparser::{
    keywords::Keyword,
    parser::Parser,
    tokenizer::{Token, TokenWithLocation},
};

pub fn parse_sql(sql: &str) -> Result<SQLCommand, FerrousDBError> {
    parse_sql_with(sql, &[])
}

/// What a statement is read for.
#[derive(Clone, Copy, PartialEq)]
enum Origin {
    /// To run it.
    Statement,
    /// To run it many times, with marks in the place of its parameters.
    Marked,
    /// To run it in a trigger.
    Trigger,
}

/// Reads a statement once, to be run many times with values for its
/// parameters, which `shape` says it has. In the place of each there is a mark
/// ([`params::Marks`]), which the value takes when the statement runs.
///
/// Fails where a mark cannot stand for every value, as where something is
/// computed from a parameter as the statement is read: in a value of an
/// `INSERT` or of a `SET` that is not the parameter alone.
pub(crate) fn parse_marked(sql: &str, shape: &Shape) -> Result<SQLCommand, FerrousDBError> {
    let mark = |mut tokens: Vec<TokenWithLocation>| {
        let mut numbers = shape.numbers();
        for TokenWithLocation { token, .. } in &mut tokens {
            if let Token::Placeholder(_) = token {
                let number = numbers.next().ok_or_else(|| {
                    FerrousDBError::ParseError("The parameters changed".to_string())
                })?;
                *token = Marks::token(number);
            }
        }
        Ok(tokens)
    };
    parse_tokens(sql, mark, |parser| {
        read_command(parser, sql, !shape.is_empty(), Origin::Marked)
    })
}

/// Whether the marks of the parameters in a statement are where they can be:
/// only alone, in what an `INSERT` or a `SET` is given.
fn marks_are_alone(statement: &Statement) -> bool {
    fn is_alone(expr: &Expr) -> bool {
        match expr {
            Expr::Nested(inner) => is_alone(inner),
            Expr::Value(Value::HexStringLiteral(digits)) => {
                Marks::number_in_digits(digits).is_some()
            }
            _ => false,
        }
    }
    let fits = |expr: &Expr| !Marks::are_in(&expr.to_string()) || is_alone(expr);
    match statement {
        Statement::Insert(insert) => match insert.source.as_deref() {
            Some(query) => match query.body.as_ref() {
                SetExpr::Values(values) => values.rows.iter().flatten().all(fits),
                // SELECT keeps the expressions that take marks as text.
                _ => true,
            },
            None => true,
        },
        Statement::Update { assignments, .. } => {
            assignments.iter().all(|assignment| fits(&assignment.value))
        }
        _ => true,
    }
}

/// Reads a statement with `values` for its parameters, where `None` is NULL.
pub fn parse_sql_with(
    sql: &str,
    values: &[Option<DataType>],
) -> Result<SQLCommand, FerrousDBError> {
    parse_with_values(sql, values, |parser| {
        read_command(parser, sql, !values.is_empty(), Origin::Statement)
    })
}

/// Reads a statement of a trigger, where `value` gives what `NEW.a`, with true,
/// and `OLD.a` are.
pub(crate) fn parse_sql_for_row(
    sql: &str,
    value: &RowValues,
) -> Result<SQLCommand, FerrousDBError> {
    parse_tokens(
        sql,
        |tokens| bind_row(tokens, value),
        |parser| match read_command(parser, sql, false, Origin::Trigger)? {
            SQLCommand::InsertSelect { .. } => Err(FerrousDBError::ParseError(
                "INSERT ... SELECT in a trigger is not supported".to_string(),
            )),
            command => Ok(command),
        },
    )
}

/// Fails if a statement with parameters, which are left as they are written,
/// is wrong whatever their values are: if it is not SQL, or not one statement,
/// or one of those that take no parameters.
pub(crate) fn check_written(sql: &str, has_parameters: bool) -> Result<(), FerrousDBError> {
    let check = |parser: &mut Parser| {
        let words = Words::ahead_of(parser);
        if words.trigger_verb().is_some()
            || words.is_pragma()
            || matches!(&parser.peek_token().token, Token::Word(w) if w.keyword == Keyword::ANALYZE || w.value.eq_ignore_ascii_case("VACUUM"))
            || is_begin_concurrent(parser)
            || is_create_special_index(parser)
        {
            return match has_parameters {
                true => Err(no_parameters()),
                false => Ok(()),
            };
        }
        if words.is_explain_query_plan() {
            for _ in 0..3 {
                parser.next_token();
            }
            return supported_select(explained(&statements_of(parser)?)?).map(|_| ());
        }
        let after_with = words_after_with(parser)?;
        let ast = statements_of(parser)?;
        match the_statement(&ast, has_parameters)? {
            Statement::Query(query) if written_after_with(query) => {
                let (_, insert) = insert_after_with(query)?;
                statements::check_insert_options(insert, &after_with.unwrap_or(words))
            }
            Statement::Query(query) => {
                if advanced_sql::is_advanced_query(query) {
                    advanced_sql::validate_query(query)
                } else {
                    supported_select(query).map(|_| ())
                }
            }
            Statement::Update { table, from, .. } => {
                if from.is_none() {
                    statements::plain_table("UPDATE", table, &words, 1).map(|_| ())
                } else {
                    Ok(())
                }
            }
            Statement::Delete(delete) => statements::delete_target(delete, &words).map(|_| ()),
            Statement::Insert(insert) => statements::check_insert_options(insert, &words),
            _ => Ok(()),
        }
    };
    match parse_tokens(sql, Ok, check) {
        Err(FerrousDBError::ParseError(detail))
            if detail.contains("Expected: literal int, found: ?") =>
        {
            // Type lengths accept only literal integer tokens in sqlparser.
            // A later execution parses the actual values in those positions.
            parse_tokens(
                sql,
                |mut tokens| {
                    for token in &mut tokens {
                        if matches!(&token.token, Token::Placeholder(_)) {
                            token.token = Token::Number("1".to_string(), false);
                        }
                    }
                    Ok(tokens)
                },
                check,
            )
        }
        result => result,
    }
}

fn no_parameters() -> FerrousDBError {
    FerrousDBError::ParseError("Parameters are for SELECT, INSERT, UPDATE and DELETE".to_string())
}

/// The statements that are left, with nothing after them.
fn statements_of(parser: &mut Parser) -> Result<Vec<Statement>, FerrousDBError> {
    let ast = parser.parse_statements().map_err(parser_error)?;
    // The parser takes END for the end of a block and leaves the rest unread,
    // even if it is the WHERE of a DELETE.
    let next = parser.peek_token();
    if next.token != Token::EOF {
        return Err(FerrousDBError::ParseError(format!(
            "Unexpected {} after the statement",
            next.token
        )));
    }
    Ok(ast)
}

/// The only statement of `ast`, which has parameters if `has_parameters`.
fn the_statement(ast: &[Statement], has_parameters: bool) -> Result<&Statement, FerrousDBError> {
    let [statement] = ast else {
        return Err(single_statements());
    };
    let takes_parameters = matches!(
        statement,
        Statement::Query(_)
            | Statement::Insert(_)
            | Statement::Update { .. }
            | Statement::Delete(_)
    );
    match has_parameters && !takes_parameters {
        true => Err(no_parameters()),
        false => Ok(statement),
    }
}

fn single_statements() -> FerrousDBError {
    FerrousDBError::ParseError("Only single SQL statements are supported".to_string())
}

/// Fails if `command`, read with marks for its parameters, has one in a query
/// for the extended engine. That engine reads the text again where the values
/// that take the place of the marks are not, so such a statement is read
/// again each time it runs, with its values in it.
fn without_marks_in_extended(
    command: SQLCommand,
    marked: bool,
) -> Result<SQLCommand, FerrousDBError> {
    let has_marks = match &command {
        SQLCommand::ExtendedQuery(text)
        | SQLCommand::InsertSelect {
            query: SourceQuery::Extended(text),
            ..
        }
        | SQLCommand::CreateView {
            query: SourceQuery::Extended(text),
            ..
        } => Marks::are_in(text),
        // A query is made of its texts when it runs.
        SQLCommand::UpdateFrom {
            assignments,
            from_sql,
            condition,
            returning,
            ..
        } => {
            let mut texts = assignments.iter().map(|(_, value)| value);
            let mut items = returning.iter().flatten();
            texts.any(|value| Marks::are_in(value))
                || Marks::are_in(from_sql)
                || condition.as_deref().is_some_and(Marks::are_in)
                || items.any(|item| Marks::are_in(&item.to_string()))
        }
        _ => return Ok(command),
    };
    match marked && has_marks {
        true => Err(read_again()),
        false => Ok(command),
    }
}

fn read_again() -> FerrousDBError {
    FerrousDBError::ParseError(
        "A parameter in a query that is read again as the statement runs".to_string(),
    )
}

/// The words of the statement after a WITH, if `parser` is before one.
///
/// The parser reads `INSERT OR IGNORE` only when nothing is before it, and
/// what it says of one after a WITH is that the SQL is wrong, which it is not.
fn words_after_with(parser: &mut Parser) -> Result<Option<Words>, FerrousDBError> {
    let Some(words) = Words::after_with(parser) else {
        return Ok(None);
    };
    let refused = if words.is_insert_or() {
        "OR in an INSERT after WITH"
    } else if words.starts_with(Keyword::DELETE) {
        "WITH before DELETE"
    } else if words.starts_with(Keyword::UPDATE) {
        "WITH before UPDATE"
    } else {
        return Ok(Some(words));
    };
    Err(FerrousDBError::ParseError(format!(
        "{refused} is not supported"
    )))
}

/// Whether `query` is a statement that changes rows, with a WITH before it,
/// which the parser reads as a query.
fn written_after_with(query: &Query) -> bool {
    matches!(*query.body, SetExpr::Insert(_) | SetExpr::Update(_))
}

/// The WITH and the INSERT of `WITH ... INSERT`.
fn insert_after_with(query: &Query) -> Result<(&With, &Insert), FerrousDBError> {
    let Query {
        with,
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
    let insert = match body.as_ref() {
        SetExpr::Insert(Statement::Insert(insert)) => insert,
        SetExpr::Update(_) => {
            return Err(FerrousDBError::ParseError(
                "WITH before UPDATE is not supported".to_string(),
            ))
        }
        _ => {
            return Err(FerrousDBError::ParseError(
                "WITH is supported before SELECT and INSERT only".to_string(),
            ))
        }
    };
    // The parser reads none of these after an INSERT.
    statements::refuse(
        "INSERT",
        &[
            (order_by.is_some(), "ORDER BY"),
            (limit.is_some() || !limit_by.is_empty(), "LIMIT"),
            (offset.is_some(), "OFFSET"),
            (fetch.is_some(), "FETCH"),
            (!locks.is_empty() || for_clause.is_some(), "FOR"),
            (settings.is_some(), "SETTINGS"),
            (format_clause.is_some(), "FORMAT"),
        ],
    )?;
    match with {
        Some(with) => Ok((with, insert)),
        // An INSERT is a query for the parser only after a WITH.
        None => Err(FerrousDBError::ParseError(
            "WITH is supported before SELECT and INSERT only".to_string(),
        )),
    }
}

/// The `SELECT` that follows `EXPLAIN QUERY PLAN`.
fn explained(ast: &[Statement]) -> Result<&sqlparser::ast::Query, FerrousDBError> {
    match ast {
        [Statement::Query(query)] => Ok(query),
        [_] => Err(FerrousDBError::ParseError(
            "EXPLAIN QUERY PLAN is supported only of a SELECT".to_string(),
        )),
        _ => Err(single_statements()),
    }
}

/// Reads a statement, which has parameters or, read as [`Origin::Marked`],
/// marks for them.
fn read_command(
    parser: &mut Parser,
    sql: &str,
    has_parameters: bool,
    origin: Origin,
) -> Result<SQLCommand, FerrousDBError> {
    let marked = origin == Origin::Marked;
    let words = Words::ahead_of(parser);
    match words.trigger_verb() {
        Some(_) if has_parameters => return Err(no_parameters()),
        Some(Keyword::CREATE) => return triggers::create(parser),
        Some(_) => return triggers::drop(parser),
        None => {}
    }
    if words.is_pragma() {
        if has_parameters {
            return Err(no_parameters());
        }
        return statements::pragma(parser);
    }
    if is_create_special_index(parser) {
        if has_parameters {
            return Err(no_parameters());
        }
        return parse_create_special_index(parser);
    }
    if is_begin_concurrent(parser) {
        if has_parameters {
            return Err(no_parameters());
        }
        parser.next_token(); // BEGIN
        parser.next_token(); // CONCURRENT
        if matches!(&parser.peek_token().token, Token::Word(w) if w.keyword == Keyword::TRANSACTION)
        {
            parser.next_token();
        }
        while parser.peek_token().token == Token::SemiColon {
            parser.next_token();
        }
        if parser.peek_token().token != Token::EOF {
            return Err(FerrousDBError::ParseError(format!(
                "Unexpected {} after BEGIN CONCURRENT",
                parser.peek_token().token
            )));
        }
        return Ok(SQLCommand::BeginConcurrent);
    }
    if matches!(&parser.peek_token().token, Token::Word(w) if w.value.eq_ignore_ascii_case("VACUUM"))
    {
        if has_parameters {
            return Err(no_parameters());
        }
        parser.next_token();
        while parser.peek_token().token == Token::SemiColon {
            parser.next_token();
        }
        if parser.peek_token().token != Token::EOF {
            return Err(FerrousDBError::ParseError(format!(
                "Unexpected {} after VACUUM",
                parser.peek_token().token
            )));
        }
        return Ok(SQLCommand::Vacuum);
    }
    if matches!(&parser.peek_token().token, Token::Word(w) if w.keyword == Keyword::ANALYZE) {
        if has_parameters {
            return Err(no_parameters());
        }
        parser.next_token();
        let table = match parser.peek_token().token {
            Token::EOF | Token::SemiColon => None,
            _ => {
                let name = parser.parse_object_name(false).map_err(parser_error)?;
                Some(names::plain(&name, "a table")?)
            }
        };
        while parser.peek_token().token == Token::SemiColon {
            parser.next_token();
        }
        if parser.peek_token().token != Token::EOF {
            return Err(FerrousDBError::ParseError(format!(
                "Unexpected {} after ANALYZE",
                parser.peek_token().token
            )));
        }
        return Ok(SQLCommand::Analyze { table });
    }
    if words.is_explain_query_plan() {
        for _ in 0..3 {
            parser.next_token();
        }
        let ast = statements_of(parser)?;
        return Select::from_ast(explained(&ast)?).map(SQLCommand::ExplainQueryPlan);
    }
    // Handle SQLite `INSERT OR IGNORE INTO ...` and `INSERT OR REPLACE INTO ...`
    // cleanly regardless of GenericDialect's insert-or rules.
    let or_conflict = parse_insert_or_prefix(parser)?;
    let after_with = words_after_with(parser)?;
    let ast = statements_of(parser)?;
    let statement = the_statement(&ast, has_parameters)?;
    if marked && !marks_are_alone(statement) {
        return Err(FerrousDBError::ParseError(
            "A value computed from a parameter as the statement is read".to_string(),
        ));
    }

    match statement {
        Statement::CreateTable(create_table) => {
            let table_name = names::plain(&create_table.name, "a table")?;
            if let Some(query) = &create_table.query {
                if !create_table.columns.is_empty() || !create_table.constraints.is_empty() {
                    return Err(FerrousDBError::ParseError(
                        "CREATE TABLE ... AS SELECT with explicit column definitions is not supported"
                            .to_string(),
                    ));
                }
                if create_table.or_replace
                    || create_table.like.is_some()
                    || create_table.clone.is_some()
                {
                    return Err(FerrousDBError::ParseError(
                        "Unsupported option in CREATE TABLE ... AS SELECT".to_string(),
                    ));
                }
                Ok(SQLCommand::CreateTableAs {
                    name: table_name,
                    if_not_exists: create_table.if_not_exists,
                    temporary: create_table.temporary,
                    query_sql: written::query(query)?,
                })
            } else {
                let (columns, constraints) = table_from_sql(create_table, sql)?;
                Ok(SQLCommand::CreateTable {
                    name: table_name,
                    columns,
                    constraints,
                    if_not_exists: create_table.if_not_exists,
                    temporary: create_table.temporary,
                })
            }
        }
        Statement::Insert(insert) => {
            let command = statements::insert(insert, None, &words, or_conflict)?;
            without_marks_in_extended(command, marked)
        }
        Statement::Query(query) if written_after_with(query) => {
            let (with, insert) = insert_after_with(query)?;
            let words = after_with.unwrap_or(words);
            let command = statements::insert(insert, Some(with), &words, None)?;
            without_marks_in_extended(command, marked)
        }
        Statement::Query(query) => {
            if advanced_sql::is_advanced_query(query) {
                advanced_sql::validate_query(query)?;
                if let Some(select) = advanced_sql::merge::as_one_select(query) {
                    return Ok(SQLCommand::SelectFrom(select));
                }
                let command = SQLCommand::ExtendedQuery(written::query(query)?);
                without_marks_in_extended(command, marked)
            } else {
                Select::from_ast(query).map(SQLCommand::SelectFrom)
            }
        }
        Statement::Update {
            table,
            assignments,
            from,
            selection,
            returning,
        } => {
            if let Some(from_tables) = from {
                let (table_name, alias) = match &table.relation {
                    sqlparser::ast::TableFactor::Table { name, alias, .. } => {
                        let tname = names::plain(name, "a table")?;
                        let aname = alias.as_ref().map(|a| a.name.value.clone());
                        (tname, aname)
                    }
                    other => {
                        return Err(FerrousDBError::ParseError(format!(
                            "Unsupported UPDATE target: {other}"
                        )));
                    }
                };
                if !table.joins.is_empty() {
                    return Err(FerrousDBError::ParseError(
                        "JOIN on the target table of UPDATE is not supported; place joins in FROM"
                            .to_string(),
                    ));
                }
                let mut assigns = Vec::with_capacity(assignments.len());
                for a in assignments {
                    let col = match &a.target {
                        sqlparser::ast::AssignmentTarget::ColumnName(
                            sqlparser::ast::ObjectName(parts),
                        ) => match parts.as_slice() {
                            [c] => c.value.clone(),
                            _ => {
                                return Err(FerrousDBError::ParseError(format!(
                                    "{} as a column to SET is not supported",
                                    a.target
                                )))
                            }
                        },
                        other => {
                            return Err(FerrousDBError::ParseError(format!(
                                "{other} as a column to SET is not supported"
                            )))
                        }
                    };
                    assigns.push((col, written::expression(&a.value)?));
                }
                let from_sql = written::source(from_tables)?;
                let cond = selection.as_ref().map(written::expression).transpose()?;
                let ret = returning
                    .as_deref()
                    .map(statements::parse_returning_items)
                    .transpose()?;
                let command = SQLCommand::UpdateFrom {
                    table: table_name,
                    alias,
                    assignments: assigns,
                    from_sql,
                    condition: cond,
                    returning: ret,
                };
                return without_marks_in_extended(command, marked);
            }
            let table_name = statements::plain_table("UPDATE", table, &words, 1)?;
            let assigns = statements::assignments(assignments)?;
            let cond = where_text(selection.as_ref(), origin)?;
            if let Some(ret) = returning {
                Ok(SQLCommand::UpdateReturning {
                    table: table_name,
                    assignments: assigns,
                    condition: cond,
                    returning: statements::parse_returning_items(ret)?,
                })
            } else {
                Ok(SQLCommand::Update {
                    table: table_name,
                    assignments: assigns,
                    condition: cond,
                })
            }
        }
        Statement::Delete(delete) => {
            let (table_name, returning) = statements::delete_target(delete, &words)?;
            let cond = where_text(delete.selection.as_ref(), origin)?;
            if let Some(ret) = returning {
                Ok(SQLCommand::DeleteReturning {
                    table: table_name,
                    condition: cond,
                    returning: ret,
                })
            } else {
                Ok(SQLCommand::DeleteFrom {
                    table: table_name,
                    condition: cond,
                })
            }
        }
        Statement::CreateIndex(create_index) => statements::create_index(create_index, &words),
        statement @ Statement::Drop { .. } => statements::drop(statement),
        statement @ Statement::AlterTable { .. } => statements::alter_table(statement, sql),
        statement @ (Statement::StartTransaction { .. }
        | Statement::Commit { .. }
        | Statement::Rollback { .. }
        | Statement::Savepoint { .. }
        | Statement::ReleaseSavepoint { .. }) => statements::transaction(statement, &words),
        statement @ Statement::CreateView { .. } => {
            without_marks_in_extended(statements::create_view(statement, sql)?, marked)
        }
        Statement::Explain { .. }
        | Statement::ExplainTable {
            describe_alias: DescribeAlias::Explain,
            ..
        } => Err(FerrousDBError::ParseError(
            "EXPLAIN is supported only as EXPLAIN QUERY PLAN, of a SELECT".to_string(),
        )),
        _ => Err(FerrousDBError::ParseError(format!(
            "Unsupported SQL command: {}",
            words
        ))),
    }
}

/// Returns `true` when the next three tokens are `CREATE FULLTEXT INDEX` or
/// `CREATE VECTOR INDEX`.
fn is_create_special_index(parser: &Parser) -> bool {
    let t0 =
        matches!(&parser.peek_nth_token(0).token, Token::Word(w) if w.keyword == Keyword::CREATE);
    let t1 = matches!(&parser.peek_nth_token(1).token, Token::Word(w) if w.value.eq_ignore_ascii_case("FULLTEXT") || w.value.eq_ignore_ascii_case("VECTOR"));
    let t2 =
        matches!(&parser.peek_nth_token(2).token, Token::Word(w) if w.keyword == Keyword::INDEX);
    t0 && t1 && t2
}

/// Parses `CREATE FULLTEXT INDEX [IF NOT EXISTS] name ON table (col)` or
/// `CREATE VECTOR INDEX [IF NOT EXISTS] name ON table (col) [USING cosine|l2]`.
fn parse_create_special_index(parser: &mut Parser) -> Result<SQLCommand, FerrousDBError> {
    parser.next_token(); // CREATE
    let is_vector = matches!(&parser.next_token().token, Token::Word(w) if w.value.eq_ignore_ascii_case("VECTOR"));
    parser.next_token(); // INDEX

    let if_not_exists = parser.parse_keywords(&[Keyword::IF, Keyword::NOT, Keyword::EXISTS]);
    let idx_obj = parser.parse_object_name(false).map_err(parser_error)?;
    let name = names::plain(&idx_obj, "an index")?;

    parser.expect_keyword(Keyword::ON).map_err(parser_error)?;
    let table_obj = parser.parse_object_name(false).map_err(parser_error)?;
    let table = names::plain(&table_obj, "a table")?;

    parser.expect_token(&Token::LParen).map_err(parser_error)?;
    let col_ident = parser.parse_identifier(false).map_err(parser_error)?;
    let column = col_ident.value;
    parser.expect_token(&Token::RParen).map_err(parser_error)?;

    let mut metric = "cosine".to_string();
    if is_vector && parser.parse_keyword(Keyword::USING) {
        let metric_ident = parser.parse_identifier(false).map_err(parser_error)?;
        let parsed = crate::core::vector::VectorMetric::parse(&metric_ident.value)?;
        metric = parsed.as_str().to_string();
    }

    while parser.peek_token().token == Token::SemiColon {
        parser.next_token();
    }
    if parser.peek_token().token != Token::EOF {
        return Err(FerrousDBError::ParseError(format!(
            "Unexpected {} after CREATE {} INDEX",
            parser.peek_token().token,
            if is_vector { "VECTOR" } else { "FULLTEXT" }
        )));
    }

    if is_vector {
        Ok(SQLCommand::CreateVectorIndex {
            name,
            table,
            column,
            metric,
            if_not_exists,
        })
    } else {
        Ok(SQLCommand::CreateFullTextIndex {
            name,
            table,
            column,
            if_not_exists,
        })
    }
}

/// Detects and consumes `OR IGNORE` / `OR REPLACE` immediately after `INSERT`
/// by stepping past `OR <action>` when present so `sqlparser` parses the rest
/// as a standard `INSERT ...` statement.
fn parse_insert_or_prefix(
    parser: &mut Parser,
) -> Result<Option<crate::core::parser::command::ConflictAction>, FerrousDBError> {
    let t0 =
        matches!(&parser.peek_nth_token(0).token, Token::Word(w) if w.keyword == Keyword::INSERT);
    let t1 = matches!(&parser.peek_nth_token(1).token, Token::Word(w) if w.keyword == Keyword::OR);
    if !(t0 && t1) {
        return Ok(None);
    }
    let action = match &parser.peek_nth_token(2).token {
        Token::Word(w) if w.value.eq_ignore_ascii_case("IGNORE") => {
            crate::core::parser::command::ConflictAction::Ignore
        }
        Token::Word(w) if w.value.eq_ignore_ascii_case("REPLACE") => {
            crate::core::parser::command::ConflictAction::Replace
        }
        other => {
            return Err(FerrousDBError::ParseError(format!(
                "OR {other} in INSERT is not supported"
            )));
        }
    };
    // Rebuild parser token stream with `OR <action>` stripped out, preserving exact tokens.
    let insert_tok = parser.next_token();
    let _or_tok = parser.next_token();
    let _act_tok = parser.next_token();
    let mut rest = vec![insert_tok];
    loop {
        let tok = parser.next_token();
        if tok.token == Token::EOF {
            break;
        }
        rest.push(tok);
    }
    *parser =
        Parser::new(&crate::core::parser::dialect::FerrousDialect).with_tokens_with_locations(rest);
    Ok(Some(action))
}

/// Returns `true` when the next two tokens are `BEGIN CONCURRENT`.
fn is_begin_concurrent(parser: &Parser) -> bool {
    matches!(&parser.peek_nth_token(0).token, Token::Word(w) if w.keyword == Keyword::BEGIN)
        && matches!(&parser.peek_nth_token(1).token, Token::Word(w) if w.value.eq_ignore_ascii_case("CONCURRENT"))
}

/// Converts a literal written in the SQL text to the value it stands for.
pub(crate) fn literal(expr: &Expr) -> Result<DataType, FerrousDBError> {
    let unsupported = || literal_error(expr);
    if let Some(flag) = params::flag(expr) {
        return Ok(DataType::Boolean(flag));
    }
    match expr {
        Expr::Nested(inner) => literal(inner),
        Expr::Value(Value::Number(digits, _)) => number(digits).ok_or_else(unsupported),
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr: negated,
        } => match negated.as_ref() {
            Expr::Value(Value::Number(digits, _)) => {
                // That of a parameter may have a sign of its own.
                let digits = match digits.strip_prefix('-') {
                    Some(digits) => digits.to_string(),
                    None => format!("-{digits}"),
                };
                number(&digits).ok_or_else(unsupported)
            }
            _ => Err(unsupported()),
        },
        Expr::Value(Value::HexStringLiteral(digits)) => {
            let bytes = hex::decode(digits).ok_or_else(unsupported)?;
            Ok(DataType::Blob(bytes.into()))
        }
        // What the value of a parameter becomes is the second.
        Expr::Value(Value::SingleQuotedString(text) | Value::TripleSingleQuotedString(text)) => {
            Ok(DataType::Text(text.clone()))
        }
        _ => Err(unsupported()),
    }
}

/// Says that an expression is not one of the values there are.
pub(crate) fn literal_error(expr: &Expr) -> FerrousDBError {
    FerrousDBError::ParseError(format!(
        "Unsupported value {}: use a number, 'text' in quotes, x'..' for bytes, true or false",
        expr
    ))
}

/// A number, which is whole unless it has a point or an exponent. One that is
/// too large for what it is has no value.
pub(super) fn number(digits: &str) -> Option<DataType> {
    match digits.contains(['.', 'e', 'E']) {
        true => Real::parse(digits).map(DataType::Real),
        false => digits.parse().ok().map(DataType::Integer),
    }
}

/// The text of a `WHERE` clause, in the form `FerrousDB::update`,
/// `FerrousDB::delete_from` and `FerrousDB::get_page_where` take.
///
/// A condition the database cannot evaluate is an error here. Dropping it
/// would change, delete or return rows that were not asked for.
fn where_text(selection: Option<&Expr>, origin: Origin) -> Result<Option<String>, FerrousDBError> {
    let Some(expr) = selection else {
        return Ok(None);
    };
    let Some(text) = advanced_sql::condition::text_of(expr)? else {
        return Condition::unqualified(expr)?.to_sql().map(Some);
    };
    match origin {
        Origin::Trigger => Err(FerrousDBError::ParseError(
            "A subquery in a trigger is not supported".to_string(),
        )),
        // As the queries of `without_marks_in_extended`.
        Origin::Marked if Marks::are_in(&text) => Err(read_again()),
        Origin::Marked | Origin::Statement => Ok(Some(text)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::index::{IndexKey, IndexType, IndexedValue};
    use crate::core::parser::command::{Assignment, Inserted};
    use crate::core::query::{Key, OrderBy, SelectItem, Term};
    use std::collections::HashMap;

    fn text(value: &str) -> DataType {
        DataType::Text(value.to_string())
    }

    #[test]
    fn insert_reads_every_row_with_its_nulls() {
        let some = |value| Inserted::Value(Some(value));
        let null = || Inserted::Value(None);
        let int = |value| some(DataType::Integer(value));
        let names = |names: &[&str]| Some(names.iter().map(|name| name.to_string()).collect());
        for (sql, columns, rows) in [
            (
                "INSERT INTO t (a, b, c, d, e) VALUES ('it''s', -7, true, 'x y', 9999999999)",
                names(&["a", "b", "c", "d", "e"]),
                vec![vec![
                    some(text("it's")),
                    int(-7),
                    some(DataType::Boolean(true)),
                    some(text("x y")),
                    int(9_999_999_999),
                ]],
            ),
            (
                "INSERT INTO t (a, \"b\") VALUES (1, NULL), (null, 2)",
                names(&["a", "b"]),
                vec![vec![int(1), null()], vec![null(), int(2)]],
            ),
            (
                "INSERT INTO t VALUES (1 + 1, -(2), (3)), (NULL + 1, ABS(-4), 'a' = 'b')",
                None,
                vec![
                    vec![int(2), int(-2), int(3)],
                    vec![null(), int(4), some(DataType::Boolean(false))],
                ],
            ),
            (
                "INSERT INTO t VALUES (DEFAULT, default), (1, NULL)",
                None,
                vec![
                    vec![Inserted::Default, Inserted::Default],
                    vec![int(1), null()],
                ],
            ),
            (
                "INSERT INTO t DEFAULT VALUES",
                Some(Vec::new()),
                vec![Vec::new()],
            ),
            (
                // Whether the rows fit the table is not known here.
                "INSERT INTO t VALUES (1), (2, 3)",
                None,
                vec![vec![int(1)], vec![int(2), int(3)]],
            ),
        ] {
            let table = "t".to_string();
            assert_eq!(
                parse_sql(sql).unwrap(),
                SQLCommand::InsertInto {
                    table,
                    columns,
                    rows
                }
            );
        }
    }

    #[test]
    fn insert_refuses_what_it_would_otherwise_drop_or_garble() {
        for (sql, expected) in [
            ("INSERT INTO t (a, b) VALUES (1)", "2 columns but 1 values"),
            (
                "INSERT INTO t (a) VALUES (1), (1, 2)",
                "1 columns but 2 values",
            ),
            ("INSERT INTO t (a, a) VALUES (1, 2)", "more than once"),
            ("INSERT INTO t (a) VALUES (1e999)", "1e999"),
            ("INSERT INTO t (a) VALUES (99999999999999999999)", "9999"),
            ("INSERT INTO t (a) VALUES (x'0')", "X'0'"),
            ("INSERT INTO t (a) VALUES (x'zz')", "X'zz'"),
            ("INSERT INTO t (a) VALUES (bare)", "bare"),
            ("INSERT INTO t (a) VALUES (\"text\")", "\"text\""),
            ("INSERT INTO t (a) VALUES (`text`)", "text"),
            ("INSERT INTO t (a) VALUES (b + 1)", "Unsupported value b"),
            ("INSERT INTO t (a) VALUES (t.b)", "t.b"),
            ("INSERT INTO t (a) VALUES (1 + 'x')", "'x' is TEXT"),
            ("INSERT INTO t (a) VALUES (-'x')", "'x' is TEXT"),
            ("INSERT INTO t (a) VALUES (1 / 0)", "divides by zero"),
            ("INSERT INTO t (a) VALUES (COUNT(*))", "COUNT(*)"),
            ("INSERT INTO t (a) VALUES ((SELECT 1))", "Subqueries"),
            ("INSERT INTO t (a) VALUES (DEFAULT + 1)", "DEFAULT"),
            ("INSERT INTO t (a) VALUES (\"default\")", "\"default\""),
            ("INSERT INTO t (a) DEFAULT VALUES", "DEFAULT"),
            ("INSERT INTO t (a, a) SELECT a, a FROM u", "more than once"),
            ("INSERT INTO t (VALUES (1))", "found: ("),
            ("INSERT INTO t TABLE u", "Unsupported query type"),
            ("INSERT INTO t VALUES (1), (2) LIMIT 1", "LIMIT"),
            ("INSERT INTO t VALUES (1), (2) OFFSET 1", "OFFSET"),
            ("INSERT INTO t VALUES (1), (2) ORDER BY 1", "ORDER BY"),
            (
                "INSERT INTO t VALUES (1), (2) FETCH FIRST 1 ROW ONLY",
                "FETCH",
            ),
            ("INSERT INTO t VALUES (1) FOR UPDATE", "FOR"),
            ("INSERT INTO t VALUES (1) SETTINGS x = 1", "SETTINGS"),
            ("INSERT INTO t VALUES (1) FORMAT JSON", "FORMAT"),
            ("INSERT INTO t WITH u AS (SELECT 1) VALUES (1)", "WITH"),
            ("INSERT INTO t VALUES ROW (1)", "VALUES ROW"),
            (
                "INSERT INTO t (a) VALUES (1) ON DUPLICATE KEY UPDATE a = 2",
                "ON DUPLICATE KEY",
            ),
            ("INSERT INTO t (a) VALUES (1) AS new", "AS"),
            ("INSERT LOW_PRIORITY INTO t (a) VALUES (1)", "priority"),
            ("INSERT OVERWRITE t (a) VALUES (1)", "OVERWRITE"),
            ("INSERT INTO TABLE t (a) VALUES (1)", "TABLE"),
            ("INSERT INTO t PARTITION (a = 1) VALUES (1)", "PARTITION"),
            // The parser reads LOCAL and keeps no trace of it.
            ("INSERT INTO LOCAL t VALUES (1)", "LOCAL in INSERT"),
            ("INSERT local t (a) VALUES (1)", "LOCAL in INSERT"),
            (
                ";; INSERT /* to */ INTO -- the\n Local t VALUES (1)",
                "LOCAL in INSERT",
            ),
            ("INSERT OVERWRITE LOCAL t VALUES (1)", "OVERWRITE"),
            ("INSERT INTO local (a) VALUES (1)", "found: ("),
            // Syntax the parser itself does not know in this dialect.
            ("INSERT INTO t AS u (a) VALUES (1)", "AS"),
            ("INSERT INTO t () VALUES ()", ")"),
        ] {
            let err = parse_sql(sql).expect_err(sql).to_string();
            assert!(err.contains(expected), "{}: {}", sql, err);
        }
    }

    #[test]
    fn update_and_delete_keep_the_text_of_their_condition() {
        let value = Assignment::Value;
        assert_eq!(
            parse_sql("DELETE FROM users WHERE name = 'O''Brien'").unwrap(),
            SQLCommand::DeleteFrom {
                table: "users".to_string(),
                condition: Some("name = 'O''Brien'".to_string()),
            }
        );
        assert_eq!(
            parse_sql("DELETE FROM users WHERE NOT (age < -5 OR name <> \"x\") AND active")
                .unwrap(),
            SQLCommand::DeleteFrom {
                table: "users".to_string(),
                // In a condition double quotes mark a name.
                condition: Some("NOT (age < -5 OR name <> x) AND active".to_string()),
            }
        );
        assert_eq!(
            parse_sql("DELETE FROM users").unwrap(),
            SQLCommand::DeleteFrom {
                table: "users".to_string(),
                condition: None,
            }
        );
        assert_eq!(
            parse_sql("UPDATE users SET age = 31, active = false WHERE age = 30").unwrap(),
            SQLCommand::Update {
                table: "users".to_string(),
                assignments: HashMap::from([
                    ("age".to_string(), value(Some(DataType::Integer(31)))),
                    ("active".to_string(), value(Some(DataType::Boolean(false)))),
                ]),
                condition: Some("age = 30".to_string()),
            }
        );
        assert_eq!(
            parse_sql("UPDATE users SET \"age\" = NULL").unwrap(),
            SQLCommand::Update {
                table: "users".to_string(),
                assignments: HashMap::from([("age".to_string(), value(None))]),
                condition: None,
            }
        );
        // What needs no row is computed here, and the rest is kept as text.
        let expr = |text: &str| Assignment::Expr(text.to_string());
        for (written, read) in [
            ("1 + 2 * 3", value(Some(DataType::Integer(7)))),
            ("LOWER('A') || 'b'", value(Some(text("ab")))),
            ("1 = 1 AND NOT false", value(Some(DataType::Boolean(true)))),
            ("NULLIF(1, 1)", value(None)),
            ("DEFAULT", Assignment::Default),
            ("\"default\"", expr("\"default\"")),
            ("b", expr("b")),
            ("\"b\"", expr("b")),
            ("(a) + -(1)", expr("a + -1")),
            ("\"select\" || 'x'", expr("\"select\" || 'x'")),
            (
                "case when a>1 then 'x' end",
                expr("CASE WHEN a > 1 THEN 'x' END"),
            ),
        ] {
            assert_eq!(
                parse_sql(&format!("UPDATE t SET a = {written}")).unwrap(),
                SQLCommand::Update {
                    table: "t".to_string(),
                    assignments: HashMap::from([("a".to_string(), read)]),
                    condition: None,
                },
                "{written}"
            );
        }
    }

    #[test]
    fn update_and_delete_refuse_the_clauses_they_would_otherwise_ignore() {
        for (sql, expected) in [
            ("UPDATE t JOIN u ON true SET a = 1", "JOIN in UPDATE"),
            ("UPDATE t AS x SET a = 1", "An alias in UPDATE"),
            ("UPDATE t x SET a = 1 WHERE a = 2", "An alias in UPDATE"),
            ("UPDATE (SELECT 1) SET a = 1", "the name of a table"),
            ("UPDATE t SET t.a = 1", "t.a"),
            ("UPDATE t SET (a, b) = (1, 2)", "(a, b)"),
            ("UPDATE t SET a = 1, \"a\" = 2", "more than once"),
            ("UPDATE t SET a = NULL, a = 2", "more than once"),
            ("UPDATE t SET a = 1 LIMIT 1", "LIMIT"),
            ("UPDATE t SET a = 1 ORDER BY a", "ORDER"),
            ("UPDATE t, u SET a = 1", ","),
            ("DELETE FROM t USING u WHERE a = 1", "USING in DELETE"),
            ("DELETE FROM t WHERE a = 1 ORDER BY a", "ORDER BY in DELETE"),
            ("DELETE FROM t LIMIT 1", "LIMIT in DELETE"),
            ("DELETE FROM t ORDER BY a LIMIT 1", "ORDER BY in DELETE"),
            ("DELETE FROM t, u", "exactly one table"),
            ("DELETE FROM t AS x WHERE a = 1", "An alias in DELETE"),
            ("DELETE FROM t x", "An alias in DELETE"),
            ("DELETE FROM t JOIN u ON true", "JOIN in DELETE"),
            ("DELETE FROM t(1)", "A table function in DELETE"),
            ("DELETE FROM t WITH (NOLOCK)", "WITH in DELETE"),
            ("DELETE FROM (SELECT 1)", "the name of a table"),
            ("DELETE t FROM t", "found: t"),
            // The parser reads GLOBAL and keeps no trace of it.
            ("UPDATE t GLOBAL SET a = 1", "GLOBAL in UPDATE"),
            ("UPDATE \"t\" global SET a = 1", "GLOBAL in UPDATE"),
            ("DELETE FROM t GLOBAL WHERE a = 1", "GLOBAL in DELETE"),
            ("; DELETE FROM a.b GLOBAL", "GLOBAL in DELETE"),
            ("DELETE t GLOBAL", "GLOBAL in DELETE"),
        ] {
            let err = parse_sql(sql).expect_err(sql).to_string();
            assert!(err.contains(expected), "{}: {}", sql, err);
        }
    }

    /// The words that can be put in a statement or taken out of it without
    /// making it another one or an error. None of them asks for anything that
    /// is not done.
    #[test]
    fn no_word_is_read_and_forgotten() {
        let mut ignored = Vec::new();
        for statement in [
            "INSERT INTO t ( a , b ) VALUES ( 1 , NULL ) , ( - 2 , 'x' )",
            "UPDATE t SET a = 1 , b = NULL WHERE c = 2 AND d IS NULL",
            "DELETE FROM t WHERE c = 2 OR NOT d",
            "DELETE FROM t",
            "DROP TABLE IF EXISTS t",
            "DROP INDEX t",
            "CREATE INDEX IF NOT EXISTS i ON t USING hash ( a )",
            "BEGIN",
            "COMMIT",
            "ROLLBACK",
        ] {
            let command = parse_sql(statement).unwrap();
            let words: Vec<&str> = statement.split(' ').collect();
            let mut variants = Vec::new();
            for position in 0..=words.len() {
                for keyword in sqlparser::keywords::ALL_KEYWORDS {
                    let mut with = words.clone();
                    with.insert(position, keyword);
                    variants.push((format!("+{}", keyword), with.join(" ")));
                }
            }
            for position in 0..words.len() {
                let mut without = words.clone();
                let word = without.remove(position);
                variants.push((format!("-{}", word), without.join(" ")));
            }
            for (change, sql) in variants {
                if parse_sql(&sql).is_ok_and(|read| read == command) {
                    ignored.push(format!("{} {}", words[0], change));
                }
            }
        }
        assert_eq!(
            ignored,
            [
                // NOT NULL is computed, and it is NULL.
                "INSERT +NOT",
                "INSERT -INTO",
                "UPDATE +NOT",
                "DELETE -FROM",
                "DELETE -FROM",
                "DROP +RESTRICT",
                "DROP +RESTRICT",
                "CREATE +ASC",
                "BEGIN +TRANSACTION",
                "BEGIN +WORK",
                "COMMIT +TRANSACTION",
                "COMMIT +WORK",
                "ROLLBACK +TRANSACTION",
                "ROLLBACK +WORK",
            ]
        );
    }

    #[test]
    fn create_and_drop_are_read_whole_or_refused() {
        let index = |name: Option<&str>, index_type, if_not_exists| SQLCommand::CreateIndex {
            name: name.map(str::to_string),
            table: "t".to_string(),
            keys: vec![IndexKey::column("a")],
            condition: None,
            index_type,
            if_not_exists,
        };
        let others = |keys: &[(IndexedValue, bool)], condition: Option<&str>| {
            let keys = keys.iter().cloned();
            SQLCommand::CreateIndex {
                name: Some("x".to_string()),
                table: "t".to_string(),
                keys: keys
                    .map(|(on, descending)| IndexKey { on, descending })
                    .collect(),
                condition: condition.map(String::from),
                index_type: IndexType::BTree,
                if_not_exists: false,
            }
        };
        let column = |name: &str| IndexedValue::Column(name.to_string());
        let computed = |text: &str| IndexedValue::Expression(text.to_string());
        let drop_table = |if_exists| SQLCommand::DropTable {
            name: "x".to_string(),
            if_exists,
        };
        let drop_index = |if_exists| SQLCommand::DropIndex {
            name: "x".to_string(),
            if_exists,
        };
        for (sql, command) in [
            (
                "CREATE INDEX ON t (a)",
                index(None, IndexType::BTree, false),
            ),
            (
                "CREATE INDEX x ON t (a ASC)",
                index(Some("x"), IndexType::BTree, false),
            ),
            (
                "CREATE INDEX IF NOT EXISTS x ON t USING hash (\"a\")",
                index(Some("x"), IndexType::Hash, true),
            ),
            (
                "CREATE INDEX x ON t USING BTREE (a)",
                index(Some("x"), IndexType::BTree, false),
            ),
            (
                "CREATE INDEX x ON t (a, \"b c\" DESC, (d) ASC)",
                others(
                    &[
                        (column("a"), false),
                        (column("b c"), true),
                        (column("d"), false),
                    ],
                    None,
                ),
            ),
            (
                "CREATE INDEX x ON t (lower(a) DESC, (a+1)) WHERE (a>1) AND b IS NULL",
                others(
                    &[(computed("LOWER(a)"), true), (computed("a + 1"), false)],
                    Some("a > 1 AND b IS NULL"),
                ),
            ),
            ("DROP INDEX x", drop_index(false)),
            ("DROP INDEX IF EXISTS x", drop_index(true)),
            ("DROP TABLE x RESTRICT", drop_table(false)),
            ("DROP TABLE IF EXISTS x;", drop_table(true)),
        ] {
            assert_eq!(parse_sql(sql).unwrap(), command, "{}", sql);
        }

        for (sql, expected) in [
            (
                "CREATE INDEX x ON t USING HASH (a, b)",
                "More than one column",
            ),
            (
                "CREATE INDEX x ON t USING HASH (lower(a))",
                "Anything but a column",
            ),
            ("CREATE INDEX x ON t USING HASH (a DESC)", "DESC"),
            (
                "CREATE INDEX x ON t (soundex(a))",
                "Unknown function soundex",
            ),
            ("CREATE INDEX x ON t (COUNT(a))", "aggregate"),
            ("CREATE INDEX x ON t ((SELECT 1))", "Subqueries"),
            ("CREATE INDEX x ON t (t.a)", "without its table"),
            ("CREATE INDEX x ON t ()", ")"),
            ("CREATE INDEX x ON t (a) WHERE t.a > 1", "without its table"),
            ("CREATE INDEX x ON t (a) WHERE EXISTS (SELECT 1)", "EXISTS"),
            ("CREATE INDEX x ON t (a NULLS FIRST)", "NULLS FIRST"),
            ("CREATE INDEX x ON t USING gin (a)", "USING gin"),
            ("CREATE INDEX x ON t (a) INCLUDE (b)", "INCLUDE"),
            ("CREATE INDEX x ON t (a) NULLS NOT DISTINCT", "DISTINCT"),
            ("CREATE INDEX x ON t (a) WITH (fillfactor = 70)", "WITH"),
            ("CREATE INDEX CONCURRENTLY x ON t (a)", "CONCURRENTLY"),
            // These the parser reads and forgets.
            ("CREATE TEMPORARY INDEX x ON t (a)", "between CREATE"),
            ("CREATE LOCAL INDEX x ON t (a)", "between CREATE"),
            ("CREATE OR REPLACE INDEX x ON t (a)", "INDEX"),
            ("CREATE OR ALTER INDEX x ON t (a)", "between CREATE"),
            ("DROP TABLE a, b", "several names"),
            ("DROP TABLE a CASCADE", "CASCADE"),
            ("DROP TABLE a PURGE", "PURGE"),
            ("DROP TEMPORARY TABLE a", "TEMPORARY"),
            ("DROP INDEX a, b", "several names"),
            ("DROP VIEW a, b", "several names"),
            ("DROP VIEW a CASCADE", "CASCADE"),
            ("DROP MATERIALIZED VIEW a", "MATERIALIZED"),
            ("DROP SCHEMA a", "DROP SCHEMA"),
            (
                "CREATE OR REPLACE VIEW v (a) AS SELECT b FROM t",
                "OR REPLACE",
            ),
            ("CREATE OR ALTER VIEW v AS SELECT b FROM t", "OR where"),
            (
                "CREATE MATERIALIZED VIEW v AS SELECT b FROM t",
                "MATERIALIZED",
            ),
            ("CREATE TEMPORARY VIEW v AS SELECT b FROM t", "TEMPORARY"),
            ("CREATE VIEW v (a INT) AS SELECT b FROM t", "INT"),
            ("CREATE VIEW v WITH (x = 1) AS SELECT b FROM t", "WITH"),
            ("CREATE VIEW v AS SELECT b FROM t WITH CHECK OPTION", "WITH"),
            ("CREATE VIEW v AS SELECT b FROM t JOIN u", "JOIN"),
            ("CREATE VIEW v AS VALUES (1)", "query"),
            ("ALTER INDEX i RENAME TO j", "ALTER INDEX"),
            ("TRUNCATE TABLE t", "TRUNCATE TABLE"),
            ("; /* x */ alter index i RENAME TO j", "alter index"),
        ] {
            let err = parse_sql(sql).expect_err(sql).to_string();
            assert!(err.contains(expected), "{}: {}", sql, err);
        }
    }

    #[test]
    fn transaction_control_is_read_or_refused() {
        for (sql, command) in [
            ("BEGIN", SQLCommand::Begin),
            ("begin transaction;", SQLCommand::Begin),
            ("BEGIN WORK", SQLCommand::Begin),
            ("START TRANSACTION", SQLCommand::Begin),
            ("COMMIT", SQLCommand::Commit),
            ("COMMIT TRANSACTION", SQLCommand::Commit),
            ("END", SQLCommand::Commit),
            ("ROLLBACK", SQLCommand::Rollback),
            ("ROLLBACK WORK", SQLCommand::Rollback),
            ("ROLLBACK AND NO CHAIN", SQLCommand::Rollback),
            ("SAVEPOINT s", SQLCommand::Savepoint { name: "s".into() }),
            (
                r#"SAVEPOINT "A Space""#,
                SQLCommand::Savepoint {
                    name: "A Space".into(),
                },
            ),
            ("RELEASE s", SQLCommand::Release { name: "s".into() }),
            (
                "release savepoint s;",
                SQLCommand::Release { name: "s".into() },
            ),
            ("ROLLBACK TO s", SQLCommand::RollbackTo { name: "s".into() }),
            (
                "ROLLBACK TRANSACTION TO s",
                SQLCommand::RollbackTo { name: "s".into() },
            ),
            (
                "ROLLBACK TO SAVEPOINT s",
                SQLCommand::RollbackTo { name: "s".into() },
            ),
            (
                "ROLLBACK /* comment */ TRANSACTION TO SAVEPOINT s",
                SQLCommand::RollbackTo { name: "s".into() },
            ),
        ] {
            assert_eq!(parse_sql(sql).unwrap(), command, "{}", sql);
        }
        for sql in [
            "BEGIN READ ONLY",
            "BEGIN ISOLATION LEVEL READ UNCOMMITTED",
            "BEGIN IMMEDIATE",
            "START TRANSACTION READ ONLY",
            "COMMIT AND CHAIN",
            "ROLLBACK AND CHAIN",
            "SAVEPOINT",
            "RELEASE SAVEPOINT",
            "ROLLBACK TO",
            "ROLLBACK AND NO CHAIN TO s",
            "ROLLBACK WORK TO s",
            "SAVEPOINT s; RELEASE s",
            "RELEASE s extra",
            "BEGIN; COMMIT",
        ] {
            assert!(parse_sql(sql).is_err(), "{}", sql);
        }
    }

    #[test]
    fn statements_that_cannot_be_honoured_are_errors() {
        for sql in [
            "UPDATE t SET a = a ^ 1",
            "UPDATE t SET a = SUM(a)",
            "UPDATE t SET a = t.a",
            "UPDATE t SET a = (SELECT 1)",
            "UPDATE t SET a = 1, a = 2",
            "UPDATE t SET a = 1 WHERE b SIMILAR TO 'x%'",
            "UPDATE t SET a = 1 WHERE b ^ 1 = 2",
            "DELETE FROM t WHERE b = 1 = 2",
            "DELETE FROM t WHERE b = 2 OR c = 1e400",
            "SELECT * FROM t WHERE soundex(b) = 'x'",
        ] {
            assert!(parse_sql(sql).is_err(), "{}", sql);
        }
    }

    #[test]
    fn select_reads_where_order_limit_and_offset() {
        let select = |sql: &str| match parse_sql(sql) {
            Ok(SQLCommand::SelectFrom(select)) => select,
            other => panic!("{} was read as {:?}", sql, other),
        };
        let all = || Select::all_from("users");
        let by_name = |ascending| OrderBy {
            key: Key::Name("name".to_string()),
            ascending,
            nulls_first: ascending,
        };

        assert_eq!(select("SELECT * FROM users"), all());
        assert_eq!(
            select("SELECT * FROM users WHERE age >= 18 AND name != 'Bob' LIMIT 5"),
            Select {
                condition: Some("age >= 18 AND name <> 'Bob'".to_string()),
                limit: Some(5),
                ..all()
            }
        );
        assert_eq!(
            select("SELECT * FROM users ORDER BY name"),
            Select {
                order_by: vec![by_name(true)],
                ..all()
            }
        );
        assert_eq!(
            select("SELECT * FROM users ORDER BY name DESC"),
            Select {
                order_by: vec![by_name(false)],
                ..all()
            }
        );
        assert_eq!(
            select("SELECT * FROM users LIMIT 2 OFFSET 3"),
            Select {
                limit: Some(2),
                offset: 3,
                ..all()
            }
        );
        assert_eq!(
            select("SELECT * FROM users OFFSET 3"),
            Select { offset: 3, ..all() }
        );
        assert_eq!(
            select("SELECT name, age AS years FROM users LIMIT 0"),
            Select {
                items: vec![
                    SelectItem::Term {
                        term: Term::Column("name".to_string()),
                        alias: None,
                    },
                    SelectItem::Term {
                        term: Term::Column("age".to_string()),
                        alias: Some("years".to_string()),
                    },
                ],
                limit: Some(0),
                ..all()
            }
        );
    }
}
