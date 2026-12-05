//! A query's tab: the SQL editor and what the last run gave.

use std::time::Duration;

use egui::{
    accesskit::Role, pos2, vec2, Align, Frame, Id, Layout, Margin, Panel, Rect, RichText, Sense,
    Stroke, Ui, WidgetInfo,
};

use super::{
    command::Command,
    session::QueryTab,
    table_tab::Copied,
    widgets::{
        focus_ring, icon_button, keycap, labeled_icon_button, list_key, message, moved,
        primary_icon, toolbar, Icon, ListKey,
    },
};
use crate::{
    editor::{self, complete::Catalog},
    engine::Answer,
    format::{count, duration},
    grid::{self, clipboard, CellPos, GridEvent, RowSource as _},
    theme::{self, Tokens},
};

/// Room the icon buttons at the right need.
const SAVE_AND_HISTORY: f32 = 84.0;
/// Results laid out before and after the one that is shown.
const AROUND: usize = 60;
/// Least height left for the editor.
const EDITOR: f32 = 110.0;

/// What the person did that the tab cannot do by itself.
#[derive(Default)]
pub struct View {
    pub command: Option<Command>,
    pub open_text: Option<CellPos>,
    /// What the keyboard can go to below the editor.
    pub regions: Vec<Id>,
    /// Whether statements run together are all kept or none is, if that was
    /// changed.
    pub together: Option<bool>,
}

/// What can be done now.
#[derive(Clone, Copy)]
pub struct Can {
    pub run: bool,
    pub together: bool,
}

pub fn show(
    ui: &mut Ui,
    tab: &mut QueryTab,
    catalog: &Catalog,
    copied: &mut Option<Copied>,
    can: Can,
    running: Option<Duration>,
) -> View {
    let t = Tokens::of(ui);
    let mut view = View::default();
    toolbar(ui, t, |ui| {
        if primary_icon(ui, t, Icon::Play, Command::Run.name(), can.run).clicked() {
            view.command = Some(Command::Run);
        }
        let several = tab.editor.statement_count() > 1;
        if several
            && labeled_icon_button(ui, t, Icon::PlayAll, Command::RunAll.name(), can.run).clicked()
        {
            view.command = Some(Command::RunAll);
        }
        if several {
            // The box is not a scroll bar.
            ui.visuals_mut().widgets.inactive.bg_fill = t.surface;
            let mut together = can.together;
            let box_ = ui.checkbox(&mut together, tr!("Tudo ou nada", "All or nothing"));
            let help = tr!(
                "Com um erro, nada do que veio antes fica gravado.",
                "On an error, nothing that came before is kept."
            );
            if box_.on_hover_text(help).changed() {
                view.together = Some(together);
            }
        } else {
            keycap(ui, t, &Command::Run.shortcut_text());
        }
        if ui.available_width() < SAVE_AND_HISTORY {
            // They are in the menu as well.
            return;
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if icon_button(
                ui,
                t,
                Icon::History,
                tr!("Histórico", "History"),
                tr!("Histórico de consultas (Ctrl+H)", "Query history (Ctrl+H)"),
                true,
            )
            .clicked()
            {
                view.command = Some(Command::History);
            }
            let some = !tab.editor.text.trim().is_empty();
            if icon_button(
                ui,
                t,
                Icon::Save,
                Command::SaveQuery.name(),
                tr!("Salvar consulta (Ctrl+S)", "Save query (Ctrl+S)"),
                some,
            )
            .clicked()
            {
                view.command = Some(Command::SaveQuery);
            }
        });
    });
    let most = (ui.available_height() - EDITOR).max(90.0);
    Panel::bottom("result")
        .resizable(true)
        .default_size(280.0)
        .size_range(90.0..=most)
        .frame(Frame::NONE.fill(t.surface))
        .show(ui, |ui| {
            let panel_rect = ui.max_rect();
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            results(ui, t, tab, copied, running, &mut view);
            // Subtle centered grip pill at the top splitter edge.
            let grip = Rect::from_center_size(
                pos2(panel_rect.center().x, panel_rect.top() + 3.0),
                vec2(34.0, 3.0),
            );
            ui.painter()
                .rect_filled(grip, 1.5, t.line.lerp_to_gamma(t.muted, 0.35));
        });
    if matches!(view.command, Some(Command::Run | Command::RunAll)) {
        // A button took the keyboard, and the selection with it.
        match tab.editor.selected() {
            Some(selected) => tab.editor.select(selected),
            None => tab.editor.focus(),
        }
    }
    tab.place = editor::show(ui, &mut tab.editor, catalog);
    view
}

