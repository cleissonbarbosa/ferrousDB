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
        CreateTableOptions, Delete, Expr, FromTable, Insert, MySQLColumnPosition, ObjectName,
        ObjectType, OrderByExpr, Query, SetExpr, Statement, TableFactor, TableWithJoins, Values,
        ViewColumnDef, With,
    },
    keywords::Keyword,
    parser::Parser,
    tokenizer::Token,
};

use super::{
    command::{Assignment, ConflictAction, Inserted, SQLCommand, SourceQuery},
    limits::parser_error,
    statement_end::StatementEnd,
};
use crate::core::{
    advanced_sql,
    alter::{Alteration, Place},
    condition::Condition,
    constraints::{column_from_definition, constraint_to_add, refuse_forgotten_words},
    error_handling::FerrousDBError,
    generated,
    index::{IndexKey, IndexType, IndexedValue},
    names,
    query::{Select, SelectItem},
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
        Self::next_in(parser)
    }

    fn next_in(parser: &Parser) -> Self {
        let tokens = (0..Self::MOST).map(|n| parser.peek_nth_token(n).token);
        Words(
            tokens
                .take_while(|token| matches!(token, Token::Word(_) | Token::Period))
                .collect(),
        )
    }

    /// The words of the statement that a WITH is written before, such as the
    /// INSERT of `WITH a AS (SELECT 1) INSERT INTO t SELECT * FROM a`.
    /// `parser`, which is before the WITH, is left where it is.
    ///
    /// `None` if there is no WITH there, or its tables are not written as
    /// expected, which the parser then says.
    pub(super) fn after_with(parser: &mut Parser) -> Option<Self> {
        let mut taken = 0;
        let words = skip_with(parser, &mut taken).then(|| Self::next_in(parser));
        for _ in 0..taken {
            parser.prev_token();
        }
        words
    }

    /// Whether the statement is an INSERT with the OR that only SQLite has.
    pub(super) fn is_insert_or(&self) -> bool {
        self.keyword(0) == Keyword::INSERT && self.keyword(1) == Keyword::OR
    }

    pub(super) fn starts_with(&self, keyword: Keyword) -> bool {
        self.keyword(0) == keyword
    }

    /// What a statement about a trigger starts with. The SQL parser reads only
    /// those of other databases.
    pub(super) fn trigger_verb(&self) -> Option<Keyword> {
        let mut end = StatementEnd::default();
        for token in &self.0 {
            match token {
                Token::Word(word) if word.quote_style.is_none() => end.word(&word.value),
                _ => end.other(),
            }
        }
        match (self.keyword(0), self.keyword(1)) {
            _ if end.is_trigger() => Some(Keyword::CREATE),
            (Keyword::DROP, Keyword::TRIGGER) => Some(Keyword::DROP),
            _ => None,
        }
    }

    pub(super) fn is_pragma(&self) -> bool {
        self.keyword(0) == Keyword::PRAGMA
    }

    /// Whether it starts with `EXPLAIN QUERY PLAN`, which the SQL parser does
    /// not read.
    pub(super) fn is_explain_query_plan(&self) -> bool {
        let plan = match self.0.get(2) {
            Some(Token::Word(word)) => {
                word.quote_style.is_none() && word.value.eq_ignore_ascii_case("PLAN")
            }
            _ => false,
        };
        self.keyword(0) == Keyword::EXPLAIN && self.keyword(1) == Keyword::QUERY && plan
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

/// Takes `WITH [RECURSIVE] name [(columns)] AS (query)`, and the other tables
/// after commas, from `parser`, and adds how many tokens that was to `taken`.
/// Returns whether all of it was there.
///
/// Tokens are taken, not looked at ahead, because looking `n` tokens ahead
/// costs `n`, and a WITH can be most of a long statement.
fn skip_with(parser: &mut Parser, taken: &mut usize) -> bool {
    let mut take = |parser: &mut Parser| {
        *taken += 1;
        parser.next_token().token
    };
    let is = |token: &Token, keyword: Keyword| matches!(token, Token::Word(word) if word.quote_style.is_none() && word.keyword == keyword);
    // Up to the bracket that closes the one just taken.
    let close = |parser: &mut Parser, take: &mut dyn FnMut(&mut Parser) -> Token| {
        let mut depth = 1usize;
        while depth > 0 {
            match take(parser) {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                Token::EOF => return false,
                _ => {}
            }
        }
        true
    };

    if !is(&take(parser), Keyword::WITH) {
        return false;
    }
    if is(&parser.peek_token().token, Keyword::RECURSIVE) {
        take(parser);
    }
    loop {
        if !matches!(take(parser), Token::Word(_)) {
            return false;
        }
        let mut next = take(parser);
        if next == Token::LParen {
            if !close(parser, &mut take) {
                return false;
            }
            next = take(parser);
        }
        if !is(&next, Keyword::AS) {
            return false;
        }
        if take(parser) != Token::LParen || !close(parser, &mut take) {
            return false;
        }
        if parser.peek_token().token != Token::Comma {
            return true;
        }
        take(parser);
    }
}

/// The first two words, enough to tell which statement it is.
impl std::fmt::Display for Words {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let words: Vec<String> = self.0.iter().take(2).map(Token::to_string).collect();
        f.write_str(&words.join(" "))
    }
}

