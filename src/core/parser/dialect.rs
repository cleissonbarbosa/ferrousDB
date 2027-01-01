//! The SQL that FerrousDB reads: that of the generic dialect of the parser,
//! with some of SQLite's operators besides.
//!
//! - `a IS b` and `a IS NOT b` between any two values, which the parser reads
//!   only before `NULL`, `TRUE`, `FALSE` and `DISTINCT FROM`. They become an
//!   operator of their own, `IS` or `IS NOT`, which is printed as it is
//!   written. `IS [NOT] DISTINCT FROM` is read here too, so that what is after
//!   it ends where an `=` would end and not at the end of the expression.
//! - `a GLOB b` and `a NOT GLOB b`, as a call of `GLOB(b, a)`, which is what
//!   SQLite calls them.
//! - `a ISNULL` and `a NOTNULL`, which the parser takes for `a AS isnull`.
//! - `~a`, the bits of a number turned over, which the parser reads only in
//!   the dialect of PostgreSQL.
//! - The order in which operators are applied, where SQLite's is not the
//!   parser's: `&`, `|`, `<<` and `>>` are applied from left to right after `+`
//!   and `-`. `->` and `->>` are applied with `||`, which the parser applies
//!   with `*`, `/` and `%`. SQLite applies those three before `*`, which no
//!   expression of FerrousDB's types can tell apart: `*` takes numbers and they
//!   give `TEXT`.
//! - Commas in the `FROM` of an `UPDATE`, where the parser reads joins only.
//!   They become a `CROSS JOIN`, which is what they are in a `SELECT`.
//!
//! A statement that is written with none of them is read as the generic
//! dialect reads it: the parser asks which dialect it reads in many places,
//! and this one says that it is that one.

use std::any::TypeId;

use sqlparser::{
    ast::{
        BinaryOperator, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArgumentList,
        FunctionArguments, Ident, Join, JoinOperator, ObjectName, Statement, TableWithJoins,
        UnaryOperator,
    },
    dialect::{Dialect, GenericDialect, Precedence},
    keywords::Keyword,
    parser::{Parser, ParserError},
    tokenizer::{Token, TokenWithLocation, Word},
};

use crate::core::condition::is_condition;

/// The name that a `GLOB` is called by.
pub(crate) const GLOB: &str = "GLOB";

/// The dialect that FerrousDB reads SQL in, for what has to read it as the
/// engine does, such as a shell that tells where a statement ends.
#[derive(Debug, Default, Clone, Copy)]
pub struct FerrousDialect;

impl Dialect for FerrousDialect {
    fn dialect(&self) -> TypeId {
        TypeId::of::<GenericDialect>()
    }

    fn is_delimited_identifier_start(&self, ch: char) -> bool {
        GenericDialect.is_delimited_identifier_start(ch)
    }

    fn is_identifier_start(&self, ch: char) -> bool {
        GenericDialect.is_identifier_start(ch)
    }

    fn is_identifier_part(&self, ch: char) -> bool {
        GenericDialect.is_identifier_part(ch)
    }

    fn supports_unicode_string_literal(&self) -> bool {
        GenericDialect.supports_unicode_string_literal()
    }

    fn supports_group_by_expr(&self) -> bool {
        GenericDialect.supports_group_by_expr()
    }

    fn supports_connect_by(&self) -> bool {
        GenericDialect.supports_connect_by()
    }

    fn supports_match_recognize(&self) -> bool {
        GenericDialect.supports_match_recognize()
    }

    fn supports_filter_during_aggregation(&self) -> bool {
        true
    }

    fn supports_start_transaction_modifier(&self) -> bool {
        GenericDialect.supports_start_transaction_modifier()
    }

    fn supports_window_function_null_treatment_arg(&self) -> bool {
        GenericDialect.supports_window_function_null_treatment_arg()
    }

    fn supports_dictionary_syntax(&self) -> bool {
        GenericDialect.supports_dictionary_syntax()
    }

