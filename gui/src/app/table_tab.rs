//! An open table: how its rows are arranged and what was changed in them.

use std::sync::Arc;

use ferrous_db::FerrousDB;

use super::find::{Find, Moment};
use crate::{
    engine::{self, Arrangement, SaveError, StoredRows},
    format::{count, thousands},
    grid::{
        clipboard::{self, Block, MOST_CELLS},
        Area, CellPos, Column, GridState, RowSource as _,
    },
    pending::{Change, Overlay, Pending, RowId, SortKey, TableSql, Value, ValueKind},
};

/// Longest text that can be changed in the window for texts.
pub const LONGEST_TEXT: usize = 200_000;

pub struct TableTab {
    pub name: String,
    pub columns: Vec<Column>,
    pub sql: TableSql,
    pub grid: GridState,
    pub pending: Pending,
    /// Why the last edit was not accepted.
    pub error: Option<String>,
    /// Something to know, until the cursor moves.
    pub note: Option<Note>,
    /// Why the changes were not written.
    pub failed: Option<SaveError>,
    /// Set when the change that failed has to be brought into view.
    pub show_failed: bool,
    /// The change that is marked in the review.
    pub marked: usize,
    pub find: Find,
    /// What is in the filter field.
    pub filter: String,
    pub filter_error: Option<String>,
    /// Set when the keyboard has to go to the filter field.
    pub focus_filter: bool,
    /// How the person wants the rows.
    pub wanted: Arrangement,
    /// How they are.
    applied: Arrangement,
    /// Positions of the rows shown. `None` shows all, in their own order.
    view: Option<Arc<Vec<usize>>>,
    /// Whether the stored rows changed since they were arranged.
    stale: bool,
    /// Counts the changes to the rows shown, other than the pending ones.
    epoch: u64,
    /// Counts the changes to the stored rows.
    generation: u64,
    /// An arrangement that arrived while a cell was being edited. Its place on
    /// the screen must not become another cell's.
    arrived: Option<(Arrangement, Arranged)>,
    changes: Option<(u64, Vec<Change>)>,
    /// What it shows, when it is a view.
    own: Option<OwnRows>,
}

/// The rows of a view, in a database of their own that has it as a table.
struct OwnRows {
    db: Arc<FerrousDB>,
    /// Whether they are those of now, and whether any were read yet.
    fresh: bool,
    read: bool,
    /// Why they could not be read.
    failed: Option<String>,
}

/// The positions of the rows in an arrangement, where `None` is all of them in
/// their own order; or why they could not be arranged.
type Arranged = Result<Option<Vec<usize>>, String>;

pub struct Note {
    at: CellPos,
    pub text: String,
    pub error: bool,
}

/// What was copied, to be pasted back the same.
pub struct Copied {
    pub text: String,
    pub block: Block,
}

impl TableTab {
    pub fn new(db: &FerrousDB, name: &str) -> Option<Self> {
        if !db.tables.contains_key(name) {
            let own = Arc::new(engine::unread_view(db, name)?);
            let mut tab = TableTab::new(&own, name)?;
            tab.own = Some(OwnRows {
                db: own,
                fresh: false,
                read: false,
                failed: None,
            });
            return Some(tab);
        }
        let table = db.tables.get(name)?;
        Some(TableTab {
            name: name.to_string(),
            columns: engine::columns(&table.schema),
            sql: engine::table_sql(table),
            grid: GridState::default(),
            pending: Pending::default(),
            error: None,
            note: None,
            failed: None,
            show_failed: false,
            marked: 0,
            find: Find::default(),
            filter: String::new(),
            filter_error: None,
            focus_filter: false,
            wanted: Arrangement::default(),
            applied: Arrangement::default(),
            view: None,
            stale: false,
            epoch: 0,
            generation: 0,
            arrived: None,
            changes: None,
            own: None,
        })
    }

    /// Whether it is a view, whose rows are not changed here.
    pub fn is_view(&self) -> bool {
        self.own.is_some()
    }

    /// The database that has its rows, which is `db` unless it is a view.
    pub fn rows_db(&self, db: &Arc<FerrousDB>) -> Arc<FerrousDB> {
        match &self.own {
            Some(own) => Arc::clone(&own.db),
            None => Arc::clone(db),
        }
    }

