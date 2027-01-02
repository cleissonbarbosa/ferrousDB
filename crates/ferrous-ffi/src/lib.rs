//! Stable, panic-safe C-ABI (`extern "C"`) bindings for FerrousDB.
//!
//! Matches the C99 header in `crates/ferrous-ffi/include/ferrousdb.h`.
//! Every entry point wraps execution in `catch_unwind` and records detailed
//! errors + typed error codes in thread-local storage retrievable via
//! [`ferrous_last_error`] and [`ferrous_last_error_code`].

use std::{
    cell::RefCell,
    ffi::{c_char, CStr, CString},
    panic::{catch_unwind, AssertUnwindSafe},
    ptr, slice,
};

use ferrous_db::{
    CheckpointMode, Connection, DataType, Database, Diagnostic, ErrorCode, ExecutionLimits,
    FerrousDBError, InterruptHandle, OpenOptions, Output, Param, ResultSet, Statement,
};

pub const FERROUS_OK: i32 = 0;
pub const FERROUS_ERR: i32 = 1;
pub const FERROUS_ERR_SYNTAX: i32 = 2;
pub const FERROUS_ERR_CONSTRAINT: i32 = 3;
pub const FERROUS_ERR_TYPE: i32 = 4;
pub const FERROUS_ERR_NOT_FOUND: i32 = 5;
pub const FERROUS_ERR_BUSY: i32 = 6;
pub const FERROUS_ERR_READONLY: i32 = 7;
pub const FERROUS_ERR_CONFLICT: i32 = 8;
pub const FERROUS_ERR_IO: i32 = 9;
pub const FERROUS_ERR_LIMIT: i32 = 10;
pub const FERROUS_ERR_INTERRUPT: i32 = 11;

pub const FERROUS_TYPE_NULL: i32 = 0;
pub const FERROUS_TYPE_INTEGER: i32 = 1;
pub const FERROUS_TYPE_REAL: i32 = 2;
pub const FERROUS_TYPE_TEXT: i32 = 3;
pub const FERROUS_TYPE_BOOLEAN: i32 = 4;
pub const FERROUS_TYPE_BLOB: i32 = 5;

const VERSION_CSTR: &[u8] = concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes();

thread_local! {
    static LAST_ERROR: RefCell<Option<(i32, Diagnostic)>> = const { RefCell::new(None) };
}

fn error_code(err: &FerrousDBError) -> i32 {
    match err {
        FerrousDBError::ParseError(_) | FerrousDBError::UnsupportedType(_) => FERROUS_ERR_SYNTAX,
        FerrousDBError::ConstraintViolation(_) | FerrousDBError::TableExists(_) => {
            FERROUS_ERR_CONSTRAINT
        }
        FerrousDBError::TypeMismatch(_) | FerrousDBError::Evaluation(_) => FERROUS_ERR_TYPE,
        FerrousDBError::TableNotFound(_)
        | FerrousDBError::ColumnNotFound(_)
        | FerrousDBError::IndexNotFound(_)
        | FerrousDBError::ViewNotFound(_) => FERROUS_ERR_NOT_FOUND,
        FerrousDBError::Busy | FerrousDBError::DatabaseLocked { .. } => FERROUS_ERR_BUSY,
        FerrousDBError::ReadOnly => FERROUS_ERR_READONLY,
        FerrousDBError::Conflict(_) => FERROUS_ERR_CONFLICT,
        FerrousDBError::LimitExceeded(_) => FERROUS_ERR_LIMIT,
        FerrousDBError::Interrupted => FERROUS_ERR_INTERRUPT,
        FerrousDBError::IoError(_)
        | FerrousDBError::CorruptDatabase { .. }
        | FerrousDBError::NewerDatabase { .. }
        | FerrousDBError::WrongKey { .. }
        | FerrousDBError::RecoveryError(_) => FERROUS_ERR_IO,
    }
}

fn code_to_enum(code: i32) -> ErrorCode {
    match code {
        FERROUS_ERR_SYNTAX => ErrorCode::Syntax,
        FERROUS_ERR_CONSTRAINT => ErrorCode::Constraint,
        FERROUS_ERR_TYPE => ErrorCode::Type,
        FERROUS_ERR_NOT_FOUND => ErrorCode::NotFound,
        FERROUS_ERR_BUSY => ErrorCode::Busy,
        FERROUS_ERR_READONLY => ErrorCode::ReadOnly,
        FERROUS_ERR_CONFLICT => ErrorCode::Conflict,
        FERROUS_ERR_IO => ErrorCode::Io,
        FERROUS_ERR_LIMIT => ErrorCode::Limit,
        FERROUS_ERR_INTERRUPT => ErrorCode::Interrupt,
        _ => ErrorCode::Internal,
    }
}

fn set_last_error(code: i32, msg: impl Into<String>) {
    let diag = Diagnostic::plain(code_to_enum(code), "FfiError", msg, None);
    LAST_ERROR.with(|slot| *slot.borrow_mut() = Some((code, diag)));
}

fn set_last_diagnostic(diag: Diagnostic) -> i32 {
    let code = diag.numeric_code;
    LAST_ERROR.with(|slot| *slot.borrow_mut() = Some((code, diag)));
    code
}

fn set_db_error(err: &FerrousDBError) -> i32 {
    let diag = Diagnostic::from_error(err, None, None);
    set_last_diagnostic(diag)
}

fn clear_last_error() {
    LAST_ERROR.with(|slot| *slot.borrow_mut() = None);
}

fn to_cstring_ptr(s: &str) -> *mut c_char {
    let clean = s.replace('\0', " ");
    match CString::new(clean) {
        Ok(cs) => cs.into_raw(),
        Err(_) => ptr::null_mut(),
    }
}

unsafe fn read_cstr<'a>(ptr: *const c_char, arg: &str) -> Result<&'a str, (i32, String)> {
    if ptr.is_null() {
        return Err((FERROUS_ERR, format!("null pointer passed for '{arg}'")));
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| (FERROUS_ERR, format!("invalid UTF-8 passed for '{arg}'")))
}

pub struct FerrousDbHandle {
    db: Database,
}

pub struct FerrousConnHandle {
    conn: Connection,
}

pub struct FerrousResultHandle {
    rs: ResultSet,
}

pub struct FerrousStmtHandle {
    stmt: Statement,
    bindings: Vec<Param>,
}

#[no_mangle]
pub extern "C" fn ferrous_version() -> *const c_char {
    VERSION_CSTR.as_ptr() as *const c_char
}

#[no_mangle]
pub extern "C" fn ferrous_last_error() -> *mut c_char {
    LAST_ERROR.with(|slot| match slot.borrow().as_ref() {
        Some((_, diag)) => to_cstring_ptr(&diag.message),
        None => ptr::null_mut(),
    })
}

