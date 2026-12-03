//! A shell for FerrousDB databases, in the spirit of the one of SQLite.

mod args;
mod commands;
mod output;
mod shell;
mod statement;

use std::{env, io, path::Path, process::ExitCode, thread};

use args::Invocation;
use ferrous_db::{Connection, Database, FerrousDBError};
use output::{error_line, Output};
use shell::{Flow, Shell};

/// Stack of the thread statements run on, enough for `MAX_OPERATORS` levels of
/// recursion. Only the part that gets used takes up memory.
const STACK_SIZE: usize = 512 << 20;

fn main() -> ExitCode {
    let invocation = match args::parse(env::args_os().skip(1)) {
        Ok(invocation) => invocation,
        Err(message) => {
            error_line(&format!("Error: {}\nTry 'ferrousdb --help'.", message));
            return ExitCode::from(2);
        }
    };
    match invocation {
        Invocation::Help => print(args::USAGE),
        Invocation::Version => print(&format!("ferrousdb {}\n", env!("CARGO_PKG_VERSION"))),
        Invocation::Run { database, commands } => thread::scope(|scope| {
            let run = || run(&database, &commands);
            let thread = thread::Builder::new()
                .name("repl".to_string())
                .stack_size(STACK_SIZE)
                .spawn_scoped(scope, run);
            match thread {
                // 101 is the status of a panic on the main thread.
                Ok(thread) => thread.join().unwrap_or(ExitCode::from(101)),
                // Not enough address space: the usual stack has to do.
                Err(_) => run(),
            }
        }),
    }
}

fn run(database: &Path, commands: &[String]) -> ExitCode {
    let result = open(database)
        .map_err(|err| err.to_string())
        .and_then(|db| {
            match commands {
                [] => run_session(db, database),
                _ => run_commands(db, commands),
            }
            .map_err(|err| err.to_string())
        });
    match result {
        Ok(status) => status,
        Err(message) => {
            error_line(&format!("Error: {}", message));
            ExitCode::FAILURE
        }
    }
}

/// Opens the database, which may not exist yet.
fn open(database: &Path) -> Result<Connection, FerrousDBError> {
    // Said now rather than by the first change, when the work is done.
    let directory = database.parent().unwrap_or(Path::new(""));
    if !directory.as_os_str().is_empty() && !directory.is_dir() {
        return Err(FerrousDBError::IoError(io::Error::new(
            io::ErrorKind::NotFound,
            format!("'{}' is not a directory", directory.display()),
        )));
    }
    Ok(Database::open(database)?.connect())
}

/// Runs the standard input. Errors in statements are part of the session and
/// do not make it fail.
fn run_session(db: Connection, database: &Path) -> io::Result<ExitCode> {
    let greeting = format!(
        "FerrousDB {}, using '{}'. Type .help for help, .quit to leave.\n",
        env!("CARGO_PKG_VERSION"),
        database.display()
    );
    let mut shell = Shell::new(db);
    let result = shell.run_stdin(&greeting);
    shell.finish()?;
    result.map(|()| ExitCode::SUCCESS)
}

fn run_commands(db: Connection, commands: &[String]) -> io::Result<ExitCode> {
    let mut shell = Shell::strict(db);
    for command in commands {
        if shell.run_text(command)? == Flow::Quit {
            break;
        }
    }
    shell.finish()?;
    Ok(match shell.failed() {
        true => ExitCode::FAILURE,
        false => ExitCode::SUCCESS,
    })
}

fn print(text: &str) -> ExitCode {
    match Output::default().print(text) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error_line(&format!("Error: {}", err));
            ExitCode::FAILURE
        }
    }
}