    /// Whether the rows of the view have to be read, and whether there is
    /// nothing to show until they are.
    pub fn is_unread(&self) -> bool {
        self.own.as_ref().is_some_and(|own| !own.fresh)
    }

    pub fn is_empty_view(&self) -> bool {
        self.own.as_ref().is_some_and(|own| !own.read)
    }

    /// Takes the rows of the view.
    pub fn read(&mut self, db: FerrousDB) {
        self.own = Some(OwnRows {
            db: Arc::new(db),
            fresh: true,
            read: true,
            failed: None,
        });
        self.generation += 1;
        self.view = None;
        self.stale = !self.applied.is_natural();
    }

    /// Takes why the rows of the view could not be read. Reading them again
    /// would end the same, until something is written.
    pub fn not_read(&mut self, why: String) {
        if let Some(own) = &mut self.own {
            // Those of before are not to be seen, copied or found.
            own.db = Arc::new(crate::schema::trial::without_rows(&own.db));
            own.fresh = true;
            own.failed = Some(why);
        }
        self.generation += 1;
        self.view = None;
        self.wanted = self.applied.clone();
        self.filter = self.applied.filter.clone();
        self.stale = false;
    }

    /// Why there are no rows of the view to show.
    pub fn view_error(&self) -> Option<&str> {
        self.own.as_ref()?.failed.as_deref()
    }

    /// The rows of the view may be others now.
    pub fn forget_rows(&mut self) {
        if let Some(own) = &mut self.own {
            own.fresh = false;
        }
        self.arrived = None;
    }

    pub fn stored<'a>(&'a self, db: &'a FerrousDB) -> StoredRows<'a> {
        stored_rows(&self.name, &self.columns, db)
    }

