//! Model Context Protocol (MCP) stdio server for FerrousDB.
//!
//! Speaks newline-delimited JSON-RPC 2.0 over standard input and output,
//! supporting both:
//! - MCP revision `2026-07-28` (stateless request/response with `_meta`
//!   protocol version metadata and cacheable `tools/list` hints), and
//! - Legacy handshake clients (`2024-11-05` through `2025-11-25`) via
//!   `initialize` and `notifications/initialized`.
//!
//! Every tool is a thin call into [`ferrous_db::Connection`] so engine-level
//! guarantees (`--read-only`, limits, strict typing, structured `Diagnostic`
//! errors) apply identically across the shell, MCP server, C API, and WASM.

use std::{
    io::{self, BufRead, Write},
    path::PathBuf,
    sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};

use ferrous_db::{
    Connection, Constraint, DataType, Diagnostic, ErrorCode, InterruptHandle, MergeStrategy,
    Output as QueryOutput, ResultSet,
};
use serde_json::{json, Value};

/// Latest stateless MCP specification revision supported by this server.
pub const PROTOCOL_VERSION_STATELESS: &str = "2026-07-28";
/// Legacy handshake MCP revision negotiated with older clients.
pub const PROTOCOL_VERSION_LEGACY: &str = "2025-11-25";

/// Default row cap for the `query` tool when the caller does not pass `max_rows`.
pub const DEFAULT_MAX_ROWS: usize = 100;
/// Hard ceiling for `max_rows` in a single `query` tool call.
pub const MAX_ALLOWED_ROWS: usize = 10_000;

/// Default restore point created automatically when a writable MCP session starts.
pub const SESSION_RESTORE_POINT: &str = "session_start";

/// How many messages are read while a request runs. What is behind them, a
/// cancellation too, is read once one of them is done.
const MAX_WAITING: usize = 256;

/// The requests that were read and have no response yet, for a cancellation to
/// find the one that it names.
struct Requests {
    handle: InterruptHandle,
    waiting: Mutex<Vec<Request>>,
    /// Told when a request is done.
    done: Condvar,
}

struct Request {
    id: Value,
    running: bool,
    cancelled: bool,
}

impl Requests {
    fn new(handle: InterruptHandle) -> Self {
        Self {
            handle,
            waiting: Mutex::default(),
            done: Condvar::new(),
        }
    }

    fn waiting(&self) -> MutexGuard<'_, Vec<Request>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes note of a message that was just read.
    fn read(&self, message: &Value) {
        if let Some(id) = message.get("id") {
            self.waiting().push(Request {
                id: id.clone(),
                running: false,
                cancelled: false,
            });
        } else if message["method"] == "notifications/cancelled" {
            if let Some(id) = message["params"].get("requestId") {
                self.cancel(id);
            }
        }
    }

