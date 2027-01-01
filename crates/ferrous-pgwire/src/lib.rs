//! Zero-dependency PostgreSQL Wire Protocol v3.0 server for FerrousDB.
//!
//! Exposes any FerrousDB [`Database`] over TCP using standard PostgreSQL v3
//! Simple Query (`Q`) and Extended Query (`P`/`B`/`D`/`E`/`C`/`S`) messages,
//! translating `$1, $2` placeholders to FerrousDB `?1, ?2` bindings and mapping
//! FerrousDB [`Diagnostic`] errors + hints to PostgreSQL `ErrorResponse`
//! (`SQLSTATE` + `M` message + `H` hint).
//!
//! Every client connection gets its own [`Connection`] with the configured
//! [`ExecutionLimits`], enforcing engine-level safety uniformly across CLI,
//! MCP, and `pgwire`.

use std::{
    collections::{hash_map::RandomState, HashMap},
    hash::{BuildHasher, Hasher},
    io::{self, BufReader, BufWriter, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicI32, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
    thread,
};

use ferrous_db::{
    Connection, DataType, Database, Diagnostic, ExecutionLimits, InterruptHandle, Output, Param,
    ResultSet,
};

const PG_PROTOCOL_V3: u32 = 196_608; // 3.0
const PG_SSL_REQUEST: u32 = 80_877_103;
const PG_CANCEL_REQUEST: u32 = 80_877_102;

// PostgreSQL type OIDs
const OID_BOOL: i32 = 16;
const OID_BYTEA: i32 = 17;
const OID_INT8: i32 = 20;
const OID_TEXT: i32 = 25;
const OID_FLOAT8: i32 = 701;

/// Configuration for [`PgWireServer`].
#[derive(Debug, Clone)]
pub struct PgWireConfig {
    pub limits: ExecutionLimits,
    pub database_name: String,
    pub enable_audit: bool,
}

impl Default for PgWireConfig {
    fn default() -> Self {
        Self {
            limits: ExecutionLimits::default(),
            database_name: "ferrousdb".to_string(),
            enable_audit: true,
        }
    }
}

/// Multi-connection PostgreSQL v3 wire-protocol server backed by a [`Database`].
pub struct PgWireServer {
    db: Database,
    listener: TcpListener,
    config: PgWireConfig,
    shutdown: Arc<AtomicBool>,
    sessions: Arc<Sessions>,
}

/// The sessions that are open, for a `CancelRequest` to find the one it names.
/// It comes in a connection of its own, with the two numbers that the session
/// was given when it started.
#[derive(Default)]
struct Sessions {
    last: AtomicI32,
    open: Mutex<HashMap<i32, (i32, InterruptHandle)>>,
}

impl Sessions {
    fn open(&self) -> MutexGuard<'_, HashMap<i32, (i32, InterruptHandle)>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a session. It is there until what this gives is dropped.
    fn add(self: &Arc<Self>, handle: InterruptHandle) -> Session {
        let id = self.last.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        // The keys of a `RandomState` are random, and so is what it makes of
        // any number for who does not know them.
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_i32(id);
        let secret = hasher.finish() as i32;
        self.open().insert(id, (secret, handle));
        Session {
            sessions: Arc::clone(self),
            id,
            secret,
        }
    }

    /// Stops what the session with these numbers is running. Nothing is said
    /// of whether there is one, as in PostgreSQL.
    fn cancel(&self, id: i32, secret: i32) {
        if let Some((of_session, handle)) = self.open().get(&id) {
            if *of_session == secret {
                handle.interrupt();
            }
        }
    }
}

struct Session {
    sessions: Arc<Sessions>,
    id: i32,
    secret: i32,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.sessions.open().remove(&self.id);
    }
}

impl PgWireServer {
    /// Binds a TCP listener on `addr` (e.g. `"127.0.0.1:5432"` or `"127.0.0.1:0"`).
    pub fn bind(db: Database, addr: &str, config: PgWireConfig) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        Ok(Self {
            db,
            listener,
            config,
            shutdown: Arc::new(AtomicBool::new(false)),
            sessions: Arc::default(),
        })
    }

    /// Returns the actual bound local socket address (useful when binding port `0`).
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// Returns a handle that can signal the accept loop to stop.
    pub fn shutdown_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown)
    }

    /// Accepts and serves incoming PostgreSQL client connections until shutdown.
    pub fn serve(&self) -> io::Result<()> {
        for incoming in self.listener.incoming() {
            if self.shutdown.load(Ordering::Relaxed) {
                break;
            }
            let stream = match incoming {
                Ok(s) => s,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                Err(err) => return Err(err),
            };
            let db = self.db.clone();
            let cfg = self.config.clone();
            let sessions = Arc::clone(&self.sessions);
            thread::spawn(move || {
                let _ = handle_client(stream, db, cfg, &sessions);
            });
        }
        Ok(())
    }

    /// Serves a single accepted connection synchronously (handy for tests).
    pub fn serve_one(&self) -> io::Result<()> {
        let (stream, _) = self.listener.accept()?;
        handle_client(stream, self.db.clone(), self.config.clone(), &self.sessions)
    }
}

struct PreparedStmt {
    sql: String,
    param_types: Vec<i32>,
}

struct Portal {
    sql: String,
    params: Vec<Param>,
}

