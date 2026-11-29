//! The window: menus, the list of tables, tabs and what each tab shows.

use std::time::Duration;

use egui::{
    pos2, vec2, Align, Align2, Button, CornerRadius, Frame, Id, Layout, Margin, Panel, Rect,
    RichText, Sense, Stroke, ThemePreference, Ui, WidgetInfo,
};

use crate::{
    editor::{
        self,
        complete::{Catalog, Suggestion},
        CursorPlace, EditorState,
    },
    format::{count, thousands},
    grid::{self, CellPos, GridEvent, GridState, RowSource},
    pending::{ChangeKind, Overlay, Pending},
    sample::SampleTable,
    theme::{self, Tokens},
};

const SAMPLE_SQL: &str = "SELECT cidade, COUNT(*) AS clientes\nFROM clientes\nWHERE ativo = true AND cidade IS NOT NULL\nGROUP BY cidade\nORDER BY cidade";

struct TableTab {
    table: SampleTable,
    grid: GridState,
    pending: Pending,
    /// Why the last edit was not accepted.
    error: Option<String>,
}

impl TableTab {
    fn new(table: SampleTable) -> Self {
        TableTab {
            table,
            grid: GridState::default(),
            pending: Pending::default(),
            error: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Table(usize),
    Query,
}

pub struct App {
    tables: Vec<TableTab>,
    tab: Tab,
    editor: EditorState,
    place: Option<CursorPlace>,
    catalog: Catalog,
    /// Time the last frame took to build, shown while this is a prototype.
    frame_time: Option<Duration>,
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    pub fn new() -> Self {
        let tables = vec![
            TableTab::new(SampleTable::customers(100_000)),
            TableTab::new(SampleTable::readings(1_000_000)),
        ];
        let catalog = catalog(&tables);
        App {
            tables,
            tab: Tab::Table(0),
            editor: EditorState::with_text(SAMPLE_SQL),
            place: None,
            catalog,
            frame_time: None,
        }
    }

    pub fn open(&mut self, tab: Tab) {
        self.tab = tab;
    }

    pub fn grid_mut(&mut self, table: usize) -> &mut GridState {
        &mut self.tables[table].grid
    }

    pub fn editor(&self) -> &EditorState {
        &self.editor
    }

    pub fn editor_mut(&mut self) -> &mut EditorState {
        &mut self.editor
    }

    /// The SQL of the changes waiting in a table.
    pub fn pending_sql(&self, table: usize) -> Vec<String> {
        let tab = &self.tables[table];
        let changes = tab.pending.changes(tab.table.name, 0, &tab.table);
        changes.into_iter().map(|change| change.sql).collect()
    }

    pub fn error(&self, table: usize) -> Option<&str> {
        self.tables[table].error.as_deref()
    }

    pub fn ui(&mut self, ui: &mut Ui) {
        let t = Tokens::of(ui);
        let chrome = Frame::NONE.fill(t.chrome);
        Panel::top("menu")
            .exact_size(34.0)
            .frame(chrome.inner_margin(Margin::symmetric(8, 2)))
            .show(ui, |ui| self.menu(ui));
        Panel::bottom("status")
            .exact_size(30.0)
            .frame(chrome.inner_margin(Margin::symmetric(12, 0)))
            .show(ui, |ui| self.status(ui));
        Panel::left("objects")
            .default_size(236.0)
            .size_range(160.0..=420.0)
            .frame(chrome)
            .show(ui, |ui| self.objects(ui));
        egui::CentralPanel::no_frame()
            .frame(Frame::NONE.fill(t.surface))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                self.tabs(ui);
                match self.tab {
                    Tab::Table(index) => self.table(ui, index),
                    Tab::Query => self.query(ui),
                }
            });
    }

