//! FerrousDB next to SQLite.
//!
//! - [`cases`] and [`report`]: the statements of `compat/cases/`, run in both,
//!   and `docs/compat.md`, written from what they give.
//! - [`compare`]: how the answers of the two to the same statement compare.
//! - [`import`]: a SQLite database copied into FerrousDB, with a report of
//!   what was refused.
//! - [`bench`]: the same work timed in both.
//! - [`random`]: random statements run in both, cut down to the fewest that
//!   differ when they do.
//! - [`slt`]: sqllogictest, the tests of SQLite's authors for any database.

pub mod agent_eval;
pub mod bench;
pub mod cases;
pub mod compare;
pub mod import;
pub mod outcome;
pub mod random;
pub mod report;
pub mod slt;
pub mod split;

/// The version of SQLite this was built with, such as `3.50.4`.
pub fn sqlite_version() -> &'static str {
    rusqlite::version()
}
