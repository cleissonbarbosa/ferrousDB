//! The command line of the `ferrousdb` binary.

use std::{ffi::OsString, path::PathBuf};

use ferrous_db::ExecutionLimits;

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
      --json           Emit one JSON object per statement or command on stdout
      --read-only      Open the database read-only (mutations fail with ReadOnly)
      --mcp            Run an MCP (Model Context Protocol) server over stdio
      --pgwire <ADDR>  Serve PostgreSQL wire protocol v3 on ADDR (e.g. 127.0.0.1:5432)
      --mcp-config <CLIENT>
                       Print MCP setup snippet for claude, codex, cursor, gemini,
                       or all (never edits external files) and exit
      --from-sqlite <FILE>
                       Import tables, rows, indexes, views, and triggers from a
                       SQLite 3 file into DATABASE before running (or exit)
      --no-write       Refuse INSERT, UPDATE, and DELETE statements
      --no-schema      Refuse CREATE, ALTER, and DROP statements
      --require-where  Refuse UPDATE and DELETE without a WHERE clause
      --no-drop        Refuse DROP TABLE, DROP INDEX, DROP VIEW, DROP TRIGGER
      --max-rows <N>   Cap total rows changed by one statement (rolls back if exceeded)
      --timeout <MS>   Stop a statement that runs for longer than MS milliseconds
                       (it fails and changes nothing)
  -h, --help           Print this help
  -V, --version        Print the version

Exit statuses:
  0  Success
  1  Statement, command, database, or I/O error
  2  Invalid command-line arguments
";

#[derive(Debug)]
pub enum Invocation {
    Help,
    Version,
    McpConfig {
        client: String,
        database: PathBuf,
        read_only: bool,
        limits: ExecutionLimits,
    },
    Run {
        database: PathBuf,
        /// Texts given to `--command`. Empty means reading the standard input.
        commands: Vec<String>,
        json: bool,
        read_only: bool,
        mcp: bool,
        pgwire: Option<String>,
        from_sqlite: Option<PathBuf>,
        limits: ExecutionLimits,
    },
}

/// Reads the arguments that follow the program name. The error is the message
/// to show the user.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Invocation, String> {
    let mut args = args.into_iter();
    let mut database: Option<PathBuf> = None;
    let mut commands = Vec::new();
    let mut json = false;
    let mut read_only = false;
    let mut mcp = false;
    let mut pgwire: Option<String> = None;
    let mut mcp_config: Option<String> = None;
    let mut from_sqlite: Option<PathBuf> = None;
    let mut limits = ExecutionLimits::default();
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
            "--json" => json = true,
            "--read-only" => read_only = true,
            "--mcp" => mcp = true,
            "--pgwire" => {
                let raw = args.next().ok_or_else(|| {
                    "'--pgwire' needs a listen address (e.g. 127.0.0.1:5432)".to_string()
                })?;
                let addr = raw
                    .into_string()
                    .map_err(|_| "'--pgwire' address must be valid UTF-8".to_string())?;
                pgwire = Some(addr);
            }
            "--from-sqlite" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "'--from-sqlite' needs a SQLite file path".to_string())?;
                from_sqlite = Some(PathBuf::from(raw));
            }
            "--mcp-config" => {
                let raw = args.next().ok_or_else(|| {
                    "'--mcp-config' needs a client name: claude, codex, cursor, gemini, or all"
                        .to_string()
                })?;
                let client = raw
                    .into_string()
                    .map_err(|_| "'--mcp-config' must be valid UTF-8".to_string())?
                    .to_ascii_lowercase();
                validate_mcp_client(&client)?;
                mcp_config = Some(client);
            }
            "--no-write" => limits.allow_write = false,
            "--no-schema" => limits.allow_schema = false,
            "--require-where" => limits.allow_unfiltered_write = false,
            "--no-drop" => limits.allow_drop = false,
            "--max-rows" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "'--max-rows' needs a non-negative integer".to_string())?;
                let val = raw
                    .into_string()
                    .map_err(|_| "'--max-rows' must be valid UTF-8".to_string())?
                    .parse::<usize>()
                    .map_err(|_| "'--max-rows' needs a non-negative integer".to_string())?;
                limits.max_rows_affected = Some(val);
            }
            "--timeout" => {
                let raw = args.next().ok_or(TIMEOUT_NEEDS)?;
                limits.timeout_ms = Some(timeout(&raw.to_string_lossy())?);
            }
            "-c" | "--command" => {
                let sql = args
                    .next()
                    .ok_or_else(|| format!("'{}' needs the SQL to run", text))?;
                commands.push(command_text(sql)?);
            }
            _ => {
                if let Some(rest) = text.strip_prefix("--pgwire=") {
                    if rest.is_empty() {
                        return Err(
                            "'--pgwire' needs a listen address (e.g. 127.0.0.1:5432)".to_string()
                        );
                    }
                    pgwire = Some(rest.to_string());
                } else if let Some(rest) = text.strip_prefix("--from-sqlite=") {
                    if rest.is_empty() {
                        return Err("'--from-sqlite' needs a SQLite file path".to_string());
                    }
                    from_sqlite = Some(PathBuf::from(rest));
                } else if let Some(rest) = text.strip_prefix("--mcp-config=") {
                    let client = rest.to_ascii_lowercase();
                    validate_mcp_client(&client)?;
                    mcp_config = Some(client);
                } else if let Some(rest) = text.strip_prefix("--max-rows=") {
                    let val = rest
                        .parse::<usize>()
                        .map_err(|_| "'--max-rows' needs a non-negative integer".to_string())?;
                    limits.max_rows_affected = Some(val);
                } else if let Some(rest) = text.strip_prefix("--timeout=") {
                    limits.timeout_ms = Some(timeout(rest)?);
                } else if text.starts_with("--command=") {
                    // Not `text`, where bytes that are not UTF-8 were replaced.
                    let sql = command_text(arg)?;
                    commands.push(sql["--command=".len()..].to_string());
                } else {
                    return Err(format!("unknown argument '{}'", text));
                }
            }
        }
    }

    if let Some(client) = mcp_config {
        return Ok(Invocation::McpConfig {
            client,
            database: database.unwrap_or_else(|| PathBuf::from(DEFAULT_DATABASE)),
            read_only,
            limits,
        });
    }

    if mcp && !commands.is_empty() {
        return Err("--mcp cannot be combined with --command".to_string());
    }

    Ok(Invocation::Run {
        database: database.unwrap_or_else(|| PathBuf::from(DEFAULT_DATABASE)),
        commands,
        json,
        read_only,
        mcp,
        pgwire,
        from_sqlite,
        limits,
    })
}

