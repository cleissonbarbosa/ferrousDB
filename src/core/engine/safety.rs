//! Engine-enforced execution limits, statement preview (`dry-run`), shared
//! schema/row diff representation (reused by branching/diff), and restore point
//! metadata.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlparser::tokenizer::{Token, Tokenizer};

use crate::core::{
    engine::{cdc::CdcEvent, paged::SchemaSnapshot},
    expr::{names::sql_name, scalar::Scalar},
    parser::{command::SQLCommand, dialect::FerrousDialect},
    runtime::error_handling::FerrousDBError,
    schema::{row::DataType, table::Constraint},
};

/// Connection-level execution limits enforced inside the database engine for
/// every entry point (CLI, MCP, C API, WASM, and direct Rust callers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionLimits {
    /// Allow read queries (`SELECT`, `WITH`, `EXPLAIN`, read-only `PRAGMA`).
    pub allow_read: bool,
    /// Allow row mutations (`INSERT`, `UPDATE`, `DELETE`, `REPLACE`).
    pub allow_write: bool,
    /// Allow schema changes (`CREATE`, `ALTER`, `DROP` on tables/indexes/views/triggers).
    pub allow_schema: bool,
    /// Allow `UPDATE` and `DELETE` without a `WHERE` clause.
    pub allow_unfiltered_write: bool,
    /// Allow `DROP TABLE`, `DROP INDEX`, `DROP VIEW`, and `DROP TRIGGER`.
    pub allow_drop: bool,
    /// Optional per-statement cap on total rows changed (including FK cascades and triggers).
    pub max_rows_affected: Option<usize>,
    /// Optional time that a statement may run, in milliseconds. One that runs
    /// for longer fails and changes nothing. Waiting for another connection to
    /// end its transaction counts; `COMMIT` is never stopped.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

impl Default for ExecutionLimits {
    fn default() -> Self {
        Self {
            allow_read: true,
            allow_write: true,
            allow_schema: true,
            allow_unfiltered_write: true,
            allow_drop: true,
            max_rows_affected: None,
            timeout_ms: None,
        }
    }
}

impl ExecutionLimits {
    /// Whether a query is permitted under these connection limits.
    pub(crate) fn check_read(&self) -> Result<(), FerrousDBError> {
        match self.allow_read {
            true => Ok(()),
            false => Err(FerrousDBError::LimitExceeded(
                "read queries are disallowed by connection limits".to_string(),
            )),
        }
    }

    /// Validates whether `command` is permitted under these connection limits.
    pub(crate) fn check_command(&self, command: &SQLCommand) -> Result<(), FerrousDBError> {
        match command {
            SQLCommand::SelectFrom(_)
            | SQLCommand::ExtendedQuery(_)
            | SQLCommand::ExplainQueryPlan(_)
            | SQLCommand::PragmaForeignKeys { set: false } => self.check_read()?,
            SQLCommand::Pragma { name, arg } => {
                let lower = name.to_ascii_lowercase();
                let is_write_pragma = lower == "user_version" && arg.is_some();
                if is_write_pragma {
                    if !self.allow_schema {
                        return Err(FerrousDBError::LimitExceeded(
                            "schema/metadata changes (PRAGMA user_version) are disallowed by connection limits".to_string(),
                        ));
                    }
                } else if !self.allow_read {
                    return Err(FerrousDBError::LimitExceeded(
                        "read queries are disallowed by connection limits".to_string(),
                    ));
                }
            }
            SQLCommand::InsertInto { .. }
            | SQLCommand::InsertSelect { .. }
            | SQLCommand::InsertUpsert { .. } => {
                if !self.allow_write {
                    return Err(FerrousDBError::LimitExceeded(
                        "write statements are disallowed by connection limits".to_string(),
                    ));
                }
            }
            SQLCommand::Update { condition, .. }
            | SQLCommand::UpdateReturning { condition, .. }
            | SQLCommand::UpdateFrom { condition, .. } => {
                if !self.allow_write {
                    return Err(FerrousDBError::LimitExceeded(
                        "write statements are disallowed by connection limits".to_string(),
                    ));
                }
                if condition.is_none() && !self.allow_unfiltered_write {
                    return Err(FerrousDBError::LimitExceeded(
                        "UPDATE without WHERE is disallowed by connection limits".to_string(),
                    ));
                }
            }
            SQLCommand::DeleteFrom { condition, .. }
            | SQLCommand::DeleteReturning { condition, .. } => {
                if !self.allow_write {
                    return Err(FerrousDBError::LimitExceeded(
                        "write statements are disallowed by connection limits".to_string(),
                    ));
                }
                if condition.is_none() && !self.allow_unfiltered_write {
                    return Err(FerrousDBError::LimitExceeded(
                        "DELETE without WHERE is disallowed by connection limits".to_string(),
                    ));
                }
            }
            SQLCommand::DropTable { .. }
            | SQLCommand::DropIndex { .. }
            | SQLCommand::DropView { .. }
            | SQLCommand::DropTrigger { .. } => {
                if !self.allow_schema {
                    return Err(FerrousDBError::LimitExceeded(
                        "schema changes are disallowed by connection limits".to_string(),
                    ));
                }
                if !self.allow_drop {
                    return Err(FerrousDBError::LimitExceeded(
                        "DROP statements are disallowed by connection limits".to_string(),
                    ));
                }
            }
            SQLCommand::CreateTable { .. }
            | SQLCommand::CreateTableAs { .. }
            | SQLCommand::AlterTable { .. }
            | SQLCommand::CreateIndex { .. }
            | SQLCommand::CreateUniqueIndex { .. }
            | SQLCommand::CreateFullTextIndex { .. }
            | SQLCommand::CreateVectorIndex { .. }
            | SQLCommand::CreateView { .. }
            | SQLCommand::CreateTrigger { .. } => {
                if !self.allow_schema {
                    return Err(FerrousDBError::LimitExceeded(
                        "schema changes are disallowed by connection limits".to_string(),
                    ));
                }
            }
            SQLCommand::Vacuum | SQLCommand::Analyze { .. } => {
                if !self.allow_write && !self.allow_schema {
                    return Err(FerrousDBError::LimitExceeded(
                        "maintenance statements are disallowed by connection limits".to_string(),
                    ));
                }
            }
            SQLCommand::Begin
            | SQLCommand::BeginConcurrent
            | SQLCommand::Commit
            | SQLCommand::Rollback
            | SQLCommand::Savepoint { .. }
            | SQLCommand::RollbackTo { .. }
            | SQLCommand::Release { .. }
            | SQLCommand::PragmaForeignKeys { set: true } => {}
        }
        Ok(())
    }
}

