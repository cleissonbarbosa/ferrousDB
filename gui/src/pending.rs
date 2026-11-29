//! Changes made in the grid and not written yet.
//!
//! Nothing is written while the person edits. The changes are kept here, shown
//! over the stored rows, and turned into SQL that is reviewed before it runs.

use std::collections::{BTreeMap, BTreeSet};

use crate::grid::{Column, RowSource, RowState};

type Value = Option<String>;

#[derive(Debug, Default)]
pub struct Pending {
    /// New values of stored cells, by row and column.
    edits: BTreeMap<(usize, usize), Value>,
    deleted: BTreeSet<usize>,
    /// New rows, shown after the stored ones.
    inserted: Vec<Vec<Value>>,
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
    pub sql: String,
    /// What the change replaces, for an edit.
    pub before: Option<String>,
}

impl Pending {
    pub fn is_empty(&self) -> bool {
        self.edits.is_empty() && self.deleted.is_empty() && self.inserted.is_empty()
    }

    pub fn clear(&mut self) {
        *self = Pending::default();
    }

    /// Changes one cell. Giving a stored cell the value it already has undoes
    /// the edit.
    pub fn set(
        &mut self,
        stored: &dyn RowSource,
        row: usize,
        column: usize,
        value: Value,
    ) -> Result<(), String> {
        if let Some(text) = &value {
            check(&stored.columns()[column], text)?;
        }
        match row.checked_sub(stored.row_count()) {
            Some(new_row) => {
                if let Some(cells) = self.inserted.get_mut(new_row) {
                    cells[column] = value;
                }
            }
            None if stored.cell(row, column) == value => {
                self.edits.remove(&(row, column));
            }
            None => {
                self.edits.insert((row, column), value);
            }
        }
        Ok(())
    }

    /// Marks a stored row for deletion, or unmarks it. A new row is dropped.
    pub fn toggle_delete(&mut self, stored: &dyn RowSource, row: usize) {
        match row.checked_sub(stored.row_count()) {
            Some(new_row) if new_row < self.inserted.len() => {
                self.inserted.remove(new_row);
            }
            Some(_) => {}
            None => {
                if !self.deleted.remove(&row) {
                    self.deleted.insert(row);
                }
            }
        }
    }

    /// Adds an empty row and returns its position in the grid.
    pub fn insert(&mut self, stored: &dyn RowSource) -> usize {
        self.inserted.push(vec![None; stored.columns().len()]);
        stored.row_count() + self.inserted.len() - 1
    }

    /// The SQL the changes stand for, in the order it would run. Stored rows
    /// are found by the value of `key`, the primary key column.
    pub fn changes(&self, table: &str, key: usize, stored: &dyn RowSource) -> Vec<Change> {
        let columns = stored.columns();
        let which_row = |row: usize| {
            let value = stored.cell(row, key);
            format!("{} = {}", columns[key].name, literal(&columns[key], &value))
        };
        let mut changes = Vec::new();

        let mut rows: BTreeMap<usize, Vec<(usize, &Value)>> = BTreeMap::new();
        for (&(row, column), value) in &self.edits {
            if !self.deleted.contains(&row) {
                rows.entry(row).or_default().push((column, value));
            }
        }
        for (row, cells) in rows {
            let assignments = cells
                .iter()
                .map(|&(c, value)| format!("{} = {}", columns[c].name, literal(&columns[c], value)))
                .collect::<Vec<_>>()
                .join(", ");
            let before = cells
                .iter()
                .map(|&(c, _)| stored.cell(row, c).unwrap_or_else(|| "NULL".to_string()))
                .collect::<Vec<_>>()
                .join(", ");
            changes.push(Change {
                kind: ChangeKind::Edit,
                sql: format!("UPDATE {table} SET {assignments} WHERE {};", which_row(row)),
                before: Some(before),
            });
        }
        for &row in &self.deleted {
            changes.push(Change {
                kind: ChangeKind::Delete,
                sql: format!("DELETE FROM {table} WHERE {};", which_row(row)),
                before: None,
            });
        }
        for cells in &self.inserted {
            // A column left out gets NULL, so only the filled ones are named.
            let filled: Vec<usize> = (0..columns.len()).filter(|&c| cells[c].is_some()).collect();
            if filled.is_empty() {
                // Nothing to write until a column is filled.
                continue;
            }
            let names: Vec<&str> = filled.iter().map(|&c| columns[c].name.as_str()).collect();
            let values: Vec<String> = filled
                .iter()
                .map(|&c| literal(&columns[c], &cells[c]))
                .collect();
            changes.push(Change {
                kind: ChangeKind::Insert,
                sql: format!(
                    "INSERT INTO {table} ({}) VALUES ({});",
                    names.join(", "),
                    values.join(", ")
                ),
                before: None,
            });
        }
        changes
    }
}