    fn supports_window_clause_named_window_reference(&self) -> bool {
        GenericDialect.supports_window_clause_named_window_reference()
    }

    fn supports_parenthesized_set_variables(&self) -> bool {
        GenericDialect.supports_parenthesized_set_variables()
    }

    fn supports_select_wildcard_except(&self) -> bool {
        GenericDialect.supports_select_wildcard_except()
    }

    fn support_map_literal_syntax(&self) -> bool {
        GenericDialect.support_map_literal_syntax()
    }

    fn allow_extract_custom(&self) -> bool {
        GenericDialect.allow_extract_custom()
    }

    fn allow_extract_single_quotes(&self) -> bool {
        GenericDialect.allow_extract_single_quotes()
    }

    fn supports_create_index_with_clause(&self) -> bool {
        GenericDialect.supports_create_index_with_clause()
    }

    fn parse_statement(&self, parser: &mut Parser) -> Option<Result<Statement, ParserError>> {
        let is_update = parser.parse_keyword(Keyword::UPDATE);
        is_update.then(|| update(parser))
    }

    fn parse_prefix(&self, parser: &mut Parser) -> Option<Result<Expr, ParserError>> {
        // The tokenizer takes `~~` for one.
        let times = match parser.peek_token().token {
            Token::Tilde => 1,
            Token::DoubleTilde => 2,
            _ => return None,
        };
        parser.next_token();
        // As tightly as a minus.
        let precedence = self.prec_value(Precedence::MulDivModOp);
        let complement = |expr| Expr::UnaryOp {
            op: UnaryOperator::PGBitwiseNot,
            expr: Box::new(expr),
        };
        Some(parser.parse_subexpr(precedence).map(|expr| match times {
            1 => complement(expr),
            _ => complement(complement(expr)),
        }))
    }

    fn parse_infix(
        &self,
        parser: &mut Parser,
        expr: &Expr,
        precedence: u8,
    ) -> Option<Result<Expr, ParserError>> {
        let infix = Infix::next(parser)?;
        // What one of these is applied to is cloned, and it is refused anyway
        // if it is a condition. So a chain of them is not cloned once per
        // link.
        if is_condition(expr) {
            return Some(Err(ParserError::ParserError(format!(
                "A condition that {} is applied to needs brackets: {expr}",
                infix.word()
            ))));
        }
        for _ in 0..infix.tokens() {
            parser.next_token();
        }
        let left = Box::new(expr.clone());
        if let Infix::IsNull { negated } = infix {
            return Some(Ok(match negated {
                false => Expr::IsNull(left),
                true => Expr::IsNotNull(left),
            }));
        }
        let right = match parser.parse_subexpr(precedence) {
            Ok(right) => Box::new(right),
            Err(err) => return Some(Err(err)),
        };
        Some(Ok(match infix {
            Infix::Is {
                negated,
                distinct: false,
                ..
            } => Expr::BinaryOp {
                left,
                op: BinaryOperator::Custom(is_written(negated).to_string()),
                right,
            },
            Infix::Is {
                negated: false,
                distinct: true,
                ..
            } => Expr::IsNotDistinctFrom(left, right),
            Infix::Is {
                negated: true,
                distinct: true,
                ..
            } => Expr::IsDistinctFrom(left, right),
            Infix::Glob { negated } => {
                let call = glob(*right, *left);
                match negated {
                    false => call,
                    true => Expr::UnaryOp {
                        op: UnaryOperator::Not,
                        expr: Box::new(call),
                    },
                }
            }
            Infix::IsNull { .. } => unreachable!("it has no right side"),
        }))
    }

    fn get_next_precedence(&self, parser: &Parser) -> Option<Result<u8, ParserError>> {
        let precedence = match parser.peek_token().token {
            Token::Ampersand | Token::Pipe | Token::ShiftLeft | Token::ShiftRight => {
                Precedence::Caret
            }
            Token::Arrow | Token::LongArrow => Precedence::MulDivModOp,
            _ => match Infix::next(parser)? {
                Infix::Glob { .. } => Precedence::Like,
                Infix::Is { .. } | Infix::IsNull { .. } => Precedence::Is,
            },
        };
        Some(Ok(self.prec_value(precedence)))
    }
}

