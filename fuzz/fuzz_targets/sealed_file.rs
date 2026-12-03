//! What `from_bytes` checks, on files whose lengths, counts and CRC-32s are
//! right (`ferrous_fuzz::sealed`), so that what the fuzzer changes is the
//! contents of the sections and not only their sums.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    ferrous_fuzz::check_file(&ferrous_fuzz::sealed(data));
});
