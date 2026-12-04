//! `docs/compat.md`, written from the runs of the cases.

use std::{collections::BTreeMap, fmt::Write};

use crate::{
    cases::{Case, Checked, Section},
    compare::Kind,
};

/// Where the page is, from the root of the repository.
pub const PAGE: &str = "docs/compat.md";

/// The page for `cases`, run against SQLite `sqlite_version`.
pub fn page(cases: &[Case], sqlite_version: &str) -> String {
    let mut page = String::new();
    let out = &mut page;
    let _ = writeln!(out, "# FerrousDB and SQLite");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "<!-- Written by compat/tests/cases.rs from compat/cases/. Do not edit it: change \
         the cases or the engine, then run `UPDATE_SNAPSHOTS=1 cargo test --locked` in compat/. -->"
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Each statement of [compat/cases](../compat/cases) runs in SQLite {sqlite_version} and in \
         FerrousDB, from the same tables, and what they give is compared. This page is written \
         from those runs, and a test fails when it is not what they give now."
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Rows are compared in their order when the statement has `ORDER BY`, and as a set when it \
         has not. Values are compared as SQLite has them: FerrousDB's `true` is 1, and two real \
         numbers are equal within a billionth of their size. After a statement that may change \
         something, every table is compared too."
    );
    let _ = writeln!(out);

    let all: Vec<&Checked> = cases
        .iter()
        .flat_map(|case| &case.sections)
        .flat_map(|section| &section.statements)
        .collect();
    let _ = writeln!(out, "| Kind | Statements | What it means |");
    let _ = writeln!(out, "|---|---:|---|");
    for kind in Kind::ALL {
        let count = all
            .iter()
            .filter(|checked| checked.verdict.kind == kind)
            .count();
        let _ = writeln!(out, "| {} | {count} | {} |", kind.label(), kind.meaning());
    }
    let _ = writeln!(out, "| **All** | **{}** | |", all.len());
    let _ = writeln!(out);

    write_hint_coverage(out, &all);

    let _ = writeln!(out, "| Case | Statements | Same | Not the same |");
    let _ = writeln!(out, "|---|---:|---:|---:|");
    for case in cases {
        let statements = case.sections.iter().flat_map(|section| &section.statements);
        let (same, other) = counts(statements);
        let _ = writeln!(
            out,
            "| [{}](#{}) | {} | {same} | {other} |",
            case.title,
            anchor(&case.title),
            same + other
        );
    }

    for case in cases {
        let _ = writeln!(out);
        write_case(out, case);
    }
    page
}

fn write_hint_coverage(out: &mut String, all: &[&Checked]) {
    let count_kind = |kind: Kind| -> (usize, usize) {
        let total = all.iter().filter(|c| c.verdict.kind == kind).count();
        let with_hint = all
            .iter()
            .filter(|c| {
                c.verdict.kind == kind
                    && c.verdict
                        .ferrous_hint
                        .as_deref()
                        .is_some_and(|h| !h.trim().is_empty())
            })
            .count();
        (total, with_hint)
    };
    let pct = |with_hint: usize, total: usize| -> usize {
        if total == 0 {
            100
        } else {
            (with_hint * 100) / total
        }
    };
    let (unsup_total, unsup_hint) = count_kind(Kind::Unsupported);
    let (strict_total, strict_hint) = count_kind(Kind::Stricter);
    let all_total = unsup_total + strict_total;
    let all_hint = unsup_hint + strict_hint;

    let _ = writeln!(
        out,
        "| Refusals (SQLite ran) | Total | With hint | Coverage |"
    );
    let _ = writeln!(out, "|---|---:|---:|---:|");
    let _ = writeln!(
        out,
        "| Not supported | {unsup_total} | {unsup_hint} | {}% |",
        pct(unsup_hint, unsup_total)
    );
    let _ = writeln!(
        out,
        "| Stricter | {strict_total} | {strict_hint} | {}% |",
        pct(strict_hint, strict_total)
    );
    let _ = writeln!(
        out,
        "| **All refusals** | **{all_total}** | **{all_hint}** | **{}%** |",
        pct(all_hint, all_total)
    );
    let _ = writeln!(out);
}

