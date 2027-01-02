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

/// Stops the process when a test ends, whatever it ends with.
struct Server(std::process::Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn call(id: u64, tool: &str, sql: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": tool, "arguments": { "sql": sql } }
    })
}

/// What a tool answered, or the error that it did.
fn payload(reply: &Value) -> Value {
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    serde_json::from_str(text).unwrap()
}

const NUMBERS: &str = "INSERT INTO n WITH RECURSIVE up (i) AS \
    (SELECT 1 UNION ALL SELECT i + 1 FROM up WHERE i < 500) SELECT i FROM up";
const EVERY: &str = "INSERT INTO n SELECT a.i FROM n a CROSS JOIN n b CROSS JOIN n c";

fn serve(options: &[&str], db: &PathBuf) -> (Server, impl Write, impl BufRead) {
    // Without the options: a limit of time is not for this.
    for sql in ["CREATE TABLE n (i INTEGER)", NUMBERS] {
        let made = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
            .arg(db)
            .args(["-c", sql])
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .arg("--mcp")
        .args(options)
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    (Server(child), stdin, stdout)
}

#[test]
fn a_cancelled_request_is_stopped_and_has_no_response() {
    let (dir, db) = temp_db("cancel");
    let (_server, mut stdin, mut stdout) = serve(&[], &db);
    let cancelled = |id: u64| {
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": id, "reason": "a test" }
        })
    };
    // The first is running when it is cancelled, or about to; the second
    // waits for it, and is cancelled before the first one is.
    for delay in [0, 1, 20, 200] {
        let id = 10 * delay + 1;
        writeln!(stdin, "{}", call(id, "execute", EVERY)).unwrap();
        writeln!(stdin, "{}", call(id + 1, "execute", "DELETE FROM n")).unwrap();
        writeln!(stdin, "{}", cancelled(id + 1)).unwrap();
        stdin.flush().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(delay));
        writeln!(stdin, "{}", cancelled(id)).unwrap();
        // One that was answered, or never was, is not found.
        writeln!(stdin, "{}", cancelled(99_999)).unwrap();
        let reply = send_recv(
            &mut stdin,
            &mut stdout,
            call(id + 2, "query", "SELECT COUNT(*) FROM n"),
        );
        assert_eq!(reply["id"], id + 2, "after {delay} ms: {reply}");
        assert_eq!(payload(&reply)["rows"], json!([[500]]));
        writeln!(stdin, "{}", cancelled(id + 2)).unwrap();
    }
    drop(stdin);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_statement_that_takes_longer_than_the_timeout_is_an_error() {
    let (dir, db) = temp_db("timeout");
    let (_server, mut stdin, mut stdout) = serve(&["--timeout", "300"], &db);
    let reply = send_recv(&mut stdin, &mut stdout, call(1, "execute", EVERY));
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let error = payload(&reply);
    assert_eq!(error["code"], "FERROUS_ERR_LIMIT", "{error}");
    assert!(error["message"].as_str().unwrap().contains("300"));
    assert!(error["hint"].is_string(), "{error}");
    let count = call(2, "query", "SELECT COUNT(*) FROM n");
    let reply = send_recv(&mut stdin, &mut stdout, count);
    assert_eq!(payload(&reply)["rows"], json!([[500]]));
    drop(stdin);
    let _ = fs::remove_dir_all(&dir);
}

/// What is registered has the limits that were asked for.
#[test]
fn the_snippets_have_the_limits() {
    let output = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .args(["--mcp-config", "all", "--read-only", "--no-drop"])
        .args(["--require-where", "--max-rows=5", "--timeout=2000", "a.db"])
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    let shell = "ferrousdb --mcp --read-only --require-where --no-drop --max-rows=5 \
                 --timeout=2000 a.db";
    assert!(text.contains(shell), "{text}");
    let list = "\"--mcp\", \"--read-only\", \"--require-where\", \"--no-drop\", \
                \"--max-rows=5\", \"--timeout=2000\", \"a.db\"";
    assert_eq!(text.matches(list).count(), 3, "{text}");
}
