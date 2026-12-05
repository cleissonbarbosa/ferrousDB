//! The drawing of the tables and of what points to what. It is one stop of
//! the Tab key: the arrows go from table to table.

use std::collections::BTreeMap;

use egui::{
    accesskit::Role, pos2, vec2, Align, Align2, Color32, CursorIcon, EventFilter, FontFamily,
    FontId, Id, Key, Layout, Modifiers, Painter, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2,
    WidgetInfo,
};
use ferrous_db::FerrousDB;

use super::widgets::{icon_button, labeled_icon_button, message, pill, toolbar, Icon};
use crate::{
    format::count,
    schema::diagram::{arrange, Diagram, Link, Spot, TableBox},
    theme::{self, Tokens},
};

/// Where the person put the tables, in points of the drawing.
pub type Places = BTreeMap<String, (i32, i32)>;

const HEAD: f32 = 32.0;
const LINE: f32 = 23.0;
const FOOT: f32 = 6.0;
const PADDING: f32 = 12.0;
/// Room around the drawing when it is fitted to the window.
const MARGIN: f32 = 32.0;
const SMALLEST: f32 = 0.3;
const LARGEST: f32 = 2.0;
/// With less than this, only the names of the tables can be read.
const READABLE: f32 = 0.6;
/// How far the keyboard moves a table.
const NUDGE: f32 = 10.0;

#[derive(Default)]
pub struct DiagramTab {
    diagram: Diagram,
    /// Of each table, once they were measured.
    sizes: Vec<Spot>,
    places: Vec<Spot>,
    /// The place of the drawing that is at the top left of the view.
    origin: Vec2,
    zoom: f32,
    /// Whether it has to be fitted to the view.
    fit: bool,
    /// The size it was fitted to, until the person looks closer or elsewhere.
    fitted: Option<Vec2>,
    pub selected: Option<String>,
    pub id: Option<Id>,
    focus: bool,
}

/// What was done in the drawing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Shows the structure of a table.
    Open(String),
}

impl DiagramTab {
    pub fn new(db: &FerrousDB) -> Self {
        DiagramTab {
            diagram: Diagram::of(db),
            zoom: 1.0,
            fit: true,
            ..Default::default()
        }
    }

    /// Looks again at the tables after the database changed.
    pub fn refresh(&mut self, db: &FerrousDB) {
        let now = Diagram::of(db);
        if now != self.diagram {
            self.diagram = now;
            self.sizes.clear();
        }
        let there = |name: &String| self.diagram.position(name).is_some();
        if !self.selected.as_ref().is_some_and(there) {
            self.selected = None;
        }
    }

    pub fn focus(&mut self) {
        self.focus = true;
    }

    pub fn cancel_focus(&mut self) {
        self.focus = false;
    }

    pub fn table_count(&self) -> usize {
        self.diagram.tables.len()
    }

    fn selected_at(&self) -> Option<usize> {
        self.diagram.position(self.selected.as_ref()?)
    }

    /// Measures the tables and gives each a place, when that has to be done.
    fn settle(&mut self, ui: &Ui, t: &Tokens, places: &Places) {
        if self.sizes.len() == self.diagram.tables.len() {
            return;
        }
        let tables = self.diagram.tables.iter();
        self.sizes = tables.map(|table| size(ui, t, table)).collect();
        self.places = arrange(&self.sizes, &self.diagram.links);
        let kept = |table: &TableBox| places.get(&table.name);
        if !self
            .diagram
            .tables
            .iter()
            .any(|table| kept(table).is_some())
        {
            return;
        }
        // The ones that were not there when the others were moved go below.
        let bottom = (self.diagram.tables.iter().zip(&self.sizes))
            .filter_map(|(table, size)| Some(kept(table)?.1 as f32 + size.y))
            .fold(0.0, f32::max);
        let mut left = 0.0;
        for (at, table) in self.diagram.tables.iter().enumerate() {
            self.places[at] = match kept(table) {
                Some(&(x, y)) => Spot::new(x as f32, y as f32),
                None => {
                    let place = Spot::new(left, (bottom + 2.0 * MARGIN).round());
                    left += self.sizes[at].x + MARGIN;
                    place
                }
            };
        }
    }

