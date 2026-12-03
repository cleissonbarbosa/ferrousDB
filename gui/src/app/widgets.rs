//! Pieces the parts of the window share.

use egui::{
    accesskit::Role, vec2, Align, Align2, EventFilter, Frame, Id, Key, Layout, Margin, Modifiers,
    Panel, Popup, PopupCloseBehavior, Rect, Response, RichText, Sense, Stroke, StrokeKind, Ui,
    WidgetInfo,
};

use crate::theme::{self, Tokens};

pub fn focus_ring(ui: &Ui, t: &Tokens, response: &Response, rect: Rect) {
    if response.has_focus() {
        let stroke = Stroke::new(2.0, t.accent);
        ui.painter()
            .rect_stroke(rect, 0.0, stroke, StrokeKind::Inside);
    }
}

/// The keys pressed in a list that moves its own mark. The list is one stop
/// of the Tab key, however long it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListKey {
    Previous,
    Next,
    First,
    Last,
    Choose,
    Remove,
    Leave,
}

/// The key pressed in the list that is `response`, when it has the keyboard.
pub fn list_key(ui: &Ui, response: &Response, vertical: bool) -> Option<ListKey> {
    if !response.has_focus() {
        return None;
    }
    ui.memory_mut(|memory| {
        memory.set_focus_lock_filter(
            response.id,
            EventFilter {
                tab: false,
                horizontal_arrows: !vertical,
                vertical_arrows: vertical,
                escape: false,
            },
        );
    });
    let (previous, next) = if vertical {
        (Key::ArrowUp, Key::ArrowDown)
    } else {
        (Key::ArrowLeft, Key::ArrowRight)
    };
    let keys = [
        (previous, ListKey::Previous),
        (next, ListKey::Next),
        (Key::Home, ListKey::First),
        (Key::End, ListKey::Last),
        (Key::Enter, ListKey::Choose),
        (Key::Space, ListKey::Choose),
        (Key::Delete, ListKey::Remove),
        (Key::Escape, ListKey::Leave),
    ];
    ui.input_mut(|i| {
        let mut pressed = keys
            .into_iter()
            .filter(|(key, _)| i.consume_key(Modifiers::NONE, *key));
        pressed.next().map(|(_, meaning)| meaning)
    })
}

/// Where a list's mark goes. It stops at the ends.
pub fn moved(key: ListKey, at: usize, len: usize) -> usize {
    let last = len.saturating_sub(1);
    match key {
        ListKey::Previous => at.saturating_sub(1).min(last),
        ListKey::Next => (at + 1).min(last),
        ListKey::First => 0,
        ListKey::Last => last,
        ListKey::Choose | ListKey::Remove | ListKey::Leave => at.min(last),
    }
}

pub fn toolbar(ui: &mut Ui, t: &Tokens, add: impl FnOnce(&mut Ui)) {
    Panel::top("toolbar")
        .exact_size(44.0)
        .frame(
            Frame::NONE
                .fill(t.surface)
                .inner_margin(Margin::symmetric(14, 0)),
        )
        .show(ui, |ui| {
            let rect = ui.max_rect();
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                add(ui);
            });
            let y = ui.painter().round_to_pixel_center(rect.bottom() - 0.5);
            ui.painter()
                .hline(rect.x_range(), y, Stroke::new(1.0, t.line));
        });
}

/// A button for the main action of a panel.
pub fn primary(ui: &mut Ui, t: &Tokens, label: &str, enabled: bool) -> Response {
    let text = RichText::new(label)
        .font(theme::strong())
        .color(t.on_accent);
    let button = egui::Button::new(text)
        .fill(t.accent)
        .stroke(Stroke::new(1.0, t.accent))
        .corner_radius(egui::CornerRadius::same(5));
    ui.add_enabled(enabled, button)
}

/// Draws a compact rounded pill badge with `text` centered inside `rect`.
pub fn pill(
    painter: &egui::Painter,
    rect: Rect,
    text: &str,
    font: egui::FontId,
    fg: egui::Color32,
    bg: egui::Color32,
) {
    painter.rect_filled(rect, 4.0, bg);
    painter.text(rect.center(), Align2::CENTER_CENTER, text, font, fg);
}

