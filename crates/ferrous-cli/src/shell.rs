//! Reading statements and commands and running them.

use std::{
    fs::File,
    io::{self, BufRead, BufReader, IsTerminal, Read},
    mem,
    ops::RangeInclusive,
};

use ferrous_db::{Connection, DataType, Diagnostic, ErrorCode, Output as QueryOutput, ResultSet};
use serde_json::{json, Value};

use crate::{
    commands::{self, Command},
    interrupt,
    output::{error_line, shorten, Output},
    statement::{self, Nesting, Readiness, Span, MAX_OPERATORS},
};

/// Most text kept for one statement. Tokenizing takes many times the memory
/// of the text, so without a limit an endless line would exhaust it.
const MAX_STATEMENT_MIB: usize = 16;

/// How deep files may `.read` one another.
const MAX_READ_DEPTH: usize = 16;

/// Whether to go on after a line.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Flow {
    Continue,
    Quit,
}

/// How a statement may end without a `;`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    /// Typed or piped lines, where a line that is a whole statement runs at
    /// once and a blank line ends a longer one.
    Lines { interactive: bool },
    /// A file or `--command`, whose text is all there: nothing is run before
    /// it is certain that the next line does not go on with it.
    Script,
}

/// What is known of the text waiting for more lines.
#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    Empty,
    /// Inside a quoted text or a comment.
    Quoted,
    /// Inside the body of a trigger.
    Body,
    Parenthesized,
    Unfinished,
    /// Whole, but the next line may go on with it.
    Held,
    /// Refused whatever follows, and only kept until it ends.
    Refused,
}

/// One input and the statement being read from it.
struct Source {
    mode: Mode,
    /// Name of the file, to say where an error is.
    file: Option<String>,
    /// Number of the line read last, from 1.
    line: usize,
    state: State,
    text: String,
    /// The part of `text` that is the waiting statement.
    span: Span,
    /// Number of the line `text` starts on.
    text_line: usize,
    /// Whether bytes that are not UTF-8 were replaced in `text`.
    lossy: bool,
}

impl Source {
    fn new(mode: Mode, file: Option<String>) -> Self {
        Source {
            mode,
            file,
            line: 0,
            state: State::Empty,
            text: String::new(),
            span: Span {
                range: 0..0,
                lines_before: 0,
                tokens: 0,
                operators: 0,
            },
            text_line: 0,
            lossy: false,
        }
    }

    fn is_interactive(&self) -> bool {
        self.mode == Mode::Lines { interactive: true }
    }

    fn push(&mut self, line: &str, lossy: bool) {
        if self.text.is_empty() {
            self.text_line = self.line;
        } else {
            self.text.push('\n');
        }
        self.text.push_str(line);
        self.lossy |= lossy;
    }

    fn clear(&mut self) {
        self.state = State::Empty;
        self.text.clear();
        self.lossy = false;
    }

    /// Whether the last line so far is blank.
    fn is_left_blank(&self) -> bool {
        let last = self.text.rsplit('\n').next();
        last.is_some_and(|line| line.trim().is_empty())
    }

    /// Whether `line` cannot be part of the waiting statement.
    fn is_ended_by(&self, line: &str) -> bool {
        let next = || statement::starting_word(line);
        match self.state {
            State::Held => commands::is_command(line) || next().is_some(),
            State::Unfinished if self.mode != Mode::Script => {
                commands::is_command(line)
                    || next().is_some_and(|word| !statement::goes_on_with(&self.text, line, word))
            }
            State::Parenthesized if self.mode != Mode::Script && self.is_left_blank() => {
                commands::is_command(line) || statement::leaves_brackets_open(&self.text, line)
            }
            _ => false,
        }
    }
}

pub struct Shell {
    db: Connection,
    out: Output,
    /// Whether the first error ends the session and errors go to the standard
    /// error.
    strict: bool,
    /// Emit one compact JSON line per statement, command, or error on stdout.
    json: bool,
    failed: bool,
    read_depth: usize,
}

impl Shell {
    /// A shell for a session: errors are part of its output.
    pub fn new(db: Connection) -> Self {
        Shell {
            db,
            out: Output::default(),
            strict: false,
            json: false,
            failed: false,
            read_depth: 0,
        }
    }

    /// A shell for `--command`, which stops at the first error.
    pub fn strict(db: Connection) -> Self {
        Shell {
            strict: true,
            ..Shell::new(db)
        }
    }