    fn rect(&self, at: usize) -> Rect {
        let (place, size) = (self.places[at], self.sizes[at]);
        Rect::from_min_size(pos2(place.x, place.y), vec2(size.x, size.y))
    }

    /// Everything that is drawn.
    fn bounds(&self) -> Rect {
        let rects = (0..self.places.len()).map(|at| self.rect(at));
        rects.fold(Rect::NOTHING, |all, one| all.union(one))
    }

    /// Shows all of it, no larger than it is.
    fn fit_to(&mut self, view: Rect) {
        let bounds = self.bounds();
        if !bounds.is_positive() || !view.is_positive() {
            return;
        }
        let room = view.size() - Vec2::splat(2.0 * MARGIN);
        let zoom = (room.x / bounds.width()).min(room.y / bounds.height());
        self.zoom = step(zoom.min(1.0), false);
        let shown = bounds.size() * self.zoom;
        // In the middle across, and from the top down.
        let left = ((view.width() - shown.x) / 2.0).max(MARGIN);
        self.origin = bounds.min.to_vec2() - vec2(left, MARGIN) / self.zoom;
        self.fitted = Some(view.size());
    }

    /// Changes the size of the drawing around a place of the screen.
    fn zoom_around(&mut self, view: Rect, at: Pos2, zoom: f32) {
        let zoom = zoom.clamp(SMALLEST, LARGEST);
        let from_corner = at - view.min;
        self.origin += from_corner / self.zoom - from_corner / zoom;
        self.zoom = zoom;
        self.fitted = None;
    }

    /// Moves what is seen, by points of the screen.
    fn pan(&mut self, by: Vec2) {
        if by != Vec2::ZERO {
            self.origin -= by / self.zoom;
            self.fitted = None;
        }
    }

    fn to_screen(&self, view: Rect, at: Pos2) -> Pos2 {
        view.min + (at.to_vec2() - self.origin) * self.zoom
    }

    fn rect_on_screen(&self, view: Rect, at: usize) -> Rect {
        let rect = self.rect(at);
        Rect::from_min_max(
            self.to_screen(view, rect.min),
            self.to_screen(view, rect.max),
        )
    }

    fn reveal(&mut self, view: Rect, at: usize) {
        let rect = self.rect_on_screen(view, at).expand(MARGIN * self.zoom);
        let mut shift = Vec2::ZERO;
        if rect.right() > view.right() {
            shift.x = rect.right() - view.right();
        }
        if rect.left() - shift.x < view.left() {
            shift.x = rect.left() - view.left();
        }
        if rect.bottom() > view.bottom() {
            shift.y = rect.bottom() - view.bottom();
        }
        if rect.top() - shift.y < view.top() {
            shift.y = rect.top() - view.top();
        }
        self.pan(-shift);
    }

    /// The closest table in a direction.
    fn beside(&self, from: usize, direction: Vec2) -> Option<usize> {
        let start = self.rect(from).center();
        (0..self.places.len())
            .filter(|&at| at != from)
            .filter_map(|at| {
                let way = self.rect(at).center() - start;
                let along = way.dot(direction);
                let across = (way - direction * along).length();
                (along > 1.0).then_some((at, along + 2.0 * across))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(at, _)| at)
    }

    fn keep_place(&self, places: &mut Places) {
        // Once one was moved, all stay where they are.
        places.clear();
        for (table, place) in self.diagram.tables.iter().zip(&self.places) {
            places.insert(table.name.clone(), (place.x as i32, place.y as i32));
        }
    }
}

/// A size of the drawing in tenths, so the letters come in few sizes.
fn step(zoom: f32, up: bool) -> f32 {
    let tenths = zoom * 10.0;
    let tenths = if up { tenths.ceil() } else { tenths.floor() };
    (tenths / 10.0).clamp(SMALLEST, LARGEST)
}

fn tag(primary: bool, foreign: bool) -> &'static str {
    match (primary, foreign) {
        (true, true) => "PK FK",
        (true, false) => "PK",
        (false, true) => "FK",
        (false, false) => "",
    }
}

