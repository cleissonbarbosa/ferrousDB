use std::collections::HashMap;

use super::{
    constraints::column_from_text,
    error_handling::FerrousDBError,
    generated,
    names::sql_name,
    row::{DataType, Real, Row, Slot, ROW_ID},
};

/// The name stored for a column type, accepting the usual SQL spellings
/// (`INT`, `varchar(50)`, `bool`, ...). `None` for a type there are no values
/// for.
///
/// A length in brackets is read and dropped. What follows it is not: it says
/// what the column holds, as in the array `VARCHAR(10)[]` and in
/// `INT(11) UNSIGNED`, so a type with anything there is not one of these.
pub(crate) fn canonical_type(declared: &str) -> Option<&'static str> {
    let declared = declared.trim();
    let base = match declared.split_once('(') {
        Some((base, length)) => match length.find(')') {
            Some(end) if end + 1 == length.len() => base,
            _ => return None,
        },
        None => declared,
    };
    match base.trim().to_uppercase().as_str() {
        "INTEGER" | "INT" | "BIGINT" | "SMALLINT" => Some("INTEGER"),
        "TEXT" | "VARCHAR" | "CHAR" | "STRING" => Some("TEXT"),
        "BOOLEAN" | "BOOL" => Some("BOOLEAN"),
        "REAL" | "FLOAT" | "DOUBLE" | "DOUBLE PRECISION" => Some("REAL"),
        "BLOB" => Some("BLOB"),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Constraint {
    NotNull,
    Unique,
    PrimaryKey,
    ForeignKey {
        ref_table: String,
        ref_column: String,
    },
    Check(String), // Expression to check
    /// What a row that leaves the column out has in it.
    Default(DataType),
    /// The expression that the values of the column are computed from, as
    /// SQL. It names other columns of the same row, and the column is never
    /// given a value.
    Generated(String),
}

#[derive(Debug, Clone, PartialEq)]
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
            Constraint::Default(value) => write!(f, "DEFAULT {}", value.to_sql()),
            Constraint::Generated(expression) => {
                write!(f, "GENERATED ALWAYS AS ({}) STORED", expression)
            }
        }
    }
}

