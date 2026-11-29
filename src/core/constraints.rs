//! Column and table constraints: reading them from `CREATE TABLE`, checking
//! that a new table's constraints make sense, and checking the rows a
//! statement leaves behind.
//!
//! The functions that check rows look at the tables as they are *after* the
//! statement, so they rely on the caller to drop those tables on an error.
//! Each makes one pass over the tables involved, however many rows changed.

use std::collections::{HashMap, HashSet};

use sqlparser::ast::{
    helpers::stmt_create_table::CreateTableBuilder, ColumnDef, ColumnOption, CreateTable,
    GeneratedAs, GeneratedExpressionMode, HiveFormat, Ident, KeyOrIndexDisplay, ObjectName,
    ReferentialAction, Statement, TableConstraint,
};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Token, Tokenizer, Whitespace};

use super::{
    condition::Condition,
    error_handling::FerrousDBError,
    generated::{self, Generated},
    names,
    parser::limits::{parse_within_limits, parser_error},
    row::Row,
    scalar::{NoNames, Scalar, Unqualified},
    table::{canonical_type, ColumnSchema, Constraint, Table},
};
use crate::DataType;

/// The columns of a `CREATE TABLE`, with their constraints. Anything written
/// in `sql`, the text of the statement, that they cannot hold is an error.
pub(crate) fn columns_from_sql(
    create_table: &CreateTable,
    sql: &str,
) -> Result<Vec<ColumnSchema>, FerrousDBError> {
    for (written, clause) in [
        (create_table.or_replace, "OR REPLACE"),
        (create_table.temporary, "TEMPORARY"),
        (create_table.query.is_some(), "AS SELECT"),
        (create_table.like.is_some(), "LIKE"),
        (create_table.clone.is_some(), "CLONE"),
    ] {
        if written {
            return Err(unsupported(format!("{} in CREATE TABLE", clause)));
        }
    }

    let mut columns = create_table
        .columns
        .iter()
        .map(column_from_definition)
        .collect::<Result<Vec<_>, _>>()?;
    for constraint in &create_table.constraints {
        let (column, constraint) = table_constraint(constraint)?;
        columns
            .iter_mut()
            .find(|candidate| candidate.name == column)
            .ok_or(FerrousDBError::ColumnNotFound(column))?
            .constraints
            .push(constraint);
    }

    // The statement has room for dozens of other options, so it is compared
    // with one that has none of them.
    let without_options = CreateTableBuilder::new(create_table.name.clone())
        .columns(create_table.columns.clone())
        .constraints(create_table.constraints.clone())
        .if_not_exists(create_table.if_not_exists)
        .hive_formats(Some(HiveFormat::default()))
        .build();
    if !matches!(without_options, Statement::CreateTable(plain) if plain == *create_table) {
        return Err(unsupported(
            "Anything before the name or after the columns of a CREATE TABLE",
        ));
    }
    refuse_forgotten_words(sql, |parser| {
        let statements = parser.parse_statements()?;
        Ok(statements.iter().map(Statement::to_string).collect())
    })?;
    Ok(columns)
}

/// Reads one column as written in a `CREATE TABLE`, such as
/// `age INTEGER NOT NULL`.
pub(crate) fn column_from_text(text: &str) -> Result<ColumnSchema, FerrousDBError> {
    let column = parse_within_limits(text, |parser| {
        let definition = parser.parse_column_def().map_err(parser_error)?;
        let next = parser.peek_token();
        if next.token != Token::EOF {
            return Err(FerrousDBError::ParseError(format!(
                "Unexpected {} in the column \"{}\"",
                next.token, text
            )));
        }
        column_from_definition(&definition)
    })?;
    refuse_forgotten_words(text, |parser| Ok(parser.parse_column_def()?.to_string()))?;
    Ok(column)
}

