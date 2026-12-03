//! `ferrous-compat`: FerrousDB next to SQLite, from the command line.

use std::{collections::BTreeMap, env, fs, path::PathBuf, process::ExitCode};

use ferrous_compat::{
    bench,
    compare::{Kind, Pair},
    import, split,
};

const USAGE: &str = "\
Usage:
  ferrous-compat run SCRIPT.sql
      Runs each statement of a SQLite script in SQLite and in FerrousDB, and
      lists those that are not the same.
  ferrous-compat import DATABASE.sqlite [NEW.ferrous]
      Copies a SQLite database into a new FerrousDB file, or only tries to
      when no file is given, and lists what FerrousDB refused.
  ferrous-compat bench [--full] [DIRECTORY]
      Times the same work in both, on files in DIRECTORY (the temporary
      directory if none is given). Build with --release. --full adds 100,000
      orders to 1,000 and 10,000.

Exit status: 0 when everything is the same, 1 when something is not, 2 when
the work could not be done.";

fn main() -> ExitCode {
    let arguments: Vec<String> = env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let result = match arguments.as_slice() {
        ["run", script] => run(script),
        ["import", source] => import(source, None),
        ["import", source, target] => import(source, Some(target)),
        ["bench", rest @ ..] => bench(rest),
        ["help" | "-h" | "--help"] => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(message) => {
            eprintln!("ferrous-compat: {message}");
            ExitCode::from(2)
        }
    }
}

/// Returns whether every statement was the same.
fn run(script: &str) -> Result<bool, String> {
    let text = fs::read_to_string(script).map_err(|err| format!("{script}: {err}"))?;
    let mut pair = Pair::in_memory();
    let mut kinds: BTreeMap<Kind, usize> = BTreeMap::new();
    for piece in split::statements(&text) {
        let verdict = pair.run(&piece.sql);
        *kinds.entry(verdict.kind).or_default() += 1;
        if verdict.kind == Kind::Same {
            continue;
        }
        println!("{script}:{}: {}", piece.line, verdict.kind.label());
        for line in piece.sql.lines() {
            println!("    {line}");
        }
        println!("  SQLite:    {}", verdict.sqlite.describe());
        println!("  FerrousDB: {}", verdict.ferrous.describe());
        for table in &verdict.tables {
            println!("  then {} has", table.name);
            println!("    in SQLite:    {}", table.sqlite.describe());
            println!("    in FerrousDB: {}", table.ferrous.describe());
        }
        println!();
    }
    let total: usize = kinds.values().sum();
    let counts: Vec<String> = kinds
        .iter()
        .map(|(kind, count)| format!("{count} {}", kind.label().to_lowercase()))
        .collect();
    println!(
        "{total} statements, in SQLite {}: {}",
        ferrous_compat::sqlite_version(),
        counts.join(", ")
    );
    Ok(kinds.keys().all(|kind| *kind == Kind::Same))
}

fn import(source: &str, target: Option<&str>) -> Result<bool, String> {
    let target = target.map(PathBuf::from);
    let report = import::import(source.as_ref(), target.as_deref())?;
    print!("{report}");
    Ok(report.is_whole())
}

fn bench(arguments: &[&str]) -> Result<bool, String> {
    let mut sizes = vec![1_000, 10_000];
    let mut directory = env::temp_dir();
    for argument in arguments {
        match *argument {
            "--full" => sizes.push(100_000),
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option {flag}\n\n{USAGE}"))
            }
            path => directory = PathBuf::from(path),
        }
    }
    if cfg!(debug_assertions) {
        eprintln!("ferrous-compat: built without --release, so the times say little");
    }
    let options = bench::Options {
        sizes,
        directory,
        repeats: 21,
    };
    print!("{}", bench::run(&options)?);
    Ok(true)
}
