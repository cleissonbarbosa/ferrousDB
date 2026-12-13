//! `ferrous-compat`: FerrousDB next to SQLite, from the command line.

use std::{
    collections::BTreeMap, env, fs, path::PathBuf, process::ExitCode, thread, time::Duration,
};

use ferrous_compat::{
    agent_eval, bench,
    compare::{Kind, Pair},
    import, random, slt, split,
};

const USAGE: &str = "\
Usage:
  ferrous-compat run [--twin] SCRIPT.sql
      Runs each statement of a SQLite script in SQLite and in FerrousDB, and
      lists those that are not the same. With --twin, as the random runs do:
      foreign keys on in both, with savepoints around ordinary statements in
      SQLite. What FerrousDB refuses is undone there, so a reproduction that
      `random` prints shows the same again.
  ferrous-compat import DATABASE.sqlite [NEW.ferrous]
      Copies a SQLite database into a new FerrousDB file, or only tries to
      when no file is given, and lists what FerrousDB refused.
  ferrous-compat bench [--full] [DIRECTORY]
      Times the same work in both, on files in DIRECTORY (the temporary
      directory if none is given). Build with --release. --full adds 100,000
      orders to 1,000 and 10,000.
  ferrous-compat agent-eval
      Runs 12 reproducible AI-agent safety, self-correction, and branching
      scenarios side-by-side against SQLite and prints a Markdown scorecard.
  ferrous-compat random [SEED] [EPISODES] [--length N] [--show]
      Runs random statements in both, EPISODES runs of N statements from
      empty databases (100 of 150 unless told), and prints each kind of
      difference once, cut down to the fewest statements that show it.
      --show prints every statement, and how the two compare. Build with
      --release for long runs.
  ferrous-compat sqllogictest [--sqlite] [--jobs N] [--limit SECONDS] [--show] PATH...
      Runs the .test files of PATH, files or directories, in FerrousDB and
      counts what gave the answer that the file says, and why the rest did
      not. compat/tools/sqllogictest.sh gets the files. --sqlite runs them in
      SQLite, to check the runner. N files are run at a time (as many as the
      machine has processors), a record is stopped after SECONDS (10), and
      --show prints every failure. Build with --release.

Exit status: 0 when everything is the same, 1 when something is not, 2 when
the work could not be done.";

