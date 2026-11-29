//! Reading the statements that change the database, other than CREATE TABLE.
//!
//! A statement can carry many clauses that nothing here can carry out, and
//! leaving one out would change other rows than it asks for. So the parts of
//! a statement are always listed one by one: a new one in the parser's syntax
//! tree does not compile until it is either used or refused.
//!
//! Some words the parser reads and keeps no trace of, such as the LOCAL of
//! `INSERT INTO LOCAL t`. Those are looked for in [`Words`].

use std::collections::{HashMap, HashSet};

use sqlparser::{
    ast::{
        self, AlterTableOperation, AssignmentTarget, ColumnDef, ColumnOptionDef, CreateIndex,
        CreateTableOptions, Delete, Expr, FromTable, Ident, Insert, MySQLColumnPosition,
        ObjectName, ObjectType, OrderByExpr, Query, SetExpr, Statement, TableFactor,
        TableWithJoins, Values, ViewColumnDef,
    },
    keywords::Keyword,
    parser::Parser,
    tokenizer::Token,
};

use super::{
    command::{Assignment, Inserted, SQLCommand},
    statement_end::StatementEnd,
};
use crate::core::{
    alter::{Alteration, Place},
    constraints::{column_from_definition, refuse_forgotten_words},
    error_handling::FerrousDBError,
    index::IndexType,
    names,
    query::Select,
    scalar::{NoNames, Scalar, Unqualified},
};

/// The words a statement starts with, and the dots between them.
pub(super) struct Words(Vec<Token>);

impl Words {
    /// No statement keeps what is looked for further than this, unless the
    /// name of its table has a dozen parts.
    const MOST: usize = 32;

    /// The words ahead of `parser`, which is left where it is but for any
    /// semicolons before the first one.
    pub(super) fn ahead_of(parser: &mut Parser) -> Self {
        while parser.consume_token(&Token::SemiColon) {}
        let tokens = (0..Self::MOST).map(|n| parser.peek_nth_token(n).token);
        Words(
            tokens
                .take_while(|token| matches!(token, Token::Word(_) | Token::Period))
                .collect(),
        )
    }

    /// Fails for a statement about a trigger. The SQL parser reads only some
    /// of them, and says of the others that a word in them is not expected.
    pub(super) fn refuse_trigger(&self) -> Result<(), FerrousDBError> {
        let mut end = StatementEnd::default();
        for token in &self.0 {
            match token {
                Token::Word(word) if word.quote_style.is_none() => end.word(&word.value),
                _ => end.other(),
            }
        }
        let verb = match (self.keyword(0), self.keyword(1)) {
            _ if end.is_trigger() => "CREATE",
            (Keyword::DROP, Keyword::TRIGGER) => "DROP",
            _ => return Ok(()),
        };
        Err(FerrousDBError::ParseError(format!(
            "Unsupported SQL command: {verb} TRIGGER"
        )))
    }

    /// The keyword at `position`, if there is a word there without quotes.
    fn keyword(&self, position: usize) -> Keyword {
        match self.0.get(position) {
            Some(Token::Word(word)) if word.quote_style.is_none() => word.keyword,
            _ => Keyword::NoKeyword,
        }
    }

    /// The keyword that follows the name, such as `a.b`, at `position`.
    fn keyword_after_name(&self, mut position: usize) -> Keyword {
        while self.0.get(position + 1) == Some(&Token::Period) {
            position += 2;
        }
        self.keyword(position + 1)
    }
}

/// The first two words, enough to tell which statement it is.
impl std::fmt::Display for Words {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let words: Vec<String> = self.0.iter().take(2).map(Token::to_string).collect();
        f.write_str(&words.join(" "))
    }
}

