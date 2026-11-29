//! The changes as SQL, to be reviewed, and as the engine takes them.

use std::collections::{BTreeMap, HashMap};

use ferrous_db::{DataType, EditedRow, RowEdits, RowUpdate};

use super::{Pending, RowId, Value, ValueKind};
use crate::grid::{Column, RowSource};

/// How a table and its columns are written in SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableSql {
    pub table: String,
    pub columns: Vec<String>,
    /// Columns that together tell one row from the others.
    pub identity: Vec<usize>,
    /// Whether no two rows can be the same in those columns.
    pub has_key: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Edit,
    Delete,
    Insert,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub kind: ChangeKind,
    pub row: RowId,
    /// The first column it changes.
    pub column: usize,
    pub sql: String,
    /// What the change replaces, for an edit.
    pub before: Option<String>,
}

impl Pending {
    /// The SQL the changes stand for. Rows are deleted first, so that their
    /// keys are free for the others.
    pub fn changes(&self, names: &TableSql, stored: &dyn RowSource) -> Vec<Change> {
        let columns = stored.columns();
        let table = &names.table;
        let which_row = |row: usize| {
            let condition = |&c: &usize| match stored.cell(row, c) {
                None => format!("{} IS NULL", names.columns[c]),
                value => format!("{} = {}", names.columns[c], literal(&columns[c], &value)),
            };
            let conditions: Vec<String> = names.identity.iter().map(condition).collect();
            let only = if names.has_key {
                String::new()
            } else {
                // Others may have the same values and are left alone.
                format!(" -- só a linha {}", row + 1)
            };
            format!("{};{only}", conditions.join(" AND "))
        };
        let mut changes = Vec::new();

        for &row in &self.deleted {
            changes.push(Change {
                kind: ChangeKind::Delete,
                row: RowId::Stored(row),
                column: 0,
                sql: format!("DELETE FROM {table} WHERE {}", which_row(row)),
                before: None,
            });
        }
        for (row, cells) in self.updated_rows() {
            let assignments = cells
                .iter()
                .map(|&(c, value)| {
                    format!("{} = {}", names.columns[c], literal(&columns[c], value))
                })
                .collect::<Vec<_>>()
                .join(", ");
            let before = cells
                .iter()
                .map(|&(c, _)| stored.cell(row, c).unwrap_or_else(|| "NULL".to_string()))
                .collect::<Vec<_>>()
                .join(", ");
            changes.push(Change {
                kind: ChangeKind::Edit,
                row: RowId::Stored(row),
                column: cells[0].0,
                sql: format!("UPDATE {table} SET {assignments} WHERE {}", which_row(row)),
                before: Some(before),
            });
        }
        for (index, filled) in self.filled_rows() {
            let cells = &self.inserted[index];
            let named: Vec<&str> = filled.iter().map(|&c| names.columns[c].as_str()).collect();
            let values: Vec<String> = filled
                .iter()
                .map(|&c| literal(&columns[c], &cells[c]))
                .collect();
            changes.push(Change {
                kind: ChangeKind::Insert,
                row: RowId::New(index),
                column: filled[0],
                sql: format!(
                    "INSERT INTO {table} ({}) VALUES ({});",
                    named.join(", "),
                    values.join(", ")
                ),
                before: None,
            });
        }
        changes
    }

    /// The same changes, as the engine takes them.
    pub fn row_edits(&self, columns: &[Column]) -> RowEdits {
        let value = |c: usize, value: &Value| value.as_ref().map(|text| data(&columns[c], text));
        RowEdits {
            updates: (self.updated_rows().into_iter())
                .map(|(row, cells)| RowUpdate {
                    row,
                    values: (cells.into_iter())
                        .map(|(c, new)| (columns[c].name.clone(), value(c, new)))
                        .collect(),
                })
                .collect(),
            deletes: self.deleted.iter().copied().collect(),
            inserts: (self.filled_rows().into_iter())
                .map(|(index, filled)| {
                    let cells = &self.inserted[index];
                    let named = |c: usize| Some((columns[c].name.clone(), value(c, &cells[c])?));
                    filled
                        .into_iter()
                        .filter_map(named)
                        .collect::<HashMap<_, _>>()
                })
                .collect(),
        }
    }

    /// Edited rows that are not deleted, with their new values.
    fn updated_rows(&self) -> BTreeMap<usize, Vec<(usize, &Value)>> {
        let mut rows: BTreeMap<usize, Vec<(usize, &Value)>> = BTreeMap::new();
        for (&(row, column), value) in &self.edits {
            if !self.deleted.contains(&row) {
                rows.entry(row).or_default().push((column, value));
            }
        }
        rows
    }

    /// New rows with something in them, and the columns that have it. A
    /// column that is left out gets NULL.
    fn filled_rows(&self) -> Vec<(usize, Vec<usize>)> {
        let filled = |cells: &[Value]| -> Vec<usize> {
            (0..cells.len()).filter(|&c| cells[c].is_some()).collect()
        };
        (self.inserted.iter().enumerate())
            .map(|(index, cells)| (index, filled(cells)))
            .filter(|(_, filled)| !filled.is_empty())
            .collect()
    }
}

/// The position, in the list of changes, of a row the engine refused.
pub fn change_of(edits: &RowEdits, row: EditedRow) -> usize {
    match row {
        EditedRow::Update(at) => edits.deletes.len() + at,
        EditedRow::Insert(at) => edits.deletes.len() + edits.updates.len() + at,
    }
}

/// A value that was accepted for its column, as the engine takes it.
fn data(column: &Column, text: &str) -> DataType {
    match ValueKind::of(&column.data_type) {
        ValueKind::Text => DataType::Text(text.to_string()),
        ValueKind::Boolean => DataType::Boolean(text == "true"),
        // Only numbers get in. Anything else would be refused by the engine.
        ValueKind::Integer => match text.parse() {
            Ok(number) => DataType::Integer(number),
            Err(_) => DataType::Text(text.to_string()),
        },
    }
}

/// `value` written as SQL.
pub fn literal(column: &Column, value: &Value) -> String {
    match value {
        None => "NULL".to_string(),
        Some(text) if ValueKind::of(&column.data_type) == ValueKind::Text => {
            format!("'{}'", text.replace('\'', "''"))
        }
        Some(text) => text.clone(),
    }
}
