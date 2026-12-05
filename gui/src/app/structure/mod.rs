//! A table's structure: its columns, its indexes and the SQL they stand for.

pub(super) mod cells;
mod columns;
mod indexes;

use egui::{
    accesskit::Role, pos2, vec2, Align, Align2, Button, Frame, Id, Label, Layout, Margin, Panel,
    Rect, RichText, Sense, Stroke, StrokeKind, Ui, WidgetInfo,
};
use ferrous_db::{sql_name, FerrousDB, TableConstraint};

use self::cells::{written, Event, Field, PADDING, SIDE};
use super::{
    command::Command,
    structure_tab::{Focus, StructureTab},
    widgets::{focus_ring, icon_button, labeled_icon_button, message, primary, toolbar, Icon},
};
use crate::{
    editor,
    format::count,
    schema::{sql, Draft},
    theme::{self, Tokens},
};

/// What the person did that the tab cannot do by itself.
#[derive(Default)]
pub struct View {
    pub command: Option<Command>,
    /// What the keyboard can go to.
    pub regions: Vec<Id>,
    /// A table whose structure is to be shown.
    pub open: Option<String>,
}

pub fn show(
    ui: &mut Ui,
    tab: &mut StructureTab,
    db: &FerrousDB,
    busy: bool,
    editable: bool,
) -> View {
    let t = Tokens::of(ui);
    let mut view = View::default();
    tab.check(db);
    tools(ui, t, tab, editable, &mut view);
    script(ui, t, tab, busy, &mut view);

    let before = tab.draft.clone();
    let mut events = Vec::new();
    // The track of the scroll bar.
    ui.visuals_mut().extreme_bg_color = t.surface;
    egui::ScrollArea::both()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            let changes = tab.known().map(|known| known.changes.clone());
            let changes = changes.unwrap_or_default();
            let keys = columns::keys(db, tab);
            let focus = tab.focus.take();
            let is_new = tab.base.is_none();
            name(ui, t, tab, focus, editable, &mut events, &mut view);
            columns::show(
                ui,
                t,
                tab,
                &changes,
                &keys,
                focus,
                editable,
                &mut events,
                &mut view,
            );
            indexes::show(ui, t, tab, focus, editable, &mut events, &mut view);
            in_sql(ui, t, tab);
            if !is_new {
                uses(ui, t, tab, &mut view);
            }
            ui.add_space(16.0);
        });
    take(tab, &before, events);
    view
}

/// Makes what was done in the frame. `before` is the draft it started with.
fn take(tab: &mut StructureTab, before: &Draft, events: Vec<Event>) {
    // The one that was left may have been shown before the other one took the
    // keyboard.
    let field = events.iter().rev().find_map(|event| match event {
        Event::Writing(id) => Some(*id),
        _ => None,
    });
    for event in &events {
        match event {
            Event::GiveUp => tab.give_up_field(),
            Event::Accept => tab.leave_field(),
            _ => {}
        }
    }
    tab.write_in(field, before);
    for event in events {
        match event {
            Event::Writing(_) | Event::Accept | Event::GiveUp => {}
            Event::Select(id) => tab.selected = Some(id),
            Event::Focus(focus) => tab.focus = Some(focus),
            Event::Step(change) => tab.step(change),
        }
    }
}

