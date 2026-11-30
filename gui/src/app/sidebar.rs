//! The list of what the database has. It is one stop of the Tab key: the
//! arrows move the mark and Enter opens what is marked.

use egui::{
    accesskit::Role, pos2, vec2, Align2, Id, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Ui,
    WidgetInfo,
};

use super::{
    session::{Content, Session},
    widgets::{focus_ring, list_key, moved, ListKey},
};
use crate::{
    format::thousands,
    library::SavedQuery,
    theme::{self, Tokens},
};

const ROW: f32 = 28.0;
/// With more tables than these, a field to find one is shown.
const MANY: usize = 12;

#[derive(Default)]
pub struct SidebarState {
    at: usize,
    filter: String,
    pub id: Option<Id>,
    /// The table that is marked while the list has the keyboard, and where its
    /// menu goes.
    marked: Option<(String, Pos2)>,
}

impl SidebarState {
    pub fn marked_table(&self) -> Option<(String, Pos2)> {
        self.marked.clone()
    }

    /// Nothing is shown.
    pub fn hide(&mut self) {
        self.id = None;
        self.marked = None;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Object {
    Table(String),
    View(String),
    Index {
        table: String,
        column: String,
    },
    Query(u64),
    /// A saved query, by its name.
    Saved(String),
}

/// What was done with an object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Open(Object),
    /// The saved query is not wanted anymore.
    Remove(String),
    /// Nor is the table, or the view.
    RemoveTable(String),
    /// The menu of a table or view, at a place of the screen.
    Menu(String, Pos2),
    NewTable,
    NewQuery,
}

struct Line {
    object: Object,
    name: String,
    note: String,
    on: bool,
}

struct Section {
    name: &'static str,
    total: usize,
    lines: Vec<Line>,
    /// What adds one to it, and how that is said.
    add: Option<(Action, &'static str)>,
}

pub fn show(
    ui: &mut Ui,
    state: &mut SidebarState,
    session: &Session,
    saved: &[SavedQuery],
) -> Option<Action> {
    let t = Tokens::of(ui);
    ui.spacing_mut().item_spacing.y = 0.0;
    ui.add_space(8.0);
    let many = session.tables.len() + session.views.len() > MANY;
    if many {
        find(ui, t, state);
    } else {
        state.filter.clear();
    }

    let sections = sections(session, saved, &state.filter);
    let lines: Vec<&Line> = sections.iter().flat_map(|section| &section.lines).collect();
    state.at = state.at.min(lines.len().saturating_sub(1));

    let id = ui.scope_id().with("objects");
    state.id = Some(id);
    let area = ui.available_rect_before_wrap();
    let response = ui.interact(area, id, Sense::focusable_noninteractive());
    let mut chosen = None;
    let mut reveal = false;
    match list_key(ui, &response, true) {
        Some(ListKey::Choose) => {
            chosen = lines
                .get(state.at)
                .map(|line| Action::Open(line.object.clone()));
        }
        Some(ListKey::Remove) => {
            chosen = match lines.get(state.at).map(|line| &line.object) {
                Some(Object::Saved(name)) => Some(Action::Remove(name.clone())),
                Some(Object::Table(name) | Object::View(name)) => {
                    Some(Action::RemoveTable(name.clone()))
                }
                _ => None,
            };
        }
        Some(ListKey::Leave) => response.surrender_focus(),
        None => {}
        Some(key) => {
            state.at = moved(key, state.at, lines.len());
            reveal = true;
        }
    }
    if let Some(at) = typed(ui, &response, &lines, state.at) {
        state.at = at;
        reveal = true;
    }
    response.widget_info(|| {
        let label = match lines.get(state.at) {
            Some(line) => format!("Objetos do banco, {}, {}", line.name, line.note),
            None => "Objetos do banco, vazio".to_string(),
        };
        WidgetInfo::labeled(Role::Tree, true, label)
    });

    let focused = response.has_focus();
    state.marked = None;
    // The track of the scroll bar.
    ui.visuals_mut().extreme_bg_color = t.chrome;
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let mut position = 0;
            for (index, section) in sections.iter().enumerate() {
                if index > 0 {
                    ui.add_space(12.0);
                }
                let add = section.add.as_ref();
                if heading(ui, t, section, add.map(|(_, label)| *label)) {
                    chosen = add.map(|(action, _)| action.clone());
                }
                for line in &section.lines {
                    let marked = focused && position == state.at;
                    let (rect, response) = row(ui, t, id.with(position), line, marked);
                    if marked && reveal {
                        ui.scroll_to_rect(rect, None);
                    }
                    if response.clicked() {
                        state.at = position;
                        chosen = Some(Action::Open(line.object.clone()));
                    }
                    if let Object::Table(name) | Object::View(name) = &line.object {
                        if marked {
                            let below = pos2(rect.left() + 22.0, rect.bottom());
                            state.marked = Some((name.clone(), below));
                        }
                        if response.secondary_clicked() {
                            state.at = position;
                            let at = response.interact_pointer_pos();
                            let at = at.unwrap_or(rect.left_bottom());
                            chosen = Some(Action::Menu(name.clone(), at));
                        }
                    }
                    position += 1;
                }
                if section.lines.is_empty() {
                    let text = if section.total == 0 {
                        "nenhuma"
                    } else {
                        "nenhuma com esse nome"
                    };
                    let (rect, _) =
                        ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
                    ui.painter().text(
                        rect.left_center() + vec2(22.0, 0.0),
                        Align2::LEFT_CENTER,
                        text,
                        theme::body(),
                        t.muted,
                    );
                }
            }
            ui.add_space(8.0);
        });
    chosen
}

