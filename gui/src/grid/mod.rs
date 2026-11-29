//! The data grid: draws only the rows on screen, whatever the table's size.

pub mod cursor;
pub mod viewport;

use egui::{
    emath::GuiRounding as _,
    epaint::text::{LayoutJob, TextFormat, TextWrapping},
    pos2, vec2, Align2, Color32, CursorIcon, Event, EventFilter, FontId, Id, Key, Painter, Pos2,
    Rect, Response, Sense, Stroke, StrokeKind, Ui, UiBuilder, WidgetInfo,
};

use crate::{
    format::thousands,
    theme::{self, Tokens, CELL_PADDING, HEADER_HEIGHT, ROW_HEIGHT},
};
pub use cursor::CellPos;
use cursor::Motion;

const BAR: f32 = 10.0;
const MIN_COLUMN: f32 = 56.0;
const MAX_AUTO_COLUMN: f32 = 300.0;
/// Rows measured to choose the first width of each column.
const MEASURED_ROWS: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub data_type: String,
    pub align: Align,
}

impl Column {
    pub fn new(name: &str, data_type: &str, align: Align) -> Self {
        Column {
            name: name.to_string(),
            data_type: data_type.to_string(),
            align,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowState {
    Stored,
    Edited,
    Deleted,
    Inserted,
}

impl RowState {
    /// The word shown in the row's gutter in place of its number.
    fn word(self) -> Option<&'static str> {
        match self {
            RowState::Stored => None,
            RowState::Edited => Some("editada"),
            RowState::Deleted => Some("excluir"),
            RowState::Inserted => Some("nova"),
        }
    }
}

/// Rows the grid can show. Only the visible ones are asked for.
pub trait RowSource {
    fn columns(&self) -> &[Column];
    fn row_count(&self) -> usize;
    /// The text of a cell, or `None` for NULL.
    fn cell(&self, row: usize, column: usize) -> Option<String>;

    fn row_state(&self, _row: usize) -> RowState {
        RowState::Stored
    }

    fn is_edited(&self, _row: usize, _column: usize) -> bool {
        false
    }
}

/// Something the person did in the grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GridEvent {
    /// A cell was given a new text. The answer goes to
    /// [`GridState::refuse_edit`] when the text is not accepted.
    Edit {
        at: CellPos,
        text: String,
    },
    SetNull {
        at: CellPos,
    },
    ToggleDelete {
        row: usize,
    },
}

#[derive(Debug)]
struct Editing {
    at: CellPos,
    text: String,
    /// Typing over a cell replaces it; opening it with Enter keeps the text.
    select_all: bool,
    /// The editor still has to take the focus.
    fresh: bool,
}

#[derive(Debug, Default)]
pub struct GridState {
    widths: Vec<f32>,
    scroll_x: f32,
    scroll_y: f64,
    cursor: CellPos,
    editing: Option<Editing>,
    /// Set when the cursor moved and has to be brought into view.
    reveal: bool,
}

impl GridState {
    pub fn cursor(&self) -> CellPos {
        self.cursor
    }

    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    pub fn move_to(&mut self, at: CellPos) {
        self.cursor = at;
        self.reveal = true;
    }

    /// Opens the editor again on a text that was not accepted.
    pub fn refuse_edit(&mut self, at: CellPos, text: String) {
        self.cursor = at;
        self.editing = Some(Editing {
            at,
            text,
            select_all: false,
            fresh: true,
        });
    }

    fn start_edit(&mut self, text: String, select_all: bool) {
        self.editing = Some(Editing {
            at: self.cursor,
            text,
            select_all,
            fresh: true,
        });
    }
}

/// Where things are on screen this frame.
struct Layout {
    body: Rect,
    gutter: f32,
    /// Left edge of each column, plus the right edge of the last one.
    edges: Vec<f32>,
    pixels_per_point: f32,
}

impl Layout {
    fn column(&self, column: usize) -> (f32, f32) {
        (self.edges[column], self.edges[column + 1])
    }

    fn cell(&self, at: CellPos, scroll: f64) -> Rect {
        let (left, right) = self.column(at.column);
        let top = self.row_top(at.row, scroll);
        Rect::from_min_max(pos2(left, top), pos2(right, top + ROW_HEIGHT))
    }

