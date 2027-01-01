//! Core engine architecture organized by domain:
//!
//! - [`parser`]  — SQL lexer, dialect, depth limits, and AST → `SQLCommand`
//! - [`expr`]    — Scalar expressions, conditions, dates, JSON, LIKE/GLOB, params
//! - [`schema`]  — Tables, rows, constraints, indexes, views, triggers, `ALTER`
//! - [`query`]   — `ANALYZE` stats, cost-based planner, Volcano executor, advanced SQL
//! - [`engine`]  — `Database`/`Connection`, paged Format v2 adapter, MVCC, CDC, transactions
//! - [`search`]  — Full-Text Search (BM25) and Vector Search (HNSW)
//! - [`runtime`] — Errors, statement clock and stop, OS locks, permissions, audit log

pub(crate) mod engine;
pub(crate) mod expr;
pub(crate) mod parser;
pub(crate) mod query;
pub(crate) mod runtime;
pub(crate) mod schema;
pub(crate) mod search;

// Internal crate-wide module aliases so sibling domains resolve cleanly via `crate::core::<mod>`.
pub(crate) use engine::{
    cdc, changes, database, db, edits, encrypted, integrity, paged, paged_dml, transaction, undo,
};
pub(crate) use expr::{condition, dates, format, json, known, like, list, names, params, scalar};
pub(crate) use query::{
    advanced_sql, aggregate, executor, explain, filter, hashed, join, join_order, no_table,
    paged_join, planner, prepared, stats, wanted,
};
pub(crate) use runtime::{
    clock, error_handling, lock, log_rotation, permissions, stop, write_ahead_log,
};
pub(crate) use schema::{
    alter, constraints, defaults, generated, index, keys, row, table, trigger, view,
};
pub(crate) use search::{fts, vector};
