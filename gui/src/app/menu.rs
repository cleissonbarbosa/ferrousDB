//! The menu bar.
//!
//! The bar is one stop of the Tab key. It keeps the keyboard while a menu is
//! open and moves its own mark, so the arrow keys never land on something
//! that is behind the menu.

use std::path::PathBuf;

use egui::{
    accesskit::Role, pos2, vec2, Align2, Area, Color32, EventFilter, Id, Key, Modifiers, Order,
    Painter, Pos2, Rect, Response, Sense, Stroke, StrokeKind, Ui, WidgetInfo,
};

use super::command::{Command, MENUS, RECENT_AFTER_GROUP};
use crate::theme::{self, Tokens};

const ROW: f32 = 28.0;
const GAP: f32 = 9.0;
/// Room for the mark of what is on.
const MARK: f32 = 30.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Command(Command),
    Recent(PathBuf),
    /// A command about the table the menu was opened on.
    OnTable(Command),
    /// Shows the rows of that table.
    Rows,
}

/// One line of a menu.
pub struct Entry {
    pub action: Action,
    pub label: String,
    pub shortcut: String,
    pub enabled: bool,
    pub on: bool,
}

#[derive(Default)]
pub struct MenuState {
    open: Option<usize>,
    /// The name marked in the bar.
    at: usize,
    /// The line marked in the open menu.
    chosen: Option<usize>,
    /// What had the keyboard before the menu.
    before: Option<Id>,
    focus: bool,
}

impl MenuState {
    /// Puts the keyboard in the bar.
    pub fn focus(&mut self) {
        self.focus = true;
        self.at = 0;
    }

    fn close(&mut self) {
        self.open = None;
        self.chosen = None;
    }
}

/// Shows the bar. `entries` gives the groups of lines of the menu at an index.
pub fn show(
    ui: &mut Ui,
    state: &mut MenuState,
    entries: impl Fn(usize) -> Vec<Vec<Entry>>,
) -> Option<Action> {
    let t = Tokens::of(ui);
    let id = ui.scope_id().with("menubar");
    let widths: Vec<f32> = (MENUS.iter())
        .map(|menu| {
            let galley = layout(ui, menu.name(), t.ink);
            galley.size().x + 22.0
        })
        .collect();
    let height = ui.available_height().min(28.0);
    let size = vec2(widths.iter().sum(), height);
    let (bar, _) = ui.allocate_exact_size(size, Sense::hover());
    let response = ui.interact(bar, id, Sense::focusable_noninteractive());

    let focused = ui.memory(|memory| memory.focused());
    if std::mem::take(&mut state.focus) {
        state.before = focused.filter(|&focused| focused != id);
        response.request_focus();
    }

    let mut left = bar.left();
    let mut names = Vec::new();
    for (index, menu) in MENUS.iter().enumerate() {
        let rect = Rect::from_min_size(pos2(left, bar.top()), vec2(widths[index], height));
        left += widths[index];
        let name = ui.interact(rect, id.with(index), Sense::CLICK);
        name.widget_info(|| WidgetInfo::labeled(Role::MenuItem, true, menu.name()));
        let open = state.open == Some(index);
        if open || name.hovered() || response.has_focus() && state.at == index {
            ui.painter().rect_filled(rect, 3.0, t.selection);
        }
        let galley = layout(ui, menu.name(), t.ink);
        let at = rect.center() - galley.size() / 2.0;
        ui.painter().galley(at, galley, t.ink);
        if response.has_focus() && state.at == index && !open {
            let stroke = Stroke::new(2.0, t.accent);
            ui.painter()
                .rect_stroke(rect, 3.0, stroke, StrokeKind::Inside);
        }
        if name.clicked() {
            if open {
                state.close();
                give_back(ui, state);
            } else {
                if focused != Some(id) {
                    state.before = focused;
                }
                state.open = Some(index);
                state.at = index;
                state.chosen = None;
                response.request_focus();
            }
        } else if name.hovered() && state.open.is_some() && state.open != Some(index) {
            state.open = Some(index);
            state.at = index;
            state.chosen = None;
        }
        names.push(rect);
    }

    let open_before = state.open;
    let mut action = keys(ui, state, &response, &entries);

    if let Some(index) = state.open {
        let groups = entries(index);
        let popup = popup(ui, t, state, id, names[index].left_bottom(), &groups);
        action = action.or(popup.action);
        let outside = ui.input(|i| {
            let pressed = i.pointer.any_pressed();
            let pos = i.pointer.interact_pos();
            pressed && pos.is_some_and(|pos| !popup.rect.contains(pos) && !bar.contains(pos))
        });
        // A window without the keyboard cannot close the menu with Esc.
        let lost = open_before.is_some() && !response.has_focus() && !response.gained_focus();
        if outside || lost && focused.is_some() && focused != Some(id) {
            state.close();
        }
    }
    if action.is_some() {
        state.close();
        give_back(ui, state);
    }

    response.widget_info(|| {
        let marked = state.open.and_then(|index| {
            let lines = entries(index).into_iter().flatten();
            lines.map(|line| line.label).nth(state.chosen?)
        });
        let name = MENUS[state.at].name();
        let label = match marked {
            Some(line) => tr!(
                format!("Menu {name}, {line}"),
                format!("{name} menu, {line}")
            ),
            None => tr!(format!("Menu {name}"), format!("{name} menu")),
        };
        WidgetInfo::labeled(Role::MenuBar, true, label)
    });
    action
}

