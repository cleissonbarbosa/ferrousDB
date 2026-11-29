//! Changing many rows at once, each in its own way.
//!
//! One `UPDATE` per row reads the whole table once for each of them: to find
//! the row and to check the constraints. Here the rows are known by their
//! position and the constraints are checked once, on the rows as all the
//! changes together leave them. Two rows can therefore swap their keys, and a
//! row can refer to another that is added with it, in any table.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
};

use super::{
    constraints::{check_rows, ReferencedKeys},
    db::{check_types, FerrousDB},
    error_handling::FerrousDBError,
    query::check_column,
    row::{DataType, Row},
    table::Table,
    undo::Scope,
};

/// Changes to the rows of one table. Positions are those the rows have before
/// any of the changes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RowEdits {
    pub updates: Vec<RowUpdate>,
    /// Positions of the rows to delete.
    pub deletes: Vec<usize>,
    /// Rows to add at the end. A column that is left out is NULL.
    pub inserts: Vec<HashMap<String, DataType>>,
}

/// New values of some columns of a row.
#[derive(Debug, Clone, PartialEq)]
pub struct RowUpdate {
    /// Position of the row in its table.
    pub row: usize,
    /// The new value of each column, where `None` is NULL.
    pub values: HashMap<String, Option<DataType>>,
}

impl RowEdits {
    pub fn is_empty(&self) -> bool {
        self.updates.is_empty() && self.deletes.is_empty() && self.inserts.is_empty()
    }
}

/// One of the rows that were to be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditedRow {
    /// Index in [`RowEdits::updates`].
    Update(usize),
    /// Index in [`RowEdits::inserts`].
    Insert(usize),
}

/// Why none of the changes were made.
#[derive(Debug)]
pub struct EditError {
    /// The table the problem is in, when it is in one.
    pub table: Option<String>,
    /// The first row that cannot be written, when it is the fault of one.
    pub row: Option<EditedRow>,
    pub error: FerrousDBError,
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for EditError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Where the problem is, while it is being found out.
#[derive(Default)]
struct Fault {
    table: Option<String>,
    row: Option<EditedRow>,
}

impl FerrousDB {
    /// Makes all the changes to the rows of the tables, or none of them, and
    /// saves once.
    ///
    /// Constraints are checked when all the changes are made. A table can be
    /// listed once. Changes to more than one table are a transaction of their
    /// own, so they cannot be part of another.
    pub fn edit_rows(&mut self, edits: &[(&str, &RowEdits)]) -> Result<(), EditError> {
        let mut fault = Fault::default();
        let result = match edits {
            [] => Ok(()),
            [(table, _)] => self.apply(Scope::Table(table), |db| {
                db.edit_in_place(edits, &mut fault)
            }),
            _ => self.transaction(|db| db.edit_in_place(edits, &mut fault)),
        };
        result.map_err(|error| EditError {
            table: fault.table,
            row: fault.row,
            error,
        })
    }

    fn edit_in_place(
        &mut self,
        edits: &[(&str, &RowEdits)],
        fault: &mut Fault,
    ) -> Result<(), FerrousDBError> {
        let mut seen = HashSet::new();
        let mut keys = Vec::new();
        let mut written = Vec::new();
        for (name, _) in edits {
            fault.table = Some(name.to_string());
            if !seen.insert(*name) {
                return Err(mistake(format!("Table '{name}' is listed more than once")));
            }
            keys.push(ReferencedKeys::before(&self.tables, name));
        }
        for (name, edits) in edits {
            fault.table = Some(name.to_string());
            let table = self
                .tables
                .get_mut(*name)
                .ok_or_else(|| FerrousDBError::TableNotFound(name.to_string()))?;
            check_edits(table, edits, fault)?;
            fault.row = None;
            written.push(change(table, edits));
            for index in self.indexes.values_mut() {
                if index.table_name() == *name {
                    index.rebuild(&table.rows);
                }
            }
        }
        for ((name, _), groups) in edits.iter().zip(&written) {
            fault.table = Some(name.to_string());
            for (columns, rows) in groups {
                self.check_written(name, columns, rows, fault)?;
            }
        }
        for ((name, _), keys) in edits.iter().zip(keys) {
            fault.table = Some(name.to_string());
            keys.check_after(&self.tables, name)?;
        }
        Ok(())
    }

