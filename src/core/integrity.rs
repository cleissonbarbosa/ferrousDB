//! Looking for what is wrong in a database.
//!
//! Constraints are tested on what a statement changes, so rows that were saved
//! before they were enforced, or by a damaged file, can be in a table for good
//! without a word. Here everything is looked at, and nothing is changed.

use std::collections::{HashMap, HashSet};

use super::{
    condition::Condition,
    constraints::check_foreign_key,
    db::FerrousDB,
    error_handling::FerrousDBError,
    generated::Generated,
    index::Index,
    row::{DataType, Row},
    table::{canonical_type, ColumnSchema, Constraint, Table},
};

/// Rows of each problem that are told. The others are only counted.
const MOST_ROWS: usize = 100;

/// Something that is not as it should be.
#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    pub table: Option<String>,
    pub column: Option<String>,
    pub fault: Fault,
    /// Positions of the first rows that have it, in ascending order.
    pub rows: Vec<usize>,
    /// How many rows have it.
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Fault {
    /// The table has another name than the one it is found by.
    OtherName(String),
    NoColumns,
    /// More than one column has the name.
    RepeatedColumn,
    SeveralPrimaryKeys,
    UnknownType(String),
    /// Rows have more or fewer values than the table has columns.
    WrongLength,
    /// Rows have an id that is not greater than the one of the row before, or
    /// that is still to be given to another.
    WrongId,
    /// Rows have a value that is not of the type of the column.
    WrongType,
    /// Rows do not satisfy the constraint.
    Broken(Constraint),
    /// The constraint cannot be tested, for a reason.
    Unusable(Constraint, String),
    /// The index of this name is on something that is not there.
    IndexOnNothing(String),
    /// The index of this name does not say what the rows say.
    IndexOutOfDate(String),
    /// The view cannot be read, for a reason. It is told as a table.
    UnreadableView(String),
}

/// What was looked at, and what was found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Integrity {
    pub tables: usize,
    pub rows: usize,
    pub indexes: usize,
    pub views: usize,
    pub problems: Vec<Problem>,
}

impl FerrousDB {
    /// Looks at the whole database for rows that break a constraint, values
    /// of the wrong type, and definitions, indexes and views that make no
    /// sense.
    pub fn check_integrity(&self) -> Integrity {
        let mut found = Integrity {
            tables: self.tables.len(),
            rows: self.tables.values().map(|table| table.rows.len()).sum(),
            indexes: self.indexes.len(),
            views: self.views.len(),
            problems: Vec::new(),
        };
        let mut names: Vec<&String> = self.tables.keys().collect();
        names.sort();
        for name in names {
            check_table(&self.tables, name, &mut found.problems);
        }
        let mut names: Vec<&String> = self.indexes.keys().collect();
        names.sort();
        for name in names {
            found.problems.extend(self.check_index(name));
        }
        let mut names: Vec<&String> = self.views.keys().collect();
        names.sort();
        for name in names {
            if let Some(fault) = self.fault_of_view(name) {
                found.problems.push(Problem {
                    table: Some(name.clone()),
                    column: None,
                    fault: Fault::UnreadableView(fault.to_string()),
                    rows: Vec::new(),
                    count: 0,
                });
            }
        }
        found
    }

    fn check_index(&self, name: &str) -> Option<Problem> {
        let index = self.indexes.get(name)?;
        let (table, column) = (index.table_name(), index.column_name());
        let problem = |fault| Problem {
            table: Some(table.to_string()),
            column: Some(column.to_string()),
            fault,
            rows: Vec::new(),
            count: 0,
        };
        let on = self.tables.get(table);
        let on = on.filter(|table| table.schema.iter().any(|one| one.name == column));
        let Some(on) = on else {
            return Some(problem(Fault::IndexOnNothing(name.to_string())));
        };
        let mut fresh = Index::new(table.to_string(), column.to_string(), *index.index_type());
        fresh.rebuild(on);
        (fresh != *index).then(|| problem(Fault::IndexOutOfDate(name.to_string())))
    }
}