fn write_case(out: &mut String, case: &Case) {
    let link = format!("../compat/cases/{}", case.file);
    let _ = writeln!(out, "## {}", case.title);
    let _ = writeln!(out);
    let _ = writeln!(out, "[compat/cases/{}]({link})", case.file);
    let _ = writeln!(out);
    let _ = writeln!(out, "| Feature | Status | Same | Not the same |");
    let _ = writeln!(out, "|---|---|---:|---:|");
    for section in &case.sections {
        let (same, other) = counts(section.statements.iter());
        // The setup is a line only when something in it is not the same.
        let Some(title) = section.title.as_deref().or((other > 0).then_some("Setup")) else {
            continue;
        };
        let _ = writeln!(
            out,
            "| {} | {} | {same} | {other} |",
            cell(title),
            status(section)
        );
    }

    let differences: Vec<&Checked> = case
        .sections
        .iter()
        .flat_map(|section| &section.statements)
        .filter(|checked| checked.verdict.kind != Kind::Same)
        .collect();
    if differences.is_empty() {
        return;
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "| Line | Statement | SQLite | FerrousDB |");
    let _ = writeln!(out, "|---|---|---|---|");
    for checked in differences {
        let verdict = &checked.verdict;
        let after = if verdict.follows {
            ", after one above"
        } else {
            ""
        };
        let mut ferrous = format!(
            "**{}**{after} {}",
            verdict.kind.label(),
            code(&verdict.ferrous.describe())
        );
        let mut sqlite = code(&verdict.sqlite.describe());
        for table in &verdict.tables {
            let _ = write!(
                sqlite,
                "<br>then {} has {}",
                code(&table.name),
                code(&table.sqlite.describe())
            );
            let _ = write!(
                ferrous,
                "<br>then {} has {}",
                code(&table.name),
                code(&table.ferrous.describe())
            );
        }
        if !checked.note.is_empty() {
            let _ = write!(ferrous, "<br>*{}*", cell(&checked.note.join(" ")));
        }
        let _ = writeln!(
            out,
            "| [{line}]({link}#L{line}) | {} | {sqlite} | {ferrous} |",
            code(&checked.sql),
            line = checked.line
        );
    }
}

/// How many statements are the same, and how many are not.
fn counts<'a>(statements: impl Iterator<Item = &'a Checked>) -> (usize, usize) {
    let kinds: Vec<Kind> = statements.map(|checked| checked.verdict.kind).collect();
    let same = kinds.iter().filter(|kind| **kind == Kind::Same).count();
    (same, kinds.len() - same)
}

/// One word for a section, from the kinds of its statements. A difference
/// that came after another is left out, as it may only follow from it.
fn status(section: &Section) -> &'static str {
    let mut kinds: BTreeMap<Kind, usize> = BTreeMap::new();
    let first = section
        .statements
        .iter()
        .filter(|checked| !checked.verdict.follows);
    for checked in first {
        *kinds.entry(checked.verdict.kind).or_default() += 1;
    }
    let same = kinds.remove(&Kind::Same).unwrap_or(0);
    let only = |kind: Kind| kinds.keys().all(|other| *other == kind);
    if kinds.is_empty() {
        "Same"
    } else if kinds.contains_key(&Kind::Crashed) {
        "Crashes"
    } else if kinds.contains_key(&Kind::Different) || kinds.contains_key(&Kind::Looser) {
        "Different"
    } else if only(Kind::Names) {
        "Other names"
    } else if only(Kind::Unsupported) && same == 0 {
        "Not supported"
    } else if only(Kind::Stricter) {
        "Stricter"
    } else {
        "Partial"
    }
}

/// The anchor GitHub gives a heading.
fn anchor(heading: &str) -> String {
    let kept = heading
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == ' ' || *c == '-' || *c == '_');
    kept.map(|c| if c == ' ' { '-' } else { c })
        .flat_map(char::to_lowercase)
        .collect()
}

/// `text` on one line, fit for a cell of a table.
fn cell(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    words.join(" ").replace('|', "\\|")
}

/// `text` as code in a cell, cut if it is long.
fn code(text: &str) -> String {
    const LONGEST: usize = 110;
    let mut text = cell(text);
    if text.chars().count() > LONGEST {
        text = text.chars().take(LONGEST).collect::<String>() + "…";
    }
    if text.contains('`') {
        format!("`` {text} ``")
    } else {
        format!("`{text}`")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cases;

    #[test]
    fn a_page_has_the_counts_and_each_difference() {
        let script = "-- Little\n\nCREATE TABLE t (a INTEGER);\n\n-- # Without rowid\n\n\
                      -- Not yet.\nCREATE TABLE wr (k TEXT PRIMARY KEY) WITHOUT ROWID;\n\n-- # Count\n\nSELECT count(*) FROM t;\n";
        let page = page(&[cases::run("01-little.sql", script)], "3.0.0");
        assert!(page.contains("| [Little](#little) | 3 | 2 | 1 |"), "{page}");
        assert!(
            page.contains("| Without rowid | Not supported | 0 | 1 |"),
            "{page}"
        );
        assert!(page.contains("| Count | Same | 1 | 0 |"), "{page}");
        assert!(
            page.contains("| [8](../compat/cases/01-little.sql#L8) | `CREATE TABLE wr (k TEXT PRIMARY KEY) WITHOUT ROWID;` | `ran` | **Not supported** `Parse error: Anything before the name or after the columns of a CREATE TABLE is not supported`<br>*Not yet.* |"),
            "{page}"
        );
    }

    #[test]
    fn cells_stay_on_one_line() {
        assert_eq!(code("SELECT a\n  || b"), "`SELECT a \\|\\| b`");
        assert_eq!(code("a `b`"), "`` a `b` ``");
        assert_eq!(anchor("Joins and USING"), "joins-and-using");
        let value = crate::outcome::Value::Text("A\0\n".to_owned());
        assert_eq!(code(&value.to_string()), "`'A\\0\\n'`");
    }
}
