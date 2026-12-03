//! The functions that SQLite has: what each gives, what it gives for NULL and
//! the types it refuses. And the operators that came with them: `GLOB`, `IS`,
//! the bits of a number, `->` and `COLLATE`.

mod common;

use std::io::Write;
use std::process::{Command, Stdio};

use common::{run_all, TempDir};
use ferrous_db::{DataType, FerrousDB, FerrousDBError};

fn db(statements: &[&str]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    run_all(&mut db, statements);
    db
}

/// The rows of a query as text, the values of each with a bar between them.
fn rows(db: &FerrousDB, sql: &str) -> Vec<String> {
    let result = db.query(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    let text = |value: &Option<ferrous_db::DataType>| match value {
        Some(value) => value.get_value(),
        None => "NULL".to_string(),
    };
    let rows = result.rows.iter();
    rows.map(|row| row.iter().map(text).collect::<Vec<_>>().join("|"))
        .collect()
}

/// The one row of a query without FROM.
fn row(sql: &str) -> String {
    let found = rows(&FerrousDB::in_memory(), &format!("SELECT {sql}"));
    assert_eq!(found.len(), 1, "{sql}");
    found[0].clone()
}

/// The one row of a query without FROM, each value as SQL writes it: a
/// `TEXT` is in quotes, so that `'2'`, `2`, `2.0` and `true` are told apart.
fn typed(sql: &str) -> String {
    let query = format!("SELECT {sql}");
    let result = FerrousDB::in_memory()
        .query(&query)
        .unwrap_or_else(|err| panic!("{sql}: {err}"));
    assert_eq!(result.rows.len(), 1, "{sql}");
    let text = |value: &Option<DataType>| value.as_ref().map_or("NULL".into(), DataType::to_sql);
    let values = result.rows[0].iter().map(text);
    values.collect::<Vec<_>>().join("|")
}

/// Checks what each list of expressions gives, with the types.
fn each_typed(cases: &[(&str, &str)]) {
    for (expressions, expected) in cases {
        assert_eq!(typed(expressions), *expected, "{expressions}");
    }
}

/// What the shell writes for `arguments` and `input`, run in `dir`.
fn shell(dir: &TempDir, arguments: &[&str], input: &str) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ferrousdb"))
        .current_dir(dir.path())
        .arg("data.ferrous")
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    String::from_utf8(output.stdout).unwrap()
}

