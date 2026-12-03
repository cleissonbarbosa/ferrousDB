//! The commands that start with a dot, and what they print.

use ferrous_db::{Connection, FerrousDBError, TableSchema, Trigger};

pub const HELP: &str = "\
.analyze [TABLE]  Collect table/column statistics for the cost-based planner
.branch ACTION    Manage branches: create NAME | list | switch NAME | delete NAME
.checkpoint       Flush committed WAL frames back into the main database file
.diff A B         Show schema SQL and row-level differences from branch A to B
.exit             Leave (also .quit, exit, quit, or the end of the input)
.help             Show this help
.indexes [TABLE]  List the indexes, or those of one table
.preview SQL      Dry-run SQL in a savepoint and show changes without keeping them
.read FILE        Run the statements in a file
.restore ACTION   Manage restore points: save NAME | list | undo NAME | delete NAME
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
pub enum BranchAction<'a> {
    Create(&'a str),
    List,
    Switch(&'a str),
    Delete(&'a str),
}

#[derive(Debug, PartialEq)]
pub enum RestoreAction<'a> {
    Save(&'a str),
    List,
    Undo(&'a str),
    Delete(&'a str),
}

#[derive(Debug, PartialEq)]
pub enum Command<'a> {
    Analyze(Option<&'a str>),
    Branch(BranchAction<'a>),
    Checkpoint,
    Diff(&'a str, &'a str),
    Help,
    Indexes(Option<&'a str>),
    Preview(&'a str),
    Quit,
    Read(&'a str),
    Restore(RestoreAction<'a>),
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
        ".branch" => {
            let arg = argument.ok_or_else(|| {
                ".branch needs an action: create NAME | list | switch NAME | delete NAME"
                    .to_string()
            })?;
            let mut parts = arg.split_whitespace();
            let sub = parts.next().unwrap_or("");
            let rest = parts.next();
            if parts.next().is_some() {
                return Err(format!(".branch {} takes at most one name", sub));
            }
            return match sub.to_ascii_lowercase().as_str() {
                "list" if rest.is_none() => Ok(Command::Branch(BranchAction::List)),
                "list" => Err(".branch list takes no argument".to_string()),
                "create" => rest
                    .map(|n| Command::Branch(BranchAction::Create(unquote(n))))
                    .ok_or_else(|| ".branch create needs a branch name".to_string()),
                "switch" => rest
                    .map(|n| Command::Branch(BranchAction::Switch(unquote(n))))
                    .ok_or_else(|| ".branch switch needs a branch name".to_string()),
                "delete" => rest
                    .map(|n| Command::Branch(BranchAction::Delete(unquote(n))))
                    .ok_or_else(|| ".branch delete needs a branch name".to_string()),
                _ => Err(
                    ".branch action must be one of: create NAME, list, switch NAME, delete NAME"
                        .to_string(),
                ),
            };
        }
        ".diff" => {
            let arg =
                argument.ok_or_else(|| ".diff needs two branch names: .diff A B".to_string())?;
            let mut parts = arg.split_whitespace();
            let a = parts.next();
            let b = parts.next();
            if parts.next().is_some() {
                return Err(".diff takes exactly two branch names: .diff A B".to_string());
            }
            return match (a, b) {
                (Some(from), Some(to)) => Ok(Command::Diff(unquote(from), unquote(to))),
                _ => Err(".diff needs two branch names: .diff A B".to_string()),
            };
        }
        ".checkpoint" => Command::Checkpoint,
        ".help" => Command::Help,
        ".quit" | ".exit" => Command::Quit,
        ".tables" => Command::Tables,
        ".indexes" => return Ok(Command::Indexes(argument)),
        ".schema" => return Ok(Command::Schema(argument)),
        ".preview" => {
            return match argument {
                Some(sql) if !sql.is_empty() => Ok(Command::Preview(sql)),
                _ => Err(".preview needs a SQL statement".to_string()),
            };
        }
        ".restore" => {
            let arg = argument.ok_or_else(|| {
                ".restore needs an action: save NAME | list | undo NAME | delete NAME".to_string()
            })?;
            let mut parts = arg.split_whitespace();
            let sub = parts.next().unwrap_or("");
            let rest = parts.next();
            if parts.next().is_some() {
                return Err(format!(".restore {} takes at most one name", sub));
            }
            return match sub.to_ascii_lowercase().as_str() {
                "list" if rest.is_none() => Ok(Command::Restore(RestoreAction::List)),
                "list" => Err(".restore list takes no argument".to_string()),
                "save" => rest
                    .map(|n| Command::Restore(RestoreAction::Save(unquote(n))))
                    .ok_or_else(|| ".restore save needs a restore point name".to_string()),
                "undo" => rest
                    .map(|n| Command::Restore(RestoreAction::Undo(unquote(n))))
                    .ok_or_else(|| ".restore undo needs a restore point name".to_string()),
                "delete" => rest
                    .map(|n| Command::Restore(RestoreAction::Delete(unquote(n))))
                    .ok_or_else(|| ".restore delete needs a restore point name".to_string()),
                _ => Err(
                    ".restore action must be one of: save NAME, list, undo NAME, delete NAME"
                        .to_string(),
                ),
            };
        }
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
