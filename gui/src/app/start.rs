//! What is shown when no database is open.

use std::path::{Path, PathBuf};

use egui::{
    accesskit::Role, pos2, vec2, Align2, CornerRadius, Frame, Id, Margin, Painter, Rect, RichText,
    Sense, Stroke, StrokeKind, Ui, WidgetInfo,
};

use super::{
    command::Command,
    widgets::{keycap, list_key, moved, pill, primary, ListKey},
};
use crate::{
    files,
    settings::Recent,
    theme::{self, Tokens},
};

const ROW: f32 = 54.0;
const WIDTH: f32 = 640.0;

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
            top: if room.y > 560.0 { 64 } else { 24 },
            bottom: 20,
        })
        .show(ui, |ui| {
            ui.set_max_width(WIDTH.min(ui.available_width()));
            ui.spacing_mut().item_spacing.y = 0.0;

            // Brand header: geometric emblem + title + subtitle.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                let (emblem_rect, _) = ui.allocate_exact_size(vec2(42.0, 42.0), Sense::hover());
                paint_emblem(ui.painter(), t, emblem_rect);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 10.0;
                        ui.label(RichText::new("FerrousDB").font(theme::title()));
                        let version = concat!("v", env!("CARGO_PKG_VERSION"));
                        let galley = ui.painter().layout_no_wrap(
                            version.to_string(),
                            theme::tiny(),
                            t.muted,
                        );
                        let (badge, _) = ui.allocate_exact_size(
                            vec2(galley.size().x + 12.0, 20.0),
                            Sense::hover(),
                        );
                        pill(
                            ui.painter(),
                            badge.translate(vec2(0.0, 4.0)),
                            version,
                            theme::tiny(),
                            t.muted,
                            t.badge_fill,
                        );
                    });
                    ui.label(
                        RichText::new("Banco de dados SQL embutido com armazenamento paginado")
                            .font(theme::small())
                            .color(t.muted),
                    );
                });
            });

            ui.add_space(26.0);

            // Action strip with primary/secondary actions and shortcut hint.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let open = primary(ui, t, Command::OpenDatabase.name(), enabled);
                if !std::mem::replace(&mut state.focused, true) && recent.is_empty() {
                    open.request_focus();
                }
                if open.clicked() {
                    action = Some(Action::Command(Command::OpenDatabase));
                }
                let new = egui::Button::new(Command::NewDatabase.name())
                    .corner_radius(CornerRadius::same(5));
                if ui.add_enabled(enabled, new).clicked() {
                    action = Some(Action::Command(Command::NewDatabase));
                }
                if ui.available_width() > 210.0 {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("ou solte um arquivo nesta janela")
                            .font(theme::small())
                            .color(t.muted),
                    );
                }
            });

            ui.add_space(30.0);

            if !recent.is_empty() {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(RichText::new("RECENTES").font(theme::tiny()).color(t.muted));
                    let count_text = recent.len().to_string();
                    let galley =
                        ui.painter()
                            .layout_no_wrap(count_text.clone(), theme::tiny(), t.muted);
                    let (badge, _) =
                        ui.allocate_exact_size(vec2(galley.size().x + 10.0, 17.0), Sense::hover());
                    pill(
                        ui.painter(),
                        badge,
                        &count_text,
                        theme::tiny(),
                        t.muted,
                        t.badge_fill,
                    );
                });
                ui.add_space(10.0);
                action = list(ui, t, state, recent, home).or(action.take());
            } else {
                empty_drop_card(ui, t);
            }
        });
    action
}

fn empty_drop_card(ui: &mut Ui, t: &Tokens) {
    Frame::NONE
        .fill(t.surface_alt)
        .stroke(Stroke::new(1.0, t.line))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(20, 22))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.label(
                RichText::new("Nenhum banco aberto recentemente")
                    .font(theme::strong())
                    .color(t.ink),
            );
            ui.label(
                RichText::new(
                    "Abra um arquivo .ferrous existente, crie um banco novo ou arraste o arquivo diretamente para esta janela.",
                )
                .font(theme::body())
                .color(t.muted),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                keycap(ui, t, &Command::OpenDatabase.shortcut_text());
                ui.label(RichText::new("Abrir").font(theme::small()).color(t.muted));
                ui.add_space(12.0);
                keycap(ui, t, &Command::NewDatabase.shortcut_text());
                ui.label(RichText::new("Novo banco").font(theme::small()).color(t.muted));
            });
        });
}

