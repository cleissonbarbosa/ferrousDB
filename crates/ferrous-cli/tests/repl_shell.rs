//! End-to-end checks of the `ferrousdb` binary as a shell: its arguments,
//! statements over several lines, commands, and input it cannot make sense of.
//!
//! What a session changed is checked in the database file. How the rows of a
//! `SELECT` are printed belongs to the library, so only the values are looked
//! for in the output.

use std::{
    ffi::OsStr,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

use ferrous_db::Database;

/// A directory of its own for one test, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ferrous_db-repl-shell-test-{}-{}",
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

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// The values of `column` in the rows of `table`, in order.
    fn column(&self, table: &str, column: &str) -> Vec<String> {
        let conn = Database::open(self.file("data.ferrous")).unwrap().connect();
        let rs = conn
            .query(&format!("SELECT \"{column}\" FROM \"{table}\""))
            .expect("the table exists");
        rs.rows
            .into_iter()
            .map(|row| row[0].as_ref().map_or_else(String::new, |v| v.get_value()))
            .collect()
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

impl Session {
    #[track_caller]
    fn assert_ok(&self) {
        assert!(self.status.success(), "{:?} {}", self.status, self.stderr);
        assert_eq!(self.stderr, "");
    }

    #[track_caller]
    fn assert_contains(&self, text: &str) {
        assert!(self.stdout.contains(text), "{:?} in {}", text, self.stdout);
    }

    #[track_caller]
    fn assert_lacks(&self, text: &str) {
        assert!(!self.stdout.contains(text), "{:?} in {}", text, self.stdout);
    }

    /// How many errors were reported.
    fn errors(&self) -> usize {
        self.stdout.matches("Error: ").count()
    }
}

/// Runs the REPL in `dir` with `args`, types `input` into it and then closes
/// its input.
fn run_with(dir: &Path, args: &[&str], input: impl AsRef<[u8]>) -> Session {
    let stdout_path = dir.join("stdout.txt");
    let stderr_path = dir.join("stderr.txt");
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(File::create(&stdout_path).unwrap())
        .stderr(File::create(&stderr_path).unwrap())
        .spawn()
        .unwrap();
    // The REPL may exit before reading everything, so a failed write here is
    // not an error of the test.
    let _ = child.stdin.take().unwrap().write_all(input.as_ref());
    let status = wait(child);

    Session {
        status,
        stdout: fs::read_to_string(stdout_path).unwrap(),
        stderr: fs::read_to_string(stderr_path).unwrap(),
    }
}

fn run(dir: &TempDir, input: impl AsRef<[u8]>) -> Session {
    run_with(dir.path(), &[], input)
}

/// Waits for the end of `child`, but not forever.
fn wait(mut child: Child) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the repl did not exit after its input ended");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// A directory with a table `t (a INTEGER, b TEXT)` holding the rows 1 to 3.
fn dir_with_rows() -> TempDir {
    static DATABASE: OnceLock<Vec<u8>> = OnceLock::new();
    let bytes = DATABASE.get_or_init(|| {
        let dir = TempDir::new();
        let file = dir.file("data.ferrous");
        let db = Database::open(&file).unwrap();
        let mut conn = db.connect();
        for sql in [
            "CREATE TABLE t (a INTEGER, b TEXT)",
            "INSERT INTO t (a, b) VALUES (1, 'one')",
            "INSERT INTO t (a, b) VALUES (2, 'two')",
            "INSERT INTO t (a, b) VALUES (3, 'three')",
        ] {
            conn.execute_sql(sql).unwrap();
        }
        drop(conn);
        db.to_bytes().unwrap()
    });
    let dir = TempDir::new();
    fs::write(dir.file("data.ferrous"), bytes).unwrap();
    dir
}

// Arguments

#[test]
fn help_and_version_are_printed_without_opening_a_database() {
    for option in ["--help", "-h"] {
        let dir = TempDir::new();
        let session = run_with(dir.path(), &[option], "");
        session.assert_ok();
        session.assert_contains("Usage: ferrousdb");
        session.assert_contains("--command");
    }
    for option in ["--version", "-V"] {
        let dir = TempDir::new();
        fs::write(dir.file("data.ferrous"), "damaged").unwrap();
        let session = run_with(dir.path(), &[option], "");
        session.assert_ok();
        session.assert_contains(env!("CARGO_PKG_VERSION"));
    }
}

#[test]
fn arguments_that_make_no_sense_are_refused_with_status_2() {
    for (args, reason) in [
        (&["--bogus"][..], "unknown argument '--bogus'"),
        (&["-x"], "unknown argument '-x'"),
        (&["-"], "unknown argument '-'"),
        (
            &["a.ferrous", "b.ferrous"],
            "unexpected argument 'b.ferrous'",
        ),
        (&["--command"], "'--command' needs the SQL to run"),
        (&["-c"], "'-c' needs the SQL to run"),
        (&[""], "the database path is empty"),
    ] {
        let dir = TempDir::new();
        let session = run_with(dir.path(), args, "CREATE TABLE t (a TEXT)\n");
        assert_eq!(session.status.code(), Some(2), "{:?}", args);
        assert!(session.stderr.contains(reason), "{}", session.stderr);
        assert_eq!(session.stdout, "", "{:?}", args);
        assert!(!dir.file("data.ferrous").exists(), "{:?}", args);
        assert!(!dir.file("a.ferrous").exists(), "{:?}", args);
    }
}

#[test]
fn the_database_can_be_named() {
    let dir = TempDir::new();

    let session = run_with(dir.path(), &["mine.db"], "CREATE TABLE t (a TEXT)\n");
    session.assert_ok();
    assert!(dir.file("mine.db").exists());
    assert!(!dir.file("data.ferrous").exists());

    // After `--`, a name may look like an option.
    let session = run_with(dir.path(), &["--", "--odd"], "CREATE TABLE t (a TEXT)\n");
    session.assert_ok();
    assert!(dir.file("--odd").exists());

    let session = run_with(dir.path(), &["mine.db"], ".tables\n");
    session.assert_ok();
    assert_eq!(session.stdout, "t\n");
}

#[test]
fn a_database_that_cannot_be_kept_is_an_error_from_the_start() {
    let dir = TempDir::new();

    let session = run_with(
        dir.path(),
        &["missing/mine.db"],
        "CREATE TABLE t (a TEXT)\n",
    );

    assert_eq!(session.status.code(), Some(1));
    assert!(
        session.stderr.contains("'missing' is not a directory"),
        "{}",
        session.stderr
    );
    assert_eq!(session.stdout, "");
}

#[test]
fn command_runs_its_statements_and_not_the_input() {
    let dir = TempDir::new();

    let session = run_with(
        dir.path(),
        &[
            "-c",
            "CREATE TABLE t (a TEXT);\nINSERT INTO t (a)\n\nVALUES ('x;y')",
            "--command=INSERT INTO t (a) VALUES ('z')",
            "--command",
            ".tables",
        ],
        "INSERT INTO t (a) VALUES ('from the input')\n",
    );

    session.assert_ok();
    assert!(session.stdout.ends_with("t\n"), "{}", session.stdout);
    assert_eq!(dir.column("t", "a"), ["x;y", "z"]);
}

#[test]
fn command_stops_at_the_first_failure_with_status_1() {
    for args in [
        &["-c", "INSERT INTO t (a) VALUES (4); SELEC; DELETE FROM t"][..],
        &[
            "-c",
            "INSERT INTO t (a) VALUES (4); SELEC",
            "-c",
            "DELETE FROM t",
        ],
        &["-c", "INSERT INTO t (a) VALUES (4);\n.bogus\nDELETE FROM t"],
        &[
            "-c",
            "INSERT INTO t (a) VALUES (4);\n.read no.sql\nDELETE FROM t",
        ],
    ] {
        let dir = dir_with_rows();
        let session = run_with(dir.path(), args, "");
        assert_eq!(session.status.code(), Some(1), "{:?}", args);
        assert!(session.stderr.starts_with("Error: "), "{}", session.stderr);
        session.assert_lacks("Error");
        assert_eq!(dir.column("t", "a"), ["1", "2", "3", "4"], "{:?}", args);
    }
}

#[test]
fn a_line_break_in_a_command_does_not_cut_a_statement_short() {
    let dir = dir_with_rows();

    let session = run_with(
        dir.path(),
        &["-c", "DELETE FROM t WHERE a > 1\n\n  AND b = 'two'"],
        "",
    );

    session.assert_ok();
    assert_eq!(dir.column("t", "a"), ["1", "3"]);
}

// Statements

#[test]
fn piped_input_gets_no_prompt() {
    let dir = TempDir::new();

    let session = run(&dir, "CREATE TABLE t (a TEXT)\n\n.tables\n");

    session.assert_ok();
    assert_eq!(session.stdout, "Table 't' created successfully\nt\n");
}

#[test]
fn a_statement_may_span_lines() {
    let dir = TempDir::new();

    let session = run(
        &dir,
        "CREATE TABLE users\n\
         (\n\
           name TEXT,\n\
           age INTEGER\n\
         )\n\
         INSERT INTO users (name, age)\n\
         VALUES ('Alice', 30)\n\
         INSERT INTO users (name, age)\r\n\
         VALUES (\r\n\
           'Bob',\r\n\
           25\r\n\
         );\r\n\
         SELECT *\n\
         FROM users\n\
         WHERE age > 26\n\
         ORDER BY name;\n",
    );

    session.assert_ok();
    assert_eq!(session.errors(), 0, "{}", session.stdout);
    assert_eq!(dir.column("users", "name"), ["Alice", "Bob"]);
    // The WHERE on the third line is part of the SELECT.
    session.assert_contains("Alice");
    session.assert_lacks("Bob");
}

#[test]
fn a_select_waits_for_its_from_unless_it_needs_none() {
    for (input, shown) in [
        (
            "SELECT 1 + 1\nSELECT 'x' || 'y'\n",
            &["2\n(1 row)", "xy\n(1 row)"][..],
        ),
        ("SELECT a\nFROM t\nWHERE a > 2\n", &["3\n(1 row)"]),
        ("SELECT COUNT(*)\nFROM t\n", &["3\n(1 row)"]),
        // One with an aggregate needs none either, but may have one.
        ("SELECT COUNT(*);\n", &["1\n(1 row)"]),
        ("SELECT MAX(4)\nSELECT 2\n", &["4\n(1 row)", "2\n(1 row)"]),
        ("SELECT a + 1,\n'x'\nFROM t LIMIT 1\n", &["2 | x\n(1 row)"]),
        ("SELECT *\nFROM t LIMIT 1;\n", &["(1 row)"]),
        (
            "SELECT 1\nUPDATE t SET a = a + 1\nSELECT a FROM t LIMIT 1\n",
            &["2\n(1 row)"],
        ),
    ] {
        let dir = dir_with_rows();
        let session = run(&dir, input);
        session.assert_ok();
        assert_eq!(session.errors(), 0, "{input}: {}", session.stdout);
        for shown in shown {
            session.assert_contains(shown);
        }
    }
    let dir = dir_with_rows();
    let session = run(&dir, "SELECT a;\nSELECT COUNT(a);\n");
    assert_eq!(session.errors(), 2, "{}", session.stdout);
    session.assert_contains("No FROM clause in SELECT statement");
}

#[test]
fn a_blank_line_ends_an_unfinished_statement() {
    for unfinished in ["SELECT *", "INSERT INTO t (a,", "CREATE TABLE", "SELECT (1"] {
        let dir = dir_with_rows();
        let session = run(
            &dir,
            format!("{unfinished}\n   \nINSERT INTO t (a) VALUES (4)\n"),
        );
        session.assert_ok();
        assert_eq!(session.errors(), 1, "{}", session.stdout);
        assert_eq!(dir.column("t", "a"), ["1", "2", "3", "4"], "{unfinished}");
    }
}

/// A list of columns is often written in groups.
#[test]
fn a_blank_line_inside_brackets_ends_nothing() {
    let dir = TempDir::new();
    let session = run(
        &dir,
        "CREATE TABLE t (\n    -- the key\n    a TEXT PRIMARY KEY,\n\n    start TEXT,\n\n   \n    \
         \"end\" TEXT\n\n) STRICT;\nINSERT INTO t VALUES (\n\n'1', 'x',\n\n'y');\n",
    );
    session.assert_ok();
    assert_eq!(session.errors(), 0, "{}", session.stdout);
    assert_eq!(dir.column("t", "start"), ["x"]);
    assert_eq!(dir.column("t", "end"), ["y"]);

    // What follows a list that was left open is still run.
    for next in [
        "INSERT INTO t (a) VALUES ('2')",
        ".tables\nINSERT INTO t (a) VALUES ('2');",
        "  insert into t (a)\nvalues ('2');",
    ] {
        let dir = TempDir::new();
        let session = run(
            &dir,
            format!("CREATE TABLE t (a TEXT);\nCREATE TABLE u (\n  a INT,\n\n{next}\n"),
        );
        session.assert_ok();
        assert_eq!(session.errors(), 1, "{next}: {}", session.stdout);
        assert_eq!(dir.column("t", "a"), ["2"], "{next}");
    }
}

#[test]
fn an_index_waits_for_its_where() {
    let dir = dir_with_rows();
    let session = run(
        &dir,
        "CREATE INDEX first ON t (a)\n.indexes\nCREATE INDEX second ON t (a)\nWHERE a > 1;\n.indexes\n",
    );
    session.assert_contains("first on t (a)");
    // Never as an index of all the rows.
    assert!(
        !session.stdout.contains("second on t (a)\n"),
        "{}",
        session.stdout
    );
}

#[test]
fn foreign_keys_are_on_and_stay_on() {
    let dir = TempDir::new();
    let session = run(
        &dir,
        "PRAGMA foreign_keys = ON\nPRAGMA foreign_keys;\nPRAGMA foreign_keys = OFF;\n\
         CREATE TABLE t (a INT)\npragma FOREIGN_KEYS(1);\n",
    );
    session.assert_ok();
    assert_eq!(session.errors(), 1, "{}", session.stdout);
    session.assert_contains("Foreign keys are always enforced");
    session.assert_contains("foreign_keys = OFF, as foreign keys are always enforced, is not");
    session.assert_contains("foreign_keys\n------------\n           1\n(1 row)");
}

#[test]
fn what_is_left_at_the_end_of_the_input_is_run() {
    for (rest, errors, rows) in [
        ("INSERT INTO t (a) VALUES (4)", 0, 4),
        ("INSERT INTO t (a)\nVALUES (4)", 0, 4),
        ("DELETE FROM t", 0, 0),
        ("INSERT INTO t (a)", 1, 3),
        ("INSERT INTO t (a) VALUES (4", 1, 3),
        ("INSERT INTO t (b) VALUES ('open", 1, 3),
        ("DELETE FROM t /* open", 1, 3),
        ("DELETE FROM t WHERE", 1, 3),
    ] {
        let dir = dir_with_rows();
        let session = run(&dir, rest);
        session.assert_ok();
        assert_eq!(session.errors(), errors, "{rest}: {}", session.stdout);
        assert_eq!(dir.column("t", "a").len(), rows, "{rest}");
    }
}

#[test]
fn several_statements_on_a_line_run_in_order() {
    let dir = TempDir::new();

    let session = run(
        &dir,
        "CREATE TABLE t (a TEXT); INSERT INTO t (a) VALUES ('1');; \
         SELEC; INSERT INTO t (a) VALUES ('2') ; INSERT INTO t (a) VALUES ('3')\n\
         INSERT INTO t (a) VALUES ('4'); INSERT INTO t (a)\n\
         VALUES ('5'); exit\n\
         INSERT INTO t (a) VALUES ('after exit')\n",
    );

    session.assert_ok();
    assert_eq!(session.errors(), 1, "{}", session.stdout);
    assert_eq!(dir.column("t", "a"), ["1", "2", "3", "4", "5"]);
}

#[test]
fn quoted_text_is_never_read_as_sql() {
    let texts = [
        "a;b",
        "a -- b",
        "it''s; DELETE FROM t;",
        "/* c",
        "\"; DELETE FROM t; \"",
        // Over several lines, some of them blank or looking like something
        // else to run.
        "first\n\nDELETE FROM t\n\n.quit\nexit\n;\nlast",
        "kept as\r\nit is\r\n \n\ttyped ",
    ];
    let dir = dir_with_rows();

    for text in texts {
        let session = run(
            &dir,
            format!("INSERT INTO t (a, b) VALUES (4, '{text}'); INSERT INTO t (a) VALUES (5)\n"),
        );
        session.assert_ok();
        assert_eq!(session.errors(), 0, "{text}: {}", session.stdout);
    }

    let stored = dir.column("t", "b");
    let expected: Vec<String> = texts
        .iter()
        .flat_map(|text| [text.replace("''", "'"), String::new()])
        .collect();
    assert_eq!(stored[3..], expected);
}

/// Nothing inside a trigger is run by itself, and its end ends no transaction.
#[test]
fn a_trigger_is_taken_whole() {
    let created = "Trigger 'g' created";
    for (trigger, told) in [
        (
            "CREATE TRIGGER g AFTER UPDATE ON t BEGIN UPDATE t SET a = 9; END;",
            created,
        ),
        (
            "CREATE TRIGGER IF NOT EXISTS g\nAFTER UPDATE ON t\nFOR EACH ROW\nWHEN NEW.a = OLD.a\n\
             BEGIN\n    UPDATE t\n    SET\n        a = 9,\n        b = 'x'\n\n    WHERE a = NEW.a;\nEND;",
            created,
        ),
        (
            "CREATE TRIGGER g AFTER\nUPDATE ON t\nBEGIN\n\nINSERT INTO t (a) VALUES (9);\n\n\
             UPDATE t SET b = CASE WHEN NEW.a > 1 THEN 'END;'\nELSE 'x' END;\nEND\n;",
            created,
        ),
        // What is inside looks like something else to run.
        (
            "CREATE TRIGGER g AFTER\nUPDATE ON t\nBEGIN\n\nUPDATE t SET a = 9;\n\n.tables\nexit\n\
             INSERT INTO t (a) VALUES (9);\nEND;",
            ". in a trigger is not supported",
        ),
        (
            "CREATE TRIGGER g AFTER INSERT ON t\nBEGIN\nSELECT CASE WHEN a > 1 THEN 'END;'\nELSE 'x'\n\
             END;\nUPDATE t SET a = 9;\nEND\n;",
            "SELECT in a trigger is not supported",
        ),
        (
            "CREATE TRIGGER g BEFORE INSERT ON t\nBEGIN\nUPDATE t SET a = 9;\nEND\n;",
            "A BEFORE trigger is not supported",
        ),
        (
            "create temp trigger g\ninsert on t begin update t set a = 9; end;",
            "temp in CREATE TRIGGER is not supported",
        ),
    ] {
        let errors = usize::from(told != created);
        let after = "INSERT INTO t (a) VALUES (4)";
        let text = format!("{trigger}\n{after};\n");
        let in_transaction = format!("BEGIN;\n{trigger}\nROLLBACK;\n{after};\n");
        for input in [text.as_str(), ".read script.sql\n", &in_transaction] {
            let dir = dir_with_rows();
            fs::write(dir.file("script.sql"), &text).unwrap();
            let session = run(&dir, input);
            session.assert_ok();
            assert_eq!(session.errors(), errors, "{input}: {}", session.stdout);
            session.assert_contains(told);
            session.assert_lacks("Transaction committed");
            assert_eq!(dir.column("t", "a"), ["1", "2", "3", "4"], "{input}");
        }
        // Nothing goes on after the first error.
        let dir = dir_with_rows();
        let session = run_with(dir.path(), &["-c", &text], "");
        assert_eq!(session.status.code(), Some(errors as i32));
        let rows = ["1", "2", "3", "4"];
        assert_eq!(dir.column("t", "a"), rows[..4 - errors], "{trigger}");
    }
}

#[test]
fn a_trigger_that_is_not_ended_runs_nothing() {
    for rest in [
        "CREATE TRIGGER g AFTER UPDATE ON t BEGIN DELETE FROM t;",
        "CREATE TRIGGER g AFTER UPDATE ON t\nBEGIN\nDELETE FROM t;\n\nDELETE FROM t\nEN",
        "CREATE TRIGGER g AFTER UPDATE ON t\nBEGIN\nDELETE FROM t;\n\nUPDATE t SET a = 1;\n",
        "CREATE TRIGGER g AFTER",
    ] {
        let dir = dir_with_rows();
        let session = run(&dir, rest);
        session.assert_ok();
        assert_eq!(session.errors(), 1, "{rest}: {}", session.stdout);
        session.assert_contains("found: ");
        assert_eq!(dir.column("t", "a"), ["1", "2", "3"], "{rest}");
    }
}

#[test]
fn what_is_no_trigger_ends_where_it_did() {
    let dir = dir_with_rows();
    let session = run(
        &dir,
        "BEGIN\nINSERT INTO t (a) VALUES (4)\nEND\nDROP TRIGGER g\n\
         CREATE TRIGGER g AFTER UPDATE ON t FOR EACH ROW EXECUTE FUNCTION f()\n\
         INSERT INTO t (a) VALUES (5)\n\
         CREATE TRIGGER g AFTER UPDATE ON t\nFOR EACH ROW EXECUTE FUNCTION f();\n\
         INSERT INTO t (a) VALUES (6)\nCREATE TRIGGER g\n\nINSERT INTO t (a) VALUES (7)\n\
         CREATE TRIGGER g AFTER\nINSERT INTO t (a) VALUES (8)\n",
    );
    session.assert_ok();
    session.assert_contains("Transaction committed");
    assert_eq!(session.errors(), 5, "{}", session.stdout);
    session.assert_contains("Trigger 'g' not found");
    assert_eq!(
        dir.column("t", "a"),
        ["1", "2", "3", "4", "5", "6", "7", "8"]
    );
}

#[test]
fn comments_are_skipped() {
    let dir = dir_with_rows();

    let session = run(
        &dir,
        "-- a comment; DELETE FROM t\n\
         /* another; DELETE FROM t;\n\
         \n\
         it's */ INSERT INTO t (a) VALUES (4); -- it's\n\
         INSERT INTO t (a) -- not the end; really\n\
         VALUES (5);\n\
         -- the last\n",
    );

    session.assert_ok();
    assert_eq!(session.errors(), 0, "{}", session.stdout);
    assert_eq!(dir.column("t", "a"), ["1", "2", "3", "4", "5"]);
}

#[test]
fn an_update_or_delete_waits_for_the_rest_of_its_condition() {
    for (input, rows) in [
        ("DELETE FROM t\nWHERE a = 1;", &["2", "3"][..]),
        ("DELETE FROM t\n-- only one\n  WHERE a = 1\n\n", &["2", "3"]),
        ("UPDATE t\nSET a = 9\nWHERE a = 1;", &["9", "2", "3"]),
        ("UPDATE t SET a = 9\nWHERE a = 1\n", &["9", "2", "3"]),
        // A condition that goes on spares rows too.
        ("DELETE FROM t WHERE a > 1\n  AND a < 3;", &["1", "3"]),
        ("DELETE FROM t WHERE a > 1\nAND a < 3\n\n", &["1", "3"]),
        (
            "UPDATE t SET a = 9 WHERE a > 1\n  AND a < 3\n",
            &["1", "9", "3"],
        ),
        ("DELETE FROM t WHERE a = 1\n", &["2", "3"]),
        (
            "DELETE FROM t WHERE a = 1\nDELETE FROM t WHERE a = 2\n",
            &["3"],
        ),
        // A mistake is not taken for the end of the statement.
        ("DELETE FROM t\nWHER a = 1\n", &["1", "2", "3"]),
        // They do not need a WHERE, though.
        ("DELETE FROM t;\nWHERE a = 1", &[]),
        ("DELETE FROM t\n\n", &[]),
        ("DELETE FROM t\nexit\n", &[]),
        ("DELETE FROM t\n.tables\n", &[]),
        ("DELETE FROM t\nINSERT INTO t (a) VALUES (7)\n", &["7"]),
        ("UPDATE t SET a = 9\nSELECT * FROM t\n", &["9", "9", "9"]),
    ] {
        let dir = dir_with_rows();
        let session = run(&dir, input);
        session.assert_ok();
        assert_eq!(dir.column("t", "a"), rows, "{input}: {}", session.stdout);
    }
}

#[test]
fn an_unfinished_line_does_not_take_the_next_statement_with_it() {
    for unfinished in [
        "INSERT",
        "INSERT INTO",
        "INSERT INTO t",
        "INSERT INTO t (a)",
        "SELECT",
        "SELECT *",
        // The parser would take the next word for the name of a column, a
        // table or something else.
        "SELECT a",
        "SELECT 1, COUNT(b)",
        "SELECT LENGTH(b)",
        "SELECT b,",
        "SELECT * FROM",
        "SELECT * FROM t WHERE",
        "SELECT * FROM t WHERE a =",
        "SELECT * FROM t LIMIT",
        "DELETE FROM",
        "DELETE FROM t WHERE",
        "UPDATE",
        "UPDATE t",
        "UPDATE t SET a =",
        "CREATE",
        "CREATE TABLE",
        "CREATE VIEW v AS",
    ] {
        for (next, rows) in [
            ("INSERT INTO t (a) VALUES (4)", &["1", "2", "3", "4"][..]),
            ("UPDATE t SET a = 9 WHERE a = 1;", &["9", "2", "3"]),
            ("UPDATE t SET a = 9", &["9", "9", "9"]),
            ("DELETE FROM t WHERE a = 2", &["1", "3"]),
            ("DELETE FROM t;", &[]),
        ] {
            let dir = dir_with_rows();
            let session = run(&dir, format!("{unfinished}\n{next}\n"));
            session.assert_ok();
            assert_eq!(session.errors(), 1, "{unfinished}: {}", session.stdout);
            assert_eq!(dir.column("t", "a"), rows, "{unfinished} / {next}");
        }

        let dir = dir_with_rows();
        let session = run(
            &dir,
            format!("{unfinished}\n.tables\nexit\nDELETE FROM t;\n"),
        );
        session.assert_ok();
        assert_eq!(session.errors(), 1, "{unfinished}: {}", session.stdout);
        assert!(session.stdout.ends_with("\nt\n"), "{}", session.stdout);
        let session = run(&dir, format!("{unfinished}\nexit\nDELETE FROM t;\n"));
        assert_eq!(session.errors(), 1, "{unfinished}: {}", session.stdout);
        assert_eq!(dir.column("t", "a").len(), 3, "{unfinished}");
    }
}

#[test]
fn a_statement_that_contains_another_is_not_taken_apart() {
    let dir = dir_with_rows();

    let session = run(
        &dir,
        "EXPLAIN\n\
         DELETE FROM t WHERE a > 0;\n\
         CREATE MATERIALIZED VIEW v AS\n\
         SELECT * FROM t;\n\
         INSERT INTO t (a)\n\
         SELECT a FROM t;\n\
         SELECT * FROM t UNION ALL\n\
         SELECT * FROM t;\n\
         SELECT * FROM (\n\
         SELECT * FROM t\n\
         );\n",
    );

    session.assert_ok();
    // EXPLAIN DELETE and CREATE MATERIALIZED VIEW fail (2 errors), while
    // INSERT..SELECT, UNION ALL, and FROM (SELECT ...) run intact without being split.
    assert_eq!(session.errors(), 2, "{}", session.stdout);
    assert!(session.stdout.contains("(12 rows)"), "{}", session.stdout);
    assert!(session.stdout.contains("(6 rows)"), "{}", session.stdout);
    assert_eq!(dir.column("t", "a"), ["1", "2", "3", "1", "2", "3"]);
}

// Commands

#[test]
fn exit_and_quit_end_the_session() {
    for word in [
        "exit",
        "quit",
        "EXIT",
        "exit;",
        ".exit",
        ".quit",
        "  .QUIT ;",
    ] {
        let dir = dir_with_rows();
        let session = run(&dir, format!("{word}\nDELETE FROM t;\n"));
        session.assert_ok();
        assert_eq!(session.stdout, "", "{word}");
        assert_eq!(dir.column("t", "a").len(), 3, "{word}");
    }
}

#[test]
fn help_lists_the_commands() {
    let dir = TempDir::new();

    let session = run(&dir, ".help\n");

    session.assert_ok();
    for command in [".tables", ".schema", ".indexes", ".read", ".help", ".exit"] {
        session.assert_contains(command);
    }
}

#[test]
fn a_wrong_command_is_explained() {
    let dir = dir_with_rows();

    let session = run(
        &dir,
        ".bogus 1\n.tables x\n.read\n.schema nope\n.indexes nope\n.\n.tables\n",
    );

    session.assert_ok();
    session.assert_contains("Error: unknown command '.bogus': type .help for the list\n");
    session.assert_contains("Error: .tables takes no argument\n");
    session.assert_contains("Error: .read needs the name of a file\n");
    session.assert_contains("Error: unknown command '.': type .help for the list\n");
    assert_eq!(session.stdout.matches("Table 'nope' not found").count(), 2);
    assert!(session.stdout.ends_with("\nt\n"), "{}", session.stdout);
}

#[test]
fn tables_and_schema_show_what_was_created() {
    let dir = TempDir::new();
    let script = "CREATE TABLE zebra (a INT, b varchar(10), \"odd \"\"name\" BOOL);\n\
                  CREATE TABLE apple (name TEXT);\n";
    run(&dir, script).assert_ok();

    let session = run(&dir, ".tables\n");
    assert_eq!(session.stdout, "apple\nzebra\n");
    let session = run(&dir, ".schema apple;\n");
    assert_eq!(session.stdout, "CREATE TABLE apple (name TEXT);\n");
    let schema = run(&dir, ".schema\n").stdout;
    assert_eq!(
        schema,
        "CREATE TABLE apple (name TEXT);\n\
         CREATE TABLE zebra (a INTEGER, b TEXT, \"odd \"\"name\" BOOLEAN);\n"
    );

    // What is shown creates the same tables again.
    let copy = TempDir::new();
    let session = run(&copy, &schema);
    assert_eq!(session.errors(), 0, "{}", session.stdout);
    assert_eq!(run(&copy, ".schema\n").stdout, schema);
}

#[test]
fn schema_and_indexes_show_what_the_library_created() {
    let dir = dir_with_rows();
    let db = Database::open(dir.file("data.ferrous")).unwrap();
    let mut conn = db.connect();
    conn.execute(
        "CREATE TABLE strict (\
         a INTEGER NOT NULL PRIMARY KEY, \
         b TEXT UNIQUE CHECK (b <> '') REFERENCES strict (b))",
    )
    .unwrap();
    for (table, column) in [("t", "b"), ("t", "a"), ("strict", "a")] {
        conn.execute(&format!("CREATE INDEX ON {table} USING HASH ({column})"))
            .unwrap();
    }
    drop(conn);
    drop(db);

    let session = run(&dir, ".indexes\n");
    session.assert_ok();
    assert_eq!(
        session.stdout,
        "strict_a on strict USING HASH (a)\n\
         t_a on t USING HASH (a)\n\
         t_b on t USING HASH (b)\n"
    );
    let session = run(&dir, ".indexes t\n");
    assert_eq!(
        session.stdout,
        "t_a on t USING HASH (a)\nt_b on t USING HASH (b)\n"
    );
    let session = run(&dir, ".schema strict\n");
    assert_eq!(
        session.stdout,
        "CREATE TABLE strict (a INTEGER NOT NULL PRIMARY KEY, \
         b TEXT UNIQUE CHECK (b <> '') REFERENCES strict (b));\n"
    );
}

#[test]
fn indexes_are_created_listed_and_dropped() {
    let dir = dir_with_rows();

    let session = run(
        &dir,
        "CREATE TABLE a_b (c INT)\n\
         CREATE TABLE a (b_c INT)\n\
         CREATE INDEX ON a_b (c)\n\
         CREATE INDEX ON a (b_c)\n\
         CREATE INDEX whatever ON t\n\
         USING hash (b);\n\
         CREATE INDEX whatever ON t (a)\n\
         .indexes\n\
         DROP INDEX whatever\n\
         .indexes t\n",
    );

    session.assert_ok();
    assert_eq!(session.errors(), 1, "{}", session.stdout);
    session.assert_contains("Index 'whatever' created on t.b\n");
    session.assert_contains("a_b_c on a_b (c)\na_b_c_2 on a (b_c)\nwhatever on t USING HASH (b)\n");
    assert!(
        session.stdout.ends_with("Index 'whatever' dropped\n"),
        "{}",
        session.stdout
    );
}

#[test]
fn names_that_need_quotes_are_shown_with_them() {
    let dir = TempDir::new();
    let script = "CREATE TABLE \"my t\" (\"a b\" INT PRIMARY KEY);\n\
                  CREATE TABLE `child` (up INT REFERENCES `my t` (`a b`));\n";
    run(&dir, script).assert_ok();

    assert_eq!(run(&dir, ".tables\n").stdout, "child\nmy t\n");
    let schema = run(&dir, ".schema\n").stdout;
    assert_eq!(
        schema,
        "CREATE TABLE child (up INTEGER REFERENCES \"my t\" (\"a b\"));\n\
         CREATE TABLE \"my t\" (\"a b\" INTEGER PRIMARY KEY);\n"
    );
    let session = run(&dir, "INSERT INTO \"my t\" VALUES (1);\n.schema \"my t\"\n");
    assert_eq!(session.errors(), 0, "{}", session.stdout);
    assert_eq!(dir.column("my t", "a b"), ["1"]);
}

// Transactions

#[test]
fn transactions_run_line_by_line_with_or_without_semicolons() {
    for (begin, commit) in [
        ("BEGIN", "COMMIT"),
        ("begin transaction;", "commit;"),
        ("START TRANSACTION", "END"),
        ("BEGIN -- of it", "COMMIT TRANSACTION -- and its end"),
    ] {
        let dir = dir_with_rows();
        let session = run(
            &dir,
            format!(
                "{begin}\nINSERT INTO t (a) VALUES (4)\nROLLBACK\n\
                 {begin}\nINSERT INTO t (a) VALUES (5)\nDELETE FROM t\nWHERE a = 1\n{commit}\n\
                 INSERT INTO t (a) VALUES (6)\n"
            ),
        );
        session.assert_ok();
        assert_eq!(session.errors(), 0, "{}", session.stdout);
        session.assert_lacks("Warning");
        assert_eq!(dir.column("t", "a"), ["2", "3", "5", "6"], "{begin}");
    }
}

/// `DELETE FROM t` waits for a WHERE, and the parser would leave out an END
/// that follows it.
#[test]
fn the_end_of_a_transaction_also_ends_a_waiting_statement() {
    for end in ["COMMIT", "END", "end;", "ROLLBACK"] {
        let dir = dir_with_rows();
        let session = run(&dir, format!("BEGIN\nDELETE FROM t\n{end}\n.tables\n"));
        session.assert_ok();
        assert_eq!(session.errors(), 0, "{}", session.stdout);
        session.assert_lacks("Warning");
        let left = match end {
            "ROLLBACK" => 3,
            _ => 0,
        };
        assert_eq!(dir.column("t", "a").len(), left, "{end}");
    }

    // A CASE has an END of its own, which commits nothing.
    let dir = dir_with_rows();
    let session = run(
        &dir,
        "BEGIN\nDELETE FROM t;\nUPDATE t SET a = CASE WHEN a = 1 THEN 2\nELSE 3\nEND\n\
         WHERE a = 2;\nROLLBACK\n",
    );
    session.assert_lacks("committed");
    session.assert_contains("Transaction rolled back\n");
    assert_eq!(dir.column("t", "a").len(), 3);
}

#[test]
fn savepoint_commands_end_waiting_statements() {
    let sql = "SAVEPOINT first\nDELETE FROM t\nSAVEPOINT second\nINSERT INTO t (a) VALUES (4)\n\
               ROLLBACK TO\nSAVEPOINT second;\nINSERT INTO t (a) VALUES (5)\n\
               DELETE FROM t\nWHERE a = 6\nRELEASE\nSAVEPOINT first;\n";
    for from_file in [false, true] {
        let dir = dir_with_rows();
        let session = if from_file {
            fs::write(dir.file("savepoints.sql"), sql).unwrap();
            run(&dir, ".read savepoints.sql\n")
        } else {
            run(&dir, sql)
        };
        session.assert_ok();
        assert_eq!(session.errors(), 0, "{}", session.stdout);
        session.assert_lacks("Warning");
        assert_eq!(dir.column("t", "a"), ["5"]);
    }
}

#[test]
fn a_script_runs_a_transaction_without_semicolons() {
    let dir = dir_with_rows();
    fs::write(
        dir.file("load.sql"),
        "BEGIN\n\nINSERT INTO t (a) VALUES (4)\nUPDATE t\n\nSET a = 9\nWHERE a = 1\n\
         COMMIT\nSTART TRANSACTION\nDELETE FROM t\nEND",
    )
    .unwrap();
    let session = run(&dir, ".read load.sql\n");
    session.assert_ok();
    assert_eq!(session.errors(), 0, "{}", session.stdout);
    session.assert_contains("1 row(s) updated");
    session.assert_contains("4 row(s) deleted");
    assert_eq!(dir.column("t", "a"), [] as [&str; 0]);
}

#[test]
fn leaving_with_an_open_transaction_says_that_it_is_lost() {
    for leave in ["", "exit\n", ".quit\n", "exit;", "DELETE FROM t; exit\n"] {
        let dir = dir_with_rows();
        let session = run(
            &dir,
            format!("BEGIN\nINSERT INTO t (a) VALUES (4)\n{leave}"),
        );
        session.assert_ok();
        let warning = "Warning: the transaction was not committed, so it was rolled back\n";
        assert!(session.stdout.ends_with(warning), "{}", session.stdout);
        assert_eq!(dir.column("t", "a").len(), 3, "{leave}");
    }

    // A script must not take it for done.
    let dir = dir_with_rows();
    let session = run_with(dir.path(), &["-c", "BEGIN; DELETE FROM t"], "");
    assert_eq!(session.status.code(), Some(1));
    assert!(
        session.stderr.contains("was not committed"),
        "{}",
        session.stderr
    );
    let session = run_with(
        dir.path(),
        &["-c", "BEGIN", "-c", "DELETE FROM t; SELEC", "-c", "COMMIT"],
        "",
    );
    assert_eq!(session.status.code(), Some(1));
    assert!(
        session.stderr.contains("was not committed"),
        "{}",
        session.stderr
    );
    assert_eq!(dir.column("t", "a").len(), 3);
    let session = run_with(
        dir.path(),
        &["-c", "BEGIN; DELETE FROM t WHERE a = 1", "-c", "COMMIT"],
        "",
    );
    session.assert_ok();
    assert_eq!(dir.column("t", "a").len(), 2);
}

#[test]
fn read_runs_a_file() {
    let dir = TempDir::new();
    fs::write(
        dir.file("my script.sql"),
        "\u{feff}-- Blank lines and line breaks mean nothing here.\r\n\
         CREATE TABLE t (a INTEGER, b TEXT);\n\
         INSERT INTO t (a, b) VALUES (1, 'x;\n\ny');\n\
         INSERT INTO t (a) VALUES (2); INSERT INTO t (a)\n\
         \n\
         VALUES (3);\n\
         .tables\n\
         DELETE FROM t\n\
         \n\
         WHERE a > 1\n\
         AND a < 3;\n\
         INSERT INTO t (a) VALUES (4)\n\
         INSERT INTO t (a) VALUES (5)",
    )
    .unwrap();

    let session = run(&dir, ".read 'my script.sql'\n.read \"my script.sql\"\n");

    session.assert_ok();
    // The second time the table already exists.
    assert_eq!(session.errors(), 1, "{}", session.stdout);
    session.assert_contains("Table 't' already exists (my script.sql, line 2)\n");
    session.assert_contains("\nt\n");
    let rows = ["1", "3", "4", "5", "1", "3", "4", "5"];
    assert_eq!(dir.column("t", "a"), rows);
    assert_eq!(dir.column("t", "b")[0], "x;\n\ny");
}

#[test]
fn errors_in_a_file_say_where_and_do_not_hide_what_follows() {
    let dir = dir_with_rows();
    fs::write(
        dir.file("bad.sql"),
        "INSERT INTO t (a) VALUES (4);\n\
         SELEC\n  1\n;\n\
         .bogus\n\
         INSERT INTO t (a) VALUES (5);\n\
         CREATE TRIGGER x BEFORE INSERT ON t\n\
         BEGIN\n\
           DELETE FROM t;\n\
         END;\n\
         INSERT INTO t (a) VALUES ('wrong'); INSERT INTO t (a) VALUES (6);\n\
         INSERT INTO t (a)\n",
    )
    .unwrap();

    let session = run(&dir, ".read bad.sql\n.read missing.sql\n.read .\n.tables\n");

    session.assert_ok();
    session.assert_contains(" (bad.sql, lines 2 to 3)\n");
    session.assert_contains("unknown command '.bogus': type .help for the list (bad.sql, line 5)");
    // The DELETE and the END are part of the trigger, which is refused as a
    // whole.
    session.assert_contains(
        "Error: Parse error: A BEFORE trigger is not supported (bad.sql, lines 7 to 10)\n",
    );
    session.assert_lacks("no transaction");
    session.assert_contains(" (bad.sql, line 11)\n");
    session.assert_contains(" (bad.sql, line 12)\n");
    session.assert_contains("Error: cannot read 'missing.sql': ");
    session.assert_contains("Error: cannot read '.': ");
    assert!(session.stdout.ends_with("\nt\n"), "{}", session.stdout);
    assert_eq!(dir.column("t", "a"), ["1", "2", "3", "4", "5", "6"]);
}

#[test]
fn files_may_read_files_but_not_forever() {
    let dir = dir_with_rows();
    fs::write(
        dir.file("outer.sql"),
        ".read inner.sql\nINSERT INTO t (a) VALUES (5);\n.read loop.sql\n",
    )
    .unwrap();
    fs::write(dir.file("inner.sql"), "INSERT INTO t (a) VALUES (4)").unwrap();
    fs::write(dir.file("loop.sql"), ".read loop.sql\n").unwrap();

    let session = run(&dir, ".read outer.sql\n.tables\n");

    session.assert_ok();
    assert_eq!(session.errors(), 1, "{}", session.stdout);
    session.assert_contains("too many files reading one another");
    assert!(session.stdout.ends_with("\nt\n"), "{}", session.stdout);
    assert_eq!(dir.column("t", "a"), ["1", "2", "3", "4", "5"]);

    let session = run_with(dir.path(), &["-c", ".read outer.sql"], "");
    assert_eq!(session.status.code(), Some(1));
}

// Input and output that go wrong

#[test]
fn bytes_that_are_not_utf8_refuse_only_their_statement() {
    let dir = dir_with_rows();

    let session = run(
        &dir,
        b"INSERT INTO t (a, b) VALUES (4, 'caf\xe9'); INSERT INTO t (a) VALUES (5)\n\
          INSERT INTO t (b) VALUES ('caf\xe9\nDELETE FROM t\n');\n\
          .tables \xff\n\
          \xff\xfe\n\
          \x00\n\
          INSERT INTO t (a, b) VALUES (6, 'caf\xc3\xa9')\n",
    );

    session.assert_ok();
    assert_eq!(session.errors(), 5, "{}", session.stdout);
    assert_eq!(dir.column("t", "a"), ["1", "2", "3", "5", "6"]);
    assert_eq!(dir.column("t", "b")[4], "caf\u{e9}");
}

#[test]
fn a_huge_line_is_run_or_refused_like_any_other() {
    let dir = dir_with_rows();
    let text = "x".repeat(5 << 20);

    let session = run(
        &dir,
        format!(
            "INSERT INTO t (a, b) VALUES (4, '{text}')\n{text}\nINSERT INTO t (a) VALUES (5)\n"
        ),
    );

    session.assert_ok();
    assert_eq!(session.errors(), 1, "{:.500}", session.stdout);
    // Nobody wants to read five megabytes of error message.
    assert!(session.stdout.len() < 10_000, "{:.500}", session.stdout);
    assert_eq!(dir.column("t", "a"), ["1", "2", "3", "4", "5"]);
    assert_eq!(dir.column("t", "b")[3], text);
}

#[test]
fn a_long_chain_of_operators_does_not_overflow_the_stack() {
    let dir = dir_with_rows();
    let any = |terms: usize| vec!["a = 1"; terms].join(" OR ");

    let session = run(
        &dir,
        format!(
            "UPDATE t SET b = 'updated' WHERE {}\n\
             DELETE FROM t WHERE {}\n\
             UPDATE t SET a = {}\n\
             SELECT * FROM t WHERE\n\
             {}\n\
             INSERT INTO t (a) VALUES (4)\n",
            any(12_000),
            any(200_000),
            vec!["1"; 24_000].join("+"),
            any(200_000),
        ),
    );

    session.assert_ok();
    assert_eq!(session.errors(), 2, "{:.500}", session.stdout);
    assert_eq!(dir.column("t", "a"), ["24000", "24000", "24000", "4"]);
    assert_eq!(dir.column("t", "b")[..3], ["updated", "two", "three"]);
}

#[test]
fn an_endless_statement_ends_the_session_with_an_error() {
    for endless in [
        " ".repeat(17 << 20),
        format!(
            "INSERT INTO t (b) VALUES ('{}",
            "xxxxxxx\n".repeat(17 << 17)
        ),
    ] {
        let dir = dir_with_rows();
        let session = run(&dir, format!("INSERT INTO t (a) VALUES (4)\n{endless}"));
        assert_eq!(session.status.code(), Some(1));
        assert!(
            session.stderr.contains("a statement is longer than 16 MiB"),
            "{}",
            session.stderr
        );
        assert!(!session.stderr.contains("panicked"), "{}", session.stderr);
        assert_eq!(dir.column("t", "a"), ["1", "2", "3", "4"]);
    }
}

#[test]
fn a_closed_output_neither_panics_nor_cuts_the_work_short() {
    let start = |dir: &TempDir, args: &[&str]| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
            .args(args)
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(File::create(dir.file("stderr.txt")).unwrap())
            .spawn()
            .unwrap();
        // Closed before anything is written, as by `ferrousdb | true`.
        drop(child.stdout.take());
        child
    };
    let dir = dir_with_rows();
    fs::write(dir.file("more.sql"), "INSERT INTO t (a) VALUES (6);").unwrap();

    let mut child = start(&dir, &[]);
    let input = "INSERT INTO t (a) VALUES (4)\nSELEC\nINSERT INTO t (a) VALUES (5)\n\
                 .tables\n.help\n.bogus\n.read more.sql\n";
    let written = child.stdin.take().unwrap().write_all(input.as_bytes());
    written.unwrap();
    assert!(wait(child).success());
    assert_eq!(fs::read_to_string(dir.file("stderr.txt")).unwrap(), "");
    assert_eq!(dir.column("t", "a"), ["1", "2", "3", "4", "5", "6"]);

    for args in [&["--help"][..], &["--version"], &["-c", ".schema"]] {
        assert!(wait(start(&dir, args)).success(), "{:?}", args);
        assert_eq!(fs::read_to_string(dir.file("stderr.txt")).unwrap(), "");
    }
}

#[cfg(unix)]
#[test]
fn arguments_that_are_not_utf8_do_not_panic() {
    use std::os::unix::ffi::OsStrExt;

    let dir = TempDir::new();
    let run_os = |args: &[&OsStr]| {
        Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
            .args(args)
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let odd = OsStr::from_bytes(b"caf\xe9.db");

    // Some file systems, such as the one of macOS, refuse such a name.
    let path = dir.path().join(odd);
    let is_allowed = File::create(&path).is_ok();
    if is_allowed {
        fs::remove_file(&path).unwrap();
    }
    let output = run_os(&[odd, OsStr::new("-c"), OsStr::new("CREATE TABLE t (a TEXT)")]);
    assert_eq!(
        output.status.code(),
        Some(if is_allowed { 0 } else { 1 }),
        "{:?}",
        output
    );
    assert_eq!(path.exists(), is_allowed);

    for args in [
        &[OsStr::new("-c"), OsStr::from_bytes(b"SELEC\xff")][..],
        &[OsStr::from_bytes(b"--command=\xff")],
        &[OsStr::from_bytes(b"-\xff")],
    ] {
        assert_eq!(run_os(args).status.code(), Some(2), "{:?}", args);
    }
}