/// Reads an INSERT. `with` is the WITH written before it, whose tables the
/// query that gives the rows can read.
pub(super) fn insert(
    insert: &Insert,
    with: Option<&With>,
    words: &Words,
    or_conflict: Option<ConflictAction>,
) -> Result<SQLCommand, FerrousDBError> {
    let Insert {
        or,
        ignore,
        into: _,
        table_name,
        table_alias: _,
        columns,
        overwrite: _,
        source,
        partitioned: _,
        after_columns: _,
        table: _,
        on,
        returning,
        replace_into,
        priority: _,
        insert_alias: _,
    } = insert;
    check_insert_options(insert, words)?;
    let conflict = extract_insert_conflict(
        or.as_ref(),
        *ignore,
        *replace_into,
        on.as_ref(),
        or_conflict,
    )?;
    let returning_items = returning
        .as_deref()
        .map(parse_returning_items)
        .transpose()?;
    // Only a query reads the tables of a WITH: values are computed without
    // any table.
    let is_query = source
        .as_deref()
        .is_some_and(|source| !matches!(*source.body, SetExpr::Values(_)));
    if with.is_some() && !is_query {
        return Err(error(
            "WITH before INSERT needs a SELECT to read its tables: \
             INSERT INTO t SELECT ... FROM one of them",
        ));
    }
    let Some(source) = source else {
        // DEFAULT VALUES, which names no columns.
        return match columns.is_empty() {
            true => {
                let table = names::plain(table_name, "a table")?;
                if conflict.is_some() || returning_items.is_some() {
                    Ok(SQLCommand::InsertUpsert {
                        table,
                        columns: Some(Vec::new()),
                        rows: vec![Vec::new()],
                        conflict,
                        returning: returning_items,
                    })
                } else {
                    Ok(SQLCommand::InsertInto {
                        table,
                        columns: Some(Vec::new()),
                        rows: vec![Vec::new()],
                    })
                }
            }
            false => Err(unsupported("A list of columns with DEFAULT VALUES")),
        };
    };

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
    let table = names::plain(table_name, "a table")?;
    let columns = Some(listed).filter(|columns| !columns.is_empty());
    let Some(rows) = rows_of(source)? else {
        if conflict.is_some() || returning_items.is_some() {
            return Err(unsupported(
                "ON CONFLICT, OR IGNORE, OR REPLACE or RETURNING with INSERT ... SELECT",
            ));
        }
        return Ok(SQLCommand::InsertSelect {
            table,
            columns,
            query: source_query(with, source)?,
        });
    };
    let rows = rows
        .iter()
        .map(|row| row.iter().map(value).collect())
        .collect::<Result<Vec<Vec<_>>, _>>()?;
    if let Some(listed) = &columns {
        if let Some(row) = rows.iter().find(|row| row.len() != listed.len()) {
            return Err(error(format!(
                "INSERT lists {} columns but {} values",
                listed.len(),
                row.len()
            )));
        }
    }
    if conflict.is_some() || returning_items.is_some() {
        Ok(SQLCommand::InsertUpsert {
            table,
            columns,
            rows,
            conflict,
            returning: returning_items,
        })
    } else {
        Ok(SQLCommand::InsertInto {
            table,
            columns,
            rows,
        })
    }
}