pub(super) fn insert(insert: &Insert, words: &Words) -> Result<SQLCommand, FerrousDBError> {
    let Insert {
        or,
        ignore,
        into: _,
        table_name,
        table_alias,
        columns,
        overwrite,
        source,
        partitioned,
        after_columns,
        table,
        on,
        returning,
        replace_into,
        priority,
        insert_alias,
    } = insert;
    refuse(
        "INSERT",
        &[
            (or.is_some(), "OR"),
            (*ignore, "IGNORE"),
            (table_alias.is_some() || insert_alias.is_some(), "AS"),
            (*overwrite, "OVERWRITE"),
            (
                partitioned.is_some() || !after_columns.is_empty(),
                "PARTITION",
            ),
            (*table, "TABLE"),
            (on.is_some(), "ON CONFLICT"),
            (returning.is_some(), "RETURNING"),
            (*replace_into, "REPLACE"),
            (priority.is_some(), "A priority"),
            (
                // INTO can be left out.
                words.keyword(1) == Keyword::LOCAL
                    || (words.keyword(1) == Keyword::INTO && words.keyword(2) == Keyword::LOCAL),
                "LOCAL",
            ),
        ],
    )?;
    let Some(source) = source else {
        // DEFAULT VALUES, which names no columns.
        return match columns.is_empty() {
            true => Ok(SQLCommand::InsertInto {
                table: names::plain(table_name),
                columns: Some(Vec::new()),
                rows: vec![Vec::new()],
            }),
            false => Err(unsupported("A list of columns with DEFAULT VALUES")),
        };
    };

    let rows = rows_of(source)?
        .iter()
        .map(|row| row.iter().map(value).collect())
        .collect::<Result<Vec<Vec<_>>, _>>()?;
    let mut seen = HashSet::new();
    let mut listed = Vec::with_capacity(columns.len());
    for column in columns {
        if !seen.insert(&column.value) {
            return Err(error(format!(
                "Column {} is listed more than once",
                column.value
            )));
        }
        listed.push(column.value.clone());
    }
    if !listed.is_empty() {
        if let Some(row) = rows.iter().find(|row| row.len() != listed.len()) {
            return Err(error(format!(
                "INSERT lists {} columns but {} values",
                listed.len(),
                row.len()
            )));
        }
    }
    Ok(SQLCommand::InsertInto {
        table: names::plain(table_name),
        columns: Some(listed).filter(|columns| !columns.is_empty()),
        rows,
    })
}

/// The rows written after VALUES.
fn rows_of(source: &Query) -> Result<&[Vec<Expr>], FerrousDBError> {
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
    } = source;
    let SetExpr::Values(Values { explicit_row, rows }) = &**body else {
        return Err(unsupported(
            "INSERT without VALUES, as in INSERT ... SELECT,",
        ));
    };
    refuse(
        "INSERT",
        &[
            (with.is_some(), "WITH"),
            (order_by.is_some(), "ORDER BY"),
            (limit.is_some() || !limit_by.is_empty(), "LIMIT"),
            (offset.is_some(), "OFFSET"),
            (fetch.is_some(), "FETCH"),
            (!locks.is_empty() || for_clause.is_some(), "FOR"),
            (settings.is_some(), "SETTINGS"),
            (format_clause.is_some(), "FORMAT"),
            (*explicit_row, "VALUES ROW"),
        ],
    )?;
    Ok(rows)
}

/// What an UPDATE sets, by column.
pub(super) fn assignments(
    assignments: &[ast::Assignment],
) -> Result<HashMap<String, Assignment>, FerrousDBError> {
    let mut values = HashMap::new();
    for ast::Assignment {
        target,
        value: written,
    } in assignments
    {
        let column = match target {
            AssignmentTarget::ColumnName(ObjectName(names)) => match names.as_slice() {
                [name] => name.value.clone(),
                _ => return Err(unsupported(format!("{} as a column to SET", target))),
            },
            AssignmentTarget::Tuple(_) => {
                return Err(unsupported(format!("{} as a column to SET", target)))
            }
        };
        if values.contains_key(&column) {
            return Err(error(format!(
                "Column {} is assigned more than once",
                column
            )));
        }
        let assignment = match is_default(written) {
            true => Assignment::Default,
            false => {
                let scalar = Scalar::from_expr(written, &Unqualified)?;
                match scalar.is_constant() {
                    true => Assignment::Value(scalar.constant()?),
                    false => Assignment::Expr(scalar.to_sql()?),
                }
            }
        };
        values.insert(column, assignment);
    }
    Ok(values)
}

