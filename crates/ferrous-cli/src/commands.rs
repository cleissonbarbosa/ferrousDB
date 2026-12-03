//! The commands that start with a dot, and what they print.

use ferrous_db::{Connection, FerrousDBError, TableSchema, Trigger};

pub const HELP: &str = "\
.analyze [TABLE]  Collect table/column statistics for the cost-based planner
.checkpoint       Flush committed WAL frames back into the main database file
.exit             Leave (also .quit, exit, quit, or the end of the input)
.help             Show this help
.indexes [TABLE]  List the indexes, or those of one table
.read FILE        Run the statements in a file
.schema [TABLE]   Show how the tables, views and triggers, or one table or view,
                  were created
.tables           List the tables and the views

A statement ends with ';'. One that is whole on a single line also runs without
it. An UPDATE, DELETE or CREATE INDEX, or a statement that goes on for more lines,
waits for a ';', a blank line or the start of the next statement. A blank line
inside brackets or a quoted text ends nothing, and none does in a file run by
.read.
";

#[derive(Debug, PartialEq)]
pub enum Command<'a> {
    Analyze(Option<&'a str>),
    Checkpoint,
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
        ".analyze" => return Ok(Command::Analyze(argument)),
        ".checkpoint" => Command::Checkpoint,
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

/// The names of the tables and of the views, one per line.
pub fn tables(db: &Connection) -> String {
    let Ok(snap) = db.schema_snapshot() else {
        return String::new();
    };
    let names = snap.tables.keys().chain(snap.views.keys());
    let mut names: Vec<String> = names.cloned().collect();
    names.sort_unstable();
    lines(names.into_iter())
}

/// The statements that create the tables, then the views and then the
/// triggers, or the view or the table named, with its triggers.
pub fn schema(db: &Connection, only: Option<&str>) -> Result<String, FerrousDBError> {
    let snap = db.schema_snapshot()?;
    if let Some(view) = only.and_then(|name| snap.views.get(name)) {
        return Ok(view.to_sql() + ";\n");
    }
    let mut tables: Vec<&TableSchema> = match only {
        Some(name) => vec![find_table(&snap.tables, name)?],
        None => snap.tables.values().collect(),
    };
    tables.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    let mut views: Vec<_> = match only {
        Some(_) => Vec::new(),
        None => snap.views.values().collect(),
    };
    views.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    let views = views.into_iter().map(|view| view.to_sql() + ";");
    let is_shown = |trigger: &&Trigger| only.is_none_or(|name| name == trigger.table);
    let mut triggers: Vec<&Trigger> = snap.triggers.values().filter(is_shown).collect();
    triggers.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    let triggers = triggers.into_iter().map(|trigger| trigger.to_sql() + ";");
    let tables = tables.into_iter().map(create_table);
    Ok(lines(tables.chain(views).chain(triggers)))
}

/// The indexes, one per line, or those of the table named.
pub fn indexes(db: &Connection, only: Option<&str>) -> Result<String, FerrousDBError> {
    let snap = db.schema_snapshot()?;
    if let Some(name) = only {
        find_table(&snap.tables, name)?;
    }
    let mut found: Vec<String> = snap
        .indexes
        .iter()
        .filter(|(_, index)| only.is_none_or(|name| name == index.table))
        .map(|(name, index)| {
            let on = index.on_sql();
            format!("{name} on {} {on}", index.table)
        })
        .collect();
    found.sort_unstable();
    Ok(lines(found.into_iter()))
}

fn find_table<'a>(
    tables: &'a std::collections::HashMap<String, TableSchema>,
    name: &str,
) -> Result<&'a TableSchema, FerrousDBError> {
    tables
        .get(name)
        .ok_or_else(|| FerrousDBError::TableNotFound(name.to_string()))
}

fn lines(items: impl Iterator<Item = String>) -> String {
    items.map(|item| item + "\n").collect()
}

fn create_table(table: &TableSchema) -> String {
    table.to_sql() + ";"
}
