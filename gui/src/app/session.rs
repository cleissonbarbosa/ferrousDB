//! The open database and its tabs.

use std::{
    borrow::Cow,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use ferrous_db::FerrousDB;

use super::{
    diagram::{DiagramTab, Places},
    dialogs::CellText,
    structure_tab::{Focus, StructureTab},
    table_tab::TableTab,
};
use crate::{
    editor::{
        complete::{Catalog, TableNames},
        statements, CursorPlace, EditorState,
    },
    engine::{
        self, Answer, Failure, IndexInfo, ResultRows, Script, Statement, Step, TableInfo, ViewInfo,
    },
    format::{count, thousands},
    grid::{CellPos, Column, GridState, RowSource as _},
    pending::{self, RowId, ValueKind},
    settings::SavedTab,
};

/// A query called by a number from here on was called so by the person.
const HIGHEST_NUMBER: usize = 1_000_000;

pub struct Session {
    pub path: PathBuf,
    /// Away while a job that changes it is running.
    pub db: Option<Arc<FerrousDB>>,
    pub tables: Vec<TableInfo>,
    pub views: Vec<ViewInfo>,
    pub indexes: Vec<IndexInfo>,
    pub catalog: Catalog,
    pub tabs: Vec<Tab>,
    /// Where the person put the tables in the diagram.
    pub places: Places,
    /// Whether its file is encrypted. Then nothing of it is kept outside the
    /// file: neither its tabs nor its queries.
    pub encrypted: bool,
    active: usize,
    /// What closed tabs held, the last one at the end.
    closed: Vec<SavedTab>,
    next_query: usize,
}

pub struct Tab {
    /// Does not change when tabs are moved or closed.
    pub id: u64,
    pub content: Content,
}

pub enum Content {
    Table(Box<TableTab>),
    Query(Box<QueryTab>),
    Structure(Box<StructureTab>),
    Diagram(Box<DiagramTab>),
}

#[derive(Default)]
pub struct QueryTab {
    pub name: String,
    /// The name of the saved query it is, if it is one.
    pub saved: Option<String>,
    pub editor: EditorState,
    pub place: Option<CursorPlace>,
    /// What the last run gave.
    pub script: Script,
    /// How the rows of each step are shown.
    pub grids: Vec<GridState>,
    /// What each step is called.
    pub titles: Vec<String>,
    /// The step that is shown.
    pub shown: usize,
}

impl QueryTab {
    /// What would be run: what is selected, or the statement the cursor is
    /// in; or all of it.
    pub fn to_run(&self, all: bool) -> (String, Vec<Statement>) {
        let text = &self.editor.text;
        let range = match (all, self.editor.selected()) {
            (true, _) => 0..text.len(),
            (false, Some(selected)) => selected,
            (false, None) => {
                let found = statements::statements(text);
                let at = statements::at(text, &found, self.editor.cursor());
                at.map_or(0..0, |at| found[at].clone())
            }
        };
        let part = &text[range.clone()];
        let found = statements::statements(part).into_iter();
        let list = found.map(|one| Statement {
            start: range.start + one.start,
            sql: part[one].to_string(),
        });
        (part.trim().to_string(), list.collect())
    }

    /// Takes what was run from `text`, and shows the first failure or the last
    /// result.
    pub fn take(&mut self, text: &str, script: Script) {
        let failed = script.steps.iter().position(|step| step.result.is_err());
        self.shown = failed.unwrap_or(script.steps.len().saturating_sub(1));
        self.grids = script.steps.iter().map(|_| GridState::default()).collect();
        self.titles = (script.steps.iter().enumerate())
            .map(|(at, step)| title(at + 1, step))
            .collect();
        let at = failed.and_then(|at| script.steps[at].result.as_ref().err()?.at.clone());
        // The text may be another one by now.
        self.editor
            .mark_error(at.filter(|_| self.editor.text == text));
        self.script = script;
    }

    /// Says why nothing was run.
    pub fn refuse(&mut self, why: &str) {
        let statement = Statement {
            sql: self.editor.text.clone(),
            start: 0,
        };
        let step = Step {
            statement,
            result: Err(Failure::new(why)),
            took: Duration::ZERO,
            undone: false,
        };
        let text = self.editor.text.clone();
        self.take(
            &text,
            Script {
                steps: vec![step],
                note: None,
            },
        );
    }

    /// The rows shown, if rows are.
    pub fn rows(&self) -> Option<&ResultRows> {
        match &self.script.steps.get(self.shown)?.result {
            Ok(Answer::Rows(rows)) => Some(rows),
            _ => None,
        }
    }
}

/// What a step is called: its verb and what it gave.
fn title(number: usize, step: &Step) -> String {
    let what = match &step.result {
        Err(_) => tr!("erro", "error").to_string(),
        Ok(Answer::Rows(rows)) => {
            count(rows.row_count(), tr!("linha", "row"), tr!("linhas", "rows"))
        }
        Ok(Answer::Message(_)) if step.undone => tr!("desfeito", "undone").to_string(),
        Ok(Answer::Message(_)) => tr!("feito", "done").to_string(),
    };
    format!("{number}  {} {what}", statements::verb(&step.statement.sql))
}

impl Tab {
    pub fn name(&self) -> Cow<'_, str> {
        match &self.content {
            Content::Table(table) => Cow::Borrowed(&table.name),
            Content::Query(query) => Cow::Borrowed(&query.name),
            Content::Structure(structure) => Cow::Owned(structure.title()),
            Content::Diagram(_) => Cow::Borrowed(tr!("Diagrama", "Diagram")),
        }
    }

    /// How many changes wait to be written, as far as it is known.
    pub fn change_count(&self) -> usize {
        match &self.content {
            Content::Table(table) => table.change_count(),
            Content::Structure(structure) => structure.change_count(),
            Content::Query(_) | Content::Diagram(_) => 0,
        }
    }
}