/// Checks that each statement fails with an error that has its words, and
/// changes nothing.
fn refused(db: &mut FerrousDB, statements: &[(&str, &str)]) {
    let before = db.clone();
    for (sql, words) in statements {
        let err = match db.execute(sql) {
            Ok(output) => panic!("{sql} was accepted: {output}"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains(words), "{sql}: {err}");
        assert!(*db == before, "{sql}");
    }
}

fn all_refused(statements: &[(&str, &str)]) {
    refused(&mut FerrousDB::in_memory(), statements);
}

/// Checks what each list of expressions gives.
fn each(cases: &[(&str, &str)]) {
    for (expressions, expected) in cases {
        assert_eq!(row(expressions), *expected, "{expressions}");
    }
}

// ------------------------------------------------------------------- text

#[test]
fn text_is_trimmed_found_and_made_of_characters() {
    each(&[
        ("ltrim('  a  '), rtrim('  a  '), trim('  a  ')", "a  |  a|a"),
        (
            "ltrim('xxaxx', 'x'), rtrim('abcxx', 'xc'), trim('xyaxy', 'yx')",
            "axx|ab|a",
        ),
        (
            "trim('aba', ''), ltrim('', 'x'), TRIM('éaé' , 'é')",
            "aba||a",
        ),
        (
            "ltrim(NULL), rtrim('a', NULL), trim(NULL, 'x')",
            "NULL|NULL|NULL",
        ),
        (
            "instr('hello', 'l'), instr('hello', 'z'), instr('aé b', 'b')",
            "3|0|4",
        ),
        (
            "instr('', ''), instr('abc', ''), instr('😀😀a', 'a')",
            "1|1|3",
        ),
        (
            "instr(x'010203', x'0203'), instr(x'01', x'02'), instr(x'01', x'')",
            "2|0|1",
        ),
        ("instr(NULL, 'a'), instr('a', NULL)", "NULL|NULL"),
        ("char(72, 105), char(), char(128512), char(233)", "Hi||😀|é"),
        ("char(72, NULL), length(char(0))", "NULL|1"),
        (
            "unicode('A'), unicode('é'), unicode('😀x'), unicode(NULL)",
            "65|233|128512|NULL",
        ),
    ]);
    all_refused(&[
        ("SELECT ltrim(1)", "LTRIM takes TEXT, and 1 is INTEGER"),
        ("SELECT rtrim('a', 1)", "RTRIM takes TEXT, and 1 is INTEGER"),
        (
            "SELECT ltrim('a', 'b', 'c')",
            "LTRIM takes 1 or 2 values, not 3",
        ),
        (
            "SELECT instr('a', x'61')",
            "INSTR takes two TEXTs or two BLOBs",
        ),
        (
            "SELECT instr(1, 'a')",
            "INSTR takes TEXT or BLOB, and 1 is INTEGER",
        ),
        ("SELECT instr('a')", "INSTR takes 2 values, not 1"),
        ("SELECT char('a')", "CHAR takes INTEGER, and 'a' is TEXT"),
        (
            "SELECT char(-1)",
            "Evaluation error: CHAR(-1) is no character",
        ),
        ("SELECT char(55296)", "CHAR(55296) is no character"),
        ("SELECT char(1114112)", "CHAR(1114112) is no character"),
        (
            "SELECT unicode('')",
            "Evaluation error: UNICODE('') has no value",
        ),
        (
            "SELECT unicode(65)",
            "UNICODE takes TEXT, and 65 is INTEGER",
        ),
    ]);
}

#[test]
fn values_are_quoted_and_joined() {
    each(&[
        ("quote('it''s'), quote(1), quote(NULL)", "'it''s'|1|NULL"),
        (
            "quote(1.5), quote(true), quote(x'0a'), quote('')",
            "1.5|true|X'0A'|''",
        ),
        (
            "concat('a', 'b', NULL, 'c'), concat(NULL), concat('')",
            "abc||",
        ),
        (
            "concat_ws('-', 'a', 'b'), concat_ws(', ', 'a', NULL, 'c')",
            "a-b|a, c",
        ),
        (
            "concat_ws('-', NULL, NULL), concat_ws(NULL, 'a'), concat_ws('', 'a', 'b')",
            "|NULL|ab",
        ),
        (
            "typeof(1), typeof(1.5), typeof('a'), typeof(x'00')",
            "integer|real|text|blob",
        ),
        (
            "typeof(NULL), typeof(true), typeof(1 > 0), typeof(1 + 1.5)",
            "null|boolean|boolean|real",
        ),
    ]);
    all_refused(&[
        (
            "SELECT concat('a', 1)",
            "CONCAT takes TEXT, and 1 is INTEGER",
        ),
        ("SELECT concat()", "CONCAT takes at least 1 values, not 0"),
        (
            "SELECT concat_ws('-')",
            "CONCAT_WS takes at least 2 values, not 1",
        ),
        (
            "SELECT concat_ws(1, 'a')",
            "CONCAT_WS takes TEXT, and 1 is INTEGER",
        ),
        ("SELECT quote()", "QUOTE takes 1 value, not 0"),
        ("SELECT typeof(1, 2)", "TYPEOF takes 1 value, not 2"),
    ]);
}

#[test]
fn printf_writes_values_as_its_format_says() {
    each(&[
        ("printf('%05.2f|%d|%s', 3.14159, 42, 'x')", "03.14|42|x"),
        (
            "format('%s!', 'hi'), printf('100%%'), printf('none')",
            "hi!|100%|none",
        ),
        (
            "printf('%5d|%-5d|%05d|%+d|% d', 42, 42, -42, 42, 42)",
            "   42|42   |-0042|+42| 42",
        ),
        (
            "printf('%.3s|%5s|%-5s|', 'abcdef', 'ab', 'ab')",
            "abc|   ab|ab   |",
        ),
        (
            "printf('%f|%.0f|%10.3f|%+.1f', 3.14159, 2.5, -1.5, 2.25)",
            "3.141590|3|    -1.500|+2.3",
        ),
        ("printf('%x|%X|%o|%i', 255, 255, 8, 7)", "ff|FF|10|7"),
        (
            "printf('%.2f', 0.125), printf('%.2f', 2.675), printf('%f', 2)",
            "0.13|2.67|2.000000",
        ),
        (
            "printf('%d', NULL), printf(NULL, 1), format('%s', NULL)",
            "NULL|NULL|NULL",
        ),
    ]);
    let mut db = db(&[
        "CREATE TABLE t (f TEXT, n INT, s TEXT)",
        "INSERT INTO t VALUES ('%d', 1, 'a'), ('%s', 2, 'b'), ('%d %d', 3, 'c')",
    ]);
    assert_eq!(rows(&db, "SELECT printf(f, n) FROM t WHERE n = 1"), ["1"]);
    assert_eq!(rows(&db, "SELECT printf(f, s) FROM t WHERE n = 2"), ["b"]);
    refused(
        &mut db,
        &[
            (
                "SELECT printf('%d', 'a')",
                "PRINTF %d takes INTEGER, and 'a' is TEXT",
            ),
            (
                "SELECT printf('%d', 1.5)",
                "PRINTF %d takes INTEGER, and 1.5 is REAL",
            ),
            (
                "SELECT format('%s', 12)",
                "FORMAT %s takes TEXT, and 12 is INTEGER",
            ),
            (
                "SELECT printf('%f', true)",
                "PRINTF %f takes INTEGER or REAL",
            ),
            (
                "SELECT printf('%d')",
                "PRINTF writes 1 value and is given 0",
            ),
            (
                "SELECT printf('%d %d', 1)",
                "PRINTF writes 2 values and is given 1",
            ),
            (
                "SELECT format('x', 1)",
                "FORMAT writes 0 values and is given 1",
            ),
            ("SELECT printf('%c', 1)", "PRINTF does not support %c"),
            ("SELECT printf('%e', 1.5)", "does not support %e"),
            ("SELECT printf('%#x', 1)", "does not support the flag #"),
            ("SELECT printf('%*d', 1, 2)", "from a value"),
            ("SELECT printf(1)", "PRINTF takes TEXT, and 1 is INTEGER"),
            ("SELECT printf()", "PRINTF takes at least 1 values, not 0"),
            (
                "SELECT printf(f, s) FROM t WHERE n = 1",
                "Evaluation error: PRINTF %d cannot write 'a'",
            ),
            (
                "SELECT printf(f, n) FROM t WHERE n = 3",
                "PRINTF writes 2 values and is given 1",
            ),
            (
                "SELECT printf('%999999999d', 1)",
                "PRINTF would make a text of more than 268435456 bytes",
            ),
        ],
    );
}

#[test]
fn printf_and_strftime_have_different_uppercase_f_conversions() {
    let mut db = db(&["CREATE TABLE t (f TEXT)", "INSERT INTO t VALUES ('%F')"]);
    refused(
        &mut db,
        &[
            (
                "SELECT printf('%F', 1.25)",
                "Parse error: PRINTF does not support %F",
            ),
            (
                "SELECT format(f, 1.25) FROM t",
                "Evaluation error: FORMAT does not support %F",
            ),
        ],
    );
    each(&[(
        "printf('%%F'), strftime('%F', '2024-03-15')",
        "%F|2024-03-15",
    )]);
}

// ---------------------------------------------------------------- numbers

#[test]
fn decimal_formatting_rounds_only_once() {
    each_typed(&[
        (
            "printf('%.4f', 100.00855), round(100.00855, 4), \
             printf('%.4f', -100.00855), round(-100.00855, 4)",
            "'100.0085'|100.0085|'-100.0085'|-100.0085",
        ),
        (
            "printf('%.4f', 100.00855000000001), round(100.00855000000001, 4)",
            "'100.0086'|100.0086",
        ),
        (
            "printf('%.0f', 0.49999999999999994), round(0.49999999999999994), \
             round(-0.49999999999999994)",
            "'0'|1.0|-1.0",
        ),
        (
            "strftime('%J', '2024-03-22 23:02:03.124')",
            "'2460392.459758379'",
        ),
    ]);
}

#[test]
fn numbers_are_rounded_as_in_sqlite() {
    each(&[
        (
            "round(2.567, 2), round(2.5), round(-2.5), round(2)",
            "2.57|3.0|-3.0|2.0",
        ),
        (
            "round(0.125, 2), round(2.675, 2), round(1.005, 2), round(2.345, 2)",
            "0.13|2.67|1.0|2.35",
        ),
        (
            "round(1e300, 2), round(-0.4), round(1.5, 0), round(1234.5678, 30)",
            "1e300|0.0|2.0|1234.5678",
        ),
        (
            "round(NULL), round(1.5, NULL), typeof(round(1))",
            "NULL|NULL|real",
        ),
        (
            "sign(-4), sign(0), sign(2.5), sign(-0.1), sign(NULL)",
            "-1|0|1|-1|NULL",
        ),
        (
            "ceil(1.2), ceiling(-1.2), floor(1.8), floor(-1.2)",
            "2.0|-1.0|1.0|-2.0",
        ),
        (
            "ceil(5), floor(-5), typeof(ceil(5)), ceil(NULL)",
            "5|-5|integer|NULL",
        ),
        (
            "sqrt(16), sqrt(2.25), sqrt(0), sqrt(NULL)",
            "4.0|1.5|0.0|NULL",
        ),
        (
            "power(2, 10), pow(2.0, -1), power(9, 0.5), pow(NULL, 2)",
            "1024.0|0.5|3.0|NULL",
        ),
        (
            "mod(7, 3), mod(-7, 3), mod(7.5, 2), mod(7, NULL)",
            "1.0|-1.0|1.5|NULL",
        ),
        (
            "max(1, 5, 3), min(1, 5, 3), max('a', 'B'), min('a', 'B')",
            "5|1|a|B",
        ),
        (
            "max(1, 2.5), max(3, 2.5), min(x'01', x'02'), max(false, true)",
            "2.5|3.0|x'01'|true",
        ),
        ("max(1, NULL, 3), min(NULL, 1)", "NULL|NULL"),
    ]);
    all_refused(&[
        (
            "SELECT round('a')",
            "ROUND takes INTEGER or REAL, and 'a' is TEXT",
        ),
        (
            "SELECT round(1.5, 1.5)",
            "ROUND takes INTEGER, and 1.5 is REAL",
        ),
        (
            "SELECT round(1.5, -1)",
            "Parse error: ROUND cannot keep -1 decimals",
        ),
        ("SELECT sign('a')", "SIGN takes INTEGER or REAL"),
        (
            "SELECT ceil(true)",
            "CEIL takes INTEGER or REAL, and true is BOOLEAN",
        ),
        ("SELECT floor('1')", "FLOOR takes INTEGER or REAL"),
        ("SELECT sqrt(-1)", "Evaluation error: SQRT(-1) has no value"),
        ("SELECT power(-1, 0.5)", "POWER(-1, 0.5) has no value"),
        (
            "SELECT power(10, 400)",
            "POWER(10, 400) does not fit a REAL",
        ),
        ("SELECT mod(1, 0)", "MOD(1, 0) divides by zero"),
        ("SELECT mod(1.5, 0.0)", "divides by zero"),
        ("SELECT pow('2', 2)", "POW takes INTEGER or REAL"),
        (
            "SELECT max(1, 'a')",
            "1 is INTEGER and 'a' is TEXT: they have to be of one type",
        ),
        (
            "SELECT min(1)",
            "there is no table for aggregates and groups",
        ),
    ]);
    let db = db(&[
        "CREATE TABLE t (n INT, d INT, x REAL)",
        "INSERT INTO t VALUES (1, 2, 0.125), (2, -1, 2.5), (3, NULL, NULL)",
    ]);
    assert_eq!(
        rows(&db, "SELECT round(x, 2), max(n, 2), min(n, x) FROM t"),
        ["0.13|2|0.125", "2.5|2|2.0", "NULL|3|NULL"]
    );
    let err = db.query("SELECT round(x, d) FROM t").unwrap_err();
    let err = err.to_string();
    assert!(
        err.contains("Evaluation error: ROUND cannot keep -1 decimals"),
        "{err}"
    );
    // The aggregate is of one value.
    assert_eq!(rows(&db, "SELECT max(n), min(x) FROM t"), ["3|0.125"]);
}

// ----------------------------------------------------------------- others

#[test]
fn ifnull_iif_and_random_give_what_sqlite_does() {
    each(&[
        (
            "ifnull(NULL, 'x'), ifnull('a', 'x'), ifnull(NULL, NULL)",
            "x|a|NULL",
        ),
        (
            "ifnull(1, 2.5), iif(1 > 0, 'yes', 'no'), iif(NULL, 1, 2)",
            "1.0|yes|2",
        ),
        (
            "iif(false, 1), iif(true, 1), iif(1 = 1, 2, 2.5)",
            "NULL|1|2.0",
        ),
        // Only what is chosen is computed.
        ("iif(true, 1, 1 / 0), ifnull(1, 1 / 0)", "1|1"),
        (
            "random() BETWEEN -9223372036854775808 AND 9223372036854775807",
            "true",
        ),
        ("typeof(random()), random() <> random()", "integer|true"),
    ]);
    all_refused(&[
        ("SELECT ifnull(1)", "IFNULL takes 2 values, not 1"),
        ("SELECT ifnull(1, 'a')", "1 is INTEGER and 'a' is TEXT"),
        (
            "SELECT iif(1, 'a', 'b')",
            "IIF takes BOOLEAN, and 1 is INTEGER",
        ),
        ("SELECT iif(true, 1, 'b')", "1 is INTEGER and 'b' is TEXT"),
        ("SELECT iif(true)", "IIF takes 2 or 3 values, not 1"),
        ("SELECT iif(false, 1, 1 / 0)", "divides by zero"),
        ("SELECT random(1)", "RANDOM takes 0 values, not 1"),
    ]);
    let mut db = db(&["CREATE TABLE t (id INT, n INT DEFAULT (random()))"]);
    run_all(&mut db, &["INSERT INTO t (id) VALUES (1), (2), (3)"]);
    assert_eq!(rows(&db, "SELECT COUNT(DISTINCT n) FROM t"), ["3"]);
    assert_eq!(rows(&db, "SELECT COUNT(*) FROM t ORDER BY random()"), ["3"]);
    refused(
        &mut db,
        &[
            (
                "CREATE TABLE u (n INT CHECK (n < random()))",
                "A CHECK cannot use RANDOM, which is not the same each time",
            ),
            (
                "CREATE TABLE u (n INT, m INT AS (n + random()) VIRTUAL)",
                "A generated column cannot use RANDOM",
            ),
            (
                "CREATE INDEX i ON t (random())",
                "An index cannot use RANDOM",
            ),
        ],
    );
}

// ------------------------------------------------------------------ dates

#[test]
fn end_of_month_uses_the_last_day_of_the_current_month() {
    each(&[
        ("date('9999-12-15', 'end of month')", "9999-12-31"),
        (
            "datetime('9999-12-15', 'end of month', 'subsec')",
            "9999-12-31 23:59:59.999",
        ),
        ("date('2024-02-15', 'end of month')", "2024-02-29"),
    ]);
}

#[test]
fn dates_are_written_as_sqlite_writes_them() {
    each(&[
        (
            "date('2024-03-15'), time('2024-03-15 10:20:30')",
            "2024-03-15|10:20:30",
        ),
        (
            "datetime('2024-03-15 10:20:30'), date('2024-03-15', '+1 month')",
            "2024-03-15 10:20:30|2024-04-15",
        ),
        (
            "strftime('%Y-%m', '2024-03-15'), julianday('2024-03-15')",
            "2024-03|2460384.5",
        ),
        (
            "unixepoch('2024-03-15'), datetime(1710460800, 'unixepoch')",
            "1710460800|2024-03-15 00:00:00",
        ),
        (
            "datetime('1710460800.5', 'unixepoch'), date('2460384.5')",
            "2024-03-15 00:00:00|2024-03-15",
        ),
        (
            "date('2024-01-31', '+1 month'), date('2024-02-29', '+1 year')",
            "2024-03-02|2025-03-01",
        ),
        (
            "datetime('2024-03-15 10:20:30', '+1.5 hours', '-30 seconds')",
            "2024-03-15 11:50:00",
        ),
        (
            "date('2024-03-15', 'start of month'), date('2024-03-15', 'start of year')",
            "2024-03-01|2024-01-01",
        ),
        (
            "datetime('2024-03-15 10:20', 'start of day'), date('2024-03-15', 'weekday 0')",
            "2024-03-15 00:00:00|2024-03-17",
        ),
        (
            "date(2460384.5), date('2460384.5'), time('10:20'), date('10:20')",
            "2024-03-15|2024-03-15|10:20:00|2000-01-01",
        ),
        (
            "datetime('2024-03-15T10:20:30Z'), datetime('2024-03-15 10:20:30+02:00')",
            "2024-03-15 10:20:30|2024-03-15 08:20:30",
        ),
        (
            "strftime('%d %H:%M:%f %j %w', '2024-03-05 07:08:09.250')",
            "05 07:08:09.250 065 2",
        ),
        (
            "date(NULL), date('2024-03-15', NULL), strftime(NULL, 'now'), julianday(NULL)",
            "NULL|NULL|NULL|NULL",
        ),
        (
            "typeof(julianday('2024-01-01')), typeof(unixepoch('2024-01-01'))",
            "real|integer",
        ),
    ]);
    all_refused(&[
        (
            "SELECT date('2024-13-01')",
            "Evaluation error: '2024-13-01' is not a time",
        ),
        ("SELECT date('2024-02-30')", "'2024-02-30' is not a time"),
        ("SELECT date('nope')", "'nope' is not a time"),
        (
            "SELECT date('2024-03-15', 'localtime')",
            "Parse error: 'localtime' cannot be computed: there is no time zone but UTC",
        ),
        (
            "SELECT date('2024-03-15', 'utc')",
            "there is no time zone but UTC",
        ),
        (
            "SELECT date('2024-03-15', '+1 fortnight')",
            "'+1 fortnight' is not a modifier of a time",
        ),
        (
            "SELECT date('2024-03-15', 'weekday 7')",
            "a day of the week",
        ),
        (
            "SELECT date('2024-03-15', 'unixepoch')",
            "has to be the first modifier, after a number",
        ),
        ("SELECT date('9999-12-31', '+1 day')", "after 9999"),
        (
            "SELECT strftime('%q', '2024-01-01')",
            "Parse error: STRFTIME does not know %q",
        ),
        (
            "SELECT date(true)",
            "DATE takes TEXT or INTEGER or REAL, and true is BOOLEAN",
        ),
        (
            "SELECT date('2024-01-01', 1)",
            "DATE takes TEXT, and 1 is INTEGER",
        ),
        (
            "SELECT strftime(1, 'now')",
            "STRFTIME takes TEXT, and 1 is INTEGER",
        ),
        (
            "SELECT strftime()",
            "STRFTIME takes at least 1 values, not 0",
        ),
    ]);
    // What is not written is checked when it is computed.
    let db = db(&[
        "CREATE TABLE t (d TEXT, m TEXT)",
        "INSERT INTO t VALUES ('2024-03-15', '+1 day'), ('now', NULL), (NULL, 'nope')",
    ]);
    let date = "SELECT date(d, m) FROM t";
    assert_eq!(
        rows(&db, &format!("{date} WHERE m = '+1 day' OR d IS NULL")),
        ["2024-03-16", "NULL"]
    );
    for (sql, words) in [
        (
            "SELECT date('2024-01-01', m) FROM t WHERE m = 'nope'",
            "Evaluation error: 'nope' is not a modifier",
        ),
        (
            "SELECT date(d) FROM t WHERE m IS NULL",
            "DATE cannot read the time 'now' from a row: write 'now' in the statement",
        ),
    ] {
        let err = db.query(sql).unwrap_err().to_string();
        assert!(err.contains(words), "{sql}: {err}");
    }
}

#[test]
fn now_is_the_time_of_the_statement() {
    let mut db = db(&[]);
    assert_eq!(
        rows(
            &db,
            "SELECT date('now') = date(CURRENT_TIMESTAMP), datetime() = CURRENT_TIMESTAMP"
        ),
        ["true|true"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT CURRENT_DATE = date('now'), CURRENT_TIME = time('NOW'), length(CURRENT_TIME)"
        ),
        ["true|true|8"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT julianday('now') > 2460000, unixepoch() > 1700000000, strftime('%Y') > '2020'"
        ),
        ["true|true|true"]
    );
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (id INT, day TEXT DEFAULT (date('now')), made TEXT DEFAULT CURRENT_DATE)",
            "INSERT INTO t (id) VALUES (1)",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT day = made, length(day) FROM t"),
        ["true|10"]
    );
    refused(
        &mut db,
        &[
            (
                "CREATE TABLE u (d TEXT CHECK (d < date('now')))",
                "A CHECK cannot use 'now', which is not the same each time",
            ),
            (
                "CREATE TABLE u (d TEXT, e TEXT AS (date()) VIRTUAL)",
                "A generated column cannot use 'now'",
            ),
            (
                "CREATE INDEX i ON t (julianday(day, 'now'))",
                "'now' is not a modifier",
            ),
            (
                "CREATE INDEX i ON t (unixepoch())",
                "An index cannot use 'now'",
            ),
        ],
    );
    // A date of what is not 'now' is the same each time.
    run_all(
        &mut db,
        &[
            "CREATE TABLE u (d TEXT CHECK (d = date(d)), e TEXT AS (date(d, '+1 day')) VIRTUAL)",
            "INSERT INTO u (d) VALUES ('2024-03-15')",
            "CREATE INDEX years ON u (strftime('%Y', d))",
        ],
    );
    assert_eq!(rows(&db, "SELECT e FROM u"), ["2024-03-16"]);
    refused(
        &mut db,
        &[(
            "INSERT INTO u (d) VALUES ('2024-03-15 10:00')",
            "CHECK constraint failed",
        )],
    );
}

