//! Column and table constraints: reading them from `CREATE TABLE`, checking
//! that a new table's constraints make sense, and checking the rows a
//! statement leaves behind.
//!
//! The functions that check rows look at the tables as they are *after* the
//! statement, so they rely on the caller to drop those tables on an error.
//! Each makes one pass over the tables involved, however many rows changed.

use std::collections::{HashMap, HashSet};

use sqlparser::ast::{
    self, helpers::stmt_create_table::CreateTableBuilder, ColumnDef, ColumnOption, CreateTable,
    GeneratedAs, GeneratedExpressionMode, HiveFormat, Ident, KeyOrIndexDisplay, ObjectName,
    ReferentialAction, Statement,
};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Token, Tokenizer, Whitespace};

use crate::core::{
    condition::Condition,
    defaults,
    error_handling::FerrousDBError,
    filter,
    generated::{self, Generated},
    index::{Index, Reader},
    names,
    parser::limits::{parse_within_limits, parser_error},
    row::Row,
    scalar::{NoNames, Scalar, Unqualified},
    table::{
        canonical_type, Action, ColumnSchema, Constraint, ForeignKey, Reference, Table,
        TableConstraint, TableRule,
    },
};
use crate::DataType;

/// The columns of a `CREATE TABLE`, with their constraints, and those that are
/// kept in none of them. Anything written in `sql`, the text of the statement,
/// that they cannot hold is an error.
pub(crate) fn table_from_sql(
    create_table: &CreateTable,
    sql: &str,
) -> Result<(Vec<ColumnSchema>, Vec<TableConstraint>), FerrousDBError> {
    for (written, clause) in [
        (create_table.or_replace, "OR REPLACE"),
        (create_table.like.is_some(), "LIKE"),
        (create_table.clone.is_some(), "CLONE"),
    ] {
        if written {
            return Err(unsupported(format!("{} in CREATE TABLE", clause)));
        }
    }
    if create_table.query.is_some() {
        return Err(unsupported(
            "AS SELECT in CREATE TABLE with explicit columns",
        ));
    }

    let mut columns = create_table
        .columns
        .iter()
        .map(column_from_definition)
        .collect::<Result<Vec<_>, _>>()?;
    let mut constraints = Vec::new();
    for constraint in &create_table.constraints {
        match table_constraint(constraint)? {
            Written::OfColumn(column, constraint) => columns
                .iter_mut()
                .find(|candidate| candidate.name == column)
                .ok_or(FerrousDBError::ColumnNotFound(column))?
                .constraints
                .push(constraint),
            Written::OfTable(constraint) => constraints.push(constraint),
        }
    }

    // The statement has room for dozens of other options, so it is compared
    // with one that has none of them.
    let without_options = CreateTableBuilder::new(create_table.name.clone())
        .columns(create_table.columns.clone())
        .constraints(create_table.constraints.clone())
        .if_not_exists(create_table.if_not_exists)
        .temporary(create_table.temporary)
        .hive_formats(Some(HiveFormat::default()))
        // What always happens here: no column takes values of another type.
        .strict(create_table.strict)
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
    Ok((columns, constraints))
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
    let mut take = |word: &str| match kept_words.get_mut(word) {
        Some(times) if *times > 0 => {
            *times -= 1;
            true
        }
        _ => false,
    };
    for word in words(written) {
        // `a ISNULL` and `a NOTNULL` are printed as `a IS NULL` and
        // `a IS NOT NULL`, and a name of them as it is.
        let kept = take(&word)
            || match word.as_str() {
                "ISNULL" => take("IS") && take("NULL"),
                "NOTNULL" => take("IS") && take("NOT") && take("NULL"),
                "TEMP" => take("TEMPORARY"),
                _ => false,
            };
        if !kept {
            return Err(unsupported(format!("{} where it is", word)));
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
                Constraint::NotNull | Constraint::Unique => {}
                Constraint::Generated(_) | Constraint::Virtual(_) => {}
                Constraint::Default(value) => {
                    if canonical_type(&column.data_type) != Some(value.get_type()) {
                        return Err(FerrousDBError::TypeMismatch(column.name.clone()));
                    }
                }
                Constraint::DefaultExpression(_) => {
                    defaults::Computed::of(column)?;
                }
                Constraint::PrimaryKey => primary_keys += 1,
                Constraint::AutoIncrement => {
                    let is_int = canonical_type(&column.data_type) == Some("INTEGER");
                    let is_pk = column
                        .constraints
                        .iter()
                        .any(|c| matches!(c, Constraint::PrimaryKey));
                    if !is_int || !is_pk {
                        return Err(FerrousDBError::ParseError(format!(
                            "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY column (got '{}')",
                            column.name
                        )));
                    }
                }
                Constraint::ForeignKey(to) => {
                    check_foreign_key(tables, table, &column.name, to)?;
                }
                Constraint::Check(text) => check_check(table, text)?,
            }
        }
    }
    let mut names = HashSet::new();
    for constraint in &table.constraints {
        match &constraint.name {
            Some(name) if name.is_empty() => {
                return Err(FerrousDBError::ParseError(
                    "A constraint needs a name after CONSTRAINT".to_string(),
                ))
            }
            Some(name) if !names.insert(name) => {
                return Err(FerrousDBError::ParseError(format!(
                    "Table {} has more than one constraint called {name}",
                    table.name
                )))
            }
            _ => {}
        }
        match &constraint.rule {
            TableRule::Unique(columns) => check_listed(table, "UNIQUE", columns)?,
            TableRule::PrimaryKey(columns) => {
                primary_keys += 1;
                check_listed(table, "PRIMARY KEY", columns)?;
            }
            TableRule::Check(text) => check_check(table, text)?,
            TableRule::ForeignKey(column, to) => check_foreign_key(tables, table, column, to)?,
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

/// Checks that the condition of a CHECK makes sense for the rows of a table.
fn check_check(table: &Table, text: &str) -> Result<(), FerrousDBError> {
    let condition = Condition::parse(table, text)?;
    first_column(&condition)?;
    if let Some(function) = condition.volatile() {
        return Err(not_the_same("A CHECK", function));
    }
    // The id of a row is not one of its values.
    let columns = condition.columns();
    match columns.iter().find(|name| table.position(name).is_none()) {
        Some(name) => Err(FerrousDBError::ColumnNotFound(name.to_string())),
        None => Ok(()),
    }
}

/// Checks a list of columns of a table.
fn check_listed(table: &Table, what: &str, columns: &[String]) -> Result<(), FerrousDBError> {
    if columns.is_empty() {
        return Err(FerrousDBError::ParseError(format!("{what} needs a column")));
    }
    let mut seen = HashSet::new();
    for column in columns {
        if table.position(column).is_none() {
            return Err(FerrousDBError::ColumnNotFound(column.clone()));
        }
        if !seen.insert(column) {
            return Err(FerrousDBError::ParseError(format!(
                "Column {column} is listed more than once in {what}"
            )));
        }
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
    for constraint in &table.constraints {
        let written = match &constraint.rule {
            TableRule::Unique(columns) | TableRule::PrimaryKey(columns) => {
                (columns.iter()).any(|column| written.contains(column.as_str()))
            }
            TableRule::ForeignKey(column, _) => written.contains(column.as_str()),
            TableRule::Check(_) => true,
        };
        check_table_constraint(tables, table, &rows, constraint, written)?;
    }
    Ok(())
}

/// Checks that none of the rows at `positions`, which a statement added or
/// changed, has what another one has in a unique index of their table.
///
/// Whatever the columns it wrote are: a row comes into an index, and into a
/// value of it, with a NULL too, and one that is in a file with what another has
/// is not written again before one of the two is another thing.
pub(crate) fn check_unique_indexes(
    table: &Table,
    indexes: &HashMap<String, Index>,
    positions: &[usize],
) -> Result<(), FerrousDBError> {
    let mut unique: Vec<(&String, &Index)> = (indexes.iter())
        .filter(|(_, index)| index.is_unique() && index.table_name() == table.name)
        .collect();
    // The one that is told is always the same.
    unique.sort_unstable_by_key(|(name, _)| *name);
    for (name, index) in unique {
        // One that is on nothing is told when the integrity is checked.
        let Ok(reader) = Reader::of(index, table) else {
            continue;
        };
        for &position in positions {
            let row = table.rows.get(position);
            // Why a row has no place is told by what puts it in the index.
            let place = row.and_then(|row| reader.place(row).ok().flatten());
            let Some(place) = place.filter(|place| !place.has_null()) else {
                continue;
            };
            let has_the_same = |at: &usize| {
                let other = table.rows.get(*at).filter(|_| *at != position);
                let other = other.and_then(|row| reader.place(row).ok().flatten());
                other.as_ref() == Some(&place)
            };
            if index.rows_at(&place).iter().any(has_the_same) {
                return Err(violation("UNIQUE", name));
            }
        }
    }
    Ok(())
}

/// Checks that no two rows have the same in the index called `name`, if it is
/// a unique one.
pub(crate) fn check_unique_index(name: &str, index: &Index) -> Result<(), FerrousDBError> {
    match index.is_unique() && index.repeated().next().is_some() {
        true => Err(violation("UNIQUE", name)),
        false => Ok(()),
    }
}

/// Checks a constraint that is kept in no column, as [`check_constraint`] does.
/// With `written`, one of the columns it is about has other values.
pub(crate) fn check_table_constraint(
    tables: &HashMap<String, Table>,
    table: &Table,
    rows: &[&Row],
    constraint: &TableConstraint,
    written: bool,
) -> Result<(), FerrousDBError> {
    let position = |column: &String| {
        let position = table.position(column);
        position.ok_or_else(|| FerrousDBError::ColumnNotFound(column.clone()))
    };
    let (kind, holds) = match &constraint.rule {
        TableRule::PrimaryKey(columns) => {
            let positions: Vec<usize> = columns.iter().map(position).collect::<Result<_, _>>()?;
            let no_nulls = rows
                .iter()
                .all(|row| positions.iter().all(|&pos| row.get(pos).is_some()));
            let holds = no_nulls && (!written || all_unique_together(table, rows, &positions));
            ("PRIMARY KEY", holds)
        }
        _ if !written => return Ok(()),
        TableRule::Unique(columns) => {
            let columns: Vec<usize> = columns.iter().map(position).collect::<Result<_, _>>()?;
            ("UNIQUE", all_unique_together(table, rows, &columns))
        }
        TableRule::Check(text) => ("CHECK", check_holds(table, text, rows)?),
        TableRule::ForeignKey(column, to) => {
            let column = position(column)?;
            ("FOREIGN KEY", is_found(tables, to, rows, column)?)
        }
    };
    match holds {
        true => Ok(()),
        false => Err(violation(kind, constraint.told())),
    }
}

/// Checks that all the rows of a table have what a foreign key points to.
pub(crate) fn check_key(
    tables: &HashMap<String, Table>,
    table: &Table,
    key: ForeignKey,
) -> Result<(), FerrousDBError> {
    let column = table
        .position(key.column)
        .ok_or_else(|| FerrousDBError::ColumnNotFound(key.column.to_string()))?;
    let rows: Vec<&Row> = table.rows.iter().collect();
    match is_found(tables, key.to, &rows, column)? {
        true => Ok(()),
        false => Err(violation(
            "FOREIGN KEY",
            format!(
                "{} references {}.{}",
                key.column, key.to.table, key.to.column
            ),
        )),
    }
}

/// Whether what the rows have in `column` is where a foreign key points to.
fn is_found(
    tables: &HashMap<String, Table>,
    to: &Reference,
    rows: &[&Row],
    column: usize,
) -> Result<bool, FerrousDBError> {
    let parent = tables
        .get(&to.table)
        .ok_or_else(|| FerrousDBError::TableNotFound(to.table.clone()))?;
    let key = parent
        .position(&to.column)
        .ok_or_else(|| FerrousDBError::ColumnNotFound(format!("{}.{}", to.table, to.column)))?;
    Ok(all_found(parent, key, rows, column))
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
        Constraint::ForeignKey(to) => {
            if written && !is_found(tables, to, rows, column)? {
                return Err(violation(
                    "FOREIGN KEY",
                    format!("{} references {}.{}", name, to.table, to.column),
                ));
            }
        }
        Constraint::Check(text) => {
            if !check_holds(table, text, rows)? {
                return Err(violation("CHECK", text));
            }
        }
        // It says what rows get, and they may have anything else.
        Constraint::Default(_) | Constraint::DefaultExpression(_) | Constraint::AutoIncrement => {}
        // What the rows have was computed before they came here.
        Constraint::Generated(_) | Constraint::Virtual(_) => {}
    }
    Ok(())
}

fn check_one_default(column: &ColumnSchema) -> Result<(), FerrousDBError> {
    let constraints = column.constraints.iter();
    let defaults = constraints.filter(|one| {
        matches!(
            one,
            Constraint::Default(_) | Constraint::DefaultExpression(_)
        )
    });
    match defaults.count() {
        0 | 1 => Ok(()),
        _ => Err(FerrousDBError::ParseError(format!(
            "Column {} has more than one DEFAULT",
            column.name
        ))),
    }
}

/// Fails if a row of any table still points to one of the keys that rows of
/// `table_name` had in `column` and lost, and none has now.
///
/// `indexes` are those of the database, which tell where the rows that point to
/// a key are without reading all of them.
pub(crate) fn check_lost(
    tables: &HashMap<String, Table>,
    indexes: &HashMap<String, Index>,
    table_name: &str,
    column: &str,
    lost: &HashSet<DataType>,
) -> Result<(), FerrousDBError> {
    let mut lost: HashSet<&DataType> = lost.iter().collect();
    if let Some(table) = tables.get(table_name) {
        if let Some(position) = table.position(column) {
            match table.keys.on(&table.schema, &[position]) {
                Some(key) => lost.retain(|value| !table.has_at(key.find(value), position, value)),
                None => {
                    for value in values_of(&table.rows, position) {
                        lost.remove(value);
                    }
                }
            }
        }
    }
    if lost.is_empty() {
        return Ok(());
    }
    for (child, key) in references_to(tables, table_name) {
        let position = child.position(key.column);
        let Some(position) = position.filter(|_| key.to.column == column) else {
            continue;
        };
        let points = match index_of(child, indexes, position) {
            Some(index) => {
                (lost.iter()).any(|value| child.has_at(index.find(value), position, value))
            }
            None => values_of(&child.rows, position).any(|value| lost.contains(value)),
        };
        if points {
            return Err(violation(
                "FOREIGN KEY",
                format!(
                    "{}.{} references {}.{}",
                    child.name, key.column, table_name, column
                ),
            ));
        }
    }
    Ok(())
}

/// An index of one column of `table` and of all its rows: one of its keys, or
/// one of `indexes`, those of the database.
pub(crate) fn index_of<'a>(
    table: &'a Table,
    indexes: &'a HashMap<String, Index>,
    column: usize,
) -> Option<&'a Index> {
    let name = &table.schema.get(column)?.name;
    let of_table = indexes
        .values()
        .filter(|index| index.table_name() == table.name);
    let mut of_column = of_table.filter(|index| index.column_name() == Some(name));
    (table.keys.on(&table.schema, &[column])).or_else(|| of_column.next())
}

