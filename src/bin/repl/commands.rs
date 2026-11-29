//! The commands that start with a dot, and what they print.

use ferrous_db::{sql_name, Constraint, FerrousDB, FerrousDBError, Table};

pub const HELP: &str = "\
.exit             Leave (also .quit, exit, quit, or the end of the input)
.help             Show this help
.indexes [TABLE]  List the indexes, or those of one table
.read FILE        Run the statements in a file
.schema [TABLE]   Show how the tables, or one of them, were created
.tables           List the tables

A statement ends with ';'. One that is whole on a single line also runs without
it. An UPDATE or DELETE, or a statement that goes on for more lines, waits for a
';', a blank line or the start of the next statement. A blank line inside a
quoted text is part of the text. In a file run by .read, blank lines end nothing.
";

#[derive(Debug, PartialEq)]
pub enum Command<'a> {
    Help,
    Indexes(Option<&'a str>),
    Quit,
    Read(&'a str),
    Schema(Option<&'a str>),
    Tables,
}

/// Whether `line` is a command, known or not, rather than SQL.
pub fn is_command(line: &str) -> bool {
    line.trim_start().starts_with('.') || is_quit_word(line)
}

/// Whether `text` is just `exit` or `quit`, which need no dot.
pub fn is_quit_word(text: &str) -> bool {
    let word = text.trim().trim_end_matches(';').trim_end();
    word.eq_ignore_ascii_case("exit") || word.eq_ignore_ascii_case("quit")
}

/// Reads a command. The error is the message to show the user.
pub fn parse(line: &str) -> Result<Command<'_>, String> {
    if is_quit_word(line) {
        return Ok(Command::Quit);
    }
    let line = line.trim().trim_end_matches(';').trim_end();
    let (name, argument) = match line.split_once(char::is_whitespace) {
        Some((name, argument)) => (name, Some(unquote(argument.trim()))),
        None => (line, None),
    };
    let lower = name.to_ascii_lowercase();
    let command = match lower.as_str() {
        ".help" => Command::Help,
        ".quit" | ".exit" => Command::Quit,
        ".tables" => Command::Tables,
        ".indexes" => return Ok(Command::Indexes(argument)),
        ".schema" => return Ok(Command::Schema(argument)),
        ".read" => {
            return match argument {
                Some(path) if !path.is_empty() => Ok(Command::Read(path)),
                _ => Err(".read needs the name of a file".to_string()),
            }
        }
        _ => {
            return Err(format!(
                "unknown command '{}': type .help for the list",
                name
            ))
        }
    };
    match argument {
        None => Ok(command),
        Some(_) => Err(format!("{} takes no argument", lower)),
    }
}

/// An argument that contains spaces may be written between quotes.
fn unquote(argument: &str) -> &str {
    for quote in ['"', '\''] {
        let inner = argument
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote));
        if let Some(inner) = inner {
            return inner;
        }
    }
    argument
}

/// The names of the tables, one per line.
pub fn tables(db: &FerrousDB) -> String {
    let mut names: Vec<&str> = db.tables.keys().map(String::as_str).collect();
    names.sort_unstable();
    lines(names.into_iter().map(str::to_string))
}

/// The `CREATE TABLE` statement of every table, or of the one named.
pub fn schema(db: &FerrousDB, only: Option<&str>) -> Result<String, FerrousDBError> {
    let mut tables: Vec<&Table> = match only {
        Some(name) => vec![find_table(db, name)?],
        None => db.tables.values().collect(),
    };
    tables.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(lines(tables.into_iter().map(create_table)))
}

/// The indexes, one per line, or those of the table named.
pub fn indexes(db: &FerrousDB, only: Option<&str>) -> Result<String, FerrousDBError> {
    if let Some(name) = only {
        find_table(db, name)?;
    }
    let mut found: Vec<String> = db
        .indexes
        .iter()
        .filter(|(_, index)| only.is_none_or(|name| name == index.table_name()))
        .map(|(name, index)| {
            let (table, column) = (index.table_name(), index.column_name());
            format!("{} on {} ({})", name, table, column)
        })
        .collect();
    found.sort_unstable();
    Ok(lines(found.into_iter()))
}

fn find_table<'a>(db: &'a FerrousDB, name: &str) -> Result<&'a Table, FerrousDBError> {
    db.tables
        .get(name)
        .ok_or_else(|| FerrousDBError::TableNotFound(name.to_string()))
}

fn lines(items: impl Iterator<Item = String>) -> String {
    items.map(|item| item + "\n").collect()
}

fn create_table(table: &Table) -> String {
    let columns: Vec<String> = table
        .schema
        .iter()
        .map(|column| {
            let mut sql = format!("{} {}", sql_name(&column.name), column.data_type);
            for constraint in &column.constraints {
                sql.push(' ');
                sql.push_str(&constraint_sql(constraint));
            }
            sql
        })
        .collect();
    format!(
        "CREATE TABLE {} ({});",
        table_name(&table.name),
        columns.join(", ")
    )
}

/// The name of a table as it has to be written in SQL. Earlier versions kept
/// the quotes as part of it.
fn table_name(name: &str) -> String {
    match name.starts_with(['"', '`']) {
        true => name.to_string(),
        false => sql_name(name),
    }
}

fn constraint_sql(constraint: &Constraint) -> String {
    match constraint {
        Constraint::NotNull => "NOT NULL".to_string(),
        Constraint::Unique => "UNIQUE".to_string(),
        Constraint::PrimaryKey => "PRIMARY KEY".to_string(),
        Constraint::ForeignKey {
            ref_table,
            ref_column,
        } => format!(
            "REFERENCES {} ({})",
            table_name(ref_table),
            sql_name(ref_column)
        ),
        Constraint::Check(expression) => format!("CHECK ({})", expression),
    }
}
