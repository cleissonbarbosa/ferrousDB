//! The data grid: draws only the rows on screen, whatever the table's size.

pub mod clipboard;
pub mod cursor;
pub mod selection;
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
pub use selection::Area;

const BAR: f32 = 10.0;
const MIN_COLUMN: f32 = 56.0;
/// Room for the mark of a sorted column.
const SORT_MARK: f32 = 24.0;
const MAX_AUTO_COLUMN: f32 = 300.0;
/// Widest a column gets by fitting it to its contents.
const LONGEST_COLUMN: f32 = 1200.0;
/// Characters of the longest text that can be edited in a cell. The field lays
/// out the whole text in every frame.
pub const LONGEST_EDIT: usize = 10_000;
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
    /// Whether the database computes its values, which nobody writes.
    pub generated: bool,
}

impl Column {
    pub fn new(name: &str, data_type: &str, align: Align) -> Self {
        Column {
            name: name.to_string(),
            data_type: data_type.to_string(),
            align,
            generated: false,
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
            RowState::Edited => Some(tr!("editada", "edited")),
            RowState::Deleted => Some(tr!("excluir", "delete")),
            RowState::Inserted => Some(tr!("nova", "new")),
        }
    }
}

/// How the rows are sorted by a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sorted {
    /// Which of the sorted columns it is, when there are others.
    pub order: Option<usize>,
    pub descending: bool,
}

/// Rows the grid can show. Only the visible ones are asked for.
pub trait RowSource {
    fn columns(&self) -> &[Column];
    fn row_count(&self) -> usize;
    /// The text of a cell, or `None` for NULL.
    fn cell(&self, row: usize, column: usize) -> Option<String>;

    /// What is shown of a cell in the grid, where there is no use for all of a
    /// value that is very large.
    fn glimpse(&self, row: usize, column: usize) -> Option<String> {
        self.cell(row, column)
    }

    fn row_state(&self, _row: usize) -> RowState {
        RowState::Stored
    }

    fn is_edited(&self, _row: usize, _column: usize) -> bool {
        false
    }

    /// Whether cells can be changed in the grid.
    fn is_editable(&self) -> bool {
        false
    }

    /// Whether the cells of a column can be changed: not those that the
    /// database computes.
    fn can_edit(&self, column: usize) -> bool {
        let generated = |one: &Column| one.generated;
        self.is_editable() && !self.columns().get(column).is_some_and(generated)
    }

    /// The number a row is known by, from zero. It is not the place of the row
    /// when the rows are sorted or filtered.
    fn row_number(&self, row: usize) -> usize {
        row
    }

    /// The highest number of a row.
    fn last_number(&self) -> usize {
        self.row_count()
    }

    fn sorted(&self, _column: usize) -> Option<Sorted> {
        None
    }

    /// Whether a click on a header sorts the rows.
    fn can_sort(&self) -> bool {
        false
    }

    /// Whether the cell has the text being looked for.
    fn is_match(&self, _row: usize, _column: usize) -> bool {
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
        area: Area,
    },
    /// Rows from one to another, both included.
    ToggleDelete {
        first: usize,
        last: usize,
    },
    InsertRow,
    Copy {
        area: Area,
        /// The cells are also left without a value.
        cut: bool,
    },
    Paste {
        area: Area,
        text: String,
    },
    /// The rows are to be sorted by a column, besides the ones they already
    /// are sorted by or instead of them.
    Sort {
        column: usize,
        add: bool,
    },
    /// A cell was to be opened whose text has more than one line, or is too
    /// long to be edited in the grid.
    OpenText {
        at: CellPos,
    },
    /// The menu of the cells was asked for, at a place on the screen.
    Menu {
        at: Pos2,
    },
    /// Something was typed over a cell that the database computes.
    Computed {
        at: CellPos,
    },
}

