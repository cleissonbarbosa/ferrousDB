//! Showing the parts of the window and passing on what is done in them.

use std::{path::Path, time::Duration};

use egui::{vec2, Align, Context, Frame, Layout, Margin, Panel, RichText, Ui, WidgetInfo};

use ferrous_db::{sql_name, FerrousDB};

use super::{
    check,
    command::{CELL_MENU, TABLE_MENU, VIEW_MENU},
    diagram,
    dialogs::{self, Choice},
    export, history, import,
    menu::{self, Entry},
    query, script,
    sidebar::{self, Object},
    start, structure, table, tabs,
    transfer::Transfer,
    widgets,
    work::Change,
    App, Command, Content, Dialog, Session, TableTab, Then, Work, NOTICE, RECENT_IN_MENU,
};
use crate::{
    files,
    format::{count, fraction, signed, thousands},
    grid::{CellPos, RowSource as _},
    library,
    pending::ValueKind,
    schema::uses_of,
    settings::ThemeChoice,
    theme::Tokens,
};

/// Reading the rows is told in the status after this long.
const SLOW: Duration = Duration::from_millis(700);

/// Cells summed at most, to be told in the status.
const SUMMED: usize = 20_000;

const DROP_VIEW: &str = "Excluir view…";

/// The cell the cursor is on, or what is selected.
fn where_it_is(table: &TableTab, db: &FerrousDB) -> String {
    let overlay = table.overlay(db);
    let area = table.grid.selection();
    if area.bottom >= overlay.row_count() || area.right >= overlay.columns().len() {
        return String::new();
    }
    if area.cells() == 1 {
        let row = thousands(overlay.row_number(area.top) + 1);
        return format!("linha {row}, coluna {}", overlay.columns()[area.left].name);
    }
    let cells = count(area.cells(), "célula", "células");
    if area.cells() > SUMMED {
        return cells;
    }
    let (mut whole, mut reals) = (Vec::new(), Vec::new());
    for c in area.left..=area.right {
        let kind = ValueKind::of(&overlay.columns()[c].data_type);
        if !kind.is_number() {
            continue;
        }
        for text in (area.top..=area.bottom).filter_map(|row| overlay.cell(row, c)) {
            match kind {
                ValueKind::Integer => whole.extend(text.parse::<i128>()),
                _ => reals.extend(text.parse::<f64>()),
            }
        }
    }
    if whole.is_empty() && reals.is_empty() {
        return cells;
    }
    let sum: i128 = whole.iter().sum();
    let sum = match reals.is_empty() {
        true => signed(sum),
        false => fraction(sum as f64 + reals.iter().sum::<f64>()),
    };
    format!("{cells}, soma {sum}")
}

impl App {
    pub(super) fn show_menu(&mut self, ui: &mut Ui) {
        let mut state = std::mem::take(&mut self.menu);
        let action = ui
            .with_layout(Layout::left_to_right(Align::Center), |ui| {
                menu::show(ui, &mut state, |index| self.menu_entries(index))
            })
            .inner;
        self.menu = state;
        let ctx = ui.ctx().clone();
        match action {
            Some(menu::Action::Command(command)) => self.run(&ctx, command),
            Some(menu::Action::Recent(path)) => self.open(&ctx, &path),
            Some(menu::Action::OnTable(_) | menu::Action::Rows) | None => {}
        }
    }

    fn entry(&self, command: Command) -> Entry {
        Entry {
            action: menu::Action::Command(command),
            label: self.label(command),
            shortcut: command.shortcut_text(),
            enabled: self.can(command),
            on: match command {
                Command::Sidebar => self.session.is_some() && self.settings.sidebar,
                Command::ThemeSystem => self.settings.theme == ThemeChoice::System,
                Command::ThemeLight => self.settings.theme == ThemeChoice::Light,
                Command::ThemeDark => self.settings.theme == ThemeChoice::Dark,
                _ => false,
            },
        }
    }

    fn menu_entries(&self, index: usize) -> Vec<Vec<Entry>> {
        let open = self.session.as_ref().map(|session| &session.path);
        let recent = (self.settings.recent.iter())
            .filter(|recent| Some(&recent.path) != open)
            .take(RECENT_IN_MENU)
            .map(|recent| Entry {
                action: menu::Action::Recent(recent.path.clone()),
                label: files::name(&recent.path),
                shortcut: files::folder(&recent.path, self.home.as_deref()),
                enabled: !self.busy(),
                on: false,
            })
            .collect();
        menu::groups(index, |command| self.entry(command), recent)
    }