fn tools(ui: &mut Ui, t: &Tokens, tab: &StructureTab, editable: bool, view: &mut View) {
    toolbar(ui, t, |ui| {
        let add = tr!("Nova coluna", "New column");
        if labeled_icon_button(ui, t, Icon::Plus, add, editable).clicked() {
            view.command = Some(Command::InsertRow);
        }
        let dropped = tab.selected_is_dropped();
        let label = delete_label(dropped);
        let del_icon = if dropped { Icon::Undo } else { Icon::Trash };
        if labeled_icon_button(ui, t, del_icon, label, editable && tab.selected.is_some()).clicked()
        {
            view.command = Some(Command::DeleteRow);
        }
        let (up, down) = (tab.can_move(true), tab.can_move(false));
        if icon_button(
            ui,
            t,
            Icon::ArrowUp,
            tr!("Subir", "Up"),
            tr!("Mover coluna para cima (Alt+↑)", "Move column up (Alt+↑)"),
            editable && up,
        )
        .clicked()
        {
            view.command = Some(Command::MoveUp);
        }
        if icon_button(
            ui,
            t,
            Icon::ArrowDown,
            tr!("Descer", "Down"),
            tr!(
                "Mover coluna para baixo (Alt+↓)",
                "Move column down (Alt+↓)"
            ),
            editable && down,
        )
        .clicked()
        {
            view.command = Some(Command::MoveDown);
        }
        if tab.base.is_some() && ui.available_width() > 120.0 {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let rows = tr!("Ver linhas", "Show rows");
                if labeled_icon_button(ui, t, Icon::Table, rows, true).clicked() {
                    view.command = Some(Command::Structure);
                }
            });
        }
    });
}

pub fn delete_label(dropped: bool) -> &'static str {
    if dropped {
        tr!("Manter coluna", "Keep column")
    } else {
        tr!("Excluir coluna", "Delete column")
    }
}

/// The SQL of the table, or of what is to change in it.
fn script(ui: &mut Ui, t: &Tokens, tab: &StructureTab, busy: bool, view: &mut View) {
    let Some(known) = tab.known() else {
        return;
    };
    let changed = tab.is_changed();
    let is_new = tab.base.is_none();
    let (title, text) = match &tab.base {
        Some(base) if !changed => (
            tr!("Definição em SQL", "SQL definition").to_string(),
            sql::definition(base).join("\n\n"),
        ),
        Some(_) => (not_applied(known.count), known.statements.join("\n\n")),
        None => (
            tr!("SQL da tabela nova", "SQL of the new table").to_string(),
            known.statements.join("\n\n"),
        ),
    };
    // What has no name yet is not wrong, only not done.
    let undone = known.problem.as_ref().filter(|_| text.is_empty());
    let undone = undone.filter(|_| tab.stale.is_none()).cloned();
    let alert = match (&tab.stale, &tab.failed, &known.problem) {
        (Some(stale), ..) => Some(stale.clone()),
        (None, Some(failed), _) => Some(tr!(
            format!("Nada foi aplicado. {failed}"),
            format!("Nothing was applied. {failed}")
        )),
        (None, None, Some(problem)) if changed && undone.is_none() => Some(problem.clone()),
        _ => None,
    };
    let can_apply = !busy
        && (changed || is_new)
        && known.problem.is_none()
        && tab.stale.is_none()
        && !known.statements.is_empty();

    let most = (ui.available_height() - 230.0).max(110.0);
    Panel::bottom("sql")
        .resizable(true)
        .default_size(210.0)
        .size_range(110.0..=most)
        .frame(Frame::NONE.fill(t.chrome))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            let head = vec2(ui.available_width(), 46.0);
            ui.allocate_ui_with_layout(head, Layout::left_to_right(Align::Center), |ui| {
                ui.set_min_size(head);
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.add_space(SIDE);
                ui.label(RichText::new(title).font(theme::strong()));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_space(SIDE);
                    if changed || is_new {
                        let label = if is_new {
                            tr!("Criar tabela", "Create table").to_string()
                        } else {
                            apply_label(known.count)
                        };
                        let apply = primary(ui, t, &label, can_apply);
                        view.regions.push(apply.id);
                        if apply.clicked() {
                            view.command = Some(Command::Save);
                        }
                        let discard = Button::new(tr!("Descartar", "Discard"));
                        if ui.add_enabled(!busy && changed, discard).clicked() {
                            view.command = Some(Command::Discard);
                        }
                    }
                    let copy = tr!("Copiar SQL", "Copy SQL");
                    if labeled_icon_button(ui, t, Icon::Copy, copy, !text.is_empty()).clicked() {
                        ui.ctx().copy_text(text.clone());
                    }
                });
            });
            if let Some(alert) = alert {
                Frame::NONE
                    .inner_margin(Margin {
                        left: SIDE as i8,
                        right: SIDE as i8,
                        top: 0,
                        bottom: 9,
                    })
                    .show(ui, |ui| {
                        let label = egui::Label::new(RichText::new(&alert).color(t.danger));
                        let label = ui.add(label.wrap());
                        label.widget_info(|| WidgetInfo::labeled(Role::Alert, true, &alert));
                    });
            }
            let area = ui.available_rect_before_wrap();
            ui.painter().rect_filled(area, 0.0, t.surface);
            let top = ui.painter().round_to_pixel_center(area.top());
            let line = Stroke::new(1.0, t.line);
            ui.painter().hline(area.x_range(), top, line);
            if let Some(undone) = undone {
                return message(ui, t, &undone);
            }
            ui.visuals_mut().extreme_bg_color = t.surface;
            egui::ScrollArea::both()
                .auto_shrink([false, false])
                .min_scrolled_height(0.0)
                .show(ui, |ui| {
                    Frame::NONE.inner_margin(Margin::same(14)).show(ui, |ui| {
                        let job = editor::colored(&text, t);
                        let label = egui::Label::new(job).extend().selectable(true);
                        let response = ui.add(label);
                        response.widget_info(|| WidgetInfo::labeled(Role::Code, true, &text));
                    });
                });
        });
}

