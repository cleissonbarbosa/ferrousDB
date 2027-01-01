//! Limits on the SQL that is parsed.
//!
//! The SQL parser, and whatever walks the tree it builds (printing, cloning,
//! comparing and even dropping it), recurses once per level of the tree. The
//! tree of a chain such as `a AND a AND ...` is as deep as the chain is long,
//! and some parts of the parser recurse without a limit, so long statements
//! would overflow the stack, which aborts the process. So the depth a
//! statement can have is bounded by its tokens, before there is a tree, and a
//! statement that is not small is read on a thread whose stack fits it.

#[cfg(not(target_arch = "wasm32"))]
use std::thread;

use sqlparser::{
    keywords::Keyword,
    parser::{Parser, ParserError},
    tokenizer::{Token, TokenWithLocation, Tokenizer, Word},
};

use super::dialect::{column_names_not_constraints, FerrousDialect, GLOB};
use crate::{
    core::{error_handling::FerrousDBError, params},
    DataType,
};

/// Longest SQL text accepted, in bytes.
pub(crate) const MAX_SQL_BYTES: usize = 16 * 1024 * 1024;

/// Most levels a statement may have, counting an operator, keyword or opening
/// bracket as one. A chain has from two to five per term: `a = 1 AND` has two
/// and `NOT value = -1 AND` has five, as many usual names are keywords of some
/// SQL.
pub(crate) const MAX_DEPTH: usize = 25_000;

/// Levels an INTERVAL counts for, and an angle bracket of a type. The parser
/// recurses for them without a limit of its own, at a higher cost.
const INTERVAL_LEVELS: usize = 4;
const TYPE_LEVELS: usize = 2;

/// Most brackets that may be open at the same time. The parser has the same
/// limit for the parts of it that have one.
pub(crate) const MAX_NESTING: usize = 50;

/// Statements up to this size are read, and run, on the stack of the caller,
/// as starting a thread takes longer than most of them do. Measured without
/// optimizations, those of 20 levels and 2 brackets take up to 768 KiB of it.
/// With them a level takes up to 5 KiB and a bracket 60, so that larger ones
/// fit in less: 60 levels and 5 brackets in 600 KiB.
#[cfg(not(target_arch = "wasm32"))]
const SMALL_DEPTH: usize = if cfg!(debug_assertions) { 20 } else { 60 };
#[cfg(not(target_arch = "wasm32"))]
const SMALL_NESTING: usize = if cfg!(debug_assertions) { 2 } else { 5 };

/// Stack for larger statements. Measured without optimizations, a level costs
/// up to 12 KiB, a bracket 220 KiB more, and the parts of the parser that may
/// recurse up to 50 times (see [`MAX_NESTING`]) less than 2 MiB in all. Only
/// what is used takes up memory.
#[cfg(not(target_arch = "wasm32"))]
const BASE_STACK_BYTES: usize = 8 * 1024 * 1024;
#[cfg(not(target_arch = "wasm32"))]
const LEVEL_STACK_BYTES: usize = 16 * 1024;
#[cfg(not(target_arch = "wasm32"))]
const BRACKET_STACK_BYTES: usize = 256 * 1024;

/// Reads `sql` with `read`, which is given a parser for it and may build and
/// walk a tree as deep as the limits allow.
pub(crate) fn parse_within_limits<T: Send>(
    sql: &str,
    read: impl FnOnce(&mut Parser) -> Result<T, FerrousDBError> + Send,
) -> Result<T, FerrousDBError> {
    parse_tokens(sql, Ok, read)
}

/// Like [`parse_within_limits`], with `values` for the parameters in `sql`.
/// The values do not count as part of its length.
pub(crate) fn parse_with_values<T: Send>(
    sql: &str,
    values: &[Option<DataType>],
    read: impl FnOnce(&mut Parser) -> Result<T, FerrousDBError> + Send,
) -> Result<T, FerrousDBError> {
    parse_tokens(sql, |tokens| params::bind(tokens, values), read)
}

