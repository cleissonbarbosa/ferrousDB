//! The SQL editor.

pub mod complete;
pub mod highlight;
pub mod statements;

use std::{ops::Range, sync::Arc};

use egui::{
    epaint::text::{LayoutJob, TextFormat},
    pos2,
    text::{CCursor, CCursorRange},
    vec2, Align2, Color32, EventFilter, Galley, Id, Key, Modifiers, Order, Rect, Stroke,
    StrokeKind, TextBuffer, Ui,
};

use crate::theme::{self, Tokens};
use complete::{Catalog, Completion};
use highlight::Kind;

const GUTTER: f32 = 52.0;
const LINE_HEIGHT: f32 = 23.0;
/// Width of the end of a line, when it is selected.
const LINE_END: f32 = 6.0;
const POPUP_ROW: f32 = 26.0;
const POPUP_WIDTH: f32 = 320.0;

#[derive(Default)]
pub struct EditorState {
    pub text: String,
    popup: Option<Popup>,
    /// Cursor position, in characters, where the person closed the popup.
    dismissed: Option<usize>,
    /// Whether the person asked for completions at the cursor.
    asked: bool,
    cache: Option<Cache>,
    /// Counts the changes to the text.
    version: u64,
    /// The text, the place and the way completions were last worked out for.
    completed: Option<(u64, usize, bool)>,
    /// Where the cursor is, in characters.
    cursor: usize,
    /// What is selected, in characters.
    selection: Range<usize>,
    /// What has to be selected and brought into view, in characters.
    go: Option<Range<usize>>,
    /// Where the last run failed, in bytes, until the text changes.
    error: Option<Range<usize>>,
    /// Frames left to put the keyboard in the editor. The click that asked for
    /// it can take it away in the same frame.
    focus: u8,
    id: Option<Id>,
}

/// What is worked out from the text, kept while it stays the same.
struct Cache {
    text: String,
    dark: bool,
    job: LayoutJob,
    statements: Vec<Range<usize>>,
}

struct Popup {
    cursor: usize,
    completion: Completion,
    chosen: usize,
    /// Where it is on the screen, once it has been shown.
    rect: Option<Rect>,
}

impl EditorState {
    pub fn with_text(text: &str) -> Self {
        EditorState {
            text: text.to_string(),
            ..Default::default()
        }
    }

    /// Puts the keyboard in the editor.
    pub fn focus(&mut self) {
        self.focus = 3;
    }

    /// Takes back a call to `focus` that was not answered yet.
    pub fn cancel_focus(&mut self) {
        self.focus = 0;
    }

    /// The widget that takes the keyboard, once it has been shown.
    pub fn id(&self) -> Option<Id> {
        self.id
    }

    pub fn popup_items(&self) -> Vec<&str> {
        let items = self.popup.iter().flat_map(|popup| &popup.completion.items);
        items.map(|item| item.text.as_str()).collect()
    }

    /// What is selected, in bytes, if anything but spaces is.
    pub fn selected(&self) -> Option<Range<usize>> {
        let range =
            byte_at(&self.text, self.selection.start)..byte_at(&self.text, self.selection.end);
        (!self.text[range.clone()].trim().is_empty()).then_some(range)
    }

    pub fn statement_count(&self) -> usize {
        match &self.cache {
            Some(cache) if cache.text == self.text => cache.statements.len(),
            _ => statements::statements(&self.text).len(),
        }
    }

    /// Where the cursor is, in bytes.
    pub fn cursor(&self) -> usize {
        byte_at(&self.text, self.cursor)
    }

    /// Selects a part of the text, in bytes, and shows it.
    pub fn select(&mut self, range: Range<usize>) {
        let chars = |place: usize| {
            let place = place.min(self.text.len());
            self.text
                .get(..place)
                .map_or(0, |before| before.chars().count())
        };
        self.go = Some(chars(range.start)..chars(range.end));
        self.focus();
    }

    /// Marks where the last run failed, in bytes.
    pub fn mark_error(&mut self, range: Option<Range<usize>>) {
        self.error = range.filter(|range| self.text.get(range.clone()).is_some());
    }