// ------------------------------------------------------------- aggregates

#[test]
fn total_and_group_concat_are_aggregates() {
    let mut db = db(&[
        "CREATE TABLE sales (region TEXT, product TEXT, amount INT, price REAL)",
        "INSERT INTO sales VALUES ('north', 'apple', 10, 1.5), ('north', 'pear', 5, 2.0), \
         ('south', 'apple', 7, 1.5), ('south', 'plum', NULL, NULL), ('east', 'apple', 3, 1.25)",
    ]);
    assert_eq!(
        rows(
            &db,
            "SELECT total(amount), total(price), sum(amount) FROM sales"
        ),
        ["25.0|6.25|25"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT total(amount), sum(amount) FROM sales WHERE amount > 100"
        ),
        ["0.0|NULL"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT region, total(amount) FROM sales GROUP BY region"
        ),
        ["north|15.0", "south|7.0", "east|3.0"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT group_concat(product) FROM sales WHERE region = 'north'"
        ),
        ["apple,pear"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT region, group_concat(product, '/'), string_agg(product, ', ') \
             FROM sales GROUP BY region"
        ),
        [
            "north|apple/pear|apple, pear",
            "south|apple/plum|apple, plum",
            "east|apple|apple"
        ]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT group_concat(DISTINCT product), group_concat(product, '') FROM sales"
        ),
        ["apple,pear,plum|applepearappleplumapple"]
    );
    // NULL is left out, and of no rows it is NULL.
    assert_eq!(
        rows(
            &db,
            "SELECT group_concat(CASE WHEN amount > 5 THEN product END) FROM sales"
        ),
        ["apple,apple"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT group_concat(product) FROM sales WHERE amount > 100"
        ),
        ["NULL"]
    );
    assert_eq!(
        rows(
            &db,
            "SELECT region FROM sales GROUP BY region HAVING group_concat(product) LIKE '%plum%'"
        ),
        ["south"]
    );
    refused(
        &mut db,
        &[
            (
                "SELECT total(product) FROM sales",
                "Type mismatch for column 'product'",
            ),
            (
                "SELECT group_concat(amount) FROM sales",
                "GROUP_CONCAT takes TEXT, and amount is INTEGER",
            ),
            (
                "SELECT string_agg(product) FROM sales",
                "string_agg(product)",
            ),
            (
                "SELECT group_concat(product, region) FROM sales",
                "takes what goes between the texts as a text in quotes",
            ),
            (
                "SELECT group_concat(product, NULL) FROM sales",
                "as a text in quotes",
            ),
            (
                "SELECT group_concat(product, ',', ';') FROM sales",
                "group_concat(product, ',', ';')",
            ),
            ("SELECT total(*) FROM sales", "total(*)"),
            ("SELECT group_concat('a')", "aggregates and groups"),
        ],
    );
    // A view keeps them as they are written.
    run_all(
        &mut db,
        &[
            "CREATE VIEW names AS SELECT region, string_agg(product, ' & ') AS products, \
           total(price) AS paid FROM sales GROUP BY region",
        ],
    );
    assert_eq!(
        rows(
            &db,
            "SELECT products, paid FROM names WHERE region = 'north'"
        ),
        ["apple & pear|3.5"]
    );
}

