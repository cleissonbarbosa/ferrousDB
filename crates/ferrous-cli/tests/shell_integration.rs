//! Shell integration tests: schema round-trips, crash atomicity via SIGKILL,
//! and multi-process WAL concurrency using the real `ferrousdb` binary.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
    time::Duration,
};

use ferrous_db::{DataType, Database};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ferrous_cli-integ-test-{}-{}",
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

    fn db_file(&self) -> PathBuf {
        self.0.join("data.ferrous")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_cli(dir: &TempDir, file: &str, commands: &[&str]) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ferrousdb"));
    command.current_dir(dir.path()).arg(file);
    for one in commands {
        command.args(["-c", one]);
    }
    let output = command.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    String::from_utf8(output.stdout).unwrap()
}

fn shell_pipe(dir: &TempDir, arguments: &[&str], input: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .current_dir(dir.path())
        .arg("data.ferrous")
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    String::from_utf8(output.stdout).unwrap()
}

struct Repl {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Repl {
    fn start(dir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Repl {
            input: child.stdin.take().unwrap(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    fn send(&mut self, statement: &str) {
        writeln!(self.input, "{statement};").unwrap();
        self.input.flush().unwrap();
    }

    fn say(&mut self, statement: &str) -> String {
        self.send(statement);
        let mut answer = String::new();
        self.output.read_line(&mut answer).unwrap();
        answer
    }

    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Repl {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn generated_column_shell_schema_roundtrip() {
    const LEVEL: &str =
        "CASE WHEN risk_score >= 90 THEN 'critical' WHEN risk_score >= 70 THEN 'high' \
         WHEN risk_score >= 40 THEN 'medium' ELSE 'low' END";
    let risk = format!(
        "CREATE TABLE r (risk_score INTEGER NOT NULL, \
         risk_level TEXT GENERATED ALWAYS AS ({LEVEL}) STORED)"
    );
    let dir = TempDir::new();
    let shown = run_cli(
        &dir,
        "a.ferrous",
        &[
            &risk,
            "INSERT INTO r (risk_score) VALUES (95), (70), (40), (0)",
            "SELECT risk_score, risk_level FROM r",
        ],
    );
    let mut rest = shown.as_str();
    for word in ["95", "critical", "70", "high", "40", "medium", "0", "low"] {
        let at = rest.find(word).unwrap_or_else(|| panic!("{word}: {shown}"));
        rest = &rest[at + word.len()..];
    }
    let schema = run_cli(&dir, "a.ferrous", &[".schema"]);
    assert!(
        schema.contains(&format!("GENERATED ALWAYS AS ({LEVEL}) STORED")),
        "{schema}"
    );
    run_cli(&dir, "b.ferrous", &[&schema]);
    assert_eq!(run_cli(&dir, "b.ferrous", &[".schema"]), schema);
}

#[test]
fn what_schema_writes_of_is_isnull_and_notnull_reads_back() {
    const SCRIPT: &str = "\
        CREATE TABLE t (a INT, b TEXT, \
          CHECK (a IS NOT 1 AND b ISNULL OR b NOTNULL AND a IS 2), \
          CHECK (a IS NOT DISTINCT FROM 3 OR a IS DISTINCT FROM 4));\n\
        CREATE TABLE log (a INT);\n\
        CREATE VIEW v AS SELECT a IS NOT 2 AS x, a ISNULL AS y, b NOTNULL AS z FROM t \
          WHERE a IS NOT NULL;\n\
        CREATE TRIGGER g AFTER INSERT ON t BEGIN INSERT INTO log VALUES (NEW.a); \
          UPDATE log SET a = 0 WHERE a IS NOT NEW.a AND a NOTNULL; END;\n";
    let dir = TempDir::new();
    shell_pipe(&dir, &["-c", SCRIPT], "");
    let schema = shell_pipe(&dir, &["-c", ".schema"], "");
    for words in [
        "a IS NOT 1 AND b IS NULL OR b IS NOT NULL AND a IS 2",
        "a IS NOT DISTINCT FROM 3 OR a IS DISTINCT FROM 4",
        "(a IS NOT 2) AS x, (a IS NULL) AS y",
        "WHERE a IS NOT NEW.a AND a NOTNULL",
    ] {
        assert!(schema.contains(words), "{words}: {schema}");
    }
    let other = TempDir::new();
    shell_pipe(&other, &[], &schema);
    assert_eq!(shell_pipe(&other, &["-c", ".schema"], ""), schema);
    let insert = "INSERT INTO t VALUES (2, 'x'); SELECT * FROM log; SELECT * FROM v";
    assert_eq!(
        shell_pipe(&other, &["-c", insert], ""),
        shell_pipe(&dir, &["-c", insert], "")
    );
}

#[test]
fn a_killed_process_leaves_the_file_as_it_was_before_begin() {
    let dir = TempDir::new();
    let mut repl = Repl::start(dir.path());
    for (statement, answer) in [
        ("CREATE TABLE t (a INT)", "created"),
        ("INSERT INTO t VALUES (1)", "inserted"),
        ("BEGIN", "started"),
        ("INSERT INTO t VALUES (2)", "inserted"),
        ("COMMIT", "committed"),
        ("BEGIN", "started"),
        ("INSERT INTO t VALUES (3)", "inserted"),
        ("DELETE FROM t WHERE a = 1", "1 row(s) deleted"),
        ("CREATE TABLE u (a INT)", "created"),
    ] {
        let said = repl.say(statement);
        assert!(said.contains(answer), "{statement}: {said}");
    }
    repl.kill();

    let db = Database::open(dir.db_file()).unwrap();
    let mut conn = db.connect();
    let res = conn.query("SELECT a FROM t ORDER BY a").unwrap();
    let vals: Vec<i64> = res
        .rows
        .iter()
        .map(|r| match r[0] {
            Some(DataType::Integer(n)) => n,
            ref other => panic!("unexpected value: {other:?}"),
        })
        .collect();
    assert_eq!(vals, [1, 2]);
    assert!(conn.table_schema("u").unwrap().is_none());
    conn.execute("BEGIN").unwrap();
    conn.execute("INSERT INTO t VALUES (4)").unwrap();
    conn.execute("COMMIT").unwrap();
    assert_eq!(conn.table_row_count("t").unwrap(), 3);
}

#[test]
fn a_commit_interrupted_at_any_moment_is_whole_or_absent() {
    const ROWS: usize = 2000;
    let values: Vec<String> = (0..ROWS).map(|n| format!("({n}, 'row {n}')")).collect();
    let insert = format!("INSERT INTO t VALUES {}", values.join(", "));
    for moment in 0..8u64 {
        let dir = TempDir::new();
        let mut repl = Repl::start(dir.path());
        repl.say("CREATE TABLE t (a INT, b TEXT)");
        repl.say("INSERT INTO t VALUES (-1, 'before')");
        repl.say("BEGIN");
        let said = repl.say(&insert);
        assert!(said.contains("2000 row(s) inserted"), "{said}");
        repl.send("COMMIT");
        thread::sleep(Duration::from_micros(moment * moment * 500));
        repl.kill();

        let db = Database::open(dir.db_file()).unwrap();
        let mut conn = db.connect();
        let count = conn.table_row_count("t").unwrap() as usize;
        assert!(count == 1 || count == ROWS + 1, "{count} rows");
        conn.execute("INSERT INTO t VALUES (-2, 'after')").unwrap();
        assert_eq!(conn.table_row_count("t").unwrap() as usize, count + 1);
        assert!(conn.check_physical_integrity().is_ok());
    }
}

#[test]
fn two_cli_processes_coexist_with_wal_snapshot_isolation() {
    let dir = TempDir::new();
    let mut reader = Repl::start(dir.path());
    assert!(reader
        .say("CREATE TABLE t (n INT PRIMARY KEY)")
        .contains("created"));
    assert!(reader.say("INSERT INTO t VALUES (1)").contains("inserted"));

    // A second CLI process opens the exact same database while `reader` is open
    // and commits additional rows via WAL.
    let out = run_cli(
        &dir,
        "data.ferrous",
        &[
            "INSERT INTO t VALUES (2)",
            "INSERT INTO t VALUES (3)",
            "SELECT COUNT(*) FROM t",
        ],
    );
    assert!(out.contains('3'), "{out}");

    // The first session stays alive and sees the newly committed rows.
    let again = run_cli(&dir, "data.ferrous", &["SELECT SUM(n) FROM t"]);
    assert!(again.contains('6'), "{again}");
    reader.kill();
}

#[test]
fn cli_refuses_corrupt_and_legacy_v1_files_cleanly() {
    let dir = TempDir::new();
    // Corrupt single byte
    fs::write(dir.db_file(), [1u8]).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .current_dir(dir.path())
        .arg("data.ferrous")
        .args(["-c", "SELECT 1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(!stderr.is_empty());

    // Legacy v1 header
    let mut v1 = vec![0u8; 64];
    v1[0..8].copy_from_slice(b"\x89FeDB\r\n\x1a");
    v1[8..12].copy_from_slice(&1u32.to_le_bytes());
    fs::write(dir.db_file(), &v1).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .current_dir(dir.path())
        .arg("data.ferrous")
        .args(["-c", "SELECT 1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(stderr.contains("version"), "{stderr}");
}
