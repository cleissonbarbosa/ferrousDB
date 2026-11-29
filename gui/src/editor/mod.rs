//! The SQL editor.

pub mod complete;
pub mod highlight;

use std::sync::Arc;

use egui::{
    epaint::text::{LayoutJob, TextFormat},
    pos2,
    text::{CCursor, CCursorRange},
    vec2, Align2, Color32, EventFilter, Galley, Id, Key, Modifiers, Order, Rect, Stroke,
    StrokeKind, TextBuffer, Ui,
};

use crate::theme::{self, Tokens};
use complete::{Catalog, Suggestion};
use highlight::Kind;

const GUTTER: f32 = 52.0;
const LINE_HEIGHT: f32 = 23.0;
const POPUP_ROW: f32 = 26.0;
const POPUP_WIDTH: f32 = 300.0;

#[derive(Default)]
pub struct EditorState {
    pub text: String,
    popup: Option<Popup>,
    /// Cursor position, in characters, where the person closed the popup.
    dismissed: Option<usize>,
    cache: Option<(String, bool, LayoutJob)>,
}

struct Popup {
    cursor: usize,
    prefix_chars: usize,
    items: Vec<Suggestion>,
    chosen: usize,
}

impl EditorState {
    pub fn with_text(text: &str) -> Self {
        EditorState {
            text: text.to_string(),
            ..Default::default()
        }
    }

    pub fn popup_items(&self) -> Vec<&str> {
        let items = self.popup.iter().flat_map(|popup| &popup.items);
        items.map(|item| item.text.as_str()).collect()
    }
}

/// Where the text cursor is, from 1: line and column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorPlace {
    pub line: usize,
    pub column: usize,
}

pub fn show(ui: &mut Ui, state: &mut EditorState, catalog: &Catalog) -> Option<CursorPlace> {
    let t = Tokens::of(ui);
    let id = ui.scope_id().with("sql");
    // The popup's keys are taken before the text field sees them.
    let accepted = popup_keys(ui, id, state);

    let outer = ui.available_rect_before_wrap();
    ui.painter().rect_filled(outer, 0.0, t.surface);
    let EditorState { text, cache, .. } = state;
    let dark = ui.visuals().dark_mode;
    let mut layouter = |ui: &Ui, buffer: &dyn TextBuffer, _wrap: f32| -> Arc<Galley> {
        let sql = buffer.as_str();
        let fresh = matches!(cache, Some((cached, mode, _)) if cached == sql && *mode == dark);
        if !fresh {
            *cache = Some((sql.to_string(), dark, color(sql, t)));
        }
        let job = cache.as_ref().expect("filled above").2.clone();
        ui.fonts_mut(|fonts| fonts.layout_job(job))
    };

    let scroll = egui::ScrollArea::both()
        .id_salt("sql_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let output = egui::TextEdit::multiline(text)
                .id(id)
                .frame(egui::Frame::NONE.inner_margin(egui::Margin {
                    left: GUTTER as i8 + 4,
                    right: 12,
                    top: 10,
                    bottom: 10,
                }))
                .desired_width(f32::INFINITY)
                .min_size(ui.available_size())
                .event_filter(EventFilter {
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                    // Tab leaves the editor: the keyboard is never trapped.
                    tab: false,
                })
                .hint_text("Digite um comando SQL")
                .layouter(&mut layouter)
                .show(ui);
            let accessible = output.response.response.clone();
            accessible.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::accesskit::Role::MultilineTextInput,
                    true,
                    "Comando SQL",
                )
            });
            line_numbers(ui, t, &output.galley, output.galley_pos);
            output
        });
    let mut output = scroll.inner;

    if let Some(cursor) = accepted {
        let range = CCursorRange::one(CCursor::new(cursor));
        output.state.cursor.set_char_range(Some(range));
        output.state.store(ui.ctx(), id);
        ui.ctx().request_repaint();
    }

    let focused = output.response.has_focus();
    let cursor = output
        .cursor_range
        .and_then(|range| range.single())
        .map(|cursor| usize::from(cursor.index));
    update_popup(
        state,
        catalog,
        cursor.filter(|_| focused && accepted.is_none()),
    );
    if let Some(cursor) = cursor {
        let at = output.galley.pos_from_cursor(CCursor::new(cursor));
        show_popup(
            ui,
            t,
            state,
            output.galley_pos + vec2(at.left(), at.bottom()),
        );
        Some(place(&state.text, cursor))
    } else {
        None
    }
}

fn place(text: &str, cursor: usize) -> CursorPlace {
    let before: String = text.chars().take(cursor).collect();
    let line = before.matches('\n').count() + 1;
    let column = before.chars().rev().take_while(|&c| c != '\n').count() + 1;
    CursorPlace { line, column }
}

fn color(sql: &str, t: &Tokens) -> LayoutJob {
    let mut job = LayoutJob::default();
    for piece in highlight::pieces(sql) {
        let color = match piece.kind {
            Kind::Keyword => t.accent,
            Kind::Text => t.inserted,
            Kind::Number => t.edited,
            Kind::Comment => t.muted,
            Kind::Plain => t.ink,
        };
        job.append(&sql[piece.range], 0.0, code_format(color));
    }
    job
}

