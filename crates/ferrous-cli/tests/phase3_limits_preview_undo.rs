//! Phase 3 integration tests verifying that identical engine limits refuse the
//! same statement across CLI and MCP, and that MCP `preview` + automatic
//! `session_start` `undo` work end-to-end.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

use serde_json::{json, Value};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn temp_db(name: &str) -> (PathBuf, PathBuf) {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("ferrous_p3_{}_{}_{}", std::process::id(), id, name));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("p3.ferrous");
    (dir, db)
}

fn send_recv(stdin: &mut impl Write, stdout: &mut impl BufRead, msg: Value) -> Value {
    writeln!(stdin, "{}", msg).unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    let n = stdout.read_line(&mut line).unwrap();
    assert!(n > 0, "MCP server closed stdout unexpectedly");
    serde_json::from_str(line.trim()).unwrap_or_else(|e| panic!("bad json {line:?}: {e}"))
}

#[test]
fn same_limits_refuse_same_statement_in_cli_and_mcp() {
    let (dir, db) = temp_db("limits_parity");

    // Seed table with 3 rows
    let seed = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .arg(&db)
        .arg("-c")
        .arg("CREATE TABLE items (id INTEGER PRIMARY KEY, n INTEGER); INSERT INTO items VALUES (1, 10), (2, 20), (3, 30);")
        .output()
        .unwrap();
    assert!(seed.status.success());

    let cases = [
        ("--require-where", "DELETE FROM items"),
        ("--no-drop", "DROP TABLE items"),
        ("--max-rows=2", "UPDATE items SET n = 99 WHERE id >= 1"),
    ];

    for (flag, sql) in cases {
        // 1. CLI refuses with FERROUS_ERR_LIMIT (numeric_code 10)
        let cli_out = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
            .arg("--json")
            .arg(flag)
            .arg(&db)
            .arg("-c")
            .arg(sql)
            .output()
            .unwrap();
        assert_eq!(
            cli_out.status.code(),
            Some(1),
            "CLI should refuse {sql} under {flag}"
        );
        let cli_val: Value =
            serde_json::from_str(String::from_utf8(cli_out.stdout).unwrap().trim()).unwrap();
        assert_eq!(cli_val["ok"], false);
        assert_eq!(cli_val["error"]["code"], "FERROUS_ERR_LIMIT");
        assert_eq!(cli_val["error"]["numeric_code"], 10);

        // 2. MCP refuses the exact same statement with FERROUS_ERR_LIMIT
        let mut mcp = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
            .arg("--mcp")
            .arg(flag)
            .arg(&db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = mcp.stdin.take().unwrap();
        let mut stdout = BufReader::new(mcp.stdout.take().unwrap());

        let resp = send_recv(
            &mut stdin,
            &mut stdout,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "execute", "arguments": { "sql": sql } }
            }),
        );
        assert_eq!(resp["result"]["isError"], true);
        let diag: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(diag["code"], "FERROUS_ERR_LIMIT");
        assert_eq!(diag["numeric_code"], 10);

        drop(stdin);
        assert!(mcp.wait().unwrap().success());
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mcp_preview_and_session_undo_and_cli_dot_commands() {
    let (dir, db) = temp_db("preview_undo");

    let seed = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .arg(&db)
        .arg("-c")
        .arg("CREATE TABLE notes (id INTEGER PRIMARY KEY, text TEXT); INSERT INTO notes VALUES (1, 'orig');")
        .output()
        .unwrap();
    assert!(seed.status.success());

    // CLI .preview + .restore save/undo in --json
    let cli = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .arg("--json")
        .arg(&db)
        .arg("-c")
        .arg(".preview UPDATE notes SET text = 'changed' WHERE id = 1")
        .arg("-c")
        .arg("SELECT text FROM notes WHERE id = 1")
        .output()
        .unwrap();
    assert!(cli.status.success());
    let cli_lines: Vec<Value> = String::from_utf8(cli.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(cli_lines[0]["command"], ".preview");
    assert_eq!(cli_lines[0]["preview"]["rows_affected"], 1);
    assert_eq!(cli_lines[1]["rows"], json!([["orig"]]));

    // MCP preview + execute + undo back to session_start
    let mut mcp = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .arg("--mcp")
        .arg(&db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = mcp.stdin.take().unwrap();
    let mut stdout = BufReader::new(mcp.stdout.take().unwrap());

    let prev = send_recv(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "preview",
                "arguments": { "sql": "DELETE FROM notes WHERE id = 1" }
            }
        }),
    );
    assert_eq!(prev["result"]["isError"], false);
    let prev_body: Value =
        serde_json::from_str(prev["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(prev_body["rows_affected"], 1);
    assert_eq!(prev_body["changes"][0]["op"], "delete");

    // Mutate for real
    let exec = send_recv(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "execute",
                "arguments": { "sql": "DELETE FROM notes WHERE id = 1" }
            }
        }),
    );
    assert_eq!(exec["result"]["isError"], false);

    // Undo back to session_start
    let undo = send_recv(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "undo", "arguments": {} }
        }),
    );
    assert_eq!(undo["result"]["isError"], false);

    // Verify row is back!
    let q = send_recv(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "query", "arguments": { "sql": "SELECT text FROM notes" } }
        }),
    );
    assert_eq!(q["result"]["isError"], false);
    let q_body: Value =
        serde_json::from_str(q["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(q_body["rows"], json!([["orig"]]));

    drop(stdin);
    assert!(mcp.wait().unwrap().success());
    let _ = fs::remove_dir_all(&dir);
}