    pub fn error(&self) -> Option<Range<usize>> {
        self.error.clone()
    }

    /// Shows what can be written at the cursor.
    pub fn ask_completions(&mut self) {
        self.asked = true;
        self.dismissed = None;
        self.focus();
    }

    /// Makes the selected lines comments, or not comments anymore.
    pub fn toggle_comment(&mut self) {
        let selection = toggle_comment(&mut self.text, self.selection.clone());
        self.go = Some(selection);
        self.focus();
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
    state.id = Some(id);
    if state.focus > 0 {
        ui.memory_mut(|memory| memory.request_focus(id));
    }
    // The popup's keys are taken before the text field sees them.
    popup_keys(ui, id, state);
    let gone = state.go.take();
    if let Some(range) = &gone {
        let mut field = egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
        let range = CCursorRange::two(CCursor::new(range.start), CCursor::new(range.end));
        field.cursor.set_char_range(Some(range));
        field.store(ui.ctx(), id);
    }

    let outer = ui.available_rect_before_wrap();
    ui.painter().rect_filled(outer, 0.0, t.surface);
    let EditorState {
        text,
        cache,
        error,
        version,
        ..
    } = state;
    let dark = ui.visuals().dark_mode;
    let mut layouter = |ui: &Ui, buffer: &dyn TextBuffer, _wrap: f32| -> Arc<Galley> {
        let sql = buffer.as_str();
        let same = matches!(cache, Some(cache) if cache.text == sql);
        if !same {
            // What was there is not anymore.
            *error = None;
            *version += 1;
        }
        if !same || !matches!(cache, Some(cache) if cache.dark == dark) {
            *cache = Some(Cache {
                text: sql.to_string(),
                dark,
                job: colored(sql, t),
                statements: statements::statements(sql),
            });
        }
        let job = cache.as_ref().expect("filled above").job.clone();
        ui.fonts_mut(|fonts| fonts.layout_job(job))
    };

    let mut behind = None;
    let scroll = egui::ScrollArea::both()
        .id_salt("sql_scroll")
        .auto_shrink([false, false])
        // The default minimum would push it over what is below.
        .min_scrolled_height(0.0)
        .show(ui, |ui| {
            behind = Some(ui.painter().add(egui::Shape::Noop));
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
                .hint_text(tr!("Digite um comando SQL", "Type an SQL statement"))
                .layouter(&mut layouter)
                .show(ui);
            let accessible = output.response.response.clone();
            accessible.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::accesskit::Role::MultilineTextInput,
                    true,
                    tr!("Comando SQL", "SQL statement"),
                )
            });
            if gone.is_some() {
                let cursor = output.cursor_range.map(|range| range.primary);
                if let Some(cursor) = cursor {
                    let rect = output.galley.pos_from_cursor(cursor);
                    let rect = rect.translate(output.galley_pos.to_vec2());
                    ui.scroll_to_rect(rect.expand(LINE_HEIGHT), None);
                }
            }
            // The gutter is drawn over what is scrolled to the side.
            (output, ui.clip_rect(), ui.painter().clone())
        });
    let (output, clip, painter) = scroll.inner;

    let range = output.cursor_range;
    let active_line = range.map(|r| {
        let idx = usize::from(r.primary.index);
        state.text.chars().take(idx).filter(|&c| c == '\n').count()
    });
    if let Some(range) = range {
        let chars = range.as_sorted_char_range();
        state.selection = usize::from(chars.start)..usize::from(chars.end);
        state.cursor = usize::from(range.primary.index);
        if chars.start == chars.end {
            if let (Some(behind), Some(line_idx)) = (behind, active_line) {
                if let Some(row) = output.galley.rows.get(line_idx) {
                    let top = output.galley_pos.y + row.pos.y;
                    let band = Rect::from_min_max(
                        pos2(clip.left() + GUTTER, top),
                        pos2(clip.right(), top + LINE_HEIGHT),
                    );
                    painter.set(behind, egui::Shape::rect_filled(band, 0.0, t.surface_alt));
                }
            }
        }
    } else if let Some(behind) = behind {
        // It is what would run, so it is shown without the keyboard as well.
        let rects = selection_rects(&output, &state.selection);
        let fill = |rect| egui::Shape::rect_filled(rect, 0.0, t.selection);
        let shapes = rects.into_iter().map(fill).collect();
        painter.set(behind, egui::Shape::Vec(shapes));
    }
    marks(&painter, t, state, &output);
    gutter(&painter, t, clip, state, &output, active_line);

    let focused = output.response.has_focus();
    if state.focus > 0 {
        if !focused {
            // Losing the keyboard, it lost what was selected too.
            state.go = state.go.take().or(gone);
        }
        if ui.memory(|memory| memory.top_modal_layer().is_some()) {
            // While a dialog is closing, nothing behind it can take the
            // keyboard.
        } else if focused {
            state.focus = 0;
        } else {
            state.focus -= 1;
            ui.ctx().request_repaint();
        }
    }
    let cursor = range
        .and_then(|range| range.single())
        .map(|cursor| usize::from(cursor.index));
    // The press that picks a suggestion takes the keyboard from the text.
    let rect = state.popup.as_ref().and_then(|popup| popup.rect);
    let picking = rect.is_some_and(|rect| {
        ui.input(|i| {
            i.pointer
                .interact_pos()
                .is_some_and(|pos| rect.contains(pos))
        })
    });
    if focused || !picking {
        update_popup(state, catalog, cursor.filter(|_| focused));
    }
    if let Some(cursor) = state.popup.as_ref().map(|popup| popup.cursor) {
        let at = output.galley.pos_from_cursor(CCursor::new(cursor));
        let below = output.galley_pos + vec2(at.left(), at.bottom());
        if let Some(clicked) = show_popup(ui, t, state, below) {
            accept(state, clicked);
            ui.ctx().request_repaint();
        }
    }
    cursor.map(|cursor| place(&state.text, cursor))
}