#[derive(Debug)]
struct Editing {
    at: CellPos,
    text: String,
    /// The text the editor was opened on. Closing it with the same text
    /// changes nothing, so NULL does not turn into an empty text.
    original: Option<String>,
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
    /// The other corner of the selection, when it has more than one cell.
    reach: Option<CellPos>,
    dragging: Option<Dragging>,
    editing: Option<Editing>,
    /// Where the cursor was drawn last.
    cursor_rect: Option<Rect>,
    /// Set when the cursor moved and has to be brought into view.
    reveal: bool,
    /// Set when the keyboard has to go to the grid.
    focus: bool,
    id: Option<Id>,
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
        self.reach = None;
        self.reveal = true;
    }

    /// The selected cells. There is always at least the one of the cursor.
    pub fn selection(&self) -> Area {
        Area::between(self.cursor, self.reach.unwrap_or(self.cursor))
    }

    /// Selects from one cell to another, with the cursor on the first.
    pub fn select(&mut self, from: CellPos, to: CellPos) {
        self.cursor = from;
        self.reach = (to != from).then_some(to);
        self.reveal = true;
    }

    /// Where the cursor was drawn last.
    pub fn cursor_rect(&self) -> Option<Rect> {
        self.cursor_rect
    }

    /// The cell that has to be in view: the end of the selection that moves.
    fn front(&self) -> CellPos {
        self.reach.unwrap_or(self.cursor)
    }

    /// Puts the keyboard in the grid.
    pub fn focus(&mut self) {
        self.focus = true;
    }

    /// Takes back a call to `focus` that was not answered yet.
    pub fn cancel_focus(&mut self) {
        self.focus = false;
    }

    /// The widget that takes the keyboard, once it has been shown.
    pub fn id(&self) -> Option<Id> {
        self.id
    }

    /// Closes the open editor and returns the change it made, if any.
    pub fn take_edit(&mut self) -> Option<GridEvent> {
        self.editing.take()?.into_event()
    }

    /// Opens the editor again on a text that was not accepted.
    pub fn refuse_edit(&mut self, at: CellPos, text: String) {
        self.cursor = at;
        self.reach = None;
        self.editing = Some(Editing {
            at,
            text,
            original: None,
            select_all: false,
            fresh: true,
        });
    }

    /// Opens the editor on the text of the current cell.
    fn edit_text(&mut self, text: String) {
        self.reach = None;
        self.editing = Some(Editing {
            at: self.cursor,
            original: Some(text.clone()),
            text,
            select_all: true,
            fresh: true,
        });
    }

    /// Opens the editor with what was typed over the current cell.
    fn type_over(&mut self, text: String) {
        self.reach = None;
        self.editing = Some(Editing {
            at: self.cursor,
            text,
            original: None,
            select_all: false,
            fresh: true,
        });
    }
}