fn check_table(tables: &HashMap<String, Table>, name: &str, problems: &mut Vec<Problem>) {
    let Some(table) = tables.get(name) else {
        return;
    };
    let of_table = |fault| Problem {
        table: Some(name.to_string()),
        column: None,
        fault,
        rows: Vec::new(),
        count: 0,
    };
    if table.name != name {
        problems.push(of_table(Fault::OtherName(table.name.clone())));
    }
    if table.schema.is_empty() {
        problems.push(of_table(Fault::NoColumns));
    }
    let is_key = |column: &&ColumnSchema| column.constraints.contains(&Constraint::PrimaryKey);
    if table.schema.iter().filter(is_key).count() > 1 {
        problems.push(of_table(Fault::SeveralPrimaryKeys));
    }

    let is_wrong = |row: &Row| row.values.len() != table.schema.len();
    problems.extend(in_rows(table, is_wrong).map(|(rows, count)| Problem {
        rows,
        count,
        ..of_table(Fault::WrongLength)
    }));
    let mut before = 0;
    let is_wrong = |row: &Row| {
        let follows = before < row.id && row.id < table.next_id;
        before = row.id;
        !follows
    };
    problems.extend(in_rows(table, is_wrong).map(|(rows, count)| Problem {
        rows,
        count,
        ..of_table(Fault::WrongId)
    }));

    let mut seen = HashSet::new();
    for (position, column) in table.schema.iter().enumerate() {
        let of_column = |fault| Problem {
            column: Some(column.name.clone()),
            ..of_table(fault)
        };
        if !seen.insert(column.name.as_str()) {
            problems.push(of_column(Fault::RepeatedColumn));
            continue;
        }
        match canonical_type(&column.data_type) {
            None => problems.push(of_column(Fault::UnknownType(column.data_type.clone()))),
            Some(declared) => {
                let is_wrong = |row: &Row| {
                    let value = row.get(position);
                    value.is_some_and(|value| value.get_type() != declared)
                };
                problems.extend(in_rows(table, is_wrong).map(|(rows, count)| Problem {
                    rows,
                    count,
                    ..of_column(Fault::WrongType)
                }));
            }
        }
        for constraint in &column.constraints {
            match broken_rows(tables, table, position, constraint) {
                Err(reason) => {
                    let fault = Fault::Unusable(constraint.clone(), reason);
                    problems.push(of_column(fault));
                }
                Ok(Some((rows, count))) => problems.push(Problem {
                    rows,
                    count,
                    ..of_column(Fault::Broken(constraint.clone()))
                }),
                Ok(None) => {}
            }
        }
    }
}

/// The first rows and how many.
type Rows = (Vec<usize>, usize);

/// The rows that `is_wrong` is true for, if any is.
fn in_rows(table: &Table, mut is_wrong: impl FnMut(&Row) -> bool) -> Option<Rows> {
    let mut rows = Vec::new();
    let mut count = 0;
    for (position, row) in table.rows.iter().enumerate() {
        if is_wrong(row) {
            count += 1;
            if rows.len() < MOST_ROWS {
                rows.push(position);
            }
        }
    }
    (count > 0).then_some((rows, count))
}

/// The rows that do not satisfy a constraint of the column at `position`, or
/// why that cannot be told.
fn broken_rows(
    tables: &HashMap<String, Table>,
    table: &Table,
    position: usize,
    constraint: &Constraint,
) -> Result<Option<Rows>, String> {
    let column = &table.schema[position];
    let value = |row: &'_ Row| row.get(position).is_some();
    let mut seen: HashSet<&DataType> = HashSet::new();
    // A value is wrong in all the rows but the first that has it.
    let mut repeated = |at: usize| {
        let value = table.rows[at].get(position);
        value.is_some_and(|value| !seen.insert(value))
    };
    Ok(match constraint {
        Constraint::NotNull => in_rows(table, |row| !value(row)),
        Constraint::Unique | Constraint::PrimaryKey => {
            let is_key = *constraint == Constraint::PrimaryKey;
            let mut at = 0;
            in_rows(table, |row| {
                let wrong = repeated(at) || is_key && !value(row);
                at += 1;
                wrong
            })
        }
        Constraint::ForeignKey {
            ref_table,
            ref_column,
        } => {
            check_foreign_key(tables, table, column, ref_table, ref_column)
                .map_err(|err| err.to_string())?;
            let parent = tables.get(ref_table).unwrap_or(table);
            let key = parent.position(ref_column);
            let keys: HashSet<&DataType> = (parent.rows.iter())
                .filter_map(|row| row.get(key?))
                .collect();
            in_rows(table, |row| {
                let value = row.get(position);
                value.is_some_and(|value| !keys.contains(value))
            })
        }
        Constraint::Default(value) => {
            if canonical_type(&column.data_type) != Some(value.get_type()) {
                return Err(FerrousDBError::TypeMismatch(column.name.clone()).to_string());
            }
            None
        }
        Constraint::Generated(_) => {
            let computed = Generated::column(table, position).map_err(|err| err.to_string())?;
            // A row it cannot be computed for does not have what it should.
            computed.and_then(|computed| {
                in_rows(table, |row| {
                    let value = computed.value(row);
                    value.map_or(true, |value| value.as_ref() != row.get(position))
                })
            })
        }
        Constraint::Check(text) => {
            let condition = Condition::parse(table, text).map_err(|err| err.to_string())?;
            // One that has no value for a row is not one the row satisfies.
            in_rows(table, |row| condition.is_false(row).unwrap_or(true))
        }
    })
}