/// Where a selection, in characters, is on the screen.
fn selection_rects(
    output: &egui::text_edit::TextEditOutput,
    selection: &Range<usize>,
) -> Vec<Rect> {
    let mut rects = Vec::new();
    let mut first = 0;
    for row in &output.galley.rows {
        let next = first + usize::from(row.char_count_including_newline());
        let (from, to) = (selection.start.max(first), selection.end.min(next));
        if from < to {
            let left = output.galley.pos_from_cursor(CCursor::new(from));
            // A line selected to its end has what ends it selected as well.
            let right = if to < next || !row.ends_with_newline {
                output.galley.pos_from_cursor(CCursor::new(to)).left()
            } else {
                row.pos.x + row.size.x + LINE_END
            };
            let rect = Rect::from_x_y_ranges(left.left()..=right, left.y_range());
            rects.push(rect.translate(output.galley_pos.to_vec2()));
        }
        first = next;
    }
    rects
}

/// Underlines where the last run failed.
fn marks(
    painter: &egui::Painter,
    t: &Tokens,
    state: &EditorState,
    output: &egui::text_edit::TextEditOutput,
) {
    let Some(error) = &state.error else {
        return;
    };
    let place = |byte: usize| {
        let chars = state.text[..byte].chars().count();
        let rect = output.galley.pos_from_cursor(CCursor::new(chars));
        rect.translate(output.galley_pos.to_vec2())
    };
    let (from, to) = (place(error.start), place(error.end));
    // Something on more than one line is marked where it starts.
    let same_line = (from.top() - to.top()).abs() < 1.0;
    let right = if same_line {
        to.left()
    } else {
        from.left() + 40.0
    };
    let y = from.bottom() - 2.0;
    painter.line_segment(
        [pos2(from.left(), y), pos2(right.max(from.left() + 8.0), y)],
        Stroke::new(2.0, t.danger),
    );
}