/// The name of the table a DELETE takes rows from.
pub(super) fn delete_target(delete: &Delete, words: &Words) -> Result<String, FerrousDBError> {
    let Delete {
        tables,
        from,
        using,
        selection: _,
        returning,
        order_by,
        limit,
    } = delete;
    refuse(
        "DELETE",
        &[
            (using.is_some(), "USING"),
            (returning.is_some(), "RETURNING"),
            (!order_by.is_empty(), "ORDER BY"),
            (limit.is_some(), "LIMIT"),
        ],
    )?;
    let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) = from;
    match from.as_slice() {
        [table] if tables.is_empty() => {
            // FROM can be left out.
            let position = match words.keyword(1) {
                Keyword::FROM => 2,
                _ => 1,
            };
            plain_table("DELETE", table, words, position)
        }
        _ => Err(error("DELETE needs exactly one table")),
    }
}

/// The name of the only table in `table`, which must be just a name. It is at
/// `position` in the statement.
pub(super) fn plain_table(
    statement: &str,
    table: &TableWithJoins,
    words: &Words,
    position: usize,
) -> Result<String, FerrousDBError> {
    let TableWithJoins { relation, joins } = table;
    let TableFactor::Table {
        name,
        alias,
        args,
        with_hints,
        version,
        with_ordinality,
        partitions,
    } = relation
    else {
        return Err(error(format!("{} needs the name of a table", statement)));
    };
    refuse(
        statement,
        &[
            (!joins.is_empty(), "JOIN"),
            (alias.is_some(), "An alias"),
            (args.is_some(), "A table function"),
            (!with_hints.is_empty(), "WITH"),
            (version.is_some(), "A table version"),
            (*with_ordinality, "WITH ORDINALITY"),
            (!partitions.is_empty(), "PARTITION"),
            // What GLOBAL JOIN starts with.
            (
                words.keyword_after_name(position) == Keyword::GLOBAL,
                "GLOBAL",
            ),
        ],
    )?;
    Ok(names::plain(name))
}

pub(super) fn create_index(
    statement: &CreateIndex,
    words: &Words,
) -> Result<SQLCommand, FerrousDBError> {
    let CreateIndex {
        name,
        table_name,
        using,
        columns,
        unique,
        concurrently,
        if_not_exists,
        include,
        nulls_distinct,
        with,
        predicate,
    } = statement;
    refuse(
        "CREATE INDEX",
        &[
            (*unique, "UNIQUE"),
            // As in CREATE TEMPORARY INDEX, which would be there for good.
            (
                words.keyword(1) != Keyword::INDEX,
                "Anything between CREATE and INDEX",
            ),
            (*concurrently, "CONCURRENTLY"),
            (!include.is_empty(), "INCLUDE"),
            (nulls_distinct.is_some(), "NULLS DISTINCT"),
            (!with.is_empty(), "WITH"),
            (predicate.is_some(), "WHERE"),
        ],
    )?;
    let index_type = match using {
        None => IndexType::BTree,
        Some(method) if method.value.eq_ignore_ascii_case("btree") => IndexType::BTree,
        Some(method) if method.value.eq_ignore_ascii_case("hash") => IndexType::Hash,
        Some(method) => return Err(unsupported(format!("USING {} in CREATE INDEX", method))),
    };
    let [OrderByExpr {
        expr,
        asc,
        nulls_first,
        with_fill,
    }] = columns.as_slice()
    else {
        return Err(unsupported("An index on several columns"));
    };
    let Expr::Identifier(Ident { value: column, .. }) = expr else {
        return Err(unsupported("An index on anything but a column"));
    };
    refuse(
        "CREATE INDEX",
        &[
            (*asc == Some(false), "DESC"),
            (nulls_first.is_some(), "NULLS FIRST or LAST"),
            (with_fill.is_some(), "WITH FILL"),
        ],
    )?;
    Ok(SQLCommand::CreateIndex {
        name: name.as_ref().map(names::plain),
        table: names::plain(table_name),
        column: column.clone(),
        index_type,
        if_not_exists: *if_not_exists,
    })
}