    /// The rows as they are shown.
    pub fn overlay<'a>(&'a self, db: &'a FerrousDB) -> Overlay<'a, StoredRows<'a>> {
        Overlay {
            view: self.view.as_ref().map(|view| view.as_slice()),
            sort: &self.applied.sort,
            ..Overlay::new(self.stored(db), &self.pending)
        }
    }

    /// The grid and, apart from it, the rows it shows.
    pub fn parts<'a>(
        &'a mut self,
        db: &'a FerrousDB,
        matches: &'a [CellPos],
        editable: bool,
    ) -> (&'a str, &'a mut GridState, Overlay<'a, StoredRows<'a>>) {
        let overlay = Overlay {
            view: self.view.as_ref().map(|view| view.as_slice()),
            sort: &self.applied.sort,
            matches,
            editable,
            ..Overlay::new(stored_rows(&self.name, &self.columns, db), &self.pending)
        };
        (&self.name, &mut self.grid, overlay)
    }

    pub fn moment(&self) -> Moment {
        Moment {
            revision: self.pending.revision(),
            epoch: self.epoch,
        }
    }

    pub fn tell(&mut self, text: String, error: bool) {
        self.note = Some(Note {
            at: self.grid.cursor(),
            text,
            error,
        });
    }

    /// Forgets what was told, once the cursor is somewhere else.
    pub fn settle(&mut self) {
        if !self.grid.is_editing() {
            self.error = None;
        }
        let cursor = self.grid.cursor();
        if self.note.as_ref().is_some_and(|note| note.at != cursor) {
            self.note = None;
        }
    }

    // ------------------------------------------------------------- changes

    /// The changes that wait to be written.
    pub fn changes(&mut self, db: &FerrousDB) -> &[Change] {
        let revision = self.pending.revision();
        if !matches!(self.changes, Some((of, _)) if of == revision) {
            let stored = self.stored(db);
            let changes = self.pending.changes(&self.sql, &stored);
            self.changes = Some((revision, changes));
        }
        self.changes.as_ref().map_or(&[], |(_, changes)| changes)
    }

    pub fn change_count(&self) -> usize {
        match &self.changes {
            Some((revision, changes)) if *revision == self.pending.revision() => changes.len(),
            _ => 0,
        }
    }

    /// Forgets the changes, once they are written.
    pub fn written(&mut self) {
        self.pending.clear();
        self.error = None;
        self.failed = None;
        self.changes = None;
        self.rows_changed();
    }

    fn changed(&mut self) {
        self.failed = None;
        self.note = None;
    }

    /// The rows from one to another, as they are shown.
    fn row_ids(&self, db: &FerrousDB, first: usize, last: usize) -> Vec<RowId> {
        let overlay = self.overlay(db);
        let last = last.min(overlay.row_count().saturating_sub(1));
        if overlay.row_count() == 0 {
            return Vec::new();
        }
        (first..=last).map(|row| overlay.row_id(row)).collect()
    }

    /// Puts the cursor on a row, if it is shown. Returns whether it is.
    pub fn go_to(&mut self, db: &FerrousDB, row: RowId, column: usize) -> bool {
        match self.overlay(db).row_of(row) {
            Some(row) => {
                self.grid.move_to(CellPos { row, column });
                true
            }
            None => {
                let told = tr!(
                    "Esta linha está fora do filtro atual.",
                    "This row is outside the current filter."
                );
                self.tell(told.to_string(), false);
                false
            }
        }
    }

    /// Takes the text typed in a cell. Returns whether it was accepted.
    pub fn edit(&mut self, db: &FerrousDB, at: CellPos, text: String) -> bool {
        let Some(&row) = self.row_ids(db, at.row, at.row).first() else {
            return true;
        };
        match self.set(db, row, at.column, Some(text.clone())) {
            Ok(()) => {
                self.error = None;
                true
            }
            Err(reason) => {
                self.error = Some(tr!(
                    format!("{reason} Corrija ou pressione Esc para desistir."),
                    format!("{reason} Fix it or press Esc to give up.")
                ));
                self.grid.refuse_edit(at, text);
                false
            }
        }
    }

    /// Gives a value to a cell.
    pub fn set(
        &mut self,
        db: &FerrousDB,
        row: RowId,
        column: usize,
        value: Value,
    ) -> Result<(), String> {
        self.changed();
        let stored = stored_rows(&self.name, &self.columns, db);
        self.pending.set(&stored, row, column, value)
    }

    /// Changes cells as one step. What cannot be changed is left as it is.
    pub fn together(&mut self, db: &FerrousDB, work: impl FnOnce(&mut Pending, &StoredRows)) {
        self.changed();
        let stored = stored_rows(&self.name, &self.columns, db);
        let done: Result<(), ()> = self.pending.step(|pending| {
            work(pending, &stored);
            Ok(())
        });
        debug_assert!(done.is_ok(), "the work cannot fail");
    }

    /// Closes the cell editor, keeping what was typed. Returns whether it was
    /// accepted.
    pub fn finish_edit(&mut self, db: &FerrousDB) -> bool {
        match self.grid.take_edit() {
            Some(crate::grid::GridEvent::Edit { at, text }) => self.edit(db, at, text),
            _ => true,
        }
    }

    pub fn set_null(&mut self, db: &FerrousDB, area: Area) {
        if self.is_too_much(area, Act::Change) {
            return;
        }
        // What the database computes is left as it is.
        let free: Vec<usize> = (area.left..=area.right)
            .filter(|column| !self.columns[*column].generated)
            .collect();
        if free.is_empty() {
            return self.tell_computed(area.left);
        }
        let rows = self.row_ids(db, area.top, area.bottom);
        self.changed();
        let stored = stored_rows(&self.name, &self.columns, db);
        let result = self.pending.step(|pending| {
            for row in rows {
                for &column in &free {
                    pending.set(&stored, row, column, None)?;
                }
            }
            Ok(())
        });
        if let Err(error) = result {
            self.tell(error, true);
        }
    }

    /// Tells that the cells of a column are not changed here.
    pub fn tell_computed(&mut self, column: usize) {
        if let Some(column) = self.columns.get(column) {
            self.tell(crate::pending::computed(&column.name), false);
        }
    }

    pub fn toggle_delete(&mut self, db: &FerrousDB, first: usize, last: usize) {
        if last - first >= MOST_CELLS {
            let (rows, most) = (thousands(last - first + 1), thousands(MOST_CELLS));
            let text = tr!(
                format!("São {rows} linhas, e dá para excluir até {most} por vez."),
                format!("That is {rows} rows, and up to {most} can be deleted at a time.")
            );
            return self.tell(text, false);
        }
        let rows = self.row_ids(db, first, last);
        self.changed();
        self.pending.toggle_delete(&rows);
    }

    pub fn insert_row(&mut self, db: &FerrousDB) {
        self.changed();
        let row = self.pending.insert(self.columns.len());
        self.go_to(db, row, 0);
        self.grid.focus();
    }

    /// The cells of an area, to be copied. `None` when they are too many.
    pub fn copy(&mut self, db: &FerrousDB, area: Area) -> Option<Copied> {
        if self.is_too_much(area, Act::Copy) {
            return None;
        }
        let block = clipboard::block(&self.overlay(db), area);
        Some(Copied {
            text: clipboard::text(&block),
            block,
        })
    }

    /// Pastes a text over an area, all of it or nothing. `copied` is what was
    /// copied here last, which tells NULL from an empty text.
    pub fn paste(&mut self, db: &FerrousDB, area: Area, text: &str, copied: Option<&Copied>) {
        let own = copied.filter(|copied| same_text(&copied.text, text));
        let parsed: Vec<Vec<Pasted>> = match own {
            Some(copied) => (copied.block.iter())
                .map(|row| row.iter().cloned().map(Pasted::Value).collect())
                .collect(),
            None => (clipboard::parse(text).into_iter())
                .map(|row| row.into_iter().map(Pasted::Text).collect())
                .collect(),
        };
        let height = parsed.len();
        let width = parsed.iter().map(Vec::len).max().unwrap_or(0);
        if width == 0 {
            return;
        }
        // Over a larger area, the block is repeated if it fits exactly.
        let repeats = |there: usize, here: usize| there > here && there.is_multiple_of(here);
        let rows = if repeats(area.rows(), height) && area.columns().is_multiple_of(width) {
            area.rows()
        } else {
            height
        };
        let columns = if repeats(area.columns(), width) && area.rows().is_multiple_of(height) {
            area.columns()
        } else {
            width
        };
        let room = self.columns.len() - area.left;
        let target = Area {
            top: area.top,
            left: area.left,
            bottom: area.top + rows - 1,
            right: area.left + columns.min(room) - 1,
        };
        if self.is_too_much(target, Act::Paste) {
            return;
        }
        // What the database computes is left as it is, so that whole rows
        // can be pasted.
        if (target.left..=target.right).all(|column| self.columns[column].generated) {
            return self.tell_computed(target.left);
        }

        self.changed();
        let shown = self.overlay(db).row_count();
        let mut ids = self.row_ids(db, target.top, target.bottom);
        let numbers: Vec<usize> = {
            let overlay = self.overlay(db);
            (target.top..=target.bottom)
                .map(|row| match row < shown {
                    true => overlay.row_number(row),
                    false => overlay.last_number() + row - shown,
                })
                .collect()
        };
        let TableTab {
            name,
            columns: all,
            pending,
            ..
        } = self;
        let stored = stored_rows(name, all, db);
        let result: Result<(), String> = pending.step(|pending| {
            // Rows past the last one are added.
            while ids.len() < target.rows() {
                ids.push(pending.insert(all.len()));
            }
            for (r, &row) in ids.iter().enumerate() {
                let cells = &parsed[r % height];
                let taken = all.iter().enumerate().take(target.right + 1);
                for (column, kind) in taken.skip(target.left) {
                    let Some(cell) = cells.get((column - target.left) % width) else {
                        continue;
                    };
                    if kind.generated {
                        continue;
                    }
                    pending
                        .set(&stored, row, column, cell.value(kind))
                        .map_err(|reason| {
                            let number = numbers[r] + 1;
                            tr!(
                                format!("Linha {number}: {reason}"),
                                format!("Row {number}: {reason}")
                            )
                        })?;
                }
            }
            Ok(())
        });
        match result {
            Err(reason) => {
                let told = tr!(
                    format!("{reason} Nada foi colado."),
                    format!("{reason} Nothing was pasted.")
                );
                self.tell(told, true);
            }
            Ok(()) => {
                let corner = |row, column| CellPos { row, column };
                self.grid.select(
                    corner(target.top, target.left),
                    corner(target.bottom, target.right),
                );
                if columns > room {
                    self.tell(too_wide(columns - room), false);
                }
            }
        }
    }

    /// Whether an area has too many cells, which is told.
    fn is_too_much(&mut self, area: Area, act: Act) -> bool {
        let too_much = area.cells() > MOST_CELLS;
        if too_much {
            self.tell(too_many(area.cells(), act), false);
        }
        too_much
    }

    pub fn undo(&mut self, db: &FerrousDB) {
        self.changed();
        if let Some((row, column)) = self.pending.undo() {
            self.go_to(db, row, column);
        }
    }

    pub fn redo(&mut self, db: &FerrousDB) {
        self.changed();
        if let Some((row, column)) = self.pending.redo() {
            self.go_to(db, row, column);
        }
    }

    pub fn row_is_deleted(&self, db: &FerrousDB, row: usize) -> bool {
        use crate::grid::RowState;
        let overlay = self.overlay(db);
        row < overlay.row_count() && overlay.row_state(row) == RowState::Deleted
    }

    // --------------------------------------------------------- arrangement

    /// Whether the rows have to be arranged before they can be shown.
    pub fn is_stale(&self) -> bool {
        self.stale && !self.applied.is_natural()
    }

    /// The arrangement that has to be worked out, if there is one.
    pub fn to_arrange(&mut self, db: &FerrousDB) -> Option<Arrangement> {
        if self.grid.is_editing() {
            return None;
        }
        if let Some((arrangement, rows)) = self.arrived.take() {
            self.arranged(db, arrangement, rows);
        }
        if self.is_unread() {
            return Some(self.wanted.clone());
        }
        if self.wanted == self.applied && !self.stale {
            return None;
        }
        if self.wanted.is_natural() {
            // Nothing to work out.
            self.arranged(db, self.wanted.clone(), Ok(None));
            return None;
        }
        Some(self.wanted.clone())
    }

    /// Takes the rows of an arrangement, or why they could not be arranged.
    pub fn arranged(&mut self, db: &FerrousDB, arrangement: Arrangement, rows: Arranged) {
        if arrangement != self.wanted {
            // Something else was asked for in the meantime.
            return;
        }
        if self.grid.is_editing() {
            self.arrived = Some((arrangement, rows));
            return;
        }
        let CellPos { row, column } = self.grid.cursor();
        let on = match self.stale {
            true => None,
            false => self.row_ids(db, row, row).first().copied(),
        };
        match rows {
            Ok(rows) => {
                self.filter_error = None;
                self.applied = arrangement;
                self.view = rows.map(Arc::new);
            }
            Err(error) => {
                self.filter_error = Some(error);
                if self.stale {
                    // What it was arranged by is gone.
                    self.applied = Arrangement::default();
                    self.view = None;
                }
                self.wanted = self.applied.clone();
            }
        }
        self.stale = false;
        self.epoch += 1;
        self.note = None;
        // The cursor follows its row, or stays where it is.
        let overlay = self.overlay(db);
        let row = on.and_then(|row| overlay.row_of(row)).unwrap_or(row);
        self.grid.move_to(CellPos { row, column });
    }

    /// The stored rows may be others now.
    pub fn rows_changed(&mut self) {
        self.epoch += 1;
        self.generation += 1;
        self.arrived = None;
        self.stale = !self.applied.is_natural();
        // The positions in it may not be of any row.
        self.view = None;
        self.pending.forget_steps();
    }

    pub fn applied(&self) -> &Arrangement {
        &self.applied
    }

    /// Sorts by a column, in the next of its orders: ascending, descending
    /// and not at all.
    pub fn sort_by_header(&mut self, column: usize, add: bool) {
        let at = (self.wanted.sort.iter()).position(|key| key.column == column);
        let next = match at.map(|at| self.wanted.sort[at].descending) {
            None => Some(false),
            Some(false) => Some(true),
            Some(true) => None,
        };
        let key = next.map(|descending| SortKey { column, descending });
        if !add {
            self.wanted.sort = key.into_iter().collect();
            return;
        }
        match (at, key) {
            (Some(at), Some(key)) => self.wanted.sort[at] = key,
            (Some(at), None) => {
                self.wanted.sort.remove(at);
            }
            (None, Some(key)) => self.wanted.sort.push(key),
            (None, None) => {}
        }
    }

    pub fn sort(&mut self, descending: bool) {
        let column = self.grid.cursor().column;
        self.wanted.sort = vec![SortKey { column, descending }];
    }

    pub fn set_filter(&mut self, filter: &str) {
        self.filter = filter.to_string();
        self.filter_error = None;
        self.wanted.filter = filter.trim().to_string();
    }

    /// Keeps only the rows with the value of the cell the cursor is on.
    pub fn filter_by_value(&mut self, db: &FerrousDB) {
        let CellPos { row, column } = self.grid.cursor();
        let overlay = self.overlay(db);
        if row >= overlay.row_count() {
            return;
        }
        let value = overlay.cell(row, column);
        let name = &self.sql.columns[column];
        let condition = match &value {
            None => format!("{name} IS NULL"),
            Some(_) => {
                let literal = crate::pending::literal(&self.columns[column], &value);
                format!("{name} = {literal}")
            }
        };
        let filter = match self.applied.filter.trim() {
            "" => condition,
            before => format!("({before}) AND {condition}"),
        };
        self.set_filter(&filter);
    }

    /// The number of stored rows shown, when they are not all of them.
    pub fn filtered(&self) -> Option<usize> {
        let view = self.view.as_ref()?;
        (!self.applied.filter.trim().is_empty()).then_some(view.len())
    }

    /// Changes when a stored row may be at another position.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// What is needed to look for a text somewhere else.
    pub fn view(&self) -> Option<Arc<Vec<usize>>> {
        self.view.clone()
    }

    /// Takes what is known of the table again, after the database was away.
    pub fn refresh(&mut self, db: &FerrousDB) {
        self.changes = None;
        self.changes(db);
    }
}

