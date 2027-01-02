use ferrous_storage::StorageError;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum FerrousDBError {
    #[error("Table '{0}' not found")]
    TableNotFound(String),

    #[error("Column '{0}' not found")]
    ColumnNotFound(String),

    #[error("Type mismatch for column '{0}'")]
    TypeMismatch(String),

    #[error("Parse error: {0}")]
    ParseError(String),

    /// An expression that has no value, such as `1 / 0`.
    #[error("Evaluation error: {0}")]
    Evaluation(String),

    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("Table '{0}' already exists")]
    TableExists(String),

    #[error("Index on '{0}' not found")]
    IndexNotFound(String),

    #[error("View '{0}' not found")]
    ViewNotFound(String),

    #[error("Recover Error: '{0}'")]
    RecoveryError(String),

    #[error("Constraint violation: {0}")]
    ConstraintViolation(String),

    #[error("'{path}' is not a valid FerrousDB file: {reason}")]
    CorruptDatabase { path: String, reason: String },

    /// The file has what this version does not know.
    #[error("'{path}' was made by a newer version of FerrousDB (file format {version})")]
    NewerDatabase { path: String, version: u32 },

    #[error("Unsupported column type '{0}'")]
    UnsupportedType(String),

    /// The database is open, in this process or another, by something other
    /// than a copy of it.
    #[error("Database '{path}' is already open in another session")]
    DatabaseLocked { path: String },

    #[error("Database is busy: write lock timed out")]
    Busy,

    #[error("Database is opened read-only")]
    ReadOnly,

    #[error("Concurrent write conflict: {0}")]
    Conflict(String),

    #[error("Execution limit exceeded: {0}")]
    LimitExceeded(String),

    /// An [`InterruptHandle`](crate::InterruptHandle) asked the statement to
    /// stop. It changed nothing.
    #[error("The statement was interrupted")]
    Interrupted,

    /// The file is encrypted, and the key given does not open it: it is not
    /// the key the file was written with, or the file was changed after. The
    /// two cannot be told apart.
    #[error("The key does not open the encrypted database '{path}': it is not the key it was written with, or the file was changed")]
    WrongKey { path: String },
}

impl FerrousDBError {
    pub(crate) fn from_storage(err: StorageError, path: impl std::fmt::Display) -> Self {
        match err {
            StorageError::Io(io) if ferrous_storage::is_authentication_failure(&io) => {
                FerrousDBError::WrongKey {
                    path: path.to_string(),
                }
            }
            StorageError::Io(io) => FerrousDBError::IoError(io),
            StorageError::NotADatabase => FerrousDBError::CorruptDatabase {
                path: path.to_string(),
                reason: "it does not start as a FerrousDB v2 database".to_string(),
            },
            StorageError::UnsupportedVersion { found, supported } if found > supported => {
                FerrousDBError::NewerDatabase {
                    path: path.to_string(),
                    version: found,
                }
            }
            StorageError::UnsupportedVersion { found, supported } => {
                FerrousDBError::CorruptDatabase {
                    path: path.to_string(),
                    reason: format!(
                        "its format is version {found}, which is no longer supported (expected version {supported})"
                    ),
                }
            }
            StorageError::Corrupt(reason) => FerrousDBError::CorruptDatabase {
                path: path.to_string(),
                reason,
            },
            StorageError::Busy => FerrousDBError::Busy,
            StorageError::Conflict(msg) => FerrousDBError::Conflict(msg),
            StorageError::ReadOnly => FerrousDBError::ReadOnly,
            StorageError::Interrupted => crate::core::stop::why(),
            StorageError::SavepointNotFound(name) => {
                FerrousDBError::ParseError(format!("No savepoint named '{name}'"))
            }
            other => FerrousDBError::CorruptDatabase {
                path: path.to_string(),
                reason: other.to_string(),
            },
        }
    }
}

impl From<StorageError> for FerrousDBError {
    fn from(err: StorageError) -> Self {
        Self::from_storage(err, "<database>")
    }
}
