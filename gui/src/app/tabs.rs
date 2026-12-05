//! The strip of tabs. It is one stop of the Tab key: the arrows change tabs.

use egui::{accesskit::Role, pos2, vec2, Id, Rect, Sense, Stroke, Ui, WidgetInfo};

use super::{
    session::Session,
    widgets::{focus_ring, list_key, moved, paint_icon, pill, Icon, ListKey},
};
use crate::{
    format::{count, thousands},
    theme::{self, Tokens},
};

const HEIGHT: f32 = 38.0;
const CLOSE: f32 = 20.0;
const ADD: f32 = 34.0;
const MORE: f32 = 34.0;

#[derive(Default)]
pub struct TabsState {
    scroll: f32,
    /// The tab that was in view.
    seen: Option<u64>,
    pub id: Option<Id>,
}

/// What the person did in the strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Shows the tab at this position. The keyboard goes to its content, or
    /// stays in the strip.
    Show {
        index: usize,
        enter: bool,
    },
    Close(u64),
    NewQuery,
}

struct Shape {
    id: u64,
    name: String,
    changes: usize,
    galley: std::sync::Arc<egui::Galley>,
    note: Option<std::sync::Arc<egui::Galley>>,
    width: f32,
}

pub fn show(ui: &mut Ui, state: &mut TabsState, session: &Session) -> Option<Action> {
    let t = Tokens::of(ui);
    let (strip, _) = ui.allocate_exact_size(vec2(ui.available_width(), HEIGHT), Sense::hover());
    ui.painter().rect_filled(strip, 0.0, t.chrome);
    let hairline = Stroke::new(1.0, t.line);
    let bottom = ui.painter().round_to_pixel_center(strip.bottom() - 1.0);
    ui.painter().hline(strip.x_range(), bottom, hairline);
    if session.tabs.is_empty() {
        state.id = None;
        return None;
    }

    let shapes: Vec<Shape> = (session.tabs.iter().enumerate())
        .map(|(index, tab)| shape(ui, t, tab, index == session.active()))
        .collect();
    let total: f32 = shapes.iter().map(|shape| shape.width).sum();
    let mut view = strip;
    let overflows = total + ADD > strip.width();
    if overflows {
        view.max.x -= MORE + ADD;
    } else {
        view.max.x -= ADD;
    }

    // The whole strip takes the keyboard; the tabs in it take the mouse.
    let id = ui.scope_id().with("tabs");
    state.id = Some(id);
    let response = ui.interact(view, id, Sense::focusable_noninteractive());
    if ui.rect_contains_pointer(view) {
        let delta = ui.input(|i| i.smooth_scroll_delta);
        state.scroll -= delta.x + delta.y;
    }
    let active = session.active();
    if state.seen != Some(session.tabs[active].id) {
        state.seen = Some(session.tabs[active].id);
        let left: f32 = shapes[..active].iter().map(|shape| shape.width).sum();
        let right = left + shapes[active].width;
        state.scroll = state.scroll.max(right - view.width()).min(left);
    }
    state.scroll = state.scroll.clamp(0.0, (total - view.width()).max(0.0));

    let mut action = None;
    let painter = ui.painter_at(view);
    let mut left = view.left() - state.scroll;
    for (index, shape) in shapes.iter().enumerate() {
        let rect = Rect::from_min_size(pos2(left, strip.top()), vec2(shape.width, HEIGHT));
        left += shape.width;
        let on = index == active;
        let seen = rect.intersect(view);
        if seen.width() <= 0.0 {
            continue;
        }
        let tab = ui.interact(seen, id.with(shape.id), Sense::CLICK);
        let name = &shape.name;
        let label = match shape.changes {
            0 => tr!(format!("Aba {name}"), format!("Tab {name}")),
            n => tr!(
                format!(
                    "Aba {name}, {} não gravadas",
                    count(n, "alteração", "alterações")
                ),
                format!(
                    "Tab {name}, {}",
                    count(n, "unsaved change", "unsaved changes")
                )
            ),
        };
        tab.widget_info(|| WidgetInfo::selected(Role::Tab, true, on, &label));
        if on {
            painter.rect_filled(rect, 0.0, t.surface);
            // Crisp top accent bar so the active tab stands out in both light & dark modes.
            let bar = Rect::from_min_size(rect.min, vec2(rect.width(), 2.5));
            painter.rect_filled(bar, 0.0, t.accent);
        } else if tab.contains_pointer() {
            painter.rect_filled(rect.shrink2(vec2(0.0, 1.0)), 0.0, t.hover);
        }
        let mut x = rect.left() + 14.0;
        let y = |height: f32| rect.center().y - height / 2.0;
        painter.galley(
            pos2(x, y(shape.galley.size().y)),
            shape.galley.clone(),
            t.ink,
        );
        x += shape.galley.size().x;
        if let Some(note) = &shape.note {
            let pw = note.size().x + 10.0;
            let badge =
                Rect::from_center_size(pos2(x + 7.0 + pw / 2.0, rect.center().y), vec2(pw, 18.0));
            pill(
                &painter,
                badge,
                &thousands(shape.changes),
                theme::tiny(),
                t.edited,
                t.edited_fill,
            );
        }
        let edge = painter.round_to_pixel_center(rect.right() - 1.0);
        painter.vline(edge, rect.y_range(), hairline);

        let close = Rect::from_center_size(
            pos2(rect.right() - 8.0 - CLOSE / 2.0, rect.center().y),
            vec2(CLOSE, CLOSE),
        );
        let closes = close_button(
            ui,
            t,
            close.intersect(view),
            id.with(("close", shape.id)),
            on || tab.contains_pointer(),
            &shape.name,
        );
        if closes || tab.middle_clicked() {
            action = Some(Action::Close(shape.id));
        } else if tab.clicked() {
            action = Some(Action::Show { index, enter: true });
        }
        if on {
            focus_ring(ui, t, &response, seen);
        }
    }
    if overflows {
        let more = Rect::from_min_max(
            pos2(view.right(), strip.top()),
            pos2(view.right() + MORE, strip.bottom()),
        );
        action = more_tabs(ui, t, more, id, &shapes, active).or(action);
        let add_rect = Rect::from_min_max(pos2(more.right(), strip.top()), strip.max);
        if add_tab_button(ui, t, add_rect, id.with("add")) {
            action = Some(Action::NewQuery);
        }
    } else {
        let add_x = (strip.left() + total).min(strip.right() - ADD);
        let add_rect = Rect::from_min_size(pos2(add_x, strip.top()), vec2(ADD, HEIGHT));
        if add_tab_button(ui, t, add_rect, id.with("add")) {
            action = Some(Action::NewQuery);
        }
    }

    response.widget_info(|| {
        let name = session.tabs[active].name();
        let label = tr!(format!("Abas, {name}"), format!("Tabs, {name}"));
        WidgetInfo::labeled(Role::TabList, true, label)
    });
    match list_key(ui, &response, false) {
        Some(ListKey::Remove) => action = Some(Action::Close(session.tabs[active].id)),
        Some(ListKey::Choose) => {
            action = Some(Action::Show {
                index: active,
                enter: true,
            })
        }
        Some(ListKey::Leave) => response.surrender_focus(),
        Some(key) => {
            let index = moved(key, active, shapes.len());
            action = Some(Action::Show {
                index,
                enter: false,
            });
        }
        None => {}
    }
    action
}

