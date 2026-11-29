//! Rows of a table as text: which columns, in which order, how wide, and how
//! many at a time.

use std::collections::BTreeSet;
use std::ops::Range;

use ferrous_db::{ColumnSchema, DataType, ResultSet, Row};

/// Rows shown at a time. Druid lays the whole text out again when it changes,
/// so a big table in a single label freezes the window.
pub const PAGE_SIZE: usize = 100;

/// Longer values are cut on screen, so one of them cannot push the other
/// columns out of sight.
const MAX_CELL_CHARS: usize = 60;

/// Shown for a column the row has no value for.
const NULL_TEXT: &str = "NULL";

/// Columns and rows ready to be shown. Every row has one cell per column.
#[derive(Clone, Debug, PartialEq)]
pub struct Grid {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

impl Grid {
    /// Lays `rows` out in the column order of `schema`.
    ///
    /// A value under a name the schema does not have, as an older file may
    /// hold, goes to a column of its own at the end instead of being hidden.
    pub fn from_rows(schema: &[ColumnSchema], rows: &[&Row]) -> Self {
        let mut columns: Vec<String> = schema.iter().map(|column| column.name.clone()).collect();
        let unknown: BTreeSet<&String> = rows
            .iter()
            .flat_map(|row| row.data.keys())
            .filter(|name| !schema.iter().any(|column| column.name == **name))
            .collect();
        columns.extend(unknown.into_iter().cloned());

        let rows = rows
            .iter()
            .map(|row| {
                columns
                    .iter()
                    .map(|name| value_text(row.data.get(name)))
                    .collect()
            })
            .collect();
        Grid { columns, rows }
    }

    /// The columns and rows of a SELECT, in its own order.
    pub fn from_result(result: &ResultSet) -> Self {
        Grid {
            // A column can be named anything with AS.
            columns: result.columns.iter().map(|name| cell_text(name)).collect(),
            rows: result
                .rows
                .iter()
                .map(|row| row.iter().map(|value| value_text(value.as_ref())).collect())
                .collect(),
        }
    }

    /// The rows in `range` under a header, with the columns lined up for a
    /// monospaced font.
    pub fn to_text(&self, range: Range<usize>) -> String {
        let rows = self.rows.get(range).unwrap_or_default();
        let widths: Vec<usize> = self
            .columns
            .iter()
            .enumerate()
            .map(|(i, name)| {
                rows.iter()
                    .map(|row| char_count(&row[i]))
                    .max()
                    .unwrap_or(0)
                    .max(char_count(name))
            })
            .collect();

        let mut lines = vec![line(&self.columns, &widths)];
        let rules: Vec<String> = widths.iter().map(|width| "-".repeat(*width)).collect();
        lines.push(rules.join("-+-"));
        lines.extend(rows.iter().map(|row| line(row, &widths)));
        lines.join("\n")
    }
}

fn line(cells: &[String], widths: &[usize]) -> String {
    let cells: Vec<String> = cells
        .iter()
        .zip(widths)
        // Padding counts characters, as the widths do.
        .map(|(cell, width)| format!("{:<width$}", cell, width = *width))
        .collect();
    cells.join(" | ").trim_end().to_string()
}

fn char_count(text: &str) -> usize {
    text.chars().count()
}

fn value_text(value: Option<&DataType>) -> String {
    match value {
        Some(value) => cell_text(&value.get_value()),
        None => NULL_TEXT.to_string(),
    }
}

/// `value` on a single line and cut to a readable length.
fn cell_text(value: &str) -> String {
    let mut text = String::new();
    for c in value.chars() {
        if c.is_control() {
            text.extend(c.escape_default());
        } else {
            text.push(c);
        }
    }
    if char_count(&text) > MAX_CELL_CHARS {
        text = text.chars().take(MAX_CELL_CHARS - 1).collect();
        text.push('…');
    }
    text
}

/// One page of a list of rows.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Page {
    /// Counted from 1.
    pub number: usize,
    /// At least 1: a list without rows has one empty page.
    pub count: usize,
    pub row_count: usize,
}

impl Page {
    /// Page `wanted` of `row_count` rows, or the nearest one there is.
    pub fn of(row_count: usize, wanted: usize) -> Self {
        let count = row_count.div_ceil(PAGE_SIZE).max(1);
        Page {
            number: wanted.clamp(1, count),
            count,
            row_count,
        }
    }

    /// Positions of its rows in the list.
    pub fn range(&self) -> Range<usize> {
        let start = (self.number - 1) * PAGE_SIZE;
        start..(start + PAGE_SIZE).min(self.row_count)
    }

    pub fn is_first(&self) -> bool {
        self.number == 1
    }

    pub fn is_last(&self) -> bool {
        self.number == self.count
    }

