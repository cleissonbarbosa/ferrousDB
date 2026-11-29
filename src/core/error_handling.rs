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
}