/// Canonical row-level change representation shared by `preview` (Phase 3) and
/// branch `.diff` (Phase 4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
pub enum RowChange {
    Insert {
        table: String,
        row_id: i64,
        values: Vec<Value>,
    },
    Update {
        table: String,
        row_id: i64,
        old: Vec<Value>,
        new: Vec<Value>,
    },
    Delete {
        table: String,
        row_id: i64,
        old: Vec<Value>,
    },
}

impl RowChange {
    /// Converts a pre-commit or committed [`CdcEvent`] into a [`RowChange`].
    pub fn from_cdc_event(event: &CdcEvent) -> Option<Self> {
        match event {
            CdcEvent::Insert {
                table,
                row_id,
                values,
                ..
            } => Some(RowChange::Insert {
                table: table.clone(),
                row_id: *row_id,
                values: values.iter().map(datatype_to_json).collect(),
            }),
            CdcEvent::Update {
                table,
                row_id,
                old,
                new,
                ..
            } => Some(RowChange::Update {
                table: table.clone(),
                row_id: *row_id,
                old: old.iter().map(datatype_to_json).collect(),
                new: new.iter().map(datatype_to_json).collect(),
            }),
            CdcEvent::Delete {
                table, row_id, old, ..
            } => Some(RowChange::Delete {
                table: table.clone(),
                row_id: *row_id,
                old: old.iter().map(datatype_to_json).collect(),
            }),
            CdcEvent::Ddl { .. } | CdcEvent::Commit { .. } => None,
        }
    }
}

/// Structured result of `Connection::preview(sql)` (executed in a savepoint and
/// rolled back without persisting anything).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreviewResult {
    /// Row-level changes that the statement would perform (including FK cascades and triggers).
    pub changes: Vec<RowChange>,
    /// Schema changes expressed as SQL statements (`CREATE`/`DROP`/`ALTER`).
    pub schema_changes: Vec<String>,
    /// Total number of row-level change events observed during preview.
    pub rows_affected: usize,
    /// Volatile functions detected in the statement, column defaults, or matching triggers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volatile_functions: Vec<String>,
    /// True if volatile functions (`RANDOM`, `NOW`, `CURRENT_TIMESTAMP`, etc.) mean
    /// running the statement for real may produce different values than this preview.
    pub may_differ: bool,
    /// Human-readable note when `may_differ` is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl PreviewResult {
    /// Serializes this preview as compact JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

/// A single recorded statement in the connection's step-level audit log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub id: u64,
    pub timestamp_ms: u64,
    pub actor: String,
    pub sql: String,
    pub rows_affected: usize,
    /// `"ok"`, `"error"`, `"rolled_back"` (it ran in a transaction that was
    /// rolled back, or before a savepoint that was rolled back to), or
    /// `"undone"`.
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_point: Option<String>,
    /// For a statement run in a transaction, the id of the first step of that
    /// transaction. A transaction is undone whole, from its first step, which
    /// holds its restore point.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction: Option<u64>,
}

