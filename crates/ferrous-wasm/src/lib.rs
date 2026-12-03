//! WebAssembly (`wasm32-unknown-unknown`) runtime and browser storage bridge
//! for FerrousDB.
//!
//! Works both as a Rust library (for native testing and Rust/WASM apps) and as
//! a standalone `cdylib` `.wasm` module exposing a minimal linear-memory ABI
//! for JavaScript/TypeScript hosts backed by OPFS or IndexedDB.

use std::collections::HashMap;
use std::sync::Mutex;

use ferrous_db::{DataType, FerrousDB};
use serde_json::{json, Value};

/// Host-provided byte persistence backend for browser environments (such as
/// Origin Private File System / OPFS, IndexedDB, or localStorage).
pub trait BrowserStorageBackend {
    /// Loads the persisted `.ferrous` v2 database image for `key`, if present.
    fn load_bytes(&self, key: &str) -> Result<Option<Vec<u8>>, String>;

    /// Persists the `.ferrous` v2 database image for `key`.
    fn save_bytes(&self, key: &str, bytes: &[u8]) -> Result<(), String>;
}

/// Simple in-memory implementation of [`BrowserStorageBackend`] for tests and
/// ephemeral sessions.
#[derive(Default)]
pub struct InMemoryBrowserStorage {
    entries: Mutex<HashMap<String, Vec<u8>>>,
}

impl InMemoryBrowserStorage {
    pub fn new() -> Self {
        Self::default()
    }
}

impl BrowserStorageBackend for InMemoryBrowserStorage {
    fn load_bytes(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        let guard = self.entries.lock().map_err(|_| "storage lock poisoned")?;
        Ok(guard.get(key).cloned())
    }

    fn save_bytes(&self, key: &str, bytes: &[u8]) -> Result<(), String> {
        let mut guard = self.entries.lock().map_err(|_| "storage lock poisoned")?;
        guard.insert(key.to_string(), bytes.to_vec());
        Ok(())
    }
}

/// WebAssembly-friendly database handle built on FerrousDB's Format v2 engine.
pub struct WasmDatabase {
    db: Mutex<FerrousDB>,
}

impl WasmDatabase {
    /// Opens a fresh in-memory database.
    pub fn open_memory() -> Result<Self, String> {
        Ok(Self {
            db: Mutex::new(FerrousDB::in_memory()),
        })
    }

    /// Opens a database from a previously exported Format v2 byte slice.
    pub fn open_from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let db = FerrousDB::from_bytes(bytes).map_err(|e| e.to_string())?;
        Ok(Self { db: Mutex::new(db) })
    }

    /// Opens a database from a [`BrowserStorageBackend`] key, creating an empty
    /// database if the key does not exist yet.
    pub fn open_with_backend(
        backend: &dyn BrowserStorageBackend,
        key: &str,
    ) -> Result<Self, String> {
        match backend.load_bytes(key)? {
            Some(bytes) if !bytes.is_empty() => Self::open_from_bytes(&bytes),
            _ => Self::open_memory(),
        }
    }

    /// Executes any SQL statement (DDL, DML, or query) and returns the formatted
    /// result string.
    pub fn execute(&self, sql: &str) -> Result<String, String> {
        let mut db = self.db.lock().map_err(|_| "database lock poisoned")?;
        db.execute(sql)
            .map(|out| out.to_string())
            .map_err(|e| e.to_string())
    }

    /// Runs a `SELECT` query and returns a structured JSON string:
    /// `{"columns": [...], "rows": [[...], ...]}`.
    pub fn query_json(&self, sql: &str) -> Result<String, String> {
        let db = self.db.lock().map_err(|_| "database lock poisoned")?;
        let rs = db.query(sql).map_err(|e| e.to_string())?;
        let rows: Vec<Vec<Value>> = rs
            .rows
            .iter()
            .map(|row| row.iter().map(datatype_to_json).collect())
            .collect();
        let payload = json!({
            "columns": rs.columns,
            "rows": rows,
        });
        serde_json::to_string(&payload).map_err(|e| e.to_string())
    }

    /// Serializes the full database state to Format v2 bytes suitable for OPFS
    /// or IndexedDB persistence.
    pub fn export_bytes(&self) -> Result<Vec<u8>, String> {
        let db = self.db.lock().map_err(|_| "database lock poisoned")?;
        db.to_bytes().map_err(|e| e.to_string())
    }

    /// Flushes the current database image into a [`BrowserStorageBackend`].
    pub fn flush_to_backend(
        &self,
        backend: &dyn BrowserStorageBackend,
        key: &str,
    ) -> Result<(), String> {
        let bytes = self.export_bytes()?;
        backend.save_bytes(key, &bytes)
    }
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

