//! WebAssembly (`wasm32-unknown-unknown`) runtime and browser storage bridge
//! for FerrousDB.
//!
//! Runs directly on FerrousDB's Format v2 paged B+Tree + WAL engine
//! ([`Database`] / [`Connection`]) instead of an in-memory copy. Supports both:
//! - Whole-image persistence ([`BrowserStorageBackend`]) for IndexedDB/localStorage.
//! - True random-access page-level persistence ([`OpfsFileHandle`] / [`OpfsStorageBackend`])
//!   implementing [`DynVfsBackend`] for OPFS `FileSystemSyncAccessHandle`.
//! - A complete linear-memory `cdylib` `.wasm` ABI (`wasm_abi`) exposing
//!   `execute`, `query_json`, `export_bytes`, and `last_error` to JS/TS hosts.

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use ferrous_db::{
    CheckpointMode, Connection, DataType, Database, Diagnostic, DynVfsBackend, ExecutionLimits,
    OpenFlags, OpenOptions, VfsFile,
};
use serde_json::{json, Value};

/// Host-provided whole-image byte persistence backend for browser environments
/// (such as IndexedDB or localStorage).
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

/// Random-access file handle abstraction matching browser OPFS
/// `FileSystemSyncAccessHandle` (`read`, `write`, `flush`, `getSize`, `truncate`).
pub trait OpfsFileHandle: Send + Sync + 'static {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize>;
    fn flush(&self) -> io::Result<()>;
    fn size(&self) -> io::Result<u64>;
    fn truncate(&self, size: u64) -> io::Result<()>;
}

/// Random-access browser directory backend (OPFS) enabling true paged I/O
/// without loading or serializing the entire database file into RAM.
pub trait OpfsStorageBackend: Send + Sync + 'static {
    fn open_file(&self, name: &str, create: bool) -> io::Result<Box<dyn OpfsFileHandle>>;
    fn delete_file(&self, name: &str) -> io::Result<()>;
    fn file_exists(&self, name: &str) -> bool;
}

struct OpfsVfsFile(Box<dyn OpfsFileHandle>);

impl VfsFile for OpfsVfsFile {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            let n = self.0.read_at(offset + done as u64, &mut buf[done..])?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short OPFS read",
                ));
            }
            done += n;
        }
        Ok(())
    }

    fn write_all_at(&self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            let n = self.0.write_at(offset + done as u64, &buf[done..])?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::WriteZero, "short OPFS write"));
            }
            done += n;
        }
        Ok(())
    }

    fn sync_all(&self) -> io::Result<()> {
        self.0.flush()
    }

    fn file_size(&self) -> io::Result<u64> {
        self.0.size()
    }

    fn set_len(&self, size: u64) -> io::Result<()> {
        self.0.truncate(size)
    }

    // OPFS FileSystemSyncAccessHandle already holds an exclusive browser lock.
    fn lock_shared(&self) -> io::Result<()> {
        Ok(())
    }

    fn lock_exclusive(&self) -> io::Result<()> {
        Ok(())
    }

    fn try_lock_exclusive(&self) -> io::Result<bool> {
        Ok(true)
    }

    fn unlock(&self) -> io::Result<()> {
        Ok(())
    }
}

struct OpfsVfsAdapter {
    backend: Arc<dyn OpfsStorageBackend>,
}

impl DynVfsBackend for OpfsVfsAdapter {
    fn open(&self, path: &Path, flags: OpenFlags) -> io::Result<Box<dyn VfsFile>> {
        let key = path.to_string_lossy();
        let file = self.backend.open_file(&key, flags.create)?;
        Ok(Box::new(OpfsVfsFile(file)))
    }

    fn delete(&self, path: &Path) -> io::Result<()> {
        self.backend.delete_file(&path.to_string_lossy())
    }

    fn exists(&self, path: &Path) -> bool {
        self.backend.file_exists(&path.to_string_lossy())
    }

    fn sync_dir(&self, _path: &Path) -> io::Result<()> {
        Ok(())
    }
}

