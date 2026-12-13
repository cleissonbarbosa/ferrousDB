//! What the fuzz targets share.

use ferrous_db::{
    command::SQLCommand, sql_parser::parse_sql, statement_end::StatementEnd, Connection, Database,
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
    let db = Database::in_memory();
    let mut conn = db.connect();
    let bytes = |conn: &Connection| {
        conn.database()
            .to_bytes()
            .expect("a database in memory has bytes")
    };
    let assert_rolled_back = |conn: &Connection, begin: &[u8], sql: &str| {
        assert!(
            !conn.in_transaction(),
            "ROLLBACK left the transaction open: {sql:?}"
        );
        assert!(
            bytes(conn).as_slice() == begin,
            "ROLLBACK did not restore the database from the start of the transaction: {sql:?}"
        );
    };
    // Track the transition into a transaction so an implicit SAVEPOINT can
    // supply the snapshot too.
    let mut at_begin: Option<Vec<u8>> = None;
    for sql in statements(text).iter().take(MOST_STATEMENTS) {
        let before = bytes(&conn);
        let was_open = conn.in_transaction();
        let ran = conn.execute(sql).is_ok();
        let open = conn.in_transaction();
        if !ran {
            assert!(
                before == bytes(&conn),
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
            assert_rolled_back(&conn, &begin, sql);
        } else if !was_open && open {
            at_begin = Some(before);
        } else if !open {
            at_begin = None;
        }
        let problems = conn
            .check_integrity()
            .expect("integrity check succeeds on in-memory db")
            .problems;
        assert!(
            problems.is_empty(),
            "after {sql:?}, the integrity check finds {:?}",
            problems.first()
        );
    }
    if let Some(begin) = at_begin {
        let sql = "ROLLBACK";
        conn.execute(sql)
            .expect("could not roll back the open transaction at the end of the script");
        assert_rolled_back(&conn, &begin, sql);
    }
    let written = bytes(&conn);
    let again = Database::from_bytes(&written).expect("FerrousDB reads what it wrote");
    assert!(
        again.to_bytes().expect("readable db writes bytes") == written,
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
    let Ok(db) = Database::from_bytes(bytes) else {
        return;
    };
    let conn = db.connect();
    let _ = conn.check_integrity();
    let written = db
        .to_bytes()
        .expect("a database that was read can be written");
    let again = Database::from_bytes(&written).expect("FerrousDB reads what it wrote");
    assert!(
        again
            .to_bytes()
            .expect("a database that was read can be written")
            == written,
        "a database read from its bytes gives other bytes"
    );
    if let Ok(snap) = conn.schema_snapshot() {
        for name in snap.tables.keys().chain(snap.views.keys()) {
            let sql = format!("SELECT * FROM \"{}\"", name.replace('"', "\"\""));
            let _ = conn.query(&sql);
        }
    }
}

/// Seals arbitrary bytes into a structurally checksum-valid v2 paged file
/// (Page 0 header CRC-32C + per-page CRC-32C) so fuzz mutations reach the
/// B+Tree, record, and catalog decoders.
pub fn sealed(data: &[u8]) -> Vec<u8> {
    const MAGIC: &[u8; 8] = b"\x89FeDB\r\n\x1a";
    const PAGE_SIZE: usize = 4096;
    let total_pages = ((data.len() / PAGE_SIZE).max(2)) as u32;
    let mut out = vec![0u8; (total_pages as usize) * PAGE_SIZE];
    let copy_len = data.len().min(out.len());
    out[..copy_len].copy_from_slice(&data[..copy_len]);

    // Seal Page 0 header.
    out[0..8].copy_from_slice(MAGIC);
    out[8..12].copy_from_slice(&2u32.to_le_bytes());
    out[12..14].copy_from_slice(&(PAGE_SIZE as u16).to_le_bytes());
    // The one flag there is: whether the leaves have short cells.
    out[14] &= 2;
    out[15] = 0;
    out[16..20].copy_from_slice(&total_pages.to_le_bytes());
    let catalog_root = u32::from_le_bytes(out[24..28].try_into().unwrap());
    if catalog_root == 0 || catalog_root >= total_pages {
        out[24..28].copy_from_slice(&1u32.to_le_bytes());
    }
    let header_crc = crc32c(&[&out[0..44]]);
    out[44..48].copy_from_slice(&header_crc.to_le_bytes());

    // Seal each data page `1..total_pages` with page_id-bound CRC-32C.
    for pid in 1..total_pages {
        let start = (pid as usize) * PAGE_SIZE;
        let page = &mut out[start..start + PAGE_SIZE];
        let pid_bytes = pid.to_le_bytes();
        let crc = crc32c(&[&pid_bytes, &page[0..12], &[0u8; 4], &page[16..]]);
        page[12..16].copy_from_slice(&crc.to_le_bytes());
    }
    out
}

/// CRC-32C (Castagnoli) matching `ferrous_storage::checksum`.
fn crc32c(parts: &[&[u8]]) -> u32 {
    let mut crc = !0u32;
    for byte in parts.iter().flat_map(|part| part.iter()) {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0x82F6_3B78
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
    fn crc32c_is_rfc3720() {
        assert_eq!(crc32c(&[b"1234", b"56789"]), 0xE306_9283);
    }

    #[test]
    fn a_file_sealed_again_is_the_same() {
        let db = Database::in_memory();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT)")
            .unwrap();
        conn.execute("INSERT INTO t VALUES (1, 'x'), (2, NULL)")
            .unwrap();
        conn.execute("CREATE VIEW v AS SELECT a FROM t").unwrap();
        let bytes = db.to_bytes().unwrap();
        assert_eq!(sealed(&bytes), bytes);
        let mut mutated = bytes.clone();
        mutated[4096 + 20] ^= 0x55;
        let resealed = sealed(&mutated);
        let _ = Database::from_bytes(&resealed);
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

    /// The files of `reproducers/` whose line in `reproducers/README.md` says
    /// the engine was fixed, each after its target.
    const FIXED: &[(&str, &str)] = &[
        ("statements", "returning-that-fails"),
        ("statements", "table-made-in-a-transaction"),
        ("sealed_file", "trigger-with-a-huge-count-of-columns"),
    ];

    /// CI runs these tests and not the targets. What once made a target fail
    /// and was fixed is run here again, as its target runs it, so that it
    /// does not come back unseen.
    #[test]
    fn what_made_a_target_fail_and_was_fixed_passes() {
        let kept = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("reproducers");
        for (target, name) in FIXED {
            let file = kept.join(target).join(name);
            let bytes =
                std::fs::read(&file).unwrap_or_else(|err| panic!("{}: {err}", file.display()));
            println!("{target}/{name}");
            match *target {
                "statements" => {
                    check_statements(std::str::from_utf8(&bytes).expect("statements are text"))
                }
                "sealed_file" => check_file(&sealed(&bytes)),
                other => panic!("the target {other} is not run here"),
            }
        }
    }

    /// The files of `seeds/<target>/`, by name, in the order of their names.
    fn seeds(target: &str) -> Vec<(String, Vec<u8>)> {
        let kept = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("seeds")
            .join(target);
        let mut files: Vec<_> = std::fs::read_dir(&kept)
            .unwrap_or_else(|err| panic!("{}: {err}", kept.display()))
            .map(|entry| entry.unwrap().path())
            .collect();
        files.sort();
        assert!(!files.is_empty(), "no seeds in {}", kept.display());
        let read = |file: std::path::PathBuf| {
            let name = file.file_name().unwrap().to_string_lossy().into_owned();
            (name, std::fs::read(&file).unwrap())
        };
        files.into_iter().map(read).collect()
    }

    /// A target starts from its seeds, and CI runs these tests and not the
    /// targets: a seed that `statements` fails on is told here. One of them,
    /// `13-transactions-05`, once failed unseen. The seed that fails is the
    /// last one printed.
    #[test]
    fn the_seeds_of_statements_pass() {
        for (name, bytes) in seeds("statements") {
            println!("{name}");
            let text = String::from_utf8(bytes).unwrap_or_else(|err| panic!("{name}: {err}"));
            check_statements(&text);
        }
    }

    /// The same for the two targets that start from `seeds/from_bytes`. Each
    /// seed is a database that is read: one that is not says nothing, and is
    /// to be written again (`cargo run --example seeds`).
    #[test]
    fn the_seeds_of_from_bytes_pass() {
        for (name, bytes) in seeds("from_bytes") {
            println!("{name}");
            if let Err(err) = Database::from_bytes(&bytes) {
                panic!("{name} is not read: {err}");
            }
            check_file(&bytes);
            check_file(&sealed(&bytes));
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