    fn label(&self, command: Command) -> String {
        let content = (self.session.as_ref())
            .and_then(Session::active_tab)
            .map(|tab| &tab.content);
        let table = match content {
            Some(Content::Table(table)) => Some(table),
            _ => None,
        };
        let structure = match content {
            Some(Content::Structure(structure)) => Some(structure),
            _ => None,
        };
        let is_query = table.is_none() && self.active_is_query();
        let is_view = table.is_some_and(|table| table.is_view());
        let is_blob = table.is_some_and(|table| {
            let column = table.columns.get(table.grid.cursor().column);
            column.is_some_and(|column| ValueKind::of(&column.data_type) == ValueKind::Blob)
        });
        if let Some(structure) = structure {
            let is_new = structure.base.is_none();
            match command {
                Command::InsertRow => return "Nova coluna".to_string(),
                Command::DeleteRow => {
                    let dropped = structure.selected_is_dropped();
                    return structure::delete_label(dropped).to_string();
                }
                Command::Save if is_new => return "Criar tabela".to_string(),
                Command::Save => return "Aplicar mudanças".to_string(),
                Command::Discard => return "Descartar mudanças".to_string(),
                Command::Structure => return "Linhas da tabela".to_string(),
                _ => {}
            }
        }
        match command {
            Command::DeleteRow => {
                let db = self
                    .session
                    .as_ref()
                    .and_then(|session| session.db.as_ref());
                let deleted = match (table, db) {
                    (Some(table), Some(db)) => {
                        table.row_is_deleted(&table.rows_db(db), table.grid.cursor().row)
                    }
                    _ => false,
                };
                table::delete_label(deleted).to_string()
            }
            Command::OpenText if is_blob => "Abrir os bytes da célula…".to_string(),
            Command::Structure if is_view => table::VIEW_SQL.to_string(),
            Command::DropTable if is_view => DROP_VIEW.to_string(),
            Command::Save if is_query => Command::SaveQuery.name().to_string(),
            command => command.name().to_string(),
        }
    }