    /// Checks rows that had the same columns written.
    fn check_written(
        &self,
        table: &str,
        columns: &BTreeSet<&str>,
        rows: &[(usize, EditedRow)],
        fault: &mut Fault,
    ) -> Result<(), FerrousDBError> {
        // Only which columns there are matters.
        let written: HashMap<String, DataType> = (columns.iter())
            .map(|column| (column.to_string(), DataType::Boolean(true)))
            .collect();
        let check = |rows: &[(usize, EditedRow)]| {
            let positions: Vec<usize> = rows.iter().map(|(position, _)| *position).collect();
            check_rows(&self.tables, table, &positions, &written)
        };
        let error = match check(rows) {
            Ok(()) => return Ok(()),
            Err(error @ FerrousDBError::ConstraintViolation(_)) => error,
            // Not the fault of a row.
            Err(error) => return Err(error),
        };
        // Some row breaks a constraint whatever the others are, so halving
        // the rows finds the first one that does.
        let (mut first, mut count) = (0, rows.len());
        while count > 1 {
            let half = count / 2;
            if check(&rows[first..first + half]).is_ok() {
                first += half;
                count -= half;
            } else {
                count = half;
            }
        }
        fault.row = Some(rows[first].1);
        // What is wrong with that row, which may not be the only one.
        Err(check(&rows[first..=first]).err().unwrap_or(error))
    }
}

/// Checks what can be checked before anything is changed.
fn check_edits(table: &Table, edits: &RowEdits, fault: &mut Fault) -> Result<(), FerrousDBError> {
    let exists = |row: usize| match row < table.rows.len() {
        true => Ok(()),
        false => Err(mistake(format!(
            "Table '{}' has no row at position {row}",
            table.name
        ))),
    };
    let mut changed = HashSet::new();
    for &row in &edits.deletes {
        exists(row)?;
        if !changed.insert(row) {
            return Err(mistake(format!(
                "The row at position {row} is deleted twice"
            )));
        }
    }
    for (at, update) in edits.updates.iter().enumerate() {
        fault.row = Some(EditedRow::Update(at));
        exists(update.row)?;
        if !changed.insert(update.row) {
            return Err(mistake(format!(
                "The row at position {} is changed more than once",
                update.row
            )));
        }
        let mut values = HashMap::new();
        for (column, value) in &update.values {
            check_column(table, column)?;
            if let Some(value) = value {
                values.insert(column.clone(), value.clone());
            }
        }
        check_types(table, &values)?;
    }
    for (at, values) in edits.inserts.iter().enumerate() {
        fault.row = Some(EditedRow::Insert(at));
        check_types(table, values)?;
    }
    Ok(())
}

/// The rows written, by the columns that were given a value in them, with the
/// positions they have now.
type Written<'a> = BTreeMap<BTreeSet<&'a str>, Vec<(usize, EditedRow)>>;

/// Changes the rows, without checking anything.
fn change<'a>(table: &mut Table, edits: &'a RowEdits) -> Written<'a> {
    let mut written = Written::new();

    let mut deleted = edits.deletes.clone();
    deleted.sort_unstable();
    for (at, update) in edits.updates.iter().enumerate() {
        let row = &mut table.rows[update.row];
        let mut columns = BTreeSet::new();
        for (column, value) in &update.values {
            match value {
                Some(value) => {
                    row.data.insert(column.clone(), value.clone());
                    columns.insert(column.as_str());
                }
                None => {
                    row.data.remove(column);
                }
            }
        }
        // The rows before it that are deleted bring it forward.
        let position = update.row - deleted.partition_point(|&row| row < update.row);
        let rows = written.entry(columns).or_default();
        rows.push((position, EditedRow::Update(at)));
    }

    let mut position = 0;
    let mut next = deleted.into_iter().peekable();
    table.rows.retain(|_| {
        let keep = next.next_if_eq(&position).is_none();
        position += 1;
        keep
    });

    for (at, values) in edits.inserts.iter().enumerate() {
        let columns = values.keys().map(String::as_str).collect();
        let rows = written.entry(columns).or_default();
        rows.push((table.rows.len(), EditedRow::Insert(at)));
        table.rows.push(Row {
            data: values.clone(),
        });
    }
    written
}

fn mistake(message: String) -> FerrousDBError {
    FerrousDBError::ParseError(message)
}