fn handle_client(
    stream: TcpStream,
    db: Database,
    cfg: PgWireConfig,
    sessions: &Arc<Sessions>,
) -> io::Result<()> {
    let _ = stream.set_nodelay(true);
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = BufWriter::new(stream);

    // 1. Startup / SSL negotiation loop.
    let mut client_db = cfg.database_name.clone();
    let mut asked_timeout = None;
    loop {
        let mut len_buf = [0u8; 4];
        if reader.read_exact(&mut len_buf).is_err() {
            return Ok(());
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if !(8..=65536).contains(&len) {
            return Ok(());
        }
        let mut body = vec![0u8; len - 4];
        reader.read_exact(&mut body)?;
        let code = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);

        if code == PG_SSL_REQUEST {
            writer.write_all(b"N")?;
            writer.flush()?;
            continue;
        }
        if code == PG_CANCEL_REQUEST {
            let mut at = 4;
            if let (Some(id), Some(secret)) = (read_i32(&body, &mut at), read_i32(&body, &mut at)) {
                sessions.cancel(id, secret);
            }
            return Ok(());
        }
        if code != PG_PROTOCOL_V3 {
            send_error(
                &mut writer,
                "0A000",
                "Unsupported PostgreSQL protocol version",
                None,
            )?;
            writer.flush()?;
            return Ok(());
        }
        // Parse null-terminated key/value startup parameters.
        let parts: Vec<&str> = body[4..]
            .split(|&b| b == 0)
            .filter_map(|s| std::str::from_utf8(s).ok())
            .collect();
        for pair in parts.chunks(2) {
            if pair.len() == 2 && pair[0] == "database" && !pair[1].is_empty() {
                client_db = pair[1].to_string();
            }
            // Some drivers ask for it here, and not in a SET.
            if pair.len() == 2 && pair[0] == STATEMENT_TIMEOUT {
                asked_timeout = Some(pair[1].to_string());
            }
        }
        break;
    }

    let mut conn = db.connect_with_limits(cfg.limits.clone());
    if let Some(asked) = asked_timeout {
        if let Err(refused) = set_statement_timeout(&mut conn, &asked, cfg.limits.timeout_ms) {
            refused.send(&mut writer)?;
            writer.flush()?;
            return Ok(());
        }
    }
    let session = sessions.add(conn.interrupt_handle());

    // 2. Send startup handshake messages.
    send_auth_ok(&mut writer)?;
    send_param_status(&mut writer, "server_version", "16.0 (FerrousDB)")?;
    send_param_status(&mut writer, "server_encoding", "UTF8")?;
    send_param_status(&mut writer, "client_encoding", "UTF8")?;
    send_param_status(&mut writer, "standard_conforming_strings", "on")?;
    send_param_status(&mut writer, "DateStyle", "ISO, MDY")?;
    send_param_status(&mut writer, "TimeZone", "UTC")?;
    send_backend_key(&mut writer, session.id, session.secret)?;
    send_ready(&mut writer, b'I')?;
    writer.flush()?;

    if cfg.enable_audit && cfg.limits.allow_write {
        conn.enable_audit("pgwire", 50);
    }

    let mut statements: HashMap<String, PreparedStmt> = HashMap::new();
    let mut portals: HashMap<String, Portal> = HashMap::new();

    // 3. Main message loop.
    loop {
        let mut tag_buf = [0u8; 1];
        if reader.read_exact(&mut tag_buf).is_err() {
            break;
        }
        let tag = tag_buf[0];
        let mut len_buf = [0u8; 4];
        reader.read_exact(&mut len_buf)?;
        let len = u32::from_be_bytes(len_buf) as usize;
        if !(4..=32 * 1024 * 1024).contains(&len) {
            break;
        }
        let mut payload = vec![0u8; len - 4];
        if !payload.is_empty() {
            reader.read_exact(&mut payload)?;
        }

        match tag {
            b'X' => break, // Terminate
            b'Q' => {
                // Simple Query
                let query = cstr_at(&payload, 0).0;
                let most = cfg.limits.timeout_ms;
                handle_simple_query(&mut conn, &client_db, most, query, &mut writer)?;
                send_ready(&mut writer, tx_status(&conn))?;
                writer.flush()?;
            }
            b'P' => {
                // Parse: name\0 query\0 int16 num_params [int32 oid]...
                let (name, pos) = cstr_at(&payload, 0);
                let (raw_sql, pos) = cstr_at(&payload, pos);
                let mut param_types = Vec::new();
                if pos + 2 <= payload.len() {
                    let count = u16::from_be_bytes([payload[pos], payload[pos + 1]]) as usize;
                    let mut p = pos + 2;
                    for _ in 0..count {
                        if p + 4 <= payload.len() {
                            param_types.push(i32::from_be_bytes([
                                payload[p],
                                payload[p + 1],
                                payload[p + 2],
                                payload[p + 3],
                            ]));
                            p += 4;
                        }
                    }
                }
                let translated = translate_pg_placeholders(raw_sql);
                statements.insert(
                    name.to_string(),
                    PreparedStmt {
                        sql: translated,
                        param_types,
                    },
                );
                send_frame(&mut writer, b'1', &[])?; // ParseComplete
            }
            b'B' => {
                // Bind: portal\0 stmt\0 format_codes params result_formats
                let (portal_name, pos) = cstr_at(&payload, 0);
                let (stmt_name, mut pos) = cstr_at(&payload, pos);
                let Some(stmt) = statements.get(stmt_name) else {
                    send_error(
                        &mut writer,
                        "26000",
                        &format!("prepared statement \"{stmt_name}\" does not exist"),
                        None,
                    )?;
                    continue;
                };
                // Parameter format codes
                let fmt_count = read_u16(&payload, &mut pos).unwrap_or(0) as usize;
                let mut fmts = Vec::with_capacity(fmt_count);
                for _ in 0..fmt_count {
                    fmts.push(read_u16(&payload, &mut pos).unwrap_or(0));
                }
                // Parameter values
                let val_count = read_u16(&payload, &mut pos).unwrap_or(0) as usize;
                let mut bound_params = Vec::with_capacity(val_count);
                for idx in 0..val_count {
                    let vlen = read_i32(&payload, &mut pos).unwrap_or(-1);
                    if vlen < 0 {
                        bound_params.push(Param::NULL);
                    } else {
                        let n = vlen as usize;
                        let end = (pos + n).min(payload.len());
                        let raw = &payload[pos..end];
                        pos = end;
                        let oid = stmt.param_types.get(idx).copied().unwrap_or(0);
                        let is_binary = fmts
                            .get(idx)
                            .or_else(|| if fmts.len() == 1 { fmts.first() } else { None })
                            .copied()
                            .unwrap_or(0)
                            == 1;
                        bound_params.push(decode_pg_param(raw, oid, is_binary));
                    }
                }
                portals.insert(
                    portal_name.to_string(),
                    Portal {
                        sql: stmt.sql.clone(),
                        params: bound_params,
                    },
                );
                send_frame(&mut writer, b'2', &[])?; // BindComplete
            }
            b'D' => {
                // Describe: 'S' or 'P' + name\0
                if payload.is_empty() {
                    continue;
                }
                let kind = payload[0];
                let (name, _) = cstr_at(&payload, 1);
                if kind == b'S' {
                    if let Some(stmt) = statements.get(name) {
                        // ParameterDescription ('t')
                        let mut pbuf = Vec::new();
                        pbuf.extend_from_slice(&(stmt.param_types.len() as u16).to_be_bytes());
                        for &oid in &stmt.param_types {
                            pbuf.extend_from_slice(&oid.to_be_bytes());
                        }
                        send_frame(&mut writer, b't', &pbuf)?;
                    }
                }
                // Defer RowDescription to Execute for simplicity unless empty.
                send_frame(&mut writer, b'n', &[])?; // NoData
            }
            b'E' => {
                // Execute: portal\0 max_rows(i32)
                let (portal_name, _) = cstr_at(&payload, 0);
                if let Some(portal) = portals.get(portal_name) {
                    execute_one(
                        &mut conn,
                        &client_db,
                        cfg.limits.timeout_ms,
                        &portal.sql,
                        &portal.params,
                        &mut writer,
                    )?;
                } else {
                    send_error(
                        &mut writer,
                        "34000",
                        &format!("portal \"{portal_name}\" does not exist"),
                        None,
                    )?;
                }
            }
            b'C' => {
                // Close
                if !payload.is_empty() {
                    let kind = payload[0];
                    let (name, _) = cstr_at(&payload, 1);
                    if kind == b'S' {
                        statements.remove(name);
                    } else if kind == b'P' {
                        portals.remove(name);
                    }
                }
                send_frame(&mut writer, b'3', &[])?; // CloseComplete
            }
            b'H' => {
                // Flush
                writer.flush()?;
            }
            b'S' => {
                // Sync
                send_ready(&mut writer, tx_status(&conn))?;
                writer.flush()?;
            }
            _ => {
                send_error(
                    &mut writer,
                    "0A000",
                    &format!("Unsupported pgwire message type '{}'", tag as char),
                    None,
                )?;
                send_ready(&mut writer, tx_status(&conn))?;
                writer.flush()?;
            }
        }
    }
    Ok(())
}

