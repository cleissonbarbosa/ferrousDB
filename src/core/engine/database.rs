//! Public [`Database`] and [`Connection`] API backed by the paged B+Tree + WAL
//! storage engine (`ferrous_storage`).
//!
//! - [`Database`] is a lightweight, `Clone + Send + Sync` handle (`Arc`) to an
//!   open paged database. Multiple [`Connection`]s can read concurrently using
//!   WAL Snapshot Isolation while a single writer commits dirty pages atomically.
//! - [`Connection`] owns optional transaction state (`BEGIN`, `SAVEPOINT`,
//!   `ROLLBACK TO`, `RELEASE`, `COMMIT`) without cloning table data.
//! - Single-table indexed queries, `COUNT(*)`, `INSERT`, `UPDATE`, `DELETE`,
//!   `edit_rows`, and DDL operate directly on on-disk `TableBTree`s and
//!   `IndexBTree`s.

use std::{
    collections::{HashMap, HashSet},
    panic::{catch_unwind, resume_unwind, AssertUnwindSafe},
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, RwLock,
    },
};

use ferrous_storage::{
    CheckpointMode, CheckpointStats, FaultInjectVfs, OpenOptions, PageBuildHasher, PageReader,
    PhysicalIntegrityReport, RowId, WalFrameRecord,
};

use crate::core::{
    advanced_sql::condition::{self as subqueries, Chosen},
    alter::Alteration,
    cdc::{CdcEvent, CdcHub, CdcSubscription},
    clock,
    constraints::check_schema,
    db::{check_fits, fit_insert_rows, fitted_at, FerrousDB},
    edits::{EditError, RowEdits},
    engine::{
        bound_insert::BoundInserts,
        merge_rows::{paged_merge_rows, RowsToMerge},
    },
    error_handling::FerrousDBError,
    index::{Index, IndexKey, IndexType, IndexedValue, Reader as IndexReader},
    integrity::Integrity,
    known,
    no_table::NoTable,
    paged::{
        check_physical, check_physical_of, create_key_indexes_for_table, encode_table_row,
        populate_key_index, populate_named_index, table_get_row, table_scan_all, table_scan_window,
        CatalogMarks, CatalogState, IndexDef, IndexMeta, Made, PagedBackend, PagedWriteTx,
        SchemaSnapshot, TableDef, TableMeta, TableSchema, TriggerMeta, ViewMeta,
    },
    paged_dml::{
        self, paged_add_rows, paged_check_constraints, paged_delete_rows, paged_edit_rows,
        paged_follow_fks, paged_matching_rows, paged_write_rows, PagedDone, PagedNewValues,
        RowValues, RowsToChange,
    },
    paged_join::{self, ForEach, JoinPlan, Keeping, PagesAtHand, Ran, Remembered, WithSubqueries},
    params::{self, Param},
    parser::{
        command::{Assignment, ConflictAction, Inserted, SQLCommand, SourceQuery},
        literals::{self, Written},
        sql_parser::{parse_sql, parse_sql_with},
    },
    prepared::Statement,
    query::{self, Output, ResultSet, Select, SelectItem},
    row::{DataType, Row},
    scalar::Scalar,
    stop,
    table::{ColumnSchema, Table, TableConstraint},
    trigger::{read_condition, Event, Trigger},
};

pub(crate) mod create_as;
mod extended;

const DEFAULT_PATH: &str = "data.ferrous";
const STMT_SAVEPOINT: &str = "__ferrous_stmt";
const PREVIEW_SAVEPOINT: &str = "__ferrous_preview";
const MAX_TRIGGER_DEPTH: usize = 16;

fn restore_dir_for(db_path: &Path) -> std::path::PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".restore");
    std::path::PathBuf::from(os)
}

fn audit_log_path_for(db_path: &Path) -> std::path::PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".audit.jsonl");
    std::path::PathBuf::from(os)
}

/// How many rows a statement that ran changed, or gave back.
fn rows_of(output: &Output) -> usize {
    match output {
        Output::Affected { rows, .. } => *rows,
        Output::Rows(rs) => rs.rows.len(),
        Output::Done(_) => 0,
    }
}

/// Whether the audit log at `path` was written in plaintext beside an
/// encrypted database, as it was before it was encrypted: its lines are JSON,
/// and an encrypted file begins with the mark of one.
fn is_plaintext_audit_log(path: &Path) -> bool {
    use std::io::Read;
    let mut first = [0u8; 1];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut first))
        .is_ok_and(|()| first[0] == b'{')
}

/// The lines of the audit log that hold `entries`.
fn audit_lines(entries: &[crate::AuditEntry]) -> String {
    let mut text = String::new();
    for entry in entries {
        if let Ok(line) = serde_json::to_string(entry) {
            text.push_str(&line);
            text.push('\n');
        }
    }
    text
}

fn is_mutating_command(command: &SQLCommand) -> bool {
    matches!(
        command,
        SQLCommand::CreateTable { .. }
            | SQLCommand::CreateTableAs { .. }
            | SQLCommand::AlterTable { .. }
            | SQLCommand::DropTable { .. }
            | SQLCommand::InsertInto { .. }
            | SQLCommand::InsertSelect { .. }
            | SQLCommand::InsertUpsert { .. }
            | SQLCommand::Update { .. }
            | SQLCommand::UpdateFrom { .. }
            | SQLCommand::UpdateReturning { .. }
            | SQLCommand::DeleteFrom { .. }
            | SQLCommand::DeleteReturning { .. }
            | SQLCommand::CreateIndex { .. }
            | SQLCommand::CreateUniqueIndex { .. }
            | SQLCommand::CreateFullTextIndex { .. }
            | SQLCommand::CreateVectorIndex { .. }
            | SQLCommand::DropIndex { .. }
            | SQLCommand::CreateView { .. }
            | SQLCommand::DropView { .. }
            | SQLCommand::CreateTrigger { .. }
            | SQLCommand::DropTrigger { .. }
    )
}

// ===========================================================================
// Database (Arc-shared handle)
// ===========================================================================

/// How many commits changed each table.
type TableVersions = HashMap<Arc<String>, u64, PageBuildHasher>;

struct DatabaseInner {
    backend: PagedBackend,
    /// Cached schema catalog keyed by `(change_counter, schema_cookie)`.
    catalog_cache: RwLock<Option<(u32, u32, Arc<CatalogState>)>>,
    /// Per-table monotonic commit version for MVCC optimistic conflict detection.
    table_versions: RwLock<TableVersions>,
    /// Monotonic schema version bumped on DDL commits.
    schema_version: AtomicU64,
    /// Multi-subscriber CDC event hub (zero overhead when no subscribers exist).
    cdc: CdcHub,
    /// In-memory restore points (used when the database has no OS file path).
    memory_restore_points: RwLock<HashMap<String, (u64, Vec<u8>)>>,
    /// In-memory audit log (used when the database has no OS file path).
    memory_audit_log: RwLock<Vec<crate::AuditEntry>>,
    /// Held until the branch pager is closed, including its final checkpoint.
    _branch_lock: crate::core::lock::DatabaseLock,
}

impl Drop for DatabaseInner {
    fn drop(&mut self) {
        // On clean close of the last Database handle, checkpoint & truncate WAL
        // so the next open() is O(1) without replaying WAL frames.
        let _ = self.backend.checkpoint(CheckpointMode::Truncate);
    }
}
impl DatabaseInner {
    /// The catalog as `reader` sees it, to be changed: a copy of its own.
    fn load_catalog<R: PageReader>(&self, reader: &R) -> Result<CatalogState, FerrousDBError> {
        Ok(CatalogState::clone(&*self.load_catalog_shared(reader)?))
    }

    /// The catalog as `reader` sees it, to be read: the one that is kept
    /// while the file has no other, which is not copied.
    fn load_catalog_shared<R: PageReader>(
        &self,
        reader: &R,
    ) -> Result<Arc<CatalogState>, FerrousDBError> {
        let h = reader.header();
        let key = (h.change_counter, h.schema_cookie);
        if let Some((cc, sc, cached)) = self.catalog_cache.read().unwrap().as_ref() {
            if (*cc, *sc) == key {
                return Ok(Arc::clone(cached));
            }
        }
        let fresh = Arc::new(CatalogState::load(reader)?);
        *self.catalog_cache.write().unwrap() = Some((key.0, key.1, Arc::clone(&fresh)));
        Ok(fresh)
    }

    fn update_cached_catalog(&self, change_counter: u32, schema_cookie: u32, cat: CatalogState) {
        let cat = Arc::new(cat);
        *self.catalog_cache.write().unwrap() = Some((change_counter, schema_cookie, cat));
    }

    fn invalidate_catalog_cache(&self) {
        *self.catalog_cache.write().unwrap() = None;
    }
}

/// Shared handle to an open FerrousDB v2 paged database.
///
/// Cloning a `Database` is cheap (`Arc` clone). Call [`Database::connect`] to
/// obtain a [`Connection`] for executing queries and transactions. Multiple
/// connections can read concurrently via WAL Snapshot Isolation while a single
/// writer commits dirty pages atomically.
#[derive(Clone)]
pub struct Database {
    inner: Arc<DatabaseInner>,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field("path", &self.inner.backend.path())
            .finish()
    }
}

impl Database {
    /// Opens the default database (`data.ferrous`) in the current directory.
    pub fn open_default() -> Result<Self, FerrousDBError> {
        Self::open(DEFAULT_PATH)
    }

    /// Opens (or creates) a paged v2 database at `path` with default options.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, FerrousDBError> {
        Self::open_with(path, OpenOptions::default())
    }

    /// Opens (or creates) a paged v2 database at `path` encrypted at rest with
    /// **XChaCha20-Poly1305** using the 256-bit `key`.
    pub fn open_encrypted(path: impl AsRef<Path>, key: [u8; 32]) -> Result<Self, FerrousDBError> {
        Self::open_with(
            path,
            OpenOptions {
                encryption_key: Some(key),
                ..OpenOptions::default()
            },
        )
    }

    /// Opens (or creates) a paged v2 database at `path` with custom [`OpenOptions`].
    pub fn open_with(path: impl AsRef<Path>, options: OpenOptions) -> Result<Self, FerrousDBError> {
        let path = path.as_ref();
        if path.is_dir() {
            return Err(std::io::Error::from(std::io::ErrorKind::IsADirectory).into());
        }
        let backend = PagedBackend::open_os(path, options)?;
        Self::from_backend(backend)
    }

    /// Creates a brand-new in-memory database backed by `MemoryVfs` (executing
    /// the exact same Pager, WAL, and B+Tree code paths as on-disk databases).
    pub fn in_memory() -> Self {
        Self::in_memory_with(OpenOptions::default())
    }

    /// Creates an in-memory database with custom [`OpenOptions`].
    pub fn in_memory_with(options: OpenOptions) -> Self {
        let backend = PagedBackend::open_memory(options).expect("memory VFS cannot fail");
        Self::from_backend(backend).expect("fresh memory database cannot fail")
    }

    /// Opens a database backed by a deterministic [`FaultInjectVfs`] for
    /// crash-recovery simulation testing (DST).
    pub fn open_fault(
        vfs: Arc<FaultInjectVfs>,
        path: impl AsRef<Path>,
        options: OpenOptions,
    ) -> Result<Self, FerrousDBError> {
        let backend = PagedBackend::open_fault(vfs, path.as_ref(), options)?;
        Self::from_backend(backend)
    }

    /// Opens a database backed by any custom pluggable [`ferrous_storage::DynVfsBackend`]
    /// (e.g. browser OPFS `FileSystemSyncAccessHandle`, object storage, custom VFS).
    pub fn open_with_vfs(
        vfs: Arc<dyn ferrous_storage::DynVfsBackend>,
        path: impl AsRef<Path>,
        options: OpenOptions,
    ) -> Result<Self, FerrousDBError> {
        let backend = PagedBackend::open_custom(vfs, path.as_ref(), options)?;
        Self::from_backend(backend)
    }

    /// Opens a page-level Copy-on-Write (CoW) branch backed by an immutable base
    /// database file (`base_path`) and a sparse per-branch delta file (`delta_path`).
    ///
    /// Creation and mutations scale in $O(\text{dirty pages})$ regardless of the
    /// base database size, leaving `base_path` completely untouched.
    pub fn open_cow_branch(
        base_path: impl AsRef<Path>,
        delta_path: impl AsRef<Path>,
        options: OpenOptions,
    ) -> Result<(Self, Arc<ferrous_storage::CowOverlayVfs>), FerrousDBError> {
        let delta = delta_path.as_ref();
        let logical = delta.with_extension("cow.ferrous");
        let overlay = ferrous_storage::CowOverlayVfs::open(&logical, base_path, delta)?;
        let db = Self::open_with_vfs(overlay.clone(), &logical, options)?;
        Ok((db, overlay))
    }

    /// Opens an in-memory database seeded from raw v2 database file bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, FerrousDBError> {
        let backend = PagedBackend::open_memory_bytes(bytes.to_vec(), OpenOptions::default())?;
        let db = Self::from_backend(backend)?;
        // Validate physical structure & catalog eagerly on untrusted bytes.
        let view = db.inner.backend.begin_read()?;
        let _ = check_physical(&view)?;
        Ok(db)
    }

    /// Serializes a consistent snapshot of the database to v2 file bytes.
    pub fn to_bytes(&self) -> Result<Vec<u8>, FerrousDBError> {
        self.inner.backend.to_bytes()
    }

    /// Materializes the entire database into an in-memory [`FerrousDB`] view.
    pub(crate) fn materialize_all(&self) -> Result<FerrousDB, FerrousDBError> {
        let view = self.inner.backend.begin_read()?;
        let path = self.inner.backend.display_name().display().to_string();
        crate::core::paged::materialize_all_from_reader(&view, &path)
    }

    fn from_backend(backend: PagedBackend) -> Result<Self, FerrousDBError> {
        Self::from_backend_with_lock(backend, Default::default())
    }

    fn from_backend_with_lock(
        backend: PagedBackend,
        branch_lock: crate::core::lock::DatabaseLock,
    ) -> Result<Self, FerrousDBError> {
        let inner = Arc::new(DatabaseInner {
            backend,
            catalog_cache: RwLock::new(None),
            table_versions: RwLock::default(),
            schema_version: AtomicU64::new(0),
            cdc: CdcHub::default(),
            memory_restore_points: RwLock::new(HashMap::new()),
            memory_audit_log: RwLock::new(Vec::new()),
            _branch_lock: branch_lock,
        });
        // Eagerly read Page 0 + Page 1 catalog to validate the database on open (O(schema), 0 rows).
        let view = inner.backend.begin_read()?;
        let _ = inner.load_catalog(&view)?;
        Ok(Self { inner })
    }

    /// Creates a new lightweight [`Connection`] to this database.
    pub fn connect(&self) -> Connection {
        Connection {
            db: Arc::clone(&self.inner),
            active_tx: None,
            firing_triggers: Vec::new(),
            limits: crate::ExecutionLimits::default(),
            interrupt: crate::InterruptHandle::default(),
            capture_events: false,
            audit_actor: None,
            audit_max_steps: 0,
            temp_tables: Vec::new(),
            read_before: Default::default(),
            read_queries: Default::default(),
            pages: Default::default(),
        }
    }

    /// Creates a [`Connection`] configured with engine-enforced [`crate::ExecutionLimits`].
    pub fn connect_with_limits(&self, limits: crate::ExecutionLimits) -> Connection {
        Connection {
            db: Arc::clone(&self.inner),
            active_tx: None,
            firing_triggers: Vec::new(),
            limits,
            interrupt: crate::InterruptHandle::default(),
            capture_events: false,
            audit_actor: None,
            audit_max_steps: 0,
            temp_tables: Vec::new(),
            read_before: Default::default(),
            read_queries: Default::default(),
            pages: Default::default(),
        }
    }

    /// Subscribes to committed Change Data Capture (CDC) events on this database
    /// using the default bounded queue capacity (`DEFAULT_CDC_CAPACITY`).
    pub fn subscribe_cdc(&self) -> CdcSubscription {
        self.inner.cdc.subscribe()
    }

    /// Subscribes to committed CDC events with an explicit bounded channel
    /// capacity. When a slow consumer fills the queue, new events are dropped
    /// non-blockingly and counted in [`CdcSubscription::dropped_count`].
    pub fn subscribe_cdc_bounded(&self, capacity: usize) -> CdcSubscription {
        self.inner.cdc.subscribe_bounded(capacity)
    }

    /// Exports committed WAL frames strictly after `after_frame` for incremental
    /// physical replication to another `Database` replica.
    pub fn export_wal_frames_since(
        &self,
        after_frame: u32,
    ) -> Result<Vec<WalFrameRecord>, FerrousDBError> {
        self.inner.backend.export_wal_frames_since(after_frame)
    }

    /// Applies committed WAL frames (exported from a primary database via
    /// [`Database::export_wal_frames_since`]) atomically to this replica.
    pub fn apply_wal_frames(&self, frames: &[WalFrameRecord]) -> Result<u32, FerrousDBError> {
        let applied = self.inner.backend.apply_wal_frames(frames)?;
        if applied > 0 {
            self.inner.invalidate_catalog_cache();
        }
        Ok(applied)
    }

    /// Checkpoints committed WAL frames back into the main database file.
    pub fn checkpoint(&self, mode: CheckpointMode) -> Result<CheckpointStats, FerrousDBError> {
        self.inner.backend.checkpoint(mode)
    }

    /// Writes a consistent copy of this database to `dest`.
    pub fn save_copy(&self, dest: impl AsRef<Path>) -> Result<(), FerrousDBError> {
        let dest = dest.as_ref();
        if dest.is_dir() {
            return Err(std::io::Error::from(std::io::ErrorKind::IsADirectory).into());
        }
        if let Some(own) = self.path() {
            if let (Ok(a), Ok(b)) = (own.canonicalize(), dest.canonicalize()) {
                if a == b {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "a database cannot be a copy of itself",
                    )
                    .into());
                }
            }
        }
        self.inner.backend.copy_to(dest)
    }

    /// File path of this database, or `None` if in-memory.
    pub fn path(&self) -> Option<&Path> {
        self.inner.backend.path()
    }

    /// Number of pages currently cached in the buffer pool.
    pub fn cached_pages(&self) -> usize {
        self.inner.backend.cached_pages()
    }

    /// Wraps this database in a runtime-agnostic [`AsyncDatabase`] facade.
    pub fn into_async(self) -> AsyncDatabase {
        AsyncDatabase { db: self }
    }
}

/// Runtime-agnostic asynchronous database handle (`std::future::Future`,
/// compatible with `tokio`, `smol`, `futures`, and custom executors).
#[derive(Clone, Debug)]
pub struct AsyncDatabase {
    db: Database,
}

impl AsyncDatabase {
    /// Opens a database asynchronously without blocking the executor thread.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, FerrousDBError> {
        let p = path.as_ref().to_path_buf();
        ferrous_storage::spawn_blocking_future(move || Database::open(p).map(|db| Self { db }))
            .await
    }

    /// Opens a database asynchronously with custom [`OpenOptions`] (including
    /// optional encryption at rest).
    pub async fn open_with(
        path: impl AsRef<Path>,
        options: OpenOptions,
    ) -> Result<Self, FerrousDBError> {
        let p = path.as_ref().to_path_buf();
        ferrous_storage::spawn_blocking_future(move || {
            Database::open_with(p, options).map(|db| Self { db })
        })
        .await
    }

    /// Creates an in-memory asynchronous database.
    pub fn in_memory() -> Self {
        Self {
            db: Database::in_memory(),
        }
    }

    /// Opens an [`AsyncConnection`](crate::AsyncConnection): a session that
    /// lasts across `.await`s, for transactions that span statements, on a
    /// thread of its own.
    pub fn connect(&self) -> Result<crate::AsyncConnection, FerrousDBError> {
        crate::AsyncConnection::open(self.db.clone(), crate::ExecutionLimits::default())
    }

    /// Opens an [`AsyncConnection`](crate::AsyncConnection) whose statements
    /// the engine holds to `limits`.
    pub fn connect_with_limits(
        &self,
        limits: crate::ExecutionLimits,
    ) -> Result<crate::AsyncConnection, FerrousDBError> {
        crate::AsyncConnection::open(self.db.clone(), limits)
    }

    /// Executes a SQL statement asynchronously on a background I/O worker,
    /// on a connection of its own: a transaction cannot span two calls (use
    /// [`AsyncDatabase::connect`] for that).
    pub async fn execute(&self, sql: impl Into<String>) -> Result<Output, FerrousDBError> {
        let db = self.db.clone();
        let sql = sql.into();
        ferrous_storage::spawn_blocking_future(move || db.connect().execute(&sql)).await
    }

    /// [`AsyncDatabase::execute`] with values for the parameters of `sql`,
    /// `?` and `?1`.
    pub fn execute_with<P: Into<Param>>(
        &self,
        sql: impl Into<String>,
        values: impl IntoIterator<Item = P>,
    ) -> impl std::future::Future<Output = Result<Output, FerrousDBError>> + Send + 'static {
        let db = self.db.clone();
        let sql = sql.into();
        let values: Vec<Param> = values.into_iter().map(Into::into).collect();
        ferrous_storage::spawn_blocking_future(move || db.connect().execute_with(&sql, values))
    }

    /// Runs a read-only `SELECT` query asynchronously without blocking writers.
    pub async fn query(&self, sql: impl Into<String>) -> Result<ResultSet, FerrousDBError> {
        let db = self.db.clone();
        let sql = sql.into();
        ferrous_storage::spawn_blocking_future(move || db.connect().query(&sql)).await
    }

    /// [`AsyncDatabase::query`] with values for the parameters of `sql`.
    pub fn query_with<P: Into<Param>>(
        &self,
        sql: impl Into<String>,
        values: impl IntoIterator<Item = P>,
    ) -> impl std::future::Future<Output = Result<ResultSet, FerrousDBError>> + Send + 'static {
        let db = self.db.clone();
        let sql = sql.into();
        let values: Vec<Param> = values.into_iter().map(Into::into).collect();
        ferrous_storage::spawn_blocking_future(move || db.connect().query_with(&sql, values))
    }

    /// Checkpoints WAL frames asynchronously.
    pub async fn checkpoint(
        &self,
        mode: CheckpointMode,
    ) -> Result<CheckpointStats, FerrousDBError> {
        let db = self.db.clone();
        ferrous_storage::spawn_blocking_future(move || db.checkpoint(mode)).await
    }

    /// Returns a reference to the underlying synchronous [`Database`].
    pub fn inner(&self) -> &Database {
        &self.db
    }
}

// ===========================================================================
// Connection (session + transaction handle)
// ===========================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TxOrigin {
    Begin,
    Scoped,
    Savepoint,
}

/// How a statement that is audited in a transaction went, as far as it is
/// known before the transaction ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingStatus {
    Ok,
    Error,
    /// Undone by a `ROLLBACK TO` a savepoint made before it.
    RolledBack,
}

/// A statement audited in a transaction, which is written to the audit log
/// when the transaction ends: with what it did if it is committed.
struct PendingAudit {
    actor: String,
    sql: String,
    rows_affected: usize,
    status: PendingStatus,
    timestamp_ms: u64,
}

struct ActiveTx {
    tx: PagedWriteTx,
    catalog: CatalogState,
    origin: TxOrigin,
    /// Each savepoint with the catalog, the number of CDC events and the
    /// number of audited statements there were when it was made.
    savepoints: Vec<(String, CatalogState, usize, usize)>,
    /// The statements audited so far in this transaction.
    audit: Vec<PendingAudit>,
    pending_cdc: Vec<CdcEvent>,
    schema_changed: bool,
    stmt_rows_changed: usize,
    /// What is known of the prepared `INSERT`s that ran in it.
    bound_inserts: BoundInserts,
    /// Present for `BEGIN CONCURRENT` optimistic MVCC transactions: captures
    /// `(base_table_versions, base_schema_version)` at snapshot start so commit
    /// validates First-Committer-Wins directly over paged `WriteTx::dirty`.
    concurrent_base: Option<(TableVersions, u64)>,
}

/// What there was before a statement that [`Connection::with_atomic`] runs.
enum Before {
    /// No transaction: it has one of its own.
    Transaction,
    /// The transaction that is open, with this catalog, and so many events.
    Statement(SavedCatalog, usize),
}

/// The catalog as it was before a statement.
enum SavedCatalog {
    Marks(CatalogMarks),
    Whole(Box<CatalogState>),
}

/// Undoes a statement when it is dropped with what there was before it, after
/// an error or a panic.
struct UndoStatement<'c> {
    conn: &'c mut Connection,
    before: Option<Before>,
    /// The triggers that were running, of which a panic leaves more.
    firing: usize,
}

impl Drop for UndoStatement<'_> {
    fn drop(&mut self) {
        let Some(before) = self.before.take() else {
            return;
        };
        self.conn.firing_triggers.truncate(self.firing);
        let (catalog, events) = match before {
            Before::Transaction => return self.conn.rollback_active_tx(),
            Before::Statement(catalog, events) => (catalog, events),
        };
        if let Some(active) = self.conn.active_tx.as_mut() {
            let _ = active.tx.rollback_to(STMT_SAVEPOINT);
            let _ = active.tx.release(STMT_SAVEPOINT);
            match catalog {
                SavedCatalog::Marks(marks) => active.catalog.put_back(&marks),
                SavedCatalog::Whole(catalog) => {
                    active.catalog = *catalog;
                    active.bound_inserts.clear();
                }
            }
            active.pending_cdc.truncate(events);
        }
    }
}