/// Returns the keyboard to what had it before the menu.
fn give_back(ui: &Ui, state: &mut MenuState) {
    if let Some(before) = state.before.take() {
        ui.memory_mut(|memory| memory.request_focus(before));
    }
}

/// A menu at a place on the screen: of the cells, or of a table.
#[derive(Default)]
pub struct ContextMenu {
    at: Option<Pos2>,
    chosen: Option<usize>,
    before: Option<Id>,
    /// Whether it was opened in this frame.
    fresh: bool,
}

impl ContextMenu {
    pub fn open(&mut self, ctx: &egui::Context, at: Pos2) {
        self.at = Some(at);
        self.chosen = None;
        self.fresh = true;
        self.before = ctx.memory(|memory| memory.focused());
    }

    fn close(&mut self, ui: &Ui) {
        self.at = None;
        if let Some(before) = self.before.take() {
            ui.memory_mut(|memory| memory.request_focus(before));
        }
    }
}

/// Shows a menu that is called `name`, if it is open. It keeps the keyboard,
/// as the bar does.
pub fn context(
    ui: &Ui,
    state: &mut ContextMenu,
    name: &str,
    groups: &[Vec<Entry>],
) -> Option<Action> {
    let at = state.at?;
    let t = Tokens::of(ui);
    let id = ui.scope_id().with(("context", name));
    let fresh = std::mem::take(&mut state.fresh);
    let mut inner = MenuState {
        chosen: state.chosen,
        ..Default::default()
    };
    let shown = popup(ui, t, &mut inner, id, at, groups);
    let mut action = shown.action;

    let lines: Vec<&Entry> = groups.iter().flatten().collect();
    let response = shown.response;
    if fresh {
        response.request_focus();
    }
    let mut leave = false;
    if response.has_focus() {
        lock_keys(ui, &response);
        let pressed = |key| ui.input_mut(|i| i.consume_key(Modifiers::NONE, key));
        let (down, up) = (pressed(Key::ArrowDown), pressed(Key::ArrowUp));
        if down || up {
            inner.chosen = step(&lines, inner.chosen, down);
        }
        leave = pressed(Key::Escape);
        if pressed(Key::Enter) || pressed(Key::Space) {
            let line = inner.chosen.and_then(|at| lines.get(at));
            action = line
                .filter(|line| line.enabled)
                .map(|line| line.action.clone());
        }
    }
    state.chosen = inner.chosen;
    response.widget_info(|| {
        let marked = state.chosen.and_then(|at| lines.get(at));
        let label = match marked {
            Some(line) => format!("{name}, {}", line.label),
            None => name.to_string(),
        };
        WidgetInfo::labeled(Role::Menu, true, label)
    });
    let outside = !fresh
        && ui.input(|i| {
            let pos = i.pointer.interact_pos();
            i.pointer.any_pressed() && pos.is_some_and(|pos| !shown.rect.contains(pos))
        });
    if outside {
        // What was clicked takes the keyboard.
        state.at = None;
        state.before = None;
    } else if leave || action.is_some() {
        state.close(ui);
    }
    action
}