/// Raw linear-memory WebAssembly ABI exports for JS/TS hosts on `wasm32`.
#[cfg(target_arch = "wasm32")]
pub mod wasm_abi {
    use super::WasmDatabase;
    use std::slice;

    /// Allocates `len` bytes in WASM linear memory for host-to-guest transfers.
    #[no_mangle]
    pub extern "C" fn ferrous_wasm_alloc(len: usize) -> *mut u8 {
        let mut buf = Vec::<u8>::with_capacity(len);
        let ptr = buf.as_mut_ptr();
        std::mem::forget(buf);
        ptr
    }

    /// Frees a buffer previously allocated by [`ferrous_wasm_alloc`].
    ///
    /// # Safety
    /// `ptr` must have been allocated with capacity `len` via `ferrous_wasm_alloc`.
    #[no_mangle]
    pub unsafe extern "C" fn ferrous_wasm_dealloc(ptr: *mut u8, len: usize) {
        if !ptr.is_null() {
            let _ = unsafe { Vec::from_raw_parts(ptr, 0, len) };
        }
    }

    /// Opens an in-memory database and returns an opaque handle (`0` on error).
    #[no_mangle]
    pub extern "C" fn ferrous_wasm_open_memory() -> *mut WasmDatabase {
        match WasmDatabase::open_memory() {
            Ok(db) => Box::into_raw(Box::new(db)),
            Err(_) => std::ptr::null_mut(),
        }
    }

    /// Opens a database from a Format v2 image slice in linear memory.
    ///
    /// # Safety
    /// `ptr` must point to `len` valid bytes.
    #[no_mangle]
    pub unsafe extern "C" fn ferrous_wasm_open_bytes(
        ptr: *const u8,
        len: usize,
    ) -> *mut WasmDatabase {
        if ptr.is_null() {
            return std::ptr::null_mut();
        }
        let bytes = unsafe { slice::from_raw_parts(ptr, len) };
        match WasmDatabase::open_from_bytes(bytes) {
            Ok(db) => Box::into_raw(Box::new(db)),
            Err(_) => std::ptr::null_mut(),
        }
    }

    /// Closes a database handle opened via `ferrous_wasm_open_*`.
    ///
    /// # Safety
    /// `handle` must be null or a valid pointer returned by `ferrous_wasm_open_*`.
    #[no_mangle]
    pub unsafe extern "C" fn ferrous_wasm_close(handle: *mut WasmDatabase) {
        if !handle.is_null() {
            let _ = unsafe { Box::from_raw(handle) };
        }
    }

    /// Executes a UTF-8 SQL statement. Returns `0` on success, non-zero on error.
    ///
    /// # Safety
    /// `handle` must be valid and `sql_ptr` must point to `sql_len` UTF-8 bytes.
    #[no_mangle]
    pub unsafe extern "C" fn ferrous_wasm_execute(
        handle: *mut WasmDatabase,
        sql_ptr: *const u8,
        sql_len: usize,
    ) -> i32 {
        if handle.is_null() || sql_ptr.is_null() {
            return -1;
        }
        let db = unsafe { &*handle };
        let bytes = unsafe { slice::from_raw_parts(sql_ptr, sql_len) };
        let Ok(sql) = std::str::from_utf8(bytes) else {
            return -2;
        };
        if db.execute(sql).is_ok() {
            0
        } else {
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasm_database_executes_queries_and_persists_via_browser_backend() {
        let storage = InMemoryBrowserStorage::new();
        let db = WasmDatabase::open_with_backend(&storage, "app.ferrous").unwrap();
        db.execute("CREATE TABLE notes (id INTEGER PRIMARY KEY, title TEXT NOT NULL)")
            .unwrap();
        db.execute("INSERT INTO notes VALUES (1, 'hello wasm'), (2, 'opfs ready')")
            .unwrap();

        let json_out = db
            .query_json("SELECT id, title FROM notes ORDER BY id")
            .unwrap();
        let parsed: Value = serde_json::from_str(&json_out).unwrap();
        assert_eq!(parsed["columns"], json!(["id", "title"]));
        assert_eq!(
            parsed["rows"],
            json!([[1, "hello wasm"], [2, "opfs ready"]])
        );

        db.flush_to_backend(&storage, "app.ferrous").unwrap();

        // Reload in a brand-new WasmDatabase instance from the browser storage backend.
        let reloaded = WasmDatabase::open_with_backend(&storage, "app.ferrous").unwrap();
        let reloaded_json = reloaded.query_json("SELECT COUNT(*) FROM notes").unwrap();
        let reloaded_val: Value = serde_json::from_str(&reloaded_json).unwrap();
        assert_eq!(reloaded_val["rows"], json!([[2]]));
    }
}