/// The numbers of the lines. The statement that would run has a bar beside
/// it, when there are others; the line that failed has its number in red.
fn gutter(
    painter: &egui::Painter,
    t: &Tokens,
    clip: Rect,
    state: &EditorState,
    output: &egui::text_edit::TextEditOutput,
    active_line: Option<usize>,
) {
    let left = clip.left();
    let gutter = Rect::from_x_y_ranges(left..=left + GUTTER, clip.y_range());
    painter.rect_filled(gutter, 0.0, t.surface_alt);
    let edge = painter.round_to_pixel_center(gutter.right() - 0.5);
    painter.vline(edge, gutter.y_range(), Stroke::new(1.0, t.line));
    let line = |place: usize| statements::line_of(&state.text, place) - 1;
    let wrong = state.error.as_ref().map(|error| line(error.start));
    let current = state.cache.as_ref().and_then(|cache| {
        if cache.statements.len() < 2 || state.selected().is_some() {
            return None;
        }
        let at = statements::at(&cache.text, &cache.statements, state.cursor())?;
        let range = &cache.statements[at];
        Some(line(range.start)..=line(range.end.saturating_sub(1)))
    });
    for (index, row) in output.galley.rows.iter().enumerate() {
        let top = output.galley_pos.y + row.pos.y;
        if top + LINE_HEIGHT < gutter.top() || top > gutter.bottom() {
            continue;
        }
        if current.as_ref().is_some_and(|lines| lines.contains(&index)) {
            let bar = Rect::from_min_size(pos2(gutter.right() - 4.0, top), vec2(2.5, LINE_HEIGHT));
            painter.rect_filled(bar, 1.0, t.accent);
        }
        let color = if wrong == Some(index) {
            t.danger
        } else if active_line == Some(index) {
            t.ink
        } else {
            t.muted
        };
        // The same format as the text, so number and line share a baseline.
        let mut job = LayoutJob::default();
        job.append(&(index + 1).to_string(), 0.0, code_format(color));
        let number = painter.layout_job(job);
        let right = left + GUTTER - 14.0 - number.size().x;
        painter.galley(pos2(right, top), number, color);
    }
}

fn place(text: &str, cursor: usize) -> CursorPlace {
    let before: String = text.chars().take(cursor).collect();
    let line = before.matches('\n').count() + 1;
    let column = before.chars().rev().take_while(|&c| c != '\n').count() + 1;
    CursorPlace { line, column }
}