    /// What part of the list is on screen.
    pub fn describe(&self) -> String {
        if self.row_count == 0 {
            return "Nenhuma linha".to_string();
        }
        let range = self.range();
        format!(
            "Linhas {} a {} de {} (página {} de {})",
            range.start + 1,
            range.end,
            self.row_count,
            self.number,
            self.count
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrous_db::DataType;
    use std::collections::HashMap;

    fn schema(names: &[&str]) -> Vec<ColumnSchema> {
        names
            .iter()
            .map(|name| ColumnSchema::new(name.to_string(), "TEXT".to_string()))
            .collect()
    }

    fn row(values: &[(&str, &str)]) -> Row {
        Row {
            data: values
                .iter()
                .map(|(name, value)| (name.to_string(), DataType::Text(value.to_string())))
                .collect(),
        }
    }

    fn grid(names: &[&str], rows: &[Row]) -> Grid {
        Grid::from_rows(&schema(names), &rows.iter().collect::<Vec<_>>())
    }

    fn all(grid: &Grid) -> String {
        grid.to_text(0..grid.rows.len())
    }

    #[test]
    fn cells_follow_the_schema_order_in_every_row() {
        let names = ["z", "a", "m", "b"];
        // Each HashMap has its own order, so many rows would show a mix-up.
        let rows: Vec<Row> = (0..50)
            .map(|i| {
                let values: HashMap<String, DataType> = names
                    .iter()
                    .map(|name| (name.to_string(), DataType::Text(format!("{name}{i}"))))
                    .collect();
                Row { data: values }
            })
            .collect();

        let grid = grid(&names, &rows);

        assert_eq!(grid.columns, names);
        for (i, cells) in grid.rows.iter().enumerate() {
            let expected: Vec<String> = names.iter().map(|name| format!("{name}{i}")).collect();
            assert_eq!(cells, &expected);
        }
    }

    #[test]
    fn a_missing_value_is_null_and_keeps_the_others_in_place() {
        let rows = [
            row(&[("a", "1"), ("b", "2"), ("c", "3")]),
            row(&[("c", "6")]),
            row(&[]),
        ];
        assert_eq!(
            all(&grid(&["a", "b", "c"], &rows)),
            "a    | b    | c\n\
             -----+------+-----\n\
             1    | 2    | 3\n\
             NULL | NULL | 6\n\
             NULL | NULL | NULL"
        );
    }

    #[test]
    fn widths_count_characters_and_not_bytes() {
        let rows = [
            row(&[("nome", "Conceição"), ("cidade", "Pará")]),
            row(&[("nome", "Ana"), ("cidade", "Acre")]),
        ];
        assert_eq!(
            all(&grid(&["nome", "cidade"], &rows)),
            "nome      | cidade\n\
             ----------+-------\n\
             Conceição | Pará\n\
             Ana       | Acre"
        );
    }

    #[test]
    fn values_the_schema_does_not_have_are_still_shown() {
        let rows = [row(&[("a", "1"), ("old", "x")]), row(&[("a", "2")])];
        assert_eq!(
            all(&grid(&["a"], &rows)),
            "a | old\n\
             --+-----\n\
             1 | x\n\
             2 | NULL"
        );
    }

    #[test]
    fn a_grid_without_rows_still_has_a_header() {
        assert_eq!(all(&grid(&["id", "nome"], &[])), "id | nome\n---+-----");
    }

    #[test]
    fn line_breaks_do_not_split_a_row() {
        let rows = [row(&[("a", "x\ny\tz"), ("b", "1")])];
        let text = all(&grid(&["a", "b"], &rows));
        assert_eq!(text.lines().count(), 3);
        assert!(text.ends_with("x\\ny\\tz | 1"), "{}", text);
    }

    #[test]
    fn long_values_are_cut_by_characters() {
        let rows = [row(&[("a", &"é".repeat(MAX_CELL_CHARS + 1))])];
        let cell = &grid(&["a"], &rows).rows[0][0];
        assert_eq!(char_count(cell), MAX_CELL_CHARS);
        assert!(cell.ends_with('…'));

        let exact = "é".repeat(MAX_CELL_CHARS);
        let rows = [row(&[("a", &exact)])];
        assert_eq!(grid(&["a"], &rows).rows[0][0], exact);
    }

    #[test]
    fn only_the_rows_asked_for_are_written() {
        let rows: Vec<Row> = (0..10).map(|i| row(&[("a", &i.to_string())])).collect();
        let grid = grid(&["a"], &rows);
        assert_eq!(grid.to_text(3..5), "a\n-\n3\n4");
        // A range that no longer exists shows no rows instead of panicking.
        assert_eq!(grid.to_text(30..50), "a\n-");
    }

    #[test]
    fn pages_cover_every_row_once() {
        let row_count = 2 * PAGE_SIZE + 1;
        let mut seen = Vec::new();
        for number in 1..=Page::of(row_count, 1).count {
            seen.extend(Page::of(row_count, number).range());
        }
        assert_eq!(seen, (0..row_count).collect::<Vec<_>>());
    }

    #[test]
    fn a_page_that_does_not_exist_becomes_the_nearest_one() {
        assert_eq!(Page::of(250, 0).number, 1);
        assert_eq!(Page::of(250, 99).number, 3);
        assert_eq!(Page::of(0, 5).number, 1);
        assert!(Page::of(0, 5).range().is_empty());
        // Exactly full pages do not leave an empty one behind.
        assert_eq!(Page::of(200, 9).count, 2);
    }

    #[test]
    fn the_screen_says_which_rows_it_shows() {
        assert_eq!(
            Page::of(50_000, 2).describe(),
            "Linhas 101 a 200 de 50000 (página 2 de 500)"
        );
        assert_eq!(
            Page::of(250, 3).describe(),
            "Linhas 201 a 250 de 250 (página 3 de 3)"
        );
        assert_eq!(Page::of(0, 1).describe(), "Nenhuma linha");
    }
}
