//! Helpers shared by the integration tests.

// Every test binary compiles this module and uses only part of it.
#![allow(dead_code)]

pub mod branches;

use std::{
    collections::HashMap,
    env, fs,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use ferrous_db::{DataType, FerrousDB};

/// A directory of its own for one test, removed when dropped.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        Self::within(&env::temp_dir())
    }

    /// One kept in memory, where there is such a thing, for a test that
    /// writes a lot and does not care about the disk.
    pub fn in_memory() -> Self {
        let shared_memory = Path::new("/dev/shm");
        if shared_memory.is_dir() {
            Self::within(shared_memory)
        } else {
            Self::new()
        }
    }

    fn within(parent: &Path) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = parent.join(format!(
            "ferrous_db-it-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn db_file(&self) -> PathBuf {
        self.0.join("data.ferrous")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // A test may have left a directory it cannot list.
        #[cfg(unix)]
        set_mode(&self.0, 0o700);
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Sets the Unix permission bits of `path`.
#[cfg(unix)]
pub fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Whether files can be added to `dir` or replaced in it. Where there is no
/// such permission, or it does not bind this user, they always can.
pub fn allow_changes(dir: &TempDir, allowed: bool) {
    #[cfg(unix)]
    set_mode(dir.path(), if allowed { 0o700 } else { 0o500 });
    #[cfg(not(unix))]
    let _ = (dir, allowed);
}

/// The Unix permission bits of `path`.
#[cfg(unix)]
pub fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// SplitMix64: small, and the same sequence for a seed on every platform.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number from 0 to `limit - 1`.
    pub fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit as u64) as usize
    }

    /// True once in `times` calls, on average.
    pub fn one_in(&mut self, times: usize) -> bool {
        self.below(times) == 0
    }

    pub fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len())]
    }
}

/// The seed of a randomized test. It is fixed, so runs are repeatable;
/// `FERROUS_TEST_SEED` overrides it to explore other sequences.
pub fn seed(default: u64) -> u64 {
    from_env("FERROUS_TEST_SEED").unwrap_or(default)
}

/// How many rounds a randomized test runs. `FERROUS_TEST_ROUNDS` multiplies
/// it for a longer search.
pub fn rounds(default: usize) -> usize {
    default * from_env("FERROUS_TEST_ROUNDS").unwrap_or(1) as usize
}

fn from_env(name: &str) -> Option<u64> {
    let text = env::var(name).ok()?;
    Some(
        text.parse()
            .unwrap_or_else(|_| panic!("{} is not a number: {}", name, text)),
    )
}

/// `text` as an SQL literal.
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

pub fn text(value: &str) -> DataType {
    DataType::Text(value.to_string())
}

/// A row, or a list of assignments, as the API takes them.
pub fn values(pairs: &[(&str, DataType)]) -> HashMap<String, DataType> {
    pairs
        .iter()
        .map(|(column, value)| (column.to_string(), value.clone()))
        .collect()
}

/// The INTEGER values of `column`, in row order.
pub fn integers(db: &FerrousDB, table: &str, column: &str) -> Vec<i64> {
    db.tables[table]
        .rows
        .iter()
        .map(|row| match db.tables[table].value(row, column) {
            Some(DataType::Integer(value)) => *value,
            other => panic!("{:?} is not an integer", other),
        })
        .collect()
}

pub fn run_all(db: &mut FerrousDB, statements: &[&str]) {
    for sql in statements {
        db.execute_sql(sql)
            .unwrap_or_else(|err| panic!("{}: {}", sql, err));
    }
}

/// Variable that tells a child process what to do.
const JOB: &str = "FERROUS_TEST_JOB";

/// How long a child may take before it counts as hung. Nothing here takes
/// more than a few seconds; the rest is room for a busy machine.
const CHILD_TIME_LIMIT: Duration = Duration::from_secs(60);

/// The job of this process, if [`child`] started it.
pub fn child_job() -> Option<String> {
    env::var(JOB).ok()
}

/// A command that runs the test `entry` of this same test binary, with `job`
/// as its work. `shell_setup` is run by a shell before it, to set limits.
///
/// Work that can take down the whole process, such as overflowing the stack,
/// is only observable from outside.
pub fn child(entry: &str, job: &str, shell_setup: Option<&str>) -> Command {
    let program = env::current_exe().unwrap();
    let mut command = match shell_setup {
        Some(setup) => {
            let mut shell = Command::new("/bin/sh");
            shell
                .arg("-c")
                .arg(format!("{} && exec \"$0\" \"$@\"", setup))
                .arg(program);
            shell
        }
        None => Command::new(program),
    };
    command
        .args([entry, "--exact", "--nocapture", "--test-threads=1"])
        .env(JOB, job)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

/// Sends one line to the parent. It is written in one go, so a parent never
/// sees half of it even if this process is killed.
pub fn say(line: &str) {
    let mut stderr = io::stderr();
    stderr.write_all(format!("@{}\n", line).as_bytes()).unwrap();
    stderr.flush().unwrap();
}

/// What became of a child process.
pub struct Outcome {
    /// `None` if it had to be stopped for taking too long.
    pub status: Option<ExitStatus>,
    /// The lines it sent with [`say`].
    pub said: Vec<String>,
    /// Everything else it wrote to its standard error.
    pub noise: String,
}

impl Outcome {
    /// Whether the job ran to its end. A child that started no job at all
    /// also exits with success, hence the line.
    pub fn finished(&self) -> bool {
        self.status.is_some_and(|status| status.success())
            && self.said.last().is_some_and(|line| line == "done")
    }

    pub fn describe(&self) -> String {
        let status = match self.status {
            Some(status) => status.to_string(),
            None => "stopped for taking too long".to_string(),
        };
        let tail = self.said.len().saturating_sub(3);
        format!(
            "{}; it last said {:?}; stderr: {}",
            status,
            &self.said[tail..],
            self.noise.chars().take(2000).collect::<String>()
        )
    }
}

/// Reads what `child` says in a thread, so it never blocks on a full pipe.
pub fn listen(child: &mut Child) -> mpsc::Receiver<String> {
    let stderr = BufReader::new(child.stderr.take().unwrap());
    let (sender, lines) = mpsc::channel();
    thread::spawn(move || {
        for line in stderr.split(b'\n') {
            let Ok(line) = line else { break };
            if sender
                .send(String::from_utf8_lossy(&line).into_owned())
                .is_err()
            {
                break;
            }
        }
    });
    lines
}

/// Runs `command` to its end, or until it has clearly hung.
pub fn run(mut command: Command) -> Outcome {
    let mut child = command.spawn().unwrap();
    let lines = listen(&mut child);
    let deadline = Instant::now() + CHILD_TIME_LIMIT;

    let mut said = Vec::new();
    let mut noise = String::new();
    let mut timed_out = false;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match lines.recv_timeout(left) {
            Ok(line) => match line.strip_prefix('@') {
                Some(line) => said.push(line.to_string()),
                None => {
                    noise.push_str(&line);
                    noise.push('\n');
                }
            },
            // The child closed its standard error: it is ending.
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                timed_out = true;
                let _ = child.kill();
                break;
            }
        }
    }
    let status = child.wait().unwrap();
    Outcome {
        status: (!timed_out).then_some(status),
        said,
        noise,
    }
}
