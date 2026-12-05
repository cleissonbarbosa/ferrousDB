//! The changes that are waiting, with the SQL each one stands for.

use egui::{
    accesskit::Role, pos2, text::LayoutJob, text::TextWrapping, vec2, Align, Align2, Button, Frame,
    Id, Layout, Panel, Rect, RichText, Sense, Stroke, StrokeKind, Ui, WidgetInfo,
};
use ferrous_db::FerrousDB;

use super::{
    command::Command,
    table_tab::TableTab,
    widgets::{list_key, moved, pill, primary, ListKey},
};
use crate::{
    format::{count, thousands},
    pending::{Change, ChangeKind, RowId},
    theme::{self, Tokens},
};

const ROW: f32 = 34.0;
/// Changes seen at once. The others are reached by scrolling.
const SHOWN: usize = 5;
/// Room for the button that gives up one change.
const UNDO: f32 = 84.0;

pub struct View {
    pub command: Option<Command>,
    /// What the keyboard can go to: the button that writes, and the list.
    pub regions: [Id; 2],
    pub action: Option<Action>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    GoTo(RowId, usize),
    Revert(RowId),
}

pub fn show(ui: &mut Ui, t: &Tokens, tab: &mut TableTab, db: &FerrousDB, busy: bool) -> View {
    let failed = tab.failed.clone();
    let scroll = std::mem::take(&mut tab.show_failed);
    let mut marked = tab.marked;
    let changes = tab.changes(db);
    marked = marked.min(changes.len().saturating_sub(1));
    let mut view = View {
        command: None,
        regions: [Id::NULL; 2],
        action: None,
    };
    // One more point for the line that separates the panel.
    let mut height = 47.0 + ROW * changes.len().min(SHOWN) as f32;
    if failed.is_some() {
        height += 30.0;
    }
    Panel::bottom("review")
        .exact_size(height)
        .frame(Frame::NONE.fill(t.chrome))
        .show(ui, |ui| {
            let panel_rect = ui.max_rect();
            ui.painter().rect_filled(
                Rect::from_min_size(panel_rect.min, vec2(panel_rect.width(), 2.0)),
                0.0,
                t.edited,
            );
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            let head = vec2(ui.available_width(), 46.0);
            ui.allocate_ui_with_layout(head, Layout::left_to_right(Align::Center), |ui| {
                ui.set_min_size(head);
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.add_space(14.0);
                ui.label(RichText::new(title(changes.len())).font(theme::strong()));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_space(14.0);
                    let label = save_label(changes.len());
                    let save = primary(ui, t, &label, !busy);
                    view.regions[0] = save.id;
                    if save.clicked() {
                        view.command = Some(Command::Save);
                    }
                    let discard = Button::new(tr!("Descartar", "Discard"));
                    if ui.add_enabled(!busy, discard).clicked() {
                        view.command = Some(Command::Discard);
                    }
                });
            });
            if let Some(failed) = &failed {
                alert(ui, t, &failed.message);
            }

            let id = ui.scope_id().with("changes");
            view.regions[1] = id;
            let area = ui.available_rect_before_wrap();
            let response = ui.interact(area, id, Sense::focusable_noninteractive());
            let mut reveal = None;
            match list_key(ui, &response, true) {
                Some(ListKey::Choose) => view.action = Some(go_to(&changes[marked])),
                Some(ListKey::Remove) => view.action = Some(Action::Revert(changes[marked].row)),
                Some(ListKey::Leave) => response.surrender_focus(),
                Some(key) => {
                    marked = moved(key, marked, changes.len());
                    reveal = Some(marked);
                }
                None => {}
            }
            response.widget_info(|| {
                let (at, of) = (thousands(marked + 1), thousands(changes.len()));
                let sql = one_line(&changes[marked].sql);
                let label = tr!(
                    format!("Alterações, {at} de {of}, {sql}"),
                    format!("Changes, {at} of {of}, {sql}")
                );
                WidgetInfo::labeled(Role::ListBox, true, label)
            });

            let at_fault = failed.and_then(|failed| failed.change);
            let reveal = reveal.or(at_fault.filter(|_| scroll));
            let mut list = egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                // The default minimum is taller than one row. It would push
                // the panel's edge down, under the grid.
                .min_scrolled_height(0.0);
            if let Some(row) = reveal.filter(|_| changes.len() > SHOWN) {
                let first = row.saturating_sub(SHOWN / 2);
                list = list.vertical_scroll_offset(first as f32 * ROW);
            }
            let focused = response.has_focus();
            list.show_rows(ui, ROW, changes.len(), |ui, range| {
                for index in range {
                    let change = &changes[index];
                    let state = RowLook {
                        failed: at_fault == Some(index),
                        marked: focused && marked == index,
                    };
                    let done = row(ui, t, id.with(index), change, state);
                    if let Some(action) = done {
                        marked = index;
                        view.action = Some(action);
                    }
                }
            });
        });
    tab.marked = marked;
    view
}

fn go_to(change: &Change) -> Action {
    Action::GoTo(change.row, change.column)
}