/// A session connected to a [`Database`].
///
/// Read operations (`query`, `schema_snapshot`, `scan_table_window`) acquire
/// non-blocking WAL read snapshots and run concurrently with other connections.
/// Write operations serialize cleanly through the WAL writer lock, or run
/// optimistically in parallel via [`Connection::begin_concurrent`] (`BEGIN CONCURRENT`).
/// Dropping a `Connection` with an uncommitted transaction automatically rolls it back.
pub struct Connection {
    db: Arc<DatabaseInner>,
    active_tx: Option<ActiveTx>,
    firing_triggers: Vec<String>,
    limits: crate::ExecutionLimits,
    interrupt: crate::InterruptHandle,
    capture_events: bool,
    audit_actor: Option<String>,
    audit_max_steps: usize,
    temp_tables: Vec<String>,
    read_before: crate::core::prepared::ReadBefore,
    read_queries: extended::ReadQueries,
    pages: std::sync::Mutex<PagesAtHand>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.rollback_active_tx();
        let temps = std::mem::take(&mut self.temp_tables);
        for name in temps {
            let _ = self.exec_drop_table(name, true);
        }
    }
}

impl Connection {
    /// Returns a cloned handle to the underlying [`Database`].
    pub fn database(&self) -> Database {
        Database {
            inner: Arc::clone(&self.db),
        }
    }

    /// Returns the active [`crate::ExecutionLimits`] on this connection.
    pub fn limits(&self) -> &crate::ExecutionLimits {
        &self.limits
    }

    /// Updates the engine-enforced [`crate::ExecutionLimits`] for subsequent statements.
    pub fn set_limits(&mut self, limits: crate::ExecutionLimits) {
        self.limits = limits;
    }

    /// Builder-style helper to set [`crate::ExecutionLimits`] on this connection.
    pub fn with_limits(mut self, limits: crate::ExecutionLimits) -> Self {
        self.limits = limits;
        self
    }

    /// What another thread stops the statement that this connection is running
    /// with, as Ctrl-C does in the shell.
    ///
    /// It is for what starts after it was given: take it before running what
    /// it may have to stop.
    ///
    /// ```
    /// use ferrous_db::{Database, FerrousDBError};
    /// use std::{thread, time::Duration};
    ///
    /// let mut conn = Database::in_memory().connect();
    /// conn.execute("CREATE TABLE t (n INTEGER)")?;
    /// for n in 0..1000 {
    ///     conn.execute(&format!("INSERT INTO t VALUES ({n})"))?;
    /// }
    /// let handle = conn.interrupt_handle();
    /// thread::spawn(move || {
    ///     thread::sleep(Duration::from_millis(50));
    ///     handle.interrupt();
    /// });
    /// let all = conn.query("SELECT COUNT(*) FROM t a CROSS JOIN t b CROSS JOIN t c");
    /// assert!(matches!(all, Err(FerrousDBError::Interrupted)));
    /// # Ok::<(), FerrousDBError>(())
    /// ```
    pub fn interrupt_handle(&self) -> crate::InterruptHandle {
        self.interrupt.clone()
    }

    /// Makes `handle`, which was there before the connection, the one that
    /// stops its statements.
    pub(crate) fn share_interrupt_handle(&mut self, handle: crate::InterruptHandle) {
        self.interrupt = handle;
    }

    /// Starts a statement, or a part of the one that is running. It stops when
    /// the time that the limits give it runs out, or when it is asked to.
    pub(crate) fn start_to_run(&self) -> stop::Running {
        stop::start(self.limits.timeout_ms, &self.interrupt)
    }

    /// Enables step-level audit logging and automatic pre-step restore points
    /// (up to `max_steps` retained snapshots; 0 keeps audit entries without snapshots).
    pub fn enable_audit(&mut self, actor: impl Into<String>, max_steps: usize) {
        self.audit_actor = Some(actor.into());
        self.audit_max_steps = max_steps;
    }

    /// Disables step-level audit logging on this connection.
    pub fn disable_audit(&mut self) {
        self.audit_actor = None;
        self.audit_max_steps = 0;
    }

    /// Returns recorded audit log entries in chronological order (optionally capped to the last `limit`).
    pub fn audit_history(
        &self,
        limit: Option<usize>,
    ) -> Result<Vec<crate::AuditEntry>, FerrousDBError> {
        let mut entries = self.read_audit_entries()?;
        if let Some(n) = limit {
            if entries.len() > n {
                entries = entries.split_off(entries.len() - n);
            }
        }
        Ok(entries)
    }

    /// Undoes the last `steps` successful audited mutations (minimum 1) by restoring
    /// the pre-step snapshot recorded before the target step.
    pub fn undo_steps(&mut self, steps: usize) -> Result<crate::AuditEntry, FerrousDBError> {
        if steps == 0 {
            return Err(FerrousDBError::ParseError(
                "undo_steps requires steps >= 1".to_string(),
            ));
        }
        let entries = self.read_audit_entries()?;
        // A step that holds a restore point: a statement, or a transaction.
        let undoable: Vec<&crate::AuditEntry> = entries
            .iter()
            .filter(|e| e.restore_point.is_some())
            .collect();
        if undoable.len() < steps {
            return Err(FerrousDBError::ParseError(format!(
                "Cannot undo {steps} step(s): only {} undoable step(s) in audit history",
                undoable.len()
            )));
        }
        let target = undoable[undoable.len() - steps].clone();
        self.undo_to(target.id)
    }

    /// Restores the database to the state immediately before audited step `step_id`,
    /// marking `step_id` and any subsequent steps as `"undone"`.
    ///
    /// A transaction is undone whole: `step_id` is then its first step, the
    /// one that holds its restore point.
    pub fn undo_to(&mut self, step_id: u64) -> Result<crate::AuditEntry, FerrousDBError> {
        let mut entries = self.read_audit_entries()?;
        let Some(pos) = entries.iter().position(|e| e.id == step_id) else {
            return Err(FerrousDBError::ParseError(format!(
                "Audit step #{step_id} not found"
            )));
        };
        let target = entries[pos].clone();
        let Some(rp_name) = target.restore_point.clone() else {
            let why = match (target.status.as_str(), target.transaction) {
                ("undone", _) => "is undone already".to_string(),
                ("rolled_back", _) => "was rolled back and changed nothing".to_string(),
                (_, Some(first)) if first != step_id => format!(
                    "ran in the transaction that begins at step #{first}, which is undone \
                     whole: undo step #{first}"
                ),
                _ => "has no restore point snapshot".to_string(),
            };
            return Err(FerrousDBError::ParseError(format!(
                "Audit step #{step_id} {why}"
            )));
        };
        self.restore_to(&rp_name)?;
        // Mark this step and any later ok steps as undone and remove their obsolete snapshots.
        for entry in entries.iter_mut().skip(pos) {
            if entry.status == "ok" {
                entry.status = "undone".to_string();
            }
            if let Some(rp) = entry.restore_point.take() {
                let _ = self.drop_restore_point(&rp);
            }
        }
        self.write_audit_entries(&entries)?;
        Ok(target)
    }