    /// Enables or disables `--json` NDJSON output mode.
    pub fn with_json(mut self, json: bool) -> Self {
        self.json = json;
        self
    }

    /// Whether any statement or command failed.
    pub fn failed(&self) -> bool {
        self.failed
    }

    /// Ends the session. A transaction left open is rolled back, which is said
    /// because its changes were seen but are not kept.
    pub fn finish(&mut self) -> io::Result<()> {
        if self.db.rollback().is_err() {
            return Ok(());
        }
        let message = "the transaction was not committed, so it was rolled back";
        if self.json {
            if self.strict {
                self.failed = true;
                let diag =
                    Diagnostic::plain(ErrorCode::Internal, "UncommittedTransaction", message, None);
                return self
                    .out
                    .line(&json!({ "ok": false, "kind": "error", "error": diag }).to_string());
            }
            return self
                .out
                .line(&json!({ "ok": true, "kind": "warning", "message": message }).to_string());
        }
        if self.strict {
            self.failed = true;
            error_line(&format!("Error: {}", message));
            return Ok(());
        }
        self.out.line(&format!("Warning: {}", message))
    }

    /// Runs the standard input until `exit` or its end.
    pub fn run_stdin(&mut self, greeting: &str) -> io::Result<()> {
        let stdin = io::stdin();
        let interactive = !self.json && stdin.is_terminal();
        if interactive {
            self.out.print(greeting)?;
            interrupt::listen(self.db.interrupt_handle());
        }
        let mut source = Source::new(Mode::Lines { interactive }, None);
        self.run(&mut stdin.lock(), &mut source)?;
        Ok(())
    }

    /// Runs the text given to `--command`.
    pub fn run_text(&mut self, text: &str) -> io::Result<Flow> {
        self.run(&mut text.as_bytes(), &mut Source::new(Mode::Script, None))
    }

