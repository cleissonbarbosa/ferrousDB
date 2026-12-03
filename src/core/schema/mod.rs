//! Database schema definitions: tables, rows, constraints, defaults, generated
//! columns, `ALTER TABLE`, indexes, derived keys, views, triggers, and DDL.

pub(crate) mod alter;
pub(crate) mod constraints;
pub(crate) mod defaults;
pub(crate) mod definitions;
pub(crate) mod generated;
pub(crate) mod index;
pub(crate) mod keys;
pub(crate) mod row;
pub(crate) mod table;
pub(crate) mod trigger;
pub(crate) mod view;