fn line_numbers(ui: &Ui, t: &Tokens, galley: &Galley, origin: egui::Pos2) {
    let left = ui.clip_rect().left();
    let gutter = Rect::from_x_y_ranges(left..=left + GUTTER, ui.clip_rect().y_range());
    ui.painter().rect_filled(gutter, 0.0, t.surface);
    for (index, row) in galley.rows.iter().enumerate() {
        let top = origin.y + row.pos.y;
        if top + LINE_HEIGHT < gutter.top() || top > gutter.bottom() {
            continue;
        }
        // The same format as the text, so number and line share a baseline.
        let mut job = LayoutJob::default();
        job.append(&(index + 1).to_string(), 0.0, code_format(t.muted));
        let number = ui.painter().layout_job(job);
        let right = left + GUTTER - 14.0 - number.size().x;
        ui.painter().galley(pos2(right, top), number, t.muted);
    }
}

fn code_format(color: Color32) -> TextFormat {
    TextFormat {
        font_id: theme::mono(),
        line_height: Some(LINE_HEIGHT),
        color,
        ..Default::default()
    }
}

/// Handles the keys of an open popup. Returns the new cursor if a suggestion
/// was accepted.
fn popup_keys(ui: &Ui, id: Id, state: &mut EditorState) -> Option<usize> {
    if !ui.memory(|memory| memory.has_focus(id)) {
        return None;
    }
    let popup = state.popup.as_mut()?;
    let count = popup.items.len();
    let pressed = |key| ui.input_mut(|i| i.consume_key(Modifiers::NONE, key));
    if pressed(Key::Escape) {
        state.dismissed = Some(popup.cursor);
        state.popup = None;
        return None;
    }
    if pressed(Key::ArrowDown) {
        popup.chosen = (popup.chosen + 1) % count;
    }
    if pressed(Key::ArrowUp) {
        popup.chosen = (popup.chosen + count - 1) % count;
    }
    if pressed(Key::Enter) || pressed(Key::Tab) {
        let popup = state.popup.take()?;
        let word = &popup.items[popup.chosen].text;
        let cursor = complete::accept(&mut state.text, popup.cursor, popup.prefix_chars, word);
        state.dismissed = Some(cursor);
        return Some(cursor);
    }
    None
}

fn update_popup(state: &mut EditorState, catalog: &Catalog, cursor: Option<usize>) {
    if cursor.is_some() && state.dismissed != cursor {
        state.dismissed = None;
    }
    let cursor = cursor.filter(|&cursor| state.dismissed != Some(cursor));
    let found = cursor.and_then(|cursor| {
        // Nothing opens on its own over text that was not just typed into.
        let prefix = complete::prefix(&state.text, cursor)?;
        let items = complete::suggestions(prefix, catalog);
        (!items.is_empty()).then(|| (cursor, prefix.chars().count(), items))
    });
    state.popup = found.map(|(cursor, prefix_chars, items)| {
        let chosen = match &state.popup {
            Some(old) if old.items == items => old.chosen,
            _ => 0,
        };
        Popup {
            cursor,
            prefix_chars,
            items,
            chosen,
        }
    });
}

fn show_popup(ui: &Ui, t: &Tokens, state: &mut EditorState, below: egui::Pos2) {
    let Some(popup) = &state.popup else {
        return;
    };
    let size = vec2(POPUP_WIDTH, popup.items.len() as f32 * POPUP_ROW);
    egui::Area::new(ui.scope_id().with("sql_popup"))
        .order(Order::Foreground)
        .fixed_pos(below + vec2(0.0, 4.0))
        .constrain(true)
        .interactable(false)
        .show(ui.ctx(), |ui| {
            let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, 3.0, t.surface);
            for (index, item) in popup.items.iter().enumerate() {
                let top = rect.top() + index as f32 * POPUP_ROW;
                let row = Rect::from_x_y_ranges(rect.x_range(), top..=top + POPUP_ROW);
                if index == popup.chosen {
                    painter.rect_filled(row.shrink(1.0), 2.0, t.selection);
                }
                let text = |x: f32, align, text: &str, color: Color32| {
                    painter.text(pos2(x, row.center().y), align, text, theme::mono(), color);
                };
                text(row.left() + 10.0, Align2::LEFT_CENTER, &item.text, t.ink);
                painter.text(
                    pos2(row.right() - 10.0, row.center().y),
                    Align2::RIGHT_CENTER,
                    &item.note,
                    theme::small(),
                    t.muted,
                );
            }
            painter.rect_stroke(rect, 3.0, Stroke::new(1.0, t.muted), StrokeKind::Inside);
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_place_counts_lines_and_characters_from_one() {
        assert_eq!(place("", 0), CursorPlace { line: 1, column: 1 });
        assert_eq!(place("ação\nb", 4), CursorPlace { line: 1, column: 5 });
        assert_eq!(place("ação\nb", 6), CursorPlace { line: 2, column: 2 });
    }
}