fn results(
    ui: &mut Ui,
    t: &Tokens,
    tab: &mut QueryTab,
    copied: &mut Option<Copied>,
    running: Option<Duration>,
    view: &mut View,
) {
    if let Some(time) = running {
        // The time shown goes on counting.
        ui.ctx().request_repaint_after(Duration::from_millis(100));
        let told = tr!(
            format!("Executando há {}", duration(time)),
            format!("Running for {}", duration(time))
        );
        return message(ui, t, &told);
    }
    if tab.script.steps.is_empty() && tab.script.note.is_none() {
        let (rect, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
        let cy = rect.center().y;
        ui.painter().text(
            pos2(rect.center().x, cy - 10.0),
            egui::Align2::CENTER_CENTER,
            tr!("O resultado aparece aqui.", "The result shows up here."),
            theme::body(),
            t.muted,
        );
        let keys = Command::Run.shortcut_text();
        ui.painter().text(
            pos2(rect.center().x, cy + 12.0),
            egui::Align2::CENTER_CENTER,
            tr!(
                format!("Pressione {keys} para executar o comando atual"),
                format!("Press {keys} to run the current statement")
            ),
            theme::small(),
            t.muted,
        );
        return;
    }
    tab.shown = tab.shown.min(tab.script.steps.len().saturating_sub(1));
    if tab.script.steps.len() > 1 {
        view.regions.push(strip(ui, t, tab));
    }
    if let Some(note) = &tab.script.note {
        Frame::NONE
            .fill(t.chrome)
            .inner_margin(Margin::symmetric(14, 7))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                let label = ui.label(note);
                label.widget_info(|| WidgetInfo::labeled(Role::Alert, true, note));
            });
    }
    let Some(step) = tab.script.steps.get(tab.shown) else {
        return;
    };
    match &step.result {
        Err(failure) => {
            let at = failure.at.is_some();
            let text = failure.message.clone();
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    Frame::NONE.inner_margin(Margin::same(14)).show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 10.0;
                        let text = RichText::new(text).color(t.danger);
                        // Selectable, so it can be copied and searched for.
                        let label = egui::Label::new(text).wrap().selectable(true);
                        ui.add(label);
                        if at && ui.button(Command::GoToError.name()).clicked() {
                            view.command = Some(Command::GoToError);
                        }
                    });
                });
        }
        Ok(Answer::Message(text)) => {
            let told = done(text, step.took, step.undone);
            Frame::NONE.inner_margin(Margin::same(14)).show(ui, |ui| {
                ui.label(told);
            });
        }
        Ok(Answer::Rows(rows)) => {
            let told = rows_in(rows.row_count(), step.took);
            Panel::top("result_head")
                .exact_size(32.0)
                .frame(
                    Frame::NONE
                        .fill(t.chrome)
                        .inner_margin(Margin::symmetric(14, 0)),
                )
                .show(ui, |ui| {
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.label(RichText::new(told).font(theme::body()).color(t.muted));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let export = tr!("Exportar…", "Export…");
                            if labeled_icon_button(ui, t, Icon::Export, export, true).clicked() {
                                view.command = Some(Command::Export);
                            }
                        });
                    });
                });
            let Some(state) = tab.grids.get_mut(tab.shown) else {
                return;
            };
            let name = if tab.script.steps.len() > 1 {
                let number = tab.shown + 1;
                tr!(format!("Resultado {number}"), format!("Result {number}"))
            } else {
                tr!("Resultado", "Result").to_string()
            };
            for event in grid::show(ui, &name, state, rows) {
                match event {
                    GridEvent::OpenText { at } => view.open_text = Some(at),
                    GridEvent::Copy { area, .. } if area.cells() <= clipboard::MOST_CELLS => {
                        let block = clipboard::block(rows, area);
                        let text = clipboard::text(&block);
                        ui.ctx().copy_text(text.clone());
                        *copied = Some(Copied { text, block });
                    }
                    _ => {}
                }
            }
            view.regions.extend(state.id());
        }
    }
}

