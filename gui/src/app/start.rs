//! What is shown when no database is open.

use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

use egui::{
    accesskit::Role, pos2, vec2, Align2, Color32, ColorImage, CornerRadius, Frame, Id, Margin,
    Painter, Rect, RichText, Sense, Stroke, StrokeKind, TextureFilter, TextureHandle,
    TextureOptions, Ui, WidgetInfo,
};

use super::{
    command::Command,
    widgets::{keycap, list_key, moved, paint_icon, pill, primary, Icon, ListKey},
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
    logo: Option<TextureHandle>,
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

            // Brand header: project icon + title + subtitle.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 14.0;
                let logo = state.logo.get_or_insert_with(|| {
                    ui.ctx().load_texture(
                        "ferrousdb-logo",
                        logo_image().clone(),
                        TextureOptions::LINEAR.with_mipmap_mode(Some(TextureFilter::Linear)),
                    )
                });
                let (emblem_rect, _) = ui.allocate_exact_size(vec2(46.0, 46.0), Sense::hover());
                let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                ui.painter()
                    .image(logo.id(), emblem_rect, uv, Color32::WHITE);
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
                        RichText::new(tr!(
                            "Banco de dados SQL embutido com armazenamento paginado",
                            "Embedded SQL database with paged storage"
                        ))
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
                        RichText::new(tr!(
                            "ou solte um arquivo nesta janela",
                            "or drop a file in this window"
                        ))
                        .font(theme::small())
                        .color(t.muted),
                    );
                }
            });

            ui.add_space(30.0);

            if !recent.is_empty() {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(
                        RichText::new(tr!("RECENTES", "RECENT"))
                            .font(theme::tiny())
                            .color(t.muted),
                    );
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
                RichText::new(tr!(
                    "Nenhum banco aberto recentemente",
                    "No database opened recently"
                ))
                    .font(theme::strong())
                    .color(t.ink),
            );
            ui.label(
                RichText::new(tr!(
                    "Abra um arquivo .ferrous existente, crie um banco novo ou arraste o arquivo diretamente para esta janela.",
                    "Open an existing .ferrous file, create a new database or drag the file straight into this window.",
                ))
                .font(theme::body())
                .color(t.muted),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                keycap(ui, t, &Command::OpenDatabase.shortcut_text());
                ui.label(RichText::new(tr!("Abrir", "Open")).font(theme::small()).color(t.muted));
                ui.add_space(12.0);
                keycap(ui, t, &Command::NewDatabase.shortcut_text());
                ui.label(RichText::new(tr!("Novo banco", "New database")).font(theme::small()).color(t.muted));
            });
        });
}

fn logo_image() -> &'static ColorImage {
    static IMAGE: OnceLock<ColorImage> = OnceLock::new();
    IMAGE.get_or_init(|| {
        let icon = eframe::icon_data::from_png_bytes(include_bytes!(
            "../../assets/icon/ferrousdb-256.png"
        ))
        .expect("the icon is a PNG file");
        ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba)
    })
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
        let label = tr!(format!("Recentes, {name}"), format!("Recent, {name}"));
        WidgetInfo::labeled(Role::ListBox, true, label)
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
                            tr!(
                                format!("{folder}  ·  não encontrado"),
                                format!("{folder}  ·  not found")
                            )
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
    let rect = Rect::from_center_size(pos2(row.right() - 22.0, row.center().y), vec2(26.0, 26.0));
    let response = ui.interact(rect, id, Sense::CLICK);
    let label = tr!(
        format!("Remover {name} da lista"),
        format!("Remove {name} from the list")
    );
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, &label));
    if response.hovered() {
        ui.painter().rect_filled(rect, 5.0, t.danger_fill);
    }
    let color = if response.hovered() {
        t.danger
    } else {
        t.muted
    };
    paint_icon(ui.painter(), rect.center(), Icon::Close, color);
    let response = response.on_hover_text(tr!("Remover da lista", "Remove from the list"));
    response.clicked()
}
