//! Splitting SQL into colored pieces.
//!
//! This is not the engine's parser: it has to give a sensible answer for text
//! that is half typed, and it never fails.

use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Keyword,
    Text,
    Number,
    Comment,
    /// Names, operators and spaces, all drawn in the plain color.
    Plain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub range: Range<usize>,
    pub kind: Kind,
}

/// Words drawn as keywords and offered as completions.
pub const KEYWORDS: [&str; 52] = [
    "ADD",
    "ALTER",
    "AND",
    "AS",
    "ASC",
    "AVG",
    "BEGIN",
    "BETWEEN",
    "BOOLEAN",
    "BY",
    "CHECK",
    "COLUMN",
    "COMMIT",
    "COUNT",
    "CREATE",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DROP",
    "FALSE",
    "FOREIGN",
    "FROM",
    "GROUP",
    "HAVING",
    "IN",
    "INDEX",
    "INSERT",
    "INTEGER",
    "INTO",
    "IS",
    "JOIN",
    "KEY",
    "LIKE",
    "LIMIT",
    "MAX",
    "MIN",
    "NOT",
    "NULL",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "PRIMARY",
    "REFERENCES",
    "ROLLBACK",
    "SELECT",
    "SET",
    "SUM",
    "TABLE",
    "TEXT",
    "TRUE",
];
const MORE_KEYWORDS: [&str; 6] = ["UNIQUE", "UPDATE", "VALUES", "VIEW", "WHERE", "WITH"];

pub fn keywords() -> impl Iterator<Item = &'static str> {
    KEYWORDS.into_iter().chain(MORE_KEYWORDS)
}

fn is_keyword(word: &str) -> bool {
    keywords().any(|keyword| keyword.eq_ignore_ascii_case(word))
}

pub fn is_name(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The pieces of `sql`, in order, covering all of it.
pub fn pieces(sql: &str) -> Vec<Piece> {
    let mut pieces: Vec<Piece> = Vec::new();
    let mut at = 0;
    while at < sql.len() {
        let rest = &sql[at..];
        let (length, kind) = first_piece(rest);
        let range = at..at + length;
        at = range.end;
        match pieces.last_mut() {
            Some(last) if last.kind == kind && kind == Kind::Plain => last.range.end = at,
            _ => pieces.push(Piece { range, kind }),
        }
    }
    pieces
}

fn first_piece(rest: &str) -> (usize, Kind) {
    let first = rest.chars().next().expect("rest is not empty");
    if rest.starts_with("--") {
        return (rest.find('\n').unwrap_or(rest.len()), Kind::Comment);
    }
    if let Some(comment) = rest.strip_prefix("/*") {
        let end = comment.find("*/").map_or(rest.len(), |end| end + 4);
        return (end, Kind::Comment);
    }
    if first == '\'' {
        return (quoted(rest), Kind::Text);
    }
    if first == '"' {
        // A quoted name.
        let end = rest[1..].find('"').map_or(rest.len(), |end| end + 2);
        return (end, Kind::Plain);
    }
    if first.is_ascii_digit() {
        let end = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        return (end, Kind::Number);
    }
    if is_name(first) {
        let end = rest.find(|c| !is_name(c)).unwrap_or(rest.len());
        let kind = if is_keyword(&rest[..end]) {
            Kind::Keyword
        } else {
            Kind::Plain
        };
        return (end, kind);
    }
    (first.len_utf8(), Kind::Plain)
}

/// Length of the text literal `rest` starts with, where `''` stands for one
/// quote. A literal that is not closed runs to the end.
fn quoted(rest: &str) -> usize {
    let mut at = 1;
    while let Some(quote) = rest[at..].find('\'') {
        at += quote + 1;
        if !rest[at..].starts_with('\'') {
            return at;
        }
        at += 1;
    }
    rest.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(sql: &str) -> Vec<(&str, Kind)> {
        pieces(sql)
            .into_iter()
            .map(|piece| (&sql[piece.range], piece.kind))
            .collect()
    }

    #[test]
    fn a_statement_is_split_by_kind() {
        use Kind::*;
        assert_eq!(
            split("select nome FROM t WHERE x = 10 -- fim"),
            [
                ("select", Keyword),
                (" nome ", Plain),
                ("FROM", Keyword),
                (" t ", Plain),
                ("WHERE", Keyword),
                (" x = ", Plain),
                ("10", Number),
                (" ", Plain),
                ("-- fim", Comment),
            ]
        );
    }

    #[test]
    fn keywords_inside_names_and_texts_are_not_keywords() {
        use Kind::*;
        assert_eq!(split("selected"), [("selected", Plain)]);
        assert_eq!(split("from_date"), [("from_date", Plain)]);
        assert_eq!(split("'SELECT'"), [("'SELECT'", Text)]);
        assert_eq!(split("\"select\""), [("\"select\"", Plain)]);
    }

    #[test]
    fn a_doubled_quote_does_not_end_the_text() {
        use Kind::*;
        assert_eq!(split("'D''Ávila' x"), [("'D''Ávila'", Text), (" x", Plain)]);
    }

    /// The editor runs this on every keystroke, so half-typed text of any
    /// kind must be covered exactly, without panicking inside a character.
    #[test]
    fn unfinished_text_is_covered_exactly() {
        for sql in [
            "",
            "'",
            "''",
            "'abc",
            "\"",
            "\"abc",
            "--",
            "/*",
            "/* a",
            "/**/",
            "-",
            "/",
            "ação ção",
            "'coração",
            "1.",
            "1..2",
            "😀",
            "SELECT 'é'''",
            "a\n\n--\nb",
        ] {
            let mut at = 0;
            for piece in pieces(sql) {
                assert_eq!(piece.range.start, at, "{sql:?}");
                assert!(!piece.range.is_empty(), "{sql:?}");
                at = piece.range.end;
            }
            assert_eq!(at, sql.len(), "{sql:?}");
        }
    }
}