/// Fails if the SQL parser reads a word of `sql` and keeps no trace of it, as
/// it does with `GENERATED` in `a INT GENERATED` and with `OR ALTER`.
///
/// What is kept is what `print`, which reads the SQL again, prints.
pub(crate) fn refuse_forgotten_words(
    sql: &str,
    print: impl FnOnce(&mut Parser) -> Result<String, ParserError> + Send,
) -> Result<(), FerrousDBError> {
    let tokenize = |sql: &str| {
        Tokenizer::new(&GenericDialect {}, sql)
            .tokenize()
            .map_err(|err| parser_error(err.into()))
    };
    // The parser does not print all quoted text the way it read it, which is
    // of no interest here.
    let written: Vec<Token> = tokenize(sql)?
        .into_iter()
        .map(|token| match token {
            Token::SingleQuotedString(_) => Token::SingleQuotedString("x".to_string()),
            Token::Word(word) if word.quote_style.is_some() => {
                Token::make_word("x", word.quote_style)
            }
            Token::Whitespace(_) => Token::Whitespace(Whitespace::Space),
            token => token,
        })
        .collect();
    let written_sql: String = written.iter().map(Token::to_string).collect();
    let kept = parse_within_limits(&written_sql, |parser| print(parser).map_err(parser_error))?;

    let mut kept_words: HashMap<String, usize> = HashMap::new();
    for word in words(tokenize(&kept)?) {
        *kept_words.entry(word).or_default() += 1;
    }
    for word in words(written) {
        match kept_words.get_mut(&word) {
            Some(times) if *times > 0 => *times -= 1,
            _ => return Err(unsupported(format!("{} where it is", word))),
        }
    }
    Ok(())
}

/// The names and keywords in `tokens`, in upper case.
fn words(tokens: Vec<Token>) -> impl Iterator<Item = String> {
    tokens.into_iter().filter_map(|token| match token {
        Token::Word(word) => Some(word.value.to_uppercase()),
        _ => None,
    })
}

/// Checks that `table`, about to be added to `tables`, can be created.
pub(crate) fn check_schema(
    tables: &HashMap<String, Table>,
    table: &Table,
) -> Result<(), FerrousDBError> {
    if table.schema.is_empty() {
        return Err(FerrousDBError::ParseError(format!(
            "Table {} needs at least one column",
            table.name
        )));
    }

    // What the generated columns are made from is of this table alone.
    Generated::of(table)?;
    let mut names = HashSet::new();
    let mut primary_keys = 0;
    for column in &table.schema {
        if !names.insert(&column.name) {
            return Err(FerrousDBError::ParseError(format!(
                "Column {} is listed more than once",
                column.name
            )));
        }
        check_one_default(column)?;
        for constraint in &column.constraints {
            match constraint {
                Constraint::NotNull | Constraint::Unique | Constraint::Generated(_) => {}
                Constraint::Default(value) => {
                    if canonical_type(&column.data_type) != Some(value.get_type()) {
                        return Err(FerrousDBError::TypeMismatch(column.name.clone()));
                    }
                }
                Constraint::PrimaryKey => primary_keys += 1,
                Constraint::ForeignKey {
                    ref_table,
                    ref_column,
                } => check_foreign_key(tables, table, column, ref_table, ref_column)?,
                Constraint::Check(text) => {
                    let condition = Condition::parse(table, text)?;
                    first_column(&condition)?;
                    // The id of a row is not one of its values.
                    let columns = condition.columns();
                    if let Some(name) = columns.iter().find(|name| table.position(name).is_none()) {
                        return Err(FerrousDBError::ColumnNotFound(name.to_string()));
                    }
                }
            }
        }
    }
    if primary_keys > 1 {
        return Err(FerrousDBError::ParseError(format!(
            "Table {} has more than one PRIMARY KEY",
            table.name
        )));
    }
    Ok(())
}

/// Checks the rows of a table that a statement added or changed, at
/// `positions`, after it wrote values to the columns `written` of them.
///
/// NOT NULL and CHECK look at the whole rows. UNIQUE and FOREIGN KEY look
/// only at the columns written, since the statement cannot have broken them
/// elsewhere.
pub(crate) fn check_rows(
    tables: &HashMap<String, Table>,
    table_name: &str,
    positions: &[usize],
    written: &HashSet<&str>,
) -> Result<(), FerrousDBError> {
    let table = tables
        .get(table_name)
        .ok_or_else(|| FerrousDBError::TableNotFound(table_name.to_string()))?;
    let rows: Vec<&Row> = positions
        .iter()
        .filter_map(|&position| table.rows.get(position))
        .collect();
    if rows.is_empty() {
        return Ok(());
    }

    for column in &table.schema {
        let written = written.contains(column.name.as_str());
        for constraint in &column.constraints {
            check_constraint(tables, table, &rows, &column.name, constraint, written)?;
        }
    }
    Ok(())
}