/// SQL with its words in their colors.
pub fn colored(sql: &str, t: &Tokens) -> LayoutJob {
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

fn code_format(color: Color32) -> TextFormat {
    TextFormat {
        font_id: theme::mono(),
        line_height: Some(LINE_HEIGHT),
        color,
        ..Default::default()
    }
}

/// Handles the keys of an open popup.
fn popup_keys(ui: &Ui, id: Id, state: &mut EditorState) {
    if !ui.memory(|memory| memory.has_focus(id)) {
        return;
    }
    let Some(popup) = state.popup.as_mut() else {
        return;
    };
    let count = popup.completion.items.len();
    let pressed = |key| ui.input_mut(|i| i.consume_key(Modifiers::NONE, key));
    if pressed(Key::Escape) {
        state.dismissed = Some(popup.cursor);
        state.popup = None;
        state.asked = false;
        return;
    }
    if pressed(Key::ArrowDown) {
        popup.chosen = (popup.chosen + 1) % count;
    }
    if pressed(Key::ArrowUp) {
        popup.chosen = (popup.chosen + count - 1) % count;
    }
    if pressed(Key::Enter) || pressed(Key::Tab) {
        let chosen = popup.chosen;
        accept(state, chosen);
    }
}

/// Writes a suggestion where the cursor is.
fn accept(state: &mut EditorState, chosen: usize) {
    let Some(popup) = state.popup.take() else {
        return;
    };
    let Some(item) = popup.completion.items.get(chosen) else {
        return;
    };
    let word = item.written();
    let chars = popup.completion.prefix_chars;
    let cursor = complete::accept(&mut state.text, popup.cursor, chars, &word);
    state.dismissed = Some(cursor);
    state.asked = false;
    state.go = Some(cursor..cursor);
    state.focus();
}

fn update_popup(state: &mut EditorState, catalog: &Catalog, cursor: Option<usize>) {
    if cursor.is_some() && state.dismissed != cursor {
        state.dismissed = None;
    }
    let cursor = cursor.filter(|&cursor| state.dismissed != Some(cursor) && state.go.is_none());
    let now = cursor.map(|cursor| (state.version, cursor, state.asked));
    if now.is_some() && now == state.completed {
        // Nothing to work out again.
        return;
    }
    state.completed = now;
    let found = cursor.and_then(|cursor| {
        // What was asked for stays while the word goes on being typed.
        let found = complete::completion(&state.text, cursor, catalog, state.asked)?;
        Some((cursor, found))
    });
    if found.is_none() && state.go.is_none() {
        state.asked = false;
    }
    state.popup = found.map(|(cursor, completion)| {
        let chosen = match &state.popup {
            Some(old) if old.completion.items == completion.items => old.chosen,
            _ => 0,
        };
        let rect = state.popup.as_ref().and_then(|popup| popup.rect);
        Popup {
            cursor,
            completion,
            chosen,
            rect,
        }
    });
}

/// Shows the suggestions. Returns the one that was clicked.
fn show_popup(ui: &Ui, t: &Tokens, state: &mut EditorState, below: egui::Pos2) -> Option<usize> {
    let popup = state.popup.as_mut()?;
    let items = &popup.completion.items;
    let size = vec2(POPUP_WIDTH, items.len() as f32 * POPUP_ROW);
    let id = ui.scope_id().with("sql_popup");
    let mut clicked = None;
    let mut chosen = popup.chosen;
    let area = egui::Area::new(id)
        .order(Order::Foreground)
        .fixed_pos(below + vec2(0.0, 4.0))
        .constrain(true)
        .show(ui.ctx(), |ui| {
            let inner_pad = 4.0;
            let (rect, _) =
                ui.allocate_exact_size(size + vec2(0.0, inner_pad * 2.0), egui::Sense::hover());
            let shadow = egui::Shadow {
                offset: [0, 4],
                blur: 14,
                spread: 0,
                color: t.shadow,
            };
            ui.painter()
                .add(shadow.as_shape(rect, egui::CornerRadius::same(6)));
            ui.painter().rect_filled(rect, 6.0, t.surface);
            for (index, item) in items.iter().enumerate() {
                let top = rect.top() + inner_pad + index as f32 * POPUP_ROW;
                let row = Rect::from_x_y_ranges(rect.x_range(), top..=top + POPUP_ROW);
                let response = ui.interact(row, id.with(index), egui::Sense::CLICK);
                response.widget_info(|| {
                    let role = egui::accesskit::Role::ListBoxOption;
                    egui::WidgetInfo::selected(role, true, index == chosen, &item.text)
                });
                if response.hovered() && ui.input(|i| i.pointer.is_moving()) {
                    chosen = index;
                }
                if response.clicked() {
                    clicked = Some(index);
                }
                let painter = ui.painter();
                if index == chosen {
                    painter.rect_filled(row.shrink2(vec2(4.0, 1.0)), 4.0, t.selection);
                }
                let y = row.center().y;
                painter.text(
                    pos2(row.left() + 12.0, y),
                    Align2::LEFT_CENTER,
                    &item.text,
                    theme::mono(),
                    t.ink,
                );
                if !item.note.is_empty() {
                    let ng = painter.layout_no_wrap(item.note.clone(), theme::tiny(), t.muted);
                    let pw = ng.size().x + 10.0;
                    let badge = Rect::from_center_size(
                        pos2(row.right() - 10.0 - pw / 2.0, y),
                        vec2(pw, 17.0),
                    );
                    painter.rect_filled(badge, 4.0, t.badge_fill);
                    painter.galley(badge.center() - ng.size() / 2.0, ng, t.muted);
                }
            }
            ui.painter().rect_stroke(
                rect,
                6.0,
                Stroke::new(1.0, t.line.lerp_to_gamma(t.muted, 0.35)),
                StrokeKind::Inside,
            );
            rect
        });
    popup.chosen = chosen;
    popup.rect = Some(area.inner);
    clicked
}

/// Makes the lines of a selection, in characters, comments; or, when they all
/// are, not comments anymore. Returns the selection of the same lines.
fn toggle_comment(text: &mut String, selection: Range<usize>) -> Range<usize> {
    let (start, end) = (byte_at(text, selection.start), byte_at(text, selection.end));
    let first = text[..start].rfind('\n').map_or(0, |at| at + 1);
    // A selection that ends at the start of a line leaves it out.
    let end = if end > start && text[..end].ends_with('\n') {
        end - 1
    } else {
        end
    };
    let last = text[end..].find('\n').map_or(text.len(), |at| end + at);
    let lines: Vec<&str> = text[first..last].split('\n').collect();
    let is_comment = |line: &&str| line.trim_start().starts_with("--");
    let is_blank = |line: &&str| line.trim().is_empty();
    let all =
        lines.iter().all(|line| is_comment(line) || is_blank(line)) && lines.iter().any(is_comment);
    let alone = lines.len() == 1;
    let changed: Vec<String> = (lines.iter())
        .map(|line| {
            if all {
                let at = line.len() - line.trim_start().len();
                let rest = line[at..].strip_prefix("--").unwrap_or(&line[at..]);
                let rest = rest.strip_prefix(' ').unwrap_or(rest);
                format!("{}{rest}", &line[..at])
            } else if is_blank(line) && !alone {
                line.to_string()
            } else {
                format!("-- {line}")
            }
        })
        .collect();
    let changed = changed.join("\n");
    let chars = text[..first].chars().count();
    let length = changed.chars().count();
    text.replace_range(first..last, &changed);
    if selection.is_empty() {
        // The cursor goes to the end of its line.
        chars + length..chars + length
    } else {
        chars..chars + length
    }
}

fn byte_at(text: &str, chars: usize) -> usize {
    text.char_indices()
        .nth(chars)
        .map_or(text.len(), |(at, _)| at)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Toggles the lines between the two `|`.
    fn toggled(marked: &str) -> String {
        let parts: Vec<&str> = marked.split('|').collect();
        let count = |text: &str| text.chars().count();
        let start = count(parts[0]);
        let end = start + if parts.len() > 2 { count(parts[1]) } else { 0 };
        let mut text = parts.concat();
        let selection = toggle_comment(&mut text, start..end);
        assert!(selection.end <= count(&text));
        text
    }

    #[test]
    fn lines_become_comments_and_back() {
        assert_eq!(toggled("SELECT| 1"), "-- SELECT 1");
        assert_eq!(toggled("-- SELECT| 1"), "SELECT 1");
        assert_eq!(toggled("a\n|b\nç|\nd"), "a\n-- b\n-- ç\nd");
        assert_eq!(toggled("a\n|-- b\n--ç|\nd"), "a\nb\nç\nd");
        assert_eq!(toggled("|a\n-- b|"), "-- a\n-- -- b", "not all were");
        assert_eq!(toggled("|a\n\nb|"), "-- a\n\n-- b", "blank lines stay");
        assert_eq!(toggled("|a\n|b"), "-- a\nb");
        assert_eq!(toggled("  |-- a"), "  a");
        assert_eq!(toggled("|"), "-- ");
    }

    #[test]
    fn selections_are_told_in_bytes() {
        let mut state = EditorState::with_text("ção SELECT");
        state.selection = 4..10;
        assert_eq!(
            state.selected().map(|range| &state.text[range]),
            Some("SELECT")
        );
        state.selection = 3..4;
        assert_eq!(state.selected(), None, "only a space");
        state.selection = 0..0;
        state.cursor = 3;
        assert_eq!(state.cursor(), "ção".len());
        state.select("ção ".len()..99);
        assert_eq!(state.go, Some(4..10));
        state.mark_error(Some(1..2));
        assert_eq!(state.error(), None, "in the middle of a character");
    }

    #[test]
    fn the_place_counts_lines_and_characters_from_one() {
        assert_eq!(place("", 0), CursorPlace { line: 1, column: 1 });
        assert_eq!(place("ação\nb", 4), CursorPlace { line: 1, column: 5 });
        assert_eq!(place("ação\nb", 6), CursorPlace { line: 2, column: 2 });
    }
}
