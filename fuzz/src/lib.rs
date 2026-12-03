//! What the fuzz targets share.

use ferrous_db::{
    command::SQLCommand, sql_parser::parse_sql, statement_end::StatementEnd, FerrousDB,
};

/// More statements say little more, and make each input slower.
pub const MOST_STATEMENTS: usize = 32;

/// The statements of `text`, where the shell would cut it: at each `;` that
/// is in no quotes, no comment and no body of a `CREATE TRIGGER`, as the
/// engine's own `StatementEnd` tells.
pub fn statements(text: &str) -> Vec<String> {
    let mut end = StatementEnd::default();
    let mut statements = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let next = chars.peek().map(|&(_, next)| next);
        match c {
            '\'' | '"' | '`' => {
                // To the quote that closes it; two of them stand for one.
                while let Some((_, inside)) = chars.next() {
                    if inside == c {
                        if chars.peek().map(|&(_, next)| next) == Some(c) {
                            chars.next();
                        } else {
                            break;
                        }
                    }
                }
                end.other();
            }
            '-' if next == Some('-') => {
                for (_, inside) in chars.by_ref() {
                    if inside == '\n' {
                        break;
                    }
                }
            }
            '/' if next == Some('*') => {
                chars.next();
                let mut star = false;
                for (_, inside) in chars.by_ref() {
                    if star && inside == '/' {
                        break;
                    }
                    star = inside == '*';
                }
            }
            ';' => {
                if end.semicolon() {
                    statements.push(text[start..at].to_string());
                    start = at + 1;
                }
            }
            c if c.is_alphabetic() || c == '_' => {
                let mut word = c.to_string();
                while let Some(&(_, next)) = chars.peek() {
                    if !(next.is_alphanumeric() || next == '_' || next == '$') {
                        break;
                    }
                    word.push(next);
                    chars.next();
                }
                end.word(&word);
            }
            c if c.is_whitespace() => {}
            _ => end.other(),
        }
    }
    statements.push(text[start..].to_string());
    statements.retain(|sql| !sql.trim().is_empty());
    statements
}

/// What is checked of a script, as the target `statements` runs it on a
/// database in memory: no statement panics; one that fails leaves the bytes
/// of the database and its transaction as they were; after each, the
/// integrity check, which also compares every index with its rows, finds
/// nothing; a whole ROLLBACK restores the bytes from the start of the
/// transaction and closes it; and what is left reads back from its bytes as
/// the same.
pub fn check_statements(text: &str) {
    let mut db = FerrousDB::in_memory();
    let bytes = |db: &FerrousDB| db.to_bytes().expect("a database in memory has bytes");
    let assert_rolled_back = |db: &FerrousDB, begin: &[u8], sql: &str| {
        assert!(
            !db.in_transaction(),
            "ROLLBACK left the transaction open: {sql:?}"
        );
        assert!(
            bytes(db).as_slice() == begin,
            "ROLLBACK did not restore the database from the start of the transaction: {sql:?}"
        );
    };
    // Track the transition into a transaction so an implicit SAVEPOINT can
    // supply the snapshot too.
    let mut at_begin: Option<Vec<u8>> = None;
    for sql in statements(text).iter().take(MOST_STATEMENTS) {
        let before = bytes(&db);
        let was_open = db.in_transaction();
        let ran = db.execute(sql).is_ok();
        let open = db.in_transaction();
        if !ran {
            assert!(
                before == bytes(&db),
                "a statement that failed changed the database: {sql:?}"
            );
            assert_eq!(
                was_open, open,
                "a statement that failed began or ended a transaction: {sql:?}"
            );
        } else if is_whole_rollback(sql) {
            let begin = at_begin
                .take()
                .expect("a successful ROLLBACK needs an open transaction");
            assert_rolled_back(&db, &begin, sql);
        } else if !was_open && open {
            at_begin = Some(before);
        } else if !open {
            at_begin = None;
        }
        let problems = db.check_integrity().problems;
        assert!(
            problems.is_empty(),
            "after {sql:?}, the integrity check finds {:?}",
            problems.first()
        );
    }
    if let Some(begin) = at_begin {
        let sql = "ROLLBACK";
        db.execute(sql)
            .expect("could not roll back the open transaction at the end of the script");
        assert_rolled_back(&db, &begin, sql);
    }
    let written = bytes(&db);
    let again = FerrousDB::from_bytes(&written).expect("FerrousDB reads what it wrote");
    assert!(
        bytes(&again) == written,
        "a database read from its bytes gives other bytes"
    );
}

fn is_whole_rollback(sql: &str) -> bool {
    matches!(parse_sql(sql), Ok(SQLCommand::Rollback))
}

/// What is checked of the bytes of a file: reading them never panics, and
/// what is read can be written again, gives the same bytes when read back,
/// and has tables and views that can be queried.
pub fn check_file(bytes: &[u8]) {
    let Ok(db) = FerrousDB::from_bytes(bytes) else {
        return;
    };
    let _ = db.check_integrity();
    let written = db
        .to_bytes()
        .expect("a database that was read can be written");
    let again = FerrousDB::from_bytes(&written).expect("FerrousDB reads what it wrote");
    assert!(
        again
            .to_bytes()
            .expect("a database that was read can be written")
            == written,
        "a database read from its bytes gives other bytes"
    );
    for name in db.tables.keys().chain(db.views.keys()) {
        let sql = format!("SELECT * FROM \"{}\"", name.replace('"', "\"\""));
        let _ = db.query(&sql);
    }
}

