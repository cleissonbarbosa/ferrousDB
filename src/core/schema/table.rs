use std::collections::HashMap;

use crate::core::{
    constraints::column_from_text,
    defaults,
    error_handling::FerrousDBError,
    generated,
    keys::Keys,
    names::sql_name,
    row::{DataType, Real, Row, Slot, ROW_ID},
    scalar::CURRENT_TIMESTAMP,
};

/// The name stored for a column type, accepting the usual SQL spellings
/// (`INT`, `varchar(50)`, `bool`, ...). `None` for a type there are no values
/// for.
///
/// A length in brackets is read and dropped. What follows it is not: it says
/// what the column holds, as in the array `VARCHAR(10)[]` and in
/// `INT(11) UNSIGNED`, so a type with anything there is not one of these.
pub(crate) fn canonical_type(declared: &str) -> Option<&'static str> {
    // As the catalog has nearly every one.
    for stored in ["INTEGER", "TEXT", "REAL", "BLOB", "BOOLEAN"] {
        if declared == stored {
            return Some(stored);
        }
    }
    let declared = declared.trim();
    let base = match declared.split_once('(') {
        Some((base, length)) => match length.find(')') {
            Some(end) if end + 1 == length.len() => base,
            _ => return None,
        },
        None => declared,
    };
    let base = base.trim();
    // Every insert asks this of each of its values, so a name in ASCII, which
    // nearly every one is, is put in capitals without a copy of it. None of
    // the names is longer than the sixteen bytes of DOUBLE PRECISION.
    let mut capitals = [0u8; 16];
    if base.is_ascii() {
        let capitals = capitals.get_mut(..base.len())?;
        capitals.copy_from_slice(base.as_bytes());
        capitals.make_ascii_uppercase();
        return std::str::from_utf8(capitals).ok().and_then(type_named);
    }
    type_named(&base.to_uppercase())
}

/// The type that a name in capitals is of.
fn type_named(name: &str) -> Option<&'static str> {
    match name {
        "INTEGER" | "INT" | "BIGINT" | "SMALLINT" | "TINYINT" | "INT8" | "MEDIUMINT" => {
            Some("INTEGER")
        }
        "TEXT" | "VARCHAR" | "CHAR" | "CHARACTER" | "NVARCHAR" | "NCHAR" | "CLOB" | "STRING"
        | "DATE" | "DATETIME" | "TIMESTAMP" => Some("TEXT"),
        "BOOLEAN" | "BOOL" => Some("BOOLEAN"),
        "REAL" | "FLOAT" | "DOUBLE" | "DOUBLE PRECISION" => Some("REAL"),
        "BLOB" | "VECTOR" => Some("BLOB"),
        _ => None,
    }
}

/// What a foreign key points to, and what happens to the rows that have one
/// when what they point to changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    pub table: String,
    pub column: String,
    /// When the row it points to is deleted.
    pub on_delete: Action,
    /// When the row it points to is given another value in the column.
    pub on_update: Action,
}

/// What happens to a row whose foreign key would point to nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Action {
    /// The statement is refused.
    #[default]
    Refuse,
    /// The row is deleted, or given the new value.
    Cascade,
    /// Its foreign key becomes NULL.
    SetNull,
}

impl Reference {
    /// One that refuses the statements that would leave it without its row.
    pub fn new(table: impl Into<String>, column: impl Into<String>) -> Self {
        Reference {
            table: table.into(),
            column: column.into(),
            on_delete: Action::default(),
            on_update: Action::default(),
        }
    }

    /// It as it is written after the table and the column it points to.
    fn actions(&self) -> String {
        let events = [("DELETE", self.on_delete), ("UPDATE", self.on_update)];
        let written = events.map(|(event, action)| match action {
            Action::Refuse => String::new(),
            Action::Cascade => format!(" ON {event} CASCADE"),
            Action::SetNull => format!(" ON {event} SET NULL"),
        });
        written.concat()
    }

    /// It as it has to be written in a statement, with its names in quotes
    /// when they need them.
    pub fn to_sql(&self) -> String {
        format!(
            "REFERENCES {} ({}){}",
            sql_name(&self.table),
            sql_name(&self.column),
            self.actions()
        )
    }
}