const TIMEOUT_NEEDS: &str = "'--timeout' needs a number of milliseconds above 0";

/// The milliseconds that `--timeout` says. With 0 no statement would run, and
/// without the option there is no limit.
fn timeout(text: &str) -> Result<u64, String> {
    match text.parse() {
        Ok(ms) if ms > 0 => Ok(ms),
        _ => Err(TIMEOUT_NEEDS.to_string()),
    }
}

/// The options that say `limits`, as they are read here.
fn limit_options(limits: &ExecutionLimits) -> Vec<String> {
    let ExecutionLimits {
        // No option refuses what only reads.
        allow_read: _,
        allow_write,
        allow_schema,
        allow_unfiltered_write,
        allow_drop,
        max_rows_affected,
        timeout_ms,
    } = limits;
    let refused = [
        (allow_write, "--no-write"),
        (allow_schema, "--no-schema"),
        (allow_unfiltered_write, "--require-where"),
        (allow_drop, "--no-drop"),
    ];
    let refused = refused.into_iter().filter(|(allowed, _)| !**allowed);
    let mut options: Vec<String> = refused.map(|(_, option)| option.to_string()).collect();
    options.extend(max_rows_affected.map(|most| format!("--max-rows={most}")));
    options.extend(timeout_ms.map(|most| format!("--timeout={most}")));
    options
}

fn validate_mcp_client(client: &str) -> Result<(), String> {
    match client {
        "claude" | "codex" | "cursor" | "gemini" | "all" => Ok(()),
        other => Err(format!(
            "unknown --mcp-config client '{}': use claude, codex, cursor, gemini, or all",
            other
        )),
    }
}

/// Renders copy-pasteable MCP registration snippets for AI coding clients
/// without modifying any external configuration files.
pub fn mcp_config_snippet(
    client: &str,
    database: &std::path::Path,
    read_only: bool,
    limits: &ExecutionLimits,
) -> String {
    let db = database.display();
    let mut options = limit_options(limits);
    if read_only {
        options.insert(0, "--read-only".to_string());
    }
    let in_shell: String = options.iter().map(|option| format!(" {option}")).collect();
    let in_list: String = options
        .iter()
        .map(|option| format!(", \"{option}\""))
        .collect();
    let claude =
        format!("# Claude Code\nclaude mcp add ferrousdb -- ferrousdb --mcp{in_shell} {db}\n");
    let codex = format!(
        "# Codex (~/.codex/config.toml)\n[mcp_servers.ferrousdb]\ncommand = \"ferrousdb\"\nargs = [\"--mcp\"{in_list}, \"{db}\"]\n"
    );
    let cursor = format!(
        "# Cursor (.cursor/mcp.json)\n{{\n  \"mcpServers\": {{\n    \"ferrousdb\": {{\n      \"command\": \"ferrousdb\",\n      \"args\": [\"--mcp\"{in_list}, \"{db}\"]\n    }}\n  }}\n}}\n"
    );
    let gemini = format!(
        "# Gemini CLI (~/.gemini/settings.json)\n{{\n  \"mcpServers\": {{\n    \"ferrousdb\": {{\n      \"command\": \"ferrousdb\",\n      \"args\": [\"--mcp\"{in_list}, \"{db}\"]\n    }}\n  }}\n}}\n"
    );
    match client {
        "claude" => claude,
        "codex" => codex,
        "cursor" => cursor,
        "gemini" => gemini,
        _ => format!("{claude}\n{codex}\n{cursor}\n{gemini}"),
    }
}

fn command_text(sql: OsString) -> Result<String, String> {
    sql.into_string()
        .map_err(|_| "the SQL to run is not valid UTF-8".to_string())
}
