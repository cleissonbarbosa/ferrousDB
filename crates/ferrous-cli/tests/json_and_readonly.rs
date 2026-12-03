//! Phase 1 CLI tests: `--json`, `--read-only`, structured `Diagnostic` output,
//! hints, and documented exit statuses.

use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

use serde_json::Value;

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn temp_db(name: &str) -> (PathBuf, PathBuf) {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "ferrous_cli_p1_{}_{}_{}",
        std::process::id(),
        id,
        name
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("test.ferrous");
    (dir, db)
}

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
}

#[test]
fn json_mode_emits_ndjson_for_ddl_dml_query_commands_and_errors() {
    let (dir, db) = temp_db("ndjson");

    let mut child = bin()
        .arg("--json")
        .arg(&db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, score REAL, active BOOLEAN);"
        )
        .unwrap();
        writeln!(
            stdin,
            "INSERT INTO users VALUES (1, 'Ann', 9.5, true), (2, 'Bob', NULL, false);"
        )
        .unwrap();
        writeln!(
            stdin,
            "SELECT id, name, score, active FROM users ORDER BY id;"
        )
        .unwrap();
        writeln!(stdin, ".tables").unwrap();
        writeln!(stdin, "SELECT * FROM usrs;").unwrap();
        writeln!(stdin, "CREATE TEMP TABLE scratch (a INTEGER);").unwrap();
    }

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "expected empty stderr in --json session: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("bad json {l:?}: {e}")))
        .collect();
    assert_eq!(lines.len(), 6, "stdout:\n{stdout}");

    // 1. CREATE TABLE
    assert_eq!(lines[0]["ok"], true);
    assert_eq!(lines[0]["kind"], "done");

    // 2. INSERT
    assert_eq!(lines[1]["ok"], true);
    assert_eq!(lines[1]["kind"], "affected");
    assert_eq!(lines[1]["rows_affected"], 2);

    // 3. SELECT
    assert_eq!(lines[2]["ok"], true);
    assert_eq!(lines[2]["kind"], "query");
    assert_eq!(lines[2]["row_count"], 2);
    assert_eq!(lines[2]["columns"][0]["name"], "id");
    assert_eq!(lines[2]["columns"][0]["type"], "INTEGER");
    assert_eq!(lines[2]["columns"][1]["type"], "TEXT");
    assert_eq!(lines[2]["columns"][2]["type"], "REAL");
    assert_eq!(lines[2]["columns"][3]["type"], "BOOLEAN");
    assert_eq!(lines[2]["rows"][0][1], "Ann");
    assert_eq!(lines[2]["rows"][1][2], Value::Null);

    // 4. .tables
    assert_eq!(lines[3]["ok"], true);
    assert_eq!(lines[3]["kind"], "command");
    assert_eq!(lines[3]["command"], ".tables");
    assert_eq!(lines[3]["tables"], serde_json::json!(["users"]));

    // 5. Unknown table with closest-name suggestion & location
    assert_eq!(lines[4]["ok"], false);
    assert_eq!(lines[4]["kind"], "error");
    assert_eq!(lines[4]["error"]["code"], "FERROUS_ERR_NOT_FOUND");
    assert_eq!(lines[4]["error"]["numeric_code"], 5);
    assert_eq!(lines[4]["error"]["variant"], "TableNotFound");
    assert_eq!(
        lines[4]["error"]["suggestions"],
        serde_json::json!(["users"])
    );
    assert!(lines[4]["error"]["hint"]
        .as_str()
        .unwrap()
        .contains("users"));

    // 6. Refused SQLite clause with hint
    assert_eq!(lines[5]["ok"], false);
    assert_eq!(lines[5]["error"]["code"], "FERROUS_ERR_SYNTAX");
    assert!(lines[5]["error"]["hint"]
        .as_str()
        .unwrap()
        .contains("Temporary tables are not supported"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn read_only_flag_allows_select_and_engine_refuses_mutations() {
    let (dir, db) = temp_db("readonly");

    // Seed database first
    let seed = bin()
        .arg(&db)
        .arg("-c")
        .arg("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT); INSERT INTO notes VALUES (1, 'hello');")
        .output()
        .unwrap();
    assert!(
        seed.status.success(),
        "{}",
        String::from_utf8_lossy(&seed.stderr)
    );

    // Query succeeds in --read-only --json
    let query = bin()
        .arg("--read-only")
        .arg("--json")
        .arg(&db)
        .arg("-c")
        .arg("SELECT id, body FROM notes")
        .output()
        .unwrap();
    assert!(query.status.success());
    let q_val: Value =
        serde_json::from_str(String::from_utf8(query.stdout).unwrap().trim()).unwrap();
    assert_eq!(q_val["ok"], true);
    assert_eq!(q_val["rows"], serde_json::json!([[1, "hello"]]));

    // Write is refused by the engine with ReadOnly (exit status 1)
    let write = bin()
        .arg("--read-only")
        .arg("--json")
        .arg(&db)
        .arg("-c")
        .arg("INSERT INTO notes VALUES (2, 'blocked')")
        .output()
        .unwrap();
    assert_eq!(write.status.code(), Some(1));
    let w_val: Value =
        serde_json::from_str(String::from_utf8(write.stdout).unwrap().trim()).unwrap();
    assert_eq!(w_val["ok"], false);
    assert_eq!(w_val["error"]["code"], "FERROUS_ERR_READONLY");
    assert_eq!(w_val["error"]["numeric_code"], 7);
    assert_eq!(w_val["error"]["variant"], "ReadOnly");
    assert!(w_val["error"]["hint"]
        .as_str()
        .unwrap()
        .contains("--read-only"));

    // Invalid option exits with status 2
    let bad = bin().arg("--no-such-option").output().unwrap();
    assert_eq!(bad.status.code(), Some(2));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn text_mode_prints_hint_on_its_own_line_keeping_error_message_intact() {
    let (dir, db) = temp_db("hint_text");

    let out = bin()
        .arg(&db)
        .arg("-c")
        .arg("CREATE TEMP TABLE tmp (a INTEGER)")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8(out.stderr).unwrap();
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(
        lines[0],
        "Error: Parse error: TEMPORARY in CREATE TABLE is not supported"
    );
    assert!(
        lines.get(1).is_some_and(|l| l.starts_with("Hint: ")),
        "expected Hint line after Error line, got: {stderr:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}
