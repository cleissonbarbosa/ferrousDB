//! `docs/compat.md` is what the cases give now.
//!
//! After a change to the engine or to `compat/cases/`, this fails until the
//! page is written again with `UPDATE_SNAPSHOTS=1 cargo test --locked`, so a
//! change in what FerrousDB answers is always seen, in the diff of the page.

use std::{env, fs, path::Path};

use ferrous_compat::{cases, report, sqlite_version};

fn page() -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files: Vec<_> = fs::read_dir(root.join("cases"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "sql"))
        .collect();
    files.sort();
    let cases: Vec<_> = files
        .iter()
        .map(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            cases::run(&name, &fs::read_to_string(path).unwrap())
        })
        .collect();
    report::page(&cases, sqlite_version())
}

#[test]
fn the_page_of_differences_is_what_the_cases_give() {
    let page = page();
    assert_eq!(page, self::page(), "two runs of the cases gave two pages");

    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(report::PAGE);
    if env::var_os("UPDATE_SNAPSHOTS").is_some() {
        fs::write(&path, &page).unwrap();
        return;
    }
    let written = fs::read_to_string(&path).unwrap_or_default();
    if written == page {
        return;
    }
    let differs = written
        .lines()
        .zip(page.lines())
        .position(|(was, is)| was != is)
        .unwrap_or_else(|| written.lines().count().min(page.lines().count()));
    let line = |text: &str| text.lines().nth(differs).unwrap_or("(nothing)").to_string();
    panic!(
        "{} is not what the cases give now, from line {}:\n  written: {}\n  now:     {}\n\
         Read what changed, then write it with UPDATE_SNAPSHOTS=1 cargo test --locked in compat/.",
        report::PAGE,
        differs + 1,
        line(&written),
        line(&page),
    );
}
