//! A table's tab: its rows, how they are arranged and what is done to them.

use egui::{
    accesskit::Role, Align, Align2, Frame, Id, Key, Layout, Margin, Panel, Pos2, Rect, RichText,
    Ui, WidgetInfo,
};
use ferrous_db::FerrousDB;

use super::{
    command::Command,
    find, review,
    table_tab::{Copied, TableTab},
    widgets::{icon_button, labeled_icon_button, message, toolbar, Icon},
};
use crate::{
    format::{count, thousands},
    grid::{self, clipboard::MOST_CELLS, CellPos, GridEvent, RowSource as _},
    pending::ValueKind,
    theme::{self, Tokens},
};

const FILTER: f32 = 330.0;

/// What the person did that the tab cannot do by itself.
#[derive(Default)]
pub struct View {
    pub command: Option<Command>,
    /// What the keyboard can go to below the grid.
    pub regions: Vec<Id>,
    /// Where the menu of the cells was asked for.
    pub menu: Option<Pos2>,
    pub open_text: Option<CellPos>,
}

/// Shows a table. With `busy`, the changes cannot be written now; without
/// `editable`, none can be made.
pub fn show(
    ui: &mut Ui,
    tab: &mut TableTab,
    db: &FerrousDB,
    copied: &mut Option<Copied>,
    busy: bool,
    editable: bool,
) -> View {
    let t = Tokens::of(ui);
    let mut view = View::default();
    tools(ui, t, tab, db, editable, &mut view);
    if let Some(error) = &tab.filter_error {
        filter_error(ui, t, error);
    }
    if let Some(why) = tab.view_error() {
        let told = tr!(
            format!("A view não pode ser lida. {why}"),
            format!("The view cannot be read. {why}")
        );
        message(ui, t, &told);
        return view;
    }
    if tab.is_empty_view() {
        message(ui, t, tr!("Lendo a view.", "Reading the view."));
        return view;
    }
    if tab.is_stale() {
        message(ui, t, tr!("Organizando as linhas.", "Arranging the rows."));
        return view;
    }

    let moment = tab.moment();
    if tab.find.open {
        let matches = tab.find.matches(moment).cloned();
        let cursor = tab.grid.cursor();
        let column = tab.columns.get(cursor.column);
        let column = column.map_or_else(String::new, |column| column.name.clone());
        let cells = matches.as_deref().map(Vec::as_slice);
        let action = find::bar(ui, t, &mut tab.find, cells, cursor, &column);
        if let Some(action) = action {
            found(tab, db, action);
        }
    }
    if !tab.changes(db).is_empty() {
        let review = review::show(ui, t, tab, db, busy);
        view.command = review.command.or(view.command);
        view.regions.extend(review.regions);
        match review.action {
            Some(review::Action::GoTo(row, column)) => {
                tab.go_to(db, row, column);
            }
            Some(review::Action::Revert(row)) => {
                tab.failed = None;
                tab.pending.revert(row);
                ui.ctx().request_repaint();
            }
            None => {}
        }
    }

    let matches = tab.find.matches(tab.moment()).cloned().unwrap_or_default();
    let is_view = tab.is_view();
    let events = {
        let (name, state, overlay) = tab.parts(db, &matches, editable);
        let area = ui.available_rect_before_wrap();
        let events = grid::show(ui, name, state, &overlay);
        if overlay.row_count() == 0 {
            let filtered = overlay.view.is_some();
            let text = match filtered {
                true => tr!(
                    "Nenhuma linha atende ao filtro.",
                    "No row matches the filter."
                ),
                false if is_view => {
                    tr!(
                        "Esta view não tem linhas agora.",
                        "This view has no rows now."
                    )
                }
                false => tr!(
                    "Esta tabela ainda não tem linhas.",
                    "This table has no rows yet."
                ),
            };
            let body =
                Rect::from_min_max(area.min + egui::vec2(0.0, theme::HEADER_HEIGHT), area.max);
            ui.painter().text(
                body.center(),
                Align2::CENTER_CENTER,
                text,
                theme::body(),
                t.muted,
            );
        }
        events
    };
    for event in events {
        handle(ui, tab, db, copied, event, &mut view);
        ui.ctx().request_repaint();
    }
    tab.settle();
    view
}