fn shape(ui: &Ui, t: &Tokens, tab: &super::session::Tab, on: bool) -> Shape {
    let layout = |text: String, font, color| ui.painter().layout_no_wrap(text, font, color);
    let changes = tab.change_count();
    let (font, color) = if on {
        (theme::strong(), t.ink)
    } else {
        (theme::body(), t.muted)
    };
    let galley = layout(tab.name().to_string(), font, color);
    let note = (changes > 0).then(|| layout(thousands(changes), theme::tiny(), t.edited));
    let note_width = note.as_ref().map_or(0.0, |note| note.size().x + 17.0);
    Shape {
        id: tab.id,
        name: tab.name().to_string(),
        changes,
        width: 14.0 + galley.size().x + note_width + 8.0 + CLOSE + 8.0,
        galley,
        note,
    }
}

fn add_tab_button(ui: &mut Ui, t: &Tokens, rect: Rect, id: Id) -> bool {
    let hit = Rect::from_center_size(rect.center(), vec2(24.0, 24.0));
    let response = ui.interact(hit, id, Sense::click());
    response.widget_info(|| {
        WidgetInfo::labeled(
            Role::Button,
            true,
            tr!("Abrir nova consulta", "Open a new query"),
        )
    });
    if response.hovered() {
        ui.painter().rect_filled(hit, 5.0, t.hover);
    }
    let color = if response.hovered() { t.ink } else { t.muted };
    let stroke = Stroke::new(1.5, color);
    let c = hit.center();
    ui.painter()
        .line_segment([c - vec2(5.0, 0.0), c + vec2(5.0, 0.0)], stroke);
    ui.painter()
        .line_segment([c - vec2(0.0, 5.0), c + vec2(0.0, 5.0)], stroke);
    focus_ring(ui, t, &response, hit);
    let response = response.on_hover_text(tr!("Nova consulta (Ctrl+T)", "New query (Ctrl+T)"));
    response.clicked()
}