/// The arrows belong to the menu while it has the keyboard.
fn lock_keys(ui: &Ui, response: &Response) {
    ui.memory_mut(|memory| {
        memory.set_focus_lock_filter(
            response.id,
            EventFilter {
                tab: false,
                horizontal_arrows: true,
                vertical_arrows: true,
                escape: true,
            },
        );
    });
}

/// The line that can be chosen after the marked one, or before it. Before the
/// first line is the last one.
fn step(lines: &[&Entry], marked: Option<usize>, down: bool) -> Option<usize> {
    let last = lines.len().checked_sub(1)?;
    let step = if down { 1 } else { last };
    let mut at = marked.unwrap_or(if down { last } else { 0 });
    for _ in lines {
        at = (at + step) % lines.len();
        if lines[at].enabled {
            return Some(at);
        }
    }
    marked
}

fn keys(
    ui: &Ui,
    state: &mut MenuState,
    response: &Response,
    entries: &impl Fn(usize) -> Vec<Vec<Entry>>,
) -> Option<Action> {
    if !response.has_focus() {
        return None;
    }
    lock_keys(ui, response);
    let pressed = |key| ui.input_mut(|i| i.consume_key(Modifiers::NONE, key));
    let count = MENUS.len();

    if pressed(Key::Escape) {
        if state.open.is_some() {
            state.close();
        } else {
            response.surrender_focus();
            give_back(ui, state);
        }
        return None;
    }
    let turn = match (pressed(Key::ArrowRight), pressed(Key::ArrowLeft)) {
        (true, _) => 1,
        (_, true) => count - 1,
        _ => 0,
    };
    if turn > 0 {
        state.at = (state.at + turn) % count;
        if state.open.is_some() {
            state.open = Some(state.at);
            state.chosen = first(&entries(state.at));
        }
        return None;
    }
    let (down, up) = (pressed(Key::ArrowDown), pressed(Key::ArrowUp));
    let choose = pressed(Key::Enter) || pressed(Key::Space);
    let Some(index) = state.open else {
        if down || up || choose {
            state.open = Some(state.at);
            state.chosen = first(&entries(state.at));
        }
        return None;
    };
    let lines: Vec<Entry> = entries(index).into_iter().flatten().collect();
    if down || up {
        let all: Vec<&Entry> = lines.iter().collect();
        state.chosen = step(&all, state.chosen, down);
    }
    if choose {
        let line = lines.into_iter().nth(state.chosen?)?;
        return line.enabled.then_some(line.action);
    }
    None
}

/// The first line that can be chosen.
fn first(groups: &[Vec<Entry>]) -> Option<usize> {
    groups.iter().flatten().position(|line| line.enabled)
}

struct Popup {
    rect: Rect,
    response: Response,
    action: Option<Action>,
}