/// Checks a constraint of the column called `name` on some rows of its table.
/// Without `written`, the column has the values it had, so those rows cannot
/// have broken what depends on the others.
pub(crate) fn check_constraint(
    tables: &HashMap<String, Table>,
    table: &Table,
    rows: &[&Row],
    name: &str,
    constraint: &Constraint,
    written: bool,
) -> Result<(), FerrousDBError> {
    let column = table
        .position(name)
        .ok_or_else(|| FerrousDBError::ColumnNotFound(name.to_string()))?;
    match constraint {
        Constraint::NotNull => {
            if !all_present(rows, column) {
                return Err(violation("NOT NULL", name));
            }
        }
        Constraint::PrimaryKey => {
            if !all_present(rows, column) || (written && !all_unique(table, rows, column)) {
                return Err(violation("PRIMARY KEY", name));
            }
        }
        Constraint::Unique => {
            if written && !all_unique(table, rows, column) {
                return Err(violation("UNIQUE", name));
            }
        }
        Constraint::ForeignKey {
            ref_table,
            ref_column,
        } => {
            if written {
                let parent = tables
                    .get(ref_table)
                    .ok_or_else(|| FerrousDBError::TableNotFound(ref_table.clone()))?;
                let ref_position = parent.position(ref_column).ok_or_else(|| {
                    FerrousDBError::ColumnNotFound(format!("{}.{}", ref_table, ref_column))
                })?;
                if !all_found(parent, ref_position, rows, column) {
                    return Err(violation(
                        "FOREIGN KEY",
                        format!("{} references {}.{}", name, ref_table, ref_column),
                    ));
                }
            }
        }
        Constraint::Check(text) => {
            if !check_holds(table, text, rows)? {
                return Err(violation("CHECK", text));
            }
        }
        // It says what rows get, and they may have anything else.
        Constraint::Default(_) => {}
        // What the rows have was computed before they came here.
        Constraint::Generated(_) => {}
    }
    Ok(())
}

fn check_one_default(column: &ColumnSchema) -> Result<(), FerrousDBError> {
    let constraints = column.constraints.iter();
    let defaults = constraints.filter(|one| matches!(one, Constraint::Default(_)));
    match defaults.count() {
        0 | 1 => Ok(()),
        _ => Err(FerrousDBError::ParseError(format!(
            "Column {} has more than one DEFAULT",
            column.name
        ))),
    }
}

/// The values of each column of a table that foreign keys point to, as they
/// were before a statement. Columns nothing points to are left out.
pub(crate) struct ReferencedKeys(HashMap<String, HashSet<DataType>>);

impl ReferencedKeys {
    /// Remembers the keys of `table_name`, to be checked after the statement.
    pub(crate) fn before(tables: &HashMap<String, Table>, table_name: &str) -> Self {
        let mut keys = HashMap::new();
        if let Some(table) = tables.get(table_name) {
            for (_, _, ref_column) in references_to(tables, table_name) {
                if let Some(position) = table.position(ref_column) {
                    keys.entry(ref_column.to_string())
                        .or_insert_with(|| values_of(&table.rows, position).cloned().collect());
                }
            }
        }
        ReferencedKeys(keys)
    }

    /// Fails if a row of any table still points to a key of `table_name` that
    /// the statement deleted or replaced.
    pub(crate) fn check_after(
        mut self,
        tables: &HashMap<String, Table>,
        table_name: &str,
    ) -> Result<(), FerrousDBError> {
        if let Some(table) = tables.get(table_name) {
            for (column, keys) in &mut self.0 {
                let Some(position) = table.position(column) else {
                    continue;
                };
                for value in values_of(&table.rows, position) {
                    keys.remove(value);
                }
            }
        }
        for (child, column, ref_column) in references_to(tables, table_name) {
            let Some(removed) = self.0.get(ref_column).filter(|keys| !keys.is_empty()) else {
                continue;
            };
            let Some(position) = child.position(&column.name) else {
                continue;
            };
            if values_of(&child.rows, position).any(|value| removed.contains(value)) {
                return Err(violation(
                    "FOREIGN KEY",
                    format!(
                        "{}.{} references {}.{}",
                        child.name, column.name, table_name, ref_column
                    ),
                ));
            }
        }
        Ok(())
    }
}