impl std::fmt::Display for Reference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Reference { table, column, .. } = self;
        write!(f, "REFERENCES {table} ({column}){}", self.actions())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Constraint {
    NotNull,
    Unique,
    PrimaryKey,
    AutoIncrement,
    ForeignKey(Reference),
    Check(String), // Expression to check
    /// What a row that leaves the column out has in it.
    Default(DataType),
    /// The expression that computes it for each row, as SQL, when it is not
    /// always the same: `LOWER(HEX(RANDOMBLOB(16)))`. It names no columns.
    DefaultExpression(String),
    /// The expression that the values of the column are computed from, as
    /// SQL. It names other columns of the same row, and the column is never
    /// given a value.
    Generated(String),
    /// The same for a column whose values are not in the file: they are
    /// computed again when it is read.
    Virtual(String),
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
            Constraint::ForeignKey(to) => to.to_sql(),
            other => other.to_string(),
        }
    }
}

/// A constraint of a table that is not kept in one of its columns, because it
/// has a name or is about several of them.
#[derive(Debug, Clone, PartialEq)]
pub struct TableConstraint {
    pub name: Option<String>,
    pub rule: TableRule,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableRule {
    /// No two rows have the same values in all these columns. Those that have
    /// NULL in one of them are never the same.
    Unique(Vec<String>),
    /// Composite primary key: all listed columns are non-NULL and unique together.
    PrimaryKey(Vec<String>),
    /// The condition, as SQL.
    Check(String),
    /// The column, and what it points to.
    ForeignKey(String, Reference),
}

impl TableConstraint {
    /// The constraint as it has to be written in a `CREATE TABLE`, with its
    /// names in quotes when they need them.
    pub fn to_sql(&self) -> String {
        let name = match &self.name {
            Some(name) => format!("CONSTRAINT {} ", sql_name(name)),
            None => String::new(),
        };
        let rule = match &self.rule {
            TableRule::Unique(columns) => {
                let columns: Vec<String> = columns.iter().map(|name| sql_name(name)).collect();
                format!("UNIQUE ({})", columns.join(", "))
            }
            TableRule::PrimaryKey(columns) => {
                let columns: Vec<String> = columns.iter().map(|name| sql_name(name)).collect();
                format!("PRIMARY KEY ({})", columns.join(", "))
            }
            TableRule::Check(condition) => format!("CHECK ({condition})"),
            TableRule::ForeignKey(column, to) => {
                format!("FOREIGN KEY ({}) {}", sql_name(column), to.to_sql())
            }
        };
        name + &rule
    }

    /// What is told of it when a row breaks it: what it is about, after its
    /// name if it has one.
    pub(crate) fn told(&self) -> String {
        let about = match &self.rule {
            TableRule::Unique(columns) | TableRule::PrimaryKey(columns) => columns.join(", "),
            TableRule::Check(condition) => condition.clone(),
            TableRule::ForeignKey(column, to) => {
                format!("{column} references {}.{}", to.table, to.column)
            }
        };
        match &self.name {
            Some(name) => format!("{name} ({about})"),
            None => about,
        }
    }
}

/// A foreign key of a table, wherever it is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForeignKey<'a> {
    pub column: &'a str,
    pub to: &'a Reference,
}