/// Why `text` is not a value of `column`, in words the person can act on.
fn check(column: &Column, text: &str) -> Result<(), String> {
    match column.data_type.as_str() {
        "INTEGER" if text.parse::<i64>().is_err() => Err(format!(
            "A coluna {} aceita só números inteiros. Corrija \"{text}\" ou pressione Esc para desistir.",
            column.name
        )),
        "BOOLEAN" if text != "true" && text != "false" => Err(format!(
            "A coluna {} aceita só true ou false. Corrija \"{text}\" ou pressione Esc para desistir.",
            column.name
        )),
        _ => Ok(()),
    }
}

/// `value` written as SQL.
fn literal(column: &Column, value: &Value) -> String {
    match value {
        None => "NULL".to_string(),
        Some(text) if column.data_type == "TEXT" => format!("'{}'", text.replace('\'', "''")),
        Some(text) => text.clone(),
    }
}

/// The stored rows with the pending changes over them.
pub struct Overlay<'a> {
    pub stored: &'a dyn RowSource,
    pub pending: &'a Pending,
}

impl RowSource for Overlay<'_> {
    fn columns(&self) -> &[Column] {
        self.stored.columns()
    }

    fn row_count(&self) -> usize {
        self.stored.row_count() + self.pending.inserted.len()
    }

    fn cell(&self, row: usize, column: usize) -> Option<String> {
        if let Some(new_row) = row.checked_sub(self.stored.row_count()) {
            return self.pending.inserted[new_row][column].clone();
        }
        match self.pending.edits.get(&(row, column)) {
            Some(value) => value.clone(),
            None => self.stored.cell(row, column),
        }
    }

    fn row_state(&self, row: usize) -> RowState {
        if row >= self.stored.row_count() {
            RowState::Inserted
        } else if self.pending.deleted.contains(&row) {
            RowState::Deleted
        } else if self
            .pending
            .edits
            .range((row, 0)..=(row, usize::MAX))
            .next()
            .is_some()
        {
            RowState::Edited
        } else {
            RowState::Stored
        }
    }

    fn is_edited(&self, row: usize, column: usize) -> bool {
        self.pending.edits.contains_key(&(row, column))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sample::SampleTable;

    fn table() -> SampleTable {
        SampleTable::customers(10)
    }

    fn sql(pending: &Pending) -> Vec<String> {
        let changes = pending.changes("clientes", 0, &table());
        changes.into_iter().map(|change| change.sql).collect()
    }

    fn some(text: &str) -> Value {
        Some(text.to_string())
    }

    #[test]
    fn edits_of_one_row_become_one_update() {
        let mut pending = Pending::default();
        pending.set(&table(), 2, 3, some("Recife Antigo")).unwrap();
        pending.set(&table(), 2, 4, some("58")).unwrap();
        assert_eq!(
            sql(&pending),
            ["UPDATE clientes SET cidade = 'Recife Antigo', idade = 58 WHERE id = 3;"]
        );
    }

    #[test]
    fn the_value_before_an_edit_is_kept() {
        let mut pending = Pending::default();
        pending.set(&table(), 2, 3, some("Caruaru")).unwrap();
        let changes = pending.changes("clientes", 0, &table());
        assert_eq!(changes[0].before, table().cell(2, 3));
    }

    #[test]
    fn typing_the_stored_value_back_undoes_the_edit() {
        let mut pending = Pending::default();
        pending.set(&table(), 2, 3, some("Caruaru")).unwrap();
        pending.set(&table(), 2, 3, table().cell(2, 3)).unwrap();
        assert!(pending.is_empty());
    }

    #[test]
    fn quotes_in_text_are_escaped() {
        let mut pending = Pending::default();
        pending.set(&table(), 0, 1, some("D'Ávila")).unwrap();
        assert_eq!(
            sql(&pending),
            ["UPDATE clientes SET nome = 'D''Ávila' WHERE id = 1;"]
        );
    }

    #[test]
    fn a_value_of_the_wrong_type_is_refused_and_changes_nothing() {
        let mut pending = Pending::default();
        let error = pending.set(&table(), 0, 4, some("trinta")).unwrap_err();
        assert!(
            error.contains("idade") && error.contains("trinta"),
            "{error}"
        );
        assert!(pending.set(&table(), 0, 5, some("sim")).is_err());
        assert!(pending.is_empty());
        assert!(pending.set(&table(), 0, 4, some("-3")).is_ok());
    }

    #[test]
    fn null_is_not_the_text_null() {
        let mut pending = Pending::default();
        pending.set(&table(), 0, 1, None).unwrap();
        pending.set(&table(), 1, 1, some("NULL")).unwrap();
        assert_eq!(
            sql(&pending),
            [
                "UPDATE clientes SET nome = NULL WHERE id = 1;",
                "UPDATE clientes SET nome = 'NULL' WHERE id = 2;",
            ]
        );
    }

    #[test]
    fn a_deleted_row_is_not_also_updated_and_can_be_restored() {
        let mut pending = Pending::default();
        pending.set(&table(), 5, 3, some("Caruaru")).unwrap();
        pending.toggle_delete(&table(), 5);
        assert_eq!(sql(&pending), ["DELETE FROM clientes WHERE id = 6;"]);
        pending.toggle_delete(&table(), 5);
        assert_eq!(
            sql(&pending),
            ["UPDATE clientes SET cidade = 'Caruaru' WHERE id = 6;"]
        );
    }

    #[test]
    fn a_new_row_names_only_the_columns_it_fills() {
        let mut pending = Pending::default();
        let row = pending.insert(&table());
        assert_eq!(row, 10);
        assert!(sql(&pending).is_empty(), "an empty row is not SQL yet");
        pending.set(&table(), row, 0, some("11")).unwrap();
        pending.set(&table(), row, 1, some("Nilo Ferraz")).unwrap();
        assert_eq!(
            sql(&pending),
            ["INSERT INTO clientes (id, nome) VALUES (11, 'Nilo Ferraz');"]
        );
        pending.toggle_delete(&table(), row);
        assert!(pending.is_empty());
    }

    #[test]
    fn the_overlay_shows_the_changes_over_the_stored_rows() {
        let stored = table();
        let mut pending = Pending::default();
        pending.set(&stored, 2, 3, some("Caruaru")).unwrap();
        pending.toggle_delete(&stored, 5);
        pending.insert(&stored);
        let overlay = Overlay {
            stored: &stored,
            pending: &pending,
        };
        assert_eq!(overlay.row_count(), 11);
        assert_eq!(overlay.cell(2, 3).as_deref(), Some("Caruaru"));
        assert!(overlay.is_edited(2, 3) && !overlay.is_edited(2, 4));
        assert_eq!(overlay.row_state(1), RowState::Stored);
        assert_eq!(overlay.row_state(2), RowState::Edited);
        assert_eq!(overlay.row_state(5), RowState::Deleted);
        assert_eq!(overlay.row_state(10), RowState::Inserted);
        assert_eq!(overlay.cell(10, 0), None);
    }
}