/// Every foreign key that points to `table_name`, as the table and column it
/// is declared on and the column it points to.
pub(crate) fn references_to<'a>(
    tables: &'a HashMap<String, Table>,
    table_name: &'a str,
) -> impl Iterator<Item = (&'a Table, &'a ColumnSchema, &'a str)> {
    tables.values().flat_map(move |child| {
        child.schema.iter().flat_map(move |column| {
            column
                .constraints
                .iter()
                .filter_map(move |constraint| match constraint {
                    Constraint::ForeignKey {
                        ref_table,
                        ref_column,
                    } if ref_table == table_name => Some((child, column, ref_column.as_str())),
                    _ => None,
                })
        })
    })
}

/// Whether the condition of a CHECK is true or unknown for every row in
/// `rows`.
fn check_holds(table: &Table, text: &str, rows: &[&Row]) -> Result<bool, FerrousDBError> {
    let fault = |err: FerrousDBError| {
        FerrousDBError::ConstraintViolation(format!("CHECK {} cannot be evaluated: {}", text, err))
    };
    let condition = Condition::parse(table, text).map_err(fault)?;
    for row in rows {
        if condition.is_false(*row).map_err(fault)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The values the rows have in the column at a position, but for NULL.
fn values_of<'a>(
    rows: impl IntoIterator<Item = &'a Row>,
    column: usize,
) -> impl Iterator<Item = &'a DataType> {
    rows.into_iter().filter_map(move |row| row.get(column))
}

fn all_present(rows: &[&Row], column: usize) -> bool {
    rows.iter().all(|row| row.get(column).is_some())
}

/// Whether no value that `rows` have in `column` appears twice in `table`.
/// The rows are part of the table.
fn all_unique(table: &Table, rows: &[&Row], column: usize) -> bool {
    let mut times_seen: HashMap<&DataType, usize> = values_of(rows.iter().copied(), column)
        .map(|value| (value, 0))
        .collect();
    values_of(&table.rows, column).all(|value| match times_seen.get_mut(value) {
        Some(times) => {
            *times += 1;
            *times == 1
        }
        None => true,
    })
}

/// Whether every value that `rows` have in `column` is in `ref_column` of
/// `parent`.
fn all_found(parent: &Table, ref_column: usize, rows: &[&Row], column: usize) -> bool {
    let mut missing: HashSet<&DataType> = values_of(rows.iter().copied(), column).collect();
    for value in values_of(&parent.rows, ref_column) {
        if missing.is_empty() {
            break;
        }
        missing.remove(value);
    }
    missing.is_empty()
}

fn violation(constraint: &str, detail: impl std::fmt::Display) -> FerrousDBError {
    FerrousDBError::ConstraintViolation(format!("{} constraint failed: {}", constraint, detail))
}

fn unsupported(what: impl std::fmt::Display) -> FerrousDBError {
    FerrousDBError::ParseError(format!("{} is not supported", what))
}

pub(crate) fn check_foreign_key(
    tables: &HashMap<String, Table>,
    table: &Table,
    column: &ColumnSchema,
    ref_table: &str,
    ref_column: &str,
) -> Result<(), FerrousDBError> {
    let parent = if ref_table == table.name {
        table
    } else {
        tables
            .get(ref_table)
            .ok_or_else(|| FerrousDBError::TableNotFound(ref_table.to_string()))?
    };
    let target = parent
        .schema
        .iter()
        .find(|candidate| candidate.name == ref_column)
        .ok_or_else(|| FerrousDBError::ColumnNotFound(format!("{}.{}", ref_table, ref_column)))?;
    if canonical_type(&target.data_type) != canonical_type(&column.data_type) {
        return Err(FerrousDBError::TypeMismatch(column.name.clone()));
    }
    let is_key = target
        .constraints
        .iter()
        .any(|constraint| matches!(constraint, Constraint::Unique | Constraint::PrimaryKey));
    if !is_key {
        return Err(FerrousDBError::ParseError(format!(
            "Column {} cannot reference {}.{}, which is neither UNIQUE nor PRIMARY KEY",
            column.name, ref_table, ref_column
        )));
    }
    Ok(())
}

