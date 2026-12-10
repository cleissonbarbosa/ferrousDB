//! The window: what is open, what is being done and where everything goes.

mod check;
mod command;
mod diagram;
mod dialogs;
mod export;
mod find;
mod history;
mod import;
mod menu;
mod query;
mod review;
mod script;
mod session;
mod sidebar;
mod start;
mod structure;
mod structure_tab;
mod table;
mod table_tab;
mod tabs;
mod transfer;
mod view;
mod widgets;
mod work;

use std::{
    collections::VecDeque,
    io::Write as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use egui::{Context, Frame, Id, Margin, Panel, Ui};
use ferrous_db::{sql_name, FerrousDB};

use self::{
    check::CheckState,
    dialogs::{CellText, TextChoice},
    export::{ExportState, Request},
    history::HistoryState,
    import::ImportState,
    menu::{ContextMenu, MenuState},
    script::ScriptState,
    sidebar::SidebarState,
    start::StartState,
    structure_tab::Focus,
    table_tab::Copied,
    tabs::TabsState,
    transfer::Transfer,
    work::{Change, Queued, Work},
};
pub use self::{
    command::Command,
    diagram::DiagramTab,
    session::{Content, QueryTab, Session},
    structure_tab::StructureTab,
    table_tab::TableTab,
};
use crate::{
    engine,
    files::{self, Pick, Picker},
    grid::{CellPos, RowSource as _},
    i18n::{self, Language},
    job::Job,
    library::{self, Library},
    pending::RowId,
    schema::{sql, Definition},
    settings::{self, LanguageChoice, Settings, ThemeChoice, WindowSize},
    theme::Tokens,
};

/// How often the open tabs are written down, in case the program is killed.
const KEEP_TABS: Duration = Duration::from_secs(10);

/// Recent databases listed in the menu. The start screen lists all of them.
const RECENT_IN_MENU: usize = 6;

/// What was asked for and waits for the changes to be written or given up.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Then {
    CloseTab(u64),
    CloseDatabase,
    Open(PathBuf, Pick),
    Quit,
    /// Makes the changes of these structures, and then something else.
    Define(Vec<u64>, Option<Box<Then>>),
}

enum Dialog {
    Unsaved {
        tabs: Vec<u64>,
        then: Then,
    },
    /// The key of the encrypted database at `path`, as it is being typed. It
    /// is kept nowhere else, and goes when the dialog closes.
    Key {
        path: PathBuf,
        key: String,
        error: Option<String>,
    },
    Shortcuts,
    /// A saved query that changed is being closed.
    UnsavedQuery {
        tab: u64,
        name: String,
    },
    /// A name for the query of a tab, in the place of the one it has when it
    /// is being renamed.
    Name {
        tab: u64,
        renaming: Option<String>,
        name: String,
        error: Option<String>,
    },
    DeleteQuery {
        name: String,
    },
    /// A name for a view of a `SELECT`.
    CreateView {
        sql: String,
        name: String,
        error: Option<String>,
    },
    /// A table or a view.
    DropTable {
        name: String,
    },
    Import(Box<ImportState>),
    Script(Box<ScriptState>),
    Export(Box<ExportState>),
    Check(Box<CheckState>),
    /// Whether a file is to be replaced.
    Replace(Box<Transfer>),
    History(HistoryState),
    ClearHistory(HistoryState),
    /// The text of a cell of a tab. Without a row, it is of a result, which
    /// does not change.
    Text {
        tab: u64,
        cell: Option<(RowId, usize)>,
        /// Of the rows of the tab.
        generation: u64,
        text: CellText,
    },
}

/// A cell of a tab, and the rows it was seen among.
#[derive(Clone, Copy)]
struct CellPlace {
    tab: u64,
    row: RowId,
    column: usize,
    generation: u64,
}

struct Notice {
    text: String,
    error: bool,
    since: Instant,
}

/// What is told and is not a problem goes away after this long.
const NOTICE: Duration = Duration::from_secs(7);

/// Why something that needs the database cannot be done while it is away.
fn busy_now() -> &'static str {
    tr!(
        "O banco está ocupado. Tente de novo em instantes.",
        "The database is busy. Try again in a moment."
    )
}

pub struct App {
    session: Option<Session>,
    settings: Settings,
    settings_path: Option<PathBuf>,
    /// The settings as they were last written, or tried to be.
    saved: Settings,
    /// The settings as the file had them when it was last seen.
    base: Settings,
    library: Library,
    home: Option<PathBuf>,
    picker: Picker,
    picking: Option<(Pick, Job<Option<PathBuf>>)>,
    /// What waits for a file to be chosen.
    exporting: Option<Box<Request>>,
    /// The cell whose bytes come from the file, or the bytes that go to it.
    loading: Option<CellPlace>,
    saving: Option<Vec<u8>>,
    work: Option<Work>,
    /// What waits for the work to end.
    queued: VecDeque<Queued>,
    /// What was copied from a grid.
    copied: Option<Copied>,
    context: ContextMenu,
    /// The menu of a table in the list of objects, and which table.
    table_menu: ContextMenu,
    table_menu_of: String,
    notice: Option<Notice>,
    dialog: Option<Dialog>,
    /// Those that wait for it to be closed.
    next_dialogs: VecDeque<Dialog>,
    /// Whether the dialog appears in this frame.
    dialog_fresh: bool,
    /// What had the keyboard before the dialog.
    dialog_before: Option<Id>,
    /// What gets the keyboard back, and how many frames from now: nothing
    /// behind a dialog can take it until the dialog is really gone.
    restore: Option<(Id, u8)>,
    menu: MenuState,
    sidebar: SidebarState,
    tabs: TabsState,
    start: StartState,
    /// What the keyboard can go to below the grid.
    below: Vec<Id>,
    ready: bool,
    /// The language the system asks for, which the window is in unless
    /// another one is chosen.
    system_language: Language,
    kept: Instant,
    /// Whether something may have changed in the tabs since then.
    unkept: bool,
    quit_when_done: bool,
    leaving: bool,
    title: String,
}

impl App {
    /// A window that keeps its settings in `settings_path`, or nowhere.
    pub fn new(settings_path: Option<PathBuf>) -> Self {
        let settings = settings_path
            .as_deref()
            .map_or_else(Settings::default, Settings::load);
        let library = settings_path
            .as_deref()
            .map_or_else(Library::default, |path| {
                Library::load(&library::beside(path))
            });
        App {
            session: None,
            library,
            saved: settings.clone(),
            base: settings.clone(),
            settings,
            settings_path,
            home: settings::home(),
            picker: files::system_picker(),
            picking: None,
            exporting: None,
            loading: None,
            saving: None,
            work: None,
            queued: VecDeque::new(),
            copied: None,
            context: ContextMenu::default(),
            table_menu: ContextMenu::default(),
            table_menu_of: String::new(),
            notice: None,
            dialog: None,
            next_dialogs: VecDeque::new(),
            dialog_fresh: false,
            dialog_before: None,
            restore: None,
            menu: MenuState::default(),
            sidebar: SidebarState::default(),
            tabs: TabsState::default(),
            start: StartState::default(),
            below: Vec::new(),
            ready: false,
            system_language: Language::Portuguese,
            kept: Instant::now(),
            unkept: true,
            quit_when_done: false,
            leaving: false,
            title: String::new(),
        }
        .with_language()
    }

    /// Tells the language the system asks for. Without it, the window takes
    /// it to be Portuguese, so that tests do not depend on the machine.
    pub fn with_system_language(mut self, language: Language) -> Self {
        self.system_language = language;
        self.with_language()
    }

    fn with_language(self) -> Self {
        i18n::set(self.language());
        self
    }

    /// The language the window is in.
    pub fn language(&self) -> Language {
        self.settings.language.language(self.system_language)
    }