    fn menu(&mut self, ui: &mut Ui) {
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("Arquivo", |ui| {
                if ui.button("Sair").clicked() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            });
            ui.menu_button("Exibir", |ui| {
                let mut theme = ui.ctx().options(|options| options.theme_preference);
                for (choice, name) in [
                    (ThemePreference::System, "Tema do sistema"),
                    (ThemePreference::Light, "Tema claro"),
                    (ThemePreference::Dark, "Tema escuro"),
                ] {
                    if ui.radio_value(&mut theme, choice, name).clicked() {
                        ui.ctx().set_theme(theme);
                        ui.close();
                    }
                }
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(4.0);
                ui.weak("dados de amostra");
            });
        });
    }

    fn objects(&mut self, ui: &mut Ui) {
        ui.spacing_mut().item_spacing.y = 0.0;
        ui.add_space(8.0);
        let t = Tokens::of(ui);
        section(ui, t, "Tabelas", self.tables.len());
        for index in 0..self.tables.len() {
            let table = &self.tables[index].table;
            let rows = thousands(table.row_count());
            if object(ui, t, table.name, &rows, self.tab == Tab::Table(index)) {
                self.tab = Tab::Table(index);
            }
        }
        ui.add_space(12.0);
        section(ui, t, "Consultas", 1);
        if object(ui, t, "Consulta 1", "", self.tab == Tab::Query) {
            self.tab = Tab::Query;
        }
    }

    fn tabs(&mut self, ui: &mut Ui) {
        let t = Tokens::of(ui);
        let (strip, _) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::hover());
        ui.painter().rect_filled(strip, 0.0, t.chrome);
        let hairline = Stroke::new(1.0, t.line);
        let bottom = ui.painter().round_to_pixel_center(strip.bottom() - 1.0);
        ui.painter().hline(strip.x_range(), bottom, hairline);

        let mut names: Vec<(Tab, &str)> = (self.tables.iter().enumerate())
            .map(|(index, tab)| (Tab::Table(index), tab.table.name))
            .collect();
        names.push((Tab::Query, "Consulta 1"));
        let mut left = strip.left();
        let mut open = None;
        for (tab, name) in names {
            let on = tab == self.tab;
            let (font, color) = if on {
                (theme::strong(), t.ink)
            } else {
                (theme::body(), t.muted)
            };
            let galley = ui.painter().layout_no_wrap(name.to_string(), font, color);
            let width = galley.size().x + 32.0;
            let rect = Rect::from_min_size(pos2(left, strip.top()), vec2(width, strip.height()));
            let response = ui.interact(rect, Id::unique(("tab", name)), Sense::click());
            response.widget_info(|| {
                WidgetInfo::selected(egui::accesskit::Role::Tab, true, on, format!("Aba {name}"))
            });
            if on {
                ui.painter().rect_filled(rect, 0.0, t.surface);
            } else if response.hovered() {
                ui.painter()
                    .rect_filled(rect.shrink2(vec2(0.0, 1.0)), 0.0, t.selection);
            }
            let at = rect.center() - galley.size() / 2.0;
            ui.painter().galley(at, galley, color);
            let edge = ui.painter().round_to_pixel_center(rect.right() - 1.0);
            ui.painter().vline(edge, rect.y_range(), hairline);
            focus_ring(ui, t, &response, rect);
            if response.clicked() {
                open = Some(tab);
            }
            left += width;
        }
        if let Some(tab) = open {
            self.tab = tab;
        }
    }

    fn table(&mut self, ui: &mut Ui, index: usize) {
        let t = Tokens::of(ui);
        let tab = &mut self.tables[index];
        toolbar(ui, t, |ui| {
            if ui.button("Nova linha").clicked() {
                let row = tab.pending.insert(&tab.table);
                tab.grid.move_to(CellPos { row, column: 0 });
            }
            let overlay = Overlay {
                stored: &tab.table,
                pending: &tab.pending,
            };
            let row = tab.grid.cursor().row;
            let deleted =
                row < overlay.row_count() && overlay.row_state(row) == grid::RowState::Deleted;
            let label = if deleted {
                "Manter linha"
            } else {
                "Excluir linha"
            };
            if ui.button(label).clicked() {
                tab.pending.toggle_delete(&tab.table, row);
            }
        });

        let changes = tab.pending.changes(tab.table.name, 0, &tab.table);
        if !changes.is_empty() {
            let discard = review(ui, t, &changes);
            if discard {
                tab.pending.clear();
                tab.error = None;
            }
        }

        let overlay = Overlay {
            stored: &tab.table,
            pending: &tab.pending,
        };
        let events = grid::show(ui, tab.table.name, &mut tab.grid, &overlay);
        for event in events {
            match event {
                GridEvent::Edit { at, text } => {
                    let value = Some(text.clone());
                    match tab.pending.set(&tab.table, at.row, at.column, value) {
                        Ok(()) => tab.error = None,
                        Err(error) => {
                            tab.error = Some(error);
                            tab.grid.refuse_edit(at, text);
                        }
                    }
                }
                GridEvent::SetNull { at } => {
                    if let Err(error) = tab.pending.set(&tab.table, at.row, at.column, None) {
                        tab.error = Some(error);
                    }
                }
                GridEvent::ToggleDelete { row } => tab.pending.toggle_delete(&tab.table, row),
            }
            ui.ctx().request_repaint();
        }
        if !tab.grid.is_editing() {
            tab.error = None;
        }
    }

    fn query(&mut self, ui: &mut Ui) {
        let t = Tokens::of(ui);
        Panel::bottom("result")
            .resizable(true)
            .default_size(260.0)
            .min_size(80.0)
            .frame(Frame::NONE.fill(t.surface))
            .show(ui, |ui| {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new(
                            "Nenhuma consulta executada. A execução entra quando o motor for ligado, na fase 5.",
                        )
                        .color(t.muted),
                    );
                });
            });
        self.place = editor::show(ui, &mut self.editor, &self.catalog);
    }

    fn status(&mut self, ui: &mut Ui) {
        let t = Tokens::of(ui);
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 22.0;
            match self.tab {
                Tab::Table(index) => {
                    let tab = &self.tables[index];
                    let columns = tab.table.columns();
                    let CellPos { row, column } = tab.grid.cursor();
                    if let Some(error) = &tab.error {
                        ui.label(RichText::new(error).color(t.danger));
                    } else {
                        ui.weak(count(tab.table.row_count(), "linha", "linhas"));
                        let column = &columns[column.min(columns.len() - 1)].name;
                        ui.weak(format!("linha {}, coluna {column}", thousands(row + 1)));
                    }
                }
                Tab::Query => {
                    if let Some(CursorPlace { line, column }) = self.place {
                        ui.weak(format!("linha {line}, coluna {column}"));
                    }
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if let Some(time) = self.frame_time {
                    let milliseconds = format!("{:.1}", time.as_secs_f64() * 1e3);
                    ui.weak(format!("quadro em {} ms", milliseconds.replace('.', ",")));
                }
            });
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, frame: &mut eframe::Frame) {
        self.frame_time = frame.info().cpu_usage.map(Duration::from_secs_f32);
        App::ui(self, ui);
    }
}

