//! Pieces the parts of the window share.

use egui::{
    accesskit::Role, vec2, Align, Align2, EventFilter, Frame, Id, Key, Layout, Margin, Modifiers,
    Panel, Popup, PopupCloseBehavior, Rect, Response, RichText, Sense, Stroke, StrokeKind, Ui,
    WidgetInfo,
};

use crate::theme::{self, Tokens};

pub fn focus_ring(ui: &Ui, t: &Tokens, response: &Response, rect: Rect) {
    if response.has_focus() {
        let stroke = Stroke::new(2.0, t.accent);
        ui.painter()
            .rect_stroke(rect, 0.0, stroke, StrokeKind::Inside);
    }
}

/// The keys pressed in a list that moves its own mark. The list is one stop
/// of the Tab key, however long it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListKey {
    Previous,
    Next,
    First,
    Last,
    Choose,
    Remove,
    Leave,
}

/// The key pressed in the list that is `response`, when it has the keyboard.
pub fn list_key(ui: &Ui, response: &Response, vertical: bool) -> Option<ListKey> {
    if !response.has_focus() {
        return None;
    }
    ui.memory_mut(|memory| {
        memory.set_focus_lock_filter(
            response.id,
            EventFilter {
                tab: false,
                horizontal_arrows: !vertical,
                vertical_arrows: vertical,
                escape: false,
            },
        );
    });
    let (previous, next) = if vertical {
        (Key::ArrowUp, Key::ArrowDown)
    } else {
        (Key::ArrowLeft, Key::ArrowRight)
    };
    let keys = [
        (previous, ListKey::Previous),
        (next, ListKey::Next),
        (Key::Home, ListKey::First),
        (Key::End, ListKey::Last),
        (Key::Enter, ListKey::Choose),
        (Key::Space, ListKey::Choose),
        (Key::Delete, ListKey::Remove),
        (Key::Escape, ListKey::Leave),
    ];
    ui.input_mut(|i| {
        let mut pressed = keys
            .into_iter()
            .filter(|(key, _)| i.consume_key(Modifiers::NONE, *key));
        pressed.next().map(|(_, meaning)| meaning)
    })
}

/// Where a list's mark goes. It stops at the ends.
pub fn moved(key: ListKey, at: usize, len: usize) -> usize {
    let last = len.saturating_sub(1);
    match key {
        ListKey::Previous => at.saturating_sub(1).min(last),
        ListKey::Next => (at + 1).min(last),
        ListKey::First => 0,
        ListKey::Last => last,
        ListKey::Choose | ListKey::Remove | ListKey::Leave => at.min(last),
    }
}