#[no_mangle]
pub extern "C" fn ferrous_last_error_code() -> i32 {
    LAST_ERROR.with(|slot| match slot.borrow().as_ref() {
        Some((code, _)) => *code,
        None => FERROUS_OK,
    })
}

#[no_mangle]
pub extern "C" fn ferrous_last_diagnostic_json() -> *mut c_char {
    LAST_ERROR.with(|slot| match slot.borrow().as_ref() {
        Some((_, diag)) => to_cstring_ptr(&diag.to_json()),
        None => ptr::null_mut(),
    })
}

/// # Safety
/// `s` must be a pointer returned by `ferrous_last_error`,
/// `ferrous_result_col_name`, or `ferrous_result_cell_text` (or null).
#[no_mangle]
pub unsafe extern "C" fn ferrous_string_free(s: *mut c_char) {
    if !s.is_null() {
        let _ = unsafe { CString::from_raw(s) };
    }
}

/// # Safety
/// `path` must be a valid NUL-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn ferrous_open(path: *const c_char) -> *mut FerrousDbHandle {
    clear_last_error();
    let res = catch_unwind(|| {
        let path_str = unsafe { read_cstr(path, "path") }
            .map_err(|(c, m)| Box::new(Diagnostic::plain(code_to_enum(c), "FfiError", m, None)))?;
        Database::open(path_str).map_err(|e| Box::new(Diagnostic::from_error(&e, None, None)))
    });
    match res {
        Ok(Ok(db)) => Box::into_raw(Box::new(FerrousDbHandle { db })),
        Ok(Err(diag)) => {
            set_last_diagnostic(*diag);
            ptr::null_mut()
        }
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_open");
            ptr::null_mut()
        }
    }
}

/// Opens an existing database in strict read-only mode.
///
/// # Safety
/// `path` must be a valid NUL-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn ferrous_open_read_only(path: *const c_char) -> *mut FerrousDbHandle {
    clear_last_error();
    let res = catch_unwind(|| {
        let path_str = unsafe { read_cstr(path, "path") }
            .map_err(|(c, m)| Box::new(Diagnostic::plain(code_to_enum(c), "FfiError", m, None)))?;
        let opts = OpenOptions {
            read_only: true,
            ..OpenOptions::default()
        };
        Database::open_with(path_str, opts)
            .map_err(|e| Box::new(Diagnostic::from_error(&e, None, None)))
    });
    match res {
        Ok(Ok(db)) => Box::into_raw(Box::new(FerrousDbHandle { db })),
        Ok(Err(diag)) => {
            set_last_diagnostic(*diag);
            ptr::null_mut()
        }
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_open_read_only");
            ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "C" fn ferrous_open_in_memory() -> *mut FerrousDbHandle {
    clear_last_error();
    match catch_unwind(Database::in_memory) {
        Ok(db) => Box::into_raw(Box::new(FerrousDbHandle { db })),
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_open_in_memory");
            ptr::null_mut()
        }
    }
}

/// # Safety
/// `path` must be a valid NUL-terminated UTF-8 string and `key` must point to 32 readable bytes.
#[no_mangle]
pub unsafe extern "C" fn ferrous_open_encrypted(
    path: *const c_char,
    key: *const u8,
) -> *mut FerrousDbHandle {
    clear_last_error();
    let res = catch_unwind(|| {
        let path_str = unsafe { read_cstr(path, "path") }?;
        if key.is_null() {
            return Err((FERROUS_ERR, "null encryption key pointer".to_string()));
        }
        let mut key_arr = [0u8; 32];
        unsafe { ptr::copy_nonoverlapping(key, key_arr.as_mut_ptr(), 32) };
        Database::open_encrypted(path_str, key_arr).map_err(|e| (error_code(&e), e.to_string()))
    });
    match res {
        Ok(Ok(db)) => Box::into_raw(Box::new(FerrousDbHandle { db })),
        Ok(Err((code, msg))) => {
            set_last_error(code, msg);
            ptr::null_mut()
        }
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_open_encrypted");
            ptr::null_mut()
        }
    }
}

/// # Safety
/// `db` must be a valid open database handle.
#[no_mangle]
pub unsafe extern "C" fn ferrous_checkpoint(db: *const FerrousDbHandle, truncate: i32) -> i32 {
    clear_last_error();
    if db.is_null() {
        set_last_error(FERROUS_ERR, "null database handle");
        return FERROUS_ERR;
    }
    let handle = unsafe { &*db };
    let mode = if truncate != 0 {
        CheckpointMode::Truncate
    } else {
        CheckpointMode::Passive
    };
    match catch_unwind(AssertUnwindSafe(|| handle.db.checkpoint(mode))) {
        Ok(Ok(_)) => FERROUS_OK,
        Ok(Err(e)) => set_db_error(&e),
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_checkpoint");
            FERROUS_ERR
        }
    }
}

/// # Safety
/// `db` must be a handle returned by `ferrous_open*` (or null), freed at most once.
#[no_mangle]
pub unsafe extern "C" fn ferrous_close(db: *mut FerrousDbHandle) {
    if !db.is_null() {
        let _ = unsafe { Box::from_raw(db) };
    }
}

/// # Safety
/// `db` must be a valid open database handle.
#[no_mangle]
pub unsafe extern "C" fn ferrous_connect(db: *const FerrousDbHandle) -> *mut FerrousConnHandle {
    clear_last_error();
    if db.is_null() {
        set_last_error(FERROUS_ERR, "null database handle");
        return ptr::null_mut();
    }
    let handle = unsafe { &*db };
    match catch_unwind(AssertUnwindSafe(|| handle.db.connect())) {
        Ok(conn) => Box::into_raw(Box::new(FerrousConnHandle { conn })),
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_connect");
            ptr::null_mut()
        }
    }
}

/// # Safety
/// `conn` must be a valid connection handle.
#[no_mangle]
pub unsafe extern "C" fn ferrous_begin(conn: *mut FerrousConnHandle) -> i32 {
    clear_last_error();
    if conn.is_null() {
        set_last_error(FERROUS_ERR, "null connection handle");
        return FERROUS_ERR;
    }
    let handle = unsafe { &mut *conn };
    match catch_unwind(AssertUnwindSafe(|| handle.conn.begin())) {
        Ok(Ok(())) => FERROUS_OK,
        Ok(Err(e)) => set_db_error(&e),
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_begin");
            FERROUS_ERR
        }
    }
}