fn alert(ui: &mut Ui, t: &Tokens, message: &str) {
    let text = tr!(
        format!("Nada foi gravado. {message}"),
        format!("Nothing was saved. {message}")
    );
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
    let mut job = LayoutJob::simple_singleline(text.clone(), theme::body(), t.danger);
    job.wrap = TextWrapping::truncate_at_width(rect.width() - 28.0);
    let galley = ui.painter().layout_job(job);
    let at = pos2(rect.left() + 14.0, rect.top() + 2.0);
    let response = ui.interact(rect, ui.scope_id().with("failed"), Sense::hover());
    response.widget_info(|| WidgetInfo::labeled(Role::Alert, true, &text));
    response.on_hover_text(message);
    ui.painter().galley(at, galley, t.danger);
}

struct RowLook {
    failed: bool,
    marked: bool,
}

fn row(ui: &mut Ui, t: &Tokens, id: Id, change: &Change, look: RowLook) -> Option<Action> {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
    let response = ui.interact(rect, id, Sense::CLICK);
    let sql = one_line(&change.sql);
    response.widget_info(|| WidgetInfo::labeled(Role::ListBoxOption, true, &sql));
    let painter = ui.painter_at(rect);
    // Over the button that gives the change up, it is still over the row.
    let hovered = response.contains_pointer();
    let fill = match (look.failed, hovered) {
        (true, _) => t.danger_fill,
        (false, true) => t.hover,
        (false, false) => t.surface,
    };
    painter.rect_filled(rect, 0.0, fill);
    let top = painter.round_to_pixel_center(rect.top());
    painter.hline(rect.x_range(), top, Stroke::new(1.0, t.line));
    let (word, color, bg) = match change.kind {
        ChangeKind::Edit => (tr!("Editar", "Edit"), t.edited, t.edited_fill),
        ChangeKind::Delete => (tr!("Excluir", "Delete"), t.danger, t.danger_fill),
        ChangeKind::Insert => (tr!("Inserir", "Insert"), t.inserted, t.inserted_fill),
    };
    let mut right = rect.right() - 14.0;
    let mut action = response.clicked().then(|| go_to(change));
    if hovered {
        let button = Rect::from_min_max(pos2(right - UNDO, rect.top()), rect.max);
        let undo = ui.interact(button, id.with("undo"), Sense::CLICK);
        let told = tr!("Desfazer esta alteração", "Undo this change");
        undo.widget_info(|| WidgetInfo::labeled(Role::Button, true, told));
        let color = if undo.hovered() { t.accent } else { t.ink };
        painter.text(
            pos2(right, rect.center().y),
            Align2::RIGHT_CENTER,
            tr!("Desfazer", "Undo"),
            theme::body(),
            color,
        );
        if undo.clicked() {
            action = Some(Action::Revert(change.row));
        }
        right -= UNDO;
    }
    if let Some(before) = &change.before {
        let before = one_line(before);
        let text = tr!(format!("antes: {before}"), format!("before: {before}"));
        let mut job = LayoutJob::simple_singleline(text, theme::small(), t.muted);
        job.wrap = TextWrapping::truncate_at_width(rect.width() / 3.0);
        let galley = painter.layout_job(job);
        right -= galley.size().x;
        let at = pos2(right, rect.center().y - galley.size().y / 2.0);
        painter.galley(at, galley, t.muted);
        right -= 14.0;
    }
    let badge = Rect::from_min_size(
        pos2(rect.left() + 14.0, rect.center().y - 10.0),
        vec2(62.0, 20.0),
    );
    pill(&painter, badge, word, theme::tiny(), color, bg);
    let room = Rect::from_x_y_ranges(rect.left() + 90.0..=right, rect.y_range());
    painter.with_clip_rect(room).text(
        room.left_center(),
        Align2::LEFT_CENTER,
        sql,
        theme::mono(),
        t.ink,
    );
    if look.marked {
        let stroke = Stroke::new(2.0, t.accent);
        painter.rect_stroke(rect, 0.0, stroke, StrokeKind::Inside);
    }
    action
}

/// What heads the list of changes.
fn title(changes: usize) -> String {
    match (crate::i18n::current(), changes) {
        (crate::i18n::Language::Portuguese, 1) => "1 alteração ainda não gravada".to_string(),
        (crate::i18n::Language::Portuguese, n) => {
            format!("{} alterações ainda não gravadas", thousands(n))
        }
        (crate::i18n::Language::English, 1) => "1 change not saved yet".to_string(),
        (crate::i18n::Language::English, n) => {
            format!("{} changes not saved yet", thousands(n))
        }
    }
}

/// What the button that writes the changes says.
fn save_label(changes: usize) -> String {
    tr!(
        format!("Gravar {}", count(changes, "alteração", "alterações")),
        format!("Save {}", count(changes, "change", "changes"))
    )
}

/// The start of a text, on one line. Long values are not laid out whole.
fn one_line(text: &str) -> String {
    let seen = text.chars().take(600);
    seen.map(|c| if c.is_control() { ' ' } else { c }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with, Language::English};

    #[test]
    fn the_changes_are_counted_in_each_language() {
        assert_eq!(title(1), "1 alteração ainda não gravada");
        assert_eq!(title(2), "2 alterações ainda não gravadas");
        assert_eq!(save_label(2), "Gravar 2 alterações");
        with(English, || {
            assert_eq!(title(1), "1 change not saved yet");
            assert_eq!(title(1_000), "1,000 changes not saved yet");
            assert_eq!(save_label(1), "Save 1 change");
        });
    }
}
