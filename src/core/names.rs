//! The names of tables and columns, as written in SQL.
//!
//! The quotes around a name are not part of it: `t`, `"t"` and `` `t` `` are
//! one table.

use sqlparser::{ast::ObjectName, keywords::ALL_KEYWORDS};

use super::db::FerrousDB;

/// A name in SQL, without the quotes it may be written with.
pub(crate) fn plain(name: &ObjectName) -> String {
    let parts: Vec<&str> = name.0.iter().map(|part| part.value.as_str()).collect();
    parts.join(".")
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

/// Whether every statement takes `word` as the name of a table, of a view and
/// of a column. Few keywords cannot be a name, so being one says little. Any other
/// word is nothing but a name.
fn is_read_as_a_name(word: &str) -> bool {
    let keyword = word.to_uppercase();
    // Where a value can be, it is the default of a column.
    if keyword == "DEFAULT" {
        return false;
    }
    if ALL_KEYWORDS.binary_search(&keyword.as_str()).is_err() {
        return true;
    }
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
    ]
    .iter()
    .all(|statement| db.execute(statement).is_ok());
    let mut other = FerrousDB::in_memory();
    let all_run = all_run
        && [
            format!("CREATE TABLE {word}_1 (a INT)"),
            format!("CREATE VIEW {word} ({word}) AS SELECT a FROM {word}_1"),
            format!("SELECT {word} FROM {word} WHERE {word} = 3"),
            format!("DROP VIEW {word}"),
        ]
        .iter()
        .all(|statement| other.execute(statement).is_ok());
    all_run
        && db
            .tables
            .get(word)
            .is_some_and(|table| table.schema[0].name == word && table.rows.len() == 2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::parser::limits::{parse_within_limits, parser_error};

    fn read_name(sql: &str) -> String {
        let name = parse_within_limits(sql, |parser| {
            parser.parse_object_name(false).map_err(parser_error)
        });
        plain(&name.unwrap())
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
        ] {
            assert_eq!(sql_name(name), written);
            assert_eq!(read_name(written), name);
        }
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
