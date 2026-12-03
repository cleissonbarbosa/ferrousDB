//! The command line of the `ferrousdb` binary.

use std::{ffi::OsString, path::PathBuf};

/// File the REPL keeps its database in when none is named, relative to the
/// current directory.
pub const DEFAULT_DATABASE: &str = "data.ferrous";

pub const USAGE: &str = "\
Usage: ferrousdb [OPTIONS] [DATABASE]

Runs SQL statements on a FerrousDB database. Without --command, they are read
from the standard input.

Arguments:
  [DATABASE]           Database file, created by the first change
                       [default: data.ferrous]

Options:
  -c, --command <SQL>  Run SQL (or a command such as .tables) and exit. The
                       exit status is 1 if a statement fails. May be repeated
  -h, --help           Print this help
  -V, --version        Print the version
";

#[derive(Debug)]
pub enum Invocation {
    Help,
    Version,
    Run {
        database: PathBuf,
        /// Texts given to `--command`. Empty means reading the standard input.
        commands: Vec<String>,
    },
}

/// Reads the arguments that follow the program name. The error is the message
/// to show the user.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Invocation, String> {
    let mut args = args.into_iter();
    let mut database: Option<PathBuf> = None;
    let mut commands = Vec::new();
    let mut options_ended = false;

    while let Some(arg) = args.next() {
        // A path does not have to be valid text, so only options are read as
        // such.
        let text = arg.to_string_lossy().into_owned();
        if options_ended || !text.starts_with('-') {
            if text.is_empty() {
                return Err("the database path is empty".to_string());
            }
            if let Some(first) = &database {
                return Err(format!(
                    "unexpected argument '{}': the database is already '{}'",
                    text,
                    first.display()
                ));
            }
            database = Some(PathBuf::from(arg));
            continue;
        }
        match text.as_str() {
            "--" => options_ended = true,
            "-h" | "--help" => return Ok(Invocation::Help),
            "-V" | "--version" => return Ok(Invocation::Version),
            "-c" | "--command" => {
                let sql = args
                    .next()
                    .ok_or_else(|| format!("'{}' needs the SQL to run", text))?;
                commands.push(command_text(sql)?);
            }
            _ => match text.strip_prefix("--command=") {
                // Not `text`, where bytes that are not UTF-8 were replaced.
                Some(_) => {
                    let sql = command_text(arg)?;
                    commands.push(sql["--command=".len()..].to_string());
                }
                None => return Err(format!("unknown argument '{}'", text)),
            },
        }
    }

    Ok(Invocation::Run {
        database: database.unwrap_or_else(|| PathBuf::from(DEFAULT_DATABASE)),
        commands,
    })
}

fn command_text(sql: OsString) -> Result<String, String> {
    sql.into_string()
        .map_err(|_| "the SQL to run is not valid UTF-8".to_string())
}
