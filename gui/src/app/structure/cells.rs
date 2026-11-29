//! The pieces the lists of a structure are made of.

use egui::{
    pos2, vec2, Align2, Color32, FontId, Frame, Id, Key, Margin, Pos2, Rect, Response, RichText,
    Sense, Stroke, Ui, WidgetInfo,
};

use crate::{
    app::{structure_tab::Focus, widgets::focus_ring},
    schema::Draft,
    theme::{self, Tokens, HEADER_HEIGHT},
};

pub const ROW: f32 = 34.0;
/// Between the edge of the page and its text.
pub const SIDE: f32 = 14.0;
/// Between the edge of a cell and its text.
pub const PADDING: f32 = 10.0;

/// What was done to the draft in a frame, to be made when nothing borrows it.
pub enum Event {
    /// The keyboard is in this field.
    Writing(Id),
    /// What is written in the field is accepted, or given up.
    Accept,
    GiveUp,
    Select(u64),
    Focus(Focus),
    Step(Box<dyn FnOnce(&mut Draft)>),
}

/// Tells that the keyboard is in a field that is written in.
pub fn written(response: &Response, events: &mut Vec<Event>) {
    if response.gained_focus() {
        // Only what is about to be seen is there.
        response.scroll_to_me(None);
    }
    if response.lost_focus() {
        let (enter, escape) = response
            .ctx
            .input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));
        if escape {
            events.push(Event::GiveUp);
        } else if enter {
            events.push(Event::Accept);
            // The keyboard stays. What is written from now on is another step.
            response.request_focus();
        }
    } else if response.has_focus() {
        events.push(Event::Writing(response.id));
    }
}

/// A field that looks like a cell.
pub struct Field<'a> {
    pub rect: Rect,
    pub id: Id,
    pub label: String,
    pub hint: &'a str,
    pub mono: bool,
    pub enabled: bool,
    /// Between the edge and the text.
    pub padding: f32,
}

impl Field<'_> {
    pub fn show(self, ui: &mut Ui, t: &Tokens, text: &mut String) -> Response {
        let font = if self.mono {
            theme::mono()
        } else {
            theme::body()
        };
        let edit = egui::TextEdit::singleline(text)
            .id(self.id)
            .font(font)
            .hint_text(RichText::new(self.hint).color(t.muted))
            .frame(Frame::NONE.inner_margin(Margin::symmetric(self.padding as i8, 0)))
            .align(Align2::LEFT_CENTER)
            .min_size(self.rect.size())
            .desired_width(self.rect.width() - 2.0 * self.padding)
            .interactive(self.enabled);
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(self.rect));
        child.shrink_clip_rect(self.rect);
        let response = edit.show(&mut child).response;
        let value = text.clone();
        response.widget_info(|| {
            let mut info = WidgetInfo::text_edit(self.enabled, "", &value, self.hint);
            info.label = Some(self.label.clone());
            info
        });
        let response = response.response;
        focus_ring(ui, t, &response, self.rect);
        response
    }
}

/// A header, as of the grid, over cells with these widths. `first` is what is
/// between the edge and the first text.
pub fn header(ui: &mut Ui, t: &Tokens, first: f32, cells: &[(&str, f32, bool)]) -> Rect {
    let width: f32 = cells.iter().map(|(_, width, _)| width).sum();
    let full = width.max(ui.available_width());
    let (rect, _) = ui.allocate_exact_size(vec2(full, HEADER_HEIGHT), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, t.chrome);
    let line = Stroke::new(1.0, t.line);
    for y in [rect.top() + 0.5, rect.bottom() - 0.5] {
        painter.hline(rect.x_range(), painter.round_to_pixel_center(y), line);
    }
    let mut left = rect.left();
    let mut padding = first;
    for (label, width, centered) in cells {
        let cell = Rect::from_min_size(pos2(left, rect.top()), vec2(*width, rect.height()));
        left += width;
        let (at, align) = if *centered {
            (cell.center(), Align2::CENTER_CENTER)
        } else {
            (cell.left_center() + vec2(padding, 0.0), Align2::LEFT_CENTER)
        };
        padding = PADDING;
        painter.text(at, align, label, theme::body(), t.muted);
    }
    rect
}

/// The cells of a row, from left to right.
pub struct Cells {
    pub rect: Rect,
    pub left: f32,
}

impl Cells {
    pub fn next(&mut self, width: f32) -> Rect {
        let min = pos2(self.left, self.rect.top());
        self.left += width;
        Rect::from_min_size(min, vec2(width, self.rect.height()))
    }

    pub fn rest(&mut self) -> Rect {
        Rect::from_min_max(pos2(self.left, self.rect.top()), self.rect.max)
    }
}

/// Text with a line through it.
pub fn struck(painter: &egui::Painter, at: Pos2, text: &str, font: FontId, color: Color32) {
    let mut job = egui::text::LayoutJob::default();
    job.append(
        text,
        0.0,
        egui::TextFormat {
            font_id: font,
            color,
            strikethrough: Stroke::new(1.0, color),
            ..Default::default()
        },
    );
    let galley = painter.layout_job(job);
    let at = pos2(at.x, at.y - galley.size().y / 2.0);
    painter.galley(at, galley, color);
}