/// Draws a crisp keyboard shortcut chip (keycap style) inline in a toolbar/card.
pub fn keycap(ui: &mut Ui, t: &Tokens, text: &str) {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), theme::small(), t.muted);
    let size = vec2(galley.size().x + 12.0, 22.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect_filled(rect, 4.0, t.badge_fill);
    ui.painter()
        .rect_stroke(rect, 4.0, Stroke::new(1.0, t.line), StrokeKind::Inside);
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, t.muted);
}

/// Crisp 14×14 geometric vector icons drawn directly with `egui::Painter`
/// (zero font-glyph fallback dependency across platforms).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Plus,
    Minus,
    Close,
    ArrowUp,
    ArrowDown,
    ChevronDown,
    Play,
    PlayAll,
    Save,
    History,
    Trash,
    Undo,
    Fit,
    Layout,
    Copy,
    Table,
    Export,
    Sun,
    Moon,
}

/// Paints `icon` centered inside a 14×14 box around `c` with `color`.
pub fn paint_icon(painter: &egui::Painter, c: egui::Pos2, icon: Icon, color: egui::Color32) {
    let s = Stroke::new(1.5, color);
    let thin = Stroke::new(1.3, color);
    match icon {
        Icon::Plus => {
            painter.line_segment([c - vec2(4.5, 0.0), c + vec2(4.5, 0.0)], s);
            painter.line_segment([c - vec2(0.0, 4.5), c + vec2(0.0, 4.5)], s);
        }
        Icon::Minus => {
            painter.line_segment([c - vec2(4.5, 0.0), c + vec2(4.5, 0.0)], s);
        }
        Icon::Close => {
            for (x, y) in [(3.8, 3.8), (3.8, -3.8)] {
                let d = vec2(x, y);
                painter.line_segment([c - d, c + d], s);
            }
        }
        Icon::ArrowUp => {
            painter.line_segment([c + vec2(0.0, 4.5), c - vec2(0.0, 4.5)], s);
            painter.add(egui::Shape::line(
                vec![
                    c + vec2(-3.5, -1.0),
                    c + vec2(0.0, -4.5),
                    c + vec2(3.5, -1.0),
                ],
                s,
            ));
        }
        Icon::ArrowDown => {
            painter.line_segment([c - vec2(0.0, 4.5), c + vec2(0.0, 4.5)], s);
            painter.add(egui::Shape::line(
                vec![c + vec2(-3.5, 1.0), c + vec2(0.0, 4.5), c + vec2(3.5, 1.0)],
                s,
            ));
        }
        Icon::ChevronDown => {
            painter.add(egui::Shape::line(
                vec![
                    c + vec2(-4.0, -1.8),
                    c + vec2(0.0, 2.2),
                    c + vec2(4.0, -1.8),
                ],
                s,
            ));
        }
        Icon::Play => {
            let pts = vec![
                c + vec2(-3.0, -4.5),
                c + vec2(4.5, 0.0),
                c + vec2(-3.0, 4.5),
            ];
            painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        Icon::PlayAll => {
            for dx in [-4.5, 0.5] {
                let pts = vec![
                    c + vec2(dx, -4.0),
                    c + vec2(dx + 4.5, 0.0),
                    c + vec2(dx, 4.0),
                ];
                painter.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
            }
        }
        Icon::Save => {
            // Minimal floppy / save outline.
            let r = Rect::from_center_size(c, vec2(11.0, 11.0));
            let pts = vec![
                r.left_top(),
                egui::pos2(r.right() - 3.0, r.top()),
                egui::pos2(r.right(), r.top() + 3.0),
                r.right_bottom(),
                r.left_bottom(),
            ];
            painter.add(egui::Shape::closed_line(pts, thin));
            let inner = Rect::from_min_max(
                egui::pos2(r.left() + 2.5, r.top() + 5.5),
                egui::pos2(r.right() - 2.5, r.bottom()),
            );
            painter.rect_stroke(inner, 0.0, thin, StrokeKind::Inside);
            painter.line_segment(
                [
                    egui::pos2(r.left() + 3.0, r.top() + 2.5),
                    egui::pos2(r.right() - 4.0, r.top() + 2.5),
                ],
                thin,
            );
        }
        Icon::History => {
            // Clock circle with hands.
            painter.circle_stroke(c, 5.5, thin);
            painter.line_segment([c, c + vec2(0.0, -3.2)], thin);
            painter.line_segment([c, c + vec2(2.6, 1.4)], thin);
        }
        Icon::Trash => {
            // Minimal trash bin.
            painter.line_segment([c + vec2(-5.0, -3.5), c + vec2(5.0, -3.5)], thin);
            painter.line_segment([c + vec2(-2.0, -5.5), c + vec2(2.0, -5.5)], thin);
            let body = Rect::from_min_max(c + vec2(-3.8, -3.5), c + vec2(3.8, 5.0));
            painter.rect_stroke(body, 1.0, thin, StrokeKind::Inside);
            painter.line_segment([c + vec2(-1.4, -1.2), c + vec2(-1.4, 3.0)], thin);
            painter.line_segment([c + vec2(1.4, -1.2), c + vec2(1.4, 3.0)], thin);
        }
        Icon::Undo => {
            // Curved-back arrow.
            painter.add(egui::Shape::line(
                vec![
                    c + vec2(-1.5, -4.5),
                    c + vec2(-5.0, -1.5),
                    c + vec2(-1.5, 1.5),
                ],
                thin,
            ));
            painter.add(egui::Shape::line(
                vec![
                    c + vec2(-4.5, -1.5),
                    c + vec2(2.5, -1.5),
                    c + vec2(4.5, 0.5),
                    c + vec2(4.5, 2.5),
                    c + vec2(2.5, 4.5),
                    c + vec2(-2.0, 4.5),
                ],
                thin,
            ));
        }
        Icon::Fit => {
            // Four corner viewframe brackets.
            let d = 5.0;
            let k = 2.5;
            for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
                let corner = c + vec2(sx * d, sy * d);
                painter.add(egui::Shape::line(
                    vec![
                        corner + vec2(-sx * k, 0.0),
                        corner,
                        corner + vec2(0.0, -sy * k),
                    ],
                    thin,
                ));
            }
        }
        Icon::Layout => {
            // Two linked nodes representing ER auto-layout.
            let a = Rect::from_min_size(c + vec2(-6.0, -5.0), vec2(5.0, 4.5));
            let b = Rect::from_min_size(c + vec2(1.0, 0.5), vec2(5.0, 4.5));
            painter.rect_stroke(a, 1.0, thin, StrokeKind::Inside);
            painter.rect_stroke(b, 1.0, thin, StrokeKind::Inside);
            painter.line_segment(
                [a.right_center(), egui::pos2(b.center().x, a.center().y)],
                thin,
            );
            painter.line_segment(
                [egui::pos2(b.center().x, a.center().y), b.center_top()],
                thin,
            );
        }
        Icon::Copy => {
            let back = Rect::from_min_size(c + vec2(-5.0, -5.0), vec2(7.0, 8.0));
            let front = Rect::from_min_size(c + vec2(-2.0, -2.0), vec2(7.0, 8.0));
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(back.left(), back.bottom() - 2.0),
                    back.left_top(),
                    egui::pos2(back.right(), back.top()),
                    egui::pos2(back.right(), back.top() + 2.5),
                ],
                thin,
            ));
            painter.rect_stroke(front, 1.5, thin, StrokeKind::Inside);
        }
        Icon::Table => {
            let r = Rect::from_center_size(c, vec2(12.0, 10.0));
            painter.rect_stroke(r, 1.5, thin, StrokeKind::Inside);
            painter.hline(r.x_range(), r.top() + 3.5, thin);
            painter.vline(r.left() + 4.5, r.top() + 3.5..=r.bottom(), thin);
        }
        Icon::Export => {
            // Tray with upward/outward arrow.
            painter.add(egui::Shape::line(
                vec![
                    c + vec2(-5.0, 1.5),
                    c + vec2(-5.0, 5.0),
                    c + vec2(5.0, 5.0),
                    c + vec2(5.0, 1.5),
                ],
                thin,
            ));
            painter.line_segment([c + vec2(0.0, 2.0), c + vec2(0.0, -5.0)], thin);
            painter.add(egui::Shape::line(
                vec![
                    c + vec2(-3.0, -2.0),
                    c + vec2(0.0, -5.0),
                    c + vec2(3.0, -2.0),
                ],
                thin,
            ));
        }
        Icon::Sun => {
            painter.circle_stroke(c, 2.8, thin);
            for i in 0..8 {
                let a = std::f32::consts::FRAC_PI_4 * i as f32;
                let dir = vec2(a.cos(), a.sin());
                painter.line_segment([c + dir * 4.4, c + dir * 6.0], thin);
            }
        }
        Icon::Moon => {
            // Crescent moon formed by two intersecting circles with the cutout facing up-right.
            let r1 = 5.2_f32;
            let r2 = 4.4_f32;
            let offset = vec2(3.0, -3.0);
            let d = offset.length();
            let theta = offset.y.atan2(offset.x);
            let a1 = ((d * d + r1 * r1 - r2 * r2) / (2.0 * d * r1)).acos();
            let start1 = theta + a1;
            let end1 = theta - a1 + std::f32::consts::TAU;
            let mut pts: Vec<egui::Pos2> = (0..=14)
                .map(|i| {
                    let a = start1 + (end1 - start1) * (i as f32 / 14.0);
                    c + vec2(r1 * a.cos(), r1 * a.sin())
                })
                .collect();
            let p_end = *pts.last().unwrap() - (c + offset);
            let p_start = pts[0] - (c + offset);
            let mut ang_b = p_end.y.atan2(p_end.x);
            let ang_a = p_start.y.atan2(p_start.x);
            if ang_b < ang_a {
                ang_b += std::f32::consts::TAU;
            }
            for i in 1..10 {
                let a = ang_b + (ang_a - ang_b) * (i as f32 / 10.0);
                pts.push(c + offset + vec2(r2 * a.cos(), r2 * a.sin()));
            }
            painter.add(egui::Shape::closed_line(pts, thin));
        }
    }
}