/// Like [`parse_within_limits`], after `change` had the tokens of `sql`. What it
/// puts there does not count as part of its length.
pub(crate) fn parse_tokens<T: Send>(
    sql: &str,
    change: impl FnOnce(Vec<TokenWithLocation>) -> Result<Vec<TokenWithLocation>, FerrousDBError>,
    read: impl FnOnce(&mut Parser) -> Result<T, FerrousDBError> + Send,
) -> Result<T, FerrousDBError> {
    if sql.len() > MAX_SQL_BYTES {
        return Err(FerrousDBError::ParseError(format!(
            "The SQL is too long: it has {} bytes and the most is {}",
            sql.len(),
            MAX_SQL_BYTES
        )));
    }
    let dialect = FerrousDialect;
    let mut tokens = Tokenizer::new(&dialect, sql)
        .tokenize_with_location()
        .map_err(|err| parser_error(err.into()))?;
    column_names_not_constraints(&mut tokens);
    let mut tokens = change(tokens)?;
    params::fill_marks(sql, &mut tokens);
    let size = measure(&tokens)?;

    let run = move || read(&mut Parser::new(&dialect).with_tokens_with_locations(tokens));
    #[cfg(target_arch = "wasm32")]
    {
        let _ = size;
        return run();
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if size.is_small() {
            return run();
        }
        thread::scope(|scope| {
            let reader = thread::Builder::new()
                .name("ferrous_db-parser".to_string())
                .stack_size(size.stack_bytes())
                .spawn_scoped(scope, run)?;
            reader
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }
}

/// Bytes of stack that fit what walks the tree of `sql` after it was read.
/// `None` if the stack of the caller does, as it did to read it.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn stack_bytes(sql: &str) -> Result<Option<usize>, FerrousDBError> {
    let tokens = Tokenizer::new(&FerrousDialect, sql)
        .tokenize_with_location()
        .map_err(|err| parser_error(err.into()))?;
    let size = measure(&tokens)?;
    Ok((!size.is_small()).then(|| size.stack_bytes()))
}

/// Reports an error of the SQL parser.
pub(crate) fn parser_error(err: ParserError) -> FerrousDBError {
    match err {
        ParserError::RecursionLimitExceeded => too_complex("levels of nesting", MAX_NESTING),
        err => FerrousDBError::ParseError(err.to_string()),
    }
}

fn too_complex(what: &str, most: usize) -> FerrousDBError {
    FerrousDBError::ParseError(format!(
        "The SQL is too complex: it has more than {} {}",
        most, what
    ))
}

#[derive(Debug, PartialEq)]
struct Size {
    /// No tree built from the tokens has more levels than this.
    depth: usize,
    /// Most brackets open at the same time.
    nesting: usize,
}

#[cfg(not(target_arch = "wasm32"))]
impl Size {
    /// Whether it is read on the stack of the caller.
    fn is_small(&self) -> bool {
        self.depth <= SMALL_DEPTH && self.nesting <= SMALL_NESTING
    }

    /// The stack that a statement of this size takes to be read.
    fn stack_bytes(&self) -> usize {
        BASE_STACK_BYTES + self.depth * LEVEL_STACK_BYTES + self.nesting * BRACKET_STACK_BYTES
    }
}

/// What has been read inside one pair of brackets, or outside of all.
///
/// Commas separate the items of a list, which are side by side in the tree.
/// The exceptions are set operators, as in `SELECT 1, 2 UNION SELECT 3, 4`,
/// and types in angle brackets, as in `STRUCT<a INT, b STRUCT<...`.
#[derive(Default)]
struct Level {
    /// Levels added by the current item, and by the deepest bracket in it.
    item: usize,
    inside_item: usize,
    deepest_item: usize,
    /// Levels that commas do not put side by side.
    across_items: usize,
}

impl Level {
    fn end_item(&mut self) {
        self.deepest_item = self.deepest_item.max(self.item + self.inside_item);
        self.item = 0;
        self.inside_item = 0;
    }

    fn depth(mut self) -> usize {
        self.end_item();
        self.deepest_item + self.across_items
    }
}

/// Measures a statement, or fails if it is over the limits.
fn measure(tokens: &[TokenWithLocation]) -> Result<Size, FerrousDBError> {
    let mut outer: Vec<Level> = Vec::new();
    let mut level = Level::default();
    let mut nesting = 0;
    let mut previous_word = Keyword::NoKeyword;
    for TokenWithLocation { token, .. } in tokens {
        match token {
            Token::Whitespace(_) => continue,
            // Operators of SQLite that are no keywords of the parser.
            Token::Word(word) if is_operator(word) => level.item += 1,
            // Names and values have nothing below them.
            Token::Word(word) if word.keyword == Keyword::NoKeyword => {}
            Token::Number(..) | Token::SingleQuotedString(_) => {}
            Token::TripleSingleQuotedString(_) | Token::Placeholder(_) => {}
            Token::Comma => level.end_item(),
            Token::LParen | Token::LBracket | Token::LBrace => {
                level.item += 1;
                outer.push(std::mem::take(&mut level));
                nesting = nesting.max(outer.len());
                if nesting > MAX_NESTING {
                    return Err(too_complex("brackets inside one another", MAX_NESTING));
                }
            }
            Token::RParen | Token::RBracket | Token::RBrace => {
                // One that closes nothing is for the parser to complain about.
                if let Some(enclosing) = outer.pop() {
                    let inside = std::mem::replace(&mut level, enclosing).depth();
                    level.inside_item = level.inside_item.max(inside);
                }
            }
            Token::Word(word)
                if matches!(
                    word.keyword,
                    Keyword::UNION | Keyword::EXCEPT | Keyword::INTERSECT
                ) =>
            {
                level.across_items += 1
            }
            Token::Lt if matches!(previous_word, Keyword::ARRAY | Keyword::STRUCT) => {
                level.across_items += TYPE_LEVELS
            }
            Token::Word(word) if word.keyword == Keyword::INTERVAL => level.item += INTERVAL_LEVELS,
            _ => level.item += 1,
        }
        previous_word = match token {
            Token::Word(word) => word.keyword,
            _ => Keyword::NoKeyword,
        };
    }

    let mut depth = level.depth();
    while let Some(mut enclosing) = outer.pop() {
        enclosing.inside_item = enclosing.inside_item.max(depth);
        depth = enclosing.depth();
    }
    if depth > MAX_DEPTH {
        return Err(too_complex("operators or keywords in a row", MAX_DEPTH));
    }
    Ok(Size { depth, nesting })
}

/// Whether a word that is no keyword of the parser is an operator, as in
/// `a GLOB b`.
fn is_operator(word: &Word) -> bool {
    let is = |name: &str| word.value.eq_ignore_ascii_case(name);
    word.keyword == Keyword::NoKeyword
        && word.quote_style.is_none()
        && (is(GLOB) || is("ISNULL") || is("NOTNULL"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(sql: &str) -> Result<Size, String> {
        let tokens = Tokenizer::new(&FerrousDialect, sql)
            .tokenize_with_location()
            .unwrap();
        measure(&tokens).map_err(|err| err.to_string())
    }

    #[test]
    fn the_measure_follows_chains_and_brackets_but_not_lists() {
        for (sql, depth, nesting) in [
            ("", 0, 0),
            ("a", 0, 0),
            ("a = 1 AND b = 2", 3, 0),
            ("a, b = 1, c = 2 + 3", 2, 0),
            ("((a))", 2, 2),
            ("f(a + b, c) + 1", 3, 1),
            ("(a + b + c) - 1", 4, 1),
            ("f(a)(b)(c)", 3, 1),
            ("(-1, -2), (-3, -4), (-5, -6)", 2, 1),
            ("x = '((((, AND UNION'", 1, 0),
            // Not a list: each UNION is on top of the ones before.
            ("1, 2 UNION x, y UNION x, y", 2, 0),
            ("(1 UNION 2, 3 UNION 4), 5", 3, 1),
            ("STRUCT<a t, b STRUCT<c t, d t>>", 5, 0),
            ("INTERVAL INTERVAL '1'", 8, 0),
            // Operators that are words, which a name in quotes is not.
            ("a GLOB b GLOB c", 2, 0),
            ("a ISNULL OR \"glob\" NOTNULL", 3, 0),
            // Brackets that do not match.
            ("(a + ((b", 4, 3),
            ("a))) + b", 1, 0),
        ] {
            assert_eq!(size(sql), Ok(Size { depth, nesting }), "{}", sql);
        }
    }

    #[test]
    fn the_limits_are_the_documented_ones() {
        let chain = |links: usize| format!("a{}", " + 1".repeat(links));
        assert_eq!(size(&chain(MAX_DEPTH)).unwrap().depth, MAX_DEPTH);
        assert!(size(&chain(MAX_DEPTH + 1)).is_err());

        let brackets = |pairs: usize| format!("{}a{}", "(".repeat(pairs), ")".repeat(pairs));
        assert_eq!(size(&brackets(MAX_NESTING)).unwrap().nesting, MAX_NESTING);
        assert!(size(&brackets(MAX_NESTING + 1)).is_err());

        let list = format!("a = -1{}", ", (b = -1)".repeat(100_000));
        assert!(size(&list).is_ok());
    }

    #[test]
    fn what_the_reader_returns_comes_back_from_either_stack() {
        let deep = format!("a{}", " + 1".repeat(MAX_DEPTH));
        for sql in ["a + 1", deep.as_str()] {
            let read = |parser: &mut Parser| {
                let expr = parser.parse_expr().map_err(parser_error)?;
                Ok((expr.to_string(), thread::current().id()))
            };
            let (text, thread_id) = parse_within_limits(sql, read).unwrap();
            assert_eq!(text, sql);
            assert_eq!(thread_id == thread::current().id(), sql.len() < 100);

            let fail = |_: &mut Parser| Err::<(), _>(FerrousDBError::TypeMismatch("x".to_string()));
            assert!(matches!(
                parse_within_limits(sql, fail),
                Err(FerrousDBError::TypeMismatch(_))
            ));
        }
    }
}
