//! Moving the cell cursor with the keyboard.

use egui::{Key, Modifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellPos {
    pub row: usize,
    pub column: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    RowStart,
    RowEnd,
    FirstRow,
    LastRow,
}

impl Motion {
    pub fn from_key(key: Key, modifiers: Modifiers) -> Option<Motion> {
        if modifiers.alt || modifiers.shift {
            return None;
        }
        Some(match (key, modifiers.command) {
            (Key::ArrowUp, false) => Motion::Up,
            (Key::ArrowDown, false) => Motion::Down,
            (Key::ArrowLeft, false) => Motion::Left,
            (Key::ArrowRight, false) => Motion::Right,
            (Key::PageUp, false) => Motion::PageUp,
            (Key::PageDown, false) => Motion::PageDown,
            (Key::Home, false) | (Key::ArrowLeft, true) => Motion::RowStart,
            (Key::End, false) | (Key::ArrowRight, true) => Motion::RowEnd,
            (Key::Home, true) | (Key::ArrowUp, true) => Motion::FirstRow,
            (Key::End, true) | (Key::ArrowDown, true) => Motion::LastRow,
            _ => return None,
        })
    }
}

impl CellPos {
    /// Where the cursor ends up in a table of `rows` by `columns`, where a
    /// page is `page` rows.
    pub fn moved(self, motion: Motion, rows: usize, columns: usize, page: usize) -> CellPos {
        let last_row = rows.saturating_sub(1);
        let last_column = columns.saturating_sub(1);
        let CellPos { row, column } = self.clamped(rows, columns);
        let (row, column) = match motion {
            Motion::Up => (row.saturating_sub(1), column),
            Motion::Down => ((row + 1).min(last_row), column),
            Motion::Left => (row, column.saturating_sub(1)),
            Motion::Right => (row, (column + 1).min(last_column)),
            Motion::PageUp => (row.saturating_sub(page), column),
            Motion::PageDown => ((row + page).min(last_row), column),
            Motion::RowStart => (row, 0),
            Motion::RowEnd => (row, last_column),
            Motion::FirstRow => (0, column),
            Motion::LastRow => (last_row, column),
        };
        CellPos { row, column }
    }

    /// The closest cell that exists.
    pub fn clamped(self, rows: usize, columns: usize) -> CellPos {
        CellPos {
            row: self.row.min(rows.saturating_sub(1)),
            column: self.column.min(columns.saturating_sub(1)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(row: usize, column: usize) -> CellPos {
        CellPos { row, column }
    }

    #[test]
    fn every_motion_lands_where_it_should() {
        let from = at(50, 2);
        for (motion, to) in [
            (Motion::Up, at(49, 2)),
            (Motion::Down, at(51, 2)),
            (Motion::Left, at(50, 1)),
            (Motion::Right, at(50, 3)),
            (Motion::PageUp, at(30, 2)),
            (Motion::PageDown, at(70, 2)),
            (Motion::RowStart, at(50, 0)),
            (Motion::RowEnd, at(50, 5)),
            (Motion::FirstRow, at(0, 2)),
            (Motion::LastRow, at(99, 2)),
        ] {
            assert_eq!(from.moved(motion, 100, 6, 20), to, "{motion:?}");
        }
    }

    #[test]
    fn the_cursor_never_leaves_the_table() {
        use Motion::*;
        for motion in [
            Up, Down, Left, Right, PageUp, PageDown, RowStart, RowEnd, FirstRow, LastRow,
        ] {
            assert_eq!(at(0, 0).moved(motion, 0, 0, 20), at(0, 0), "{motion:?}");
            assert_eq!(at(0, 0).moved(motion, 1, 1, 20), at(0, 0), "{motion:?}");
            // The table shrank under the cursor.
            let moved = at(500, 9).moved(motion, 10, 3, 20);
            assert!(moved.row < 10 && moved.column < 3, "{motion:?}");
        }
    }

    #[test]
    fn keys_with_shift_or_alt_are_left_alone() {
        assert_eq!(
            Motion::from_key(Key::ArrowDown, Modifiers::NONE),
            Some(Motion::Down)
        );
        assert_eq!(
            Motion::from_key(Key::Home, Modifiers::COMMAND),
            Some(Motion::FirstRow)
        );
        assert_eq!(Motion::from_key(Key::ArrowDown, Modifiers::SHIFT), None);
        assert_eq!(Motion::from_key(Key::ArrowDown, Modifiers::ALT), None);
        assert_eq!(Motion::from_key(Key::A, Modifiers::NONE), None);
    }
}