fn sections(session: &Session, saved: &[SavedQuery], filter: &str) -> Vec<Section> {
    let wanted = filter.trim().to_lowercase();
    let active = session.active_tab();
    // The diagram marks tables in its own way.
    let in_diagram = matches!(active.map(|tab| &tab.content), Some(Content::Diagram(_)));
    let current = session.current_table().filter(|_| !in_diagram);
    let mut sections = vec![Section {
        name: "Tabelas",
        total: session.tables.len(),
        add: Some((Action::NewTable, "Nova tabela")),
        lines: (session.tables.iter())
            .filter(|table| table.name.to_lowercase().contains(&wanted))
            .map(|table| Line {
                object: Object::Table(table.name.clone()),
                name: table.name.clone(),
                note: thousands(table.rows),
                on: current == Some(table.name.as_str()),
            })
            .collect(),
    }];
    let views: Vec<Line> = (session.views.iter())
        .filter(|view| view.name.to_lowercase().contains(&wanted))
        .map(|view| Line {
            object: Object::View(view.name.clone()),
            name: view.name.clone(),
            note: match view.of.as_slice() {
                [] => String::new(),
                of => format!("de {}", of.join(", ")),
            },
            on: session.current_view() == Some(view.name.as_str()),
        })
        .collect();
    if !views.is_empty() {
        sections.push(Section {
            name: "Views",
            total: session.views.len(),
            add: None,
            lines: views,
        });
    }
    if !session.indexes.is_empty() && wanted.is_empty() {
        sections.push(Section {
            name: "Índices",
            total: session.indexes.len(),
            add: None,
            lines: (session.indexes.iter())
                .map(|index| Line {
                    object: Object::Index {
                        table: index.table.clone(),
                        column: index.column.clone(),
                    },
                    name: index.name.clone(),
                    // What it is on can be as long as a statement.
                    note: match index.column.starts_with('(') {
                        true => index.table.clone(),
                        false => format!("{}.{}", index.table, index.column),
                    },
                    on: false,
                })
                .collect(),
        });
    }
    let open = |name: &str| {
        session.tabs.iter().find_map(|tab| match &tab.content {
            Content::Query(query) if query.saved.as_deref() == Some(name) => Some((tab.id, query)),
            _ => None,
        })
    };
    let is_active = |id| active.is_some_and(|active| active.id == id);
    let mut queries: Vec<Line> = (saved.iter())
        .map(|query| {
            let tab = open(&query.name);
            let changed = tab.is_some_and(|(_, tab)| tab.editor.text != query.sql);
            Line {
                object: Object::Saved(query.name.clone()),
                name: query.name.clone(),
                note: if changed { "alterada" } else { "" }.to_string(),
                on: tab.is_some_and(|(id, _)| is_active(id)),
            }
        })
        .collect();
    // The ones that were never saved, or not anymore.
    let is_saved = |name: &Option<String>| {
        let name = name.as_ref();
        name.is_some_and(|name| saved.iter().any(|query| query.name == *name))
    };
    queries.extend(session.tabs.iter().filter_map(|tab| match &tab.content {
        Content::Query(query) if !is_saved(&query.saved) => Some(Line {
            object: Object::Query(tab.id),
            name: tab.name().to_string(),
            note: "não salva".to_string(),
            on: is_active(tab.id),
        }),
        _ => None,
    }));
    if !queries.is_empty() && wanted.is_empty() {
        sections.push(Section {
            name: "Consultas",
            total: queries.len(),
            lines: queries,
            add: Some((Action::NewQuery, "Nova consulta")),
        });
    }
    sections
}

