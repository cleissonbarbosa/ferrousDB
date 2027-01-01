//! Structured diagnostics built alongside [`FerrousDBError`].
//!
//! `FerrousDBError`'s `Display` messages are relied on by `compat/src/random/refusal.rs`,
//! `docs/sql.md`, and `gui/src/explain.rs`, so [`Diagnostic`] keeps the original
//! message intact and attaches a stable error code (matching `FERROUS_ERR_*` in
//! `crates/ferrous-ffi`), a 1-based source location when known, an actionable
//! hint saying what to write instead, and closest schema names for unknown
//! identifiers.

use serde::{Deserialize, Serialize};
use sqlparser::tokenizer::{Token, Tokenizer};

use crate::core::{
    engine::paged::SchemaSnapshot, parser::dialect::FerrousDialect,
    runtime::error_handling::FerrousDBError,
};

/// Stable error categories aligned with `FERROUS_ERR_*` in the C API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ErrorCode {
    Internal,
    Syntax,
    Constraint,
    Type,
    NotFound,
    Busy,
    ReadOnly,
    Conflict,
    Io,
    Limit,
    Interrupt,
}

impl ErrorCode {
    /// Stable symbolic identifier (matches the C macro name in `ferrousdb.h`).
    pub const fn as_str(self) -> &'static str {
        match self {
            ErrorCode::Internal => "FERROUS_ERR",
            ErrorCode::Syntax => "FERROUS_ERR_SYNTAX",
            ErrorCode::Constraint => "FERROUS_ERR_CONSTRAINT",
            ErrorCode::Type => "FERROUS_ERR_TYPE",
            ErrorCode::NotFound => "FERROUS_ERR_NOT_FOUND",
            ErrorCode::Busy => "FERROUS_ERR_BUSY",
            ErrorCode::ReadOnly => "FERROUS_ERR_READONLY",
            ErrorCode::Conflict => "FERROUS_ERR_CONFLICT",
            ErrorCode::Io => "FERROUS_ERR_IO",
            ErrorCode::Limit => "FERROUS_ERR_LIMIT",
            ErrorCode::Interrupt => "FERROUS_ERR_INTERRUPT",
        }
    }

    /// Stable numeric code (matches the integer constants in `ferrousdb.h`).
    pub const fn numeric_code(self) -> i32 {
        match self {
            ErrorCode::Internal => 1,
            ErrorCode::Syntax => 2,
            ErrorCode::Constraint => 3,
            ErrorCode::Type => 4,
            ErrorCode::NotFound => 5,
            ErrorCode::Busy => 6,
            ErrorCode::ReadOnly => 7,
            ErrorCode::Conflict => 8,
            ErrorCode::Io => 9,
            ErrorCode::Limit => 10,
            ErrorCode::Interrupt => 11,
        }
    }
}

/// 1-based line and column position within a SQL statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorLocation {
    pub line: usize,
    pub column: usize,
}

/// Machine-readable diagnostic produced from a [`FerrousDBError`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub code: String,
    pub numeric_code: i32,
    pub variant: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<ErrorLocation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggestions: Vec<String>,
}

impl Diagnostic {
    /// Maps any [`FerrousDBError`] variant to its stable [`ErrorCode`].
    pub const fn code_of(err: &FerrousDBError) -> ErrorCode {
        match err {
            FerrousDBError::ParseError(_) | FerrousDBError::UnsupportedType(_) => ErrorCode::Syntax,
            FerrousDBError::ConstraintViolation(_) | FerrousDBError::TableExists(_) => {
                ErrorCode::Constraint
            }
            FerrousDBError::TypeMismatch(_) | FerrousDBError::Evaluation(_) => ErrorCode::Type,
            FerrousDBError::TableNotFound(_)
            | FerrousDBError::ColumnNotFound(_)
            | FerrousDBError::IndexNotFound(_)
            | FerrousDBError::ViewNotFound(_) => ErrorCode::NotFound,
            FerrousDBError::Busy | FerrousDBError::DatabaseLocked { .. } => ErrorCode::Busy,
            FerrousDBError::ReadOnly => ErrorCode::ReadOnly,
            FerrousDBError::Conflict(_) => ErrorCode::Conflict,
            FerrousDBError::LimitExceeded(_) => ErrorCode::Limit,
            FerrousDBError::Interrupted => ErrorCode::Interrupt,
            FerrousDBError::IoError(_)
            | FerrousDBError::CorruptDatabase { .. }
            | FerrousDBError::NewerDatabase { .. }
            | FerrousDBError::WrongKey { .. }
            | FerrousDBError::RecoveryError(_) => ErrorCode::Io,
        }
    }