/// What is done to many cells at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Act {
    Change,
    Copy,
    Paste,
}

/// Tells that an area has more cells than can be taken at once.
fn too_many(cells: usize, act: Act) -> String {
    let (cells, most) = (thousands(cells), thousands(MOST_CELLS));
    match crate::i18n::current() {
        crate::i18n::Language::Portuguese => {
            let what = match act {
                Act::Change => "mudar",
                Act::Copy => "copiar",
                Act::Paste => "colar",
            };
            format!("São {cells} células, e dá para {what} até {most} por vez.")
        }
        crate::i18n::Language::English => {
            let what = match act {
                Act::Change => "changed",
                Act::Copy => "copied",
                Act::Paste => "pasted",
            };
            format!("That is {cells} cells, and up to {most} can be {what} at a time.")
        }
    }
}

/// Tells that a pasted block had columns past the last one of the table.
fn too_wide(lost: usize) -> String {
    tr!(
        format!(
            "{} a mais não couberam na tabela.",
            count(lost, "coluna", "colunas")
        ),
        match lost {
            1 => "1 more column did not fit in the table.".to_string(),
            n => format!("{} more columns did not fit in the table.", thousands(n)),
        }
    )
}

/// A cell to be pasted.
enum Pasted {
    /// Copied here.
    Value(Value),
    /// From another program.
    Text(String),
}