fn find(ui: &mut Ui, t: &Tokens, state: &mut SidebarState) {
    egui::Frame::NONE
        .inner_margin(egui::Margin {
            left: 12,
            right: 12,
            top: 2,
            bottom: 6,
        })
        .show(ui, |ui| {
            ui.visuals_mut().text_edit_bg_color = Some(t.surface);
            let field = egui::TextEdit::singleline(&mut state.filter)
                .hint_text(RichText::new("Filtrar tabelas").color(t.muted))
                .align(Align2::LEFT_CENTER)
                .desired_width(f32::INFINITY)
                .show(ui);
            let label = "Filtrar tabelas";
            field
                .response
                .widget_info(|| WidgetInfo::labeled(Role::SearchInput, true, label));
            if field.response.changed() {
                state.at = 0;
            }
        });
}

/// The next line that starts with the letter just typed, if one was.
fn typed(ui: &Ui, response: &egui::Response, lines: &[&Line], at: usize) -> Option<usize> {
    if !response.has_focus() || lines.is_empty() {
        return None;
    }
    let letter = ui.input(|i| {
        i.events.iter().find_map(|event| match event {
            egui::Event::Text(text) => text.to_lowercase().chars().next(),
            _ => None,
        })
    })?;
    (1..=lines.len())
        .map(|step| (at + step) % lines.len())
        .find(|&line| lines[line].name.to_lowercase().starts_with(letter))
}

/// The name of a section, how many it has and what adds one. Returns whether
/// one is to be added.
fn heading(ui: &mut Ui, t: &Tokens, section: &Section, add: Option<&str>) -> bool {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
    let painter = ui.painter();
    let name = painter.text(
        rect.left_center() + vec2(12.0, 0.0),
        Align2::LEFT_CENTER,
        section.name,
        theme::body(),
        t.muted,
    );
    painter.text(
        name.right_center() + vec2(8.0, 0.0),
        Align2::LEFT_CENTER,
        thousands(section.total),
        theme::body(),
        t.muted,
    );
    let Some(label) = add else {
        return false;
    };
    let text = "Nova";
    let galley = painter.layout_no_wrap(text.to_string(), theme::body(), t.accent);
    let width = galley.size().x + 24.0;
    let button = Rect::from_min_max(pos2(rect.right() - width, rect.top()), rect.max);
    let response = ui.interact(button, ui.scope_id().with(label), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    let color = if response.hovered() { t.ink } else { t.accent };
    let at = pos2(
        button.left() + 12.0,
        button.center().y - galley.size().y / 2.0,
    );
    ui.painter()
        .galley_with_override_text_color(at, galley, color);
    focus_ring(ui, t, &response, button.shrink2(vec2(4.0, 2.0)));
    response.clicked()
}

fn row(ui: &mut Ui, t: &Tokens, id: Id, line: &Line, marked: bool) -> (Rect, egui::Response) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
    let response = ui.interact(rect, id, Sense::CLICK);
    response.widget_info(|| WidgetInfo::selected(Role::TreeItem, true, line.on, &line.name));
    if !ui.is_rect_visible(rect) {
        return (rect, response);
    }
    if line.on || response.hovered() {
        ui.painter().rect_filled(rect, 0.0, t.selection);
    }
    let note = ui
        .painter()
        .layout_no_wrap(line.note.clone(), theme::body(), t.muted);
    let right = rect.right() - 12.0 - note.size().x;
    let at = egui::pos2(right, rect.center().y - note.size().y / 2.0);
    ui.painter().galley(at, note, t.muted);

    let font = if line.on {
        theme::strong()
    } else {
        theme::body()
    };
    let left = rect.left() + 22.0;
    let mut job = egui::text::LayoutJob::simple_singleline(line.name.clone(), font, t.ink);
    job.wrap = egui::text::TextWrapping::truncate_at_width((right - 10.0 - left).max(20.0));
    let name = ui.painter().layout_job(job);
    let at = egui::pos2(left, rect.center().y - name.size().y / 2.0);
    ui.painter().galley(at, name, t.ink);
    if marked {
        let stroke = Stroke::new(2.0, t.accent);
        ui.painter()
            .rect_stroke(rect, 0.0, stroke, StrokeKind::Inside);
    }
    (rect, response)
}