    /// Stable Rust variant name for `err`.
    pub const fn variant_name(err: &FerrousDBError) -> &'static str {
        match err {
            FerrousDBError::TableNotFound(_) => "TableNotFound",
            FerrousDBError::ColumnNotFound(_) => "ColumnNotFound",
            FerrousDBError::TypeMismatch(_) => "TypeMismatch",
            FerrousDBError::ParseError(_) => "ParseError",
            FerrousDBError::Evaluation(_) => "Evaluation",
            FerrousDBError::IoError(_) => "IoError",
            FerrousDBError::TableExists(_) => "TableExists",
            FerrousDBError::IndexNotFound(_) => "IndexNotFound",
            FerrousDBError::ViewNotFound(_) => "ViewNotFound",
            FerrousDBError::RecoveryError(_) => "RecoveryError",
            FerrousDBError::ConstraintViolation(_) => "ConstraintViolation",
            FerrousDBError::CorruptDatabase { .. } => "CorruptDatabase",
            FerrousDBError::NewerDatabase { .. } => "NewerDatabase",
            FerrousDBError::UnsupportedType(_) => "UnsupportedType",
            FerrousDBError::DatabaseLocked { .. } => "DatabaseLocked",
            FerrousDBError::Busy => "Busy",
            FerrousDBError::ReadOnly => "ReadOnly",
            FerrousDBError::Conflict(_) => "Conflict",
            FerrousDBError::LimitExceeded(_) => "LimitExceeded",
            FerrousDBError::Interrupted => "Interrupted",
            FerrousDBError::WrongKey { .. } => "WrongKey",
        }
    }

    /// Builds a structured [`Diagnostic`] from `err`, optional original SQL, and
    /// optional current [`SchemaSnapshot`] for closest-name suggestions.
    pub fn from_error(
        err: &FerrousDBError,
        sql: Option<&str>,
        schema: Option<&SchemaSnapshot>,
    ) -> Self {
        let code = Self::code_of(err);
        let message = err.to_string();
        let location = extract_location(err, sql);
        let suggestions = find_suggestions(err, schema);
        let hint = build_hint(err, sql, &suggestions);
        Diagnostic {
            code: code.as_str().to_string(),
            numeric_code: code.numeric_code(),
            variant: Self::variant_name(err).to_string(),
            message,
            location,
            hint,
            suggestions,
        }
    }

    /// Creates a diagnostic for a non-engine error (e.g. invalid CLI/FFI input).
    pub fn plain(
        code: ErrorCode,
        variant: impl Into<String>,
        message: impl Into<String>,
        hint: Option<String>,
    ) -> Self {
        Diagnostic {
            code: code.as_str().to_string(),
            numeric_code: code.numeric_code(),
            variant: variant.into(),
            message: message.into(),
            location: None,
            hint,
            suggestions: Vec::new(),
        }
    }

    /// Serializes this diagnostic as compact JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            format!(
                "{{\"code\":\"{}\",\"numeric_code\":{},\"variant\":\"{}\",\"message\":\"{}\"}}",
                self.code,
                self.numeric_code,
                self.variant,
                self.message.replace('"', "\\\"")
            )
        })
    }
}

fn extract_location(err: &FerrousDBError, sql: Option<&str>) -> Option<ErrorLocation> {
    if let FerrousDBError::ParseError(detail) = err {
        if let Some(loc) = parse_sqlparser_location(detail) {
            return Some(loc);
        }
    }
    let sql = sql?;
    let target_ident = match err {
        FerrousDBError::TableNotFound(n)
        | FerrousDBError::ColumnNotFound(n)
        | FerrousDBError::IndexNotFound(n)
        | FerrousDBError::ViewNotFound(n)
        | FerrousDBError::TableExists(n)
        | FerrousDBError::TypeMismatch(n) => Some(n.as_str()),
        FerrousDBError::UnsupportedType(n) => Some(n.split('(').next().unwrap_or(n)),
        _ => None,
    }?;
    locate_identifier_in_sql(sql, target_ident)
}

fn parse_sqlparser_location(detail: &str) -> Option<ErrorLocation> {
    let at = detail.rfind(" at Line: ")?;
    let rest = &detail[at + " at Line: ".len()..];
    let (line_str, col_rest) = rest.split_once(", Column: ")?;
    let col_digits: String = col_rest
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let line = line_str.trim().parse::<usize>().ok()?;
    let column = col_digits.parse::<usize>().ok()?;
    if line > 0 && column > 0 {
        Some(ErrorLocation { line, column })
    } else {
        None
    }
}

fn locate_identifier_in_sql(sql: &str, name: &str) -> Option<ErrorLocation> {
    if name.is_empty() {
        return None;
    }
    let plain_name = name.rsplit('.').next().unwrap_or(name);
    let dialect = FerrousDialect;
    let tokens = Tokenizer::new(&dialect, sql)
        .tokenize_with_location()
        .ok()?;
    for twl in &tokens {
        if let Token::Word(word) = &twl.token {
            if word.value == plain_name || word.value.eq_ignore_ascii_case(plain_name) {
                let line = usize::try_from(twl.location.line).ok()?;
                let column = usize::try_from(twl.location.column).ok()?;
                if line > 0 && column > 0 {
                    return Some(ErrorLocation { line, column });
                }
            }
        }
    }
    None
}

fn find_suggestions(err: &FerrousDBError, schema: Option<&SchemaSnapshot>) -> Vec<String> {
    let Some(schema) = schema else {
        return Vec::new();
    };
    match err {
        FerrousDBError::TableNotFound(missing) => {
            let candidates: Vec<&str> = schema
                .tables
                .keys()
                .chain(schema.views.keys())
                .map(String::as_str)
                .collect();
            closest_names(missing, &candidates)
        }
        FerrousDBError::ViewNotFound(missing) => {
            let candidates: Vec<&str> = schema.views.keys().map(String::as_str).collect();
            closest_names(missing, &candidates)
        }
        FerrousDBError::IndexNotFound(missing) => {
            let candidates: Vec<&str> = schema.indexes.keys().map(String::as_str).collect();
            closest_names(missing, &candidates)
        }
        FerrousDBError::ColumnNotFound(missing) => {
            let (table_hint, col_name) = match missing.split_once('.') {
                Some((t, c)) => (Some(t), c),
                None => (None, missing.as_str()),
            };
            let mut candidates: Vec<&str> = Vec::new();
            if let Some(table_name) = table_hint {
                if let Some(table) = schema.tables.get(table_name) {
                    candidates.extend(table.columns.iter().map(|c| c.name.as_str()));
                }
            }
            if candidates.is_empty() {
                for table in schema.tables.values() {
                    candidates.extend(table.columns.iter().map(|c| c.name.as_str()));
                }
            }
            closest_names(col_name, &candidates)
        }
        _ => Vec::new(),
    }
}