impl Session {
    pub fn new(path: PathBuf, db: FerrousDB) -> Self {
        let mut session = Session {
            path,
            db: None,
            tables: Vec::new(),
            views: Vec::new(),
            indexes: Vec::new(),
            catalog: Catalog::default(),
            tabs: Vec::new(),
            places: Places::new(),
            encrypted: db.is_encrypted(),
            active: 0,
            closed: Vec::new(),
            next_query: 1,
        };
        session.give_back(db, false);
        session
    }

    /// Puts the database back after a job had it, and reads again what is
    /// shown about it. `changed` says whether any row may be another now.
    /// Returns the tables whose tabs could not be kept.
    pub fn give_back(&mut self, db: FerrousDB, changed: bool) -> Vec<String> {
        self.tables = engine::tables(&db);
        self.views = engine::views(&db);
        self.indexes = engine::indexes(&db);
        self.catalog = catalog(&self.tables, &self.views, &self.indexes);

        let mut lost = Vec::new();
        let active = self.active_tab().map(|tab| tab.id);
        self.tabs.retain_mut(|tab| {
            let old = match &mut tab.content {
                Content::Table(old) => old,
                Content::Query(_) => return true,
                Content::Structure(structure) => return structure.refresh(&db),
                Content::Diagram(diagram) => {
                    diagram.refresh(&db);
                    return true;
                }
            };
            let Some(mut fresh) = TableTab::new(&db, &old.name) else {
                lost.push(old.name.clone());
                return false;
            };
            if fresh.columns != old.columns || fresh.is_view() != old.is_view() {
                // Another table with the same name. Nothing of the old one
                // applies to it.
                if !old.pending.is_empty() {
                    lost.push(old.name.clone());
                }
                **old = fresh;
            } else if old.is_view() {
                old.forget_rows();
            } else {
                std::mem::swap(&mut old.sql, &mut fresh.sql);
                if changed {
                    old.rows_changed();
                }
                old.refresh(&db);
            }
            true
        });
        self.places.retain(|name, _| db.tables.contains_key(name));
        let still = active.and_then(|id| self.tabs.iter().position(|tab| tab.id == id));
        self.active = still.unwrap_or(self.active.min(self.tabs.len().saturating_sub(1)));
        self.db = Some(Arc::new(db));
        lost
    }

    /// Makes what is about a table follow its new name.
    pub fn rename_table(&mut self, from: &str, to: &str) {
        for tab in &mut self.tabs {
            if let Content::Table(table) = &mut tab.content {
                if table.name == from {
                    table.name = to.to_string();
                }
            }
        }
        for tab in &mut self.closed {
            if let SavedTab::Table(name) | SavedTab::Structure(name) = tab {
                if name == from {
                    *name = to.to_string();
                }
            }
        }
        if let Some(place) = self.places.remove(from) {
            self.places.insert(to.to_string(), place);
        }
    }

    /// The table that the active tab is about.
    pub fn current_table(&self) -> Option<&str> {
        match &self.active_tab()?.content {
            Content::Table(table) => (!table.is_view()).then_some(table.name.as_str()),
            Content::Structure(structure) => structure.table(),
            Content::Diagram(diagram) => diagram.selected.as_deref(),
            Content::Query(_) => None,
        }
    }

