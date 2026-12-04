mod core;

pub use ferrous_storage::{
    block_on, AsyncVfs, AsyncVfsFile, CheckpointMode, CheckpointStats, CowOverlayVfs, DynVfs,
    DynVfsBackend, DynVfsFile, EncryptedVfs, FaultInjectVfs, OpenFlags, OpenOptions,
    PhysicalIntegrityReport, SyncMode, ThreadedAsyncVfs, Vfs, VfsFile, WalFrameRecord,
};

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
pub use core::runtime::diagnostic::{Diagnostic, ErrorCode, ErrorLocation};
pub use core::runtime::error_handling::*;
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