/// Width of the marks of the keys.
fn tag_width(table: &TableBox) -> f32 {
    let both = table.lines.iter().any(|line| line.primary && line.foreign);
    if both {
        50.0
    } else {
        32.0
    }
}

fn size(ui: &Ui, t: &Tokens, table: &TableBox) -> Spot {
    let width = |text: &str, font: FontId| {
        let text = text.to_string();
        ui.painter().layout_no_wrap(text, font, t.ink).size().x
    };
    let tags = tag_width(table);
    let mut widest = width(&table.name, theme::strong());
    for line in table.lines.iter().take(table.drawn()) {
        let name = width(&line.name, theme::body());
        let data_type = width(&line.data_type, theme::small());
        widest = widest.max(tags + name + 22.0 + data_type);
    }
    let height = HEAD + LINE * table.drawn() as f32 + FOOT;
    let width = (widest + 2.0 * PADDING).clamp(150.0, 320.0);
    Spot::new(width.round(), height)
}

pub fn show(ui: &mut Ui, tab: &mut DiagramTab, places: &mut Places) -> Option<Action> {
    let t = Tokens::of(ui);
    if tab.diagram.tables.is_empty() {
        tab.id = None;
        message(
            ui,
            t,
            tr!(
                "O diagrama aparece quando houver tabelas.",
                "The diagram appears when there are tables."
            ),
        );
        return None;
    }
    let mut action = None;
    let mut zoom = None;
    tab.settle(ui, t, places);
    toolbar(ui, t, |ui| {
        let fit = tr!("Ajustar à janela", "Fit to window");
        if labeled_icon_button(ui, t, Icon::Fit, fit, true)
            .on_hover_text(tr!("Ajustar à janela (0)", "Fit to window (0)"))
            .clicked()
        {
            tab.fit = true;
        }
        let arrange_label = tr!("Reorganizar", "Rearrange");
        if labeled_icon_button(ui, t, Icon::Layout, arrange_label, true)
            .on_hover_text(tr!(
                "Reorganizar tabelas automaticamente",
                "Rearrange tables automatically"
            ))
            .clicked()
        {
            places.clear();
            tab.places = arrange(&tab.sizes, &tab.diagram.links);
            tab.fit = true;
        }
        if ui.available_width() < 140.0 {
            return;
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if icon_button(
                ui,
                t,
                Icon::Plus,
                tr!("Aumentar", "Zoom in"),
                tr!("Aumentar zoom (+)", "Zoom in (+)"),
                tab.zoom < LARGEST,
            )
            .clicked()
            {
                zoom = Some(step(tab.zoom + 0.1, true));
            }
            let percent = format!("{:.0}%", tab.zoom * 100.0);
            let (badge, _) = ui.allocate_exact_size(vec2(48.0, 24.0), Sense::hover());
            pill(
                ui.painter(),
                badge,
                &percent,
                theme::small(),
                t.muted,
                t.badge_fill,
            );
            if icon_button(
                ui,
                t,
                Icon::Minus,
                tr!("Diminuir", "Zoom out"),
                tr!("Diminuir zoom (-)", "Zoom out (-)"),
                tab.zoom > SMALLEST,
            )
            .clicked()
            {
                zoom = Some(step(tab.zoom - 0.1, false));
            }
        });
    });

    let (view, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
    let id = ui.scope_id().with("diagram");
    tab.id = Some(id);
    let grew = tab.fitted.is_some_and(|size| size != view.size());
    if std::mem::take(&mut tab.fit) || grew {
        tab.fit_to(view);
    }
    if let Some(zoom) = zoom {
        tab.zoom_around(view, view.center(), zoom);
    }
    let painter = ui.painter_at(view);
    painter.rect_filled(view, 0.0, t.chrome);
    paint_dot_grid(&painter, t, tab, view);
    let canvas = ui.interact(view, id, Sense::click_and_drag());
    // Enter is also a click, but not one on the background.
    let clicked = canvas.clicked_by(egui::PointerButton::Primary);
    if std::mem::take(&mut tab.focus) || clicked {
        canvas.request_focus();
    }
    if clicked {
        tab.selected = None;
    }
    if canvas.dragged() {
        tab.pan(canvas.drag_delta());
        ui.set_cursor_icon(CursorIcon::Grabbing);
    }
    if ui.rect_contains_pointer(view) {
        let (scroll, pinch, at) =
            ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta(), i.pointer.hover_pos()));
        if pinch != 1.0 {
            tab.zoom_around(view, at.unwrap_or(view.center()), tab.zoom * pinch);
        } else {
            tab.pan(scroll);
        }
    }
    keys(ui, tab, places, view, id, &mut action);

    let selected = tab.selected_at();
    for link in &tab.diagram.links {
        let near = selected.is_some_and(|at| link.from.0 == at || link.to.0 == at);
        if !near {
            draw_link(&painter, t, tab, view, link, false);
        }
    }
    for link in &tab.diagram.links {
        let near = selected.is_some_and(|at| link.from.0 == at || link.to.0 == at);
        if near {
            draw_link(&painter, t, tab, view, link, true);
        }
    }
    for at in 0..tab.diagram.tables.len() {
        let rect = tab.rect_on_screen(view, at);
        let seen = rect.intersect(view);
        if !seen.is_positive() {
            continue;
        }
        let name = tab.diagram.tables[at].name.clone();
        let one = ui.interact(seen, id.with(&name), Sense::CLICK | Sense::DRAG);
        let told = told(&tab.diagram, at);
        let on = selected == Some(at);
        one.widget_info(|| WidgetInfo::selected(Role::ListBoxOption, true, on, &told));
        if one.clicked() || one.drag_started() {
            tab.selected = Some(name.clone());
            canvas.request_focus();
        }
        if one.dragged() {
            let delta = one.drag_delta() / tab.zoom;
            tab.places[at].x += delta.x;
            tab.places[at].y += delta.y;
            ui.set_cursor_icon(CursorIcon::Grabbing);
        }
        if one.drag_stopped() {
            tab.places[at].x = tab.places[at].x.round();
            tab.places[at].y = tab.places[at].y.round();
            tab.keep_place(places);
        }
        if one.double_clicked() {
            action = Some(Action::Open(name));
        }
        let look = Look {
            selected: on,
            hovered: one.hovered(),
            zoom: tab.zoom,
        };
        draw_table(&painter, t, &tab.diagram.tables[at], rect, look);
    }
    // The table that is selected tells where the keyboard is.
    if canvas.has_focus() && selected.is_none() {
        let stroke = Stroke::new(2.0, t.accent);
        painter.rect_stroke(view, 0.0, stroke, StrokeKind::Inside);
    }
    canvas.widget_info(|| {
        let label = match selected {
            Some(at) => {
                let told = told(&tab.diagram, at);
                tr!(format!("Diagrama, {told}"), format!("Diagram, {told}"))
            }
            None => {
                let (one, many) = tr!(("tabela", "tabelas"), ("table", "tables"));
                let tables = count(tab.diagram.tables.len(), one, many);
                tr!(format!("Diagrama, {tables}"), format!("Diagram, {tables}"))
            }
        };
        WidgetInfo::labeled(Role::ListBox, true, label)
    });
    action
}

