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
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, RwLock,
    },
};

use ferrous_storage::{
    CheckpointMode, CheckpointStats, FaultInjectVfs, OpenOptions, PageReader,
    PhysicalIntegrityReport, RowId, WalFrameRecord,
};

use crate::core::{
    alter::Alteration,
    cdc::{CdcEvent, CdcHub, CdcSubscription},
    clock,
    constraints::check_schema,
    db::{check_fits, fit_insert_rows, fitted_at, FerrousDB},
    defaults::Defaults,
    edits::{EditError, RowEdits},
    error_handling::FerrousDBError,
    generated::Generated,
    index::{Index, IndexKey, IndexType, IndexedValue, Reader as IndexReader},
    integrity::Integrity,
    paged::{
        check_physical, create_key_indexes_for_table, encode_table_row, populate_key_index,
        populate_named_index, table_get_row, table_scan_all, table_scan_window, CatalogState,
        IndexMeta, PagedBackend, PagedWriteTx, SchemaSnapshot, TableMeta, TableSchema, TriggerMeta,
        ViewMeta,
    },
    paged_dml::{
        paged_add_rows, paged_check_constraints, paged_delete_rows, paged_edit_rows,
        paged_follow_fks, paged_matching_rows, paged_write_rows, PagedDone, PagedNewValues,
        RowValues,
    },
    params::{self, Param},
    parser::{
        command::{Assignment, Inserted, SQLCommand},
        sql_parser::{parse_sql, parse_sql_with},
    },
    prepared::Statement,
    query::{self, Output, ResultSet, Select},
    row::{DataType, Row},
    scalar::Scalar,
    table::{ColumnSchema, Table, TableConstraint},
    trigger::{read_condition, Event, Trigger},
};

const DEFAULT_PATH: &str = "data.ferrous";
const STMT_SAVEPOINT: &str = "__ferrous_stmt";
const MAX_TRIGGER_DEPTH: usize = 16;

// ===========================================================================
// Database (Arc-shared handle)
// ===========================================================================

struct DatabaseInner {
    backend: PagedBackend,
    /// Cached schema catalog keyed by `(change_counter, schema_cookie)`.
    catalog_cache: RwLock<Option<(u32, u32, CatalogState)>>,
    /// Per-table monotonic commit version for MVCC optimistic conflict detection.
    table_versions: RwLock<HashMap<String, u64>>,
    /// Monotonic schema version bumped on DDL commits.
    schema_version: AtomicU64,
    /// Multi-subscriber CDC event hub (zero overhead when no subscribers exist).
    cdc: CdcHub,
}

impl Drop for DatabaseInner {
    fn drop(&mut self) {
        // On clean close of the last Database handle, checkpoint & truncate WAL
        // so the next open() is O(1) without replaying WAL frames.
        let _ = self.backend.checkpoint(CheckpointMode::Truncate);
    }
}
impl DatabaseInner {
    fn load_catalog<R: PageReader>(&self, reader: &R) -> Result<CatalogState, FerrousDBError> {
        let h = reader.header();
        let key = (h.change_counter, h.schema_cookie);
        if let Some((cc, sc, cached)) = self.catalog_cache.read().unwrap().as_ref() {
            if (*cc, *sc) == key {
                return Ok(cached.clone());
            }
        }
        let fresh = CatalogState::load(reader)?;
        *self.catalog_cache.write().unwrap() = Some((key.0, key.1, fresh.clone()));
        Ok(fresh)
    }

