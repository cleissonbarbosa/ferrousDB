//! Running one SQL statement and turning its outcome into something to show.

use ferrous_db::{FerrousDB, Output};

use crate::grid::Grid;

/// What a statement produced, for the result area.
#[derive(Debug, PartialEq)]
pub struct Outcome {
    pub message: String,
    pub failed: bool,
    /// The rows of a SELECT.
    pub grid: Option<Grid>,
}

impl Outcome {
    pub fn error(err: impl std::fmt::Display) -> Self {
        Outcome {
            message: format!("Erro: {}", err),
            failed: true,
            grid: None,
        }
    }
}

/// Runs `sql`, one statement, on `db`.
pub fn run_statement(db: &mut FerrousDB, sql: &str) -> Outcome {
    if sql.trim().is_empty() {
        return Outcome::error("digite um comando SQL");
    }
    match db.execute(sql) {
        Ok(Output::Rows(result)) => Outcome {
            message: match result.rows.len() {
                1 => "1 linha selecionada".to_string(),
                count => format!("{} linhas selecionadas", count),
            },
            failed: false,
            grid: Some(Grid::from_result(&result)),
        },
        Ok(other) => Outcome {
            message: other.to_string(),
            failed: false,
            grid: None,
        },
        Err(err) => Outcome::error(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempDir;

    /// Runs `sql`, which must succeed.
    fn run(db: &mut FerrousDB, sql: &str) -> Outcome {
        let outcome = run_statement(db, sql);
        assert!(!outcome.failed, "{}: {}", sql, outcome.message);
        outcome
    }

    fn rows(db: &mut FerrousDB, sql: &str) -> Vec<Vec<String>> {
        run(db, sql).grid.expect("a SELECT has a grid").rows
    }

    fn users_db(mut db: FerrousDB) -> FerrousDB {
        for sql in [
            "CREATE TABLE users (name TEXT, age INTEGER, active BOOLEAN)",
            "INSERT INTO users (name, age, active) VALUES ('Alice', 30, true)",
            "INSERT INTO users (age, name) VALUES (22, 'João')",
            "INSERT INTO users (active, age, name) VALUES (false, 41, 'Carla')",
        ] {
            run(&mut db, sql);
        }
        db
    }

    #[test]
    fn select_returns_its_rows_in_the_schema_order() {
        let mut db = users_db(FerrousDB::in_memory());
        let outcome = run(&mut db, "SELECT * FROM users ORDER BY name DESC;");

        assert_eq!(outcome.message, "3 linhas selecionadas");
        let grid = outcome.grid.unwrap();
        assert_eq!(grid.columns, ["name", "age", "active"]);
        assert_eq!(
            grid.rows,
            [
                ["João", "22", "NULL"],
                ["Carla", "41", "false"],
                ["Alice", "30", "true"],
            ]
        );
    }

    #[test]
    fn select_shows_only_the_rows_its_where_selects() {
        let mut db = users_db(FerrousDB::in_memory());
        assert_eq!(
            rows(
                &mut db,
                "SELECT * FROM users WHERE age > 25 AND name != 'Carla'"
            ),
            [["Alice", "30", "true"]]
        );
        let none = run(&mut db, "SELECT * FROM users WHERE age > 99");
        assert_eq!(none.message, "0 linhas selecionadas");
        // The header is still worth showing.
        assert_eq!(none.grid.unwrap().columns.len(), 3);
    }

    #[test]
    fn select_shows_the_page_limit_and_offset_ask_for() {
        let mut db = users_db(FerrousDB::in_memory());
        assert_eq!(
            rows(&mut db, "SELECT * FROM users LIMIT 1 OFFSET 2"),
            [["Carla", "41", "false"]]
        );
    }

    #[test]
    fn select_shows_only_the_columns_it_names() {
        let mut db = users_db(FerrousDB::in_memory());
        let outcome = run(
            &mut db,
            "SELECT age AS idade, name FROM users ORDER BY age LIMIT 2",
        );
        let grid = outcome.grid.unwrap();
        assert_eq!(grid.columns, ["idade", "name"]);
        assert_eq!(grid.rows, [["22", "João"], ["30", "Alice"]]);

        assert_eq!(
            rows(
                &mut db,
                "SELECT COUNT(*) FROM users WHERE active IS NOT NULL"
            ),
            [["2"]]
        );
    }

    #[test]
    fn select_has_no_hidden_limit() {
        let mut db = FerrousDB::in_memory();
        run(&mut db, "CREATE TABLE n (a INTEGER)");
        for i in 0..1001 {
            run(&mut db, &format!("INSERT INTO n (a) VALUES ({})", i));
        }
        assert_eq!(rows(&mut db, "SELECT * FROM n").len(), 1001);
    }

    #[test]
    fn other_statements_keep_the_message_of_the_database() {
        let mut db = users_db(FerrousDB::in_memory());
        let outcome = run(&mut db, "DELETE FROM users WHERE name = 'Alice'");
        assert_eq!(outcome.grid, None);
        assert!(outcome.message.contains("users"), "{}", outcome.message);
        assert_eq!(rows(&mut db, "SELECT * FROM users").len(), 2);
    }

    #[test]
    fn errors_are_reported_and_change_nothing() {
        let mut db = users_db(FerrousDB::in_memory());
        let before = rows(&mut db, "SELECT * FROM users");
        for sql in [
            "",
            "  \n",
            "SELEC * FROM users",
            "SELECT * FROM nowhere",
            "SELECT * FROM users WHERE nothing = 1",
            "INSERT INTO users (name) VALUES (1)",
            "CREATE TABLE users (a INTEGER)",
            "DELETE FROM users; DELETE FROM users",
        ] {
            let outcome = run_statement(&mut db, sql);
            assert!(outcome.failed, "{}", sql);
            assert!(outcome.message.starts_with("Erro: "), "{}", outcome.message);
            assert_eq!(outcome.grid, None);
        }
        assert_eq!(rows(&mut db, "SELECT * FROM users"), before);
    }

    #[test]
    fn every_statement_reaches_the_log() {
        let dir = TempDir::new();
        let mut db = users_db(FerrousDB::open(dir.join("data.ferrous")).unwrap());
        run(&mut db, "SELECT * FROM users WHERE age = 30");

        let log = std::fs::read_to_string(dir.join("ferrousdb.log")).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 5, "{}", log);
        assert!(lines[0].contains("CREATE TABLE users"), "{}", log);
        assert!(lines[4].contains("SelectFrom"), "{}", log);
    }
}