    fn row_top(&self, row: usize, scroll: f64) -> f32 {
        (self.body.top() + viewport::row_offset(row, scroll)).round_to_pixels(self.pixels_per_point)
    }

    fn column_at(&self, x: f32) -> Option<usize> {
        let columns = self.edges.len().saturating_sub(1);
        (0..columns).find(|&c| x >= self.edges[c] && x < self.edges[c + 1])
    }

    /// Right edge of the columns, or of the body when they reach past it.
    fn right(&self) -> f32 {
        self.edges
            .last()
            .map_or(self.body.left(), |&edge| edge.min(self.body.right()))
    }
}

/// Shows `source` in all the space left in `ui`. `label` names the grid to
/// assistive technology.
pub fn show(
    ui: &mut Ui,
    label: &str,
    state: &mut GridState,
    source: &dyn RowSource,
) -> Vec<GridEvent> {
    let t = Tokens::of(ui);
    let mut events = Vec::new();
    let outer = ui.available_rect_before_wrap();
    let id = ui.scope_id().with(("grid", label));
    let response = ui.interact(outer, id, Sense::click_and_drag());
    ui.advance_cursor_after_rect(outer);

    let rows = source.row_count();
    let columns = source.columns().len();
    state.cursor = state.cursor.clamped(rows, columns);
    if state.widths.len() != columns {
        state.widths = measure_columns(ui, source);
    }

    let layout = layout(ui, outer, state, rows);
    scroll(ui, &response, state, &layout, rows);
    // Scrolling moves the columns.
    let layout = self::layout(ui, outer, state, rows);

    let painter = ui.painter_at(outer);
    painter.rect_filled(outer, 0.0, t.surface);
    paint_rows(&painter, t, state, &layout, source);
    paint_gutter(&painter, t, state, &layout, source);
    paint_header(&painter, t, state, &layout, outer, source);
    paint_cursor(&painter, t, state, &layout, &response, rows);

    scroll_bars(ui, id, t, state, &layout, outer, rows);
    resize_columns(ui, id, t, state, &layout, outer, source);
    let closed = edit_cell(ui, id, t, state, &layout, source, &mut events);

    pointer(ui, &response, state, &layout, source);
    // Keys go last, so the key that opens the editor does not reach it as
    // well; and not at all when the editor has just used the key to close.
    if !closed {
        keyboard(ui, &response, state, &layout, source, &mut events);
    }

    response.widget_info(|| {
        WidgetInfo::labeled(
            egui::accesskit::Role::Grid,
            true,
            describe(label, state, source),
        )
    });
    events
}

/// What a screen reader says about the grid: its name and the current cell.
fn describe(label: &str, state: &GridState, source: &dyn RowSource) -> String {
    let (rows, columns) = (source.row_count(), source.columns());
    if rows == 0 || columns.is_empty() {
        return format!("{label}, sem linhas");
    }
    let CellPos { row, column } = state.cursor;
    format!(
        "{label}, linha {} de {}, coluna {}: {}",
        thousands(row + 1),
        thousands(rows),
        columns[column].name,
        source.cell(row, column).as_deref().unwrap_or("NULL")
    )
}

fn layout(ui: &Ui, outer: Rect, state: &GridState, rows: usize) -> Layout {
    let pixels_per_point = ui.ctx().pixels_per_point();
    // Wide enough for the longest word or the last row number.
    let digits = thousands(rows).len() as f32;
    let gutter = (digits * 8.5 + 2.0 * CELL_PADDING).max(58.0).round();
    let mut body = Rect::from_min_max(
        pos2(outer.left() + gutter, outer.top() + HEADER_HEIGHT),
        outer.max,
    );
    let total: f32 = state.widths.iter().sum();
    if viewport::content_height(rows) > body.height() as f64 {
        body.max.x -= BAR;
    }
    if total > body.width() {
        body.max.y -= BAR;
    }

    let mut edges = Vec::with_capacity(state.widths.len() + 1);
    let mut x = body.left() - state.scroll_x;
    edges.push(x.round_to_pixels(pixels_per_point));
    for width in &state.widths {
        x += width;
        edges.push(x.round_to_pixels(pixels_per_point));
    }
    Layout {
        body,
        gutter,
        edges,
        pixels_per_point,
    }
}

/// Applies the wheel and brings the cursor into view if it moved.
fn scroll(ui: &Ui, response: &Response, state: &mut GridState, layout: &Layout, rows: usize) {
    let view = layout.body.size();
    if response.contains_pointer() {
        let delta = ui.input(|i| i.smooth_scroll_delta);
        state.scroll_x -= delta.x;
        state.scroll_y -= delta.y as f64;
    }
    if std::mem::take(&mut state.reveal) {
        state.scroll_y = viewport::reveal(state.cursor.row, state.scroll_y, view.y);
        if let Some(&width) = state.widths.get(state.cursor.column) {
            let left: f32 = state.widths[..state.cursor.column].iter().sum();
            if left < state.scroll_x {
                state.scroll_x = left;
            } else if left + width > state.scroll_x + view.x {
                state.scroll_x = (left + width - view.x).min(left);
            }
        }
    }
    let total: f32 = state.widths.iter().sum();
    state.scroll_x = state.scroll_x.clamp(0.0, (total - view.x).max(0.0));
    state.scroll_y = state
        .scroll_y
        .clamp(0.0, viewport::max_scroll(rows, view.y));
}

fn paint_rows(
    painter: &Painter,
    t: &Tokens,
    state: &GridState,
    layout: &Layout,
    source: &dyn RowSource,
) {
    let body = layout.body;
    let painter = painter.with_clip_rect(body);
    let hairline = Stroke::new(1.0, t.line);
    let columns = source.columns();

    for row in viewport::visible(state.scroll_y, body.height(), source.row_count()) {
        let top = layout.row_top(row, state.scroll_y);
        let row_state = source.row_state(row);
        let fill = match row_state {
            RowState::Deleted => Some(t.danger_fill),
            RowState::Inserted => Some(t.inserted_fill),
            RowState::Stored | RowState::Edited => None,
        };
        if let Some(fill) = fill {
            let rect = Rect::from_x_y_ranges(body.left()..=layout.right(), top..=top + ROW_HEIGHT);
            painter.rect_filled(rect, 0.0, fill);
        }

        for (c, column) in columns.iter().enumerate() {
            let (left, right) = layout.column(c);
            if right <= body.left() || left >= body.right() {
                continue;
            }
            let cell = Rect::from_min_max(pos2(left, top), pos2(right, top + ROW_HEIGHT));
            if source.is_edited(row, c) && row_state != RowState::Deleted {
                painter.rect_filled(cell, 0.0, t.edited_fill);
            }
            let value = source.cell(row, c);
            let color = if value.is_some() { t.ink } else { t.muted };
            let text = value.as_deref().unwrap_or("NULL");
            let strike = row_state == RowState::Deleted;
            cell_text(&painter, cell, column.align, text, color, strike);
        }
        painter.hline(
            body.left()..=layout.right(),
            painter.round_to_pixel_center(top + ROW_HEIGHT - 1.0),
            hairline,
        );
    }

    let last = layout.row_top(source.row_count(), state.scroll_y);
    let bottom = last.clamp(body.top(), body.bottom());
    for &edge in &layout.edges[1..] {
        let x = painter.round_to_pixel_center(edge - 1.0);
        painter.vline(x, body.top()..=bottom, hairline);
    }
}

/// Draws `text` in `cell`, cut with an ellipsis where it does not fit.
fn cell_text(
    painter: &Painter,
    cell: Rect,
    align: Align,
    text: &str,
    color: Color32,
    strike: bool,
) {
    let room = cell.width() - 2.0 * CELL_PADDING;
    if room <= 0.0 || text.is_empty() {
        return;
    }
    // A cell shows one line.
    let one_line;
    let text = if text.contains(['\n', '\r', '\t']) {
        one_line = text.replace(['\n', '\r', '\t'], " ");
        &one_line
    } else {
        text
    };
    let mut job = LayoutJob::single_section(
        text.to_string(),
        TextFormat {
            font_id: theme::body(),
            color,
            strikethrough: if strike {
                Stroke::new(1.0, color)
            } else {
                Stroke::NONE
            },
            ..Default::default()
        },
    );
    job.wrap = TextWrapping::truncate_at_width(room);
    let galley = painter.layout_job(job);
    let x = match align {
        Align::Left => cell.left() + CELL_PADDING,
        Align::Right => cell.right() - CELL_PADDING - galley.size().x,
    };
    let y = cell.center().y - galley.size().y / 2.0;
    painter.galley(pos2(x, y), galley, color);
}

fn paint_gutter(
    painter: &Painter,
    t: &Tokens,
    state: &GridState,
    layout: &Layout,
    source: &dyn RowSource,
) {
    let body = layout.body;
    let left = body.left() - layout.gutter;
    let rect = Rect::from_x_y_ranges(left..=body.left(), body.y_range());
    let painter = painter.with_clip_rect(rect);
    painter.rect_filled(rect, 0.0, t.chrome);

    for row in viewport::visible(state.scroll_y, body.height(), source.row_count()) {
        let top = layout.row_top(row, state.scroll_y);
        let cell = Rect::from_x_y_ranges(left..=body.left(), top..=top + ROW_HEIGHT);
        let row_state = source.row_state(row);
        if row == state.cursor.row {
            painter.rect_filled(cell, 0.0, t.selection);
        }
        let (text, font, color): (String, FontId, Color32) = match row_state.word() {
            None => (thousands(row + 1), theme::body(), t.muted),
            Some(word) => {
                let color = match row_state {
                    RowState::Edited => t.edited,
                    RowState::Deleted => t.danger,
                    _ => t.inserted,
                };
                (word.to_string(), theme::small(), color)
            }
        };
        let at = cell.right_center() - vec2(CELL_PADDING, 0.0);
        painter.text(at, Align2::RIGHT_CENTER, text, font, color);
        painter.hline(
            cell.x_range(),
            painter.round_to_pixel_center(top + ROW_HEIGHT - 1.0),
            Stroke::new(1.0, t.line),
        );
    }
    let x = painter.round_to_pixel_center(body.left() - 1.0);
    painter.vline(x, rect.y_range(), Stroke::new(1.0, t.line));
}

fn paint_header(
    painter: &Painter,
    t: &Tokens,
    state: &GridState,
    layout: &Layout,
    outer: Rect,
    source: &dyn RowSource,
) {
    let hairline = Stroke::new(1.0, t.line);
    let header = Rect::from_min_size(outer.min, vec2(outer.width(), HEADER_HEIGHT));
    painter.rect_filled(header, 0.0, t.chrome);

    let visible = Rect::from_x_y_ranges(layout.body.x_range(), header.y_range());
    let clipped = painter.with_clip_rect(visible);
    for (c, column) in source.columns().iter().enumerate() {
        let (left, right) = layout.column(c);
        if right <= visible.left() || left >= visible.right() {
            continue;
        }
        let cell = Rect::from_x_y_ranges(left..=right, header.y_range());
        if c == state.cursor.column && source.row_count() > 0 {
            clipped.rect_filled(cell, 0.0, t.selection);
        }
        let mut job = LayoutJob::default();
        job.append(
            &column.name,
            0.0,
            TextFormat::simple(theme::strong(), t.ink),
        );
        job.append(
            &column.data_type,
            7.0,
            TextFormat::simple(theme::small(), t.muted),
        );
        job.wrap = TextWrapping::truncate_at_width((cell.width() - 2.0 * CELL_PADDING).max(0.0));
        let galley = clipped.layout_job(job);
        let x = match column.align {
            Align::Left => cell.left() + CELL_PADDING,
            Align::Right => cell.right() - CELL_PADDING - galley.size().x,
        };
        let y = cell.center().y - galley.size().y / 2.0;
        clipped.galley(pos2(x, y), galley, t.ink);
        let x = clipped.round_to_pixel_center(right - 1.0);
        clipped.vline(x, header.y_range(), hairline);
    }
    let x = painter.round_to_pixel_center(layout.body.left() - 1.0);
    painter.vline(x, header.y_range(), hairline);
    let y = painter.round_to_pixel_center(header.bottom() - 1.0);
    painter.hline(header.x_range(), y, hairline);
}

fn paint_cursor(
    painter: &Painter,
    t: &Tokens,
    state: &GridState,
    layout: &Layout,
    response: &Response,
    rows: usize,
) {
    if rows == 0 || state.widths.is_empty() {
        return;
    }
    let mut cell = layout.cell(state.cursor, state.scroll_y);
    cell.max -= vec2(1.0, 1.0);
    let focused = response.has_focus() || state.is_editing();
    let stroke = if focused {
        Stroke::new(2.0, t.accent)
    } else {
        Stroke::new(1.0, t.muted)
    };
    painter
        .with_clip_rect(layout.body)
        .rect_stroke(cell, 0.0, stroke, StrokeKind::Inside);
}

fn scroll_bars(
    ui: &Ui,
    id: Id,
    t: &Tokens,
    state: &mut GridState,
    layout: &Layout,
    outer: Rect,
    rows: usize,
) {
    let body = layout.body;
    let content = viewport::content_height(rows);
    if body.right() < outer.right() {
        let track = Rect::from_min_max(
            pos2(body.right(), body.top()),
            pos2(outer.right(), body.bottom()),
        );
        ui.painter().rect_filled(track, 0.0, t.chrome);
        if let Some(handle) =
            viewport::handle(state.scroll_y, body.height(), content, track.height())
        {
            let start = drag_handle(ui, id.with("bar_y"), track, handle, true, t);
            if let Some(start) = start {
                state.scroll_y = viewport::scroll_for_handle(
                    start,
                    handle.length,
                    body.height(),
                    content,
                    track.height(),
                );
            }
        }
    }
    if body.bottom() < outer.bottom() {
        let track = Rect::from_min_max(
            pos2(outer.left(), body.bottom()),
            pos2(outer.right(), outer.bottom()),
        );
        ui.painter().rect_filled(track, 0.0, t.chrome);
        let total: f32 = state.widths.iter().sum();
        let handle = viewport::handle(
            state.scroll_x as f64,
            body.width(),
            total as f64,
            track.width(),
        );
        if let Some(handle) = handle {
            if let Some(start) = drag_handle(ui, id.with("bar_x"), track, handle, false, t) {
                state.scroll_x = viewport::scroll_for_handle(
                    start,
                    handle.length,
                    body.width(),
                    total as f64,
                    track.width(),
                ) as f32;
            }
        }
    }
}

/// Draws a scroll bar and returns where its handle was dragged to, if it was.
fn drag_handle(
    ui: &Ui,
    id: Id,
    track: Rect,
    handle: viewport::Handle,
    vertical: bool,
    t: &Tokens,
) -> Option<f32> {
    let along = |p: Pos2| {
        if vertical {
            p.y - track.top()
        } else {
            p.x - track.left()
        }
    };
    let response = ui.interact(track, id, Sense::click_and_drag());
    let color = if response.hovered() || response.dragged() {
        t.muted
    } else {
        t.muted.gamma_multiply(0.55)
    };
    let rect = if vertical {
        Rect::from_min_size(
            pos2(track.left() + 2.0, track.top() + handle.start),
            vec2(track.width() - 4.0, handle.length),
        )
    } else {
        Rect::from_min_size(
            pos2(track.left() + handle.start, track.top() + 2.0),
            vec2(handle.length, track.height() - 4.0),
        )
    };
    ui.painter().rect_filled(rect, 2.0, color);

    // Where in the handle it was grabbed, so it does not jump on the press.
    let pointer = along(response.interact_pointer_pos()?);
    if response.drag_started() || response.clicked() {
        let inside = pointer >= handle.start && pointer <= handle.start + handle.length;
        let grab = if inside {
            pointer - handle.start
        } else {
            handle.length / 2.0
        };
        ui.data_mut(|data| data.insert_temp(id, grab));
    }
    let grab = ui.data(|data| data.get_temp::<f32>(id))?;
    (response.dragged() || response.clicked()).then_some(pointer - grab)
}

fn resize_columns(
    ui: &mut Ui,
    id: Id,
    t: &Tokens,
    state: &mut GridState,
    layout: &Layout,
    outer: Rect,
    source: &dyn RowSource,
) {
    for c in 0..state.widths.len() {
        let edge = layout.edges[c + 1];
        if edge < layout.body.left() || edge > layout.body.right() {
            continue;
        }
        let grip = Rect::from_min_max(
            pos2(edge - 4.0, outer.top()),
            pos2(edge + 3.0, outer.top() + HEADER_HEIGHT),
        );
        let response = ui
            .interact(grip, id.with(("grip", c)), Sense::click_and_drag())
            .on_hover_cursor(CursorIcon::ResizeHorizontal);
        if response.hovered() || response.dragged() {
            let x = ui.painter().round_to_pixel_center(edge - 1.0);
            ui.painter()
                .vline(x, grip.y_range(), Stroke::new(2.0, t.accent));
        }
        if response.double_clicked() {
            state.widths[c] = measure_column(ui, source, c, f32::INFINITY);
        } else if response.dragged() {
            state.widths[c] = (state.widths[c] + response.drag_delta().x).max(MIN_COLUMN);
        }
    }
}

fn measure_columns(ui: &Ui, source: &dyn RowSource) -> Vec<f32> {
    (0..source.columns().len())
        .map(|c| measure_column(ui, source, c, MAX_AUTO_COLUMN))
        .collect()
}

/// A width that fits the header and the first rows of a column.
fn measure_column(ui: &Ui, source: &dyn RowSource, c: usize, limit: f32) -> f32 {
    let width = |text: String, font: FontId| {
        ui.painter()
            .layout_no_wrap(text, font, Color32::PLACEHOLDER)
            .size()
            .x
    };
    let column = &source.columns()[c];
    let mut widest = width(column.name.clone(), theme::strong())
        + 7.0
        + width(column.data_type.clone(), theme::small());
    for row in 0..source.row_count().min(MEASURED_ROWS) {
        if let Some(text) = source.cell(row, c) {
            widest = widest.max(width(text, theme::body()));
        }
    }
    // The extra points leave air between neighboring columns.
    (widest + 2.0 * CELL_PADDING + 14.0)
        .ceil()
        .clamp(MIN_COLUMN, limit)
}

/// Shows the open cell editor, if any. Returns whether it closed this frame.
fn edit_cell(
    ui: &mut Ui,
    id: Id,
    t: &Tokens,
    state: &mut GridState,
    layout: &Layout,
    source: &dyn RowSource,
    events: &mut Vec<GridEvent>,
) -> bool {
    let (rows, columns) = (source.row_count(), source.columns().len());
    let Some(editing) = &mut state.editing else {
        return false;
    };
    if editing.at.row >= rows || editing.at.column >= columns {
        state.editing = None;
        return false;
    }
    let cell = layout.cell(editing.at, state.scroll_y);
    let edit_id = id.with("edit");
    let fresh = std::mem::take(&mut editing.fresh);
    let select_all = editing.select_all;

    let mut child = ui.new_child(UiBuilder::new().max_rect(cell));
    child.set_clip_rect(layout.body);
    // The field is as tall as the row, not as a button.
    child.spacing_mut().interact_size.y = 0.0;
    child
        .painter()
        .rect_filled(cell.shrink2(vec2(2.0, 2.0)), 0.0, t.surface);
    let mut output = egui::TextEdit::singleline(&mut editing.text)
        .id(edit_id)
        .font(theme::body())
        .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(CELL_PADDING as i8, 0)))
        .align(Align2::LEFT_CENTER)
        .min_size(cell.size())
        .desired_width(cell.width() - 2.0 * CELL_PADDING)
        .show(&mut child);
    let name = format!(
        "Editar {}, linha {}",
        source.columns()[editing.at.column].name,
        thousands(editing.at.row + 1)
    );
    output
        .response
        .widget_info(|| WidgetInfo::labeled(egui::accesskit::Role::TextInput, true, &name));
    if fresh {
        output.response.request_focus();
        let end = egui::text::CCursor::new(editing.text.chars().count());
        let start = if select_all {
            egui::text::CCursor::new(0)
        } else {
            end
        };
        let range = egui::text::CCursorRange::two(start, end);
        output.state.cursor.set_char_range(Some(range));
        output.state.store(ui.ctx(), edit_id);
        return false;
    }
    if !output.response.lost_focus() {
        return false;
    }

    let (escape, enter, tab) = ui.input(|i| {
        (
            i.key_pressed(Key::Escape),
            i.key_pressed(Key::Enter),
            i.key_pressed(Key::Tab),
        )
    });
    let Some(Editing { at, text, .. }) = state.editing.take() else {
        return false;
    };
    if !escape {
        events.push(GridEvent::Edit { at, text });
    }
    let after = match (enter, tab) {
        (true, _) => Some(Motion::Down),
        (_, true) => Some(Motion::Right),
        _ => None,
    };
    if let Some(motion) = after.filter(|_| !escape) {
        let to = at.moved(motion, rows, columns, 1);
        state.move_to(to);
    }
    if escape || after.is_some() {
        ui.memory_mut(|memory| memory.request_focus(id));
    }
    true
}