/// Reads a [`Statement::Drop`].
pub(super) fn drop(statement: &Statement) -> Result<SQLCommand, FerrousDBError> {
    let Statement::Drop {
        object_type,
        if_exists,
        names: dropped,
        cascade,
        // What always happens here.
        restrict: _,
        purge,
        temporary,
    } = statement
    else {
        return Err(error("DROP needs a table, an index or a view"));
    };
    let if_exists = *if_exists;
    refuse(
        "DROP",
        &[
            (*cascade, "CASCADE"),
            (*purge, "PURGE"),
            (*temporary, "TEMPORARY"),
        ],
    )?;
    let [name] = dropped.as_slice() else {
        return Err(unsupported("DROP with several names"));
    };
    let name = names::plain(name);
    match object_type {
        ObjectType::Table => Ok(SQLCommand::DropTable { name, if_exists }),
        ObjectType::Index => Ok(SQLCommand::DropIndex { name, if_exists }),
        ObjectType::View => Ok(SQLCommand::DropView { name, if_exists }),
        other => Err(unsupported(format!("DROP {}", other))),
    }
}

/// Reads a [`Statement::CreateView`], whose text is `sql`.
pub(super) fn create_view(statement: &Statement, sql: &str) -> Result<SQLCommand, FerrousDBError> {
    let Statement::CreateView {
        or_replace,
        materialized,
        name,
        columns,
        query,
        options,
        cluster_by,
        comment,
        with_no_schema_binding,
        if_not_exists,
        temporary,
        to,
    } = statement
    else {
        return Err(error("CREATE VIEW needs a view"));
    };
    refuse(
        "CREATE VIEW",
        &[
            (*or_replace, "OR REPLACE"),
            (*materialized, "MATERIALIZED"),
            (*options != CreateTableOptions::None, "WITH or OPTIONS"),
            (!cluster_by.is_empty(), "CLUSTER BY"),
            (comment.is_some(), "COMMENT"),
            (*with_no_schema_binding, "WITH NO SCHEMA BINDING"),
            (*temporary, "TEMPORARY"),
            (to.is_some(), "TO"),
        ],
    )?;
    let columns = columns.iter().map(|column| {
        let ViewColumnDef {
            name,
            data_type,
            options,
        } = column;
        match (data_type, options) {
            (None, None) => Ok(name.value.clone()),
            _ => Err(unsupported(format!("{column} as a column of a view"))),
        }
    });
    let columns = columns.collect::<Result<_, _>>()?;
    refuse_forgotten_words(sql, |parser| {
        let statements = parser.parse_statements()?;
        Ok(statements.iter().map(Statement::to_string).collect())
    })?;
    Ok(SQLCommand::CreateView {
        name: names::plain(name),
        columns,
        query: Select::from_ast(query)?,
        if_not_exists: *if_not_exists,
    })
}

/// Reads a [`Statement::AlterTable`], whose text is `sql`.
pub(super) fn alter_table(statement: &Statement, sql: &str) -> Result<SQLCommand, FerrousDBError> {
    let Statement::AlterTable {
        name,
        if_exists,
        only,
        operations,
        location,
        on_cluster,
    } = statement
    else {
        return Err(error("ALTER needs a table"));
    };
    refuse(
        "ALTER TABLE",
        &[
            (*if_exists, "IF EXISTS"),
            (*only, "ONLY"),
            (location.is_some(), "LOCATION"),
            (on_cluster.is_some(), "ON CLUSTER"),
        ],
    )?;
    let changes = operations
        .iter()
        .map(alteration)
        .collect::<Result<_, _>>()?;
    refuse_forgotten_words(sql, |parser| {
        let statements = parser.parse_statements()?;
        Ok(statements.iter().map(Statement::to_string).collect())
    })?;
    Ok(SQLCommand::AlterTable {
        table: names::plain(name),
        changes,
    })
}