    /// Asks for files in another way than the system's dialog.
    pub fn with_picker(mut self, picker: Picker) -> Self {
        self.picker = picker;
        self
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn library(&self) -> &Library {
        &self.library
    }

    pub fn library_mut(&mut self) -> &mut Library {
        &mut self.library
    }

    pub fn session(&self) -> Option<&Session> {
        self.session.as_ref()
    }

    pub fn session_mut(&mut self) -> Option<&mut Session> {
        self.session.as_mut()
    }

    /// Tells that the last check took another time, which is never the same.
    pub fn set_check_time(&mut self, took: Duration) {
        if let Some(Dialog::Check(state)) = &mut self.dialog {
            state.took = took;
        }
    }

    /// Whether something is being done away from the screen.
    pub fn is_working(&self) -> bool {
        self.work.is_some() || self.picking.is_some()
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_ref().map(|notice| notice.text.as_str())
    }

    /// Whether the window may close now.
    pub fn is_leaving(&self) -> bool {
        self.leaving
    }

    /// Shows a database that is already in memory.
    pub fn show_database(&mut self, path: &Path, db: FerrousDB) {
        self.start_session(path.to_path_buf(), db);
    }

    /// Opens the database at `path`.
    pub fn open(&mut self, ctx: &Context, path: &Path) {
        self.leave(ctx, Then::Open(path.to_path_buf(), Pick::Open));
    }

    pub fn ui(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.prepare(&ctx);
        self.restore_focus(&ctx);
        self.poll(&ctx);
        self.dropped(&ctx);
        self.closing(&ctx);
        self.read_rows(&ctx);
        if self.dialog.is_none() {
            if let Some(command) = Command::pressed(&ctx, self.active_is_query()) {
                self.run(&ctx, command);
            }
        }

        let t = Tokens::of(ui);
        let chrome = Frame::NONE.fill(t.chrome);
        Panel::top("menu")
            .exact_size(34.0)
            .frame(chrome.inner_margin(Margin::symmetric(8, 2)))
            .show(ui, |ui| self.show_menu(ui));
        if self.notice.is_some() {
            self.show_notice(ui);
        }
        Panel::bottom("status")
            .exact_size(30.0)
            .frame(chrome.inner_margin(Margin::symmetric(12, 0)))
            .show(ui, |ui| self.show_status(ui));
        if self.session.is_some() && self.settings.sidebar {
            Panel::left("objects")
                .default_size(236.0)
                .size_range(160.0..=420.0)
                .frame(chrome)
                .show(ui, |ui| self.show_sidebar(ui));
        } else {
            self.sidebar.hide();
        }
        egui::CentralPanel::no_frame()
            .frame(Frame::NONE.fill(t.surface))
            .show(ui, |ui| {
                if self.session.is_some() {
                    self.show_tabs(ui);
                } else {
                    self.show_start(ui);
                }
            });
        self.show_context(ui);
        self.show_dialog(ui);
        self.update_title(&ctx);
        self.keep_tabs_now_and_then(&ctx);
        self.save_settings();
    }

    /// Applies the settings to the window, once.
    fn prepare(&mut self, ctx: &Context) {
        if std::mem::replace(&mut self.ready, true) {
            return;
        }
        if self.settings.theme != ThemeChoice::System {
            ctx.set_theme(self.settings.theme.preference());
        }
        if self.settings.zoom != 1.0 {
            ctx.set_zoom_factor(self.settings.zoom);
        }
        ctx.options_mut(|options| {
            // These are commands of the window, so they are in the menus too.
            options.zoom_with_keyboard = false;
            options.quit_shortcuts.clear();
        });
    }

    /// Whether something that cannot wait is being done. Reading the rows can.
    fn busy(&self) -> bool {
        let works = self.work.as_ref().is_some_and(|work| !work.only_reads());
        works || self.picking.is_some() || self.is_opening()
    }

    /// Whether something that was asked for would be lost if the program ended
    /// now.
    fn has_unfinished(&self) -> bool {
        let waits = |queued: &Queued| {
            matches!(
                queued,
                Queued::Transfer(_)
                    | Queued::Import(_)
                    | Queued::RunFile(_)
                    | Queued::Define(_)
                    | Queued::Run(..)
            )
        };
        matches!(self.work, Some(Work::Transfer { .. })) || self.queued.iter().any(waits)
    }

    /// Whether this database is about to go, so that a change made now would
    /// be lost.
    fn is_opening(&self) -> bool {
        let goes = |queued: &Queued| matches!(queued, Queued::Then(_));
        matches!(self.work, Some(Work::Open { .. })) || self.queued.iter().any(goes)
    }

    // ------------------------------------------------------------ commands

    /// Whether a command does something now.
    pub fn can(&self, command: Command) -> bool {
        let busy = self.busy();
        let session = self.session.as_ref();
        let has_db = session.is_some_and(|session| session.db.is_some());
        let tab = session.and_then(Session::active_tab);
        let table = match tab.map(|tab| &tab.content) {
            Some(Content::Table(table)) => Some(table),
            _ => None,
        };
        let query = match tab.map(|tab| &tab.content) {
            Some(Content::Query(query)) => Some(query),
            _ => None,
        };
        let structure = match tab.map(|tab| &tab.content) {
            Some(Content::Structure(structure)) => Some(structure),
            _ => None,
        };
        let current = session.and_then(Session::current_table);
        let current_view = session.and_then(Session::current_view);
        // Whether there is something in the query.
        let written = query.is_some_and(|query| !query.editor.text.trim().is_empty());
        let db = session.and_then(|session| session.db.as_ref());
        let editable = has_db && !self.is_opening();
        let some_row = match (table, db) {
            (Some(table), Some(db)) => table.overlay(&table.rows_db(db)).row_count() > 0,
            _ => false,
        };
        // Rows that can be changed.
        let own = table.filter(|table| !table.is_view());
        match command {
            Command::NewDatabase | Command::OpenDatabase => !busy,
            Command::CloseDatabase => session.is_some() && !busy,
            Command::Import => has_db && !busy,
            Command::Export => has_db && !busy && self.can_export(),
            Command::ExportDatabase => {
                has_db && !busy && session.is_some_and(|session| !session.tables.is_empty())
            }
            Command::SaveCopy | Command::Check => has_db && !busy,
            Command::Save => match (table, structure) {
                (Some(table), _) => !busy && (table.change_count() > 0 || table.grid.is_editing()),
                (None, Some(structure)) => !busy && has_db && structure.is_changed(),
                (None, None) => written,
            },
            Command::SaveQuery | Command::SaveQueryAs => written,
            Command::RenameQuery | Command::DeleteQuery => {
                query.is_some_and(|query| query.saved.is_some())
            }
            Command::GoToError => query.is_some_and(|query| query.editor.error().is_some()),
            Command::Complete | Command::ToggleComment => query.is_some(),
            Command::History => session.is_some(),
            Command::Discard => {
                let structure = structure.is_some_and(|structure| structure.is_changed());
                !busy && (structure || table.is_some_and(|table| !table.pending.is_empty()))
            }
            Command::CreateView => !busy && has_db && written,
            Command::InsertRow => editable && (own.is_some() || structure.is_some()),
            Command::DeleteRow => {
                let column = structure.is_some_and(|structure| structure.selected.is_some());
                editable && (some_row && own.is_some() || column)
            }
            Command::Undo => {
                let structure = structure.is_some_and(|structure| structure.can_undo());
                editable && (structure || table.is_some_and(|table| table.pending.can_undo()))
            }
            Command::Redo => {
                let structure = structure.is_some_and(|structure| structure.can_redo());
                editable && (structure || table.is_some_and(|table| table.pending.can_redo()))
            }
            Command::NewTable => editable,
            Command::Diagram => has_db,
            Command::Structure | Command::CopyDefinition => {
                has_db && (current.is_some() || current_view.is_some())
            }
            Command::RenameTable => editable && current.is_some(),
            Command::DropTable => !busy && has_db && (current.is_some() || current_view.is_some()),
            Command::NewIndex => {
                let free = |structure: &StructureTab| structure.draft.unindexed().next().is_some();
                editable && structure.map_or(current.is_some(), |structure| free(structure))
            }
            Command::MoveUp | Command::MoveDown => {
                let up = command == Command::MoveUp;
                editable && structure.is_some_and(|structure| structure.can_move(up))
            }
            Command::ContextMenu => some_row || self.sidebar.marked_table().is_some(),
            Command::Copy | Command::OpenText | Command::SelectAll | Command::FilterByValue => {
                some_row
            }
            Command::Paste => editable && own.is_some(),
            Command::SetNull => editable && some_row && own.is_some(),
            Command::Replace => has_db && own.is_some(),
            Command::Find | Command::SortAscending | Command::SortDescending | Command::Filter => {
                has_db && table.is_some()
            }
            Command::FindNext | Command::FindPrevious => {
                has_db && table.is_some_and(|table| table.find.open)
            }
            Command::ClearSort => table.is_some_and(|table| !table.applied().sort.is_empty()),
            Command::ClearFilter => table.is_some_and(|table| !table.applied().filter.is_empty()),
            Command::NewQuery => session.is_some(),
            Command::Run | Command::RunAll => !busy && has_db && written,
            Command::CloseTab => tab.is_some() && has_db,
            Command::ReopenTab => has_db && session.is_some_and(Session::can_reopen),
            Command::NextTab | Command::PreviousTab => {
                session.is_some_and(|session| session.tabs.len() > 1)
            }
            Command::Sidebar => session.is_some(),
            Command::Quit
            | Command::ThemeSystem
            | Command::ThemeLight
            | Command::ThemeDark
            | Command::LanguageSystem
            | Command::LanguagePortuguese
            | Command::LanguageEnglish
            | Command::ZoomIn
            | Command::ZoomOut
            | Command::ZoomReset
            | Command::NextRegion
            | Command::PreviousRegion
            | Command::Menu
            | Command::Shortcuts => true,
        }
    }

    pub fn run(&mut self, ctx: &Context, command: Command) {
        if !self.can(command) {
            return;
        }
        match command {
            Command::NewDatabase => self.pick(ctx, Pick::Create, Some("banco.ferrous")),
            Command::OpenDatabase => self.pick(ctx, Pick::Open, None),
            Command::Import
            | Command::Export
            | Command::ExportDatabase
            | Command::SaveCopy
            | Command::Check => self.run_transfer(ctx, command),
            Command::CloseDatabase => self.leave(ctx, Then::CloseDatabase),
            Command::Quit => self.leave(ctx, Then::Quit),
            Command::Save if self.active_is_query() => self.save_query(ctx),
            Command::SaveQuery => self.save_query(ctx),
            Command::SaveQueryAs => self.ask_name(ctx, None),
            Command::CreateView => self.ask_view(ctx),
            Command::RenameQuery => {
                let query = self.session.as_mut().and_then(Session::active_query);
                let renaming = query.and_then(|query| query.saved.clone());
                self.ask_name(ctx, renaming);
            }
            Command::DeleteQuery => {
                let query = self.session.as_mut().and_then(Session::active_query);
                if let Some(name) = query.and_then(|query| query.saved.clone()) {
                    self.ask(ctx, Dialog::DeleteQuery { name });
                }
            }
            Command::GoToError => self.in_query(|query| {
                if let Some(error) = query.editor.error() {
                    query.editor.select(error);
                }
            }),
            Command::Complete => self.in_query(|query| query.editor.ask_completions()),
            Command::ToggleComment => self.in_query(|query| query.editor.toggle_comment()),
            Command::History => self.ask(ctx, Dialog::History(HistoryState::default())),
            Command::Save if self.in_structure(|_, _| {}) => {
                let tab = self.session.as_ref().and_then(Session::active_tab);
                if let Some(tab) = tab.map(|tab| tab.id) {
                    self.apply_structure(ctx, tab, None);
                }
            }
            Command::Discard if self.in_structure(|_, _| {}) => {
                let mut gone = false;
                self.in_structure(|structure, db| gone = !structure.discard(db));
                let tab = self.session.as_ref().and_then(Session::active_tab);
                if let Some(tab) = tab.map(|tab| tab.id).filter(|_| gone) {
                    self.proceed(ctx, Then::CloseTab(tab));
                }
                // The button that was pressed is gone.
                if let Some(session) = &mut self.session {
                    session.focus_content();
                }
            }
            Command::Undo if self.in_structure(|structure, _| structure.undo()) => {}
            Command::Redo if self.in_structure(|structure, _| structure.redo()) => {}
            Command::InsertRow if self.in_structure(|structure, _| structure.add_column()) => {}
            Command::DeleteRow if self.in_structure(|structure, _| structure.toggle_drop()) => {}
            Command::MoveUp | Command::MoveDown => {
                let up = command == Command::MoveUp;
                self.in_structure(|structure, _| structure.move_selected(up));
            }
            Command::NewTable => {
                if let Some(session) = &mut self.session {
                    session.open_new_table();
                }
            }
            Command::Diagram => {
                if let Some(session) = &mut self.session {
                    session.open_diagram();
                }
            }
            Command::Structure
            | Command::RenameTable
            | Command::CopyDefinition
            | Command::NewIndex
            | Command::DropTable => {
                let session = self.session.as_ref();
                let table = session.and_then(|session| {
                    (session.current_table()).or_else(|| session.current_view())
                });
                match table.map(String::from) {
                    Some(table) => self.run_on_table(ctx, command, &table),
                    // A table that is not there yet.
                    None => {
                        let add = command == Command::NewIndex;
                        self.in_structure(|structure, _| {
                            if add {
                                structure.add_index();
                            }
                        });
                    }
                }
            }
            Command::Save => {
                if let Some(session) = &mut self.session {
                    if session.finish_edit() {
                        let tab = session.active_tab().map(|tab| tab.id);
                        self.save(ctx, tab.into_iter().collect(), None);
                    }
                }
            }
            Command::Discard => self.in_grid(|table, _| {
                table.failed = None;
                table.pending.discard();
            }),
            Command::Undo => self.in_grid(|table, db| table.undo(db)),
            Command::Redo => self.in_grid(|table, db| table.redo(db)),
            Command::Copy => self.copy(ctx),
            Command::Paste => {
                self.in_grid(|_, _| {});
                // The text comes as if it was pasted with the keyboard.
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestPaste);
            }
            Command::SetNull => {
                self.in_grid(|table, db| table.set_null(db, table.grid.selection()));
            }
            Command::OpenText => {
                let cursor = self.active_table().and_then(|(table, db)| {
                    // What is being typed comes first.
                    (table.finish_edit(&db)).then(|| table.grid.cursor())
                });
                if let Some(cursor) = cursor {
                    self.open_text(ctx, cursor);
                }
            }
            Command::SelectAll => self.in_grid(|table, db| {
                let last = CellPos {
                    row: table.overlay(db).row_count().saturating_sub(1),
                    column: table.columns.len().saturating_sub(1),
                };
                table.grid.select(CellPos::default(), last);
            }),
            Command::InsertRow => self.in_grid(|table, db| table.insert_row(db)),
            Command::DeleteRow => self.in_grid(|table, db| {
                let area = table.grid.selection();
                table.toggle_delete(db, area.top, area.bottom);
            }),
            Command::Find => self.in_table(|table| table.find.show(false)),
            Command::Replace => self.in_table(|table| table.find.show(true)),
            Command::FindNext | Command::FindPrevious => {
                let action = match command {
                    Command::FindNext => find::Action::Next,
                    _ => find::Action::Previous,
                };
                if let Some((table, db)) = self.active_table() {
                    table::found(table, &db, action);
                }
            }
            Command::SortAscending => self.in_grid(|table, _| table.sort(false)),
            Command::SortDescending => self.in_grid(|table, _| table.sort(true)),
            Command::ClearSort => self.in_grid(|table, _| table.wanted.sort.clear()),
            Command::Filter => self.in_table(|table| table.focus_filter = true),
            Command::FilterByValue => self.in_grid(|table, db| table.filter_by_value(db)),
            Command::ClearFilter => self.in_grid(|table, _| table.set_filter("")),
            Command::ContextMenu if self.sidebar.marked_table().is_some() => {
                if let Some((table, at)) = self.sidebar.marked_table() {
                    self.table_menu_of = table;
                    self.table_menu.open(ctx, at);
                }
            }
            Command::ContextMenu => {
                let rect = self
                    .active_table()
                    .and_then(|(table, _)| table.grid.cursor_rect());
                if let Some(rect) = rect {
                    self.context.open(ctx, rect.left_bottom());
                }
            }
            Command::NewQuery => {
                if let Some(session) = &mut self.session {
                    session.open_query("");
                }
            }
            Command::Run => self.run_query(ctx, false),
            Command::RunAll => self.run_query(ctx, true),
            Command::CloseTab => {
                let tab = self.session.as_ref().and_then(Session::active_tab);
                if let Some(id) = tab.map(|tab| tab.id) {
                    self.leave(ctx, Then::CloseTab(id));
                }
            }
            Command::ReopenTab => {
                if let Some(session) = &mut self.session {
                    session.reopen();
                }
            }
            Command::NextTab | Command::PreviousTab => {
                if let Some(session) = &mut self.session {
                    let count = session.tabs.len();
                    let step = if command == Command::NextTab {
                        1
                    } else {
                        count - 1
                    };
                    session.activate((session.active() + step) % count);
                }
            }
            Command::Sidebar => self.settings.sidebar = !self.settings.sidebar,
            Command::ThemeSystem => self.set_theme(ctx, ThemeChoice::System),
            Command::ThemeLight => self.set_theme(ctx, ThemeChoice::Light),
            Command::ThemeDark => self.set_theme(ctx, ThemeChoice::Dark),
            Command::LanguageSystem => self.set_language(ctx, LanguageChoice::System),
            Command::LanguagePortuguese => self.set_language(ctx, LanguageChoice::Portuguese),
            Command::LanguageEnglish => self.set_language(ctx, LanguageChoice::English),
            Command::ZoomIn => self.set_zoom(ctx, self.settings.zoom + 0.1),
            Command::ZoomOut => self.set_zoom(ctx, self.settings.zoom - 0.1),
            Command::ZoomReset => self.set_zoom(ctx, 1.0),
            Command::NextRegion => self.change_region(ctx, 1),
            Command::PreviousRegion => self.change_region(ctx, -1),
            Command::Menu => self.menu.focus(),
            Command::Shortcuts => self.ask(ctx, Dialog::Shortcuts),
        }
        ctx.request_repaint();
    }