pub fn toolbar(ui: &mut Ui, t: &Tokens, add: impl FnOnce(&mut Ui)) {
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

/// A button for the main action of a panel.
pub fn primary(ui: &mut Ui, t: &Tokens, label: &str, enabled: bool) -> Response {
    let text = RichText::new(label)
        .font(theme::strong())
        .color(t.on_accent);
    let button = egui::Button::new(text)
        .fill(t.accent)
        .corner_radius(egui::CornerRadius::same(3));
    ui.add_enabled(enabled, button)
}

/// One of the things that can be chosen in a cell.
pub struct Choice {
    pub label: String,
    /// Whether it is one of several that are on.
    pub on: bool,
}

impl Choice {
    pub fn plain(label: &str) -> Self {
        Choice {
            label: label.to_string(),
            on: false,
        }
    }
}

/// A cell that shows `text` and opens a list. Returns the one that was picked.
/// With `chosen`, one of them is the choice; without, each is on or off, and
/// the list stays open.
#[allow(clippy::too_many_arguments)]
pub fn choice(
    ui: &mut Ui,
    t: &Tokens,
    id: Id,
    cell: Rect,
    label: &str,
    text: &str,
    options: &[Choice],
    chosen: Option<usize>,
    enabled: bool,
) -> (Response, Option<usize>) {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let response = ui.interact(cell, id, sense);
    response.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::ComboBox, enabled, label);
        info.current_text_value = Some(text.to_string());
        info
    });
    let painter = ui.painter_at(cell);
    let room = Rect::from_min_max(cell.min, cell.max - vec2(22.0, 0.0));
    let clip = room.intersect(painter.clip_rect());
    painter.with_clip_rect(clip).text(
        cell.left_center() + vec2(10.0, 0.0),
        Align2::LEFT_CENTER,
        text,
        theme::body(),
        t.ink,
    );
    let color = if response.hovered() && enabled {
        t.ink
    } else if text.is_empty() {
        // It is seldom used, so it does not call.
        t.line.lerp_to_gamma(t.muted, 0.4)
    } else {
        t.muted
    };
    let center = cell.right_center() - vec2(14.0, 0.0);
    let arrow = [vec2(-4.0, -2.0), vec2(0.0, 2.0), vec2(4.0, -2.0)];
    let points = arrow.map(|offset| center + offset).to_vec();
    painter.add(egui::Shape::line(points, Stroke::new(1.4, color)));
    focus_ring(ui, t, &response, cell);
    if response.gained_focus() {
        response.scroll_to_me(None);
    }

    let popup_id = Popup::default_response_id(&response);
    let was_open = Popup::is_id_open(ui.ctx(), popup_id);
    // The arrow opens it too, as in any list.
    let down = response.has_focus()
        && !was_open
        && ui.input_mut(|i| i.consume_key(Modifiers::ALT, Key::ArrowDown));
    if down {
        Popup::open_id(ui.ctx(), popup_id);
    }
    let close = if chosen.is_some() {
        PopupCloseBehavior::CloseOnClick
    } else {
        PopupCloseBehavior::CloseOnClickOutside
    };
    let mut picked = None;
    let opens = !was_open && (response.clicked() || down);
    let wants_focus = id.with("wants_focus");
    if opens {
        ui.data_mut(|data| data.insert_temp(wants_focus, true));
    }
    Popup::menu(&response)
        .close_behavior(close)
        .accessible_name(label)
        .show(|ui| {
            egui::ScrollArea::vertical()
                .max_height(320.0)
                .show(ui, |ui| {
                    let labels = options.iter().map(|option| {
                        let label = option.label.clone();
                        let galley = ui.painter().layout_no_wrap(label, theme::body(), t.ink);
                        galley.size().x
                    });
                    let widest = labels.fold(0.0, f32::max) + 42.0;
                    ui.set_width(widest.max(cell.width() - 12.0));
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for (at, option) in options.iter().enumerate() {
                        let on = chosen == Some(at) || option.on;
                        let line = option_line(ui, t, &option.label, on);
                        // The list may be measured before it is shown.
                        if at == chosen.unwrap_or(0) {
                            let wanted = ui.data(|data| data.get_temp(wants_focus));
                            if wanted == Some(true) {
                                line.request_focus();
                                if line.has_focus() {
                                    ui.data_mut(|data| data.insert_temp(wants_focus, false));
                                }
                            }
                        }
                        if line.clicked() {
                            picked = Some(at);
                        }
                    }
                });
            if picked.is_some() && chosen.is_some() {
                ui.close();
            }
        });
    let is_open = Popup::is_id_open(ui.ctx(), popup_id);
    if was_open && !is_open {
        // Whatever had the keyboard in the list is gone.
        response.request_focus();
    }
    (response, picked.filter(|&at| chosen != Some(at)))
}

/// A line of a list, with a mark when it is on.
fn option_line(ui: &mut Ui, t: &Tokens, label: &str, on: bool) -> Response {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), theme::body(), t.ink);
    let size = vec2(ui.available_width(), 28.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::ListBoxOption, true, on, label));
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, 2.0, t.selection);
    }
    if on {
        let center = rect.left_center() + vec2(14.0, 0.0);
        let tick = [vec2(-4.5, 0.0), vec2(-1.5, 3.5), vec2(5.0, -4.0)];
        let points = tick.map(|offset| center + offset).to_vec();
        let stroke = Stroke::new(1.6, t.accent);
        ui.painter().add(egui::Shape::line(points, stroke));
    }
    let at = rect.left_center() + vec2(28.0, -galley.size().y / 2.0);
    ui.painter().galley(at, galley, t.ink);
    focus_ring(ui, t, &response, rect);
    response
}

/// A sentence in the middle of an area with nothing else to show.
pub fn message(ui: &mut Ui, t: &Tokens, text: &str) {
    ui.centered_and_justified(|ui| {
        ui.label(RichText::new(text).color(t.muted));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mark_stops_at_the_ends() {
        assert_eq!(moved(ListKey::Previous, 0, 3), 0);
        assert_eq!(moved(ListKey::Next, 2, 3), 2);
        assert_eq!(moved(ListKey::Next, 0, 3), 1);
        assert_eq!(moved(ListKey::Last, 0, 3), 2);
        assert_eq!(moved(ListKey::First, 2, 3), 0);
        assert_eq!(moved(ListKey::Next, 9, 0), 0);
        assert_eq!(moved(ListKey::Choose, 9, 3), 2);
    }
}
