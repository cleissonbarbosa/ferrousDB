//! Telling the texts apart that are one statement with other values in it.
//!
//! Many programs write the values in the text: `... WHERE id = 1`, then
//! `... WHERE id = 2`. Each of them is a text that was never given before, and
//! reading one takes longer than finding its row. Here the values are taken
//! out of the text, and a parameter is left in the place of each, so that the
//! two are the same text, which is read once.
//!
//! This reads no SQL: it finds where numbers and strings start and end, and
//! takes those that stand where a parameter can. What the statement is with the
//! parameters and the values is what it is as it was given, because a parameter
//! is the same as its value written in its place. Of what it does not know for
//! certain it gives `None`, and the text is then read as any other. Where the
//! library is built with debug assertions each text is read both ways and
//! compared, so every test of the engine is also a test of this.

use std::borrow::Cow;

use super::sql_parser::number;
use crate::core::row::DataType;

/// The longest text that is looked at, in bytes.
const LONGEST: usize = 16 * 1024;

/// A statement as a text and the values of its parameters.
#[derive(Debug, PartialEq)]
pub(crate) struct Written<'a> {
    /// The text, with a `?` in the place of each value that was written in it.
    pub(crate) sql: Cow<'a, str>,
    pub(crate) values: Vec<Option<DataType>>,
}

impl<'a> Written<'a> {
    /// `sql` with the values that it was given with.
    pub(crate) fn as_written(sql: &'a str, values: Vec<Option<DataType>>) -> Self {
        Written {
            sql: sql.into(),
            values,
        }
    }
}

/// Takes the values out of `sql`, if it is a `SELECT` with values in its
/// `WHERE`, compared with something: `a = 1`, `b BETWEEN 1 AND 2`. What is
/// written in other places stays, because it can be more than a value: a column
/// of the result is named after it, and `ORDER BY 1` is about a column.
pub(crate) fn of_select(sql: &str) -> Option<Written<'static>> {
    lifted(sql, |reader| {
        reader.goes_past_word("SELECT").then_some(())?;
        reader.select()
    })
}

/// Takes the values out of `sql`, if it is an `INSERT` of one row that has
/// nothing but values.
pub(crate) fn of_insert(sql: &str) -> Option<Written<'static>> {
    lifted(sql, |reader| {
        reader.goes_past_word("INSERT").then_some(())?;
        reader.insert()
    })
}

