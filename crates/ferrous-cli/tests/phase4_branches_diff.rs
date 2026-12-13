//! Phase 4 CLI + MCP tests: `.branch create|list|switch|delete`, `.diff A B`,
//! and the equivalent MCP `branch` and `diff` tools.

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
        std::env::temp_dir().join(format!("ferrous_p4_{}_{}_{}", std::process::id(), id, name));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let db = dir.join("work.ferrous");
    (dir, db)
}

fn send_recv(stdin: &mut impl Write, stdout: &mut impl BufRead, msg: Value) -> Value {
    writeln!(stdin, "{}", msg).unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    let n = stdout.read_line(&mut line).unwrap();
    assert!(n > 0, "MCP closed stdout unexpectedly");
    serde_json::from_str(line.trim()).unwrap_or_else(|e| panic!("bad json {line:?}: {e}"))
}

#[test]
fn cli_branch_lifecycle_and_diff_in_json_and_text() {
    let (dir, db) = temp_db("cli_branch");

    let mut child = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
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
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL);"
        )
        .unwrap();
        writeln!(stdin, "INSERT INTO users VALUES (1, 'Ada'), (2, 'Bob');").unwrap();
        writeln!(stdin, ".branch create exp").unwrap();
        writeln!(stdin, ".branch switch exp").unwrap();
        writeln!(stdin, "ALTER TABLE users ADD COLUMN role TEXT;").unwrap();
        writeln!(stdin, "UPDATE users SET name = 'Ada L.' WHERE id = 1;").unwrap();
        writeln!(stdin, "DELETE FROM users WHERE id = 2;").unwrap();
        writeln!(
            stdin,
            "INSERT INTO users (id, name, role) VALUES (3, 'Cy', 'admin');"
        )
        .unwrap();
        writeln!(stdin, ".diff main exp").unwrap();
        writeln!(stdin, ".branch list").unwrap();
        writeln!(stdin, ".branch switch main").unwrap();
        writeln!(stdin, "SELECT id, name FROM users ORDER BY id;").unwrap();
        writeln!(stdin, ".branch delete exp").unwrap();
        writeln!(stdin, ".branch list").unwrap();
    }

    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("bad json {l:?}: {e}")))
        .collect();
    assert_eq!(lines.len(), 14, "stdout:\n{stdout}");

    // .branch create exp
    assert_eq!(lines[2]["command"], ".branch");
    assert_eq!(lines[2]["action"], "create");
    assert_eq!(lines[2]["branch"]["name"], "exp");

    // .branch switch exp
    assert_eq!(lines[3]["branch"]["name"], "exp");
    assert_eq!(lines[3]["branch"]["current"], true);

    // .diff main exp
    assert_eq!(lines[8]["command"], ".diff");
    let diff = &lines[8]["diff"];
    assert_eq!(diff["from"], "main");
    assert_eq!(diff["to"], "exp");
    let ddl = diff["schema_changes"].as_array().unwrap();
    assert!(
        ddl.iter()
            .any(|s| s.as_str().unwrap().contains("ALTER TABLE users ADD COLUMN")),
        "schema_changes: {ddl:?}"
    );
    let rows = diff["row_changes"].as_array().unwrap();
    assert_eq!(rows.len(), 3, "row_changes: {rows:?}");
    assert_eq!(rows[0]["op"], "update");
    assert_eq!(rows[0]["row_id"], 1);
    assert_eq!(rows[1]["op"], "delete");
    assert_eq!(rows[1]["row_id"], 2);
    assert_eq!(rows[2]["op"], "insert");
    assert_eq!(rows[2]["row_id"], 3);

    // .branch list shows main + exp with exp active
    let list1 = lines[9]["branches"].as_array().unwrap();
    assert_eq!(list1.len(), 2);

    // Switching back to main restores original 2 rows and original schema
    assert_eq!(lines[11]["rows"], json!([[1, "Ada"], [2, "Bob"]]));

    // After deleting exp, only main remains
    let list2 = lines[13]["branches"].as_array().unwrap();
    assert_eq!(list2.len(), 1);
    assert_eq!(list2[0]["name"], "main");
    assert_eq!(list2[0]["current"], true);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mcp_branch_and_diff_tools_work() {
    let (dir, db) = temp_db("mcp_branch");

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

    let call = |stdin: &mut _, stdout: &mut _, id: i32, name: &str, args: Value| -> Value {
        let resp = send_recv(
            stdin,
            stdout,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": name, "arguments": args }
            }),
        );
        assert_eq!(resp["result"]["isError"], false, "resp={resp}");
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };

    call(
        &mut stdin,
        &mut stdout,
        1,
        "execute",
        json!({ "sql": "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)" }),
    );
    call(
        &mut stdin,
        &mut stdout,
        2,
        "execute",
        json!({ "sql": "INSERT INTO t VALUES (1, 'v1')" }),
    );
    call(
        &mut stdin,
        &mut stdout,
        3,
        "branch",
        json!({ "action": "create", "name": "try1" }),
    );
    call(
        &mut stdin,
        &mut stdout,
        4,
        "branch",
        json!({ "action": "switch", "name": "try1" }),
    );
    call(
        &mut stdin,
        &mut stdout,
        5,
        "execute",
        json!({ "sql": "UPDATE t SET v = 'v2' WHERE id = 1" }),
    );

    let diff = call(
        &mut stdin,
        &mut stdout,
        6,
        "diff",
        json!({ "from": "main", "to": "try1" }),
    );
    assert_eq!(diff["row_changes"][0]["op"], "update");
    assert_eq!(diff["row_changes"][0]["old"], json!([1, "v1"]));
    assert_eq!(diff["row_changes"][0]["new"], json!([1, "v2"]));

    call(
        &mut stdin,
        &mut stdout,
        7,
        "branch",
        json!({ "action": "switch", "name": "main" }),
    );
    let q = call(
        &mut stdin,
        &mut stdout,
        8,
        "query",
        json!({ "sql": "SELECT v FROM t WHERE id = 1" }),
    );
    assert_eq!(q["rows"], json!([["v1"]]));

    drop(stdin);
    assert!(mcp.wait().unwrap().success());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_and_mcp_three_way_branch_merge_conflicts_and_preview() {
    let (dir, db) = temp_db("merge_3way");

    // 1. Clean 3-way merge with schema + non-overlapping row edits via CLI.
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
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
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);"
        )
        .unwrap();
        writeln!(stdin, "INSERT INTO items VALUES (1, 'one'), (2, 'two');").unwrap();
        writeln!(stdin, ".branch create feat").unwrap();
        writeln!(stdin, ".branch switch feat").unwrap();
        writeln!(stdin, "ALTER TABLE items ADD COLUMN tag TEXT;").unwrap();
        writeln!(
            stdin,
            "UPDATE items SET name = 'two-feat', tag = 'v2' WHERE id = 2;"
        )
        .unwrap();
        writeln!(stdin, "INSERT INTO items VALUES (3, 'three', 'new');").unwrap();
        writeln!(stdin, ".branch switch main").unwrap();
        // Non-overlapping edit on row 1 in main
        writeln!(stdin, "UPDATE items SET name = 'one-main' WHERE id = 1;").unwrap();
        // Preview merge first
        writeln!(stdin, ".branch merge feat --preview").unwrap();
        // Apply merge
        writeln!(stdin, ".branch merge feat").unwrap();
        writeln!(stdin, "SELECT id, name, tag FROM items ORDER BY id;").unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let preview_line = &lines[9];
    assert_eq!(preview_line["action"], "merge");
    assert_eq!(preview_line["merge"]["preview"], true);
    assert_eq!(preview_line["merge"]["applied"], false);
    assert_eq!(
        preview_line["merge"]["conflicts"].as_array().unwrap().len(),
        0
    );

    let merge_line = &lines[10];
    assert_eq!(merge_line["ok"], true);
    assert_eq!(merge_line["merge"]["applied"], true);
    assert_eq!(
        lines[11]["rows"],
        json!([
            [1, "one-main", null],
            [2, "two-feat", "v2"],
            [3, "three", "new"]
        ])
    );

    // 2. Conflict detection (fail), ours, and theirs via MCP merge_branch.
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

    let call = |stdin: &mut _, stdout: &mut _, id: i32, name: &str, args: Value| -> Value {
        let resp = send_recv(
            stdin,
            stdout,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": name, "arguments": args }
            }),
        );
        assert_eq!(resp["result"]["isError"], false, "resp={resp}");
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    };

    call(
        &mut stdin,
        &mut stdout,
        1,
        "branch",
        json!({ "action": "create", "name": "conflict_b" }),
    );
    call(
        &mut stdin,
        &mut stdout,
        2,
        "branch",
        json!({ "action": "switch", "name": "conflict_b" }),
    );
    call(
        &mut stdin,
        &mut stdout,
        3,
        "execute",
        json!({ "sql": "UPDATE items SET name = 'theirs-val' WHERE id = 1" }),
    );
    call(
        &mut stdin,
        &mut stdout,
        4,
        "branch",
        json!({ "action": "switch", "name": "main" }),
    );
    call(
        &mut stdin,
        &mut stdout,
        5,
        "execute",
        json!({ "sql": "UPDATE items SET name = 'ours-val' WHERE id = 1" }),
    );

    // Default strategy 'fail' detects conflict and does not apply
    let fail_rep = call(
        &mut stdin,
        &mut stdout,
        6,
        "merge_branch",
        json!({ "source": "conflict_b", "strategy": "fail" }),
    );
    assert_eq!(fail_rep["applied"], false);
    assert_eq!(fail_rep["conflicts"].as_array().unwrap().len(), 1);
    assert_eq!(fail_rep["conflicts"][0]["row_id"], 1);

    // Strategy 'theirs' resolves conflict in favor of source branch
    let theirs_rep = call(
        &mut stdin,
        &mut stdout,
        7,
        "merge_branch",
        json!({ "source": "conflict_b", "strategy": "theirs" }),
    );
    assert_eq!(theirs_rep["applied"], true);
    let q = call(
        &mut stdin,
        &mut stdout,
        8,
        "query",
        json!({ "sql": "SELECT name FROM items WHERE id = 1" }),
    );
    assert_eq!(q["rows"], json!([["theirs-val"]]));

    drop(stdin);
    assert!(mcp.wait().unwrap().success());
    let _ = fs::remove_dir_all(&dir);
}