fn catalog(tables: &[TableTab]) -> Catalog {
    let mut names = Vec::new();
    for tab in tables {
        names.push(Suggestion {
            text: tab.table.name.to_string(),
            note: "tabela".to_string(),
        });
        for column in tab.table.columns() {
            names.push(Suggestion {
                text: column.name.clone(),
                note: format!("{}, {}", tab.table.name, column.data_type),
            });
        }
    }
    Catalog { names }
}

fn section(ui: &mut Ui, t: &Tokens, name: &str, items: usize) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::hover());
    let text = |at, align, text: String| {
        ui.painter().text(at, align, text, theme::body(), t.muted);
    };
    text(
        rect.left_center() + vec2(12.0, 0.0),
        Align2::LEFT_CENTER,
        name.to_string(),
    );
    text(
        rect.right_center() - vec2(12.0, 0.0),
        Align2::RIGHT_CENTER,
        items.to_string(),
    );
}

/// One line of the list of objects. Returns whether it was chosen.
fn object(ui: &mut Ui, t: &Tokens, name: &str, note: &str, on: bool) -> bool {
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::click());
    response.widget_info(|| WidgetInfo::selected(egui::accesskit::Role::TreeItem, true, on, name));
    if on || response.hovered() {
        ui.painter().rect_filled(rect, 0.0, t.selection);
    }
    let font = if on { theme::strong() } else { theme::body() };
    ui.painter().text(
        rect.left_center() + vec2(22.0, 0.0),
        Align2::LEFT_CENTER,
        name,
        font,
        t.ink,
    );
    ui.painter().text(
        rect.right_center() - vec2(12.0, 0.0),
        Align2::RIGHT_CENTER,
        note,
        theme::body(),
        t.muted,
    );
    focus_ring(ui, t, &response, rect);
    response.clicked()
}