/// Does what was asked for in the grid.
pub fn handle(
    ui: &Ui,
    tab: &mut TableTab,
    db: &FerrousDB,
    copied: &mut Option<Copied>,
    event: GridEvent,
    view: &mut View,
) {
    match event {
        GridEvent::Edit { at, text } => {
            tab.edit(db, at, text);
        }
        GridEvent::SetNull { area } => tab.set_null(db, area),
        GridEvent::ToggleDelete { first, last } => tab.toggle_delete(db, first, last),
        GridEvent::InsertRow => tab.insert_row(db),
        GridEvent::Copy { area, cut } => {
            if let Some(block) = tab.copy(db, area) {
                ui.ctx().copy_text(block.text.clone());
                *copied = Some(block);
                if cut {
                    tab.set_null(db, area);
                }
            }
        }
        GridEvent::Paste { area, text } => tab.paste(db, area, &text, copied.as_ref()),
        GridEvent::Sort { column, add } => tab.sort_by_header(column, add),
        GridEvent::OpenText { at } => view.open_text = Some(at),
        GridEvent::Menu { at } => view.menu = Some(at),
        GridEvent::Computed { at } => tab.tell_computed(at.column),
    }
}

fn tools(
    ui: &mut Ui,
    t: &Tokens,
    tab: &mut TableTab,
    db: &FerrousDB,
    editable: bool,
    view: &mut View,
) {
    let row = tab.grid.cursor().row;
    let rows = tab.overlay(db).row_count();
    let is_view = tab.is_view();
    toolbar(ui, t, |ui| {
        if is_view {
            if ui.button(view_sql()).clicked() {
                view.command = Some(Command::Structure);
            }
            ui.label(RichText::new(tr!("Só leitura", "Read only")).color(t.muted));
        } else {
            if labeled_icon_button(ui, t, Icon::Plus, Command::InsertRow.name(), editable).clicked()
            {
                view.command = Some(Command::InsertRow);
            }
            let deleted = tab.row_is_deleted(db, row);
            let label = delete_label(deleted);
            let del_icon = if deleted { Icon::Undo } else { Icon::Trash };
            if labeled_icon_button(ui, t, del_icon, label, editable && rows > 0).clicked() {
                view.command = Some(Command::DeleteRow);
            }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (clear, tooltip) = tr!(("Limpar", "Limpar filtro"), ("Clear", "Clear filter"));
            if !tab.applied().filter.is_empty()
                && icon_button(ui, t, Icon::Close, clear, tooltip, true).clicked()
            {
                view.command = Some(Command::ClearFilter);
            }
            filter(ui, t, tab);
        });
    });
}

fn filter(ui: &mut Ui, t: &Tokens, tab: &mut TableTab) {
    let hint = filter_hint(tab);
    let width = FILTER.min(ui.available_width() - 8.0);
    let mut field = egui::TextEdit::singleline(&mut tab.filter)
        .hint_text(RichText::new(hint).color(t.muted))
        .align(Align2::LEFT_CENTER)
        .desired_width(width);
    if tab.filter_error.is_some() {
        field = field.text_color(t.danger);
    }
    let field = field.show(ui).response;
    let label = tr!("Filtrar linhas", "Filter rows");
    field.widget_info(|| WidgetInfo::labeled(Role::SearchInput, true, label));
    let field = field.response;
    if std::mem::take(&mut tab.focus_filter) {
        field.request_focus();
    }
    if field.changed() {
        tab.filter_error = None;
    }
    if field.lost_focus() {
        let (enter, escape) = ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));
        if enter {
            let filter = tab.filter.clone();
            tab.set_filter(&filter);
            tab.grid.focus();
        } else if escape {
            tab.filter = tab.applied().filter.clone();
            tab.filter_error = None;
            tab.grid.focus();
        }
    }
}

/// An example of a filter, with a column of the table.
fn filter_hint(tab: &TableTab) -> String {
    let of = |kind| {
        let is_it = |column: &&grid::Column| ValueKind::of(&column.data_type) == kind;
        let at = tab.columns.iter().position(|column| is_it(&column));
        at.map(|at| tab.sql.columns[at].as_str())
    };
    // The key is seldom what one looks for.
    let number = tab
        .columns
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, column)| ValueKind::of(&column.data_type).is_number())
        .map(|(at, _)| tab.sql.columns[at].as_str());
    let greater = |name: &str| {
        tr!(
            format!("Filtrar, como em {name} > 30"),
            format!("Filter, as in {name} > 30")
        )
    };
    match (number, of(ValueKind::Text), of(ValueKind::Integer)) {
        (Some(name), _, _) => greater(name),
        (None, Some(name), _) => tr!(
            format!("Filtrar, como em {name} = 'valor'"),
            format!("Filter, as in {name} = 'value'")
        ),
        (None, None, Some(name)) => greater(name),
        _ => tr!("Filtrar", "Filter").to_string(),
    }
}

fn filter_error(ui: &mut Ui, t: &Tokens, error: &str) {
    Panel::top("filter_error")
        .frame(
            Frame::NONE
                .fill(t.danger_fill)
                .inner_margin(Margin::symmetric(14, 6)),
        )
        .show(ui, |ui| {
            let text = RichText::new(error).color(t.danger);
            let label = ui.add(egui::Label::new(text).wrap());
            label.widget_info(|| WidgetInfo::labeled(Role::Alert, true, error));
        });
}