/// Writes the constraint the way it is written in a `CREATE TABLE`.
impl std::fmt::Display for Constraint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Constraint::NotNull => write!(f, "NOT NULL"),
            Constraint::Unique => write!(f, "UNIQUE"),
            Constraint::PrimaryKey => write!(f, "PRIMARY KEY"),
            Constraint::AutoIncrement => write!(f, "AUTOINCREMENT"),
            Constraint::ForeignKey(to) => write!(f, "{to}"),
            Constraint::Check(condition) => write!(f, "CHECK ({})", condition),
            Constraint::Default(value) => write!(f, "DEFAULT {}", value.to_sql()),
            // It needs brackets unless it is a word.
            Constraint::DefaultExpression(text) => match text.as_str() {
                CURRENT_TIMESTAMP => write!(f, "DEFAULT {text}"),
                _ => write!(f, "DEFAULT ({text})"),
            },
            Constraint::Generated(expression) => {
                write!(f, "GENERATED ALWAYS AS ({}) STORED", expression)
            }
            Constraint::Virtual(expression) => {
                write!(f, "GENERATED ALWAYS AS ({}) VIRTUAL", expression)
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

    /// What a row that leaves the column out has in it, unless it is NULL or is
    /// computed for each row.
    pub fn default_value(&self) -> Option<&DataType> {
        self.constraints
            .iter()
            .find_map(|constraint| match constraint {
                Constraint::Default(value) => Some(value),
                _ => None,
            })
    }

    /// The expression that computes, for each row that leaves the column out,
    /// what it has in it, if that is not always the same.
    pub fn default_expression(&self) -> Option<&str> {
        self.constraints
            .iter()
            .find_map(|constraint| match constraint {
                Constraint::DefaultExpression(expression) => Some(expression.as_str()),
                _ => None,
            })
    }

    /// Whether a row that leaves the column out has something in it.
    pub fn has_default(&self) -> bool {
        self.default_value().is_some() || self.default_expression().is_some()
    }

    /// The expression its values are computed from, if it is generated.
    pub fn generated(&self) -> Option<&str> {
        self.constraints
            .iter()
            .find_map(|constraint| match constraint {
                Constraint::Generated(expression) | Constraint::Virtual(expression) => {
                    Some(expression.as_str())
                }
                _ => None,
            })
    }

    /// Whether its values are computed and not in the file.
    pub fn is_virtual(&self) -> bool {
        let mut constraints = self.constraints.iter();
        constraints.any(|constraint| matches!(constraint, Constraint::Virtual(_)))
    }

    /// The column with the one spelling its type is stored in, with a default
    /// that is of the type, and with the one text there is for the expression
    /// it is generated from.
    pub(crate) fn stored(mut self) -> Result<Self, FerrousDBError> {
        let data_type = canonical_type(&self.data_type)
            .ok_or_else(|| FerrousDBError::UnsupportedType(self.data_type.clone()))?;
        self.data_type = data_type.to_string();
        let mut constraints = Vec::with_capacity(self.constraints.len());
        for constraint in self.constraints {
            // It may come out as a value, or as NULL, which is no default.
            let constraint = match constraint {
                Constraint::DefaultExpression(text) => defaults::canonical(&text)?,
                constraint => Some(constraint),
            };
            constraints.extend(match constraint {
                Some(Constraint::Default(value)) => {
                    let value = kept_as(data_type, value)
                        .ok_or_else(|| FerrousDBError::TypeMismatch(self.name.clone()))?;
                    Some(Constraint::Default(value))
                }
                Some(Constraint::Generated(expression)) => {
                    let expression = generated::canonical(&expression)?;
                    Some(Constraint::Generated(expression))
                }
                Some(Constraint::Virtual(expression)) => {
                    let expression = generated::canonical(&expression)?;
                    Some(Constraint::Virtual(expression))
                }
                constraint => constraint,
            });
        }
        self.constraints = constraints;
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
    /// The constraints that are not kept in one of the columns.
    pub constraints: Vec<TableConstraint>,
    /// The rows of the table, in the order of their ids.
    ///
    /// After editing rows directly, call [`Table::rebuild_keys`] and rebuild
    /// the database's named indexes with [`Index::rebuild`](crate::Index::rebuild).
    /// [`Table::add_row`] maintains derived keys. Its callers still need to
    /// maintain any named indexes. SQL statements maintain both.
    pub rows: Vec<Row>,
    /// The id of the next row that is added. Ids are not used again, unless
    /// what used them is rolled back.
    pub next_id: i64,
    /// Whether it is what a view shows, whose rows have no ids of their own.
    pub(crate) is_view: bool,
    /// The indexes of its PRIMARY KEY and UNIQUE columns, which are not saved.
    pub(crate) keys: Keys,
}

impl Table {
    pub fn new(name: String, schema: Vec<ColumnSchema>) -> Self {
        Table {
            name,
            schema,
            constraints: Vec::new(),
            rows: Vec::new(),
            next_id: 1,
            is_view: false,
            keys: Keys::default(),
        }
    }

    /// Makes the indexes of its keys again, from its definition and its rows.
    ///
    /// Each `PRIMARY KEY` and `UNIQUE` has an index that the table keeps, which
    /// the statements of the database keep up to date. One that changes
    /// [`Table::rows`] or [`Table::schema`] in place, other than with
    /// [`Table::add_row`], leaves them out of date, and has to call this
    /// before the next statement: a key that is out of date may let a value
    /// in twice, and may not find a row. [`FerrousDB::check_integrity`]
    /// tells of one.
    ///
    /// [`FerrousDB::check_integrity`]: crate::FerrousDB::check_integrity
    pub fn rebuild_keys(&mut self) {
        self.keys = Keys::of(self);
    }

    /// What the indexes of its keys that are out of date are of, as they are
    /// written: `PRIMARY KEY (id)` or `UNIQUE (a, b)`.
    pub(crate) fn stale_keys(&self) -> Vec<String> {
        self.keys.stale(self)
    }

    /// The foreign keys of the table, those of its columns first.
    pub fn foreign_keys(&self) -> impl Iterator<Item = ForeignKey<'_>> {
        let columns = self.schema.iter().flat_map(|column| {
            let constraints = column.constraints.iter();
            constraints.filter_map(|constraint| match constraint {
                Constraint::ForeignKey(to) => Some(ForeignKey {
                    column: &column.name,
                    to,
                }),
                _ => None,
            })
        });
        let others = self.constraints.iter();
        columns.chain(others.filter_map(|constraint| match &constraint.rule {
            TableRule::ForeignKey(column, to) => Some(ForeignKey { column, to }),
            _ => None,
        }))
    }

    /// What all the foreign keys of the table point to.
    pub(crate) fn references_mut(&mut self) -> impl Iterator<Item = &mut Reference> {
        let columns = self.schema.iter_mut();
        let columns = columns.flat_map(|column| &mut column.constraints);
        let columns = columns.filter_map(|constraint| match constraint {
            Constraint::ForeignKey(to) => Some(to),
            _ => None,
        });
        let others = self.constraints.iter_mut();
        columns.chain(others.filter_map(|constraint| match &mut constraint.rule {
            TableRule::ForeignKey(_, to) => Some(to),
            _ => None,
        }))
    }

    /// Whether no two rows have the same value in the column, so that a
    /// foreign key can point to it.
    pub fn is_key(&self, column: &str) -> bool {
        let of_column = self.schema.iter().any(|one| {
            let is_key =
                |one: &Constraint| matches!(one, Constraint::Unique | Constraint::PrimaryKey);
            one.name == column && one.constraints.iter().any(is_key)
        });
        of_column
            || (self.constraints.iter()).any(|constraint| match &constraint.rule {
                TableRule::Unique(columns) => columns.len() == 1 && columns[0] == column,
                _ => false,
            })
    }

    /// The statement that creates the table.
    pub fn to_sql(&self) -> String {
        let columns = self.schema.iter().map(ColumnSchema::to_sql);
        let constraints = self.constraints.iter().map(TableConstraint::to_sql);
        let parts: Vec<String> = columns.chain(constraints).collect();
        format!(
            "CREATE TABLE {} ({})",
            sql_name(&self.name),
            parts.join(", ")
        )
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
            Slot::Given(_) => None,
        }
    }

    /// The value that the row at `position` has in the column at `column`.
    pub(crate) fn value_at(&self, position: usize, column: usize) -> Option<&DataType> {
        self.rows.get(position)?.get(column)
    }

    /// Whether one of the rows at `positions`, which an index gave, has `value`
    /// in the column at `column`. An index that is out of date may tell of
    /// rows that do not.
    pub(crate) fn has_at(
        &self,
        positions: Option<&Vec<usize>>,
        column: usize,
        value: &DataType,
    ) -> bool {
        let mut positions = positions.into_iter().flatten();
        positions.any(|position| self.value_at(*position, column) == Some(value))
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
        if let Some(auto_idx) = self.schema.iter().position(|col| {
            col.constraints
                .iter()
                .any(|c| matches!(c, Constraint::AutoIncrement))
        }) {
            match values[auto_idx] {
                None => values[auto_idx] = Some(DataType::Integer(id)),
                Some(DataType::Integer(explicit)) if explicit >= self.next_id => {
                    self.next_id = explicit.saturating_add(1);
                }
                _ => {}
            }
        }
        self.rows.push(Row { id, values });
        let position = self.rows.len() - 1;
        self.keys.added(&self.rows[position..], position);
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
        let foreign_key = Constraint::ForeignKey(Reference::new("teams", "id"));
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
            (
                "twice INTEGER GENERATED ALWAYS AS (age * 2) VIRTUAL",
                column(
                    "twice",
                    "INTEGER",
                    vec![Constraint::Virtual("age * 2".to_string())],
                ),
            ),
            (
                "at TEXT DEFAULT CURRENT_TIMESTAMP",
                column(
                    "at",
                    "TEXT",
                    vec![Constraint::DefaultExpression(
                        "CURRENT_TIMESTAMP".to_string(),
                    )],
                ),
            ),
            (
                "key BLOB DEFAULT (RANDOMBLOB(16))",
                column(
                    "key",
                    "BLOB",
                    vec![Constraint::DefaultExpression("RANDOMBLOB(16)".to_string())],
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
            ("DATE", "TEXT"),
            ("DATETIME", "TEXT"),
            ("TIMESTAMP", "TEXT"),
            ("TINYINT", "INTEGER"),
            ("NVARCHAR(32)", "TEXT"),
        ] {
            assert_eq!(canonical_type(declared), Some(stored), "{declared}");
        }
        for declared in [
            "",
            "NUMERIC",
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