/// A value as a column of the stored type `data_type` keeps it, if it is one
/// that the column can keep.
pub(crate) fn kept_as(data_type: &str, value: DataType) -> Option<DataType> {
    match (data_type, value) {
        // A whole number is written without a point more often than with one.
        ("REAL", DataType::Integer(number)) => Real::exact(number).map(DataType::Real),
        (data_type, value) => (data_type == value.get_type()).then_some(value),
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

    /// What a row that leaves the column out has in it, unless it is NULL.
    pub fn default_value(&self) -> Option<&DataType> {
        self.constraints
            .iter()
            .find_map(|constraint| match constraint {
                Constraint::Default(value) => Some(value),
                _ => None,
            })
    }

    /// The expression its values are computed from, if it is generated.
    pub fn generated(&self) -> Option<&str> {
        self.constraints
            .iter()
            .find_map(|constraint| match constraint {
                Constraint::Generated(expression) => Some(expression.as_str()),
                _ => None,
            })
    }

    /// The column with the one spelling its type is stored in, with a default
    /// that is of the type, and with the one text there is for the expression
    /// it is generated from.
    pub(crate) fn stored(mut self) -> Result<Self, FerrousDBError> {
        let data_type = canonical_type(&self.data_type)
            .ok_or_else(|| FerrousDBError::UnsupportedType(self.data_type.clone()))?;
        self.data_type = data_type.to_string();
        for constraint in &mut self.constraints {
            match constraint {
                Constraint::Default(value) => {
                    *value = kept_as(data_type, value.clone())
                        .ok_or_else(|| FerrousDBError::TypeMismatch(self.name.clone()))?;
                }
                Constraint::Generated(expression) => {
                    *expression = generated::canonical(expression)?;
                }
                _ => {}
            }
        }
        Ok(self)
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

/// A table of the database.
#[derive(Debug, Clone, PartialEq)]
pub struct Table {
    /// The name of the table.
    pub name: String,
    /// The columns of the table.
    pub schema: Vec<ColumnSchema>,
    /// The rows of the table, in the order of their ids.
    pub rows: Vec<Row>,
    /// The id of the next row that is added. Ids are not used again, unless
    /// what used them is rolled back.
    pub next_id: i64,
    /// Whether it is what a view shows, whose rows have no ids of their own.
    pub(crate) is_view: bool,
}

impl Table {
    pub fn new(name: String, schema: Vec<ColumnSchema>) -> Self {
        Table {
            name,
            schema,
            rows: Vec::new(),
            next_id: 1,
            is_view: false,
        }
    }

    /// Where the column is in the schema, and its values in the rows.
    pub fn position(&self, column: &str) -> Option<usize> {
        self.schema.iter().position(|one| one.name == column)
    }

    /// The value that a row of this table has in a column. There is none if it
    /// is NULL, nor if the table has no such column.
    pub fn value<'a>(&self, row: &'a Row, column: &str) -> Option<&'a DataType> {
        row.get(self.position(column)?)
    }

    /// The values of a row by the name of their column, but for NULL.
    pub fn named(&self, row: &Row) -> HashMap<String, DataType> {
        let values = self.schema.iter().zip(&row.values);
        let values = values.map(|(column, value)| Some((column.name.clone(), value.clone()?)));
        values.flatten().collect()
    }

    /// What a name stands for in the rows: a column or, if there is none, the
    /// id of the row.
    pub(crate) fn slot(&self, name: &str) -> Option<Slot> {
        match self.position(name) {
            Some(position) => Some(Slot::Column(position)),
            None => (name == ROW_ID && !self.is_view).then_some(Slot::RowId),
        }
    }

    /// The stored type of the values at `slot`.
    pub(crate) fn type_at(&self, slot: Slot) -> Option<&'static str> {
        match slot {
            Slot::Column(position) => canonical_type(&self.schema.get(position)?.data_type),
            Slot::RowId => Some("INTEGER"),
        }
    }

    /// The values of a row that leaves all the columns out.
    pub(crate) fn defaults(&self) -> Vec<Option<DataType>> {
        let columns = self.schema.iter();
        columns
            .map(|column| column.default_value().cloned())
            .collect()
    }

    /// The position of the row with this id.
    pub fn row_with_id(&self, id: i64) -> Option<usize> {
        self.rows.binary_search_by_key(&id, |row| row.id).ok()
    }

    /// Adds a row, of values in the order of the schema, without checking
    /// anything. Returns its id.
    ///
    /// The rows that statements add are checked, and
    /// [`FerrousDB::insert_many`](crate::FerrousDB::insert_many) checks them
    /// too.
    pub fn add_row(&mut self, mut values: Vec<Option<DataType>>) -> Result<i64, FerrousDBError> {
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or_else(|| {
            let name = &self.name;
            FerrousDBError::ParseError(format!("Table '{name}' has no more ids for its rows"))
        })?;
        values.resize(self.schema.len(), None);
        self.rows.push(Row { id, values });
        Ok(id)
    }

    /// Values by the name of their column, in the order of the schema.
    pub fn listed(
        &self,
        values: impl IntoIterator<Item = (String, DataType)>,
    ) -> Result<Vec<Option<DataType>>, FerrousDBError> {
        let mut listed = vec![None; self.schema.len()];
        for (column, value) in values {
            match self.position(&column) {
                Some(position) => listed[position] = Some(value),
                None => return Err(FerrousDBError::ColumnNotFound(column)),
            }
        }
        Ok(listed)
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
            (
                "twice INTEGER NOT NULL GENERATED ALWAYS AS (age * 2) STORED",
                column(
                    "twice",
                    "INTEGER",
                    vec![
                        Constraint::NotNull,
                        Constraint::Generated("age * 2".to_string()),
                    ],
                ),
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
            "nome TEXT DEFAULT",
            "nome TEXT DEFAULT outro",
            "nome TEXT DEFAULT 'x' DEFAULT 'y'",
            "nome TEXT GENERATED ALWAYS AS (outro)",
            "nome TEXT GENERATED ALWAYS AS (outro) VIRTUAL",
            "nome TEXT GENERATED ALWAYS AS (outro) STORED DEFAULT 'x'",
            "nome TEXT AS (outro) STORED AS (outro) STORED",
            "nome TEXT GENERATED ALWAYS AS (COUNT(*)) STORED",
            "nome TEXT GENERATED ALWAYS AS IDENTITY",
            "nome TEXT, idade INTEGER",
        ] {
            assert!(text.parse::<ColumnSchema>().is_err(), "{}", text);
        }
    }

    #[test]
    fn a_type_is_stored_under_one_name_whatever_its_length() {
        for (declared, stored) in [
            ("int", "INTEGER"),
            ("INT(11)", "INTEGER"),
            (" varchar (50) ", "TEXT"),
            ("CHAR(10 CHARACTERS)", "TEXT"),
            ("VARCHAR()", "TEXT"),
            ("DOUBLE PRECISION", "REAL"),
            ("FLOAT(10)", "REAL"),
            ("bool", "BOOLEAN"),
            ("BLOB(8)", "BLOB"),
        ] {
            assert_eq!(canonical_type(declared), Some(stored), "{declared}");
        }
        for declared in [
            "",
            "DATE",
            "TEXT[]",
            "VARCHAR(10)[]",
            "VARCHAR(10)[3]",
            "INT(11) UNSIGNED",
            "INT UNSIGNED",
            "INT(11)(2)",
            "INT(",
            "INT)",
            "(INT)",
            "DECIMAL(10,2)",
        ] {
            assert_eq!(canonical_type(declared), None, "{declared}");
        }
    }
}