/// Square bordered icon button (`28×28`) with accessible label, focus ring, and tooltip.
pub fn icon_button(
    ui: &mut Ui,
    t: &Tokens,
    icon: Icon,
    label: &str,
    tooltip: &str,
    enabled: bool,
) -> Response {
    icon_button_sized(ui, t, icon, label, tooltip, enabled, vec2(28.0, 28.0), true)
}

/// Compact borderless icon button (for status bar, dismiss buttons, find close, etc.).
pub fn icon_button_borderless(
    ui: &mut Ui,
    t: &Tokens,
    icon: Icon,
    label: &str,
    tooltip: &str,
    enabled: bool,
    size: egui::Vec2,
) -> Response {
    icon_button_sized(ui, t, icon, label, tooltip, enabled, size, false)
}

#[allow(clippy::too_many_arguments)]
fn icon_button_sized(
    ui: &mut Ui,
    t: &Tokens,
    icon: Icon,
    label: &str,
    tooltip: &str,
    enabled: bool,
    size: egui::Vec2,
    bordered: bool,
) -> Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));
    let hovered = enabled && response.hovered();
    let down = enabled && response.is_pointer_button_down_on();
    if down {
        ui.painter().rect_filled(rect, 5.0, t.selection);
    } else if hovered {
        ui.painter().rect_filled(rect, 5.0, t.hover);
    } else if bordered {
        ui.painter().rect_filled(rect, 5.0, t.surface);
    }
    if bordered {
        let border_color = if down {
            t.accent
        } else if hovered {
            t.muted
        } else {
            t.line
        };
        ui.painter().rect_stroke(
            rect,
            5.0,
            Stroke::new(1.0, border_color),
            StrokeKind::Inside,
        );
    }
    let fg = if !enabled {
        t.muted.gamma_multiply(0.5)
    } else if hovered || down || bordered {
        t.ink
    } else {
        t.muted
    };
    paint_icon(ui.painter(), rect.center(), icon, fg);
    focus_ring(ui, t, &response, rect);
    if !tooltip.is_empty() {
        response.on_hover_text(tooltip)
    } else {
        response
    }
}