fn main() -> ExitCode {
    let arguments: Vec<String> = env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let result = match arguments.as_slice() {
        ["run", script] => run(script),
        ["run", "--twin", script] => run_twin(script),
        ["import", source] => import(source, None),
        ["import", source, target] => import(source, Some(target)),
        ["bench", rest @ ..] => bench(rest),
        ["agent-eval"] => {
            let summary = agent_eval::run_eval();
            print!("{}", summary.to_markdown());
            Ok(true)
        }
        ["random", rest @ ..] => random(rest),
        ["sqllogictest", rest @ ..] => sqllogictest(rest),
        [slt::run::WORKER, rest @ ..] => slt::run::work(rest).map(|()| true),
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

/// Runs `script` as the random runs do. Returns whether no statement was a
/// finding.
fn run_twin(script: &str) -> Result<bool, String> {
    let text = fs::read_to_string(script).map_err(|err| format!("{script}: {err}"))?;
    let mut twin = random::Twin::new();
    let mut findings = 0;
    let mut total = 0;
    for piece in split::statements(&text) {
        total += 1;
        let step = twin.run(&piece.sql);
        if step.kind == Kind::Same {
            continue;
        }
        let finding = step.is_finding();
        findings += usize::from(finding);
        let what = match step.refusal {
            Some(refusal) => format!("{}, refused on purpose: {refusal}", step.kind.label()),
            None if finding => format!("{}, a finding", step.kind.label()),
            None => step.kind.label().to_string(),
        };
        println!("{script}:{}: {what}", piece.line);
        for line in piece.sql.lines() {
            println!("    {line}");
        }
        println!("  SQLite:    {}", step.sqlite.describe());
        println!("  FerrousDB: {}", step.ferrous.describe());
        if let Some(note) = &step.note {
            println!("  and {note}");
        }
        for table in &step.tables {
            println!("  then {} has", table.name);
            println!("    in SQLite:    {}", table.sqlite.describe());
            println!("    in FerrousDB: {}", table.ferrous.describe());
        }
        println!();
    }
    let findings_shown = match findings {
        1 => "1 finding".to_string(),
        n => format!("{n} findings"),
    };
    println!(
        "{total} statements, as the random runs do, in SQLite {}: {findings_shown}",
        ferrous_compat::sqlite_version()
    );
    Ok(findings == 0)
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

fn random(arguments: &[&str]) -> Result<bool, String> {
    let mut numbers = Vec::new();
    let mut length = 150;
    let mut show = false;
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let number = |text: &str| {
            text.parse::<u64>()
                .map_err(|_| format!("{text} is not a number\n\n{USAGE}"))
        };
        match *argument {
            "--show" => show = true,
            "--length" => {
                let value = arguments
                    .next()
                    .ok_or(format!("--length needs a number\n\n{USAGE}"))?;
                length = number(value)? as usize;
                if length == 0 {
                    return Err(format!("--length needs at least 1 statement\n\n{USAGE}"));
                }
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option {flag}\n\n{USAGE}"))
            }
            value => numbers.push(number(value)?),
        }
    }
    let (seed, episodes) = match numbers.as_slice() {
        [] => (1, 100),
        [seed] => (*seed, 100),
        [_, 0] => return Err(format!("EPISODES needs to be at least 1\n\n{USAGE}")),
        [seed, episodes] => (*seed, *episodes as usize),
        _ => return Err(USAGE.to_string()),
    };
    let mut tally = random::Tally::default();
    // Each kind of finding, with how many episodes found it.
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    for episode in 0..episodes {
        let shown = |sql: &str, step: &random::Step| {
            if show {
                println!("{:<13} {sql}", step.kind.label());
            }
        };
        let Some(found) = random::run_episode(seed, episode, length, &mut tally, shown) else {
            continue;
        };
        let repro = random::reduce(&found, Duration::from_secs(60));
        // What it is about and how it differs, without numbers: two bugs
        // with the same features still differ in their values or errors.
        let print = format!(
            "{} | {}",
            random::fingerprint(&repro),
            random::shape(&random::difference(&repro.step))
        );
        let count = kinds.entry(print.clone()).or_default();
        *count += 1;
        if *count == 1 {
            println!("{repro}");
            println!("({print})\n");
        }
    }
    print!("{tally}");
    println!("{} kinds of difference:", kinds.len());
    for (print, count) in &kinds {
        println!("  {count:>4}  {print}");
    }
    Ok(kinds.is_empty())
}

fn sqllogictest(arguments: &[&str]) -> Result<bool, String> {
    let mut options = slt::run::Options {
        engine: slt::Engine::Ferrous,
        jobs: thread::available_parallelism().map_or(1, usize::from),
        limit: Duration::from_secs(10),
    };
    let mut show = false;
    let mut paths = Vec::new();
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        let mut number = || {
            let value = arguments.next().and_then(|text| text.parse::<u32>().ok());
            value
                .filter(|number| *number > 0)
                .ok_or_else(|| format!("{argument} needs a number, at least 1\n\n{USAGE}"))
        };
        match *argument {
            "--sqlite" => options.engine = slt::Engine::Sqlite,
            "--show" => show = true,
            "--jobs" => options.jobs = number()? as usize,
            "--limit" => options.limit = Duration::from_secs(number()?.into()),
            flag if flag.starts_with('-') => {
                return Err(format!("unknown option {flag}\n\n{USAGE}"))
            }
            path => paths.push(PathBuf::from(path)),
        }
    }
    if paths.is_empty() {
        return Err(format!(
            "sqllogictest needs a file or a directory\n\n{USAGE}"
        ));
    }
    if cfg!(debug_assertions) {
        eprintln!("ferrous-compat: built without --release, so more records are too slow");
    }
    let report = slt::run::run(&paths, &options, |file, failed, done, files| {
        if show {
            for (record, failure) in failed {
                println!(
                    "{file}:{}: {}: {}",
                    record.line,
                    failure.kind.label(),
                    failure.reason
                );
                println!("    {}", slt::report::one_line(&record.sql));
            }
        }
        if done % 25 == 0 || done == files {
            eprintln!("{done} of {files} files");
        }
    })?;
    print!("{report}");
    Ok(report.is_clean())
}
