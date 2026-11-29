//! What is shown when no database is open.

use std::path::{Path, PathBuf};

use egui::{
    accesskit::Role, pos2, vec2, Align2, Frame, Id, Margin, Rect, RichText, Sense, Stroke,
    StrokeKind, Ui, WidgetInfo,
};

use super::{
    command::Command,
    widgets::{list_key, moved, primary, ListKey},
};
use crate::{
    files,
    settings::Recent,
    theme::{self, Tokens},
};

const ROW: f32 = 48.0;
const WIDTH: f32 = 620.0;

#[derive(Default)]
pub struct StartState {
    at: usize,
    /// Recent files that are not there anymore. Looked up once, so a slow
    /// disk does not slow every frame.
    missing: Option<Vec<PathBuf>>,
    pub id: Option<Id>,
    focused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Command(Command),
    Open(PathBuf),
    Forget(PathBuf),
}

impl StartState {
    /// Looks for the recent files again the next time they are shown.
    pub fn look_again(&mut self) {
        self.missing = None;
        self.focused = false;
    }
}

pub fn show(
    ui: &mut Ui,
    state: &mut StartState,
    recent: &[Recent],
    home: Option<&Path>,
    enabled: bool,
) -> Option<Action> {
    let t = Tokens::of(ui);
    let mut action = None;
    let room = ui.available_size();
    Frame::NONE
        .inner_margin(Margin {
            left: if room.x > 900.0 { 88 } else { 32 },
            right: 32,
            top: if room.y > 560.0 { 72 } else { 28 },
            bottom: 16,
        })
        .show(ui, |ui| {
            ui.set_max_width(WIDTH.min(ui.available_width()));
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.label(RichText::new("FerrousDB").font(theme::title()));
            ui.add_space(22.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let open = primary(ui, t, Command::OpenDatabase.name(), enabled);
                if !std::mem::replace(&mut state.focused, true) && recent.is_empty() {
                    open.request_focus();
                }
                if open.clicked() {
                    action = Some(Action::Command(Command::OpenDatabase));
                }
                let new = egui::Button::new(Command::NewDatabase.name());
                if ui.add_enabled(enabled, new).clicked() {
                    action = Some(Action::Command(Command::NewDatabase));
                }
                ui.add_space(8.0);
                ui.label(RichText::new("ou solte um arquivo nesta janela").color(t.muted));
            });
            ui.add_space(36.0);
            if !recent.is_empty() {
                ui.label(RichText::new("Recentes").color(t.muted));
                ui.add_space(8.0);
                action = list(ui, t, state, recent, home).or(action.take());
            }
        });
    action
}

fn list(
    ui: &mut Ui,
    t: &Tokens,
    state: &mut StartState,
    recent: &[Recent],
    home: Option<&Path>,
) -> Option<Action> {
    let missing = state.missing.get_or_insert_with(|| {
        let paths = recent.iter().map(|recent| recent.path.clone());
        paths.filter(|path| !path.is_file()).collect()
    });
    let id = ui.scope_id().with("recent");
    let first = state.id.replace(id).is_none();
    let area = ui.available_rect_before_wrap();
    let response = ui.interact(area, id, Sense::focusable_noninteractive());
    if first {
        response.request_focus();
    }
    state.at = state.at.min(recent.len() - 1);
    let mut action = None;
    let mut reveal = false;
    match list_key(ui, &response, true) {
        Some(ListKey::Choose) => action = Some(Action::Open(recent[state.at].path.clone())),
        Some(ListKey::Remove) => action = Some(Action::Forget(recent[state.at].path.clone())),
        Some(ListKey::Leave) => response.surrender_focus(),
        Some(key) => {
            state.at = moved(key, state.at, recent.len());
            reveal = true;
        }
        None => {}
    }
    response.widget_info(|| {
        let name = files::name(&recent[state.at].path);
        WidgetInfo::labeled(Role::ListBox, true, format!("Recentes, {name}"))
    });

    let focused = response.has_focus();
    egui::ScrollArea::vertical()
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for (index, recent) in recent.iter().enumerate() {
                let marked = focused && index == state.at;
                let gone = missing.contains(&recent.path);
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
                let line = ui.interact(rect, id.with(index), Sense::CLICK);
                let name = files::name(&recent.path);
                line.widget_info(|| WidgetInfo::labeled(Role::ListBoxOption, true, &name));
                let top = ui.painter().round_to_pixel_center(rect.top());
                ui.painter()
                    .hline(rect.x_range(), top, Stroke::new(1.0, t.line));
                // Over the button that forgets it, it is still over the line.
                let hovered = line.contains_pointer();
                if hovered {
                    ui.painter().rect_filled(rect, 0.0, t.selection);
                }
                if marked {
                    let stroke = Stroke::new(2.0, t.accent);
                    ui.painter()
                        .rect_stroke(rect, 0.0, stroke, StrokeKind::Inside);
                    if reveal {
                        ui.scroll_to_rect(rect, None);
                    }
                }
                let forget =
                    hovered.then(|| forget_button(ui, t, rect, id.with(("forget", index)), &name));
                let left = rect.left() + 10.0;
                let note = if gone {
                    format!("{}  (não encontrado)", files::folder(&recent.path, home))
                } else {
                    files::folder(&recent.path, home)
                };
                let room = Rect::from_min_max(rect.min, pos2(rect.right() - 90.0, rect.bottom()));
                let painter = ui.painter().with_clip_rect(room);
                let color = if gone { t.muted } else { t.ink };
                painter.text(
                    pos2(left, rect.top() + 15.0),
                    Align2::LEFT_CENTER,
                    &name,
                    theme::strong(),
                    color,
                );
                painter.text(
                    pos2(left, rect.top() + 34.0),
                    Align2::LEFT_CENTER,
                    note,
                    theme::small(),
                    t.muted,
                );
                if forget == Some(true) {
                    action = Some(Action::Forget(recent.path.clone()));
                } else if line.clicked() {
                    action = Some(Action::Open(recent.path.clone()));
                }
            }
        });
    action
}

fn forget_button(ui: &Ui, t: &Tokens, row: Rect, id: Id, name: &str) -> bool {
    let rect = Rect::from_min_max(
        pos2(row.right() - 84.0, row.top() + 10.0),
        row.max - vec2(8.0, 10.0),
    );
    let response = ui.interact(rect, id, Sense::CLICK);
    let label = format!("Remover {name} da lista");
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, &label));
    let color = if response.hovered() { t.ink } else { t.muted };
    ui.painter().text(
        rect.right_center(),
        Align2::RIGHT_CENTER,
        "Remover",
        theme::body(),
        color,
    );
    response.clicked()
}