fn tx_status(conn: &Connection) -> u8 {
    if conn.in_transaction() {
        b'T'
    } else {
        b'I'
    }
}

fn handle_simple_query(
    conn: &mut Connection,
    client_db: &str,
    most_timeout: Option<u64>,
    query: &str,
    writer: &mut impl Write,
) -> io::Result<()> {
    let stmts = split_sql_statements(query);
    if stmts.is_empty() {
        send_frame(writer, b'I', &[])?; // EmptyQueryResponse
        return Ok(());
    }
    for stmt in stmts {
        let translated = translate_pg_placeholders(&stmt);
        if !execute_one(conn, client_db, most_timeout, &translated, &[], writer)? {
            break;
        }
    }
    Ok(())
}

/// Runs one statement (or Postgres handshake shim), returning `false` if it errored.
/// `most_timeout` is the time limit that the server was started with.
fn execute_one(
    conn: &mut Connection,
    client_db: &str,
    most_timeout: Option<u64>,
    sql: &str,
    params: &[Param],
    writer: &mut impl Write,
) -> io::Result<bool> {
    let trimmed = sql.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() {
        send_frame(writer, b'I', &[])?;
        return Ok(true);
    }

    if let Some(done) = handle_statement_timeout(conn, trimmed, most_timeout) {
        match done {
            Ok(Some(rs)) => {
                send_result_set(writer, &rs)?;
                send_command_complete(writer, "SHOW")?;
            }
            Ok(None) => send_command_complete(writer, "SET")?,
            Err(refused) => {
                refused.send(writer)?;
                return Ok(false);
            }
        }
        return Ok(true);
    }

    // Lightweight PostgreSQL driver compatibility shims (SET / SHOW / version() / current_schema()).
    if let Some(shim_out) = handle_pg_compat_shim(trimmed, client_db) {
        match shim_out {
            Output::Rows(rs) => {
                send_result_set(writer, &rs)?;
                send_command_complete(writer, &format!("SELECT {}", rs.rows.len()))?;
            }
            Output::Done(tag) => send_command_complete(writer, &tag)?,
            Output::Affected { rows, .. } => {
                send_command_complete(writer, &format!("OK {rows}"))?;
            }
        }
        return Ok(true);
    }

    let res = if params.is_empty() {
        conn.execute(trimmed)
    } else {
        conn.execute_with(trimmed, params.iter().cloned())
    };

    match res {
        Ok(Output::Rows(rs)) => {
            send_result_set(writer, &rs)?;
            send_command_complete(writer, &format!("SELECT {}", rs.rows.len()))?;
            Ok(true)
        }
        Ok(Output::Affected { rows, .. }) => {
            let verb = trimmed
                .split_whitespace()
                .next()
                .unwrap_or("OK")
                .to_ascii_uppercase();
            let tag = match verb.as_str() {
                "INSERT" | "REPLACE" => format!("INSERT 0 {rows}"),
                "UPDATE" => format!("UPDATE {rows}"),
                "DELETE" => format!("DELETE {rows}"),
                _ => format!("{verb} {rows}"),
            };
            send_command_complete(writer, &tag)?;
            Ok(true)
        }
        Ok(Output::Done(_)) => {
            let verb = trimmed
                .split_whitespace()
                .next()
                .unwrap_or("OK")
                .to_ascii_uppercase();
            send_command_complete(writer, &verb)?;
            Ok(true)
        }
        Err(err) => {
            let diag = conn.diagnose(&err, Some(trimmed));
            let sqlstate = diagnostic_sqlstate(&diag);
            send_error(writer, sqlstate, &diag.message, diag.hint.as_deref())?;
            Ok(false)
        }
    }
}

