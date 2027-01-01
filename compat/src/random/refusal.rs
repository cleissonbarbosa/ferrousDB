//! The refusals of FerrousDB that are part of its design: where it fails a
//! statement that SQLite runs, on purpose and as `docs/sql.md` says. Any other
//! refusal of what SQLite runs is a finding.
//!
//! A refusal is told by its message, once what wraps it is taken off: the
//! trigger it was in, the CHECK, generated column or index whose value could
//! not be computed. What the generator should never write, such as a value of
//! another type for a column, a NULL key or a column of a view with no type,
//! is not here: it would hide a wrong type or a wrong constraint.

use std::fmt;

/// A refusal that FerrousDB makes on purpose, where SQLite gives a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Refusal {
    /// `docs/sql.md`, Expressions: a CAST of a text that is not a number is
    /// an error. SQLite takes the number at the start of the text, or 0.
    CastOfText,
    /// `docs/sql.md`, Expressions: CAST does not round, so `CAST(2.5 AS
    /// INTEGER)` is an error, and so is a CAST to REAL of an integer that a
    /// REAL cannot hold exactly. SQLite rounds.
    CastRounds,
    /// `docs/sql.md`, Expressions: an INTEGER that does not fit 64 bits is an
    /// error. SQLite gives a REAL. A `SUM` of integers that does not fit is an
    /// error in both, but SQLite does not see it in a view whose groups it
    /// leaves out first.
    IntegerOverflow,
}

impl Refusal {
    pub const ALL: [Refusal; 3] = [
        Refusal::CastOfText,
        Refusal::CastRounds,
        Refusal::IntegerOverflow,
    ];