pub(crate) fn column_from_definition(
    definition: &ColumnDef,
) -> Result<ColumnSchema, FerrousDBError> {
    let name = &definition.name.value;
    if definition.collation.is_some() {
        return Err(unsupported(format!("COLLATE on column {}", name)));
    }

    let mut constraints = Vec::new();
    let mut nullable = false;
    let mut has_default = false;
    for option in &definition.options {
        refuse_name(option.name.as_ref())?;
        match &option.option {
            ColumnOption::Null => nullable = true,
            ColumnOption::NotNull => constraints.push(Constraint::NotNull),
            ColumnOption::Unique {
                is_primary,
                characteristics: None,
            } => constraints.push(if *is_primary {
                Constraint::PrimaryKey
            } else {
                Constraint::Unique
            }),
            ColumnOption::ForeignKey {
                foreign_table,
                referred_columns,
                on_delete,
                on_update,
                characteristics: None,
            } => constraints.push(foreign_key(
                foreign_table,
                referred_columns,
                *on_delete,
                *on_update,
            )?),
            ColumnOption::Default(written) => {
                let value = Scalar::from_expr(written, &NoNames)?.constant()?;
                // NULL is what there is without one.
                constraints.extend(value.map(Constraint::Default));
                has_default = true;
            }
            // With GENERATED ALWAYS before it or without, it is the same.
            ColumnOption::Generated {
                generated_as: GeneratedAs::ExpStored,
                sequence_options: None,
                generation_expr: Some(written),
                generation_expr_mode: Some(GeneratedExpressionMode::Stored),
                generated_keyword: _,
            } => {
                let expression = Scalar::from_expr(written, &Unqualified)?;
                constraints.push(Constraint::Generated(generated::written(&expression)?));
            }
            // Without a word after it, some take it for VIRTUAL and others
            // for STORED.
            other @ ColumnOption::Generated {
                generated_as: _,
                sequence_options: None,
                generation_expr: Some(_),
                generation_expr_mode: _,
                generated_keyword: _,
            } => {
                return Err(FerrousDBError::ParseError(format!(
                    "{other} on column {name} is not supported: write STORED after the expression"
                )))
            }
            ColumnOption::Check(condition) => {
                let condition = Condition::unqualified(condition)?;
                first_column(&condition)?;
                constraints.push(Constraint::Check(condition.to_sql()?))
            }
            other => return Err(unsupported(format!("{} on column {}", other, name))),
        }
    }

    let refuses_null = constraints
        .iter()
        .any(|constraint| matches!(constraint, Constraint::NotNull | Constraint::PrimaryKey));
    if nullable && refuses_null {
        return Err(FerrousDBError::ParseError(format!(
            "Column {} is declared both NULL and NOT NULL",
            name
        )));
    }
    let column =
        ColumnSchema::with_constraints(name.clone(), definition.data_type.to_string(), constraints);
    check_one_default(&column)?;
    generated::check_alone(&column)?;
    // Not even the one that is NULL, which is not kept.
    if has_default && column.generated().is_some() {
        return Err(generated::with_default(name));
    }
    Ok(column)
}

/// A constraint written after the columns, with the column it is kept in.
fn table_constraint(constraint: &TableConstraint) -> Result<(String, Constraint), FerrousDBError> {
    match constraint {
        TableConstraint::Unique {
            name,
            index_name: None,
            index_type_display: KeyOrIndexDisplay::None,
            index_type: None,
            columns,
            index_options,
            characteristics: None,
        } if index_options.is_empty() => {
            refuse_name(name.as_ref())?;
            Ok((single_column("UNIQUE", columns)?, Constraint::Unique))
        }
        TableConstraint::PrimaryKey {
            name,
            index_name: None,
            index_type: None,
            columns,
            index_options,
            characteristics: None,
        } if index_options.is_empty() => {
            refuse_name(name.as_ref())?;
            Ok((
                single_column("PRIMARY KEY", columns)?,
                Constraint::PrimaryKey,
            ))
        }
        TableConstraint::ForeignKey {
            name,
            columns,
            foreign_table,
            referred_columns,
            on_delete,
            on_update,
            characteristics: None,
        } => {
            refuse_name(name.as_ref())?;
            Ok((
                single_column("FOREIGN KEY", columns)?,
                foreign_key(foreign_table, referred_columns, *on_delete, *on_update)?,
            ))
        }
        TableConstraint::Check { name, expr } => {
            refuse_name(name.as_ref())?;
            // A CHECK is tested on whole rows, so it means the same wherever
            // it is kept.
            let condition = Condition::unqualified(expr)?;
            let column = first_column(&condition)?.to_string();
            Ok((column, Constraint::Check(condition.to_sql()?)))
        }
        other => Err(unsupported(other)),
    }
}