pub(super) fn check_insert_options(insert: &Insert, words: &Words) -> Result<(), FerrousDBError> {
    let unsupported_or = matches!(
        insert.or,
        Some(
            ast::SqliteOnConflict::Abort
                | ast::SqliteOnConflict::Fail
                | ast::SqliteOnConflict::Rollback
        )
    );
    let unsupported_on = insert
        .on
        .as_ref()
        .is_some_and(|o| !matches!(o, ast::OnInsert::OnConflict(_)));
    refuse(
        "INSERT",
        &[
            (unsupported_or, "OR"),
            (
                insert.table_alias.is_some() || insert.insert_alias.is_some(),
                "AS",
            ),
            (insert.overwrite, "OVERWRITE"),
            (
                insert.partitioned.is_some() || !insert.after_columns.is_empty(),
                "PARTITION",
            ),
            (insert.table, "TABLE"),
            (unsupported_on, "ON DUPLICATE KEY"),
            (insert.priority.is_some(), "A priority"),
            (
                // INTO can be left out.
                words.keyword(1) == Keyword::LOCAL
                    || (words.keyword(1) == Keyword::INTO && words.keyword(2) == Keyword::LOCAL),
                "LOCAL",
            ),
        ],
    )
}

fn extract_insert_conflict(
    or: Option<&ast::SqliteOnConflict>,
    ignore: bool,
    replace_into: bool,
    on: Option<&ast::OnInsert>,
    or_conflict: Option<ConflictAction>,
) -> Result<Option<ConflictAction>, FerrousDBError> {
    if let Some(c) = or_conflict {
        if on.is_some() {
            return Err(unsupported("Combining OR conflict clause with ON CONFLICT"));
        }
        return Ok(Some(c));
    }
    if replace_into || matches!(or, Some(ast::SqliteOnConflict::Replace)) {
        return Ok(Some(ConflictAction::Replace));
    }
    if ignore || matches!(or, Some(ast::SqliteOnConflict::Ignore)) {
        return Ok(Some(ConflictAction::Ignore));
    }
    let Some(on_insert) = on else {
        return Ok(None);
    };
    let ast::OnInsert::OnConflict(oc) = on_insert else {
        return Err(unsupported("ON clause in INSERT"));
    };
    let target_cols: Vec<String> = match &oc.conflict_target {
        None => Vec::new(),
        Some(ast::ConflictTarget::Columns(cols)) => cols.iter().map(|c| c.value.clone()).collect(),
        Some(ast::ConflictTarget::OnConstraint(_)) => {
            return Err(unsupported("ON CONFLICT ON CONSTRAINT"));
        }
    };
    match &oc.action {
        ast::OnConflictAction::DoNothing => Ok(Some(ConflictAction::Ignore)),
        ast::OnConflictAction::DoUpdate(do_update) => {
            if do_update.selection.is_some() {
                return Err(unsupported("WHERE in ON CONFLICT DO UPDATE"));
            }
            let mut assigns = HashMap::new();
            for ast::Assignment {
                target,
                value: written,
            } in &do_update.assignments
            {
                let column = match target {
                    AssignmentTarget::ColumnName(ObjectName(names)) => match names.as_slice() {
                        [name] => name.value.clone(),
                        _ => return Err(unsupported(format!("{} as a column to SET", target))),
                    },
                    AssignmentTarget::Tuple(_) => {
                        return Err(unsupported(format!("{} as a column to SET", target)));
                    }
                };
                if assigns.contains_key(&column) {
                    return Err(error(format!(
                        "Column {} is assigned more than once",
                        column
                    )));
                }
                let assignment = match is_default(written) {
                    true => Assignment::Default,
                    false => {
                        // Allow qualified `excluded.col` references inside DO UPDATE expressions.
                        let scalar = Scalar::from_expr(written, &QualifiedNames)?;
                        match scalar.is_constant() && scalar.volatile().is_none() {
                            true => Assignment::Value(scalar.constant()?),
                            false => Assignment::Expr(scalar.to_sql()?),
                        }
                    }
                };
                assigns.insert(column, assignment);
            }
            Ok(Some(ConflictAction::DoUpdate {
                target_cols,
                assignments: assigns,
            }))
        }
    }
}

struct QualifiedNames;
impl crate::core::scalar::Names for QualifiedNames {
    fn column(&self, parts: &[ast::Ident]) -> Result<crate::core::scalar::Column, FerrousDBError> {
        match parts {
            [col] => Ok(crate::core::scalar::Column::named(&col.value)),
            [qual, col] => Ok(crate::core::scalar::Column {
                qualifier: Some(qual.value.clone()),
                name: col.value.clone(),
                slot: None,
            }),
            _ => Err(unsupported(format!(
                "qualified column with {} parts",
                parts.len()
            ))),
        }
    }
}