// ------------------------------------------------------------------- JSON

#[test]
fn json_is_made_and_read() {
    each(&[
        (
            "json('{ \"a\" : [1, 2.50, \"x y\"] }'), json(' 1 '), json(NULL)",
            "{\"a\":[1,2.50,\"x y\"]}|1|NULL",
        ),
        (
            "json_object('a', 1, 'b', 'x'), json_object()",
            "{\"a\":1,\"b\":\"x\"}|{}",
        ),
        (
            "json_object('a', 1.5, 'b', NULL, 'c', true)",
            "{\"a\":1.5,\"b\":null,\"c\":true}",
        ),
        (
            "json_array(1, 'two', NULL), json_array(), json_array('a\"b\\c')",
            "[1,\"two\",null]|[]|[\"a\\\"b\\\\c\"]",
        ),
        // What a JSON function gives goes in as JSON, any other text as a
        // string.
        (
            "json_object('a', json_object('b', 1)), json_object('a', '{\"b\":1}')",
            "{\"a\":{\"b\":1}}|{\"a\":\"{\\\"b\\\":1}\"}",
        ),
        (
            "json_array(json('[1]'), json_array(2), '{}' -> '$')",
            "[[1],[2],{}]",
        ),
        (
            "json_array_length('[1, 2, 3]'), json_array_length('[]'), json_array_length('{\"a\":1}')",
            "3|0|0",
        ),
        (
            "json_array_length('[1,[2,3]]', '$[1]'), json_array_length('[1]', '$.x'), \
             json_array_length(NULL)",
            "2|NULL|NULL",
        ),
        (
            "'{\"a\": 2}' -> '$.a', '{\"a\": \"x\"}' ->> '$.a', '{\"a\": \"x\"}' -> '$.a'",
            "2|x|\"x\"",
        ),
        (
            "'{\"a\": [1, 2]}' -> 'a', '[1,2,3]' -> 1, '[1,2,3]' -> -1, '[1,2,3]' ->> '[0]'",
            "[1,2]|2|3|1",
        ),
        (
            "'{\"a\": null}' -> '$.a', '{\"a\": null}' ->> '$.a', '{}' -> '$.b', NULL -> '$'",
            "null|NULL|NULL|NULL",
        ),
        (
            "'{\"a\": {\"b\": [5]}}' -> 'a' -> 'b' ->> 0, '{\"a b\": 1}' ->> 'a b'",
            "5|1",
        ),
    ]);
    all_refused(&[
        (
            "SELECT json('{\"a\":')",
            "Evaluation error: JSON takes JSON, and '{\"a\":' is not",
        ),
        ("SELECT json(1)", "JSON takes TEXT, and 1 is INTEGER"),
        (
            "SELECT json_object('a')",
            "JSON_OBJECT takes a name and a value for each key",
        ),
        (
            "SELECT json_object(1, 2)",
            "JSON_OBJECT, for a name, takes TEXT, and 1 is INTEGER",
        ),
        (
            "SELECT json_object(NULL, 2)",
            "JSON_OBJECT takes a text for each name, not NULL",
        ),
        (
            "SELECT json_object('a', x'00')",
            "JSON_OBJECT takes TEXT or INTEGER or REAL or BOOLEAN",
        ),
        (
            "SELECT json_array(x'00')",
            "JSON_ARRAY takes TEXT or INTEGER or REAL or BOOLEAN",
        ),
        (
            "SELECT json_array_length('[1', '$')",
            "JSON_ARRAY_LENGTH takes JSON",
        ),
        (
            "SELECT json_array_length('[1]', 'x')",
            "Parse error: 'x' is not a path in JSON",
        ),
        (
            "SELECT 'nope' -> '$'",
            "Evaluation error: -> takes JSON, and 'nope' is not",
        ),
        ("SELECT '{}' -> '$x'", "Parse error: '$x' is not a path"),
        ("SELECT 1 -> '$'", "-> takes TEXT, and 1 is INTEGER"),
        (
            "SELECT '{}' ->> 1.5",
            "->> takes TEXT or INTEGER, and 1.5 is REAL",
        ),
    ]);
}