/// The name of a constraint has nowhere to be kept.
fn refuse_name(name: Option<&Ident>) -> Result<(), FerrousDBError> {
    match name {
        Some(name) => Err(unsupported(format!(
            "A named constraint (CONSTRAINT {})",
            name
        ))),
        None => Ok(()),
    }
}

fn single_column(constraint: &str, columns: &[Ident]) -> Result<String, FerrousDBError> {
    match columns {
        [column] => Ok(column.value.clone()),
        _ => Err(unsupported(format!(
            "{} ({}) over several columns",
            constraint,
            listed(columns)
        ))),
    }
}

fn foreign_key(
    table: &ObjectName,
    columns: &[Ident],
    on_delete: Option<ReferentialAction>,
    on_update: Option<ReferentialAction>,
) -> Result<Constraint, FerrousDBError> {
    let [column] = columns else {
        return Err(FerrousDBError::ParseError(format!(
            "REFERENCES {} ({}) has to name exactly one column",
            table,
            listed(columns)
        )));
    };
    for (event, action) in [("DELETE", on_delete), ("UPDATE", on_update)] {
        match action {
            // Both refuse the statement, which is what always happens here.
            None | Some(ReferentialAction::Restrict | ReferentialAction::NoAction) => {}
            Some(action) => return Err(unsupported(format!("ON {} {}", event, action))),
        }
    }
    Ok(Constraint::ForeignKey {
        ref_table: names::plain(table),
        ref_column: column.value.clone(),
    })
}

fn listed(columns: &[Ident]) -> String {
    let names: Vec<&str> = columns.iter().map(|column| column.value.as_str()).collect();
    names.join(", ")
}