    fn update_cached_catalog(&self, change_counter: u32, schema_cookie: u32, cat: CatalogState) {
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
        let inner = Arc::new(DatabaseInner {
            backend,
            catalog_cache: RwLock::new(None),
            table_versions: RwLock::new(HashMap::new()),
            schema_version: AtomicU64::new(0),
            cdc: CdcHub::default(),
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
            concurrent_tx: None,
            firing_triggers: Vec::new(),
        }
    }

    /// Subscribes to committed Change Data Capture (CDC) events on this database.
    pub fn subscribe_cdc(&self) -> CdcSubscription {
        self.inner.cdc.subscribe()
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

    /// Executes a SQL statement asynchronously on a background I/O worker.
    pub async fn execute(&self, sql: impl Into<String>) -> Result<Output, FerrousDBError> {
        let db = self.db.clone();
        let sql = sql.into();
        ferrous_storage::spawn_blocking_future(move || db.connect().execute(&sql)).await
    }

    /// Runs a read-only `SELECT` query asynchronously without blocking writers.
    pub async fn query(&self, sql: impl Into<String>) -> Result<ResultSet, FerrousDBError> {
        let db = self.db.clone();
        let sql = sql.into();
        ferrous_storage::spawn_blocking_future(move || db.connect().query(&sql)).await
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

struct ActiveTx {
    tx: PagedWriteTx,
    catalog: CatalogState,
    origin: TxOrigin,
    savepoints: Vec<(String, CatalogState, usize)>,
    pending_cdc: Vec<CdcEvent>,
    schema_changed: bool,
}

/// Optimistic MVCC concurrent transaction (`BEGIN CONCURRENT`) running on an
/// isolated private snapshot without holding the writer lock until `COMMIT`.
struct ConcurrentTx {
    base_table_versions: HashMap<String, u64>,
    base_schema_version: u64,
    staging: FerrousDB,
    queued: Vec<SQLCommand>,
    touched_tables: HashSet<String>,
    touched_schema: bool,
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
    concurrent_tx: Option<ConcurrentTx>,
    firing_triggers: Vec<String>,
}

impl Connection {
    /// Returns a cloned handle to the underlying [`Database`].
    pub fn database(&self) -> Database {
        Database {
            inner: Arc::clone(&self.db),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.db.backend.path()
    }

    /// Whether an explicit transaction (or concurrent/savepoint transaction) is active.
    pub fn in_transaction(&self) -> bool {
        self.active_tx.is_some() || self.concurrent_tx.is_some()
    }

    /// Parses and runs one SQL statement.
    pub fn execute(&mut self, sql: &str) -> Result<Output, FerrousDBError> {
        let command = parse_sql(sql)?;
        self.run_command(command)
    }

    /// Parses and runs one SQL statement with bound parameters (`?` / `?1`).
    pub fn execute_with<P: Into<Param>>(
        &mut self,
        sql: &str,
        values: impl IntoIterator<Item = P>,
    ) -> Result<Output, FerrousDBError> {
        let values = params::values_of(values)?;
        let command = parse_sql_with(sql, &values)?;
        self.run_command(command)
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
        let command = parse_sql(sql)?;
        self.run_query_command(command)
    }

    /// Runs a read-only parameterized `SELECT` or `EXPLAIN QUERY PLAN` query.
    pub fn query_with<P: Into<Param>>(
        &self,
        sql: &str,
        values: impl IntoIterator<Item = P>,
    ) -> Result<ResultSet, FerrousDBError> {
        let values = params::values_of(values)?;
        let command = parse_sql_with(sql, &values)?;
        self.run_query_command(command)
    }

    /// Prepares a SQL statement for repeated execution with parameters.
    pub fn prepare(&self, sql: &str) -> Result<Statement, FerrousDBError> {
        Statement::parse_prepared(sql)
    }

    // -----------------------------------------------------------------------
    // Transactions & Savepoints (O(1) savepoint, O(dirty pages) rollback)
    // -----------------------------------------------------------------------

    pub fn begin(&mut self) -> Result<(), FerrousDBError> {
        if self.concurrent_tx.is_some() {
            return Err(FerrousDBError::ParseError(
                "A transaction is already open".to_string(),
            ));
        }
        self.start_tx(TxOrigin::Begin)
    }

    /// Starts an optimistic MVCC concurrent transaction (`BEGIN CONCURRENT`).
    ///
    /// Does not block other writers during execution; conflicts are validated at
    /// [`Connection::commit`] under First-Committer-Wins semantics, returning
    /// [`FerrousDBError::Conflict`] if any modified table changed concurrently.
    pub fn begin_concurrent(&mut self) -> Result<(), FerrousDBError> {
        if self.active_tx.is_some() || self.concurrent_tx.is_some() {
            return Err(FerrousDBError::ParseError(
                "A transaction is already open".to_string(),
            ));
        }
        let base_table_versions = self.db.table_versions.read().unwrap().clone();
        let base_schema_version = self.db.schema_version.load(Ordering::SeqCst);
        let view = self.db.backend.begin_read()?;
        let path = self.db.backend.display_name().display().to_string();
        let staging = crate::core::paged::materialize_all_from_reader(&view, &path)?;
        self.concurrent_tx = Some(ConcurrentTx {
            base_table_versions,
            base_schema_version,
            staging,
            queued: Vec::new(),
            touched_tables: HashSet::new(),
            touched_schema: false,
        });
        Ok(())
    }

    pub fn commit(&mut self) -> Result<(), FerrousDBError> {
        if let Some(ctx) = self.concurrent_tx.take() {
            return self.commit_concurrent_tx(ctx);
        }
        self.check_can_end("COMMIT")?;
        self.commit_active_tx()
    }

    pub fn rollback(&mut self) -> Result<(), FerrousDBError> {
        if self.concurrent_tx.take().is_some() {
            return Ok(());
        }
        self.check_can_end("ROLLBACK")?;
        self.rollback_active_tx();
        Ok(())
    }

    fn commit_concurrent_tx(&mut self, ctx: ConcurrentTx) -> Result<(), FerrousDBError> {
        if ctx.queued.is_empty() {
            return Ok(());
        }
        self.start_tx(TxOrigin::Begin)?;
        let res = (|| -> Result<(), FerrousDBError> {
            // First-Committer-Wins validation under exclusive commit lock.
            if ctx.touched_schema
                && self.db.schema_version.load(Ordering::SeqCst) != ctx.base_schema_version
            {
                return Err(FerrousDBError::Conflict(
                    "schema was modified by a concurrent transaction".to_string(),
                ));
            }
            {
                let cur_vers = self.db.table_versions.read().unwrap();
                for table in &ctx.touched_tables {
                    let cur = cur_vers.get(table).copied().unwrap_or(0);
                    let base = ctx.base_table_versions.get(table).copied().unwrap_or(0);
                    if cur != base {
                        return Err(FerrousDBError::Conflict(format!(
                            "table '{table}' was modified by a concurrent transaction"
                        )));
                    }
                }
            }
            for cmd in ctx.queued {
                self.run_command(cmd)?;
            }
            Ok(())
        })();
        match res {
            Ok(()) => self.commit_active_tx(),
            Err(err) => {
                self.rollback_active_tx();
                Err(err)
            }
        }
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
            .push((name, active.catalog.clone(), cdc_len));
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
            .rposition(|(n, _, _)| n.eq_ignore_ascii_case(name))
            .ok_or_else(|| FerrousDBError::ParseError(format!("No savepoint named '{name}'")))?;
        active.tx.rollback_to(name)?;
        active.savepoints.truncate(pos + 1);
        active.catalog = active.savepoints[pos].1.clone();
        active.pending_cdc.truncate(active.savepoints[pos].2);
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
            .rposition(|(n, _, _)| n.eq_ignore_ascii_case(name))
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
        let tx = self.db.backend.begin_write()?;
        let catalog = self.db.load_catalog(&tx)?;
        self.active_tx = Some(ActiveTx {
            tx,
            catalog,
            origin,
            savepoints: Vec::new(),
            pending_cdc: Vec::new(),
            schema_changed: false,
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

    fn commit_active_tx(&mut self) -> Result<(), FerrousDBError> {
        let mut active = self.active_tx.take().ok_or_else(|| {
            FerrousDBError::ParseError("There is no transaction to COMMIT".to_string())
        })?;
        // Collect tables mutated during this transaction BEFORE flush clears dirty flags.
        let dirty_tables: Vec<String> = active
            .catalog
            .tables
            .iter()
            .filter(|(_, m)| m.dirty)
            .map(|(k, _)| k.clone())
            .collect();
        let schema_changed = active.schema_changed || !active.catalog.deleted_objects.is_empty();
        let mut pending_cdc = std::mem::take(&mut active.pending_cdc);

        if let Err(err) = active.catalog.flush(&mut active.tx) {
            active.pending_cdc = pending_cdc;
            self.active_tx = Some(active);
            return Err(err);
        }
        let next_cc = active.tx.header().change_counter.wrapping_add(1);
        let sc = active.tx.header().schema_cookie;
        let cat_copy = active.catalog.clone();
        match active.tx.commit() {
            Ok(()) => {
                self.db.update_cached_catalog(next_cc, sc, cat_copy);
                if !dirty_tables.is_empty() {
                    let mut vers = self.db.table_versions.write().unwrap();
                    for t in dirty_tables {
                        *vers.entry(t).or_insert(0) += 1;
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
            active.tx.rollback();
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
        if self.active_tx.is_some() {
            let (saved_cat, saved_cdc_len) = {
                let active = self.active_tx.as_mut().unwrap();
                active.tx.savepoint(STMT_SAVEPOINT);
                (active.catalog.clone(), active.pending_cdc.len())
            };
            let res = op(self);
            match res {
                Ok(val) => {
                    if let Some(active) = self.active_tx.as_mut() {
                        let _ = active.tx.release(STMT_SAVEPOINT);
                    }
                    Ok(val)
                }
                Err(err) => {
                    if let Some(active) = self.active_tx.as_mut() {
                        let _ = active.tx.rollback_to(STMT_SAVEPOINT);
                        let _ = active.tx.release(STMT_SAVEPOINT);
                        active.catalog = saved_cat;
                        active.pending_cdc.truncate(saved_cdc_len);
                    }
                    Err(err)
                }
            }
        } else {
            let tx = self.db.backend.begin_write()?;
            let catalog = self.db.load_catalog(&tx)?;
            self.active_tx = Some(ActiveTx {
                tx,
                catalog,
                origin: TxOrigin::Scoped,
                savepoints: Vec::new(),
                pending_cdc: Vec::new(),
                schema_changed: false,
            });
            let res = op(self);
            match res {
                Ok(val) => {
                    self.commit_active_tx()?;
                    Ok(val)
                }
                Err(err) => {
                    self.rollback_active_tx();
                    Err(err)
                }
            }
        }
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
        // Run inside atomic write; capture EditError cleanly.
        let mut captured: Option<EditError> = None;
        let res = self.with_atomic_write(|conn| {
            let mut done = PagedDone::with_cdc(conn.db.cdc.has_subscribers());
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
    pub fn check_physical_integrity(&self) -> Result<PhysicalIntegrityReport, FerrousDBError> {
        if let Some(active) = &self.active_tx {
            return check_physical(&active.tx);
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
                &active.tx,
                fts.root_page,
                table,
                col_idx,
                query,
                limit,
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
        crate::core::fts::search_fts_index(&view, fts.root_page, table, col_idx, query, limit)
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
        let hnsw = if let Some(active) = &self.active_tx {
            let vidx = active
                .catalog
                .vector_indexes
                .get(index_name)
                .ok_or_else(|| FerrousDBError::IndexNotFound(index_name.to_string()))?;
            crate::core::vector::load_hnsw_from_btree(&active.tx, vidx.root_page)?
        } else {
            let view = self.db.backend.begin_read()?;
            let cat = self.db.load_catalog(&view)?;
            let vidx = cat
                .vector_indexes
                .get(index_name)
                .ok_or_else(|| FerrousDBError::IndexNotFound(index_name.to_string()))?;
            crate::core::vector::load_hnsw_from_btree(&view, vidx.root_page)?
        };
        let ef = (k * 4).max(64);
        let hits = hnsw.search(query, k, ef)?;
        Ok(hits.into_iter().map(|(id, d)| (id as RowId, d)).collect())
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
        // If running inside an optimistic `BEGIN CONCURRENT` transaction, route
        // statements to the private staging snapshot without acquiring the writer lock.
        if self.concurrent_tx.is_some() {
            match &command {
                SQLCommand::Commit => {
                    self.commit()?;
                    return Ok(Output::Done("Transaction committed".to_string()));
                }
                SQLCommand::Rollback => {
                    self.rollback()?;
                    return Ok(Output::Done("Transaction rolled back".to_string()));
                }
                SQLCommand::Begin | SQLCommand::BeginConcurrent => {
                    return Err(FerrousDBError::ParseError(
                        "A transaction is already open".to_string(),
                    ));
                }
                _ => {
                    return self.run_in_concurrent_tx(command);
                }
            }
        }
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
                Ok(Output::Done("Transaction started".to_string()))
            }
            SQLCommand::BeginConcurrent => {
                self.begin_concurrent()?;
                Ok(Output::Done("Concurrent transaction started".to_string()))
            }
            SQLCommand::Commit => {
                self.commit()?;
                Ok(Output::Done("Transaction committed".to_string()))
            }
            SQLCommand::Rollback => {
                self.rollback()?;
                Ok(Output::Done("Transaction rolled back".to_string()))
            }
            SQLCommand::Savepoint { name } => {
                let msg = format!("Savepoint '{name}' created");
                self.savepoint(name)?;
                Ok(Output::Done(msg))
            }
            SQLCommand::RollbackTo { name } => {
                self.rollback_to(&name)?;
                Ok(Output::Done(format!("Rolled back to savepoint '{name}'")))
            }
            SQLCommand::Release { name } => {
                self.release(&name)?;
                Ok(Output::Done(format!("Savepoint '{name}' released")))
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
            } => self.exec_create_table(name, columns, constraints, if_not_exists),
            SQLCommand::DropTable { name, if_exists } => self.exec_drop_table(name, if_exists),
            SQLCommand::AlterTable { table, changes } => self.exec_alter_table(table, changes),
            SQLCommand::CreateIndex {
                name,
                table,
                keys,
                condition,
                index_type,
                if_not_exists,
            } => self.exec_create_index(name, table, keys, condition, index_type, if_not_exists),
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
            } => self.exec_insert_values(&table, columns, rows),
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

    fn run_in_concurrent_tx(&mut self, command: SQLCommand) -> Result<Output, FerrousDBError> {
        let ctx = self.concurrent_tx.as_mut().unwrap();
        let is_read = matches!(
            command,
            SQLCommand::SelectFrom(_)
                | SQLCommand::ExtendedQuery(_)
                | SQLCommand::ExplainQueryPlan(_)
                | SQLCommand::PragmaForeignKeys { .. }
        );
        let out = ctx.staging.run(command.clone())?;
        if !is_read {
            match &command {
                SQLCommand::InsertInto { table, .. }
                | SQLCommand::InsertSelect { table, .. }
                | SQLCommand::Update { table, .. }
                | SQLCommand::DeleteFrom { table, .. } => {
                    ctx.touched_tables.insert(table.clone());
                }
                SQLCommand::CreateTable { name, .. } | SQLCommand::DropTable { name, .. } => {
                    ctx.touched_tables.insert(name.clone());
                    ctx.touched_schema = true;
                }
                SQLCommand::AlterTable { table, .. } => {
                    ctx.touched_tables.insert(table.clone());
                    ctx.touched_schema = true;
                }
                _ => {
                    ctx.touched_schema = true;
                }
            }
            ctx.queued.push(command);
        }
        Ok(out)
    }

    pub(crate) fn run_query_command(
        &self,
        command: SQLCommand,
    ) -> Result<ResultSet, FerrousDBError> {
        let _running = clock::start();
        if let Some(ctx) = &self.concurrent_tx {
            return match command {
                SQLCommand::SelectFrom(select) => ctx.staging.select(&select),
                SQLCommand::ExtendedQuery(sql) => {
                    crate::core::advanced_sql::execute_advanced_sql(&ctx.staging, &sql)
                }
                SQLCommand::ExplainQueryPlan(select) => ctx.staging.explain(&select),
                _ => Err(FerrousDBError::ParseError(
                    "Only SELECT queries are allowed in query()".to_string(),
                )),
            };
        }
        match command {
            SQLCommand::SelectFrom(select) => self.run_select(&select),
            SQLCommand::ExtendedQuery(sql) => self.run_extended_query(&sql),
            SQLCommand::ExplainQueryPlan(select) => self.run_explain(&select),
            _ => Err(FerrousDBError::ParseError(
                "Only SELECT queries are allowed in query()".to_string(),
            )),
        }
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
        let cat = self.db.load_catalog(&view)?;
        f(&view, &cat)
    }

    fn run_select(&self, select: &Select) -> Result<ResultSet, FerrousDBError> {
        if let Some(active) = &self.active_tx {
            return execute_select_paged(&active.tx, &active.catalog, select);
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog(&view)?;
        execute_select_paged(&view, &cat, select)
    }

    fn run_extended_query(&self, sql: &str) -> Result<ResultSet, FerrousDBError> {
        if let Some(active) = &self.active_tx {
            let temp = materialize_full_for_integrity(&active.tx, &active.catalog)?;
            return crate::core::advanced_sql::execute_advanced_sql(&temp, sql);
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog(&view)?;
        let temp = materialize_full_for_integrity(&view, &cat)?;
        crate::core::advanced_sql::execute_advanced_sql(&temp, sql)
    }

    fn run_explain(&self, select: &Select) -> Result<ResultSet, FerrousDBError> {
        if let Some(active) = &self.active_tx {
            return execute_explain_paged(&active.tx, &active.catalog, select);
        }
        let view = self.db.backend.begin_read()?;
        let cat = self.db.load_catalog(&view)?;
        execute_explain_paged(&view, &cat, select)
    }

    // -----------------------------------------------------------------------
    // Direct Paged DML
    // -----------------------------------------------------------------------

    fn exec_insert_values(
        &mut self,
        table_name: &str,
        columns: Option<Vec<String>>,
        rows: Vec<Vec<Inserted>>,
    ) -> Result<Output, FerrousDBError> {
        let count = self.with_atomic_write(|conn| {
            let mut done = PagedDone::with_cdc(conn.db.cdc.has_subscribers());
            let inserted = {
                let active = conn.active_tx.as_mut().unwrap();
                let tmeta = active
                    .catalog
                    .tables
                    .get(table_name)
                    .ok_or_else(|| table_or_view_err(&active.catalog, table_name))?;
                let empty_table = tmeta.empty_table();
                let defaults = Defaults::of(&empty_table)?;
                let target_cols = resolve_insert_columns(&empty_table, columns.as_deref())?;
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
        query: &Select,
    ) -> Result<Output, FerrousDBError> {
        let count = self.with_atomic_write(|conn| {
            // Read source rows first (before mutating target — handles self-insert cleanly!).
            let result_set = {
                let active = conn.active_tx.as_ref().unwrap();
                execute_select_paged(&active.tx, &active.catalog, query)?
            };
            let mut done = PagedDone::with_cdc(conn.db.cdc.has_subscribers());
            let inserted = {
                let active = conn.active_tx.as_mut().unwrap();
                let tmeta = active
                    .catalog
                    .tables
                    .get(table_name)
                    .ok_or_else(|| table_or_view_err(&active.catalog, table_name))?;
                let empty_table = tmeta.empty_table();
                let defaults = Defaults::of(&empty_table)?;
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
            let mut done = PagedDone::with_cdc(conn.db.cdc.has_subscribers());
            let updated = {
                let active = conn.active_tx.as_mut().unwrap();
                let tmeta = active
                    .catalog
                    .tables
                    .get(table_name)
                    .ok_or_else(|| table_or_view_err(&active.catalog, table_name))?;
                let empty_table = tmeta.empty_table();
                let defaults = Defaults::of(&empty_table)?;
                let generated = Generated::of(&empty_table)?;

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
                            let kind = scalar.bind(&empty_table)?;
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

                let row_ids: Vec<RowId> = matched_rows.iter().map(|r| r.id).collect();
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
                    &row_ids,
                    &new_vals,
                    &set_cols,
                    &mut done,
                )?;
                paged_follow_fks(&mut active.tx, &mut active.catalog, moved, &mut done)?;
                paged_check_constraints(&active.tx, &active.catalog, &done)?;
                row_ids.len()
            };
            conn.fire_triggers(done.events)?;
            Ok(updated)
        })?;
        Ok(Output::Affected {
            rows: count,
            message: format!("{count} row(s) updated in table '{table_name}'"),
        })
    }

    fn exec_delete(
        &mut self,
        table_name: &str,
        condition: Option<String>,
    ) -> Result<Output, FerrousDBError> {
        let count = self.with_atomic_write(|conn| {
            let mut done = PagedDone::with_cdc(conn.db.cdc.has_subscribers());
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
                let row_ids: Vec<RowId> = matched.iter().map(|r| r.id).collect();
                let moved = paged_delete_rows(
                    &mut active.tx,
                    &mut active.catalog,
                    table_name,
                    &row_ids,
                    &mut done,
                )?;
                paged_follow_fks(&mut active.tx, &mut active.catalog, moved, &mut done)?;
                paged_check_constraints(&active.tx, &active.catalog, &done)?;
                row_ids.len()
            };
            conn.fire_triggers(done.events)?;
            Ok(deleted)
        })?;
        Ok(Output::Affected {
            rows: count,
            message: format!("{count} row(s) deleted from table '{table_name}'"),
        })
    }

    // -----------------------------------------------------------------------
    // Trigger Execution
    // -----------------------------------------------------------------------

    fn fire_triggers(&mut self, events: Vec<Event>) -> Result<(), FerrousDBError> {
        if self.db.cdc.has_subscribers() {
            if let Some(active) = self.active_tx.as_mut() {
                for ev in &events {
                    let lsn = self.db.cdc.next_lsn();
                    if let Some(cdc_ev) = ev.to_cdc_event(lsn) {
                        active.pending_cdc.push(cdc_ev);
                    }
                }
            }
        }
        for event in events {
            let matching_triggers: Vec<Trigger> = {
                let active = self.active_tx.as_ref().unwrap();
                let Some(tmeta) = active.catalog.tables.get(event.table()) else {
                    continue;
                };
                let empty_table = tmeta.empty_table();
                let mut trigs: Vec<Trigger> = active
                    .catalog
                    .triggers
                    .values()
                    .map(|tm| &tm.trigger)
                    .filter(|t| {
                        t.table == event.table()
                            && !self.firing_triggers.contains(&t.name)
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
                object_id: oid,
                name: name.clone(),
                root_page,
                next_id: 1,
                row_count: 0,
                schema: shell.schema,
                constraints: shell.constraints,
                dirty: true,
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
            for (other_name, other) in &active.catalog.tables {
                if other_name == &name {
                    continue;
                }
                for (fk_col, fk_ref) in other.to_schema().foreign_keys() {
                    if fk_ref.table == name {
                        return Err(FerrousDBError::ConstraintViolation(format!(
                            "Table '{name}' cannot be dropped: {other_name}.{fk_col} references it"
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
            for iname in old_named {
                if let Some(imeta) = active.catalog.indexes.remove(&iname) {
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
                object_id: new_oid,
                name: new_name.clone(),
                root_page: new_root,
                next_id: altered.next_id,
                row_count: altered.rows.len() as u64,
                schema: altered.schema,
                constraints: altered.constraints,
                dirty: true,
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
                        object_id: ioid,
                        name: iname.clone(),
                        table_name: new_name.clone(),
                        root_page: iroot,
                        keys: idx.keys().to_vec(),
                        condition: idx.condition().map(str::to_string),
                        index_type: *idx.index_type(),
                        is_internal_key: false,
                        key_columns: Vec::new(),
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
                        meta.schema = other_t.schema;
                        meta.constraints = other_t.constraints;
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

    fn exec_create_index(
        &mut self,
        name: Option<String>,
        table: String,
        keys: Vec<IndexKey>,
        condition: Option<String>,
        index_type: IndexType,
        if_not_exists: bool,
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
                object_id: oid,
                name: final_name.clone(),
                table_name: table,
                root_page,
                keys,
                condition,
                index_type,
                is_internal_key: false,
                key_columns: Vec::new(),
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
                    crate::core::fts::index_document(&mut active.tx, &mut root, row.id, text)?;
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

            let mut hnsw = crate::core::vector::HnswIndex::new(parsed_metric);
            let rows = crate::core::paged::table_scan_all(&active.tx, &tmeta)?;
            for row in rows {
                if let Some(Some(DataType::Blob(bytes))) = row.values.get(col_idx) {
                    let vec = crate::core::vector::decode_vector(bytes)?;
                    hnsw.insert(row.id as u64, vec)?;
                }
            }
            let root = crate::core::vector::save_hnsw_to_btree(&mut active.tx, None, &hnsw)?;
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
        query: Select,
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
}

// ===========================================================================
// Paged SELECT & EXPLAIN Execution (Fast Paths + General Fallback)
// ===========================================================================

fn execute_select_paged<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    select: &Select,
) -> Result<ResultSet, FerrousDBError> {
    // 1. Cost-Based Planner -> Streaming Volcano Executor (O(1) COUNT,
    //    Index-Only Range Count, Composite/Single Index Prefix Scan, Indexed
    //    ORDER BY LIMIT, Streaming Top-N Heap, Streaming Filter+Limit).
    let plan = crate::core::planner::CostBasedPlanner::plan_select(catalog, select)?;
    if let Some(rs) = crate::core::executor::execute_physical_plan(reader, catalog, &plan, select)?
    {
        return Ok(rs);
    }

    // 2. General fallback for joins, views, GROUP BY, HAVING, DISTINCT, complex expressions.
    let needed = referenced_tables(catalog, select);
    let pure_table_scan = select.joins.is_empty()
        && select.condition.is_none()
        && select
            .from
            .as_ref()
            .is_some_and(|r| catalog.tables.contains_key(&r.table));
    let indexed_tables = if pure_table_scan {
        HashSet::new()
    } else {
        needed.clone()
    };
    let temp = materialize_subset(reader, catalog, &needed, &indexed_tables)?;
    temp.select(select)
}

fn execute_explain_paged<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    select: &Select,
) -> Result<ResultSet, FerrousDBError> {
    let needed = referenced_tables(catalog, select);
    let temp = materialize_subset(reader, catalog, &needed, &needed)?;
    temp.explain(select)
}

// ===========================================================================
// Helpers for Materializing Scoped Subsets & Schema Validation
// ===========================================================================

fn referenced_tables(catalog: &CatalogState, select: &Select) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut queue: Vec<String> = select.relations().map(|r| r.table.clone()).collect();
    let mut seen_views = HashSet::new();
    while let Some(name) = queue.pop() {
        if catalog.tables.contains_key(&name) {
            out.insert(name);
        } else if let Some(vmeta) = catalog.views.get(&name) {
            if seen_views.insert(name) {
                if let Ok(SQLCommand::SelectFrom(vsel)) = parse_sql(&vmeta.view.query) {
                    queue.extend(vsel.relations().map(|r| r.table.clone()));
                }
            }
        }
    }
    out
}

fn empty_tables_map(catalog: &CatalogState) -> HashMap<String, Table> {
    catalog
        .tables
        .iter()
        .map(|(k, v)| (k.clone(), v.empty_table()))
        .collect()
}

fn materialize_schema_only(catalog: &CatalogState) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    for (name, tmeta) in &catalog.tables {
        db.tables.insert(name.clone(), tmeta.empty_table());
    }
    for (name, imeta) in &catalog.indexes {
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
        }
    }
    db.indexes
        .retain(|_, idx| tables_indexed.contains(idx.table_name()));
    for (iname, imeta) in &catalog.indexes {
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
        for (_, fk) in tmeta.to_schema().foreign_keys() {
            needed.insert(fk.table);
        }
    }
    for (other_name, other) in &catalog.tables {
        if other
            .to_schema()
            .foreign_keys()
            .iter()
            .any(|(_, fk)| fk.table == target)
        {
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
        1 => format!("Data inserted into table '{table}' successfully"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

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
}