// -------------------------------------------------------------- operators

#[test]
fn glob_is_like_with_the_wildcards_of_a_shell() {
    let mut db = db(&[
        "CREATE TABLE t (a INTEGER, b TEXT)",
        "INSERT INTO t VALUES (1, 'Apple'), (2, 'banana'), (3, 'a*c'), (NULL, NULL)",
    ]);
    for (condition, expected) in [
        ("b GLOB 'A*'", &["1"][..]),
        ("b GLOB 'a*'", &["3"]),
        ("b NOT GLOB 'a*'", &["1", "2"]),
        ("b GLOB '?????'", &["1"]),
        ("b GLOB '*an*'", &["2"]),
        ("b GLOB 'a[*]c'", &["3"]),
        ("b GLOB '[a-c]*'", &["2", "3"]),
        ("b GLOB '[^a-c]*'", &["1"]),
        ("b GLOB '['", &[]),
        ("glob('*a', b)", &["2"]),
        ("NOT b GLOB '*a*' OR a = 1", &["1"]),
        ("(b GLOB 'A*') = (a = 1)", &["1", "2", "3"]),
    ] {
        let sql = format!("SELECT a FROM t WHERE {condition}");
        assert_eq!(rows(&db, &sql), expected, "{sql}");
    }
    each(&[
        (
            "'abc' GLOB 'a?c', 'abc' GLOB 'A*', NULL GLOB '*', 'a' GLOB NULL",
            "true|false|NULL|NULL",
        ),
        ("'a' NOT GLOB 'b', 'é😀' GLOB '??'", "true|true"),
    ]);
    refused(
        &mut db,
        &[
            (
                "SELECT a FROM t WHERE a GLOB '1'",
                "GLOB takes TEXT, and a is INTEGER",
            ),
            (
                "SELECT a FROM t WHERE b GLOB 1",
                "GLOB takes TEXT, and 1 is INTEGER",
            ),
            ("SELECT a FROM t WHERE b GLOB 'a' = true", "needs brackets"),
            (
                "SELECT a FROM t WHERE b GLOB 'a' GLOB 'b'",
                "needs brackets",
            ),
            ("SELECT glob('a')", "GLOB takes a text and a pattern"),
            ("SELECT a FROM t WHERE b GLOB 'a' ESCAPE 'b'", "Parse error"),
        ],
    );
}