/// What the shell and the MCP server say of a merge that brings a unique index
/// and a hash one, and of one that cannot because a value repeats.
#[test]
fn cli_and_mcp_merges_tell_the_kind_of_the_indexes() {
    let (dir, db) = temp_db("merge_indexes");
    let shell = |commands: &[&str]| {
        let mut shell = Command::new(env!("CARGO_BIN_EXE_ferrousdb"));
        shell.arg("--json").arg(&db);
        for command in commands {
            shell.args(["-c", command]);
        }
        let out = shell.output().unwrap();
        let lines: Vec<Value> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (out.status.code(), lines)
    };
    let hash = "CREATE INDEX h ON t USING HASH (a)";
    let unique = "CREATE UNIQUE INDEX u ON t (a DESC) WHERE a > 0";

    let (status, lines) = shell(&[
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER)",
        "INSERT INTO t VALUES (1, 1)",
        ".branch create b",
        ".branch switch b",
        hash,
        unique,
        ".indexes",
        ".diff main b",
        ".branch switch main",
        "INSERT INTO t VALUES (2, 1)",
        ".branch merge b --preview",
    ]);
    assert_eq!(status, Some(0), "{lines:?}");
    assert_eq!(
        lines[6]["indexes"],
        json!([
            "h on t USING HASH (a)",
            "u UNIQUE on t (a DESC) WHERE a > 0"
        ])
    );
    assert_eq!(
        lines[7]["diff"]["schema_changes"],
        json!([format!("{hash};"), format!("{unique};")])
    );
    let previewed = &lines[10]["merge"];
    let conflict = &previewed["conflicts"][0];
    assert_eq!(conflict["kind"], "unique_index_conflict");
    assert_eq!(conflict["table"], "t");

    // The shell is strict with `-c`: what comes after the merge is not run.
    for strategy in ["fail", "theirs"] {
        let merge = format!(".branch merge b --strategy {strategy}");
        let (status, lines) = shell(&[&merge, "DELETE FROM t"]);
        assert_eq!(status, Some(1), "{lines:?}");
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["ok"], false);
        assert_eq!(lines[0]["merge"]["applied"], false);
        assert_eq!(lines[0]["merge"]["conflicts"], previewed["conflicts"]);
    }

    let (status, lines) = shell(&[
        "SELECT id FROM t",
        ".indexes",
        "UPDATE t SET a = 2 WHERE id = 2",
        ".branch merge b",
        "SELECT sql FROM sqlite_schema WHERE type = 'index'",
        "INSERT INTO t VALUES (3, 1)",
    ]);
    assert_eq!(status, Some(1), "{lines:?}");
    assert_eq!(lines[0]["rows"], json!([[1], [2]]));
    assert_eq!(lines[1]["indexes"], json!([]));
    assert_eq!(lines[3]["merge"]["schema_changes"], json!([hash, unique]));
    assert_eq!(lines[4]["rows"], json!([[hash], [unique]]));
    let refused = lines[5]["error"]["message"].as_str().unwrap_or_default();
    assert!(
        refused.contains("UNIQUE constraint failed: u"),
        "{:?}",
        lines[5]
    );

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
    let schema = send_recv(
        &mut stdin,
        &mut stdout,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "schema", "arguments": { "table": "t" } }
        }),
    );
    let text = schema["result"]["content"][0]["text"].as_str().unwrap();
    let schema: Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        schema["tables"][0]["indexes"],
        json!([
            { "name": "h", "on": "(a)", "type": "Hash", "unique": false },
            { "name": "u", "on": "(a DESC) WHERE a > 0", "type": "BTree", "unique": true },
        ])
    );
    drop(stdin);
    assert!(mcp.wait().unwrap().success());
    let _ = fs::remove_dir_all(&dir);
}