fn alteration(operation: &AlterTableOperation) -> Result<Alteration, FerrousDBError> {
    match operation {
        AlterTableOperation::RenameTable { table_name } => {
            Ok(Alteration::RenameTable(names::plain(table_name)))
        }
        AlterTableOperation::RenameColumn {
            old_column_name,
            new_column_name,
        } => Ok(Alteration::RenameColumn {
            from: old_column_name.value.clone(),
            to: new_column_name.value.clone(),
        }),
        AlterTableOperation::AddColumn {
            column_keyword: _,
            if_not_exists,
            column_def,
            column_position,
        } => {
            refuse("ALTER TABLE", &[(*if_not_exists, "IF NOT EXISTS")])?;
            Ok(Alteration::AddColumn {
                column: column_from_definition(column_def)?,
                place: column_position.as_ref().map(place),
            })
        }
        AlterTableOperation::DropColumn {
            column_name,
            if_exists,
            cascade,
        } => {
            refuse(
                "ALTER TABLE",
                &[(*if_exists, "IF EXISTS"), (*cascade, "CASCADE")],
            )?;
            Ok(Alteration::DropColumn(column_name.value.clone()))
        }
        AlterTableOperation::ModifyColumn {
            col_name,
            data_type,
            options,
            column_position,
        } => {
            let options = options.iter().map(|option| ColumnOptionDef {
                name: None,
                option: option.clone(),
            });
            let definition = ColumnDef {
                name: col_name.clone(),
                data_type: data_type.clone(),
                collation: None,
                options: options.collect(),
            };
            Ok(Alteration::ModifyColumn {
                column: column_from_definition(&definition)?,
                place: column_position.as_ref().map(place),
            })
        }
        other => Err(unsupported(format!("{} in ALTER TABLE", other))),
    }
}

fn place(position: &MySQLColumnPosition) -> Place {
    match position {
        MySQLColumnPosition::First => Place::First,
        MySQLColumnPosition::After(column) => Place::After(column.value.clone()),
    }
}

/// Reads a [`Statement::StartTransaction`], [`Statement::Commit`] or
/// [`Statement::Rollback`].
pub(super) fn transaction(statement: &Statement) -> Result<SQLCommand, FerrousDBError> {
    match statement {
        Statement::StartTransaction {
            modes,
            begin: _,
            modifier,
        } => {
            refuse(
                "BEGIN",
                &[(
                    !modes.is_empty() || modifier.is_some(),
                    "A transaction mode",
                )],
            )?;
            Ok(SQLCommand::Begin)
        }
        Statement::Commit { chain } => {
            refuse("COMMIT", &[(*chain, "AND CHAIN")])?;
            Ok(SQLCommand::Commit)
        }
        Statement::Rollback { chain, savepoint } => {
            refuse(
                "ROLLBACK",
                &[
                    (*chain, "AND CHAIN"),
                    (savepoint.is_some(), "TO a savepoint"),
                ],
            )?;
            Ok(SQLCommand::Rollback)
        }
        _ => Err(error("Expected BEGIN, COMMIT or ROLLBACK")),
    }
}

/// A value as written in the SQL text.
fn value(written: &Expr) -> Result<Inserted, FerrousDBError> {
    match is_default(written) {
        true => Ok(Inserted::Default),
        false => {
            let value = Scalar::from_expr(written, &NoNames)?.constant()?;
            Ok(Inserted::Value(value))
        }
    }
}

/// Whether it is the word DEFAULT, which a column is never called without
/// quotes where this can be.
fn is_default(written: &Expr) -> bool {
    matches!(written, Expr::Identifier(name)
        if name.quote_style.is_none() && name.value.eq_ignore_ascii_case("DEFAULT"))
}

/// Fails for the first of `clauses` that is written in the statement.
pub(super) fn refuse(statement: &str, clauses: &[(bool, &str)]) -> Result<(), FerrousDBError> {
    match clauses.iter().find(|(written, _)| *written) {
        Some((_, clause)) => Err(unsupported(format!("{} in {}", clause, statement))),
        None => Ok(()),
    }
}

fn unsupported(what: impl std::fmt::Display) -> FerrousDBError {
    error(format!("{} is not supported", what))
}

fn error(message: impl std::fmt::Display) -> FerrousDBError {
    FerrousDBError::ParseError(message.to_string())
}
