//! The names of tables, as written in SQL and as stored.
//!
//! The quotes around a name are not part of it: `t`, `"t"` and `` `t` `` are
//! one table. Earlier versions stored the quotes too, so a table can be under
//! a name such as `"my table"`. Those tables are found without the quotes as
//! well, unless another one has that very name. With the quotes quoted, as in
//! `"""my table"""`, they are found always.

use std::collections::HashMap;

use sqlparser::{ast::ObjectName, keywords::ALL_KEYWORDS, tokenizer::Token};

use super::{
    alter::Alteration,
    db::FerrousDB,
    error_handling::FerrousDBError,
    parser::{
        command::SQLCommand,
        limits::{parse_within_limits, parser_error},
    },
    table::{Constraint, Table},
};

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

/// Whether every statement takes `word` as the name of a table and of a
/// column. Few keywords cannot be a name, so being one says little. Any other
/// word is nothing but a name.
fn is_read_as_a_name(word: &str) -> bool {
    let keyword = word.to_uppercase();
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
    all_run
        && db
            .tables
            .get(word)
            .is_some_and(|table| table.schema[0].name == word && table.rows.len() == 2)
}

impl FerrousDB {
    /// `command` with its tables under the names they are stored by.
    pub(super) fn with_stored_names(&self, mut command: SQLCommand) -> SQLCommand {
        match &mut command {
            SQLCommand::CreateTable { name, columns, .. } => {
                for column in columns {
                    for constraint in &mut column.constraints {
                        match constraint {
                            // A table that references itself has no other name
                            // than the one it is being given.
                            Constraint::ForeignKey { ref_table, .. } if ref_table != name => {
                                *ref_table = stored(&self.tables, ref_table);
                            }
                            _ => {}
                        }
                    }
                }
                *name = stored(&self.tables, name);
            }
            SQLCommand::AlterTable { table, changes } => {
                *table = stored(&self.tables, table);
                for change in changes {
                    match change {
                        Alteration::RenameTable(to) => {
                            let other = stored(&self.tables, to);
                            // It can lose the quotes that are part of its name.
                            if other != *table {
                                *to = other;
                            }
                        }
                        Alteration::AddColumn { column, .. }
                        | Alteration::ModifyColumn { column, .. } => {
                            for constraint in &mut column.constraints {
                                if let Constraint::ForeignKey { ref_table, .. } = constraint {
                                    *ref_table = stored(&self.tables, ref_table);
                                }
                            }
                        }
                        Alteration::RenameColumn { .. } | Alteration::DropColumn(_) => {}
                    }
                }
            }
            SQLCommand::DropTable { name: table, .. }
            | SQLCommand::CreateIndex { table, .. }
            | SQLCommand::InsertInto { table, .. }
            | SQLCommand::DeleteFrom { table, .. }
            | SQLCommand::Update { table, .. } => *table = stored(&self.tables, table),
            SQLCommand::SelectFrom(select) => {
                select.table = stored(&self.tables, &select.table);
            }
            SQLCommand::DropIndex { .. }
            | SQLCommand::Begin
            | SQLCommand::Commit
            | SQLCommand::Rollback => {}
        }
        command
    }
}

/// The name that the table called `name` in SQL is stored under, or `name`
/// itself if there is none.
fn stored(tables: &HashMap<String, Table>, name: &str) -> String {
    if tables.contains_key(name) {
        return name.to_string();
    }
    tables
        .keys()
        .filter(|stored| without_quotes(stored).is_some_and(|plain| plain == name))
        .min()
        .map_or(name, |stored| stored.as_str())
        .to_string()
}

/// A stored name without the quotes that are part of it, if it has any.
fn without_quotes(stored: &str) -> Option<String> {
    if !stored.contains(['"', '`']) {
        return None;
    }
    let name = read_name(stored).ok()?;
    name.as_ref().map(plain)
}

/// The name that `sql` is, or `None` if there is more than a name in it.
fn read_name(sql: &str) -> Result<Option<ObjectName>, FerrousDBError> {
    parse_within_limits(sql, |parser| {
        let name = parser.parse_object_name(false).map_err(parser_error)?;
        Ok((parser.peek_token() == Token::EOF).then_some(name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_quotes_are_seen_through() {
        for (stored, name) in [
            ("\"my t\"", Some("my t")),
            ("`my t`", Some("my t")),
            ("\"a\"\"b\"", Some("a\"b")),
            ("main.\"my t\"", Some("main.my t")),
            ("t", None),
            ("my t", None),
            ("\"open", None),
            ("\"a\" \"b\"", None),
            ("\"", None),
        ] {
            assert_eq!(without_quotes(stored).as_deref(), name, "{}", stored);
        }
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
            assert_eq!(plain(&read_name(written).unwrap().unwrap()), name);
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