/// The results of a text with many statements. It is one stop of the Tab key:
/// the arrows go from one to the next.
fn strip(ui: &mut Ui, t: &Tokens, tab: &mut QueryTab) -> Id {
    let id = ui.scope_id().with("results");
    let (outer, _) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::hover());
    ui.painter().rect_filled(outer, 0.0, t.chrome);
    let response = ui.interact(outer, id, Sense::focusable_noninteractive());
    let line = Stroke::new(1.0, t.line);
    let bottom = ui.painter().round_to_pixel_center(outer.bottom() - 1.0);
    ui.painter().hline(outer.x_range(), bottom, line);

    match list_key(ui, &response, false) {
        Some(ListKey::Leave) => response.surrender_focus(),
        Some(ListKey::Choose | ListKey::Remove) | None => {}
        Some(key) => tab.shown = moved(key, tab.shown, tab.titles.len()),
    }
    let shown = tab.shown;
    // Only the ones around it are laid out, however many there are.
    let first = shown.saturating_sub(AROUND);
    let last = (shown + AROUND + 1).min(tab.titles.len());
    let titles = &tab.titles[first..last];
    let galleys: Vec<_> = (titles.iter().enumerate())
        .map(|(index, title)| {
            let at = first + index;
            let failed = tab.script.steps[at].result.is_err();
            let color = match (failed, at == shown) {
                (true, _) => t.danger,
                (false, true) => t.ink,
                (false, false) => t.muted,
            };
            let font = if at == shown {
                theme::strong()
            } else {
                theme::body()
            };
            let galley = ui.painter().layout_no_wrap(title.clone(), font, color);
            (galley, color)
        })
        .collect();
    // The one that is shown is brought into view.
    let width = |index: usize| galleys[index].0.size().x + 28.0;
    let before: f32 = (0..shown - first).map(width).sum();
    let total: f32 = (0..galleys.len()).map(width).sum();
    let hidden = (before + width(shown - first) - outer.width()).max(0.0);
    let scroll = hidden.min((total - outer.width()).max(0.0)).min(before);

    let painter = ui.painter_at(outer);
    let mut left = outer.left() - scroll;
    let mut clicked = None;
    for (index, (galley, color)) in galleys.iter().enumerate() {
        let at = first + index;
        let size = vec2(width(index), outer.height());
        let rect = Rect::from_min_size(pos2(left, outer.top()), size);
        left += size.x;
        let seen = rect.intersect(outer);
        if seen.width() <= 0.0 {
            continue;
        }
        let one = ui.interact(seen, id.with(at), Sense::CLICK);
        one.widget_info(|| WidgetInfo::selected(Role::Tab, true, at == shown, &titles[index]));
        if at == shown {
            painter.rect_filled(rect, 0.0, t.surface);
        } else if one.hovered() {
            painter.rect_filled(rect, 0.0, t.selection);
        }
        let place = pos2(rect.left() + 14.0, rect.center().y - galley.size().y / 2.0);
        painter.galley(place, galley.clone(), *color);
        let edge = painter.round_to_pixel_center(rect.right() - 1.0);
        painter.vline(edge, rect.y_range(), line);
        if at == shown {
            focus_ring(ui, t, &response, seen);
        }
        if one.clicked() {
            clicked = Some(at);
        }
    }
    tab.shown = clicked.unwrap_or(shown);
    response.widget_info(|| {
        let title = &tab.titles[tab.shown];
        let label = tr!(format!("Resultados, {title}"), format!("Results, {title}"));
        WidgetInfo::labeled(Role::TabList, true, label)
    });
    id
}

/// What a statement that gives no rows did, and how long it took.
fn done(text: &str, took: Duration, undone: bool) -> String {
    let took = duration(took);
    match (crate::i18n::current(), undone) {
        (crate::i18n::Language::Portuguese, false) => format!("{text} Levou {took}."),
        (crate::i18n::Language::Portuguese, true) => format!("{text} Levou {took}. Foi desfeito."),
        (crate::i18n::Language::English, false) => format!("{text} Took {took}."),
        (crate::i18n::Language::English, true) => format!("{text} Took {took}. It was undone."),
    }
}

/// How many rows a statement gave, and how long it took.
fn rows_in(rows: usize, took: Duration) -> String {
    let took = duration(took);
    tr!(
        format!("{} em {took}", count(rows, "linha", "linhas")),
        format!("{} in {took}", count(rows, "row", "rows"))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with, Language::English};

    #[test]
    fn what_a_run_gave_is_told_in_each_language() {
        let took = Duration::from_millis(3);
        assert_eq!(
            done("Tabela criada.", took, true),
            "Tabela criada. Levou 3 ms. Foi desfeito."
        );
        assert_eq!(rows_in(1, took), "1 linha em 3 ms");
        with(English, || {
            assert_eq!(done("Done.", took, false), "Done. Took 3 ms.");
            assert_eq!(done("Done.", took, true), "Done. Took 3 ms. It was undone.");
            assert_eq!(rows_in(1_500, took), "1,500 rows in 3 ms");
        });
    }
}