    fn run(&mut self, reader: &mut impl BufRead, source: &mut Source) -> io::Result<Flow> {
        let mut bytes = Vec::new();
        loop {
            if source.is_interactive() {
                self.out.print(match source.state {
                    State::Empty => "sql> ",
                    _ => "...> ",
                })?;
                // Nobody would see the result of what is typed from here on.
                if self.out.is_closed() {
                    return Ok(Flow::Quit);
                }
            }

            bytes.clear();
            let room = (MAX_STATEMENT_MIB << 20).saturating_sub(source.text.len());
            reader
                .by_ref()
                .take(room as u64 + 1)
                .read_until(b'\n', &mut bytes)?;
            if bytes.len() > room {
                // Where the statement ends is unknown, so reading on could
                // run part of a quoted text as a statement.
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "line {}: a statement is longer than {} MiB; nothing from it on was run",
                        source.line + 1,
                        MAX_STATEMENT_MIB
                    ),
                ));
            }

            // A line without its end is the last one (Ctrl-D or a closed pipe).
            let ended = bytes.last() != Some(&b'\n');
            if ended && source.is_interactive() {
                self.out.print("\n")?;
            }
            if !bytes.is_empty() {
                source.line += 1;
                let flow = match source.is_interactive() {
                    true => interrupt::while_running(|| self.feed(source, &bytes)),
                    false => self.feed(source, &bytes),
                };
                if flow? == Flow::Quit {
                    return Ok(Flow::Quit);
                }
                // A file that is read ends where it was stopped.
                if interrupt::was_asked() && !source.is_interactive() {
                    return Ok(Flow::Continue);
                }
            }
            if ended {
                return self.run_waiting(source);
            }
        }
    }

    /// Takes one line from `source`, with its line break if it has one.
    fn feed(&mut self, source: &mut Source, bytes: &[u8]) -> io::Result<Flow> {
        let line = String::from_utf8_lossy(bytes);
        let lossy = std::str::from_utf8(bytes).is_err();
        // A carriage return stays: it may be part of a quoted text, and means
        // nothing outside of one.
        let mut line = line.strip_suffix('\n').unwrap_or(&line);
        if source.line == 1 {
            line = line.trim_start_matches('\u{feff}');
        }
        self.feed_line(source, line, lossy)
    }

    fn feed_line(&mut self, source: &mut Source, line: &str, lossy: bool) -> io::Result<Flow> {
        let blank = line.trim().is_empty();
        if source.state == State::Empty {
            if blank {
                return Ok(Flow::Continue);
            }
            if commands::is_command(line) {
                return match lossy {
                    true => self.report_line(source, "the command is not valid UTF-8"),
                    false => self.run_command(source, line),
                };
            }
        } else if source.state == State::Quoted {
            if blank && source.is_interactive() {
                self.out
                    .line("(inside a quoted text or a comment: close it, then end with ';')")?;
            }
            // Without one of these nothing can be closed, and scanning a long
            // text again for each of its lines would be slow.
            if !line.contains(['\'', '"', '`', '$', '/']) {
                source.push(line, lossy);
                return Ok(Flow::Continue);
            }
        } else if source.state == State::Body && blank {
            // If it ended the trigger, what is left of the body would be run.
            if source.is_interactive() {
                self.out
                    .line("(inside the body of a trigger: end it with 'END;')")?;
            }
        } else if source.state == State::Parenthesized && blank {
            // Long lists, such as the columns of a table, have blank lines.
            if source.is_interactive() {
                self.out
                    .line("(inside brackets: close them, then end with ';')")?;
            }
        } else if blank && source.mode != Mode::Script {
            return self.run_waiting(source);
        } else if source.is_ended_by(line) {
            return match self.run_waiting(source)? {
                Flow::Quit => Ok(Flow::Quit),
                Flow::Continue => self.feed_line(source, line, lossy),
            };
        }

        source.push(line, lossy);
        self.run_ended(source)
    }

    /// Runs the statements in the text of `source` that have ended and leaves
    /// the last one waiting if it has not.
    fn run_ended(&mut self, source: &mut Source) -> io::Result<Flow> {
        let text = mem::take(&mut source.text);
        let scan = statement::scan(&text);
        for span in &scan.ended {
            if self.run_statement(source, &text, span)? == Flow::Quit {
                source.clear();
                return Ok(Flow::Quit);
            }
            if interrupt::was_asked() {
                source.clear();
                return Ok(Flow::Continue);
            }
        }

        let rest = &text[scan.rest.range.clone()];
        if scan.rest.is_empty() {
            source.clear();
            return Ok(Flow::Continue);
        }
        if commands::is_quit_word(rest) {
            source.clear();
            return Ok(Flow::Quit);
        }

        let one_line = !rest.trim().contains('\n');
        let (state, run_now) = match scan.rest_nesting {
            Nesting::Quoted => (State::Quoted, false),
            Nesting::Body => (State::Body, false),
            Nesting::Parenthesized => (State::Parenthesized, false),
            Nesting::Closed if scan.rest.is_too_long() => (State::Refused, true),
            Nesting::Closed => match statement::readiness(rest) {
                Readiness::Unfinished => (State::Unfinished, false),
                Readiness::Complete => (State::Held, one_line),
                Readiness::CompleteUnlessNarrowed => (State::Held, false),
                Readiness::Refused => (State::Refused, true),
            },
        };
        if run_now && source.mode != Mode::Script {
            let flow = self.run_statement(source, &text, &scan.rest);
            source.clear();
            return flow;
        }

        let consumed = &text[..scan.rest.range.start];
        let lines_consumed = consumed.matches('\n').count();
        source.state = state;
        source.text_line += lines_consumed;
        source.span = Span {
            range: 0..rest.len(),
            lines_before: scan.rest.lines_before.saturating_sub(lines_consumed),
            ..scan.rest
        };
        source.text = rest.to_string();
        Ok(Flow::Continue)
    }

    /// Runs the waiting statement, if there is one, as it is.
    fn run_waiting(&mut self, source: &mut Source) -> io::Result<Flow> {
        if source.state == State::Empty {
            return Ok(Flow::Continue);
        }
        let text = mem::take(&mut source.text);
        // Lines may have been added since the statement was scanned.
        let span = Span {
            range: 0..text.len(),
            ..source.span.clone()
        };
        let flow = self.run_statement(source, &text, &span);
        source.clear();
        flow
    }

    fn run_statement(&mut self, source: &Source, text: &str, span: &Span) -> io::Result<Flow> {
        let statement = &text[span.range.clone()];
        if span.is_empty() {
            return Ok(Flow::Continue);
        }
        if commands::is_quit_word(statement) {
            return Ok(Flow::Quit);
        }
        if source.lossy && statement.contains(char::REPLACEMENT_CHARACTER) {
            let diag = Diagnostic::plain(
                ErrorCode::Syntax,
                "ParseError",
                "Parse error: the statement is not valid UTF-8",
                None,
            );
            return self.report_span(source, text, span, diag);
        }
        if span.is_too_long() {
            let diag = Diagnostic::plain(
                ErrorCode::Syntax,
                "ParseError",
                format!(
                    "Parse error: the statement has more than {} operators and keywords",
                    MAX_OPERATORS
                ),
                None,
            );
            return self.report_span(source, text, span, diag);
        }
        match self.db.execute(statement) {
            Ok(output) => {
                if self.json {
                    let line = json_for_output(&output).to_string();
                    self.out.line(&line)?;
                } else {
                    self.out.line(&output.to_string())?;
                }
                Ok(Flow::Continue)
            }
            Err(err) => {
                let diag = self.db.diagnose(&err, Some(statement));
                self.report_span(source, text, span, diag)
            }
        }
    }

    fn report_span(
        &mut self,
        source: &Source,
        text: &str,
        span: &Span,
        diag: Diagnostic,
    ) -> io::Result<Flow> {
        let first = source.text_line + span.lines_before;
        let read = text[..span.range.end].trim_end();
        let last = source.text_line + read.matches('\n').count();
        self.report_diag(source, first..=last, diag)
    }

    /// Reports an error of the statement or command in `lines` of `source`.
    fn report(
        &mut self,
        source: &Source,
        lines: RangeInclusive<usize>,
        message: &str,
    ) -> io::Result<Flow> {
        let diag = Diagnostic::plain(ErrorCode::Syntax, "CommandError", message, None);
        self.report_diag(source, lines, diag)
    }

    fn report_diag(
        &mut self,
        source: &Source,
        lines: RangeInclusive<usize>,
        diag: Diagnostic,
    ) -> io::Result<Flow> {
        self.failed = true;
        if self.json {
            let mut payload = json!({
                "ok": false,
                "kind": "error",
                "error": diag,
            });
            if let Some(file) = &source.file {
                let (first, last) = lines.into_inner();
                payload["file"] = json!(file);
                payload["lines"] = json!([first, last]);
            }
            self.out.line(&payload.to_string())?;
            return Ok(if self.strict {
                Flow::Quit
            } else {
                Flow::Continue
            });
        }
        let mut text = format!("Error: {}", shorten(&diag.message));
        if let Some(file) = &source.file {
            // All the lines, so that one swallowed by the statement before it
            // does not go unnoticed.
            let (first, last) = lines.into_inner();
            text.push_str(&match first < last {
                true => format!(" ({}, lines {} to {})", file, first, last),
                false => format!(" ({}, line {})", file, first),
            });
        }
        if self.strict {
            error_line(&text);
            if let Some(hint) = &diag.hint {
                error_line(&format!("Hint: {}", shorten(hint)));
            }
            return Ok(Flow::Quit);
        }
        self.out.line(&text)?;
        if let Some(hint) = &diag.hint {
            self.out.line(&format!("Hint: {}", shorten(hint)))?;
        }
        Ok(Flow::Continue)
    }

    /// Reports an error of the line read last.
    fn report_line(&mut self, source: &Source, message: &str) -> io::Result<Flow> {
        self.report(source, source.line..=source.line, message)
    }

    fn run_command(&mut self, source: &Source, line: &str) -> io::Result<Flow> {
        match commands::parse(line) {
            Ok(Command::Quit) => Ok(Flow::Quit),
            Ok(Command::Read(path)) => self.read_file(source, path),
            Ok(Command::ImportSqlite(path)) => {
                match self.db.import_sqlite_file(std::path::Path::new(path)) {
                    Ok(report) => {
                        if self.json {
                            let line = json!({
                                "ok": true,
                                "kind": "command",
                                "command": ".import-sqlite",
                                "report": report,
                            })
                            .to_string();
                            self.out.line(&line)?;
                        } else {
                            self.out.line(&format!(
                            "Imported SQLite '{}': {} table(s), {} row(s) copied ({} failed), {} index(es), {} view(s), {} trigger(s)",
                            path,
                            report.tables_created,
                            report.rows_copied,
                            report.rows_failed,
                            report.indexes_created,
                            report.views_created,
                            report.triggers_created,
                        ))?;
                            for w in &report.warnings {
                                self.out.line(&format!("  Warning: {w}"))?;
                            }
                        }
                        Ok(Flow::Continue)
                    }
                    Err(err) => {
                        let diag = self.db.diagnose(&err, None);
                        self.report_diag(source, source.line..=source.line, diag)
                    }
                }
            }
            Ok(Command::Analyze(table)) => {
                let sql = match table {
                    Some(name) => format!("ANALYZE {}", ferrous_db::sql_name(name)),
                    None => "ANALYZE".to_string(),
                };
                match self.db.execute(&sql) {
                    Ok(out) => {
                        if self.json {
                            let line = json!({
                                "ok": true,
                                "kind": "command",
                                "command": ".analyze",
                                "message": out.to_string(),
                            })
                            .to_string();
                            self.out.line(&line)?;
                        } else {
                            self.out.line(&out.to_string())?;
                        }
                        Ok(Flow::Continue)
                    }
                    Err(err) => {
                        let diag = self.db.diagnose(&err, Some(&sql));
                        self.report_diag(source, source.line..=source.line, diag)
                    }
                }
            }
            Ok(Command::Branch(action)) => {
                use commands::BranchAction;
                match action {
                    BranchAction::Create(name) => match self.db.branch_create(name) {
                        Ok(info) => {
                            if self.json {
                                let line = json!({
                                    "ok": true,
                                    "kind": "command",
                                    "command": ".branch",
                                    "action": "create",
                                    "branch": info,
                                })
                                .to_string();
                                self.out.line(&line)?;
                            } else {
                                self.out.line(&format!(
                                    "Branch '{}' created ({} bytes)",
                                    info.name, info.bytes
                                ))?;
                            }
                            Ok(Flow::Continue)
                        }
                        Err(err) => {
                            let diag = self.db.diagnose(&err, None);
                            self.report_diag(source, source.line..=source.line, diag)
                        }
                    },
                    BranchAction::List => match self.db.branch_list() {
                        Ok(list) => {
                            if self.json {
                                let line = json!({
                                    "ok": true,
                                    "kind": "command",
                                    "command": ".branch",
                                    "action": "list",
                                    "branches": list,
                                })
                                .to_string();
                                self.out.line(&line)?;
                            } else {
                                for info in list {
                                    let mark = if info.current { "* " } else { "  " };
                                    let commit = info
                                        .git_commit
                                        .as_deref()
                                        .map(|c| format!(" ({})", &c[..c.len().min(7)]))
                                        .unwrap_or_default();
                                    self.out.line(&format!("{mark}{}{commit}", info.name))?;
                                }
                            }
                            Ok(Flow::Continue)
                        }
                        Err(err) => {
                            let diag = self.db.diagnose(&err, None);
                            self.report_diag(source, source.line..=source.line, diag)
                        }
                    },
                    BranchAction::Switch(name) => match self.db.branch_switch(name) {
                        Ok(info) => {
                            if self.json {
                                let line = json!({
                                    "ok": true,
                                    "kind": "command",
                                    "command": ".branch",
                                    "action": "switch",
                                    "branch": info,
                                })
                                .to_string();
                                self.out.line(&line)?;
                            } else {
                                self.out
                                    .line(&format!("Switched to branch '{}'", info.name))?;
                            }
                            Ok(Flow::Continue)
                        }
                        Err(err) => {
                            let diag = self.db.diagnose(&err, None);
                            self.report_diag(source, source.line..=source.line, diag)
                        }
                    },
                    BranchAction::Merge {
                        name,
                        strategy,
                        preview,
                    } => match self.db.branch_merge(name, strategy, preview) {
                        Ok(report) => {
                            let conflict_fail = !report.applied && !report.preview;
                            if conflict_fail {
                                self.failed = true;
                            }
                            if self.json {
                                let line = json!({
                                    "ok": !conflict_fail,
                                    "kind": "command",
                                    "command": ".branch",
                                    "action": "merge",
                                    "merge": report,
                                })
                                .to_string();
                                self.out.line(&line)?;
                            } else {
                                let status = if report.preview {
                                    "preview"
                                } else if report.applied {
                                    "applied"
                                } else {
                                    "aborted (conflicts)"
                                };
                                self.out.line(&format!(
                                    "Merge '{}' -> '{}' [{}]: {} schema change(s), {} row change(s), {} conflict(s)",
                                    report.source,
                                    report.target,
                                    status,
                                    report.schema_changes.len(),
                                    report.row_changes.len(),
                                    report.conflicts.len(),
                                ))?;
                                for c in &report.conflicts {
                                    self.out
                                        .line(&format!("  CONFLICT [{}]: {}", c.kind, c.detail))?;
                                }
                            }
                            if conflict_fail && self.strict {
                                return Ok(Flow::Quit);
                            }
                            Ok(Flow::Continue)
                        }
                        Err(err) => {
                            let diag = self.db.diagnose(&err, None);
                            self.report_diag(source, source.line..=source.line, diag)
                        }
                    },
                    BranchAction::Delete(name) => match self.db.branch_delete(name) {
                        Ok(()) => {
                            if self.json {
                                let line = json!({
                                    "ok": true,
                                    "kind": "command",
                                    "command": ".branch",
                                    "action": "delete",
                                    "name": name,
                                })
                                .to_string();
                                self.out.line(&line)?;
                            } else {
                                self.out.line(&format!("Branch '{}' deleted", name))?;
                            }
                            Ok(Flow::Continue)
                        }
                        Err(err) => {
                            let diag = self.db.diagnose(&err, None);
                            self.report_diag(source, source.line..=source.line, diag)
                        }
                    },
                }
            }
            Ok(Command::Diff(from, to)) => match self.db.branch_diff(from, to) {
                Ok(diff) => {
                    if self.json {
                        let line = json!({
                            "ok": true,
                            "kind": "command",
                            "command": ".diff",
                            "diff": diff,
                        })
                        .to_string();
                        self.out.line(&line)?;
                    } else {
                        self.out.line(&format!(
                            "Diff {} -> {}: {} schema change(s), {} row change(s)",
                            diff.from,
                            diff.to,
                            diff.schema_changes.len(),
                            diff.row_changes.len()
                        ))?;
                        for ddl in &diff.schema_changes {
                            self.out.line(&format!("  DDL: {ddl}"))?;
                        }
                        for ch in &diff.row_changes {
                            self.out.line(&format!(
                                "  ROW: {}",
                                serde_json::to_string(ch).unwrap_or_default()
                            ))?;
                        }
                    }
                    Ok(Flow::Continue)
                }
                Err(err) => {
                    let diag = self.db.diagnose(&err, None);
                    self.report_diag(source, source.line..=source.line, diag)
                }
            },
            Ok(Command::Checkpoint) => {
                match self.db.checkpoint(ferrous_db::CheckpointMode::Truncate) {
                    Ok(stats) => {
                        if self.json {
                            let line = json!({
                                "ok": true,
                                "kind": "command",
                                "command": ".checkpoint",
                                "wal_frames": stats.wal_frames,
                                "checkpointed_frames": stats.checkpointed_frames,
                                "truncated": stats.truncated,
                            })
                            .to_string();
                            self.out.line(&line)?;
                        } else {
                            self.out.line(&format!(
                                "Checkpoint complete: {} frame(s) written, truncated={}",
                                stats.checkpointed_frames, stats.truncated
                            ))?;
                        }
                        Ok(Flow::Continue)
                    }
                    Err(err) => {
                        let diag = self.db.diagnose(&err, None);
                        self.report_diag(source, source.line..=source.line, diag)
                    }
                }
            }
            Ok(Command::Help) => {
                if self.json {
                    let line = json!({
                        "ok": true,
                        "kind": "command",
                        "command": ".help",
                        "text": commands::HELP,
                    })
                    .to_string();
                    self.out.line(&line)?;
                } else {
                    self.out.print(commands::HELP)?;
                }
                Ok(Flow::Continue)
            }
            Ok(Command::History(limit)) => {
                let cap = limit.unwrap_or(20);
                match self.db.audit_history(Some(cap)) {
                    Ok(entries) => {
                        if self.json {
                            let line = json!({
                                "ok": true,
                                "kind": "command",
                                "command": ".history",
                                "entries": entries,
                            })
                            .to_string();
                            self.out.line(&line)?;
                        } else if entries.is_empty() {
                            self.out.line("(no audit history)")?;
                        } else {
                            for e in entries {
                                let transaction = match e.transaction {
                                    Some(first) => format!(" tx=#{first}"),
                                    None => String::new(),
                                };
                                self.out.line(&format!(
                                    "#{} [{}] ({}) rows={}{} {}",
                                    e.id, e.status, e.actor, e.rows_affected, transaction, e.sql
                                ))?;
                            }
                        }
                        Ok(Flow::Continue)
                    }
                    Err(err) => {
                        let diag = self.db.diagnose(&err, None);
                        self.report_diag(source, source.line..=source.line, diag)
                    }
                }
            }
            Ok(Command::Undo(target)) => {
                use commands::UndoTarget;
                let res = match target {
                    UndoTarget::Steps(n) => self.db.undo_steps(n),
                    UndoTarget::StepId(id) => self.db.undo_to(id),
                };
                match res {
                    Ok(entry) => {
                        if self.json {
                            let line = json!({
                                "ok": true,
                                "kind": "command",
                                "command": ".undo",
                                "undone_step": entry,
                            })
                            .to_string();
                            self.out.line(&line)?;
                        } else {
                            self.out.line(&format!(
                                "Undid back to before step #{}: {}",
                                entry.id, entry.sql
                            ))?;
                        }
                        Ok(Flow::Continue)
                    }
                    Err(err) => {
                        let diag = self.db.diagnose(&err, None);
                        self.report_diag(source, source.line..=source.line, diag)
                    }
                }
            }
            Ok(Command::Tables) => {
                let text = commands::tables(&self.db);
                if self.json {
                    let items: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
                    let line = json!({
                        "ok": true,
                        "kind": "command",
                        "command": ".tables",
                        "tables": items,
                    })
                    .to_string();
                    self.out.line(&line)?;
                } else {
                    self.out.print(&text)?;
                }
                Ok(Flow::Continue)
            }
            Ok(Command::Schema(table)) => match commands::schema(&self.db, table) {
                Ok(text) => {
                    if self.json {
                        let line = json!({
                            "ok": true,
                            "kind": "command",
                            "command": ".schema",
                            "sql": text,
                        })
                        .to_string();
                        self.out.line(&line)?;
                    } else {
                        self.out.print(&text)?;
                    }
                    Ok(Flow::Continue)
                }
                Err(err) => {
                    let diag = self.db.diagnose(&err, None);
                    self.report_diag(source, source.line..=source.line, diag)
                }
            },
            Ok(Command::Indexes(table)) => match commands::indexes(&self.db, table) {
                Ok(text) => {
                    if self.json {
                        let items: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
                        let line = json!({
                            "ok": true,
                            "kind": "command",
                            "command": ".indexes",
                            "indexes": items,
                        })
                        .to_string();
                        self.out.line(&line)?;
                    } else {
                        self.out.print(&text)?;
                    }
                    Ok(Flow::Continue)
                }
                Err(err) => {
                    let diag = self.db.diagnose(&err, None);
                    self.report_diag(source, source.line..=source.line, diag)
                }
            },
            Ok(Command::Preview(sql)) => match self.db.preview(sql) {
                Ok(preview) => {
                    if self.json {
                        let line = json!({
                            "ok": true,
                            "kind": "command",
                            "command": ".preview",
                            "preview": preview,
                        })
                        .to_string();
                        self.out.line(&line)?;
                    } else {
                        self.out.line(&format!(
                            "Preview: {} row change(s), {} schema change(s){}",
                            preview.rows_affected,
                            preview.schema_changes.len(),
                            if preview.may_differ {
                                format!(" [volatile: {}]", preview.volatile_functions.join(", "))
                            } else {
                                String::new()
                            }
                        ))?;
                        for ddl in &preview.schema_changes {
                            self.out.line(&format!("  DDL: {ddl}"))?;
                        }
                        for ch in &preview.changes {
                            self.out.line(&format!(
                                "  ROW: {}",
                                serde_json::to_string(ch).unwrap_or_default()
                            ))?;
                        }
                    }
                    Ok(Flow::Continue)
                }
                Err(err) => {
                    let diag = self.db.diagnose(&err, Some(sql));
                    self.report_diag(source, source.line..=source.line, diag)
                }
            },
            Ok(Command::Restore(action)) => {
                use commands::RestoreAction;
                match action {
                    RestoreAction::Save(name) => match self.db.create_restore_point(name) {
                        Ok(info) => {
                            if self.json {
                                let line = json!({
                                    "ok": true,
                                    "kind": "command",
                                    "command": ".restore",
                                    "action": "save",
                                    "restore_point": info,
                                })
                                .to_string();
                                self.out.line(&line)?;
                            } else {
                                self.out.line(&format!(
                                    "Restore point '{}' saved ({} bytes)",
                                    info.name, info.bytes
                                ))?;
                            }
                            Ok(Flow::Continue)
                        }
                        Err(err) => {
                            let diag = self.db.diagnose(&err, None);
                            self.report_diag(source, source.line..=source.line, diag)
                        }
                    },
                    RestoreAction::List => match self.db.list_restore_points() {
                        Ok(list) => {
                            if self.json {
                                let line = json!({
                                    "ok": true,
                                    "kind": "command",
                                    "command": ".restore",
                                    "action": "list",
                                    "restore_points": list,
                                })
                                .to_string();
                                self.out.line(&line)?;
                            } else {
                                for info in list {
                                    self.out
                                        .line(&format!("{} ({} bytes)", info.name, info.bytes))?;
                                }
                            }
                            Ok(Flow::Continue)
                        }
                        Err(err) => {
                            let diag = self.db.diagnose(&err, None);
                            self.report_diag(source, source.line..=source.line, diag)
                        }
                    },
                    RestoreAction::Undo(name) => match self.db.restore_to(name) {
                        Ok(()) => {
                            if self.json {
                                let line = json!({
                                    "ok": true,
                                    "kind": "command",
                                    "command": ".restore",
                                    "action": "undo",
                                    "name": name,
                                })
                                .to_string();
                                self.out.line(&line)?;
                            } else {
                                self.out.line(&format!("Restored database to '{}'", name))?;
                            }
                            Ok(Flow::Continue)
                        }
                        Err(err) => {
                            let diag = self.db.diagnose(&err, None);
                            self.report_diag(source, source.line..=source.line, diag)
                        }
                    },
                    RestoreAction::Delete(name) => match self.db.drop_restore_point(name) {
                        Ok(()) => {
                            if self.json {
                                let line = json!({
                                    "ok": true,
                                    "kind": "command",
                                    "command": ".restore",
                                    "action": "delete",
                                    "name": name,
                                })
                                .to_string();
                                self.out.line(&line)?;
                            } else {
                                self.out
                                    .line(&format!("Restore point '{}' deleted", name))?;
                            }
                            Ok(Flow::Continue)
                        }
                        Err(err) => {
                            let diag = self.db.diagnose(&err, None);
                            self.report_diag(source, source.line..=source.line, diag)
                        }
                    },
                }
            }
            Err(message) => self.report_line(source, &message),
        }
    }

    /// Runs the statements in the file at `path`, as asked by `source`.
    fn read_file(&mut self, source: &Source, path: &str) -> io::Result<Flow> {
        if self.read_depth == MAX_READ_DEPTH {
            let message = format!("'{}' is not read: too many files reading one another", path);
            return self.report_line(source, &message);
        }
        let result = File::open(path).and_then(|file| {
            self.read_depth += 1;
            let mut script = Source::new(Mode::Script, Some(path.to_string()));
            let flow = self.run(&mut BufReader::new(file), &mut script);
            self.read_depth -= 1;
            flow
        });
        match result {
            Ok(flow) => Ok(flow),
            Err(err) => {
                let message = format!("cannot read '{}': {}", path, err);
                self.report_line(source, &message)
            }
        }
    }
}