impl Editing {
    fn into_event(self) -> Option<GridEvent> {
        let Editing {
            at, text, original, ..
        } = self;
        (original.as_ref() != Some(&text)).then_some(GridEvent::Edit { at, text })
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
    state.id = Some(id);
    let arrives = state.focus;
    if state.focus {
        response.request_focus();
        // While a dialog is closing, nothing behind it can take the keyboard.
        state.focus = ui.memory(|memory| memory.top_modal_layer().is_some());
    }

    let rows = source.row_count();
    let columns = source.columns().len();
    state.cursor = state.cursor.clamped(rows, columns);
    state.reach = (state.reach.map(|reach| reach.clamped(rows, columns)))
        .filter(|&reach| reach != state.cursor);
    if state.widths.len() != columns {
        state.widths = measure_columns(ui, source);
    }

    let layout = layout(ui, outer, state, source);
    scroll(ui, &response, state, &layout, rows);
    // Scrolling moves the columns.
    let layout = self::layout(ui, outer, state, source);

    let hovered_row = ui
        .input(|i| i.pointer.hover_pos())
        .filter(|pos| layout.body.contains(*pos))
        .and_then(|pos| viewport::row_at(pos.y - layout.body.top(), state.scroll_y, rows));

    let painter = ui.painter_at(outer);
    painter.rect_filled(outer, 0.0, t.surface);
    paint_rows(&painter, t, state, &layout, source, hovered_row);
    paint_gutter(&painter, t, state, &layout, source);
    paint_header(&painter, t, state, &layout, outer, source);
    paint_cursor(&painter, t, state, &layout, &response, rows);

    scroll_bars(ui, id, t, state, &layout, outer, rows);
    sort_headers(ui, id, t, &layout, outer, source, &mut events);
    resize_columns(ui, id, t, state, &layout, outer, source);
    let closed = edit_cell(ui, id, t, state, &layout, source, &mut events);

    pointer(ui, &response, state, &layout, source, &mut events);
    // Keys go last, so the key that opens the editor does not reach it as
    // well; and not at all when the editor has just used the key to close.
    if !closed {
        keyboard(ui, &response, state, &layout, source, arrives, &mut events);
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
        return tr!(format!("{label}, sem linhas"), format!("{label}, no rows"));
    }
    let CellPos { row, column } = state.cursor;
    let value = source.glimpse(row, column);
    let value = value.as_deref().unwrap_or("NULL");
    let selected = match state.selection().cells() {
        1 => String::new(),
        n => {
            let n = thousands(n);
            tr!(
                format!(", {n} células selecionadas"),
                format!(", {n} cells selected")
            )
        }
    };
    let (at, of) = (thousands(row + 1), thousands(rows));
    let name = &columns[column].name;
    let value: String = value.chars().take(500).collect();
    tr!(
        format!("{label}, linha {at} de {of}, coluna {name}: {value}{selected}"),
        format!("{label}, row {at} of {of}, column {name}: {value}{selected}")
    )
}

fn layout(ui: &Ui, outer: Rect, state: &GridState, source: &dyn RowSource) -> Layout {
    let rows = source.row_count();
    let pixels_per_point = ui.ctx().pixels_per_point();
    // Wide enough for the longest word or the last row number.
    let digits = thousands(source.last_number()).len() as f32;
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
        let front = state.front();
        state.scroll_y = viewport::reveal(front.row, state.scroll_y, view.y);
        if let Some(&width) = state.widths.get(front.column) {
            let left: f32 = state.widths[..front.column].iter().sum();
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
    hovered_row: Option<usize>,
) {
    let body = layout.body;
    let painter = painter.with_clip_rect(body);
    let hairline = Stroke::new(1.0, t.line);
    let columns = source.columns();
    let selected = state.reach.map(|_| state.selection());

    for row in viewport::visible(state.scroll_y, body.height(), source.row_count()) {
        let top = layout.row_top(row, state.scroll_y);
        let row_state = source.row_state(row);
        let fill = match row_state {
            RowState::Deleted => Some(t.danger_fill),
            RowState::Inserted => Some(t.inserted_fill),
            RowState::Stored | RowState::Edited => {
                if hovered_row == Some(row) {
                    Some(t.hover)
                } else if row % 2 == 1 {
                    Some(t.surface_alt)
                } else {
                    None
                }
            }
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
            if selected.is_some_and(|area| area.contains(row, c)) {
                painter.rect_filled(cell, 0.0, t.selection);
            }
            if source.is_match(row, c) {
                let mut inside = cell.shrink(2.0);
                inside.max -= vec2(1.0, 1.0);
                let stroke = Stroke::new(1.0, t.accent);
                painter.rect_stroke(inside, 2.0, stroke, StrokeKind::Inside);
            }
            let value = source.glimpse(row, c);
            let strike = row_state == RowState::Deleted;
            match value.as_deref() {
                None => cell_null(&painter, t, cell, column.align, strike),
                Some(text) if column.data_type.eq_ignore_ascii_case("BOOLEAN") => {
                    cell_bool(&painter, t, cell, column.align, text, strike);
                }
                Some(text) => cell_text(&painter, cell, column.align, text, t.ink, strike),
            }
        }
        painter.hline(
            body.left()..=layout.right(),
            painter.round_to_pixel_center(top + ROW_HEIGHT - 1.0),
            hairline,
        );
    }

    if body.bottom() > body.top() {
        let last = layout.row_top(source.row_count(), state.scroll_y);
        let bottom = last.clamp(body.top(), body.bottom());
        for &edge in &layout.edges[1..] {
            let x = painter.round_to_pixel_center(edge - 1.0);
            painter.vline(x, body.top()..=bottom, hairline);
        }
    }
}

/// Draws a subtle compact pill for `NULL` cells so missing values stand out at a glance.
fn cell_null(painter: &Painter, t: &Tokens, cell: Rect, align: Align, strike: bool) {
    let room = cell.width() - 2.0 * CELL_PADDING;
    if room < 24.0 {
        cell_text(painter, cell, align, "NULL", t.muted, strike);
        return;
    }
    let galley = painter.layout_no_wrap("NULL".to_string(), theme::tiny(), t.muted);
    let pw = (galley.size().x + 10.0).min(room);
    let ph = 17.0;
    let x = match align {
        Align::Left => cell.left() + CELL_PADDING,
        Align::Right => cell.right() - CELL_PADDING - pw,
    };
    let pill_rect = Rect::from_min_size(pos2(x, cell.center().y - ph / 2.0), vec2(pw, ph));
    painter.rect_filled(pill_rect, 4.0, t.badge_fill);
    let text_pos = pill_rect.center() - galley.size() / 2.0;
    painter.galley(text_pos, galley, t.muted);
    if strike {
        let y = painter.round_to_pixel_center(pill_rect.center().y);
        painter.hline(pill_rect.x_range(), y, Stroke::new(1.0, t.muted));
    }
}

/// Draws a boolean cell with a crisp subtle status dot alongside `"true"` / `"false"`.
fn cell_bool(painter: &Painter, t: &Tokens, cell: Rect, align: Align, text: &str, strike: bool) {
    let room = cell.width() - 2.0 * CELL_PADDING;
    if room < 44.0 || !matches!(text, "true" | "false") {
        cell_text(painter, cell, align, text, t.ink, strike);
        return;
    }
    let is_true = text == "true";
    let color = if is_true { t.ink } else { t.muted };
    let dot_x = cell.left() + CELL_PADDING + 3.5;
    let cy = cell.center().y;
    if is_true {
        painter.circle_filled(pos2(dot_x, cy), 3.0, t.inserted);
    } else {
        painter.circle_stroke(pos2(dot_x, cy), 2.8, Stroke::new(1.2, t.muted));
    }
    let shifted = Rect::from_min_max(pos2(cell.left() + 12.0, cell.top()), cell.max);
    cell_text(painter, shifted, align, text, color, strike);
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
    let mut job = LayoutJob::single_section(
        one_line(text, room),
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

/// The part of `text` that can be seen in `room` points, on one line. Laying
/// out the rest of a long text would cost a lot and show nothing.
fn one_line(text: &str, room: f32) -> String {
    const NARROWEST: f32 = 3.0;
    let fits = (room / NARROWEST) as usize + 1;
    let seen = text.chars().take(fits);
    seen.map(|c| if c.is_control() { ' ' } else { c }).collect()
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
    let selected = state.selection();

    for row in viewport::visible(state.scroll_y, body.height(), source.row_count()) {
        let top = layout.row_top(row, state.scroll_y);
        let cell = Rect::from_x_y_ranges(left..=body.left(), top..=top + ROW_HEIGHT);
        let row_state = source.row_state(row);
        if (selected.top..=selected.bottom).contains(&row) {
            painter.rect_filled(cell, 0.0, t.selection);
        }
        let (text, font, color): (String, FontId, Color32) = match row_state.word() {
            None => (
                thousands(source.row_number(row) + 1),
                theme::body(),
                t.muted,
            ),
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
    let selected = state.selection();
    let clipped = painter.with_clip_rect(visible);
    for (c, column) in source.columns().iter().enumerate() {
        let (left, right) = layout.column(c);
        if right <= visible.left() || left >= visible.right() {
            continue;
        }
        let cell = Rect::from_x_y_ranges(left..=right, header.y_range());
        let is_selected_col =
            (selected.left..=selected.right).contains(&c) && source.row_count() > 0;
        if is_selected_col {
            clipped.rect_filled(cell, 0.0, t.selection);
        }
        let sorted = source.sorted(c);
        if is_selected_col || sorted.is_some() {
            let bar = Rect::from_min_size(cell.min, vec2(cell.width(), 2.0));
            clipped.rect_filled(bar, 0.0, t.accent);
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
            TextFormat::simple(theme::tiny(), t.muted),
        );
        // The mark takes the side the text does not start from.
        let mark = if sorted.is_some() { SORT_MARK } else { 0.0 };
        let room = cell.width() - 2.0 * CELL_PADDING - mark;
        job.wrap = TextWrapping::truncate_at_width(room.max(0.0));
        let mut galley = clipped.layout_job(job);
        if galley.elided {
            // The type is the first to go.
            let mut job = LayoutJob::default();
            let format = TextFormat::simple(theme::strong(), t.ink);
            job.append(&column.name, 0.0, format);
            job.wrap = TextWrapping::truncate_at_width(room.max(0.0));
            galley = clipped.layout_job(job);
        }
        let (x, mark_x) = match column.align {
            Align::Left => {
                let x = cell.left() + CELL_PADDING;
                (x, x + galley.size().x + mark / 2.0)
            }
            Align::Right => {
                let x = cell.right() - CELL_PADDING - galley.size().x;
                (x, x - mark / 2.0)
            }
        };
        let y = cell.center().y - galley.size().y / 2.0;
        clipped.galley(pos2(x, y), galley, t.ink);
        if let Some(sorted) = sorted {
            sort_mark(&clipped, t, pos2(mark_x, cell.center().y), sorted);
        }
        let x = clipped.round_to_pixel_center(right - 1.0);
        clipped.vline(x, header.y_range(), hairline);
    }
    let x = painter.round_to_pixel_center(layout.body.left() - 1.0);
    painter.vline(x, header.y_range(), hairline);
    let y = painter.round_to_pixel_center(header.bottom() - 1.0);
    painter.hline(header.x_range(), y, hairline);
}

/// A triangle that points to where the values grow, and the number of the
/// column when there are others.
fn sort_mark(painter: &Painter, t: &Tokens, center: Pos2, sorted: Sorted) {
    let center = match sorted.order {
        Some(_) => center - vec2(4.0, 0.0),
        None => center,
    };
    let tip = if sorted.descending { 3.0 } else { -3.0 };
    let points = vec![
        center + vec2(-4.0, -tip),
        center + vec2(4.0, -tip),
        center + vec2(0.0, tip),
    ];
    painter.add(egui::Shape::convex_polygon(points, t.accent, Stroke::NONE));
    if let Some(order) = sorted.order {
        painter.text(
            center + vec2(6.0, 0.0),
            Align2::LEFT_CENTER,
            order,
            theme::small(),
            t.accent,
        );
    }
}

/// Sorts by the header that is clicked.
fn sort_headers(
    ui: &Ui,
    id: Id,
    t: &Tokens,
    layout: &Layout,
    outer: Rect,
    source: &dyn RowSource,
    events: &mut Vec<GridEvent>,
) {
    if !source.can_sort() {
        return;
    }
    for (c, column) in source.columns().iter().enumerate() {
        let (left, right) = layout.column(c);
        let body = layout.body.x_range();
        let (left, right) = (left.max(body.min), right.min(body.max));
        if right - left < 4.0 {
            continue;
        }
        let top = outer.top();
        let rect = Rect::from_x_y_ranges(left..=right, top..=top + HEADER_HEIGHT);
        let response = ui.interact(rect, id.with(("header", c)), Sense::CLICK);
        response.widget_info(|| {
            let how = match source.sorted(c) {
                Some(sorted) if sorted.descending => {
                    tr!(", em ordem decrescente", ", sorted descending")
                }
                Some(_) => tr!(", em ordem crescente", ", sorted ascending"),
                None => "",
            };
            let name = &column.name;
            WidgetInfo::labeled(
                egui::accesskit::Role::ColumnHeader,
                true,
                tr!(format!("Coluna {name}{how}"), format!("Column {name}{how}")),
            )
        });
        if response.hovered() {
            let y = ui.painter().round_to_pixel_center(rect.bottom() - 1.0);
            ui.painter()
                .hline(rect.x_range(), y, Stroke::new(1.0, t.accent));
        }
        if response.clicked() {
            events.push(GridEvent::Sort {
                column: c,
                add: ui.input(|i| i.modifiers.shift),
            });
        }
    }
}

fn paint_cursor(
    painter: &Painter,
    t: &Tokens,
    state: &mut GridState,
    layout: &Layout,
    response: &Response,
    rows: usize,
) {
    if rows == 0 || state.widths.is_empty() {
        state.cursor_rect = None;
        return;
    }
    let mut cell = layout.cell(state.cursor, state.scroll_y);
    state.cursor_rect = Some(cell);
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
            state.widths[c] = measure_column(ui, source, c, LONGEST_COLUMN);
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
        if let Some(text) = source.glimpse(row, c) {
            let text = one_line(&text, limit);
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
    // Tab goes to the cell beside. It is taken here, or it would also move
    // the keyboard to the next part of the window.
    if ui.memory(|memory| memory.has_focus(edit_id)) {
        let pressed = |modifiers| ui.input_mut(|i| i.consume_key(modifiers, Key::Tab));
        let motion = if pressed(egui::Modifiers::SHIFT) {
            Some(Motion::Left)
        } else if pressed(egui::Modifiers::NONE) {
            Some(Motion::Right)
        } else {
            None
        };
        if let Some(motion) = motion {
            let at = editing.at;
            events.extend(state.take_edit());
            state.move_to(at.moved(motion, rows, columns, 1));
            ui.memory_mut(|memory| memory.request_focus(id));
            return true;
        }
    }
    let Some(editing) = &mut state.editing else {
        return false;
    };
    let fresh = std::mem::take(&mut editing.fresh);
    if fresh {
        // Before the field is shown, so it takes what is typed in this frame.
        let end = egui::text::CCursor::new(editing.text.chars().count());
        let start = if editing.select_all {
            egui::text::CCursor::new(0)
        } else {
            end
        };
        let mut field = egui::text_edit::TextEditState::default();
        let range = egui::text::CCursorRange::two(start, end);
        field.cursor.set_char_range(Some(range));
        field.store(ui.ctx(), edit_id);
        ui.memory_mut(|memory| memory.request_focus(edit_id));
    }

    let mut child = ui.new_child(UiBuilder::new().max_rect(cell));
    child.set_clip_rect(layout.body);
    // The field is as tall as the row, not as a button.
    child.spacing_mut().interact_size.y = 0.0;
    child
        .painter()
        .rect_filled(cell.shrink2(vec2(2.0, 2.0)), 0.0, t.surface);
    let output = egui::TextEdit::singleline(&mut editing.text)
        .id(edit_id)
        .font(theme::body())
        .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(CELL_PADDING as i8, 0)))
        .align(Align2::LEFT_CENTER)
        .min_size(cell.size())
        .desired_width(cell.width() - 2.0 * CELL_PADDING)
        .event_filter(EventFilter {
            tab: true,
            horizontal_arrows: true,
            vertical_arrows: true,
            escape: false,
        })
        .show(&mut child);
    let column = &source.columns()[editing.at.column].name;
    let number = thousands(editing.at.row + 1);
    let name = tr!(
        format!("Editar {column}, linha {number}"),
        format!("Edit {column}, row {number}")
    );
    output
        .response
        .widget_info(|| WidgetInfo::labeled(egui::accesskit::Role::TextInput, true, &name));
    let left = output.response.lost_focus();
    // Enter or Esc can come in the very frame the field appears in, before it
    // has had the focus to lose.
    let left_at_once =
        fresh && (!output.response.has_focus() || ui.input(|i| i.key_pressed(Key::Escape)));
    if !left && !left_at_once {
        return false;
    }

    let (escape, enter) = ui.input(|i| (i.key_pressed(Key::Escape), i.key_pressed(Key::Enter)));
    let Some(editing) = state.editing.take() else {
        return false;
    };
    let at = editing.at;
    if !escape {
        events.extend(editing.into_event());
    }
    if enter && !escape {
        state.move_to(at.moved(Motion::Down, rows, columns, 1));
    }
    if escape || enter {
        ui.memory_mut(|memory| memory.request_focus(id));
    }
    true
}

/// What a drag of the mouse selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dragging {
    Cells,
    Rows,
}

fn pointer(
    ui: &Ui,
    response: &Response,
    state: &mut GridState,
    layout: &Layout,
    source: &dyn RowSource,
    events: &mut Vec<GridEvent>,
) {
    let (rows, columns) = (source.row_count(), source.columns().len());
    if !response.is_pointer_button_down_on() {
        state.dragging = None;
    }
    if state.is_editing() || rows == 0 || columns == 0 {
        if response.clicked() {
            response.request_focus();
        }
        return;
    }
    if response.secondary_clicked() {
        if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
            menu_at(response, state, layout, rows, pos, events);
        }
        return;
    }
    let Some(pos) = response.interact_pointer_pos() else {
        return;
    };
    if !ui.input(|i| i.pointer.primary_down()) && !response.double_clicked() {
        return;
    }
    let body = layout.body;
    let last = CellPos {
        row: rows - 1,
        column: columns - 1,
    };
    if ui.input(|i| i.pointer.primary_pressed()) || response.double_clicked() {
        response.request_focus();
        let in_rows = pos.y >= body.top() && pos.y < body.bottom();
        let row = viewport::row_at(pos.y - body.top(), state.scroll_y, rows);
        let (true, Some(row)) = (in_rows, row) else {
            return;
        };
        let extend = ui.input(|i| i.modifiers.shift) && !response.double_clicked();
        if pos.x < body.left() {
            // The gutter picks whole rows.
            let from = if extend { state.cursor.row } else { row };
            state.select(
                CellPos {
                    row: from,
                    column: 0,
                },
                CellPos { row, ..last },
            );
            state.reveal = false;
            state.dragging = Some(Dragging::Rows);
        } else if let Some(column) = layout.column_at(pos.x) {
            let to = CellPos { row, column };
            let from = if extend { state.cursor } else { to };
            state.select(from, to);
            state.reveal = false;
            state.dragging = Some(Dragging::Cells);
            if response.double_clicked() && source.is_editable() {
                open_editor(state, source, events);
            }
        }
        ui.ctx().request_repaint();
        return;
    }

    let Some(dragging) = state.dragging else {
        return;
    };
    // Past an edge, the selection goes on one row at a time.
    let inside = pos.clamp(body.min, body.max - vec2(1.0, 1.0));
    let Some(row) = viewport::row_at(inside.y - body.top(), state.scroll_y, rows) else {
        return;
    };
    let row = if pos.y >= body.bottom() {
        (row + 1).min(last.row)
    } else if pos.y < body.top() {
        row.saturating_sub(1)
    } else {
        row
    };
    let column = match dragging {
        Dragging::Rows => last.column,
        Dragging::Cells => layout.column_at(inside.x).unwrap_or(last.column),
    };
    let to = CellPos { row, column };
    if to != state.front() {
        state.select(state.cursor, to);
        ui.ctx().request_repaint();
    }
}

/// Asks for the menu of the cell under the pointer, or of the selection when
/// the cell is part of it.
fn menu_at(
    response: &Response,
    state: &mut GridState,
    layout: &Layout,
    rows: usize,
    pos: Pos2,
    events: &mut Vec<GridEvent>,
) {
    let row = viewport::row_at(pos.y - layout.body.top(), state.scroll_y, rows);
    let (true, Some(row)) = (pos.y >= layout.body.top(), row) else {
        return;
    };
    let column = layout.column_at(pos.x).unwrap_or(state.cursor.column);
    if !state.selection().contains(row, column) {
        state.select(CellPos { row, column }, CellPos { row, column });
        state.reveal = false;
    }
    response.request_focus();
    events.push(GridEvent::Menu { at: pos });
}

fn keyboard(
    ui: &Ui,
    response: &Response,
    state: &mut GridState,
    layout: &Layout,
    source: &dyn RowSource,
    arrives: bool,
    events: &mut Vec<GridEvent>,
) {
    if !response.has_focus() || state.is_editing() {
        return;
    }
    let editable = source.is_editable();
    if source.row_count() == 0 {
        if editable && !arrives && pressed_once(ui, Key::Insert) {
            events.push(GridEvent::InsertRow);
        }
        return;
    }
    // Tab is not captured, so the keyboard can always leave the grid.
    ui.memory_mut(|memory| {
        memory.set_focus_lock_filter(
            response.id,
            EventFilter {
                horizontal_arrows: true,
                vertical_arrows: true,
                // Esc gives up the selection first, and the grid after.
                escape: state.reach.is_some(),
                ..Default::default()
            },
        );
    });

    let (rows, columns) = (source.row_count(), source.columns().len());
    let page = viewport::page(layout.body.height());
    let mut changed = false;
    for event in ui.input(|i| i.events.clone()) {
        // The key that brought the keyboard here is not for the grid as well.
        // A paste is: it is asked for from a menu.
        if arrives && !matches!(event, Event::Paste(_)) {
            continue;
        }
        changed |= !matches!(event, Event::PointerMoved(_) | Event::MouseMoved(_));
        if state.is_editing() {
            // Opened by an event of this frame. The field takes the keyboard
            // in the next one, so what was typed until then goes in here.
            typed_ahead(state, &event, rows, columns, events);
            continue;
        }
        let area = state.selection();
        let rows_deleted = GridEvent::ToggleDelete {
            first: area.top,
            last: area.bottom,
        };
        match event {
            Event::Key {
                key,
                pressed: true,
                repeat,
                modifiers,
                ..
            } => match key {
                Key::Enter | Key::F2 if editable => open_editor(state, source, events),
                Key::Enter => events.push(GridEvent::OpenText { at: state.cursor }),
                Key::Escape => state.reach = None,
                // Holding these keys must not go on adding or switching.
                Key::Insert | Key::Delete if repeat => {}
                Key::Insert if editable => events.push(GridEvent::InsertRow),
                Key::Delete if !editable => {}
                Key::Delete if modifiers.shift => events.push(rows_deleted),
                Key::Delete => events.push(GridEvent::SetNull { area }),
                _ => move_or_select(state, key, modifiers, rows, columns, page),
            },
            Event::Text(text) if editable && !text.trim().is_empty() => {
                match source.can_edit(state.cursor.column) {
                    true => state.type_over(text),
                    false => events.push(GridEvent::Computed { at: state.cursor }),
                }
            }
            Event::Paste(text) if editable => events.push(GridEvent::Paste { area, text }),
            // Windows turns Shift+Delete into a cut.
            Event::Cut if editable && ui.input(|i| i.modifiers.shift) => events.push(rows_deleted),
            Event::Copy => events.push(GridEvent::Copy { area, cut: false }),
            Event::Cut => events.push(GridEvent::Copy {
                area,
                cut: editable,
            }),
            _ => {}
        }
    }
    if changed {
        ui.ctx().request_repaint();
    }
}

fn move_or_select(
    state: &mut GridState,
    key: Key,
    modifiers: egui::Modifiers,
    rows: usize,
    columns: usize,
    page: usize,
) {
    let area = state.selection();
    let (first, last) = (
        CellPos::default(),
        CellPos {
            row: rows - 1,
            column: columns - 1,
        },
    );
    match key {
        Key::A if modifiers.command => {
            state.select(first, last);
            // What was in view stays there.
            state.reveal = false;
        }
        Key::Space if modifiers.shift => state.select(
            CellPos {
                row: area.top,
                column: 0,
            },
            CellPos {
                row: area.bottom,
                ..last
            },
        ),
        Key::Space if modifiers.command => {
            let (left, right) = (area.left, area.right);
            state.select(
                CellPos {
                    row: 0,
                    column: left,
                },
                CellPos {
                    column: right,
                    ..last
                },
            );
            state.reveal = false;
        }
        _ => {
            let plain = egui::Modifiers {
                shift: false,
                ..modifiers
            };
            let Some(motion) = Motion::from_key(key, plain) else {
                return;
            };
            if modifiers.shift {
                let to = state.front().moved(motion, rows, columns, page);
                state.select(state.cursor, to);
            } else {
                state.move_to(state.cursor.moved(motion, rows, columns, page));
            }
        }
    }
}

/// Whether the key was pressed now, and not held since before.
fn pressed_once(ui: &Ui, wanted: Key) -> bool {
    ui.input(|i| {
        let is_it = |event: &Event| {
            matches!(event, Event::Key { key, pressed: true, repeat: false, .. } if *key == wanted)
        };
        i.events.iter().any(is_it)
    })
}

/// Opens the editor on the current cell, unless its text does not fit a field
/// of one line.
fn open_editor(state: &mut GridState, source: &dyn RowSource, events: &mut Vec<GridEvent>) {
    let at = state.cursor;
    let text = source.cell(at.row, at.column).unwrap_or_default();
    // What cannot be changed is only seen.
    let seen = !source.can_edit(at.column);
    if seen || text.contains(['\n', '\r']) || text.chars().nth(LONGEST_EDIT).is_some() {
        events.push(GridEvent::OpenText { at });
    } else {
        state.edit_text(text);
    }
}

/// Applies an event to an editor that is not on screen yet.
fn typed_ahead(
    state: &mut GridState,
    event: &Event,
    rows: usize,
    columns: usize,
    events: &mut Vec<GridEvent>,
) {
    let Some(editing) = &mut state.editing else {
        return;
    };
    match event {
        Event::Text(text) | Event::Paste(text) => {
            if std::mem::take(&mut editing.select_all) {
                editing.text.clear();
            }
            editing.text.push_str(text);
        }
        Event::Key {
            key, pressed: true, ..
        } => match key {
            Key::Enter => {
                let at = editing.at;
                events.extend(state.take_edit());
                state.move_to(at.moved(Motion::Down, rows, columns, 1));
            }
            Key::Escape => state.editing = None,
            Key::Backspace => {
                if std::mem::take(&mut editing.select_all) {
                    editing.text.clear();
                } else {
                    editing.text.pop();
                }
            }
            _ => {}
        },
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two columns and some rows of text.
    struct Rows {
        columns: Vec<Column>,
        rows: usize,
    }

    impl RowSource for Rows {
        fn columns(&self) -> &[Column] {
            &self.columns
        }

        fn row_count(&self) -> usize {
            self.rows
        }

        fn cell(&self, row: usize, column: usize) -> Option<String> {
            (column == 0).then(|| format!("v{row}"))
        }
    }

    fn rows(rows: usize) -> Rows {
        let columns = ["a", "b"].map(|name| Column::new(name, "TEXT", Align::Left));
        Rows {
            columns: columns.to_vec(),
            rows,
        }
    }

    #[test]
    fn a_screen_reader_is_told_where_the_cursor_is() {
        use crate::i18n::{with, Language};
        let mut state = GridState::default();
        let at = |row, column| CellPos { row, column };
        state.move_to(at(1_233, 0));
        let one = describe("t", &state, &rows(5_000));
        assert_eq!(one, "t, linha 1.234 de 5.000, coluna a: v1233");
        assert_eq!(describe("t", &state, &rows(0)), "t, sem linhas");
        assert_eq!(RowState::Deleted.word(), Some("excluir"));
        with(Language::English, || {
            assert_eq!(
                describe("t", &state, &rows(5_000)),
                "t, row 1,234 of 5,000, column a: v1233"
            );
            state.select(at(0, 1), at(2, 0));
            assert_eq!(
                describe("t", &state, &rows(5_000)),
                "t, row 1 of 5,000, column b: NULL, 6 cells selected"
            );
            assert_eq!(describe("t", &state, &rows(0)), "t, no rows");
            let words =
                [RowState::Edited, RowState::Deleted, RowState::Inserted].map(RowState::word);
            assert_eq!(words, [Some("edited"), Some("delete"), Some("new")]);
        });
    }
}
