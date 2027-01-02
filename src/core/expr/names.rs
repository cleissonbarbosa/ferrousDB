//! The names of tables and columns, as written in SQL.
//!
//! The quotes around a name are not part of it: `t`, `"t"` and `` `t` `` are
//! one table.

use std::{fmt, sync::OnceLock};

use sqlparser::{ast::ObjectName, keywords::ALL_KEYWORDS};

use crate::core::{db::FerrousDB, error_handling::FerrousDBError};

/// A name in SQL, without the quotes it may be written with.
///
/// FerrousDB has one database and refuses a name in parts such as `main.t`.
/// A dot in quotes is part of a name, so `"main.t"` is one name.
pub(crate) fn plain(name: &ObjectName, what: &str) -> Result<String, FerrousDBError> {
    match name.0.as_slice() {
        [name] => Ok(name.value.clone()),
        _ => Err(schema_before(what, name)),
    }
}

/// Reports a schema before the name of `what` as it was written.
pub(crate) fn schema_before(what: &str, written: impl fmt::Display) -> FerrousDBError {
    FerrousDBError::ParseError(format!(
        "A schema before the name of {what}, as in {written}, is not supported"
    ))
}

/// The name of a table or a column as it has to be written in a statement: in
/// quotes, unless it is read as a name without them.
pub fn sql_name(name: &str) -> String {
    let mut chars = name.chars();
    let is_word = chars
        .next()
        .is_some_and(|first| first.is_alphabetic() || first == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_');
    match is_word && is_read_as_a_name(name) {
        true => name.to_string(),
        false => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

/// What `find` gives for `name` in capitals, which are those of any language.
pub(crate) fn in_capitals<T>(name: &str, find: impl FnOnce(&str) -> T) -> T {
    // Nearly every one is short and in ASCII, and needs no copy on the heap.
    let mut capitals = [0u8; 32];
    if let (true, Some(capitals)) = (name.is_ascii(), capitals.get_mut(..name.len())) {
        capitals.copy_from_slice(name.as_bytes());
        capitals.make_ascii_uppercase();
        if let Ok(capitals) = std::str::from_utf8(capitals) {
            return find(capitals);
        }
    }
    find(&name.to_uppercase())
}

/// Whether a word is an operator of SQLite that is no keyword of the parser:
/// after a value it is read as the operator, so a name of it is quoted.
pub(crate) fn is_operator(word: &str) -> bool {
    ["GLOB", "ISNULL", "NOTNULL"]
        .iter()
        .any(|operator| word.eq_ignore_ascii_case(operator))
}

/// Whether each keyword is read as a name, for those that were asked about.
/// It is the same in upper and lower case, and never changes.
static KNOWN: [OnceLock<bool>; ALL_KEYWORDS.len()] =
    [const { OnceLock::new() }; ALL_KEYWORDS.len()];

/// Whether every statement takes `word` as the name of a table, of a view and
/// of a column. Few keywords cannot be a name, so being one says little. Any other
/// word is nothing but a name.
fn is_read_as_a_name(word: &str) -> bool {
    let keyword = word.to_uppercase();
    // Where a value can be, it is the default of a column.
    if keyword == "DEFAULT" || is_operator(word) {
        return false;
    }
    let Ok(at) = ALL_KEYWORDS.binary_search(&keyword.as_str()) else {
        return true;
    };
    if let Some(known) = KNOWN[at].get() {
        return *known;
    }
    match find_out(word) {
        Ok(is_read) => {
            // Another thread can only have found the same.
            let _ = KNOWN[at].set(is_read);
            is_read
        }
        // It says nothing of the word, so it is asked again the next time. Any
        // name can be in quotes.
        Err(_) => false,
    }
}

/// Finds out whether a keyword is read as a name by using it as one. This is
/// slow: it makes databases and runs statements on them. Fails if the system
/// does, as when it has no thread to read a statement on.
fn find_out(word: &str) -> Result<bool, FerrousDBError> {
    let mut db = FerrousDB::in_memory();
    let all_run = [
        format!("CREATE TABLE {word} ({word} INT, {word}_2 INT UNIQUE)"),
        format!("CREATE INDEX ON {word} ({word})"),
        format!("INSERT INTO {word} ({word}, {word}_2) VALUES (1, 2), (3, 4)"),
        format!("INSERT INTO {word} VALUES (5, 6)"),
        format!("UPDATE {word} SET {word} = 7 WHERE {word} = 1"),
        format!("DELETE FROM {word} WHERE NOT ({word} <> 7) AND {word}_2 = 2"),
        format!(
            "ALTER TABLE {word} RENAME COLUMN {word} TO {word}_3, ADD COLUMN {word} INT, \
             MODIFY COLUMN {word} INT FIRST, MODIFY COLUMN {word}_2 INT AFTER {word}, \
             DROP COLUMN {word}, RENAME COLUMN {word}_3 TO {word}, \
             MODIFY COLUMN {word} INT FIRST, RENAME TO {word}_1"
        ),
        format!("ALTER TABLE {word}_1 RENAME TO {word}"),
        format!("SELECT {word}, {word}_2 FROM {word} WHERE {word} = 3 ORDER BY {word}"),
    ];
    if !all_run_on(&mut db, &all_run)? {
        return Ok(false);
    }
    let all_run = [
        format!("CREATE TABLE {word}_1 (a INT)"),
        format!("CREATE VIEW {word} ({word}) AS SELECT a FROM {word}_1"),
        format!("SELECT {word} FROM {word} WHERE {word} = 3"),
        format!("DROP VIEW {word}"),
    ];
    if !all_run_on(&mut FerrousDB::in_memory(), &all_run)? {
        return Ok(false);
    }
    Ok(db
        .tables
        .get(word)
        .is_some_and(|table| table.schema[0].name == word && table.rows.len() == 2))
}

/// Whether the database accepts all of some statements.
fn all_run_on(db: &mut FerrousDB, statements: &[String]) -> Result<bool, FerrousDBError> {
    for statement in statements {
        match db.execute(statement) {
            Ok(_) => {}
            Err(err @ FerrousDBError::IoError(_)) => return Err(err),
            Err(_) => return Ok(false),
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::parser::limits::{parse_within_limits, parser_error};

    fn read_name(sql: &str) -> String {
        let name = parse_within_limits(sql, |parser| {
            parser.parse_object_name(false).map_err(parser_error)
        });
        plain(&name.unwrap(), "a table").unwrap()
    }

    #[test]
    fn a_name_with_a_schema_is_refused_and_a_dot_in_quotes_is_part_of_one() {
        for written in ["main.t", "\"s\".`t`"] {
            let name = parse_within_limits(written, |parser| {
                parser.parse_object_name(false).map_err(parser_error)
            });
            let err = plain(&name.unwrap(), "a view").unwrap_err().to_string();
            let expected = format!("A schema before the name of a view, as in {written}, is not");
            assert!(err.contains(&expected), "{written}: {err}");
        }
        assert_eq!(read_name("\"main.t\""), "main.t");
    }

    #[test]
    fn a_name_written_for_sql_reads_back_the_same() {
        for (name, written) in [
            ("t", "t"),
            ("_a1", "_a1"),
            ("usuários", "usuários"),
            ("my t", "\"my t\""),
            ("1t", "\"1t\""),
            ("name", "name"),
            ("value", "value"),
            ("primary", "\"primary\""),
            ("not", "\"not\""),
            ("null", "\"null\""),
            ("a`b", "\"a`b\""),
            ("a\"b", "\"a\"\"b\""),
            ("\"my t\"", "\"\"\"my t\"\"\""),
            ("a.b", "\"a.b\""),
            ("isnull", "\"isnull\""),
            ("NotNull", "\"NotNull\""),
            ("Glob", "\"Glob\""),
            ("isnull_2", "isnull_2"),
        ] {
            assert_eq!(sql_name(name), written);
            assert_eq!(read_name(written), name);
        }
    }

    /// What is kept of a keyword is for all the ways to write it.
    #[test]
    fn a_word_is_written_the_same_way_in_upper_and_lower_case() {
        // Other letters that are those of a keyword in upper case.
        let words = ["croß", "ıd", "ſelect", "ﬁrst", "laſt", "ıntersect"];
        for word in words {
            let keyword = word.to_uppercase();
            assert!(
                ALL_KEYWORDS.contains(&keyword.as_str()),
                "{word} is no keyword"
            );
        }
        let spellings = ALL_KEYWORDS.iter().flat_map(|word| {
            let lower = word.to_lowercase();
            let mut mixed = lower.clone();
            mixed[..1].make_ascii_uppercase();
            [word.to_string(), lower, mixed]
        });
        for spelling in spellings.chain(words.map(String::from)) {
            let is_word = spelling.chars().all(|c| c.is_alphanumeric() || c == '_');
            if !is_word || spelling.to_uppercase() == "DEFAULT" {
                continue;
            }
            let written = match find_out(&spelling).unwrap() {
                true => spelling.clone(),
                false => format!("\"{spelling}\""),
            };
            // The first time may be the one that finds it out.
            assert_eq!(sql_name(&spelling), written);
            assert_eq!(sql_name(&spelling), written);
        }
    }

    #[test]
    fn a_keyword_is_found_out_about_once() {
        for (word, written) in [("id", "id"), ("ID", "ID"), ("select", "\"select\"")] {
            sql_name(word);
            let keyword = word.to_uppercase();
            let at = ALL_KEYWORDS.binary_search(&keyword.as_str()).unwrap();
            assert!(KNOWN[at].get().is_some(), "{word}");
            // Finding out takes a third of a millisecond at best, so this
            // would take half a minute.
            let started = std::time::Instant::now();
            for _ in 0..100_000 {
                assert_eq!(sql_name(word), written);
            }
            assert!(started.elapsed().as_secs() < 10, "{word}");
        }
    }

    #[test]
    fn threads_that_ask_at_once_are_told_the_same() {
        let words = ["value", "table", "month", "from", "level"];
        std::thread::scope(|scope| {
            let asked = (0..8).map(|_| scope.spawn(|| words.map(sql_name)));
            for asked in asked.collect::<Vec<_>>() {
                let written = asked.join().unwrap();
                assert_eq!(written, words.map(sql_name));
                assert_eq!(written[1], "\"table\"");
            }
        });
    }

    #[test]
    fn every_word_can_be_a_table_and_a_column_once_written_for_sql() {
        // The search for a keyword needs it.
        assert!(ALL_KEYWORDS.is_sorted());
        for word in ALL_KEYWORDS {
            let name = sql_name(word);
            let mut db = FerrousDB::in_memory();
            for statement in [
                format!("CREATE TABLE {name} ({name} INT, other INT)"),
                format!("CREATE INDEX ON {name} ({name})"),
                format!("INSERT INTO {name} ({name}, other) VALUES (1, 2), (3, 4)"),
                format!("UPDATE {name} SET {name} = 5 WHERE {name} = 1"),
                format!("ALTER TABLE {name} RENAME COLUMN {name} TO x, RENAME TO x"),
                format!("ALTER TABLE x RENAME TO {name}, RENAME COLUMN x TO {name}"),
                format!(
                    "ALTER TABLE {name} MODIFY COLUMN {name} INT, ADD COLUMN y INT AFTER {name}"
                ),
                format!("DELETE FROM {name} WHERE NOT ({name} <> 5) AND other = 2"),
                format!("SELECT {name}, other FROM {name} WHERE {name} = 3 ORDER BY {name}"),
            ] {
                db.execute(&statement)
                    .unwrap_or_else(|err| panic!("{}: {}", statement, err));
            }
            assert_eq!(db.tables[*word].rows.len(), 1, "{}", word);
        }
    }
}