    /// The view that the active tab shows.
    pub fn current_view(&self) -> Option<&str> {
        match &self.active_tab()?.content {
            Content::Table(table) if table.is_view() => Some(&table.name),
            _ => None,
        }
    }

    pub fn is_view(&self, name: &str) -> bool {
        self.views.iter().any(|view| view.name == name)
    }

    /// The database, when nothing else is reading it.
    pub fn take_db(&mut self) -> Option<FerrousDB> {
        match Arc::try_unwrap(self.db.take()?) {
            Ok(db) => Some(db),
            Err(shared) => {
                self.db = Some(shared);
                None
            }
        }
    }

    pub fn active(&self) -> usize {
        self.active
    }

    pub fn active_tab(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active)
    }

    /// The tab being shown, the names its editor can complete and the places
    /// of its diagram.
    pub fn active_parts(&mut self) -> Option<(&mut Tab, &Catalog, &mut Places)> {
        let tab = self.tabs.get_mut(self.active)?;
        Some((tab, &self.catalog, &mut self.places))
    }

    /// The table of the active tab, and the database that has its rows.
    pub fn active_table(&mut self) -> Option<(&mut TableTab, Arc<FerrousDB>)> {
        let db = self.db.clone()?;
        match &mut self.tabs.get_mut(self.active)?.content {
            Content::Table(table) => {
                let db = table.rows_db(&db);
                Some((table, db))
            }
            _ => None,
        }
    }

    /// The structure of the active tab.
    pub fn active_structure(&mut self) -> Option<&mut StructureTab> {
        match &mut self.active_tab_mut()?.content {
            Content::Structure(structure) => Some(structure),
            _ => None,
        }
    }

    pub fn structure_mut(&mut self, tab: u64) -> Option<&mut StructureTab> {
        match &mut self.tab_mut(tab)?.content {
            Content::Structure(structure) => Some(structure),
            _ => None,
        }
    }

    pub fn tab_mut(&mut self, id: u64) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|tab| tab.id == id)
    }

    pub fn position(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.id == id)
    }

    /// Shows a tab. What was being typed in the one before is kept; if it is
    /// not accepted, that tab stays.
    pub fn activate(&mut self, index: usize) {
        if index >= self.tabs.len() || !self.finish_edit() {
            return;
        }
        self.active = index;
        self.focus_content();
    }

    /// Keeps what is being typed in the active tab. Returns whether it was
    /// accepted.
    pub fn finish_edit(&mut self) -> bool {
        if let Some(structure) = self.active_structure() {
            structure.leave_field();
        }
        match self.active_table() {
            Some((table, db)) => table.finish_edit(&db),
            None => true,
        }
    }

    /// Puts the keyboard in what the active tab shows.
    pub fn focus_content(&mut self) {
        match self.tabs.get_mut(self.active).map(|tab| &mut tab.content) {
            Some(Content::Table(table)) => table.grid.focus(),
            Some(Content::Query(query)) => query.editor.focus(),
            Some(Content::Structure(structure)) => {
                // A new table starts with its name.
                let column = structure.selected.filter(|_| structure.base.is_some());
                structure.focus = Some(column.map_or(Focus::Name, Focus::Column));
            }
            Some(Content::Diagram(diagram)) => diagram.focus(),
            None => {}
        }
    }

    /// The text of a cell of the active tab, and which one it is if it can be
    /// changed.
    pub fn cell_text(&self, at: CellPos) -> Option<(Option<(RowId, usize)>, CellText)> {
        let CellPos { row, column } = at;
        let title = |column: &str, number: usize| {
            let number = thousands(number + 1);
            tr!(
                format!("{column}, linha {number}"),
                format!("{column}, row {number}")
            )
        };
        match &self.active_tab()?.content {
            Content::Table(table) => {
                let db = table.rows_db(self.db.as_ref()?);
                let overlay = table.overlay(&db);
                if row >= overlay.row_count() {
                    return None;
                }
                let of = table.columns.get(column)?;
                let computed = of.generated && !table.is_view();
                let editable = !table.is_view() && !of.generated;
                let id = editable.then(|| (overlay.row_id(row), column));
                let value = overlay.cell(row, column);
                let text = CellText {
                    title: title(&of.name, overlay.row_number(row)),
                    is_null: value.is_none(),
                    original: value.clone().unwrap_or_default(),
                    text: value.clone().unwrap_or_default(),
                    error: computed.then(|| {
                        let why = crate::pending::computed(&of.name);
                        tr!(
                            format!("Só dá para ver. {why}"),
                            format!("Read only. {why}")
                        )
                    }),
                    editable,
                    bytes: bytes_of(table.columns.get(column)?, value.as_deref()),
                };
                Some((id, text))
            }
            Content::Query(query) => {
                let rows = query.rows()?;
                if row >= rows.row_count() {
                    return None;
                }
                let value = rows.cell(row, column);
                let text = CellText {
                    title: title(&rows.columns().get(column)?.name, row),
                    is_null: value.is_none(),
                    original: String::new(),
                    text: value.clone().unwrap_or_default(),
                    error: None,
                    editable: false,
                    bytes: bytes_of(rows.columns().get(column)?, value.as_deref()),
                };
                Some((None, text))
            }
            Content::Structure(_) | Content::Diagram(_) => None,
        }
    }

    /// Changes when the stored rows of a tab may be at other positions.
    pub fn generation(&self, tab: u64) -> u64 {
        let tab = self.tabs.iter().find(|one| one.id == tab);
        match tab.map(|tab| &tab.content) {
            Some(Content::Table(table)) => table.generation(),
            _ => 0,
        }
    }

    /// Leaves the keyboard where it is, after a tab was shown.
    pub fn keep_focus(&mut self) {
        match self.tabs.get_mut(self.active).map(|tab| &mut tab.content) {
            Some(Content::Table(table)) => table.grid.cancel_focus(),
            Some(Content::Query(query)) => query.editor.cancel_focus(),
            Some(Content::Structure(structure)) => structure.focus = None,
            Some(Content::Diagram(diagram)) => diagram.cancel_focus(),
            None => {}
        }
    }

    fn add(&mut self, content: Content) {
        if !self.finish_edit() {
            return;
        }
        // Never given twice, not even to the tabs of another database.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        self.tabs.push(Tab {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            content,
        });
        self.active = self.tabs.len() - 1;
        self.focus_content();
    }

    /// Shows a table, in the tab it already has or in a new one.
    pub fn open_table(&mut self, name: &str) {
        let is_it = |tab: &Tab| matches!(&tab.content, Content::Table(t) if t.name == name);
        if let Some(index) = self.tabs.iter().position(is_it) {
            return self.activate(index);
        }
        let table = self.db.as_ref().and_then(|db| TableTab::new(db, name));
        if let Some(table) = table {
            self.add(Content::Table(Box::new(table)));
        }
    }

    /// Shows the structure of a table, in the tab it already has or in a new
    /// one.
    pub fn open_structure(&mut self, name: &str) {
        let is_it = |tab: &Tab| matches!(&tab.content, Content::Structure(one) if one.table() == Some(name));
        if let Some(index) = self.tabs.iter().position(is_it) {
            return self.activate(index);
        }
        let structure = (self.db.as_ref()).and_then(|db| StructureTab::open(db, name));
        if let Some(structure) = structure {
            self.add(Content::Structure(Box::new(structure)));
        }
    }

    /// Starts a new table.
    pub fn open_new_table(&mut self) {
        self.add(Content::Structure(Box::new(StructureTab::new_table())));
    }

    /// Shows the diagram, in the tab it already has or in a new one.
    pub fn open_diagram(&mut self) {
        let is_it = |tab: &Tab| matches!(&tab.content, Content::Diagram(_));
        if let Some(index) = self.tabs.iter().position(is_it) {
            return self.activate(index);
        }
        if let Some(db) = &self.db {
            let diagram = DiagramTab::new(db);
            self.add(Content::Diagram(Box::new(diagram)));
        }
    }

    pub fn open_query(&mut self, text: &str) {
        let number = self.next_query;
        let name = tr!(format!("Consulta {number}"), format!("Query {number}"));
        self.open_named_query(name, text, None);
    }

    /// Shows a saved query, in the tab it already has or in a new one.
    pub fn open_saved_query(&mut self, name: &str, text: &str) {
        let is_it = |tab: &Tab| matches!(&tab.content, Content::Query(query) if query.saved.as_deref() == Some(name));
        match self.tabs.iter().position(is_it) {
            Some(index) => self.activate(index),
            None => self.open_named_query(name.to_string(), text, Some(name.to_string())),
        }
    }

    fn open_named_query(&mut self, name: String, text: &str, saved: Option<String>) {
        // Names go on from the highest one in use, in either language.
        let number: Option<usize> = (name.strip_prefix("Consulta "))
            .or_else(|| name.strip_prefix("Query "))
            .and_then(|n| n.parse().ok())
            .filter(|&n| n < HIGHEST_NUMBER);
        self.next_query = self.next_query.max(number.unwrap_or(0) + 1);
        self.add(Content::Query(Box::new(QueryTab {
            name,
            saved,
            editor: EditorState::with_text(text),
            ..Default::default()
        })));
    }

    /// The query of the active tab.
    pub fn active_query(&mut self) -> Option<&mut QueryTab> {
        match &mut self.active_tab_mut()?.content {
            Content::Query(query) => Some(query),
            _ => None,
        }
    }

    pub fn query_mut(&mut self, tab: u64) -> Option<&mut QueryTab> {
        match &mut self.tab_mut(tab)?.content {
            Content::Query(query) => Some(query),
            _ => None,
        }
    }

    pub fn open_saved(&mut self, saved: &SavedTab) {
        match saved {
            SavedTab::Table(name) => self.open_table(name),
            SavedTab::Query { name, text, saved } => {
                self.open_named_query(name.clone(), text, saved.clone());
            }
            SavedTab::Structure(name) => self.open_structure(name),
            SavedTab::Diagram => self.open_diagram(),
        }
    }

    pub fn close(&mut self, id: u64) {
        let Some(index) = self.position(id) else {
            return;
        };
        let tab = self.tabs.remove(index);
        let worth_keeping = match &tab.content {
            Content::Query(query) => !query.editor.text.trim().is_empty(),
            _ => true,
        };
        if worth_keeping {
            self.closed.extend(saved(&tab));
        }
        if self.active > index || self.active == self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        self.focus_content();
    }

    pub fn can_reopen(&self) -> bool {
        !self.closed.is_empty()
    }

    pub fn reopen(&mut self) {
        if let Some(saved) = self.closed.pop() {
            self.open_saved(&saved);
        }
    }

    /// The tabs as they are kept until the next time, and which one is active.
    pub fn saved_tabs(&self) -> (Vec<SavedTab>, usize) {
        let before = self.tabs.iter().take(self.active);
        let active = before.filter(|tab| saved(tab).is_some()).count();
        (self.tabs.iter().filter_map(saved).collect(), active)
    }

    /// Tabs with changes that were not written.
    pub fn changed_tabs(&mut self) -> Vec<u64> {
        let mut changed = self.changed_tables();
        for tab in &self.tabs {
            if let Content::Structure(structure) = &tab.content {
                if structure.is_changed() {
                    changed.push(tab.id);
                }
            }
        }
        changed
    }

    /// Tabs with rows that were changed and not written. A new row that is
    /// still empty is not one.
    pub fn changed_tables(&mut self) -> Vec<u64> {
        let Some(db) = self.db.clone() else {
            return Vec::new();
        };
        let mut changed = Vec::new();
        for tab in &mut self.tabs {
            if let Content::Table(table) = &mut tab.content {
                if !table.changes(&db).is_empty() {
                    changed.push(tab.id);
                }
            }
        }
        changed
    }
}