    /// Stops the request of this `id`, or keeps it from running. One that was
    /// answered is not there any more, and nothing is done.
    fn cancel(&self, id: &Value) {
        let mut waiting = self.waiting();
        loop {
            let Some(request) = waiting.iter_mut().find(|request| request.id == *id) else {
                return;
            };
            request.cancelled = true;
            if !request.running {
                return;
            }
            // It may be between two statements, or not have started its first,
            // and what is asked then stops none of them: it is asked again
            // until the request is done. Nothing else can be running, as the
            // request is not taken from the list while the lock is held.
            self.handle.interrupt();
            let waited = self.done.wait_timeout(waiting, Duration::from_millis(5));
            waiting = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Runs the first of the requests that wait, which is the one of
    /// `message`, unless it was cancelled. Gives the response to send.
    fn run(&self, message: &Value, run: impl FnOnce() -> Option<Value>) -> Option<Value> {
        if message.get("id").is_none() {
            return run();
        }
        let is_cancelled = self.waiting().first_mut().is_some_and(|request| {
            request.running = true;
            request.cancelled
        });
        let reply = (!is_cancelled).then(run).flatten();
        let request = self.waiting().remove(0);
        self.done.notify_all();
        reply.filter(|reply| !(request.cancelled && was_interrupted(reply)))
    }
}

/// Whether a response says that a statement was interrupted.
fn was_interrupted(reply: &Value) -> bool {
    let text = reply["result"]["content"][0]["text"].as_str();
    let error = text.filter(|_| reply["result"]["isError"] == true);
    let error = error.and_then(|text| serde_json::from_str::<Value>(text).ok());
    error.is_some_and(|error| error["code"] == ErrorCode::Interrupt.as_str())
}

/// Stateful handle wrapping a single FerrousDB [`Connection`] for MCP stdio calls.
///
/// Protocol semantics remain stateless across tool calls: each `execute` runs
/// as one self-contained transaction.
pub struct McpServer {
    conn: Connection,
    db_path: Option<PathBuf>,
    read_only: bool,
    has_session_restore_point: bool,
}

impl McpServer {
    pub fn new(mut conn: Connection, db_path: Option<PathBuf>, read_only: bool) -> Self {
        let has_session_restore_point = if !read_only {
            conn.enable_audit("mcp", 50);
            conn.create_restore_point(SESSION_RESTORE_POINT).is_ok()
        } else {
            false
        };
        Self {
            conn,
            db_path,
            read_only,
            has_session_restore_point,
        }
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Reads newline-delimited JSON-RPC messages from `reader` and writes
    /// newline-delimited responses to `writer`.
    ///
    /// They are read in a thread of their own, so that a
    /// `notifications/cancelled` stops the request it names while it runs. A
    /// request that was stopped, or that was cancelled before it ran, changes
    /// nothing and has no response, as MCP asks for.
    pub fn serve_stdio(
        &mut self,
        mut reader: impl BufRead + Send + 'static,
        writer: &mut impl Write,
    ) -> io::Result<()> {
        let requests = Arc::new(Requests::new(self.conn.interrupt_handle()));
        let (read, messages) = mpsc::sync_channel(MAX_WAITING);
        let told = Arc::clone(&requests);
        thread::Builder::new()
            .name("mcp-reader".to_string())
            .spawn(move || loop {
                let mut line = String::new();
                let message = match reader.read_line(&mut line) {
                    Ok(0) => return,
                    Ok(_) if line.trim().is_empty() => continue,
                    Ok(_) => Ok(serde_json::from_str::<Value>(&line)),
                    Err(err) => Err(err),
                };
                if let Ok(Ok(message)) = &message {
                    told.read(message);
                }
                let failed = message.is_err();
                if read.send(message).is_err() || failed {
                    return;
                }
            })?;

        for message in messages {
            let reply = match message? {
                Ok(message) => requests.run(&message, || self.handle_value(&message)),
                Err(err) => Some(parse_error(&err)),
            };
            if let Some(reply) = reply {
                writer.write_all(reply.to_string().as_bytes())?;
                writer.write_all(b"\n")?;
                writer.flush()?;
            }
        }
        Ok(())
    }

    /// Processes a single JSON-RPC 2.0 request or notification line.
    ///
    /// Returns `None` for notifications (messages without an `"id"` field).
    pub fn handle_message(&mut self, raw: &str) -> Option<String> {
        let reply = match serde_json::from_str(raw) {
            Ok(message) => self.handle_value(&message),
            Err(err) => Some(parse_error(&err)),
        };
        reply.map(|reply| reply.to_string())
    }

    fn handle_value(&mut self, msg: &Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = match msg.get("method").and_then(Value::as_str) {
            Some(m) => m,
            None => {
                let id = id?;
                return Some(jsonrpc_error(id, -32600, "Invalid Request: missing method"));
            }
        };
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        // Notifications have no id and expect no response.
        let id = id?;

        let requested_version = params
            .get("_meta")
            .and_then(|m| m.get("io.modelcontextprotocol/protocolVersion"))
            .and_then(Value::as_str)
            .map(str::to_string);

        Some(match method {
            "initialize" => self.handle_initialize(id, &params),
            "ping" => jsonrpc_result(id, json!({}), requested_version.as_deref()),
            "tools/list" => self.handle_tools_list(id, requested_version.as_deref()),
            "tools/call" => self.handle_tools_call(id, &params, requested_version.as_deref()),
            other => jsonrpc_error(id, -32601, &format!("Method not found: {other}")),
        })
    }

    fn handle_initialize(&self, id: Value, params: &Value) -> Value {
        let client_ver = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(PROTOCOL_VERSION_LEGACY);
        let negotiated = match client_ver {
            "2026-07-28" | "2025-11-25" | "2025-06-18" | "2025-03-26" | "2024-11-05" => client_ver,
            _ => PROTOCOL_VERSION_LEGACY,
        };
        let result = json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": {
                    "listChanged": false
                }
            },
            "serverInfo": {
                "name": "ferrousdb",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": format!(
                "FerrousDB embedded SQL database (read_only={}). Call 'schema' first to inspect tables, columns, and strict types before querying or mutating.",
                self.read_only
            )
        });
        jsonrpc_result(id, result, None)
    }

    fn handle_tools_list(&self, id: Value, meta_version: Option<&str>) -> Value {
        let tools = json!([
            {
                "name": "schema",
                "description": "Inspect the database schema: tables, columns, strict types, keys, foreign keys, indexes, views, triggers, and row counts.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "table": {
                            "type": "string",
                            "description": "Optional table or view name to filter the schema response."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "query",
                "description": "Run a read-only SELECT (or WITH / EXPLAIN / PRAGMA) query with an automatic row cap.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "sql": {
                            "type": "string",
                            "description": "SQL query to execute."
                        },
                        "max_rows": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": MAX_ALLOWED_ROWS,
                            "default": DEFAULT_MAX_ROWS,
                            "description": "Maximum number of rows to return before truncating."
                        }
                    },
                    "required": ["sql"],
                    "additionalProperties": false
                }
            },
            {
                "name": "execute",
                "description": "Run a single SQL statement (DDL or DML) in one transaction. Refused by the engine when opened read-only.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "sql": {
                            "type": "string",
                            "description": "Single SQL statement to execute."
                        }
                    },
                    "required": ["sql"],
                    "additionalProperties": false
                }
            },
            {
                "name": "explain",
                "description": "Show the FerrousDB cost-based query plan (EXPLAIN QUERY PLAN) for a SELECT statement.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "sql": {
                            "type": "string",
                            "description": "SELECT statement to explain (with or without a leading EXPLAIN QUERY PLAN)."
                        }
                    },
                    "required": ["sql"],
                    "additionalProperties": false
                }
            },
            {
                "name": "preview",
                "description": "Dry-run a SQL statement inside a savepoint, returning row-level changes (old/new values), schema changes as SQL, and any volatile functions, then roll back without persisting.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "sql": {
                            "type": "string",
                            "description": "Single SQL statement to preview."
                        }
                    },
                    "required": ["sql"],
                    "additionalProperties": false
                }
            },
            {
                "name": "history",
                "description": "List recent audited write/DDL steps with step IDs, actor, rows affected, status, and undo availability.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 500,
                            "description": "Maximum number of most-recent entries to return (default 20)."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "undo",
                "description": "Undo recent mutations either by step count (steps), by target audit step ID (step_id), or by named restore point (name, defaulting to 'session_start').",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "steps": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Undo the last N audited write/DDL steps."
                        },
                        "step_id": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Restore to the state immediately before the given audit step ID."
                        },
                        "name": {
                            "type": "string",
                            "description": "Named restore point (defaults to 'session_start' when neither steps nor step_id is given)."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "branch",
                "description": "Create, list, switch, or delete isolated database branches kept beside the database file.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["create", "list", "switch", "delete"],
                            "description": "Branch operation to perform."
                        },
                        "name": {
                            "type": "string",
                            "description": "Branch name (required for create, switch, and delete)."
                        }
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }
            },
            {
                "name": "diff",
                "description": "Compare two branches, returning schema SQL differences and row-level changes (insert/update/delete).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "from": {
                            "type": "string",
                            "description": "Source branch name."
                        },
                        "to": {
                            "type": "string",
                            "description": "Target branch name."
                        }
                    },
                    "required": ["from", "to"],
                    "additionalProperties": false
                }
            },
            {
                "name": "merge_branch",
                "description": "Merge a source branch into the active branch using three-way conflict detection, optionally as a dry-run preview.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "source": {
                            "type": "string",
                            "description": "Source branch name to merge into the active branch."
                        },
                        "strategy": {
                            "type": "string",
                            "enum": ["fail", "ours", "theirs"],
                            "description": "Conflict resolution strategy (defaults to 'fail')."
                        },
                        "preview": {
                            "type": "boolean",
                            "description": "If true, compute conflicts and changes without applying them."
                        }
                    },
                    "required": ["source"],
                    "additionalProperties": false
                }
            }
        ]);

        let result = json!({
            "tools": tools,
            "ttlMs": 300_000,
            "cacheScope": "session"
        });
        jsonrpc_result(id, result, meta_version)
    }

    fn handle_tools_call(
        &mut self,
        id: Value,
        params: &Value,
        meta_version: Option<&str>,
    ) -> Value {
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            return jsonrpc_error(id, -32602, "Invalid params: missing tool 'name'");
        };
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let call_result = match name {
            "schema" => self.tool_schema(&args),
            "query" => self.tool_query(&args),
            "execute" => self.tool_execute(&args),
            "explain" => self.tool_explain(&args),
            "preview" => self.tool_preview(&args),
            "history" => self.tool_history(&args),
            "undo" => self.tool_undo(&args),
            "branch" => self.tool_branch(&args),
            "diff" => self.tool_diff(&args),
            "merge_branch" => self.tool_merge_branch(&args),
            other => {
                let diag = Diagnostic::plain(
                    ErrorCode::NotFound,
                    "UnknownTool",
                    format!("Unknown tool '{other}'"),
                    Some("Call tools/list to see available FerrousDB tools.".to_string()),
                );
                tool_error(diag)
            }
        };

        jsonrpc_result(id, call_result, meta_version)
    }

    fn tool_schema(&self, args: &Value) -> Value {
        let filter = args.get("table").and_then(Value::as_str);
        let snap = match self.conn.schema_snapshot() {
            Ok(s) => s,
            Err(err) => return tool_error(self.conn.diagnose(&err, None)),
        };

        if let Some(target) = filter {
            if !snap.tables.contains_key(target) && !snap.views.contains_key(target) {
                let err = ferrous_db::FerrousDBError::TableNotFound(target.to_string());
                return tool_error(self.conn.diagnose(&err, None));
            }
        }

        let mut table_names: Vec<&String> = snap
            .tables
            .keys()
            .filter(|n| filter.is_none_or(|f| f == n.as_str()))
            .collect();
        table_names.sort_unstable();

        let tables: Vec<Value> = table_names
            .into_iter()
            .map(|name| {
                let t = &snap.tables[name];
                let cols: Vec<Value> = t
                    .columns
                    .iter()
                    .map(|c| {
                        let mut flags = Vec::new();
                        let mut fk = Value::Null;
                        let mut default_val = Value::Null;
                        let mut generated = Value::Null;
                        for con in &c.constraints {
                            match con {
                                Constraint::PrimaryKey => flags.push("PRIMARY KEY"),
                                Constraint::AutoIncrement => flags.push("AUTOINCREMENT"),
                                Constraint::NotNull => flags.push("NOT NULL"),
                                Constraint::Unique => flags.push("UNIQUE"),
                                Constraint::Check(expr) => {
                                    let _ = expr;
                                    flags.push("CHECK");
                                }
                                Constraint::Default(v) => default_val = json!(v.to_string()),
                                Constraint::DefaultExpression(e) => default_val = json!(e),
                                Constraint::ForeignKey(r) => {
                                    fk = json!({
                                        "table": r.table,
                                        "column": r.column,
                                    });
                                }
                                Constraint::Generated(e) => {
                                    generated = json!({ "storage": "STORED", "expr": e });
                                }
                                Constraint::Virtual(e) => {
                                    generated = json!({ "storage": "VIRTUAL", "expr": e });
                                }
                            }
                        }
                        let mut col_obj = json!({
                            "name": c.name,
                            "type": c.data_type,
                        });
                        if !flags.is_empty() {
                            col_obj["constraints"] = json!(flags);
                        }
                        if !fk.is_null() {
                            col_obj["references"] = fk;
                        }
                        if !default_val.is_null() {
                            col_obj["default"] = default_val;
                        }
                        if !generated.is_null() {
                            col_obj["generated"] = generated;
                        }
                        col_obj
                    })
                    .collect();

                let mut table_indexes: Vec<Value> = snap
                    .indexes
                    .values()
                    .filter(|idx| idx.table == t.name)
                    .map(|idx| {
                        json!({
                            "name": idx.name,
                            "on": idx.on_sql(),
                            "type": format!("{:?}", idx.index_type),
                            "unique": idx.unique,
                        })
                    })
                    .collect();
                table_indexes.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));

                let mut table_obj = json!({
                    "name": t.name,
                    "row_count": t.row_count,
                    "columns": cols,
                });
                if !table_indexes.is_empty() {
                    table_obj["indexes"] = json!(table_indexes);
                }
                if !t.constraints.is_empty() {
                    let tcons: Vec<String> = t.constraints.iter().map(|c| c.to_sql()).collect();
                    table_obj["table_constraints"] = json!(tcons);
                }
                table_obj
            })
            .collect();

        let mut view_names: Vec<&String> = snap
            .views
            .keys()
            .filter(|n| filter.is_none_or(|f| f == n.as_str()))
            .collect();
        view_names.sort_unstable();
        let views: Vec<Value> = view_names
            .into_iter()
            .map(|n| {
                let v = &snap.views[n];
                json!({
                    "name": v.name,
                    "columns": v.columns,
                    "sql": v.to_sql(),
                })
            })
            .collect();

        let mut trigger_names: Vec<&String> = snap
            .triggers
            .keys()
            .filter(|n| filter.is_none_or(|f| snap.triggers[*n].table == f))
            .collect();
        trigger_names.sort_unstable();
        let triggers: Vec<Value> = trigger_names
            .into_iter()
            .map(|n| {
                let tr = &snap.triggers[n];
                json!({
                    "name": tr.name,
                    "table": tr.table,
                    "sql": tr.to_sql(),
                })
            })
            .collect();

        let mut payload = json!({
            "read_only": self.read_only,
            "tables": tables,
        });
        if let Some(path) = &self.db_path {
            payload["database"] = json!(path.display().to_string());
        }
        if !views.is_empty() {
            payload["views"] = json!(views);
        }
        if !triggers.is_empty() {
            payload["triggers"] = json!(triggers);
        }
        tool_ok(payload)
    }

    fn tool_query(&self, args: &Value) -> Value {
        let Some(sql) = args.get("sql").and_then(Value::as_str) else {
            return tool_error(Diagnostic::plain(
                ErrorCode::Syntax,
                "InvalidArguments",
                "Missing required argument 'sql'",
                Some("Pass {\"sql\": \"SELECT ...\"} to the query tool.".to_string()),
            ));
        };
        let max_rows = args
            .get("max_rows")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(1, MAX_ALLOWED_ROWS))
            .unwrap_or(DEFAULT_MAX_ROWS);

        match self.conn.query(sql) {
            Ok(rs) => {
                let total_rows = rs.rows.len();
                let truncated = total_rows > max_rows;
                let kept_rows: Vec<Vec<Value>> = rs
                    .rows
                    .iter()
                    .take(max_rows)
                    .map(|row| row.iter().map(datatype_to_json).collect())
                    .collect();
                let columns = columns_json(&rs);
                let mut payload = json!({
                    "columns": columns,
                    "rows": kept_rows,
                    "row_count": kept_rows.len(),
                    "total_rows": total_rows,
                    "truncated": truncated,
                });
                if truncated {
                    payload["note"] = json!(format!(
                        "Result truncated to {max_rows} of {total_rows} rows; add a LIMIT/OFFSET clause or increase max_rows to inspect more."
                    ));
                }
                tool_ok(payload)
            }
            Err(err) => tool_error(self.conn.diagnose(&err, Some(sql))),
        }
    }

    fn tool_execute(&mut self, args: &Value) -> Value {
        let Some(sql) = args.get("sql").and_then(Value::as_str) else {
            return tool_error(Diagnostic::plain(
                ErrorCode::Syntax,
                "InvalidArguments",
                "Missing required argument 'sql'",
                Some("Pass {\"sql\": \"...\"} to the execute tool.".to_string()),
            ));
        };
        // One call = one transaction. If a previous call somehow left a transaction open,
        // ensure we do not leak state across stateless MCP calls.
        let result = self.conn.execute(sql);
        match result {
            Ok(QueryOutput::Rows(rs)) => {
                let total_rows = rs.rows.len();
                let truncated = total_rows > DEFAULT_MAX_ROWS;
                let kept_rows: Vec<Vec<Value>> = rs
                    .rows
                    .iter()
                    .take(DEFAULT_MAX_ROWS)
                    .map(|row| row.iter().map(datatype_to_json).collect())
                    .collect();
                let mut payload = json!({
                    "kind": "query",
                    "columns": columns_json(&rs),
                    "rows": kept_rows,
                    "row_count": kept_rows.len(),
                    "total_rows": total_rows,
                    "truncated": truncated,
                });
                if truncated {
                    payload["note"] = json!(format!(
                        "Result truncated to {DEFAULT_MAX_ROWS} of {total_rows} rows."
                    ));
                }
                tool_ok(payload)
            }
            Ok(QueryOutput::Affected { rows, message }) => tool_ok(json!({
                "kind": "affected",
                "rows_affected": rows,
                "message": message,
            })),
            Ok(QueryOutput::Done(message)) => tool_ok(json!({
                "kind": "done",
                "message": message,
            })),
            Err(err) => tool_error(self.conn.diagnose(&err, Some(sql))),
        }
    }

    fn tool_explain(&self, args: &Value) -> Value {
        let Some(sql) = args.get("sql").and_then(Value::as_str) else {
            return tool_error(Diagnostic::plain(
                ErrorCode::Syntax,
                "InvalidArguments",
                "Missing required argument 'sql'",
                Some("Pass {\"sql\": \"SELECT ...\"} to the explain tool.".to_string()),
            ));
        };
        let trimmed = sql.trim();
        let explain_sql = if trimmed
            .get(..18)
            .is_some_and(|p| p.eq_ignore_ascii_case("EXPLAIN QUERY PLAN"))
        {
            trimmed.to_string()
        } else {
            format!("EXPLAIN QUERY PLAN {trimmed}")
        };
        match self.conn.query(&explain_sql) {
            Ok(rs) => {
                let rows: Vec<Vec<Value>> = rs
                    .rows
                    .iter()
                    .map(|row| row.iter().map(datatype_to_json).collect())
                    .collect();
                tool_ok(json!({
                    "columns": columns_json(&rs),
                    "rows": rows,
                    "plan": rs.to_string(),
                }))
            }
            Err(err) => tool_error(self.conn.diagnose(&err, Some(&explain_sql))),
        }
    }

    fn tool_preview(&mut self, args: &Value) -> Value {
        let Some(sql) = args.get("sql").and_then(Value::as_str) else {
            return tool_error(Diagnostic::plain(
                ErrorCode::Syntax,
                "InvalidArguments",
                "Missing required argument 'sql'",
                Some("Pass {\"sql\": \"...\"} to the preview tool.".to_string()),
            ));
        };
        match self.conn.preview(sql) {
            Ok(preview) => match serde_json::to_value(&preview) {
                Ok(val) => tool_ok(val),
                Err(err) => tool_error(Diagnostic::plain(
                    ErrorCode::Internal,
                    "SerializationError",
                    err.to_string(),
                    None,
                )),
            },
            Err(err) => tool_error(self.conn.diagnose(&err, Some(sql))),
        }
    }

    fn tool_history(&self, args: &Value) -> Value {
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).clamp(1, 500))
            .or(Some(20));
        match self.conn.audit_history(limit) {
            Ok(entries) => tool_ok(json!({ "entries": entries })),
            Err(err) => tool_error(self.conn.diagnose(&err, None)),
        }
    }

    fn tool_undo(&mut self, args: &Value) -> Value {
        if let Some(step_id) = args.get("step_id").and_then(Value::as_u64) {
            return match self.conn.undo_to(step_id) {
                Ok(entry) => tool_ok(json!({
                    "mode": "step_id",
                    "undone_step": entry,
                })),
                Err(err) => tool_error(self.conn.diagnose(&err, None)),
            };
        }
        if let Some(steps) = args.get("steps").and_then(Value::as_u64) {
            return match self.conn.undo_steps(steps as usize) {
                Ok(entry) => tool_ok(json!({
                    "mode": "steps",
                    "steps": steps,
                    "undone_step": entry,
                })),
                Err(err) => tool_error(self.conn.diagnose(&err, None)),
            };
        }
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(SESSION_RESTORE_POINT);
        match self.conn.restore_to(name) {
            Ok(()) => tool_ok(json!({
                "restored_to": name,
                "session_restore_point": self.has_session_restore_point,
            })),
            Err(err) => tool_error(self.conn.diagnose(&err, None)),
        }
    }

    fn tool_branch(&mut self, args: &Value) -> Value {
        let Some(action) = args.get("action").and_then(Value::as_str) else {
            return tool_error(Diagnostic::plain(
                ErrorCode::Syntax,
                "InvalidArguments",
                "Missing required argument 'action'",
                Some("Pass action: 'create', 'list', 'switch', or 'delete'.".to_string()),
            ));
        };
        let name = args.get("name").and_then(Value::as_str);
        match action {
            "list" => match self.conn.branch_list() {
                Ok(branches) => tool_ok(json!({ "branches": branches })),
                Err(err) => tool_error(self.conn.diagnose(&err, None)),
            },
            "create" => {
                let Some(name) = name else {
                    return tool_error(Diagnostic::plain(
                        ErrorCode::Syntax,
                        "InvalidArguments",
                        "Missing required argument 'name' for branch create",
                        None,
                    ));
                };
                match self.conn.branch_create(name) {
                    Ok(branch) => tool_ok(json!({ "branch": branch })),
                    Err(err) => tool_error(self.conn.diagnose(&err, None)),
                }
            }
            "switch" => {
                let Some(name) = name else {
                    return tool_error(Diagnostic::plain(
                        ErrorCode::Syntax,
                        "InvalidArguments",
                        "Missing required argument 'name' for branch switch",
                        None,
                    ));
                };
                match self.conn.branch_switch(name) {
                    Ok(branch) => tool_ok(json!({ "branch": branch })),
                    Err(err) => tool_error(self.conn.diagnose(&err, None)),
                }
            }
            "delete" => {
                let Some(name) = name else {
                    return tool_error(Diagnostic::plain(
                        ErrorCode::Syntax,
                        "InvalidArguments",
                        "Missing required argument 'name' for branch delete",
                        None,
                    ));
                };
                match self.conn.branch_delete(name) {
                    Ok(()) => tool_ok(json!({ "deleted": name })),
                    Err(err) => tool_error(self.conn.diagnose(&err, None)),
                }
            }
            other => tool_error(Diagnostic::plain(
                ErrorCode::Syntax,
                "InvalidArguments",
                format!("Unknown branch action '{other}'"),
                Some("Use one of: 'create', 'list', 'switch', or 'delete'.".to_string()),
            )),
        }
    }

    fn tool_diff(&self, args: &Value) -> Value {
        let Some(from) = args.get("from").and_then(Value::as_str) else {
            return tool_error(Diagnostic::plain(
                ErrorCode::Syntax,
                "InvalidArguments",
                "Missing required argument 'from'",
                None,
            ));
        };
        let Some(to) = args.get("to").and_then(Value::as_str) else {
            return tool_error(Diagnostic::plain(
                ErrorCode::Syntax,
                "InvalidArguments",
                "Missing required argument 'to'",
                None,
            ));
        };
        match self.conn.branch_diff(from, to) {
            Ok(diff) => match serde_json::to_value(&diff) {
                Ok(v) => tool_ok(v),
                Err(err) => tool_error(Diagnostic::plain(
                    ErrorCode::Internal,
                    "SerializationError",
                    err.to_string(),
                    None,
                )),
            },
            Err(err) => tool_error(self.conn.diagnose(&err, None)),
        }
    }

    fn tool_merge_branch(&mut self, args: &Value) -> Value {
        let Some(source) = args.get("source").and_then(Value::as_str) else {
            return tool_error(Diagnostic::plain(
                ErrorCode::Syntax,
                "InvalidArguments",
                "Missing required argument 'source'",
                Some("Pass {\"source\": \"branch_name\"} to merge_branch.".to_string()),
            ));
        };
        let strategy = match args
            .get("strategy")
            .and_then(Value::as_str)
            .unwrap_or("fail")
        {
            "fail" => MergeStrategy::Fail,
            "ours" => MergeStrategy::Ours,
            "theirs" => MergeStrategy::Theirs,
            other => {
                return tool_error(Diagnostic::plain(
                    ErrorCode::Syntax,
                    "InvalidArguments",
                    format!("Unknown merge strategy '{other}'"),
                    Some("Use one of: 'fail', 'ours', or 'theirs'.".to_string()),
                ));
            }
        };
        let preview = args
            .get("preview")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        match self.conn.branch_merge(source, strategy, preview) {
            Ok(report) => match serde_json::to_value(&report) {
                Ok(v) => tool_ok(v),
                Err(err) => tool_error(Diagnostic::plain(
                    ErrorCode::Internal,
                    "SerializationError",
                    err.to_string(),
                    None,
                )),
            },
            Err(err) => tool_error(self.conn.diagnose(&err, None)),
        }
    }
}