fn pointer(
    ui: &Ui,
    response: &Response,
    state: &mut GridState,
    layout: &Layout,
    source: &dyn RowSource,
) {
    let Some(pos) = response.interact_pointer_pos() else {
        return;
    };
    if state.is_editing() || !response.is_pointer_button_down_on() && !response.double_clicked() {
        return;
    }
    response.request_focus();
    let in_rows = pos.y >= layout.body.top() && pos.y < layout.body.bottom();
    let row = viewport::row_at(
        pos.y - layout.body.top(),
        state.scroll_y,
        source.row_count(),
    );
    let (true, Some(row)) = (in_rows, row) else {
        return;
    };
    if pos.x < layout.body.left() {
        // The gutter picks the row and keeps the column.
        state.cursor.row = row;
    } else if let Some(column) = layout.column_at(pos.x) {
        state.cursor = CellPos { row, column };
        if response.double_clicked() {
            let text = source.cell(row, column).unwrap_or_default();
            state.start_edit(text, true);
        }
    }
    ui.ctx().request_repaint();
}

fn keyboard(
    ui: &Ui,
    response: &Response,
    state: &mut GridState,
    layout: &Layout,
    source: &dyn RowSource,
    events: &mut Vec<GridEvent>,
) {
    if !response.has_focus() || state.is_editing() || source.row_count() == 0 {
        return;
    }
    // Tab is not captured, so the keyboard can always leave the grid.
    ui.memory_mut(|memory| {
        memory.set_focus_lock_filter(
            response.id,
            EventFilter {
                horizontal_arrows: true,
                vertical_arrows: true,
                ..Default::default()
            },
        );
    });

    let (rows, columns) = (source.row_count(), source.columns().len());
    let page = viewport::page(layout.body.height());
    let mut changed = false;
    for event in ui.input(|i| i.events.clone()) {
        let at = state.cursor;
        match event {
            Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => match key {
                Key::Enter | Key::F2 => {
                    let text = source.cell(at.row, at.column).unwrap_or_default();
                    state.start_edit(text, true);
                    changed = true;
                    break;
                }
                Key::Delete if modifiers.shift => {
                    events.push(GridEvent::ToggleDelete { row: at.row });
                    changed = true;
                }
                Key::Delete => {
                    events.push(GridEvent::SetNull { at });
                    changed = true;
                }
                _ => {
                    if let Some(motion) = Motion::from_key(key, modifiers) {
                        state.move_to(at.moved(motion, rows, columns, page));
                        changed = true;
                    }
                }
            },
            Event::Text(text) if !text.trim().is_empty() => {
                state.start_edit(text, false);
                changed = true;
                break;
            }
            Event::Paste(text) => {
                events.push(GridEvent::Edit {
                    at,
                    text: text.trim_end_matches(['\r', '\n']).to_string(),
                });
                changed = true;
            }
            Event::Copy => {
                let text = source.cell(at.row, at.column).unwrap_or_default();
                ui.ctx().copy_text(text);
            }
            _ => {}
        }
    }
    if changed {
        ui.ctx().request_repaint();
    }
}
