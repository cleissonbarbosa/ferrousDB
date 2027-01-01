//! Embedded SQL database written in Rust with PostgreSQL-strict typing and a
//! Format v2 paged B+Tree + Write-Ahead Log (WAL) storage engine.
//!
//! FerrousDB is built to be safe and ergonomic for both application developers
//! and AI coding agents:
//!
//! - **Actionable diagnostics:** Every [`FerrousDBError`] can be converted into
//!   a structured [`Diagnostic`] carrying a stable [`ErrorCode`], source
//!   [`ErrorLocation`], closest-name suggestions, and a hint describing what to
//!   write instead.
//! - **Engine-enforced guardrails:** [`ExecutionLimits`] (read-only mode, no
//!   `UPDATE`/`DELETE` without `WHERE`, no `DROP`, row-change caps) live inside
//!   the engine and apply uniformly across Rust, the CLI, MCP, PostgreSQL wire
//!   protocol, C-ABI, and WebAssembly.
//! - **Reversible workflows:** Dry-run any statement with [`Connection::preview`],
//!   track step-level audit trails with [`Connection::audit_history`] /
//!   [`Connection::undo_steps`], save Format v2 restore points with
//!   [`Connection::create_restore_point`], or experiment on isolated branches
//!   with [`Connection::branch_create`] and [`Connection::branch_diff`].
//! - **Production storage & search:** 4 KiB slotted pages with CRC-32C
//!   checksums, binary WAL with multi-reader Snapshot Isolation, optimistic
//!   MVCC (`BEGIN CONCURRENT`), [`Database::open_encrypted`]
//!   (XChaCha20-Poly1305), [`Database::subscribe_cdc`], WAL frame replication,
//!   Full-Text Search (BM25), Vector Search (HNSW), and Hybrid Reciprocal Rank
//!   Fusion.
//!
//! # Quick Start
//!
//! ```rust
//! use ferrous_db::{params, DataType, Database, Output};
//!
//! let db = Database::in_memory();
//! let mut conn = db.connect();
//!
//! conn.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")?;
//! conn.execute_with(
//!     "INSERT INTO users VALUES (?, ?), (?, ?)",
//!     params![1, "Ann", 2, "Bob"],
//! )?;
//!
//! if let Output::Rows(result) = conn.execute("SELECT name FROM users WHERE id = 2")? {
//!     assert_eq!(result.rows, vec![vec![Some(DataType::Text("Bob".into()))]]);
//! }
//! # Ok::<(), ferrous_db::FerrousDBError>(())
//! ```
//!
//! # Safety Limits & Dry-Run Preview
//!
//! ```rust
//! use ferrous_db::{Database, ErrorCode, ExecutionLimits};
//!
//! let db = Database::in_memory();
//! let mut conn = db.connect_with_limits(ExecutionLimits {
//!     allow_unfiltered_write: false,
//!     allow_drop: false,
//!     max_rows_affected: Some(10),
//!     ..ExecutionLimits::default()
//! });
//!
//! conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, price INTEGER)")?;
//! conn.execute("INSERT INTO items VALUES (1, 100), (2, 200)")?;
//!
//! // Preview a write inside a savepoint without mutating the database:
//! let preview = conn.preview("UPDATE items SET price = 250 WHERE id = 2")?;
//! assert_eq!(preview.rows_affected, 1);
//!
//! // Unfiltered DELETE is refused by the engine itself:
//! let err = conn.execute("DELETE FROM items").unwrap_err();
//! let diag = conn.diagnose(&err, Some("DELETE FROM items"));
//! assert_eq!(diag.code, ErrorCode::Limit.as_str());
//! # Ok::<(), ferrous_db::FerrousDBError>(())
//! ```
//!
//! # Key Entry Points
//!
//! - [`Database`] / [`Connection`] / [`AsyncDatabase`] — primary paged engine
//!   handles (disk, `:memory:`, encrypted, custom [`DynVfsBackend`], or CoW
//!   branch overlays).
//! - [`Statement`] & [`params!`] — prepared statements and safe parameter
//!   binding.
//! - [`ExecutionLimits`], [`PreviewResult`], [`AuditEntry`],
//!   [`RestorePointInfo`], [`BranchInfo`], [`BranchDiff`], [`MergeReport`] —
//!   safety, audit, restore, and branching primitives.
//! - [`Diagnostic`] & [`ErrorCode`] — structured machine-readable error reports.

mod core;

pub use ferrous_storage::{
    block_on, AsyncVfs, AsyncVfsFile, CheckpointMode, CheckpointStats, CowOverlayVfs, DynVfs,
    DynVfsBackend, DynVfsFile, EncryptedVfs, FaultInjectVfs, OpenFlags, OpenOptions,
    PhysicalIntegrityReport, SyncMode, ThreadedAsyncVfs, Vfs, VfsFile, WalFrameRecord,
};

pub use core::engine::async_connection::AsyncConnection;
pub use core::engine::branch::{
    BranchDiff, BranchInfo, MergeConflict, MergeReport, MergeStrategy, DEFAULT_BRANCH,
};
pub use core::engine::cdc::{CdcEvent, CdcSubscription, DEFAULT_CDC_CAPACITY};
pub use core::engine::database::{AsyncDatabase, Connection, Database};
pub use core::engine::db::*;
pub use core::engine::edits::{EditError, EditedRow, RowEdits, RowUpdate};
pub use core::engine::integrity::{Fault, Integrity, Problem};
pub use core::engine::paged::{IndexSchema, SchemaSnapshot, TableSchema};
pub use core::engine::safety::{
    schema_diff_sql, AuditEntry, ExecutionLimits, PreviewResult, RestorePointInfo, RowChange,
};
pub use core::engine::sqlite_import::SqliteImportReport;
pub use core::expr::condition::{columns_in_condition, rename_in_condition};
pub use core::expr::names::sql_name;
pub use core::expr::params::Param;
pub use core::parser::*;
pub use core::query::planner::{LogicalPlan, PhysicalPlan, PlanCost};
pub use core::query::prepared::Statement;
pub use core::query::select::{self as query, Output, ResultSet};
pub use core::query::stats::{ColumnStats, TableStats};
#[cfg(target_arch = "wasm32")]
pub use core::runtime::clock::set_host_clock;
pub use core::runtime::diagnostic::{Diagnostic, ErrorCode, ErrorLocation};
pub use core::runtime::error_handling::*;
pub use core::runtime::stop::InterruptHandle;
pub use core::schema::alter::{Alteration, Place};
pub use core::schema::generated::{columns_in_expression, rename_in_expression};
pub use core::schema::index::{Index, IndexKey, IndexType, IndexedValue};
pub use core::schema::row::*;
pub use core::schema::table::*;
pub use core::schema::trigger::{Trigger, TriggerEvent};
pub use core::schema::view::View;
pub use core::search::fts::{fts_matches, fts_relevance_score, tokenize};
pub use core::search::vector::{
    cosine_distance, decode_vector, dot_product, encode_vector, l2_distance, parse_vector_text,
    HnswIndex, VectorMetric,
};
