use serde::{Deserialize, Serialize};

use super::{
    constraints::column_from_text, error_handling::FerrousDBError, names::sql_name, row::Row,
};

/// The name stored for a column type, accepting the usual SQL spellings
/// (`INT`, `varchar(50)`, `bool`, ...). `None` for a type there are no values
/// for.
pub(crate) fn canonical_type(declared: &str) -> Option<&'static str> {
    let base = declared.split('(').next().unwrap_or(declared);
    match base.trim().to_uppercase().as_str() {
        "INTEGER" | "INT" | "BIGINT" | "SMALLINT" => Some("INTEGER"),
        "TEXT" | "VARCHAR" | "CHAR" | "STRING" => Some("TEXT"),
        "BOOLEAN" | "BOOL" => Some("BOOLEAN"),
        _ => None,
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Constraint {
    NotNull,
    Unique,
    PrimaryKey,
    ForeignKey {
        ref_table: String,
        ref_column: String,
    },
    Check(String), // Expression to check
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ColumnSchema {
    pub name: String,
    pub data_type: String,
    pub constraints: Vec<Constraint>,
}

impl Constraint {
    /// The constraint as it has to be written in a statement, with its names
    /// in quotes when they need them.
    pub fn to_sql(&self) -> String {
        match self {
            Constraint::ForeignKey {
                ref_table,
                ref_column,
            } => format!(
                "REFERENCES {} ({})",
                sql_name(ref_table),
                sql_name(ref_column)
            ),
            other => other.to_string(),
        }
    }
}

/// Writes the constraint the way it is written in a `CREATE TABLE`.
impl std::fmt::Display for Constraint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Constraint::NotNull => write!(f, "NOT NULL"),
            Constraint::Unique => write!(f, "UNIQUE"),
            Constraint::PrimaryKey => write!(f, "PRIMARY KEY"),
            Constraint::ForeignKey {
                ref_table,
                ref_column,
            } => write!(f, "REFERENCES {} ({})", ref_table, ref_column),
            Constraint::Check(condition) => write!(f, "CHECK ({})", condition),
        }
    }
}

impl ColumnSchema {
    pub fn new(name: String, data_type: String) -> Self {
        ColumnSchema {
            name,
            data_type,
            constraints: Vec::new(),
        }
    }

    pub fn with_constraints(name: String, data_type: String, constraints: Vec<Constraint>) -> Self {
        ColumnSchema {
            name,
            data_type,
            constraints,
        }
    }

    /// The column as it has to be written in a statement, with its names in
    /// quotes when they need them.
    pub fn to_sql(&self) -> String {
        let mut sql = format!("{} {}", sql_name(&self.name), self.data_type);
        for constraint in &self.constraints {
            sql.push(' ');
            sql.push_str(&constraint.to_sql());
        }
        sql
    }
}

impl std::fmt::Display for ColumnSchema {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.name, self.data_type)?;
        for constraint in &self.constraints {
            write!(f, " {}", constraint)?;
        }
        Ok(())
    }
}

/// Reads a column as written in a `CREATE TABLE`, such as
/// `age INTEGER NOT NULL`.
impl std::str::FromStr for ColumnSchema {
    type Err = FerrousDBError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        column_from_text(s)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
/// Represents a table in the database.
pub struct Table {
    /// The name of the table.
    pub name: String,
    /// The columns of the table.
    pub schema: Vec<ColumnSchema>,
    /// The rows of the table.
    pub rows: Vec<Row>,
}

impl Table {
    pub fn new(name: String, schema: Vec<ColumnSchema>) -> Self {
        Table {
            name,
            schema,
            rows: Vec::new(),
        }
    }

    pub fn get_page(&self, mut page_number: usize, page_size: usize) -> Option<Vec<&Row>> {
        if page_number > self.total_pages(page_size) {
            return None;
        }

        // if page_number < 0 {
        //     return Some(self.rows.iter().collect());
        // }

        if page_number == 0 {
            println!("WARN: Page start with 1 not 0");
            page_number = 1;
        }

        let start = (page_number - 1) * page_size;
        let end = start + page_size;
        Some(self.rows[start..end.min(self.rows.len())].iter().collect())
    }

    pub fn total_pages(&self, page_size: usize) -> usize {
        // A page size of zero (`LIMIT 0`) holds no rows, so there are no pages.
        if page_size == 0 {
            return 0;
        }
        self.rows.len().div_ceil(page_size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, data_type: &str, constraints: Vec<Constraint>) -> ColumnSchema {
        ColumnSchema::with_constraints(name.to_string(), data_type.to_string(), constraints)
    }

    #[test]
    fn a_column_is_read_with_its_constraints_and_written_back() {
        let foreign_key = Constraint::ForeignKey {
            ref_table: "teams".to_string(),
            ref_column: "id".to_string(),
        };
        let check = Constraint::Check("age >= 18 AND age <> 99".to_string());
        for (text, expected) in [
            ("nome TEXT", column("nome", "TEXT", vec![])),
            ("nome VARCHAR(50)", column("nome", "VARCHAR(50)", vec![])),
            (
                "id INTEGER PRIMARY KEY",
                column("id", "INTEGER", vec![Constraint::PrimaryKey]),
            ),
            (
                "email TEXT NOT NULL UNIQUE",
                column(
                    "email",
                    "TEXT",
                    vec![Constraint::NotNull, Constraint::Unique],
                ),
            ),
            (
                "age INTEGER CHECK (age >= 18 AND age <> 99) REFERENCES teams (id)",
                column("age", "INTEGER", vec![check, foreign_key]),
            ),
        ] {
            assert_eq!(text.parse::<ColumnSchema>().unwrap(), expected);
            assert_eq!(expected.to_string(), text);
        }
        assert_eq!(
            "  id int primary key ".parse::<ColumnSchema>().unwrap(),
            column("id", "INT", vec![Constraint::PrimaryKey])
        );
    }

    #[test]
    fn a_column_that_cannot_be_kept_as_written_is_an_error() {
        for text in [
            "",
            "nome",
            "nome TEXT NOT",
            "nome TEXT PRIMARY",
            "nome TEXT NOTNULL",
            "nome TEXT DEFAULT 'x'",
            "nome TEXT, idade INTEGER",
        ] {
            assert!(text.parse::<ColumnSchema>().is_err(), "{}", text);
        }
    }
}