pub(super) fn parse_returning_items(
    items: &[ast::SelectItem],
) -> Result<Vec<SelectItem>, FerrousDBError> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            ast::SelectItem::Wildcard(_) => out.push(SelectItem::Wildcard),
            ast::SelectItem::UnnamedExpr(expr) => {
                let scalar = Scalar::from_expr(expr, &Unqualified)?;
                let term = match scalar {
                    Scalar::Column(c) if c.qualifier.is_none() => {
                        crate::core::query::Term::Column(c.name)
                    }
                    other => crate::core::query::Term::Expr(other.to_sql()?),
                };
                out.push(SelectItem::Term { term, alias: None });
            }
            ast::SelectItem::ExprWithAlias { expr, alias } => {
                let scalar = Scalar::from_expr(expr, &Unqualified)?;
                let term = match scalar {
                    Scalar::Column(c) if c.qualifier.is_none() => {
                        crate::core::query::Term::Column(c.name)
                    }
                    other => crate::core::query::Term::Expr(other.to_sql()?),
                };
                out.push(SelectItem::Term {
                    term,
                    alias: Some(alias.value.clone()),
                });
            }
            ast::SelectItem::QualifiedWildcard(name, _) => {
                out.push(SelectItem::TableWildcard(names::plain(name, "a table")?));
            }
        }
    }
    Ok(out)
}

/// The rows written after VALUES, if this is an INSERT ... VALUES.
/// The query of an `INSERT ... SELECT`, with the WITH written before the
/// INSERT, if any, as its own.
fn source_query(with: Option<&With>, source: &Query) -> Result<SourceQuery, FerrousDBError> {
    // A query in brackets is refused there, as SQLite refuses it after INSERT.
    let in_brackets = matches!(*source.body, SetExpr::Query(_));
    if in_brackets || (with.is_none() && !advanced_sql::is_advanced_query(source)) {
        return Select::from_ast(source).map(SourceQuery::Select);
    }
    let mut query = source.clone();
    if let Some(with) = with {
        // The inner one could give a table the name of one of the outer, which
        // one list cannot say.
        if query.with.is_some() {
            return Err(error(
                "WITH both before INSERT and before its SELECT is not supported: \
                 put all the tables in the first WITH",
            ));
        }
        query.with = Some(with.clone());
    }
    advanced_sql::validate_query(&query)?;
    advanced_sql::normalize_bound_values_in_query(&mut query);
    Ok(SourceQuery::Extended(query.to_string()))
}

fn rows_of(source: &Query) -> Result<Option<&[Vec<Expr>]>, FerrousDBError> {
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
        return Ok(None);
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
    Ok(Some(rows))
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
                match scalar.is_constant() && scalar.volatile().is_none() {
                    true => Assignment::Value(scalar.constant()?),
                    false => Assignment::Expr(scalar.to_sql()?),
                }
            }
        };
        values.insert(column, assignment);
    }
    Ok(values)
}

