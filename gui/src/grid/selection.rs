//! A rectangle of cells.

use super::CellPos;

/// Cells from one corner to the other, both included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub top: usize,
    pub left: usize,
    pub bottom: usize,
    pub right: usize,
}

impl Area {
    pub fn between(a: CellPos, b: CellPos) -> Area {
        Area {
            top: a.row.min(b.row),
            left: a.column.min(b.column),
            bottom: a.row.max(b.row),
            right: a.column.max(b.column),
        }
    }

    pub fn one(at: CellPos) -> Area {
        Area::between(at, at)
    }

    pub fn rows(&self) -> usize {
        self.bottom - self.top + 1
    }

    pub fn columns(&self) -> usize {
        self.right - self.left + 1
    }

    pub fn cells(&self) -> usize {
        self.rows().saturating_mul(self.columns())
    }

    pub fn contains(&self, row: usize, column: usize) -> bool {
        (self.top..=self.bottom).contains(&row) && (self.left..=self.right).contains(&column)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_corners_can_be_given_in_any_order() {
        let at = |row, column| CellPos { row, column };
        let area = Area::between(at(5, 1), at(2, 3));
        assert_eq!(area, Area::between(at(2, 3), at(5, 1)));
        assert_eq!((area.rows(), area.columns(), area.cells()), (4, 3, 12));
        assert!(area.contains(2, 1) && area.contains(5, 3));
        assert!(!area.contains(6, 2) && !area.contains(3, 0));
        assert_eq!(Area::one(at(7, 7)).cells(), 1);
    }
}
