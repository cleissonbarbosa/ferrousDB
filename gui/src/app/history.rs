//! What was run before, to be found and used again.

use egui::{
    accesskit::Role, pos2, text::LayoutJob, text::TextWrapping, vec2, Align2, Frame, Id, Key,
    Margin, Modifiers, Rect, RichText, Sense, Stroke, Ui, WidgetInfo,
};

use super::widgets::{moved, primary, ListKey};
use crate::{
    format::{ago, duration},
    library::Run,
    theme::{self, Tokens},
};

const ROW: f32 = 46.0;

#[derive(Default)]
pub struct HistoryState {
    wanted: String,
    at: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Use(String),
    Clear,
    Close,
}

/// Shows the history. `now` is in seconds since 1970.
pub fn show(
    ui: &Ui,
    state: &mut HistoryState,
    runs: &[Run],
    now: u64,
    fresh: bool,
) -> Option<Answer> {
    let t = Tokens::of(ui);
    let window = ui.ctx().content_rect().size();
    let width = (window.x - 120.0).clamp(320.0, 900.0);
    let height = (window.y - 240.0).clamp(120.0, 520.0);
    let mut answer = None;
    let frame = Frame::popup(ui.style()).inner_margin(Margin::same(20));
    let modal = egui::Modal::new(Id::unique("history")).frame(frame);
    let modal = modal.show(ui.ctx(), |ui| {
        ui.set_width(width);
        ui.spacing_mut().item_spacing = vec2(8.0, 10.0);
        ui.label(RichText::new(tr!("Histórico", "History")).font(theme::strong()));

        // The arrows go through the list without leaving the field.
        let field_id = ui.scope_id().with("wanted");
        let list_key = ui
            .memory(|memory| memory.has_focus(field_id))
            .then(|| arrow(ui))
            .flatten();
        let field = egui::TextEdit::singleline(&mut state.wanted)
            .id(field_id)
            .hint_text(RichText::new(tr!("Buscar no histórico", "Find in history")).color(t.muted))
            .align(Align2::LEFT_CENTER)
            .desired_width(f32::INFINITY)
            .show(ui)
            .response;
        field.widget_info(|| {
            let label = tr!("Buscar no histórico", "Find in history");
            WidgetInfo::labeled(Role::SearchInput, true, label)
        });
        let field = field.response;
        if fresh {
            field.request_focus();
        }
        if field.changed() {
            state.at = 0;
        }
        let wanted = state.wanted.to_lowercase();
        let found: Vec<&Run> = (runs.iter())
            .filter(|run| run.sql.to_lowercase().contains(&wanted))
            .collect();
        if let Some(key) = list_key {
            state.at = moved(key, state.at, found.len());
        }
        state.at = state.at.min(found.len().saturating_sub(1));
        let entered = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));

        let reveal = list_key.is_some().then_some(state.at);
        if let Some(chosen) = list(ui, t, &found, state, now, height, reveal) {
            answer = Some(Answer::Use(chosen));
        }
        ui.horizontal(|ui| {
            let marked = found.get(state.at);
            let using = primary(ui, t, tr!("Usar", "Use"), marked.is_some()).clicked();
            if let Some(run) = marked.filter(|_| using || entered) {
                answer = Some(Answer::Use(run.sql.clone()));
            } else if entered {
                field.request_focus();
            }
            let clear = egui::Button::new(tr!("Limpar histórico", "Clear history"));
            if ui.add_enabled(!runs.is_empty(), clear).clicked() {
                answer = Some(Answer::Clear);
            }
            if ui.button(tr!("Fechar", "Close")).clicked() {
                answer = Some(Answer::Close);
            }
        });
    });
    if answer.is_none() && modal.should_close() {
        answer = Some(Answer::Close);
    }
    answer
}

fn arrow(ui: &Ui) -> Option<ListKey> {
    let pressed = |key| ui.input_mut(|i| i.consume_key(Modifiers::NONE, key));
    if pressed(Key::ArrowDown) {
        Some(ListKey::Next)
    } else if pressed(Key::ArrowUp) {
        Some(ListKey::Previous)
    } else {
        None
    }
}