fn paint_emblem(painter: &Painter, t: &Tokens, rect: Rect) {
    painter.rect_filled(rect, 9.0, t.accent);
    // Minimal geometric database cylinder mark in `on_accent`.
    let cx = rect.center().x;
    let cy = rect.center().y;
    let rx = 10.5;
    let stroke = Stroke::new(1.8, t.on_accent);
    // Top ellipse approximation + side walls + two horizontal bands.
    let top_y = cy - 7.5;
    let mid_y = cy;
    let bot_y = cy + 7.5;
    let arc_top = [
        pos2(cx - rx, top_y),
        pos2(cx - rx * 0.6, top_y - 3.0),
        pos2(cx, top_y - 3.8),
        pos2(cx + rx * 0.6, top_y - 3.0),
        pos2(cx + rx, top_y),
        pos2(cx + rx * 0.6, top_y + 3.0),
        pos2(cx, top_y + 3.8),
        pos2(cx - rx * 0.6, top_y + 3.0),
        pos2(cx - rx, top_y),
    ];
    painter.add(egui::Shape::line(arc_top.to_vec(), stroke));
    painter.line_segment([pos2(cx - rx, top_y), pos2(cx - rx, bot_y)], stroke);
    painter.line_segment([pos2(cx + rx, top_y), pos2(cx + rx, bot_y)], stroke);
    for y in [mid_y, bot_y] {
        let curve = [
            pos2(cx - rx, y),
            pos2(cx - rx * 0.6, y + 2.8),
            pos2(cx, y + 3.6),
            pos2(cx + rx * 0.6, y + 2.8),
            pos2(cx + rx, y),
        ];
        painter.add(egui::Shape::line(curve.to_vec(), stroke));
    }
}

fn paint_db_icon(painter: &Painter, rect: Rect, color: egui::Color32) {
    let cx = rect.center().x;
    let cy = rect.center().y;
    let rx = 6.0;
    let stroke = Stroke::new(1.3, color);
    let top_y = cy - 4.5;
    let bot_y = cy + 4.5;
    painter.rect_stroke(
        Rect::from_min_max(pos2(cx - rx, top_y), pos2(cx + rx, bot_y)),
        2.5,
        stroke,
        StrokeKind::Inside,
    );
    painter.hline(cx - rx + 1.0..=cx + rx - 1.0, cy, stroke);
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
    Frame::NONE
        .fill(t.surface_alt)
        .stroke(Stroke::new(1.0, t.line))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(4))
        .show(ui, |ui| {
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
                        if index > 0 {
                            let top = ui.painter().round_to_pixel_center(rect.top());
                            ui.painter().hline(
                                rect.left() + 8.0..=rect.right() - 8.0,
                                top,
                                Stroke::new(1.0, t.line),
                            );
                        }
                        let hovered = line.contains_pointer();
                        let row_rect = rect.shrink2(vec2(2.0, 2.0));
                        if hovered {
                            ui.painter().rect_filled(row_rect, 6.0, t.hover);
                        }
                        if marked {
                            if !hovered {
                                ui.painter().rect_filled(row_rect, 6.0, t.selection);
                            }
                            let stroke = Stroke::new(2.0, t.accent);
                            ui.painter()
                                .rect_stroke(row_rect, 6.0, stroke, StrokeKind::Inside);
                            if reveal {
                                ui.scroll_to_rect(rect, None);
                            }
                        }
                        let forget = hovered
                            .then(|| forget_button(ui, t, rect, id.with(("forget", index)), &name));

                        // File emblem on the left.
                        let icon_rect = Rect::from_center_size(
                            pos2(rect.left() + 22.0, rect.center().y),
                            vec2(24.0, 24.0),
                        );
                        ui.painter().rect_filled(icon_rect, 5.0, t.badge_fill);
                        paint_db_icon(
                            ui.painter(),
                            icon_rect,
                            if gone { t.muted } else { t.accent },
                        );

                        let left = rect.left() + 44.0;
                        let folder = files::folder(&recent.path, home);
                        let note = if gone {
                            format!("{folder}  ·  não encontrado")
                        } else {
                            folder
                        };
                        let room =
                            Rect::from_min_max(rect.min, pos2(rect.right() - 94.0, rect.bottom()));
                        let painter = ui.painter().with_clip_rect(room);
                        let color = if gone { t.muted } else { t.ink };
                        painter.text(
                            pos2(left, rect.top() + 18.0),
                            Align2::LEFT_CENTER,
                            &name,
                            theme::strong(),
                            color,
                        );
                        painter.text(
                            pos2(left, rect.top() + 37.0),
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
        });
    action
}

fn forget_button(ui: &Ui, t: &Tokens, row: Rect, id: Id, name: &str) -> bool {
    let rect = Rect::from_min_max(
        pos2(row.right() - 82.0, row.top() + 13.0),
        row.max - vec2(10.0, 13.0),
    );
    let response = ui.interact(rect, id, Sense::CLICK);
    let label = format!("Remover {name} da lista");
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, &label));
    if response.hovered() {
        ui.painter().rect_filled(rect, 4.0, t.danger_fill);
    }
    let color = if response.hovered() {
        t.danger
    } else {
        t.muted
    };
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        "Remover",
        theme::small(),
        color,
    );
    response.clicked()
}
