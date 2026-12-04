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
            pgwire,
            from_sqlite,
            limits,
        } => thread::scope(|scope| {
            let run = || {
                if mcp {
                    run_mcp(&database, read_only, limits.clone())
                } else if let Some(addr) = pgwire.as_deref() {
                    run_pgwire(&database, addr, read_only, limits.clone())
                } else {
                    run(
                        &database,
                        &commands,
                        json,
                        read_only,
                        from_sqlite.as_deref(),
                        limits.clone(),
                    )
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

fn run_pgwire(database: &Path, addr: &str, read_only: bool, limits: ExecutionLimits) -> ExitCode {
    let db = match open_database(database, read_only) {
        Ok(db) => db,
        Err(err) => {
            error_line(&format!("Error: {}", err));
            return ExitCode::FAILURE;
        }
    };
    let db_name = database
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("ferrousdb")
        .to_string();
    let cfg = ferrous_pgwire::PgWireConfig {
        limits,
        database_name: db_name,
        enable_audit: !read_only,
    };
    let server = match ferrous_pgwire::PgWireServer::bind(db, addr, cfg) {
        Ok(s) => s,
        Err(err) => {
            error_line(&format!("Error: failed to bind pgwire on {addr}: {err}"));
            return ExitCode::FAILURE;
        }
    };
    if let Ok(bound) = server.local_addr() {
        eprintln!(
            "FerrousDB pgwire listening on {bound} ({})",
            database.display()
        );
    }
    match server.serve() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error_line(&format!("Error: {err}"));
            ExitCode::FAILURE
        }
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
    from_sqlite: Option<&Path>,
    limits: ExecutionLimits,
) -> ExitCode {
    let mut db = match open(database, read_only, limits) {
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
    if let Some(sqlite_path) = from_sqlite {
        match db.import_sqlite_file(sqlite_path) {
            Ok(report) => {
                if json_mode {
                    let line = json!({
                        "ok": true,
                        "kind": "command",
                        "command": "--from-sqlite",
                        "report": report,
                    })
                    .to_string();
                    let _ = Output::default().line(&line);
                } else {
                    let _ = Output::default().line(&format!(
                        "Imported SQLite '{}': {} table(s), {} row(s) copied ({} failed), {} index(es), {} view(s), {} trigger(s)",
                        sqlite_path.display(),
                        report.tables_created,
                        report.rows_copied,
                        report.rows_failed,
                        report.indexes_created,
                        report.views_created,
                        report.triggers_created,
                    ));
                    for w in &report.warnings {
                        let _ = Output::default().line(&format!("  Warning: {w}"));
                    }
                }
                if commands.is_empty() {
                    return ExitCode::SUCCESS;
                }
            }
            Err(err) => {
                let diag = db.diagnose(&err, None);
                if json_mode {
                    let line = json!({ "ok": false, "kind": "error", "error": diag }).to_string();
                    let _ = Output::default().line(&line);
                } else {
                    error_line(&format!("Error: {}", diag.message));
                    if let Some(hint) = &diag.hint {
                        error_line(&format!("Hint: {}", hint));
                    }
                }
                return ExitCode::FAILURE;
            }
        }
    }
    if !read_only {
        db.enable_audit("cli", 50);
    }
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

fn open_database(database: &Path, read_only: bool) -> Result<Database, FerrousDBError> {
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
    Database::open_with(database, options)
}

/// Opens the database, which may not exist yet (unless `read_only` is set).
fn open(
    database: &Path,
    read_only: bool,
    limits: ExecutionLimits,
) -> Result<Connection, FerrousDBError> {
    Ok(open_database(database, read_only)?.connect_with_limits(limits))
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
