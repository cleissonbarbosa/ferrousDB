//! Which rows are on screen.
//!
//! Positions inside the whole table are `f64`: a table of a million rows is
//! 27 million points tall, where `f32` is only exact to two points and rows
//! would jitter while scrolling. Only distances inside the window are `f32`.

use std::ops::Range;

use crate::theme::ROW_HEIGHT;

const ROW: f64 = ROW_HEIGHT as f64;

pub fn content_height(rows: usize) -> f64 {
    rows as f64 * ROW
}

/// The furthest a table of `rows` rows can be scrolled in `view` points.
pub fn max_scroll(rows: usize, view: f32) -> f64 {
    (content_height(rows) - view as f64).max(0.0)
}

/// The rows that are at least partly visible.
pub fn visible(scroll: f64, view: f32, rows: usize) -> Range<usize> {
    let first = (scroll / ROW).floor().max(0.0) as usize;
    let last = ((scroll + view as f64) / ROW).ceil().max(0.0) as usize;
    first.min(rows)..last.min(rows)
}

/// Distance from the top of the view to the top of `row`.
pub fn row_offset(row: usize, scroll: f64) -> f32 {
    (row as f64 * ROW - scroll) as f32
}

/// The row at `offset` points below the top of the view.
pub fn row_at(offset: f32, scroll: f64, rows: usize) -> Option<usize> {
    let row = ((scroll + offset as f64) / ROW).floor();
    (row >= 0.0 && (row as usize) < rows).then_some(row as usize)
}

/// Rows that fit whole in `view`, at least one.
pub fn page(view: f32) -> usize {
    ((view / ROW_HEIGHT) as usize).max(1)
}

/// The scroll closest to `scroll` that shows the whole of `row`.
pub fn reveal(row: usize, scroll: f64, view: f32) -> f64 {
    let top = row as f64 * ROW;
    let bottom = top + ROW;
    if top < scroll {
        top
    } else if bottom > scroll + view as f64 {
        bottom - view as f64
    } else {
        scroll
    }
}

/// A scroll bar handle: where it starts in its track, and its length.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Handle {
    pub start: f32,
    pub length: f32,
}

const MIN_HANDLE: f32 = 32.0;

/// The handle for `scroll` in a track of `track` points, or `None` when
/// everything fits and there is nothing to scroll.
pub fn handle(scroll: f64, view: f32, content: f64, track: f32) -> Option<Handle> {
    let furthest = content - view as f64;
    if furthest <= 0.0 || track <= 0.0 {
        return None;
    }
    let length = ((view as f64 / content) * track as f64) as f32;
    let length = length.max(MIN_HANDLE).min(track);
    let start = (scroll / furthest) as f32 * (track - length);
    Some(Handle { start, length })
}

/// The scroll that puts the start of a handle `length` long at `start`.
pub fn scroll_for_handle(start: f32, length: f32, view: f32, content: f64, track: f32) -> f64 {
    let furthest = (content - view as f64).max(0.0);
    let room = (track - length).max(1.0);
    (start.clamp(0.0, room) / room) as f64 * furthest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_rows_on_screen_are_visible() {
        assert_eq!(visible(0.0, 270.0, 100_000), 0..10);
        // Half a row down, the first and the eleventh show partly.
        assert_eq!(visible(13.5, 270.0, 100_000), 0..11);
        assert_eq!(visible(27.0, 270.0, 100_000), 1..11);
    }

    #[test]
    fn a_short_or_empty_table_never_shows_rows_it_does_not_have() {
        assert_eq!(visible(0.0, 270.0, 0), 0..0);
        assert_eq!(visible(0.0, 270.0, 3), 0..3);
        assert_eq!(max_scroll(3, 270.0), 0.0);
        assert_eq!(row_at(200.0, 0.0, 3), None);
        // A table that shrank while it was scrolled down.
        assert_eq!(visible(10_000.0, 270.0, 3), 3..3);
    }

    #[test]
    fn the_last_row_sits_at_the_bottom_when_scrolled_to_the_end() {
        for rows in [100_000, 1_000_000, 50_000_000] {
            let scroll = max_scroll(rows, 270.0);
            assert_eq!(visible(scroll, 270.0, rows).end, rows);
            assert_eq!(row_offset(rows - 1, scroll) + ROW_HEIGHT, 270.0);
        }
    }

    #[test]
    fn rows_stay_exactly_one_height_apart_deep_in_a_huge_table() {
        let scroll = 999_000.0 * ROW + 0.25;
        for row in 999_000..999_010 {
            let gap = row_offset(row + 1, scroll) - row_offset(row, scroll);
            assert_eq!(gap, ROW_HEIGHT);
        }
    }

    #[test]
    fn reveal_moves_only_as_far_as_needed() {
        assert_eq!(reveal(5, 0.0, 270.0), 0.0);
        assert_eq!(reveal(10, 0.0, 270.0), ROW);
        assert_eq!(reveal(2, 10.0 * ROW, 270.0), 2.0 * ROW);
    }

    #[test]
    fn the_handle_reaches_both_ends_and_stays_big_enough_to_grab() {
        let content = content_height(1_000_000);
        let top = handle(0.0, 270.0, content, 270.0).unwrap();
        assert_eq!((top.start, top.length), (0.0, MIN_HANDLE));
        let end = handle(max_scroll(1_000_000, 270.0), 270.0, content, 270.0).unwrap();
        assert_eq!(end.start + end.length, 270.0);
        assert_eq!(handle(0.0, 270.0, content_height(3), 270.0), None);
    }

    #[test]
    fn dragging_the_handle_to_the_ends_scrolls_to_the_ends() {
        let content = content_height(1_000_000);
        assert_eq!(scroll_for_handle(-50.0, 32.0, 270.0, content, 270.0), 0.0);
        assert_eq!(
            scroll_for_handle(500.0, 32.0, 270.0, content, 270.0),
            max_scroll(1_000_000, 270.0)
        );
    }
}