/// Secondary button with a crisp leading geometric icon and accessible text label.
pub fn labeled_icon_button(
    ui: &mut Ui,
    t: &Tokens,
    icon: Icon,
    label: &str,
    enabled: bool,
) -> Response {
    let fg_text = if enabled {
        t.ink
    } else {
        t.muted.gamma_multiply(0.55)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), theme::body(), fg_text);
    let size = vec2(10.0 + 14.0 + 7.0 + galley.size().x + 12.0, 28.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));
    let hovered = enabled && response.hovered();
    let down = enabled && response.is_pointer_button_down_on();
    let fill = if down {
        t.selection
    } else if hovered {
        t.hover
    } else {
        t.surface
    };
    let border = if down {
        t.accent
    } else if hovered {
        t.muted
    } else {
        t.line
    };
    ui.painter().rect_filled(rect, 5.0, fill);
    ui.painter()
        .rect_stroke(rect, 5.0, Stroke::new(1.0, border), StrokeKind::Inside);
    let icon_color = if !enabled {
        t.muted.gamma_multiply(0.5)
    } else if hovered || down {
        t.ink
    } else {
        t.muted
    };
    paint_icon(
        ui.painter(),
        egui::pos2(rect.left() + 17.0, rect.center().y),
        icon,
        icon_color,
    );
    ui.painter().galley(
        egui::pos2(rect.left() + 31.0, rect.center().y - galley.size().y / 2.0),
        galley,
        fg_text,
    );
    focus_ring(ui, t, &response, rect);
    response
}

