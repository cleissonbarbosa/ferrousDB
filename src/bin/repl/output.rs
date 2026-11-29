//! Writing to the terminal or pipe the REPL was started with.

use std::io::{self, Write};

/// Longest error message shown. The parser quotes the text it stopped at,
/// which may be megabytes long.
const MAX_MESSAGE_CHARS: usize = 2000;

/// Standard output. `println!` panics when whoever was reading is gone, as in
/// `ferrousdb | head -1`.
#[derive(Default)]
pub struct Output {
    closed: bool,
}

impl Output {
    /// Writes `text` and flushes it. Once the other end is closed, what is
    /// left to print is dropped: whether the remaining statements run must not
    /// depend on how much of the output was read.
    pub fn print(&mut self, text: &str) -> io::Result<()> {
        if self.closed {
            return Ok(());
        }
        let mut stdout = io::stdout().lock();
        let written = stdout
            .write_all(text.as_bytes())
            .and_then(|()| stdout.flush());
        match written {
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                self.closed = true;
                Ok(())
            }
            other => other,
        }
    }

    pub fn line(&mut self, text: &str) -> io::Result<()> {
        self.print(&format!("{}\n", text))
    }

    /// Whether the other end is known to be gone.
    pub fn is_closed(&self) -> bool {
        self.closed
    }
}

/// Writes a line to the standard error. There is nowhere left to report a
/// failure to do so.
pub fn error_line(text: &str) {
    let _ = writeln!(io::stderr(), "{}", text);
}

/// `message`, cut if it is too long to be of use.
pub fn shorten(message: &str) -> String {
    match message.char_indices().nth(MAX_MESSAGE_CHARS) {
        Some((end, _)) => format!("{}... (message cut)", &message[..end]),
        None => message.to_string(),
    }
}