/// The setting of PostgreSQL that is [`ExecutionLimits::timeout_ms`] here.
const STATEMENT_TIMEOUT: &str = "statement_timeout";

/// A `SET` that is refused, with what it can be instead.
struct Refused {
    sqlstate: &'static str,
    message: String,
    hint: String,
}

impl Refused {
    fn send(&self, writer: &mut impl Write) -> io::Result<()> {
        send_error(writer, self.sqlstate, &self.message, Some(&self.hint))
    }
}

/// Runs a `SET`, `RESET` or `SHOW` of `statement_timeout`, if `sql` is one,
/// and gives the row of a `SHOW`.
fn handle_statement_timeout(
    conn: &mut Connection,
    sql: &str,
    most: Option<u64>,
) -> Option<Result<Option<ResultSet>, Refused>> {
    let spaced = sql.replace('=', " = ");
    let words: Vec<&str> = spaced.split_whitespace().collect();
    let is = |at: usize, word: &str| words.get(at).is_some_and(|w| w.eq_ignore_ascii_case(word));
    if is(0, "SHOW") && is(1, STATEMENT_TIMEOUT) && words.len() == 2 {
        let ms = conn.limits().timeout_ms.unwrap_or(0);
        let text = if ms == 0 {
            ms.to_string()
        } else {
            format!("{ms}ms")
        };
        return Some(Ok(Some(ResultSet {
            columns: vec![STATEMENT_TIMEOUT.to_string()],
            rows: vec![vec![Some(DataType::Text(text))]],
        })));
    }
    if is(0, "RESET") && is(1, STATEMENT_TIMEOUT) && words.len() == 2 {
        set_timeout(conn, most);
        return Some(Ok(None));
    }
    if !is(0, "SET") {
        return None;
    }
    let scoped = is(1, "SESSION") || is(1, "LOCAL");
    let name = 1 + usize::from(scoped);
    if !is(name, STATEMENT_TIMEOUT) {
        return None;
    }
    if is(1, "LOCAL") {
        return Some(Err(Refused {
            sqlstate: "0A000",
            message: "SET LOCAL statement_timeout is not supported".to_string(),
            hint: "Use SET statement_timeout, and RESET statement_timeout after it.".to_string(),
        }));
    }
    let asked = match is(name + 1, "=") || is(name + 1, "TO") {
        true => words[name + 2..].join(" "),
        false => String::new(),
    };
    if asked.eq_ignore_ascii_case("DEFAULT") {
        set_timeout(conn, most);
        return Some(Ok(None));
    }
    Some(set_statement_timeout(conn, &asked, most).map(|()| None))
}

/// Gives the statements of a session as long as `asked` says, which cannot be
/// longer than `most`, the time that whoever started the server gives them.
fn set_statement_timeout(
    conn: &mut Connection,
    asked: &str,
    most: Option<u64>,
) -> Result<(), Refused> {
    let ms = timeout_in_ms(asked).ok_or_else(|| Refused {
        sqlstate: "22023",
        message: format!("invalid value for statement_timeout: {asked}"),
        hint: "Use a number of milliseconds, or text such as '500ms', '30s' or '5min'. \
               0 is no limit."
            .to_string(),
    })?;
    // 0 is no limit, as in PostgreSQL.
    let asked = (ms > 0).then_some(ms);
    if let Some(most) = most {
        if asked.is_none_or(|asked| asked > most) {
            return Err(Refused {
                sqlstate: "42501",
                message: format!(
                    "statement_timeout cannot be more than the {most} ms that the server allows"
                ),
                hint: format!(
                    "Use a value from 1 to {most}, or start the server with a higher --timeout."
                ),
            });
        }
    }
    set_timeout(conn, asked);
    Ok(())
}

fn set_timeout(conn: &mut Connection, timeout_ms: Option<u64>) {
    let mut limits = conn.limits().clone();
    limits.timeout_ms = timeout_ms;
    conn.set_limits(limits);
}

