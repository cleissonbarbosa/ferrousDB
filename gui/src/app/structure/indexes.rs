//! The indexes of the table.

use egui::{accesskit::Role, vec2, Align2, Button, Id, Rect, Sense, Stroke, Ui, WidgetInfo};

use super::{
    cells::{header, struck, written, Cells, Event, Field, PADDING, ROW, SIDE},
    section, View,
};
use crate::{
    app::{
        command::Command,
        structure_tab::{Focus, StructureTab},
        widgets::{choice, focus_ring, Choice},
    },
    schema::{Draft, IndexDraft},
    theme::{self, Tokens},
};

const NAME: f32 = 250.0;
const COLUMN: f32 = 200.0;
const KIND: f32 = 114.0;
const ACTION: f32 = 96.0;

pub fn show(
    ui: &mut Ui,
    t: &Tokens,
    tab: &mut StructureTab,
    focus: Option<Focus>,
    editable: bool,
    events: &mut Vec<Event>,
    view: &mut View,
) {
    let note = tr!(
        "Mantidos automaticamente e usados pelo planejador de consultas.",
        "Kept up to date on their own and used by the query planner."
    );
    section(ui, tr!("Índices", "Indexes"), note, t);
    if !tab.draft.indexes.is_empty() {
        header(
            ui,
            t,
            SIDE,
            &[
                (tr!("Índice", "Index"), NAME, false),
                (tr!("Coluna", "Column"), COLUMN, false),
                (tr!("Tipo", "Type"), KIND, false),
                ("", ACTION, false),
            ],
        );
    }
    let id = ui.scope_id().with("indexes");
    let width = NAME + COLUMN + KIND + ACTION;
    // Where a new index can go, besides where it is.
    let free: Vec<(u64, String)> = (tab.draft.unindexed())
        .map(|column| (column.id, column.name.clone()))
        .collect();
    let table = tab.draft.name.clone();
    let names: Vec<(u64, String, bool)> = (tab.draft.columns.iter())
        .map(|column| (column.id, column.name.clone(), column.dropped))
        .collect();
    let has_base = tab.base.is_some();
    for index in &mut tab.draft.indexes {
        let full = width.max(ui.available_width());
        let (rect, _) = ui.allocate_exact_size(vec2(full, ROW), Sense::hover());
        if focus == Some(Focus::Index(index.id)) {
            let field = id.with(index.id).with("name");
            ui.memory_mut(|memory| memory.request_focus(field));
            ui.scroll_to_rect(rect, None);
        }
        let named = names.iter().find(|(id, ..)| *id == index.column);
        let (column, gone) = named.map_or(("", true), |(_, name, dropped)| (name, *dropped));
        let line = IndexLine {
            t,
            id: id.with(index.id),
            rect,
            table: &table,
            column,
            gone,
            free: &free,
            is_new: index.origin.is_none(),
            colored: has_base,
            editable,
        };
        line.show(ui, index, events);
    }
    ui.add_space(10.0);
    ui.horizontal(|ui| {
        ui.add_space(SIDE);
        let can = editable && !free.is_empty();
        let add = ui.add_enabled(can, Button::new(Command::NewIndex.name()));
        if focus == Some(Focus::AddIndex) {
            add.request_focus();
        }
        if add.clicked() {
            view.command = Some(Command::NewIndex);
        }
    });
}

struct IndexLine<'a> {
    t: &'a Tokens,
    id: Id,
    rect: Rect,
    table: &'a str,
    /// The name of the column it is on.
    column: &'a str,
    /// Whether the column goes away, and the index with it.
    gone: bool,
    free: &'a [(u64, String)],
    is_new: bool,
    /// Whether new ones are told by their color.
    colored: bool,
    editable: bool,
}