/// Reads what follows `UPDATE`, as [`Parser::parse_update`] does but for the
/// commas in its `FROM`.
fn update(parser: &mut Parser) -> Result<Statement, ParserError> {
    let table = parser.parse_table_and_joins()?;
    parser.expect_keyword(Keyword::SET)?;
    let assignments = parser.parse_comma_separated(Parser::parse_assignment)?;
    let from = match parser.parse_keyword(Keyword::FROM) {
        true => Some(joined_by_commas(parser)?),
        false => None,
    };
    let selection = match parser.parse_keyword(Keyword::WHERE) {
        true => Some(parser.parse_expr()?),
        false => None,
    };
    let returning = match parser.parse_keyword(Keyword::RETURNING) {
        true => Some(parser.parse_comma_separated(Parser::parse_select_item)?),
        false => None,
    };
    Ok(Statement::Update {
        table,
        assignments,
        from,
        selection,
        returning,
    })
}

fn joined_by_commas(parser: &mut Parser) -> Result<TableWithJoins, ParserError> {
    let mut tables = parser.parse_table_and_joins()?;
    while parser.consume_token(&Token::Comma) {
        let next = parser.parse_table_and_joins()?;
        tables.joins.push(Join {
            relation: next.relation,
            global: false,
            join_operator: JoinOperator::CrossJoin,
        });
        tables.joins.extend(next.joins);
    }
    Ok(tables)
}

/// An operator of SQLite that the parser does not read as SQLite does.
#[derive(Debug, Clone, Copy)]
enum Infix {
    /// `IS [NOT]` before what is not `NULL`, `TRUE`, `FALSE` or `UNKNOWN`,
    /// and `IS [NOT] DISTINCT FROM`, written with as many words.
    Is {
        negated: bool,
        distinct: bool,
        words: usize,
    },
    Glob {
        negated: bool,
    },
    /// `ISNULL` and `NOTNULL`.
    IsNull {
        negated: bool,
    },
}

impl Infix {
    /// The one that the parser is at, if it is one.
    fn next(parser: &Parser) -> Option<Infix> {
        let word = |n: usize| match parser.peek_nth_token(n).token {
            Token::Word(word) => Some(word),
            _ => None,
        };
        let keyword = |n: usize| word(n).map_or(Keyword::NoKeyword, |word| word.keyword);
        let first = word(0)?;
        if first.keyword == Keyword::IS {
            let not = keyword(1) == Keyword::NOT;
            let after = 1 + usize::from(not);
            return match keyword(after) {
                // `IS NOT DISTINCT FROM` is `IS`, and `IS DISTINCT FROM` is
                // `IS NOT`. Without `FROM` it is for the parser to refuse.
                Keyword::DISTINCT if keyword(after + 1) == Keyword::FROM => Some(Infix::Is {
                    negated: !not,
                    distinct: true,
                    words: after + 2,
                }),
                Keyword::DISTINCT
                | Keyword::NULL
                | Keyword::TRUE
                | Keyword::FALSE
                | Keyword::UNKNOWN => None,
                _ => Some(Infix::Is {
                    negated: not,
                    distinct: false,
                    words: after,
                }),
            };
        }
        if is_word(&first, GLOB) {
            return Some(Infix::Glob { negated: false });
        }
        if first.keyword == Keyword::NOT {
            let second = word(1)?;
            return is_word(&second, GLOB).then_some(Infix::Glob { negated: true });
        }
        if is_word(&first, "ISNULL") {
            return Some(Infix::IsNull { negated: false });
        }
        is_word(&first, "NOTNULL").then_some(Infix::IsNull { negated: true })
    }