/// The runs found, and all of the one that is marked. Returns the one that
/// was picked with two clicks.
fn list(
    ui: &mut Ui,
    t: &Tokens,
    found: &[&Run],
    state: &mut HistoryState,
    now: u64,
    height: f32,
    reveal: Option<usize>,
) -> Option<String> {
    let mut picked = None;
    let (area, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    let border = Stroke::new(1.0, t.line);
    ui.painter()
        .rect_stroke(area, 0.0, border, egui::StrokeKind::Inside);
    if found.is_empty() {
        let text = if state.wanted.is_empty() {
            tr!(
                "Nada foi executado neste banco ainda.",
                "Nothing has been run in this database yet."
            )
        } else {
            tr!(
                "Nada no histórico tem este texto.",
                "Nothing in the history has this text."
            )
        };
        let color = t.muted;
        ui.painter().text(
            area.center(),
            Align2::CENTER_CENTER,
            text,
            theme::body(),
            color,
        );
        return None;
    }
    // In a narrow window there is only the list.
    let split = if area.width() > 560.0 {
        area.left() + (0.5 * area.width()).round()
    } else {
        area.right()
    };
    let left = Rect::from_x_y_ranges(area.left()..=split, area.y_range()).shrink(1.0);
    let mut inside = ui.new_child(egui::UiBuilder::new().max_rect(left));
    inside.set_clip_rect(left);
    inside.spacing_mut().item_spacing = vec2(0.0, 0.0);
    let mut scroll = egui::ScrollArea::vertical()
        .id_salt("history_list")
        .auto_shrink([false, false]);
    if let Some(at) = reveal {
        let middle = at as f32 * ROW - 0.5 * (left.height() - ROW);
        scroll = scroll.vertical_scroll_offset(middle.max(0.0));
    }
    scroll.show_rows(&mut inside, ROW, found.len(), |ui, range| {
        for at in range {
            let response = line(ui, t, found[at], at == state.at, now);
            if response.clicked() {
                state.at = at;
            }
            if response.double_clicked() {
                picked = Some(found[at].sql.clone());
            }
        }
    });
    if split < area.right() {
        let x = ui.painter().round_to_pixel_center(split);
        ui.painter().vline(x, area.y_range(), border);
        let right = Rect::from_x_y_ranges(split..=area.right(), area.y_range()).shrink(1.0);
        let mut whole = ui.new_child(egui::UiBuilder::new().max_rect(right));
        whole.set_clip_rect(right);
        egui::ScrollArea::both()
            .id_salt("history_text")
            .auto_shrink([false, false])
            .show(&mut whole, |ui| {
                Frame::NONE.inner_margin(Margin::same(12)).show(ui, |ui| {
                    let seen: String = found[state.at].sql.chars().take(20_000).collect();
                    let text = RichText::new(seen).font(theme::mono());
                    ui.add(egui::Label::new(text).extend());
                });
            });
    }
    picked
}

fn line(ui: &mut Ui, t: &Tokens, run: &Run, on: bool, now: u64) -> egui::Response {
    let size = vec2(ui.available_width(), ROW);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let response = ui.interact(rect, ui.scope_id().with(&run.sql), Sense::CLICK);
    let sql = one_line(&run.sql);
    response.widget_info(|| WidgetInfo::selected(Role::ListBoxOption, true, on, &sql));
    if on || response.hovered() {
        ui.painter().rect_filled(rect, 0.0, t.selection);
    }
    let painter = ui.painter_at(rect);
    let text = |at, text: String, font, color| {
        let mut job = LayoutJob::simple_singleline(text, font, color);
        job.wrap = TextWrapping::truncate_at_width(rect.width() - 24.0);
        let galley = painter.layout_job(job);
        painter.galley(at, galley, color);
    };
    let left = rect.left() + 12.0;
    text(pos2(left, rect.top() + 6.0), sql, theme::mono(), t.ink);
    let when = ago(now.saturating_sub(run.when));
    let took = duration(std::time::Duration::from_millis(run.milliseconds));
    let color = if run.failed { t.danger } else { t.muted };
    let outcome = one_line(&run.outcome);
    let told = tr!(
        format!("{when}, em {took}: {outcome}"),
        format!("{when}, in {took}: {outcome}")
    );
    text(pos2(left, rect.top() + 26.0), told, theme::small(), color);
    response
}

/// A text on one line, without what is not seen anyway.
fn one_line(text: &str) -> String {
    let seen: String = text.chars().take(300).collect();
    seen.split_whitespace().collect::<Vec<_>>().join(" ")
}
