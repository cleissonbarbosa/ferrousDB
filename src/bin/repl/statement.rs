//! Finding where SQL statements end, in text that arrives line by line.

use std::ops::Range;

use ferrous_db::{command::SQLCommand, sql_parser::parse_sql, FerrousDBError};
use sqlparser::{
    ast::{SetExpr, Statement},
    dialect::GenericDialect,
    keywords::Keyword,
    parser::Parser,
    tokenizer::{Location, Token, TokenWithLocation, Tokenizer},
};

/// Most operators and keywords a statement may have. The parser and the
/// database recurse once for each one in a chain such as `a = 1 OR a = 2 OR
/// ...`, taking about 10 KiB of stack in a debug build, and an overflow would
/// abort the process. `STACK_SIZE` in `main.rs` leaves room for twice as many.
pub const MAX_OPERATORS: usize = 25_000;

/// One statement inside a scanned text, without its `;`.
#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub range: Range<usize>,
    /// Line breaks before its first word.
    pub lines_before: usize,
    pub tokens: usize,
    /// How many of the tokens may add a level to an expression.
    pub operators: usize,
}

impl Span {
    pub fn is_empty(&self) -> bool {
        self.tokens == 0
    }

    pub fn is_too_long(&self) -> bool {
        self.operators > MAX_OPERATORS
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Nesting {
    /// A quoted text or a comment has not ended.
    Quoted,
    /// More parentheses were opened than closed.
    Parenthesized,
    Closed,
}

/// The statements of a text: those ended by `;`, and what follows the last.
#[derive(Debug)]
pub struct Scan {
    pub ended: Vec<Span>,
    pub rest: Span,
    pub rest_nesting: Nesting,
}

/// Splits `text` at each `;` that separates statements.
///
/// The tokens come from the parser's own tokenizer, so this can never see a
/// separator in what the parser reads as quoted text or a comment.
pub fn scan(text: &str) -> Scan {
    let mut tokens = Vec::new();
    let tokenized =
        Tokenizer::new(&GenericDialect {}, text).tokenize_with_location_into_buf(&mut tokens);
    let quoted = match &tokenized {
        Ok(()) => false,
        Err(err) => err.message.starts_with("Unterminated") || err.message.contains("EOF"),
    };

    let mut positions = Positions::new(text);
    let mut scan = Scan {
        ended: Vec::new(),
        rest: Span {
            range: 0..text.len(),
            lines_before: 0,
            tokens: 0,
            operators: 0,
        },
        rest_nesting: Nesting::Closed,
    };
    let mut depth = 0usize;
    for TokenWithLocation { token, location } in tokens {
        match token {
            Token::Whitespace(_) => continue,
            Token::SemiColon => {
                let Some(end) = positions.offset_of(location, ';') else {
                    // Not expected. Leaving the rest whole makes it an error
                    // instead of running a piece cut at the wrong place.
                    scan.rest.tokens += 1;
                    break;
                };
                let mut span = scan.rest.clone();
                span.range.end = end;
                scan.ended.push(span);
                scan.rest.range.start = end + 1;
                scan.rest.tokens = 0;
                scan.rest.operators = 0;
                depth = 0;
                continue;
            }
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => scan.rest.operators += usize::from(is_operator(&token)),
        }
        if scan.rest.tokens == 0 {
            scan.rest.lines_before = (location.line as usize).saturating_sub(1);
        }
        scan.rest.tokens += 1;
    }

    if let Err(err) = tokenized {
        // The token that could not be read is part of the last statement.
        if scan.rest.tokens == 0 {
            scan.rest.lines_before = (err.location.line as usize).saturating_sub(1);
        }
        scan.rest.tokens += 1;
    }
    scan.rest_nesting = match (quoted, depth) {
        (true, _) => Nesting::Quoted,
        (false, 0) => Nesting::Closed,
        (false, _) => Nesting::Parenthesized,
    };
    scan
}

/// Whether `token` may join expressions into a deeper one, unlike a value, a
/// name or a comma. Parentheses are left out because the parser itself limits
/// how deep they go.
fn is_operator(token: &Token) -> bool {
    match token {
        Token::Word(word) => !matches!(
            word.keyword,
            Keyword::NoKeyword | Keyword::NULL | Keyword::TRUE | Keyword::FALSE
        ),
        Token::Number(..) | Token::SingleQuotedString(_) | Token::Comma => false,
        _ => true,
    }
}

/// Turns the tokenizer's line and column, asked for in order, into offsets.
struct Positions<'a> {
    text: &'a str,
    offset: usize,
    line: u64,
    column: u64,
}

impl<'a> Positions<'a> {
    fn new(text: &'a str) -> Self {
        Positions {
            text,
            offset: 0,
            line: 1,
            column: 1,
        }
    }

