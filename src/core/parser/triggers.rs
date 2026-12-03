//! Reading `CREATE TRIGGER` and `DROP TRIGGER`.
//!
//! The SQL parser knows the triggers of other databases, which call a
//! function. Here they are read word by word, and the statements in one are
//! kept as text, for the parser to read when the trigger is fired.

use sqlparser::{
    keywords::Keyword,
    parser::Parser,
    tokenizer::{Token, Word},
};

use super::{command::SQLCommand, limits::parse_within_limits};
use crate::core::{
    error_handling::FerrousDBError,
    names,
    trigger::{Trigger, TriggerEvent},
};

/// The tokens of a statement that are still to be read, spaces included.
struct Rest {
    tokens: Vec<Token>,
    at: usize,
}

impl Rest {
    fn of(parser: &mut Parser) -> Self {
        let mut tokens = Vec::new();
        while let Some(token) = parser.next_token_no_skip() {
            tokens.push(token.token.clone());
        }
        Rest { tokens, at: 0 }
    }

    fn skip_spaces(&mut self) {
        while matches!(self.tokens.get(self.at), Some(Token::Whitespace(_))) {
            self.at += 1;
        }
    }

    fn peek(&mut self) -> &Token {
        self.skip_spaces();
        self.tokens.get(self.at).unwrap_or(&Token::EOF)
    }

    fn next(&mut self) -> Token {
        let token = self.peek().clone();
        self.at += 1;
        token
    }

    fn keyword(&mut self) -> Keyword {
        match self.peek() {
            Token::Word(word) => keyword(word),
            _ => Keyword::NoKeyword,
        }
    }

    /// Takes the keyword, if it comes next.
    fn take(&mut self, wanted: Keyword) -> bool {
        let is_it = self.keyword() == wanted;
        if is_it {
            self.at += 1;
        }
        is_it
    }

    fn expect(&mut self, wanted: Keyword) -> Result<(), FerrousDBError> {
        match self.take(wanted) {
            true => Ok(()),
            false => {
                let found = self.next();
                Err(error(format!("Expected {wanted:?}, found: {found}")))
            }
        }
    }

    /// A name that is not of something inside another.
    fn name(&mut self, of: &str) -> Result<String, FerrousDBError> {
        let word = match self.next() {
            Token::Word(word) => word,
            found => return Err(error(format!("Expected the name of {of}, found: {found}"))),
        };
        if *self.peek() != Token::Period {
            return Ok(word.value);
        }
        // The name as it is written, for the error.
        let mut written = word.to_string();
        while *self.peek() == Token::Period {
            self.at += 1;
            written.push('.');
            match self.next() {
                Token::Word(part) => written.push_str(&part.to_string()),
                _ => break,
            }
        }
        Err(names::schema_before(of, written))
    }

    /// The text up to a semicolon, or to a word that is in no brackets.
    fn text_until(&mut self, end: Option<Keyword>) -> Result<String, FerrousDBError> {
        self.skip_spaces();
        let start = self.at;
        let mut open = 0_usize;
        while let Some(token) = self.tokens.get(self.at) {
            match token {
                Token::LParen => open += 1,
                Token::RParen => open = open.saturating_sub(1),
                Token::SemiColon => break,
                Token::Word(word) if open == 0 && Some(keyword(word)) == end => break,
                _ => {}
            }
            self.at += 1;
        }
        written(&self.tokens[start..self.at])
    }
}

/// The keyword that a word is, unless it is in quotes.
fn keyword(word: &Word) -> Keyword {
    match word.quote_style {
        None => word.keyword,
        Some(_) => Keyword::NoKeyword,
    }
}

/// Reads a `CREATE TRIGGER`, whose words start at `parser`.
pub(super) fn create(parser: &mut Parser) -> Result<SQLCommand, FerrousDBError> {
    let mut rest = Rest::of(parser);
    rest.expect(Keyword::CREATE)?;
    match rest.next() {
        Token::Word(word) if keyword(&word) == Keyword::TRIGGER => {}
        other => return Err(unsupported(format!("{other} in CREATE TRIGGER"))),
    }
    // `IF` can be the name of the trigger.
    let mut if_not_exists = false;
    if rest.keyword() == Keyword::IF {
        let before = rest.at;
        rest.at += 1;
        if_not_exists = rest.take(Keyword::NOT) && rest.take(Keyword::EXISTS);
        if !if_not_exists {
            rest.at = before;
        }
    }
    let name = rest.name("the trigger")?;
    if !rest.take(Keyword::AFTER) {
        return Err(match rest.keyword() {
            Keyword::BEFORE => unsupported("A BEFORE trigger"),
            Keyword::INSTEAD => unsupported("An INSTEAD OF trigger"),
            // It would be one of BEFORE.
            Keyword::INSERT | Keyword::UPDATE | Keyword::DELETE => {
                unsupported("A trigger that does not say AFTER")
            }
            _ => error(format!("Expected AFTER, found: {}", rest.next())),
        });
    }
    let event = match rest.next() {
        Token::Word(word) => match keyword(&word) {
            Keyword::INSERT => TriggerEvent::Insert,
            Keyword::DELETE => TriggerEvent::Delete,
            Keyword::UPDATE => {
                let mut columns = Vec::new();
                if rest.take(Keyword::OF) {
                    columns.push(rest.name("a column")?);
                    while *rest.peek() == Token::Comma {
                        rest.at += 1;
                        columns.push(rest.name("a column")?);
                    }
                }
                TriggerEvent::Update(columns)
            }
            _ => return Err(no_event(&Token::Word(word))),
        },
        other => return Err(no_event(&other)),
    };
    if rest.take(Keyword::OR) {
        return Err(unsupported("A trigger that is fired by several events"));
    }
    rest.expect(Keyword::ON)?;
    let table = rest.name("a table")?;
    if rest.take(Keyword::FOR) {
        rest.take(Keyword::EACH);
        if !rest.take(Keyword::ROW) {
            return Err(unsupported(format!(
                "FOR EACH {} in CREATE TRIGGER",
                rest.next()
            )));
        }
    }
    let mut condition = None;
    if rest.take(Keyword::WHEN) {
        let text = rest.text_until(Some(Keyword::BEGIN))?;
        if text.is_empty() {
            return Err(error("WHEN needs a condition".to_string()));
        }
        condition = Some(text);
    }
    if rest.keyword() == Keyword::EXECUTE {
        return Err(unsupported("EXECUTE in CREATE TRIGGER"));
    }
    rest.expect(Keyword::BEGIN)?;
    let body = body(&mut rest)?;
    let trigger = Trigger {
        name,
        table,
        event,
        condition,
        body,
    };
    Ok(SQLCommand::CreateTrigger {
        trigger,
        if_not_exists,
    })
}