fn closest_names(target: &str, candidates: &[&str]) -> Vec<String> {
    if target.is_empty() || candidates.is_empty() {
        return Vec::new();
    }
    let target_lower = target.to_ascii_lowercase();
    let max_dist = match target.chars().count() {
        0..=2 => 1,
        3..=6 => 2,
        _ => 3,
    };

    let mut scored: Vec<(usize, bool, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for &cand in candidates {
        if !seen.insert(cand) {
            continue;
        }
        let cand_lower = cand.to_ascii_lowercase();
        let dist = levenshtein(&target_lower, &cand_lower);
        let is_prefix =
            cand_lower.starts_with(&target_lower) || target_lower.starts_with(&cand_lower);
        if dist <= max_dist || (is_prefix && target_lower.len() >= 2) {
            // Exact case-insensitive match ranks first (distance 0).
            scored.push((dist, !is_prefix, cand.to_string()));
        }
    }
    scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    scored
        .into_iter()
        .take(3)
        .map(|(_, _, name)| name)
        .collect()
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ac) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

fn format_did_you_mean(suggestions: &[String], target: &str, kind: &str) -> Option<String> {
    if suggestions.is_empty() {
        return None;
    }
    let case_match = suggestions
        .iter()
        .find(|s| s.eq_ignore_ascii_case(target) && s.as_str() != target);
    if let Some(exact) = case_match {
        return Some(format!(
            "{kind} names are case-sensitive in FerrousDB; did you mean '{exact}'?"
        ));
    }
    let quoted: Vec<String> = suggestions.iter().map(|s| format!("'{s}'")).collect();
    Some(format!("Did you mean {}?", quoted.join(", ")))
}

fn build_hint(err: &FerrousDBError, sql: Option<&str>, suggestions: &[String]) -> Option<String> {
    match err {
        FerrousDBError::UnsupportedType(ty) => Some(hint_for_unsupported_type(ty)),
        FerrousDBError::TableNotFound(name) => format_did_you_mean(suggestions, name, "Table")
            .or_else(|| Some("Run .tables or inspect schema_snapshot() to list existing tables and views.".to_string())),
        FerrousDBError::ColumnNotFound(name) => format_did_you_mean(suggestions, name, "Column")
            .or_else(|| Some("Check the table definition with .schema or PRAGMA table_info('table').".to_string())),
        FerrousDBError::ViewNotFound(name) => format_did_you_mean(suggestions, name, "View")
            .or_else(|| Some("Run .tables to list existing views.".to_string())),
        FerrousDBError::IndexNotFound(name) => format_did_you_mean(suggestions, name, "Index")
            .or_else(|| Some("Run .indexes to list existing indexes.".to_string())),
        FerrousDBError::TableExists(name) => Some(format!(
            "Use CREATE TABLE IF NOT EXISTS {name} (...) or DROP TABLE {name} first."
        )),
        FerrousDBError::TypeMismatch(col) => Some(format!(
            "FerrousDB enforces strict column types for '{col}'; pass a value of the column's declared type or convert explicitly with CAST(value AS TYPE)."
        )),
        FerrousDBError::ReadOnly => Some(
            "This database is opened read-only; reopen without --read-only (or OpenOptions { read_only: false }) to modify data.".to_string(),
        ),
        FerrousDBError::Busy => Some(
            "Another connection holds the write lock; retry shortly or increase busy_timeout.".to_string(),
        ),
        FerrousDBError::DatabaseLocked { .. } => Some(
            "Another session holds an exclusive lock on this database file; close it before reopening.".to_string(),
        ),
        FerrousDBError::Conflict(_) => Some(
            "A concurrent transaction modified overlapping data; retry the BEGIN CONCURRENT transaction from a fresh snapshot.".to_string(),
        ),
        FerrousDBError::LimitExceeded(detail) => Some(hint_for_limit(detail)),
        FerrousDBError::Interrupted => Some(
            "It was asked to stop while it ran and changed nothing; run it again, or run one that reads less.".to_string(),
        ),
        FerrousDBError::CorruptDatabase { .. } => Some(
            "Verify the file is a FerrousDB Format v2 database (Format v1 files are not automatically migrated) and run PRAGMA integrity_check.".to_string(),
        ),
        FerrousDBError::NewerDatabase { .. } => Some(
            "Upgrade FerrousDB to a version that supports this file format.".to_string(),
        ),
        FerrousDBError::WrongKey { .. } => Some(
            "Open it again with the 32-byte key it was written with (Database::open_encrypted or FerrousDB::open_encrypted); nothing was changed.".to_string(),
        ),
        FerrousDBError::IoError(_) => Some(
            "Check file path, parent directory existence, disk space, and permissions.".to_string(),
        ),
        FerrousDBError::RecoveryError(_) => Some(
            "Inspect the database and WAL files or restore from a known-good copy.".to_string(),
        ),
        FerrousDBError::ConstraintViolation(detail) => Some(hint_for_constraint(detail)),
        FerrousDBError::Evaluation(detail) => Some(hint_for_evaluation(detail)),
        FerrousDBError::ParseError(detail) => hint_for_parse(detail, sql),
    }
}

fn hint_for_limit(detail: &str) -> String {
    if detail.contains("timeout_ms") {
        "It changed nothing. Read fewer rows with a WHERE, a LIMIT or an index (EXPLAIN QUERY PLAN tells what is read), join tables ON a column, split the work into smaller statements, or allow more time with --timeout / timeout_ms.".to_string()
    } else if detail.contains("WHERE") {
        "Add a WHERE clause to restrict which rows are modified, or relax allow_unfiltered_write if a full-table mutation is intended.".to_string()
    } else if detail.contains("DROP") {
        "DROP statements are disabled on this connection; inspect objects first or enable allow_drop.".to_string()
    } else if detail.contains("max_rows_affected") {
        "Narrow the statement with a more selective WHERE clause, split into smaller batches, or increase --max-rows / max_rows_affected.".to_string()
    } else if detail.contains("schema") {
        "Schema changes (DDL) are disabled on this connection; reopen without --no-schema to run DDL.".to_string()
    } else if detail.contains("write") {
        "Write statements (DML) are disabled on this connection; reopen without --no-write to mutate rows.".to_string()
    } else {
        "Adjust the statement to stay within the connection's ExecutionLimits.".to_string()
    }
}

fn hint_for_unsupported_type(ty: &str) -> String {
    let base = ty
        .split('(')
        .next()
        .unwrap_or(ty)
        .trim()
        .to_ascii_uppercase();
    match base.as_str() {
        "CHAR" | "CHARACTER" | "NCHAR" | "NVARCHAR" | "CLOB" | "STRING" | "TINYTEXT"
        | "MEDIUMTEXT" | "LONGTEXT" => {
            "Use TEXT (or VARCHAR(n)) for character strings. Supported types: INTEGER, REAL, TEXT, BOOLEAN, BLOB, VECTOR.".to_string()
        }
        "TINYINT" | "INT8" | "INT2" | "INT4" | "SMALLINT" | "MEDIUMINT" | "BIGINT"
        | "UNSIGNED" => {
            "Use INTEGER (64-bit signed integer). Supported types: INTEGER, REAL, TEXT, BOOLEAN, BLOB, VECTOR.".to_string()
        }
        "NUMERIC" | "DECIMAL" | "DEC" | "MONEY" | "FLOAT" | "DOUBLE" => {
            "Use REAL for 64-bit floating-point numbers, or store exact decimals as INTEGER minor units (e.g. cents).".to_string()
        }
        "DATE" | "DATETIME" | "TIMESTAMP" | "TIME" => {
            "Use TEXT with ISO-8601 values (e.g. '2024-03-15') or INTEGER Unix timestamps, and use DATE()/TIME()/STRFTIME() functions.".to_string()
        }
        "JSON" | "JSONB" => {
            "Use TEXT to store JSON and query it with ->, ->>, JSON_EXTRACT(), and JSON_OBJECT().".to_string()
        }
        "BYTEA" | "BINARY" | "VARBINARY" => {
            "Use BLOB for binary data (with x'0AFF' literals).".to_string()
        }
        _ => "Use one of the supported column types: INTEGER, REAL, TEXT, BOOLEAN, BLOB, or VECTOR.".to_string(),
    }
}

fn hint_for_constraint(detail: &str) -> String {
    if detail.starts_with("PRIMARY KEY constraint failed:") {
        "Provide an explicit unique non-NULL value for the PRIMARY KEY column (FerrousDB does not auto-generate values when NULL is inserted).".to_string()
    } else if detail.starts_with("UNIQUE constraint failed:") {
        "Choose a distinct value, or use INSERT OR IGNORE / INSERT ... ON CONFLICT (...) DO UPDATE SET ...".to_string()
    } else if detail.starts_with("NOT NULL constraint failed:") {
        "Provide a non-NULL value for this column or declare a DEFAULT value in the table schema."
            .to_string()
    } else if detail.starts_with("CHECK constraint failed:") {
        "Provide a value that satisfies the table's CHECK constraint (inspect it with .schema)."
            .to_string()
    } else if detail.starts_with("FOREIGN KEY constraint failed:") {
        "Insert the referenced parent row first (or delete/update dependent child rows before deleting the parent).".to_string()
    } else if detail.contains("is generated and cannot be given a value") {
        "Omit generated columns from INSERT/UPDATE column lists; FerrousDB computes them automatically.".to_string()
    } else if detail.contains("cannot be dropped:") || detail.contains("cannot be changed") {
        "Drop or update dependent views, triggers, indexes, or foreign keys first before altering or dropping this object.".to_string()
    } else {
        "Inspect table constraints with .schema and adjust the values or use ON CONFLICT handling."
            .to_string()
    }
}

fn hint_for_evaluation(detail: &str) -> String {
    if detail.contains("divides by zero") {
        "Guard against zero denominators with NULLIF(divisor, 0) or a CASE WHEN divisor = 0 THEN NULL ELSE ... END expression.".to_string()
    } else if detail.contains("cannot be read as INTEGER") {
        "Convert fractional numbers with CAST(ROUND(x) AS INTEGER) or pass text containing only a valid integer.".to_string()
    } else if detail.contains("cannot be read as") {
        "Ensure the value is a valid literal for the target type before applying CAST.".to_string()
    } else if detail.contains("does not fit an INTEGER") {
        "Keep integer arithmetic within signed 64-bit bounds (-9223372036854775808..=9223372036854775807) or cast to REAL.".to_string()
    } else if detail.contains("does not fit a REAL") {
        "Ensure floating-point expressions produce finite numbers (NaN and Infinity are refused)."
            .to_string()
    } else if detail.contains("is not a time:") {
        "Pass an ISO-8601 date/time string such as '2024-03-15', '2024-03-15 10:20:30', or '10:20'."
            .to_string()
    } else if detail.contains("before julian day 0") {
        "Keep dates between -4713-11-24 12:00:00 and 9999-12-31.".to_string()
    } else if detail.contains("is not a path in JSON") {
        "Write JSON paths starting with '$', such as '$.name' or '$.items[0]'.".to_string()
    } else if detail.contains("takes JSON, and") {
        "Pass valid JSON text (e.g. '{\"a\": 1}') to JSON functions.".to_string()
    } else if detail.contains("SUBSTR") && detail.contains("cannot start at 0") {
        "SUBSTR positions are 1-based (or negative from the end); use 1 instead of 0.".to_string()
    } else {
        "Check operand ranges, division by zero, and CAST conversions in the expression."
            .to_string()
    }
}

fn hint_for_parse(detail: &str, sql: Option<&str>) -> Option<String> {
    let sql_upper = sql.map(|s| s.to_ascii_uppercase()).unwrap_or_default();

    // 1. Specific refusal messages (covers all 52 `Not supported` cases in docs/compat.md).
    if detail.contains("Expected: a data type name") {
        return Some(
            "Every column in CREATE TABLE requires an explicit type: INTEGER, REAL, TEXT, BOOLEAN, BLOB, or VECTOR.".to_string(),
        );
    }
    if detail.contains("AUTOINCREMENT") {
        return Some(
            "Remove AUTOINCREMENT; use INTEGER PRIMARY KEY with explicit ids (or rowid)."
                .to_string(),
        );
    }
    if detail.contains("Anything before the name or after the columns of a CREATE TABLE") {
        return Some(
            "Remove table modifiers such as WITHOUT ROWID or STRICT; write CREATE TABLE name (col TYPE, ...).".to_string(),
        );
    }
    if detail.contains("TEMPORARY in CREATE TABLE") {
        return Some(
            "Temporary tables are not supported; create a regular table and DROP it when done, or use an in-memory database / branch.".to_string(),
        );
    }
    if detail.contains("TEMPORARY in CREATE VIEW") {
        return Some(
            "Temporary views are not supported; create a regular view with CREATE VIEW and DROP VIEW when done.".to_string(),
        );
    }
    if detail.contains("AS SELECT in CREATE TABLE") {
        return Some(
            "Create the table with explicit column types first (CREATE TABLE name (...)), then populate it with INSERT INTO name SELECT ...".to_string(),
        );
    }
    if detail.contains("Expected: identifier, found: [") {
        return Some(
            "Quote identifiers with double quotes (\"name\") or backticks (`name`) instead of square brackets [name].".to_string(),
        );
    }
    if detail.contains("Unsupported value ") {
        if detail.contains("it is the name of a column") {
            return Some(
                "Wrap text literals in single quotes ('text'); double quotes (\"name\") denote identifiers.".to_string(),
            );
        }
        return Some(
            "Use a signed 64-bit INTEGER, a REAL literal (e.g. 9.22e18), 'text' in single quotes, x'0AFF' for BLOB, true, or false.".to_string(),
        );
    }
    if detail.contains("PRIMARY KEY") && detail.contains("over several columns") {
        return Some(
            "Composite PRIMARY KEY is not supported; use a single-column PRIMARY KEY and enforce multi-column uniqueness with UNIQUE (col1, col2) or CREATE UNIQUE INDEX.".to_string(),
        );
    }
    if detail.contains("FOREIGN KEY") && detail.contains("over several columns") {
        return Some(
            "Composite FOREIGN KEY is not supported; reference a single-column PRIMARY KEY or UNIQUE key.".to_string(),
        );
    }
    if detail.contains("after column definition, found: ON") {
        return Some(
            "Column-level ON CONFLICT clauses are not supported in CREATE TABLE; handle conflicts at insert time with INSERT OR IGNORE, INSERT OR REPLACE, or INSERT ... ON CONFLICT (...) DO NOTHING|DO UPDATE.".to_string(),
        );
    }
    if detail.contains("foreign keys are always enforced") {
        return Some(
            "Foreign keys cannot be disabled in FerrousDB; insert parent rows first or delete/update dependent child rows first.".to_string(),
        );
    }
    if detail.contains("write STORED or VIRTUAL after the expression") {
        return Some(
            "Add STORED or VIRTUAL after the generated column expression, e.g. col INTEGER GENERATED ALWAYS AS (a * 2) VIRTUAL.".to_string(),
        );
    }
    if detail.contains("FROM in UPDATE is not supported") {
        return Some(
            "UPDATE ... FROM is not supported; query the source values first with SELECT and update target rows by key using WHERE.".to_string(),
        );
    }
    if detail.contains("Subqueries are not supported") {
        return Some(
            "A subquery is read in a SELECT, among its items, in WHERE and HAVING (alone, after IN and after EXISTS) and in FROM, and in the WHERE of UPDATE and DELETE. It is not read in ON, GROUP BY or ORDER BY, nor in SET, CHECK, triggers, generated columns and indexes. In a SELECT, give its value a name in a WITH or in a subquery in FROM and use the name; in SET, take the value from another table with UPDATE t SET a = s.a FROM s WHERE s.id = t.id; elsewhere, run the SELECT first and pass the value.".to_string(),
        );
    }
    if detail.contains("A subquery in a trigger is not supported") {
        return Some(
            "Compare with the values of NEW and OLD, as in WHERE id = OLD.id. To delete or let go of the rows of a child table, use REFERENCES parent (id) ON DELETE CASCADE or SET NULL.".to_string(),
        );
    }
    if detail.contains("WITH has two tables named") {
        return Some(
            "Give each table of the WITH its own name: WITH a AS (...), b AS (...) SELECT ..."
                .to_string(),
        );
    }
    if detail.contains("Every row of VALUES needs as many values as the first") {
        return Some(
            "Give every row the same number of values, with NULL where one has none: VALUES (1, 'a'), (2, NULL).".to_string(),
        );
    }
    if detail.contains("WITH before INSERT needs a SELECT") {
        return Some(
            "Leave the WITH out of an INSERT ... VALUES, or give the rows with a SELECT that reads its tables: WITH w AS (...) INSERT INTO t SELECT ... FROM w.".to_string(),
        );
    }
    if detail.contains("WITH both before INSERT and before its SELECT") {
        return Some(
            "Write the tables of both in the WITH before INSERT, with a comma between them: WITH a AS (...), b AS (...) INSERT INTO t SELECT ...".to_string(),
        );
    }
    if detail.contains("WITH before UPDATE") || detail.contains("WITH before DELETE") {
        return Some(
            "WITH is read before SELECT and before INSERT ... SELECT; run its query first and pass the values to the UPDATE or DELETE.".to_string(),
        );
    }
    if detail.contains("OR in an INSERT after WITH") {
        return Some(
            "INSERT OR IGNORE and INSERT OR REPLACE take VALUES, not a query; leave the rows that conflict out of the SELECT with WHERE.".to_string(),
        );
    }
    if detail.contains("Recursive WITH") && detail.contains("did not end after") {
        return Some(
            "Each step reads only the rows the step before it added. End it with a WHERE in the SELECT after UNION ALL, such as WHERE n < 1000, or with LIMIT; for more rows than the limit, CROSS JOIN two shorter ones.".to_string(),
        );
    }
    if detail.contains("Recursive WITH") && detail.contains("reads itself before its last UNION") {
        return Some(
            "Write one SELECT that reads the table itself, after the last UNION or UNION ALL; for two kinds of step, CROSS JOIN it with the rows that tell them apart.".to_string(),
        );
    }
    if detail.contains("Unsupported query type") || detail.contains("Unsupported query body") {
        return Some(
            "Standalone VALUES queries are not supported; write SELECT 1, 'a' UNION ALL SELECT 2, 'b' instead.".to_string(),
        );
    }
    if detail.contains("parentheses in FROM") {
        return Some(
            "Joins are read from left to right: write the tables in parentheses first in FROM and without a name, or make them a subquery: FROM a LEFT JOIN (SELECT b.x, c.y FROM b JOIN c ON ...) AS d ON ...".to_string(),
        );
    }
    if detail.contains("USING in JOIN") {
        return Some("Rewrite JOIN t USING (col) as JOIN t ON a.col = t.col.".to_string());
    }
    if detail.contains("NATURAL JOIN") {
        return Some("Rewrite NATURAL JOIN as an explicit JOIN ... ON a.col = b.col.".to_string());
    }
    if detail.contains("JOIN without ON") {
        return Some("Use CROSS JOIN or add an explicit ON condition.".to_string());
    }
    if detail.contains("PRINTF does not support") {
        return Some(
            "Use supported PRINTF specifiers: %d, %i, %f, %s, %x, %X, %o, and %%.".to_string(),
        );
    }
    if detail.contains("SELECT does not support a function in FROM") {
        if sql_upper.contains("PRAGMA_") {
            return Some(
                "Table-valued pragma functions are not supported; run PRAGMA table_info('table') or PRAGMA index_list('table') directly.".to_string(),
            );
        }
        return Some(
            "Table-valued functions in FROM (such as json_each) are not supported; extract JSON fields with ->, ->>, or JSON_EXTRACT().".to_string(),
        );
    }
    if detail.contains("found: REINDEX") {
        return Some(
            "REINDEX is not supported; drop and recreate the index with DROP INDEX and CREATE INDEX, or run VACUUM.".to_string(),
        );
    }
    if detail.contains("Expected: end of statement") {
        if sql_upper.contains("FILTER") {
            return Some(
                "Aggregate FILTER (WHERE ...) is not supported; use CASE inside the aggregate, e.g. COUNT(CASE WHEN cond THEN 1 END).".to_string(),
            );
        }
        if sql_upper.contains("INDEXED BY") || sql_upper.contains("NOT INDEXED") {
            return Some(
                "INDEXED BY and NOT INDEXED hints are not supported; remove the clause and run ANALYZE so the planner chooses the index.".to_string(),
            );
        }
    }
    if detail.contains("A BEFORE trigger is not supported") {
        return Some(
            "Only AFTER triggers are supported; use CREATE TRIGGER ... AFTER INSERT|UPDATE|DELETE ON ... or enforce validation with CHECK constraints.".to_string(),
        );
    }
    if detail.contains("An INSTEAD OF trigger is not supported") {
        return Some(
            "INSTEAD OF triggers on views are not supported; views are read-only, so mutate the underlying table directly.".to_string(),
        );
    }
    if detail.contains("A transaction mode in BEGIN is not supported") {
        return Some(
            "Use plain BEGIN (or BEGIN TRANSACTION) for exclusive write transactions, or BEGIN CONCURRENT for optimistic MVCC.".to_string(),
        );
    }
    if detail.contains("ATTACH") || detail.contains("DETACH") {
        return Some(
            "ATTACH/DETACH databases are not supported; open each .ferrous file with its own Database/Connection.".to_string(),
        );
    }
    if detail.contains("A schema before the name of a table") {
        return Some(
            "Schema prefixes (such as main.t or other.t) are not supported; refer to tables by their unqualified name.".to_string(),
        );
    }
    if detail.contains("GROUPS window frames are not supported") {
        return Some("Use ROWS or RANGE window frames instead of GROUPS.".to_string());
    }
    if detail.contains("Numeric offsets in RANGE window frames are not supported") {
        return Some(
            "Use ROWS BETWEEN N PRECEDING AND M FOLLOWING for numeric row offsets.".to_string(),
        );
    }
    if detail.contains("Named WINDOW references are not supported") {
        return Some(
            "Inline the OVER (...) window specification directly in the function call.".to_string(),
        );
    }
    if detail.contains("The window function") && detail.contains("cannot be used here") {
        return Some(
            "A window function (OVER) is computed only among the columns that a SELECT gives. To filter, group or sort by it, compute it in a subquery in FROM under a name (AS), and use the name outside: SELECT ... FROM (SELECT x, ROW_NUMBER() OVER (ORDER BY x) AS n FROM t) WHERE n <= 3.".to_string(),
        );
    }
    if detail.contains("is computed on another window function")
        || detail.contains("is computed on a window function")
    {
        return Some(
            "Compute the inner window function in a subquery in FROM under a name (AS), and compute the outer one on that name.".to_string(),
        );
    }
    if detail.contains("DISTINCT in a window function") {
        return Some(
            "SQLite refuses it too. Remove the duplicates first, in a subquery in FROM with SELECT DISTINCT or GROUP BY, and compute the window function on its rows.".to_string(),
        );
    }
    if detail.contains("FILTER is only for aggregates") {
        return Some(
            "FILTER (WHERE ...) is read after COUNT, SUM, AVG, MIN and MAX. For the others, leave the rows out in WHERE, or in a subquery in FROM.".to_string(),
        );
    }
    if detail.contains("The window function") && detail.contains(" takes ") {
        return Some(
            "ROW_NUMBER(), RANK() and DENSE_RANK() take no value; COUNT, SUM, AVG, MIN, MAX, FIRST_VALUE and LAST_VALUE take one; LAG and LEAD take a value, then how many rows away, then what to give where there is no such row.".to_string(),
        );
    }
    if detail.contains("A subquery reads the row of") {
        return Some(
            "Do the JOIN or the GROUP BY first, in a WITH or in a subquery in FROM, and put the subquery beside its rows: WITH j AS (SELECT a.id, b.n FROM a JOIN b ON b.a = a.id) SELECT * FROM j WHERE EXISTS (SELECT 1 FROM c WHERE c.a = j.id).".to_string(),
        );
    }
    if detail.contains("is not computed beside or inside an aggregate") {
        return Some(
            "Give each row its value first, in a subquery in FROM, and aggregate outside: SELECT SUM(n) FROM (SELECT (SELECT COUNT(*) FROM b WHERE b.x > a.x) AS n FROM a).".to_string(),
        );
    }
    if detail.contains("is not a column of the result, which has") {
        return Some(
            "After UNION, INTERSECT and EXCEPT, and beside a window function or a subquery that reads the row around it, ORDER BY takes a column of the result, by its name or by its place (ORDER BY 2). Give what you sort by a name in the SELECT list (AS), or sort outside: SELECT a FROM (SELECT a, b, ROW_NUMBER() OVER (ORDER BY a) AS n FROM t) ORDER BY b.".to_string(),
        );
    }
    if detail.contains("Unsupported window function") {
        return Some(
            "The window functions are ROW_NUMBER, RANK, DENSE_RANK, LAG, LEAD, FIRST_VALUE, LAST_VALUE, COUNT, SUM, AVG, MIN and MAX.".to_string(),
        );
    }
    if detail.contains("and inside an expression it has to give one type") {
        return Some(
            "Give both one type with CAST, as in LAG(CAST(n AS TEXT), 1, 'none') OVER (...)."
                .to_string(),
        );
    }

    // 2. Common strict-typing and SQLite-dialect differences (raises Stricter hint coverage).
    if detail.contains("Cannot compare ") {
        return Some(
            "FerrousDB does not implicitly coerce different types in comparisons; convert explicitly with CAST(expr AS TYPE).".to_string(),
        );
    }
    if detail.contains("which is not a condition") {
        return Some(
            "Conditions must be BOOLEAN; write an explicit comparison such as expr != 0 or expr = true.".to_string(),
        );
    }
    if detail.contains("which is never read as") {
        return Some(
            "Direct CAST between BLOB and TEXT is not supported; use HEX(blob) or pass a compatible type.".to_string(),
        );
    }
    if detail.contains("takes TEXT, and") {
        return Some("Convert non-TEXT arguments explicitly with CAST(value AS TEXT).".to_string());
    }
    if detail.contains("takes INTEGER or REAL, and") && detail.contains("BOOLEAN") {
        return Some(
            "FerrousDB booleans are distinct from integers; convert with CASE WHEN flag THEN 1 ELSE 0 END.".to_string(),
        );
    }
    if detail.contains("there is no time zone but UTC") {
        return Some(
            "Remove 'localtime'; FerrousDB date/time functions operate strictly in UTC."
                .to_string(),
        );
    }
    if detail.contains("is a view, not a table") {
        return Some(
            "Views are read-only in FerrousDB; run INSERT/UPDATE/DELETE against the underlying table.".to_string(),
        );
    }
    if detail.contains("There is no transaction to ") {
        return Some(
            "Start a transaction with BEGIN before calling COMMIT or ROLLBACK.".to_string(),
        );
    }
    if detail.contains("A transaction is already open") {
        return Some(
            "Commit or roll back the active transaction, or use SAVEPOINT name for nested rollback points.".to_string(),
        );
    }
    if detail.contains("has no type: give it one with CAST") {
        return Some(
            "Cast untyped expressions in CREATE VIEW explicitly, e.g. CAST(NULL AS INTEGER) AS col.".to_string(),
        );
    }
    if detail.contains("Unknown function ") {
        return Some("Check supported SQL functions in docs/sql.md (or llms.txt).".to_string());
    }
    if detail.contains("is not supported")
        || detail.contains("does not support")
        || detail.contains("Unsupported ")
    {
        return Some(
            "This SQL clause or command is not supported by FerrousDB; check docs/sql.md for the supported syntax.".to_string(),
        );
    }
    if detail.contains("sql parser error:") {
        return Some(
            "Check SQL syntax near the reported line and column (use single quotes for strings, double quotes for identifiers, and explicit column types).".to_string(),
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    fn sample_schema() -> SchemaSnapshot {
        let db = Database::in_memory();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT, created_at TEXT)")
            .unwrap();
        conn.execute("CREATE TABLE Orders (order_id INTEGER PRIMARY KEY)")
            .unwrap();
        conn.execute("CREATE UNIQUE INDEX idx_users_email ON users (email)")
            .unwrap();
        conn.execute("CREATE VIEW active_users AS SELECT id FROM users")
            .unwrap();
        conn.schema_snapshot().unwrap()
    }

    #[test]
    fn every_error_variant_has_stable_code_and_variant_name() {
        let cases: Vec<(FerrousDBError, ErrorCode, &str)> = vec![
            (
                FerrousDBError::TableNotFound("t".into()),
                ErrorCode::NotFound,
                "TableNotFound",
            ),
            (
                FerrousDBError::ColumnNotFound("c".into()),
                ErrorCode::NotFound,
                "ColumnNotFound",
            ),
            (
                FerrousDBError::TypeMismatch("c".into()),
                ErrorCode::Type,
                "TypeMismatch",
            ),
            (
                FerrousDBError::ParseError("bad".into()),
                ErrorCode::Syntax,
                "ParseError",
            ),
            (
                FerrousDBError::Evaluation("1 / 0 divides by zero".into()),
                ErrorCode::Type,
                "Evaluation",
            ),
            (
                FerrousDBError::IoError(std::io::Error::other("disk")),
                ErrorCode::Io,
                "IoError",
            ),
            (
                FerrousDBError::TableExists("t".into()),
                ErrorCode::Constraint,
                "TableExists",
            ),
            (
                FerrousDBError::IndexNotFound("i".into()),
                ErrorCode::NotFound,
                "IndexNotFound",
            ),
            (
                FerrousDBError::ViewNotFound("v".into()),
                ErrorCode::NotFound,
                "ViewNotFound",
            ),
            (
                FerrousDBError::RecoveryError("wal".into()),
                ErrorCode::Io,
                "RecoveryError",
            ),
            (
                FerrousDBError::ConstraintViolation("NOT NULL".into()),
                ErrorCode::Constraint,
                "ConstraintViolation",
            ),
            (
                FerrousDBError::CorruptDatabase {
                    path: "a.ferrous".into(),
                    reason: "bad".into(),
                },
                ErrorCode::Io,
                "CorruptDatabase",
            ),
            (
                FerrousDBError::NewerDatabase {
                    path: "a.ferrous".into(),
                    version: 99,
                },
                ErrorCode::Io,
                "NewerDatabase",
            ),
            (
                FerrousDBError::UnsupportedType("DECIMAL".into()),
                ErrorCode::Syntax,
                "UnsupportedType",
            ),
            (
                FerrousDBError::DatabaseLocked {
                    path: "a.ferrous".into(),
                },
                ErrorCode::Busy,
                "DatabaseLocked",
            ),
            (FerrousDBError::Busy, ErrorCode::Busy, "Busy"),
            (FerrousDBError::ReadOnly, ErrorCode::ReadOnly, "ReadOnly"),
            (
                FerrousDBError::Conflict("row 1".into()),
                ErrorCode::Conflict,
                "Conflict",
            ),
            (
                FerrousDBError::LimitExceeded("max rows".into()),
                ErrorCode::Limit,
                "LimitExceeded",
            ),
        ];

        for (err, expected_code, expected_variant) in cases {
            let diag = Diagnostic::from_error(&err, None, None);
            assert_eq!(diag.code, expected_code.as_str());
            assert_eq!(diag.numeric_code, expected_code.numeric_code());
            assert_eq!(diag.variant, expected_variant);
            assert_eq!(diag.message, err.to_string());
        }
    }

    #[test]
    fn suggestions_and_case_sensitivity_hints_work() {
        let schema = sample_schema();

        let diag = Diagnostic::from_error(
            &FerrousDBError::TableNotFound("usrs".into()),
            Some("SELECT * FROM usrs"),
            Some(&schema),
        );
        assert_eq!(diag.suggestions, vec!["users"]);
        assert!(diag
            .hint
            .as_deref()
            .unwrap()
            .contains("Did you mean 'users'"));
        assert_eq!(
            diag.location,
            Some(ErrorLocation {
                line: 1,
                column: 15
            })
        );

        let diag_case = Diagnostic::from_error(
            &FerrousDBError::TableNotFound("orders".into()),
            Some("SELECT * FROM orders"),
            Some(&schema),
        );
        assert_eq!(diag_case.suggestions, vec!["Orders"]);
        assert!(diag_case
            .hint
            .as_deref()
            .unwrap()
            .contains("case-sensitive"));

        let diag_col = Diagnostic::from_error(
            &FerrousDBError::ColumnNotFound("emial".into()),
            Some("SELECT emial FROM users"),
            Some(&schema),
        );
        assert_eq!(diag_col.suggestions, vec!["email"]);
        assert_eq!(
            diag_col.location,
            Some(ErrorLocation { line: 1, column: 8 })
        );

        let diag_view = Diagnostic::from_error(
            &FerrousDBError::ViewNotFound("active_user".into()),
            None,
            Some(&schema),
        );
        assert_eq!(diag_view.suggestions, vec!["active_users"]);

        let diag_idx = Diagnostic::from_error(
            &FerrousDBError::IndexNotFound("idx_users_emal".into()),
            None,
            Some(&schema),
        );
        assert_eq!(diag_idx.suggestions, vec!["idx_users_email"]);
    }

    #[test]
    fn parses_sqlparser_line_and_column() {
        let err = FerrousDBError::ParseError(
            "sql parser error: Expected: identifier, found: [ at Line: 2, Column: 14".into(),
        );
        let diag = Diagnostic::from_error(&err, None, None);
        assert_eq!(
            diag.location,
            Some(ErrorLocation {
                line: 2,
                column: 14
            })
        );
        assert!(diag.hint.as_deref().unwrap().contains("double quotes"));
    }
}