/// What is said of a table.
fn told(diagram: &Diagram, at: usize) -> String {
    let table = &diagram.tables[at];
    let (one, many) = tr!(("coluna", "colunas"), ("column", "columns"));
    let columns = count(table.lines.len(), one, many);
    let mut to: Vec<&str> = (diagram.links.iter())
        .filter(|link| link.from.0 == at)
        .map(|link| diagram.tables[link.to.0].name.as_str())
        .collect();
    to.sort_unstable();
    to.dedup();
    let points = match to.as_slice() {
        [] => String::new(),
        to => {
            let to = to.join(", ");
            tr!(format!(", aponta para {to}"), format!(", points to {to}"))
        }
    };
    format!("{}, {columns}{points}", table.name)
}

fn keys(
    ui: &Ui,
    tab: &mut DiagramTab,
    places: &mut Places,
    view: Rect,
    id: Id,
    action: &mut Option<Action>,
) {
    if !ui.memory(|memory| memory.has_focus(id)) {
        return;
    }
    ui.memory_mut(|memory| {
        memory.set_focus_lock_filter(
            id,
            EventFilter {
                tab: false,
                horizontal_arrows: true,
                vertical_arrows: true,
                escape: false,
            },
        );
    });
    let pressed = |modifiers: Modifiers, key: Key| ui.input_mut(|i| i.consume_key(modifiers, key));
    let directions = [
        (Key::ArrowLeft, vec2(-1.0, 0.0)),
        (Key::ArrowRight, vec2(1.0, 0.0)),
        (Key::ArrowUp, vec2(0.0, -1.0)),
        (Key::ArrowDown, vec2(0.0, 1.0)),
    ];
    for (key, direction) in directions {
        if pressed(Modifiers::SHIFT, key) {
            if let Some(at) = tab.selected_at() {
                tab.places[at].x += direction.x * NUDGE;
                tab.places[at].y += direction.y * NUDGE;
                tab.keep_place(places);
                tab.reveal(view, at);
            }
        } else if pressed(Modifiers::NONE, key) {
            let next = match tab.selected_at() {
                Some(at) => tab.beside(at, direction),
                None => Some(0),
            };
            if let Some(at) = next {
                tab.selected = Some(tab.diagram.tables[at].name.clone());
                tab.reveal(view, at);
            }
        }
    }
    let center = view.center();
    if pressed(Modifiers::NONE, Key::Plus) || pressed(Modifiers::NONE, Key::Equals) {
        tab.zoom_around(view, center, step(tab.zoom + 0.1, true));
    }
    if pressed(Modifiers::NONE, Key::Minus) {
        tab.zoom_around(view, center, step(tab.zoom - 0.1, false));
    }
    if pressed(Modifiers::NONE, Key::Num0) || pressed(Modifiers::NONE, Key::Home) {
        tab.fit = true;
        ui.ctx().request_repaint();
    }
    if pressed(Modifiers::NONE, Key::Enter) {
        *action = tab.selected.clone().map(Action::Open);
    }
    if pressed(Modifiers::NONE, Key::Escape) {
        tab.selected = None;
    }
}

