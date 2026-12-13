//! Many files of sqllogictest, each in a process of its own.
//!
//! The engine has no way to stop a statement that takes too long, and one that
//! overflows the stack or runs out of memory ends the process. So the process
//! that runs a file (the worker) is another one, which says what each record
//! gave as it goes. When it ends early, the record it was at is the one that
//! failed, and a new worker goes on after it: it runs again the statements
//! before that record, and not the queries, which change nothing.

use std::{
    collections::HashSet,
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError},
        Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use super::{
    report::Report,
    script::{self, Expected, Record},
    Engine, Failure, Kind, Session,
};

/// What the first argument is when the program is started as a worker.
pub const WORKER: &str = "sqllogictest-worker";

/// FerrousDB reads SQLite's SQL, so it is given the records for SQLite.
const DIALECT: &str = "sqlite";

/// The exit status of a worker whose record took too long.
const TOO_SLOW: i32 = 124;

/// How many records of a file may end its worker before the rest is left.
const MOST_ENDS: usize = 40;

/// The stack of the thread that runs the statements, as in the shell.
const STACK: usize = 512 << 20;

#[derive(Debug, Clone)]
pub struct Options {
    pub engine: Engine,
    /// How many files are run at the same time.
    pub jobs: usize,
    /// How long one record may take.
    pub limit: Duration,
}

/// Runs every `.test` file of `paths`, which are files or directories, and
/// calls `each` with the failures of a file and how many files are done.
pub fn run(
    paths: &[PathBuf],
    options: &Options,
    each: impl Fn(&str, &[(&Record, &Failure)], usize, usize) + Sync,
) -> Result<Report, String> {
    let mut files = Vec::new();
    for path in paths {
        let before = files.len();
        find(path, &mut files)?;
        if files.len() == before {
            return Err(format!("{}: no .test file there", path.display()));
        }
    }
    let next = AtomicUsize::new(0);
    let report = Mutex::new((Report::new(options.engine), 0));
    let problem = Mutex::new(None);
    thread::scope(|scope| {
        for _ in 0..options.jobs.clamp(1, files.len()) {
            scope.spawn(|| {
                while let Some(file) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let (records, results) = match run_file(&file.path, options) {
                        Ok(ran) => ran,
                        Err(message) => {
                            problem.lock().unwrap().get_or_insert(message);
                            // The others have nothing more to take.
                            next.store(files.len(), Ordering::Relaxed);
                            return;
                        }
                    };
                    let failed: Vec<(&Record, &Failure)> = records
                        .iter()
                        .zip(&results)
                        .filter_map(|(record, result)| Some((record, result.as_ref().err()?)))
                        .collect();
                    let mut report = report.lock().unwrap();
                    report.0.add(&file.name, records.len(), &failed);
                    report.1 += 1;
                    each(&file.name, &failed, report.1, files.len());
                }
            });
        }
    });
    match problem.into_inner().unwrap() {
        Some(message) => Err(message),
        None => Ok(report.into_inner().unwrap().0),
    }
}

struct File {
    path: PathBuf,
    /// Where it is in the tests, such as `random/expr/slt_good_0.test`.
    name: String,
}

/// The `.test` files below `path`, or `path` when it is a file.
fn find(path: &Path, files: &mut Vec<File>) -> Result<(), String> {
    let wrong = |err: std::io::Error| format!("{}: {err}", path.display());
    if !fs::metadata(path).map_err(wrong)?.is_dir() {
        files.push(File {
            path: path.to_path_buf(),
            name: name(path),
        });
        return Ok(());
    }
    let entries = fs::read_dir(path).map_err(wrong)?;
    let mut entries: Vec<PathBuf> = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()
        .map_err(wrong)?;
    entries.sort();
    for entry in entries {
        if entry.is_dir() || entry.extension().is_some_and(|end| end == "test") {
            find(&entry, files)?;
        }
    }
    Ok(())
}