/// Primary accent button with a crisp leading geometric icon.
pub fn primary_icon(ui: &mut Ui, t: &Tokens, icon: Icon, label: &str, enabled: bool) -> Response {
    let fg = if enabled {
        t.on_accent
    } else {
        t.on_accent.gamma_multiply(0.6)
    };
    let fill = if enabled {
        t.accent
    } else {
        t.accent.gamma_multiply(0.55)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), theme::strong(), fg);
    let size = vec2(11.0 + 13.0 + 7.0 + galley.size().x + 13.0, 28.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));
    let bg = if enabled && response.hovered() {
        fill.lerp_to_gamma(t.ink, 0.12)
    } else {
        fill
    };
    ui.painter().rect_filled(rect, 5.0, bg);
    paint_icon(
        ui.painter(),
        egui::pos2(rect.left() + 17.0, rect.center().y),
        icon,
        fg,
    );
    ui.painter().galley(
        egui::pos2(rect.left() + 31.0, rect.center().y - galley.size().y / 2.0),
        galley,
        fg,
    );
    focus_ring(ui, t, &response, rect);
    response
}

/// A box that is on or off, in a cell. Returns whether it was changed.
pub fn bare_check(ui: &mut Ui, t: &Tokens, cell: Rect, id: Id, on: &mut bool, label: &str) -> bool {
    let response = ui.interact(cell, id, Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::CheckBox, true, *on, label));
    let square = Rect::from_center_size(cell.center(), vec2(16.0, 16.0));
    paint_check(ui, t, square, *on, response.hovered());
    focus_ring(ui, t, &response, cell);
    if response.clicked() {
        *on = !*on;
    }
    response.clicked()
}

fn paint_check(ui: &Ui, t: &Tokens, square: Rect, on: bool, hovered: bool) {
    if on {
        ui.painter().rect_filled(square, 4.0, t.accent);
        if hovered {
            ui.painter()
                .rect_stroke(square, 4.0, Stroke::new(1.0, t.ink), StrokeKind::Inside);
        }
        let tick = [vec2(-4.2, 0.2), vec2(-1.2, 3.2), vec2(4.6, -3.6)];
        let points = tick.map(|offset| square.center() + offset).to_vec();
        let stroke = Stroke::new(2.0, t.on_accent);
        ui.painter().add(egui::Shape::line(points, stroke));
    } else {
        let fill = if hovered { t.hover } else { t.surface };
        ui.painter().rect_filled(square, 4.0, fill);
        let border = Stroke::new(1.0, if hovered { t.ink } else { t.muted });
        ui.painter()
            .rect_stroke(square, 4.0, border, StrokeKind::Inside);
    }
}

/// A box that is on or off, with what it is for.
pub fn check_box(ui: &mut Ui, t: &Tokens, on: &mut bool, label: &str) -> Response {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), theme::body(), t.ink);
    let size = vec2(26.0 + galley.size().x + 6.0, 28.0);
    let (rect, mut response) = ui.allocate_exact_size(size, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response.widget_info(|| WidgetInfo::selected(Role::CheckBox, true, *on, label));
    let center = rect.left_center() + vec2(9.0, 0.0);
    let square = Rect::from_center_size(center, vec2(16.0, 16.0));
    paint_check(ui, t, square, *on, response.hovered());
    let at = rect.left_center() + vec2(26.0, -galley.size().y / 2.0);
    ui.painter().galley(at, galley, t.ink);
    focus_ring(ui, t, &response, rect.expand2(vec2(3.0, 0.0)));
    response
}