fn close_button(ui: &Ui, t: &Tokens, rect: Rect, id: Id, visible: bool, name: &str) -> bool {
    if rect.width() < CLOSE || !visible {
        return false;
    }
    let response = ui.interact(rect, id, Sense::CLICK);
    response.widget_info(|| {
        let label = tr!(format!("Fechar aba {name}"), format!("Close tab {name}"));
        WidgetInfo::labeled(Role::Button, true, label)
    });
    if response.hovered() {
        ui.painter().rect_filled(rect, 3.0, t.selection);
    }
    let color = if response.hovered() { t.ink } else { t.muted };
    let stroke = Stroke::new(1.3, color);
    let center = rect.center();
    for (x, y) in [(4.0, 4.0), (4.0, -4.0)] {
        let offset = vec2(x, y);
        ui.painter()
            .line_segment([center - offset, center + offset], stroke);
    }
    response.clicked()
}

/// The list of all tabs, for when they do not fit.
fn more_tabs(
    ui: &mut Ui,
    t: &Tokens,
    rect: Rect,
    id: Id,
    shapes: &[Shape],
    active: usize,
) -> Option<Action> {
    let response = ui.interact(rect, id.with("more"), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, tr!("Mais abas", "More tabs")));
    if response.hovered()
        || egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&response))
    {
        ui.painter()
            .rect_filled(rect.shrink2(vec2(0.0, 1.0)), 0.0, t.hover);
    }
    let color = if response.hovered() { t.ink } else { t.muted };
    paint_icon(ui.painter(), rect.center(), Icon::ChevronDown, color);
    let x = ui.painter().round_to_pixel_center(rect.left());
    ui.painter()
        .vline(x, rect.y_range(), Stroke::new(1.0, t.line));
    focus_ring(ui, t, &response, rect);
    let response = response.on_hover_text(tr!("Mais abas", "More tabs"));
    let mut action = None;
    egui::Popup::menu(&response).show(|ui| {
        egui::ScrollArea::vertical()
            .max_height(420.0)
            .show(ui, |ui| {
                ui.set_min_width(180.0);
                ui.spacing_mut().item_spacing.y = 0.0;
                for (index, shape) in shapes.iter().enumerate() {
                    if ui.selectable_label(index == active, &shape.name).clicked() {
                        action = Some(Action::Show { index, enter: true });
                    }
                }
            });
    });
    action
}