    fn read_audit_entries(&self) -> Result<Vec<crate::AuditEntry>, FerrousDBError> {
        let Some(db_path) = self.path() else {
            return Ok(self.db.memory_audit_log.read().unwrap().clone());
        };
        let log_path = audit_log_path_for(db_path);
        if !log_path.exists() {
            return Ok(Vec::new());
        }
        // The log of an encrypted database is encrypted with it, unless it
        // was written before it was, in plaintext: that is read as it is, and
        // encrypted the next time the log is written.
        let bytes = if self.db.backend.is_encrypted() && is_plaintext_audit_log(&log_path) {
            std::fs::read(&log_path)?
        } else {
            self.db.backend.read_beside(&log_path)?
        };
        let text = String::from_utf8_lossy(&bytes);
        let mut out = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<crate::AuditEntry>(line) {
                out.push(entry);
            }
        }
        Ok(out)
    }

    fn write_audit_entries(&self, entries: &[crate::AuditEntry]) -> Result<(), FerrousDBError> {
        let Some(db_path) = self.path() else {
            *self.db.memory_audit_log.write().unwrap() = entries.to_vec();
            return Ok(());
        };
        let log_path = audit_log_path_for(db_path);
        let text = audit_lines(entries);
        if self.db.backend.is_encrypted() && is_plaintext_audit_log(&log_path) {
            // Encrypted beside the plaintext one, which it then replaces.
            let mut fresh = log_path.as_os_str().to_os_string();
            fresh.push(".new");
            let fresh = std::path::PathBuf::from(fresh);
            let _ = std::fs::remove_file(&fresh);
            self.db.backend.write_beside(&fresh, text.as_bytes())?;
            std::fs::rename(&fresh, &log_path)?;
            return Ok(());
        }
        self.db.backend.write_beside(&log_path, text.as_bytes())
    }

    /// Adds `entries` at the end of the audit log. A log that cannot be
    /// written does not fail the statement that was recorded.
    fn append_audit_entries(&self, entries: &[crate::AuditEntry]) {
        let Some(db_path) = self.path() else {
            self.db
                .memory_audit_log
                .write()
                .unwrap()
                .extend_from_slice(entries);
            return;
        };
        let log_path = audit_log_path_for(db_path);
        if self.db.backend.is_encrypted() && is_plaintext_audit_log(&log_path) {
            if let Ok(mut all) = self.read_audit_entries() {
                all.extend_from_slice(entries);
                let _ = self.write_audit_entries(&all);
            }
            return;
        }
        let _ = self
            .db
            .backend
            .append_beside(&log_path, audit_lines(entries).as_bytes());
    }

    fn prune_step_snapshots(&self) {
        if self.audit_max_steps == 0 {
            return;
        }
        let Ok(mut entries) = self.read_audit_entries() else {
            return;
        };
        let with_rp: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.restore_point.is_some())
            .map(|(i, _)| i)
            .collect();
        if with_rp.len() <= self.audit_max_steps {
            return;
        }
        let excess = with_rp.len() - self.audit_max_steps;
        for &idx in with_rp.iter().take(excess) {
            if let Some(rp) = entries[idx].restore_point.take() {
                let _ = self.drop_restore_point(&rp);
            }
        }
        let _ = self.write_audit_entries(&entries);
    }

    /// Runs `command`, the statement `sql`, and records it in the audit log
    /// when the connection audits it.
    pub(crate) fn run_audited(
        &mut self,
        sql: &str,
        command: SQLCommand,
    ) -> Result<Output, FerrousDBError> {
        if !self.audits(&command) {
            return self.run_command(command);
        }
        let refused = self.limits.check_command(&command).err();
        self.audited(sql, refused, move |conn| conn.run_command(command))
    }

    pub(super) fn audit_enabled(&self) -> bool {
        self.audit_actor.is_some()
    }

    /// Whether running `command` is recorded in the audit log: when the
    /// audit is on, it changes the database, and it is not a preview.
    pub(crate) fn audits(&self, command: &SQLCommand) -> bool {
        self.audit_enabled() && !self.capture_events && is_mutating_command(command)
    }

    /// Records the statement `sql`, which [`Connection::audits`], in the
    /// audit log, around `run`, which runs it. `refused` is the error of the
    /// connection's limits, if they refuse it: then it is not run.
    ///
    /// Outside a transaction it is recorded at once, with a restore point of
    /// the state before it. In a transaction it is kept until the
    /// transaction ends ([`Connection::commit_active_tx`]).
    pub(crate) fn audited(
        &mut self,
        sql: &str,
        refused: Option<FerrousDBError>,
        run: impl FnOnce(&mut Connection) -> Result<Output, FerrousDBError>,
    ) -> Result<Output, FerrousDBError> {
        let Some(actor) = self.audit_actor.clone() else {
            return match refused {
                Some(err) => Err(err),
                None => run(self),
            };
        };
        if self.active_tx.is_some() {
            let timestamp_ms = crate::core::engine::safety::now_epoch_ms();
            let result = match refused {
                Some(err) => Err(err),
                None => run(self),
            };
            if let Some(active) = self.active_tx.as_mut() {
                let (rows_affected, status) = match &result {
                    Ok(out) => (rows_of(out), PendingStatus::Ok),
                    Err(_) => (0, PendingStatus::Error),
                };
                active.audit.push(PendingAudit {
                    actor,
                    sql: sql.to_string(),
                    rows_affected,
                    status,
                    timestamp_ms,
                });
            }
            return result;
        }

        // A restore point can wait for a writer. Its wait and the statement
        // share one deadline and one interrupt handle.
        let running = self.start_to_run();
        let next_id = self.next_audit_id();
        let entry = |rows_affected, status: &str, restore_point| crate::AuditEntry {
            id: next_id,
            timestamp_ms: crate::core::engine::safety::now_epoch_ms(),
            actor: actor.clone(),
            sql: sql.to_string(),
            rows_affected,
            status: status.to_string(),
            restore_point,
            transaction: None,
        };
        // A statement that the limits refuse never takes a snapshot.
        if let Some(err) = refused {
            self.append_audit_entries(&[entry(0, "error", None)]);
            return Err(err);
        }

        let rp_name = if self.audit_max_steps > 0 {
            let name = format!("_step_{next_id}");
            if self.create_restore_point(&name).is_ok() {
                Some(name)
            } else {
                None
            }
        } else {
            None
        };

        // Restore points are best effort, but cancellation during the copy
        // must prevent the write even when the copy failed.
        let result = running.ended(
            stop::check()
                .map_err(FerrousDBError::from)
                .and_then(|()| run(self)),
        );
        match &result {
            Ok(out) => {
                self.append_audit_entries(&[entry(rows_of(out), "ok", rp_name)]);
                self.prune_step_snapshots();
            }
            Err(_) => {
                if let Some(rp) = rp_name {
                    let _ = self.drop_restore_point(&rp);
                }
                self.append_audit_entries(&[entry(0, "error", None)]);
            }
        }
        result
    }

    /// The id that the next step recorded in the audit log is given.
    fn next_audit_id(&self) -> u64 {
        self.read_audit_entries()
            .ok()
            .and_then(|v| v.last().map(|e| e.id + 1))
            .unwrap_or(1)
    }

    fn should_record_events(&self) -> bool {
        self.db.cdc.has_subscribers()
            || self.capture_events
            || self.limits.max_rows_affected.is_some()
    }

    pub fn path(&self) -> Option<&Path> {
        self.db.backend.path()
    }

    /// Whether an explicit transaction (or concurrent/savepoint transaction) is active.
    pub fn in_transaction(&self) -> bool {
        self.active_tx.is_some()
    }

    /// Parses and runs one SQL statement.
    pub fn execute(&mut self, sql: &str) -> Result<Output, FerrousDBError> {
        if let Some(rows) = self.select_of_no_table(sql, &[]) {
            return rows.map(Output::Rows);
        }
        let hash = match self.same_select(sql) {
            Ok(rows) => return rows.map(Output::Rows),
            Err(hash) => hash,
        };
        let select = literals::of_select(sql);
        // The audit log has the text of an `INSERT` as it was given.
        let given = select.or_else(|| match self.audit_enabled() {
            true => None,
            false => literals::of_insert(sql),
        });
        let given = given.unwrap_or_else(|| Written::as_written(sql, Vec::new()));
        self.execute_given(sql, hash, given, |_| parse_sql(sql))
    }

    /// Parses and runs one SQL statement with bound parameters (`?` / `?1`).
    pub fn execute_with<P: Into<Param>>(
        &mut self,
        sql: &str,
        values: impl IntoIterator<Item = P>,
    ) -> Result<Output, FerrousDBError> {
        let values = params::values_of(values)?;
        if let Some(rows) = self.select_of_no_table(sql, &values) {
            return rows.map(Output::Rows);
        }
        self.execute_given(sql, None, Written::as_written(sql, values), |given| {
            parse_sql_with(sql, &given.values)
        })
    }

    /// Runs a SQL statement and returns its formatted text output.
    pub fn execute_sql(&mut self, sql: &str) -> Result<String, FerrousDBError> {
        self.execute(sql).map(|out| out.to_string())
    }

    /// Runs a parameterized SQL statement and returns its formatted text output.
    pub fn execute_sql_with<P: Into<Param>>(
        &mut self,
        sql: &str,
        values: impl IntoIterator<Item = P>,
    ) -> Result<String, FerrousDBError> {
        self.execute_with(sql, values).map(|out| out.to_string())
    }

    /// Runs a read-only `SELECT` or `EXPLAIN QUERY PLAN` query.
    /// Does not block writers or other concurrent readers when outside a transaction.
    pub fn query(&self, sql: &str) -> Result<ResultSet, FerrousDBError> {
        if let Some(rows) = self.select_of_no_table(sql, &[]) {
            return rows;
        }
        let hash = match self.same_select(sql) {
            Ok(rows) => return rows,
            Err(hash) => hash,
        };
        let given = literals::of_select(sql);
        let given = given.unwrap_or_else(|| Written::as_written(sql, Vec::new()));
        self.query_given(sql, hash, given, |_| parse_sql(sql))
    }

    /// Runs a read-only parameterized `SELECT` or `EXPLAIN QUERY PLAN` query.
    pub fn query_with<P: Into<Param>>(
        &self,
        sql: &str,
        values: impl IntoIterator<Item = P>,
    ) -> Result<ResultSet, FerrousDBError> {
        let values = params::values_of(values)?;
        if let Some(rows) = self.select_of_no_table(sql, &values) {
            return rows;
        }
        self.query_given(sql, None, Written::as_written(sql, values), |given| {
            parse_sql_with(sql, &given.values)
        })
    }

    /// Runs `sql`, which was given as `given` and `read` reads if it is not
    /// known from before. `hash` is what [`Self::same_select`] said of it.
    fn execute_given(
        &mut self,
        sql: &str,
        hash: Option<u64>,
        given: Written<'_>,
        read: impl FnOnce(&Written<'_>) -> Result<SQLCommand, FerrousDBError>,
    ) -> Result<Output, FerrousDBError> {
        let known = self.read_before.find(&given);
        if let Some(known) = &known {
            if known.is_insert_of_values() {
                return known.execute_on(self, given.values);
            }
            if let Some(rows) = self.known_select(sql, hash, known, &given) {
                return rows.map(Output::Rows);
            }
        }
        let command = read(&given)?;
        if known.is_none() {
            self.read_before.note(&given, &command);
        }
        self.run_audited(sql, command)
    }

    /// The same for what has to be a query.
    fn query_given(
        &self,
        sql: &str,
        hash: Option<u64>,
        given: Written<'_>,
        read: impl FnOnce(&Written<'_>) -> Result<SQLCommand, FerrousDBError>,
    ) -> Result<ResultSet, FerrousDBError> {
        let known = self.read_before.find(&given);
        if let Some(known) = &known {
            if let Some(rows) = self.known_select(sql, hash, known, &given) {
                return rows;
            }
        }
        let command = read(&given)?;
        if known.is_none() {
            self.read_before.note(&given, &command);
        }
        self.run_query_command(command)
    }

    /// What `sql` gives, if it is a `SELECT` and this very text was given
    /// before. Otherwise what it hashes to, if it may be given again.
    fn same_select(&self, sql: &str) -> Result<Result<ResultSet, FerrousDBError>, Option<u64>> {
        if !matches!(sql.as_bytes().first(), Some(b'S' | b's')) {
            return Err(None);
        }
        let (known, values) = self.read_before.same(sql).map_err(Some)?;
        self.select_of(&known, values).ok_or(None)
    }

    /// What `sql` gives, if `known`, which it is, is a `SELECT`.
    fn known_select(
        &self,
        sql: &str,
        hash: Option<u64>,
        known: &Arc<Statement>,
        given: &Written<'_>,
    ) -> Option<Result<ResultSet, FerrousDBError>> {
        if !known.is_select() {
            return None;
        }
        if let Some(hash) = hash {
            self.read_before.note_same(hash, sql, known, &given.values);
        }
        self.select_of(known, given.values.clone())
    }

    /// What the `SELECT` that `known` is gives. One that fails is for who asks
    /// to read as it was given, so that the error is about that, and one that
    /// was stopped is not run again.
    fn select_of(
        &self,
        known: &Statement,
        values: Vec<Option<DataType>>,
    ) -> Option<Result<ResultSet, FerrousDBError>> {
        match known.query_on(self, values) {
            Ok(rows) => Some(Ok(rows)),
            Err(err @ (FerrousDBError::Interrupted | FerrousDBError::LimitExceeded(_))) => {
                Some(Err(err))
            }
            Err(_) => None,
        }
    }

    /// What `sql` gives, if it is a `SELECT` that reads no table: see
    /// [`NoTable`]. One that fails is for who asks to run as any other.
    fn select_of_no_table(
        &self,
        sql: &str,
        values: &[Option<DataType>],
    ) -> Option<Result<ResultSet, FerrousDBError>> {
        let select = NoTable::read(sql, values)?;
        self.run_no_table(|| select.run())
    }

    /// Runs, as a statement of its own, what gives the rows of a `SELECT` that
    /// reads no table, or `None`.
    pub(crate) fn run_no_table<T>(
        &self,
        run: impl FnOnce() -> Option<Result<T, FerrousDBError>>,
    ) -> Option<Result<T, FerrousDBError>> {
        if !self.limits.allow_read {
            return None;
        }
        let running = self.start_to_run();
        // A scalar can stop while it is evaluated. Do not retry a stopped
        // statement through the full parser with a fresh deadline.
        running.ended(run().transpose()).transpose()
    }

    /// Prepares a SQL statement for repeated execution with parameters.
    pub fn prepare(&self, sql: &str) -> Result<Statement, FerrousDBError> {
        Statement::parse_prepared(sql)
    }

    // -----------------------------------------------------------------------
    // Transactions & Savepoints (O(1) savepoint, O(dirty pages) rollback)
    // -----------------------------------------------------------------------

    pub fn begin(&mut self) -> Result<(), FerrousDBError> {
        self.start_tx(TxOrigin::Begin)
    }

    /// Starts an optimistic MVCC concurrent transaction (`BEGIN CONCURRENT`)
    /// directly over the paged storage engine (`Pager::begin_concurrent_write`).
    ///
    /// Does not block other writers or materialize the database in RAM.
    /// Conflicts are validated at [`Connection::commit`] under
    /// First-Committer-Wins (page-level + table/schema-level), returning
    /// [`FerrousDBError::Conflict`] if any concurrent overlap is detected.
    pub fn begin_concurrent(&mut self) -> Result<(), FerrousDBError> {
        if self.active_tx.is_some() {
            return Err(FerrousDBError::ParseError(
                "A transaction is already open".to_string(),
            ));
        }
        let base_table_versions = self.db.table_versions.read().unwrap().clone();
        let base_schema_version = self.db.schema_version.load(Ordering::SeqCst);
        let tx = self.db.backend.begin_concurrent_write()?;
        let catalog = self.db.load_catalog(&tx)?;
        self.active_tx = Some(ActiveTx {
            tx,
            catalog,
            origin: TxOrigin::Begin,
            savepoints: Vec::new(),
            audit: Vec::new(),
            pending_cdc: Vec::new(),
            schema_changed: false,
            stmt_rows_changed: 0,
            bound_inserts: BoundInserts::default(),
            concurrent_base: Some((base_table_versions, base_schema_version)),
        });
        Ok(())
    }

    pub fn commit(&mut self) -> Result<(), FerrousDBError> {
        self.check_can_end("COMMIT")?;
        self.commit_active_tx()
    }

    pub fn rollback(&mut self) -> Result<(), FerrousDBError> {
        self.check_can_end("ROLLBACK")?;
        self.rollback_active_tx();
        Ok(())
    }

    /// Runs `work` inside a scoped transaction that commits on `Ok` and rolls
    /// back automatically on `Err` or panic.
    pub fn transaction<T>(
        &mut self,
        work: impl FnOnce(&mut Connection) -> Result<T, FerrousDBError>,
    ) -> Result<T, FerrousDBError> {
        self.start_tx(TxOrigin::Scoped)?;
        struct Guard<'a>(&'a mut Connection, bool);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                if !self.1 {
                    self.0.rollback_active_tx();
                }
            }
        }
        let mut guard = Guard(self, false);
        let res = work(guard.0)?;
        guard.0.commit_active_tx()?;
        guard.1 = true;
        Ok(res)
    }

    pub fn savepoint(&mut self, name: impl Into<String>) -> Result<(), FerrousDBError> {
        let name = name.into();
        if self.active_tx.is_none() {
            self.start_tx(TxOrigin::Savepoint)?;
        }
        let active = self.active_tx.as_mut().unwrap();
        active.tx.savepoint(&name);
        let cdc_len = active.pending_cdc.len();
        active
            .savepoints
            .push((name, active.catalog.clone(), cdc_len, active.audit.len()));
        Ok(())
    }

    pub fn rollback_to(&mut self, name: &str) -> Result<(), FerrousDBError> {
        let Some(active) = self.active_tx.as_mut() else {
            return Err(FerrousDBError::ParseError(format!(
                "No savepoint named '{name}'"
            )));
        };
        let pos = active
            .savepoints
            .iter()
            .rposition(|(n, _, _, _)| n.eq_ignore_ascii_case(name))
            .ok_or_else(|| FerrousDBError::ParseError(format!("No savepoint named '{name}'")))?;
        active.tx.rollback_to(name)?;
        active.savepoints.truncate(pos + 1);
        active.catalog = active.savepoints[pos].1.clone();
        active.bound_inserts.clear();
        active.pending_cdc.truncate(active.savepoints[pos].2);
        for undone in active.audit.iter_mut().skip(active.savepoints[pos].3) {
            if undone.status == PendingStatus::Ok {
                undone.status = PendingStatus::RolledBack;
            }
        }
        Ok(())
    }

    pub fn release(&mut self, name: &str) -> Result<(), FerrousDBError> {
        let Some(active) = self.active_tx.as_mut() else {
            return Err(FerrousDBError::ParseError(format!(
                "No savepoint named '{name}'"
            )));
        };
        let pos = active
            .savepoints
            .iter()
            .rposition(|(n, _, _, _)| n.eq_ignore_ascii_case(name))
            .ok_or_else(|| FerrousDBError::ParseError(format!("No savepoint named '{name}'")))?;
        active.tx.release(name)?;
        active.savepoints.truncate(pos);
        if active.origin == TxOrigin::Savepoint && active.savepoints.is_empty() {
            return self.commit_active_tx();
        }
        Ok(())
    }

    fn start_tx(&mut self, origin: TxOrigin) -> Result<(), FerrousDBError> {
        if self.active_tx.is_some() {
            return Err(FerrousDBError::ParseError(
                "A transaction is already open".to_string(),
            ));
        }
        // A page that is held here would be copied to be changed.
        if let Ok(pages) = self.pages.get_mut() {
            pages.let_go();
        }
        let tx = self.db.backend.begin_write()?;
        let catalog = self.db.load_catalog(&tx)?;
        self.active_tx = Some(ActiveTx {
            tx,
            catalog,
            origin,
            savepoints: Vec::new(),
            audit: Vec::new(),
            pending_cdc: Vec::new(),
            schema_changed: false,
            stmt_rows_changed: 0,
            bound_inserts: BoundInserts::default(),
            concurrent_base: None,
        });
        Ok(())
    }

    fn check_can_end(&self, action: &str) -> Result<(), FerrousDBError> {
        match &self.active_tx {
            None => Err(FerrousDBError::ParseError(format!(
                "There is no transaction to {action}"
            ))),
            Some(tx) if tx.origin == TxOrigin::Scoped => Err(FerrousDBError::ParseError(format!(
                "Cannot {action} inside a scoped transaction"
            ))),
            Some(_) => Ok(()),
        }
    }

    /// Commits the open transaction, and writes the statements audited in it
    /// to the audit log: as they ran when it is committed, with the restore
    /// point of the state before it on the first, and as rolled back when it
    /// cannot be. Nothing stops it from here on.
    fn commit_active_tx(&mut self) -> Result<(), FerrousDBError> {
        stop::keep();
        let audit = match self.active_tx.as_mut() {
            Some(active) => std::mem::take(&mut active.audit),
            None => Vec::new(),
        };
        if audit.is_empty() {
            return self.commit_tx_pages();
        }
        let first_id = self.next_audit_id();
        // What is committed now is the state before the transaction: what
        // it changed is seen only by itself until it is committed.
        let restore_point = (self.audit_max_steps > 0
            && audit.iter().any(|step| step.status == PendingStatus::Ok))
        .then(|| format!("_step_{first_id}"))
        .filter(|name| self.save_committed_state(name).is_ok());
        let committed = self.commit_tx_pages();
        match &committed {
            Err(_) => {
                if let Some(name) = restore_point {
                    let _ = self.drop_restore_point(&name);
                }
                self.record_transaction(first_id, audit, false, None);
            }
            Ok(()) => self.record_transaction(first_id, audit, true, restore_point),
        }
        committed
    }

    /// Writes the statements audited in a transaction that has ended to the
    /// audit log, from `first_id` on.
    fn record_transaction(
        &self,
        first_id: u64,
        audit: Vec<PendingAudit>,
        committed: bool,
        restore_point: Option<String>,
    ) {
        let mut restore_point = restore_point;
        let entries = audit.into_iter().zip(first_id..).map(|(step, id)| {
            let status = match step.status {
                PendingStatus::Ok if committed => "ok",
                PendingStatus::Ok | PendingStatus::RolledBack => "rolled_back",
                PendingStatus::Error => "error",
            };
            crate::AuditEntry {
                id,
                timestamp_ms: step.timestamp_ms,
                actor: step.actor,
                sql: step.sql,
                rows_affected: step.rows_affected,
                status: status.to_string(),
                restore_point: restore_point.take(),
                transaction: Some(first_id),
            }
        });
        let entries: Vec<crate::AuditEntry> = entries.collect();
        self.append_audit_entries(&entries);
        self.prune_step_snapshots();
    }

    /// Keeps the state that is committed now as the restore point `name`,
    /// from a snapshot that a reader would see, so that it can be made while
    /// this connection's transaction is open.
    fn save_committed_state(&self, name: &str) -> Result<(), FerrousDBError> {
        let bytes = self.db.backend.to_bytes()?;
        if let Some(db_path) = self.path() {
            let dir = restore_dir_for(db_path);
            std::fs::create_dir_all(&dir)?;
            self.db
                .backend
                .write_beside(&dir.join(format!("{name}.ferrous")), &bytes)
        } else {
            let created_at_ms = crate::core::engine::safety::now_epoch_ms();
            self.db
                .memory_restore_points
                .write()
                .unwrap()
                .insert(name.to_string(), (created_at_ms, bytes));
            Ok(())
        }
    }

    /// Writes the pages of the open transaction, which has ended after this,
    /// whether it is committed or fails: then nothing of it is left.
    fn commit_tx_pages(&mut self) -> Result<(), FerrousDBError> {
        let mut active = self.active_tx.take().ok_or_else(|| {
            FerrousDBError::ParseError("There is no transaction to COMMIT".to_string())
        })?;
        // Collect tables mutated during this transaction BEFORE flush clears dirty flags.
        let tables = &active.catalog.tables;
        let dirty_tables: Vec<Arc<String>> =
            tables.keys_of(|table| table.dirty || table.rows_changed);
        let schema_changed = active.schema_changed
            || !active.catalog.deleted_objects.is_empty()
            || active.catalog.user_version_dirty;
        let mut pending_cdc = std::mem::take(&mut active.pending_cdc);

        // Optimistic MVCC concurrent commit: acquire exclusive commit lock,
        // validate page-level + table/schema-level First-Committer-Wins, and
        // merge ONLY dirty catalog entries onto the latest Page 1!
        let is_concurrent = active.concurrent_base.is_some();
        if let Some((base_table_versions, base_schema_version)) = active.concurrent_base.take() {
            if !active.tx.has_changes() && dirty_tables.is_empty() && !schema_changed {
                active.tx.rollback();
                return Ok(());
            }
            if let Err(err) = active.tx.prepare_concurrent_commit() {
                active.tx.rollback();
                return Err(err);
            }
            if schema_changed
                && self.db.schema_version.load(Ordering::SeqCst) != base_schema_version
            {
                active.tx.rollback();
                return Err(FerrousDBError::Conflict(
                    "schema was modified by a concurrent transaction".to_string(),
                ));
            }
            {
                let cur_vers = self.db.table_versions.read().unwrap();
                for table in &dirty_tables {
                    let cur = cur_vers.get(table).copied().unwrap_or(0);
                    let base = base_table_versions.get(table).copied().unwrap_or(0);
                    if cur != base {
                        active.tx.rollback();
                        return Err(FerrousDBError::Conflict(format!(
                            "table '{table}' was modified by a concurrent transaction"
                        )));
                    }
                }
            }
        }

        // What was written of the catalog when it fails is a part of it, which
        // another COMMIT would take for all: what changed is no longer marked.
        // The transaction ends, as it does when its pages cannot be written.
        if let Err(err) = active.catalog.flush(&mut active.tx) {
            active.tx.rollback();
            return Err(err);
        }
        let sc = active.tx.header().schema_cookie;
        // One that cannot be told is that of no commit, and no reader asks for
        // what the cache has.
        let next_cc = active.tx.change_counter_after_commit().unwrap_or(0);
        match active.tx.commit() {
            Ok(()) => {
                if is_concurrent {
                    // Other concurrent commits may have updated sibling catalog entries
                    // on Page 1; invalidate so next reader loads the merged catalog.
                    self.db.invalidate_catalog_cache();
                } else {
                    self.db.update_cached_catalog(next_cc, sc, active.catalog);
                }
                if !dirty_tables.is_empty() {
                    let mut vers = self.db.table_versions.write().unwrap();
                    for table in dirty_tables {
                        *vers.entry(table).or_insert(0) += 1;
                    }
                }
                if schema_changed {
                    self.db.schema_version.fetch_add(1, Ordering::SeqCst);
                }
                if self.db.cdc.has_subscribers() && !pending_cdc.is_empty() {
                    let commit_lsn = self.db.cdc.next_lsn();
                    pending_cdc.push(CdcEvent::Commit { lsn: commit_lsn });
                    self.db.cdc.publish_batch(&pending_cdc);
                }
                Ok(())
            }
            Err(err) => {
                self.db.invalidate_catalog_cache();
                Err(err)
            }
        }
    }

    fn rollback_active_tx(&mut self) {
        if let Some(active) = self.active_tx.take() {
            let ActiveTx { tx, audit, .. } = active;
            tx.rollback();
            if !audit.is_empty() {
                let first_id = self.next_audit_id();
                self.record_transaction(first_id, audit, false, None);
            }
        }
    }

    /// Executes `op` atomically:
    /// - If a `BEGIN` transaction is open, runs inside an internal savepoint
    ///   (`STMT_SAVEPOINT`) and rolls back to it on `Err` or panic.
    /// - Otherwise, opens a dedicated `PagedWriteTx`, runs `op`, flushes dirty
    ///   catalog metadata, and commits to the WAL (or rolls back on `Err`/panic).
    fn with_atomic_write<T>(
        &mut self,
        op: impl FnOnce(&mut Connection) -> Result<T, FerrousDBError>,
    ) -> Result<T, FerrousDBError> {
        self.with_atomic(false, op)
    }

    /// [`Connection::with_atomic_write`] for a statement that changes rows and
    /// nothing else of the schema: no table, index, view or trigger is made,
    /// changed or dropped by it or by the triggers it fires. In a transaction,
    /// what is kept to undo it is then not a copy of the whole catalog.
    fn with_atomic_rows<T>(
        &mut self,
        op: impl FnOnce(&mut Connection) -> Result<T, FerrousDBError>,
    ) -> Result<T, FerrousDBError> {
        self.with_atomic(true, op)
    }

    fn with_atomic<T>(
        &mut self,
        only_rows: bool,
        op: impl FnOnce(&mut Connection) -> Result<T, FerrousDBError>,
    ) -> Result<T, FerrousDBError> {
        let change = stop::start_change();
        let inside = self.active_tx.is_some();
        let before = match self.active_tx.as_mut() {
            Some(active) => {
                active.tx.savepoint_static(STMT_SAVEPOINT);
                if !only_rows {
                    active.bound_inserts.clear();
                }
                let marks = only_rows.then(|| active.catalog.marks()).flatten();
                let catalog = match marks {
                    Some(marks) => SavedCatalog::Marks(marks),
                    None => SavedCatalog::Whole(Box::new(active.catalog.clone())),
                };
                Before::Statement(catalog, active.pending_cdc.len())
            }
            None => {
                self.start_tx(TxOrigin::Scoped)?;
                Before::Transaction
            }
        };
        let mut undo = UndoStatement {
            firing: self.firing_triggers.len(),
            conn: self,
            before: Some(before),
        };
        let done = op(undo.conn)?;
        stop::finish_change(&change)?;
        undo.before = None;
        if !inside {
            undo.conn.commit_active_tx()?;
        } else if let Some(active) = undo.conn.active_tx.as_mut() {
            let _ = active.tx.release(STMT_SAVEPOINT);
        }
        Ok(done)
    }

    // -----------------------------------------------------------------------
    // Schema & Windowed Row Introspection (for REPL, GUI, tests)
    // -----------------------------------------------------------------------

    pub fn schema_snapshot(&self) -> Result<SchemaSnapshot, FerrousDBError> {
        if let Some(active) = &self.active_tx {
            return Ok(active.catalog.snapshot());
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog(&view)?;
        Ok(cat.snapshot())
    }

    /// Builds a structured [`crate::Diagnostic`] for `err`, enriched with source
    /// location, actionable hint, and closest schema names.
    pub fn diagnose(&self, err: &FerrousDBError, sql: Option<&str>) -> crate::Diagnostic {
        let snap = self.schema_snapshot().ok();
        crate::Diagnostic::from_error(err, sql, snap.as_ref())
    }

    // -----------------------------------------------------------------------
    // Preview (dry-run via savepoint + pre-commit events) & Restore Points
    // -----------------------------------------------------------------------

    /// Executes `sql` inside a savepoint (or ephemeral write transaction),
    /// captures every row-level change (including FK cascades and triggers) and
    /// schema change as SQL, then rolls back without persisting anything.
    pub fn preview(&mut self, sql: &str) -> Result<crate::PreviewResult, FerrousDBError> {
        let command = parse_sql(sql)?;
        self.limits.check_command(&command)?;
        let running = self.start_to_run();
        let previewed = self.preview_command(sql, command);
        running.ended(previewed)
    }

    fn preview_command(
        &mut self,
        sql: &str,
        command: SQLCommand,
    ) -> Result<crate::PreviewResult, FerrousDBError> {
        match &command {
            SQLCommand::Begin
            | SQLCommand::BeginConcurrent
            | SQLCommand::Commit
            | SQLCommand::Rollback
            | SQLCommand::Savepoint { .. }
            | SQLCommand::RollbackTo { .. }
            | SQLCommand::Release { .. }
            | SQLCommand::Vacuum => {
                return Err(FerrousDBError::ParseError(
                    "Transaction control and VACUUM statements cannot be previewed".to_string(),
                ));
            }
            _ => {}
        }

        let before_schema = self.schema_snapshot()?;
        let volatile_functions =
            crate::core::engine::safety::detect_volatile_functions(sql, &command, &before_schema);

        let had_tx = self.active_tx.is_some();
        let prev_capture = self.capture_events;
        self.capture_events = true;

        // Nothing of it is left after a panic either, which goes on then.
        let exec_res = if had_tx {
            let (saved_cat, saved_cdc_len, saved_rows) = {
                let active = self.active_tx.as_mut().unwrap();
                active.tx.savepoint(PREVIEW_SAVEPOINT);
                (
                    active.catalog.clone(),
                    active.pending_cdc.len(),
                    active.stmt_rows_changed,
                )
            };
            let outcome = catch_unwind(AssertUnwindSafe(|| self.run_command(command)));
            let result = outcome.map(|done| {
                done.map(|_| {
                    let active = self.active_tx.as_ref().unwrap();
                    let events = active.pending_cdc[saved_cdc_len..].to_vec();
                    (events, active.catalog.snapshot())
                })
            });
            if let Some(active) = self.active_tx.as_mut() {
                let _ = active.tx.rollback_to(PREVIEW_SAVEPOINT);
                let _ = active.tx.release(PREVIEW_SAVEPOINT);
                active.catalog = saved_cat;
                active.bound_inserts.clear();
                active.pending_cdc.truncate(saved_cdc_len);
                active.stmt_rows_changed = saved_rows;
            }
            result
        } else {
            if let Err(err) = self.start_tx(TxOrigin::Scoped) {
                self.capture_events = prev_capture;
                return Err(err);
            }
            let outcome = catch_unwind(AssertUnwindSafe(|| self.run_command(command)));
            let result = outcome.map(|done| {
                done.map(|_| {
                    let active = self.active_tx.as_mut().unwrap();
                    let events = std::mem::take(&mut active.pending_cdc);
                    (events, active.catalog.snapshot())
                })
            });
            self.rollback_active_tx();
            result
        };

        self.capture_events = prev_capture;
        let (events, after_schema) = exec_res.unwrap_or_else(|panic| resume_unwind(panic))?;
        let changes: Vec<crate::RowChange> = events
            .iter()
            .filter_map(crate::RowChange::from_cdc_event)
            .collect();
        let rows_affected = changes.len();
        let schema_changes = crate::schema_diff_sql(&before_schema, &after_schema);
        let may_differ = !volatile_functions.is_empty();
        let note = if may_differ {
            Some(format!(
                "Statement uses volatile function(s) ({}); executing it for real may produce different values.",
                volatile_functions.join(", ")
            ))
        } else {
            None
        };

        Ok(crate::PreviewResult {
            changes,
            schema_changes,
            rows_affected,
            volatile_functions,
            may_differ,
            note,
        })
    }

    /// Creates or overwrites a named restore point snapshot for this database.
    pub fn create_restore_point(
        &self,
        name: &str,
    ) -> Result<crate::RestorePointInfo, FerrousDBError> {
        if self.active_tx.is_some() {
            return Err(FerrousDBError::ParseError(
                "Cannot create a restore point while a transaction is open".to_string(),
            ));
        }
        crate::core::engine::safety::validate_safe_name("restore point", name)?;
        let created_at_ms = crate::core::engine::safety::now_epoch_ms();

        if let Some(db_path) = self.path() {
            let dir = restore_dir_for(db_path);
            std::fs::create_dir_all(&dir)?;
            let snap_path = dir.join(format!("{name}.ferrous"));
            self.db.backend.copy_to(&snap_path)?;
            let bytes = std::fs::metadata(&snap_path)?.len();
            Ok(crate::RestorePointInfo {
                name: name.to_string(),
                created_at_ms,
                bytes,
            })
        } else {
            let bytes = self.database().to_bytes()?;
            let len = bytes.len() as u64;
            self.db
                .memory_restore_points
                .write()
                .unwrap()
                .insert(name.to_string(), (created_at_ms, bytes));
            Ok(crate::RestorePointInfo {
                name: name.to_string(),
                created_at_ms,
                bytes: len,
            })
        }
    }

    /// Restores the database state atomically to a previously created restore point.
    pub fn restore_to(&mut self, name: &str) -> Result<(), FerrousDBError> {
        if self.active_tx.is_some() {
            return Err(FerrousDBError::ParseError(
                "Cannot restore while a transaction is open; COMMIT or ROLLBACK first".to_string(),
            ));
        }
        crate::core::engine::safety::validate_safe_name("restore point", name)?;
        let bytes = if let Some(db_path) = self.path() {
            let snap_path = restore_dir_for(db_path).join(format!("{name}.ferrous"));
            if !snap_path.exists() {
                return Err(FerrousDBError::ParseError(format!(
                    "Restore point '{name}' not found"
                )));
            }
            self.db.backend.read_beside(&snap_path)?
        } else {
            self.db
                .memory_restore_points
                .read()
                .unwrap()
                .get(name)
                .map(|(_, b)| b.clone())
                .ok_or_else(|| {
                    FerrousDBError::ParseError(format!("Restore point '{name}' not found"))
                })?
        };
        self.db.backend.replace_from_bytes(&bytes)?;
        self.db.invalidate_catalog_cache();
        Ok(())
    }

    /// Lists all available restore points for this database, sorted by name.
    pub fn list_restore_points(&self) -> Result<Vec<crate::RestorePointInfo>, FerrousDBError> {
        let mut out = Vec::new();
        if let Some(db_path) = self.path() {
            let dir = restore_dir_for(db_path);
            if dir.is_dir() {
                for entry in std::fs::read_dir(&dir)? {
                    let entry = entry?;
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) == Some("ferrous") {
                        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                            if stem.starts_with("_step_") {
                                continue;
                            }
                            let meta = entry.metadata()?;
                            let created_at_ms = meta
                                .modified()
                                .ok()
                                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0);
                            out.push(crate::RestorePointInfo {
                                name: stem.to_string(),
                                created_at_ms,
                                bytes: meta.len(),
                            });
                        }
                    }
                }
            }
        } else {
            let guard = self.db.memory_restore_points.read().unwrap();
            for (name, (ts, data)) in guard.iter() {
                if name.starts_with("_step_") {
                    continue;
                }
                out.push(crate::RestorePointInfo {
                    name: name.clone(),
                    created_at_ms: *ts,
                    bytes: data.len() as u64,
                });
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Deletes a named restore point.
    pub fn drop_restore_point(&self, name: &str) -> Result<(), FerrousDBError> {
        crate::core::engine::safety::validate_safe_name("restore point", name)?;
        if let Some(db_path) = self.path() {
            let snap_path = restore_dir_for(db_path).join(format!("{name}.ferrous"));
            if !snap_path.exists() {
                return Err(FerrousDBError::ParseError(format!(
                    "Restore point '{name}' not found"
                )));
            }
            std::fs::remove_file(&snap_path)?;
        } else {
            let removed = self
                .db
                .memory_restore_points
                .write()
                .unwrap()
                .remove(name)
                .is_some();
            if !removed {
                return Err(FerrousDBError::ParseError(format!(
                    "Restore point '{name}' not found"
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn replace_database_bytes(&mut self, bytes: &[u8]) -> Result<(), FerrousDBError> {
        self.db.backend.replace_from_bytes(bytes)?;
        self.db.invalidate_catalog_cache();
        Ok(())
    }

    /// Opens a database file kept beside this one (a branch) to be read, with
    /// this database's key when it is encrypted.
    pub(crate) fn open_beside(&self, path: &Path) -> Result<Database, FerrousDBError> {
        let options = OpenOptions {
            read_only: true,
            ..OpenOptions::default()
        };
        Database::from_backend(self.db.backend.open_beside(path, options)?)
    }

    pub(crate) fn open_branch_file(
        &self,
        path: &Path,
        lock: crate::core::lock::DatabaseLock,
    ) -> Result<Database, FerrousDBError> {
        let options = OpenOptions {
            read_only: self.db.backend.is_read_only(),
            ..OpenOptions::default()
        };
        Database::from_backend_with_lock(self.db.backend.open_beside(path, options)?, lock)
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.db.backend.is_read_only()
    }

    // -----------------------------------------------------------------------
    // Branches & Diff (Phase 4)
    // -----------------------------------------------------------------------

    /// Creates a new database branch from the current live state.
    pub fn branch_create(&self, name: &str) -> Result<crate::BranchInfo, FerrousDBError> {
        crate::core::engine::branch::create_branch(self, name)
    }

    /// Opens an inactive, file-backed branch as an independent connection.
    /// Its commits stay on that branch and can be compared using
    /// [`Connection::branch_diff`] on the original database. It inherits this
    /// connection's execution limits and the database's key and read-only mode.
    /// Drop it before switching to or deleting the branch.
    pub fn branch_connection(&self, name: &str) -> Result<Self, FerrousDBError> {
        let db = crate::core::engine::branch::open_branch(self, name)?;
        Ok(db.connect_with_limits(self.limits.clone()))
    }

    pub(crate) fn branch_state(
        &self,
    ) -> Result<crate::core::engine::branch::LoadedBranch, FerrousDBError> {
        use crate::core::engine::branch::LoadedBranch;
        if let Some(active) = &self.active_tx {
            return LoadedBranch::read(&active.tx, &active.catalog);
        }
        let view = self.db.backend.begin_read()?;
        let catalog = self.db.load_catalog_shared(&view)?;
        LoadedBranch::read(&view, &catalog)
    }

    /// Lists all branches for this database, marking the active branch.
    pub fn branch_list(&self) -> Result<Vec<crate::BranchInfo>, FerrousDBError> {
        crate::core::engine::branch::list_branches(self)
    }

    /// Switches the live database file to `name`, saving outgoing changes to the
    /// previously active branch first.
    pub fn branch_switch(&mut self, name: &str) -> Result<crate::BranchInfo, FerrousDBError> {
        crate::core::engine::branch::switch_branch(self, name)
    }

    /// Deletes a non-active branch.
    pub fn branch_delete(&self, name: &str) -> Result<(), FerrousDBError> {
        crate::core::engine::branch::delete_branch(self, name)
    }

    /// Compares two branches (`from` -> `to`), returning schema SQL and row-level changes.
    pub fn branch_diff(&self, from: &str, to: &str) -> Result<crate::BranchDiff, FerrousDBError> {
        crate::core::engine::branch::diff_branches(self, from, to)
    }

    /// Merges `source` branch into the active branch using three-way conflict detection.
    pub fn branch_merge(
        &mut self,
        source: &str,
        strategy: crate::MergeStrategy,
        preview: bool,
    ) -> Result<crate::MergeReport, FerrousDBError> {
        crate::core::engine::merge::merge_branch(self, source, strategy, preview)
    }

    /// Makes the changes of a merge in the rows, as a single statement that
    /// the audit log has as `told`. The triggers in `quiet` do not fire for
    /// them: the branch has fired its own already, and what they did there is
    /// in the rows that it brings. All fire for the rows that then follow a
    /// foreign key, which the branch does not know of.
    pub(crate) fn merge_rows(
        &mut self,
        told: &str,
        rows: Vec<RowsToMerge>,
        quiet: &[String],
    ) -> Result<Output, FerrousDBError> {
        let _running = clock::start();
        self.audited(told, None, |conn| {
            let running = conn.start_to_run();
            let rows = running.ended(conn.with_atomic_write(|conn| {
                let mut done = PagedDone::with_cdc(conn.should_record_events());
                let active = conn.active_tx.as_mut().unwrap();
                active.stmt_rows_changed = 0;
                let (tx, catalog) = (&mut active.tx, &mut active.catalog);
                let merged = paged_merge_rows(tx, catalog, rows, &mut done)?;
                let followed = done.events.split_off(merged.events);
                conn.fire_triggers_but(quiet, done.events)?;
                conn.fire_triggers(followed)?;
                Ok(merged.rows)
            }))?;
            Ok(Output::Affected {
                rows,
                message: format!("{rows} row(s) merged"),
            })
        })
    }

    /// Imports tables, rows, indexes, views, and triggers from a SQLite 3 database file.
    pub fn import_sqlite_file(
        &mut self,
        path: &Path,
    ) -> Result<crate::SqliteImportReport, FerrousDBError> {
        crate::core::engine::sqlite_import::import_sqlite_file(self, path)
    }

    /// Imports tables, rows, indexes, views, and triggers from raw SQLite 3 database bytes.
    pub fn import_sqlite_bytes(
        &mut self,
        bytes: &[u8],
    ) -> Result<crate::SqliteImportReport, FerrousDBError> {
        crate::core::engine::sqlite_import::import_sqlite_bytes(self, bytes)
    }

    pub fn table_schema(&self, name: &str) -> Result<Option<TableSchema>, FerrousDBError> {
        if let Some(active) = &self.active_tx {
            return Ok(active.catalog.tables.get(name).map(TableMeta::to_schema));
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog(&view)?;
        Ok(cat.tables.get(name).map(TableMeta::to_schema))
    }

    pub fn table_row_count(&self, name: &str) -> Result<u64, FerrousDBError> {
        if let Some(active) = &self.active_tx {
            return active
                .catalog
                .tables
                .get(name)
                .map(|t| t.row_count)
                .ok_or_else(|| FerrousDBError::TableNotFound(name.to_string()));
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog(&view)?;
        cat.tables
            .get(name)
            .map(|t| t.row_count)
            .ok_or_else(|| FerrousDBError::TableNotFound(name.to_string()))
    }

    pub fn scan_table_window(
        &self,
        name: &str,
        offset: u64,
        limit: usize,
    ) -> Result<Vec<Row>, FerrousDBError> {
        if let Some(active) = &self.active_tx {
            let table = active
                .catalog
                .tables
                .get(name)
                .ok_or_else(|| FerrousDBError::TableNotFound(name.to_string()))?;
            return table_scan_window(&active.tx, table, offset, limit);
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog(&view)?;
        let table = cat
            .tables
            .get(name)
            .ok_or_else(|| FerrousDBError::TableNotFound(name.to_string()))?;
        table_scan_window(&view, table, offset, limit)
    }

    pub fn row_by_id(&self, name: &str, id: i64) -> Result<Option<Row>, FerrousDBError> {
        if let Some(active) = &self.active_tx {
            let table = active
                .catalog
                .tables
                .get(name)
                .ok_or_else(|| FerrousDBError::TableNotFound(name.to_string()))?;
            return table_get_row(&active.tx, table, id);
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog(&view)?;
        let table = cat
            .tables
            .get(name)
            .ok_or_else(|| FerrousDBError::TableNotFound(name.to_string()))?;
        table_get_row(&view, table, id)
    }

    pub fn view_columns(&self, name: &str) -> Result<Vec<ColumnSchema>, FerrousDBError> {
        self.with_read_context(|reader, cat| {
            let temp = materialize_schema_only(cat);
            let _ = reader;
            temp.view_columns(name)
        })
    }

    pub fn sources_of_view(&self, name: &str) -> Result<Vec<String>, FerrousDBError> {
        self.with_read_context(|_reader, cat| {
            let temp = materialize_schema_only(cat);
            Ok(temp.sources_of_view(name))
        })
    }

    pub fn checkpoint(&self, mode: CheckpointMode) -> Result<CheckpointStats, FerrousDBError> {
        if self.active_tx.is_some() {
            return Err(FerrousDBError::ParseError(
                "Cannot checkpoint while this connection has an open transaction".into(),
            ));
        }
        self.db.backend.checkpoint(mode)
    }

    pub fn save_copy(&self, dest: impl AsRef<Path>) -> Result<(), FerrousDBError> {
        if self.active_tx.is_some() {
            return Err(FerrousDBError::ParseError(
                "A copy cannot be made while a transaction is open".to_string(),
            ));
        }
        self.database().save_copy(dest)
    }

    /// Batch atomic row edits by `RowId` (used by GUI).
    pub fn edit_rows(&mut self, edits: &[(&str, &RowEdits)]) -> Result<(), EditError> {
        let _running = clock::start();
        let running = self.start_to_run();
        // Run inside atomic write; capture EditError cleanly.
        let mut captured: Option<EditError> = None;
        let res = self.with_atomic_write(|conn| {
            let mut done = PagedDone::with_cdc(conn.should_record_events());
            let edit_res = {
                let active = conn.active_tx.as_mut().unwrap();
                paged_edit_rows(&mut active.tx, &mut active.catalog, edits, &mut done)
            };
            if let Err(edit_err) = edit_res {
                let msg = edit_err.error.to_string();
                captured = Some(edit_err);
                return Err(FerrousDBError::ParseError(msg));
            }
            conn.fire_triggers(done.events)?;
            Ok(())
        });
        if let Err(error) = running.ended(Ok(())) {
            return Err(EditError {
                table: None,
                row: None,
                error,
            });
        }
        match (res, captured) {
            (Ok(()), _) => Ok(()),
            (Err(_), Some(edit_err)) => Err(edit_err),
            (Err(error), None) => Err(EditError {
                table: None,
                row: None,
                error,
            }),
        }
    }

    /// Physical verification of all pages, B+Trees, overflow chains, and freelist.
    ///
    /// Inside a transaction it is the database as the transaction has it,
    /// with the tables and indexes it made or dropped since it began.
    pub fn check_physical_integrity(&self) -> Result<PhysicalIntegrityReport, FerrousDBError> {
        if let Some(active) = &self.active_tx {
            return check_physical_of(&active.tx, &active.catalog);
        }
        let view = self.db.backend.begin_read()?;
        check_physical(&view)
    }

    /// Returns persisted statistics for `table` if `ANALYZE` has been run.
    pub fn table_stats(
        &self,
        table: &str,
    ) -> Result<Option<crate::core::stats::TableStats>, FerrousDBError> {
        if let Some(active) = &self.active_tx {
            return Ok(active.catalog.stats.get(table).cloned());
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog(&view)?;
        Ok(cat.stats.get(table).cloned())
    }

    /// Returns the cost-based [`crate::core::planner::PhysicalPlan`] selected for `sql`.
    pub fn plan_select(
        &self,
        sql: &str,
    ) -> Result<crate::core::planner::PhysicalPlan, FerrousDBError> {
        let cmd = parse_sql_with(sql, &[])?;
        let SQLCommand::SelectFrom(select) = cmd else {
            return Err(FerrousDBError::ParseError(
                "plan_select expects a SELECT statement".to_string(),
            ));
        };
        if let Some(active) = &self.active_tx {
            return crate::core::planner::CostBasedPlanner::plan_select(&active.catalog, &select);
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog(&view)?;
        crate::core::planner::CostBasedPlanner::plan_select(&cat, &select)
    }

    fn exec_analyze(&mut self, table: Option<String>) -> Result<Output, FerrousDBError> {
        let analyzed = self.with_atomic_write(|conn| {
            let active = conn.active_tx.as_mut().unwrap();
            let targets: Vec<String> = match table {
                Some(name) => {
                    if !active.catalog.tables.contains_key(&name) {
                        return Err(FerrousDBError::TableNotFound(name));
                    }
                    vec![name]
                }
                None => {
                    let mut names: Vec<String> = active.catalog.tables.keys().cloned().collect();
                    names.sort_unstable();
                    names
                }
            };
            for tname in &targets {
                let meta = &active.catalog.tables[tname];
                let oid = active
                    .catalog
                    .stats
                    .get(tname)
                    .map(|s| s.object_id)
                    .unwrap_or_else(|| active.tx.next_object_id());
                let st = crate::core::stats::collect_table_stats(&active.tx, meta, oid)?;
                active.catalog.stats.insert(tname.clone(), st);
            }
            Ok(targets)
        })?;
        let msg = if analyzed.len() == 1 {
            format!("Analyzed table '{}'", analyzed[0])
        } else {
            format!("Analyzed {} table(s)", analyzed.len())
        };
        Ok(Output::Done(msg))
    }

    /// Queries a persisted full-text inverted index (`CREATE FULLTEXT INDEX`)
    /// and returns the top-`limit` `(row_id, bm25_score)` pairs sorted by
    /// descending Okapi BM25 relevance.
    pub fn fts_search(
        &self,
        index_name: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(RowId, f64)>, FerrousDBError> {
        let running = self.start_to_run();
        running.ended(self.fts_search_running(index_name, query, limit))
    }

    fn fts_search_running(
        &self,
        index_name: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(RowId, f64)>, FerrousDBError> {
        if let Some(active) = &self.active_tx {
            let fts = active
                .catalog
                .fts_indexes
                .get(index_name)
                .ok_or_else(|| FerrousDBError::IndexNotFound(index_name.to_string()))?;
            let table = active
                .catalog
                .tables
                .get(&fts.table)
                .ok_or_else(|| FerrousDBError::TableNotFound(fts.table.clone()))?;
            let col_idx = table
                .schema
                .iter()
                .position(|c| c.name == fts.column)
                .ok_or_else(|| FerrousDBError::ColumnNotFound(fts.column.clone()))?;
            return crate::core::fts::search_fts_index(
                &active.tx, fts, table, col_idx, query, limit,
            );
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog(&view)?;
        let fts = cat
            .fts_indexes
            .get(index_name)
            .ok_or_else(|| FerrousDBError::IndexNotFound(index_name.to_string()))?;
        let table = cat
            .tables
            .get(&fts.table)
            .ok_or_else(|| FerrousDBError::TableNotFound(fts.table.clone()))?;
        let col_idx = table
            .schema
            .iter()
            .position(|c| c.name == fts.column)
            .ok_or_else(|| FerrousDBError::ColumnNotFound(fts.column.clone()))?;
        crate::core::fts::search_fts_index(&view, fts, table, col_idx, query, limit)
    }

    /// Queries a persisted HNSW vector index (`CREATE VECTOR INDEX`) and
    /// returns the top-`k` `(row_id, distance)` approximate nearest neighbors
    /// sorted by ascending distance.
    pub fn vector_search(
        &self,
        index_name: &str,
        query: &[f32],
        k: usize,
    ) -> Result<Vec<(RowId, f64)>, FerrousDBError> {
        let running = self.start_to_run();
        running.ended(self.vector_search_running(index_name, query, k))
    }

    fn vector_search_running(
        &self,
        index_name: &str,
        query: &[f32],
        k: usize,
    ) -> Result<Vec<(RowId, f64)>, FerrousDBError> {
        let ef = (k.saturating_mul(4)).max(64);
        if let Some(active) = &self.active_tx {
            let vidx = active
                .catalog
                .vector_indexes
                .get(index_name)
                .ok_or_else(|| FerrousDBError::IndexNotFound(index_name.to_string()))?;
            return crate::core::vector::hnsw_search_paged(
                &active.tx,
                vidx.root_page,
                query,
                k,
                ef,
            );
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog(&view)?;
        let vidx = cat
            .vector_indexes
            .get(index_name)
            .ok_or_else(|| FerrousDBError::IndexNotFound(index_name.to_string()))?;
        crate::core::vector::hnsw_search_paged(&view, vidx.root_page, query, k, ef)
    }

    /// Hybrid full-text (BM25) + vector (HNSW) search combined with Reciprocal
    /// Rank Fusion (RRF): `score = sum(1.0 / (rrf_k + rank))` (default `rrf_k = 60.0`).
    ///
    /// Queries both persisted indexes directly and returns the top-`limit`
    /// `(row_id, rrf_score)` pairs sorted by descending RRF score.
    pub fn hybrid_search(
        &self,
        fts_index: &str,
        vector_index: &str,
        text_query: &str,
        vector_query: &[f32],
        limit: usize,
        rrf_k: f64,
    ) -> Result<Vec<(RowId, f64)>, FerrousDBError> {
        let running = self.start_to_run();
        running.ended(self.hybrid_search_running(
            fts_index,
            vector_index,
            text_query,
            vector_query,
            limit,
            rrf_k,
        ))
    }

    fn hybrid_search_running(
        &self,
        fts_index: &str,
        vector_index: &str,
        text_query: &str,
        vector_query: &[f32],
        limit: usize,
        rrf_k: f64,
    ) -> Result<Vec<(RowId, f64)>, FerrousDBError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let k_const = if rrf_k > 0.0 && rrf_k.is_finite() {
            rrf_k
        } else {
            60.0
        };
        let candidate_k = (limit.saturating_mul(4)).max(20);
        let fts_hits = self.fts_search(fts_index, text_query, candidate_k)?;
        let vec_hits = self.vector_search(vector_index, vector_query, candidate_k)?;

        let mut scores: HashMap<RowId, f64> = HashMap::new();
        for (idx, (row_id, _)) in fts_hits.iter().enumerate() {
            let rank = (idx + 1) as f64;
            *scores.entry(*row_id).or_insert(0.0) += 1.0 / (k_const + rank);
        }
        for (idx, (row_id, _)) in vec_hits.iter().enumerate() {
            let rank = (idx + 1) as f64;
            *scores.entry(*row_id).or_insert(0.0) += 1.0 / (k_const + rank);
        }

        let mut ranked: Vec<(RowId, f64)> = scores.into_iter().collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(limit);
        Ok(ranked)
    }

    /// Full physical + logical integrity check across the database.
    pub fn check_integrity(&self) -> Result<Integrity, FerrousDBError> {
        let _ = self.check_physical_integrity()?;
        if let Some(active) = &self.active_tx {
            let temp = materialize_full_for_integrity(&active.tx, &active.catalog)?;
            return Ok(temp.check_integrity());
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog(&view)?;
        let temp = materialize_full_for_integrity(&view, &cat)?;
        Ok(temp.check_integrity())
    }

    // -----------------------------------------------------------------------
    // Command Dispatch
    // -----------------------------------------------------------------------

    pub(crate) fn run_command(&mut self, command: SQLCommand) -> Result<Output, FerrousDBError> {
        let _running = clock::start();
        let running = self.start_to_run();
        let done = self.dispatch(command);
        running.ended(done)
    }

    fn dispatch(&mut self, command: SQLCommand) -> Result<Output, FerrousDBError> {
        if self.firing_triggers.is_empty() {
            self.limits.check_command(&command)?;
            if let Some(active) = self.active_tx.as_mut() {
                active.stmt_rows_changed = 0;
            }
        }
        // Once transaction control has changed the session, a final deadline
        // check must not report that the change failed.
        let transaction_done = |message| {
            stop::keep();
            Ok(Output::Done(message))
        };
        match command {
            SQLCommand::SelectFrom(select) => self.run_select(&select).map(Output::Rows),
            SQLCommand::ExtendedQuery(sql) => self.run_extended_query(&sql).map(Output::Rows),
            SQLCommand::ExplainQueryPlan(select) => self.run_explain(&select).map(Output::Rows),
            SQLCommand::PragmaForeignKeys { set: true } => {
                Ok(Output::Done("Foreign keys are always enforced".to_string()))
            }
            SQLCommand::PragmaForeignKeys { set: false } => Ok(Output::Rows(ResultSet {
                columns: vec!["foreign_keys".to_string()],
                rows: vec![vec![Some(DataType::Integer(1))]],
            })),
            SQLCommand::Begin => {
                self.begin()?;
                transaction_done("Transaction started".to_string())
            }
            SQLCommand::BeginConcurrent => {
                self.begin_concurrent()?;
                transaction_done("Concurrent transaction started".to_string())
            }
            SQLCommand::Commit => {
                self.commit()?;
                transaction_done("Transaction committed".to_string())
            }
            SQLCommand::Rollback => {
                self.rollback()?;
                transaction_done("Transaction rolled back".to_string())
            }
            SQLCommand::Savepoint { name } => {
                let msg = format!("Savepoint '{name}' created");
                self.savepoint(name)?;
                transaction_done(msg)
            }
            SQLCommand::RollbackTo { name } => {
                self.rollback_to(&name)?;
                transaction_done(format!("Rolled back to savepoint '{name}'"))
            }
            SQLCommand::Release { name } => {
                self.release(&name)?;
                transaction_done(format!("Savepoint '{name}' released"))
            }
            SQLCommand::Analyze { table } => self.exec_analyze(table),
            SQLCommand::CreateFullTextIndex {
                name,
                table,
                column,
                if_not_exists,
            } => self.exec_create_fulltext_index(name, table, column, if_not_exists),
            SQLCommand::CreateVectorIndex {
                name,
                table,
                column,
                metric,
                if_not_exists,
            } => self.exec_create_vector_index(name, table, column, metric, if_not_exists),
            SQLCommand::CreateTable {
                name,
                columns,
                constraints,
                if_not_exists,
                temporary,
            } => {
                let is_new = !temporary || self.table_schema(&name)?.is_none();
                let res =
                    self.exec_create_table(name.clone(), columns, constraints, if_not_exists)?;
                if temporary && is_new {
                    self.temp_tables.push(name);
                }
                Ok(res)
            }
            SQLCommand::CreateTableAs {
                name,
                if_not_exists,
                temporary,
                query_sql,
            } => {
                let is_new = !temporary || self.table_schema(&name)?.is_none();
                let res = self.exec_create_table_as(name.clone(), if_not_exists, &query_sql)?;
                if temporary && is_new {
                    self.temp_tables.push(name);
                }
                Ok(res)
            }
            SQLCommand::UpdateFrom {
                table,
                alias,
                assignments,
                from_sql,
                condition,
                returning,
            } => self.exec_update_from(table, alias, assignments, from_sql, condition, returning),
            SQLCommand::DropTable { name, if_exists } => self.exec_drop_table(name, if_exists),
            SQLCommand::AlterTable { table, changes } => self.exec_alter_table(table, changes),
            SQLCommand::CreateIndex {
                name,
                table,
                keys,
                condition,
                index_type,
                if_not_exists,
            } => self.exec_create_index(
                name,
                table,
                keys,
                condition,
                index_type,
                if_not_exists,
                false,
            ),
            SQLCommand::CreateUniqueIndex {
                name,
                table,
                keys,
                condition,
                index_type,
                if_not_exists,
            } => self.exec_create_index(
                name,
                table,
                keys,
                condition,
                index_type,
                if_not_exists,
                true,
            ),
            SQLCommand::Vacuum => {
                self.vacuum()?;
                Ok(Output::Done("Database vacuumed".to_string()))
            }
            SQLCommand::Pragma { name, arg } => self.exec_pragma(&name, arg.as_deref()),
            SQLCommand::InsertUpsert {
                table,
                columns,
                rows,
                conflict,
                returning,
            } => self.exec_insert_upsert(&table, columns, rows, conflict, returning),
            SQLCommand::UpdateReturning {
                table,
                assignments,
                condition,
                returning,
            } => self.exec_update_returning(&table, assignments, condition, returning),
            SQLCommand::DeleteReturning {
                table,
                condition,
                returning,
            } => self.exec_delete_returning(&table, condition, returning),
            SQLCommand::DropIndex { name, if_exists } => self.exec_drop_index(name, if_exists),
            SQLCommand::CreateView {
                name,
                columns,
                query,
                if_not_exists,
            } => self.exec_create_view(name, columns, query, if_not_exists),
            SQLCommand::DropView { name, if_exists } => self.exec_drop_view(name, if_exists),
            SQLCommand::CreateTrigger {
                trigger,
                if_not_exists,
            } => self.exec_create_trigger(trigger, if_not_exists),
            SQLCommand::DropTrigger { name, if_exists } => self.exec_drop_trigger(name, if_exists),
            SQLCommand::InsertInto {
                table,
                columns,
                rows,
            } => self.exec_insert_values(&table, columns.as_deref(), rows),
            SQLCommand::InsertSelect {
                table,
                columns,
                query,
            } => self.exec_insert_select(&table, columns, &query),
            SQLCommand::Update {
                table,
                assignments,
                condition,
            } => self.exec_update(&table, assignments, condition),
            SQLCommand::DeleteFrom { table, condition } => self.exec_delete(&table, condition),
        }
    }

    pub(crate) fn run_query_command(
        &self,
        command: SQLCommand,
    ) -> Result<ResultSet, FerrousDBError> {
        self.run_query_command_ref(&command)
    }

    pub(crate) fn run_query_command_ref(
        &self,
        command: &SQLCommand,
    ) -> Result<ResultSet, FerrousDBError> {
        let _running = clock::start();
        self.limits.check_command(command)?;
        let running = self.start_to_run();
        running.ended(match command {
            SQLCommand::SelectFrom(select) => self.run_select(select),
            SQLCommand::ExtendedQuery(sql) => self.run_extended_query(sql),
            SQLCommand::ExplainQueryPlan(select) => self.run_explain(select),
            _ => Err(FerrousDBError::ParseError(
                "Only SELECT queries are allowed in query()".to_string(),
            )),
        })
    }

    /// Zero-reparse fast path for prepared point lookups
    /// (`SELECT <cols|*> FROM t WHERE indexed_col = ?`). Returns `Ok(None)` when
    /// any schema/type/index condition requires falling back to the full engine.
    pub(crate) fn try_fast_point_select(
        &self,
        spec: &crate::core::prepared::FastPointSpec,
        values: &[Option<DataType>],
    ) -> Result<Option<ResultSet>, FerrousDBError> {
        if !self.limits.allow_read {
            return Err(FerrousDBError::LimitExceeded(
                "read queries are disallowed by connection limits".to_string(),
            ));
        }
        let running = self.start_to_run();
        running.ended((|| {
            if let Some(active) = &self.active_tx {
                return exec_fast_point_select(&active.tx, &active.catalog, spec, values);
            }
            let view = self.db.backend.begin_read()?;
            let cat = self.db.load_catalog_shared(&view)?;
            exec_fast_point_select(&view, &cat, spec, values)
        })())
    }

    // -----------------------------------------------------------------------
    // Read Context & Fast-Path Paged Queries
    // -----------------------------------------------------------------------

    fn with_read_context<T>(
        &self,
        f: impl FnOnce(&dyn PageReader, &CatalogState) -> Result<T, FerrousDBError>,
    ) -> Result<T, FerrousDBError> {
        if let Some(active) = &self.active_tx {
            return f(&active.tx, &active.catalog);
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog_shared(&view)?;
        f(&view, &cat)
    }

    fn run_select(&self, select: &Select) -> Result<ResultSet, FerrousDBError> {
        if let Some(active) = &self.active_tx {
            return execute_select_paged(&active.tx, &active.catalog, select);
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog_shared(&view)?;
        execute_select_paged(&view, &cat, select)
    }

    /// Runs `select`, which is of a statement that is read once, outside of a
    /// transaction: as `kept` says that it was run before, by `fast_point`, or
    /// as any other, for which `running` has its texts read once.
    pub(crate) fn run_kept_select(
        &self,
        select: &Select,
        kept: &Remembered,
        fast_point: Option<&crate::core::prepared::FastPointSpec>,
        values: Vec<Option<DataType>>,
        running: impl FnOnce(Vec<Option<DataType>>) -> known::Running,
    ) -> Result<ResultSet, FerrousDBError> {
        let _clock = clock::start();
        self.limits.check_read()?;
        let started = self.start_to_run();
        started.ended((|| {
            let view = self.db.backend.begin_read()?;
            let cat = self.db.load_catalog_shared(&view)?;
            let mut others = PagesAtHand::default();
            let mut pages = self.pages.try_lock();
            let pages = pages.as_deref_mut().unwrap_or(&mut others);
            let (values, is_due) = match kept.run(&view, &cat, select, values, pages)? {
                Ran::Rows(rows) => return Ok(rows),
                Ran::Not { values, is_due } => (values, is_due),
            };
            if let Some(spec) = fast_point.filter(|_| !is_due) {
                if let Some(rows) = exec_fast_point_select(&view, &cat, spec, &values)? {
                    return Ok(rows);
                }
            }
            let _texts = running(values);
            if is_due {
                if let Some(rows) = paged_join::find_out(&view, &cat, select, pages)? {
                    return Ok(rows);
                }
            }
            execute_select_paged(&view, &cat, select)
        })())
    }

    fn run_explain(&self, select: &Select) -> Result<ResultSet, FerrousDBError> {
        if let Some(active) = &self.active_tx {
            return execute_explain_paged(&active.tx, &active.catalog, select);
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog_shared(&view)?;
        execute_explain_paged(&view, &cat, select)
    }

    // -----------------------------------------------------------------------
    // Direct Paged DML
    // -----------------------------------------------------------------------

    /// A prepared row that already has exactly the table's layout can be
    /// moved into the write transaction without reconstructing INSERT syntax.
    pub(crate) fn try_insert_bound(
        &mut self,
        command: &Arc<SQLCommand>,
        name: &str,
        columns: Option<&[String]>,
        values: &mut Vec<Option<DataType>>,
    ) -> Result<Option<Output>, FerrousDBError> {
        if self.active_tx.is_none()
            || self.should_record_events()
            || !self.firing_triggers.is_empty()
        {
            return Ok(None);
        }
        self.limits.check_command(command)?;
        let active = self.active_tx.as_mut().unwrap();
        active.stmt_rows_changed = 0;
        // Most rows only need their cells written, which cannot fail.
        let insert = active
            .bound_inserts
            .of(command, &active.catalog, name, columns);
        if let Some(insert) = insert {
            if insert.add(&mut active.tx, &mut active.catalog, values) {
                return Ok(Some(Output::Affected {
                    rows: 1,
                    message: insert.message(|table| insert_message(table, 1)),
                }));
            }
        }
        if !paged_dml::accepts_bound_row(&active.catalog, name, columns, values) {
            return Ok(None);
        }
        self.with_atomic_rows(|conn| {
            let active = conn.active_tx.as_mut().unwrap();
            paged_dml::insert_bound_row(
                &mut active.tx,
                &mut active.catalog,
                name,
                std::mem::take(values),
            )
        })?;
        Ok(Some(Output::Affected {
            rows: 1,
            message: insert_message(name, 1),
        }))
    }

    /// Runs an `INSERT ... VALUES` whose rows a prepared statement filled
    /// in, as [`Connection::run_command`] runs `command`, which is the
    /// statement with marks in the place of its values.
    pub(crate) fn run_insert_values(
        &mut self,
        command: &SQLCommand,
        table_name: &str,
        columns: Option<&[String]>,
        rows: Vec<Vec<Inserted>>,
    ) -> Result<Output, FerrousDBError> {
        let _running = clock::start();
        if self.firing_triggers.is_empty() {
            self.limits.check_command(command)?;
            if let Some(active) = self.active_tx.as_mut() {
                active.stmt_rows_changed = 0;
            }
        }
        self.exec_insert_values(table_name, columns, rows)
    }

    fn exec_insert_values(
        &mut self,
        table_name: &str,
        columns: Option<&[String]>,
        rows: Vec<Vec<Inserted>>,
    ) -> Result<Output, FerrousDBError> {
        let count = self.with_atomic_rows(|conn| {
            let mut done = PagedDone::with_cdc(conn.should_record_events());
            // The rows are checked as soon as they are added.
            done.keep_fresh = true;
            let inserted = {
                let active = conn.active_tx.as_mut().unwrap();
                let tmeta = active
                    .catalog
                    .tables
                    .get(table_name)
                    .ok_or_else(|| table_or_view_err(&active.catalog, table_name))?;
                let empty_table = Arc::clone(tmeta.shell());
                let defaults = tmeta.defaults()?;
                let target_cols = resolve_insert_columns(&empty_table, columns)?;
                let data = fit_insert_rows(
                    &empty_table,
                    &defaults,
                    &target_cols,
                    rows.into_iter().map(IntoIterator::into_iter),
                )?;
                let n = data.len();
                paged_add_rows(
                    &mut active.tx,
                    &mut active.catalog,
                    table_name,
                    data,
                    &mut done,
                )?;
                paged_check_constraints(&active.tx, &active.catalog, &done)?;
                n
            };
            conn.fire_triggers(done.events)?;
            Ok(inserted)
        })?;
        Ok(Output::Affected {
            rows: count,
            message: insert_message(table_name, count),
        })
    }

    fn exec_insert_select(
        &mut self,
        table_name: &str,
        columns: Option<Vec<String>>,
        query: &SourceQuery,
    ) -> Result<Output, FerrousDBError> {
        let count = self.with_atomic_write(|conn| {
            // Read source rows first (before mutating target — handles self-insert cleanly!).
            let result_set = match query {
                SourceQuery::Select(select) => {
                    let active = conn.active_tx.as_ref().unwrap();
                    execute_select_paged(&active.tx, &active.catalog, select)?
                }
                // It reads the tables as the open transaction has them.
                SourceQuery::Extended(sql) => conn.run_extended_query(sql)?,
            };
            let mut done = PagedDone::with_cdc(conn.should_record_events());
            let inserted = {
                let active = conn.active_tx.as_mut().unwrap();
                let tmeta = active
                    .catalog
                    .tables
                    .get(table_name)
                    .ok_or_else(|| table_or_view_err(&active.catalog, table_name))?;
                let empty_table = Arc::clone(tmeta.shell());
                let defaults = tmeta.defaults()?;
                let target_cols = resolve_insert_columns(&empty_table, columns.as_deref())?;
                let data = fit_insert_rows(
                    &empty_table,
                    &defaults,
                    &target_cols,
                    result_set
                        .rows
                        .into_iter()
                        .map(|r| r.into_iter().map(Inserted::Value)),
                )?;
                let n = data.len();
                paged_add_rows(
                    &mut active.tx,
                    &mut active.catalog,
                    table_name,
                    data,
                    &mut done,
                )?;
                paged_check_constraints(&active.tx, &active.catalog, &done)?;
                n
            };
            conn.fire_triggers(done.events)?;
            Ok(inserted)
        })?;
        Ok(Output::Affected {
            rows: count,
            message: insert_message(table_name, count),
        })
    }

    fn exec_update(
        &mut self,
        table_name: &str,
        assignments: HashMap<String, Assignment>,
        condition: Option<String>,
    ) -> Result<Output, FerrousDBError> {
        let count = self.with_atomic_write(|conn| {
            let mut done = PagedDone::with_cdc(conn.should_record_events());
            done.keep_fresh = true;
            let updated = {
                let active = conn.active_tx.as_mut().unwrap();
                let tmeta = active
                    .catalog
                    .tables
                    .get(table_name)
                    .ok_or_else(|| table_or_view_err(&active.catalog, table_name))?;
                let empty_table = Arc::clone(tmeta.shell());
                let defaults = tmeta.defaults()?;
                let generated = tmeta.generated()?;

                // Validate assignments & bind expressions up front (even if 0 rows match!).
                enum BoundAssign {
                    Value(usize, Option<DataType>),
                    Default(usize),
                    Expr(usize, Scalar),
                }
                let mut bound = Vec::with_capacity(assignments.len());
                let mut set_cols = Vec::with_capacity(assignments.len());
                let mut has_dynamic = false;
                for (col_name, assign) in assignments {
                    let col_idx = query::check_column(&empty_table, &col_name)?;
                    crate::core::generated::refuse_value(&empty_table.schema[col_idx])?;
                    set_cols.push(col_idx);
                    match assign {
                        Assignment::Value(val) => {
                            let val = val
                                .map(|v| fitted_at(&empty_table, col_idx, v))
                                .transpose()?;
                            bound.push(BoundAssign::Value(col_idx, val));
                        }
                        Assignment::Default => {
                            has_dynamic = true;
                            bound.push(BoundAssign::Default(col_idx));
                        }
                        Assignment::Expr(text) => {
                            let mut scalar = Scalar::read(&text)?;
                            let kind = scalar.bind(empty_table.as_ref())?;
                            check_fits(&empty_table, col_idx, kind)?;
                            if scalar.is_constant() {
                                let val = scalar
                                    .constant()?
                                    .map(|v| fitted_at(&empty_table, col_idx, v))
                                    .transpose()?;
                                bound.push(BoundAssign::Value(col_idx, val));
                            } else {
                                has_dynamic = true;
                                bound.push(BoundAssign::Expr(col_idx, scalar));
                            }
                        }
                    }
                }
                set_cols.sort_unstable();

                let matched_rows = paged_matching_rows(
                    &active.tx,
                    &active.catalog,
                    table_name,
                    condition.as_deref(),
                )?;
                if matched_rows.is_empty() {
                    return Ok(0usize);
                }

                let count = matched_rows.len();
                let new_vals = if !has_dynamic && generated.following(&set_cols, &[]).is_empty() {
                    let vals: RowValues = bound
                        .into_iter()
                        .map(|b| match b {
                            BoundAssign::Value(c, v) => (c, v),
                            _ => unreachable!(),
                        })
                        .collect();
                    PagedNewValues::Same(vals)
                } else {
                    let dependent = generated.following(&set_cols, &[]);
                    let mut each = Vec::with_capacity(matched_rows.len());
                    for row in &matched_rows {
                        let mut vals: RowValues = Vec::with_capacity(bound.len() + dependent.len());
                        for b in &bound {
                            let (c, v) = match b {
                                BoundAssign::Value(c, v) => (*c, v.clone()),
                                BoundAssign::Default(c) => (*c, defaults.value(*c)?),
                                BoundAssign::Expr(c, scalar) => {
                                    let ev = scalar
                                        .eval(row)?
                                        .map(|cow| fitted_at(&empty_table, *c, cow.into_owned()))
                                        .transpose()?;
                                    (*c, ev)
                                }
                            };
                            vals.push((c, v));
                        }
                        if !dependent.is_empty() {
                            let mut merged = row.values.clone();
                            merged.resize(empty_table.schema.len(), None);
                            for (c, v) in &vals {
                                merged[*c].clone_from(v);
                            }
                            let mut temp = Row {
                                id: row.id,
                                values: merged,
                            };
                            for one in &dependent {
                                let v = one.value(&temp)?;
                                temp.values[one.position()].clone_from(&v);
                                vals.push((one.position(), v));
                            }
                        }
                        each.push(vals);
                    }
                    PagedNewValues::Each(each)
                };

                let moved = paged_write_rows(
                    &mut active.tx,
                    &mut active.catalog,
                    table_name,
                    RowsToChange::Read(matched_rows),
                    &new_vals,
                    &set_cols,
                    &mut done,
                )?;
                paged_follow_fks(&mut active.tx, &mut active.catalog, moved, &mut done)?;
                paged_check_constraints(&active.tx, &active.catalog, &done)?;
                count
            };
            conn.fire_triggers(done.events)?;
            Ok(updated)
        })?;
        Ok(Output::Affected {
            rows: count,
            message: [
                &count.to_string(),
                " row(s) updated in table '",
                table_name,
                "'",
            ]
            .concat(),
        })
    }

    fn exec_delete(
        &mut self,
        table_name: &str,
        condition: Option<String>,
    ) -> Result<Output, FerrousDBError> {
        let count = self.with_atomic_write(|conn| {
            let mut done = PagedDone::with_cdc(conn.should_record_events());
            let deleted = {
                let active = conn.active_tx.as_mut().unwrap();
                if !active.catalog.tables.contains_key(table_name) {
                    return Err(table_or_view_err(&active.catalog, table_name));
                }
                let matched = paged_matching_rows(
                    &active.tx,
                    &active.catalog,
                    table_name,
                    condition.as_deref(),
                )?;
                let count = matched.len();
                let moved = paged_delete_rows(
                    &mut active.tx,
                    &mut active.catalog,
                    table_name,
                    RowsToChange::Read(matched),
                    &mut done,
                )?;
                paged_follow_fks(&mut active.tx, &mut active.catalog, moved, &mut done)?;
                paged_check_constraints(&active.tx, &active.catalog, &done)?;
                count
            };
            conn.fire_triggers(done.events)?;
            Ok(deleted)
        })?;
        Ok(Output::Affected {
            rows: count,
            message: [
                &count.to_string(),
                " row(s) deleted from table '",
                table_name,
                "'",
            ]
            .concat(),
        })
    }

    // -----------------------------------------------------------------------
    // Trigger Execution
    // -----------------------------------------------------------------------

    fn fire_triggers(&mut self, events: Vec<Event>) -> Result<(), FerrousDBError> {
        self.fire_triggers_but(&[], events)
    }

    /// Fires the triggers of what happened, but for those of these names.
    fn fire_triggers_but(
        &mut self,
        quiet: &[String],
        events: Vec<Event>,
    ) -> Result<(), FerrousDBError> {
        if let Some(active) = self.active_tx.as_mut() {
            active.stmt_rows_changed = active.stmt_rows_changed.saturating_add(events.len());
            if let Some(cap) = self.limits.max_rows_affected {
                if active.stmt_rows_changed > cap {
                    return Err(FerrousDBError::LimitExceeded(format!(
                        "statement would modify {} row(s), exceeding max_rows_affected limit of {cap}",
                        active.stmt_rows_changed
                    )));
                }
            }
            if self.db.cdc.has_subscribers() || self.capture_events {
                for ev in &events {
                    let lsn = self.db.cdc.next_lsn();
                    if let Some(cdc_ev) = ev.to_cdc_event(lsn) {
                        active.pending_cdc.push(cdc_ev);
                    }
                }
            }
        }
        for event in events {
            stop::tick()?;
            let matching_triggers: Vec<Trigger> = {
                let active = self.active_tx.as_ref().unwrap();
                let Some(tmeta) = active.catalog.tables.get(event.table()) else {
                    continue;
                };
                let empty_table = Arc::clone(tmeta.shell());
                let mut trigs: Vec<Trigger> = active
                    .catalog
                    .triggers
                    .values()
                    .map(|tm| &tm.trigger)
                    .filter(|t| {
                        t.table == event.table()
                            && !self.firing_triggers.contains(&t.name)
                            && !quiet.contains(&t.name)
                            && event.fires(t, &empty_table)
                    })
                    .cloned()
                    .collect();
                trigs.sort_by(|a, b| a.name.cmp(&b.name));
                trigs
            };

            for trigger in matching_triggers {
                if self.firing_triggers.len() >= MAX_TRIGGER_DEPTH {
                    return Err(FerrousDBError::ParseError(format!(
                        "Triggers ran more than {MAX_TRIGGER_DEPTH} levels deep"
                    )));
                }
                let empty_table = {
                    let active = self.active_tx.as_ref().unwrap();
                    let Some(tmeta) = active.catalog.tables.get(&trigger.table) else {
                        continue;
                    };
                    tmeta.empty_table()
                };

                // Evaluate optional WHEN condition.
                if let Some(when_sql) = &trigger.condition {
                    let value = |is_new: bool, col: &str| event.value(&empty_table, is_new, col);
                    let cond = read_condition(when_sql, &value)
                        .map_err(|e| in_trigger(&trigger.name, e))?;
                    let nothing = Row {
                        id: 0,
                        values: Vec::new(),
                    };
                    if !cond
                        .matches(&nothing)
                        .map_err(|e| in_trigger(&trigger.name, e))?
                    {
                        continue;
                    }
                }

                self.firing_triggers.push(trigger.name.clone());
                let body_result = (|| -> Result<(), FerrousDBError> {
                    for stmt_sql in &trigger.body {
                        let cmd = crate::core::parser::sql_parser::parse_sql_for_row(
                            stmt_sql,
                            &|is_new, col| event.value(&empty_table, is_new, col),
                        )?;
                        self.run_command(cmd)?;
                    }
                    Ok(())
                })();
                self.firing_triggers.pop();
                body_result.map_err(|e| in_trigger(&trigger.name, e))?;
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Direct Paged DDL
    // -----------------------------------------------------------------------

    fn exec_create_table(
        &mut self,
        name: String,
        columns: Vec<ColumnSchema>,
        constraints: Vec<TableConstraint>,
        if_not_exists: bool,
    ) -> Result<Output, FerrousDBError> {
        let already = self.with_atomic_write(|conn| {
            let active = conn.active_tx.as_mut().unwrap();
            if if_not_exists && active.catalog.tables.contains_key(&name) {
                return Ok(true);
            }
            check_free_name(&active.catalog, &name)?;
            if name.is_empty() || columns.iter().any(|c| c.name.is_empty()) {
                return Err(FerrousDBError::ParseError(
                    "A table and its columns need a name".to_string(),
                ));
            }
            let stored_cols: Vec<ColumnSchema> = columns
                .into_iter()
                .map(ColumnSchema::stored)
                .collect::<Result<_, _>>()?;
            let mut shell = Table::new(name.clone(), stored_cols);
            shell.constraints = constraints;
            let existing_shells = empty_tables_map(&active.catalog);
            check_schema(&existing_shells, &shell)?;

            let oid = active.tx.next_object_id();
            let root_page = active.tx.create_table_tree()?;
            let tmeta = TableMeta {
                def: Arc::new(TableDef {
                    object_id: oid,
                    name: name.clone(),
                    schema: shell.schema,
                    constraints: shell.constraints,
                    shell: Made::default(),
                    stored: Made::default(),
                    defaults: Made::default(),
                    generated: Made::default(),
                    other_ids: Made::default(),
                }),
                root_page,
                next_id: 1,
                row_count: 0,
                dirty: true,
                rows_changed: false,
            };
            let key_indexes = create_key_indexes_for_table(&mut active.tx, &tmeta)?;
            for kidx in key_indexes {
                active.catalog.key_indexes.insert(kidx.object_id, kidx);
            }
            active.catalog.tables.insert(name.clone(), tmeta);
            Ok(false)
        })?;
        let msg = if already {
            format!("Table '{name}' already exists")
        } else {
            format!("Table '{name}' created successfully")
        };
        Ok(Output::Done(msg))
    }

    fn exec_update_from(
        &mut self,
        table: String,
        alias: Option<String>,
        assignments: Vec<(String, String)>,
        from_sql: String,
        condition: Option<String>,
        returning: Option<Vec<SelectItem>>,
    ) -> Result<Output, FerrousDBError> {
        use crate::core::expr::names::sql_name;
        if assignments.is_empty() {
            return Err(FerrousDBError::ParseError(
                "UPDATE requires at least one assignment".to_string(),
            ));
        }
        let target_ref = alias.as_deref().unwrap_or(&table);
        let target_from = format!(
            "(SELECT rowid AS __ferrous_target_rowid, * FROM {}) AS {}",
            sql_name(&table),
            sql_name(target_ref)
        );
        let mut select_items = vec![format!("{}.__ferrous_target_rowid", sql_name(target_ref))];
        for (_, expr_sql) in &assignments {
            select_items.push(expr_sql.clone());
        }
        let mut query_sql = format!(
            "SELECT {} FROM {} CROSS JOIN {}",
            select_items.join(", "),
            target_from,
            from_sql
        );
        if let Some(cond) = &condition {
            query_sql.push_str(" WHERE ");
            query_sql.push_str(cond);
        }
        let rs = self.query(&query_sql)?;

        let mut updates: Vec<(i64, Vec<Option<DataType>>)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for row in rs.rows {
            if let Some(Some(DataType::Integer(rid))) = row.first() {
                if seen.insert(*rid) {
                    updates.push((*rid, row[1..].to_vec()));
                }
            }
        }
        if let Some(max_rows) = self.limits.max_rows_affected {
            if updates.len() > max_rows {
                return Err(FerrousDBError::LimitExceeded(format!(
                    "UPDATE ... FROM would modify {} rows, exceeding max_rows_affected ({max_rows})",
                    updates.len()
                )));
            }
        }

        let sets = assignments
            .iter()
            .map(|(col, _)| format!("{} = ?", sql_name(col)))
            .collect::<Vec<_>>()
            .join(", ");
        let update_sql = format!("UPDATE {} SET {sets} WHERE rowid = ?", sql_name(&table));

        let updated_ids: Vec<i64> = updates.iter().map(|(id, _)| *id).collect();
        // The rows are written one statement each, and what RETURNING gives is
        // read after them: all of it is one statement to undo, whether or not
        // a transaction is open.
        let (count, returned) = self.with_atomic_write(|conn| {
            let mut total = 0usize;
            for (rid, vals) in updates {
                let mut params: Vec<Param> = vals.into_iter().map(Param::from).collect();
                params.push(Param::from(rid));
                let cmd = parse_sql_with(&update_sql, &params::values_of(params)?)?;
                if let Output::Affected { rows, .. } = conn.run_command(cmd)? {
                    total += rows;
                }
            }
            let Some(ret_items) = returning else {
                return Ok((total, None));
            };
            let ret_sql = ret_items
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            // With no row changed, the items are still read, and refused if
            // they cannot be.
            let rows_changed = match updated_ids.is_empty() {
                true => "1 = 0".to_string(),
                false => format!(
                    "rowid IN ({})",
                    updated_ids
                        .iter()
                        .map(i64::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
            let q = format!(
                "SELECT {ret_sql} FROM {} WHERE {rows_changed}",
                sql_name(&table)
            );
            Ok((total, Some(conn.query(&q)?)))
        })?;
        match returned {
            Some(rows) => Ok(Output::Rows(rows)),
            None => Ok(Output::Affected {
                rows: count,
                message: format!("{} row(s) updated in table '{}'", count, table),
            }),
        }
    }

    fn exec_drop_table(&mut self, name: String, if_exists: bool) -> Result<Output, FerrousDBError> {
        let missing = self.with_atomic_write(|conn| {
            let active = conn.active_tx.as_mut().unwrap();
            let is_there = active.catalog.tables.contains_key(&name)
                || active.catalog.views.contains_key(&name);
            if if_exists && !is_there {
                return Ok(true);
            }
            if !active.catalog.tables.contains_key(&name) {
                return Err(table_or_view_err(&active.catalog, &name));
            }

            // Check FK references from other tables.
            for (other_name, other) in active.catalog.tables.iter() {
                if other_name == &name {
                    continue;
                }
                for key in other.shell().foreign_keys() {
                    if key.to.table == name {
                        let column = key.column;
                        return Err(FerrousDBError::ConstraintViolation(format!(
                            "Table '{name}' cannot be dropped: {other_name}.{column} references it"
                        )));
                    }
                }
            }

            // Check views & triggers that depend on this table.
            let before_shell = materialize_schema_only(&active.catalog);
            let readable_views = before_shell.readable_views();
            let sound_triggers = before_shell.sound_triggers();

            let mut after_cat = active.catalog.clone();
            let dropped_table = after_cat.tables.remove(&name).unwrap();
            let dropped_named: Vec<IndexMeta> = after_cat
                .indexes
                .iter()
                .filter(|(_, i)| i.table_name == name)
                .map(|(_, i)| i.clone())
                .collect();
            after_cat.indexes.retain(|_, i| i.table_name != name);
            let dropped_keys: Vec<IndexMeta> = after_cat
                .key_indexes
                .iter()
                .filter(|(_, i)| i.table_name == name)
                .map(|(_, i)| i.clone())
                .collect();
            after_cat.key_indexes.retain(|_, i| i.table_name != name);
            let dropped_triggers: Vec<u64> = after_cat
                .triggers
                .iter()
                .filter(|(_, t)| t.trigger.table == name)
                .map(|(_, t)| t.object_id)
                .collect();
            after_cat.triggers.retain(|_, t| t.trigger.table != name);

            let after_shell = materialize_schema_only(&after_cat);
            let remaining_triggers: Vec<String> = sound_triggers
                .into_iter()
                .filter(|t| after_cat.triggers.contains_key(t))
                .collect();
            after_shell.check_triggers(&remaining_triggers, |trigger| {
                format!("Table '{name}' cannot be dropped: trigger '{trigger}' uses it")
            })?;
            after_shell.check_views(&readable_views, |view| {
                format!("Table '{name}' cannot be dropped: view '{view}' uses it")
            })?;

            // Free all B+Tree pages to the Freelist and mark catalog entries deleted.
            active.tx.drop_table_tree(dropped_table.root_page)?;
            after_cat.deleted_objects.insert(dropped_table.object_id);
            for idx in dropped_named {
                active.tx.drop_index_tree(idx.root_page)?;
                after_cat.deleted_objects.insert(idx.object_id);
            }
            for kidx in dropped_keys {
                active.tx.drop_index_tree(kidx.root_page)?;
                after_cat.deleted_objects.insert(kidx.object_id);
            }
            for toid in dropped_triggers {
                after_cat.deleted_objects.insert(toid);
            }
            if let Some(st) = after_cat.stats.remove(&name) {
                after_cat.deleted_objects.insert(st.object_id);
            }
            let dropped_fts: Vec<_> = after_cat
                .fts_indexes
                .iter()
                .filter(|(_, f)| f.table == name)
                .map(|(_, f)| f.clone())
                .collect();
            after_cat.fts_indexes.retain(|_, f| f.table != name);
            for fts in dropped_fts {
                active.tx.drop_index_tree(fts.root_page)?;
                after_cat.deleted_objects.insert(fts.object_id);
            }
            let dropped_vec: Vec<_> = after_cat
                .vector_indexes
                .iter()
                .filter(|(_, v)| v.table == name)
                .map(|(_, v)| v.clone())
                .collect();
            after_cat.vector_indexes.retain(|_, v| v.table != name);
            for vidx in dropped_vec {
                active.tx.drop_table_tree(vidx.root_page)?;
                after_cat.deleted_objects.insert(vidx.object_id);
            }
            active.catalog = after_cat;
            Ok(false)
        })?;
        let msg = if missing {
            format!("Table '{name}' does not exist")
        } else {
            format!("Table '{name}' dropped")
        };
        Ok(Output::Done(msg))
    }

    fn exec_alter_table(
        &mut self,
        table_name: String,
        changes: Vec<Alteration>,
    ) -> Result<Output, FerrousDBError> {
        self.with_atomic_write(|conn| {
            let active = conn.active_tx.as_mut().unwrap();
            if !active.catalog.tables.contains_key(&table_name) {
                return Err(table_or_view_err(&active.catalog, &table_name));
            }
            // Build an ephemeral FerrousDB containing ONLY the target table's rows
            // plus schemas of other tables (and rows of parent/child FK tables only if needed),
            // run the exact battle-tested `alter_table` planner/validator, then write back
            // the altered TableBTree + rebuilt IndexBTrees and free the old trees!
            let mut temp = materialize_tables_for_alter(&active.tx, &active.catalog, &table_name)?;
            temp.alter_table(&table_name, &changes)?;

            // Determine new name if renamed.
            let mut new_name = table_name.clone();
            for ch in &changes {
                if let Alteration::RenameTable(to) = ch {
                    new_name = to.clone();
                }
            }

            // Free old table & its old key/named index B+Trees.
            let old_table = active.catalog.tables.remove(&table_name).unwrap();
            active.tx.drop_table_tree(old_table.root_page)?;
            active.catalog.deleted_objects.insert(old_table.object_id);

            let old_keys: Vec<u64> = active.catalog.key_index_ids_of(&table_name);
            for kid in old_keys {
                if let Some(kidx) = active.catalog.key_indexes.remove(&kid) {
                    active.tx.drop_index_tree(kidx.root_page)?;
                    active.catalog.deleted_objects.insert(kidx.object_id);
                }
            }
            let old_named: Vec<String> = active.catalog.named_index_names_of(&table_name);
            let mut unique_indexes = HashSet::new();
            for iname in old_named {
                if let Some(imeta) = active.catalog.indexes.remove(&iname) {
                    if imeta.unique {
                        unique_indexes.insert(iname);
                    }
                    active.tx.drop_index_tree(imeta.root_page)?;
                    active.catalog.deleted_objects.insert(imeta.object_id);
                }
            }

            // Write new TableBTree for the altered table.
            let altered = temp.tables.remove(&new_name).unwrap();
            let new_oid = active.tx.next_object_id();
            let mut new_root = active.tx.create_table_tree()?;
            for row in &altered.rows {
                let bytes = encode_table_row(&altered.schema, row);
                active.tx.table_put(&mut new_root, row.id, &bytes)?;
            }
            let new_tmeta = TableMeta {
                def: Arc::new(TableDef {
                    object_id: new_oid,
                    name: new_name.clone(),
                    schema: altered.schema,
                    constraints: altered.constraints,
                    shell: Made::default(),
                    stored: Made::default(),
                    defaults: Made::default(),
                    generated: Made::default(),
                    other_ids: Made::default(),
                }),
                root_page: new_root,
                next_id: altered.next_id,
                row_count: altered.rows.len() as u64,
                dirty: true,
                rows_changed: false,
            };
            let mut new_keys = create_key_indexes_for_table(&mut active.tx, &new_tmeta)?;
            for kidx in &mut new_keys {
                populate_key_index(&mut active.tx, &new_tmeta, kidx)?;
            }
            for kidx in new_keys {
                active.catalog.key_indexes.insert(kidx.object_id, kidx);
            }

            // Rebuild remaining/updated named indexes for the altered table.
            for (iname, idx) in temp.indexes {
                if idx.table_name() == new_name {
                    let ioid = active.tx.next_object_id();
                    let iroot = active.tx.create_index_tree()?;
                    let mut imeta = IndexMeta {
                        def: Arc::new(IndexDef {
                            object_id: ioid,
                            name: iname.clone(),
                            table_name: new_name.clone(),
                            keys: idx.keys().to_vec(),
                            condition: idx.condition().map(str::to_string),
                            index_type: *idx.index_type(),
                            is_internal_key: false,
                            unique: unique_indexes.contains(&iname),
                            key_columns: Vec::new(),
                            reader: Made::default(),
                        }),
                        root_page: iroot,
                        entry_count: 0,
                        dirty: true,
                    };
                    populate_named_index(&mut active.tx, &new_tmeta, &mut imeta)?;
                    active.catalog.indexes.insert(iname, imeta);
                }
            }

            // Sync FK renames in other tables' schemas & trigger updates.
            for (other_name, other_t) in temp.tables {
                if let Some(meta) = active.catalog.tables.get_mut(&other_name) {
                    if meta.schema != other_t.schema || meta.constraints != other_t.constraints {
                        meta.def = Arc::new(TableDef {
                            object_id: meta.object_id,
                            name: meta.name.clone(),
                            schema: other_t.schema,
                            constraints: other_t.constraints,
                            shell: Made::default(),
                            stored: Made::default(),
                            defaults: Made::default(),
                            generated: Made::default(),
                            other_ids: Made::default(),
                        });
                        meta.dirty = true;
                    }
                }
            }
            for (tname, trig) in temp.triggers {
                if let Some(tmeta) = active.catalog.triggers.get_mut(&tname) {
                    if tmeta.trigger != trig {
                        tmeta.trigger = trig;
                        tmeta.dirty = true;
                    }
                }
            }

            active.catalog.tables.insert(new_name, new_tmeta);
            Ok(())
        })?;
        Ok(Output::Done(format!("Table '{table_name}' altered")))
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_create_index(
        &mut self,
        name: Option<String>,
        table: String,
        keys: Vec<IndexKey>,
        condition: Option<String>,
        index_type: IndexType,
        if_not_exists: bool,
        unique: bool,
    ) -> Result<Output, FerrousDBError> {
        let index = Index::on(table.clone(), keys.clone(), condition.clone(), index_type);
        let on = match index.column_name() {
            Some(column) if !index.keys()[0].descending => {
                format!("{}.{column}", index.table_name())
            }
            _ => format!("{} {}", index.table_name(), index.on_sql()),
        };

        let (final_name, existed) = self.with_atomic_write(|conn| {
            let active = conn.active_tx.as_mut().unwrap();
            if let Some(n) = &name {
                if if_not_exists && active.catalog.indexes.contains_key(n) {
                    return Ok((n.clone(), true));
                }
            }
            let final_name = match name {
                Some(n) if n.is_empty() => {
                    return Err(FerrousDBError::ParseError(
                        "An index needs a name".to_string(),
                    ))
                }
                Some(n) if active.catalog.indexes.contains_key(&n) => {
                    return Err(FerrousDBError::ParseError(format!(
                        "Index '{n}' already exists"
                    )))
                }
                Some(n) => n,
                None => free_index_name(&active.catalog, &index)?,
            };
            let tmeta = active
                .catalog
                .tables
                .get(&table)
                .ok_or_else(|| table_or_view_err(&active.catalog, &table))?
                .clone();

            // Validate index definition against table schema.
            let _ = IndexReader::of(&index, &tmeta.empty_table())?;

            let oid = active.tx.next_object_id();
            let root_page = active.tx.create_index_tree()?;
            let mut imeta = IndexMeta {
                def: Arc::new(IndexDef {
                    object_id: oid,
                    name: final_name.clone(),
                    table_name: table,
                    keys,
                    condition,
                    index_type,
                    is_internal_key: false,
                    unique,
                    key_columns: Vec::new(),
                    reader: Made::default(),
                }),
                root_page,
                entry_count: 0,
                dirty: true,
            };
            populate_named_index(&mut active.tx, &tmeta, &mut imeta)?;
            active.catalog.indexes.insert(final_name.clone(), imeta);
            Ok((final_name, false))
        })?;

        let msg = if existed {
            format!("Index '{final_name}' already exists")
        } else {
            format!("Index '{final_name}' created on {on}")
        };
        Ok(Output::Done(msg))
    }

    fn exec_create_fulltext_index(
        &mut self,
        name: String,
        table_name: String,
        column: String,
        if_not_exists: bool,
    ) -> Result<Output, FerrousDBError> {
        let existed = self.with_atomic_write(|conn| {
            let active = conn.active_tx.as_mut().unwrap();
            let already = active.catalog.indexes.contains_key(&name)
                || active.catalog.fts_indexes.contains_key(&name)
                || active.catalog.vector_indexes.contains_key(&name);
            if already {
                if if_not_exists {
                    return Ok(true);
                }
                return Err(FerrousDBError::ParseError(format!(
                    "Index '{name}' already exists"
                )));
            }
            let tmeta = active
                .catalog
                .tables
                .get(&table_name)
                .ok_or_else(|| table_or_view_err(&active.catalog, &table_name))?
                .clone();
            let col_idx = tmeta
                .schema
                .iter()
                .position(|c| c.name == column)
                .ok_or_else(|| FerrousDBError::ColumnNotFound(column.clone()))?;
            if crate::core::table::canonical_type(&tmeta.schema[col_idx].data_type) != Some("TEXT")
            {
                return Err(FerrousDBError::TypeMismatch(format!(
                    "Full-text index column '{column}' must be TEXT"
                )));
            }

            let mut root = active.tx.create_index_tree()?;
            let rows = crate::core::paged::table_scan_all(&active.tx, &tmeta)?;
            for row in rows {
                if let Some(Some(DataType::Text(text))) = row.values.get(col_idx) {
                    crate::core::fts::index_document(
                        &mut active.tx,
                        &mut root,
                        row.id,
                        text,
                        true,
                    )?;
                }
            }
            let oid = active.tx.next_object_id();
            active.catalog.fts_indexes.insert(
                name.clone(),
                crate::core::fts::FullTextIndexMeta {
                    object_id: oid,
                    name: name.clone(),
                    table: table_name.clone(),
                    column: column.clone(),
                    root_page: root,
                    folded: true,
                    dirty: true,
                },
            );
            Ok(false)
        })?;
        let msg = if existed {
            format!("Index '{name}' already exists")
        } else {
            format!("Full-text index '{name}' created on '{table_name}({column})'")
        };
        Ok(Output::Done(msg))
    }

    fn exec_create_vector_index(
        &mut self,
        name: String,
        table_name: String,
        column: String,
        metric: String,
        if_not_exists: bool,
    ) -> Result<Output, FerrousDBError> {
        let parsed_metric = crate::core::vector::VectorMetric::parse(&metric)?;
        let existed = self.with_atomic_write(|conn| {
            let active = conn.active_tx.as_mut().unwrap();
            let already = active.catalog.indexes.contains_key(&name)
                || active.catalog.fts_indexes.contains_key(&name)
                || active.catalog.vector_indexes.contains_key(&name);
            if already {
                if if_not_exists {
                    return Ok(true);
                }
                return Err(FerrousDBError::ParseError(format!(
                    "Index '{name}' already exists"
                )));
            }
            let tmeta = active
                .catalog
                .tables
                .get(&table_name)
                .ok_or_else(|| table_or_view_err(&active.catalog, &table_name))?
                .clone();
            let col_idx = tmeta
                .schema
                .iter()
                .position(|c| c.name == column)
                .ok_or_else(|| FerrousDBError::ColumnNotFound(column.clone()))?;
            if crate::core::table::canonical_type(&tmeta.schema[col_idx].data_type) != Some("BLOB")
            {
                return Err(FerrousDBError::TypeMismatch(format!(
                    "Vector index column '{column}' must be VECTOR or BLOB"
                )));
            }

            let root = if tmeta.row_count == 0 {
                crate::core::vector::hnsw_init_paged(&mut active.tx, parsed_metric)?
            } else {
                let mut hnsw = crate::core::vector::HnswIndex::new(parsed_metric);
                let rows = crate::core::paged::table_scan_all(&active.tx, &tmeta)?;
                for row in rows {
                    if let Some(Some(DataType::Blob(bytes))) = row.values.get(col_idx) {
                        let vec = crate::core::vector::decode_vector(bytes)?;
                        hnsw.insert(row.id as u64, vec)?;
                    }
                }
                crate::core::vector::save_hnsw_to_btree(&mut active.tx, None, &hnsw)?
            };
            let oid = active.tx.next_object_id();
            active.catalog.vector_indexes.insert(
                name.clone(),
                crate::core::vector::VectorIndexMeta {
                    object_id: oid,
                    name: name.clone(),
                    table: table_name.clone(),
                    column: column.clone(),
                    metric: parsed_metric,
                    root_page: root,
                    dirty: true,
                },
            );
            Ok(false)
        })?;
        let msg = if existed {
            format!("Index '{name}' already exists")
        } else {
            format!(
                "Vector index '{name}' created on '{table_name}({column})' using {}",
                parsed_metric.as_str()
            )
        };
        Ok(Output::Done(msg))
    }

    fn exec_drop_index(&mut self, name: String, if_exists: bool) -> Result<Output, FerrousDBError> {
        let missing = self.with_atomic_write(|conn| {
            let active = conn.active_tx.as_mut().unwrap();
            if let Some(imeta) = active.catalog.indexes.remove(&name) {
                active.tx.drop_index_tree(imeta.root_page)?;
                active.catalog.deleted_objects.insert(imeta.object_id);
                return Ok(false);
            }
            if let Some(fts) = active.catalog.fts_indexes.remove(&name) {
                active.tx.drop_index_tree(fts.root_page)?;
                active.catalog.deleted_objects.insert(fts.object_id);
                return Ok(false);
            }
            if let Some(vidx) = active.catalog.vector_indexes.remove(&name) {
                active.tx.drop_table_tree(vidx.root_page)?;
                active.catalog.deleted_objects.insert(vidx.object_id);
                return Ok(false);
            }
            if if_exists {
                return Ok(true);
            }
            Err(FerrousDBError::IndexNotFound(name.clone()))
        })?;
        let msg = if missing {
            format!("Index '{name}' does not exist")
        } else {
            format!("Index '{name}' dropped")
        };
        Ok(Output::Done(msg))
    }

    fn exec_create_view(
        &mut self,
        name: String,
        columns: Vec<String>,
        query: SourceQuery,
        if_not_exists: bool,
    ) -> Result<Output, FerrousDBError> {
        let existed = self.with_atomic_write(|conn| {
            let active = conn.active_tx.as_mut().unwrap();
            if if_not_exists && active.catalog.views.contains_key(&name) {
                return Ok(true);
            }
            // Reuse exact view validation logic on schema-only FerrousDB.
            let mut shell = materialize_schema_only(&active.catalog);
            shell.add_view(&name, columns, &query)?;
            let view = shell.views.remove(&name).unwrap();
            let oid = active.tx.next_object_id();
            active.catalog.views.insert(
                name.clone(),
                ViewMeta {
                    object_id: oid,
                    view,
                    dirty: true,
                },
            );
            Ok(false)
        })?;
        let msg = if existed {
            format!("View '{name}' already exists")
        } else {
            format!("View '{name}' created")
        };
        Ok(Output::Done(msg))
    }

    fn exec_drop_view(&mut self, name: String, if_exists: bool) -> Result<Output, FerrousDBError> {
        let missing = self.with_atomic_write(|conn| {
            let active = conn.active_tx.as_mut().unwrap();
            let is_there = active.catalog.views.contains_key(&name)
                || active.catalog.tables.contains_key(&name);
            if if_exists && !is_there {
                return Ok(true);
            }
            let mut shell = materialize_schema_only(&active.catalog);
            shell.drop_view(&name)?;
            if let Some(vmeta) = active.catalog.views.remove(&name) {
                active.catalog.deleted_objects.insert(vmeta.object_id);
            }
            Ok(false)
        })?;
        let msg = if missing {
            format!("View '{name}' does not exist")
        } else {
            format!("View '{name}' dropped")
        };
        Ok(Output::Done(msg))
    }

    fn exec_create_trigger(
        &mut self,
        trigger: Trigger,
        if_not_exists: bool,
    ) -> Result<Output, FerrousDBError> {
        let name = trigger.name.clone();
        let existed = self.with_atomic_write(|conn| {
            let active = conn.active_tx.as_mut().unwrap();
            if if_not_exists && active.catalog.triggers.contains_key(&name) {
                return Ok(true);
            }
            let mut shell = materialize_schema_only(&active.catalog);
            shell.create_trigger(trigger)?;
            let stored = shell.triggers.remove(&name).unwrap();
            let oid = active.tx.next_object_id();
            active.catalog.triggers.insert(
                name.clone(),
                TriggerMeta {
                    object_id: oid,
                    trigger: stored,
                    dirty: true,
                },
            );
            Ok(false)
        })?;
        let msg = if existed {
            format!("Trigger '{name}' already exists")
        } else {
            format!("Trigger '{name}' created")
        };
        Ok(Output::Done(msg))
    }

    fn exec_drop_trigger(
        &mut self,
        name: String,
        if_exists: bool,
    ) -> Result<Output, FerrousDBError> {
        let missing = self.with_atomic_write(|conn| {
            let active = conn.active_tx.as_mut().unwrap();
            let Some(tmeta) = active.catalog.triggers.remove(&name) else {
                if if_exists {
                    return Ok(true);
                }
                return Err(FerrousDBError::ParseError(format!(
                    "Trigger '{name}' not found"
                )));
            };
            active.catalog.deleted_objects.insert(tmeta.object_id);
            Ok(false)
        })?;
        let msg = if missing {
            format!("Trigger '{name}' does not exist")
        } else {
            format!("Trigger '{name}' dropped")
        };
        Ok(Output::Done(msg))
    }

    // -----------------------------------------------------------------------
    // VACUUM, Extended PRAGMAs, UPSERT, and RETURNING
    // -----------------------------------------------------------------------

    /// Compacts the database into a freshly built contiguous Format v2 image,
    /// eliminating freelist fragmentation and truncating unused trailing pages.
    pub fn vacuum(&mut self) -> Result<(), FerrousDBError> {
        if self.active_tx.is_some() {
            return Err(FerrousDBError::ParseError(
                "Cannot VACUUM from within a transaction".to_string(),
            ));
        }
        let compacted = {
            let view = self.db.backend.begin_read()?;
            let cat = self.db.load_catalog(&view)?;
            let fresh = PagedBackend::open_memory(OpenOptions::default())?;
            {
                let mut tx = fresh.begin_write()?;
                let mut new_cat = CatalogState::default();

                // 1. Copy every table + its rows + its derived key indexes.
                let mut tnames: Vec<&String> = cat.tables.keys().collect();
                tnames.sort_unstable();
                for tname in tnames {
                    let old_t = &cat.tables[tname];
                    let oid = tx.next_object_id();
                    let mut root = tx.create_table_tree()?;
                    let rows = table_scan_all(&view, old_t)?;
                    for row in &rows {
                        let bytes = encode_table_row(&old_t.schema, row);
                        tx.table_put(&mut root, row.id, &bytes)?;
                    }
                    let tmeta = TableMeta {
                        def: Arc::new(TableDef {
                            object_id: oid,
                            name: old_t.name.clone(),
                            schema: old_t.schema.clone(),
                            constraints: old_t.constraints.clone(),
                            shell: Made::default(),
                            stored: Made::default(),
                            defaults: Made::default(),
                            generated: Made::default(),
                            other_ids: Made::default(),
                        }),
                        root_page: root,
                        next_id: old_t.next_id,
                        row_count: rows.len() as u64,
                        dirty: true,
                        rows_changed: false,
                    };
                    let mut keys = create_key_indexes_for_table(&mut tx, &tmeta)?;
                    for kidx in &mut keys {
                        populate_key_index(&mut tx, &tmeta, kidx)?;
                    }
                    for kidx in keys {
                        new_cat.key_indexes.insert(kidx.object_id, kidx);
                    }
                    new_cat.tables.insert(tname.clone(), tmeta);
                }

                // 2. Copy named indexes (preserving `unique` flag).
                let mut inames: Vec<&String> = cat.indexes.keys().collect();
                inames.sort_unstable();
                for iname in inames {
                    let old_i = &cat.indexes[iname];
                    let tmeta = &new_cat.tables[&old_i.table_name];
                    let oid = tx.next_object_id();
                    let root = tx.create_index_tree()?;
                    let mut imeta = IndexMeta {
                        def: Arc::new(IndexDef {
                            object_id: oid,
                            name: old_i.name.clone(),
                            table_name: old_i.table_name.clone(),
                            keys: old_i.keys.clone(),
                            condition: old_i.condition.clone(),
                            index_type: old_i.index_type,
                            is_internal_key: false,
                            unique: old_i.unique,
                            key_columns: Vec::new(),
                            reader: Made::default(),
                        }),
                        root_page: root,
                        entry_count: 0,
                        dirty: true,
                    };
                    populate_named_index(&mut tx, tmeta, &mut imeta)?;
                    new_cat.indexes.insert(iname.clone(), imeta);
                }

                // 3. Copy views, triggers, stats, FTS indexes, vector indexes, user_version.
                for (vname, vmeta) in &cat.views {
                    let oid = tx.next_object_id();
                    new_cat.views.insert(
                        vname.clone(),
                        ViewMeta {
                            object_id: oid,
                            view: vmeta.view.clone(),
                            dirty: true,
                        },
                    );
                }
                for (trname, trmeta) in &cat.triggers {
                    let oid = tx.next_object_id();
                    new_cat.triggers.insert(
                        trname.clone(),
                        TriggerMeta {
                            object_id: oid,
                            trigger: trmeta.trigger.clone(),
                            dirty: true,
                        },
                    );
                }
                for (sname, st) in &cat.stats {
                    let mut cloned = st.clone();
                    cloned.object_id = tx.next_object_id();
                    cloned.dirty = true;
                    new_cat.stats.insert(sname.clone(), cloned);
                }
                for (fname, fmeta) in &cat.fts_indexes {
                    let tmeta = &new_cat.tables[&fmeta.table];
                    let col_idx = tmeta
                        .schema
                        .iter()
                        .position(|c| c.name == fmeta.column)
                        .unwrap_or(0);
                    let mut root = tx.create_index_tree()?;
                    for row in table_scan_all(&tx, tmeta)? {
                        if let Some(Some(DataType::Text(text))) = row.values.get(col_idx) {
                            crate::core::fts::index_document(
                                &mut tx, &mut root, row.id, text, true,
                            )?;
                        }
                    }
                    let oid = tx.next_object_id();
                    new_cat.fts_indexes.insert(
                        fname.clone(),
                        crate::core::fts::FullTextIndexMeta {
                            object_id: oid,
                            name: fmeta.name.clone(),
                            table: fmeta.table.clone(),
                            column: fmeta.column.clone(),
                            root_page: root,
                            folded: true,
                            dirty: true,
                        },
                    );
                }
                for (vname, vmeta) in &cat.vector_indexes {
                    let hnsw = crate::core::vector::load_hnsw_from_btree(&view, vmeta.root_page)?;
                    let root = crate::core::vector::save_hnsw_to_btree(&mut tx, None, &hnsw)?;
                    let oid = tx.next_object_id();
                    new_cat.vector_indexes.insert(
                        vname.clone(),
                        crate::core::vector::VectorIndexMeta {
                            object_id: oid,
                            name: vmeta.name.clone(),
                            table: vmeta.table.clone(),
                            column: vmeta.column.clone(),
                            metric: vmeta.metric,
                            root_page: root,
                            dirty: true,
                        },
                    );
                }
                if cat.user_version != 0 {
                    new_cat.user_version = cat.user_version;
                    new_cat.user_version_dirty = true;
                }

                new_cat.flush(&mut tx)?;
                tx.commit()?;
            }
            fresh.checkpoint(CheckpointMode::Truncate)?;
            fresh.to_bytes()?
        };

        stop::check()?;
        stop::keep();
        self.db.backend.replace_from_bytes(&compacted)?;
        self.db.invalidate_catalog_cache();
        Ok(())
    }

    fn exec_pragma(&mut self, name: &str, arg: Option<&str>) -> Result<Output, FerrousDBError> {
        match name {
            "table_info" => {
                let table = arg.ok_or_else(|| {
                    FerrousDBError::ParseError("PRAGMA table_info requires a table name".into())
                })?;
                let rs = self.with_read_context(|_reader, cat| {
                    let Some(tmeta) = cat.tables.get(table) else {
                        return Ok(ResultSet {
                            columns: vec![
                                "cid".into(),
                                "name".into(),
                                "type".into(),
                                "notnull".into(),
                                "dflt_value".into(),
                                "pk".into(),
                            ],
                            rows: Vec::new(),
                        });
                    };
                    let mut rows = Vec::with_capacity(tmeta.schema.len());
                    for (cid, col) in tmeta.schema.iter().enumerate() {
                        let notnull = i64::from(col.constraints.iter().any(|c| {
                            matches!(
                                c,
                                crate::core::table::Constraint::NotNull
                                    | crate::core::table::Constraint::PrimaryKey
                            )
                        }));
                        let pk = i64::from(
                            col.constraints
                                .iter()
                                .any(|c| matches!(c, crate::core::table::Constraint::PrimaryKey)),
                        );
                        let dflt = col.constraints.iter().find_map(|c| match c {
                            crate::core::table::Constraint::Default(v) => Some(v.to_sql()),
                            crate::core::table::Constraint::DefaultExpression(s) => Some(s.clone()),
                            _ => None,
                        });
                        rows.push(vec![
                            Some(DataType::Integer(cid as i64)),
                            Some(DataType::Text(col.name.clone())),
                            Some(DataType::Text(col.data_type.clone())),
                            Some(DataType::Integer(notnull)),
                            dflt.map(DataType::Text),
                            Some(DataType::Integer(pk)),
                        ]);
                    }
                    Ok(ResultSet {
                        columns: vec![
                            "cid".into(),
                            "name".into(),
                            "type".into(),
                            "notnull".into(),
                            "dflt_value".into(),
                            "pk".into(),
                        ],
                        rows,
                    })
                })?;
                Ok(Output::Rows(rs))
            }
            "index_list" => {
                let table = arg.ok_or_else(|| {
                    FerrousDBError::ParseError("PRAGMA index_list requires a table name".into())
                })?;
                let rs = self.with_read_context(|_reader, cat| {
                    let mut idxs: Vec<&IndexMeta> = cat
                        .indexes
                        .values()
                        .filter(|i| i.table_name == table)
                        .collect();
                    idxs.sort_by(|a, b| a.name.cmp(&b.name));
                    let mut rows = Vec::with_capacity(idxs.len());
                    for (seq, idx) in idxs.iter().enumerate() {
                        rows.push(vec![
                            Some(DataType::Integer(seq as i64)),
                            Some(DataType::Text(idx.name.clone())),
                            Some(DataType::Integer(i64::from(idx.unique))),
                            Some(DataType::Text("c".to_string())),
                            Some(DataType::Integer(i64::from(idx.condition.is_some()))),
                        ]);
                    }
                    Ok(ResultSet {
                        columns: vec![
                            "seq".into(),
                            "name".into(),
                            "unique".into(),
                            "origin".into(),
                            "partial".into(),
                        ],
                        rows,
                    })
                })?;
                Ok(Output::Rows(rs))
            }
            "user_version" => {
                if let Some(val_str) = arg {
                    let version: i64 = val_str.parse().map_err(|_| {
                        FerrousDBError::ParseError(format!(
                            "PRAGMA user_version expects an integer, got '{val_str}'"
                        ))
                    })?;
                    self.with_atomic_write(|conn| {
                        let active = conn.active_tx.as_mut().unwrap();
                        active.catalog.user_version = version;
                        active.catalog.user_version_dirty = true;
                        Ok(())
                    })?;
                    Ok(Output::Done(format!("user_version set to {version}")))
                } else {
                    let v = self.with_read_context(|_r, cat| Ok(cat.user_version))?;
                    Ok(Output::Rows(ResultSet {
                        columns: vec!["user_version".into()],
                        rows: vec![vec![Some(DataType::Integer(v))]],
                    }))
                }
            }
            "journal_mode" => {
                let mode = if self.path().is_some() {
                    "wal"
                } else {
                    "memory"
                };
                Ok(Output::Rows(ResultSet {
                    columns: vec!["journal_mode".into()],
                    rows: vec![vec![Some(DataType::Text(mode.to_string()))]],
                }))
            }
            "integrity_check" => {
                let integrity = self.check_integrity()?;
                let rows = if integrity.problems.is_empty() {
                    vec![vec![Some(DataType::Text("ok".to_string()))]]
                } else {
                    integrity
                        .problems
                        .iter()
                        .map(|p| vec![Some(DataType::Text(format!("{:?}", p.fault)))])
                        .collect()
                };
                Ok(Output::Rows(ResultSet {
                    columns: vec!["integrity_check".into()],
                    rows,
                }))
            }
            "foreign_key_check" => {
                // Foreign keys are always enforced on every write; verify logical integrity.
                let integrity = self.check_integrity()?;
                let mut rows = Vec::new();
                for p in &integrity.problems {
                    let msg = format!("{:?}", p.fault);
                    if msg.contains("Reference") || msg.contains("ForeignKey") {
                        rows.push(vec![
                            p.table.clone().map(DataType::Text),
                            p.rows.first().map(|&r| DataType::Integer(r as i64)),
                            None,
                            Some(DataType::Integer(0)),
                        ]);
                    }
                }
                Ok(Output::Rows(ResultSet {
                    columns: vec![
                        "table".into(),
                        "rowid".into(),
                        "parent".into(),
                        "fkid".into(),
                    ],
                    rows,
                }))
            }
            "audit_log" => {
                let limit = arg.and_then(|a| a.parse::<usize>().ok());
                let entries = self.audit_history(limit)?;
                let rows = entries
                    .into_iter()
                    .map(|e| {
                        vec![
                            Some(DataType::Integer(e.id as i64)),
                            Some(DataType::Integer(e.timestamp_ms as i64)),
                            Some(DataType::Text(e.actor)),
                            Some(DataType::Text(e.sql)),
                            Some(DataType::Integer(e.rows_affected as i64)),
                            Some(DataType::Text(e.status)),
                            e.restore_point.map(DataType::Text),
                            e.transaction.map(|first| DataType::Integer(first as i64)),
                        ]
                    })
                    .collect();
                Ok(Output::Rows(ResultSet {
                    columns: vec![
                        "id".into(),
                        "timestamp_ms".into(),
                        "actor".into(),
                        "sql".into(),
                        "rows_affected".into(),
                        "status".into(),
                        "restore_point".into(),
                        "transaction".into(),
                    ],
                    rows,
                }))
            }
            other => Err(FerrousDBError::ParseError(format!(
                "PRAGMA {other} is not supported"
            ))),
        }
    }

    fn exec_insert_upsert(
        &mut self,
        table_name: &str,
        columns: Option<Vec<String>>,
        rows: Vec<Vec<Inserted>>,
        conflict: Option<ConflictAction>,
        returning: Option<Vec<SelectItem>>,
    ) -> Result<Output, FerrousDBError> {
        let (affected, returned) = self.with_atomic_write(|conn| {
            let mut done = PagedDone::with_cdc(conn.should_record_events());
            let mut affected_rows: Vec<Row> = Vec::new();
            let mut affected_count = 0usize;
            let schema_cols = {
                let active = conn.active_tx.as_mut().unwrap();
                let tmeta = active
                    .catalog
                    .tables
                    .get(table_name)
                    .ok_or_else(|| table_or_view_err(&active.catalog, table_name))?;
                let empty_table = Arc::clone(tmeta.shell());
                let defaults = tmeta.defaults()?;
                let target_cols = resolve_insert_columns(&empty_table, columns.as_deref())?;
                let fitted = fit_insert_rows(
                    &empty_table,
                    &defaults,
                    &target_cols,
                    rows.into_iter().map(IntoIterator::into_iter),
                )?;
                let schema_cols = empty_table.schema.clone();
                let generated = tmeta.generated()?;

                for candidate_vals in fitted {
                    // Build a tentative row with computed generated columns to check conflicts.
                    let mut full_vals = candidate_vals.clone();
                    full_vals.resize(empty_table.schema.len(), None);
                    let mut probe_row = Row {
                        id: 0,
                        values: full_vals,
                    };
                    let all_cols: Vec<usize> = (0..empty_table.schema.len()).collect();
                    for g in generated.following(&all_cols, &[]) {
                        let v = g.value(&probe_row)?;
                        probe_row.values[g.position()] = v;
                    }

                    let conflicting_ids = if let Some(ref action) = conflict {
                        find_conflicting_row_ids(
                            &active.tx,
                            &active.catalog,
                            table_name,
                            &probe_row,
                            action,
                        )?
                    } else {
                        Vec::new()
                    };

                    if conflicting_ids.is_empty() {
                        let before_next = active.catalog.tables[table_name].next_id;
                        paged_add_rows(
                            &mut active.tx,
                            &mut active.catalog,
                            table_name,
                            vec![candidate_vals],
                            &mut done,
                        )?;
                        paged_check_constraints(&active.tx, &active.catalog, &done)?;
                        affected_count += 1;
                        if returning.is_some() {
                            if let Some(inserted_row) = table_get_row(
                                &active.tx,
                                &active.catalog.tables[table_name],
                                before_next,
                            )? {
                                affected_rows.push(inserted_row);
                            }
                        }
                    } else {
                        match conflict.as_ref().unwrap() {
                            ConflictAction::Ignore => {
                                // Skip conflicting row cleanly.
                            }
                            ConflictAction::Replace => {
                                let moved = paged_delete_rows(
                                    &mut active.tx,
                                    &mut active.catalog,
                                    table_name,
                                    RowsToChange::Ids(&conflicting_ids),
                                    &mut done,
                                )?;
                                paged_follow_fks(
                                    &mut active.tx,
                                    &mut active.catalog,
                                    moved,
                                    &mut done,
                                )?;
                                let before_next = active.catalog.tables[table_name].next_id;
                                paged_add_rows(
                                    &mut active.tx,
                                    &mut active.catalog,
                                    table_name,
                                    vec![candidate_vals],
                                    &mut done,
                                )?;
                                paged_check_constraints(&active.tx, &active.catalog, &done)?;
                                affected_count += 1;
                                if returning.is_some() {
                                    if let Some(inserted_row) = table_get_row(
                                        &active.tx,
                                        &active.catalog.tables[table_name],
                                        before_next,
                                    )? {
                                        affected_rows.push(inserted_row);
                                    }
                                }
                            }
                            ConflictAction::DoUpdate { assignments, .. } => {
                                let target_rid = conflicting_ids[0];
                                let existing_row = table_get_row(
                                    &active.tx,
                                    &active.catalog.tables[table_name],
                                    target_rid,
                                )?
                                .ok_or_else(|| {
                                    FerrousDBError::ParseError(
                                        "conflicting row disappeared during ON CONFLICT".into(),
                                    )
                                })?;

                                // Evaluate assignments supporting `excluded.<col>` references!
                                let mut set_cols = Vec::with_capacity(assignments.len());
                                let mut row_vals: RowValues = Vec::with_capacity(assignments.len());
                                for (col_name, assign) in assignments {
                                    let col_idx = query::check_column(&empty_table, col_name)?;
                                    crate::core::generated::refuse_value(
                                        &empty_table.schema[col_idx],
                                    )?;
                                    set_cols.push(col_idx);
                                    let new_val = match assign {
                                        Assignment::Value(v) => v
                                            .clone()
                                            .map(|v| fitted_at(&empty_table, col_idx, v))
                                            .transpose()?,
                                        Assignment::Default => defaults.value(col_idx)?,
                                        Assignment::Expr(expr_sql) => {
                                            let replaced = substitute_excluded_refs(
                                                expr_sql,
                                                &empty_table.schema,
                                                &probe_row.values,
                                            );
                                            let mut scalar = Scalar::read(&replaced)?;
                                            let kind = scalar.bind(empty_table.as_ref())?;
                                            check_fits(&empty_table, col_idx, kind)?;
                                            scalar
                                                .eval(&existing_row)?
                                                .map(|cow| {
                                                    fitted_at(
                                                        &empty_table,
                                                        col_idx,
                                                        cow.into_owned(),
                                                    )
                                                })
                                                .transpose()?
                                        }
                                    };
                                    row_vals.push((col_idx, new_val));
                                }
                                set_cols.sort_unstable();
                                let dependent = generated.following(&set_cols, &[]);
                                if !dependent.is_empty() {
                                    let mut merged = existing_row.values.clone();
                                    merged.resize(empty_table.schema.len(), None);
                                    for (c, v) in &row_vals {
                                        merged[*c].clone_from(v);
                                    }
                                    let mut temp = Row {
                                        id: existing_row.id,
                                        values: merged,
                                    };
                                    for one in &dependent {
                                        let v = one.value(&temp)?;
                                        temp.values[one.position()].clone_from(&v);
                                        row_vals.push((one.position(), v));
                                    }
                                }
                                let moved = paged_write_rows(
                                    &mut active.tx,
                                    &mut active.catalog,
                                    table_name,
                                    RowsToChange::Ids(&[target_rid]),
                                    &PagedNewValues::Each(vec![row_vals]),
                                    &set_cols,
                                    &mut done,
                                )?;
                                paged_follow_fks(
                                    &mut active.tx,
                                    &mut active.catalog,
                                    moved,
                                    &mut done,
                                )?;
                                paged_check_constraints(&active.tx, &active.catalog, &done)?;
                                affected_count += 1;
                                if returning.is_some() {
                                    if let Some(updated_row) = table_get_row(
                                        &active.tx,
                                        &active.catalog.tables[table_name],
                                        target_rid,
                                    )? {
                                        affected_rows.push(updated_row);
                                    }
                                }
                            }
                        }
                    }
                }
                schema_cols
            };
            // Inside the statement: one that cannot give what it was asked
            // for fails, and leaves nothing behind.
            let returned = returning
                .map(|items| evaluate_returning(table_name, schema_cols, affected_rows, items))
                .transpose()?;
            conn.fire_triggers(done.events)?;
            Ok((affected_count, returned))
        })?;

        if let Some(rows) = returned {
            return Ok(Output::Rows(rows));
        }
        Ok(Output::Affected {
            rows: affected,
            message: insert_message(table_name, affected),
        })
    }

    fn exec_update_returning(
        &mut self,
        table_name: &str,
        assignments: HashMap<String, Assignment>,
        condition: Option<String>,
        returning: Vec<SelectItem>,
    ) -> Result<Output, FerrousDBError> {
        let returned = self.with_atomic_write(|conn| {
            let mut done = PagedDone::with_cdc(conn.should_record_events());
            let (updated_rows, schema_cols) = {
                let active = conn.active_tx.as_mut().unwrap();
                let tmeta = active
                    .catalog
                    .tables
                    .get(table_name)
                    .ok_or_else(|| table_or_view_err(&active.catalog, table_name))?;
                let empty_table = Arc::clone(tmeta.shell());
                let schema_cols = empty_table.schema.clone();
                let defaults = tmeta.defaults()?;
                let generated = tmeta.generated()?;

                enum BoundAssign {
                    Value(usize, Option<DataType>),
                    Default(usize),
                    Expr(usize, Scalar),
                }
                let mut bound = Vec::with_capacity(assignments.len());
                let mut set_cols = Vec::with_capacity(assignments.len());
                for (col_name, assign) in assignments {
                    let col_idx = query::check_column(&empty_table, &col_name)?;
                    crate::core::generated::refuse_value(&empty_table.schema[col_idx])?;
                    set_cols.push(col_idx);
                    match assign {
                        Assignment::Value(val) => {
                            let val = val
                                .map(|v| fitted_at(&empty_table, col_idx, v))
                                .transpose()?;
                            bound.push(BoundAssign::Value(col_idx, val));
                        }
                        Assignment::Default => bound.push(BoundAssign::Default(col_idx)),
                        Assignment::Expr(text) => {
                            let mut scalar = Scalar::read(&text)?;
                            let kind = scalar.bind(empty_table.as_ref())?;
                            check_fits(&empty_table, col_idx, kind)?;
                            bound.push(BoundAssign::Expr(col_idx, scalar));
                        }
                    }
                }
                set_cols.sort_unstable();

                let matched_rows = paged_matching_rows(
                    &active.tx,
                    &active.catalog,
                    table_name,
                    condition.as_deref(),
                )?;
                if matched_rows.is_empty() {
                    // The items are read all the same, to refuse what is not there.
                    return evaluate_returning(table_name, schema_cols, Vec::new(), returning);
                }
                let row_ids: Vec<RowId> = matched_rows.iter().map(|r| r.id).collect();
                let dependent = generated.following(&set_cols, &[]);
                let mut each = Vec::with_capacity(matched_rows.len());
                for row in &matched_rows {
                    let mut vals: RowValues = Vec::with_capacity(bound.len() + dependent.len());
                    for b in &bound {
                        let (c, v) = match b {
                            BoundAssign::Value(c, v) => (*c, v.clone()),
                            BoundAssign::Default(c) => (*c, defaults.value(*c)?),
                            BoundAssign::Expr(c, scalar) => {
                                let ev = scalar
                                    .eval(row)?
                                    .map(|cow| fitted_at(&empty_table, *c, cow.into_owned()))
                                    .transpose()?;
                                (*c, ev)
                            }
                        };
                        vals.push((c, v));
                    }
                    if !dependent.is_empty() {
                        let mut merged = row.values.clone();
                        merged.resize(empty_table.schema.len(), None);
                        for (c, v) in &vals {
                            merged[*c].clone_from(v);
                        }
                        let mut temp = Row {
                            id: row.id,
                            values: merged,
                        };
                        for one in &dependent {
                            let v = one.value(&temp)?;
                            temp.values[one.position()].clone_from(&v);
                            vals.push((one.position(), v));
                        }
                    }
                    each.push(vals);
                }
                let moved = paged_write_rows(
                    &mut active.tx,
                    &mut active.catalog,
                    table_name,
                    RowsToChange::Read(matched_rows),
                    &PagedNewValues::Each(each),
                    &set_cols,
                    &mut done,
                )?;
                paged_follow_fks(&mut active.tx, &mut active.catalog, moved, &mut done)?;
                paged_check_constraints(&active.tx, &active.catalog, &done)?;
                let mut out_rows = Vec::with_capacity(row_ids.len());
                for rid in &row_ids {
                    if let Some(r) =
                        table_get_row(&active.tx, &active.catalog.tables[table_name], *rid)?
                    {
                        out_rows.push(r);
                    }
                }
                (out_rows, schema_cols)
            };
            let returned = evaluate_returning(table_name, schema_cols, updated_rows, returning)?;
            conn.fire_triggers(done.events)?;
            Ok(returned)
        })?;
        Ok(Output::Rows(returned))
    }

    fn exec_delete_returning(
        &mut self,
        table_name: &str,
        condition: Option<String>,
        returning: Vec<SelectItem>,
    ) -> Result<Output, FerrousDBError> {
        let returned = self.with_atomic_write(|conn| {
            let mut done = PagedDone::with_cdc(conn.should_record_events());
            let (matched, schema_cols) = {
                let active = conn.active_tx.as_mut().unwrap();
                let tmeta = active
                    .catalog
                    .tables
                    .get(table_name)
                    .ok_or_else(|| table_or_view_err(&active.catalog, table_name))?;
                let schema_cols = tmeta.schema.to_vec();
                let matched = paged_matching_rows(
                    &active.tx,
                    &active.catalog,
                    table_name,
                    condition.as_deref(),
                )?;
                let row_ids: Vec<RowId> = matched.iter().map(|r| r.id).collect();
                let moved = paged_delete_rows(
                    &mut active.tx,
                    &mut active.catalog,
                    table_name,
                    RowsToChange::Ids(&row_ids),
                    &mut done,
                )?;
                paged_follow_fks(&mut active.tx, &mut active.catalog, moved, &mut done)?;
                paged_check_constraints(&active.tx, &active.catalog, &done)?;
                (matched, schema_cols)
            };
            let returned = evaluate_returning(table_name, schema_cols, matched, returning)?;
            conn.fire_triggers(done.events)?;
            Ok(returned)
        })?;
        Ok(Output::Rows(returned))
    }
}

/// Evaluates a `RETURNING <items>` projection over the rows affected by an
/// `INSERT`, `UPDATE`, or `DELETE`.
fn evaluate_returning(
    table_name: &str,
    schema: Vec<ColumnSchema>,
    rows: Vec<Row>,
    items: Vec<SelectItem>,
) -> Result<ResultSet, FerrousDBError> {
    let mut table = Table::new(table_name.to_string(), schema);
    table.rows = rows;
    let select = Select {
        from: Some(crate::core::query::Relation {
            table: table_name.to_string(),
            alias: None,
        }),
        joins: Vec::new(),
        condition: None,
        distinct: false,
        items,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: 0,
    };
    let sources = crate::core::join::Sources::new(vec![crate::core::join::Source {
        qualifier: table_name.to_string(),
        table: std::borrow::Cow::Owned(table),
        indexes: Vec::new(),
        rows_known: true,
    }]);
    let prepared = crate::core::query::Prepared::new(&select, &sources)?;
    prepared.run(sources)
}

/// Finds existing `RowId`s in `table_name` that conflict with `probe_row` on
/// any `PRIMARY KEY`, `UNIQUE` constraint, or `CREATE UNIQUE INDEX` (scoped to
/// `target_cols` when specified by `ON CONFLICT (cols)`).
fn find_conflicting_row_ids<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    table_name: &str,
    probe_row: &Row,
    action: &ConflictAction,
) -> Result<Vec<RowId>, FerrousDBError> {
    let tmeta = &catalog.tables[table_name];
    let target_filter: Option<Vec<usize>> = match action {
        ConflictAction::DoUpdate { target_cols, .. } if !target_cols.is_empty() => Some(
            target_cols
                .iter()
                .map(|c| {
                    tmeta
                        .position(c)
                        .ok_or_else(|| FerrousDBError::ColumnNotFound(c.clone()))
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        _ => None,
    };

    let mut found: Vec<RowId> = Vec::new();
    // 1. Check derived PK/UNIQUE key indexes.
    for kidx in catalog.key_indexes.values() {
        if kidx.table_name != table_name {
            continue;
        }
        if let Some(target) = &target_filter {
            if &kidx.key_columns != target {
                continue;
            }
        }
        if let Some(place) = crate::core::paged::key_place_for_row(&kidx.key_columns, probe_row) {
            let (lo, hi) = crate::core::paged::encode_place_bounds(&place);
            let rids = crate::core::paged::index_scan_raw_range(
                reader,
                kidx.root_page,
                Some(&lo),
                Some(&hi),
                false,
                usize::MAX,
            )?;
            found.extend(rids);
        }
    }

    // 2. Check named UNIQUE indexes.
    let empty_table = tmeta.empty_table();
    for imeta in catalog.indexes.values() {
        if imeta.table_name != table_name || !imeta.unique {
            continue;
        }
        if let Some(target) = &target_filter {
            let matches_target = imeta.plain_columns().is_some_and(|cols| {
                cols.len() == target.len()
                    && cols
                        .iter()
                        .zip(target.iter())
                        .all(|((cname, _), &cidx)| tmeta.schema[cidx].name == *cname)
            });
            if !matches_target {
                continue;
            }
        }
        let empty_idx = imeta.empty_index();
        let idx_reader = IndexReader::of(&empty_idx, &empty_table)?;
        if let Some(place) = idx_reader.place(probe_row)? {
            if crate::core::paged::place_has_no_nulls(&place) {
                let (lo, hi) = crate::core::paged::encode_place_bounds(&place);
                let rids = crate::core::paged::index_scan_raw_range(
                    reader,
                    imeta.root_page,
                    Some(&lo),
                    Some(&hi),
                    false,
                    usize::MAX,
                )?;
                found.extend(rids);
            }
        }
    }

    found.sort_unstable();
    found.dedup();
    Ok(found)
}

/// Replaces `excluded.<col>` (case-insensitive `excluded` qualifier) with the
/// incoming row's SQL literal value for `ON CONFLICT ... DO UPDATE SET`.
fn substitute_excluded_refs(
    expr_sql: &str,
    schema: &[ColumnSchema],
    incoming: &[Option<DataType>],
) -> String {
    let mut out = expr_sql.to_string();
    for (idx, col) in schema.iter().enumerate() {
        let val_sql = match incoming.get(idx).and_then(|v| v.as_ref()) {
            Some(dt) => dt.to_sql(),
            None => "NULL".to_string(),
        };
        for prefix in ["excluded.", "EXCLUDED.", "Excluded."] {
            let needle = format!("{prefix}{}", col.name);
            if out.contains(&needle) {
                out = out.replace(&needle, &val_sql);
            }
            let quoted = format!("{prefix}\"{}\"", col.name);
            if out.contains(&quoted) {
                out = out.replace(&quoted, &val_sql);
            }
        }
    }
    out
}

/// Builds a virtual read-only `sqlite_schema` / `sqlite_master` table from `catalog`.
fn build_virtual_sqlite_schema(catalog: &CatalogState, table_name: &str) -> Table {
    let schema = vec![
        ColumnSchema::new("type".to_string(), "TEXT".to_string()),
        ColumnSchema::new("name".to_string(), "TEXT".to_string()),
        ColumnSchema::new("tbl_name".to_string(), "TEXT".to_string()),
        ColumnSchema::new("rootpage".to_string(), "INTEGER".to_string()),
        ColumnSchema::new("sql".to_string(), "TEXT".to_string()),
    ];
    let mut table = Table::new(table_name.to_string(), schema);
    let mut entries: Vec<(String, String, String, i64, String)> = Vec::new();
    for (name, tmeta) in catalog.tables.iter() {
        entries.push((
            "table".to_string(),
            name.clone(),
            name.clone(),
            i64::from(tmeta.root_page),
            tmeta.empty_table().to_sql(),
        ));
    }
    for (name, imeta) in catalog.indexes.iter() {
        entries.push((
            "index".to_string(),
            name.clone(),
            imeta.table_name.clone(),
            i64::from(imeta.root_page),
            imeta.empty_index().to_sql(name),
        ));
    }
    for (name, vmeta) in &catalog.views {
        entries.push((
            "view".to_string(),
            name.clone(),
            name.clone(),
            0,
            vmeta.view.to_sql(),
        ));
    }
    for (name, trmeta) in &catalog.triggers {
        entries.push((
            "trigger".to_string(),
            name.clone(),
            trmeta.trigger.table.clone(),
            0,
            trmeta.trigger.to_sql(),
        ));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for (kind, name, tbl, root, sql) in entries {
        let _ = table.add_row(vec![
            Some(DataType::Text(kind)),
            Some(DataType::Text(name)),
            Some(DataType::Text(tbl)),
            Some(DataType::Integer(root)),
            Some(DataType::Text(sql)),
        ]);
    }
    table
}

// ===========================================================================
// Paged SELECT & EXPLAIN Execution (Fast Paths + General Fallback)
// ===========================================================================

fn execute_select_paged<R: PageReader + Sync>(
    reader: &R,
    catalog: &CatalogState,
    select: &Select,
) -> Result<ResultSet, FerrousDBError> {
    // 1. Cost-Based Planner -> Streaming Volcano Executor (O(1) COUNT,
    //    Index-Only Range Count, Composite/Single Index Prefix Scan, Indexed
    //    ORDER BY LIMIT, Streaming Top-N Heap, Streaming Filter+Limit).
    let mut read = None;
    let plan =
        crate::core::planner::CostBasedPlanner::plan_select_keeping(catalog, select, &mut read)?;
    let run = crate::core::executor::execute_physical_plan(reader, catalog, &plan, select, read)?;
    if let Some(rs) = run {
        return Ok(rs);
    }

    // 2. A RIGHT JOIN or a FULL JOIN of tables: of each, what it needs is read.
    let keeps_the_right = (select.joins.iter()).any(|join| join.kind.keeps_the_right());
    let is_table = |relation: &query::Relation| catalog.tables.contains_key(&relation.table);
    if keeps_the_right && select.relations().all(is_table) {
        let stored = StoredTables::new(reader, catalog);
        return crate::core::advanced_sql::select_stored(&stored, select);
    }

    // 3. General fallback: views, `sqlite_schema`, what has no table, and the
    //    joins that are not planned or that fail for a row, which is told as
    //    the rows come in the order that they are written in.
    copies_for(reader, catalog, select, true)?.select(select)
}

/// The database that a `SELECT` is run on where it is not read from the
/// pages: copies of the tables it reads, and no index of them. Making an
/// index takes as long as reading its table does, for one statement, and
/// what the statement joins by is looked up in a table of the rows instead
/// (`HowFound::Hash`).
///
/// Without `rows` the copies have none, for [`execute_explain_paged`]: with
/// no index to ask, how the tables are read is told by the statement alone.
fn copies_for<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    select: &Select,
    rows: bool,
) -> Result<FerrousDB, FerrousDBError> {
    let needed = referenced_tables(catalog, select);
    if rows {
        return materialize_subset(reader, catalog, &needed, &HashSet::new());
    }
    let mut copies = materialize_schema_only(catalog);
    copies.indexes.clear();
    for name in needed {
        if !catalog.tables.contains_key(&name) {
            let schema = build_virtual_sqlite_schema(catalog, &name);
            copies.tables.insert(name, schema);
        }
    }
    Ok(copies)
}

/// The rows of a table that the `WHERE` of an `UPDATE` or a `DELETE` is true
/// for, if it has subqueries.
pub(crate) fn choose_rows_paged<R: PageReader + Sync>(
    reader: &R,
    catalog: &CatalogState,
    table: &TableMeta,
    condition: &str,
) -> Result<Chosen, FerrousDBError> {
    let stored = StoredTables::new(reader, catalog);
    let views = extended::views_of(catalog);
    subqueries::choose_stored(views, &stored, table.shell(), condition)
}

/// The tables of `catalog` as `reader` has them.
struct StoredTables<'a, R> {
    reader: &'a R,
    catalog: &'a CatalogState,
    /// See [`crate::core::advanced_sql::Stored::version`].
    version: Option<(u64, u32)>,
    /// How the statement was run, where that is kept.
    keeps: Option<Keeping>,
}

impl<'a, R> StoredTables<'a, R> {
    fn new(reader: &'a R, catalog: &'a CatalogState) -> Self {
        StoredTables {
            reader,
            catalog,
            version: None,
            keeps: None,
        }
    }
}

impl<R: PageReader + Sync> crate::core::advanced_sql::Stored for StoredTables<'_, R> {
    fn columns(&self, name: &str) -> Option<&[ColumnSchema]> {
        let table = self.catalog.tables.get(name)?;
        Some(table.shell().schema.as_slice())
    }

    fn rows(&self, name: &str) -> Option<usize> {
        let table = self.catalog.tables.get(name)?;
        usize::try_from(table.row_count).ok()
    }

    fn names(&self) -> Vec<&str> {
        let names = self.catalog.tables.iter();
        names.map(|(name, _)| name.as_str()).collect()
    }

    fn has(&self, name: &str) -> bool {
        self.catalog.tables.contains_key(name) || is_sqlite_schema(name)
    }

    fn indexes(&self, name: &str) -> Vec<(String, Index)> {
        let indexes = self.catalog.indexes.iter();
        let indexes = indexes.filter(|(_, index)| index.table_name == name);
        let indexes = indexes.map(|(name, index)| (name.clone(), index.empty_index()));
        indexes.collect()
    }

    fn is_indexed(&self, name: &str, column: &str) -> bool {
        self.catalog.indexes.values().any(|index| {
            let is_on_it = match index.keys.as_slice() {
                [key] => matches!(&key.on, IndexedValue::Column(name) if name == column),
                _ => false,
            };
            index.table_name == name && index.condition.is_none() && is_on_it
        })
    }

    fn table(&self, name: &str) -> Result<Option<Table>, FerrousDBError> {
        if let Some(tmeta) = self.catalog.tables.get(name) {
            let mut table = tmeta.empty_table();
            table.rows = table_scan_all(self.reader, tmeta)?;
            return Ok(Some(table));
        }
        Ok(is_sqlite_schema(name).then(|| build_virtual_sqlite_schema(self.catalog, name)))
    }

    fn select_part(&self, select: &Select) -> Option<ResultSet> {
        self.select(select, false)
    }

    fn select_whole(&self, select: &Select) -> Option<ResultSet> {
        self.select(select, true)
    }

    fn version(&self) -> Option<(u64, u32)> {
        self.version
    }

    fn select_beside(
        &self,
        select: &Select,
        made: &[&Table],
        may_read_whole: bool,
        again: &mut crate::core::paged_join::Again,
    ) -> Option<ResultSet> {
        let found = again.run(self.reader, self.catalog, select, made, may_read_whole);
        found.ok().flatten()
    }

    fn for_each(&self, asked: WithSubqueries, is_all: bool) -> Option<ResultSet> {
        let _running = clock::start();
        let plan = ForEach::new(self.catalog, asked)?;
        let found = plan.run(self.reader, self.catalog).ok()??;
        if let Some(keeps) = &self.keeps {
            keeps.gave(plan, is_all);
        }
        Some(found)
    }

    fn may_run_each(&self) -> bool {
        self.keeps.as_ref().is_none_or(Keeping::may_ask)
    }
}

impl<R: PageReader> StoredTables<'_, R> {
    /// Runs a `SELECT` on the pages, if the way to do it reads whole tables
    /// when `whole`, and if it reads none whole when not.
    fn select(&self, select: &Select, whole: bool) -> Option<ResultSet> {
        use crate::core::planner::{
            detect_count_star, CostBasedPlanner, IndexKeyRange, PhysicalPlan,
        };
        let _running = clock::start();
        let mut read = None;
        let plan = CostBasedPlanner::plan_select_keeping(self.catalog, select, &mut read).ok()?;
        // One of a table that an index finds the rows of is read in the way
        // that a join of it with nothing is: only what it needs of them. Where
        // they are only counted the index may be all that is read.
        let is_found = match &plan {
            // Where it finds so many that the table is read instead, what reads
            // one table and no other is faster.
            PhysicalPlan::IndexPrefixScan { table, ranges, .. } => {
                let rows = self.catalog.tables[table].row_count;
                !IndexKeyRange::will_find_too_many(self.reader, ranges, rows).ok()?
            }
            // An index is asked there also for what comes before a part that may
            // fail.
            PhysicalPlan::StreamingTableScan { .. } => {
                read.as_ref().is_some_and(|filter| !filter.never_fails())
            }
            _ => false,
        };
        if is_found && !whole && detect_count_star(select).is_none() {
            if let Some(plan) = JoinPlan::even_of_one(self.catalog, select) {
                if !plan.reads_whole {
                    return crate::core::paged_join::run(self.reader, self.catalog, &plan).ok()?;
                }
            }
        }
        let reads_whole = match &plan {
            PhysicalPlan::PagedJoin { plan } => plan.reads_whole,
            PhysicalPlan::O1TableCount { .. }
            | PhysicalPlan::IndexOnlyRangeCount { .. }
            | PhysicalPlan::IndexPrefixScan { .. }
            | PhysicalPlan::IndexOrderLimit { .. }
            | PhysicalPlan::StreamingFilterLimit { .. }
            | PhysicalPlan::FullTextIndexScan { .. }
            | PhysicalPlan::VectorKnnScan { .. } => false,
            PhysicalPlan::TopNTableScan { .. } | PhysicalPlan::StreamingTableScan { .. } => true,
            PhysicalPlan::GeneralFallback => return None,
        };
        if reads_whole != whole {
            return None;
        }
        let run = crate::core::executor::execute_physical_plan(
            self.reader,
            self.catalog,
            &plan,
            select,
            read,
        );
        run.ok().flatten()
    }
}

/// The steps that [`execute_select_paged`] takes for `select`: those of the
/// plan that it runs on the pages, or else those of the `SELECT` on copies of
/// its tables, which have no index. No row is read for it.
fn execute_explain_paged<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    select: &Select,
) -> Result<ResultSet, FerrousDBError> {
    let mut read = None;
    let plan =
        crate::core::planner::CostBasedPlanner::plan_select_keeping(catalog, select, &mut read)?;
    let copies = copies_for(reader, catalog, select, false)?;
    match crate::core::explain::of_plan(reader, catalog, &plan, select)? {
        Some(told) => copies.explain_told(select, told),
        None => copies.explain(select),
    }
}

// ===========================================================================
// Helpers for Materializing Scoped Subsets & Schema Validation
// ===========================================================================

fn referenced_tables(catalog: &CatalogState, select: &Select) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut queue: Vec<String> = select.relations().map(|r| r.table.clone()).collect();
    let mut seen_views = HashSet::new();
    while let Some(name) = queue.pop() {
        if catalog.tables.contains_key(&name)
            || name.eq_ignore_ascii_case("sqlite_schema")
            || name.eq_ignore_ascii_case("sqlite_master")
        {
            out.insert(name);
        } else if let Some(vmeta) = catalog.views.get(&name) {
            if seen_views.insert(name) {
                queue.extend(vmeta.view.referenced_names());
            }
        }
    }
    out
}

/// Whether a name is that of the table that SQLite has of what there is.
fn is_sqlite_schema(name: &str) -> bool {
    name.eq_ignore_ascii_case("sqlite_schema") || name.eq_ignore_ascii_case("sqlite_master")
}

fn empty_tables_map(catalog: &CatalogState) -> HashMap<String, Table> {
    catalog
        .tables
        .iter()
        .map(|(k, v)| (k.clone(), v.empty_table()))
        .collect()
}

pub(crate) fn materialize_schema_only(catalog: &CatalogState) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    for (name, tmeta) in catalog.tables.iter() {
        db.tables.insert(name.clone(), tmeta.empty_table());
    }
    for (name, imeta) in catalog.indexes.iter() {
        db.indexes.insert(name.clone(), imeta.empty_index());
    }
    for (name, vmeta) in &catalog.views {
        db.views.insert(name.clone(), vmeta.view.clone());
    }
    for (name, trmeta) in &catalog.triggers {
        db.triggers.insert(name.clone(), trmeta.trigger.clone());
    }
    db
}

fn materialize_subset<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    tables_needed: &HashSet<String>,
    tables_indexed: &HashSet<String>,
) -> Result<FerrousDB, FerrousDBError> {
    let mut db = materialize_schema_only(catalog);
    for tname in tables_needed {
        if let Some(tmeta) = catalog.tables.get(tname) {
            let mut table = tmeta.empty_table();
            table.rows = table_scan_all(reader, tmeta)?;
            if tables_indexed.contains(tname) {
                table.rebuild_keys();
            }
            db.tables.insert(tname.clone(), table);
        } else if tname.eq_ignore_ascii_case("sqlite_schema")
            || tname.eq_ignore_ascii_case("sqlite_master")
        {
            db.tables
                .insert(tname.clone(), build_virtual_sqlite_schema(catalog, tname));
        }
    }
    db.indexes
        .retain(|_, idx| tables_indexed.contains(idx.table_name()));
    for (iname, imeta) in catalog.indexes.iter() {
        if tables_indexed.contains(&imeta.table_name) {
            if let Some(table) = db.tables.get(&imeta.table_name) {
                let mut idx = imeta.empty_index();
                let _ = idx.try_rebuild(table);
                db.indexes.insert(iname.clone(), idx);
            }
        }
    }
    Ok(db)
}

fn materialize_tables_for_alter<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    target: &str,
) -> Result<FerrousDB, FerrousDBError> {
    let mut needed = HashSet::new();
    needed.insert(target.to_string());
    // Also load any parent/child FK tables so ALTER TABLE ADD CONSTRAINT / MODIFY COLUMN checks FKs.
    if let Some(tmeta) = catalog.tables.get(target) {
        for key in tmeta.shell().foreign_keys() {
            needed.insert(key.to.table.clone());
        }
    }
    for (other_name, other) in catalog.tables.iter() {
        if (other.shell().foreign_keys()).any(|key| key.to.table == target) {
            needed.insert(other_name.clone());
        }
    }
    materialize_subset(reader, catalog, &needed, &needed)
}

fn materialize_full_for_integrity<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
) -> Result<FerrousDB, FerrousDBError> {
    let all: HashSet<String> = catalog.tables.keys().cloned().collect();
    materialize_subset(reader, catalog, &all, &all)
}

fn check_free_name(catalog: &CatalogState, name: &str) -> Result<(), FerrousDBError> {
    if catalog.tables.contains_key(name) {
        return Err(FerrousDBError::TableExists(name.to_string()));
    }
    if catalog.views.contains_key(name) {
        return Err(FerrousDBError::ParseError(format!(
            "A view named '{name}' already exists"
        )));
    }
    Ok(())
}

fn table_or_view_err(catalog: &CatalogState, name: &str) -> FerrousDBError {
    if catalog.views.contains_key(name) {
        FerrousDBError::ParseError(format!("'{name}' is a view, not a table"))
    } else {
        FerrousDBError::TableNotFound(name.to_string())
    }
}

fn resolve_insert_columns(
    table: &Table,
    columns: Option<&[String]>,
) -> Result<Vec<usize>, FerrousDBError> {
    match columns {
        None => Ok((0..table.schema.len())
            .filter(|&i| table.schema[i].generated().is_none())
            .collect()),
        Some(names) => {
            let mut seen = HashSet::new();
            let mut positions = Vec::with_capacity(names.len());
            for name in names {
                let pos = query::check_column(table, name)?;
                if !seen.insert(pos) {
                    return Err(FerrousDBError::ParseError(format!(
                        "Column '{name}' is listed more than once"
                    )));
                }
                positions.push(pos);
            }
            Ok(positions)
        }
    }
}

fn insert_message(table: &str, count: usize) -> String {
    match count {
        1 => ["Data inserted into table '", table, "' successfully"].concat(),
        n => format!("{n} row(s) inserted into table '{table}'"),
    }
}

fn free_index_name(catalog: &CatalogState, index: &Index) -> Result<String, FerrousDBError> {
    let mut base = index.table_name().to_string();
    for key in index.keys() {
        match &key.on {
            IndexedValue::Column(name) => base = format!("{base}_{name}"),
            IndexedValue::Expression(_) => {
                return Err(FerrousDBError::ParseError(
                    "An index on an expression needs a name".to_string(),
                ))
            }
        }
    }
    let mut name = base.clone();
    let mut n = 2usize;
    while catalog.indexes.contains_key(&name) {
        name = format!("{base}_{n}");
        n += 1;
    }
    Ok(name)
}

fn in_trigger(name: &str, err: FerrousDBError) -> FerrousDBError {
    match err {
        FerrousDBError::ConstraintViolation(msg) => {
            FerrousDBError::ConstraintViolation(format!("{msg} (in trigger '{name}')"))
        }
        FerrousDBError::Evaluation(msg) => {
            FerrousDBError::Evaluation(format!("{msg} (in trigger '{name}')"))
        }
        FerrousDBError::ParseError(msg) => {
            FerrousDBError::ParseError(format!("{msg} (in trigger '{name}')"))
        }
        other => other,
    }
}

fn exec_fast_point_select<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    spec: &crate::core::prepared::FastPointSpec,
    values: &[Option<DataType>],
) -> Result<Option<ResultSet>, FerrousDBError> {
    use crate::core::prepared::FastProjItem;

    let Some(tmeta) = catalog.tables.get(&spec.table) else {
        return Ok(None);
    };
    let Some(filter_idx) = tmeta.position(&spec.filter_col) else {
        return Ok(None);
    };
    let Some((index, idx_desc)) = catalog
        .key_indexes
        .values()
        .chain(catalog.indexes.values())
        .find_map(|idx| {
            // What is equal to a value is not NULL: the index must have
            // every row that has a value in its first column.
            if idx.table_name != tmeta.name || !idx.has_the_rows_with(tmeta, 1) {
                return None;
            }
            let cols = idx.plain_columns()?;
            let &(first, desc) = cols.first()?;
            (first == spec.filter_col).then_some((idx, desc))
        })
    else {
        return Ok(None);
    };

    let mut out_columns = Vec::with_capacity(spec.projections.len());
    let mut out_indices = Vec::with_capacity(spec.projections.len());
    for item in &spec.projections {
        match item {
            FastProjItem::All => {
                for (i, col) in tmeta.schema.iter().enumerate() {
                    out_columns.push(col.name.clone());
                    out_indices.push(i);
                }
            }
            FastProjItem::Column { name, alias } => {
                let Some(pos) = tmeta.position(name) else {
                    return Ok(None);
                };
                out_columns.push(alias.clone().unwrap_or_else(|| name.clone()));
                out_indices.push(pos);
            }
        }
    }

    let Some(param_opt) = values.get(spec.param_idx) else {
        return Ok(None);
    };
    let Some(raw_val) = param_opt else {
        // `col = NULL` is UNKNOWN in SQL three-valued logic -> 0 rows.
        return Ok(Some(ResultSet {
            columns: out_columns,
            rows: Vec::new(),
        }));
    };

    let Some(col_kind) = crate::core::table::canonical_type(&tmeta.schema[filter_idx].data_type)
    else {
        return Ok(None);
    };
    let typed_val = match (col_kind, raw_val) {
        ("INTEGER", DataType::Integer(_))
        | ("TEXT", DataType::Text(_))
        | ("BOOLEAN", DataType::Boolean(_))
        | ("BLOB", DataType::Blob(_)) => raw_val.clone(),
        ("REAL", DataType::Real(r)) if r.get() != 0.0 => raw_val.clone(),
        ("REAL", DataType::Integer(n)) => {
            let Some(r) = crate::core::row::Real::new(*n as f64) else {
                return Ok(None);
            };
            if r.get() == 0.0 {
                return Ok(None);
            }
            DataType::Real(r)
        }
        _ => return Ok(None),
    };

    // The columns that are asked for are the only ones read, and a row that
    // is given whole is not copied.
    let width = tmeta.schema.len();
    let whole = out_indices.iter().copied().eq(0..width);
    // Sequential integer keys often coincide with the internal row id.
    // Only a verified match on a single unique key can bypass the index.
    if let DataType::Integer(id) = typed_val {
        if index.is_internal_key
            && index.key_columns == [filter_idx]
            && id > 0
            && id < tmeta.next_id
            && !tmeta.has_virtual()
        {
            if let Some(row) = table_get_row(reader, tmeta, id)? {
                if row.get(filter_idx) == Some(&typed_val) {
                    let values = if whole {
                        row.values
                    } else {
                        out_indices.iter().map(|&at| row.get(at).cloned()).collect()
                    };
                    return Ok(Some(ResultSet {
                        columns: out_columns,
                        rows: vec![values],
                    }));
                }
            }
        }
    }
    let sv = crate::core::paged::to_storage_value(Some(&typed_val));
    let lo = ferrous_storage::encode_index_prefix_low(&[(&sv, idx_desc)]);
    let hi = ferrous_storage::encode_index_prefix_high(&[(&sv, idx_desc)]);
    let mut rids = Vec::new();
    ferrous_storage::IndexBTree::for_each_from(reader, index.root_page, &lo, |key| {
        if key > hi.as_slice() {
            return Ok::<_, FerrousDBError>(false);
        }
        rids.push(ferrous_storage::decode_index_entry_rowid(key)?);
        Ok(true)
    })?;
    if index.keys.len() > 1 {
        rids.sort_unstable();
        rids.dedup();
    }
    let wanted: Vec<bool> = (0..width).map(|at| out_indices.contains(&at)).collect();
    let virtual_gen = match tmeta.has_virtual() {
        true => Some(crate::core::generated::Generated::virtual_of(
            tmeta.shell(),
        )?),
        false => None,
    };
    let mut row = crate::core::row::Row {
        id: 0,
        values: Vec::new(),
    };
    let mut rows = Vec::with_capacity(rids.len());
    ferrous_storage::TableBTree::for_each_id(reader, tmeta.root_page, &rids, |rid, bytes| {
        crate::core::paged::decode_table_row_into(
            tmeta,
            rid,
            bytes,
            Some(&wanted),
            virtual_gen.as_ref(),
            &mut row,
        )?;
        rows.push(match whole {
            true => std::mem::take(&mut row.values),
            false => {
                let value = |&at: &usize| row.values.get(at).cloned().flatten();
                out_indices.iter().map(value).collect()
            }
        });
        Ok::<_, FerrousDBError>(())
    })?;
    Ok(Some(ResultSet {
        columns: out_columns,
        rows,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn a_statement_that_panics_is_undone_and_leaves_no_transaction_open() {
        let db = Database::in_memory();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE t (a INTEGER)").unwrap();
        for inside in [false, true] {
            if inside {
                conn.begin().unwrap();
                conn.execute("INSERT INTO t VALUES (1)").unwrap();
            }
            for only_rows in [false, true] {
                let panicked = catch_unwind(AssertUnwindSafe(|| {
                    conn.with_atomic(only_rows, |conn| -> Result<(), _> {
                        conn.execute("INSERT INTO t VALUES (2)")?;
                        conn.firing_triggers.push("one".to_string());
                        panic!("on purpose")
                    })
                }));
                assert!(panicked.is_err());
                assert_eq!(conn.in_transaction(), inside);
                assert!(conn.firing_triggers.is_empty());
                let rows = conn.query("SELECT a FROM t").unwrap().rows;
                assert_eq!(rows.len(), usize::from(inside));
            }
        }
        conn.commit().unwrap();
        let mut other = db.connect();
        other.execute("INSERT INTO t VALUES (3)").unwrap();
        assert_eq!(conn.query("SELECT a FROM t").unwrap().rows.len(), 2);
    }

    #[test]
    fn fulltext_folds_accents_with_legacy_and_rebuilt_postings() {
        let db = Database::in_memory();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE doc (id INT PRIMARY KEY, body TEXT)")
            .unwrap();
        conn.execute("CREATE FULLTEXT INDEX doc_body ON doc (body)")
            .unwrap();
        conn.with_atomic_write(|conn| {
            let transaction = conn.active_tx.as_mut().unwrap();
            let index = transaction.catalog.fts_indexes.get_mut("doc_body").unwrap();
            index.folded = false;
            index.dirty = true;
            Ok(())
        })
        .unwrap();
        conn.execute("INSERT INTO doc VALUES (1, 'Relatório ação'), (2, 'relatorio acao ignorável'), (3, 'relato\u{301}rio')").unwrap();
        let query = "SELECT id FROM doc WHERE FTS_MATCH(body, 'relató* -ignoravel') ORDER BY id";
        let expected = vec![
            vec![Some(DataType::Integer(1))],
            vec![Some(DataType::Integer(3))],
        ];
        assert_eq!(conn.query(query).unwrap().rows, expected);
        let legacy = conn
            .fts_search("doc_body", "relató* -ignoravel", 10)
            .unwrap();
        assert_eq!(legacy.len(), 2);

        conn.execute("VACUUM").unwrap();
        assert_eq!(conn.query(query).unwrap().rows, expected);
        assert_eq!(
            conn.fts_search("doc_body", "relató* -ignoravel", 10)
                .unwrap(),
            legacy
        );
        conn.execute("UPDATE doc SET body = 'ação' WHERE id = 3")
            .unwrap();
        conn.execute("DELETE FROM doc WHERE id = 1").unwrap();
        assert!(conn.query(query).unwrap().rows.is_empty());
        assert_eq!(
            conn.query("SELECT id FROM doc WHERE FTS_MATCH(body, 'acao') ORDER BY id")
                .unwrap()
                .rows,
            vec![
                vec![Some(DataType::Integer(2))],
                vec![Some(DataType::Integer(3))]
            ]
        );
    }

    #[test]
    fn database_connection_crud_savepoints_and_concurrent_readers() {
        let db = Database::in_memory();
        let mut w = db.connect();

        w.execute("CREATE TABLE accounts (id INTEGER PRIMARY KEY, name TEXT NOT NULL, balance INTEGER NOT NULL CHECK (balance >= 0))").unwrap();
        w.execute("CREATE INDEX idx_name ON accounts (name)")
            .unwrap();
        w.execute("INSERT INTO accounts VALUES (1, 'Ana', 100), (2, 'Bruno', 200)")
            .unwrap();

        // Savepoint rollback without cloning DB.
        w.begin().unwrap();
        w.execute("UPDATE accounts SET balance = 50 WHERE id = 1")
            .unwrap();
        w.execute("SAVEPOINT sp1").unwrap();
        w.execute("INSERT INTO accounts VALUES (3, 'Carla', 300)")
            .unwrap();
        w.execute("ROLLBACK TO sp1").unwrap();
        w.execute("RELEASE sp1").unwrap();
        w.commit().unwrap();

        assert_eq!(w.table_row_count("accounts").unwrap(), 2);
        let rs = w
            .query("SELECT balance FROM accounts WHERE id = 1")
            .unwrap();
        assert_eq!(rs.rows, vec![vec![Some(DataType::Integer(50))]]);

        // Concurrent readers see consistent snapshots while a writer commits!
        let db_r = db.clone();
        let reader = thread::spawn(move || {
            let conn = db_r.connect();
            for _ in 0..50 {
                let rs = conn.query("SELECT COUNT(*) FROM accounts").unwrap();
                let count = match rs.rows[0][0] {
                    Some(DataType::Integer(n)) => n,
                    _ => panic!("expected int"),
                };
                assert!(count >= 2);
            }
        });

        for i in 10..40i64 {
            w.execute_with(
                "INSERT INTO accounts VALUES (?, ?, ?)",
                crate::params![i, format!("user-{i}"), i * 10],
            )
            .unwrap();
        }
        reader.join().unwrap();

        let report = w.check_physical_integrity().unwrap();
        assert_eq!(report.catalog_entries, 3); // 1 table + 1 PK key index + 1 named index
        assert!(w.check_integrity().unwrap().problems.is_empty());
    }

    /// What a `SELECT` is run on when it is not read from the pages has no
    /// index, of a key either, so its steps are told by the statement alone:
    /// `EXPLAIN QUERY PLAN`, which reads no row, tells those that are taken.
    #[test]
    fn the_copies_a_select_is_run_on_are_explained_without_their_rows() {
        let db = Database::in_memory();
        let mut conn = db.connect();
        for sql in [
            "CREATE TABLE a (id INTEGER PRIMARY KEY, n INTEGER, s TEXT UNIQUE)",
            "CREATE TABLE b (id INTEGER PRIMARY KEY, a INTEGER REFERENCES a (id), x REAL)",
            "CREATE TABLE c (id INTEGER PRIMARY KEY, b INTEGER, t TEXT)",
            "CREATE INDEX b_a ON b (a)",
            "CREATE INDEX b_x ON b (x)",
            "CREATE INDEX c_b ON c (b)",
            "CREATE VIEW some AS SELECT id, a, x FROM b WHERE x > 2 ORDER BY x",
        ] {
            conn.execute(sql).unwrap();
        }
        conn.begin().unwrap();
        for id in 0..60i64 {
            let s = format!("s{id}");
            conn.execute_with(
                "INSERT INTO a VALUES (?, ?, ?)",
                crate::params![id, id % 7, s],
            )
            .unwrap();
            for part in 0..3 {
                let b = id * 3 + part;
                conn.execute_with(
                    "INSERT INTO b VALUES (?, ?, ?)",
                    crate::params![b, id, (b % 11) as f64],
                )
                .unwrap();
                conn.execute_with("INSERT INTO c VALUES (?, ?, 't')", crate::params![b, b])
                    .unwrap();
            }
        }
        conn.commit().unwrap();

        let view = db.inner.backend.begin_read().unwrap();
        let catalog = db.inner.load_catalog(&view).unwrap();
        let statements = [
            // With an ON of a LEFT JOIN that may fail, for too large a number.
            "SELECT * FROM a LEFT JOIN b ON b.a = a.id AND b.id + 1 > 2 \
             JOIN c ON c.b = b.id WHERE a.id = 3",
            "SELECT a.s, count(*) FROM a LEFT JOIN b ON b.a = a.id + 1 JOIN c ON c.b = b.id \
             GROUP BY a.s ORDER BY a.s LIMIT 5",
            "SELECT * FROM some WHERE a = 2",
            "SELECT * FROM some ORDER BY x LIMIT 3",
            "SELECT * FROM a JOIN some ON some.a = a.id WHERE a.id < 4 ORDER BY a.n",
            "SELECT * FROM a LEFT JOIN b ON b.x > a.n + 1",
            "SELECT * FROM some CROSS JOIN b",
            "SELECT * FROM a LEFT JOIN b ON b.a = a.id + 1",
            "SELECT name FROM sqlite_schema ORDER BY name",
            "SELECT 1",
        ];
        for sql in statements {
            let SQLCommand::SelectFrom(select) = parse_sql(sql).unwrap() else {
                panic!("{sql}");
            };
            let plan = crate::core::planner::CostBasedPlanner::plan_select(&catalog, &select);
            let is_run_on_copies = matches!(
                plan,
                Ok(crate::core::planner::PhysicalPlan::GeneralFallback)
            );
            assert!(is_run_on_copies, "{sql}: {plan:?}");
            let with_rows = copies_for(&view, &catalog, &select, true).unwrap();
            let without = copies_for(&view, &catalog, &select, false).unwrap();
            for copies in [&with_rows, &without] {
                assert!(copies.indexes.is_empty(), "{sql}");
                let mut keys = copies.tables.values();
                assert!(
                    keys.all(|table| table.keys.single(&table.schema).next().is_none()),
                    "{sql}"
                );
            }
            let steps = with_rows.explain(&select).unwrap().rows;
            assert_eq!(steps, without.explain(&select).unwrap().rows, "{sql}");
            assert_eq!(
                steps,
                execute_explain_paged(&view, &catalog, &select)
                    .unwrap()
                    .rows
            );
            for step in &steps {
                let Some(DataType::Text(detail)) = &step[2] else {
                    panic!("{sql}: {step:?}");
                };
                let asks_an_index = ["INDEX", "KEY"].iter().any(|word| detail.contains(word));
                assert!(!asks_an_index, "{sql}: {detail}");
            }
        }
    }
}