    /// Does something with a table or a view, whichever tab is active.
    fn run_on_table(&mut self, ctx: &Context, command: Command, table: &str) {
        let Some(session) = &mut self.session else {
            return;
        };
        let view = match session.is_view(table) {
            true => session.db.clone(),
            false => None,
        };
        if let Some(db) = view {
            match command {
                Command::Structure => {
                    if let Some(sql) = engine::view_to_change(&db, table) {
                        session.open_query(&sql);
                    }
                    return;
                }
                Command::CopyDefinition => {
                    if let Some(view) = db.views.get(table) {
                        ctx.copy_text(format!("{};", view.to_sql()));
                        let told = tr!(
                            format!("A definição de {table} foi copiada."),
                            format!("The definition of {table} was copied.")
                        );
                        self.tell(&told, false);
                    }
                    return;
                }
                _ => {}
            }
        }
        let in_structure =
            (session.active_structure()).is_some_and(|structure| structure.table() == Some(table));
        match command {
            // The same key goes there and back.
            Command::Structure if in_structure => session.open_table(table),
            Command::Structure => session.open_structure(table),
            Command::RenameTable => {
                session.open_structure(table);
                if let Some(structure) = session.active_structure() {
                    structure.focus = Some(Focus::Name);
                }
            }
            Command::NewIndex => {
                session.open_structure(table);
                if let Some(structure) = session.active_structure() {
                    structure.add_index();
                }
            }
            Command::CopyDefinition => {
                let definition = (session.db.as_ref()).and_then(|db| Definition::of(db, table));
                if let Some(definition) = definition {
                    ctx.copy_text(sql::definition(&definition).join("\n\n"));
                    let told = tr!(
                        format!("A definição de {table} foi copiada."),
                        format!("The definition of {table} was copied.")
                    );
                    self.tell(&told, false);
                }
            }
            Command::DropTable => {
                let name = table.to_string();
                self.ask(ctx, Dialog::DropTable { name });
            }
            Command::Export => self.ask_export(ctx, Some(table)),
            _ => {}
        }
    }

