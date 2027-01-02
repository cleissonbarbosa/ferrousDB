//! Query planning, statistics (`ANALYZE`), Volcano streaming execution,
//! advanced SQL (CTEs, set operations, subqueries, window functions),
//! joins, aggregates, filters, `EXPLAIN QUERY PLAN`, and prepared statements.

pub(crate) mod advanced_sql;
pub(crate) mod aggregate;
pub(crate) mod executor;
pub(crate) mod explain;
pub(crate) mod filter;
pub(crate) mod hashed;
pub(crate) mod join;
pub(crate) mod join_order;
pub(crate) mod no_table;
pub(crate) mod paged_join;
pub(crate) mod planner;
pub(crate) mod prepared;
pub mod select;
pub(crate) mod stats;
pub(crate) mod wanted;

pub(crate) use select::*;
