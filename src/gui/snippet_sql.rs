//! Statements the snippet buttons write in the editor.

use ferrous_db::{sql_name, ColumnSchema, Table};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Snippet {
    Select,
    Insert,
    Update,
    Delete,
}

/// A whole statement over `table`, ready to have its values edited. Without a
/// table, made-up names stand for it.
pub fn snippet_sql(snippet: Snippet, table: Option<&Table>) -> String {
    let example = [
        ColumnSchema::new("coluna1".to_string(), "TEXT".to_string()),
        ColumnSchema::new("coluna2".to_string(), "INTEGER".to_string()),
    ];
    let (name, columns) = match table {
        Some(table) if !table.schema.is_empty() => (table.name.as_str(), &table.schema[..]),
        Some(table) => (table.name.as_str(), &example[..]),
        None => ("tabela", &example[..]),
    };
    let name = sql_name(name);

    // A boolean would match about half of the rows.
    let key = columns
        .iter()
        .find(|column| !is_boolean(column))
        .unwrap_or(&columns[0]);
    let condition = format!("{} = {}", sql_name(&key.name), example_value(key));

    match snippet {
        Snippet::Select => format!("SELECT * FROM {};", name),
        Snippet::Insert => {
            let names: Vec<String> = columns
                .iter()
                .map(|column| sql_name(&column.name))
                .collect();
            let values: Vec<&str> = columns.iter().map(example_value).collect();
            format!(
                "INSERT INTO {} ({}) VALUES ({});",
                name,
                names.join(", "),
                values.join(", ")
            )
        }
        Snippet::Update => {
            let target = columns
                .iter()
                .find(|column| column.name != key.name)
                .unwrap_or(key);
            format!(
                "UPDATE {} SET {} = {} WHERE {};",
                name,
                sql_name(&target.name),
                example_value(target),
                condition
            )
        }
        Snippet::Delete => format!("DELETE FROM {} WHERE {};", name, condition),
    }
}

fn is_boolean(column: &ColumnSchema) -> bool {
    column.data_type.to_uppercase().starts_with("BOOL")
}

fn example_value(column: &ColumnSchema) -> &'static str {
    if is_boolean(column) {
        "true"
    } else if column.data_type.to_uppercase().contains("INT") {
        "0"
    } else {
        "'texto'"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrous_db::sql_parser::parse_sql;
    use ferrous_db::FerrousDB;

    const ALL: [Snippet; 4] = [
        Snippet::Select,
        Snippet::Insert,
        Snippet::Update,
        Snippet::Delete,
    ];

    #[test]
    fn every_snippet_is_a_whole_statement() {
        for snippet in ALL {
            let sql = snippet_sql(snippet, None);
            assert!(parse_sql(&sql).is_ok(), "{}", sql);
        }
    }

    #[test]
    fn the_snippets_of_a_table_run_on_it() {
        for columns in [
            "name TEXT, age INTEGER, active BOOLEAN",
            "active BOOLEAN, id INTEGER",
            "active BOOLEAN",
            "id INTEGER",
        ] {
            let mut db = FerrousDB::in_memory();
            db.execute_sql(&format!("CREATE TABLE t ({})", columns))
                .unwrap();
            for snippet in ALL {
                let sql = snippet_sql(snippet, db.tables.get("t"));
                let result = db.execute_sql(&sql);
                assert!(result.is_ok(), "{}: {:?}", sql, result);
            }
        }
    }

    #[test]
    fn values_follow_the_column_types() {
        let table = Table::new(
            "users".to_string(),
            vec![
                ColumnSchema::new("active".to_string(), "BOOLEAN".to_string()),
                ColumnSchema::new("name".to_string(), "TEXT".to_string()),
                ColumnSchema::new("age".to_string(), "INTEGER".to_string()),
            ],
        );
        let sql = |snippet| snippet_sql(snippet, Some(&table));
        assert_eq!(sql(Snippet::Select), "SELECT * FROM users;");
        assert_eq!(
            sql(Snippet::Insert),
            "INSERT INTO users (active, name, age) VALUES (true, 'texto', 0);"
        );
        assert_eq!(
            sql(Snippet::Update),
            "UPDATE users SET active = true WHERE name = 'texto';"
        );
        assert_eq!(
            sql(Snippet::Delete),
            "DELETE FROM users WHERE name = 'texto';"
        );
    }

    #[test]
    fn a_table_without_columns_still_gets_a_statement() {
        let table = Table::new("t".to_string(), Vec::new());
        for snippet in ALL {
            let sql = snippet_sql(snippet, Some(&table));
            assert!(parse_sql(&sql).is_ok(), "{}", sql);
        }
    }
}