#[test]
fn is_compares_any_two_values_and_null_too() {
    let db = db(&[
        "CREATE TABLE t (a INTEGER, b TEXT)",
        "INSERT INTO t VALUES (1, 'x'), (2, NULL), (NULL, 'x'), (NULL, NULL)",
    ]);
    for (condition, expected) in [
        ("a IS 1", &["1|x"][..]),
        ("a IS NOT 1", &["2|NULL", "NULL|x", "NULL|NULL"]),
        ("a IS NULL", &["NULL|x", "NULL|NULL"]),
        ("b IS 'x'", &["1|x", "NULL|x"]),
        ("a IS '1'", &["1|x"]),
        (
            "a IS DISTINCT FROM 2 AND b IS NOT DISTINCT FROM 'x'",
            &["1|x", "NULL|x"],
        ),
        ("NOT a IS 2", &["1|x", "NULL|x", "NULL|NULL"]),
        ("a ISNULL AND b NOTNULL", &["NULL|x"]),
        ("(a = 1) IS (b = 'x')", &["1|x", "NULL|NULL"]),
    ] {
        let sql = format!("SELECT * FROM t WHERE {condition}");
        assert_eq!(rows(&db, &sql), expected, "{sql}");
    }
    each(&[
        (
            "1 IS 1, NULL IS NOT 1, NULL IS NULL, 1 IS NULL, 1 IS 1.0",
            "true|true|true|false|true",
        ),
        (
            "1 IS DISTINCT FROM NULL, NULL IS NOT DISTINCT FROM NULL",
            "true|true",
        ),
        (
            "'a' IS 'A', true IS (1 = 1), x'00' IS NOT x'01'",
            "false|true|true",
        ),
    ]);
    all_refused(&[
        ("SELECT 1 IS 'a'", "Cannot compare 1 with \"a\""),
        ("SELECT 1 IS 1 IS 1", "needs brackets"),
        ("SELECT 1 IS TRUE", "Unsupported condition"),
    ]);
    for condition in ["a IS 'x'", "a IS b"] {
        let err = db
            .query(&format!("SELECT * FROM t WHERE {condition}"))
            .unwrap_err();
        assert!(matches!(err, FerrousDBError::TypeMismatch(_)), "{err}");
    }
}

#[test]
fn the_bits_of_numbers_are_operated_on() {
    each(&[
        ("6 & 3, 6 | 3, ~0, ~5, ~-1, 5 & -1", "2|7|-1|-6|0|5"),
        (
            "1 << 4, 256 >> 2, -8 >> 1, 1 << 63, 1 << 64, -1 >> 64",
            "16|64|-4|-9223372036854775808|0|-1",
        ),
        (
            "1 << -1, 8 >> -1, 1 << 9223372036854775807, 1 >> -9223372036854775808",
            "0|16|0|0",
        ),
        // As SQLite reads them: from left to right, after + and -.
        ("6 | 1 & 3, 1 << 2 + 1, 2 + 1 << 1, 1 | 2 = 3", "3|8|6|true"),
        ("+3, +-3, -+3, +(1 + 1), ~~5, ~(~5)", "3|-3|-3|2|5|5"),
        ("NULL & 1, ~NULL, +NULL, 1 << NULL", "NULL|NULL|NULL|NULL"),
    ]);
    all_refused(&[
        ("SELECT 1.5 & 1", "& takes INTEGER, and 1.5 is REAL"),
        ("SELECT 1 | 'a'", "| takes INTEGER, and 'a' is TEXT"),
        ("SELECT ~1.5", "~ takes INTEGER, and 1.5 is REAL"),
        ("SELECT ~true", "~ takes INTEGER"),
        ("SELECT +'a'", "+ takes INTEGER or REAL, and 'a' is TEXT"),
        ("SELECT 1 << 1.0", "<< takes INTEGER"),
        ("SELECT 1 + 1 >> 'a'", ">> takes INTEGER, and 'a' is TEXT"),
    ]);
}

