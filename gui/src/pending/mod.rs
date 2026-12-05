//! Changes made in the grid and not written yet.
//!
//! Nothing is written while the person edits. The changes are kept here, shown
//! over the stored rows, and turned into SQL that is reviewed before it is
//! written. Each thing the person does is a step that can be undone.

mod changes;
mod overlay;
mod undo;

use std::collections::{BTreeMap, BTreeSet};

use ferrous_db::{hex, DataType, Real};

use crate::grid::{Column, RowSource};

pub use changes::{change_of, glimpse, literal, Change, ChangeKind, TableSql, SEEN_BYTES};
pub use overlay::{Overlay, SortKey};
use undo::{Op, Step};

/// The text of a cell, or `None` for NULL.
pub type Value = Option<String>;

/// The kinds of value a column can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    Integer,
    Real,
    Text,
    Boolean,
    Blob,
}

impl ValueKind {
    pub const ALL: [ValueKind; 5] = [
        ValueKind::Integer,
        ValueKind::Real,
        ValueKind::Text,
        ValueKind::Boolean,
        ValueKind::Blob,
    ];

    /// The kind of a type, as the engine keeps it.
    pub fn of(declared: &str) -> Self {
        match declared {
            "INTEGER" => ValueKind::Integer,
            "REAL" => ValueKind::Real,
            "BOOLEAN" => ValueKind::Boolean,
            "BLOB" => ValueKind::Blob,
            _ => ValueKind::Text,
        }
    }

    /// The type, as it is written in SQL.
    pub fn name(self) -> &'static str {
        match self {
            ValueKind::Integer => "INTEGER",
            ValueKind::Real => "REAL",
            ValueKind::Text => "TEXT",
            ValueKind::Boolean => "BOOLEAN",
            ValueKind::Blob => "BLOB",
        }
    }

    pub fn is_number(self) -> bool {
        matches!(self, ValueKind::Integer | ValueKind::Real)
    }
}

/// A row, whatever the order the rows are shown in and whatever happens to the
/// others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RowId {
    /// The id the engine gave to a stored row.
    Stored(i64),
    /// Position of a new row among the new ones.
    New(usize),
}

/// Rows that are stored, each with an id of its own. They are read by their
/// positions.
/// Why a cell of a column that the database computes is not changed.
pub fn computed(column: &str) -> String {
    tr!(
        format!("A coluna {column} é calculada pelo banco: ela não recebe valor."),
        format!("Column {column} is computed by the database: it takes no value.")
    )
}

pub trait StoredSource: RowSource {
    /// The id of the row at a position.
    fn id(&self, position: usize) -> Option<i64>;

    /// The position of the row with an id, while there is one.
    fn position(&self, id: i64) -> Option<usize>;

    /// The text of a cell of the row with an id.
    fn value(&self, id: i64, column: usize) -> Value {
        self.cell(self.position(id)?, column)
    }
}

#[derive(Debug, Default)]
pub struct Pending {
    /// Counts the steps, so what is derived from the changes can be kept.
    revision: u64,
    /// New values of stored cells, by the id of the row and the column.
    edits: BTreeMap<(i64, usize), Value>,
    /// Ids of rows.
    deleted: BTreeSet<i64>,
    /// New rows, shown after the stored ones.
    inserted: Vec<Vec<Value>>,
    /// The step being made, with what takes each part of it back.
    step: Option<Step>,
    undo: Vec<Step>,
    redo: Vec<Step>,
}