    /// How many tokens it is written with.
    fn tokens(self) -> usize {
        match self {
            Infix::Glob { negated } => 1 + usize::from(negated),
            Infix::IsNull { .. } => 1,
            Infix::Is { words, .. } => words,
        }
    }

    fn word(self) -> &'static str {
        match self {
            Infix::Is { .. } => "IS",
            Infix::Glob { .. } => GLOB,
            Infix::IsNull { negated: false } => "ISNULL",
            Infix::IsNull { negated: true } => "NOTNULL",
        }
    }
}

/// `KEY`, `FULLTEXT` and `SPATIAL` begin a constraint of a table in MySQL,
/// and the parser reads them so wherever a constraint can begin: where a
/// column begins in `CREATE TABLE`, and after `ADD` in `ALTER TABLE`. SQLite
/// takes them for names of columns there, as in `key TEXT PRIMARY KEY`.
///
/// Such a word where a column can begin stops being a keyword, and so is read
/// as a name, unless what follows it is written as MySQL writes the
/// constraint: `KEY [name] [USING type] (columns)`, or `FULLTEXT` or `SPATIAL`
/// followed by `KEY` or `INDEX`. That is still read as a constraint, which
/// FerrousDB refuses. Elsewhere none of the three means anything to the parser
/// after `(`, `,` or `ADD`, so they are read as names there anyway.
pub(crate) fn column_names_not_constraints(tokens: &mut [TokenWithLocation]) {
    let written: Vec<usize> = tokens
        .iter()
        .enumerate()
        .filter(|(_, token)| !matches!(token.token, Token::Whitespace(_)))
        .map(|(at, _)| at)
        .collect();
    for (n, &at) in written.iter().enumerate() {
        let keyword = match &tokens[at].token {
            Token::Word(word)
                if word.quote_style.is_none()
                    && matches!(
                        word.keyword,
                        Keyword::KEY | Keyword::FULLTEXT | Keyword::SPATIAL
                    ) =>
            {
                word.keyword
            }
            _ => continue,
        };
        let begins = match n
            .checked_sub(1)
            .map(|before| &tokens[written[before]].token)
        {
            Some(Token::LParen | Token::Comma) => true,
            Some(Token::Word(word)) => word.keyword == Keyword::ADD,
            _ => false,
        };
        let after = |k: usize| written.get(n + k).map(|&i| &tokens[i].token);
        if !begins || is_written_as_constraint(keyword, after) {
            continue;
        }
        if let Token::Word(word) = &mut tokens[at].token {
            word.keyword = Keyword::NoKeyword;
        }
    }
}

/// Whether what follows `KEY`, `FULLTEXT` or `SPATIAL` (`after(1)` and on) is
/// written as MySQL writes a constraint of a table.
fn is_written_as_constraint<'a>(
    keyword: Keyword,
    after: impl Fn(usize) -> Option<&'a Token>,
) -> bool {
    let word = |k: usize| match after(k) {
        Some(Token::Word(word)) => Some(word),
        _ => None,
    };
    match after(1) {
        Some(Token::LParen) => return true,
        Some(Token::Word(_)) => {}
        _ => return false,
    }
    let next = word(1).map_or(Keyword::NoKeyword, |word| word.keyword);
    match next {
        Keyword::USING => return true,
        Keyword::KEY | Keyword::INDEX if keyword != Keyword::KEY => return true,
        // What begins a constraint of the column, which then has no type.
        Keyword::PRIMARY
        | Keyword::NOT
        | Keyword::NULL
        | Keyword::UNIQUE
        | Keyword::CHECK
        | Keyword::DEFAULT
        | Keyword::REFERENCES
        | Keyword::COLLATE
        | Keyword::GENERATED
        | Keyword::AS
        | Keyword::CONSTRAINT => return false,
        _ => {}
    }
    // A type, or the name of the constraint. A type is followed by its size
    // in brackets, `VARCHAR(10)`, and the name by the columns, `idx (a)`.
    match after(2) {
        Some(Token::LParen) => !matches!(
            after(3),
            Some(Token::Number(..) | Token::Minus | Token::Plus)
        ),
        Some(Token::Word(word)) => word.keyword == Keyword::USING,
        _ => false,
    }
}