/// A tab as it is kept. A table that was not created is not.
fn saved(tab: &Tab) -> Option<SavedTab> {
    Some(match &tab.content {
        Content::Table(table) => SavedTab::Table(table.name.clone()),
        Content::Query(query) => SavedTab::Query {
            name: query.name.clone(),
            text: query.editor.text.clone(),
            saved: query.saved.clone(),
        },
        Content::Structure(structure) => SavedTab::Structure(structure.table()?.to_string()),
        Content::Diagram(_) => SavedTab::Diagram,
    })
}

/// The bytes of a cell, if its column is of bytes.
fn bytes_of(column: &Column, value: Option<&str>) -> Option<Vec<u8>> {
    let is_blob = ValueKind::of(&column.data_type) == ValueKind::Blob;
    is_blob.then(|| value.and_then(pending::bytes).unwrap_or_default())
}

fn catalog(tables: &[TableInfo], views: &[ViewInfo], indexes: &[IndexInfo]) -> Catalog {
    let tables = tables.iter().map(|table| TableNames {
        name: table.name.clone(),
        columns: table.columns.clone(),
        is_view: false,
    });
    let views = views.iter().map(|view| TableNames {
        name: view.name.clone(),
        columns: view.columns.clone(),
        is_view: true,
    });
    Catalog {
        tables: tables.chain(views).collect(),
        indexes: indexes.iter().map(|index| index.name.clone()).collect(),
    }
}

/// Whether two ways of naming a file lead to the same one.
pub fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}