/// The name of the table.
fn name(
    ui: &mut Ui,
    t: &Tokens,
    tab: &mut StructureTab,
    focus: Option<Focus>,
    editable: bool,
    events: &mut Vec<Event>,
    view: &mut View,
) {
    let (line, _) = ui.allocate_exact_size(vec2(520.0, 56.0), Sense::hover());
    ui.painter().text(
        line.left_center() + vec2(SIDE, 0.0),
        Align2::LEFT_CENTER,
        tr!("Nome da tabela", "Table name"),
        theme::body(),
        t.muted,
    );
    let field = Rect::from_min_size(
        pos2(line.left() + 128.0, line.center().y - 15.0),
        vec2(300.0, 30.0),
    );
    let is_renamed = (tab.base.as_ref()).is_some_and(|base| base.name != tab.draft.name);
    let fill = if is_renamed { t.edited_fill } else { t.surface };
    ui.painter().rect(
        field,
        3.0,
        fill,
        Stroke::new(1.0, t.line),
        StrokeKind::Inside,
    );
    let id = ui.scope_id().with("table_name");
    view.regions.insert(0, id);
    let field = Field {
        rect: field,
        id,
        label: tr!("Nome da tabela", "Table name").to_string(),
        hint: tr!("como clientes", "like customers"),
        mono: false,
        enabled: editable,
        padding: PADDING,
    };
    let response = field.show(ui, t, &mut tab.draft.name);
    if focus == Some(Focus::Name) {
        response.request_focus();
    }
    written(&response, events);
}

/// A title inside the page.
fn section(ui: &mut Ui, title: &str, note: &str, t: &Tokens) -> Rect {
    ui.add_space(18.0);
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, 40.0), Sense::hover());
    let painter = ui.painter_at(rect);
    let title = painter.text(
        rect.left_center() + vec2(SIDE, 0.0),
        Align2::LEFT_CENTER,
        title,
        theme::strong(),
        t.ink,
    );
    painter.text(
        title.right_center() + vec2(14.0, 0.0),
        Align2::LEFT_CENTER,
        note,
        theme::body(),
        t.muted,
    );
    rect
}

