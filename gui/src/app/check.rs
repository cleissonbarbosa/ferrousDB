//! What was found wrong in the database.

use std::time::Duration;

use egui::{
    accesskit::Role, pos2, vec2, Align2, Frame, Id, Margin, RichText, Sense, Stroke, Ui, WidgetInfo,
};
use ferrous_db::{Integrity, Problem};

use super::widgets::{list_key, moved, primary, ListKey};
use crate::{
    explain,
    format::{count, duration},
    theme::{self, Tokens},
};

const ROW: f32 = 46.0;

pub struct CheckState {
    pub found: Integrity,
    pub took: Duration,
    at: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// Shows where a problem is.
    Go(usize),
    Close,
}

impl CheckState {
    pub fn new(found: Integrity, took: Duration) -> Self {
        CheckState { found, took, at: 0 }
    }

    fn told(&self) -> String {
        format!(
            "{}, {} e {} em {}",
            count(self.found.tables, "tabela", "tabelas"),
            count(self.found.rows, "linha", "linhas"),
            count(self.found.indexes, "índice", "índices"),
            duration(self.took)
        )
    }

    /// Everything that was found, as text.
    fn report(&self) -> String {
        let mut lines = vec![self.told()];
        let problems = self.found.problems.iter();
        lines.extend(problems.map(|one| format!("{}: {}", place(one), explain::problem(one))));
        lines.join("\n")
    }
}

/// Where a problem is.
fn place(problem: &Problem) -> String {
    let table = problem.table.as_deref().unwrap_or("banco");
    match &problem.column {
        Some(column) => format!("{table}.{column}"),
        None => table.to_string(),
    }
}

pub fn show(ui: &Ui, state: &mut CheckState, fresh: bool) -> Option<Answer> {
    let t = Tokens::of(ui);
    let window = ui.ctx().content_rect().size();
    let mut answer = None;
    let frame = Frame::popup(ui.style()).inner_margin(Margin::same(20));
    let modal = egui::Modal::new(Id::unique("check")).frame(frame);
    let modal = modal.show(ui.ctx(), |ui| {
        ui.set_width((window.x - 120.0).clamp(320.0, 640.0));
        ui.spacing_mut().item_spacing = vec2(8.0, 12.0);
        let problems = state.found.problems.len();
        let title = match problems {
            0 => "Nenhum problema encontrado".to_string(),
            n => count(n, "problema encontrado", "problemas encontrados"),
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new(title).font(theme::strong()));
            ui.label(RichText::new(state.told()).color(t.muted));
        });
        if problems > 0 {
            let most = (window.y - 260.0).clamp(ROW, 420.0);
            let height = (problems as f32 * ROW).min(most);
            answer = list(ui, t, state, height, fresh);
        }
        ui.horizontal(|ui| {
            if problems > 0 {
                let go = primary(ui, t, "Ver no banco", true);
                if go.clicked() {
                    answer = Some(Answer::Go(state.at));
                }
                if ui.button("Copiar relatório").clicked() {
                    ui.ctx().copy_text(state.report());
                }
            }
            let close = ui.button("Fechar");
            if fresh && problems == 0 {
                close.request_focus();
            }
            if close.clicked() {
                answer = Some(Answer::Close);
            }
        });
    });
    if answer.is_none() && modal.should_close() {
        answer = Some(Answer::Close);
    }
    answer
}

fn list(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut CheckState,
    height: f32,
    fresh: bool,
) -> Option<Answer> {
    let mut answer = None;
    let (area, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    let id = ui.scope_id().with("problems");
    let response = ui.interact(area, id, Sense::focusable_noninteractive());
    if fresh {
        response.request_focus();
    }
    let problems = state.found.problems.len();
    let mut reveal = None;
    match list_key(ui, &response, true) {
        Some(ListKey::Choose) => answer = Some(Answer::Go(state.at)),
        Some(ListKey::Leave) => answer = Some(Answer::Close),
        Some(ListKey::Remove) | None => {}
        Some(key) => {
            state.at = moved(key, state.at, problems);
            reveal = Some(state.at);
        }
    }
    let border = Stroke::new(1.0, t.line);
    let outside = egui::StrokeKind::Outside;
    ui.painter().rect_stroke(area, 0.0, border, outside);
    let mut inside = ui.new_child(egui::UiBuilder::new().max_rect(area));
    inside.set_clip_rect(area.intersect(ui.clip_rect()));
    inside.spacing_mut().item_spacing = vec2(0.0, 0.0);
    let mut scroll = egui::ScrollArea::vertical()
        .id_salt("problems_list")
        .auto_shrink([false, false])
        .min_scrolled_height(0.0);
    if let Some(at) = reveal {
        let middle = at as f32 * ROW - 0.5 * (height - ROW);
        scroll = scroll.vertical_scroll_offset(middle.max(0.0));
    }
    let focused = response.has_focus();
    scroll.show_rows(&mut inside, ROW, problems, |ui, range| {
        for at in range {
            let problem = &state.found.problems[at];
            let size = vec2(ui.available_width(), ROW);
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            let line = ui.interact(rect, id.with(at), Sense::CLICK);
            let (place, told) = (place(problem), explain::problem(problem));
            let label = format!("{place}: {told}");
            let on = at == state.at;
            line.widget_info(|| WidgetInfo::selected(Role::ListBoxOption, true, on, &label));
            if on || line.hovered() {
                ui.painter().rect_filled(rect, 0.0, t.selection);
            }
            let painter = ui.painter_at(rect);
            let left = rect.left() + 12.0;
            painter.text(
                pos2(left, rect.top() + 7.0),
                Align2::LEFT_TOP,
                place,
                theme::strong(),
                t.ink,
            );
            let at_bottom = pos2(left, rect.bottom() - 6.0);
            painter.text(
                at_bottom,
                Align2::LEFT_BOTTOM,
                told,
                theme::body(),
                t.danger,
            );
            if on && focused {
                let stroke = Stroke::new(2.0, t.accent);
                painter.rect_stroke(rect, 0.0, stroke, egui::StrokeKind::Inside);
            }
            if line.clicked() {
                state.at = at;
            }
            if line.double_clicked() {
                answer = Some(Answer::Go(at));
            }
        }
    });
    response.widget_info(|| {
        let told = state
            .found
            .problems
            .get(state.at)
            .map(|one| format!("Problemas, {}: {}", place(one), explain::problem(one)));
        WidgetInfo::labeled(Role::ListBox, true, told.unwrap_or_default())
    });
    answer
}
