//! The files of sqllogictest, read as its own program reads them.
//!
//! A file is a list of records, with a blank line between them:
//!
//! ```text
//! statement ok
//! CREATE TABLE t1(a INTEGER)
//!
//! onlyif mysql
//! query I rowsort label-1
//! SELECT a DIV 2 FROM t1
//! ----
//! 3 values hashing to 0123456789abcdef0123456789abcdef
//! ```

/// One statement, and what it has to give.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    /// The line it starts at, from 1.
    pub line: usize,
    pub sql: String,
    pub expected: Expected,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expected {
    /// `statement ok`
    Runs,
    /// `statement error`
    Fails,
    /// `query`
    Rows {
        types: Vec<Type>,
        sort: Sort,
        answer: Answer,
    },
}

/// What a column is written as, whatever the type of its values.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Type {
    Text,
    Integer,
    Real,
}

/// How the values are put in order before they are compared.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Sort {
    No,
    Rows,
    Values,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// Each value, row by row.
    Values(Vec<String>),
    /// `30 values hashing to 3c13dee48d9356ae19af2515e05e6b54`
    Hash { values: usize, md5: String },
}

/// The records of `text` that are for `engine`: `skipif` and `onlyif` name
/// the engines that a record is not for, or is only for.
pub fn records(text: &str, engine: &str) -> Result<Vec<Record>, String> {
    let mut records = Vec::new();
    // A line that starts with `#` is as if it was not there, also inside a
    // record. The blank ones end a record.
    let mut lines = text
        .lines()
        .enumerate()
        .map(|(index, line)| (index + 1, line))
        .filter(|(_, line)| !line.starts_with('#'))
        .map(|(number, line)| {
            let blank = line.trim().is_empty();
            (number, if blank { "" } else { line })
        });
    while let Some((number, first)) = lines.next() {
        if first.is_empty() {
            continue;
        }
        let record: Vec<&str> = lines
            .by_ref()
            .map(|(_, line)| line)
            .take_while(|line| !line.is_empty())
            .collect();
        let mut record = std::iter::once(first).chain(record);
        let mut wanted = true;
        let header = loop {
            let Some(line) = record.next() else {
                return Err(format!("line {number}: nothing after skipif or onlyif"));
            };
            let mut words = line.split_whitespace();
            match (words.next(), words.next()) {
                (Some("skipif"), Some(name)) => wanted &= !name.eq_ignore_ascii_case(engine),
                (Some("onlyif"), Some(name)) => wanted &= name.eq_ignore_ascii_case(engine),
                _ => break line,
            }
        };
        let words: Vec<&str> = header.split_whitespace().collect();
        if !wanted {
            continue;
        }
        let expected = match words.as_slice() {
            ["hash-threshold", ..] => continue,
            ["halt", ..] => break,
            ["statement", "ok", ..] => Expected::Runs,
            ["statement", "error", ..] => Expected::Fails,
            ["query", types, rest @ ..] => {
                let types = types.chars().map(|letter| match letter {
                    'T' => Ok(Type::Text),
                    'I' => Ok(Type::Integer),
                    'R' => Ok(Type::Real),
                    _ => Err(format!("line {number}: no type is called {letter:?}")),
                });
                Expected::Rows {
                    types: types.collect::<Result<_, _>>()?,
                    sort: match rest.first() {
                        None | Some(&"nosort") => Sort::No,
                        Some(&"rowsort") => Sort::Rows,
                        Some(&"valuesort") => Sort::Values,
                        Some(sort) => return Err(format!("line {number}: cannot sort by {sort}")),
                    },
                    answer: Answer::Values(Vec::new()),
                }
            }
            _ => return Err(format!("line {number}: what is {header:?}?")),
        };
        let body: Vec<&str> = record.collect();
        records.push(match expected {
            Expected::Rows { types, sort, .. } => {
                let end = body.iter().position(|line| *line == "----");
                let (sql, answer) = match end {
                    Some(end) => (&body[..end], &body[end + 1..]),
                    None => (&body[..], &[][..]),
                };
                Record {
                    line: number,
                    sql: sql.join("\n"),
                    expected: Expected::Rows {
                        types,
                        sort,
                        answer: read_answer(answer),
                    },
                }
            }
            expected => Record {
                line: number,
                sql: body.join("\n"),
                expected,
            },
        });
    }
    Ok(records)
}