/// What the table has that can only be changed in SQL: the constraints that are
/// of no column alone, the indexes on more than one, and the triggers.
fn in_sql(ui: &mut Ui, t: &Tokens, tab: &StructureTab) {
    let Some(base) = &tab.base else {
        return;
    };
    let constraints = base.constraints.iter().map(TableConstraint::to_sql);
    let indexes = base.other_indexes.iter();
    let indexes = indexes.map(|index| format!("INDEX {} {}", sql_name(&index.name), index.on));
    let triggers = base.triggers.iter().map(|trigger| {
        let header = trigger.header();
        header.trim_start_matches("CREATE ").to_string()
    });
    let lines: Vec<String> = constraints.chain(indexes).chain(triggers).collect();
    if lines.is_empty() {
        return;
    }
    let (title, note) = tr!(
        ("Definido em SQL", "Para mudar, use uma consulta."),
        ("Defined in SQL", "To change it, use a query.")
    );
    section(ui, title, note, t);
    for line in lines {
        ui.horizontal(|ui| {
            ui.set_min_height(26.0);
            ui.add_space(SIDE);
            let text = RichText::new(line).font(theme::mono()).color(t.ink);
            ui.add(Label::new(text).extend());
        });
    }
}

/// What points to the table.
fn uses(ui: &mut Ui, t: &Tokens, tab: &StructureTab, view: &mut View) {
    if tab.uses.is_empty() {
        return;
    }
    section(ui, tr!("Quem aponta para ela", "What points to it"), "", t);
    for (at, one) in tab.uses.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.add_space(SIDE);
            let (table, column, to) = (&one.table, &one.column, &one.to);
            let text = tr!(
                format!("{table}.{column} aponta para {to}"),
                format!("{table}.{column} points to {to}")
            );
            let id = ui.scope_id().with(("use", at));
            let galley = ui
                .painter()
                .layout_no_wrap(text.clone(), theme::body(), t.ink);
            let size = vec2(galley.size().x, 26.0);
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            let response = ui.interact(rect, id, Sense::click());
            response.widget_info(|| WidgetInfo::labeled(Role::Link, true, &text));
            let color = if response.hovered() { t.accent } else { t.ink };
            let place = pos2(rect.left(), rect.center().y - galley.size().y / 2.0);
            let y = place.y + galley.size().y;
            ui.painter()
                .galley_with_override_text_color(place, galley, color);
            ui.painter()
                .hline(rect.x_range(), y, Stroke::new(1.0, t.line));
            focus_ring(ui, t, &response, rect.expand2(vec2(4.0, 0.0)));
            if response.clicked() {
                view.open = Some(one.table.clone());
            }
        });
    }
}

/// What heads the SQL of the changes not made yet.
fn not_applied(changes: usize) -> String {
    match (crate::i18n::current(), changes) {
        (crate::i18n::Language::Portuguese, 1) => "1 mudança ainda não aplicada".to_string(),
        (crate::i18n::Language::Portuguese, n) => format!("{n} mudanças ainda não aplicadas"),
        (crate::i18n::Language::English, 1) => "1 change not applied yet".to_string(),
        (crate::i18n::Language::English, n) => format!("{n} changes not applied yet"),
    }
}

/// What the button that makes the changes says.
fn apply_label(changes: usize) -> String {
    tr!(
        format!("Aplicar {}", count(changes, "mudança", "mudanças")),
        format!("Apply {}", count(changes, "change", "changes"))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with, Language::English};

    #[test]
    fn the_changes_are_counted_in_each_language() {
        assert_eq!(not_applied(1), "1 mudança ainda não aplicada");
        assert_eq!(not_applied(3), "3 mudanças ainda não aplicadas");
        assert_eq!(apply_label(1), "Aplicar 1 mudança");
        with(English, || {
            assert_eq!(not_applied(1), "1 change not applied yet");
            assert_eq!(not_applied(3), "3 changes not applied yet");
            assert_eq!(apply_label(2), "Apply 2 changes");
            assert_eq!(delete_label(false), "Delete column");
        });
    }
}