/// The milliseconds in `text`, a number with or without a unit, which may be
/// in quotes.
fn timeout_in_ms(text: &str) -> Option<u64> {
    let text = text.trim();
    let quoted = text.strip_prefix('\'').and_then(|t| t.strip_suffix('\''));
    let text = quoted.unwrap_or(text).trim();
    let digits = text.trim_end_matches(|c: char| !c.is_ascii_digit());
    let times = match text[digits.len()..].trim() {
        "" | "ms" => 1,
        "s" => 1_000,
        "min" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    digits.parse::<u64>().ok()?.checked_mul(times)
}

fn handle_pg_compat_shim(trimmed: &str, client_db: &str) -> Option<Output> {
    let upper = trimmed.to_ascii_uppercase();
    if upper.starts_with("SET ") || upper == "DISCARD ALL" || upper == "DEALLOCATE ALL" {
        return Some(Output::Done("SET".to_string()));
    }
    if let Some(rest) = upper.strip_prefix("SHOW ") {
        let param = rest.trim().to_ascii_lowercase();
        let val = match param.as_str() {
            "server_version" => "16.0 (FerrousDB)",
            "server_encoding" | "client_encoding" => "UTF8",
            "standard_conforming_strings" => "on",
            "transaction_isolation" => "serializable",
            _ => "",
        };
        return Some(Output::Rows(ResultSet {
            columns: vec![param],
            rows: vec![vec![Some(DataType::Text(val.to_string()))]],
        }));
    }
    if upper == "SELECT VERSION()" {
        return Some(Output::Rows(ResultSet {
            columns: vec!["version".to_string()],
            rows: vec![vec![Some(DataType::Text(format!(
                "PostgreSQL 16.0 (FerrousDB {})",
                env!("CARGO_PKG_VERSION")
            )))]],
        }));
    }
    if upper == "SELECT CURRENT_SCHEMA()" {
        return Some(Output::Rows(ResultSet {
            columns: vec!["current_schema".to_string()],
            rows: vec![vec![Some(DataType::Text("public".to_string()))]],
        }));
    }
    if upper == "SELECT CURRENT_DATABASE()" {
        return Some(Output::Rows(ResultSet {
            columns: vec!["current_database".to_string()],
            rows: vec![vec![Some(DataType::Text(client_db.to_string()))]],
        }));
    }
    None
}

fn diagnostic_sqlstate(diag: &Diagnostic) -> &'static str {
    match diag.code.as_str() {
        // What PostgreSQL gives for both: query_canceled.
        "FERROUS_ERR_INTERRUPT" => "57014",
        "FERROUS_ERR_LIMIT" if diag.message.contains("ran for longer than timeout_ms") => "57014",
        "FERROUS_ERR_SYNTAX" => "42601",
        "FERROUS_ERR_CONSTRAINT" => "23000",
        "FERROUS_ERR_TYPE" => "42804",
        "FERROUS_ERR_NOT_FOUND" => "42P01",
        "FERROUS_ERR_BUSY" => "55P03",
        "FERROUS_ERR_READONLY" => "25006",
        "FERROUS_ERR_CONFLICT" => "40001",
        "FERROUS_ERR_IO" => "58030",
        "FERROUS_ERR_LIMIT" => "42501",
        _ => "XX000",
    }
}

