use crate::core::alter::Alteration;
use crate::core::index::{IndexKey, IndexType};
use crate::core::query::{Select, SelectItem};
use crate::{
    core::{
        table::{ColumnSchema, TableConstraint},
        trigger::Trigger,
    },
    DataType,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Conflict resolution action for `INSERT OR IGNORE`, `INSERT OR REPLACE` /
/// `REPLACE INTO`, and `INSERT ... ON CONFLICT (...) DO NOTHING | DO UPDATE`.
#[derive(Debug, Clone, PartialEq)]
pub enum ConflictAction {
    Ignore,
    Replace,
    DoUpdate {
        target_cols: Vec<String>,
        assignments: HashMap<String, Assignment>,
    },
}

/// What an UPDATE sets a column to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Assignment {
    /// A value, where `None` is NULL.
    Value(Option<DataType>),
    /// An expression on the row as it was before, as SQL.
    Expr(String),
    /// What the column has in a row that leaves it out.
    Default,
}

/// What an INSERT puts in a column.
#[derive(Debug, Clone, PartialEq)]
pub enum Inserted {
    /// A value, where `None` is NULL.
    Value(Option<DataType>),
    /// An expression without columns that is not always the same, as SQL.
    Expr(String),
    /// What the column has in a row that leaves it out.
    Default,
}

/// The query for a view or for `INSERT ... SELECT`.
#[derive(Debug, Clone, PartialEq)]
pub enum SourceQuery {
    /// One `SELECT`, bound to what it reads before any row is looked at.
    Select(Select),
    /// A query with what only the extended engine reads, such as `WITH` or
    /// `UNION`, as the SQL that [`SQLCommand::ExtendedQuery`] keeps. A `WITH`
    /// written before the `INSERT` is at the start of it.
    Extended(String),
}

impl std::fmt::Display for SourceQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceQuery::Select(select) => select.fmt(f),
            SourceQuery::Extended(sql) => f.write_str(sql),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum SQLCommand {
    CreateTable {
        name: String,
        columns: Vec<ColumnSchema>,
        /// Those that are kept in none of the columns.
        constraints: Vec<TableConstraint>,
        if_not_exists: bool,
        temporary: bool,
    },
    /// `CREATE [TEMP] TABLE [IF NOT EXISTS] name AS SELECT ...`
    CreateTableAs {
        name: String,
        if_not_exists: bool,
        temporary: bool,
        query_sql: String,
    },
    DropTable {
        name: String,
        if_exists: bool,
    },
    AlterTable {
        table: String,
        /// Made one after the other.
        changes: Vec<Alteration>,
    },
    CreateIndex {
        /// `None` to have a name picked.
        name: Option<String>,
        table: String,
        keys: Vec<IndexKey>,
        /// The rows it is of, as SQL.
        condition: Option<String>,
        index_type: IndexType,
        if_not_exists: bool,
    },
    DropIndex {
        name: String,
        if_exists: bool,
    },
    CreateView {
        name: String,
        /// The names of its columns, or none for those of the query.
        columns: Vec<String>,
        query: SourceQuery,
        if_not_exists: bool,
    },
    DropView {
        name: String,
        if_exists: bool,
    },
    CreateTrigger {
        trigger: Trigger,
        if_not_exists: bool,
    },
    DropTrigger {
        name: String,
        if_exists: bool,
    },
    InsertInto {
        table: String,
        /// The columns the values are for, or `None` for all the columns of
        /// the table in their order.
        columns: Option<Vec<String>>,
        /// The values of each row.
        rows: Vec<Vec<Inserted>>,
    },
    /// Inserts the rows of a query, read before the target changes.
    InsertSelect {
        table: String,
        /// The target columns in order, or `None` for all of them.
        columns: Option<Vec<String>>,
        query: SourceQuery,
    },
    SelectFrom(Select),
    /// Extended `SELECT` handled by the advanced relational engine: CTEs
    /// (`WITH [RECURSIVE]`), set operations (`UNION`/`INTERSECT`/`EXCEPT`),
    /// subqueries (`FROM (...)`, `IN (...)`, `EXISTS (...)`, scalar),
    /// `RIGHT`/`FULL JOIN`, and window functions (`OVER (...)`).
    ExtendedQuery(String),
    /// `EXPLAIN QUERY PLAN` of a `SELECT`: how it reads each table, without
    /// running it.
    ExplainQueryPlan(Select),
    DeleteFrom {
        table: String,
        condition: Option<String>,
    },
    Update {
        table: String,
        /// What each column is set to.
        assignments: HashMap<String, Assignment>,
        condition: Option<String>,
    },
    /// `UPDATE target [AS alias] SET ... FROM <from_sql> [WHERE <condition>] [RETURNING ...]`
    UpdateFrom {
        table: String,
        alias: Option<String>,
        assignments: Vec<(String, String)>,
        from_sql: String,
        condition: Option<String>,
        returning: Option<Vec<SelectItem>>,
    },
    /// What `PRAGMA foreign_keys` asks for, which is always so. Without `set`
    /// it asks whether it is.
    PragmaForeignKeys {
        set: bool,
    },
    Begin,
    /// `BEGIN CONCURRENT`: optimistic MVCC write transaction (First-Committer-Wins).
    BeginConcurrent,
    Commit,
    Rollback,
    Savepoint {
        name: String,
    },
    RollbackTo {
        name: String,
    },
    Release {
        name: String,
    },
    /// `ANALYZE [table]`: collects column/table statistics for cost-based query optimization.
    Analyze {
        table: Option<String>,
    },
    /// `CREATE FULLTEXT INDEX [IF NOT EXISTS] name ON table (column)`.
    CreateFullTextIndex {
        name: String,
        table: String,
        column: String,
        if_not_exists: bool,
    },
    /// `CREATE VECTOR INDEX [IF NOT EXISTS] name ON table (column) [USING cosine|l2]`.
    CreateVectorIndex {
        name: String,
        table: String,
        column: String,
        metric: String,
        if_not_exists: bool,
    },
    /// `VACUUM`: compacts the database file, removing freelist fragmentation.
    Vacuum,
    /// Extended `PRAGMA` introspection/configuration commands (`table_info`,
    /// `index_list`, `user_version`, `journal_mode`, `integrity_check`,
    /// `foreign_key_check`).
    Pragma {
        name: String,
        arg: Option<String>,
    },
    /// `CREATE UNIQUE INDEX [IF NOT EXISTS] [name] ON table [USING ...] (...) [WHERE ...]`.
    CreateUniqueIndex {
        name: Option<String>,
        table: String,
        keys: Vec<IndexKey>,
        condition: Option<String>,
        index_type: IndexType,
        if_not_exists: bool,
    },
    /// `INSERT` with `OR IGNORE`, `OR REPLACE` / `REPLACE INTO`, `ON CONFLICT`,
    /// and/or `RETURNING`.
    InsertUpsert {
        table: String,
        columns: Option<Vec<String>>,
        rows: Vec<Vec<Inserted>>,
        conflict: Option<ConflictAction>,
        returning: Option<Vec<SelectItem>>,
    },
    /// `UPDATE ... RETURNING ...`.
    UpdateReturning {
        table: String,
        assignments: HashMap<String, Assignment>,
        condition: Option<String>,
        returning: Vec<SelectItem>,
    },
    /// `DELETE ... RETURNING ...`.
    DeleteReturning {
        table: String,
        condition: Option<String>,
        returning: Vec<SelectItem>,
    },
}