struct Look {
    selected: bool,
    hovered: bool,
    zoom: f32,
}

fn paint_dot_grid(painter: &Painter, t: &Tokens, tab: &DiagramTab, view: Rect) {
    let spacing = (24.0 * tab.zoom).max(12.0);
    let dot_color = t.line.lerp_to_gamma(t.chrome, 0.25);
    let ox = (-tab.origin.x * tab.zoom).rem_euclid(spacing);
    let oy = (-tab.origin.y * tab.zoom).rem_euclid(spacing);
    let mut y = view.top() + oy;
    while y < view.bottom() {
        let mut x = view.left() + ox;
        while x < view.right() {
            painter.circle_filled(pos2(x, y), 1.0, dot_color);
            x += spacing;
        }
        y += spacing;
    }
}

fn draw_table(painter: &Painter, t: &Tokens, table: &TableBox, rect: Rect, look: Look) {
    let zoom = look.zoom;
    let radius = (6.0 * zoom).clamp(2.0, 8.0);
    let corner = egui::CornerRadius::same(radius.round() as u8);
    // Soft elevation shadow behind the card (drawn on parent painter before clipping to rect).
    let shadow = egui::Shadow {
        offset: [0, (3.0 * zoom).round() as i8],
        blur: (10.0 * zoom).round() as u8,
        spread: 0,
        color: t.shadow,
    };
    painter.add(shadow.as_shape(rect, corner));

    let scaled = |font: FontId| FontId::new(font.size * zoom, font.family);
    let painter = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
    painter.rect_filled(rect, radius, t.surface);
    let left = rect.left() + PADDING * zoom;
    let right = rect.right() - PADDING * zoom;
    let room = Rect::from_x_y_ranges(left..=right, rect.y_range());
    let inside = painter.with_clip_rect(room.intersect(painter.clip_rect()));
    let readable = zoom >= READABLE;
    if readable {
        let head = rect.top() + HEAD * zoom;
        let head_rect = Rect::from_min_max(rect.min, pos2(rect.right(), head));
        let head_fill = if look.selected {
            t.selection
        } else {
            t.surface_alt
        };
        let top_corner = egui::CornerRadius {
            nw: radius.round() as u8,
            ne: radius.round() as u8,
            sw: 0,
            se: 0,
        };
        painter.rect_filled(head_rect, top_corner, head_fill);
        inside.text(
            pos2(left, rect.top() + HEAD * zoom / 2.0),
            Align2::LEFT_CENTER,
            &table.name,
            scaled(theme::strong()),
            t.ink,
        );
        let y = painter.round_to_pixel_center(head);
        painter.hline(rect.x_range(), y, Stroke::new(1.0, t.line));
        let tags = tag_width(table) * zoom;
        let hidden = table.hidden();
        for index in 0..table.drawn() {
            let y = head + FOOT * zoom / 2.0 + LINE * zoom * (index as f32 + 0.5);
            if hidden > 0 && index + 1 == table.drawn() {
                let text = tr!(
                    format!("e mais {}", count(hidden, "coluna", "colunas")),
                    format!("and {}", count(hidden, "more column", "more columns"))
                );
                inside.text(
                    pos2(left, y),
                    Align2::LEFT_CENTER,
                    text,
                    scaled(theme::small()),
                    t.muted,
                );
                continue;
            }
            let line = &table.lines[index];
            let tag_str = tag(line.primary, line.foreign);
            let small = scaled(theme::small());
            if !tag_str.is_empty() {
                let tiny = scaled(theme::tiny());
                let tg = inside.layout_no_wrap(tag_str.to_string(), tiny.clone(), t.accent);
                let pw = tg.size().x + 8.0 * zoom;
                let ph = 15.0 * zoom;
                let pill_rect = Rect::from_min_size(pos2(left, y - ph / 2.0), vec2(pw, ph));
                let (fg, bg) = if line.primary {
                    (t.accent, t.selection)
                } else {
                    (t.muted, t.badge_fill)
                };
                inside.rect_filled(pill_rect, 3.0 * zoom, bg);
                inside.text(pill_rect.center(), Align2::CENTER_CENTER, tag_str, tiny, fg);
            }
            let data_type = inside.text(
                pos2(right, y),
                Align2::RIGHT_CENTER,
                &line.data_type,
                small,
                t.muted,
            );
            let names = Rect::from_x_y_ranges(left..=data_type.left() - 8.0, rect.y_range());
            inside
                .with_clip_rect(names.intersect(inside.clip_rect()))
                .text(
                    pos2(left + tags, y),
                    Align2::LEFT_CENTER,
                    &line.name,
                    scaled(theme::body()),
                    t.ink,
                );
        }
    } else {
        // The name alone, as large as it can be read.
        let font = FontId::new(13.0, FontFamily::Name("semibold".into()));
        let galley = inside.layout(table.name.clone(), font, t.ink, room.width().max(20.0));
        let at = rect.center() - galley.size() / 2.0;
        inside.galley(at, galley, t.ink);
    }
    let stroke = if look.selected {
        Stroke::new(2.0, t.accent)
    } else if look.hovered {
        Stroke::new(1.2, t.muted)
    } else {
        Stroke::new(1.0, t.line.lerp_to_gamma(t.muted, 0.35))
    };
    painter.rect_stroke(rect, radius, stroke, StrokeKind::Inside);
}

