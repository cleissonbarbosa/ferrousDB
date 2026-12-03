//! Reading statements and commands and running them.

use std::{
    fs::File,
    io::{self, BufRead, BufReader, IsTerminal, Read},
    mem,
    ops::RangeInclusive,
};

use ferrous_db::Connection;

use crate::{
    commands::{self, Command},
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
        let interactive = stdin.is_terminal();
        if interactive {
            self.out.print(greeting)?;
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
                if self.feed(source, &bytes)? == Flow::Quit {
                    return Ok(Flow::Quit);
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
        let result = if source.lossy && statement.contains(char::REPLACEMENT_CHARACTER) {
            Err("Parse error: the statement is not valid UTF-8".to_string())
        } else if span.is_too_long() {
            Err(format!(
                "Parse error: the statement has more than {} operators and keywords",
                MAX_OPERATORS
            ))
        } else {
            self.db
                .execute_sql(statement)
                .map_err(|err| err.to_string())
        };
        match result {
            Ok(message) => {
                self.out.line(&message)?;
                Ok(Flow::Continue)
            }
            Err(message) => {
                let first = source.text_line + span.lines_before;
                let read = text[..span.range.end].trim_end();
                let last = source.text_line + read.matches('\n').count();
                self.report(source, first..=last, &message)
            }
        }
    }

    /// Reports an error of the statement or command in `lines` of `source`.
    fn report(
        &mut self,
        source: &Source,
        lines: RangeInclusive<usize>,
        message: &str,
    ) -> io::Result<Flow> {
        self.failed = true;
        let mut text = format!("Error: {}", shorten(message));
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
            return Ok(Flow::Quit);
        }
        self.out.line(&text)?;
        Ok(Flow::Continue)
    }

    /// Reports an error of the line read last.
    fn report_line(&mut self, source: &Source, message: &str) -> io::Result<Flow> {
        self.report(source, source.line..=source.line, message)
    }

    fn run_command(&mut self, source: &Source, line: &str) -> io::Result<Flow> {
        let output = match commands::parse(line) {
            Ok(Command::Quit) => return Ok(Flow::Quit),
            Ok(Command::Read(path)) => return self.read_file(source, path),
            Ok(Command::Analyze(table)) => {
                let sql = match table {
                    Some(name) => format!("ANALYZE {}", ferrous_db::sql_name(name)),
                    None => "ANALYZE".to_string(),
                };
                self.db
                    .execute_sql(&sql)
                    .map(|msg| msg + "\n")
                    .map_err(|err| err.to_string())
            }
            Ok(Command::Checkpoint) => self
                .db
                .checkpoint(ferrous_db::CheckpointMode::Truncate)
                .map(|stats| {
                    format!(
                        "Checkpoint complete: {} frame(s) written, truncated={}\n",
                        stats.checkpointed_frames, stats.truncated
                    )
                })
                .map_err(|err| err.to_string()),
            Ok(Command::Help) => Ok(commands::HELP.to_string()),
            Ok(Command::Tables) => Ok(commands::tables(&self.db)),
            Ok(Command::Schema(table)) => {
                commands::schema(&self.db, table).map_err(|err| err.to_string())
            }
            Ok(Command::Indexes(table)) => {
                commands::indexes(&self.db, table).map_err(|err| err.to_string())
            }
            Err(message) => Err(message),
        };
        match output {
            Ok(text) => {
                self.out.print(&text)?;
                Ok(Flow::Continue)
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