fn json_for_output(output: &QueryOutput) -> Value {
    match output {
        QueryOutput::Rows(rs) => {
            let columns: Vec<Value> = rs
                .columns
                .iter()
                .enumerate()
                .map(|(idx, name)| {
                    json!({
                        "name": name,
                        "type": infer_column_type(rs, idx),
                    })
                })
                .collect();
            let rows: Vec<Vec<Value>> = rs
                .rows
                .iter()
                .map(|row| row.iter().map(datatype_to_json).collect())
                .collect();
            json!({
                "ok": true,
                "kind": "query",
                "columns": columns,
                "rows": rows,
                "row_count": rs.rows.len(),
            })
        }
        QueryOutput::Affected { rows, message } => json!({
            "ok": true,
            "kind": "affected",
            "rows_affected": rows,
            "message": message,
        }),
        QueryOutput::Done(message) => json!({
            "ok": true,
            "kind": "done",
            "message": message,
        }),
    }
}

fn infer_column_type(rs: &ResultSet, col_idx: usize) -> &'static str {
    for row in &rs.rows {
        if let Some(Some(val)) = row.get(col_idx) {
            return match val {
                DataType::Integer(_) => "INTEGER",
                DataType::Real(_) => "REAL",
                DataType::Text(_) => "TEXT",
                DataType::Boolean(_) => "BOOLEAN",
                DataType::Blob(_) => "BLOB",
            };
        }
    }
    "NULL"
}

fn datatype_to_json(cell: &Option<DataType>) -> Value {
    match cell {
        None => Value::Null,
        Some(DataType::Integer(v)) => json!(v),
        Some(DataType::Real(v)) => json!(v.get()),
        Some(DataType::Text(s)) => json!(s),
        Some(DataType::Boolean(b)) => json!(b),
        Some(DataType::Blob(bytes)) => json!(bytes.as_ref()),
    }
}