    pub(super) fn show_notice(&mut self, ui: &mut Ui) {
        let Some(notice) = &self.notice else {
            return;
        };
        if !notice.error {
            let left = NOTICE.saturating_sub(notice.since.elapsed());
            if left.is_zero() {
                self.notice = None;
                ui.ctx().request_repaint();
                return;
            }
            ui.ctx().request_repaint_after(left);
        }
        let t = Tokens::of(ui);
        let (fill, ink, stripe) = if notice.error {
            (t.danger_fill, t.danger, t.danger)
        } else {
            (t.chrome, t.ink, t.accent)
        };
        let mut close = false;
        Panel::top("notice")
            .frame(
                Frame::NONE
                    .fill(fill)
                    .inner_margin(Margin::symmetric(14, 7)),
            )
            .show(ui, |ui| {
                let rect = ui.max_rect();
                ui.painter().rect_filled(
                    egui::Rect::from_min_size(rect.min, vec2(3.0, rect.height())),
                    0.0,
                    stripe,
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    close = widgets::icon_button_borderless(
                        ui,
                        t,
                        widgets::Icon::Close,
                        "Dispensar",
                        "Dispensar",
                        true,
                        vec2(24.0, 24.0),
                    )
                    .clicked();
                    ui.add_space(10.0);
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        let text = RichText::new(&notice.text).color(ink);
                        let label = ui.add(egui::Label::new(text).wrap());
                        label.widget_info(|| {
                            let role = egui::accesskit::Role::Alert;
                            WidgetInfo::labeled(role, true, &notice.text)
                        });
                    });
                });
                let y = ui.painter().round_to_pixel_center(rect.bottom() - 0.5);
                ui.painter()
                    .hline(rect.x_range(), y, egui::Stroke::new(1.0, t.line));
            });
        if close {
            self.notice = None;
        }
    }

    pub(super) fn show_status(&mut self, ui: &mut Ui) {
        let t = Tokens::of(ui);
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 22.0;
            let working = match &self.work {
                Some(Work::Open { path, job }) => {
                    Some((format!("Abrindo {}", files::name(path)), job.elapsed()))
                }
                Some(Work::Save { tabs, job, .. }) => {
                    let changes = tabs.iter().map(|(_, count)| count).sum();
                    let what = count(changes, "alteração", "alterações");
                    Some((format!("Gravando {what}"), job.elapsed()))
                }
                Some(Work::Run { job, .. }) => Some(("Executando".to_string(), job.elapsed())),
                Some(Work::Define { job, .. }) => {
                    Some(("Mudando a estrutura".to_string(), job.elapsed()))
                }
                // These are told only when they take long.
                Some(Work::Arrange { job, .. }) if job.elapsed() > SLOW => {
                    Some(("Organizando as linhas".to_string(), job.elapsed()))
                }
                Some(Work::Find { job, .. }) if job.elapsed() > SLOW => {
                    Some(("Buscando".to_string(), job.elapsed()))
                }
                Some(Work::Transfer { what, job }) if job.elapsed() > SLOW => {
                    Some((what.clone(), job.elapsed()))
                }
                Some(Work::Import { job, .. }) => Some(("Importando".to_string(), job.elapsed())),
                Some(Work::RunFile { state, job }) => {
                    let name = files::name(&state.path);
                    Some((format!("Executando {name}"), job.elapsed()))
                }
                Some(Work::Arrange { .. } | Work::Find { .. } | Work::Transfer { .. }) => None,
                None => None,
            };
            if let Some((what, time)) = working {
                let mut text = format!("{what} há {} s", time.as_secs());
                if self.quit_when_done {
                    text += ". A janela fecha quando terminar.";
                }
                ui.label(text);
                // The time shown goes on counting.
                ui.ctx().request_repaint_after(Duration::from_millis(250));
            } else if let Some(session) = &self.session {
                match session.active_tab().map(|tab| &tab.content) {
                    Some(Content::Table(table)) => {
                        if let Some(error) = &table.error {
                            ui.label(RichText::new(error).color(t.danger));
                        } else if let Some(note) = &table.note {
                            let color = if note.error { t.danger } else { t.ink };
                            ui.label(RichText::new(&note.text).color(color));
                        } else {
                            let rows = session.db.as_ref().map_or(0, |db| {
                                let db = table.rows_db(db);
                                db.tables.get(&table.name).map_or(0, |one| one.rows.len())
                            });
                            let rows = count(rows, "linha", "linhas");
                            ui.weak(match table.filtered() {
                                Some(shown) => format!("{} de {rows}", thousands(shown)),
                                None => rows,
                            });
                            if let Some(db) = &session.db {
                                ui.weak(where_it_is(table, &table.rows_db(db)));
                            }
                        }
                    }
                    Some(Content::Query(query)) => {
                        if let Some(place) = query.place {
                            ui.weak(format!("linha {}, coluna {}", place.line, place.column));
                        }
                    }
                    Some(Content::Structure(structure)) => {
                        let draft = &structure.draft;
                        ui.weak(count(draft.kept().count(), "coluna", "colunas"));
                        let is_kept = |index: &&crate::schema::IndexDraft| {
                            !index.dropped && draft.has_column(index)
                        };
                        let indexes = draft.indexes.iter().filter(is_kept).count();
                        if indexes > 0 {
                            ui.weak(count(indexes, "índice", "índices"));
                        }
                        if structure.base.is_some() {
                            ui.weak(count(structure.rows, "linha", "linhas"));
                        }
                    }
                    Some(Content::Diagram(diagram)) => {
                        ui.weak(count(diagram.table_count(), "tabela", "tabelas"));
                    }
                    None => {}
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                // Quick one-click Sun/Moon theme toggle icon button.
                let is_dark = ui.visuals().dark_mode;
                let (icon, tip) = if is_dark {
                    (widgets::Icon::Moon, "Alternar para tema claro")
                } else {
                    (widgets::Icon::Sun, "Alternar para tema escuro")
                };
                if widgets::icon_button_borderless(
                    ui,
                    t,
                    icon,
                    "Alternar tema",
                    tip,
                    true,
                    vec2(24.0, 22.0),
                )
                .clicked()
                {
                    let next = if is_dark {
                        crate::settings::ThemeChoice::Light
                    } else {
                        crate::settings::ThemeChoice::Dark
                    };
                    self.settings.theme = next;
                    ui.ctx().set_theme(next.preference());
                }
                if let Some(session) = &self.session {
                    let folder = files::folder(&session.path, self.home.as_deref());
                    let path = Path::new(&folder).join(files::name(&session.path));
                    ui.add(
                        egui::Label::new(
                            RichText::new(path.to_string_lossy())
                                .font(crate::theme::small())
                                .color(t.muted),
                        )
                        .truncate(),
                    )
                    .on_hover_text(session.path.to_string_lossy());
                }
            });
        });
    }

    pub(super) fn show_sidebar(&mut self, ui: &mut Ui) {
        let Some(session) = &mut self.session else {
            return;
        };
        let saved = self.library.saved(&session.path);
        let ctx = ui.ctx().clone();
        let object = match sidebar::show(ui, &mut self.sidebar, session, saved) {
            Some(sidebar::Action::Open(object)) => object,
            Some(sidebar::Action::Remove(name)) => {
                return self.ask(&ctx, Dialog::DeleteQuery { name });
            }
            Some(sidebar::Action::RemoveTable(name)) => {
                if !self.busy() {
                    self.ask(&ctx, Dialog::DropTable { name });
                }
                return;
            }
            Some(sidebar::Action::Menu(table, at)) => {
                self.table_menu_of = table;
                return self.table_menu.open(&ctx, at);
            }
            Some(sidebar::Action::NewTable) => return self.run(&ctx, Command::NewTable),
            Some(sidebar::Action::NewQuery) => return self.run(&ctx, Command::NewQuery),
            None => return,
        };
        match object {
            Object::Table(name) => session.open_table(&name),
            Object::View(name) => {
                session.open_table(&name);
                let reason = session.db.as_ref().and_then(|db| {
                    let error = db.view_columns(&name).err()?;
                    Some(crate::explain::message(&error))
                });
                if let Some(reason) = reason {
                    self.tell(&format!("A view {name} não pode ser lida. {reason}"), true);
                }
            }
            Object::Saved(name) => {
                if let Some(query) = self.library.find(&session.path, &name) {
                    session.open_saved_query(&query.name, &query.sql);
                }
            }
            Object::Index { table, column } => {
                session.open_table(&table);
                if let Some((tab, _)) = session.active_table().filter(|(tab, _)| tab.name == table)
                {
                    let at = tab.columns.iter().position(|one| one.name == column);
                    let row = tab.grid.cursor().row;
                    tab.grid.move_to(CellPos {
                        row,
                        column: at.unwrap_or(0),
                    });
                }
            }
            Object::Query(id) => {
                if let Some(index) = session.position(id) {
                    session.activate(index);
                }
            }
        }
    }

    pub(super) fn show_tabs(&mut self, ui: &mut Ui) {
        let t = Tokens::of(ui);
        let ctx = ui.ctx().clone();
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        let busy = self.busy();
        let can = query::Can {
            run: self.can(Command::Run),
            together: self.settings.together,
        };
        let editable = !self.is_opening();
        let Some(session) = &mut self.session else {
            return;
        };
        let action = tabs::show(ui, &mut self.tabs, session);
        match action {
            Some(tabs::Action::Show { index, enter }) => {
                if index != session.active() || enter {
                    session.activate(index);
                }
                if !enter {
                    // The arrows go on changing tabs.
                    session.keep_focus();
                }
            }
            Some(tabs::Action::Close(id)) => self.leave(&ctx, Then::CloseTab(id)),
            Some(tabs::Action::NewQuery) => self.run(&ctx, Command::NewQuery),
            None => {}
        }

        let Some(session) = &mut self.session else {
            return;
        };
        self.below.clear();
        let db = session.db.clone();
        let has_tables = !session.tables.is_empty();
        let running = match &self.work {
            Some(Work::Run { tab, job, .. }) => Some((*tab, job.elapsed())),
            _ => None,
        };
        let mut menu = None;
        let mut open_text = None;
        let mut together = None;
        let mut open_structure = None;
        let copied = &mut self.copied;
        let command = match session.active_parts() {
            None if has_tables => {
                let text = "Escolha uma tabela na lista, ou abra uma consulta com Ctrl+T.";
                widgets::message(ui, t, text);
                None
            }
            None => {
                let room = ui.available_height() / 2.0 - 50.0;
                ui.vertical_centered(|ui| {
                    ui.add_space(room.max(0.0));
                    let text = "Este banco ainda não tem tabelas.";
                    ui.label(RichText::new(text).color(t.muted));
                    ui.add_space(14.0);
                    let new = widgets::primary(ui, t, Command::NewTable.name(), editable);
                    new.clicked().then_some(Command::NewTable)
                })
                .inner
            }
            Some((tab, catalog, places)) => {
                let id = tab.id;
                match (&mut tab.content, &db) {
                    (Content::Structure(structure), Some(db)) => {
                        let view = ui
                            .push_id(("tab", id), |ui| {
                                structure::show(ui, structure, db, busy, editable)
                            })
                            .inner;
                        self.below = view.regions;
                        open_structure = view.open;
                        view.command
                    }
                    (Content::Structure(_), None) => {
                        table::busy(ui, "A estrutura volta quando o banco terminar de gravar.");
                        None
                    }
                    (Content::Diagram(diagram), _) => {
                        let action = ui
                            .push_id(("tab", id), |ui| diagram::show(ui, diagram, places))
                            .inner;
                        if let Some(diagram::Action::Open(table)) = action {
                            open_structure = Some(table);
                        }
                        None
                    }
                    (Content::Table(table), Some(db)) => {
                        let db = table.rows_db(db);
                        let editable = editable && !table.is_view();
                        let view = ui
                            .push_id(("tab", id), |ui| {
                                table::show(ui, table, &db, copied, busy, editable)
                            })
                            .inner;
                        self.below = view.regions;
                        menu = view.menu;
                        open_text = view.open_text;
                        view.command
                    }
                    (Content::Table(_), None) => {
                        table::busy(ui, "As linhas voltam quando o banco terminar de gravar.");
                        None
                    }
                    (Content::Query(query), _) => {
                        let running = running.filter(|(tab, _)| *tab == id).map(|(_, time)| time);
                        let view = ui
                            .push_id(("tab", id), |ui| {
                                query::show(ui, query, catalog, copied, can, running)
                            })
                            .inner;
                        open_text = view.open_text;
                        self.below = view.regions;
                        together = view.together;
                        view.command
                    }
                }
            }
        };
        drop(db);
        if let Some(together) = together {
            self.settings.together = together;
        }
        if let Some(table) = open_structure {
            if let Some(session) = &mut self.session {
                session.open_structure(&table);
            }
        }
        if let Some(at) = menu {
            self.context.open(&ctx, at);
        }
        if let Some(at) = open_text {
            self.open_text(&ctx, at);
        }
        if let Some(command) = command {
            self.run(&ctx, command);
        }
    }

    pub(super) fn show_context(&mut self, ui: &Ui) {
        let mut state = std::mem::take(&mut self.context);
        let groups: Vec<Vec<Entry>> = (CELL_MENU.iter())
            .map(|group| group.iter().map(|&command| self.entry(command)).collect())
            .collect();
        let action = menu::context(ui, &mut state, "Menu da célula", &groups);
        self.context = state;
        let ctx = ui.ctx().clone();
        if let Some(menu::Action::Command(command)) = action {
            self.run(&ctx, command);
        }
        self.show_table_menu(ui, &ctx);
    }

    /// The menu of a table in the list of objects.
    fn show_table_menu(&mut self, ui: &Ui, ctx: &Context) {
        let mut state = std::mem::take(&mut self.table_menu);
        let has_db = (self.session.as_ref()).is_some_and(|session| session.db.is_some());
        let free = has_db && !self.busy();
        let of = &self.table_menu_of;
        let is_view = (self.session.as_ref()).is_some_and(|session| session.is_view(of));
        let mut groups = vec![vec![Entry {
            action: menu::Action::Rows,
            label: "Abrir linhas".to_string(),
            shortcut: String::new(),
            enabled: has_db,
            on: false,
        }]];
        let commands = if is_view { VIEW_MENU } else { TABLE_MENU };
        let name = |command: Command| match command {
            Command::Structure if is_view => table::VIEW_SQL,
            Command::DropTable if is_view => DROP_VIEW,
            command => command.name(),
        };
        groups.extend(commands.iter().map(|group| {
            let entries = group.iter().map(|&command| Entry {
                action: menu::Action::OnTable(command),
                label: name(command).to_string(),
                shortcut: String::new(),
                enabled: has_db && (free || command != Command::DropTable),
                on: false,
            });
            entries.collect()
        }));
        let label = if is_view {
            "Menu da view"
        } else {
            "Menu da tabela"
        };
        let action = menu::context(ui, &mut state, label, &groups);
        self.table_menu = state;
        let table = self.table_menu_of.clone();
        match action {
            Some(menu::Action::OnTable(command)) => self.run_on_table(ctx, command, &table),
            Some(menu::Action::Rows) => {
                if let Some(session) = &mut self.session {
                    session.open_table(&table);
                }
            }
            _ => {}
        }
    }

    pub(super) fn show_start(&mut self, ui: &mut Ui) {
        let enabled = !self.busy();
        let home = self.home.clone();
        let recent = &self.settings.recent;
        let action = start::show(ui, &mut self.start, recent, home.as_deref(), enabled);
        let ctx = ui.ctx().clone();
        match action {
            Some(start::Action::Command(command)) => self.run(&ctx, command),
            Some(start::Action::Open(path)) => self.open(&ctx, &path),
            Some(start::Action::Forget(path)) => self.settings.forget(&path),
            None => {}
        }
    }

    pub(super) fn show_dialog(&mut self, ui: &Ui) {
        let ctx = ui.ctx().clone();
        if self.dialog.is_none() {
            if let Some(next) = self.next_dialogs.pop_front() {
                self.ask(&ctx, next);
            }
        }
        let fresh = std::mem::take(&mut self.dialog_fresh);
        let Some(dialog) = self.dialog.take() else {
            return;
        };
        match dialog {
            Dialog::Shortcuts => {
                if dialogs::shortcuts(ui, fresh) {
                    self.close_dialog(&ctx);
                } else {
                    self.dialog = Some(Dialog::Shortcuts);
                }
            }
            Dialog::Text {
                tab,
                cell,
                generation,
                mut text,
            } => {
                let choice = dialogs::cell_text(ui, &mut text, fresh);
                let done = choice.is_some_and(|choice| {
                    self.text_chosen(&ctx, tab, cell, generation, &mut text, choice)
                });
                if done {
                    self.close_dialog(&ctx);
                } else {
                    self.dialog = Some(Dialog::Text {
                        tab,
                        cell,
                        generation,
                        text,
                    });
                }
            }
            Dialog::UnsavedQuery { tab, name } => {
                let what = format!("A consulta {name} mudou desde que foi salva.");
                match dialogs::unsaved(ui, &what, "Salvar", fresh) {
                    None => self.dialog = Some(Dialog::UnsavedQuery { tab, name }),
                    Some(choice) => {
                        self.close_dialog(&ctx);
                        if choice == Choice::Save {
                            self.keep_query(tab, &name);
                        }
                        if choice != Choice::Cancel {
                            self.proceed(&ctx, Then::CloseTab(tab));
                        }
                    }
                }
            }
            Dialog::Name {
                tab,
                renaming,
                mut name,
                mut error,
            } => {
                let title = match &renaming {
                    Some(_) => "Novo nome da consulta",
                    None => "Nome da consulta",
                };
                let before = name.clone();
                let answer = dialogs::name(ui, title, "Salvar", &mut name, error.as_deref(), fresh);
                if name != before {
                    error = None;
                }
                match answer {
                    Some(None) => self.close_dialog(&ctx),
                    Some(Some(chosen)) => match self.named(tab, renaming.as_deref(), &chosen) {
                        Ok(()) => self.close_dialog(&ctx),
                        Err(text) => {
                            self.dialog = Some(Dialog::Name {
                                tab,
                                renaming,
                                name,
                                error: Some(text),
                            });
                        }
                    },
                    None => {
                        self.dialog = Some(Dialog::Name {
                            tab,
                            renaming,
                            name,
                            error,
                        });
                    }
                }
            }
            Dialog::DeleteQuery { name } => {
                let what = format!(
                    "A consulta {name} sai da lista. Uma aba aberta com ela fica como está."
                );
                match dialogs::confirm(ui, "Excluir a consulta salva?", &what, "Excluir", fresh) {
                    None => self.dialog = Some(Dialog::DeleteQuery { name }),
                    Some(yes) => {
                        self.close_dialog(&ctx);
                        if yes {
                            self.forget_query(&name);
                        }
                    }
                }
            }
            Dialog::CreateView {
                sql,
                mut name,
                mut error,
            } => {
                let before = name.clone();
                let title = "Nome da view";
                let answer =
                    dialogs::name(ui, title, "Criar view", &mut name, error.as_deref(), fresh);
                if name != before {
                    error = None;
                }
                match answer {
                    Some(None) => self.close_dialog(&ctx),
                    Some(Some(chosen)) => match self.create_view(&ctx, &sql, &chosen) {
                        Ok(()) => self.close_dialog(&ctx),
                        Err(text) => {
                            let error = Some(text);
                            self.dialog = Some(Dialog::CreateView { sql, name, error });
                        }
                    },
                    None => self.dialog = Some(Dialog::CreateView { sql, name, error }),
                }
            }
            Dialog::DropTable { name } => {
                let Some(table) = self.to_drop(&name) else {
                    return self.close_dialog(&ctx);
                };
                match dialogs::drop_table(ui, &table, fresh) {
                    None => self.dialog = Some(Dialog::DropTable { name }),
                    Some(yes) => {
                        self.close_dialog(&ctx);
                        if yes {
                            let change = Change {
                                tab: None,
                                statements: vec![table.sql],
                                told: match table.is_view {
                                    true => format!("View {name} excluída."),
                                    false => format!("Tabela {name} excluída."),
                                },
                                before: Some(name),
                                after: None,
                                then: None,
                            };
                            self.define(&ctx, change);
                        }
                    }
                }
            }
            Dialog::Import(mut state) => {
                let db = self.session.as_ref().and_then(|session| session.db.clone());
                match import::show(ui, &mut state, db.as_deref(), fresh) {
                    None => self.dialog = Some(Dialog::Import(state)),
                    Some(answer) => {
                        drop(db);
                        self.close_dialog(&ctx);
                        if answer == import::Answer::Import {
                            self.import(&ctx, state);
                        }
                    }
                }
            }
            Dialog::Script(mut state) => {
                let can = (self.session.as_ref()).is_some_and(|session| session.db.is_some());
                match script::show(ui, &mut state, can, fresh) {
                    None => self.dialog = Some(Dialog::Script(state)),
                    Some(answer) => {
                        self.close_dialog(&ctx);
                        match answer {
                            script::Answer::Run => self.run_file(&ctx, state),
                            script::Answer::Edit => self.edit_file(&state),
                            script::Answer::Close => {}
                        }
                    }
                }
            }
            Dialog::Export(mut state) => match export::show(ui, &mut state, fresh) {
                None => self.dialog = Some(Dialog::Export(state)),
                Some(answer) => {
                    self.close_dialog(&ctx);
                    if answer == export::Answer::Choose {
                        self.choose_export(&ctx, &state);
                    }
                }
            },
            Dialog::Replace(transfer) => {
                let path = match &*transfer {
                    Transfer::Export(_, path) | Transfer::Copy(path) => path.clone(),
                    Transfer::Check => return self.close_dialog(&ctx),
                };
                let title = format!("Substituir {}?", files::name(&path));
                let what = format!(
                    "Já existe um arquivo com este nome em {}.",
                    files::folder(&path, self.home.as_deref())
                );
                match dialogs::confirm(ui, &title, &what, "Substituir", fresh) {
                    None => self.dialog = Some(Dialog::Replace(transfer)),
                    Some(yes) => {
                        self.close_dialog(&ctx);
                        if yes {
                            self.transfer(&ctx, *transfer);
                        }
                    }
                }
            }
            Dialog::Check(mut state) => match check::show(ui, &mut state, fresh) {
                None => self.dialog = Some(Dialog::Check(state)),
                Some(answer) => {
                    self.close_dialog(&ctx);
                    if let check::Answer::Go(at) = answer {
                        // Where the problem is gets the keyboard.
                        self.restore = None;
                        self.go_to_problem(&state, at);
                    }
                }
            },
            Dialog::History(mut state) => {
                let path = self.session.as_ref().map(|session| session.path.clone());
                let Some(path) = path else {
                    return self.close_dialog(&ctx);
                };
                let runs = self.library.runs(&path);
                match history::show(ui, &mut state, runs, library::now(), fresh) {
                    None => self.dialog = Some(Dialog::History(state)),
                    Some(history::Answer::Close) => self.close_dialog(&ctx),
                    Some(history::Answer::Use(sql)) => {
                        self.close_dialog(&ctx);
                        self.use_again(&sql);
                    }
                    Some(history::Answer::Clear) => {
                        self.dialog = Some(Dialog::ClearHistory(state));
                        self.dialog_fresh = true;
                        ctx.request_repaint();
                    }
                }
            }
            Dialog::ClearHistory(state) => {
                let path = self.session.as_ref().map(|session| session.path.clone());
                let Some(path) = path else {
                    return self.close_dialog(&ctx);
                };
                let runs = self.library.runs(&path).len();
                let what = format!(
                    "O histórico deste banco tem {}. As consultas salvas não mudam.",
                    count(runs, "execução", "execuções")
                );
                match dialogs::confirm(ui, "Limpar o histórico?", &what, "Limpar", fresh) {
                    None => self.dialog = Some(Dialog::ClearHistory(state)),
                    Some(yes) => {
                        if yes {
                            self.library.forget_runs(&path);
                        }
                        self.dialog = Some(Dialog::History(state));
                        self.dialog_fresh = true;
                        ctx.request_repaint();
                    }
                }
            }
            Dialog::Unsaved { tabs, then } => {
                let what = self.describe_unsaved(&tabs);
                match dialogs::unsaved(ui, &what, "Gravar", fresh) {
                    None => self.dialog = Some(Dialog::Unsaved { tabs, then }),
                    Some(choice) => {
                        self.close_dialog(&ctx);
                        match choice {
                            Choice::Save => self.save(&ctx, tabs, Some(then)),
                            Choice::Cancel => {}
                            Choice::Discard => {
                                // Opening another database can still fail, so
                                // the changes go only with the database.
                                if matches!(then, Then::CloseTab(_) | Then::Quit) {
                                    self.discard(&tabs);
                                }
                                self.proceed(&ctx, then);
                            }
                        }
                    }
                }
            }
        }
    }

    fn describe_unsaved(&self, tabs: &[u64]) -> String {
        let Some(session) = &self.session else {
            return String::new();
        };
        let (mut tables, mut others) = (Vec::new(), Vec::new());
        for tab in session.tabs.iter().filter(|tab| tabs.contains(&tab.id)) {
            match &tab.content {
                Content::Table(table) => {
                    let changes = count(table.change_count(), "alteração", "alterações");
                    tables.push(format!("{} ({changes})", table.name));
                }
                Content::Structure(structure) => others.push(match structure.table() {
                    Some(table) => {
                        let changes = count(structure.change_count(), "mudança", "mudanças");
                        format!("na estrutura de {table} ({changes})")
                    }
                    None => "em uma tabela que não foi criada".to_string(),
                }),
                Content::Query(_) | Content::Diagram(_) => {}
            }
        }
        let tables = match tables.as_slice() {
            [] => None,
            [one] => Some(format!("na tabela {one}")),
            many => Some(format!("nas tabelas {}", many.join(", "))),
        };
        let parts: Vec<String> = tables.into_iter().chain(others).collect();
        let text = parts.join(", ");
        let mut letters = text.chars();
        match letters.next() {
            Some(first) => format!("{}{}.", first.to_uppercase(), letters.as_str()),
            None => String::new(),
        }
    }

    /// What a table takes with it when it is dropped.
    fn to_drop(&self, name: &str) -> Option<dialogs::Drop> {
        let session = self.session.as_ref()?;
        let made_of_it: Vec<&str> = (session.views.iter())
            .filter(|view| view.of.iter().any(|one| one == name))
            .map(|view| view.name.as_str())
            .collect();
        let views = match made_of_it.as_slice() {
            [] => None,
            [one] => Some(format!(
                "Não dá para excluir: a view {one} é feita dela. Exclua antes essa view."
            )),
            many => Some(format!(
                "Não dá para excluir: as views {} são feitas dela. Exclua antes essas views.",
                many.join(", ")
            )),
        };
        if session.is_view(name) {
            return Some(dialogs::Drop {
                name: name.to_string(),
                is_view: true,
                what: "As linhas que ela mostra são de outra tabela e continuam lá.".to_string(),
                blocked: views,
                sql: format!("DROP VIEW {};", sql_name(name)),
            });
        }
        let info = session.tables.iter().find(|table| table.name == name)?;
        let indexes = session.indexes.iter().filter(|index| index.table == name);
        let rows = match info.rows {
            0 => "não tem linhas".to_string(),
            rows => format!("tem {}", count(rows, "linha", "linhas")),
        };
        let indexes = match indexes.count() {
            0 => String::new(),
            n => format!(" e {}", count(n, "índice", "índices")),
        };
        let uses = (session.db.as_ref()).map_or_else(Vec::new, |db| uses_of(db, name));
        let blocked = match uses.as_slice() {
            [] => views,
            [one] => Some(format!(
                "Não dá para excluir: {}.{} aponta para ela. Tire antes essa referência.",
                one.table, one.column
            )),
            many => {
                let names: Vec<String> = (many.iter())
                    .map(|one| format!("{}.{}", one.table, one.column))
                    .collect();
                Some(format!(
                    "Não dá para excluir: {} apontam para ela. Tire antes essas referências.",
                    names.join(", ")
                ))
            }
        };
        Some(dialogs::Drop {
            name: name.to_string(),
            is_view: false,
            what: format!("Ela {rows}{indexes}. Depois de excluída, não dá para desfazer."),
            blocked,
            sql: format!("DROP TABLE {};", sql_name(name)),
        })
    }

    pub(super) fn update_title(&mut self, ctx: &Context) {
        let title = match &self.session {
            Some(session) => format!("{} - FerrousDB", files::name(&session.path)),
            None => "FerrousDB".to_string(),
        };
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }
}
