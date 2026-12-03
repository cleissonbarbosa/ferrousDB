//! The statements of a script, cut where SQLite cuts them.
//!
//! A script written for SQLite ends a statement where `sqlite3_complete` says
//! it is complete: at a `;` that is in no quotes, no comment and no trigger
//! body. Lines that start with `.` before a statement are commands of the
//! `sqlite3` shell, and are left out.

use std::ffi::CString;

use rusqlite::ffi;

/// The first unquoted word of a statement, ignoring SQL comments and empty
/// statements before it.
pub(crate) fn first_word(mut text: &str) -> &str {
    loop {
        text = text.trim_start();
        if let Some(rest) = text.strip_prefix(';') {
            text = rest;
        } else if let Some(comment) = text.strip_prefix("--") {
            text = comment.split_once('\n').map_or("", |(_, rest)| rest);
        } else if let Some(comment) = text.strip_prefix("/*") {
            text = comment.split_once("*/").map_or("", |(_, rest)| rest);
        } else {
            let end = text.find(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == '$'));
            return &text[..end.unwrap_or(text.len())];
        }
    }
}

/// One statement of a script.
#[derive(Debug, Clone, PartialEq)]
pub struct Piece {
    /// Its text, with its `;`, without the blank lines and the `--` comments
    /// before it.
    pub sql: String,
    /// Line of the script where it starts, from 1.
    pub line: usize,
    /// The `--` comments between it and the statement before, without the
    /// `--`, in blocks that blank lines part. The last block is the one just
    /// above it, and is empty when a blank line is between them.
    pub comments: Vec<Vec<String>>,
}

/// The statements of `script`, in order. What follows the last `;` is one
/// more, if it is more than blank lines and comments.
pub fn statements(script: &str) -> Vec<Piece> {
    let mut pieces = Vec::new();
    // What has been read of the statement that is not complete yet, and the
    // line where it began.
    let mut current = String::new();
    let mut current_line = 1;
    for (index, line) in script.split_inclusive('\n').enumerate() {
        let number = index + 1;
        if is_blank(&current) {
            if line.trim_start().starts_with('.') {
                current.clear();
                current_line = number + 1;
                continue;
            }
            if current.is_empty() {
                current_line = number;
            }
        }
        let scanned = current.len();
        current.push_str(line);
        // The `;`s of this line, one after the other.
        let mut from = scanned;
        while let Some(found) = current[from..].find(';') {
            let end = from + found + 1;
            if !is_complete(&current[..end]) {
                from = end;
                continue;
            }
            let rest = current.split_off(end);
            pieces.extend(piece(&current, current_line));
            // What follows the `;` on the same line starts the next one.
            current = rest;
            current_line = number;
            from = 0;
        }
    }
    pieces.extend(piece(&current, current_line));
    pieces
}

/// Whether `text` has only blank lines and `--` comments.
fn is_blank(text: &str) -> bool {
    text.lines().all(|line| {
        let line = line.trim();
        line.is_empty() || line.starts_with("--")
    })
}

/// Whether `text` ends with a `;` that ends a statement, in SQLite's words.
fn is_complete(text: &str) -> bool {
    let Ok(text) = CString::new(text) else {
        // A NUL is in no statement SQLite can read; keep reading.
        return false;
    };
    // SAFETY: `text` is a valid string that ends with a NUL, and
    // `sqlite3_complete` only reads it.
    unsafe { ffi::sqlite3_complete(text.as_ptr()) != 0 }
}

/// The statement in `text`, which began at line `first_line`, if there is one.
fn piece(text: &str, first_line: usize) -> Option<Piece> {
    let mut comments = vec![Vec::new()];
    let mut offset = 0;
    let mut line = first_line;
    for raw in text.split_inclusive('\n') {
        let trimmed = raw.trim();
        let block = comments.last_mut().expect("there is always one");
        if let Some(comment) = trimmed.strip_prefix("--") {
            block.push(comment.trim().to_string());
        } else if trimmed.is_empty() {
            if !block.is_empty() {
                comments.push(Vec::new());
            }
        } else {
            break;
        }
        offset += raw.len();
        line += 1;
    }
    let sql = text[offset..].trim();
    // A `;` alone is no statement.
    if sql.trim_end_matches(';').trim().is_empty() {
        return None;
    }
    Some(Piece {
        sql: sql.to_string(),
        line,
        comments,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(script: &str) -> Vec<(usize, String)> {
        let pieces = statements(script).into_iter();
        pieces.map(|piece| (piece.line, piece.sql)).collect()
    }

    #[test]
    fn statements_end_at_the_semicolons_sqlite_ends_them_at() {
        let script = "SELECT 'a;b';\nSELECT 1; SELECT 2;\n-- a;\nSELECT /* ; */ 3;";
        assert_eq!(
            texts(script),
            [
                (1, "SELECT 'a;b';".to_string()),
                (2, "SELECT 1;".to_string()),
                (2, "SELECT 2;".to_string()),
                (4, "SELECT /* ; */ 3;".to_string()),
            ]
        );
    }

    #[test]
    fn a_trigger_is_one_statement() {
        let script = "CREATE TRIGGER g AFTER INSERT ON t BEGIN\n  DELETE FROM t;\n  SELECT 1;\nEND;\nSELECT 2;";
        let pieces = texts(script);
        assert_eq!(pieces.len(), 2, "{pieces:?}");
        assert!(pieces[0].1.ends_with("END;"));
        assert_eq!(pieces[1], (5, "SELECT 2;".to_string()));
    }

    #[test]
    fn the_comments_before_a_statement_come_in_blocks() {
        let script =
            "-- # Title\n-- first\n\n-- why\n-- it differs\nSELECT 1;\n\n-- far\n\nSELECT 2;";
        let pieces = statements(script);
        assert_eq!(pieces.len(), 2);
        assert_eq!(pieces[0].line, 6);
        assert_eq!(
            pieces[0].comments,
            [vec!["# Title", "first"], vec!["why", "it differs"]]
        );
        assert_eq!(pieces[1].line, 10);
        assert_eq!(pieces[1].comments, [vec!["far"], vec![]]);
    }

    #[test]
    fn shell_commands_and_a_last_statement_without_semicolon() {
        let script = ".mode box\n.headers on\nSELECT 1;\n.quit\nSELECT 2\n-- end\n";
        assert_eq!(
            texts(script),
            [
                (3, "SELECT 1;".to_string()),
                (5, "SELECT 2\n-- end".to_string()),
            ]
        );
    }

    #[test]
    fn nothing_but_comments_and_semicolons_is_no_statement() {
        assert!(statements("-- a\n;\n  ;\n").is_empty());
    }
}
