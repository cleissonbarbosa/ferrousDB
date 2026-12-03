//! Stable, panic-safe C-ABI (`extern "C"`) bindings for FerrousDB.
//!
//! Matches the C99 header in `crates/ferrous-ffi/include/ferrousdb.h`.
//! Every entry point wraps execution in `catch_unwind` and records detailed
//! errors in a thread-local buffer retrievable via [`ferrous_last_error`].

use std::{
    cell::RefCell,
    ffi::{c_char, CStr, CString},
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
};

use ferrous_db::{Connection, DataType, Database, Output, ResultSet};

pub const FERROUS_OK: i32 = 0;
pub const FERROUS_ERR: i32 = 1;

pub const FERROUS_TYPE_NULL: i32 = 0;
pub const FERROUS_TYPE_INTEGER: i32 = 1;
pub const FERROUS_TYPE_REAL: i32 = 2;
pub const FERROUS_TYPE_TEXT: i32 = 3;
pub const FERROUS_TYPE_BOOLEAN: i32 = 4;
pub const FERROUS_TYPE_BLOB: i32 = 5;

const VERSION_CSTR: &[u8] = concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes();

thread_local! {
    static LAST_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn set_last_error(msg: impl Into<String>) {
    LAST_ERROR.with(|slot| *slot.borrow_mut() = Some(msg.into()));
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

unsafe fn read_cstr<'a>(ptr: *const c_char, arg: &str) -> Result<&'a str, String> {
    if ptr.is_null() {
        return Err(format!("null pointer passed for '{arg}'"));
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map_err(|_| format!("invalid UTF-8 passed for '{arg}'"))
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

#[no_mangle]
pub extern "C" fn ferrous_version() -> *const c_char {
    VERSION_CSTR.as_ptr() as *const c_char
}

#[no_mangle]
pub extern "C" fn ferrous_last_error() -> *mut c_char {
    LAST_ERROR.with(|slot| match slot.borrow().as_deref() {
        Some(msg) => to_cstring_ptr(msg),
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
        let path_str = unsafe { read_cstr(path, "path") }?;
        Database::open(path_str).map_err(|e| e.to_string())
    });
    match res {
        Ok(Ok(db)) => Box::into_raw(Box::new(FerrousDbHandle { db })),
        Ok(Err(msg)) => {
            set_last_error(msg);
            ptr::null_mut()
        }
        Err(_) => {
            set_last_error("internal panic in ferrous_open");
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
            set_last_error("internal panic in ferrous_open_in_memory");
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
            return Err("null encryption key pointer".to_string());
        }
        let mut key_arr = [0u8; 32];
        unsafe { ptr::copy_nonoverlapping(key, key_arr.as_mut_ptr(), 32) };
        Database::open_encrypted(path_str, key_arr).map_err(|e| e.to_string())
    });
    match res {
        Ok(Ok(db)) => Box::into_raw(Box::new(FerrousDbHandle { db })),
        Ok(Err(msg)) => {
            set_last_error(msg);
            ptr::null_mut()
        }
        Err(_) => {
            set_last_error("internal panic in ferrous_open_encrypted");
            ptr::null_mut()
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
        set_last_error("null database handle");
        return ptr::null_mut();
    }
    let handle = unsafe { &*db };
    match catch_unwind(AssertUnwindSafe(|| handle.db.connect())) {
        Ok(conn) => Box::into_raw(Box::new(FerrousConnHandle { conn })),
        Err(_) => {
            set_last_error("internal panic in ferrous_connect");
            ptr::null_mut()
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
        set_last_error("null connection handle");
        return FERROUS_ERR;
    }
    let handle = unsafe { &mut *conn };
    let res = catch_unwind(AssertUnwindSafe(|| {
        let sql_str = unsafe { read_cstr(sql, "sql") }?;
        handle.conn.execute(sql_str).map_err(|e| e.to_string())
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
        Ok(Err(msg)) => {
            set_last_error(msg);
            FERROUS_ERR
        }
        Err(_) => {
            set_last_error("internal panic in ferrous_execute");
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
        set_last_error("null connection handle");
        return ptr::null_mut();
    }
    let handle = unsafe { &*conn };
    let res = catch_unwind(AssertUnwindSafe(|| {
        let sql_str = unsafe { read_cstr(sql, "sql") }?;
        handle.conn.query(sql_str).map_err(|e| e.to_string())
    }));
    match res {
        Ok(Ok(rs)) => Box::into_raw(Box::new(FerrousResultHandle { rs })),
        Ok(Err(msg)) => {
            set_last_error(msg);
            ptr::null_mut()
        }
        Err(_) => {
            set_last_error("internal panic in ferrous_query");
            ptr::null_mut()
        }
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

/// # Safety
/// `res` must be a handle returned by `ferrous_query` (or null), freed at most once.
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
                "CREATE TABLE t (id INT PRIMARY KEY, name TEXT, score REAL, ok BOOLEAN)",
            )
            .unwrap();
            assert_eq!(
                ferrous_execute(conn, create.as_ptr(), ptr::null_mut()),
                FERROUS_OK
            );

            let ins =
                CString::new("INSERT INTO t VALUES (1, 'Ada', 9.5, true), (2, NULL, 7.0, false)")
                    .unwrap();
            let mut affected = -1i64;
            assert_eq!(
                ferrous_execute(conn, ins.as_ptr(), &mut affected),
                FERROUS_OK
            );
            assert_eq!(affected, 2);

            let sel = CString::new("SELECT id, name, score, ok FROM t ORDER BY id").unwrap();
            let res = ferrous_query(conn, sel.as_ptr());
            assert!(!res.is_null());
            assert_eq!(ferrous_result_row_count(res), 2);
            assert_eq!(ferrous_result_col_count(res), 4);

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
            assert_eq!(ferrous_result_cell_type(res, 1, 1), FERROUS_TYPE_NULL);

            // Error handling path
            let bad = CString::new("SELECT * FROM missing_table").unwrap();
            assert!(ferrous_query(conn, bad.as_ptr()).is_null());
            let err = ferrous_last_error();
            assert!(!err.is_null());
            let err_str = CStr::from_ptr(err).to_str().unwrap();
            assert!(err_str.contains("missing_table"), "{err_str}");
            ferrous_string_free(err);

            ferrous_result_free(res);
            ferrous_conn_close(conn);
            ferrous_close(db);
        }
    }
}