/// A file of format 1 made of the sections in `data` from its 33rd byte on,
/// with the lengths, the counts and the CRC-32s it needs to be read: what a
/// fuzzer would hardly ever write itself, so that what it changes reaches
/// what reads the contents of each section (see `src/core/file.rs`).
pub fn sealed(data: &[u8]) -> Vec<u8> {
    const MAGIC: &[u8; 8] = b"\x89FeDB\r\n\x1a";
    const HEADER: usize = 32;
    const SECTION_HEADER: usize = 13;
    let body = data.get(HEADER..).unwrap_or_default();
    let mut sections = Vec::new();
    let mut count: u32 = 0;
    let mut at = 0;
    while at + SECTION_HEADER <= body.len() {
        let kind = body[at];
        let mut length = [0; 8];
        length.copy_from_slice(&body[at + 1..at + 9]);
        let left = body.len() - at - SECTION_HEADER;
        let length = usize::try_from(u64::from_le_bytes(length)).map_or(left, |n| n.min(left));
        let contents = &body[at + SECTION_HEADER..at + SECTION_HEADER + length];
        let mut head = vec![kind];
        head.extend_from_slice(&(length as u64).to_le_bytes());
        let sum = crc32(&[&head, contents]);
        sections.extend_from_slice(&head);
        sections.extend_from_slice(&sum.to_le_bytes());
        sections.extend_from_slice(contents);
        count += 1;
        at += SECTION_HEADER + length;
    }
    let mut file = MAGIC.to_vec();
    file.extend_from_slice(&1u32.to_le_bytes());
    file.extend_from_slice(&[0; 4]);
    file.extend_from_slice(&((HEADER + sections.len()) as u64).to_le_bytes());
    file.extend_from_slice(&count.to_le_bytes());
    let sum = crc32(&[&file]);
    file.extend_from_slice(&sum.to_le_bytes());
    file.extend_from_slice(&sections);
    file
}

/// The CRC-32 of zip and PNG files, of the parts one after the other.
fn crc32(parts: &[&[u8]]) -> u32 {
    let mut crc = !0u32;
    for byte in parts.iter().flat_map(|part| part.iter()) {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_is_that_of_zip() {
        assert_eq!(crc32(&[b"1234", b"56789"]), 0xcbf4_3926);
    }

    #[test]
    fn a_file_sealed_again_is_the_same() {
        let mut db = FerrousDB::in_memory();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 'x'), (2, NULL)")
            .unwrap();
        db.execute("CREATE VIEW v AS SELECT a FROM t").unwrap();
        let bytes = db.to_bytes().unwrap();
        assert_eq!(sealed(&bytes), bytes);
        // A last section cut short is sealed with the length it has: the
        // header and the sums are right, and only what is in it is wrong.
        let cut = sealed(&bytes[..bytes.len() - 3]);
        assert_eq!(cut.len(), bytes.len() - 3);
        assert_eq!(cut[..16], bytes[..16]);
        let length = u64::from_le_bytes(cut[16..24].try_into().unwrap());
        assert_eq!(length as usize, cut.len());
        match FerrousDB::from_bytes(&cut) {
            Ok(_) => {}
            Err(err) => assert!(!err.to_string().contains("was changed"), "{err}"),
        }
    }

    #[test]
    fn statements_are_cut_where_the_shell_cuts_them() {
        let text = "CREATE TABLE trigger_log (a INT); \
                    CREATE TRIGGER g AFTER INSERT ON trigger_log BEGIN \
                    UPDATE trigger_log SET a = CASE WHEN a > 1 THEN 2 END; \
                    INSERT INTO trigger_log VALUES (1); END; \
                    INSERT INTO trigger_log VALUES (';'); -- a comment; with a semicolon\n\
                    SELECT \"a;b\" /* and; another */ FROM trigger_log";
        let statements: Vec<String> = statements(text)
            .iter()
            .map(|sql| sql.trim().to_string())
            .collect();
        assert_eq!(statements.len(), 4, "{statements:?}");
        assert_eq!(statements[0], "CREATE TABLE trigger_log (a INT)");
        assert!(statements[1].starts_with("CREATE TRIGGER") && statements[1].ends_with("END"));
        assert_eq!(statements[2], "INSERT INTO trigger_log VALUES (';')");
        assert!(
            statements[3].ends_with("FROM trigger_log"),
            "{statements:?}"
        );
    }

    #[test]
    fn whole_rollbacks_are_recognized_by_the_parser() {
        for (sql, whole_rollback) in [
            ("ROLLBACK", true),
            ("; -- line comment\n ; rOlLbAcK WORK;", true),
            (
                "/* block comment */ ROLLBACK TRANSACTION AND NO CHAIN",
                true,
            ),
            ("ROLLBACK TO s", false),
            ("/* comment */ ROLLBACK WORK TO SAVEPOINT s", false),
            ("ROLLBACK AND CHAIN", false),
        ] {
            assert_eq!(is_whole_rollback(sql), whole_rollback, "{sql:?}");
        }
    }

    #[test]
    fn a_script_that_keeps_to_the_rules_passes() {
        check_statements(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT UNIQUE); CREATE INDEX i ON t (a); \
             INSERT INTO t VALUES (1, 'x'); BEGIN; INSERT INTO t VALUES (2, 'y'); \
             INSERT INTO t VALUES (3, 'x'); ROLLBACK TO s; ; -- discard the second row\n\
             /* whole transaction */ ROLLBACK TRANSACTION; BEGIN; DELETE FROM t",
        );
    }
}
