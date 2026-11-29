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
pub const KEYWORDS: [&str; 54] = [
    "ADD",
    "ALTER",
    "AND",
    "AS",
    "ASC",
    "AVG",
    "BEGIN",
    "BETWEEN",
    "BLOB",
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
    "REAL",
    "REFERENCES",
    "ROLLBACK",
    "SELECT",
    "SET",
    "SUM",
    "TABLE",
    "TEXT",
    "TRUE",
];
const MORE_KEYWORDS: [&str; 25] = [
    "AFTER", "CASE", "CAST", "CROSS", "ELSE", "END", "ESCAPE", "EXISTS", "FIRST", "IF", "ILIKE",
    "INNER", "LEFT", "MODIFY", "RENAME", "THEN", "TO", "UNIQUE", "UPDATE", "VALUES", "USING",
    "VIEW", "WHEN", "WHERE", "WITH",
];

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
    if rest.starts_with("/*") {
        return (comment(rest), Kind::Comment);
    }
    if first == '\'' {
        return (quoted(rest, first), Kind::Text);
    }
    if let Some(length) = other_text(rest) {
        return (length, Kind::Text);
    }
    if matches!(first, '"' | '`') {
        // A quoted name.
        return (quoted(rest, first), Kind::Plain);
    }
    if first.is_ascii_digit() {
        return (number(rest), Kind::Number);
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

/// Length of the number `rest` starts with, such as `10`, `2.5` or `1e-9`.
fn number(rest: &str) -> usize {
    let digits = |text: &str| {
        text.find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(text.len())
    };
    let end = digits(rest);
    let Some(exponent) = rest[end..].strip_prefix(['e', 'E']) else {
        return end;
    };
    let sign = usize::from(exponent.starts_with(['+', '-']));
    match digits(&exponent[sign..]) {
        0 => end,
        length => end + 1 + sign + length,
    }
}

/// Length of the text `rest` starts with, when it is not in single quotes
/// alone. But for the bytes in `x''`, the engine reads these and has no use
/// for them.
fn other_text(rest: &str) -> Option<usize> {
    if let Some(after) = rest.strip_prefix('$') {
        let tag = after.find(|c| !is_name(c))? + 2;
        let tag = rest.get(..tag).filter(|tag| tag.ends_with('$'))?;
        let end = rest[tag.len()..].find(tag);
        return Some(end.map_or(rest.len(), |end| end + 2 * tag.len()));
    }
    let after = rest.get(1..)?;
    if rest.starts_with(['x', 'X']) && after.starts_with('\'') {
        return Some(1 + quoted(after, '\''));
    }
    if rest.starts_with(['e', 'E']) && after.starts_with('\'') {
        return Some(1 + escaped(after));
    }
    if rest.starts_with(['r', 'R', 'b', 'B']) {
        for quotes in ["'''", "\"\"\""] {
            if let Some(text) = after.strip_prefix(quotes) {
                let end = text.find(quotes);
                return Some(end.map_or(rest.len(), |end| end + 1 + 2 * quotes.len()));
            }
        }
    }
    None
}

/// Length of the text in single quotes `rest` starts with, where a backslash
/// takes the meaning from what follows it.
fn escaped(rest: &str) -> usize {
    let mut chars = rest.char_indices().skip(1).peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '\'' if chars.peek().is_some_and(|&(_, next)| next == '\'') => {
                chars.next();
            }
            '\'' => return at + 1,
            _ => {}
        }
    }
    rest.len()
}

/// Length of the comment `rest` starts with. Comments can be inside others, as
/// the engine reads them. One that is not closed runs to the end.
fn comment(rest: &str) -> usize {
    let mut open = 1;
    let mut last = ' ';
    for (at, c) in rest.char_indices().skip(2) {
        match (last, c) {
            ('/', '*') => open += 1,
            ('*', '/') => open -= 1,
            _ => {}
        }
        if open == 0 {
            return at + 1;
        }
        last = c;
    }
    rest.len()
}

/// Length of the text or name in quotes `rest` starts with, where two quotes
/// stand for one. What is not closed runs to the end.
fn quoted(rest: &str, quote: char) -> usize {
    let mut at = 1;
    while let Some(next) = rest[at..].find(quote) {
        at += next + 1;
        if !rest[at..].starts_with(quote) {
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
    fn numbers_and_bytes_are_one_piece() {
        use Kind::*;
        for number in ["2.5", "10", "1e3", "1E-9", "2.5e+10", "1."] {
            assert_eq!(split(number), [(number, Number)]);
        }
        assert_eq!(split("1ex"), [("1", Number), ("ex", Plain)]);
        assert_eq!(split("x'0AFF'"), [("x'0AFF'", Text)]);
        assert_eq!(split("X''"), [("X''", Text)]);
        assert_eq!(split("ax'0A'"), [("ax", Plain), ("'0A'", Text)]);
        assert_eq!(split("x = 1"), [("x = ", Plain), ("1", Number)]);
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

    #[test]
    fn comments_can_be_inside_others() {
        use Kind::*;
        assert_eq!(
            split("/* a /* b */ c */ x"),
            [("/* a /* b */ c */", Comment), (" x", Plain)]
        );
        assert_eq!(split("/* /* */ x"), [("/* /* */ x", Comment)]);
        assert_eq!(split("/*/ x"), [("/*/ x", Comment)]);
    }

    #[test]
    fn texts_can_be_written_in_other_ways() {
        use Kind::*;
        assert_eq!(split("$$a;b$$ x"), [("$$a;b$$", Text), (" x", Plain)]);
        assert_eq!(split("$t$a$$b$t$x"), [("$t$a$$b$t$", Text), ("x", Plain)]);
        assert_eq!(split("$1;$ x")[0], ("$", Plain));
        assert_eq!(split(r"E'a\';' x"), [(r"E'a\';'", Text), (" x", Plain)]);
        assert_eq!(split(r"E'a\\' x"), [(r"E'a\\'", Text), (" x", Plain)]);
        assert_eq!(split("R'''a'b''' x"), [("R'''a'b'''", Text), (" x", Plain)]);
        assert_eq!(split("e x"), [("e x", Plain)], "a name");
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
            "/*/",
            "/* /* */",
            "/* ç /* 😀 */ é */ x",
            "`a``b",
            "$",
            "$$",
            "$a",
            "$ç$ x $ç$ y",
            "$😀",
            "E'a\\",
            "e'ç\\'😀",
            "e'a''b' c",
            "R'''a",
            "b\"\"\"ç\"\"\" d",
            "E",
            "$1",
            "\"a\"\"b\" c",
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