/// Metadata describing a saved restore point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestorePointInfo {
    pub name: String,
    pub created_at_ms: u64,
    pub bytes: u64,
}

/// Converts a single FerrousDB cell value into its canonical JSON form.
pub(crate) fn datatype_to_json(cell: &Option<DataType>) -> Value {
    match cell {
        None => Value::Null,
        Some(DataType::Integer(v)) => json!(v),
        Some(DataType::Real(v)) => json!(v.get()),
        Some(DataType::Text(s)) => json!(s),
        Some(DataType::Boolean(b)) => json!(b),
        Some(DataType::Blob(bytes)) => json!(bytes.as_ref()),
    }
}

/// Validates a restore point or branch name (safe path component, no traversal).
pub(crate) fn validate_safe_name(kind: &str, name: &str) -> Result<(), FerrousDBError> {
    if name.is_empty() || name.len() > 64 {
        return Err(FerrousDBError::ParseError(format!(
            "{kind} name must be between 1 and 64 characters"
        )));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        || name.starts_with('.')
        || name.contains("..")
    {
        return Err(FerrousDBError::ParseError(format!(
            "Invalid {kind} name '{name}': use letters, digits, '-', '_' or '.' (not starting with '.')"
        )));
    }
    Ok(())
}

/// Current wall-clock timestamp in milliseconds since Unix epoch (0 on wasm32).
pub(crate) fn now_epoch_ms() -> u64 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
    #[cfg(target_arch = "wasm32")]
    {
        0
    }
}

/// Computes the SQL statements that transform schema `before` into schema `after`.
/// Shared by Phase 3 `preview` and Phase 4 `.diff`.
pub fn schema_diff_sql(before: &SchemaSnapshot, after: &SchemaSnapshot) -> Vec<String> {
    let mut sql = Vec::new();

    // 1. Triggers dropped
    let mut dropped_triggers: Vec<&String> = before
        .triggers
        .keys()
        .filter(|name| !after.triggers.contains_key(*name))
        .collect();
    dropped_triggers.sort_unstable();
    for name in dropped_triggers {
        sql.push(format!("DROP TRIGGER {};", sql_name(name)));
    }

    // 2. Views dropped
    let mut dropped_views: Vec<&String> = before
        .views
        .keys()
        .filter(|name| !after.views.contains_key(*name))
        .collect();
    dropped_views.sort_unstable();
    for name in dropped_views {
        sql.push(format!("DROP VIEW {};", sql_name(name)));
    }

    // 3. Indexes dropped or changed
    let mut dropped_indexes: Vec<&String> = before
        .indexes
        .keys()
        .filter(|name| match after.indexes.get(*name) {
            None => true,
            Some(after_idx) => before.indexes[*name].to_sql() != after_idx.to_sql(),
        })
        .collect();
    dropped_indexes.sort_unstable();
    for name in dropped_indexes {
        sql.push(format!("DROP INDEX {};", sql_name(name)));
    }

    // 4. Tables dropped
    let mut dropped_tables: Vec<&String> = before
        .tables
        .keys()
        .filter(|name| !after.tables.contains_key(*name))
        .collect();
    dropped_tables.sort_unstable();
    for name in dropped_tables {
        sql.push(format!("DROP TABLE {};", sql_name(name)));
    }

    // 5. Tables created
    let mut created_tables: Vec<&String> = after
        .tables
        .keys()
        .filter(|name| !before.tables.contains_key(*name))
        .collect();
    created_tables.sort_unstable();
    for name in created_tables {
        sql.push(format!("{};", after.tables[name].to_sql()));
    }

    // 6. Tables altered (column add/drop/modify or table constraints changed)
    let mut common_tables: Vec<&String> = after
        .tables
        .keys()
        .filter(|name| before.tables.contains_key(*name))
        .collect();
    common_tables.sort_unstable();
    for name in common_tables {
        let bt = &before.tables[name];
        let at = &after.tables[name];
        if bt.to_sql() == at.to_sql() {
            continue;
        }
        let b_cols: std::collections::HashMap<&str, _> =
            bt.columns.iter().map(|c| (c.name.as_str(), c)).collect();
        let a_cols: std::collections::HashMap<&str, _> =
            at.columns.iter().map(|c| (c.name.as_str(), c)).collect();
        let mut emitted = false;
        for col in &at.columns {
            if !b_cols.contains_key(col.name.as_str()) {
                sql.push(format!(
                    "ALTER TABLE {} ADD COLUMN {};",
                    sql_name(name),
                    col.to_sql()
                ));
                emitted = true;
            }
        }
        for col in &bt.columns {
            if !a_cols.contains_key(col.name.as_str()) {
                sql.push(format!(
                    "ALTER TABLE {} DROP COLUMN {};",
                    sql_name(name),
                    sql_name(&col.name)
                ));
                emitted = true;
            }
        }
        if !emitted {
            // Constraint or column type change — emit target table DDL as reference.
            sql.push(format!("-- table {} definition changed", sql_name(name)));
            sql.push(format!("{};", at.to_sql()));
        }
    }

    // 7. Indexes created or recreated
    let mut created_indexes: Vec<&String> = after
        .indexes
        .keys()
        .filter(|name| match before.indexes.get(*name) {
            None => true,
            Some(b) => b.to_sql() != after.indexes[*name].to_sql(),
        })
        .collect();
    created_indexes.sort_unstable();
    for name in created_indexes {
        sql.push(format!("{};", after.indexes[name].to_sql()));
    }

    // 8. Views created or changed
    let mut created_views: Vec<&String> = after
        .views
        .keys()
        .filter(|name| match before.views.get(*name) {
            None => true,
            Some(b) => b.to_sql() != after.views[*name].to_sql(),
        })
        .collect();
    created_views.sort_unstable();
    for name in created_views {
        sql.push(format!("{};", after.views[name].to_sql()));
    }

    // 9. Triggers created or changed
    let mut created_triggers: Vec<&String> = after
        .triggers
        .keys()
        .filter(|name| match before.triggers.get(*name) {
            None => true,
            Some(b) => b.to_sql() != after.triggers[*name].to_sql(),
        })
        .collect();
    created_triggers.sort_unstable();
    for name in created_triggers {
        sql.push(format!("{};", after.triggers[name].to_sql()));
    }

    sql
}