    /// Offset of `location`, if `expected` is what is there.
    fn offset_of(&mut self, location: Location, expected: char) -> Option<usize> {
        for ch in self.text[self.offset..].chars() {
            if (self.line, self.column) == (location.line, location.column) {
                return (ch == expected).then_some(self.offset);
            }
            self.offset += ch.len_utf8();
            if ch == '\n' {
                self.line += 1;
                self.column = 1;
            } else {
                self.column += 1;
            }
        }
        None
    }
}

/// What a statement without a `;` is, going by its text alone.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Readiness {
    /// It needs more text.
    Unfinished,
    Complete,
    /// It is complete, but changes rows that a `WHERE`, or more of its
    /// condition, on the next line would spare.
    CompleteUnlessNarrowed,
    /// It is refused as it is, and is not merely cut short.
    Refused,
}

/// Classifies a statement with nothing left open.
pub fn readiness(statement: &str) -> Readiness {
    match parse_sql(statement) {
        Ok(SQLCommand::DeleteFrom { .. } | SQLCommand::Update { .. }) => {
            Readiness::CompleteUnlessNarrowed
        }
        // `CREATE TABLE t` is accepted, but the columns are usually on the
        // lines that follow.
        Ok(SQLCommand::CreateTable { columns, .. }) if columns.is_empty() => Readiness::Unfinished,
        // `SELECT a` is accepted too, and makes sense when a `FROM` follows.
        Ok(SQLCommand::SelectFrom(select)) if select.from.is_none() && !select.is_of_no_rows() => {
            Readiness::Unfinished
        }
        Ok(_) => Readiness::Complete,
        Err(FerrousDBError::ParseError(message)) if message.ends_with("found: EOF") => {
            Readiness::Unfinished
        }
        Err(_) if is_select_without_from(statement) => Readiness::Unfinished,
        Err(_) => Readiness::Refused,
    }
}

/// `SELECT f(a)` is a whole statement for the parser, though it can be refused
/// for something else before a `FROM` follows.
fn is_select_without_from(statement: &str) -> bool {
    match Parser::parse_sql(&GenericDialect {}, statement).as_deref() {
        Ok([Statement::Query(query)]) => match query.body.as_ref() {
            SetExpr::Select(select) => select.from.is_empty(),
            _ => false,
        },
        _ => false,
    }
}

/// Whether the parser can make sense of `statement`, as far as it goes.
fn is_well_formed(statement: &str) -> bool {
    match Parser::parse_sql(&GenericDialect {}, statement) {
        Ok(_) => true,
        Err(err) => err.to_string().ends_with("found: EOF"),
    }
}

/// The word `text` starts with, when that word starts a statement and cannot
/// carry on a complete one. Words that may do either, such as `WITH`, are left
/// out: taking them as a continuation is at worst an error.
pub fn starting_word(text: &str) -> Option<Keyword> {
    let keyword = words(text).next()?;
    matches!(
        keyword,
        Keyword::SELECT
            | Keyword::INSERT
            | Keyword::UPDATE
            | Keyword::DELETE
            | Keyword::CREATE
            | Keyword::DROP
            | Keyword::ALTER
            | Keyword::BEGIN
            | Keyword::START
            | Keyword::COMMIT
            | Keyword::END
            | Keyword::ROLLBACK
    )
    .then_some(keyword)
}

/// Whether `line`, which starts with `word`, can carry on `unfinished`.
///
/// The parser is not asked first, because it takes almost any word for a name:
/// to it, `SELECT 1` and `DELETE FROM t` together are a query.
pub fn goes_on_with(unfinished: &str, line: &str, word: Keyword) -> bool {
    let allowed = match (starting_word(unfinished), word) {
        // EXPLAIN, for instance, can hold any statement.
        (None, _) => true,
        (Some(Keyword::INSERT | Keyword::CREATE), Keyword::SELECT) => true,
        (_, Keyword::END) => words(unfinished).any(|word| word == Keyword::CASE),
        (Some(Keyword::SELECT), Keyword::SELECT) => matches!(
            words(unfinished).last(),
            Some(
                Keyword::UNION
                    | Keyword::EXCEPT
                    | Keyword::INTERSECT
                    | Keyword::ALL
                    | Keyword::DISTINCT
            )
        ),
        _ => false,
    };
    if !allowed {
        return false;
    }
    let joined = format!("{}\n{}", unfinished, line);
    let scan = scan(&joined);
    let (span, nesting) = match scan.ended.into_iter().next() {
        Some(span) => (span, Nesting::Closed),
        None => (scan.rest, scan.rest_nesting),
    };
    nesting == Nesting::Quoted || span.is_too_long() || is_well_formed(&joined[span.range])
}

/// The words and symbols of `text`, as keywords. Whatever is not one, such as
/// a name or a comma, is `NoKeyword`.
fn words(text: &str) -> impl Iterator<Item = Keyword> {
    let mut tokens = Vec::new();
    // An error only means that the text ends inside a quoted text.
    let _ = Tokenizer::new(&GenericDialect {}, text).tokenize_with_location_into_buf(&mut tokens);
    tokens
        .into_iter()
        .filter_map(|TokenWithLocation { token, .. }| match token {
            Token::Whitespace(_) => None,
            Token::Word(word) => Some(word.keyword),
            _ => Some(Keyword::NoKeyword),
        })
}