/// Things of which one is chosen, side by side. It is one stop of the Tab key:
/// the arrows choose. Returns the one that was chosen now.
pub fn segments(
    ui: &mut Ui,
    t: &Tokens,
    label: &str,
    names: &[&str],
    chosen: usize,
) -> Option<usize> {
    let galleys: Vec<_> = (names.iter())
        .map(|name| {
            let name = name.to_string();
            ui.painter().layout_no_wrap(name, theme::body(), t.ink)
        })
        .collect();
    let width: f32 = galleys.iter().map(|galley| galley.size().x + 24.0).sum();
    let (rect, _) = ui.allocate_exact_size(vec2(width, 28.0), Sense::hover());
    let id = ui.scope_id().with(("segments", label));
    let response = ui.interact(rect, id, Sense::focusable_noninteractive());
    let mut picked = None;
    match list_key(ui, &response, false) {
        Some(ListKey::Leave) => response.surrender_focus(),
        Some(ListKey::Choose | ListKey::Remove) | None => {}
        Some(key) => picked = Some(moved(key, chosen, names.len())),
    }
    let line = Stroke::new(1.0, t.line);
    let mut left = rect.left();
    for (at, galley) in galleys.into_iter().enumerate() {
        let cell = Rect::from_min_size(
            egui::pos2(left, rect.top()),
            vec2(galley.size().x + 24.0, rect.height()),
        );
        left = cell.right();
        let one = ui.interact(cell, id.with(at), Sense::CLICK);
        let on = at == chosen;
        one.widget_info(|| WidgetInfo::selected(Role::RadioButton, true, on, names[at]));
        if on || one.hovered() {
            ui.painter().rect_filled(cell, 0.0, t.selection);
        }
        let color = if on { t.ink } else { t.muted };
        let place = cell.center() - galley.size() / 2.0;
        ui.painter()
            .galley_with_override_text_color(place, galley, color);
        if at > 0 {
            let x = ui.painter().round_to_pixel_center(cell.left());
            ui.painter().vline(x, cell.y_range(), line);
        }
        if one.clicked() {
            picked = Some(at);
        }
    }
    let border = Stroke::new(1.0, t.line.lerp_to_gamma(t.muted, 0.35));
    ui.painter()
        .rect_stroke(rect, 5.0, border, StrokeKind::Inside);
    focus_ring(ui, t, &response, rect);
    response.widget_info(|| {
        let told = format!("{label}, {}", names[chosen]);
        WidgetInfo::labeled(Role::RadioGroup, true, told)
    });
    picked.filter(|at| *at != chosen)
}

/// One of the things that can be chosen in a cell.
pub struct Choice {
    pub label: String,
    /// Whether it is one of several that are on.
    pub on: bool,
}

impl Choice {
    pub fn plain(label: &str) -> Self {
        Choice {
            label: label.to_string(),
            on: false,
        }
    }
}

