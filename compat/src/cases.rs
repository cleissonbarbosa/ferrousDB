//! The files of `compat/cases/`: scripts whose statements run in SQLite and in
//! FerrousDB, and are compared one by one.
//!
//! A case file is SQL, in sections:
//!
//! ```sql
//! -- Joins
//!
//! CREATE TABLE a (id INTEGER PRIMARY KEY, name TEXT);
//! INSERT INTO a VALUES (1, 'x');
//!
//! -- # RIGHT JOIN
//!
//! -- What a comment just above a statement says goes with it in the table.
//! SELECT * FROM a RIGHT JOIN a AS b ON a.id = b.id;
//! ```
//!
//! - Its first line, a comment, is its title. A blank line follows it.
//! - A comment `-- # Name` starts a section: one feature, one line of the
//!   table of `docs/compat.md`.
//! - What comes before the first section is the setup. Each section starts
//!   from two new databases where the setup has run, so what one section does
//!   or fails to do never reaches another.
//! - The comments just above a statement, with no blank line between, are its
//!   note, shown with it where FerrousDB is not the same.
//! - Rows are compared in their order only when the statement has `ORDER BY`,
//!   so a statement with one has to put every row in a single place.

use crate::{
    compare::{Pair, Verdict},
    split::{self, Piece},
};

/// A statement of a case, and how the engines answered it.
#[derive(Debug, Clone)]
pub struct Checked {
    pub line: usize,
    pub sql: String,
    /// The comment just above it.
    pub note: Vec<String>,
    pub verdict: Verdict,
}

#[derive(Debug, Clone)]
pub struct Section {
    /// `None` for the setup.
    pub title: Option<String>,
    pub statements: Vec<Checked>,
}

#[derive(Debug, Clone)]
pub struct Case {
    /// The name of its file, such as `03-joins.sql`.
    pub file: String,
    pub title: String,
    /// The setup first, then the sections in order.
    pub sections: Vec<Section>,
}

/// Runs the case in `script`, from the file named `file`.
pub fn run(file: &str, script: &str) -> Case {
    let title = script
        .lines()
        .next()
        .and_then(|line| line.trim().strip_prefix("--"))
        .map(|title| title.trim().to_string())
        .filter(|title| !title.is_empty() && !title.starts_with('#'))
        .unwrap_or_else(|| file.to_string());

    let mut setup: Vec<Piece> = Vec::new();
    let mut sections: Vec<(String, Vec<Piece>)> = Vec::new();
    for piece in split::statements(script) {
        let header = piece
            .comments
            .iter()
            .flatten()
            .filter_map(|line| line.strip_prefix('#'))
            .next_back();
        if let Some(header) = header {
            sections.push((header.trim().to_string(), Vec::new()));
        }
        match sections.last_mut() {
            Some((_, pieces)) => pieces.push(piece),
            None => setup.push(piece),
        }
    }

    let mut pair = Pair::in_memory();
    let mut checked = vec![Section {
        title: None,
        statements: setup.iter().map(|piece| check(&mut pair, piece)).collect(),
    }];
    for (title, pieces) in sections {
        let mut pair = Pair::in_memory();
        for piece in &setup {
            pair.run(&piece.sql);
        }
        checked.push(Section {
            title: Some(title),
            statements: pieces.iter().map(|piece| check(&mut pair, piece)).collect(),
        });
    }
    Case {
        file: file.to_string(),
        title,
        sections: checked,
    }
}

fn check(pair: &mut Pair, piece: &Piece) -> Checked {
    let last = piece.comments.last().map(Vec::as_slice).unwrap_or_default();
    let note = last.iter().filter(|line| !line.starts_with('#'));
    Checked {
        line: piece.line,
        sql: piece.sql.clone(),
        note: note.cloned().collect(),
        verdict: pair.run(&piece.sql),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compare::Kind;

    #[test]
    fn sections_start_from_the_setup_and_nothing_else() {
        let script = "-- Example\n\n\
            CREATE TABLE t (a INTEGER);\n\
            INSERT INTO t VALUES (1);\n\
            \n-- # First\n\n\
            INSERT INTO t VALUES (2);\n\
            SELECT count(*) FROM t;\n\
            -- # Second\n\
            -- one row\n\
            SELECT count(*) FROM t;\n\
            CREATE TABLE wr (k TEXT PRIMARY KEY) WITHOUT ROWID;\n";
        let case = run("x.sql", script);
        assert_eq!(case.title, "Example");
        let titles: Vec<Option<&str>> = case
            .sections
            .iter()
            .map(|section| section.title.as_deref())
            .collect();
        assert_eq!(titles, [None, Some("First"), Some("Second")]);
        assert_eq!(case.sections[0].statements.len(), 2);

        let second = &case.sections[2].statements;
        assert_eq!(second[0].note, ["one row"]);
        assert_eq!(second[0].line, 12);
        assert_eq!(second[0].verdict.sqlite.describe(), "[count(*)] (1)");
        assert_eq!(second[1].verdict.kind, Kind::Unsupported);
        assert!(second[1].note.is_empty());
    }
}