/// # Safety
/// `conn` must be a valid connection handle.
#[no_mangle]
pub unsafe extern "C" fn ferrous_begin_concurrent(conn: *mut FerrousConnHandle) -> i32 {
    clear_last_error();
    if conn.is_null() {
        set_last_error(FERROUS_ERR, "null connection handle");
        return FERROUS_ERR;
    }
    let handle = unsafe { &mut *conn };
    match catch_unwind(AssertUnwindSafe(|| handle.conn.begin_concurrent())) {
        Ok(Ok(())) => FERROUS_OK,
        Ok(Err(e)) => set_db_error(&e),
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_begin_concurrent");
            FERROUS_ERR
        }
    }
}

/// # Safety
/// `conn` must be a valid connection handle.
#[no_mangle]
pub unsafe extern "C" fn ferrous_commit(conn: *mut FerrousConnHandle) -> i32 {
    clear_last_error();
    if conn.is_null() {
        set_last_error(FERROUS_ERR, "null connection handle");
        return FERROUS_ERR;
    }
    let handle = unsafe { &mut *conn };
    match catch_unwind(AssertUnwindSafe(|| handle.conn.commit())) {
        Ok(Ok(())) => FERROUS_OK,
        Ok(Err(e)) => set_db_error(&e),
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_commit");
            FERROUS_ERR
        }
    }
}

/// # Safety
/// `conn` must be a valid connection handle.
#[no_mangle]
pub unsafe extern "C" fn ferrous_rollback(conn: *mut FerrousConnHandle) -> i32 {
    clear_last_error();
    if conn.is_null() {
        set_last_error(FERROUS_ERR, "null connection handle");
        return FERROUS_ERR;
    }
    let handle = unsafe { &mut *conn };
    match catch_unwind(AssertUnwindSafe(|| handle.conn.rollback())) {
        Ok(Ok(())) => FERROUS_OK,
        Ok(Err(e)) => set_db_error(&e),
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_rollback");
            FERROUS_ERR
        }
    }
}

/// # Safety
/// `conn` must be a handle returned by `ferrous_connect` (or null), freed at most once.
#[no_mangle]
pub unsafe extern "C" fn ferrous_conn_close(conn: *mut FerrousConnHandle) {
    if !conn.is_null() {
        let _ = unsafe { Box::from_raw(conn) };
    }
}

/// Configures engine-enforced execution limits on `conn`.
/// `max_rows_affected < 0` disables the per-statement row cap.
///
/// # Safety
/// `conn` must be a valid connection handle.
#[no_mangle]
pub unsafe extern "C" fn ferrous_conn_set_limits(
    conn: *mut FerrousConnHandle,
    allow_read: i32,
    allow_write: i32,
    allow_schema: i32,
    allow_unfiltered_write: i32,
    allow_drop: i32,
    max_rows_affected: i64,
) -> i32 {
    clear_last_error();
    if conn.is_null() {
        set_last_error(FERROUS_ERR, "null connection handle");
        return FERROUS_ERR;
    }
    let handle = unsafe { &mut *conn };
    handle.conn.set_limits(ExecutionLimits {
        allow_read: allow_read != 0,
        allow_write: allow_write != 0,
        allow_schema: allow_schema != 0,
        allow_unfiltered_write: allow_unfiltered_write != 0,
        allow_drop: allow_drop != 0,
        max_rows_affected: if max_rows_affected < 0 {
            None
        } else {
            Some(max_rows_affected as usize)
        },
        timeout_ms: handle.conn.limits().timeout_ms,
    });
    FERROUS_OK
}

/// Sets for how many milliseconds a statement of `conn` may run. One that
/// runs for longer fails with `FERROUS_ERR_LIMIT` and changes nothing.
/// `timeout_ms <= 0` lets them run for as long as they take.
///
/// # Safety
/// `conn` must be a valid connection handle.
#[no_mangle]
pub unsafe extern "C" fn ferrous_conn_set_timeout_ms(
    conn: *mut FerrousConnHandle,
    timeout_ms: i64,
) -> i32 {
    clear_last_error();
    if conn.is_null() {
        set_last_error(FERROUS_ERR, "null connection handle");
        return FERROUS_ERR;
    }
    let handle = unsafe { &mut *conn };
    let mut limits = handle.conn.limits().clone();
    limits.timeout_ms = u64::try_from(timeout_ms).ok().filter(|most| *most > 0);
    handle.conn.set_limits(limits);
    FERROUS_OK
}

/// What stops the statements of a connection from another thread.
pub struct FerrousInterruptHandle(InterruptHandle);

/// Gives what `ferrous_interrupt` stops the statements of `conn` with, for
/// those that start after this call. It may be used while `conn` runs a
/// statement in another thread, and after `conn` was closed. Returns null on
/// error (free with `ferrous_interrupt_handle_free`).
///
/// # Safety
/// `conn` must be a valid connection handle that no other thread is using.
#[no_mangle]
pub unsafe extern "C" fn ferrous_interrupt_handle(
    conn: *const FerrousConnHandle,
) -> *mut FerrousInterruptHandle {
    clear_last_error();
    if conn.is_null() {
        set_last_error(FERROUS_ERR, "null connection handle");
        return ptr::null_mut();
    }
    let handle = unsafe { &*conn };
    Box::into_raw(Box::new(FerrousInterruptHandle(
        handle.conn.interrupt_handle(),
    )))
}

/// Asks the statement that the connection of `handle` is running to stop: it
/// fails with `FERROUS_ERR_INTERRUPT` and changes nothing, unless it ends
/// first. Does nothing if none is running. May be called from any thread, and
/// from a signal handler.
///
/// # Safety
/// `handle` must be a handle of `ferrous_interrupt_handle` that was not freed
/// (or null).
#[no_mangle]
pub unsafe extern "C" fn ferrous_interrupt(handle: *const FerrousInterruptHandle) {
    if !handle.is_null() {
        unsafe { &*handle }.0.interrupt();
    }
}

/// # Safety
/// `handle` must be a handle of `ferrous_interrupt_handle` (or null), freed at
/// most once.
#[no_mangle]
pub unsafe extern "C" fn ferrous_interrupt_handle_free(handle: *mut FerrousInterruptHandle) {
    if !handle.is_null() {
        let _ = unsafe { Box::from_raw(handle) };
    }
}

/// Previews `sql` inside a savepoint and returns the JSON [`ferrous_db::PreviewResult`], or
/// null on error (free with `ferrous_string_free`).
///
/// # Safety
/// `conn` must be valid and `sql` a NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn ferrous_preview_json(
    conn: *mut FerrousConnHandle,
    sql: *const c_char,
) -> *mut c_char {
    clear_last_error();
    if conn.is_null() {
        set_last_error(FERROUS_ERR, "null connection handle");
        return ptr::null_mut();
    }
    let handle = unsafe { &mut *conn };
    let res = catch_unwind(AssertUnwindSafe(|| {
        let sql_str = unsafe { read_cstr(sql, "sql") }
            .map_err(|(c, m)| Box::new(Diagnostic::plain(code_to_enum(c), "FfiError", m, None)))?;
        handle
            .conn
            .preview(sql_str)
            .map(|p| p.to_json())
            .map_err(|e| Box::new(handle.conn.diagnose(&e, Some(sql_str))))
    }));
    match res {
        Ok(Ok(json)) => to_cstring_ptr(&json),
        Ok(Err(diag)) => {
            set_last_diagnostic(*diag);
            ptr::null_mut()
        }
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_preview_json");
            ptr::null_mut()
        }
    }
}

