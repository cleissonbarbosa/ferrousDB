use crate::{core::error_handling::FerrousDBError, core::parser::command::SQLCommand, DataType};
use sqlparser::ast::{Expr, Statement, UnaryOperator, Value};

use super::statements::{self, Words};
use super::triggers;
use crate::core::condition::Condition;
use crate::core::constraints::table_from_sql;
use crate::core::names;
use crate::core::params;
use crate::core::parser::limits::{parse_tokens, parse_with_values, parser_error};
use crate::core::query::Select;
use crate::core::row::{hex, Real};
use crate::core::trigger::{bind_row, RowValues};
use sqlparser::{keywords::Keyword, parser::Parser, tokenizer::Token};

pub fn parse_sql(sql: &str) -> Result<SQLCommand, FerrousDBError> {
    parse_sql_with(sql, &[])
}

/// Reads a statement with `values` for its parameters, where `None` is NULL.
pub fn parse_sql_with(
    sql: &str,
    values: &[Option<DataType>],
) -> Result<SQLCommand, FerrousDBError> {
    parse_with_values(sql, values, |parser| {
        read_command(parser, sql, !values.is_empty())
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
        |parser| read_command(parser, sql, false),
    )
}

fn read_command(
    parser: &mut Parser,
    sql: &str,
    has_parameters: bool,
) -> Result<SQLCommand, FerrousDBError> {
    let words = Words::ahead_of(parser);
    let no_parameters = || {
        FerrousDBError::ParseError(
            "Parameters are for SELECT, INSERT, UPDATE and DELETE".to_string(),
        )
    };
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

    if ast.len() != 1 {
        return Err(FerrousDBError::ParseError(
            "Only single SQL statements are supported".to_string(),
        ));
    }

    let takes_parameters = matches!(
        ast[0],
        Statement::Query(_)
            | Statement::Insert(_)
            | Statement::Update { .. }
            | Statement::Delete(_)
    );
    if has_parameters && !takes_parameters {
        return Err(no_parameters());
    }

    match &ast[0] {
        Statement::CreateTable(create_table) => {
            let table_name = names::plain(&create_table.name);
            let (columns, constraints) = table_from_sql(create_table, sql)?;
            Ok(SQLCommand::CreateTable {
                name: table_name,
                columns,
                constraints,
                if_not_exists: create_table.if_not_exists,
            })
        }
        Statement::Insert(insert) => statements::insert(insert, &words),
        Statement::Query(query) => Select::from_ast(query).map(SQLCommand::SelectFrom),
        Statement::Update {
            table,
            assignments,
            from,
            selection,
            returning,
        } => {
            statements::refuse(
                "UPDATE",
                &[(from.is_some(), "FROM"), (returning.is_some(), "RETURNING")],
            )?;
            Ok(SQLCommand::Update {
                table: statements::plain_table("UPDATE", table, &words, 1)?,
                assignments: statements::assignments(assignments)?,
                condition: where_text(selection.as_ref())?,
            })
        }
        Statement::Delete(delete) => Ok(SQLCommand::DeleteFrom {
            table: statements::delete_target(delete, &words)?,
            condition: where_text(delete.selection.as_ref())?,
        }),
        Statement::CreateIndex(create_index) => statements::create_index(create_index, &words),
        statement @ Statement::Drop { .. } => statements::drop(statement),
        statement @ Statement::AlterTable { .. } => statements::alter_table(statement, sql),
        statement @ (Statement::StartTransaction { .. }
        | Statement::Commit { .. }
        | Statement::Rollback { .. }) => statements::transaction(statement),
        statement @ Statement::CreateView { .. } => statements::create_view(statement, sql),
        _ => Err(FerrousDBError::ParseError(format!(
            "Unsupported SQL command: {}",
            words
        ))),
    }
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
fn number(digits: &str) -> Option<DataType> {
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
fn where_text(selection: Option<&Expr>) -> Result<Option<String>, FerrousDBError> {
    selection
        .map(|expr| Condition::unqualified(expr)?.to_sql())
        .transpose()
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
            ("INSERT INTO t (a) SELECT a FROM u", "INSERT ... SELECT"),
            ("INSERT INTO t SELECT a FROM u", "INSERT ... SELECT"),
            ("INSERT INTO t (VALUES (1))", "found: ("),
            (
                "INSERT INTO t VALUES (1) UNION VALUES (2)",
                "without VALUES",
            ),
            ("INSERT INTO t TABLE u", "without VALUES"),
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
                "INSERT INTO t (a) VALUES (1) ON CONFLICT DO NOTHING",
                "ON CONFLICT",
            ),
            (
                "INSERT INTO t (a) VALUES (1) ON CONFLICT (a) DO UPDATE SET a = 2",
                "ON CONFLICT",
            ),
            (
                "INSERT INTO t (a) VALUES (1) ON DUPLICATE KEY UPDATE a = 2",
                "ON CONFLICT",
            ),
            ("INSERT INTO t (a) VALUES (1) RETURNING a", "RETURNING"),
            ("INSERT INTO t (a) VALUES (1) AS new", "AS"),
            ("INSERT IGNORE INTO t (a) VALUES (1)", "IGNORE"),
            ("INSERT LOW_PRIORITY INTO t (a) VALUES (1)", "priority"),
            ("INSERT OVERWRITE t (a) VALUES (1)", "OVERWRITE"),
            ("INSERT INTO TABLE t (a) VALUES (1)", "TABLE"),
            ("INSERT INTO t PARTITION (a = 1) VALUES (1)", "PARTITION"),
            ("REPLACE INTO t (a) VALUES (1)", "REPLACE"),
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
            ("INSERT OR REPLACE INTO t (a) VALUES (1)", "REPLACE"),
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
            (
                "UPDATE t SET a = 1 FROM u WHERE t.a = u.a",
                "FROM in UPDATE",
            ),
            ("UPDATE t SET a = 1 RETURNING a", "RETURNING in UPDATE"),
            ("UPDATE t SET a = 1 WHERE a = 2 RETURNING *", "RETURNING"),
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
            (
                "DELETE FROM t WHERE a = 1 RETURNING a",
                "RETURNING in DELETE",
            ),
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
            ("CREATE UNIQUE INDEX x ON t (a)", "UNIQUE"),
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
            ("SAVEPOINT s", "SAVEPOINT s"),
            ("; /* x */ alter index i RENAME TO j", "alter index"),
        ] {
            let err = parse_sql(sql).expect_err(sql).to_string();
            assert!(err.contains(expected), "{}: {}", sql, err);
        }
    }

    #[test]
    fn transactions_are_plain_or_refused() {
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
            "ROLLBACK TO s",
            "ROLLBACK TO SAVEPOINT s",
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
            "DELETE FROM t WHERE b IN (SELECT 1)",
            "DELETE FROM t WHERE b = 1 = 2",
            "DELETE FROM t WHERE b = 2 OR c = 1e400",
            "SELECT * FROM t WHERE soundex(b) = 'x'",
            "SELECT * FROM t WHERE b = (SELECT 1)",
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
