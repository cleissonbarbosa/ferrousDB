//! A shell for FerrousDB databases, in the spirit of the one of SQLite.

mod args;
mod commands;
mod output;
mod shell;
mod statement;

use std::{env, io, path::Path, process::ExitCode, thread};

use args::Invocation;
use ferrous_db::{
    Connection, Database, Diagnostic, ErrorCode, ExecutionLimits, FerrousDBError, OpenOptions,
};
use output::{error_line, Output};
use serde_json::json;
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
        Invocation::McpConfig {
            client,
            database,
            read_only,
        } => print(&args::mcp_config_snippet(&client, &database, read_only)),
        Invocation::Run {
            database,
            commands,
            json,
            read_only,
            mcp,
            limits,
        } => thread::scope(|scope| {
            let run = || {
                if mcp {
                    run_mcp(&database, read_only, limits.clone())
                } else {
                    run(&database, &commands, json, read_only, limits.clone())
                }
            };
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

fn run_mcp(database: &Path, read_only: bool, limits: ExecutionLimits) -> ExitCode {
    let conn = match open(database, read_only, limits) {
        Ok(conn) => conn,
        Err(err) => {
            error_line(&format!("Error: {}", err));
            return ExitCode::FAILURE;
        }
    };
    let mut server = ferrous_mcp::McpServer::new(conn, Some(database.to_path_buf()), read_only);
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    match server.serve_stdio(&mut reader, &mut writer) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error_line(&format!("Error: {}", err));
            ExitCode::FAILURE
        }
    }
}

fn run(
    database: &Path,
    commands: &[String],
    json_mode: bool,
    read_only: bool,
    limits: ExecutionLimits,
) -> ExitCode {
    let db = match open(database, read_only, limits) {
        Ok(db) => db,
        Err(err) => {
            if json_mode {
                let diag = Diagnostic::from_error(&err, None, None);
                let line = json!({ "ok": false, "kind": "error", "error": diag }).to_string();
                let _ = Output::default().line(&line);
            } else {
                error_line(&format!("Error: {}", err));
                if let Some(hint) = Diagnostic::from_error(&err, None, None).hint {
                    error_line(&format!("Hint: {}", hint));
                }
            }
            return ExitCode::FAILURE;
        }
    };
    let result = match commands {
        [] => run_session(db, database, json_mode),
        _ => run_commands(db, commands, json_mode),
    };
    match result {
        Ok(status) => status,
        Err(err) => {
            if json_mode {
                let diag = Diagnostic::plain(ErrorCode::Io, "IoError", err.to_string(), None);
                let line = json!({ "ok": false, "kind": "error", "error": diag }).to_string();
                let _ = Output::default().line(&line);
            } else {
                error_line(&format!("Error: {}", err));
            }
            ExitCode::FAILURE
        }
    }
}

/// Opens the database, which may not exist yet (unless `read_only` is set).
fn open(
    database: &Path,
    read_only: bool,
    limits: ExecutionLimits,
) -> Result<Connection, FerrousDBError> {
    // Said now rather than by the first change, when the work is done.
    let directory = database.parent().unwrap_or(Path::new(""));
    if !directory.as_os_str().is_empty() && !directory.is_dir() {
        return Err(FerrousDBError::IoError(io::Error::new(
            io::ErrorKind::NotFound,
            format!("'{}' is not a directory", directory.display()),
        )));
    }
    let options = OpenOptions {
        read_only,
        ..OpenOptions::default()
    };
    Ok(Database::open_with(database, options)?.connect_with_limits(limits))
}

/// Runs the standard input. Errors in statements are part of the session and
/// do not make it fail.
fn run_session(db: Connection, database: &Path, json_mode: bool) -> io::Result<ExitCode> {
    let greeting = format!(
        "FerrousDB {}, using '{}'. Type .help for help, .quit to leave.\n",
        env!("CARGO_PKG_VERSION"),
        database.display()
    );
    let mut shell = Shell::new(db).with_json(json_mode);
    let result = shell.run_stdin(&greeting);
    shell.finish()?;
    result.map(|()| ExitCode::SUCCESS)
}

fn run_commands(db: Connection, commands: &[String], json_mode: bool) -> io::Result<ExitCode> {
    let mut shell = Shell::strict(db).with_json(json_mode);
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
