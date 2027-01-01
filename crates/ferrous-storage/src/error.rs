use std::io;
use thiserror::Error;

/// Errors produced by the paged storage engine.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("not a FerrousDB database file")]
    NotADatabase,

    #[error(
        "unsupported database format version {found} (this build supports version {supported})"
    )]
    UnsupportedVersion { found: u32, supported: u32 },

    #[error("corrupt storage data: {0}")]
    Corrupt(String),

    #[error("database is busy (write lock held by another connection or process)")]
    Busy,

    #[error("concurrent write conflict: {0}")]
    Conflict(String),

    #[error("database is opened read-only")]
    ReadOnly,

    #[error("page {0} is out of range")]
    PageOutOfRange(u32),

    #[error("page is full")]
    PageFull,

    #[error("transaction is already active")]
    TransactionActive,

    #[error("no active transaction")]
    NoTransaction,

    #[error("savepoint '{0}' not found")]
    SavepointNotFound(String),

    #[error("key too large for B+Tree page ({len} bytes, max {max})")]
    KeyTooLarge { len: usize, max: usize },

    #[error("buffer pool exhausted: all frames are pinned")]
    BufferPoolExhausted,

    /// What asked for it has to stop, as `Pager::begin_write_unless` was told.
    #[error("the operation was asked to stop")]
    Interrupted,
}

pub type Result<T> = std::result::Result<T, StorageError>;