fn no_event(found: &Token) -> FerrousDBError {
    error(format!(
        "Expected INSERT, UPDATE or DELETE after AFTER, found: {found}"
    ))
}

/// The statements up to the `END` of a trigger.
fn body(rest: &mut Rest) -> Result<Vec<String>, FerrousDBError> {
    let mut statements = Vec::new();
    loop {
        match rest.keyword() {
            Keyword::END => {
                rest.at += 1;
                break;
            }
            Keyword::INSERT | Keyword::UPDATE | Keyword::DELETE => {}
            _ => {
                return Err(match rest.next() {
                    Token::EOF => error("Expected the END of the trigger, found: EOF".to_string()),
                    Token::SemiColon => error("Unexpected ; in the trigger".to_string()),
                    other => unsupported(format!("{other} in a trigger")),
                })
            }
        }
        // An END that a statement has inside is that of a CASE.
        statements.push(rest.text_until(None)?);
        if rest.next() != Token::SemiColon {
            return Err(error(
                "Expected a ; after a statement of the trigger, found: EOF".to_string(),
            ));
        }
    }
    while *rest.peek() == Token::SemiColon {
        rest.at += 1;
    }
    match rest.next() {
        Token::EOF => Ok(statements),
        other => Err(error(format!("Unexpected {other} after the trigger"))),
    }
}

/// Reads a `DROP TRIGGER`, whose words start at `parser`.
pub(super) fn drop(parser: &mut Parser) -> Result<SQLCommand, FerrousDBError> {
    let mut rest = Rest::of(parser);
    rest.expect(Keyword::DROP)?;
    rest.expect(Keyword::TRIGGER)?;
    let mut if_exists = false;
    if rest.keyword() == Keyword::IF {
        let before = rest.at;
        rest.at += 1;
        if_exists = rest.take(Keyword::EXISTS);
        if !if_exists {
            rest.at = before;
        }
    }
    let name = rest.name("the trigger")?;
    if rest.take(Keyword::ON) {
        return Err(unsupported("ON in DROP TRIGGER"));
    }
    if rest.take(Keyword::CASCADE) {
        return Err(unsupported("CASCADE in DROP TRIGGER"));
    }
    // What always happens here.
    rest.take(Keyword::RESTRICT);
    while *rest.peek() == Token::SemiColon {
        rest.at += 1;
    }
    match rest.next() {
        Token::EOF => Ok(SQLCommand::DropTrigger { name, if_exists }),
        other => Err(error(format!("Unexpected {other} after DROP TRIGGER"))),
    }
}

/// The tokens as text, with a space in the place of what was between them.
/// Fails if that is not read as the same tokens.
fn written(tokens: &[Token]) -> Result<String, FerrousDBError> {
    let mut text = String::new();
    for token in tokens {
        match token {
            Token::Whitespace(_) if text.is_empty() || text.ends_with(' ') => {}
            Token::Whitespace(_) => text.push(' '),
            Token::SingleQuotedString(inside) => {
                text.push_str(&format!("'{}'", inside.replace('\'', "''")));
            }
            Token::Word(word) if word.quote_style.is_some() => {
                text.push_str(&format!("\"{}\"", word.value.replace('"', "\"\"")));
            }
            token => text.push_str(&token.to_string()),
        }
    }
    let text = text.trim_end().to_string();
    let plain = |token: &Token| match token {
        Token::Whitespace(_) => None,
        Token::Word(word) => {
            let quoted = word.quote_style.is_some();
            Some(Token::make_word(&word.value, quoted.then_some('"')))
        }
        token => Some(token.clone()),
    };
    let wanted: Vec<Token> = tokens.iter().filter_map(plain).collect();
    let read = parse_within_limits(&text, |parser| Ok(Rest::of(parser).tokens))?;
    let read: Vec<Token> = read.iter().filter_map(plain).collect();
    match read == wanted {
        true => Ok(text),
        false => Err(error(format!("\"{text}\" cannot be kept as text"))),
    }
}

fn unsupported(what: impl std::fmt::Display) -> FerrousDBError {
    error(format!("{what} is not supported"))
}

fn error(message: String) -> FerrousDBError {
    FerrousDBError::ParseError(message)
}
