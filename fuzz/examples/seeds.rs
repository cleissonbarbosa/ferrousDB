//! Writes the first inputs of the fuzz targets from the cases of `compat/`.
//! Each section gets a script with the case setup for `statements`. Each
//! whole case leaves a database for `from_bytes`.
//!
//! Run `cargo run --example seeds` in `fuzz/` after the cases or the file
//! format change. Pass a directory after `--` to write the seeds there.
//!
//! The `wide-*` files of `from_bytes` are not written again: they were made by
//! a version from before the leaves had short cells.

use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

use ferrous_db::Database;
use ferrous_fuzz::{statements, MOST_STATEMENTS};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = env::args_os()
        .nth(1)
        .map_or_else(|| root.join("seeds"), PathBuf::from);
    let mut paths = fs::read_dir(root.join("../compat/cases"))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    paths.retain(|path| path.extension().is_some_and(|extension| extension == "sql"));
    paths.sort();
    let mut sql_seeds = Vec::new();
    let mut file_seeds = Vec::new();
    for path in paths {
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let sections = case_sections(&fs::read_to_string(&path)?);
        sql_seeds.extend(section_seeds(&name, &sections)?);
        let db = Database::in_memory();
        let mut conn = db.connect();
        for sql in sections.iter().flatten() {
            let _ = conn.execute(sql);
        }
        drop(conn);
        file_seeds.push((name, db.to_bytes()?));
    }

    let scripts = output.join("statements");
    let files = output.join("from_bytes");
    fs::create_dir_all(&scripts)?;
    fs::create_dir_all(&files)?;
    for (name, sql) in sql_seeds {
        fs::write(scripts.join(name), sql)?;
    }
    for (name, bytes) in &file_seeds {
        fs::write(files.join(name), bytes)?;
    }
    // Remove the old whole-case SQL seeds after writing their replacements.
    for (name, _) in file_seeds {
        match fs::remove_file(scripts.join(name)) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err.into()),
            _ => {}
        }
    }
    Ok(())
}

/// The setup followed by the sections that start at a `-- #` heading.
fn case_sections(text: &str) -> Vec<Vec<String>> {
    let mut sections = vec![Vec::new()];
    for sql in statements(text) {
        let mut sql = sql.trim_start();
        let mut new_section = false;
        // Headings and notes are line comments before a statement. Keep the
        // text before its delimiter, including a newline ending a comment.
        while let Some(line) = sql.strip_prefix("--") {
            let (comment, rest) = line.split_once('\n').unwrap_or((line, ""));
            new_section |= comment.trim_start().starts_with('#');
            sql = rest.trim_start();
        }
        if sql.is_empty() {
            continue;
        }
        if new_section {
            sections.push(Vec::new());
        }
        sections.last_mut().unwrap().push(sql.to_string());
    }
    sections
}

fn section_seeds(name: &str, sections: &[Vec<String>]) -> io::Result<Vec<(String, String)>> {
    let (setup, sections) = if sections.len() == 1 {
        (&[][..], sections)
    } else {
        (&sections[0][..], &sections[1..])
    };
    sections
        .iter()
        .enumerate()
        .map(|(index, section)| {
            let name = format!("{name}-{:02}", index + 1);
            let count = setup.len() + section.len();
            if count > MOST_STATEMENTS {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{name} has {count} statements with setup (limit {MOST_STATEMENTS})"),
                ));
            }
            let mut sql = setup
                .iter()
                .chain(section)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("\n;\n");
            sql.push('\n');
            Ok((name, sql))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_section_seed_starts_with_the_setup() {
        let text = "\
-- Example
CREATE TABLE t (a TEXT);
-- # Write rows
CREATE TRIGGER tr AFTER INSERT ON t BEGIN
  -- # This comment belongs to the trigger
  UPDATE t SET a = 'x;y';
END;
INSERT INTO t VALUES ('z');
-- # Read rows
SELECT 1 -- keep the newline before the delimiter
;
SELECT a FROM t;
";
        let seeds = section_seeds("example", &case_sections(text)).unwrap();
        let [first, second] = seeds.as_slice() else {
            panic!("expected two section seeds, got {}", seeds.len());
        };
        assert_eq!(first.0, "example-01");
        assert_eq!(second.0, "example-02");
        let first = statements(&first.1);
        let second = statements(&second.1);
        assert_eq!(first.len(), 3);
        assert_eq!(second.len(), 3);
        assert_eq!(first[0].trim(), "CREATE TABLE t (a TEXT)");
        assert_eq!(second[0], first[0]);
        assert!(first[1].contains("-- # This comment belongs to the trigger"));
        assert!(first[1].trim_end().ends_with("END"));
        assert_eq!(first[2].trim(), "INSERT INTO t VALUES ('z')");
        assert_eq!(
            second[1].trim(),
            "SELECT 1 -- keep the newline before the delimiter"
        );
        assert_eq!(second[2].trim(), "SELECT a FROM t");
    }

    #[test]
    fn the_section_limit_includes_setup() {
        let text = format!(
            "CREATE TABLE t (a INT);\n-- # Read rows\n{}",
            "SELECT a FROM t;\n".repeat(MOST_STATEMENTS - 1)
        );
        let seeds = section_seeds("example", &case_sections(&text)).unwrap();
        assert_eq!(statements(&seeds[0].1).len(), MOST_STATEMENTS);

        let too_long = format!("{text}SELECT a FROM t;");
        let error = section_seeds("example", &case_sections(&too_long)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("example-01"));
    }
}