    /// Does `work` in the active structure. Returns whether there is one.
    fn in_structure(&mut self, work: impl FnOnce(&mut StructureTab, &FerrousDB)) -> bool {
        let Some(session) = &mut self.session else {
            return false;
        };
        let Some(db) = session.db.clone() else {
            return false;
        };
        match session.active_structure() {
            Some(structure) => {
                work(structure, &db);
                true
            }
            None => false,
        }
    }

    fn active_table(&mut self) -> Option<(&mut TableTab, Arc<FerrousDB>)> {
        self.session.as_mut()?.active_table()
    }

    fn active_is_query(&self) -> bool {
        let tab = self.session.as_ref().and_then(Session::active_tab);
        matches!(tab.map(|tab| &tab.content), Some(Content::Query(_)))
    }

    fn in_query(&mut self, work: impl FnOnce(&mut QueryTab)) {
        if let Some(query) = self.session.as_mut().and_then(Session::active_query) {
            work(query);
        }
    }

    /// Keeps the query of the active tab, asking for a name the first time.
    fn save_query(&mut self, ctx: &Context) {
        let Some(session) = &mut self.session else {
            return;
        };
        let tab = session.active_tab().map(|tab| tab.id);
        let saved = session.active_query().and_then(|query| query.saved.clone());
        match (tab, saved) {
            (Some(tab), Some(name)) => self.keep_query(tab, &name),
            _ => self.ask_name(ctx, None),
        }
    }

    /// Asks for a name for the query of the active tab.
    fn ask_name(&mut self, ctx: &Context, renaming: Option<String>) {
        let tab = self.session.as_ref().and_then(Session::active_tab);
        if let Some(tab) = tab {
            let (tab, name) = (tab.id, tab.name().to_string());
            self.ask(
                ctx,
                Dialog::Name {
                    tab,
                    renaming,
                    name,
                    error: None,
                },
            );
        }
    }

    /// Asks for a name for a view of the query of the active tab.
    fn ask_view(&mut self, ctx: &Context) {
        let Some(query) = self.session.as_mut().and_then(Session::active_query) else {
            return;
        };
        let (_, statements) = query.to_run(false);
        let sql = match statements.as_slice() {
            [one] if one.sql.trim_start().to_uppercase().starts_with("SELECT") => one.sql.clone(),
            _ => {
                let told = tr!(
                    "Uma view é feita de um SELECT. Ponha o cursor nele, ou selecione só ele.",
                    "A view is made of a SELECT. Put the cursor in it, or select only it."
                );
                return self.tell(told, true);
            }
        };
        let name = String::new();
        let error = None;
        self.ask(ctx, Dialog::CreateView { sql, name, error });
    }

    /// Makes a view, or says why it cannot be.
    fn create_view(&mut self, ctx: &Context, sql: &str, name: &str) -> Result<(), String> {
        let db = self.session.as_ref().and_then(|session| session.db.clone());
        let Some(db) = db else {
            return Err(busy_now().to_string());
        };
        let statement = format!("CREATE VIEW {} AS {}", sql_name(name), sql.trim());
        crate::schema::trial::check(
            crate::schema::trial::without_rows(&db),
            std::slice::from_ref(&statement),
        )?;
        drop(db);
        let change = Change {
            tab: None,
            statements: vec![statement],
            told: tr!(
                format!("View {name} criada."),
                format!("View {name} created.")
            ),
            before: None,
            after: Some(name.to_string()),
            then: None,
        };
        self.define(ctx, change);
        Ok(())
    }

    /// Takes the name given to a query, or says why it cannot have it.
    fn named(&mut self, tab: u64, renaming: Option<&str>, name: &str) -> Result<(), String> {
        let Some(session) = &self.session else {
            return Ok(());
        };
        if name.chars().count() > 80 {
            let told = tr!(
                "Use um nome de até 80 caracteres.",
                "Use a name of up to 80 characters."
            );
            return Err(told.to_string());
        }
        let taken = self.library.find(&session.path, name).is_some();
        if taken && renaming != Some(name) {
            let told = tr!(
                "Já há uma consulta salva com este nome.",
                "There is already a saved query with this name."
            );
            return Err(told.to_string());
        }
        match renaming {
            Some(old) => {
                let path = session.path.clone();
                self.library.rename(&path, old, name);
                self.each_query(|query| {
                    if query.saved.as_deref() == Some(old) {
                        query.saved = Some(name.to_string());
                        query.name = name.to_string();
                    }
                });
            }
            None => self.keep_query(tab, name),
        }
        Ok(())
    }

    /// Keeps the query of a tab under a name, which the tab takes.
    fn keep_query(&mut self, tab: u64, name: &str) {
        let Some(session) = &mut self.session else {
            return;
        };
        let path = session.path.clone();
        if let Some(query) = session.query_mut(tab) {
            query.saved = Some(name.to_string());
            query.name = name.to_string();
            let sql = query.editor.text.clone();
            self.library.keep(&path, name, &sql);
            let told = tr!(
                format!("Consulta {name} salva."),
                format!("Query {name} saved.")
            );
            self.tell(&told, false);
        }
    }

    /// Takes a saved query from the list. A tab that has it goes on with its
    /// text.
    fn forget_query(&mut self, name: &str) {
        let Some(session) = &self.session else {
            return;
        };
        let path = session.path.clone();
        self.library.forget(&path, name);
        self.each_query(|query| {
            if query.saved.as_deref() == Some(name) {
                query.saved = None;
            }
        });
    }

    fn each_query(&mut self, mut work: impl FnMut(&mut QueryTab)) {
        for tab in self
            .session
            .iter_mut()
            .flat_map(|session| &mut session.tabs)
        {
            if let Content::Query(query) = &mut tab.content {
                work(query);
            }
        }
    }

    /// Puts something that was run before in an editor: the active one if it
    /// is empty, or else a new one.
    fn use_again(&mut self, sql: &str) {
        let Some(session) = &mut self.session else {
            return;
        };
        match session.active_query() {
            Some(query) if query.editor.text.trim().is_empty() => {
                query.editor.text = sql.to_string();
                query.editor.select(sql.len()..sql.len());
            }
            _ => session.open_query(sql),
        }
    }

    /// Does `work` in the active table, with what is being typed in it kept
    /// first, and puts the keyboard in its grid.
    fn in_grid(&mut self, work: impl FnOnce(&mut TableTab, &FerrousDB)) {
        if let Some((table, db)) = self.active_table() {
            if table.finish_edit(&db) {
                table.grid.focus();
                work(table, &db);
            }
        }
    }

    /// Does `work` in the active table, with what is being typed in it kept
    /// first.
    fn in_table(&mut self, work: impl FnOnce(&mut TableTab)) {
        if let Some((table, db)) = self.active_table() {
            if table.finish_edit(&db) {
                work(table);
            }
        }
    }

    fn copy(&mut self, ctx: &Context) {
        let Some((table, db)) = self.active_table() else {
            return;
        };
        let area = table.grid.selection();
        table.grid.focus();
        if let Some(block) = table.copy(&db, area) {
            ctx.copy_text(block.text.clone());
            self.copied = Some(block);
        }
    }

    /// Shows the text of a cell of the active tab in a window of its own.
    fn open_text(&mut self, ctx: &Context, at: CellPos) {
        let editable = !self.is_opening();
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(tab) = session.active_tab().map(|tab| tab.id) else {
            return;
        };
        let Some((cell, text)) = session.cell_text(at) else {
            return;
        };
        let generation = session.generation(tab);
        let is_text = text.bytes.is_none();
        let long = is_text && text.text.chars().nth(table_tab::LONGEST_TEXT).is_some();
        let text = CellText {
            editable: text.editable && editable && !long,
            error: (long.then(|| {
                let longest = crate::format::thousands(table_tab::LONGEST_TEXT);
                tr!(
                    format!(
                        "Só dá para ver: textos com mais de {longest} caracteres são mudados com UPDATE em uma consulta."
                    ),
                    format!(
                        "Read only: texts longer than {longest} characters are changed with UPDATE in a query."
                    )
                )
            }))
            .or(text.error.clone()),
            ..text
        };
        self.ask(
            ctx,
            Dialog::Text {
                tab,
                cell,
                generation,
                text,
            },
        );
    }

    /// Takes the answer about the text of a cell. Returns whether the window
    /// can close.
    fn text_chosen(
        &mut self,
        ctx: &Context,
        tab: u64,
        cell: Option<(RowId, usize)>,
        generation: u64,
        text: &mut CellText,
        choice: TextChoice,
    ) -> bool {
        let value = match choice {
            TextChoice::Load => {
                self.loading = cell.map(|(row, column)| CellPlace {
                    tab,
                    row,
                    column,
                    generation,
                });
                self.pick(ctx, Pick::Load, None);
                return true;
            }
            TextChoice::Save => {
                self.saving = text.bytes.take();
                self.pick(ctx, Pick::Save, Some("celula.bin"));
                return true;
            }
            TextChoice::Cancel => return true,
            TextChoice::Apply => Some(text.text.clone()),
            TextChoice::SetNull => None,
        };
        let Some(session) = &mut self.session else {
            return true;
        };
        let Some((row, column)) = cell else {
            return true;
        };
        let Some(db) = session.db.clone() else {
            text.error = Some(busy_now().to_string());
            return false;
        };
        if session.generation(tab) != generation {
            text.error = Some(
                tr!(
                    "As linhas mudaram enquanto esta janela estava aberta. Copie o texto, feche e abra a célula de novo.",
                    "The rows changed while this window was open. Copy the text, close it and open the cell again."
                )
                .to_string(),
            );
            return false;
        }
        let Some(Content::Table(table)) = session.tab_mut(tab).map(|tab| &mut tab.content) else {
            return true;
        };
        match table.set(&db, row, column, value) {
            Ok(()) => true,
            Err(error) => {
                text.error = Some(error);
                false
            }
        }
    }

