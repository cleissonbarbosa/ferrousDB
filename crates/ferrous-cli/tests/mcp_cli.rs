//! End-to-end tests driving `ferrousdb --mcp` as a child process over JSON-RPC stdio.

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
    let dir = std::env::temp_dir().join(format!(
        "ferrous_mcp_cli_{}_{}_{}",
        std::process::id(),
        id,
        name
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("mcp.ferrous");
    (dir, db)
}

fn send_recv(stdin: &mut impl Write, stdout: &mut impl BufRead, msg: Value) -> Value {
    writeln!(stdin, "{}", msg).unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    let n = stdout.read_line(&mut line).unwrap();
    assert!(n > 0, "MCP server closed stdout unexpectedly");
    serde_json::from_str(line.trim()).unwrap_or_else(|e| panic!("invalid JSON {line:?}: {e}"))
}

#[test]
fn mcp_stdio_stateless_and_handshake_tools_work_end_to_end() {
    let (dir, db) = temp_db("rw");

    let mut child = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .arg("--mcp")
        .arg(&db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // 1. Stateless MCP 2026-07-28 tools/list without prior initialize
    let list = send_recv(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {
                "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" }
            }
        }),
    );
    assert_eq!(
        list["result"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
        "2026-07-28"
    );
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"schema"));
    assert!(names.contains(&"query"));
    assert!(names.contains(&"execute"));
    assert!(names.contains(&"explain"));

    // 2. Legacy initialize handshake also works cleanly
    let init = send_recv(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "clientInfo": { "name": "test-client", "version": "1.0" },
                "capabilities": {}
            }
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(init["result"]["serverInfo"]["name"], "ferrousdb");

    // Notification produces no response
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    )
    .unwrap();
    stdin.flush().unwrap();

    // 3. Create table and insert rows via execute
    let create = send_recv(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "execute",
                "arguments": { "sql": "CREATE TABLE items (id INTEGER PRIMARY KEY, title TEXT NOT NULL)" }
            }
        }),
    );
    assert_eq!(create["result"]["isError"], false);

    let insert = send_recv(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "execute",
                "arguments": { "sql": "INSERT INTO items VALUES (1, 'a'), (2, 'b'), (3, 'c')" }
            }
        }),
    );
    assert_eq!(insert["result"]["isError"], false);
    let ins_body: Value =
        serde_json::from_str(insert["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(ins_body["rows_affected"], 3);

    // 4. Schema tool reports table, columns, and row_count
    let schema = send_recv(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "schema", "arguments": {} }
        }),
    );
    assert_eq!(schema["result"]["isError"], false);
    let schema_body: Value =
        serde_json::from_str(schema["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(schema_body["tables"][0]["name"], "items");
    assert_eq!(schema_body["tables"][0]["row_count"], 3);

    // 5. Query tool truncates when max_rows is exceeded and notes truncation
    let query = send_recv(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "query",
                "arguments": { "sql": "SELECT id, title FROM items ORDER BY id", "max_rows": 2 }
            }
        }),
    );
    assert_eq!(query["result"]["isError"], false);
    let q_body: Value =
        serde_json::from_str(query["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(q_body["row_count"], 2);
    assert_eq!(q_body["total_rows"], 3);
    assert_eq!(q_body["truncated"], true);
    assert!(q_body["note"].as_str().unwrap().contains("truncated"));

    // 6. Explain tool returns EXPLAIN QUERY PLAN
    let explain = send_recv(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "explain",
                "arguments": { "sql": "SELECT * FROM items WHERE id = 1" }
            }
        }),
    );
    assert_eq!(explain["result"]["isError"], false);

    // 7. Unknown table error returns structured Diagnostic with suggestions
    let bad = send_recv(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "query",
                "arguments": { "sql": "SELECT * FROM itms" }
            }
        }),
    );
    assert_eq!(bad["result"]["isError"], true);
    let diag: Value =
        serde_json::from_str(bad["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(diag["code"], "FERROUS_ERR_NOT_FOUND");
    assert_eq!(diag["suggestions"], json!(["items"]));

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mcp_read_only_is_enforced_by_the_engine() {
    let (dir, db) = temp_db("ro");

    // Seed DB first
    let seed = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .arg(&db)
        .arg("-c")
        .arg("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1);")
        .output()
        .unwrap();
    assert!(seed.status.success());

    // Start MCP server with --read-only
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .arg("--mcp")
        .arg("--read-only")
        .arg(&db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // Read works
    let q = send_recv(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "query", "arguments": { "sql": "SELECT id FROM t" } }
        }),
    );
    assert_eq!(q["result"]["isError"], false);

    // Write via execute is refused by the engine with FERROUS_ERR_READONLY
    let w = send_recv(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "execute", "arguments": { "sql": "INSERT INTO t VALUES (2)" } }
        }),
    );
    assert_eq!(w["result"]["isError"], true);
    let diag: Value =
        serde_json::from_str(w["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(diag["code"], "FERROUS_ERR_READONLY");
    assert_eq!(diag["variant"], "ReadOnly");

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mcp_config_prints_client_snippets_without_creating_db() {
    let dir = std::env::temp_dir().join(format!("ferrous_mcp_cfg_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("never_created.ferrous");

    let out = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .arg("--mcp-config")
        .arg("all")
        .arg("--read-only")
        .arg(&db)
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("claude mcp add"), "{text}");
    assert!(text.contains("[mcp_servers.ferrousdb]"), "{text}");
    assert!(text.contains("Cursor"), "{text}");
    assert!(text.contains("Gemini CLI"), "{text}");
    assert!(text.contains("--read-only"), "{text}");
    assert!(
        !db.exists(),
        "--mcp-config must not create or touch any file"
    );

    let _ = fs::remove_dir_all(&dir);
}