fn jsonrpc_result(id: Value, mut result: Value, meta_version: Option<&str>) -> Value {
    if let Some(ver) = meta_version {
        if let Some(obj) = result.as_object_mut() {
            obj.insert(
                "_meta".to_string(),
                json!({ "io.modelcontextprotocol/protocolVersion": ver }),
            );
        }
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn parse_error(err: &serde_json::Error) -> Value {
    jsonrpc_error(Value::Null, -32700, &format!("Parse error: {err}"))
}

fn jsonrpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

fn tool_ok(payload: Value) -> Value {
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    json!({
        "content": [
            { "type": "text", "text": text }
        ],
        "isError": false,
    })
}

fn tool_error(diag: Diagnostic) -> Value {
    json!({
        "content": [
            { "type": "text", "text": diag.to_json() }
        ],
        "isError": true,
    })
}

fn columns_json(rs: &ResultSet) -> Vec<Value> {
    rs.columns
        .iter()
        .enumerate()
        .map(|(idx, name)| {
            let ty = rs
                .rows
                .iter()
                .find_map(|row| row.get(idx).and_then(|c| c.as_ref()))
                .map(|val| match val {
                    DataType::Integer(_) => "INTEGER",
                    DataType::Real(_) => "REAL",
                    DataType::Text(_) => "TEXT",
                    DataType::Boolean(_) => "BOOLEAN",
                    DataType::Blob(_) => "BLOB",
                })
                .unwrap_or("NULL");
            json!({ "name": name, "type": ty })
        })
        .collect()
}

fn datatype_to_json(cell: &Option<DataType>) -> Value {
    match cell {
        None => Value::Null,
        Some(DataType::Integer(v)) => json!(v),
        Some(DataType::Real(v)) => json!(v.get()),
        Some(DataType::Text(s)) => json!(s),
        Some(DataType::Boolean(b)) => json!(b),
        Some(DataType::Blob(bytes)) => json!(bytes.as_ref()),
    }
}