    /// Puts what is in a file in the cell that waits for it.
    fn load_bytes(&mut self, path: &Path) {
        /// What waits to be written is kept as text, twice as long.
        const MOST: u64 = 16 << 20;
        let (Some(place), Some(session)) = (self.loading.take(), &mut self.session) else {
            return;
        };
        let name = files::name(path);
        let bytes = match files::read(path, MOST) {
            Ok(bytes) => bytes,
            Err(error) => {
                let told = tr!(
                    format!("{name} não foi carregado. {error}"),
                    format!("{name} was not loaded. {error}")
                );
                return self.tell(&told, true);
            }
        };
        let same = session.generation(place.tab) == place.generation;
        let db = session.db.clone().filter(|_| same);
        let tab = session.tab_mut(place.tab).map(|tab| &mut tab.content);
        let (Some(db), Some(Content::Table(table))) = (db, tab) else {
            let told = tr!(
                "As linhas mudaram enquanto o arquivo era escolhido. Abra a célula de novo.",
                "The rows changed while the file was being chosen. Open the cell again."
            );
            return self.tell(told, true);
        };
        let value = ferrous_db::DataType::Blob(bytes.into()).get_value();
        if let Err(error) = table.set(&db, place.row, place.column, Some(value)) {
            self.tell(&error, true);
        }
    }

    /// Writes to a file the bytes that wait for it.
    fn save_bytes(&mut self, path: &Path) {
        let (Some(bytes), Some(session)) = (self.saving.take(), &self.session) else {
            return;
        };
        if transfer::is_of_database(path, &session.path) {
            let told = tr!(
                "Este é um arquivo do banco que está aberto. Escolha outro nome.",
                "This file belongs to the open database. Choose another name."
            );
            return self.tell(told, true);
        }
        let name = files::name(path);
        match crate::exchange::export::write_file(path, |out| out.write_all(&bytes)) {
            Ok(()) => {
                let size = crate::format::count(bytes.len(), "byte", "bytes");
                let told = tr!(
                    format!("{size} para {name}."),
                    format!("{size} written to {name}.")
                );
                self.tell(&told, false);
            }
            Err(err) => {
                let error = crate::explain::io_message(&err);
                let told = tr!(
                    format!("{name} não foi escrito. {error}"),
                    format!("{name} was not written. {error}")
                );
                self.tell(&told, true);
            }
        }
    }

    fn set_theme(&mut self, ctx: &Context, theme: ThemeChoice) {
        self.settings.theme = theme;
        ctx.set_theme(theme.preference());
    }

    fn set_language(&mut self, ctx: &Context, language: LanguageChoice) {
        self.settings.language = language;
        i18n::set(self.language());
        ctx.request_repaint();
    }

    fn set_zoom(&mut self, ctx: &Context, zoom: f32) {
        // Tenths, so going up and down comes back to the same place.
        self.settings.zoom = ((zoom * 10.0).round() / 10.0).clamp(0.5, 3.0);
        ctx.set_zoom_factor(self.settings.zoom);
    }

    /// Moves the keyboard to another part of the window.
    fn change_region(&mut self, ctx: &Context, step: isize) {
        let mut regions: Vec<Id> = Vec::new();
        regions.extend(self.sidebar.id);
        regions.extend(self.tabs.id);
        match self
            .session
            .as_ref()
            .and_then(Session::active_tab)
            .map(|tab| &tab.content)
        {
            Some(Content::Table(table)) => {
                regions.extend(table.grid.id());
                regions.extend(&self.below);
            }
            Some(Content::Query(query)) => {
                regions.extend(query.editor.id());
                regions.extend(&self.below);
            }
            Some(Content::Structure(_)) => regions.extend(&self.below),
            Some(Content::Diagram(diagram)) => regions.extend(diagram.id),
            None => {}
        }
        if self.session.is_none() {
            regions.extend(self.start.id);
        }
        if regions.is_empty() {
            return;
        }
        let focused = ctx.memory(|memory| memory.focused());
        let count = regions.len() as isize;
        let at = focused.and_then(|id| regions.iter().position(|&region| region == id));
        let next = match (at, step > 0) {
            (Some(at), _) => (at as isize + step).rem_euclid(count),
            (None, true) => 0,
            (None, false) => count - 1,
        };
        ctx.memory_mut(|memory| memory.request_focus(regions[next as usize]));
    }

    // --------------------------------------------------- opening and closing

    /// Asks for a file. `name` is one for what is to be written.
    fn pick(&mut self, ctx: &Context, pick: Pick, name: Option<&str>) {
        // What was told before is of what was asked for before.
        self.notice = None;
        let picker = Arc::clone(&self.picker);
        let folder = (self.session.as_ref().map(|session| &session.path))
            .or_else(|| self.settings.recent.first().map(|recent| &recent.path))
            .and_then(|path| path.parent())
            .map(Path::to_path_buf);
        let start = match name {
            Some(name) => Some(folder.unwrap_or_default().join(name)),
            None => folder,
        };
        let job = Job::start(ctx, move || picker(pick, start.as_deref()));
        self.picking = Some((pick, job));
    }

    /// Does `then`, after asking about changes that would be lost.
    fn leave(&mut self, ctx: &Context, then: Then) {
        let Some(session) = &mut self.session else {
            return self.proceed(ctx, then);
        };
        if session.db.is_none() {
            // The changes are being written. What was asked for waits, and
            // the other tabs are asked about then.
            self.quit_when_done |= then == Then::Quit;
            return;
        }
        if let Then::Open(path, _) = &then {
            if session::same_file(path, &session.path) {
                let told = tr!(
                    "Este banco já está aberto nesta janela.",
                    "This database is already open in this window."
                );
                return self.tell(told, false);
            }
        }
        if !session.finish_edit() {
            return;
        }
        let mut tabs = session.changed_tabs();
        if let Then::CloseTab(id) = then {
            tabs.retain(|&tab| tab == id);
            // A saved query that is open only here, and not as it was saved.
            let path = session.path.clone();
            if let Some(query) = session.query_mut(id) {
                let kept = (query.saved.as_ref()).and_then(|name| self.library.find(&path, name));
                if let Some(kept) = kept.filter(|kept| kept.sql != query.editor.text) {
                    let name = kept.name.clone();
                    return self.ask(ctx, Dialog::UnsavedQuery { tab: id, name });
                }
            }
        }
        if tabs.is_empty() {
            self.proceed(ctx, then);
        } else {
            self.ask(ctx, Dialog::Unsaved { tabs, then });
        }
    }

