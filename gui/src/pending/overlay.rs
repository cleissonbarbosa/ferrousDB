//! The stored rows with the pending changes over them.

use super::{Pending, RowId};
use crate::grid::{CellPos, Column, RowSource, RowState, Sorted};

/// A column the rows are sorted by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortKey {
    pub column: usize,
    pub descending: bool,
}

pub struct Overlay<'a, S> {
    pub stored: S,
    pub pending: &'a Pending,
    /// Positions of the stored rows that are shown, in the order they are
    /// shown in. `None` shows all of them in their own order.
    pub view: Option<&'a [usize]>,
    pub sort: &'a [SortKey],
    /// Cells with the text being looked for, in order.
    pub matches: &'a [CellPos],
    pub editable: bool,
}

impl<'a, S: RowSource> Overlay<'a, S> {
    pub fn new(stored: S, pending: &'a Pending) -> Self {
        Overlay {
            stored,
            pending,
            view: None,
            sort: &[],
            matches: &[],
            editable: true,
        }
    }

    /// Stored rows that are shown.
    pub fn shown(&self) -> usize {
        self.view.map_or(self.stored.row_count(), <[usize]>::len)
    }

    pub fn row_id(&self, row: usize) -> RowId {
        match (row.checked_sub(self.shown()), self.view) {
            (Some(index), _) => RowId::New(index),
            (None, Some(view)) => RowId::Stored(view[row]),
            (None, None) => RowId::Stored(row),
        }
    }

    /// Where a row is shown, if it is.
    pub fn row_of(&self, id: RowId) -> Option<usize> {
        match (id, self.view) {
            (RowId::New(index), _) => {
                (index < self.pending.inserted.len()).then(|| self.shown() + index)
            }
            (RowId::Stored(row), None) => (row < self.stored.row_count()).then_some(row),
            (RowId::Stored(row), Some(view)) => view.iter().position(|&shown| shown == row),
        }
    }
}

impl<S: RowSource> RowSource for Overlay<'_, S> {
    fn columns(&self) -> &[Column] {
        self.stored.columns()
    }

    fn row_count(&self) -> usize {
        self.shown() + self.pending.inserted.len()
    }

    fn cell(&self, row: usize, column: usize) -> Option<String> {
        match self.row_id(row) {
            RowId::New(index) => self.pending.inserted.get(index)?.get(column)?.clone(),
            RowId::Stored(row) => match self.pending.edits.get(&(row, column)) {
                Some(value) => value.clone(),
                None => self.stored.cell(row, column),
            },
        }
    }

    fn row_number(&self, row: usize) -> usize {
        match self.row_id(row) {
            RowId::Stored(row) => row,
            RowId::New(index) => self.stored.row_count() + index,
        }
    }

    fn last_number(&self) -> usize {
        self.stored.row_count() + self.pending.inserted.len()
    }

    fn row_state(&self, row: usize) -> RowState {
        let RowId::Stored(row) = self.row_id(row) else {
            return RowState::Inserted;
        };
        if self.pending.deleted.contains(&row) {
            return RowState::Deleted;
        }
        let mut edits = self.pending.edits.range((row, 0)..=(row, usize::MAX));
        match edits.next() {
            Some(_) => RowState::Edited,
            None => RowState::Stored,
        }
    }

    fn is_edited(&self, row: usize, column: usize) -> bool {
        match self.row_id(row) {
            RowId::Stored(row) => self.pending.edits.contains_key(&(row, column)),
            RowId::New(_) => false,
        }
    }

    fn is_editable(&self) -> bool {
        self.editable
    }

    fn sorted(&self, column: usize) -> Option<Sorted> {
        let order = self.sort.iter().position(|key| key.column == column)?;
        Some(Sorted {
            order: (self.sort.len() > 1).then_some(order + 1),
            descending: self.sort[order].descending,
        })
    }

    fn can_sort(&self) -> bool {
        true
    }

    fn is_match(&self, row: usize, column: usize) -> bool {
        self.matches
            .binary_search_by_key(&(row, column), |at| (at.row, at.column))
            .is_ok()
    }
}
