//! No sequence of statements on a database in memory panics, a statement
//! that fails changes nothing, the integrity check finds nothing after any
//! statement, a ROLLBACK gives back what there was at BEGIN, and the database
//! reads back from its bytes (`ferrous_fuzz::check_statements`).
//!
//! The input is text, cut into statements where the shell would cut it
//! (`ferrous_fuzz::statements`).

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        ferrous_fuzz::check_statements(text);
    }
});
