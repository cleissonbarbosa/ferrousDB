//! `FerrousDB::from_bytes` never panics, whatever the bytes. What it reads can
//! be written again, gives the same bytes when read back, and its tables can
//! be queried (`ferrous_fuzz::check_file`).

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    ferrous_fuzz::check_file(data);
});