/// The first column the condition of a CHECK names. One that names none would
/// accept every row or none.
fn first_column(condition: &Condition) -> Result<&str, FerrousDBError> {
    condition
        .columns()
        .first()
        .copied()
        .ok_or_else(|| FerrousDBError::ParseError("A CHECK has to name a column".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, constraints: Vec<Constraint>) -> ColumnSchema {
        ColumnSchema::with_constraints(name.to_string(), "INTEGER".to_string(), constraints)
    }

    fn foreign_key_to(ref_table: &str, ref_column: &str) -> Constraint {
        Constraint::ForeignKey {
            ref_table: ref_table.to_string(),
            ref_column: ref_column.to_string(),
        }
    }

    fn values(pairs: &[(&str, i64)]) -> HashMap<String, DataType> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), DataType::Integer(*value)))
            .collect()
    }

    fn table(name: &str, schema: Vec<ColumnSchema>, rows: &[&[(&str, i64)]]) -> Table {
        let mut table = Table::new(name.to_string(), schema);
        for row in rows {
            let values = table.listed(values(row)).unwrap();
            table.add_row(values).unwrap();
        }
        table
    }

    fn tables(tables: Vec<Table>) -> HashMap<String, Table> {
        tables
            .into_iter()
            .map(|table| (table.name.clone(), table))
            .collect()
    }

    fn message(result: Result<(), FerrousDBError>) -> String {
        match result {
            Ok(()) => "ok".to_string(),
            Err(err) => err.to_string(),
        }
    }

    #[test]
    fn unique_compares_the_changed_rows_with_each_other_and_with_the_rest() {
        let schema = vec![column("a", vec![Constraint::Unique]), column("b", vec![])];
        // Rows 0 and 1 already repeated each other before anybody checked.
        let rows: &[&[(&str, i64)]] = &[
            &[("a", 1)],
            &[("a", 1)],
            &[("a", 2), ("b", 2)],
            &[("a", 3)],
            &[("b", 5)],
            &[("b", 5)],
        ];
        let tables = tables(vec![table("t", schema, rows)]);
        let check = |positions: &[usize], written: &str| {
            message(check_rows(
                &tables,
                "t",
                positions,
                &HashSet::from([written]),
            ))
        };
        let failed = "Constraint violation: UNIQUE constraint failed: a";

        assert_eq!(check(&[2], "a"), "ok");
        assert_eq!(check(&[2, 3, 4, 5], "a"), "ok");
        assert_eq!(check(&[0], "a"), failed);
        assert_eq!(check(&[0, 1], "a"), failed);
        assert_eq!(check(&[0, 1], "b"), "ok");
        assert_eq!(check(&[], "a"), "ok");
    }

    #[test]
    fn whole_rows_are_checked_for_missing_values_and_checks() {
        let schema = vec![
            column("a", vec![Constraint::NotNull]),
            column("b", vec![Constraint::Check("b > c".to_string())]),
            column("c", vec![Constraint::PrimaryKey]),
        ];
        let rows: &[&[(&str, i64)]] = &[
            &[("a", 1), ("b", 9), ("c", 1)],
            &[("a", 1), ("c", 2)],
            &[("b", 9), ("c", 3)],
            &[("a", 1), ("b", 4), ("c", 4)],
            &[("a", 1), ("b", 9)],
        ];
        let tables = tables(vec![table("t", schema, rows)]);
        let check = |position| message(check_rows(&tables, "t", &[position], &HashSet::new()));

        assert_eq!(check(0), "ok");
        assert_eq!(check(1), "ok");
        assert!(check(2).contains("NOT NULL constraint failed: a"));
        assert!(check(3).contains("CHECK constraint failed: b > c"));
        assert!(check(4).contains("PRIMARY KEY constraint failed: c"));
    }

    #[test]
    fn a_foreign_key_is_checked_against_the_rows_of_the_other_table() {
        let parent = table(
            "p",
            vec![column("id", vec![Constraint::PrimaryKey])],
            &[&[("id", 1)], &[("id", 2)]],
        );
        let child = table(
            "c",
            vec![column("p", vec![foreign_key_to("p", "id")])],
            &[&[("p", 2)], &[], &[("p", 3)]],
        );
        let orphan = table(
            "o",
            vec![column("p", vec![foreign_key_to("gone", "id")])],
            &[&[("p", 1)], &[]],
        );
        let tables = tables(vec![parent, child, orphan]);
        let check = |name, position| {
            message(check_rows(
                &tables,
                name,
                &[position],
                &HashSet::from(["p"]),
            ))
        };

        assert_eq!(check("c", 0), "ok");
        assert_eq!(check("c", 1), "ok");
        assert!(check("c", 2).contains("FOREIGN KEY constraint failed: p references p.id"));
        assert!(check("o", 0).contains("Table 'gone' not found"));
    }

    #[test]
    fn keys_that_are_still_pointed_to_cannot_go() {
        // The second row of `c` pointed nowhere already.
        let before = tables(vec![
            table(
                "p",
                vec![column("id", vec![Constraint::Unique])],
                &[&[("id", 1)], &[("id", 2)], &[("id", 2)]],
            ),
            table(
                "c",
                vec![column("p", vec![foreign_key_to("p", "id")])],
                &[&[("p", 2)], &[("p", 7)], &[]],
            ),
        ]);
        let after = |ids: &[i64]| {
            let mut after = before.clone();
            let table = after.get_mut("p").unwrap();
            table.rows.clear();
            for id in ids {
                table.add_row(vec![Some(DataType::Integer(*id))]).unwrap();
            }
            message(ReferencedKeys::before(&before, "p").check_after(&after, "p"))
        };
        let failed = "Constraint violation: FOREIGN KEY constraint failed: c.p references p.id";

        assert_eq!(after(&[2]), "ok");
        assert_eq!(after(&[2, 9]), "ok");
        assert_eq!(after(&[1]), failed);
        assert_eq!(after(&[]), failed);
        // Nothing points to `c`, so it has no keys to keep.
        assert!(ReferencedKeys::before(&before, "c").0.is_empty());
    }

    #[test]
    fn changing_many_rows_takes_one_pass_over_the_tables() {
        const ROWS: i64 = 50_000;
        let mut parent = table("p", vec![column("id", vec![Constraint::PrimaryKey])], &[]);
        let mut child = table(
            "c",
            vec![column(
                "a",
                vec![Constraint::Unique, foreign_key_to("p", "id")],
            )],
            &[],
        );
        for id in 0..ROWS {
            let value = |n| vec![Some(DataType::Integer(n))];
            parent.add_row(value(id)).unwrap();
            child.add_row(value(ROWS - id - 1)).unwrap();
        }
        let tables = tables(vec![parent, child]);
        let positions: Vec<usize> = (0..ROWS as usize).collect();

        let started = std::time::Instant::now();
        check_rows(&tables, "c", &positions, &HashSet::from(["a"])).unwrap();
        check_rows(&tables, "p", &positions, &HashSet::from(["id"])).unwrap();
        ReferencedKeys::before(&tables, "p")
            .check_after(&tables, "p")
            .unwrap();
        // One pass takes a fraction of a second, even without optimizations;
        // a pass per row would be 2.5 billion comparisons for each check.
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }
}
