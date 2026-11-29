//! The "new table" form: what it holds and the statement it stands for.

use std::collections::HashSet;

use druid::{Data, Lens};
use ferrous_db::command::SQLCommand;
use ferrous_db::sql_parser::parse_sql;
use ferrous_db::ColumnSchema;

/// Contents of the form.
#[derive(Clone, Data, Debug, Default, Lens, PartialEq)]
pub struct TableForm {
    pub open: bool,
    pub name: String,
    pub columns: String,
    /// Why the last attempt failed. Empty if there is nothing to say.
    pub error: String,
}

/// The CREATE TABLE statement for a table called `name` with `columns`, or
/// what is wrong with them.
///
/// The SQL parser reads the result before it is run, so the form accepts just
/// the names and types the SQL editor can work with afterwards.
pub fn create_table_sql(name: &str, columns: &str) -> Result<String, String> {
    let name = name.trim();
    let columns = columns.trim();
    if name.is_empty() {
        return Err("informe o nome da tabela".to_string());
    }
    if columns.is_empty() {
        return Err("informe ao menos uma coluna, como em: nome TEXT".to_string());
    }

    let sql = format!("CREATE TABLE {} ({})", name, columns);
    match parse_sql(&sql) {
        // The name is not what was typed if part of it was read as SQL.
        Ok(SQLCommand::CreateTable { name: read, .. }) if !is_written_as(name, &read) => {
            Err(format!("o nome de tabela \"{}\" não é válido", name))
        }
        Ok(SQLCommand::CreateTable { columns: read, .. }) => {
            check_columns(columns, &read)?;
            Ok(sql)
        }
        Ok(_) => Err("as colunas não são válidas".to_string()),
        Err(err) => Err(err.to_string()),
    }
}

/// The name of the table that `sql`, from [`create_table_sql`], creates.
pub fn created_table(sql: &str) -> Option<String> {
    match parse_sql(sql) {
        Ok(SQLCommand::CreateTable { name, .. }) => Some(name),
        _ => None,
    }
}

/// Whether `text` is `name`, in quotes or not.
fn is_written_as(text: &str, name: &str) -> bool {
    let quoted = |quote: &str| {
        let doubled = name.replace(quote, &quote.repeat(2));
        format!("{quote}{doubled}{quote}")
    };
    text == name || text == quoted("\"") || text == quoted("`")
}

/// Checks that `read`, the columns the parser got from `text`, are all that
/// was written there.
fn check_columns(text: &str, read: &[ColumnSchema]) -> Result<(), String> {
    let written = split_definitions(text);
    if written.len() != read.len() {
        return Err("há um item na lista que não é uma coluna".to_string());
    }

    let mut names = HashSet::new();
    for (definition, column) in written.iter().zip(read) {
        if !names.insert(&column.name) {
            return Err(format!(
                "a coluna \"{}\" aparece mais de uma vez",
                column.name
            ));
        }
        // A constraint the parser leaves out would be lost without a word.
        let kept = format!("{}{}", column.name, column.data_type);
        if column.constraints.is_empty() && squeeze(definition) != squeeze(&kept) {
            return Err(format!(
                "\"{}\" tem mais do que nome e tipo, o que não é suportado",
                definition.trim()
            ));
        }
    }
    Ok(())
}

/// Splits a column list at its commas, except those inside parentheses.
fn split_definitions(text: &str) -> Vec<&str> {
    let mut depth = 0;
    text.split(|c| {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        c == ',' && depth == 0
    })
    .collect()
}

/// `text` without the spaces, quotes and letter case that do not matter when
/// comparing definitions.
fn squeeze(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '"' | '`'))
        .flat_map(char::to_uppercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrous_db::FerrousDB;

    #[test]
    fn the_form_becomes_a_statement_the_database_runs() {
        let sql = create_table_sql(
            " usuários ",
            " nome TEXT, idade integer ,apelido VARCHAR(20)",
        )
        .unwrap();
        let mut db = FerrousDB::in_memory();
        db.execute_sql(&sql).unwrap();

        let columns: Vec<&str> = db.tables["usuários"]
            .schema
            .iter()
            .map(|column| column.name.as_str())
            .collect();
        assert_eq!(columns, ["nome", "idade", "apelido"]);
    }

    #[test]
    fn empty_fields_are_errors() {
        assert!(create_table_sql("", "a INTEGER").is_err());
        assert!(create_table_sql("  ", "a INTEGER").is_err());
        assert!(create_table_sql("t", "").is_err());
        assert!(create_table_sql("t", " ").is_err());
    }

    #[test]
    fn columns_the_parser_cannot_read_are_errors() {
        for columns in ["a", "a INTEGER,", ",", "a INTEGER, b", "a INTEGER,, b TEXT"] {
            assert!(create_table_sql("t", columns).is_err(), "{}", columns);
        }
    }

    #[test]
    fn names_the_editor_could_not_use_are_errors() {
        for name in [
            "minha tabela",
            "t (x TEXT) --",
            "IF NOT EXISTS t",
            "1t",
            "a;b",
        ] {
            assert!(create_table_sql(name, "a INTEGER").is_err(), "{}", name);
        }
    }

    #[test]
    fn a_name_in_quotes_is_the_name_without_them() {
        for name in ["\"minha tabela\"", "`minha tabela`", "\"a\"\"b\"", "\"t\""] {
            let sql = create_table_sql(name, "a INTEGER").unwrap();
            let mut db = FerrousDB::in_memory();
            db.execute_sql(&sql).unwrap();
            let stored = db.tables.keys().next().unwrap();
            assert!(is_written_as(name, stored) && stored != name, "{}", stored);
        }
        assert!(create_table_sql("\"a\" b", "a INTEGER").is_err());
        assert!(create_table_sql("\"a\".\"b\"", "a INTEGER").is_err());
    }

    #[test]
    fn the_columns_cannot_carry_another_statement() {
        for columns in [
            "a INTEGER); CREATE TABLE u (b INTEGER",
            "a INTEGER) -- ",
            "a INTEGER) AS (SELECT * FROM u",
        ] {
            assert!(create_table_sql("t", columns).is_err(), "{}", columns);
        }
    }

    #[test]
    fn a_column_listed_twice_is_an_error() {
        let err = create_table_sql("t", "a INTEGER, b TEXT, a TEXT").unwrap_err();
        assert!(err.contains("\"a\""), "{}", err);
    }

    /// Either the column gets the constraint or the form refuses it.
    #[test]
    fn a_constraint_is_never_dropped() {
        for columns in [
            "a INTEGER NOT NULL",
            "a INTEGER UNIQUE",
            "a INTEGER PRIMARY KEY",
            "a INTEGER, PRIMARY KEY (a)",
            "b TEXT, a INTEGER CHECK (a IN (1, 2))",
        ] {
            let Ok(sql) = create_table_sql("t", columns) else {
                continue;
            };
            let mut db = FerrousDB::in_memory();
            if db.execute_sql(&sql).is_ok() {
                let schema = &db.tables["t"].schema;
                let column = schema.iter().find(|column| column.name == "a").unwrap();
                assert!(!column.constraints.is_empty(), "{}", columns);
            }
        }
    }
}