/// Saves a named restore point snapshot for `conn`'s database.
///
/// # Safety
/// `conn` must be valid and `name` a NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn ferrous_restore_point_create(
    conn: *const FerrousConnHandle,
    name: *const c_char,
) -> i32 {
    clear_last_error();
    if conn.is_null() {
        set_last_error(FERROUS_ERR, "null connection handle");
        return FERROUS_ERR;
    }
    let handle = unsafe { &*conn };
    let res = catch_unwind(AssertUnwindSafe(|| {
        let name_str = unsafe { read_cstr(name, "name") }
            .map_err(|(c, m)| Box::new(Diagnostic::plain(code_to_enum(c), "FfiError", m, None)))?;
        handle
            .conn
            .create_restore_point(name_str)
            .map_err(|e| Box::new(handle.conn.diagnose(&e, None)))
    }));
    match res {
        Ok(Ok(_)) => FERROUS_OK,
        Ok(Err(diag)) => set_last_diagnostic(*diag),
        Err(_) => {
            set_last_error(
                FERROUS_ERR,
                "internal panic in ferrous_restore_point_create",
            );
            FERROUS_ERR
        }
    }
}

/// Restores `conn`'s database to a named restore point.
///
/// # Safety
/// `conn` must be valid and `name` a NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn ferrous_restore_point_undo(
    conn: *mut FerrousConnHandle,
    name: *const c_char,
) -> i32 {
    clear_last_error();
    if conn.is_null() {
        set_last_error(FERROUS_ERR, "null connection handle");
        return FERROUS_ERR;
    }
    let handle = unsafe { &mut *conn };
    let res = catch_unwind(AssertUnwindSafe(|| {
        let name_str = unsafe { read_cstr(name, "name") }
            .map_err(|(c, m)| Box::new(Diagnostic::plain(code_to_enum(c), "FfiError", m, None)))?;
        handle
            .conn
            .restore_to(name_str)
            .map_err(|e| Box::new(handle.conn.diagnose(&e, None)))
    }));
    match res {
        Ok(Ok(())) => FERROUS_OK,
        Ok(Err(diag)) => set_last_diagnostic(*diag),
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_restore_point_undo");
            FERROUS_ERR
        }
    }
}

/// # Safety
/// `conn` must be a valid connection handle and `sql` a NUL-terminated UTF-8 string.
/// `out_affected` may be null.
#[no_mangle]
pub unsafe extern "C" fn ferrous_execute(
    conn: *mut FerrousConnHandle,
    sql: *const c_char,
    out_affected: *mut i64,
) -> i32 {
    clear_last_error();
    if conn.is_null() {
        set_last_error(FERROUS_ERR, "null connection handle");
        return FERROUS_ERR;
    }
    let handle = unsafe { &mut *conn };
    let res = catch_unwind(AssertUnwindSafe(|| {
        let sql_str = unsafe { read_cstr(sql, "sql") }
            .map_err(|(c, m)| Box::new(Diagnostic::plain(code_to_enum(c), "FfiError", m, None)))?;
        handle
            .conn
            .execute(sql_str)
            .map_err(|e| Box::new(handle.conn.diagnose(&e, Some(sql_str))))
    }));
    match res {
        Ok(Ok(output)) => {
            if !out_affected.is_null() {
                let n = match output {
                    Output::Affected { rows, .. } => rows as i64,
                    Output::Rows(rs) => rs.rows.len() as i64,
                    Output::Done(_) => 0,
                };
                unsafe { *out_affected = n };
            }
            FERROUS_OK
        }
        Ok(Err(diag)) => set_last_diagnostic(*diag),
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_execute");
            FERROUS_ERR
        }
    }
}

/// # Safety
/// `conn` must be a valid connection handle and `sql` a NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn ferrous_query(
    conn: *const FerrousConnHandle,
    sql: *const c_char,
) -> *mut FerrousResultHandle {
    clear_last_error();
    if conn.is_null() {
        set_last_error(FERROUS_ERR, "null connection handle");
        return ptr::null_mut();
    }
    let handle = unsafe { &*conn };
    let res = catch_unwind(AssertUnwindSafe(|| {
        let sql_str = unsafe { read_cstr(sql, "sql") }
            .map_err(|(c, m)| Box::new(Diagnostic::plain(code_to_enum(c), "FfiError", m, None)))?;
        handle
            .conn
            .query(sql_str)
            .map_err(|e| Box::new(handle.conn.diagnose(&e, Some(sql_str))))
    }));
    match res {
        Ok(Ok(rs)) => Box::into_raw(Box::new(FerrousResultHandle { rs })),
        Ok(Err(diag)) => {
            set_last_diagnostic(*diag);
            ptr::null_mut()
        }
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_query");
            ptr::null_mut()
        }
    }
}

/// # Safety
/// `conn` must be a valid connection handle and `sql` a NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn ferrous_prepare(
    conn: *const FerrousConnHandle,
    sql: *const c_char,
) -> *mut FerrousStmtHandle {
    clear_last_error();
    if conn.is_null() {
        set_last_error(FERROUS_ERR, "null connection handle");
        return ptr::null_mut();
    }
    let handle = unsafe { &*conn };
    let res = catch_unwind(AssertUnwindSafe(|| {
        let sql_str = unsafe { read_cstr(sql, "sql") }?;
        handle
            .conn
            .prepare(sql_str)
            .map_err(|e| (error_code(&e), e.to_string()))
    }));
    match res {
        Ok(Ok(stmt)) => {
            let bindings = vec![Param::NULL; stmt.parameter_count()];
            Box::into_raw(Box::new(FerrousStmtHandle { stmt, bindings }))
        }
        Ok(Err((code, msg))) => {
            set_last_error(code, msg);
            ptr::null_mut()
        }
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_prepare");
            ptr::null_mut()
        }
    }
}

/// # Safety
/// `stmt` must be a valid statement handle (or null).
#[no_mangle]
pub unsafe extern "C" fn ferrous_stmt_param_count(stmt: *const FerrousStmtHandle) -> usize {
    if stmt.is_null() {
        return 0;
    }
    unsafe { &*stmt }.stmt.parameter_count()
}

