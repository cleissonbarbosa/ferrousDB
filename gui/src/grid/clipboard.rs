//! Blocks of cells as text, the way spreadsheets write them: a tab between
//! cells, a line for each row, and quotes around a cell that has either.

use super::{Area, RowSource};

/// Most cells that are copied, pasted or changed at once.
pub const MOST_CELLS: usize = 200_000;

/// Rows of cells, where `None` is NULL.
pub type Block = Vec<Vec<Option<String>>>;

pub fn block(source: &dyn RowSource, area: Area) -> Block {
    (area.top..=area.bottom)
        .map(|row| {
            (area.left..=area.right)
                .map(|column| source.cell(row, column))
                .collect()
        })
        .collect()
}

/// The block as text. NULL is an empty cell.
pub fn text(block: &[Vec<Option<String>>]) -> String {
    if let [row] = block {
        if let [cell] = row.as_slice() {
            // One cell is copied as it is.
            return cell.clone().unwrap_or_default();
        }
    }
    let mut text = String::new();
    for row in block {
        for (c, cell) in row.iter().enumerate() {
            if c > 0 {
                text.push('\t');
            }
            let cell = cell.as_deref().unwrap_or_default();
            if cell.contains(['\t', '\n', '\r', '"']) {
                text.push('"');
                text.push_str(&cell.replace('"', "\"\""));
                text.push('"');
            } else {
                text.push_str(cell);
            }
        }
        text.push('\n');
    }
    text
}

/// The rows of cells in a text.
pub fn parse(text: &str) -> Vec<Vec<String>> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = text.strip_suffix('\n').unwrap_or(&text);
    if !text.contains(['\t', '\n']) {
        // Not a block, so quotes in it are just quotes.
        return vec![vec![text.to_string()]];
    }
    let mut rows = vec![Vec::new()];
    let mut rest = text;
    loop {
        let (cell, after) = first_cell(rest);
        if let Some(row) = rows.last_mut() {
            row.push(cell);
        }
        let mut after = after.chars();
        match after.next() {
            Some('\n') => rows.push(Vec::new()),
            Some(_) => {}
            None => return rows,
        }
        rest = after.as_str();
    }
}

/// The first cell of `text` and what follows it, starting with the tab or the
/// line break.
fn first_cell(text: &str) -> (String, &str) {
    if let Some(quoted) = text.strip_prefix('"') {
        let mut cell = String::new();
        let mut rest = quoted;
        while let Some(at) = rest.find('"') {
            cell.push_str(&rest[..at]);
            rest = &rest[at + 1..];
            match rest.chars().next() {
                Some('"') => {
                    cell.push('"');
                    rest = &rest[1..];
                }
                None | Some('\t' | '\n') => return (cell, rest),
                // The quotes did not go around the whole cell.
                Some(_) => break,
            }
        }
    }
    let end = text.find(['\t', '\n']).unwrap_or(text.len());
    (text[..end].to_string(), &text[end..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(rows: &[&[&str]]) -> Vec<Vec<String>> {
        (rows.iter())
            .map(|row| row.iter().map(|cell| cell.to_string()).collect())
            .collect()
    }

    #[test]
    fn blocks_are_read_row_by_row() {
        assert_eq!(parse("a\tb\nc\td"), cells(&[&["a", "b"], &["c", "d"]]));
        assert_eq!(
            parse("a\tb\r\nc\td\r\n"),
            cells(&[&["a", "b"], &["c", "d"]])
        );
        assert_eq!(parse("a\t\n\tb"), cells(&[&["a", ""], &["", "b"]]));
        assert_eq!(parse("só um"), cells(&[&["só um"]]));
        assert_eq!(parse(""), cells(&[&[""]]));
        assert_eq!(parse("a\n\nb"), cells(&[&["a"], &[""], &["b"]]));
    }

    #[test]
    fn quotes_go_around_cells_with_tabs_and_line_breaks() {
        assert_eq!(
            parse("\"a\nb\"\t\"diz \"\"oi\"\"\"\nc\td"),
            cells(&[&["a\nb", "diz \"oi\""], &["c", "d"]])
        );
        // Quotes that are not around the whole cell are part of it.
        assert_eq!(parse("\"a\" b\tc"), cells(&[&["\"a\" b", "c"]]));
        assert_eq!(parse("\"aberta\tb"), cells(&[&["\"aberta", "b"]]));
        assert_eq!(parse("\"sozinha\""), cells(&[&["\"sozinha\""]]));
    }

    #[test]
    fn what_is_written_is_read_back_the_same() {
        let some = |text: &str| Some(text.to_string());
        let block: Block = vec![
            vec![some("a"), some("com\ttab"), some("")],
            vec![some("linha\nquebrada"), some("\"aspas\""), some("ção 🦀")],
        ];
        let read = parse(&text(&block));
        let back: Block = read
            .into_iter()
            .map(|row| row.into_iter().map(Some).collect())
            .collect();
        assert_eq!(back, block);
        assert_eq!(text(&[vec![some("\"x\"\ty")]]), "\"x\"\ty");
        assert_eq!(text(&[vec![None]]), "");
        assert_eq!(text(&[vec![some("a"), None]]), "a\t\n");
    }
}