impl Pending {
    pub fn is_empty(&self) -> bool {
        self.edits.is_empty() && self.deleted.is_empty() && self.inserted.is_empty()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn new_rows(&self) -> usize {
        self.inserted.len()
    }

    /// Forgets all changes and steps, once they are written.
    pub fn clear(&mut self) {
        *self = Pending {
            revision: self.revision + 1,
            ..Pending::default()
        };
    }

    /// The changes without their steps, to be looked at somewhere else.
    pub fn snapshot(&self) -> Pending {
        Pending {
            revision: self.revision,
            edits: self.edits.clone(),
            deleted: self.deleted.clone(),
            inserted: self.inserted.clone(),
            ..Pending::default()
        }
    }

    /// Changes one cell. Giving a stored cell the value it already has undoes
    /// the edit. The error says why the value does not fit the column, or
    /// that the column is one the database computes.
    pub fn set(
        &mut self,
        stored: &dyn StoredSource,
        row: RowId,
        column: usize,
        value: Value,
    ) -> Result<(), String> {
        if stored.columns()[column].generated {
            return Err(computed(&stored.columns()[column].name));
        }
        let value = value
            .map(|text| accepted(&stored.columns()[column], text))
            .transpose()?;
        self.step(|pending| {
            match row {
                RowId::New(index) => pending.put_new_cell(index, column, value),
                RowId::Stored(row) if stored.value(row, column) == value => {
                    pending.put_edit(row, column, None);
                }
                RowId::Stored(row) => pending.put_edit(row, column, Some(value)),
            }
            Ok(())
        })
    }

    /// Marks the stored rows for deletion and drops the new ones; or, when
    /// nothing is left to mark or drop, unmarks them.
    pub fn toggle_delete(&mut self, rows: &[RowId]) {
        let is_gone = |row: &RowId| matches!(row, RowId::Stored(row) if self.deleted.contains(row));
        let delete = !rows.iter().all(is_gone);
        self.always(|pending| {
            let mut new: Vec<usize> = Vec::new();
            for &row in rows {
                match row {
                    RowId::Stored(row) => pending.put_deleted(row, delete),
                    RowId::New(index) => new.push(index),
                }
            }
            // From the end, so the positions before it stay the same.
            new.sort_unstable();
            for index in new.into_iter().rev() {
                pending.remove_new(index);
            }
        });
    }

    /// Adds an empty row.
    pub fn insert(&mut self, columns: usize) -> RowId {
        let index = self.inserted.len();
        self.always(|pending| pending.add_new(index, vec![None; columns]));
        RowId::New(index)
    }

    /// Gives up the changes to one row.
    pub fn revert(&mut self, row: RowId) {
        self.always(|pending| match row {
            RowId::New(index) => pending.remove_new(index),
            RowId::Stored(row) => {
                pending.put_deleted(row, false);
                let columns: Vec<usize> = (pending.edits)
                    .range((row, 0)..=(row, usize::MAX))
                    .map(|(&(_, column), _)| column)
                    .collect();
                for column in columns {
                    pending.put_edit(row, column, None);
                }
            }
        });
    }

    /// Gives up all changes, in a step that can be undone.
    pub fn discard(&mut self) {
        self.always(|pending| {
            let edits: Vec<(i64, usize)> = pending.edits.keys().copied().collect();
            for (row, column) in edits {
                pending.put_edit(row, column, None);
            }
            let deleted: Vec<i64> = pending.deleted.iter().copied().collect();
            for row in deleted {
                pending.put_deleted(row, false);
            }
            for index in (0..pending.inserted.len()).rev() {
                pending.remove_new(index);
            }
        });
    }

    /// Does `work`, which cannot fail, as one step.
    fn always(&mut self, work: impl FnOnce(&mut Self)) {
        let done: Result<(), std::convert::Infallible> = self.step(|pending| {
            work(pending);
            Ok(())
        });
        match done {
            Ok(()) => {}
            Err(never) => match never {},
        }
    }

    /// Does `work` as one step. If it fails, nothing of it is left.
    pub fn step<E>(&mut self, work: impl FnOnce(&mut Self) -> Result<(), E>) -> Result<(), E> {
        if self.step.is_some() {
            // Part of a larger step, which takes care of the rest.
            return work(self);
        }
        self.step = Some(Step::default());
        let result = work(self);
        let done = self.step.take().unwrap_or_default();
        if done.is_empty() {
            return result;
        }
        if result.is_err() {
            self.take_back(done);
            return result;
        }
        self.revision += 1;
        self.redo.clear();
        undo::push(&mut self.undo, done);
        result
    }

    /// Keeps the changes, but not how to take them back: the rows they were
    /// made in may be others now.
    pub fn forget_steps(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Takes back the last step. Returns a cell that it changed, if it is
    /// still there.
    pub fn undo(&mut self) -> Option<(RowId, usize)> {
        let step = self.undo.pop()?;
        let back = self.take_back(step);
        let place = back.place(true);
        self.redo.push(back);
        place
    }

    /// Does again the last step that was taken back.
    pub fn redo(&mut self) -> Option<(RowId, usize)> {
        let step = self.redo.pop()?;
        let back = self.take_back(step);
        let place = back.place(false);
        undo::push(&mut self.undo, back);
        place
    }

    /// Takes a step back and returns the step that does it again.
    fn take_back(&mut self, step: Step) -> Step {
        self.step = Some(Step::default());
        for op in step.into_ops().rev() {
            match op {
                Op::Edit {
                    row,
                    column,
                    before,
                } => self.put_edit(row, column, before),
                Op::Deleted { row, before } => self.put_deleted(row, before),
                Op::NewCell {
                    index,
                    column,
                    before,
                } => self.put_new_cell(index, column, before),
                Op::Added { index } => self.remove_new(index),
                Op::Removed { index, cells } => self.add_new(index, cells),
            }
        }
        self.revision += 1;
        self.step.take().unwrap_or_default()
    }

    // The only functions that change anything. Each notes what takes it back.

    fn note(&mut self, op: Op) {
        if let Some(step) = &mut self.step {
            step.push(op);
        }
    }

    fn put_edit(&mut self, row: i64, column: usize, value: Option<Value>) {
        let before = match value.clone() {
            Some(value) => self.edits.insert((row, column), value),
            None => self.edits.remove(&(row, column)),
        };
        if before != value {
            self.note(Op::Edit {
                row,
                column,
                before,
            });
        }
    }

    fn put_deleted(&mut self, row: i64, deleted: bool) {
        let changed = if deleted {
            self.deleted.insert(row)
        } else {
            self.deleted.remove(&row)
        };
        if changed {
            self.note(Op::Deleted {
                row,
                before: !deleted,
            });
        }
    }

    fn put_new_cell(&mut self, index: usize, column: usize, value: Value) {
        let cell = (self.inserted.get_mut(index)).and_then(|cells| cells.get_mut(column));
        if let Some(cell) = cell.filter(|cell| **cell != value) {
            let before = std::mem::replace(cell, value);
            self.note(Op::NewCell {
                index,
                column,
                before,
            });
        }
    }

    fn add_new(&mut self, index: usize, cells: Vec<Value>) {
        self.inserted.insert(index, cells);
        self.note(Op::Added { index });
    }

    fn remove_new(&mut self, index: usize) {
        if index < self.inserted.len() {
            let cells = self.inserted.remove(index);
            self.note(Op::Removed { index, cells });
        }
    }
}

/// `text` as a value of `column`, or why it is not one.
pub fn accepted(column: &Column, text: String) -> Result<String, String> {
    let name = &column.name;
    let given = || short(&text);
    match ValueKind::of(&column.data_type) {
        ValueKind::Text => Ok(text),
        ValueKind::Integer => match text.trim().parse::<i64>() {
            Ok(number) => Ok(number.to_string()),
            Err(_) => Err(tr!(
                format!(
                    "A coluna {name} aceita só números inteiros, e não \"{}\".",
                    given()
                ),
                format!(
                    "Column {name} takes only whole numbers, not \"{}\".",
                    given()
                )
            )),
        },
        ValueKind::Real => match real(&text) {
            Some(number) => Ok(number.to_string()),
            None => Err(tr!(
                format!(
                    "A coluna {name} aceita só números, como 2.5, e não \"{}\".",
                    given()
                ),
                format!(
                    "Column {name} takes only numbers, such as 2.5, not \"{}\".",
                    given()
                )
            )),
        },
        ValueKind::Blob => match bytes(&text) {
            Some(bytes) => Ok(DataType::Blob(bytes.into()).get_value()),
            None => Err(tr!(
                format!(
                    "A coluna {name} aceita só bytes, como x'0AFF', e não \"{}\".",
                    given()
                ),
                format!(
                    "Column {name} takes only bytes, such as x'0AFF', not \"{}\".",
                    given()
                )
            )),
        },
        ValueKind::Boolean => match text.trim().to_lowercase().as_str() {
            "true" => Ok("true".to_string()),
            "false" => Ok("false".to_string()),
            _ => Err(tr!(
                format!(
                    "A coluna {name} aceita só true ou false, e não \"{}\".",
                    given()
                ),
                format!(
                    "Column {name} takes only true or false, not \"{}\".",
                    given()
                )
            )),
        },
    }
}

/// The number a text is. It can have a comma for its point, as it is written
/// in Portuguese.
pub fn real(text: &str) -> Option<Real> {
    // With both it has two points, and is no number.
    Real::parse(&text.trim().replace(',', "."))
}

/// The bytes a text is, as `x'0AFF'` or only the digits.
pub fn bytes(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    let quoted = |text: &str| {
        let inside = text.strip_prefix(['x', 'X'])?.strip_prefix('\'')?;
        Some(inside.strip_suffix('\'')?.to_string())
    };
    match quoted(text) {
        Some(digits) => hex::decode(&digits),
        None => hex::decode(text.strip_prefix("\\x").unwrap_or(text)),
    }
}

/// The start of a text, to be quoted in a message.
fn short(text: &str) -> String {
    const LONGEST: usize = 40;
    let mut start: String = text.chars().take(LONGEST).collect();
    if text.chars().nth(LONGEST).is_some() {
        start.push('…');
    }
    start
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{grid::RowState, sample::SampleTable};

    fn table() -> SampleTable {
        SampleTable::customers(10)
    }

    fn names() -> TableSql {
        let columns = ["id", "nome", "email", "cidade", "idade", "ativo"];
        TableSql {
            table: "clientes".to_string(),
            columns: columns.map(str::to_string).to_vec(),
            key: Some(0),
        }
    }

    fn sql(pending: &Pending) -> Vec<String> {
        let changes = pending.changes(&names(), &table());
        changes.into_iter().map(|change| change.sql).collect()
    }

    fn some(text: &str) -> Value {
        Some(text.to_string())
    }

    fn set(pending: &mut Pending, row: usize, column: usize, value: Value) {
        pending
            .set(&table(), RowId::Stored(id(row)), column, value)
            .unwrap();
    }

    fn toggle(pending: &mut Pending, row: usize) {
        pending.toggle_delete(&[RowId::Stored(id(row))]);
    }

    /// The id of the row at a position of the sample.
    fn id(position: usize) -> i64 {
        table().id(position).unwrap()
    }

    #[test]
    fn edits_of_one_row_become_one_update() {
        let mut pending = Pending::default();
        set(&mut pending, 2, 3, some("Recife Antigo"));
        set(&mut pending, 2, 4, some("58"));
        assert_eq!(
            sql(&pending),
            ["UPDATE clientes SET cidade = 'Recife Antigo', idade = 58 WHERE id = 3;"]
        );
    }

    #[test]
    fn the_value_before_an_edit_is_kept() {
        let mut pending = Pending::default();
        set(&mut pending, 2, 3, some("Caruaru"));
        let changes = pending.changes(&names(), &table());
        assert_eq!(changes[0].before, table().cell(2, 3));
        assert_eq!(
            (changes[0].row, changes[0].column),
            (RowId::Stored(id(2)), 3)
        );
    }

    #[test]
    fn typing_the_stored_value_back_undoes_the_edit() {
        let mut pending = Pending::default();
        set(&mut pending, 2, 3, some("Caruaru"));
        set(&mut pending, 2, 3, table().cell(2, 3));
        assert!(pending.is_empty());
    }

    #[test]
    fn quotes_in_text_are_escaped() {
        let mut pending = Pending::default();
        set(&mut pending, 0, 1, some("D'Ávila"));
        assert_eq!(
            sql(&pending),
            ["UPDATE clientes SET nome = 'D''Ávila' WHERE id = 1;"]
        );
    }

    #[test]
    fn a_value_of_the_wrong_type_is_refused_and_changes_nothing() {
        let mut pending = Pending::default();
        let row = RowId::Stored(id(0));
        let error = pending.set(&table(), row, 4, some("trinta")).unwrap_err();
        assert!(
            error.contains("idade") && error.contains("trinta"),
            "{error}"
        );
        assert!(pending.set(&table(), row, 5, some("sim")).is_err());
        assert!(pending.is_empty() && !pending.can_undo());
        assert!(pending.set(&table(), row, 4, some("-3")).is_ok());
        let long = pending.set(&table(), row, 4, some(&"x".repeat(900)));
        assert!(long.unwrap_err().len() < 200);
    }

    #[test]
    fn numbers_and_bytes_are_read_as_they_are_written_by_people() {
        for (text, number) in [
            ("2.5", Some("2.5")),
            (" 2,5 ", Some("2.5")),
            ("-,5", Some("-0.5")),
            ("10", Some("10.0")),
            ("1e3", Some("1000.0")),
            ("-0", Some("0.0")),
            ("1.234,5", None),
            ("1,2,3", None),
            ("1 000", None),
            ("inf", None),
            ("nan", None),
            ("1e999", None),
            ("", None),
        ] {
            let read = real(text).map(|number| number.to_string());
            assert_eq!(read.as_deref(), number, "{text}");
        }
        for (text, read) in [
            ("x'0aFF'", Some(vec![10, 255])),
            (" X'00' ", Some(vec![0])),
            ("0a", Some(vec![10])),
            ("\\x0a", Some(vec![10])),
            ("x''", Some(vec![])),
            ("", Some(vec![])),
            ("x'0'", None),
            ("x'00", None),
            ("0g", None),
            ("texto", None),
        ] {
            assert_eq!(bytes(text), read, "{text}");
        }
        let column = |kind: ValueKind| Column::new("c", kind.name(), crate::grid::Align::Left);
        let accept = |kind, text: &str| accepted(&column(kind), text.to_string());
        assert_eq!(accept(ValueKind::Real, "7"), Ok("7.0".to_string()));
        assert_eq!(accept(ValueKind::Blob, "ff"), Ok("x'FF'".to_string()));
        assert!(accept(ValueKind::Real, "dois")
            .unwrap_err()
            .contains("dois"));
        assert!(accept(ValueKind::Blob, "dois")
            .unwrap_err()
            .contains("dois"));
        for kind in ValueKind::ALL {
            assert_eq!(ValueKind::of(kind.name()), kind);
        }
    }

    #[test]
    fn a_value_of_the_wrong_type_is_refused_in_english() {
        use crate::i18n::{with, Language};
        let column = |kind: ValueKind| Column::new("c", kind.name(), crate::grid::Align::Left);
        let refused = |kind, text: &str| accepted(&column(kind), text.to_string()).unwrap_err();
        with(Language::English, || {
            assert_eq!(
                refused(ValueKind::Integer, "1,5"),
                "Column c takes only whole numbers, not \"1,5\"."
            );
            assert_eq!(
                refused(ValueKind::Real, "dois"),
                "Column c takes only numbers, such as 2.5, not \"dois\"."
            );
            assert_eq!(
                refused(ValueKind::Blob, "0g"),
                "Column c takes only bytes, such as x'0AFF', not \"0g\"."
            );
            assert_eq!(
                refused(ValueKind::Boolean, "sim"),
                "Column c takes only true or false, not \"sim\"."
            );
            assert_eq!(
                computed("nivel"),
                "Column nivel is computed by the database: it takes no value."
            );
        });
    }

    #[test]
    fn values_are_kept_the_way_the_engine_writes_them() {
        let mut pending = Pending::default();
        set(&mut pending, 0, 4, some(" +007 "));
        set(&mut pending, 0, 5, some("TRUE"));
        assert_eq!(
            sql(&pending),
            ["UPDATE clientes SET idade = 7, ativo = true WHERE id = 1;"]
        );
    }

    #[test]
    fn rows_are_deleted_before_their_keys_are_used_again() {
        let mut pending = Pending::default();
        set(&mut pending, 3, 0, some("9"));
        toggle(&mut pending, 8);
        assert_eq!(
            sql(&pending),
            [
                "DELETE FROM clientes WHERE id = 9;",
                "UPDATE clientes SET id = 9 WHERE id = 4;",
            ]
        );
    }

    #[test]
    fn null_is_not_the_text_null() {
        let mut pending = Pending::default();
        set(&mut pending, 0, 1, None);
        set(&mut pending, 1, 1, some("NULL"));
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
        set(&mut pending, 5, 3, some("Caruaru"));
        toggle(&mut pending, 5);
        assert_eq!(sql(&pending), ["DELETE FROM clientes WHERE id = 6;"]);
        toggle(&mut pending, 5);
        assert_eq!(
            sql(&pending),
            ["UPDATE clientes SET cidade = 'Caruaru' WHERE id = 6;"]
        );
    }

    #[test]
    fn a_new_row_names_only_the_columns_it_fills() {
        let mut pending = Pending::default();
        let row = pending.insert(6);
        assert_eq!(row, RowId::New(0));
        assert!(sql(&pending).is_empty(), "an empty row is not SQL yet");
        pending.set(&table(), row, 0, some("11")).unwrap();
        pending.set(&table(), row, 1, some("Nilo Ferraz")).unwrap();
        assert_eq!(
            sql(&pending),
            ["INSERT INTO clientes (id, nome) VALUES (11, 'Nilo Ferraz');"]
        );
        pending.toggle_delete(&[row]);
        assert!(pending.is_empty());
    }

    #[test]
    fn rows_of_every_kind_are_deleted_together() {
        let mut pending = Pending::default();
        let new: Vec<RowId> = (0..3).map(|_| pending.insert(6)).collect();
        pending.set(&table(), new[1], 1, some("fica")).unwrap();
        toggle(&mut pending, 1);
        pending.toggle_delete(&[RowId::Stored(id(1)), RowId::Stored(id(2)), new[0], new[2]]);
        // One of them was already marked, so all are.
        assert_eq!(
            sql(&pending),
            [
                "DELETE FROM clientes WHERE id = 2;",
                "DELETE FROM clientes WHERE id = 3;",
                "INSERT INTO clientes (nome) VALUES ('fica');",
            ]
        );
        pending.toggle_delete(&[RowId::Stored(id(1)), RowId::Stored(id(2))]);
        assert_eq!(sql(&pending).len(), 1);
    }

    #[test]
    fn every_step_can_be_undone_and_done_again() {
        let mut pending = Pending::default();
        let mut states = vec![sql(&pending)];
        let mut keep = |pending: &Pending| states.push(sql(pending));
        set(&mut pending, 2, 3, some("Caruaru"));
        keep(&pending);
        set(&mut pending, 2, 3, some("Olinda Velha"));
        keep(&pending);
        toggle(&mut pending, 4);
        keep(&pending);
        let row = pending.insert(6);
        pending.set(&table(), row, 1, some("Nilo")).unwrap();
        keep(&pending);
        pending.revert(RowId::Stored(id(2)));
        keep(&pending);
        pending.discard();
        keep(&pending);
        assert_eq!(states.last().unwrap(), &[""; 0]);

        // The new row was a step of its own, which shows no SQL.
        for at in [5, 4, 3, 3, 2, 1, 0] {
            assert!(pending.can_undo());
            pending.undo();
            assert_eq!(sql(&pending), states[at], "back to {at}");
        }
        assert!(pending.is_empty() && !pending.can_undo());
        assert!(pending.undo().is_none());
        for at in [1, 2, 3, 3, 4, 5, 6] {
            assert!(pending.can_redo());
            pending.redo();
            assert_eq!(sql(&pending), states[at], "forward to {at}");
        }
        assert!(!pending.can_redo());

        pending.undo();
        set(&mut pending, 0, 1, some("outra"));
        assert!(!pending.can_redo(), "a new step starts another future");
    }

    #[test]
    fn a_step_that_fails_leaves_nothing() {
        let mut pending = Pending::default();
        set(&mut pending, 1, 1, some("antes"));
        let before = sql(&pending);
        let result = pending.step(|pending| {
            let row = pending.insert(6);
            pending.set(&table(), row, 1, some("a"))?;
            pending.set(&table(), RowId::Stored(id(1)), 1, some("b"))?;
            pending.toggle_delete(&[RowId::Stored(id(3))]);
            pending.set(&table(), row, 4, some("não é número"))
        });
        assert!(result.is_err());
        assert_eq!(sql(&pending), before);
        pending.undo();
        assert!(pending.is_empty(), "the failed step is not among the steps");
    }

    #[test]
    fn a_step_says_where_it_was() {
        let mut pending = Pending::default();
        set(&mut pending, 7, 2, some("x@y"));
        assert_eq!(pending.undo(), Some((RowId::Stored(id(7)), 2)));
        assert_eq!(pending.redo(), Some((RowId::Stored(id(7)), 2)));
        pending.insert(6);
        assert_eq!(pending.undo(), None, "the row is not there anymore");
        assert_eq!(pending.redo(), Some((RowId::New(0), 0)));
    }

    #[test]
    fn the_overlay_shows_the_changes_over_the_stored_rows() {
        let mut pending = Pending::default();
        set(&mut pending, 2, 3, some("Caruaru"));
        toggle(&mut pending, 5);
        pending.insert(6);
        let overlay = Overlay::new(table(), &pending);
        assert_eq!(overlay.row_count(), 11);
        assert_eq!(overlay.cell(2, 3).as_deref(), Some("Caruaru"));
        assert!(overlay.is_edited(2, 3) && !overlay.is_edited(2, 4));
        assert_eq!(overlay.row_state(1), RowState::Stored);
        assert_eq!(overlay.row_state(2), RowState::Edited);
        assert_eq!(overlay.row_state(5), RowState::Deleted);
        assert_eq!(overlay.row_state(10), RowState::Inserted);
        assert_eq!(overlay.cell(10, 0), None);
    }

    #[test]
    fn the_overlay_shows_rows_in_another_order_with_the_new_ones_last() {
        let mut pending = Pending::default();
        set(&mut pending, 7, 3, some("Caruaru"));
        toggle(&mut pending, 2);
        let new = pending.insert(6);
        let view = [7, 2, 9];
        let overlay = Overlay {
            view: Some(&view),
            ..Overlay::new(table(), &pending)
        };
        assert_eq!(overlay.row_count(), 4);
        assert_eq!(overlay.cell(0, 3).as_deref(), Some("Caruaru"));
        assert!(overlay.is_edited(0, 3));
        assert_eq!(overlay.row_state(1), RowState::Deleted);
        assert_eq!(overlay.cell(2, 0).as_deref(), Some("10"));
        assert_eq!(overlay.row_state(3), RowState::Inserted);
        assert_eq!(overlay.row_id(0), RowId::Stored(id(7)));
        assert_eq!(overlay.row_id(3), new);
        assert_eq!(overlay.row_of(RowId::Stored(id(9))), Some(2));
        assert_eq!(overlay.row_of(RowId::Stored(id(0))), None, "filtered out");
        assert_eq!(overlay.row_of(RowId::Stored(999)), None, "not there");
        assert_eq!(overlay.row_of(new), Some(3));
        assert_eq!(overlay.row_number(0), 7, "the number of the stored row");
    }
}