fn read_answer(lines: &[&str]) -> Answer {
    if let [line] = lines {
        let words: Vec<&str> = line.split_whitespace().collect();
        if let [values, "values", "hashing", "to", md5] = words.as_slice() {
            if let Ok(values) = values.parse() {
                return Answer::Hash {
                    values,
                    md5: md5.to_string(),
                };
            }
        }
    }
    Answer::Values(lines.iter().map(|line| line.to_string()).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(types: &[Type], sort: Sort, answer: Answer) -> Expected {
        Expected::Rows {
            types: types.to_vec(),
            sort,
            answer,
        }
    }

    #[test]
    fn each_kind_of_record() {
        let text = "\
# A comment, and how long a result is before it is written as a hash.
hash-threshold 8

statement ok
CREATE TABLE t(
# between the lines of a statement
  a INTEGER)

statement error
SELECT nope


query IR rowsort label-1
SELECT a, a * 1.5
FROM t
----
1
1.500

query T
SELECT 'x'
----
30 values hashing to 3c13dee48d9356ae19af2515e05e6b54

query I nosort
SELECT a FROM t WHERE 1 = 0
----
";
        let records = records(text, "sqlite").unwrap();
        let got: Vec<(usize, &str, &Expected)> = records
            .iter()
            .map(|record| (record.line, record.sql.as_str(), &record.expected))
            .collect();
        let values = ["1", "1.500"].map(str::to_string).to_vec();
        let hash = Answer::Hash {
            values: 30,
            md5: "3c13dee48d9356ae19af2515e05e6b54".to_string(),
        };
        assert_eq!(
            got,
            [
                (4, "CREATE TABLE t(\n  a INTEGER)", &Expected::Runs),
                (9, "SELECT nope", &Expected::Fails),
                (
                    13,
                    "SELECT a, a * 1.5\nFROM t",
                    &query(
                        &[Type::Integer, Type::Real],
                        Sort::Rows,
                        Answer::Values(values)
                    )
                ),
                (20, "SELECT 'x'", &query(&[Type::Text], Sort::No, hash)),
                (
                    25,
                    "SELECT a FROM t WHERE 1 = 0",
                    &query(&[Type::Integer], Sort::No, Answer::Values(Vec::new()))
                ),
            ]
        );
    }

    #[test]
    fn a_record_for_other_engines_is_left_out() {
        let text = "\
onlyif mysql # DIV is an integer division
query I rowsort
SELECT 7 DIV 2
----
3

skipif mysql # not the same there
skipif postgresql
statement ok
SELECT 7 / 2

skipif SQLite
statement ok
SELECT 1
";
        let sql = |engine: &str| -> Vec<String> {
            let records = records(text, engine).unwrap();
            records.into_iter().map(|record| record.sql).collect()
        };
        assert_eq!(sql("sqlite"), ["SELECT 7 / 2"]);
        assert_eq!(sql("mysql"), ["SELECT 7 DIV 2", "SELECT 1"]);
    }

    #[test]
    fn nothing_is_read_after_halt_and_the_unknown_is_an_error() {
        let text = "statement ok\nSELECT 1\n\nhalt\n\nstatement ok\nSELECT 2\n";
        assert_eq!(records(text, "sqlite").unwrap().len(), 1);
        for wrong in ["statement maybe\nSELECT 1\n", "query X\nSELECT 1\n", "what"] {
            assert!(records(wrong, "sqlite").is_err(), "{wrong:?}");
        }
    }
}