fn bind_slot(stmt: *mut FerrousStmtHandle, index: usize, value: Param) -> i32 {
    clear_last_error();
    if stmt.is_null() {
        set_last_error(FERROUS_ERR, "null statement handle");
        return FERROUS_ERR;
    }
    let handle = unsafe { &mut *stmt };
    if index == 0 || index > handle.bindings.len() {
        set_last_error(
            FERROUS_ERR_SYNTAX,
            format!(
                "parameter index {index} out of range (1..={})",
                handle.bindings.len()
            ),
        );
        return FERROUS_ERR_SYNTAX;
    }
    handle.bindings[index - 1] = value;
    FERROUS_OK
}

/// # Safety
/// `stmt` must be a valid statement handle. `index` is 1-based (`1..=param_count`).
#[no_mangle]
pub unsafe extern "C" fn ferrous_stmt_bind_null(stmt: *mut FerrousStmtHandle, index: usize) -> i32 {
    bind_slot(stmt, index, Param::NULL)
}

/// # Safety
/// `stmt` must be a valid statement handle. `index` is 1-based.
#[no_mangle]
pub unsafe extern "C" fn ferrous_stmt_bind_int(
    stmt: *mut FerrousStmtHandle,
    index: usize,
    val: i64,
) -> i32 {
    bind_slot(stmt, index, Param::from(val))
}

/// # Safety
/// `stmt` must be a valid statement handle. `index` is 1-based.
#[no_mangle]
pub unsafe extern "C" fn ferrous_stmt_bind_real(
    stmt: *mut FerrousStmtHandle,
    index: usize,
    val: f64,
) -> i32 {
    bind_slot(stmt, index, Param::from(val))
}

/// # Safety
/// `stmt` must be a valid statement handle. `index` is 1-based.
#[no_mangle]
pub unsafe extern "C" fn ferrous_stmt_bind_bool(
    stmt: *mut FerrousStmtHandle,
    index: usize,
    val: i32,
) -> i32 {
    bind_slot(stmt, index, Param::from(val != 0))
}

/// # Safety
/// `stmt` must be a valid statement handle. If `len > 0`, `val` must point to `len` valid UTF-8 bytes.
#[no_mangle]
pub unsafe extern "C" fn ferrous_stmt_bind_text(
    stmt: *mut FerrousStmtHandle,
    index: usize,
    val: *const c_char,
    len: usize,
) -> i32 {
    clear_last_error();
    let text = if len == 0 {
        String::new()
    } else if val.is_null() {
        set_last_error(FERROUS_ERR, "null text pointer with non-zero length");
        return FERROUS_ERR;
    } else {
        let bytes = unsafe { slice::from_raw_parts(val as *const u8, len) };
        match std::str::from_utf8(bytes) {
            Ok(s) => s.to_string(),
            Err(_) => {
                set_last_error(FERROUS_ERR, "invalid UTF-8 in ferrous_stmt_bind_text");
                return FERROUS_ERR;
            }
        }
    };
    bind_slot(stmt, index, Param::from(text))
}

/// # Safety
/// `stmt` must be a valid statement handle. If `len > 0`, `val` must point to `len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn ferrous_stmt_bind_blob(
    stmt: *mut FerrousStmtHandle,
    index: usize,
    val: *const u8,
    len: usize,
) -> i32 {
    clear_last_error();
    let bytes = if len == 0 {
        Vec::new()
    } else if val.is_null() {
        set_last_error(FERROUS_ERR, "null blob pointer with non-zero length");
        return FERROUS_ERR;
    } else {
        unsafe { slice::from_raw_parts(val, len) }.to_vec()
    };
    bind_slot(stmt, index, Param::from(bytes))
}

/// # Safety
/// `stmt` must be a valid statement handle (or null).
#[no_mangle]
pub unsafe extern "C" fn ferrous_stmt_clear_bindings(stmt: *mut FerrousStmtHandle) {
    if !stmt.is_null() {
        let handle = unsafe { &mut *stmt };
        handle.bindings.fill(Param::NULL);
    }
}

/// # Safety
/// `stmt` and `conn` must be valid handles. `out_affected` may be null.
#[no_mangle]
pub unsafe extern "C" fn ferrous_stmt_execute(
    stmt: *mut FerrousStmtHandle,
    conn: *mut FerrousConnHandle,
    out_affected: *mut i64,
) -> i32 {
    clear_last_error();
    if stmt.is_null() || conn.is_null() {
        set_last_error(FERROUS_ERR, "null statement or connection handle");
        return FERROUS_ERR;
    }
    let sh = unsafe { &*stmt };
    let ch = unsafe { &mut *conn };
    let res = catch_unwind(AssertUnwindSafe(|| {
        sh.stmt
            .execute_on(&mut ch.conn, sh.bindings.clone())
            .map_err(|e| (error_code(&e), e.to_string()))
    }));
    match res {
        Ok(Ok(output)) => {
            if !out_affected.is_null() {
                let n = match output {
                    Output::Affected { rows, .. } => rows as i64,
                    Output::Rows(rs) => rs.rows.len() as i64,
                    Output::Done(_) => 0,
                };
                unsafe { *out_affected = n };
            }
            FERROUS_OK
        }
        Ok(Err((code, msg))) => {
            set_last_error(code, msg);
            code
        }
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_stmt_execute");
            FERROUS_ERR
        }
    }
}

/// # Safety
/// `stmt` and `conn` must be valid handles.
#[no_mangle]
pub unsafe extern "C" fn ferrous_stmt_query(
    stmt: *const FerrousStmtHandle,
    conn: *const FerrousConnHandle,
) -> *mut FerrousResultHandle {
    clear_last_error();
    if stmt.is_null() || conn.is_null() {
        set_last_error(FERROUS_ERR, "null statement or connection handle");
        return ptr::null_mut();
    }
    let sh = unsafe { &*stmt };
    let ch = unsafe { &*conn };
    let res = catch_unwind(AssertUnwindSafe(|| {
        sh.stmt
            .query_on(&ch.conn, sh.bindings.clone())
            .map_err(|e| (error_code(&e), e.to_string()))
    }));
    match res {
        Ok(Ok(rs)) => Box::into_raw(Box::new(FerrousResultHandle { rs })),
        Ok(Err((code, msg))) => {
            set_last_error(code, msg);
            ptr::null_mut()
        }
        Err(_) => {
            set_last_error(FERROUS_ERR, "internal panic in ferrous_stmt_query");
            ptr::null_mut()
        }
    }
}

/// # Safety
/// `stmt` must be a handle returned by `ferrous_prepare` (or null), freed at most once.
#[no_mangle]
pub unsafe extern "C" fn ferrous_stmt_free(stmt: *mut FerrousStmtHandle) {
    if !stmt.is_null() {
        let _ = unsafe { Box::from_raw(stmt) };
    }
}