impl Pasted {
    fn value(&self, column: &Column) -> Value {
        match self {
            Pasted::Value(value) => value.clone(),
            // Nothing is not a number, but it is a text.
            Pasted::Text(text) if text.is_empty() => {
                (ValueKind::of(&column.data_type) == ValueKind::Text).then(String::new)
            }
            Pasted::Text(text) => Some(text.clone()),
        }
    }
}

/// Whether two texts are the same but for what a clipboard does to them.
fn same_text(a: &str, b: &str) -> bool {
    let plain = |text: &str| {
        text.replace("\r\n", "\n")
            .trim_end_matches('\n')
            .to_string()
    };
    plain(a) == plain(b)
}

fn stored_rows<'a>(name: &str, columns: &'a [Column], db: &'a FerrousDB) -> StoredRows<'a> {
    StoredRows {
        columns,
        rows: db.tables.get(name).map_or(&[], |table| &table.rows),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with, Language::English};

    #[test]
    fn too_much_is_told_in_each_language() {
        let most = thousands(MOST_CELLS);
        assert_eq!(
            too_many(MOST_CELLS + 1, Act::Copy),
            format!(
                "São {} células, e dá para copiar até {most} por vez.",
                thousands(MOST_CELLS + 1)
            )
        );
        assert_eq!(too_wide(2), "2 colunas a mais não couberam na tabela.");
        with(English, || {
            let most = thousands(MOST_CELLS);
            assert_eq!(
                too_many(MOST_CELLS + 1, Act::Paste),
                format!(
                    "That is {} cells, and up to {most} can be pasted at a time.",
                    thousands(MOST_CELLS + 1)
                )
            );
            assert_eq!(too_wide(1), "1 more column did not fit in the table.");
            assert_eq!(too_wide(3), "3 more columns did not fit in the table.");
        });
    }
}