    fn proceed(&mut self, ctx: &Context, then: Then) {
        match then {
            Then::CloseTab(id) => {
                if let Some(session) = &mut self.session {
                    session.close(id);
                }
            }
            Then::Define(mut tabs, then) => {
                if tabs.is_empty() {
                    if let Some(then) = then {
                        self.proceed(ctx, *then);
                    }
                } else {
                    let first = tabs.remove(0);
                    self.apply_structure(ctx, first, Some(Then::Define(tabs, then)));
                }
            }
            Then::CloseDatabase if self.work.is_some() => {
                self.queued.push_back(Queued::Then(Then::CloseDatabase));
            }
            Then::CloseDatabase => {
                self.keep_tabs();
                self.session = None;
                self.start.look_again();
                self.notice = None;
            }
            Then::Open(path, pick) if self.work.is_some() => {
                self.queued.push_back(Queued::Then(Then::Open(path, pick)));
            }
            Then::Open(path, pick) => self.begin_open(ctx, path, pick),
            // What was asked for and is being done, or waits, comes first.
            Then::Quit if self.has_unfinished() => self.quit_when_done = true,
            Then::Quit => {
                self.leaving = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        ctx.request_repaint();
    }

    fn begin_open(&mut self, ctx: &Context, path: PathBuf, pick: Pick) {
        if self.busy() {
            return;
        }
        self.notice = None;
        let file = path.clone();
        let job = Job::start(ctx, move || match pick {
            Pick::Create => Ok(engine::create(&file)?),
            _ => engine::open(&file),
        });
        self.work = Some(Work::Open { path, job });
        self.poll(ctx);
    }

    /// Opens the encrypted database at `path` with `key`.
    fn begin_open_encrypted(&mut self, ctx: &Context, path: PathBuf, key: [u8; 32]) {
        if self.busy() {
            return;
        }
        self.notice = None;
        let file = path.clone();
        let job = Job::start(ctx, move || engine::open_encrypted(&file, key));
        self.work = Some(Work::Open { path, job });
        self.poll(ctx);
    }

    /// Asks for the key of the encrypted database at `path`, telling `error`
    /// about the one given before, if there was one.
    fn ask_key(&mut self, ctx: &Context, path: PathBuf, error: Option<String>) {
        let key = String::new();
        self.ask(ctx, Dialog::Key { path, key, error });
    }

    fn start_session(&mut self, path: PathBuf, db: FerrousDB) {
        self.keep_tabs();
        let path = std::path::absolute(&path).unwrap_or(path);
        let path = path.canonicalize().unwrap_or(path);
        if let Some(file) = &self.settings_path {
            // Another window may have had it until now.
            self.settings.refresh(&mut self.base, file);
            self.library.refresh(&library::beside(file));
        }
        let recent = self.settings.opened(&path);
        let mut session = Session::new(path, db);
        if session.encrypted {
            self.library.keep_only_here(&session.path);
        }
        session.places.clone_from(&recent.diagram);
        for tab in &recent.tabs {
            session.open_saved(tab);
        }
        if session.tabs.is_empty() {
            if let Some(table) = session.tables.first().map(|table| table.name.clone()) {
                session.open_table(&table);
            }
        }
        session.activate(recent.active);
        self.session = Some(session);
        self.sidebar = SidebarState::default();
        self.tabs = TabsState::default();
    }

    /// Remembers the tabs of the open database.
    fn keep_tabs(&mut self) {
        // What the tabs of an encrypted database have would be in plain text.
        if let Some(session) = self.session.as_ref().filter(|session| !session.encrypted) {
            let (tabs, active) = session.saved_tabs();
            self.settings.keep_tabs(&session.path, tabs, active);
            (self.settings).keep_diagram(&session.path, &session.places);
        }
    }

    fn keep_tabs_now_and_then(&mut self, ctx: &Context) {
        self.unkept |= ctx.input(|i| !i.events.is_empty());
        if !self.unkept {
            return;
        }
        match KEEP_TABS.checked_sub(self.kept.elapsed()) {
            // There may be no other frame by itself until then.
            Some(left) => ctx.request_repaint_after(left),
            None => {
                self.kept = Instant::now();
                self.unkept = false;
                self.keep_tabs();
            }
        }
    }

    fn dropped(&mut self, ctx: &Context) {
        let dropped = ctx.input(|i| {
            i.raw
                .dropped_files
                .first()
                .map(|file| file.path().to_path_buf())
        });
        if let Some(path) = dropped.filter(|_| !self.busy() && self.dialog.is_none()) {
            if Self::is_data(&path) {
                self.begin_import(ctx, &path);
            } else {
                self.open(ctx, &path);
            }
        }
    }

    /// Handles a request to close the window.
    fn closing(&mut self, ctx: &Context) {
        if !ctx.input(|i| i.viewport().close_requested()) || self.leaving {
            return;
        }
        if let Some(Dialog::Text { text, .. }) = &mut self.dialog {
            if text.is_changed() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                let error = tr!(
                    "Aplique ou cancele este texto antes de fechar a janela.",
                    "Apply or cancel this text before closing the window."
                );
                text.error = Some(error.to_string());
                return;
            }
        }
        let unsaved = match &mut self.session {
            // Closing now could cut the writing short.
            Some(session) if session.db.is_none() => true,
            Some(session) => !session.finish_edit() || !session.changed_tabs().is_empty(),
            None => false,
        };
        if unsaved || self.has_unfinished() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if self.dialog.is_none() {
                self.leave(ctx, Then::Quit);
            }
        }
    }

    /// Keeps what the next use needs. Called when the window closes.
    pub fn remember(&mut self, window: Option<WindowSize>) {
        self.keep_tabs();
        if window.is_some() {
            self.settings.window = window;
        }
        self.save_settings();
    }

    fn save_library(&mut self) {
        // Tried once for each change, even if it fails.
        if !self.library.take_changed() {
            return;
        }
        let Some(path) = self.settings_path.as_deref().map(library::beside) else {
            return;
        };
        if let Err(err) = self.library.save(&path) {
            let path = path.display();
            let text = tr!(
                format!("As consultas não foram guardadas em {path}: {err}"),
                format!("The queries were not saved in {path}: {err}")
            );
            self.tell(&text, true);
        }
    }

    fn save_settings(&mut self) {
        self.save_library();
        if self.settings == self.saved {
            return;
        }
        let Some(path) = &self.settings_path else {
            return;
        };
        let written = self.settings.save(&self.base, path);
        // Tried once for each change, even if it fails.
        self.saved = self.settings.clone();
        match written {
            Ok(()) => self.base = self.settings.clone(),
            Err(err) => {
                let path = path.display();
                let text = tr!(
                    format!("As preferências não foram guardadas em {path}: {err}"),
                    format!("The settings were not saved in {path}: {err}")
                );
                self.tell(&text, true);
            }
        }
    }

    fn tell(&mut self, text: &str, error: bool) {
        self.notice = Some(Notice {
            text: text.to_string(),
            error,
            since: Instant::now(),
        });
    }

    fn ask(&mut self, ctx: &Context, dialog: Dialog) {
        self.dialog = Some(dialog);
        self.dialog_fresh = true;
        // One that comes right after another: what had the focus before that
        // one is still to get it back, and only when this one is closed.
        let before = self.restore.take().map(|(before, _)| before);
        self.dialog_before = before.or_else(|| ctx.memory(|memory| memory.focused()));
    }

    fn discard(&mut self, tabs: &[u64]) {
        let Some(session) = &mut self.session else {
            return;
        };
        let db = session.db.clone();
        for &id in tabs {
            match session.tab_mut(id).map(|tab| &mut tab.content) {
                Some(Content::Table(table)) => table.pending.discard(),
                Some(Content::Structure(structure)) => {
                    if let Some(db) = &db {
                        structure.discard(db);
                    }
                }
                _ => {}
            }
        }
    }

    fn close_dialog(&mut self, ctx: &Context) {
        self.restore = self.dialog_before.take().map(|before| (before, 2));
        ctx.request_repaint();
    }