/// # Safety
/// `res` must be a valid result handle (or null).
#[no_mangle]
pub unsafe extern "C" fn ferrous_result_row_count(res: *const FerrousResultHandle) -> usize {
    if res.is_null() {
        return 0;
    }
    unsafe { &*res }.rs.rows.len()
}

/// # Safety
/// `res` must be a valid result handle (or null).
#[no_mangle]
pub unsafe extern "C" fn ferrous_result_col_count(res: *const FerrousResultHandle) -> usize {
    if res.is_null() {
        return 0;
    }
    unsafe { &*res }.rs.columns.len()
}

/// # Safety
/// `res` must be a valid result handle (or null).
#[no_mangle]
pub unsafe extern "C" fn ferrous_result_col_name(
    res: *const FerrousResultHandle,
    col: usize,
) -> *mut c_char {
    if res.is_null() {
        return ptr::null_mut();
    }
    match unsafe { &*res }.rs.columns.get(col) {
        Some(name) => to_cstring_ptr(name),
        None => ptr::null_mut(),
    }
}

/// # Safety
/// `res` must be a valid result handle (or null).
#[no_mangle]
pub unsafe extern "C" fn ferrous_result_cell_type(
    res: *const FerrousResultHandle,
    row: usize,
    col: usize,
) -> i32 {
    if res.is_null() {
        return FERROUS_TYPE_NULL;
    }
    let cell = unsafe { &*res }
        .rs
        .rows
        .get(row)
        .and_then(|r| r.get(col))
        .and_then(Option::as_ref);
    match cell {
        None => FERROUS_TYPE_NULL,
        Some(DataType::Integer(_)) => FERROUS_TYPE_INTEGER,
        Some(DataType::Real(_)) => FERROUS_TYPE_REAL,
        Some(DataType::Text(_)) => FERROUS_TYPE_TEXT,
        Some(DataType::Boolean(_)) => FERROUS_TYPE_BOOLEAN,
        Some(DataType::Blob(_)) => FERROUS_TYPE_BLOB,
    }
}

/// # Safety
/// `res` must be a valid result handle (or null).
#[no_mangle]
pub unsafe extern "C" fn ferrous_result_cell_int(
    res: *const FerrousResultHandle,
    row: usize,
    col: usize,
) -> i64 {
    if res.is_null() {
        return 0;
    }
    match unsafe { &*res }
        .rs
        .rows
        .get(row)
        .and_then(|r| r.get(col))
        .and_then(Option::as_ref)
    {
        Some(DataType::Integer(n)) => *n,
        _ => 0,
    }
}

/// # Safety
/// `res` must be a valid result handle (or null).
#[no_mangle]
pub unsafe extern "C" fn ferrous_result_cell_real(
    res: *const FerrousResultHandle,
    row: usize,
    col: usize,
) -> f64 {
    if res.is_null() {
        return 0.0;
    }
    match unsafe { &*res }
        .rs
        .rows
        .get(row)
        .and_then(|r| r.get(col))
        .and_then(Option::as_ref)
    {
        Some(DataType::Real(r)) => r.get(),
        Some(DataType::Integer(n)) => *n as f64,
        _ => 0.0,
    }
}

/// # Safety
/// `res` must be a valid result handle (or null).
#[no_mangle]
pub unsafe extern "C" fn ferrous_result_cell_bool(
    res: *const FerrousResultHandle,
    row: usize,
    col: usize,
) -> i32 {
    if res.is_null() {
        return 0;
    }
    match unsafe { &*res }
        .rs
        .rows
        .get(row)
        .and_then(|r| r.get(col))
        .and_then(Option::as_ref)
    {
        Some(DataType::Boolean(b)) => i32::from(*b),
        _ => 0,
    }
}

/// # Safety
/// `res` must be a valid result handle (or null). Returned string must be freed with `ferrous_string_free`.
#[no_mangle]
pub unsafe extern "C" fn ferrous_result_cell_text(
    res: *const FerrousResultHandle,
    row: usize,
    col: usize,
) -> *mut c_char {
    if res.is_null() {
        return ptr::null_mut();
    }
    match unsafe { &*res }
        .rs
        .rows
        .get(row)
        .and_then(|r| r.get(col))
        .and_then(Option::as_ref)
    {
        Some(val) => to_cstring_ptr(&val.get_value()),
        None => ptr::null_mut(),
    }
}

/// Returns a borrowed pointer to a `BLOB` cell's bytes (valid until
/// `ferrous_result_free(res)`), writing its byte length to `*out_len`.
/// Returns `NULL` (and writes `0` to `*out_len`) if the cell is not a `BLOB`.
///
/// # Safety
/// `res` must be a valid result handle (or null); `out_len` may be null.
#[no_mangle]
pub unsafe extern "C" fn ferrous_result_cell_blob(
    res: *const FerrousResultHandle,
    row: usize,
    col: usize,
    out_len: *mut usize,
) -> *const u8 {
    if !out_len.is_null() {
        unsafe { *out_len = 0 };
    }
    if res.is_null() {
        return ptr::null();
    }
    match unsafe { &*res }
        .rs
        .rows
        .get(row)
        .and_then(|r| r.get(col))
        .and_then(Option::as_ref)
    {
        Some(DataType::Blob(bytes)) => {
            if !out_len.is_null() {
                unsafe { *out_len = bytes.len() };
            }
            bytes.as_ptr()
        }
        _ => ptr::null(),
    }
}

