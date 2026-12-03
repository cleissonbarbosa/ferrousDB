//! End-to-end checks of the `ferrousdb` binary. Each test runs it in a directory
//! of its own, so no test touches another's `data.ferrous`.

use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::{Duration, Instant},
};

/// A directory of its own for one test, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ferrous_db-repl-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Session {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

/// Runs the REPL in `dir`, types `input` into it and then closes its input.
fn run_repl(dir: &Path, input: &str) -> Session {
    let stdout_path = dir.join("stdout.txt");
    let stderr_path = dir.join("stderr.txt");
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(File::create(&stdout_path).unwrap())
        .stderr(File::create(&stderr_path).unwrap())
        .spawn()
        .unwrap();
    // The REPL may already have exited (for example on a damaged file), so a
    // failed write here is not an error of the test.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());

    // A REPL that ignored the end of its input would loop forever, so the
    // wait is bounded.
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the repl did not exit after its input ended");
        }
        thread::sleep(Duration::from_millis(10));
    };

    Session {
        status,
        stdout: fs::read_to_string(stdout_path).unwrap(),
        stderr: fs::read_to_string(stderr_path).unwrap(),
    }
}

#[test]
fn exits_when_the_input_ends_without_an_exit_command() {
    let dir = TempDir::new();

    let session = run_repl(dir.path(), "CREATE TABLE users (name TEXT)\n\n");

    assert!(session.status.success(), "stderr: {}", session.stderr);
    assert!(!session.stdout.contains("Error"), "{}", session.stdout);
}

#[test]
fn a_later_session_keeps_the_data_of_earlier_ones() {
    let dir = TempDir::new();
    run_repl(
        dir.path(),
        "CREATE TABLE users (name TEXT, age INTEGER)\n\
         INSERT INTO users (name, age) VALUES ('Alice', 30)\n\
         exit\n",
    );
    // This session writes without ever reading.
    run_repl(
        dir.path(),
        "CREATE TABLE logs (msg TEXT)\n\
         INSERT INTO users (name, age) VALUES ('Bob', 25)\n\
         exit\n",
    );

    let session = run_repl(
        dir.path(),
        "SELECT * FROM users\nSELECT * FROM logs\nexit\n",
    );

    assert!(session.status.success(), "stderr: {}", session.stderr);
    let out = &session.stdout;
    assert!(out.contains("Alice |  30\n"), "{out}");
    assert!(out.contains("Bob   |  25\n"), "{out}");
    assert!(out.contains("msg\n---\n(0 rows)\n"), "{out}");
}

#[test]
fn rejected_statements_are_reported_and_change_nothing() {
    let dir = TempDir::new();

    let session = run_repl(
        dir.path(),
        "SELEC * FROM users\n\
         CREATE TABLE users (name TEXT, age INT)\n\
         CREATE TABLE users (name TEXT)\n\
         INSERT INTO users (name, age) VALUES (30, 'Alice')\n\
         INSERT INTO users (name, age) VALUES ('Alice', 30)\n\
         UPDATE users SET age = 99 WHERE name SIMILAR TO 'A%'\n\
         UPDATE users SET age = 99 WHERE idade > 10\n\
         DELETE FROM users WHERE name = 'Zed'\n\
         SELECT * FROM users LIMIT 0\n\
         SELECT * FROM users\n",
    );

    assert!(session.status.success(), "stderr: {}", session.stderr);
    assert!(!session.stderr.contains("panicked"), "{}", session.stderr);
    let out = &session.stdout;
    assert!(out.contains("Error: Parse error"), "{out}");
    assert!(out.contains("Error: Table 'users' already exists"), "{out}");
    assert!(out.contains("Error: Type mismatch for column"), "{out}");
    assert!(
        out.contains("Error: Parse error: Unsupported condition"),
        "{out}"
    );
    assert!(out.contains("Error: Column 'idade' not found"), "{out}");
    assert!(out.contains("0 row(s) deleted from table 'users'"), "{out}");
    // `LIMIT 0` returns the columns and no rows.
    assert!(out.contains("name | age\n-----+----\n(0 rows)\n"), "{out}");
    // The one row that was inserted is still there, unchanged.
    assert!(
        out.contains("name  | age\n------+----\nAlice |  30\n(1 row)\n"),
        "{out}"
    );
}

#[test]
fn where_decides_what_select_update_and_delete_touch() {
    let dir = TempDir::new();

    let session = run_repl(
        dir.path(),
        "CREATE TABLE users (name TEXT, age INT)\n\
         INSERT INTO users (name, age) VALUES ('Alice', 30)\n\
         INSERT INTO users (name, age) VALUES ('Bob', 25)\n\
         INSERT INTO users (name, age) VALUES ('Carol', 41)\n\
         UPDATE users SET age = 26 WHERE age < 30 AND name != 'Alice'\n\
         DELETE FROM users WHERE age > 40 OR name = 'Nobody'\n\
         SELECT * FROM users WHERE NOT (age = 30)\n",
    );

    assert!(session.status.success(), "stderr: {}", session.stderr);
    let out = &session.stdout;
    assert!(out.contains("1 row(s) updated in table 'users'"), "{out}");
    assert!(out.contains("1 row(s) deleted from table 'users'"), "{out}");
    // Carol was deleted and Alice is 30, so only Bob is listed.
    assert!(
        out.contains("name | age\n-----+----\nBob  |  26\n(1 row)\n"),
        "{out}"
    );
}

#[test]
fn a_damaged_database_file_is_an_error_and_is_left_alone() {
    let dir = TempDir::new();
    let db_file = dir.path().join("data.ferrous");
    fs::write(&db_file, [1u8, 0, 0]).unwrap();

    let session = run_repl(dir.path(), "CREATE TABLE users (name TEXT)\nexit\n");

    assert_eq!(session.status.code(), Some(1));
    assert!(
        session.stderr.contains("is not a valid FerrousDB file"),
        "{}",
        session.stderr
    );
    assert!(!session.stderr.contains("panicked"), "{}", session.stderr);
    assert_eq!(fs::read(&db_file).unwrap(), [1u8, 0, 0]);
}