fn popup(
    ui: &Ui,
    t: &Tokens,
    state: &mut MenuState,
    id: Id,
    below: egui::Pos2,
    groups: &[Vec<Entry>],
) -> Popup {
    let lines = groups.iter().flatten();
    let label_width = |text: &str| layout(ui, text, t.ink).size().x;
    let labels = lines.clone().map(|line| label_width(&line.label));
    let shortcuts = lines.clone().map(|line| label_width(&line.shortcut));
    let widest = |widths: &mut dyn Iterator<Item = f32>| widths.fold(0.0_f32, f32::max);
    let (labels, shortcuts) = (widest(&mut { labels }), widest(&mut { shortcuts }));
    let gap = if shortcuts > 0.0 { 36.0 } else { 0.0 };
    let width = (MARK + labels + gap + shortcuts + 14.0).clamp(190.0, 520.0);
    let count = lines.count() as f32;
    let size = vec2(width, 8.0 + count * ROW + (groups.len() - 1) as f32 * GAP);

    let mut action = None;
    let area = Area::new(id.with("popup"))
        .order(Order::Foreground)
        .fixed_pos(below + vec2(0.0, 2.0))
        .constrain(true)
        .show(ui.ctx(), |ui| {
            let (rect, _) = ui.allocate_exact_size(size, Sense::CLICK);
            let sense = Sense::focusable_noninteractive();
            let whole = ui.interact(rect, id.with("whole"), sense);
            ui.painter().rect_filled(rect, 3.0, t.surface);
            let mut top = rect.top() + 4.0;
            let mut position = 0;
            for (group, lines) in groups.iter().enumerate() {
                if group > 0 {
                    let y = ui.painter().round_to_pixel_center(top + GAP / 2.0);
                    ui.painter()
                        .hline(rect.x_range(), y, Stroke::new(1.0, t.line));
                    top += GAP;
                }
                for line in lines {
                    let row = Rect::from_x_y_ranges(rect.x_range(), top..=top + ROW);
                    top += ROW;
                    let sense = if line.enabled {
                        Sense::CLICK
                    } else {
                        Sense::HOVER
                    };
                    let response = ui.interact(row, id.with(("line", position)), sense);
                    let (role, label) = (Role::MenuItem, line.label.as_str());
                    response
                        .widget_info(|| WidgetInfo::selected(role, line.enabled, line.on, label));
                    if response.hovered() && line.enabled && ui.input(|i| i.pointer.is_moving()) {
                        state.chosen = Some(position);
                    }
                    if state.chosen == Some(position) {
                        ui.painter()
                            .rect_filled(row.shrink2(vec2(4.0, 0.0)), 2.0, t.selection);
                    }
                    paint_line(ui.painter(), t, row, line);
                    if response.clicked() {
                        action = Some(line.action.clone());
                    }
                    position += 1;
                }
            }
            let border = Stroke::new(1.0, t.muted);
            ui.painter()
                .rect_stroke(rect, 3.0, border, StrokeKind::Inside);
            (rect, whole)
        });
    let (rect, response) = area.inner;
    Popup {
        rect,
        response,
        action,
    }
}

fn paint_line(painter: &Painter, t: &Tokens, row: Rect, line: &Entry) {
    let color = if line.enabled {
        t.ink
    } else {
        t.muted.gamma_multiply(0.7)
    };
    if line.on {
        let center = pos2(row.left() + MARK / 2.0 + 1.0, row.center().y);
        let tick = [vec2(-4.5, 0.0), vec2(-1.5, 3.5), vec2(5.0, -4.0)];
        let points = tick.map(|offset| center + offset).to_vec();
        painter.add(egui::Shape::line(points, Stroke::new(1.6, t.accent)));
    }
    let room = Rect::from_min_max(
        pos2(row.left() + MARK, row.top()),
        pos2(row.right() - 14.0, row.bottom()),
    );
    painter.with_clip_rect(room).text(
        room.left_center(),
        Align2::LEFT_CENTER,
        &line.label,
        theme::body(),
        color,
    );
    let muted = if line.enabled { t.muted } else { color };
    painter.text(
        room.right_center(),
        Align2::RIGHT_CENTER,
        &line.shortcut,
        theme::body(),
        muted,
    );
}

fn layout(ui: &Ui, text: &str, color: Color32) -> std::sync::Arc<egui::Galley> {
    ui.painter()
        .layout_no_wrap(text.to_string(), theme::body(), color)
}

/// The groups of lines of a menu, made by `entry` from each command.
pub fn groups(
    menu: usize,
    entry: impl Fn(Command) -> Entry,
    recent: Vec<Entry>,
) -> Vec<Vec<Entry>> {
    let mut groups: Vec<Vec<Entry>> = (MENUS[menu].groups.iter())
        .map(|group| group.iter().map(|&command| entry(command)).collect())
        .collect();
    if menu == 0 && !recent.is_empty() {
        groups.insert(RECENT_AFTER_GROUP + 1, recent);
    }
    groups
}