/// # Safety
/// `res` must be a handle returned by `ferrous_query` or `ferrous_stmt_query` (or null),
/// freed at most once.
#[no_mangle]
pub unsafe extern "C" fn ferrous_result_free(res: *mut FerrousResultHandle) {
    if !res.is_null() {
        let _ = unsafe { Box::from_raw(res) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c_abi_end_to_end_roundtrip() {
        unsafe {
            let ver = CStr::from_ptr(ferrous_version()).to_str().unwrap();
            assert!(!ver.is_empty());

            let db = ferrous_open_in_memory();
            assert!(!db.is_null());
            let conn = ferrous_connect(db);
            assert!(!conn.is_null());

            let create = CString::new(
                "CREATE TABLE t (id INT PRIMARY KEY, name TEXT, score REAL, ok BOOLEAN, payload BLOB)",
            )
            .unwrap();
            assert_eq!(
                ferrous_execute(conn, create.as_ptr(), ptr::null_mut()),
                FERROUS_OK
            );

            // Prepared statements + explicit transaction + BLOB roundtrip.
            assert_eq!(ferrous_begin(conn), FERROUS_OK);
            let ins_sql = CString::new("INSERT INTO t VALUES (?, ?, ?, ?, ?)").unwrap();
            let stmt = ferrous_prepare(conn, ins_sql.as_ptr());
            assert!(!stmt.is_null());
            assert_eq!(ferrous_stmt_param_count(stmt), 5);

            let blob_in = [0xDEu8, 0xAD, 0xBE, 0xEF];
            assert_eq!(ferrous_stmt_bind_int(stmt, 1, 1), FERROUS_OK);
            assert_eq!(
                ferrous_stmt_bind_text(stmt, 2, c"Ada".as_ptr(), 3),
                FERROUS_OK
            );
            assert_eq!(ferrous_stmt_bind_real(stmt, 3, 9.5), FERROUS_OK);
            assert_eq!(ferrous_stmt_bind_bool(stmt, 4, 1), FERROUS_OK);
            assert_eq!(
                ferrous_stmt_bind_blob(stmt, 5, blob_in.as_ptr(), blob_in.len()),
                FERROUS_OK
            );
            let mut affected = -1i64;
            assert_eq!(ferrous_stmt_execute(stmt, conn, &mut affected), FERROUS_OK);
            assert_eq!(affected, 1);

            ferrous_stmt_clear_bindings(stmt);
            assert_eq!(ferrous_stmt_bind_int(stmt, 1, 2), FERROUS_OK);
            assert_eq!(ferrous_stmt_bind_null(stmt, 2), FERROUS_OK);
            assert_eq!(ferrous_stmt_bind_real(stmt, 3, 7.0), FERROUS_OK);
            assert_eq!(ferrous_stmt_bind_bool(stmt, 4, 0), FERROUS_OK);
            assert_eq!(ferrous_stmt_bind_null(stmt, 5), FERROUS_OK);
            assert_eq!(ferrous_stmt_execute(stmt, conn, &mut affected), FERROUS_OK);
            assert_eq!(ferrous_commit(conn), FERROUS_OK);
            ferrous_stmt_free(stmt);

            // Prepared SELECT query + BLOB cell inspection.
            let q_sql =
                CString::new("SELECT id, name, score, ok, payload FROM t WHERE id = ?").unwrap();
            let qstmt = ferrous_prepare(conn, q_sql.as_ptr());
            assert!(!qstmt.is_null());
            assert_eq!(ferrous_stmt_bind_int(qstmt, 1, 1), FERROUS_OK);
            let res = ferrous_stmt_query(qstmt, conn);
            assert!(!res.is_null());
            assert_eq!(ferrous_result_row_count(res), 1);
            assert_eq!(ferrous_result_col_count(res), 5);
            assert_eq!(ferrous_result_cell_type(res, 0, 0), FERROUS_TYPE_INTEGER);
            assert_eq!(ferrous_result_cell_int(res, 0, 0), 1);
            assert_eq!(ferrous_result_cell_type(res, 0, 1), FERROUS_TYPE_TEXT);
            let txt = ferrous_result_cell_text(res, 0, 1);
            assert_eq!(CStr::from_ptr(txt).to_str().unwrap(), "Ada");
            ferrous_string_free(txt);
            assert_eq!(ferrous_result_cell_type(res, 0, 2), FERROUS_TYPE_REAL);
            assert!((ferrous_result_cell_real(res, 0, 2) - 9.5).abs() < 1e-9);
            assert_eq!(ferrous_result_cell_type(res, 0, 3), FERROUS_TYPE_BOOLEAN);
            assert_eq!(ferrous_result_cell_bool(res, 0, 3), 1);
            assert_eq!(ferrous_result_cell_type(res, 0, 4), FERROUS_TYPE_BLOB);
            let mut blen = 0usize;
            let bptr = ferrous_result_cell_blob(res, 0, 4, &mut blen);
            assert!(!bptr.is_null());
            assert_eq!(slice::from_raw_parts(bptr, blen), &blob_in);
            ferrous_result_free(res);
            ferrous_stmt_free(qstmt);

            // Typed error codes: NOT_FOUND and CONSTRAINT.
            let bad = CString::new("SELECT * FROM missing_table").unwrap();
            assert!(ferrous_query(conn, bad.as_ptr()).is_null());
            assert_eq!(ferrous_last_error_code(), FERROUS_ERR_NOT_FOUND);
            let err = ferrous_last_error();
            assert!(!err.is_null());
            ferrous_string_free(err);

            let dup = CString::new("INSERT INTO t (id) VALUES (1)").unwrap();
            assert_eq!(
                ferrous_execute(conn, dup.as_ptr(), ptr::null_mut()),
                FERROUS_ERR_CONSTRAINT
            );
            assert_eq!(ferrous_last_error_code(), FERROUS_ERR_CONSTRAINT);

            // Concurrent MVCC conflict returns FERROUS_ERR_CONFLICT.
            let conn2 = ferrous_connect(db);
            assert_eq!(ferrous_begin_concurrent(conn), FERROUS_OK);
            assert_eq!(ferrous_begin_concurrent(conn2), FERROUS_OK);
            let u1 = CString::new("UPDATE t SET name = 'c1' WHERE id = 1").unwrap();
            let u2 = CString::new("UPDATE t SET name = 'c2' WHERE id = 1").unwrap();
            assert_eq!(
                ferrous_execute(conn, u1.as_ptr(), ptr::null_mut()),
                FERROUS_OK
            );
            assert_eq!(
                ferrous_execute(conn2, u2.as_ptr(), ptr::null_mut()),
                FERROUS_OK
            );
            assert_eq!(ferrous_commit(conn), FERROUS_OK);
            assert_eq!(ferrous_commit(conn2), FERROUS_ERR_CONFLICT);
            assert_eq!(ferrous_last_error_code(), FERROUS_ERR_CONFLICT);
            ferrous_conn_close(conn2);

            assert_eq!(ferrous_checkpoint(db, 1), FERROUS_OK);

            ferrous_conn_close(conn);
            ferrous_close(db);
        }
    }

    #[test]
    fn ffi_read_only_and_diagnostic_json() {
        unsafe {
            let dir = std::env::temp_dir().join(format!("ferrous_ffi_ro_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let db_path = dir.join("ro.ferrous");
            let path_c = CString::new(db_path.to_str().unwrap()).unwrap();

            // Seed database
            let db = ferrous_open(path_c.as_ptr());
            assert!(!db.is_null());
            let conn = ferrous_connect(db);
            let ddl = CString::new("CREATE TABLE users (id INTEGER PRIMARY KEY)").unwrap();
            assert_eq!(
                ferrous_execute(conn, ddl.as_ptr(), ptr::null_mut()),
                FERROUS_OK
            );
            let ins = CString::new("INSERT INTO users VALUES (1)").unwrap();
            assert_eq!(
                ferrous_execute(conn, ins.as_ptr(), ptr::null_mut()),
                FERROUS_OK
            );
            ferrous_conn_close(conn);
            ferrous_close(db);

            // Reopen read-only
            let ro_db = ferrous_open_read_only(path_c.as_ptr());
            assert!(!ro_db.is_null());
            let ro_conn = ferrous_connect(ro_db);

            // Write fails with FERROUS_ERR_READONLY and exposes Diagnostic JSON
            let ins2 = CString::new("INSERT INTO users VALUES (2)").unwrap();
            assert_eq!(
                ferrous_execute(ro_conn, ins2.as_ptr(), ptr::null_mut()),
                FERROUS_ERR_READONLY
            );
            let diag_ptr = ferrous_last_diagnostic_json();
            assert!(!diag_ptr.is_null());
            let diag_json = CStr::from_ptr(diag_ptr).to_str().unwrap().to_string();
            ferrous_string_free(diag_ptr);
            assert!(
                diag_json.contains("\"code\":\"FERROUS_ERR_READONLY\""),
                "{diag_json}"
            );
            assert!(diag_json.contains("\"hint\":"), "{diag_json}");

            // Typo query includes suggestions in Diagnostic JSON
            let typo = CString::new("SELECT * FROM usrs").unwrap();
            assert!(ferrous_query(ro_conn, typo.as_ptr()).is_null());
            let diag_ptr = ferrous_last_diagnostic_json();
            assert!(!diag_ptr.is_null());
            let diag_json = CStr::from_ptr(diag_ptr).to_str().unwrap().to_string();
            ferrous_string_free(diag_ptr);
            assert!(
                diag_json.contains("\"suggestions\":[\"users\"]"),
                "{diag_json}"
            );

            ferrous_conn_close(ro_conn);
            ferrous_close(ro_db);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn ffi_limits_preview_and_restore_points() {
        unsafe {
            let db = ferrous_open_in_memory();
            let conn = ferrous_connect(db);
            let ddl =
                CString::new("CREATE TABLE items (id INTEGER PRIMARY KEY, n INTEGER)").unwrap();
            assert_eq!(
                ferrous_execute(conn, ddl.as_ptr(), ptr::null_mut()),
                FERROUS_OK
            );
            let ins = CString::new("INSERT INTO items VALUES (1, 10), (2, 20), (3, 30)").unwrap();
            assert_eq!(
                ferrous_execute(conn, ins.as_ptr(), ptr::null_mut()),
                FERROUS_OK
            );

            // Save restore point
            let rp = CString::new("start").unwrap();
            assert_eq!(ferrous_restore_point_create(conn, rp.as_ptr()), FERROUS_OK);

            // Apply limits: require WHERE, disallow DROP, max 2 rows
            assert_eq!(ferrous_conn_set_limits(conn, 1, 1, 1, 0, 0, 2), FERROUS_OK);

            let del_all = CString::new("DELETE FROM items").unwrap();
            assert_eq!(
                ferrous_execute(conn, del_all.as_ptr(), ptr::null_mut()),
                FERROUS_ERR_LIMIT
            );
            let drop_tbl = CString::new("DROP TABLE items").unwrap();
            assert_eq!(
                ferrous_execute(conn, drop_tbl.as_ptr(), ptr::null_mut()),
                FERROUS_ERR_LIMIT
            );
            let upd3 = CString::new("UPDATE items SET n = 99 WHERE id >= 1").unwrap();
            assert_eq!(
                ferrous_execute(conn, upd3.as_ptr(), ptr::null_mut()),
                FERROUS_ERR_LIMIT
            );

            // Preview 1-row update succeeds and returns JSON without mutating
            let upd1 = CString::new("UPDATE items SET n = 55 WHERE id = 1").unwrap();
            let prev = ferrous_preview_json(conn, upd1.as_ptr());
            assert!(!prev.is_null());
            let prev_str = CStr::from_ptr(prev).to_str().unwrap().to_string();
            ferrous_string_free(prev);
            assert!(prev_str.contains("\"rows_affected\":1"), "{prev_str}");

            // Execute 1-row update then undo back to restore point
            assert_eq!(
                ferrous_execute(conn, upd1.as_ptr(), ptr::null_mut()),
                FERROUS_OK
            );
            assert_eq!(ferrous_restore_point_undo(conn, rp.as_ptr()), FERROUS_OK);

            let q = CString::new("SELECT n FROM items WHERE id = 1").unwrap();
            let res = ferrous_query(conn, q.as_ptr());
            assert_eq!(ferrous_result_cell_int(res, 0, 0), 10);
            ferrous_result_free(res);

            ferrous_conn_close(conn);
            ferrous_close(db);
        }
    }

    #[test]
    fn a_statement_is_stopped_by_its_time_and_from_another_thread() {
        unsafe {
            let db = ferrous_open_in_memory();
            let conn = ferrous_connect(db);
            let run = |sql: &str| {
                let sql = CString::new(sql).unwrap();
                ferrous_execute(conn, sql.as_ptr(), ptr::null_mut())
            };
            assert_eq!(run("CREATE TABLE n (i INTEGER)"), FERROUS_OK);
            let numbers = "INSERT INTO n WITH RECURSIVE up (i) AS (SELECT 1 UNION ALL \
                           SELECT i + 1 FROM up WHERE i < 400) SELECT i FROM up";
            assert_eq!(run(numbers), FERROUS_OK);
            let every = "INSERT INTO n SELECT a.i FROM n a CROSS JOIN n b CROSS JOIN n c";

            assert_eq!(ferrous_conn_set_timeout_ms(conn, 50), FERROUS_OK);
            // The other limits leave it as it is.
            assert_eq!(ferrous_conn_set_limits(conn, 1, 1, 1, 1, 1, -1), FERROUS_OK);
            assert_eq!(run(every), FERROUS_ERR_LIMIT);
            assert_eq!(ferrous_conn_set_timeout_ms(conn, 0), FERROUS_OK);

            let handle = ferrous_interrupt_handle(conn);
            let other = handle as usize;
            let stop = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                ferrous_interrupt(other as *const FerrousInterruptHandle);
            });
            assert_eq!(run(every), FERROUS_ERR_INTERRUPT);
            stop.join().unwrap();
            assert_eq!(ferrous_last_error_code(), FERROUS_ERR_INTERRUPT);

            let count = CString::new("SELECT COUNT(*) FROM n").unwrap();
            let rows = ferrous_query(conn, count.as_ptr());
            assert_eq!(ferrous_result_cell_int(rows, 0, 0), 400);
            ferrous_result_free(rows);
            ferrous_conn_close(conn);
            ferrous_interrupt(handle);
            ferrous_interrupt_handle_free(handle);
            ferrous_interrupt(ptr::null());
            ferrous_close(db);
        }
    }
}