/// Where a link touches a table: a side of it, at the height of a column.
fn end(tab: &DiagramTab, view: Rect, (table, column): (usize, usize), right: bool) -> Pos2 {
    let rect = tab.rect_on_screen(view, table);
    let zoom = tab.zoom;
    let x = if right { rect.right() } else { rect.left() };
    let y = if zoom >= READABLE {
        let line = tab.diagram.tables[table].line_of(column) as f32;
        rect.top() + (HEAD + FOOT / 2.0 + LINE * (line + 0.5)) * zoom
    } else {
        rect.center().y
    };
    pos2(x, y)
}

fn draw_link(painter: &Painter, t: &Tokens, tab: &DiagramTab, view: Rect, link: &Link, near: bool) {
    // The sides that are closest.
    let sides = [(false, true), (true, false), (true, true), (false, false)];
    let same = link.from.0 == link.to.0;
    let length = |&(from, to): &(bool, bool)| {
        if same {
            return if from && to { 0.0 } else { 1.0 };
        }
        let (a, b) = (end(tab, view, link.from, from), end(tab, view, link.to, to));
        // Lines that leave a side go away from it.
        let out = |right: bool| if right { 1.0 } else { -1.0 };
        let a_out = pos2(a.x + out(from) * 30.0, a.y);
        let b_out = pos2(b.x + out(to) * 30.0, b.y);
        a_out.distance(b_out)
    };
    let closest = sides
        .into_iter()
        .min_by(|a, b| length(a).total_cmp(&length(b)));
    let Some((from_right, to_right)) = closest else {
        return;
    };
    let from = end(tab, view, link.from, from_right);
    let to = end(tab, view, link.to, to_right);
    let color: Color32 = if near { t.accent } else { t.muted };
    let stroke = Stroke::new(if near { 2.0 } else { 1.0 }, color);
    let zoom = tab.zoom;
    let out = |right: bool| if right { 1.0 } else { -1.0 };
    let reach = if same {
        46.0 * zoom
    } else {
        ((to.x - from.x).abs() / 2.0).clamp(26.0 * zoom, 120.0 * zoom)
    };
    let foot = 11.0 * zoom;
    let start = pos2(from.x + out(from_right) * foot, from.y);
    let points = [
        start,
        pos2(from.x + out(from_right) * reach, from.y),
        pos2(to.x + out(to_right) * reach, to.y),
        to,
    ];
    let around = Rect::from_points(&points).expand(4.0);
    if !around.intersects(view) {
        return;
    }
    let curve = egui::epaint::CubicBezierShape::from_points_stroke(
        points,
        false,
        Color32::TRANSPARENT,
        stroke,
    );
    painter.add(curve);
    painter.line_segment([from, start], stroke);
    // Many rows on this side, or one.
    let spread = 5.0 * zoom;
    if link.many {
        for side in [-spread, spread] {
            painter.line_segment([start, pos2(from.x, from.y + side)], stroke);
        }
    } else {
        bar(
            painter,
            pos2(from.x + out(from_right) * foot / 2.0, from.y),
            spread,
            stroke,
        );
    }
    let one = pos2(to.x + out(to_right) * foot / 2.0, to.y);
    bar(painter, one, spread, stroke);
}