/// Translates PostgreSQL `$1`, `$2`, ... parameter markers to FerrousDB `?1`, `?2`
/// while leaving string literals and comments untouched.
pub fn translate_pg_placeholders(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let ch = bytes[i] as char;
        if in_single {
            out.push(ch);
            if ch == '\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    out.push('\'');
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            out.push(ch);
            if ch == '"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if ch == '\'' {
            in_single = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' {
            in_double = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '$' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            out.push('?');
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                out.push(bytes[i] as char);
                i += 1;
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn split_sql_statements(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if in_single {
            cur.push(c);
            if c == '\'' {
                if i + 1 < chars.len() && chars[i + 1] == '\'' {
                    cur.push('\'');
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_double {
            cur.push(c);
            if c == '"' {
                in_double = false;
            }
        } else if c == '\'' {
            in_single = true;
            cur.push(c);
        } else if c == '"' {
            in_double = true;
            cur.push(c);
        } else if c == ';' {
            let t = cur.trim();
            if !t.is_empty() {
                out.push(t.to_string());
            }
            cur.clear();
        } else {
            cur.push(c);
        }
        i += 1;
    }
    let t = cur.trim();
    if !t.is_empty() {
        out.push(t.to_string());
    }
    out
}

fn decode_pg_param(raw: &[u8], oid: i32, is_binary: bool) -> Param {
    if is_binary {
        return match oid {
            OID_INT8 if raw.len() == 8 => Param::from(i64::from_be_bytes(raw.try_into().unwrap())),
            23 if raw.len() == 4 => Param::from(i32::from_be_bytes(raw.try_into().unwrap()) as i64),
            OID_FLOAT8 if raw.len() == 8 => {
                Param::from(f64::from_be_bytes(raw.try_into().unwrap()))
            }
            OID_BOOL if raw.len() == 1 => Param::from(raw[0] != 0),
            OID_BYTEA => Param::from(raw),
            _ => Param::from(String::from_utf8_lossy(raw).into_owned()),
        };
    }
    let text = String::from_utf8_lossy(raw);
    match oid {
        OID_INT8 | 21 | 23 => text
            .trim()
            .parse::<i64>()
            .map(Param::from)
            .unwrap_or_else(|_| Param::from(text.into_owned())),
        OID_FLOAT8 | 700 => text
            .trim()
            .parse::<f64>()
            .map(Param::from)
            .unwrap_or_else(|_| Param::from(text.into_owned())),
        OID_BOOL => match text.trim().to_ascii_lowercase().as_str() {
            "t" | "true" | "1" | "yes" | "on" => Param::from(true),
            "f" | "false" | "0" | "no" | "off" => Param::from(false),
            _ => Param::from(text.into_owned()),
        },
        OID_BYTEA => {
            if let Some(hex) = text.strip_prefix("\\x") {
                if let Some(bytes) = decode_hex(hex) {
                    return Param::from(bytes);
                }
            }
            Param::from(raw)
        }
        0 => {
            // Untyped parameter: infer integer/bool/float only when unambiguous, else text.
            if let Ok(v) = text.parse::<i64>() {
                Param::from(v)
            } else {
                Param::from(text.into_owned())
            }
        }
        _ => Param::from(text.into_owned()),
    }
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if (s.len() & 1) != 0 {
        return None;
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len() / 2);
    let mut i = 0;
    while i + 1 < b.len() {
        let hi = (b[i] as char).to_digit(16)?;
        let lo = (b[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
        i += 2;
    }
    Some(out)
}

fn send_frame(w: &mut impl Write, tag: u8, payload: &[u8]) -> io::Result<()> {
    let len = (payload.len() + 4) as u32;
    w.write_all(&[tag])?;
    w.write_all(&len.to_be_bytes())?;
    w.write_all(payload)
}

fn send_auth_ok(w: &mut impl Write) -> io::Result<()> {
    send_frame(w, b'R', &0u32.to_be_bytes())
}

fn send_param_status(w: &mut impl Write, k: &str, v: &str) -> io::Result<()> {
    let mut buf = Vec::with_capacity(k.len() + v.len() + 2);
    buf.extend_from_slice(k.as_bytes());
    buf.push(0);
    buf.extend_from_slice(v.as_bytes());
    buf.push(0);
    send_frame(w, b'S', &buf)
}

fn send_backend_key(w: &mut impl Write, pid: i32, secret: i32) -> io::Result<()> {
    let mut buf = [0u8; 8];
    buf[0..4].copy_from_slice(&pid.to_be_bytes());
    buf[4..8].copy_from_slice(&secret.to_be_bytes());
    send_frame(w, b'K', &buf)
}

fn send_ready(w: &mut impl Write, status: u8) -> io::Result<()> {
    send_frame(w, b'Z', &[status])
}

fn send_command_complete(w: &mut impl Write, tag: &str) -> io::Result<()> {
    let mut buf = Vec::with_capacity(tag.len() + 1);
    buf.extend_from_slice(tag.as_bytes());
    buf.push(0);
    send_frame(w, b'C', &buf)
}

fn send_error(
    w: &mut impl Write,
    sqlstate: &str,
    message: &str,
    hint: Option<&str>,
) -> io::Result<()> {
    let mut buf = Vec::new();
    buf.push(b'S');
    buf.extend_from_slice(b"ERROR\0");
    buf.push(b'V');
    buf.extend_from_slice(b"ERROR\0");
    buf.push(b'C');
    buf.extend_from_slice(sqlstate.as_bytes());
    buf.push(0);
    buf.push(b'M');
    buf.extend_from_slice(message.as_bytes());
    buf.push(0);
    if let Some(h) = hint {
        buf.push(b'H');
        buf.extend_from_slice(h.as_bytes());
        buf.push(0);
    }
    buf.push(0);
    send_frame(w, b'E', &buf)
}

fn send_result_set(w: &mut impl Write, rs: &ResultSet) -> io::Result<()> {
    // RowDescription ('T')
    let mut desc = Vec::new();
    desc.extend_from_slice(&(rs.columns.len() as u16).to_be_bytes());
    for (idx, col_name) in rs.columns.iter().enumerate() {
        let oid = rs
            .rows
            .iter()
            .find_map(|row| row.get(idx).and_then(|c| c.as_ref()))
            .map(|val| match val {
                DataType::Integer(_) => OID_INT8,
                DataType::Real(_) => OID_FLOAT8,
                DataType::Text(_) => OID_TEXT,
                DataType::Boolean(_) => OID_BOOL,
                DataType::Blob(_) => OID_BYTEA,
            })
            .unwrap_or(OID_TEXT);
        let type_size: i16 = match oid {
            OID_BOOL => 1,
            OID_INT8 | OID_FLOAT8 => 8,
            _ => -1,
        };
        desc.extend_from_slice(col_name.as_bytes());
        desc.push(0);
        desc.extend_from_slice(&0i32.to_be_bytes()); // table OID
        desc.extend_from_slice(&0i16.to_be_bytes()); // column attr num
        desc.extend_from_slice(&oid.to_be_bytes()); // type OID
        desc.extend_from_slice(&type_size.to_be_bytes());
        desc.extend_from_slice(&(-1i32).to_be_bytes()); // type modifier
        desc.extend_from_slice(&0i16.to_be_bytes()); // text format
    }
    send_frame(w, b'T', &desc)?;

    // DataRow ('D') for each row
    for row in &rs.rows {
        let mut rbuf = Vec::new();
        rbuf.extend_from_slice(&(row.len() as u16).to_be_bytes());
        for cell in row {
            match cell {
                None => rbuf.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(val) => {
                    let s = match val {
                        DataType::Integer(v) => v.to_string(),
                        DataType::Real(v) => v.get().to_string(),
                        DataType::Text(s) => s.clone(),
                        DataType::Boolean(b) => if *b { "t" } else { "f" }.to_string(),
                        DataType::Blob(bytes) => {
                            let mut hex = String::with_capacity(2 + bytes.len() * 2);
                            hex.push_str("\\x");
                            for b in bytes.as_ref() {
                                use std::fmt::Write as _;
                                let _ = write!(&mut hex, "{b:02x}");
                            }
                            hex
                        }
                    };
                    rbuf.extend_from_slice(&(s.len() as i32).to_be_bytes());
                    rbuf.extend_from_slice(s.as_bytes());
                }
            }
        }
        send_frame(w, b'D', &rbuf)?;
    }
    Ok(())
}

fn cstr_at(buf: &[u8], start: usize) -> (&str, usize) {
    if start >= buf.len() {
        return ("", buf.len());
    }
    let rel_end = buf[start..]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(buf.len() - start);
    let s = std::str::from_utf8(&buf[start..start + rel_end]).unwrap_or("");
    let next = (start + rel_end + 1).min(buf.len());
    (s, next)
}

fn read_u16(buf: &[u8], pos: &mut usize) -> Option<u16> {
    if *pos + 2 > buf.len() {
        return None;
    }
    let v = u16::from_be_bytes([buf[*pos], buf[*pos + 1]]);
    *pos += 2;
    Some(v)
}

fn read_i32(buf: &[u8], pos: &mut usize) -> Option<i32> {
    if *pos + 4 > buf.len() {
        return None;
    }
    let v = i32::from_be_bytes([buf[*pos], buf[*pos + 1], buf[*pos + 2], buf[*pos + 3]]);
    *pos += 4;
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_pg_msg(r: &mut impl Read) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 5];
        r.read_exact(&mut hdr).unwrap();
        let tag = hdr[0];
        let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        let mut body = vec![0u8; len - 4];
        if !body.is_empty() {
            r.read_exact(&mut body).unwrap();
        }
        (tag, body)
    }

    fn send_startup(w: &mut impl Write) {
        let mut body = Vec::new();
        body.extend_from_slice(&PG_PROTOCOL_V3.to_be_bytes());
        body.extend_from_slice(b"user\0postgres\0database\0testdb\0\0");
        let len = (body.len() + 4) as u32;
        w.write_all(&len.to_be_bytes()).unwrap();
        w.write_all(&body).unwrap();
        w.flush().unwrap();
    }

    fn send_simple_query(w: &mut impl Write, sql: &str) {
        let mut body = sql.as_bytes().to_vec();
        body.push(0);
        let len = (body.len() + 4) as u32;
        w.write_all(b"Q").unwrap();
        w.write_all(&len.to_be_bytes()).unwrap();
        w.write_all(&body).unwrap();
        w.flush().unwrap();
    }

    #[test]
    fn pgwire_ssl_startup_simple_query_extended_query_and_hint_errors() {
        let db = Database::in_memory();
        let cfg = PgWireConfig {
            limits: ExecutionLimits {
                allow_unfiltered_write: false,
                ..ExecutionLimits::default()
            },
            ..PgWireConfig::default()
        };
        let server = PgWireServer::bind(db, "127.0.0.1:0", cfg).unwrap();
        let addr = server.local_addr().unwrap();

        let srv_handle = thread::spawn(move || {
            server.serve_one().unwrap();
        });

        let mut stream = TcpStream::connect(addr).unwrap();
        // 1. SSLRequest -> 'N'
        stream.write_all(&8u32.to_be_bytes()).unwrap();
        stream.write_all(&PG_SSL_REQUEST.to_be_bytes()).unwrap();
        stream.flush().unwrap();
        let mut ssl_reply = [0u8; 1];
        stream.read_exact(&mut ssl_reply).unwrap();
        assert_eq!(ssl_reply[0], b'N');

        // 2. Startup -> AuthOk + params + ReadyForQuery
        send_startup(&mut stream);
        let mut got_ready = false;
        while !got_ready {
            let (tag, _) = read_pg_msg(&mut stream);
            if tag == b'Z' {
                got_ready = true;
            }
        }

        // 3. Simple query DDL + DML + SELECT
        send_simple_query(
            &mut stream,
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL); INSERT INTO items VALUES (1, 'Ada'), (2, 'Bob'); SELECT id, name FROM items ORDER BY id;",
        );
        let mut data_rows = Vec::new();
        loop {
            let (tag, body) = read_pg_msg(&mut stream);
            if tag == b'D' {
                data_rows.push(body);
            } else if tag == b'Z' {
                break;
            }
        }
        assert_eq!(data_rows.len(), 2);

        // 4. Engine limit enforced through pgwire (DELETE without WHERE -> SQLSTATE 42501 + Hint)
        send_simple_query(&mut stream, "DELETE FROM items");
        let mut saw_error = false;
        loop {
            let (tag, body) = read_pg_msg(&mut stream);
            if tag == b'E' {
                saw_error = true;
                let text = String::from_utf8_lossy(&body);
                assert!(text.contains("42501"), "err body: {text:?}");
                assert!(text.contains("WHERE"), "err body: {text:?}");
            } else if tag == b'Z' {
                break;
            }
        }
        assert!(saw_error);

        // 5. Extended query with $1 placeholder
        let mut parse_body = Vec::new();
        parse_body.extend_from_slice(b"s1\0SELECT name FROM items WHERE id = $1\0");
        parse_body.extend_from_slice(&1u16.to_be_bytes());
        parse_body.extend_from_slice(&OID_INT8.to_be_bytes());
        send_frame(&mut stream, b'P', &parse_body).unwrap();

        let mut bind_body = Vec::new();
        bind_body.extend_from_slice(b"\0s1\0");
        bind_body.extend_from_slice(&0u16.to_be_bytes()); // text formats
        bind_body.extend_from_slice(&1u16.to_be_bytes()); // 1 param
        bind_body.extend_from_slice(&1i32.to_be_bytes()); // len 1
        bind_body.extend_from_slice(b"2");
        bind_body.extend_from_slice(&0u16.to_be_bytes()); // result formats
        send_frame(&mut stream, b'B', &bind_body).unwrap();

        let mut exec_body = Vec::new();
        exec_body.push(0); // unnamed portal
        exec_body.extend_from_slice(&0i32.to_be_bytes());
        send_frame(&mut stream, b'E', &exec_body).unwrap();
        send_frame(&mut stream, b'S', &[]).unwrap();
        stream.flush().unwrap();

        let mut ext_rows = Vec::new();
        loop {
            let (tag, body) = read_pg_msg(&mut stream);
            if tag == b'D' {
                ext_rows.push(String::from_utf8_lossy(&body).into_owned());
            } else if tag == b'Z' {
                break;
            }
        }
        assert_eq!(ext_rows.len(), 1);
        assert!(ext_rows[0].contains("Bob"));

        // 6. Terminate
        send_frame(&mut stream, b'X', &[]).unwrap();
        stream.flush().unwrap();
        srv_handle.join().unwrap();
    }

    /// Reads the answers to one query: its rows as text, and the error if it
    /// ended in one.
    fn answers(stream: &mut TcpStream) -> (Vec<String>, Option<String>) {
        let (mut rows, mut error) = (Vec::new(), None);
        loop {
            let (tag, body) = read_pg_msg(stream);
            let text = String::from_utf8_lossy(&body).into_owned();
            match tag {
                b'D' => rows.push(text),
                b'E' => error = Some(text),
                b'Z' => return (rows, error),
                _ => {}
            }
        }
    }

    fn ask(stream: &mut TcpStream, sql: &str) -> (Vec<String>, Option<String>) {
        send_simple_query(stream, sql);
        answers(stream)
    }

    const NUMBERS: &str = "CREATE TABLE n (i INTEGER); INSERT INTO n WITH RECURSIVE up (i) AS \
         (SELECT 1 UNION ALL SELECT i + 1 FROM up WHERE i < 500) SELECT i FROM up";
    const EVERY: &str = "SELECT COUNT(*) FROM n a CROSS JOIN n b CROSS JOIN n c CROSS JOIN n d";

    /// Starts a server whose threads end with the program.
    fn serve(timeout_ms: Option<u64>) -> SocketAddr {
        let limits = ExecutionLimits {
            timeout_ms,
            ..ExecutionLimits::default()
        };
        let cfg = PgWireConfig {
            limits,
            ..PgWireConfig::default()
        };
        let server = PgWireServer::bind(Database::in_memory(), "127.0.0.1:0", cfg).unwrap();
        let addr = server.local_addr().unwrap();
        thread::spawn(move || server.serve());
        addr
    }

    /// Opens a session. Gives the numbers to cancel what it runs with.
    fn connect(addr: SocketAddr) -> (TcpStream, [u8; 8]) {
        let mut stream = TcpStream::connect(addr).unwrap();
        send_startup(&mut stream);
        let mut key = [0; 8];
        loop {
            let (tag, body) = read_pg_msg(&mut stream);
            match tag {
                b'K' => key.copy_from_slice(&body),
                b'Z' => return (stream, key),
                _ => {}
            }
        }
    }

    fn cancel(addr: SocketAddr, key: [u8; 8]) {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.write_all(&16u32.to_be_bytes()).unwrap();
        stream.write_all(&PG_CANCEL_REQUEST.to_be_bytes()).unwrap();
        stream.write_all(&key).unwrap();
        // It is closed without an answer once it was done.
        assert_eq!(stream.read(&mut [0; 1]).unwrap(), 0);
    }

    #[test]
    fn a_cancel_request_stops_the_session_that_it_names() {
        let addr = serve(None);
        let (mut one, key_of_one) = connect(addr);
        let (mut other, key_of_other) = connect(addr);
        assert_ne!(key_of_one[..4], key_of_other[..4]);
        assert_ne!(key_of_one[4..], key_of_other[4..]);
        assert_eq!(ask(&mut one, NUMBERS).1, None);

        send_simple_query(&mut one, EVERY);
        thread::sleep(std::time::Duration::from_millis(100));
        // One with the secret of another session does nothing.
        let mut wrong = key_of_one;
        wrong[4..].copy_from_slice(&key_of_other[4..]);
        cancel(addr, wrong);
        cancel(addr, key_of_other);
        one.set_read_timeout(Some(std::time::Duration::from_millis(100)))
            .unwrap();
        assert!(one.peek(&mut [0; 1]).is_err(), "it was stopped");
        one.set_read_timeout(None).unwrap();
        cancel(addr, key_of_one);
        let error = answers(&mut one).1.unwrap();
        assert!(error.contains("C57014\0"), "{error:?}");

        // Both go on, and what was asked with nothing running stops nothing.
        cancel(addr, key_of_one);
        for session in [&mut one, &mut other] {
            let (rows, error) = ask(session, "SELECT COUNT(*) FROM n");
            assert_eq!((rows.len(), error), (1, None));
        }
    }

    #[test]
    fn statement_timeout_is_the_time_limit_of_the_session() {
        let (mut session, _) = connect(serve(None));
        assert_eq!(ask(&mut session, NUMBERS).1, None);
        let shown = |session: &mut TcpStream| ask(session, "SHOW statement_timeout").0.remove(0);
        assert!(shown(&mut session).ends_with('0'));
        for (sql, expected) in [
            ("SET statement_timeout = 50", "50ms"),
            ("SET SESSION statement_timeout TO '2s'", "2000ms"),
            ("set statement_timeout='1min'", "60000ms"),
            ("RESET statement_timeout", "0"),
            ("SET statement_timeout TO 50", "50ms"),
        ] {
            assert_eq!(ask(&mut session, sql).1, None, "{sql}");
            let shown = shown(&mut session);
            assert!(shown.ends_with(expected), "{sql}: {shown:?}");
        }
        let error = ask(&mut session, EVERY).1.unwrap();
        assert!(error.contains("C57014\0"), "{error:?}");
        for (sql, state) in [
            ("SET statement_timeout = soon", "C22023\0"),
            ("SET statement_timeout", "C22023\0"),
            ("SET LOCAL statement_timeout = 5", "C0A000\0"),
        ] {
            let error = ask(&mut session, sql).1.unwrap();
            assert!(error.contains(state), "{sql}: {error:?}");
        }
        assert!(shown(&mut session).ends_with("50ms"));
        assert_eq!(ask(&mut session, "SET statement_timeout = 0").1, None);
        assert!(shown(&mut session).ends_with('0'));
    }

    /// Who starts the server says how long a statement may run, and a client
    /// only makes it less.
    #[test]
    fn a_client_does_not_raise_the_time_limit_of_the_server() {
        let (mut session, _) = connect(serve(Some(200)));
        assert_eq!(ask(&mut session, NUMBERS).1, None);
        for asked in ["0", "201", "'1s'"] {
            let sql = format!("SET statement_timeout = {asked}");
            let error = ask(&mut session, &sql).1.unwrap();
            assert!(error.contains("C42501\0"), "{sql}: {error:?}");
        }
        assert_eq!(ask(&mut session, "SET statement_timeout = 100").1, None);
        assert_eq!(
            ask(&mut session, "SET statement_timeout TO DEFAULT").1,
            None
        );
        let shown = ask(&mut session, "SHOW statement_timeout").0.remove(0);
        assert!(shown.ends_with("200ms"), "{shown:?}");
        let error = ask(&mut session, EVERY).1.unwrap();
        assert!(error.contains("timeout_ms (200)"), "{error:?}");
    }
}