/// Scans `sql`, target table defaults/generated columns, and triggers for
/// volatile functions (`RANDOM`, `RANDOMBLOB`, `NOW`, `CURRENT_TIMESTAMP`,
/// `CURRENT_DATE`, `CURRENT_TIME`, or date functions called with `'now'`).
pub(crate) fn detect_volatile_functions(
    sql: &str,
    command: &SQLCommand,
    schema: &SchemaSnapshot,
) -> Vec<String> {
    let mut found = BTreeSet::new();
    scan_sql_for_volatile(sql, &mut found);

    // Also inspect defaults & generated expressions of the target table on INSERT/UPDATE.
    let target_table = match command {
        SQLCommand::InsertInto { table, .. }
        | SQLCommand::InsertSelect { table, .. }
        | SQLCommand::InsertUpsert { table, .. }
        | SQLCommand::Update { table, .. }
        | SQLCommand::UpdateReturning { table, .. }
        | SQLCommand::DeleteFrom { table, .. }
        | SQLCommand::DeleteReturning { table, .. } => Some(table.as_str()),
        _ => None,
    };
    if let Some(table_name) = target_table {
        if let Some(table) = schema.tables.get(table_name) {
            for col in &table.columns {
                for con in &col.constraints {
                    if let Constraint::DefaultExpression(expr)
                    | Constraint::Generated(expr)
                    | Constraint::Virtual(expr) = con
                    {
                        if let Ok(scalar) = Scalar::read(expr) {
                            if let Some(v) = scalar.volatile() {
                                found.insert(v.to_string());
                            }
                        }
                        scan_sql_for_volatile(expr, &mut found);
                    }
                }
            }
        }
        for trigger in schema.triggers.values() {
            if trigger.table == table_name {
                scan_sql_for_volatile(&trigger.to_sql(), &mut found);
            }
        }
    }

    found.into_iter().collect()
}

fn scan_sql_for_volatile(sql: &str, found: &mut BTreeSet<String>) {
    let dialect = FerrousDialect;
    let Ok(tokens) = Tokenizer::new(&dialect, sql).tokenize_with_location() else {
        return;
    };
    for (i, twl) in tokens.iter().enumerate() {
        if let Token::Word(w) = &twl.token {
            let upper = w.value.to_ascii_uppercase();
            match upper.as_str() {
                "RANDOM" | "RANDOMBLOB" | "NOW" | "CURRENT_TIMESTAMP" | "CURRENT_DATE"
                | "CURRENT_TIME" => {
                    found.insert(upper);
                }
                "DATE" | "TIME" | "DATETIME" | "STRFTIME" | "JULIANDAY" | "UNIXEPOCH" => {
                    // Check if `'now'` appears in the next few tokens of the call.
                    let mut depth = 0i32;
                    for next in tokens.iter().skip(i + 1) {
                        match &next.token {
                            Token::LParen => depth += 1,
                            Token::RParen => {
                                depth -= 1;
                                if depth <= 0 {
                                    break;
                                }
                            }
                            Token::SingleQuotedString(s) if s.eq_ignore_ascii_case("now") => {
                                found.insert(format!("{upper}('now')"));
                                break;
                            }
                            _ if depth == 0 => break,
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }
}