/// Does what was asked for in the bar that looks for a text.
pub fn found(tab: &mut TableTab, db: &FerrousDB, action: find::Action) {
    let matches = tab.find.matches(tab.moment()).cloned().unwrap_or_default();
    let cursor = tab.grid.cursor();
    match action {
        find::Action::Next | find::Action::Previous => {
            let forward = action == find::Action::Next;
            if let Some(at) = find::next(&matches, cursor, forward) {
                tab.grid.move_to(at);
            }
        }
        find::Action::Close => {
            tab.find.open = false;
            tab.grid.focus();
        }
        find::Action::Replace => {
            if matches.contains(&cursor) {
                if let Err(reason) = replace(tab, db, cursor) {
                    tab.find.note = Some(reason);
                    return;
                }
                tab.find.note = None;
            }
            if let Some(at) = find::next(&matches, cursor, true) {
                tab.grid.move_to(at);
            }
        }
        find::Action::ReplaceAll => replace_all(tab, db, &matches),
    }
}

fn replace(tab: &mut TableTab, db: &FerrousDB, at: CellPos) -> Result<(), String> {
    let overlay = tab.overlay(db);
    let Some(text) = overlay.cell(at.row, at.column) else {
        return Ok(());
    };
    let row = overlay.row_id(at.row);
    let new = find::replaced(&text, &tab.find.wanted, &tab.find.with);
    tab.set(db, row, at.column, Some(new))
}

/// Replaces in every cell that takes the new text, as one step. Rows that are
/// to be deleted are left alone.
fn replace_all(tab: &mut TableTab, db: &FerrousDB, matches: &[CellPos]) {
    if matches.len() > MOST_CELLS {
        let (cells, most) = (thousands(matches.len()), thousands(MOST_CELLS));
        tab.find.note = Some(tr!(
            format!(
                "São {cells} células, e dá para trocar até {most} por vez. Filtre as linhas antes."
            ),
            format!(
                "That is {cells} cells, and up to {most} can be replaced at a time. Filter the rows first."
            )
        ));
        return;
    }
    let mut cells = Vec::with_capacity(matches.len());
    {
        let overlay = tab.overlay(db);
        let kept = |at: &&CellPos| overlay.row_state(at.row) != grid::RowState::Deleted;
        for at in matches.iter().filter(kept) {
            if let Some(text) = overlay.cell(at.row, at.column) {
                let new = find::replaced(&text, &tab.find.wanted, &tab.find.with);
                cells.push((overlay.row_id(at.row), at.column, new));
            }
        }
    }
    let (mut changed, mut refused) = (0, 0);
    tab.together(db, |pending, stored| {
        for (row, column, new) in cells {
            match pending.set(stored, row, column, Some(new)) {
                Ok(()) => changed += 1,
                Err(_) => refused += 1,
            }
        }
    });
    tab.find.note = Some(replaced_note(changed, refused));
}

/// What is told after replacing in many cells.
fn replaced_note(changed: usize, refused: usize) -> String {
    let cells = tr!(
        count(changed, "célula trocada", "células trocadas"),
        count(changed, "cell replaced", "cells replaced")
    );
    match refused {
        0 => format!("{cells}."),
        n => tr!(
            format!("{cells}; {} não aceitam o texto novo.", thousands(n)),
            match n {
                1 => format!("{cells}; 1 does not take the new text."),
                n => format!("{cells}; {} do not take the new text.", thousands(n)),
            }
        ),
    }
}

/// What shows the definition of a view.
pub fn view_sql() -> &'static str {
    tr!("SQL da view", "View SQL")
}

pub fn delete_label(deleted: bool) -> &'static str {
    if deleted {
        tr!("Manter linha", "Keep row")
    } else {
        tr!("Excluir linha", "Delete row")
    }
}

/// What is shown while the rows are away being changed.
pub fn busy(ui: &mut Ui, what: &str) {
    let t = Tokens::of(ui);
    message(ui, t, what);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with, Language::English};

    #[test]
    fn what_was_replaced_is_told_in_each_language() {
        assert_eq!(replaced_note(1, 0), "1 célula trocada.");
        assert_eq!(
            replaced_note(3, 2),
            "3 células trocadas; 2 não aceitam o texto novo."
        );
        with(English, || {
            assert_eq!(replaced_note(1, 0), "1 cell replaced.");
            assert_eq!(
                replaced_note(3, 1),
                "3 cells replaced; 1 does not take the new text."
            );
            assert_eq!(
                replaced_note(1_200, 2),
                "1,200 cells replaced; 2 do not take the new text."
            );
            assert_eq!(delete_label(true), "Keep row");
            assert_eq!(view_sql(), "View SQL");
        });
    }
}