/// A cell that shows `text` and opens a list. Returns the one that was picked.
/// With `chosen`, one of them is the choice; without, each is on or off, and
/// the list stays open.
#[allow(clippy::too_many_arguments)]
pub fn choice(
    ui: &mut Ui,
    t: &Tokens,
    id: Id,
    cell: Rect,
    label: &str,
    text: &str,
    options: &[Choice],
    chosen: Option<usize>,
    enabled: bool,
) -> (Response, Option<usize>) {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let response = ui.interact(cell, id, sense);
    response.widget_info(|| {
        let mut info = WidgetInfo::labeled(Role::ComboBox, enabled, label);
        info.current_text_value = Some(text.to_string());
        info
    });
    let painter = ui.painter_at(cell);
    let room = Rect::from_min_max(cell.min, cell.max - vec2(22.0, 0.0));
    let clip = room.intersect(painter.clip_rect());
    painter.with_clip_rect(clip).text(
        cell.left_center() + vec2(10.0, 0.0),
        Align2::LEFT_CENTER,
        text,
        theme::body(),
        t.ink,
    );
    let color = if response.hovered() && enabled {
        t.ink
    } else if text.is_empty() {
        // It is seldom used, so it does not call.
        t.line.lerp_to_gamma(t.muted, 0.4)
    } else {
        t.muted
    };
    let center = cell.right_center() - vec2(14.0, 0.0);
    let arrow = [vec2(-4.0, -2.0), vec2(0.0, 2.0), vec2(4.0, -2.0)];
    let points = arrow.map(|offset| center + offset).to_vec();
    painter.add(egui::Shape::line(points, Stroke::new(1.4, color)));
    focus_ring(ui, t, &response, cell);
    if response.gained_focus() {
        response.scroll_to_me(None);
    }

    let popup_id = Popup::default_response_id(&response);
    let was_open = Popup::is_id_open(ui.ctx(), popup_id);
    // The arrow opens it too, as in any list.
    let down = response.has_focus()
        && !was_open
        && ui.input_mut(|i| i.consume_key(Modifiers::ALT, Key::ArrowDown));
    if down {
        Popup::open_id(ui.ctx(), popup_id);
    }
    let close = if chosen.is_some() {
        PopupCloseBehavior::CloseOnClick
    } else {
        PopupCloseBehavior::CloseOnClickOutside
    };
    let mut picked = None;
    let opens = !was_open && (response.clicked() || down);
    let wants_focus = id.with("wants_focus");
    if opens {
        ui.data_mut(|data| data.insert_temp(wants_focus, true));
    }
    Popup::menu(&response)
        .close_behavior(close)
        .accessible_name(label)
        .show(|ui| {
            egui::ScrollArea::vertical()
                .max_height(320.0)
                .show(ui, |ui| {
                    let labels = options.iter().map(|option| {
                        let label = option.label.clone();
                        let galley = ui.painter().layout_no_wrap(label, theme::body(), t.ink);
                        galley.size().x
                    });
                    let widest = labels.fold(0.0, f32::max) + 42.0;
                    ui.set_width(widest.max(cell.width() - 12.0));
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for (at, option) in options.iter().enumerate() {
                        let on = chosen == Some(at) || option.on;
                        let line = option_line(ui, t, &option.label, on);
                        // The list may be measured before it is shown.
                        if at == chosen.unwrap_or(0) {
                            let wanted = ui.data(|data| data.get_temp(wants_focus));
                            if wanted == Some(true) {
                                line.request_focus();
                                if line.has_focus() {
                                    ui.data_mut(|data| data.insert_temp(wants_focus, false));
                                }
                            }
                        }
                        if line.clicked() {
                            picked = Some(at);
                        }
                    }
                });
            if picked.is_some() && chosen.is_some() {
                ui.close();
            }
        });
    let is_open = Popup::is_id_open(ui.ctx(), popup_id);
    if was_open && !is_open {
        // Whatever had the keyboard in the list is gone.
        response.request_focus();
    }
    (response, picked.filter(|&at| chosen != Some(at)))
}

/// A line of a list, with a mark when it is on.
fn option_line(ui: &mut Ui, t: &Tokens, label: &str, on: bool) -> Response {
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), theme::body(), t.ink);
    let size = vec2(ui.available_width(), 28.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::ListBoxOption, true, on, label));
    if response.hovered() || response.has_focus() {
        ui.painter().rect_filled(rect, 2.0, t.selection);
    }
    if on {
        let center = rect.left_center() + vec2(14.0, 0.0);
        let tick = [vec2(-4.5, 0.0), vec2(-1.5, 3.5), vec2(5.0, -4.0)];
        let points = tick.map(|offset| center + offset).to_vec();
        let stroke = Stroke::new(1.6, t.accent);
        ui.painter().add(egui::Shape::line(points, stroke));
    }
    let at = rect.left_center() + vec2(28.0, -galley.size().y / 2.0);
    ui.painter().galley(at, galley, t.ink);
    focus_ring(ui, t, &response, rect);
    response
}

/// A sentence in the middle of an area with nothing else to show.
pub fn message(ui: &mut Ui, t: &Tokens, text: &str) {
    ui.centered_and_justified(|ui| {
        ui.label(RichText::new(text).color(t.muted));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mark_stops_at_the_ends() {
        assert_eq!(moved(ListKey::Previous, 0, 3), 0);
        assert_eq!(moved(ListKey::Next, 2, 3), 2);
        assert_eq!(moved(ListKey::Next, 0, 3), 1);
        assert_eq!(moved(ListKey::Last, 0, 3), 2);
        assert_eq!(moved(ListKey::First, 2, 3), 0);
        assert_eq!(moved(ListKey::Next, 9, 0), 0);
        assert_eq!(moved(ListKey::Choose, 9, 3), 2);
    }
}