/// The path of a file below the directory `test`, which has all of them, so
/// that a file has one name however it was asked for. The name of the file
/// alone when it is somewhere else.
fn name(path: &Path) -> String {
    let parts: Vec<_> = path.iter().map(|part| part.to_string_lossy()).collect();
    let tests = parts.iter().rposition(|part| part == "test");
    parts[tests.map_or(parts.len().saturating_sub(1), |at| at + 1)..].join("/")
}

fn read(path: &Path) -> Result<Vec<Record>, String> {
    let bytes = fs::read(path).map_err(|err| format!("{}: {err}", path.display()))?;
    script::records(&String::from_utf8_lossy(&bytes), DIALECT)
        .map_err(|err| format!("{}: {err}", path.display()))
}

/// The records of a file, and what each gave.
type Ran = (Vec<Record>, Vec<Result<(), Failure>>);

fn run_file(path: &Path, options: &Options) -> Result<Ran, String> {
    let records = read(path)?;
    let program = env::current_exe().map_err(|err| err.to_string())?;
    let mut results: Vec<Result<(), Failure>> = Vec::with_capacity(records.len());
    let mut ended: Vec<String> = Vec::new();
    while results.len() < records.len() {
        if ended.len() == MOST_ENDS {
            let failure = Failure::new(Kind::NotRun, "left out");
            results.resize(records.len(), Err(failure));
            break;
        }
        let mut worker = Command::new(&program)
            .arg(WORKER)
            .arg(options.engine.to_string())
            .arg(path)
            .arg(options.limit.as_millis().to_string())
            .arg(results.len().to_string())
            .args(&ended)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("{}: {err}", program.display()))?;
        let mut errors = worker.stderr.take().expect("it is piped");
        let errors = thread::spawn(move || {
            let mut text = Vec::new();
            let _ = errors.read_to_end(&mut text);
            String::from_utf8_lossy(&text).into_owned()
        });
        let answers = BufReader::new(worker.stdout.take().expect("it is piped"));
        // A line cut short is of a worker that ended while it wrote it.
        for line in answers.split(b'\n').map_while(Result::ok) {
            results.push(read_result(&String::from_utf8_lossy(&line))?);
        }
        let status = worker.wait().map_err(|err| err.to_string())?;
        let errors = errors.join().unwrap_or_default();
        if results.len() > records.len() || (status.success() && results.len() < records.len()) {
            return Err(format!(
                "{}: the worker gave {} answers for {} records",
                path.display(),
                results.len(),
                records.len()
            ));
        }
        if results.len() < records.len() {
            results.push(Err(match status.code() {
                Some(TOO_SLOW) => {
                    Failure::new(Kind::TooSlow, format!("more than {:?}", options.limit))
                }
                Some(2) => return Err(errors.trim().to_string()),
                _ => {
                    let said = errors.lines().rfind(|line| !line.trim().is_empty());
                    let said = said.unwrap_or("nothing").trim();
                    Failure::new(Kind::Crashed, format!("{status}, and it said: {said}"))
                }
            }));
            ended.push((results.len() - 1).to_string());
        }
    }
    tell_what_follows(&records, &mut results);
    Ok((records, results))
}

/// A wrong answer after a statement that failed may be of tables that are not
/// as the file has them.
fn tell_what_follows(records: &[Record], results: &mut [Result<(), Failure>]) {
    let mut statement_failed = false;
    for (record, result) in records.iter().zip(results) {
        let Err(failure) = result else { continue };
        if failure.kind == Kind::Wrong && statement_failed {
            failure.kind = Kind::Follows;
        }
        statement_failed |= !matches!(record.expected, Expected::Rows { .. });
    }
}

fn write_result(result: &Result<(), Failure>) -> String {
    match result {
        Ok(()) => "ok".to_string(),
        Err(failure) => {
            let reason = failure.reason.replace(['\n', '\r', '\t'], " ");
            format!("{}\t{reason}", failure.kind.label())
        }
    }
}