/// The name of the table a DELETE takes rows from, plus optional `RETURNING` items.
pub(super) fn delete_target(
    delete: &Delete,
    words: &Words,
) -> Result<(String, Option<Vec<SelectItem>>), FerrousDBError> {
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
            (!order_by.is_empty(), "ORDER BY"),
            (limit.is_some(), "LIMIT"),
        ],
    )?;
    let returning_items = returning
        .as_deref()
        .map(parse_returning_items)
        .transpose()?;
    let (FromTable::WithFromKeyword(from) | FromTable::WithoutKeyword(from)) = from;
    match from.as_slice() {
        [table] if tables.is_empty() => {
            // FROM can be left out.
            let position = match words.keyword(1) {
                Keyword::FROM => 2,
                _ => 1,
            };
            Ok((
                plain_table("DELETE", table, words, position)?,
                returning_items,
            ))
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
    names::plain(name, "a table")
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
    let valid_prefix = if *unique {
        words.keyword(1) == Keyword::UNIQUE && words.keyword(2) == Keyword::INDEX
    } else {
        words.keyword(1) == Keyword::INDEX
    };
    refuse(
        "CREATE INDEX",
        &[
            // As in CREATE TEMPORARY INDEX, which would be there for good.
            (!valid_prefix, "Anything between CREATE and INDEX"),
            (*concurrently, "CONCURRENTLY"),
            (!include.is_empty(), "INCLUDE"),
            (nulls_distinct.is_some(), "NULLS DISTINCT"),
            (!with.is_empty(), "WITH"),
        ],
    )?;
    let index_type = match using {
        None => IndexType::BTree,
        Some(method) if method.value.eq_ignore_ascii_case("btree") => IndexType::BTree,
        Some(method) if method.value.eq_ignore_ascii_case("hash") => IndexType::Hash,
        Some(method) => return Err(unsupported(format!("USING {} in CREATE INDEX", method))),
    };
    let keys: Vec<IndexKey> = columns.iter().map(index_key).collect::<Result<_, _>>()?;
    if index_type == IndexType::Hash {
        let is_plain = |key: &IndexKey| matches!(key.on, IndexedValue::Column(_));
        refuse(
            "CREATE INDEX USING HASH",
            &[
                (keys.len() > 1, "More than one column"),
                (!keys.iter().all(is_plain), "Anything but a column"),
                (keys.iter().any(|key| key.descending), "DESC"),
            ],
        )?;
    }
    let condition = match predicate {
        Some(expr) => Some(Condition::unqualified(expr)?.to_sql()?),
        None => None,
    };
    let idx_name = name
        .as_ref()
        .map(|name| names::plain(name, "an index"))
        .transpose()?;
    let table = names::plain(table_name, "a table")?;
    if *unique {
        Ok(SQLCommand::CreateUniqueIndex {
            name: idx_name,
            table,
            keys,
            condition,
            index_type,
            if_not_exists: *if_not_exists,
        })
    } else {
        Ok(SQLCommand::CreateIndex {
            name: idx_name,
            table,
            keys,
            condition,
            index_type,
            if_not_exists: *if_not_exists,
        })
    }
}

fn index_key(written: &OrderByExpr) -> Result<IndexKey, FerrousDBError> {
    let OrderByExpr {
        expr,
        asc,
        nulls_first,
        with_fill,
    } = written;
    refuse(
        "CREATE INDEX",
        &[
            (nulls_first.is_some(), "NULLS FIRST or LAST"),
            (with_fill.is_some(), "WITH FILL"),
        ],
    )?;
    let on = match Scalar::from_expr(expr, &Unqualified)? {
        Scalar::Column(column) => IndexedValue::Column(column.name),
        expression => IndexedValue::Expression(generated::written(&expression)?),
    };
    Ok(IndexKey {
        on,
        descending: *asc == Some(false),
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
    match object_type {
        ObjectType::Table => Ok(SQLCommand::DropTable {
            name: names::plain(name, "a table")?,
            if_exists,
        }),
        ObjectType::Index => Ok(SQLCommand::DropIndex {
            name: names::plain(name, "an index")?,
            if_exists,
        }),
        ObjectType::View => Ok(SQLCommand::DropView {
            name: names::plain(name, "a view")?,
            if_exists,
        }),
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
    let query = if crate::core::advanced_sql::is_advanced_query(query) {
        crate::core::advanced_sql::validate_query(query)?;
        let mut normalized = (**query).clone();
        crate::core::advanced_sql::normalize_bound_values_in_query(&mut normalized);
        SourceQuery::Extended(normalized.to_string())
    } else {
        SourceQuery::Select(Select::from_ast(query)?)
    };
    Ok(SQLCommand::CreateView {
        name: names::plain(name, "a view")?,
        columns,
        query,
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
        table: names::plain(name, "a table")?,
        changes,
    })
}

fn alteration(operation: &AlterTableOperation) -> Result<Alteration, FerrousDBError> {
    match operation {
        AlterTableOperation::RenameTable { table_name } => Ok(Alteration::RenameTable(
            names::plain(table_name, "a table")?,
        )),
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
        AlterTableOperation::AddConstraint(constraint) => {
            Ok(Alteration::AddConstraint(constraint_to_add(constraint)?))
        }
        AlterTableOperation::DropConstraint {
            if_exists,
            name,
            cascade,
        } => {
            refuse(
                "ALTER TABLE",
                &[(*if_exists, "IF EXISTS"), (*cascade, "CASCADE")],
            )?;
            Ok(Alteration::DropConstraint(name.value.clone()))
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

/// Reads a transaction control statement.
pub(super) fn transaction(
    statement: &Statement,
    words: &Words,
) -> Result<SQLCommand, FerrousDBError> {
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
            refuse("ROLLBACK", &[(*chain, "AND CHAIN")])?;
            let Some(name) = savepoint else {
                return Ok(SQLCommand::Rollback);
            };
            // The parser also reads WORK and AND NO CHAIN without keeping them.
            if !matches!(
                (words.keyword(1), words.keyword(2)),
                (Keyword::TO, _) | (Keyword::TRANSACTION, Keyword::TO)
            ) {
                return Err(error("Expected ROLLBACK [TRANSACTION] TO [SAVEPOINT] name"));
            }
            Ok(SQLCommand::RollbackTo {
                name: name.value.clone(),
            })
        }
        Statement::Savepoint { name } => Ok(SQLCommand::Savepoint {
            name: name.value.clone(),
        }),
        Statement::ReleaseSavepoint { name } => Ok(SQLCommand::Release {
            name: name.value.clone(),
        }),
        _ => Err(error("Expected a transaction control statement")),
    }
}

/// Reads a `PRAGMA`. Supports `foreign_keys`, `table_info`, `index_list`,
/// `user_version`, `journal_mode`, `integrity_check`, and `foreign_key_check`.
pub(super) fn pragma(parser: &mut Parser) -> Result<SQLCommand, FerrousDBError> {
    parser.next_token();
    let name = parser.parse_object_name(false).map_err(parser_error)?;
    let [only] = name.0.as_slice() else {
        return Err(unsupported(format!("PRAGMA {name}")));
    };
    let lname = only.value.to_ascii_lowercase();
    let supported = matches!(
        lname.as_str(),
        "foreign_keys"
            | "table_info"
            | "index_list"
            | "user_version"
            | "journal_mode"
            | "integrity_check"
            | "foreign_key_check"
            | "audit_log"
    );
    if !supported {
        return Err(unsupported(format!("PRAGMA {name}")));
    }
    let value = match parser.next_token().token {
        Token::Eq => {
            let mut tok = parser.next_token().token;
            if tok == Token::Minus {
                if let Token::Number(digits, b) = parser.next_token().token {
                    tok = Token::Number(format!("-{digits}"), b);
                } else {
                    return Err(error(format!("Expected integer after - in PRAGMA {name}")));
                }
            }
            Some(tok)
        }
        Token::LParen => {
            let mut tok = parser.next_token().token;
            if tok == Token::Minus {
                if let Token::Number(digits, b) = parser.next_token().token {
                    tok = Token::Number(format!("-{digits}"), b);
                } else {
                    return Err(error(format!("Expected integer after - in PRAGMA {name}")));
                }
            }
            match parser.expect_token(&Token::RParen) {
                Ok(()) => Some(tok),
                Err(err) => return Err(parser_error(err)),
            }
        }
        Token::SemiColon | Token::EOF => None,
        other => return Err(error(format!("Unexpected {other} after PRAGMA {name}"))),
    };
    while parser.consume_token(&Token::SemiColon) {}
    let next = parser.peek_token();
    if next.token != Token::EOF {
        return Err(error(format!(
            "Unexpected {} after PRAGMA {name}",
            next.token
        )));
    }
    let arg_str = match &value {
        None => None,
        Some(Token::Word(word)) => Some(word.value.clone()),
        Some(Token::Number(digits, _)) => Some(digits.clone()),
        Some(Token::SingleQuotedString(text)) => Some(text.clone()),
        Some(other) => return Err(unsupported(format!("PRAGMA {name} = {other}"))),
    };
    if lname == "foreign_keys" {
        let Some(is_on) = arg_str.as_deref() else {
            return Ok(SQLCommand::PragmaForeignKeys { set: false });
        };
        return match is_on.to_ascii_lowercase().as_str() {
            "on" | "true" | "yes" | "1" => Ok(SQLCommand::PragmaForeignKeys { set: true }),
            _ => Err(unsupported(format!(
                "PRAGMA {name} = {is_on}, as foreign keys are always enforced,"
            ))),
        };
    }
    Ok(SQLCommand::Pragma {
        name: lname,
        arg: arg_str,
    })
}

/// A value as written in the SQL text.
fn value(written: &Expr) -> Result<Inserted, FerrousDBError> {
    if is_default(written) {
        return Ok(Inserted::Default);
    }
    let scalar = Scalar::from_expr(written, &NoNames)?;
    Ok(match scalar.volatile() {
        Some(_) => Inserted::Expr(scalar.to_sql()?),
        None => Inserted::Value(scalar.constant()?),
    })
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