fn bar(painter: &Painter, at: Pos2, half: f32, stroke: Stroke) {
    painter.line_segment([pos2(at.x, at.y - half), pos2(at.x, at.y + half)], stroke);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab() -> DiagramTab {
        let mut db = FerrousDB::in_memory();
        for statement in [
            "CREATE TABLE a (id INT PRIMARY KEY)",
            "CREATE TABLE b (id INT PRIMARY KEY, a INT REFERENCES a (id))",
            "CREATE TABLE c (x INT)",
        ] {
            db.execute(statement).unwrap();
        }
        let mut tab = DiagramTab::new(&db);
        tab.sizes = vec![Spot::new(150.0, 80.0); 3];
        tab.places = vec![
            Spot::new(0.0, 0.0),
            Spot::new(300.0, 10.0),
            Spot::new(0.0, 200.0),
        ];
        tab
    }

    #[test]
    fn the_whole_drawing_is_seen_when_it_is_fitted() {
        for size in [vec2(900.0, 600.0), vec2(300.0, 200.0), vec2(200.0, 900.0)] {
            let view = Rect::from_min_size(pos2(240.0, 80.0), size);
            let mut tab = tab();
            tab.fit_to(view);
            assert!(tab.zoom <= 1.0);
            for at in 0..3 {
                let rect = tab.rect_on_screen(view, at);
                // The smallest size may still be too large.
                let small = tab.zoom > SMALLEST;
                assert!(
                    !small || view.expand(1.0).contains_rect(rect),
                    "{size:?} {rect:?}"
                );
            }
        }
    }

    #[test]
    fn it_is_fitted_again_until_the_person_looks_elsewhere() {
        let view = Rect::from_min_size(pos2(0.0, 0.0), vec2(900.0, 600.0));
        let mut tab = tab();
        tab.fit_to(view);
        assert_eq!(tab.fitted, Some(view.size()));
        tab.pan(Vec2::ZERO);
        tab.reveal(view, 0);
        assert!(tab.fitted.is_some(), "nothing moved");
        tab.pan(vec2(0.0, 5.0));
        assert!(tab.fitted.is_none());
        tab.fit_to(view);
        tab.zoom_around(view, view.center(), 2.0);
        assert!(tab.fitted.is_none());
    }

    #[test]
    fn what_is_under_the_pointer_stays_there() {
        let view = Rect::from_min_size(pos2(100.0, 50.0), vec2(800.0, 500.0));
        let mut tab = tab();
        tab.fit_to(view);
        let at = pos2(300.0, 200.0);
        let before = tab.origin + (at - view.min) / tab.zoom;
        tab.zoom_around(view, at, 1.7);
        let after = tab.origin + (at - view.min) / tab.zoom;
        assert!((before - after).length() < 0.01);
        tab.zoom_around(view, at, 99.0);
        assert_eq!(tab.zoom, LARGEST);
    }

    #[test]
    fn the_arrows_go_to_the_closest_table() {
        let tab = tab();
        assert_eq!(tab.beside(0, vec2(1.0, 0.0)), Some(1));
        assert_eq!(tab.beside(0, vec2(0.0, 1.0)), Some(2));
        assert_eq!(tab.beside(0, vec2(-1.0, 0.0)), None);
        assert_eq!(tab.beside(2, vec2(0.0, -1.0)), Some(0));
    }

    #[test]
    fn a_table_out_of_sight_is_brought_into_view() {
        let view = Rect::from_min_size(pos2(0.0, 0.0), vec2(300.0, 200.0));
        let mut tab = tab();
        for at in [2, 1, 0] {
            tab.reveal(view, at);
            assert!(view.contains_rect(tab.rect_on_screen(view, at)), "{at}");
        }
    }

    #[test]
    fn what_is_said_of_a_table_tells_what_it_points_to() {
        let tab = tab();
        assert_eq!(told(&tab.diagram, 1), "b, 2 colunas, aponta para a");
        assert_eq!(told(&tab.diagram, 2), "c, 1 coluna");
        crate::i18n::with(crate::i18n::Language::English, || {
            assert_eq!(told(&tab.diagram, 1), "b, 2 columns, points to a");
            assert_eq!(told(&tab.diagram, 2), "c, 1 column");
        });
        let mut places = Places::from([("gone".to_string(), (1, 1))]);
        tab.keep_place(&mut places);
        assert_eq!(places["b"], (300, 10));
        assert_eq!(places.len(), 3, "only of tables that are there");
    }

    #[test]
    fn sizes_come_in_tenths() {
        assert_eq!(step(0.84, false), 0.8);
        assert_eq!(step(0.84, true), 0.9);
        assert_eq!(step(9.0, true), LARGEST);
        assert_eq!(step(0.01, false), SMALLEST);
    }
}