    fn restore_focus(&mut self, ctx: &Context) {
        match &mut self.restore {
            Some((id, 1)) => {
                ctx.memory_mut(|memory| memory.request_focus(*id));
                self.restore = None;
            }
            Some((_, frames)) => {
                *frames -= 1;
                ctx.request_repaint();
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn app_with_changes() -> App {
        let mut db = FerrousDB::in_memory();
        for statement in [
            "CREATE TABLE a (id INTEGER PRIMARY KEY)",
            "CREATE TABLE b (id INTEGER PRIMARY KEY)",
            "INSERT INTO a VALUES (1), (2)",
            "INSERT INTO b VALUES (1), (2)",
        ] {
            db.execute(statement).unwrap();
        }
        let mut app = App::new(None);
        app.show_database(Path::new("/dados/teste.ferrous"), db);
        let session = app.session.as_mut().unwrap();
        session.open_table("b");
        let (table, db) = session.active_table().unwrap();
        table.toggle_delete(&db, 0, 0);
        table.changes(&db);
        session.open_table("a");
        app
    }

    fn frame(ctx: &Context, app: &mut App) -> Vec<egui::ViewportCommand> {
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| app.ui(ui));
        output.textures_delta.clear();
        let root = &output.viewport_output[&egui::ViewportId::ROOT];
        root.commands.clone()
    }

    fn context() -> Context {
        let ctx = Context::default();
        crate::theme::install(&ctx);
        ctx
    }

    /// A job that ends when it is told to.
    fn blocked<T: Send + 'static>(ctx: &Context, answer: T) -> (mpsc::Sender<()>, Job<T>) {
        let (finish, wait) = mpsc::channel::<()>();
        let job = Job::start(ctx, move || {
            let _ = wait.recv();
            answer
        });
        (finish, job)
    }

    /// Frames until nothing is being done.
    fn settle(ctx: &Context, app: &mut App) {
        for _ in 0..500 {
            frame(ctx, app);
            if !app.is_working() && app.queued.is_empty() {
                frame(ctx, app);
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("the work did not end");
    }

    fn events(ctx: &Context, app: &mut App, events: Vec<egui::Event>) {
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| app.ui(ui));
        output.textures_delta.clear();
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn values(app: &App, table: &str) -> Vec<String> {
        let db = app.session.as_ref().unwrap().db.as_ref().unwrap();
        let rows = db.query(&format!("SELECT id FROM {table}")).unwrap().rows;
        let text = |row: Vec<Option<ferrous_db::DataType>>| row[0].as_ref().unwrap().get_value();
        rows.into_iter().map(text).collect()
    }

    fn shown(app: &mut App) -> Vec<String> {
        let (table, db) = app.active_table().unwrap();
        let overlay = table.overlay(&db);
        (0..overlay.row_count())
            .map(|row| overlay.cell(row, 0).unwrap_or_default())
            .collect()
    }

    /// Looking for a text in the active tab, for as long as it is told to.
    fn read(ctx: &Context, app: &mut App) -> mpsc::Sender<()> {
        let tab = app.session.as_ref().unwrap().active_tab().unwrap().id;
        let (finish, job) = blocked(ctx, Vec::new());
        app.work = Some(Work::Find {
            tab,
            wanted: find::Wanted::default(),
            moment: find::Moment::default(),
            job,
        });
        finish
    }

    /// The rows are not moved from under the cell that is being edited: what
    /// was typed would go to another one.
    #[test]
    fn an_arrangement_waits_for_the_cell_being_edited() {
        let ctx = context();
        let mut app = app_with_changes();
        frame(&ctx, &mut app);
        let session = app.session.as_mut().unwrap();
        session.focus_content();
        let tab = session.active_tab().unwrap().id;
        let (table, _) = app.active_table().unwrap();
        table.set_filter("id > 1");
        let arrangement = table.wanted.clone();
        let rows = work::Arranged {
            own: None,
            rows: Ok(Some(vec![1])),
        };
        let (finish, job) = blocked(&ctx, rows);
        app.work = Some(Work::Arrange {
            tab,
            arrangement,
            job,
        });
        frame(&ctx, &mut app);
        events(&ctx, &mut app, vec![egui::Event::Text("7".to_string())]);
        frame(&ctx, &mut app);
        finish.send(()).unwrap();
        settle(&ctx, &mut app);
        assert!(app.active_table().unwrap().0.grid.is_editing());
        assert_eq!(shown(&mut app), ["1", "2"], "not yet");

        events(&ctx, &mut app, vec![key(egui::Key::Enter)]);
        settle(&ctx, &mut app);
        assert_eq!(shown(&mut app), ["2"]);
        let (table, db) = app.active_table().unwrap();
        assert_eq!(
            table.changes(&db)[0].sql,
            "UPDATE a SET id = 7 WHERE id = 1;"
        );
    }

    #[test]
    fn a_statement_that_waits_is_the_one_that_was_asked_for() {
        let ctx = context();
        let mut app = app_with_changes();
        let session = app.session.as_mut().unwrap();
        session.open_table("b");
        session.active_table().unwrap().0.pending.clear();
        session.open_query("INSERT INTO b VALUES (9)");
        frame(&ctx, &mut app);
        let finish = read(&ctx, &mut app);
        app.run(&ctx, Command::RunAll);
        let session = app.session.as_mut().unwrap();
        if let Content::Query(query) = &mut session.active_tab_mut().unwrap().content {
            query.editor.text = "INSERT INTO b VALUES (10)".to_string();
        }
        session.open_table("a");
        frame(&ctx, &mut app);
        assert_eq!(values(&app, "b"), ["1", "2"]);
        finish.send(()).unwrap();
        settle(&ctx, &mut app);
        assert_eq!(values(&app, "b"), ["1", "2", "9"]);
    }

    #[test]
    fn saving_waits_for_the_rows_to_be_read() {
        let ctx = context();
        let mut app = app_with_changes();
        app.session.as_mut().unwrap().open_table("b");
        frame(&ctx, &mut app);
        let finish = read(&ctx, &mut app);
        app.run(&ctx, Command::Save);
        app.run(&ctx, Command::Save);
        frame(&ctx, &mut app);
        assert_eq!(values(&app, "b"), ["1", "2"]);
        finish.send(()).unwrap();
        settle(&ctx, &mut app);
        assert_eq!(values(&app, "b"), ["2"]);
        assert_eq!(app.notice(), Some("1 alteração gravada."));
    }

    /// A window whose rows are being read, with changes to the structure of a
    /// table that were asked to be made.
    fn asked_to_define() -> (Context, App, mpsc::Sender<()>, u64) {
        let ctx = context();
        let mut db = FerrousDB::in_memory();
        for statement in [
            "CREATE TABLE a (id INTEGER PRIMARY KEY, nome TEXT, outra TEXT)",
            "INSERT INTO a VALUES (1, 'x', 'y')",
        ] {
            db.execute(statement).unwrap();
        }
        let mut app = App::new(None);
        app.show_database(Path::new("/dados/teste.ferrous"), db);
        let session = app.session.as_mut().unwrap();
        session.open_structure("a");
        let tab = session.active_tab().unwrap().id;
        frame(&ctx, &mut app);
        let finish = read(&ctx, &mut app);
        app.run(&ctx, Command::MoveDown);
        app.in_structure(|structure, _| {
            structure.selected = Some(3);
            structure.toggle_drop();
        });
        app.run(&ctx, Command::Save);
        assert_eq!(app.queued.len(), 1);
        frame(&ctx, &mut app);
        (ctx, app, finish, tab)
    }

    fn schema(app: &App) -> Vec<String> {
        let db = app.session.as_ref().unwrap().db.as_ref().unwrap();
        let columns = db.tables["a"].schema.iter();
        columns.map(|column| column.name.clone()).collect()
    }

    #[test]
    fn a_structure_waits_for_the_rows_to_be_read() {
        let (ctx, mut app, finish, _) = asked_to_define();
        assert_eq!(schema(&app), ["id", "nome", "outra"]);
        // Asking again is not another change.
        app.run(&ctx, Command::Save);
        assert_eq!(app.queued.len(), 1);
        finish.send(()).unwrap();
        settle(&ctx, &mut app);
        assert_eq!(schema(&app), ["nome", "id"]);
        assert_eq!(app.notice(), Some("2 mudanças aplicadas."));
        let mut failed = None;
        app.in_structure(|structure, _| failed = structure.failed.clone());
        assert_eq!(failed, None);
    }

    #[test]
    fn what_is_discarded_while_it_waits_is_not_made() {
        let (ctx, mut app, finish, _) = asked_to_define();
        app.run(&ctx, Command::Discard);
        finish.send(()).unwrap();
        settle(&ctx, &mut app);
        assert_eq!(schema(&app), ["id", "nome", "outra"]);

        // The same, discarded when the tab is closed.
        let (ctx, mut app, finish, tab) = asked_to_define();
        app.discard(&[tab]);
        app.proceed(&ctx, Then::CloseTab(tab));
        finish.send(()).unwrap();
        settle(&ctx, &mut app);
        assert_eq!(schema(&app), ["id", "nome", "outra"]);
        assert!(app.notice().is_none());
    }

    /// Nothing that was not asked for is made, and nothing is lost.
    #[test]
    fn what_changes_while_it_waits_is_asked_for_again() {
        let (ctx, mut app, finish, _) = asked_to_define();
        app.in_structure(|structure, _| {
            structure.step(|draft| draft.name = "outro".to_string());
        });
        finish.send(()).unwrap();
        settle(&ctx, &mut app);
        assert_eq!(schema(&app), ["id", "nome", "outra"]);
        let mut now = (String::new(), None);
        app.in_structure(|structure, _| {
            now = (structure.draft.name.clone(), structure.failed.clone());
        });
        assert_eq!(now.0, "outro");
        assert!(now.1.unwrap().contains("mudou depois do pedido"));
    }

    /// Nothing that was asked for is cut short, in silence, by quitting.
    #[test]
    fn quitting_waits_for_files_that_are_written() {
        let ctx = context();
        let mut app = app_with_changes();
        let session = app.session.as_mut().unwrap();
        session.open_table("b");
        session.active_table().unwrap().0.pending.clear();
        frame(&ctx, &mut app);
        let path = PathBuf::from("/dados/a.csv");
        let done = transfer::Done::Exported { path, rows: Ok(3) };
        let (finish, job) = blocked(&ctx, done);
        app.work = Some(Work::Transfer {
            what: "Exportando a.csv".to_string(),
            job,
        });
        app.run(&ctx, Command::Quit);
        frame(&ctx, &mut app);
        assert!(!app.is_leaving());
        finish.send(()).unwrap();
        for _ in 0..500 {
            frame(&ctx, &mut app);
            if app.is_leaving() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(app.is_leaving());
    }

    /// The same when the frame of the window is told to close.
    #[test]
    fn the_window_does_not_close_over_files_that_are_written() {
        let ctx = context();
        let mut app = App::new(None);
        app.show_database(Path::new("/dados/a.ferrous"), FerrousDB::in_memory());
        frame(&ctx, &mut app);
        let path = PathBuf::from("/dados/a.csv");
        let done = transfer::Done::Exported { path, rows: Ok(3) };
        let (_finish, job) = blocked(&ctx, done);
        app.work = Some(Work::Transfer {
            what: String::new(),
            job,
        });
        let mut input = egui::RawInput::default();
        let window = input.viewports.entry(egui::ViewportId::ROOT).or_default();
        window.events.push(egui::ViewportEvent::Close);
        let mut output = ctx.run_ui(input, |ui| app.ui(ui));
        output.textures_delta.clear();
        let root = &output.viewport_output[&egui::ViewportId::ROOT];
        assert!(root.commands.contains(&egui::ViewportCommand::CancelClose));
        assert!(app.quit_when_done && !app.is_leaving());
    }

    /// The rows that were shown are known by their places, which are of other
    /// rows once something was run.
    #[test]
    fn rows_that_changed_while_the_export_waited_are_not_written() {
        let ctx = context();
        let mut app = app_with_changes();
        let session = app.session.as_mut().unwrap();
        session.open_table("b");
        session.active_table().unwrap().0.pending.clear();
        session.open_table("a");
        session.active_table().unwrap().0.set_filter("id > 1");
        settle(&ctx, &mut app);
        assert_eq!(shown(&mut app), ["2"]);
        let path = std::env::temp_dir().join(format!("ferrous-velhas-{}.csv", std::process::id()));
        app.ask_export(&ctx, Some("a"));
        let Some(Dialog::Export(state)) = app.dialog.take() else {
            panic!("it did not ask");
        };
        assert!(state.only_view);
        let request = Box::new(state.request());
        let finish = read(&ctx, &mut app);
        app.session
            .as_mut()
            .unwrap()
            .open_query("INSERT INTO a VALUES (0)");
        app.run(&ctx, Command::Run);
        app.transfer(&ctx, Transfer::Export(request, path.clone()));
        finish.send(()).unwrap();
        settle(&ctx, &mut app);
        assert_eq!(values(&app, "a"), ["1", "2", "0"]);
        assert!(app.notice().unwrap().contains("mudaram depois do pedido"));
        assert!(!path.exists());
        // Without anything in between it is written.
        app.session.as_mut().unwrap().open_table("a");
        settle(&ctx, &mut app);
        app.ask_export(&ctx, Some("a"));
        let Some(Dialog::Export(state)) = app.dialog.take() else {
            panic!("it did not ask");
        };
        let request = Box::new(state.request());
        app.transfer(&ctx, Transfer::Export(request, path.clone()));
        settle(&ctx, &mut app);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(text, "id\r\n2\r\n");
    }

    /// A statement that was asked for is run before the program ends.
    #[test]
    fn quitting_waits_for_a_statement_that_waits() {
        let ctx = context();
        let mut app = app_with_changes();
        let session = app.session.as_mut().unwrap();
        session.open_table("b");
        session.active_table().unwrap().0.pending.clear();
        session.open_query("INSERT INTO b VALUES (9)");
        frame(&ctx, &mut app);
        let finish = read(&ctx, &mut app);
        app.run(&ctx, Command::Run);
        app.run(&ctx, Command::Quit);
        frame(&ctx, &mut app);
        assert!(!app.is_leaving());
        finish.send(()).unwrap();
        for _ in 0..500 {
            frame(&ctx, &mut app);
            if app.is_leaving() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(app.is_leaving());
        assert_eq!(values(&app, "b"), ["1", "2", "9"]);
    }

    /// An error is not covered by what comes after it.
    #[test]
    fn errors_and_dialogs_wait_to_be_seen() {
        let mut app = app_with_changes();
        let ctx = context();
        let path = PathBuf::from("/dados/a.csv");
        let rows = Err("Não há espaço livre no disco.".to_string());
        app.transferred(&ctx, transfer::Done::Exported { path, rows });
        let path = PathBuf::from("/dados/b.csv");
        app.transferred(&ctx, transfer::Done::Exported { path, rows: Ok(1) });
        let told = app.notice().unwrap();
        assert!(
            told.contains("a.csv não foi escrito") && told.contains("b.csv"),
            "{told}"
        );
        app.run(&ctx, Command::Shortcuts);
        for _ in 0..2 {
            let found = ferrous_db::Integrity::default();
            app.transferred(&ctx, transfer::Done::Checked(found, Duration::ZERO));
        }
        assert_eq!(app.next_dialogs.len(), 2);
    }

    /// What is found waits for the question that is open.
    #[test]
    fn a_dialog_does_not_take_the_place_of_another() {
        let ctx = context();
        let mut app = app_with_changes();
        app.run(&ctx, Command::Shortcuts);
        let found = app
            .session
            .as_ref()
            .unwrap()
            .db
            .as_ref()
            .unwrap()
            .check_integrity();
        app.transferred(&ctx, transfer::Done::Checked(found, Duration::ZERO));
        frame(&ctx, &mut app);
        assert!(matches!(app.dialog, Some(Dialog::Shortcuts)));
        events(&ctx, &mut app, vec![key(egui::Key::Escape)]);
        frame(&ctx, &mut app);
        assert!(matches!(app.dialog, Some(Dialog::Check(_))));
    }

    #[test]
    fn quitting_stops_when_something_was_not_done() {
        let ctx = context();
        let mut app = app_with_changes();
        let session = app.session.as_mut().unwrap();
        session.open_table("b");
        session.active_table().unwrap().0.pending.clear();
        frame(&ctx, &mut app);
        // One waits for the rows to be read, and has nowhere to be written.
        let finish = read(&ctx, &mut app);
        let path = std::env::temp_dir().join("nada/nenhuma/copia.ferrous");
        app.transfer(&ctx, Transfer::Copy(path));
        app.run(&ctx, Command::Quit);
        frame(&ctx, &mut app);
        assert!(!app.is_leaving());
        finish.send(()).unwrap();
        settle(&ctx, &mut app);
        assert!(!app.is_leaving(), "the problem is to be seen");
        assert!(app.notice().unwrap().starts_with("A cópia não foi feita."));
    }

    #[test]
    fn quitting_goes_on_after_the_structure_that_waited() {
        let (ctx, mut app, finish, tab) = asked_to_define();
        app.save(&ctx, vec![tab], Some(Then::Quit));
        assert!(!app.is_leaving());
        finish.send(()).unwrap();
        for _ in 0..500 {
            frame(&ctx, &mut app);
            if app.is_leaving() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(app.is_leaving());
        assert_eq!(schema(&app), ["nome", "id"]);
    }

    /// Nothing can be changed in a database that is about to be closed.
    #[test]
    fn closing_waits_and_takes_no_more_changes() {
        let ctx = context();
        let mut app = app_with_changes();
        let session = app.session.as_mut().unwrap();
        session.open_table("b");
        session.active_table().unwrap().0.pending.clear();
        frame(&ctx, &mut app);
        let finish = read(&ctx, &mut app);
        assert!(app.can(Command::InsertRow));
        app.run(&ctx, Command::CloseDatabase);
        assert!(app.session.is_some());
        for command in [
            Command::InsertRow,
            Command::SetNull,
            Command::Save,
            Command::Paste,
        ] {
            assert!(!app.can(command), "{command:?}");
        }
        app.session.as_mut().unwrap().focus_content();
        frame(&ctx, &mut app);
        events(&ctx, &mut app, vec![egui::Event::Text("7".to_string())]);
        assert!(!app.active_table().unwrap().0.grid.is_editing());
        finish.send(()).unwrap();
        for _ in 0..500 {
            frame(&ctx, &mut app);
            if app.session.is_none() {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        panic!("it was not closed");
    }

    /// A row may be somewhere else when the text of one of its cells is
    /// applied.
    #[test]
    fn a_text_is_not_applied_to_rows_that_moved() {
        let ctx = context();
        let mut app = app_with_changes();
        frame(&ctx, &mut app);
        app.run(&ctx, Command::OpenText);
        let Some(Dialog::Text {
            tab,
            cell,
            generation,
            mut text,
        }) = app.dialog.take()
        else {
            panic!("the window did not open");
        };
        text.text = "5".to_string();
        let apply = TextChoice::Apply;
        app.active_table().unwrap().0.rows_changed();
        assert!(!app.text_chosen(&ctx, tab, cell, generation, &mut text, apply));
        assert!(text.error.as_ref().unwrap().contains("mudaram"));
        assert!(app.active_table().unwrap().0.pending.is_empty());
        let now = app.session.as_ref().unwrap().generation(tab);
        assert!(app.text_chosen(&ctx, tab, cell, now, &mut text, apply));
        assert!(!app.active_table().unwrap().0.pending.is_empty());
    }

    /// Quitting while changes are written waits for them, and then asks about
    /// the changes of the other tabs.
    #[test]
    fn quitting_waits_for_what_is_being_written() {
        let ctx = context();
        let mut app = app_with_changes();
        frame(&ctx, &mut app);
        let (finish, wait) = mpsc::channel::<()>();
        let db = app.session.as_mut().unwrap().take_db().unwrap();
        app.work = Some(Work::Save {
            tabs: Vec::new(),
            then: None,
            job: Job::start(&ctx, move || {
                let _ = wait.recv();
                (db, Ok(()))
            }),
        });
        app.run(&ctx, Command::Quit);
        let commands = frame(&ctx, &mut app);
        assert!(!app.is_leaving());
        assert!(!commands.contains(&egui::ViewportCommand::Close));

        finish.send(()).unwrap();
        for _ in 0..500 {
            frame(&ctx, &mut app);
            if app.work.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(app.work.is_none());
        assert!(!app.is_leaving());
        assert!(
            matches!(&app.dialog, Some(Dialog::Unsaved { tabs, then: Then::Quit }) if tabs.len() == 1)
        );
    }

    /// A change made while another database opens would go away with this
    /// one, so none can be made.
    #[test]
    fn nothing_can_be_changed_while_another_database_opens() {
        let ctx = context();
        let mut app = app_with_changes();
        frame(&ctx, &mut app);
        assert!(app.can(Command::InsertRow) && app.can(Command::DeleteRow));
        let (_finish, wait) = mpsc::channel::<()>();
        app.work = Some(Work::Open {
            path: PathBuf::from("/dados/outro.ferrous"),
            job: Job::start(&ctx, move || {
                let _ = wait.recv();
                Err(String::new().into())
            }),
        });
        for command in [
            Command::InsertRow,
            Command::DeleteRow,
            Command::Save,
            Command::Run,
        ] {
            assert!(!app.can(command), "{command:?}");
        }
        app.session.as_mut().unwrap().focus_content();
        frame(&ctx, &mut app);
        let mut type_in = |event: egui::Event| {
            let input = egui::RawInput {
                events: vec![event],
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.ui(ui));
            output.textures_delta.clear();
        };
        type_in(egui::Event::Text("7".to_string()));
        type_in(egui::Event::Paste("7".to_string()));
        type_in(egui::Event::Cut);
        let (table, _) = app.active_table().unwrap();
        assert!(!table.grid.is_editing());
        assert!(table.pending.is_empty());
    }
}