fn lifted(sql: &str, read: impl FnOnce(&mut Reader<'_>) -> Option<()>) -> Option<Written<'static>> {
    if sql.len() > LONGEST {
        return None;
    }
    let mut reader = Reader {
        text: sql,
        at: 0,
        copied: 0,
        sql: String::new(),
        values: Vec::new(),
    };
    read(&mut reader)?;
    if reader.values.is_empty() {
        return None;
    }
    reader.sql.push_str(&sql[reader.copied..]);
    let lifted = Written {
        sql: reader.sql.into(),
        values: reader.values,
    };
    #[cfg(debug_assertions)]
    lifted.is_what_was_given(sql);
    Some(lifted)
}

struct Reader<'a> {
    text: &'a str,
    at: usize,
    /// Up to where the text is in `sql`.
    copied: usize,
    sql: String,
    values: Vec<Option<DataType>>,
}

fn is_of_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

impl<'a> Reader<'a> {
    fn byte(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn space(&mut self) {
        while self.byte().is_some_and(|byte| byte.is_ascii_whitespace()) {
            self.at += 1;
        }
    }

    fn goes_past(&mut self, byte: u8) -> bool {
        self.space();
        let is_it = self.byte() == Some(byte);
        self.at += usize::from(is_it);
        is_it
    }

    /// The word, or the number, that starts here.
    fn word(&mut self) -> &'a str {
        let from = self.at;
        while self.byte().is_some_and(is_of_word) {
            self.at += 1;
        }
        &self.text[from..self.at]
    }

    fn goes_past_word(&mut self, word: &str) -> bool {
        self.space();
        self.word().eq_ignore_ascii_case(word)
    }

    /// Goes past a name in double quotes, of which two in a row are one in the
    /// name, and here two names.
    fn quoted_name(&mut self) -> Option<()> {
        self.at += 1;
        self.at += self.text[self.at..].find('"')? + 1;
        Some(())
    }

    /// Whether nothing comes after this but the end of the statement.
    fn is_at_end(&mut self) -> bool {
        self.goes_past(b';');
        self.space();
        self.byte().is_none()
    }

    /// Puts a parameter in the place of what is from `from` to here. With a word
    /// or a number right after it, that would be its name.
    fn lift(&mut self, from: usize, value: Option<DataType>) -> Option<()> {
        if self.byte().is_some_and(is_of_word) {
            return None;
        }
        if self.values.is_empty() {
            // No value is shorter than its parameter.
            self.sql.reserve(self.text.len());
        }
        self.sql.push_str(&self.text[self.copied..from]);
        self.sql.push('?');
        self.copied = self.at;
        self.values.push(value);
        Some(())
    }

    /// The value of the number that starts here.
    fn number(&mut self) -> Option<DataType> {
        let from = self.at;
        self.word();
        if self.byte() == Some(b'.') {
            self.at += 1;
            self.word();
        }
        let digits = &self.text[from..self.at];
        let is_plain = digits.bytes().all(|b| b.is_ascii_digit() || b == b'.');
        if !is_plain || digits.ends_with('.') || self.byte() == Some(b'.') {
            return None;
        }
        number(digits)
    }

    /// What is in the string that starts here. One with a quote in it is not
    /// known here, or with a `\`, which not every dialect reads the same way.
    fn string(&mut self) -> Option<&'a str> {
        let from = self.at + 1;
        let end = from + self.text[from..].find('\'')?;
        let text = &self.text[from..end];
        self.at = end + 1;
        (self.byte() != Some(b'\'') && !text.contains('\\')).then_some(text)
    }

    /// Reads from after `SELECT` to the end.
    fn select(&mut self) -> Option<()> {
        // Whether what comes next is compared with what was before.
        let mut is_compared = false;
        let mut in_where = false;
        // Whether the next AND is between the ends of a BETWEEN.
        let mut in_between = false;
        loop {
            self.space();
            let Some(byte) = self.byte() else {
                return Some(());
            };
            let from = self.at;
            let is_value = in_where && is_compared;
            is_compared = false;
            match byte {
                b'0'..=b'9' => {
                    let value = self.number()?;
                    if is_value {
                        self.lift(from, Some(value))?;
                    }
                }
                b'\'' => {
                    let value = self.string()?;
                    if is_value {
                        self.lift(from, Some(DataType::Text(value.to_string())))?;
                    }
                }
                b'"' => self.quoted_name()?,
                b'A'..=b'Z' | b'a'..=b'z' | b'_' => {
                    let word = self.word();
                    // `X'00'` is one value.
                    if self.byte() == Some(b'\'') {
                        return None;
                    }
                    let is = |other: &str| word.eq_ignore_ascii_case(other);
                    match word.len() {
                        3 if is("AND") && in_between => {
                            in_between = false;
                            is_compared = true;
                        }
                        // One with a window is read again with its values.
                        4 if is("OVER") => return None,
                        5 if is("WHERE") => in_where = true,
                        5 if is("GROUP") || is("ORDER") || is("LIMIT") => in_where = false,
                        6 if is("HAVING") || is("WINDOW") || is("OFFSET") => in_where = false,
                        5 if is("UNION") => return None,
                        6 if is("SELECT") || is("EXCEPT") => return None,
                        7 if is("BETWEEN") => {
                            in_between = true;
                            is_compared = true;
                        }
                        9 if is("INTERSECT") => return None,
                        _ => {}
                    }
                }
                b'<' | b'>' | b'=' | b'!' => {
                    while self.byte().is_some_and(|b| b"<>=!|&~-+*/%".contains(&b)) {
                        self.at += 1;
                    }
                    if let "=" | "==" | "<" | ">" | "<=" | ">=" | "<>" | "!=" =
                        &self.text[from..self.at]
                    {
                        is_compared = true;
                    } else {
                        return None;
                    }
                }
                // A comment, or what only looks like one.
                b'-' | b'/' if self.text[from + 1..].starts_with(['-', '*', '>']) => return None,
                b'(' | b')' | b',' | b'.' | b'*' | b'+' | b'-' | b'/' | b'%' | b'|' => {
                    self.at += 1;
                }
                b';' => return self.is_at_end().then_some(()),
                _ => return None,
            }
        }
    }

    /// Reads from after `INSERT` to the end.
    fn insert(&mut self) -> Option<()> {
        self.goes_past_word("INTO").then_some(())?;
        self.name()?;
        if self.goes_past(b'(') {
            loop {
                self.name()?;
                if !self.goes_past(b',') {
                    break;
                }
            }
            self.goes_past(b')').then_some(())?;
        }
        self.goes_past_word("VALUES").then_some(())?;
        self.goes_past(b'(').then_some(())?;
        loop {
            self.space();
            let from = self.at;
            let value = match self.byte()? {
                b'0'..=b'9' => Some(self.number()?),
                b'-' => {
                    self.at += 1;
                    self.byte()?.is_ascii_digit().then_some(())?;
                    // No number is written that has no opposite.
                    let DataType::Integer(number) = self.number()? else {
                        return None;
                    };
                    Some(DataType::Integer(-number))
                }
                b'\'' => Some(DataType::Text(self.string()?.to_string())),
                _ => {
                    self.goes_past_word("NULL").then_some(())?;
                    None
                }
            };
            self.lift(from, value)?;
            if !self.goes_past(b',') {
                break;
            }
        }
        (self.goes_past(b')') && self.is_at_end()).then_some(())
    }

    /// Goes past the name of a table or of a column.
    fn name(&mut self) -> Option<()> {
        self.space();
        match self.byte()? {
            b'"' => self.quoted_name()?,
            byte if byte.is_ascii_digit() => return None,
            _ if self.word().is_empty() => return None,
            _ => {}
        }
        Some(())
    }
}