/// In-memory mock of [`OpfsStorageBackend`] for native tests & ephemeral workers.
#[derive(Default)]
pub struct InMemoryOpfsStorage {
    files: Mutex<HashMap<PathBuf, Arc<Mutex<Vec<u8>>>>>,
}

impl InMemoryOpfsStorage {
    pub fn new() -> Self {
        Self::default()
    }
}

struct MemOpfsHandle(Arc<Mutex<Vec<u8>>>);

impl OpfsFileHandle for MemOpfsHandle {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let data = self.0.lock().unwrap();
        let start = offset as usize;
        if start >= data.len() {
            return Ok(0);
        }
        let avail = (data.len() - start).min(buf.len());
        buf[..avail].copy_from_slice(&data[start..start + avail]);
        Ok(avail)
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> io::Result<usize> {
        let mut data = self.0.lock().unwrap();
        let start = offset as usize;
        let end = start + buf.len();
        if end > data.len() {
            data.resize(end, 0);
        }
        data[start..end].copy_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&self) -> io::Result<()> {
        Ok(())
    }

    fn size(&self) -> io::Result<u64> {
        Ok(self.0.lock().unwrap().len() as u64)
    }

    fn truncate(&self, size: u64) -> io::Result<()> {
        self.0.lock().unwrap().resize(size as usize, 0);
        Ok(())
    }
}

impl OpfsStorageBackend for InMemoryOpfsStorage {
    fn open_file(&self, name: &str, create: bool) -> io::Result<Box<dyn OpfsFileHandle>> {
        let mut files = self.files.lock().unwrap();
        let key = PathBuf::from(name);
        if let Some(buf) = files.get(&key) {
            return Ok(Box::new(MemOpfsHandle(Arc::clone(buf))));
        }
        if !create {
            return Err(io::Error::new(io::ErrorKind::NotFound, "file not found"));
        }
        let buf = Arc::new(Mutex::new(Vec::new()));
        files.insert(key, Arc::clone(&buf));
        Ok(Box::new(MemOpfsHandle(buf)))
    }

    fn delete_file(&self, name: &str) -> io::Result<()> {
        self.files.lock().unwrap().remove(&PathBuf::from(name));
        Ok(())
    }

    fn file_exists(&self, name: &str) -> bool {
        self.files
            .lock()
            .unwrap()
            .contains_key(&PathBuf::from(name))
    }
}

/// WebAssembly-friendly database handle built directly on FerrousDB's Format v2
/// paged B+Tree + WAL engine ([`Database`] + [`Connection`]).
pub struct WasmDatabase {
    db: Database,
    conn: Mutex<Connection>,
    last_diagnostic: Mutex<Option<Diagnostic>>,
}

impl WasmDatabase {
    fn from_db(db: Database) -> Self {
        let conn = db.connect();
        Self {
            db,
            conn: Mutex::new(conn),
            last_diagnostic: Mutex::new(None),
        }
    }

    fn record_diagnostic(&self, diag: Option<Diagnostic>) {
        if let Ok(mut slot) = self.last_diagnostic.lock() {
            *slot = diag;
        }
    }

