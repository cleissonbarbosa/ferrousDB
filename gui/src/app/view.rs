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
    engine, files,
    format::{count, fraction, signed, thousands},
    grid::{CellPos, RowSource as _},
    library,
    pending::ValueKind,
    schema::uses_of,
    settings::{LanguageChoice, ThemeChoice},
    theme::Tokens,
};

/// Reading the rows is told in the status after this long.
const SLOW: Duration = Duration::from_millis(700);

/// Cells summed at most, to be told in the status.
const SUMMED: usize = 20_000;

fn drop_view() -> &'static str {
    tr!("Excluir view…", "Delete view…")
}

/// The cell the cursor is on, or what is selected.
fn where_it_is(table: &TableTab, db: &FerrousDB) -> String {
    let overlay = table.overlay(db);
    let area = table.grid.selection();
    if area.bottom >= overlay.row_count() || area.right >= overlay.columns().len() {
        return String::new();
    }
    if area.cells() == 1 {
        let row = thousands(overlay.row_number(area.top) + 1);
        let column = &overlay.columns()[area.left].name;
        return tr!(
            format!("linha {row}, coluna {column}"),
            format!("row {row}, column {column}")
        );
    }
    let cells = count(area.cells(), tr!("célula", "cell"), tr!("células", "cells"));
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
    tr!(
        format!("{cells}, soma {sum}"),
        format!("{cells}, sum {sum}")
    )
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
                Command::LanguageSystem => self.settings.language == LanguageChoice::System,
                Command::LanguagePortuguese => self.settings.language == LanguageChoice::Portuguese,
                Command::LanguageEnglish => self.settings.language == LanguageChoice::English,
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
                Command::InsertRow => return tr!("Nova coluna", "New column").to_string(),
                Command::DeleteRow => {
                    let dropped = structure.selected_is_dropped();
                    return structure::delete_label(dropped).to_string();
                }
                Command::Save if is_new => return tr!("Criar tabela", "Create table").to_string(),
                Command::Save => return tr!("Aplicar mudanças", "Apply changes").to_string(),
                Command::Discard => {
                    return tr!("Descartar mudanças", "Discard changes").to_string();
                }
                Command::Structure => return tr!("Linhas da tabela", "Table rows").to_string(),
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
            Command::OpenText if is_blob => {
                tr!("Abrir os bytes da célula…", "Open cell bytes…").to_string()
            }
            Command::Structure if is_view => table::view_sql().to_string(),
            Command::DropTable if is_view => drop_view().to_string(),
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
                // The stripe is the left edge of the band, outside the margin
                // the text keeps: inside it, it covered the first letter.
                let band = rect.expand2(vec2(14.0, 7.0));
                let mut painter = ui.painter().clone();
                painter.set_clip_rect(band);
                painter.rect_filled(
                    egui::Rect::from_min_size(band.min, vec2(3.0, band.height())),
                    0.0,
                    stripe,
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    close = widgets::icon_button_borderless(
                        ui,
                        t,
                        widgets::Icon::Close,
                        tr!("Dispensar", "Dismiss"),
                        tr!("Dispensar", "Dismiss"),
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
                    let name = files::name(path);
                    let what = tr!(format!("Abrindo {name}"), format!("Opening {name}"));
                    Some((what, job.elapsed()))
                }
                Some(Work::Save { tabs, job, .. }) => {
                    let changes = tabs.iter().map(|(_, count)| count).sum();
                    let what = tr!(
                        format!("Gravando {}", count(changes, "alteração", "alterações")),
                        format!("Saving {}", count(changes, "change", "changes"))
                    );
                    Some((what, job.elapsed()))
                }
                Some(Work::Run { job, .. }) => {
                    Some((tr!("Executando", "Running").to_string(), job.elapsed()))
                }
                Some(Work::Define { job, .. }) => {
                    let what = tr!("Mudando a estrutura", "Changing the structure");
                    Some((what.to_string(), job.elapsed()))
                }
                // These are told only when they take long.
                Some(Work::Arrange { job, .. }) if job.elapsed() > SLOW => {
                    let what = tr!("Organizando as linhas", "Arranging the rows");
                    Some((what.to_string(), job.elapsed()))
                }
                Some(Work::Find { job, .. }) if job.elapsed() > SLOW => {
                    Some((tr!("Buscando", "Searching").to_string(), job.elapsed()))
                }
                Some(Work::Transfer { what, job }) if job.elapsed() > SLOW => {
                    Some((what.clone(), job.elapsed()))
                }
                Some(Work::Import { job, .. }) => {
                    Some((tr!("Importando", "Importing").to_string(), job.elapsed()))
                }
                Some(Work::RunFile { state, job }) => {
                    let name = files::name(&state.path);
                    let what = tr!(format!("Executando {name}"), format!("Running {name}"));
                    Some((what, job.elapsed()))
                }
                Some(Work::Arrange { .. } | Work::Find { .. } | Work::Transfer { .. }) => None,
                None => None,
            };
            if let Some((what, time)) = working {
                let seconds = time.as_secs();
                let mut text = tr!(
                    format!("{what} há {seconds} s"),
                    format!("{what} for {seconds} s")
                );
                if self.quit_when_done {
                    text += tr!(
                        ". A janela fecha quando terminar.",
                        ". The window closes when it is done."
                    );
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
                            let rows = count(rows, tr!("linha", "row"), tr!("linhas", "rows"));
                            ui.weak(match table.filtered() {
                                Some(shown) => {
                                    let shown = thousands(shown);
                                    tr!(format!("{shown} de {rows}"), format!("{shown} of {rows}"))
                                }
                                None => rows,
                            });
                            if let Some(db) = &session.db {
                                ui.weak(where_it_is(table, &table.rows_db(db)));
                            }
                        }
                    }
                    Some(Content::Query(query)) => {
                        if let Some(place) = query.place {
                            let (line, column) = (place.line, place.column);
                            ui.weak(tr!(
                                format!("linha {line}, coluna {column}"),
                                format!("line {line}, column {column}")
                            ));
                        }
                    }
                    Some(Content::Structure(structure)) => {
                        let draft = &structure.draft;
                        let (one, many) = tr!(("coluna", "colunas"), ("column", "columns"));
                        ui.weak(count(draft.kept().count(), one, many));
                        let is_kept = |index: &&crate::schema::IndexDraft| {
                            !index.dropped && draft.has_column(index)
                        };
                        let indexes = draft.indexes.iter().filter(is_kept).count();
                        if indexes > 0 {
                            let (one, many) = tr!(("índice", "índices"), ("index", "indexes"));
                            ui.weak(count(indexes, one, many));
                        }
                        if structure.base.is_some() {
                            let (one, many) = tr!(("linha", "linhas"), ("row", "rows"));
                            ui.weak(count(structure.rows, one, many));
                        }
                    }
                    Some(Content::Diagram(diagram)) => {
                        let (one, many) = tr!(("tabela", "tabelas"), ("table", "tables"));
                        ui.weak(count(diagram.table_count(), one, many));
                    }
                    None => {}
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                // Quick one-click Sun/Moon theme toggle icon button.
                let is_dark = ui.visuals().dark_mode;
                let (icon, tip) = if is_dark {
                    let tip = tr!("Alternar para tema claro", "Switch to light theme");
                    (widgets::Icon::Moon, tip)
                } else {
                    let tip = tr!("Alternar para tema escuro", "Switch to dark theme");
                    (widgets::Icon::Sun, tip)
                };
                if widgets::icon_button_borderless(
                    ui,
                    t,
                    icon,
                    tr!("Alternar tema", "Switch theme"),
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
                    let told = tr!(
                        format!("A view {name} não pode ser lida. {reason}"),
                        format!("The view {name} cannot be read. {reason}")
                    );
                    self.tell(&told, true);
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
                let text = tr!(
                    "Escolha uma tabela na lista, ou abra uma consulta com Ctrl+T.",
                    "Choose a table in the list, or open a query with Ctrl+T."
                );
                widgets::message(ui, t, text);
                None
            }
            None => {
                let room = ui.available_height() / 2.0 - 50.0;
                ui.vertical_centered(|ui| {
                    ui.add_space(room.max(0.0));
                    let text = tr!(
                        "Este banco ainda não tem tabelas.",
                        "This database has no tables yet."
                    );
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
                        table::busy(
                            ui,
                            tr!(
                                "A estrutura volta quando o banco terminar de gravar.",
                                "The structure comes back when the database is done saving."
                            ),
                        );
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
                        table::busy(
                            ui,
                            tr!(
                                "As linhas voltam quando o banco terminar de gravar.",
                                "The rows come back when the database is done saving."
                            ),
                        );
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
        let name = tr!("Menu da célula", "Cell menu");
        let action = menu::context(ui, &mut state, name, &groups);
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
            label: tr!("Abrir linhas", "Open rows").to_string(),
            shortcut: String::new(),
            enabled: has_db,
            on: false,
        }]];
        let commands = if is_view { VIEW_MENU } else { TABLE_MENU };
        let name = |command: Command| match command {
            Command::Structure if is_view => table::view_sql(),
            Command::DropTable if is_view => drop_view(),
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
            tr!("Menu da view", "View menu")
        } else {
            tr!("Menu da tabela", "Table menu")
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
            Dialog::Key {
                path,
                mut key,
                mut error,
            } => {
                let before = key.len();
                let name = files::name(&path);
                let answer = dialogs::key(ui, &name, &mut key, error.as_deref(), fresh);
                if key.len() != before {
                    error = None;
                }
                match answer {
                    Some(false) => self.close_dialog(&ctx),
                    Some(true) => match engine::parse_key(&key) {
                        Ok(bytes) => {
                            self.close_dialog(&ctx);
                            self.begin_open_encrypted(&ctx, path, bytes);
                        }
                        Err(text) => {
                            let error = Some(text);
                            self.dialog = Some(Dialog::Key { path, key, error });
                        }
                    },
                    None => self.dialog = Some(Dialog::Key { path, key, error }),
                }
            }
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
                let what = tr!(
                    format!("A consulta {name} mudou desde que foi salva."),
                    format!("The query {name} changed since it was saved.")
                );
                match dialogs::unsaved(ui, &what, tr!("Salvar", "Save"), fresh) {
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
                    Some(_) => tr!("Novo nome da consulta", "New query name"),
                    None => tr!("Nome da consulta", "Query name"),
                };
                let before = name.clone();
                let save = tr!("Salvar", "Save");
                let answer = dialogs::name(ui, title, save, &mut name, error.as_deref(), fresh);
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
                let what = tr!(
                    format!(
                        "A consulta {name} sai da lista. Uma aba aberta com ela fica como está."
                    ),
                    format!("The query {name} leaves the list. A tab open with it stays as it is.")
                );
                let (title, yes) = tr!(
                    ("Excluir a consulta salva?", "Excluir"),
                    ("Delete the saved query?", "Delete")
                );
                match dialogs::confirm(ui, title, &what, yes, fresh) {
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
                let (title, yes) =
                    tr!(("Nome da view", "Criar view"), ("View name", "Create view"));
                let answer = dialogs::name(ui, title, yes, &mut name, error.as_deref(), fresh);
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
                                    true => tr!(
                                        format!("View {name} excluída."),
                                        format!("View {name} deleted.")
                                    ),
                                    false => tr!(
                                        format!("Tabela {name} excluída."),
                                        format!("Table {name} deleted.")
                                    ),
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
                let name = files::name(&path);
                let folder = files::folder(&path, self.home.as_deref());
                let (title, what) = tr!(
                    (
                        format!("Substituir {name}?"),
                        format!("Já existe um arquivo com este nome em {folder}.")
                    ),
                    (
                        format!("Replace {name}?"),
                        format!("A file with this name already exists in {folder}.")
                    )
                );
                let yes = tr!("Substituir", "Replace");
                match dialogs::confirm(ui, &title, &what, yes, fresh) {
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
                let what = tr!(
                    format!(
                        "O histórico deste banco tem {}. As consultas salvas não mudam.",
                        count(runs, "execução", "execuções")
                    ),
                    format!(
                        "The history of this database has {}. Saved queries do not change.",
                        count(runs, "run", "runs")
                    )
                );
                let (title, yes) = tr!(
                    ("Limpar o histórico?", "Limpar"),
                    ("Clear the history?", "Clear")
                );
                match dialogs::confirm(ui, title, &what, yes, fresh) {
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
                match dialogs::unsaved(ui, &what, tr!("Gravar", "Save"), fresh) {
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
                    let (one, many) = tr!(("alteração", "alterações"), ("change", "changes"));
                    let changes = count(table.change_count(), one, many);
                    tables.push(format!("{} ({changes})", table.name));
                }
                Content::Structure(structure) => others.push(match structure.table() {
                    Some(table) => {
                        let (one, many) = tr!(("mudança", "mudanças"), ("change", "changes"));
                        let changes = count(structure.change_count(), one, many);
                        tr!(
                            format!("na estrutura de {table} ({changes})"),
                            format!("in the structure of {table} ({changes})")
                        )
                    }
                    None => tr!(
                        "em uma tabela que não foi criada",
                        "in a table that was not created yet"
                    )
                    .to_string(),
                }),
                Content::Query(_) | Content::Diagram(_) => {}
            }
        }
        let tables = match tables.as_slice() {
            [] => None,
            [one] => Some(tr!(
                format!("na tabela {one}"),
                format!("in the table {one}")
            )),
            many => {
                let many = many.join(", ");
                Some(tr!(
                    format!("nas tabelas {many}"),
                    format!("in the tables {many}")
                ))
            }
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
            [one] => Some(tr!(
                format!("Não dá para excluir: a view {one} é feita dela. Exclua antes essa view."),
                format!(
                    "It cannot be deleted: the view {one} is made from it. Delete that view first."
                )
            )),
            many => {
                let many = many.join(", ");
                Some(tr!(
                    format!(
                        "Não dá para excluir: as views {many} são feitas dela. Exclua antes essas views."
                    ),
                    format!(
                        "It cannot be deleted: the views {many} are made from it. Delete those views first."
                    )
                ))
            }
        };
        if session.is_view(name) {
            return Some(dialogs::Drop {
                name: name.to_string(),
                is_view: true,
                what: tr!(
                    "As linhas que ela mostra são de outra tabela e continuam lá.",
                    "The rows it shows are from another table and stay there."
                )
                .to_string(),
                blocked: views,
                sql: format!("DROP VIEW {};", sql_name(name)),
            });
        }
        let info = session.tables.iter().find(|table| table.name == name)?;
        let indexes = session.indexes.iter().filter(|index| index.table == name);
        let rows = match info.rows {
            0 => tr!("não tem linhas", "has no rows").to_string(),
            rows => tr!(
                format!("tem {}", count(rows, "linha", "linhas")),
                format!("has {}", count(rows, "row", "rows"))
            ),
        };
        let indexes = match indexes.count() {
            0 => String::new(),
            n => tr!(
                format!(" e {}", count(n, "índice", "índices")),
                format!(" and {}", count(n, "index", "indexes"))
            ),
        };
        let uses = (session.db.as_ref()).map_or_else(Vec::new, |db| uses_of(db, name));
        let blocked = match uses.as_slice() {
            [] => views,
            [one] => {
                let (table, column) = (&one.table, &one.column);
                Some(tr!(
                    format!(
                        "Não dá para excluir: {table}.{column} aponta para ela. Tire antes essa referência."
                    ),
                    format!(
                        "It cannot be deleted: {table}.{column} points to it. Remove that reference first."
                    )
                ))
            }
            many => {
                let names: Vec<String> = (many.iter())
                    .map(|one| format!("{}.{}", one.table, one.column))
                    .collect();
                let names = names.join(", ");
                Some(tr!(
                    format!(
                        "Não dá para excluir: {names} apontam para ela. Tire antes essas referências."
                    ),
                    format!(
                        "It cannot be deleted: {names} point to it. Remove those references first."
                    )
                ))
            }
        };
        Some(dialogs::Drop {
            name: name.to_string(),
            is_view: false,
            what: tr!(
                format!("Ela {rows}{indexes}. Depois de excluída, não dá para desfazer."),
                format!("It {rows}{indexes}. Once it is deleted, this cannot be undone.")
            ),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with, Language};

    fn app() -> App {
        let mut db = FerrousDB::in_memory();
        for statement in [
            "CREATE TABLE a (id INTEGER PRIMARY KEY)",
            "CREATE TABLE b (id INTEGER PRIMARY KEY, a INTEGER REFERENCES a (id))",
            "CREATE INDEX b_a ON b (a)",
            "CREATE VIEW v AS SELECT id FROM b",
            "INSERT INTO a VALUES (1), (2)",
            "INSERT INTO b VALUES (1, 1)",
        ] {
            db.execute(statement).unwrap();
        }
        let mut app = App::new(None);
        app.show_database(Path::new("/dados/teste.ferrous"), db);
        app
    }

    #[test]
    fn what_a_drop_takes_is_told_in_each_language() {
        let app = app();
        let told = |name| {
            let drop = app.to_drop(name).unwrap();
            (drop.what, drop.blocked.unwrap_or_default())
        };
        let all = || [told("a"), told("b"), told("v")];
        let english = with(Language::English, all);
        let portuguese = all();
        assert_eq!(
            portuguese[0],
            (
                "Ela tem 2 linhas. Depois de excluída, não dá para desfazer.".to_string(),
                "Não dá para excluir: b.a aponta para ela. Tire antes essa referência.".to_string()
            )
        );
        assert_eq!(
            english[0],
            (
                "It has 2 rows. Once it is deleted, this cannot be undone.".to_string(),
                "It cannot be deleted: b.a points to it. Remove that reference first.".to_string()
            )
        );
        assert_eq!(
            english[1],
            (
                "It has 1 row and 1 index. Once it is deleted, this cannot be undone.".to_string(),
                "It cannot be deleted: the view v is made from it. Delete that view first."
                    .to_string()
            )
        );
        assert_eq!(
            english[2].0,
            "The rows it shows are from another table and stay there."
        );
    }

    #[test]
    fn what_was_not_written_is_told_in_each_language() {
        let mut app = app();
        let session = app.session.as_mut().unwrap();
        session.open_table("b");
        let (table, db) = session.active_table().unwrap();
        table.toggle_delete(&db, 0, 0);
        table.changes(&db);
        let tabs = session.changed_tabs();
        assert_eq!(app.describe_unsaved(&tabs), "Na tabela b (1 alteração).");
        let english = with(Language::English, || app.describe_unsaved(&tabs));
        assert_eq!(english, "In the table b (1 change).");
    }
}