    /// The deliberate refusal that FerrousDB's message `message` is, if it is
    /// one.
    pub fn of(message: &str) -> Option<Refusal> {
        if let Some((sum, total)) = message
            .strip_prefix("Parse error: SUM(")
            .and_then(|sum| sum.split_once(") does not fit an INTEGER: "))
        {
            let fits = total.parse::<i128>().map(i64::try_from);
            return (!sum.is_empty() && matches!(fits, Ok(Err(_))))
                .then_some(Refusal::IntegerOverflow);
        }
        let error = evaluation(message)?;
        if let Some(read) = error
            .strip_suffix(" cannot be read as INTEGER")
            .or_else(|| error.strip_suffix(" cannot be read as REAL"))
        {
            // Casting from text takes priority over any phrase in the value.
            return if read.starts_with('"') && read.ends_with('"') {
                Some(Refusal::CastOfText)
            } else if read.parse::<f64>().is_ok() {
                Some(Refusal::CastRounds)
            } else {
                None
            };
        }
        let expr = error.strip_suffix(" does not fit an INTEGER")?;
        let integer = |text: &str| text.parse::<i64>().is_ok();
        let value = expr
            .strip_prefix("ABS(")
            .or_else(|| expr.strip_prefix("-("));
        if let Some(value) = value.and_then(|value| value.strip_suffix(')')) {
            return integer(value).then_some(Refusal::IntegerOverflow);
        }
        let mut parts = expr.split_whitespace();
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some(a), Some("+" | "-" | "*" | "/"), Some(b), None) if integer(a) && integer(b) => {
                Some(Refusal::IntegerOverflow)
            }
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Refusal::CastOfText => "a CAST of a text that is not a number",
            Refusal::CastRounds => "a CAST that would round",
            Refusal::IntegerOverflow => "an INTEGER that does not fit 64 bits",
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// An evaluation message without its specific trigger, CHECK, generated
/// column or index wrappers.
fn evaluation(message: &str) -> Option<&str> {
    let mut core = message.trim();
    while let Some((inside, _)) = core.strip_suffix("')").and_then(|rest| {
        rest.rsplit_once(" (in trigger '")
            .or_else(|| rest.rsplit_once(" (in index '"))
    }) {
        core = inside;
    }
    core = if let Some(check) = core.strip_prefix("Constraint violation: CHECK ") {
        after_check(check)?
    } else {
        core.strip_prefix("Evaluation error: ")?
    };

    loop {
        let inner = core
            .strip_prefix("Column '")
            .and_then(|text| text.split_once("' cannot be generated: "))
            .or_else(|| {
                core.strip_prefix("Index '")?
                    .split_once("' has no place for a row: ")
            });
        let Some((_, reason)) = inner else {
            return Some(core);
        };
        core = reason;
    }
}

/// The separator following the CHECK expression is outside its quoted SQL.
fn after_check(text: &str) -> Option<&str> {
    let mut quote = None;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        match quote {
            Some(delimiter) if ch == delimiter => {
                if chars.next_if(|&(_, next)| next == delimiter).is_none() {
                    quote = None;
                }
            }
            Some(_) => {}
            None if matches!(ch, '\'' | '"' | '`') => quote = Some(ch),
            None => {
                if let Some(rest) =
                    text[at..].strip_prefix(" cannot be evaluated: Evaluation error: ")
                {
                    return Some(rest);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deliberate_refusals_are_told_by_their_messages() {
        for (message, refusal) in [
            (
                "Evaluation error: \"abc\" cannot be read as INTEGER",
                Refusal::CastOfText,
            ),
            (
                "Evaluation error: \" 4\" cannot be read as REAL (in trigger 'g3')",
                Refusal::CastOfText,
            ),
            (
                "Evaluation error: \"text cannot be evaluated: still text\" cannot be read as INTEGER",
                Refusal::CastOfText,
            ),
            (
                "Evaluation error: \"text does not fit an INTEGER\" cannot be read as INTEGER",
                Refusal::CastOfText,
            ),
            (
                "Constraint violation: CHECK a = CAST('x cannot be evaluated: Evaluation error: x' AS INTEGER) \
                 cannot be evaluated: Evaluation error: \"x cannot be evaluated: Evaluation error: x\" cannot be read as INTEGER",
                Refusal::CastOfText,
            ),
            (
                "Evaluation error: -2.5 cannot be read as INTEGER",
                Refusal::CastRounds,
            ),
            (
                "Evaluation error: 9007199254740993 cannot be read as REAL",
                Refusal::CastRounds,
            ),
            (
                "Evaluation error: 22 * 9223372036854775785 does not fit an INTEGER",
                Refusal::IntegerOverflow,
            ),
            (
                "Evaluation error: 9223372036854775807 * 10 does not fit an INTEGER (in index 'i12')",
                Refusal::IntegerOverflow,
            ),
            (
                "Constraint violation: CHECK a > CAST('x' AS INTEGER) cannot be evaluated: \
                 Evaluation error: \"x\" cannot be read as INTEGER",
                Refusal::CastOfText,
            ),
            (
                "Evaluation error: Column 'g' cannot be generated: 3 * 9223372036854775807 \
                 does not fit an INTEGER (in trigger 'g1') (in trigger 'g2')",
                Refusal::IntegerOverflow,
            ),
            (
                "Parse error: SUM(c1) does not fit an INTEGER: -18446744073709551614",
                Refusal::IntegerOverflow,
            ),
            (
                "Evaluation error: Index 'i4' has no place for a row: -(-9223372036854775808) \
                 does not fit an INTEGER",
                Refusal::IntegerOverflow,
            ),
        ] {
            assert_eq!(Refusal::of(message), Some(refusal), "{message}");
        }
    }

    #[test]
    fn other_refusals_are_findings() {
        for message in [
            "Type mismatch for column 'k'",
            "Constraint violation: PRIMARY KEY constraint failed: id (in trigger 'g2')",
            "Constraint violation: FOREIGN KEY constraint failed: b references t14.id \
             (in trigger 'g19')",
            "Parse error: Column c0 of view 'v2' has no type: give it one with CAST",
            "Evaluation error: Column 'g' cannot be generated: Type mismatch for column 'g'",
            "Parse error: Unknown function round",
            "Evaluation error: x cannot be read as INTEGER",
            "Evaluation error: unrelated text does not fit an INTEGER",
            "Parse error: SUM(c1) does not fit an INTEGER: 12",
            "Parse error: Type mismatch for column 'SUM(c1)'",
        ] {
            assert_eq!(Refusal::of(message), None, "{message}");
        }
    }
}
