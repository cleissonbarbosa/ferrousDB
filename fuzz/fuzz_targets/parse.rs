//! The parser never panics, whatever the text, and the commands it reads can
//! be printed.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(sql) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(command) = ferrous_db::sql_parser::parse_sql(sql) {
        let _ = format!("{command:?}");
    }
});