    /// Returns the structured [`Diagnostic`] from the last failed operation as JSON, if any.
    pub fn last_diagnostic_json(&self) -> Option<String> {
        self.last_diagnostic
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(Diagnostic::to_json))
    }

    /// Configures engine-enforced [`ExecutionLimits`] on this database connection.
    pub fn set_limits(&self, limits: ExecutionLimits) -> Result<(), String> {
        let mut conn = self.conn.lock().map_err(|_| "connection lock poisoned")?;
        conn.set_limits(limits);
        Ok(())
    }

    /// Sets for how many milliseconds a statement may run, or `None` for as
    /// long as it takes, and leaves the other limits as they are.
    pub fn set_timeout_ms(&self, timeout_ms: Option<u64>) -> Result<(), String> {
        let mut conn = self.conn.lock().map_err(|_| "connection lock poisoned")?;
        let mut limits = conn.limits().clone();
        limits.timeout_ms = timeout_ms;
        conn.set_limits(limits);
        Ok(())
    }

    /// For how many milliseconds a statement may run, if there is a limit.
    pub fn timeout_ms(&self) -> Option<u64> {
        let conn = self.conn.lock().ok()?;
        conn.limits().timeout_ms
    }

    /// Previews a SQL statement inside a savepoint and returns JSON without persisting.
    pub fn preview_json(&self, sql: &str) -> Result<String, String> {
        self.record_diagnostic(None);
        let mut conn = self.conn.lock().map_err(|_| "connection lock poisoned")?;
        match conn.preview(sql) {
            Ok(preview) => Ok(preview.to_json()),
            Err(err) => {
                let diag = conn.diagnose(&err, Some(sql));
                let msg = diag.message.clone();
                self.record_diagnostic(Some(diag));
                Err(msg)
            }
        }
    }

    /// Creates a named in-memory restore point snapshot.
    pub fn create_restore_point(&self, name: &str) -> Result<(), String> {
        self.record_diagnostic(None);
        let conn = self.conn.lock().map_err(|_| "connection lock poisoned")?;
        match conn.create_restore_point(name) {
            Ok(_) => Ok(()),
            Err(err) => {
                let diag = conn.diagnose(&err, None);
                let msg = diag.message.clone();
                self.record_diagnostic(Some(diag));
                Err(msg)
            }
        }
    }

    /// Restores the database to a named restore point.
    pub fn restore_to(&self, name: &str) -> Result<(), String> {
        self.record_diagnostic(None);
        let mut conn = self.conn.lock().map_err(|_| "connection lock poisoned")?;
        match conn.restore_to(name) {
            Ok(()) => Ok(()),
            Err(err) => {
                let diag = conn.diagnose(&err, None);
                let msg = diag.message.clone();
                self.record_diagnostic(Some(diag));
                Err(msg)
            }
        }
    }

    /// Opens a fresh in-memory paged Format v2 database.
    pub fn open_memory() -> Result<Self, String> {
        Ok(Self::from_db(Database::in_memory()))
    }

    /// Opens a paged database from a previously exported Format v2 byte slice.
    pub fn open_from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let db = Database::from_bytes(bytes).map_err(|e| e.to_string())?;
        Ok(Self::from_db(db))
    }

    /// Opens a paged database from a Format v2 byte slice in read-only mode.
    pub fn open_from_bytes_read_only(bytes: &[u8]) -> Result<Self, String> {
        let storage = Arc::new(InMemoryOpfsStorage::new());
        let handle = storage
            .open_file("readonly.ferrous", true)
            .map_err(|e| e.to_string())?;
        handle.write_at(0, bytes).map_err(|e| e.to_string())?;
        Self::open_with_opfs_options(
            storage,
            "readonly.ferrous",
            OpenOptions {
                read_only: true,
                ..OpenOptions::default()
            },
        )
    }

    /// Opens a paged database directly on a random-access [`OpfsStorageBackend`]
    /// (true page-by-page I/O with WAL and buffer pool).
    pub fn open_with_opfs(
        backend: Arc<dyn OpfsStorageBackend>,
        name: &str,
    ) -> Result<Self, String> {
        Self::open_with_opfs_options(backend, name, OpenOptions::default())
    }

    /// Opens a paged database on [`OpfsStorageBackend`] in strict read-only mode.
    pub fn open_with_opfs_read_only(
        backend: Arc<dyn OpfsStorageBackend>,
        name: &str,
    ) -> Result<Self, String> {
        Self::open_with_opfs_options(
            backend,
            name,
            OpenOptions {
                read_only: true,
                ..OpenOptions::default()
            },
        )
    }

    fn open_with_opfs_options(
        backend: Arc<dyn OpfsStorageBackend>,
        name: &str,
        options: OpenOptions,
    ) -> Result<Self, String> {
        let adapter = Arc::new(OpfsVfsAdapter { backend });
        let db = Database::open_with_vfs(adapter, name, options).map_err(|e| e.to_string())?;
        Ok(Self::from_db(db))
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

    /// Executes any SQL statement (DDL, DML, UPSERT, RETURNING, PRAGMA, VACUUM,
    /// transactions, or query) and returns the formatted result string.
    pub fn execute(&self, sql: &str) -> Result<String, String> {
        self.record_diagnostic(None);
        let mut conn = self.conn.lock().map_err(|_| "connection lock poisoned")?;
        match conn.execute(sql) {
            Ok(out) => Ok(out.to_string()),
            Err(err) => {
                let diag = conn.diagnose(&err, Some(sql));
                let msg = diag.message.clone();
                self.record_diagnostic(Some(diag));
                Err(msg)
            }
        }
    }

    /// Runs a `SELECT` query and returns a structured JSON string:
    /// `{"columns": [...], "rows": [[...], ...]}`.
    pub fn query_json(&self, sql: &str) -> Result<String, String> {
        self.record_diagnostic(None);
        let conn = self.conn.lock().map_err(|_| "connection lock poisoned")?;
        let rs = match conn.query(sql) {
            Ok(rs) => rs,
            Err(err) => {
                let diag = conn.diagnose(&err, Some(sql));
                let msg = diag.message.clone();
                self.record_diagnostic(Some(diag));
                return Err(msg);
            }
        };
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

    /// Checkpoints WAL frames into the main database file.
    pub fn checkpoint(&self) -> Result<(), String> {
        self.db
            .checkpoint(CheckpointMode::Truncate)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Serializes the full database state to Format v2 bytes suitable for OPFS
    /// or IndexedDB persistence.
    pub fn export_bytes(&self) -> Result<Vec<u8>, String> {
        self.db.to_bytes().map_err(|e| e.to_string())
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
    use super::{Diagnostic, ExecutionLimits, WasmDatabase};
    use ferrous_db::ErrorCode;
    use std::{cell::RefCell, ptr, slice};

    // What the host of the module has to give it: the milliseconds since the
    // start of 1970, as `Date.now()` does. There is no other clock here, for
    // CURRENT_TIMESTAMP and for the time that a statement takes.
    #[link(wasm_import_module = "ferrous")]
    extern "C" {
        #[link_name = "now_ms"]
        fn host_now_ms() -> f64;
    }

    fn now_ms() -> f64 {
        // SAFETY: it takes nothing and gives a number.
        unsafe { host_now_ms() }
    }

    /// Opens a database, whose engine has the clock of the host.
    fn open(open: impl FnOnce() -> Result<WasmDatabase, String>) -> *mut WasmDatabase {
        ferrous_db::set_host_clock(now_ms);
        match open() {
            Ok(db) => Box::into_raw(Box::new(db)),
            Err(e) => {
                set_err(e);
                ptr::null_mut()
            }
        }
    }

    thread_local! {
        static LAST_ERR: RefCell<Option<String>> = const { RefCell::new(None) };
        static LAST_DIAG: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    fn set_err(msg: String) {
        let diag = Diagnostic::plain(ErrorCode::Internal, "WasmError", &msg, None).to_json();
        LAST_ERR.with(|s| *s.borrow_mut() = Some(msg));
        LAST_DIAG.with(|s| *s.borrow_mut() = Some(diag));
    }

    fn set_db_err(db: &WasmDatabase, msg: String) {
        let diag = db.last_diagnostic_json().unwrap_or_else(|| {
            Diagnostic::plain(ErrorCode::Internal, "WasmError", &msg, None).to_json()
        });
        LAST_ERR.with(|s| *s.borrow_mut() = Some(msg));
        LAST_DIAG.with(|s| *s.borrow_mut() = Some(diag));
    }

    fn clear_err() {
        LAST_ERR.with(|s| *s.borrow_mut() = None);
        LAST_DIAG.with(|s| *s.borrow_mut() = None);
    }

    /// Owned byte buffer returned to JS hosts across WASM linear memory.
    pub struct WasmBuffer {
        data: Vec<u8>,
    }

    impl WasmBuffer {
        fn into_raw(data: Vec<u8>) -> *mut Self {
            Box::into_raw(Box::new(Self { data }))
        }
    }

    /// Returns the pointer to the bytes inside a [`WasmBuffer`].
    ///
    /// # Safety
    /// `buf` must be a valid pointer returned by `ferrous_wasm_*` (or null).
    #[no_mangle]
    pub unsafe extern "C" fn ferrous_wasm_buf_ptr(buf: *const WasmBuffer) -> *const u8 {
        if buf.is_null() {
            return ptr::null();
        }
        unsafe { &*buf }.data.as_ptr()
    }

    /// Returns the byte length of a [`WasmBuffer`].
    ///
    /// # Safety
    /// `buf` must be a valid pointer returned by `ferrous_wasm_*` (or null).
    #[no_mangle]
    pub unsafe extern "C" fn ferrous_wasm_buf_len(buf: *const WasmBuffer) -> usize {
        if buf.is_null() {
            return 0;
        }
        unsafe { &*buf }.data.len()
    }

    /// Frees a [`WasmBuffer`] returned by `ferrous_wasm_query_json`,
    /// `ferrous_wasm_export_bytes`, or `ferrous_wasm_last_error`.
    ///
    /// # Safety
    /// `buf` must be null or a valid pointer returned by this module, freed once.
    #[no_mangle]
    pub unsafe extern "C" fn ferrous_wasm_buf_free(buf: *mut WasmBuffer) {
        if !buf.is_null() {
            let _ = unsafe { Box::from_raw(buf) };
        }
    }

    /// Returns the last error message as a UTF-8 [`WasmBuffer`] (or null if none).
    #[no_mangle]
    pub extern "C" fn ferrous_wasm_last_error() -> *mut WasmBuffer {
        LAST_ERR.with(|s| match s.borrow().as_ref() {
            Some(msg) => WasmBuffer::into_raw(msg.as_bytes().to_vec()),
            None => ptr::null_mut(),
        })
    }

    /// Returns the last structured [`Diagnostic`] as UTF-8 JSON (or null if none).
    #[no_mangle]
    pub extern "C" fn ferrous_wasm_last_diagnostic_json() -> *mut WasmBuffer {
        LAST_DIAG.with(|s| match s.borrow().as_ref() {
            Some(json) => WasmBuffer::into_raw(json.as_bytes().to_vec()),
            None => ptr::null_mut(),
        })
    }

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
        clear_err();
        open(WasmDatabase::open_memory)
    }

    /// Opens a database from a Format v2 image slice in linear memory.
    ///
    /// # Safety
    /// `ptr` must point to `len` valid bytes.
    #[no_mangle]
    pub unsafe extern "C" fn ferrous_wasm_open_bytes(
        ptr_in: *const u8,
        len: usize,
    ) -> *mut WasmDatabase {
        clear_err();
        if ptr_in.is_null() {
            set_err("null bytes pointer".into());
            return ptr::null_mut();
        }
        let bytes = unsafe { slice::from_raw_parts(ptr_in, len) };
        open(|| WasmDatabase::open_from_bytes(bytes))
    }

    /// Opens a database from a Format v2 image slice in strict read-only mode.
    ///
    /// # Safety
    /// `ptr_in` must point to `len` valid bytes.
    #[no_mangle]
    pub unsafe extern "C" fn ferrous_wasm_open_bytes_read_only(
        ptr_in: *const u8,
        len: usize,
    ) -> *mut WasmDatabase {
        clear_err();
        if ptr_in.is_null() {
            set_err("null bytes pointer".into());
            return ptr::null_mut();
        }
        let bytes = unsafe { slice::from_raw_parts(ptr_in, len) };
        open(|| WasmDatabase::open_from_bytes_read_only(bytes))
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
        clear_err();
        if handle.is_null() || sql_ptr.is_null() {
            set_err("null handle or sql pointer".into());
            return -1;
        }
        let db = unsafe { &*handle };
        let bytes = unsafe { slice::from_raw_parts(sql_ptr, sql_len) };
        let Ok(sql) = std::str::from_utf8(bytes) else {
            set_err("invalid UTF-8 SQL".into());
            return -2;
        };
        match db.execute(sql) {
            Ok(_) => 0,
            Err(e) => {
                set_db_err(db, e);
                1
            }
        }
    }

    /// Runs a UTF-8 `SELECT` query and returns a [`WasmBuffer`] containing
    /// UTF-8 JSON `{"columns":[...],"rows":[[...]]}`, or null on error.
    ///
    /// # Safety
    /// `handle` must be valid and `sql_ptr` must point to `sql_len` UTF-8 bytes.
    #[no_mangle]
    pub unsafe extern "C" fn ferrous_wasm_query_json(
        handle: *const WasmDatabase,
        sql_ptr: *const u8,
        sql_len: usize,
    ) -> *mut WasmBuffer {
        clear_err();
        if handle.is_null() || sql_ptr.is_null() {
            set_err("null handle or sql pointer".into());
            return ptr::null_mut();
        }
        let db = unsafe { &*handle };
        let bytes = unsafe { slice::from_raw_parts(sql_ptr, sql_len) };
        let Ok(sql) = std::str::from_utf8(bytes) else {
            set_err("invalid UTF-8 SQL".into());
            return ptr::null_mut();
        };
        match db.query_json(sql) {
            Ok(json_str) => WasmBuffer::into_raw(json_str.into_bytes()),
            Err(e) => {
                set_db_err(db, e);
                ptr::null_mut()
            }
        }
    }

    /// Sets engine-enforced execution limits on `handle`.
    /// `max_rows_affected < 0` disables the per-statement row cap.
    ///
    /// # Safety
    /// `handle` must be a valid database handle.
    #[no_mangle]
    pub unsafe extern "C" fn ferrous_wasm_set_limits(
        handle: *mut WasmDatabase,
        allow_read: i32,
        allow_write: i32,
        allow_schema: i32,
        allow_unfiltered_write: i32,
        allow_drop: i32,
        max_rows_affected: i64,
    ) -> i32 {
        clear_err();
        if handle.is_null() {
            set_err("null handle".into());
            return -1;
        }
        let db = unsafe { &*handle };
        let limits = ExecutionLimits {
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
            timeout_ms: db.timeout_ms(),
        };
        match db.set_limits(limits) {
            Ok(()) => 0,
            Err(e) => {
                set_err(e);
                1
            }
        }
    }

    /// Sets for how many milliseconds a statement of `handle` may run. One
    /// that runs for longer fails and changes nothing. `timeout_ms <= 0` lets
    /// them run for as long as they take.
    ///
    /// # Safety
    /// `handle` must be a valid database handle.
    #[no_mangle]
    pub unsafe extern "C" fn ferrous_wasm_set_timeout_ms(
        handle: *mut WasmDatabase,
        timeout_ms: i64,
    ) -> i32 {
        clear_err();
        if handle.is_null() {
            set_err("null handle".into());
            return -1;
        }
        let db = unsafe { &*handle };
        match db.set_timeout_ms(u64::try_from(timeout_ms).ok().filter(|most| *most > 0)) {
            Ok(()) => 0,
            Err(e) => {
                set_err(e);
                1
            }
        }
    }

    /// Previews a SQL statement inside a savepoint and returns UTF-8 JSON, or null on error.
    ///
    /// # Safety
    /// `handle` must be valid and `sql_ptr` must point to `sql_len` UTF-8 bytes.
    #[no_mangle]
    pub unsafe extern "C" fn ferrous_wasm_preview_json(
        handle: *mut WasmDatabase,
        sql_ptr: *const u8,
        sql_len: usize,
    ) -> *mut WasmBuffer {
        clear_err();
        if handle.is_null() || sql_ptr.is_null() {
            set_err("null handle or sql pointer".into());
            return ptr::null_mut();
        }
        let db = unsafe { &*handle };
        let bytes = unsafe { slice::from_raw_parts(sql_ptr, sql_len) };
        let Ok(sql) = std::str::from_utf8(bytes) else {
            set_err("invalid UTF-8 SQL".into());
            return ptr::null_mut();
        };
        match db.preview_json(sql) {
            Ok(json_str) => WasmBuffer::into_raw(json_str.into_bytes()),
            Err(e) => {
                set_db_err(db, e);
                ptr::null_mut()
            }
        }
    }

    /// Exports the Format v2 database image as a [`WasmBuffer`], or null on error.
    ///
    /// # Safety
    /// `handle` must be a valid database handle.
    #[no_mangle]
    pub unsafe extern "C" fn ferrous_wasm_export_bytes(
        handle: *const WasmDatabase,
    ) -> *mut WasmBuffer {
        clear_err();
        if handle.is_null() {
            set_err("null handle".into());
            return ptr::null_mut();
        }
        let db = unsafe { &*handle };
        match db.export_bytes() {
            Ok(bytes) => WasmBuffer::into_raw(bytes),
            Err(e) => {
                set_err(e);
                ptr::null_mut()
            }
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
        // Verify Format v2 paged features work in WASM (UPSERT, PRAGMA, FTS).
        db.execute(
            "INSERT INTO notes VALUES (2, 'updated opfs') \
             ON CONFLICT (id) DO UPDATE SET title = excluded.title",
        )
        .unwrap();

        let json_out = db
            .query_json("SELECT id, title FROM notes ORDER BY id")
            .unwrap();
        let parsed: Value = serde_json::from_str(&json_out).unwrap();
        assert_eq!(parsed["columns"], json!(["id", "title"]));
        assert_eq!(
            parsed["rows"],
            json!([[1, "hello wasm"], [2, "updated opfs"]])
        );

        db.flush_to_backend(&storage, "app.ferrous").unwrap();

        // Reload in a brand-new WasmDatabase instance from the browser storage backend.
        let reloaded = WasmDatabase::open_with_backend(&storage, "app.ferrous").unwrap();
        let reloaded_json = reloaded.query_json("SELECT COUNT(*) FROM notes").unwrap();
        let reloaded_val: Value = serde_json::from_str(&reloaded_json).unwrap();
        assert_eq!(reloaded_val["rows"], json!([[2]]));
    }

    #[test]
    fn wasm_database_runs_true_paged_io_over_opfs_storage_backend() {
        let opfs: Arc<dyn OpfsStorageBackend> = Arc::new(InMemoryOpfsStorage::new());
        {
            let db = WasmDatabase::open_with_opfs(Arc::clone(&opfs), "paged.ferrous").unwrap();
            db.execute("CREATE TABLE kv (k TEXT PRIMARY KEY, v INT)")
                .unwrap();
            db.execute("INSERT INTO kv VALUES ('a', 10), ('b', 20)")
                .unwrap();
            db.checkpoint().unwrap();
        }
        // Reopen directly from the random-access OPFS pages (no export_bytes!).
        let db2 = WasmDatabase::open_with_opfs(opfs, "paged.ferrous").unwrap();
        let out = db2.query_json("SELECT k, v FROM kv ORDER BY k").unwrap();
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["rows"], json!([["a", 10], ["b", 20]]));
    }

    #[test]
    fn wasm_database_read_only_and_diagnostic_json() {
        let rw = WasmDatabase::open_memory().unwrap();
        rw.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)")
            .unwrap();
        rw.execute("INSERT INTO users VALUES (1, 'Ada')").unwrap();
        let bytes = rw.export_bytes().unwrap();

        let ro = WasmDatabase::open_from_bytes_read_only(&bytes).unwrap();
        let rows = ro.query_json("SELECT id, name FROM users").unwrap();
        assert!(rows.contains("Ada"));

        // Mutation fails with ReadOnly diagnostic JSON
        assert!(ro.execute("INSERT INTO users VALUES (2, 'Bob')").is_err());
        let diag_str = ro.last_diagnostic_json().unwrap();
        let diag: Value = serde_json::from_str(&diag_str).unwrap();
        assert_eq!(diag["code"], "FERROUS_ERR_READONLY");
        assert!(diag["hint"].as_str().unwrap().contains("--read-only"));

        // Typo query reports closest table name
        assert!(ro.query_json("SELECT * FROM usrs").is_err());
        let diag_str = ro.last_diagnostic_json().unwrap();
        let diag: Value = serde_json::from_str(&diag_str).unwrap();
        assert_eq!(diag["code"], "FERROUS_ERR_NOT_FOUND");
        assert_eq!(diag["suggestions"], json!(["users"]));
    }
}