/// Every foreign key that points to `table_name`, with the table it is of.
pub(crate) fn references_to<'a>(
    tables: &'a HashMap<String, Table>,
    table_name: &'a str,
) -> impl Iterator<Item = (&'a Table, ForeignKey<'a>)> {
    let tables = tables.values();
    let keys = tables.flat_map(|child| child.foreign_keys().map(move |key| (child, key)));
    keys.filter(move |(_, key)| key.to.table == table_name)
}

/// Says that what has to be the same whenever it is looked at uses something
/// that is not.
pub(crate) fn not_the_same(what: &str, function: &str) -> FerrousDBError {
    FerrousDBError::ParseError(format!(
        "{what} cannot use {function}, which is not the same each time"
    ))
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
    let rows = rows.into_iter().inspect(|_| filter::count_read(1));
    rows.filter_map(move |row| row.get(column))
}

fn all_present(rows: &[&Row], column: usize) -> bool {
    rows.iter().all(|row| row.get(column).is_some())
}

/// Whether no value that `rows` have in `column` appears twice in `table`.
/// The rows are part of the table.
fn all_unique(table: &Table, rows: &[&Row], column: usize) -> bool {
    if let Some(key) = table.keys.on(&table.schema, &[column]) {
        return values_of(rows.iter().copied(), column).all(|value| {
            let found = key.find(value).into_iter().flatten();
            let has = |position: &&usize| table.value_at(**position, column) == Some(value);
            found.filter(has).nth(1).is_none()
        });
    }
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

/// The same for the values that the rows have in several columns. One that has
/// NULL in any of them is like no other.
fn all_unique_together(table: &Table, rows: &[&Row], columns: &[usize]) -> bool {
    fn key<'a>(row: &'a Row, columns: &'a [usize]) -> Option<Vec<&'a DataType>> {
        columns.iter().map(|column| row.get(*column)).collect()
    }
    if let Some(index) = table.keys.on(&table.schema, columns) {
        return rows
            .iter()
            .filter_map(|row| key(row, columns))
            .all(|values| {
                let values: Vec<Option<DataType>> = values.into_iter().cloned().map(Some).collect();
                let found = index.find_all(&values).into_iter().flatten();
                let has = |position: &&usize| {
                    let row = table.rows.get(**position);
                    row.is_some_and(|row| {
                        (columns.iter().zip(&values))
                            .all(|(at, value)| row.get(*at) == value.as_ref())
                    })
                };
                found.filter(has).nth(1).is_none()
            });
    }
    let mut times_seen: HashMap<Vec<&DataType>, usize> = (rows.iter())
        .filter_map(|row| Some((key(row, columns)?, 0)))
        .collect();
    // Few rows of the table have the first value of one of those.
    let firsts: HashSet<&DataType> = times_seen.keys().map(|key| key[0]).collect();
    let alike = (table.rows.iter())
        .inspect(|_| filter::count_read(1))
        .filter(|row| {
            let first = row.get(columns[0]);
            first.is_some_and(|first| firsts.contains(first))
        });
    let mut keys = alike.filter_map(|row| key(row, columns));
    keys.all(|key| match times_seen.get_mut(&key) {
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
    if let Some(key) = parent.keys.on(&parent.schema, &[ref_column]) {
        return values_of(rows.iter().copied(), column)
            .all(|value| parent.has_at(key.find(value), ref_column, value));
    }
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
    column: &str,
    to: &Reference,
) -> Result<(), FerrousDBError> {
    let (ref_table, ref_column) = (&to.table, &to.column);
    let column = (table.schema.iter())
        .find(|candidate| candidate.name == column)
        .ok_or_else(|| FerrousDBError::ColumnNotFound(column.to_string()))?;
    let parent = if *ref_table == table.name {
        table
    } else {
        tables
            .get(ref_table)
            .ok_or_else(|| FerrousDBError::TableNotFound(ref_table.to_string()))?
    };
    let target = parent
        .schema
        .iter()
        .find(|candidate| candidate.name == *ref_column)
        .ok_or_else(|| FerrousDBError::ColumnNotFound(format!("{}.{}", ref_table, ref_column)))?;
    if canonical_type(&target.data_type) != canonical_type(&column.data_type) {
        return Err(FerrousDBError::TypeMismatch(column.name.clone()));
    }
    if !parent.is_key(ref_column) {
        return Err(FerrousDBError::ParseError(format!(
            "Column {} cannot reference {}.{}, which is neither UNIQUE nor PRIMARY KEY",
            column.name, ref_table, ref_column
        )));
    }
    // What it computes is never given a value.
    let changes = [
        to.on_delete == Action::SetNull,
        to.on_update != Action::Refuse,
    ];
    if column.generated().is_some() && changes.contains(&true) {
        return Err(FerrousDBError::ParseError(format!(
            "Column {} is generated, so its foreign key cannot give it a value",
            column.name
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
        if let Some(name) = &option.name {
            return Err(unsupported(format!(
                "A named constraint (CONSTRAINT {name}) that is not after the columns"
            )));
        }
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
            } => {
                let to = reference(foreign_table, referred_columns, *on_delete, *on_update)?;
                constraints.push(Constraint::ForeignKey(to));
            }
            ColumnOption::Default(written) => {
                let expression = Scalar::from_expr(written, &NoNames)?;
                constraints.extend(defaults::constraint(expression)?);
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
            ColumnOption::Generated {
                generated_as: GeneratedAs::Always,
                sequence_options: None,
                generation_expr: Some(written),
                generation_expr_mode: Some(GeneratedExpressionMode::Virtual),
                generated_keyword: _,
            } => {
                let expression = Scalar::from_expr(written, &Unqualified)?;
                constraints.push(Constraint::Virtual(generated::written(&expression)?));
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
                    "{other} on column {name} is not supported: write STORED or VIRTUAL after the \
                     expression"
                )))
            }
            ColumnOption::Check(condition) => {
                let condition = Condition::unqualified(condition)?;
                first_column(&condition)?;
                constraints.push(Constraint::Check(condition.to_sql()?))
            }
            ColumnOption::DialectSpecific(tokens)
                if matches!(
                    tokens.as_slice(),
                    [Token::Word(w)] if w.value.eq_ignore_ascii_case("AUTOINCREMENT")
                ) =>
            {
                constraints.push(Constraint::AutoIncrement);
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

/// A constraint written after the columns.
enum Written {
    /// With the column it is kept in.
    OfColumn(String, Constraint),
    OfTable(TableConstraint),
}

/// A constraint as written in `ALTER TABLE ... ADD`. Those that are kept in a
/// column are part of its definition.
pub(crate) fn constraint_to_add(
    constraint: &ast::TableConstraint,
) -> Result<TableConstraint, FerrousDBError> {
    match table_constraint(constraint)? {
        Written::OfTable(constraint) => Ok(constraint),
        Written::OfColumn(column, _) => Err(unsupported(format!(
            "{constraint} without a name in ALTER TABLE, as MODIFY COLUMN {column} does it,"
        ))),
    }
}

/// One without a name that is about a single column is the same as if it were
/// written in that column.
fn table_constraint(constraint: &ast::TableConstraint) -> Result<Written, FerrousDBError> {
    let of_table = |name: &Ident, rule| {
        Written::OfTable(TableConstraint {
            name: Some(name.value.clone()),
            rule,
        })
    };
    match constraint {
        ast::TableConstraint::Unique {
            name,
            index_name: None,
            index_type_display: KeyOrIndexDisplay::None,
            index_type: None,
            columns,
            index_options,
            characteristics: None,
        } if index_options.is_empty() => {
            let names: Vec<String> = columns.iter().map(|column| column.value.clone()).collect();
            Ok(match (name, names.as_slice()) {
                (Some(name), _) => of_table(name, TableRule::Unique(names)),
                (None, [column]) => Written::OfColumn(column.clone(), Constraint::Unique),
                (None, _) => Written::OfTable(TableConstraint {
                    name: None,
                    rule: TableRule::Unique(names),
                }),
            })
        }
        ast::TableConstraint::PrimaryKey {
            name,
            index_name: None,
            index_type: None,
            columns,
            index_options,
            characteristics: None,
        } if index_options.is_empty() => {
            let names: Vec<String> = columns.iter().map(|column| column.value.clone()).collect();
            if names.len() == 1 && name.is_none() {
                Ok(Written::OfColumn(names[0].clone(), Constraint::PrimaryKey))
            } else if names.is_empty() {
                Err(FerrousDBError::ParseError(
                    "PRIMARY KEY needs at least one column".to_string(),
                ))
            } else {
                Ok(Written::OfTable(TableConstraint {
                    name: name.as_ref().map(|n| n.value.clone()),
                    rule: TableRule::PrimaryKey(names),
                }))
            }
        }
        ast::TableConstraint::ForeignKey {
            name,
            columns,
            foreign_table,
            referred_columns,
            on_delete,
            on_update,
            characteristics: None,
        } => {
            let column = single_column("FOREIGN KEY", columns)?;
            let to = reference(foreign_table, referred_columns, *on_delete, *on_update)?;
            Ok(match name {
                Some(name) => of_table(name, TableRule::ForeignKey(column, to)),
                None => Written::OfColumn(column, Constraint::ForeignKey(to)),
            })
        }
        ast::TableConstraint::Check { name, expr } => {
            // A CHECK is tested on whole rows, so it means the same wherever
            // it is kept.
            let condition = Condition::unqualified(expr)?;
            let column = first_column(&condition)?.to_string();
            let text = condition.to_sql()?;
            Ok(match name {
                Some(name) => of_table(name, TableRule::Check(text)),
                None => Written::OfColumn(column, Constraint::Check(text)),
            })
        }
        other => Err(unsupported(other)),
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

fn reference(
    table: &ObjectName,
    columns: &[Ident],
    on_delete: Option<ReferentialAction>,
    on_update: Option<ReferentialAction>,
) -> Result<Reference, FerrousDBError> {
    let [column] = columns else {
        return Err(FerrousDBError::ParseError(format!(
            "REFERENCES {} ({}) has to name exactly one column",
            table,
            listed(columns)
        )));
    };
    let action = |event: &str, written: Option<ReferentialAction>| match written {
        // Both refuse the statement once it has made all its changes.
        None | Some(ReferentialAction::Restrict | ReferentialAction::NoAction) => {
            Ok(Action::Refuse)
        }
        Some(ReferentialAction::Cascade) => Ok(Action::Cascade),
        Some(ReferentialAction::SetNull) => Ok(Action::SetNull),
        Some(other @ ReferentialAction::SetDefault) => {
            Err(unsupported(format!("ON {event} {other}")))
        }
    };
    Ok(Reference {
        table: names::plain(table, "a table")?,
        column: column.value.clone(),
        on_delete: action("DELETE", on_delete)?,
        on_update: action("UPDATE", on_update)?,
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
        Constraint::ForeignKey(Reference::new(ref_table, ref_column))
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
            table("p", vec![column("id", vec![Constraint::Unique])], &[]),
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
            let lost = HashSet::from([1, 2].map(DataType::Integer));
            message(check_lost(&after, &HashMap::new(), "p", "id", &lost))
        };
        let failed = "Constraint violation: FOREIGN KEY constraint failed: c.p references p.id";

        assert_eq!(after(&[2]), "ok");
        assert_eq!(after(&[2, 9]), "ok");
        assert_eq!(after(&[1]), failed);
        assert_eq!(after(&[]), failed);
        let lost = HashSet::from([DataType::Integer(2)]);
        // Nothing points to `c`, nor to other columns of `p`.
        for (table, column) in [("c", "p"), ("p", "other"), ("gone", "id")] {
            assert_eq!(
                message(check_lost(&before, &HashMap::new(), table, column, &lost)),
                "ok"
            );
        }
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
        let lost = (0..ROWS).map(DataType::Integer).collect();
        check_lost(&tables, &HashMap::new(), "p", "id", &lost).unwrap();
        // One pass takes a fraction of a second, even without optimizations;
        // a pass per row would be 2.5 billion comparisons for each check.
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }
}