#[cfg(debug_assertions)]
impl Written<'_> {
    /// Fails if this is not what the parser reads in `given`.
    fn is_what_was_given(&self, given: &str) {
        use super::sql_parser::{parse_sql, parse_sql_with};
        // A condition is kept as it was written, `1.50` too, which is the same
        // number as the `1.5` that stands for its value.
        let is_real = |value: &Option<DataType>| matches!(value, Some(DataType::Real(_)));
        let in_text = self.sql.trim_start().as_bytes()[0].eq_ignore_ascii_case(&b'S');
        if in_text && self.values.iter().any(is_real) {
            return;
        }
        let as_given = parse_sql(given).ok();
        let as_lifted = parse_sql_with(&self.sql, &self.values).ok();
        assert_eq!(as_lifted, as_given, "{given}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn integer(number: i64) -> Option<DataType> {
        Some(DataType::Integer(number))
    }

    fn text(text: &str) -> Option<DataType> {
        Some(DataType::Text(text.to_string()))
    }

    #[track_caller]
    fn is_lifted(given: &str, sql: &str, values: &[Option<DataType>]) {
        let lifted = of_select(given).or_else(|| of_insert(given));
        let lifted = lifted.unwrap_or_else(|| panic!("nothing was taken out of {given}"));
        assert_eq!((&*lifted.sql, &lifted.values[..]), (sql, values));
    }

    #[test]
    fn what_is_compared_in_a_where_is_taken_out() {
        is_lifted(
            "SELECT a, 5 FROM t WHERE id = 1 AND b <> 'x y'",
            "SELECT a, 5 FROM t WHERE id = ? AND b <> ?",
            &[integer(1), text("x y")],
        );
        is_lifted(
            "select \"a\" from t where (a>=10 or b<'é') and c between 1 and 2 and d == 3;",
            "select \"a\" from t where (a>=? or b<?) and c between ? and ? and d == ?;",
            &[integer(10), text("é"), integer(1), integer(2), integer(3)],
        );
        is_lifted(
            "SELECT t.a FROM t JOIN u ON u.id = 7 WHERE t.a = 1.50 GROUP BY 1 \
             HAVING COUNT(*) > 2 ORDER BY a = 3 LIMIT 4",
            "SELECT t.a FROM t JOIN u ON u.id = 7 WHERE t.a = ? GROUP BY 1 \
             HAVING COUNT(*) > 2 ORDER BY a = 3 LIMIT 4",
            &[number("1.5")],
        );
    }

    #[test]
    fn what_is_more_than_a_value_stays() {
        // An operator of its own holds the number first, and an AND that is
        // not of a BETWEEN is not followed by what is compared.
        is_lifted(
            "SELECT a FROM t WHERE a = -1 AND 5 AND a LIKE 'x' AND a IN (1, 2) AND 3 < 4",
            "SELECT a FROM t WHERE a = -1 AND 5 AND a LIKE 'x' AND a IN (1, 2) AND 3 < ?",
            &[integer(4)],
        );
    }

    #[test]
    fn a_row_of_values_is_taken_out() {
        is_lifted(
            "INSERT INTO t VALUES (1, 'a', NULL, -2, 2.50)",
            "INSERT INTO t VALUES (?, ?, ?, ?, ?)",
            &[integer(1), text("a"), None, integer(-2), number("2.5")],
        );
        is_lifted(
            "insert into \"t\"(a, \"b c\") values('',0) ; ",
            "insert into \"t\"(a, \"b c\") values(?,?) ; ",
            &[text(""), integer(0)],
        );
    }

    #[test]
    fn nothing_is_taken_out_of_what_is_not_known() {
        for given in [
            "",
            "SELECT",
            "SELECT a FROM t",
            "SELECT a FROM t WHERE a = b",
            "SELECT a FROM t WHERE a = 'it''s'",
            "SELECT a FROM t WHERE a = 'open",
            "SELECT a FROM t WHERE a = 'a\\b'",
            "SELECT a FROM t WHERE a = '?'1",
            "SELECT a FROM t WHERE a = X'00' AND b = 1",
            "SELECT a FROM t WHERE a = 0x1F",
            "SELECT a FROM t WHERE a = 1e3",
            "SELECT a FROM t WHERE a = 1.",
            "SELECT a FROM t WHERE a = 1.2.3",
            "SELECT a FROM t WHERE a = 99999999999999999999",
            "SELECT a FROM t WHERE a = 1 -- one",
            "SELECT a FROM t WHERE a = /* one */ 1",
            "SELECT a FROM t WHERE a =-1 AND b = 1",
            "SELECT a FROM t WHERE a = 1 AND b = ?",
            "SELECT a FROM t WHERE a = 1 AND b = :name",
            "SELECT a FROM t WHERE a -> 'x' = 1",
            "SELECT a FROM t WHERE a = 1; SELECT 2",
            "SELECT a FROM t WHERE a = 1 UNION SELECT 2",
            "SELECT a FROM t WHERE a = (SELECT 1)",
            "SELECT a FROM t WHERE [a] = 1",
            "SELECT a FROM t WHERE é = 1",
            "INSERT INTO t VALUES (1), (2)",
            "INSERT INTO t VALUES (1 + 1)",
            "INSERT INTO t VALUES (- 1)",
            "INSERT INTO t VALUES (-1.5)",
            "INSERT INTO t VALUES (--1\n1)",
            "INSERT INTO t VALUES (DEFAULT)",
            "INSERT INTO t VALUES ()",
            "INSERT INTO t VALUES (1",
            "INSERT INTO t VALUES (1) ON CONFLICT DO NOTHING",
            "INSERT INTO t VALUES (1) RETURNING a",
            "INSERT OR REPLACE INTO t VALUES (1)",
            "INSERT INTO s.t VALUES (1)",
            "INSERT INTO t SELECT 1",
            "DELETE FROM t WHERE a = 1",
        ] {
            assert_eq!(of_select(given), None, "{given}");
            assert_eq!(of_insert(given), None, "{given}");
        }
    }

    /// Each text is compared with what the parser reads where it is lifted.
    #[test]
    fn what_is_taken_out_of_random_texts_is_what_the_parser_reads() {
        const PIECES: [&str; 46] = [
            "a",
            "b",
            "t",
            "\"a\"",
            "1",
            "20",
            "0",
            "007",
            "1.5",
            "'x'",
            "''",
            "'a b'",
            "'?'",
            "NULL",
            "=",
            "==",
            "<",
            ">",
            "<=",
            ">=",
            "<>",
            "!=",
            "-",
            "+",
            "*",
            "/",
            "%",
            "||",
            "(",
            ")",
            ",",
            ".",
            "AND",
            "OR",
            "NOT",
            "BETWEEN",
            "IN",
            "LIKE",
            "IS",
            "WHERE",
            "ORDER BY",
            "GROUP BY",
            "LIMIT",
            "CASE WHEN",
            "THEN",
            "END",
        ];
        let env = |name: &str, other: u64| {
            let given = std::env::var(name).ok();
            given.and_then(|given| given.parse().ok()).unwrap_or(other)
        };
        let seed = env("FERROUS_TEST_SEED", 1);
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = |below: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 33) as usize % below
        };
        let mut lifted = 0;
        for _ in 0..env("FERROUS_TEST_ROUNDS", 1) * 30_000 {
            let mut given = match next(4) {
                0 => "INSERT INTO t VALUES (".to_string(),
                _ => "SELECT a FROM t WHERE a = ".to_string(),
            };
            let is_insert = given.starts_with('I');
            for _ in 0..1 + next(9) {
                given.push_str(PIECES[next(if is_insert { 14 } else { PIECES.len() })]);
                given.push_str(["", " ", " ", " "][next(4)]);
                if is_insert {
                    given.push_str([", ", ",", ", ", " "][next(4)]);
                }
            }
            if is_insert {
                given.truncate(given.trim_end_matches([' ', ',']).len());
                given.push(')');
            }
            lifted += u32::from(of_select(&given).or_else(|| of_insert(&given)).is_some());
        }
        println!("seed {seed}: {lifted} texts had values taken out");
        assert!(lifted > 3_000);
    }
}
