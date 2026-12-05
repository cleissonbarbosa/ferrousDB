//! Desktop client for FerrousDB.

// First, so that `tr!` is known in every module after it.
#[macro_use]
pub mod i18n;

pub mod app;
pub mod editor;
pub mod engine;
pub mod exchange;
pub mod explain;
pub mod files;
pub mod format;
pub mod grid;
pub mod job;
pub mod library;
pub mod pending;
pub mod sample;
pub mod schema;
pub mod settings;
mod store;
pub mod theme;
