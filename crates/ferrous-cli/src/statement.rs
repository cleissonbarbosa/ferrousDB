//! Finding where SQL statements end, in text that arrives line by line.

use std::ops::Range;

use ferrous_db::{
    command::SQLCommand, dialect::FerrousDialect, sql_parser::parse_sql,
    statement_end::StatementEnd, FerrousDBError,
};
use sqlparser::{
    ast::{SetExpr, Statement},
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
    /// The body of a trigger has not ended.
    Body,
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
        Tokenizer::new(&FerrousDialect, text).tokenize_with_location_into_buf(&mut tokens);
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
    let mut end_of_statement = StatementEnd::default();
    for TokenWithLocation { token, location } in tokens {
        let separates = follow(&mut end_of_statement, &token);
        match token {
            Token::Whitespace(_) => continue,
            // Of a statement inside a trigger.
            Token::SemiColon if !separates => depth = 0,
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
        _ if end_of_statement.is_in_body() => Nesting::Body,
        (false, 0) => Nesting::Closed,
        (false, _) => Nesting::Parenthesized,
    };
    scan
}

/// Takes a token on the way to the end of a statement. Returns whether it is
/// the semicolon there.
fn follow(end: &mut StatementEnd, token: &Token) -> bool {
    match token {
        Token::Whitespace(_) => {}
        Token::SemiColon => return end.semicolon(),
        Token::Word(word) if word.quote_style.is_none() => end.word(&word.value),
        _ => end.other(),
    }
    false
}

/// Whether `text` leaves off in a trigger whose body has not started.
fn is_in_header(text: &str) -> bool {
    let mut end = StatementEnd::default();
    for token in tokens(text) {
        follow(&mut end, &token);
    }
    end.is_in_header()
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
        // The WHERE of an index is as much a part of it: without it, the index
        // is of all the rows.
        Ok(
            SQLCommand::DeleteFrom { .. }
            | SQLCommand::Update { .. }
            | SQLCommand::CreateIndex { .. },
        ) => Readiness::CompleteUnlessNarrowed,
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
        // Refused already, but what follows it is not a statement of its own.
        // Only a trigger without a body is whole for the parser.
        Err(_)
            if is_in_header(statement)
                && Parser::parse_sql(&FerrousDialect, statement).is_err() =>
        {
            Readiness::Unfinished
        }
        Err(_) => Readiness::Refused,
    }
}

/// `SELECT f(a)` is a whole statement for the parser, though it can be refused
/// for something else before a `FROM` follows.
fn is_select_without_from(statement: &str) -> bool {
    match Parser::parse_sql(&FerrousDialect, statement).as_deref() {
        Ok([Statement::Query(query)]) => match query.body.as_ref() {
            SetExpr::Select(select) => select.from.is_empty(),
            _ => false,
        },
        _ => false,
    }
}

/// Whether the parser can make sense of `statement`, as far as it goes.
fn is_well_formed(statement: &str) -> bool {
    match Parser::parse_sql(&FerrousDialect, statement) {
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
            | Keyword::SAVEPOINT
            | Keyword::RELEASE
            | Keyword::PRAGMA
    )
    .then_some(keyword)
}

/// Whether `line`, after a blank one, starts a statement and not the next item
/// of what `unfinished` has in brackets that are still open.
///
/// Columns are called `start` and `end` often enough, so only the words that
/// nobody calls one by are taken for the start of a statement.
pub fn leaves_brackets_open(unfinished: &str, line: &str) -> bool {
    match starting_word(line) {
        Some(
            word @ (Keyword::SELECT
            | Keyword::INSERT
            | Keyword::UPDATE
            | Keyword::DELETE
            | Keyword::CREATE
            | Keyword::DROP
            | Keyword::ALTER),
        ) => !goes_on_with(unfinished, line, word),
        _ => false,
    }
}

/// Whether `line`, which starts with `word`, can carry on `unfinished`.
///
/// The parser is not asked first, because it takes almost any word for a name:
/// to it, `SELECT 1` and `DELETE FROM t` together are a query.
pub fn goes_on_with(unfinished: &str, line: &str, word: Keyword) -> bool {
    if is_in_header(unfinished) {
        return match word {
            Keyword::BEGIN => true,
            // What the trigger is for, such as `UPDATE OF a ON t`.
            Keyword::INSERT | Keyword::UPDATE | Keyword::DELETE => {
                matches!(words(line).nth(1), None | Some(Keyword::OF | Keyword::ON))
            }
            _ => false,
        };
    }
    let allowed = match (starting_word(unfinished), word) {
        // EXPLAIN, for instance, can hold any statement.
        (None, _) => true,
        (Some(Keyword::INSERT | Keyword::CREATE), Keyword::SELECT) => true,
        (Some(Keyword::ROLLBACK | Keyword::RELEASE), Keyword::SAVEPOINT) => true,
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
    tokens(text).filter_map(|token| match token {
        Token::Whitespace(_) => None,
        Token::Word(word) => Some(word.keyword),
        _ => Some(Keyword::NoKeyword),
    })
}

fn tokens(text: &str) -> impl Iterator<Item = Token> {
    let mut tokens = Vec::new();
    // An error only means that the text ends inside a quoted text.
    let _ = Tokenizer::new(&FerrousDialect, text).tokenize_with_location_into_buf(&mut tokens);
    tokens.into_iter().map(|one| one.token)
}