fn focus_ring(ui: &Ui, t: &Tokens, response: &egui::Response, rect: Rect) {
    if response.has_focus() {
        let stroke = Stroke::new(2.0, t.accent);
        ui.painter()
            .rect_stroke(rect, 0.0, stroke, egui::StrokeKind::Inside);
    }
}

fn toolbar(ui: &mut Ui, t: &Tokens, add: impl FnOnce(&mut Ui)) {
    Panel::top("toolbar")
        .exact_size(44.0)
        .frame(
            Frame::NONE
                .fill(t.surface)
                .inner_margin(Margin::symmetric(14, 0)),
        )
        .show(ui, |ui| {
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                add(ui);
            });
        });
}

/// The changes that are waiting, with the SQL each one stands for. Returns
/// whether they should be thrown away.
fn review(ui: &mut Ui, t: &Tokens, changes: &[crate::pending::Change]) -> bool {
    const ROW: f32 = 34.0;
    const SHOWN: usize = 5;
    let mut discard = false;
    // One more point for the line that separates the panel.
    let height = 47.0 + ROW * changes.len().min(SHOWN) as f32;
    Panel::bottom("review")
        .exact_size(height)
        .frame(Frame::NONE.fill(t.chrome))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            let head = vec2(ui.available_width(), 46.0);
            ui.allocate_ui_with_layout(head, Layout::left_to_right(Align::Center), |ui| {
                ui.set_min_size(head);
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.add_space(14.0);
                let title = if changes.len() == 1 {
                    "1 alteração ainda não gravada".to_string()
                } else {
                    format!("{} alterações ainda não gravadas", thousands(changes.len()))
                };
                ui.label(RichText::new(title).font(theme::strong()));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_space(14.0);
                    let label =
                        format!("Gravar {}", count(changes.len(), "alteração", "alterações"));
                    let save = Button::new(
                        RichText::new(label)
                            .font(theme::strong())
                            .color(t.on_accent),
                    )
                    .fill(t.accent)
                    .corner_radius(CornerRadius::same(3));
                    ui.add_enabled(false, save).on_disabled_hover_text(
                        "Gravar entra quando o motor for ligado, na fase 4.",
                    );
                    if ui.button("Descartar").clicked() {
                        discard = true;
                    }
                });
            });
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                // The default minimum is taller than one row. It would push
                // the panel's edge down, under the grid.
                .min_scrolled_height(0.0)
                .show_rows(ui, ROW, changes.len(), |ui, range| {
                    for change in &changes[range] {
                        review_row(ui, t, change, ROW);
                    }
                });
        });
    discard
}

fn review_row(ui: &mut Ui, t: &Tokens, change: &crate::pending::Change, height: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, t.surface);
    let top = painter.round_to_pixel_center(rect.top());
    painter.hline(rect.x_range(), top, Stroke::new(1.0, t.line));
    let (word, color) = match change.kind {
        ChangeKind::Edit => ("Editar", t.edited),
        ChangeKind::Delete => ("Excluir", t.danger),
        ChangeKind::Insert => ("Inserir", t.inserted),
    };
    let mut right = rect.right() - 14.0;
    if let Some(before) = &change.before {
        let text = format!("antes: {before}");
        let galley = painter.layout_no_wrap(text, theme::body(), t.muted);
        right -= galley.size().x;
        let at = pos2(right, rect.center().y - galley.size().y / 2.0);
        painter.galley(at, galley, t.muted);
        right -= 14.0;
    }
    painter.text(
        rect.left_center() + vec2(14.0, 0.0),
        Align2::LEFT_CENTER,
        word,
        theme::body(),
        color,
    );
    let left = rect.left() + 90.0;
    let sql = Rect::from_x_y_ranges(left..=right, rect.y_range());
    painter.with_clip_rect(sql).text(
        sql.left_center(),
        Align2::LEFT_CENTER,
        &change.sql,
        theme::mono(),
        t.ink,
    );
}