fn read_result(line: &str) -> Result<Result<(), Failure>, String> {
    if line == "ok" {
        return Ok(Ok(()));
    }
    let (kind, reason) = line
        .split_once('\t')
        .ok_or_else(|| format!("a worker said {line:?}"))?;
    Ok(Err(Failure::new(kind.parse()?, reason)))
}

/// The other side of [`run_file`]: runs a file from a record on, and prints
/// what each gave. The `arguments` are the ones given there.
pub fn work(arguments: &[&str]) -> Result<(), String> {
    let [engine, path, limit, from, ended @ ..] = arguments else {
        return Err("a worker needs an engine, a file, a limit and a record".to_string());
    };
    let number = |text: &str| {
        text.parse::<usize>()
            .map_err(|_| format!("{text} is not a number"))
    };
    let engine = match *engine {
        "SQLite" => Engine::Sqlite,
        "FerrousDB" => Engine::Ferrous,
        other => return Err(format!("no engine is called {other}")),
    };
    let records = read(Path::new(path))?;
    let limit = Duration::from_millis(number(limit)? as u64);
    let from = number(from)?;
    let ended: HashSet<usize> = ended
        .iter()
        .map(|at| number(at))
        .collect::<Result<_, _>>()?;
    // A panic is an answer, and its message is in it.
    std::panic::set_hook(Box::new(|_| {}));

    // When the record in progress started. It is taken away before its answer
    // is written, so a worker is never stopped for one that it has answered.
    let started: Mutex<Option<Instant>> = Mutex::new(None);
    let (at_the_end, end) = mpsc::channel::<()>();
    thread::scope(|scope| {
        let running = thread::Builder::new()
            .stack_size(STACK)
            .spawn_scoped(scope, || {
                // Dropped when this thread ends, however it does.
                let _at_the_end = at_the_end;
                let mut session = Session::new(engine);
                let mut out = std::io::stdout();
                for (index, record) in records.iter().enumerate() {
                    if index < from {
                        let is_query = matches!(record.expected, Expected::Rows { .. });
                        if !is_query && !ended.contains(&index) {
                            let _ = session.check(record);
                        }
                        continue;
                    }
                    *started.lock().unwrap() = Some(Instant::now());
                    let result = session.check(record);
                    *started.lock().unwrap() = None;
                    let line = write_result(&result);
                    if writeln!(out, "{line}").is_err() {
                        // Nobody is listening any more.
                        std::process::exit(1);
                    }
                }
            })
            .map_err(|err| err.to_string())?;
        while end.recv_timeout(limit / 20) == Err(RecvTimeoutError::Timeout) {
            let started = started.lock().unwrap();
            if started.is_some_and(|at| at.elapsed() > limit) {
                // With the lock, so that no answer is written any more.
                std::process::exit(TOO_SLOW);
            }
        }
        running
            .join()
            .map_err(|_| "the runner panicked".to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_has_the_same_name_however_it_is_asked_for() {
        for (path, shown) in [
            ("/tmp/slt/test/random/expr/a.test", "random/expr/a.test"),
            ("test/select1.test", "select1.test"),
            ("/tmp/mine.test", "mine.test"),
            ("mine.test", "mine.test"),
        ] {
            assert_eq!(name(Path::new(path)), shown);
        }
    }

    #[test]
    fn a_result_reads_back() {
        for result in [
            Ok(()),
            Err(Failure::new(Kind::Wrong, "'1' instead of '2'")),
            Err(Failure::new(Kind::TooSlow, "")),
        ] {
            assert_eq!(read_result(&write_result(&result)), Ok(result));
        }
        let two_lines = Err(Failure::new(Kind::Refused, "one\n\ttwo"));
        let read = read_result(&write_result(&two_lines)).unwrap();
        assert_eq!(read, Err(Failure::new(Kind::Refused, "one  two")));
        assert!(read_result("o").is_err());
    }
}