#[test]
fn a_collation_compares_and_sorts_texts() {
    let mut db = db(&[
        "CREATE TABLE t (a INTEGER, b TEXT)",
        "INSERT INTO t VALUES (1, 'Apple'), (2, 'banana'), (3, NULL), (4, 'apple '), (5, 'APPLE')",
    ]);
    for (sql, expected) in [
        (
            "SELECT a FROM t WHERE b = 'apple' COLLATE NOCASE",
            &["1", "5"][..],
        ),
        (
            "SELECT a FROM t WHERE b COLLATE NOCASE = 'apple'",
            &["1", "5"],
        ),
        ("SELECT a FROM t WHERE b COLLATE RTRIM = 'apple'", &["4"]),
        ("SELECT a FROM t WHERE b = 'apple' COLLATE BINARY", &[]),
        (
            "SELECT a FROM t WHERE b COLLATE NOCASE IN ('APPLE', 'Banana')",
            &["1", "2", "5"],
        ),
        (
            "SELECT a FROM t WHERE b COLLATE NOCASE BETWEEN 'b' AND 'c'",
            &["2"],
        ),
        (
            "SELECT a FROM t WHERE b BETWEEN 'A' COLLATE NOCASE AND 'apple'",
            &["1", "5"],
        ),
        (
            "SELECT a FROM t WHERE b COLLATE NOCASE > 'apple'",
            &["2", "4"],
        ),
        (
            "SELECT a FROM t WHERE b COLLATE NOCASE IS 'APPLE'",
            &["1", "5"],
        ),
        (
            "SELECT a FROM t ORDER BY b COLLATE NOCASE, a",
            &["3", "1", "5", "4", "2"],
        ),
        (
            "SELECT a FROM t ORDER BY b COLLATE NOCASE DESC, a",
            &["2", "4", "1", "5", "3"],
        ),
        (
            "SELECT a FROM t ORDER BY b COLLATE BINARY, a",
            &["3", "5", "1", "4", "2"],
        ),
        (
            "SELECT b AS x FROM t WHERE a < 3 ORDER BY x COLLATE NOCASE DESC",
            &["banana", "Apple"],
        ),
        (
            "SELECT b FROM t WHERE a < 3 ORDER BY 1 COLLATE NOCASE DESC",
            &["banana", "Apple"],
        ),
        (
            "SELECT DISTINCT b FROM t WHERE a < 3 ORDER BY b COLLATE NOCASE DESC",
            &["banana", "Apple"],
        ),
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
    each(&[
        (
            "'a ' = 'a' COLLATE RTRIM, 'A' = 'a' COLLATE NOCASE, 'é' = 'É' COLLATE NOCASE",
            "true|true|false",
        ),
        (
            "'a' COLLATE NOCASE < 'B', 'a' < 'B', 'a' COLLATE nocase = 'A'",
            "true|false|true",
        ),
        // The one on the left decides.
        ("'a' COLLATE BINARY = 'A' COLLATE NOCASE", "false"),
    ]);
    refused(
        &mut db,
        &[
            (
                "SELECT b COLLATE NOCASE FROM t",
                "COLLATE is for what =, <, IN, BETWEEN and IS compare and for ORDER BY",
            ),
            (
                "SELECT a FROM t WHERE upper(b COLLATE NOCASE) = 'A'",
                "COLLATE is for what",
            ),
            (
                "SELECT a FROM t WHERE 'A' IN ('a' COLLATE NOCASE)",
                "COLLATE is for what",
            ),
            (
                "SELECT b FROM t GROUP BY b COLLATE NOCASE",
                "COLLATE is for what",
            ),
            (
                "SELECT a FROM t WHERE b LIKE 'a' COLLATE NOCASE",
                "COLLATE is for what",
            ),
            (
                "SELECT a FROM t WHERE CASE b COLLATE NOCASE WHEN 'a' THEN true END",
                "COLLATE is for what",
            ),
            (
                "SELECT a FROM t WHERE a COLLATE NOCASE = 1",
                "COLLATE takes TEXT, and a is INTEGER",
            ),
            (
                "SELECT a FROM t WHERE b = 'a' COLLATE C",
                "Unknown collation C: use BINARY, NOCASE or RTRIM",
            ),
            (
                "SELECT a FROM t ORDER BY 'x' COLLATE NOCASE",
                "the same for every row",
            ),
            (
                "CREATE INDEX i ON t (b COLLATE NOCASE)",
                "COLLATE is for what",
            ),
            (
                "CREATE TABLE u (b TEXT, c TEXT AS (b COLLATE NOCASE) VIRTUAL)",
                "COLLATE is for what",
            ),
        ],
    );
}

#[test]
fn what_is_written_with_them_is_kept_and_read_back() {
    let dir = TempDir::new();
    let file = dir.db_file();
    let checks = "CHECK (code GLOB '[A-Z][A-Z]*' AND (n & 1) IS 0 AND name IS NOT 'x' \
                  AND name = trim(name) COLLATE NOCASE)";
    {
        let mut db = FerrousDB::open(&file).unwrap();
        run_all(
            &mut db,
            &[
                &format!("CREATE TABLE t (code TEXT, n INT, name TEXT, doc TEXT, {checks})"),
                "CREATE VIEW v AS SELECT code, n | 1 AS odd, ~n AS flipped, +n AS same, \
                 doc -> '$.a' AS a, doc ->> 'b' AS b, printf('%03d', n) AS padded, \
                 iif(n > 2, 'big', 'small') AS size, round(n / 3.0, 2) AS third, \
                 date('2024-01-01', '+' || CAST(n AS TEXT) || ' days') AS day, \
                 typeof(doc) AS kind FROM t \
                 WHERE name IS NOT NULL AND code NOT GLOB 'Z*' ORDER BY name COLLATE NOCASE",
                "INSERT INTO t VALUES ('AB', 2, 'bob', '{\"a\": [1], \"b\": \"x\"}'), \
                 ('CD', 4, 'Ann', '{\"a\": 2}')",
            ],
        );
    }
    let mut db = FerrousDB::open(&file).unwrap();
    assert_eq!(
        rows(&db, "SELECT * FROM v"),
        [
            "CD|5|-5|4|2|NULL|004|big|1.33|2024-01-05|text",
            "AB|3|-3|2|[1]|x|002|small|0.67|2024-01-03|text",
        ]
    );
    refused(
        &mut db,
        &[
            (
                "INSERT INTO t VALUES ('ab', 2, 'c', NULL)",
                "CHECK constraint failed",
            ),
            (
                "INSERT INTO t VALUES ('AB', 3, 'c', NULL)",
                "CHECK constraint failed",
            ),
            (
                "INSERT INTO t VALUES ('AB', 2, 'x', NULL)",
                "CHECK constraint failed",
            ),
            (
                "INSERT INTO t VALUES ('AB', 2, ' c', NULL)",
                "CHECK constraint failed",
            ),
        ],
    );
    run_all(&mut db, &["INSERT INTO t VALUES ('EF', 6, 'c', NULL)"]);
}

// ------------------------------------------------------------- with types

#[test]
fn values_have_the_types_they_are_given() {
    each_typed(&[
        // A REAL with an exponent, in QUOTE and in JSON.
        (
            "quote(1e100), quote(1e-5), quote(0.1), quote(-2.5), quote(2.0)",
            "'1e100'|'1e-5'|'0.1'|'-2.5'|'2.0'",
        ),
        (
            "json_array(1e100, 1e-5, 2.5, 3), json_object('a', 2.0)",
            r#"'[1e100,1e-5,2.5,3]'|'{"a":2.0}'"#,
        ),
        // A BOOLEAN is not a number, in JSON and QUOTE too.
        (
            "1 > 0, typeof(1 > 0), quote(1 = 0), json_array(1 = 1)",
            "true|'boolean'|'false'|'[true]'",
        ),
        // ->> is TEXT, as JSON_EXTRACT, and -> is the JSON of the value.
        (
            r#"'{"a": 2}' ->> '$.a', '{"a": 2}' -> '$.a', json_extract('{"a": 2.5}', '$.a')"#,
            "'2'|'2'|'2.5'",
        ),
        (
            r#"max('{"n": 9}' ->> '$.n', '{"n": 10}' ->> '$.n'), '{"a": [1, 2]}' ->> '$.a[1]' = '2'"#,
            "'9'|true",
        ),
        // Whole numbers become REAL among REALs.
        ("max(3, 2.5), min(2, 3.5), max(1, 5, 3)", "3.0|2.0|5"),
        (
            "ifnull(1, 2.5), coalesce(NULL, 1, 2.5), iif(1 > 0, 1, 2.5), iif(1 > 0, 1, 2)",
            "1.0|1.0|1.0|1",
        ),
        (
            "round(2.5), round(7), round(-0.4), sign(2.5), ceil(1), ceil(1.2), mod(7, 3)",
            "3.0|7.0|0.0|1|1|2.0|1.0",
        ),
        ("5.5 % 2, 7 % 3, -7 % 3", "1.5|1|-1"),
        (
            "char(65, NULL), unicode(char(0)), hex(printf('%s', 'a' || char(0)))",
            "NULL|0|'6100'",
        ),
    ]);
}

#[test]
fn printf_has_the_flags_of_sqlite() {
    each_typed(&[
        (
            "printf('%+x|% x|%-05x|%05X|%o', 255, 255, 255, 255, 8)",
            "'ff|ff|000ff|000FF|10'",
        ),
        (
            "printf('%-05d|%+d|% d|%05s', 42, 3, 7, 'ab')",
            "'00042|+3| 7|   ab'",
        ),
        // -0.0 is not below zero, and -0.4 is, before it is rounded.
        (
            "printf('%.1f|%.0f|%f', -0.0, -0.4, -0.04)",
            "'0.0|-0|-0.040000'",
        ),
        // 16 significant digits, then zeros.
        (
            "printf('%.20f|%.18f|%.3f', 0.1, 1.0 / 3, 123456789012345678.0)",
            "'0.10000000000000000000|0.333333333333333300|123456789012345700.000'",
        ),
        (
            "printf('%5%|%.3s|%d%%', 'abcdef', 50), printf('%')",
            "'    %|abc|50%'|'%'",
        ),
        // Widths and precisions of %s are in bytes.
        ("printf('%5s|%.2s', 'é', 'éa')", "'   é|é'"),
    ]);
}

#[test]
fn times_are_kept_to_the_millisecond_and_years_may_be_negative() {
    each_typed(&[
        (
            "time('10:20:30.9999'), strftime('%f', '2024-03-15 10:20:30.1235'), \
             strftime('%f', '2024-03-15 10:20:30.123756')",
            "'10:20:30'|'30.123'|'30.124'",
        ),
        (
            "julianday('2024-03-15 10:20:30.0004') = julianday('2024-03-15 10:20:30')",
            "true",
        ),
        (
            "unixepoch('2024-03-15 10:20:30.5', 'subsec'), unixepoch('2024-03-15 10:20:30.5')",
            "1710498030.5|1710498030",
        ),
        (
            "datetime('2024-03-15 10:20:30.5', 'subsec'), datetime('2024-03-15', 'subsec')",
            "'2024-03-15 10:20:30.500'|'2024-03-15 00:00:00.000'",
        ),
        (
            "date('0000-01-01', '-1 day'), date(date('0000-01-01', '-1 day')), \
             datetime('-0001-12-31 23:59:59', '+1 second')",
            "'-0001-12-31'|'-0001-12-31'|'0000-01-01 00:00:00'",
        ),
        (
            "julianday('-4713-11-24 12:00:00'), strftime('%Y', '-0044-03-15'), \
             julianday('2024-03-15')",
            "0.0|'-044'|2460384.5",
        ),
    ]);
    all_refused(&[
        (
            "SELECT date('-4713-11-24', '-1 day')",
            "before julian day 0",
        ),
        (
            "SELECT date('9999-12-31', '+1 day', '-1 day')",
            "after 9999-12-31",
        ),
    ]);
}

#[test]
fn what_schema_writes_of_is_isnull_and_notnull_reads_back() {
    const SCRIPT: &str = "\
        CREATE TABLE t (a INT, b TEXT, \
          CHECK (a IS NOT 1 AND b ISNULL OR b NOTNULL AND a IS 2), \
          CHECK (a IS NOT DISTINCT FROM 3 OR a IS DISTINCT FROM 4));\n\
        CREATE TABLE log (a INT);\n\
        CREATE VIEW v AS SELECT a IS NOT 2 AS x, a ISNULL AS y, b NOTNULL AS z FROM t \
          WHERE a IS NOT NULL;\n\
        CREATE TRIGGER g AFTER INSERT ON t BEGIN INSERT INTO log VALUES (NEW.a); \
          UPDATE log SET a = 0 WHERE a IS NOT NEW.a AND a NOTNULL; END;\n";
    let dir = TempDir::new();
    shell(&dir, &["-c", SCRIPT], "");
    let schema = shell(&dir, &["-c", ".schema"], "");
    // A CHECK and a view are written as their conditions write themselves,
    // and a trigger as it was written.
    for words in [
        "a IS NOT 1 AND b IS NULL OR b IS NOT NULL AND a IS 2",
        "a IS NOT DISTINCT FROM 3 OR a IS DISTINCT FROM 4",
        "(a IS NOT 2) AS x, (a IS NULL) AS y",
        "WHERE a IS NOT NEW.a AND a NOTNULL",
    ] {
        assert!(schema.contains(words), "{words}: {schema}");
    }
    let other = TempDir::new();
    shell(&other, &[], &schema);
    assert_eq!(shell(&other, &["-c", ".schema"], ""), schema);
    let insert = "INSERT INTO t VALUES (2, 'x'); SELECT * FROM log; SELECT * FROM v";
    assert_eq!(
        shell(&other, &["-c", insert], ""),
        shell(&dir, &["-c", insert], "")
    );
}
