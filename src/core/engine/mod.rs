//! Database sessions, Format v2 paged storage adapter, paged DML, optimistic
//! MVCC, Change Data Capture (CDC), transactions, undo, batch edits, and
//! integrity verification.

pub(crate) mod async_connection;
pub(crate) mod bound_insert;
pub(crate) mod branch;
pub(crate) mod cdc;
pub(crate) mod changes;
pub(crate) mod copies;
pub(crate) mod database;
pub(crate) mod db;
pub(crate) mod edits;
pub(crate) mod encrypted;
pub(crate) mod integrity;
pub(crate) mod merge;
pub(crate) mod merge_rows;
pub(crate) mod paged;
pub(crate) mod paged_dml;
pub(crate) mod places;
pub(crate) mod safety;
pub(crate) mod sqlite_import;
pub(crate) mod transaction;
pub(crate) mod undo;