impl IndexLine<'_> {
    fn show(&self, ui: &mut Ui, index: &mut IndexDraft, events: &mut Vec<Event>) {
        let t = self.t;
        let mut cells = Cells {
            rect: self.rect,
            left: self.rect.left(),
        };
        let [name, column, kind] = [cells.next(NAME), cells.next(COLUMN), cells.next(KIND)];
        let action = cells.next(ACTION);
        let painter = ui.painter_at(self.rect);
        let dropped = index.dropped || self.gone;
        let fill = match (dropped, self.is_new && self.colored) {
            (true, _) => t.danger_fill,
            (false, true) => t.inserted_fill,
            (false, false) => t.surface,
        };
        painter.rect_filled(self.rect, 0.0, fill);
        let line = Stroke::new(1.0, t.line);
        let bottom = painter.round_to_pixel_center(self.rect.bottom() - 0.5);
        painter.hline(self.rect.x_range(), bottom, line);
        for cell in [name, column, kind] {
            let right = painter.round_to_pixel_center(cell.right() - 0.5);
            painter.vline(right, self.rect.y_range(), line);
        }
        let method = if index.hash { "HASH" } else { "BTREE" };
        let default = format!("{}_{}", self.table, self.column);
        if self.is_new && !dropped {
            let response = Field {
                rect: name,
                id: self.id.with("name"),
                label: tr!(
                    format!("Nome do índice em {}", self.column),
                    format!("Name of the index on {}", self.column)
                ),
                hint: &default,
                mono: false,
                enabled: self.editable,
                padding: SIDE,
            }
            .show(ui, t, &mut index.name);
            written(&response, events);

            let mut places: Vec<(u64, &str)> = vec![(index.column, self.column)];
            places.extend(self.free.iter().map(|(id, name)| (*id, name.as_str())));
            let options: Vec<Choice> = places.iter().map(|(_, name)| Choice::plain(name)).collect();
            let (_, picked) = choice(
                ui,
                t,
                self.id.with("column"),
                column,
                tr!("Coluna do índice", "Index column"),
                self.column,
                &options,
                Some(0),
                self.editable,
            );
            let id = index.id;
            if let Some((to, _)) = picked.and_then(|at| places.get(at)).copied() {
                events.push(Event::Step(Box::new(move |draft| {
                    if let Some(index) = draft.index_mut(id) {
                        index.column = to;
                    }
                })));
            }
            let options = [Choice::plain("BTREE"), Choice::plain("HASH")];
            let chosen = Some(usize::from(index.hash));
            let (_, picked) = choice(
                ui,
                t,
                self.id.with("kind"),
                kind,
                tr!("Tipo do índice", "Index type"),
                method,
                &options,
                chosen,
                self.editable,
            );
            if let Some(at) = picked {
                events.push(Event::Step(Box::new(move |draft| {
                    if let Some(index) = draft.index_mut(id) {
                        index.hash = at == 1;
                    }
                })));
            }
        } else {
            let shown = if index.name.trim().is_empty() {
                &default
            } else {
                &index.name
            };
            for (cell, text) in [
                (name, shown.as_str()),
                (column, self.column),
                (kind, method),
            ] {
                let painter = ui.painter_at(cell);
                let padding = if cell == name { SIDE } else { PADDING };
                let at = cell.left_center() + vec2(padding, 0.0);
                if dropped {
                    struck(&painter, at, text, theme::body(), t.danger);
                } else {
                    painter.text(at, Align2::LEFT_CENTER, text, theme::body(), t.ink);
                }
            }
        }
        if self.gone {
            return;
        }
        let label = if index.dropped {
            tr!("Manter", "Keep")
        } else {
            tr!("Excluir", "Delete")
        };
        let sense = if self.editable {
            Sense::click()
        } else {
            Sense::hover()
        };
        let response = ui.interact(action, self.id.with("action"), sense);
        let name = match index.name.trim() {
            "" => &default,
            name => name,
        };
        let told = match (crate::i18n::current(), index.dropped) {
            (crate::i18n::Language::Portuguese, _) => format!("{label} o índice {name}"),
            (crate::i18n::Language::English, true) => format!("Keep index {name}"),
            (crate::i18n::Language::English, false) => format!("Delete index {name}"),
        };
        response.widget_info(|| WidgetInfo::labeled(Role::Button, self.editable, &told));
        let color = if response.hovered() { t.accent } else { t.ink };
        ui.painter_at(action).text(
            action.left_center() + vec2(PADDING, 0.0),
            Align2::LEFT_CENTER,
            label,
            theme::body(),
            color,
        );
        focus_ring(ui, t, &response, action);
        if response.clicked() {
            let id = index.id;
            let drop = move |draft: &mut Draft| draft.toggle_drop_index(id);
            events.push(Event::Step(Box::new(drop)));
            if self.is_new {
                // It goes away, and the button with it.
                events.push(Event::Focus(Focus::AddIndex));
            }
        }
    }
}