/// How `IS` or `IS NOT` is written, as the operator that it becomes.
pub(crate) fn is_written(negated: bool) -> &'static str {
    match negated {
        false => "IS",
        true => "IS NOT",
    }
}

/// Whether a word is `name` as a word of SQL, and not a name in quotes.
fn is_word(word: &Word, name: &str) -> bool {
    word.quote_style.is_none() && word.value.eq_ignore_ascii_case(name)
}

/// `text GLOB pattern`, as a call.
pub(crate) fn glob(pattern: Expr, text: Expr) -> Expr {
    let argument = |expr| FunctionArg::Unnamed(FunctionArgExpr::Expr(expr));
    Expr::Function(Function {
        name: ObjectName(vec![Ident::new(GLOB)]),
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: vec![argument(pattern), argument(text)],
            clauses: Vec::new(),
        }),
        filter: None,
        null_treatment: None,
        over: None,
        within_group: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use sqlparser::ast::BinaryOperator;

    use super::*;

    fn statements(sql: &str, dialect: &dyn Dialect) -> Result<String, String> {
        let statements = Parser::parse_sql(dialect, sql).map_err(|err| err.to_string())?;
        let statements: Vec<String> = statements.iter().map(ToString::to_string).collect();
        Ok(statements.join("; "))
    }

    fn expr(sql: &str) -> Result<Expr, String> {
        let mut parser = Parser::new(&FerrousDialect)
            .try_with_sql(sql)
            .map_err(|err| err.to_string())?;
        let expr = parser.parse_expr().map_err(|err| err.to_string())?;
        match parser.peek_token().token {
            Token::EOF => Ok(expr),
            token => Err(format!("{token} after {expr}")),
        }
    }

    /// An expression with brackets around each operator and what it is
    /// applied to, and none of those it was written with.
    fn grouped(expr: &Expr) -> String {
        match expr {
            Expr::Nested(inner) => grouped(inner),
            Expr::BinaryOp { left, op, right } => {
                format!("({} {op} {})", grouped(left), grouped(right))
            }
            Expr::UnaryOp { op, expr } => format!("({op}{})", grouped(expr)),
            Expr::IsNotDistinctFrom(left, right) => {
                format!("({} IS {})", grouped(left), grouped(right))
            }
            other => other.to_string(),
        }
    }

    #[test]
    fn what_has_none_of_the_operators_is_read_as_the_generic_dialect_reads_it() {
        for sql in [
            "SELECT a, b + 1 AS c FROM t AS x JOIN u ON u.id = x.id WHERE a > 1 AND b LIKE 'x%' \
             ORDER BY 1 DESC LIMIT 2 OFFSET 1",
            "SELECT a IS NULL, a IS NOT NULL, a IS TRUE, a IS NOT FALSE, a IS UNKNOWN FROM t",
            "SELECT NOT a = 1, a NOT LIKE 'x', a NOT IN (1, 2), a NOT BETWEEN 1 AND 2 FROM t",
            "SELECT x'00', 'it''s', \"a b\", `c`, -1, +2, 2.5e3, CAST(a AS INT), a || b FROM t",
            "SELECT a ^ b, a::TEXT, a ~ b, a !~ b, a = ANY (b), 1 + 2 * 3 - 4 / 5 % 6 FROM t",
            "CREATE TABLE t (id INT PRIMARY KEY, a TEXT NOT NULL DEFAULT 'x' CHECK (a <> ''))",
            "INSERT INTO t VALUES (1, 'a'), (2, NULL)",
            "UPDATE t SET a = a || '!' WHERE id IN (1, 2)",
            "CREATE INDEX i ON t (lower(a)) WHERE a IS NOT NULL",
            "CREATE TRIGGER g AFTER INSERT ON t FOR EACH ROW BEGIN DELETE FROM u; END",
            "SELECT COUNT(*), SUM(DISTINCT a) FROM t GROUP BY b HAVING COUNT(*) > 1",
            "SELECT CASE WHEN a THEN 1 ELSE 2 END, COALESCE(a, b), SUBSTRING(a FROM 1 FOR 2) FROM t",
            "SELECT a FROM t WHERE a IS NOT NULL OR b IS NULL",
            "SELECT a COLLATE NOCASE, b FROM t ORDER BY a COLLATE \"C\"",
        ] {
            assert_eq!(
                statements(sql, &FerrousDialect),
                statements(sql, &GenericDialect),
                "{sql}"
            );
        }
    }

    #[test]
    fn is_is_read_between_any_two_values() {
        for (sql, read_as) in [
            ("a IS 1", "a IS 1"),
            ("a IS NOT 1", "a IS NOT 1"),
            ("a IS b AND c", "a IS b AND c"),
            ("a IS DISTINCT FROM b AND c", "a IS DISTINCT FROM b AND c"),
            (
                "a IS NOT DISTINCT FROM -1 OR c",
                "a IS NOT DISTINCT FROM -1 OR c",
            ),
            ("a IS (true)", "a IS (true)"),
            ("a IS \"null\"", "a IS \"null\""),
            ("a + 1 IS b * 2", "a + 1 IS b * 2"),
            ("a IS NULL", "a IS NULL"),
            ("a IS NOT TRUE", "a IS NOT TRUE"),
            ("a ISNULL", "a IS NULL"),
            ("a NOTNULL AND b", "a IS NOT NULL AND b"),
        ] {
            assert_eq!(expr(sql).unwrap().to_string(), read_as, "{sql}");
        }
        for sql in [
            "a = 1 IS 2",
            "a IS 1 IS 2",
            "a GLOB 'x' IS 1",
            "a IS NULL ISNULL",
        ] {
            let err = expr(sql).unwrap_err();
            assert!(err.contains("needs brackets"), "{sql}: {err}");
        }
    }

    #[test]
    fn glob_is_read_as_a_call() {
        for (sql, read_as) in [
            ("a GLOB 'x*'", "GLOB('x*', a)"),
            ("a glob b || c", "GLOB(b || c, a)"),
            ("a NOT GLOB 'x' AND b", "NOT GLOB('x', a) AND b"),
            ("a || b GLOB c", "GLOB(c, a || b)"),
            ("\"glob\" GLOB glob", "GLOB(glob, \"glob\")"),
        ] {
            assert_eq!(expr(sql).unwrap().to_string(), read_as, "{sql}");
        }
        assert!(expr("a \"GLOB\" b").is_err());
        let err = expr("a GLOB b GLOB c").unwrap_err();
        assert!(err.contains("needs brackets"), "{err}");
    }

    #[test]
    fn operators_are_applied_in_the_order_of_sqlite() {
        for (sql, expected) in [
            ("6 | 1 & 3", "((6 | 1) & 3)"),
            ("1 << 2 + 1", "(1 << (2 + 1))"),
            ("1 + 2 << 3 >> 1 | 4", "((((1 + 2) << 3) >> 1) | 4)"),
            ("a & b = c", "((a & b) = c)"),
            ("a -> 'x' = 'y'", "((a -> 'x') = 'y')"),
            ("a || b -> c ->> d", "(((a || b) -> c) ->> d)"),
            ("a -> b * 2", "((a -> b) * 2)"),
            ("~a + 1", "((~a) + 1)"),
            ("~~a", "(~(~a))"),
            ("-~a", "(-(~a))"),
            ("a + 1 IS 2", "((a + 1) IS 2)"),
        ] {
            assert_eq!(grouped(&expr(sql).unwrap()), expected, "{sql}");
        }
        let shift = expr("1 << 2").unwrap();
        assert!(matches!(
            shift,
            Expr::BinaryOp {
                op: BinaryOperator::PGBitwiseShiftLeft,
                ..
            }
        ));
    }
}
