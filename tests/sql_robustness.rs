//! Whatever text is given to the database, it answers or it fails: it never
//! panics, never overflows the stack, never changes anything on an error, and
//! never carries out something other than what was written.
//!
//! The random tests print the seed and the statement when they fail. Set
//! `FERROUS_TEST_SEED` and `FERROUS_TEST_ROUNDS` to search further.

mod common;

use std::{
    collections::HashSet,
    fs,
    io::{self, Write},
    panic::{catch_unwind, resume_unwind, AssertUnwindSafe},
    process::Stdio,
    thread,
};

use common::{child, listen, quote, rounds, run, run_all, say, seed, text, values, Rng, TempDir};
use ferrous_db::{
    command::SQLCommand, sql_parser::parse_sql, Constraint, DataType, FerrousDB, FerrousDBError,
    PageResult, Table,
};

/// Not a check by itself: the work of the child processes of this file.
#[test]
fn child_process() {
    match common::child_job().as_deref() {
        None => return,
        Some("closed stdout") => select_with_a_closed_stdout(),
        Some(job) => run_nested_shape(job),
    }
    say("done");
}

// ---------------------------------------------------------------------------
// Random statements
// ---------------------------------------------------------------------------

const TABLES: &[&str] = &[
    "t",
    "t",
    "t",
    "u",
    "u",
    "\"my t\"",
    "\"select\"",
    "T",
    "main.t",
    "r",
    "v1",
    "v2",
    "`t`",
    "missing",
    "tábua",
    "数",
    "\"\"",
    "\"t\"",
];

const COLUMNS: &[&str] = &[
    "a",
    "a",
    "a",
    "n",
    "n",
    "b",
    "b",
    "\"a b\"",
    "\"from\"",
    "r",
    "z",
    "rowid",
    "`a`",
    "A",
    "t.a",
    "missing",
    "ação",
    "\"\"",
    "\"a\"\"b\"",
    "\"a=b\"",
    "order",
    "select",
    "null",
    "true",
];

const TYPES: &[&str] = &[
    "INT",
    "INTEGER",
    "TEXT",
    "VARCHAR(40)",
    "BOOLEAN",
    "bool",
    "CHAR",
    "BLOB",
    "FLOAT",
    "REAL",
    "DATE",
    "INT UNSIGNED",
    "DECIMAL(10, 2)",
    "ARRAY<INT>",
    "INT[]",
    "\"INT\"",
    "ENUM('a', 'b')",
    "STRUCT<x INT>",
    "数",
];

const LITERALS: &[&str] = &[
    "1",
    "0",
    "-1",
    "42",
    "-0",
    "- -1",
    "+1",
    "007",
    "9223372036854775807",
    "-9223372036854775808",
    "9223372036854775808",
    "-9223372036854775809",
    "999999999999999999999999999999999999999999999999999999999999",
    "1.5",
    "1e999",
    "-1e-999",
    "1e3",
    "2.5",
    "-0.0",
    "9007199254740993.0",
    "x''",
    "x'00FF'",
    "X'0'",
    "0x10",
    ".5",
    "5L",
    "1_000",
    "true",
    "FALSE",
    "NULL",
    "'x'",
    "''",
    "'O''Brien'",
    "'a''''b'",
    "'\\'",
    "'\\'''",
    "'--'",
    "'/*'",
    "';'",
    "'1'",
    "'true'",
    "'ação 数 😀'",
    "'\u{202e}rtl'",
    "'e\u{301}'",
    "'\0'",
    "'a\nb'",
    "\"x\"",
    "\"a\"\"b\"",
    "\"\"",
    "`x`",
    "bare",
    "N'x'",
    "E'\\n'",
    "X'ff'",
    "B'01'",
    "U&'\\0041'",
    "$$x$$",
    "$1",
    "?",
    ":p",
    "@v",
    "CURRENT_DATE",
    "INTERVAL '1' DAY",
    "DATE '2024-01-01'",
    "(SELECT 1)",
    "f(1)",
    "CAST(1 AS INT)",
    "1 + 1",
    "'a' || 'b'",
    "(1)",
    "(1, 2)",
    "[1]",
    "CASE WHEN true THEN 1 END",
    "EXISTS (SELECT 1)",
    "x -> x",
    "{'a': 1}",
    "DEFAULT",
    "*",
];

const OPERATORS: &[&str] = &[
    "=",
    "=",
    "<>",
    "!=",
    "<",
    "<=",
    ">",
    ">=",
    "==",
    "<=>",
    "LIKE",
    "NOT LIKE",
    "ILIKE",
    "IS",
    "IS NOT",
    "IS DISTINCT FROM",
    "+",
    "-",
    "*",
    "/",
    "%",
    "||",
    "AND",
    "OR",
    "XOR",
    "IN",
    "~",
    "@>",
    "->",
    "::",
];

/// Pieces dropped into the middle of a statement.
const NOISE: &[&str] = &[
    "\0", "'", "''", "\"", "`", "(", ")", "((", "))", ",", ";", ";;", "--", "--\n", "/*", "*/",
    "\\", "\\'", "\u{feff}", "\u{202e}", "\u{a0}", "\u{2028}", "😀", "é", "ß", "İ", "数", "\n",
    "\t", "\r\n", "%", "$", "$$", "@", "#", ":", "::", "?", "!", "=", "<", ">", ".", "..", "*",
    "-", "+", "/", "|", "||", "&", "^", "~", "[", "]", "{", "}", "0", "1e", "0x", "'\0'",
];

const KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "AND",
    "OR",
    "NOT",
    "NULL",
    "IS",
    "IN",
    "LIKE",
    "BETWEEN",
    "INSERT",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "CREATE",
    "TABLE",
    "VIEW",
    "AS",
    "LIMIT",
    "OFFSET",
    "ORDER",
    "GROUP",
    "BY",
    "ASC",
    "DESC",
    "JOIN",
    "ON",
    "UNION",
    "ALL",
    "DISTINCT",
    "HAVING",
    "WITH",
    "USING",
    "RETURNING",
    "PRIMARY",
    "KEY",
    "UNIQUE",
    "CHECK",
    "DEFAULT",
    "REFERENCES",
    "DROP",
    "ALTER",
    "BEGIN",
    "COMMIT",
    "EXPLAIN",
    "CASE",
    "WHEN",
    "THEN",
    "END",
    "EXISTS",
    "CAST",
    "INTERVAL",
    "TRUE",
    "FALSE",
    "IF",
    "REPLACE",
    "TEMPORARY",
];

/// A literal, sometimes one made on the spot.
fn literal(rng: &mut Rng) -> String {
    match rng.below(12) {
        0 => "9".repeat(1 + rng.below(400)),
        1 => quote(&hostile_text(rng)),
        2 => format!("{}", rng.next() as i64),
        _ => rng.pick(LITERALS).to_string(),
    }
}

/// Short texts over the characters that quoting and comments care about.
fn hostile_text(rng: &mut Rng) -> String {
    const ALPHABET: &[&str] = &[
        "'", "\\", "\"", "-", "--", ";", "a", " ", "%", "é", "\0", "\n",
    ];
    (0..rng.below(7)).map(|_| rng.pick(ALPHABET)).collect()
}

/// A value that `column` of the table `t` takes.
fn value_of(rng: &mut Rng, column: &str) -> String {
    match column {
        "a" => format!("{}", rng.below(5) as i64 - 2),
        "b" => rng.pick(&["true", "false"]).to_string(),
        _ => quote(&hostile_text(rng)),
    }
}

/// A condition on the table `t`, usually one that makes sense.
fn condition(rng: &mut Rng, depth: usize) -> String {
    if depth == 0 && !rng.one_in(3) {
        let column = rng.pick(&["a", "n", "b"]);
        return match rng.below(5) {
            0 => format!("{} IS NULL", column),
            1 => "b".to_string(),
            2 => format!("{} <= {}", value_of(rng, column), column),
            _ => {
                let operator = rng.pick(&["=", "<>", "!=", "<", "<=", ">", ">="]);
                format!("{} {} {}", column, operator, value_of(rng, column))
            }
        };
    }
    let column = rng.pick(COLUMNS).to_string();
    if depth == 0 {
        return match rng.below(12) {
            0 => format!("{} IS NULL", column),
            1 => format!("{} IS NOT NULL", column),
            2 => column,
            3 => format!("{} BETWEEN {} AND {}", column, literal(rng), literal(rng)),
            4 => format!("{} IN ({}, {})", column, literal(rng), literal(rng)),
            5 => literal(rng),
            6 => format!("{} {} {}", literal(rng), rng.pick(OPERATORS), column),
            7 => format!("{} {} {}", column, rng.pick(OPERATORS), rng.pick(COLUMNS)),
            _ => format!("{} {} {}", column, rng.pick(OPERATORS), literal(rng)),
        };
    }
    let left = condition(rng, depth - 1);
    match rng.below(5) {
        0 => format!("NOT {}", left),
        1 => format!("({})", left),
        2 => format!("{} OR {}", left, condition(rng, depth - 1)),
        _ => format!("{} AND {}", left, condition(rng, depth - 1)),
    }
}

fn where_clause(rng: &mut Rng) -> String {
    if rng.one_in(4) {
        return String::new();
    }
    let depth = rng.below(4);
    format!(" WHERE {}", condition(rng, depth))
}

/// A statement that makes sense for the tables with the columns of `t`.
fn sensible_statement(rng: &mut Rng) -> String {
    let table = rng.pick(&["t", "t", "t1", "t2", "t3"]);
    let column = rng.pick(&["a", "n", "b"]);
    let value = value_of(rng, column);
    if rng.one_in(6) {
        let view = format!("v{}", rng.below(4));
        return match rng.below(16) {
            7 => format!(
                "INSERT INTO r (a, r, z) VALUES ({}, {}, {})",
                rng.pick(&["1", "NULL", "-3"]),
                rng.pick(&["2.5", "7", "NULL", "-1e-9", "1e300", "9007199254740993"]),
                rng.pick(&["x''", "x'00'", "NULL", "'x'"]),
            ),
            8 => format!(
                "UPDATE r SET r = {} WHERE a < r OR z > x'' OR rowid = {}",
                rng.pick(&["r", "1", "0.5", "NULL"]),
                rng.below(9)
            ),
            9 => format!(
                "SELECT SUM(r), AVG(a), MIN(z), COUNT(DISTINCT r) FROM r WHERE r <> {}",
                rng.pick(&["1", "2.5", "a", "-1e-9"])
            ),
            10 => format!(
                "ALTER TABLE {} {}",
                rng.pick(&["r", "t", "u"]),
                rng.pick(&[
                    "MODIFY r TEXT",
                    "MODIFY r REAL",
                    "MODIFY a REAL",
                    "MODIFY a INT",
                    "ADD COLUMN r REAL FIRST",
                    "ADD COLUMN g INT GENERATED ALWAYS AS (a * 2) STORED",
                    "ADD COLUMN g REAL AS (a + 1) STORED NOT NULL",
                    "MODIFY g INT",
                    "DROP COLUMN g",
                    "DROP COLUMN n",
                    "RENAME COLUMN b TO bb",
                    "RENAME TO v2",
                ])
            ),
            11 => format!("DROP VIEW {}", view),
            12 => format!(
                "CREATE VIEW {} AS {}",
                view,
                rng.pick(&[
                    "SELECT * FROM t",
                    "SELECT a, rowid FROM v1 WHERE a > 0",
                    "SELECT n, COUNT(*) AS c, AVG(a) AS m FROM t GROUP BY n HAVING COUNT(*) > 0",
                    "SELECT DISTINCT r, z FROM r ORDER BY r DESC LIMIT 2",
                    "SELECT * FROM v2",
                ])
            ),
            13 => format!("CREATE VIEW {} (x, y) AS SELECT a, n FROM {}", view, table),
            14 => format!("SELECT * FROM {}{}", view, where_clause(rng)),
            15 => format!("SELECT COUNT(*), MAX(a) FROM {}", view),
            0 => format!("DROP TABLE {}", table),
            1 => format!("CREATE INDEX i{} ON {} ({})", rng.below(4), table, column),
            2 => format!("DROP INDEX i{}", rng.below(4)),
            3 => format!(
                "INSERT INTO {} VALUES (3, 'x', true), (4, 'y', NULL)",
                table
            ),
            4 => format!(
                "UPDATE {} SET {} = NULL{}",
                table,
                column,
                where_clause(rng)
            ),
            _ => rng.pick(&["BEGIN", "COMMIT", "ROLLBACK"]).to_string(),
        };
    }
    match rng.below(8) {
        0 => format!(
            "CREATE TABLE t{} (a INT{}, n VARCHAR(40){}, b BOOL{})",
            rng.below(5),
            rng.pick(&[
                "",
                " PRIMARY KEY",
                " UNIQUE",
                " CHECK (a < 2)",
                " REFERENCES t1 (a)"
            ]),
            rng.pick(&["", "", " NOT NULL", " UNIQUE"]),
            rng.pick(&["", "", " NOT NULL", " CHECK (b OR a = 1)"]),
        ),
        1 => format!("INSERT INTO {} ({}) VALUES ({})", table, column, value),
        2 | 3 => {
            let values = ["a", "n", "b"].map(|column| value_of(rng, column));
            format!(
                "INSERT INTO {} (a, n, b) VALUES ({})",
                table,
                values.join(", ")
            )
        }
        4 => format!(
            "UPDATE {} SET {} = {}{}",
            table,
            column,
            value,
            where_clause(rng)
        ),
        5 => format!("DELETE FROM {}{}", table, where_clause(rng)),
        6 => {
            let aggregate = rng.pick(&["COUNT(*)", "COUNT(a)", "SUM(a)", "MIN(n)", "MAX(b)"]);
            format!(
                "SELECT {}, {} FROM {}{} GROUP BY {} HAVING COUNT(*) > {} ORDER BY {}",
                column,
                aggregate,
                table,
                where_clause(rng),
                column,
                rng.below(3),
                aggregate
            )
        }
        _ => format!(
            "SELECT {} FROM {}{} ORDER BY {} {} LIMIT {} OFFSET {}",
            rng.pick(&["*", "a, b", "n AS x, a", "DISTINCT b"]),
            table,
            where_clause(rng),
            rng.pick(&["a", "b", "1", "a, n DESC", "b NULLS LAST"]),
            rng.pick(&["", "", "DESC"]),
            rng.below(4),
            rng.below(3)
        ),
    }
}

/// A statement shaped like one of those the database knows, though its names
/// and values may make no sense.
fn statement(rng: &mut Rng) -> String {
    if rng.one_in(2) {
        return sensible_statement(rng);
    }
    let table = rng.pick(TABLES);
    match rng.below(12) {
        0 => {
            let columns: Vec<String> = (0..rng.below(4))
                .map(|_| {
                    let constraint = rng.pick(&[
                        "",
                        "",
                        "",
                        " NOT NULL",
                        " UNIQUE",
                        " PRIMARY KEY",
                        " DEFAULT 1",
                        " CHECK (a > 0)",
                        " REFERENCES t (a)",
                        " GENERATED ALWAYS AS (a) STORED",
                        " AS (n) STORED UNIQUE",
                    ]);
                    format!("{} {}{}", rng.pick(COLUMNS), rng.pick(TYPES), constraint)
                })
                .collect();
            format!("CREATE TABLE {} ({})", table, columns.join(", "))
        }
        1..=4 => {
            let count = 1 + rng.below(3);
            let columns: Vec<&str> = (0..count).map(|_| rng.pick(COLUMNS)).collect();
            let values: Vec<String> = (0..count).map(|_| literal(rng)).collect();
            format!(
                "INSERT INTO {} ({}) VALUES ({})",
                table,
                columns.join(", "),
                values.join(", ")
            )
        }
        5 | 6 => {
            let assignments: Vec<String> = (0..1 + rng.below(2))
                .map(|_| format!("{} = {}", rng.pick(COLUMNS), literal(rng)))
                .collect();
            let filter = where_clause(rng);
            format!("UPDATE {} SET {}{}", table, assignments.join(", "), filter)
        }
        7 => format!("DELETE FROM {}{}", table, where_clause(rng)),
        8 => format!(
            "CREATE VIEW v AS SELECT {} FROM {}",
            rng.pick(COLUMNS),
            table
        ),
        _ => {
            let mut sql = format!("SELECT * FROM {}{}", table, where_clause(rng));
            if rng.one_in(4) {
                sql += &format!(" GROUP BY {}", rng.pick(COLUMNS));
            }
            if rng.one_in(3) {
                sql += &format!(
                    " ORDER BY {}{}",
                    rng.pick(COLUMNS),
                    rng.pick(&["", " DESC"])
                );
            }
            if rng.one_in(3) {
                sql += &format!(" LIMIT {}", literal(rng));
            }
            if rng.one_in(3) {
                sql += &format!(" OFFSET {}", literal(rng));
            }
            sql
        }
    }
}

/// A byte offset of `sql` that is not in the middle of a character.
fn boundary(rng: &mut Rng, sql: &str) -> usize {
    let mut at = rng.below(sql.len() + 1);
    while !sql.is_char_boundary(at) {
        at -= 1;
    }
    at
}

fn damage(rng: &mut Rng, sql: &str) -> String {
    let at = boundary(rng, sql);
    let mut words: Vec<&str> = sql.split(' ').collect();
    match rng.below(9) {
        0 => sql[..at].to_string(),
        1 => sql[at..].to_string(),
        2 => format!("{}{}{}", &sql[..at], rng.pick(NOISE), &sql[at..]),
        3 => {
            let end = at + boundary(rng, &sql[at..]);
            format!("{}{}", &sql[..at], &sql[end..])
        }
        4 => {
            let (from, to) = (rng.below(words.len()), rng.below(words.len()));
            words.swap(from, to);
            words.join(" ")
        }
        5 => {
            let copied = rng.pick(&words);
            words.insert(rng.below(words.len() + 1), copied);
            words.join(" ")
        }
        6 => {
            let replaced = rng.below(words.len());
            words[replaced] = rng.pick(KEYWORDS);
            words.join(" ")
        }
        7 => {
            let other = statement(rng);
            let other_at = boundary(rng, &other);
            format!("{}{}", &sql[..at], &other[other_at..])
        }
        _ => format!("{}; {}", sql, statement(rng)),
    }
}

fn random_sql(rng: &mut Rng) -> String {
    let mut sql = statement(rng);
    while rng.one_in(2) {
        sql = damage(rng, &sql);
    }
    sql
}

/// Tables with a little of everything for statements to act on.
fn fill(db: &mut FerrousDB) {
    run_all(
        db,
        &[
            "CREATE TABLE t (a INT, n TEXT, b BOOLEAN)",
            "CREATE TABLE u (a INT)",
            "CREATE TABLE \"my t\" (\"a b\" INT, \"from\" TEXT)",
            "CREATE TABLE \"select\" (a INT)",
            "CREATE TABLE t1 (a INT PRIMARY KEY, n VARCHAR(40), b BOOL)",
            "CREATE TABLE t2 (a INT REFERENCES t1 (a), n TEXT UNIQUE, b BOOL CHECK (b OR a > 0))",
            "INSERT INTO t1 (a, n) VALUES (1, 'x')",
            "INSERT INTO t2 (a, n) VALUES (1, 'x')",
            "INSERT INTO t (a, n, b) VALUES (1, 'x', true)",
            "INSERT INTO t (a, n) VALUES (2, 'O''Brien')",
            "INSERT INTO t (b) VALUES (false)",
            "INSERT INTO u (a) VALUES (42)",
            "INSERT INTO \"my t\" (\"a b\") VALUES (1)",
            "CREATE TABLE r (a INT, r REAL, z BLOB)",
            "CREATE INDEX by_r ON r (r)",
            "INSERT INTO r VALUES (1, 2.5, x'00FF'), (2, 1, NULL), (NULL, NULL, x'')",
            "CREATE VIEW v1 AS SELECT a, n, b FROM t",
            "CREATE VIEW v2 (b, a) AS SELECT b, COUNT(*) FROM t GROUP BY b",
        ],
    );
}

/// Runs `sql` and checks what holds for every statement.
fn check(db: &mut FerrousDB, sql: &str, context: &str) -> Result<String, FerrousDBError> {
    let before = db.clone();
    let (queried, result) = catch_unwind(AssertUnwindSafe(|| {
        (
            db.query(sql).ok().map(|rows| rows.to_string()),
            db.execute_sql(sql),
        )
    }))
    .unwrap_or_else(|_| panic!("{}: panic on {:?}", context, sql));
    let reads_only = matches!(parse_sql(sql), Ok(SQLCommand::SelectFrom { .. }));
    if reads_only {
        assert_eq!(
            queried.as_ref(),
            result.as_ref().ok(),
            "{}: {:?}",
            context,
            sql
        );
    } else {
        assert_eq!(queried, None, "{}: {:?} was run as a query", context, sql);
    }
    if result.is_err() || reads_only {
        assert!(
            *db == before,
            "{}: {:?} gave {:?} and still changed the database",
            context,
            sql,
            result
        );
    }
    result
}

/// Runs `work` in a thread with plenty of stack, so that a statement nested
/// deeper than intended does not end the process: that is checked apart.
fn with_big_stack<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    thread::Builder::new()
        .stack_size(256 << 20)
        .spawn(work)
        .unwrap()
        .join()
        .unwrap_or_else(|panic| resume_unwind(panic))
}

#[test]
fn no_statement_panics_and_errors_change_nothing() {
    let seed = seed(0x5e9);
    let workers: Vec<_> = (0..4)
        .map(|worker| {
            thread::spawn(move || {
                with_big_stack(move || random_statements(seed + worker, rounds(4000)))
            })
        })
        .collect();
    let accepted: usize = workers
        .into_iter()
        .map(|worker| worker.join().unwrap_or_else(|panic| resume_unwind(panic)))
        .sum();
    // A generator that only makes nonsense would check nothing.
    assert!(accepted > 2000, "only {} statements ran", accepted);
}

/// Returns how many of the statements were accepted.
fn random_statements(seed: u64, count: usize) -> usize {
    let mut rng = Rng::new(seed);
    let mut db = FerrousDB::in_memory();
    fill(&mut db);
    let mut accepted = 0;
    for step in 0..count {
        let sql = random_sql(&mut rng);
        let context = format!("seed {} step {}", seed, step);
        accepted += check(&mut db, &sql, &context).is_ok() as usize;
        assert_eq!(broken_promise(&db), None, "{}: {:?}", context, sql);

        if step % 50 == 49 {
            let bytes = db.to_bytes().unwrap();
            let read = FerrousDB::from_bytes(&bytes).unwrap();
            assert!(
                read.tables == db.tables && read.indexes == db.indexes && read.views == db.views,
                "{}: the saved form differs",
                context
            );
            assert_eq!(read.to_bytes().unwrap(), bytes, "{}", context);
            let rows: usize = db.tables.values().map(|table| table.rows.len()).sum();
            if rows > 60 || db.tables.len() > 20 || !db.tables.contains_key("t") {
                db = FerrousDB::in_memory();
                fill(&mut db);
            }
        }
    }
    accepted
}

/// Something that holds for every database and does not for `db`.
fn broken_promise(db: &FerrousDB) -> Option<String> {
    for (name, table) in &db.tables {
        if *name != table.name {
            return Some(format!("{} is kept as {}", table.name, name));
        }
        let mut before = 0;
        for row in &table.rows {
            if row.id <= before || row.id >= table.next_id {
                return Some(format!("{} has a row with the id {}", name, row.id));
            }
            before = row.id;
            if row.values.len() != table.schema.len() {
                return Some(format!("{} has a row with {:?}", name, row.values));
            }
            for (column, value) in table.schema.iter().zip(&row.values) {
                if value
                    .as_ref()
                    .is_some_and(|it| it.get_type() != column.data_type)
                {
                    return Some(format!("{}.{} holds {:?}", name, column.name, value));
                }
            }
        }
        for column in &table.schema {
            for constraint in &column.constraints {
                if !is_satisfied(db, table, &column.name, constraint) {
                    return Some(format!("{:?} of {}.{}", constraint, name, column.name));
                }
            }
        }
    }
    for (name, view) in &db.views {
        if *name != view.name || db.tables.contains_key(name) {
            return Some(format!("{} is the view {}", name, view.name));
        }
        if let Err(err) = db.view_table(name) {
            return Some(format!("{} cannot be read: {}", view.to_sql(), err));
        }
    }
    for (name, index) in &db.indexes {
        let Some(table) = db.tables.get(index.table_name()) else {
            return Some(format!("index {} is on no table", name));
        };
        for (position, row) in table.rows.iter().enumerate() {
            let column = index.column_name().unwrap_or_default();
            if let Some(value) = table.value(row, column) {
                let found = index.find(value);
                if !found.is_some_and(|positions| positions.contains(&position)) {
                    return Some(format!("index {} has no row {}", name, position));
                }
            }
        }
        let mut rebuilt = index.clone();
        rebuilt.rebuild(table);
        if rebuilt != *index {
            return Some(format!("index {} is not that of its rows", name));
        }
    }
    None
}

fn is_satisfied(db: &FerrousDB, table: &Table, column: &str, constraint: &Constraint) -> bool {
    let values: Vec<_> = table
        .rows
        .iter()
        .map(|row| table.value(row, column))
        .collect();
    let present: Vec<_> = values.iter().flatten().collect();
    let all_present = present.len() == values.len();
    let all_distinct = present.iter().collect::<HashSet<_>>().len() == present.len();
    match constraint {
        Constraint::NotNull => all_present,
        Constraint::Unique => all_distinct,
        Constraint::PrimaryKey => all_present && all_distinct,
        Constraint::ForeignKey(to) => db.tables.get(&to.table).is_some_and(|referenced| {
            present.iter().all(|value| {
                let mut keys = referenced.rows.iter();
                keys.any(|row| referenced.value(row, &to.column) == Some(value))
            })
        }),
        Constraint::Default(_) | Constraint::DefaultExpression(_) => true,
        // What a query computes from each row is what the row has.
        Constraint::Generated(expression) | Constraint::Virtual(expression) => {
            let name = ferrous_db::sql_name(&table.name);
            let computed = db.query(&format!("SELECT {expression} FROM {name}"));
            let same = |(computed, kept): (&Option<DataType>, &Option<&DataType>)| {
                match (computed, kept) {
                    // A whole number is kept by a column of reals.
                    (Some(DataType::Integer(whole)), Some(DataType::Real(real))) => {
                        real.whole() == Some(*whole)
                    }
                    (computed, kept) => computed.as_ref() == *kept,
                }
            };
            computed.is_ok_and(|computed| {
                let computed = computed.rows.iter().map(|row| &row[0]);
                computed.len() == values.len() && computed.zip(&values).all(same)
            })
        }
        // Rows it is false for are those its opposite is true for.
        Constraint::Check(check) => {
            let opposite = format!("NOT ({})", check);
            matches!(
                db.get_page_where(&table.name, Some(&opposite), 1, 1, None, None),
                Ok(PageResult::Page(rows)) if rows.is_empty()
            )
        }
    }
}

#[test]
fn an_error_leaves_the_file_untouched() {
    with_big_stack(|| {
        let seed = seed(0xf11e);
        let mut rng = Rng::new(seed);
        let dir = TempDir::in_memory();
        let mut db = FerrousDB::open(dir.db_file()).unwrap();
        fill(&mut db);
        for step in 0..rounds(300) {
            let sql = random_sql(&mut rng);
            let before = fs::read(dir.db_file()).unwrap();
            let context = format!("seed {} step {}", seed, step);
            if check(&mut db, &sql, &context).is_err() {
                let after = fs::read(dir.db_file()).unwrap();
                assert!(after == before, "{}: {:?} changed the file", context, sql);
            }
        }
        // Should one of them have begun a transaction.
        let _ = db.execute_sql("COMMIT");
        // Nothing of the first one may be alive when the file is opened again.
        let expected = db.tables.clone();
        drop(db);
        assert!(FerrousDB::open(dir.db_file()).unwrap().tables == expected);
    });
}

/// `update`, `delete_from` and `get_page_where` take the text of a condition
/// straight from the caller, without the checks `execute_sql` does first.
#[test]
fn no_condition_text_panics_and_errors_change_nothing() {
    with_big_stack(|| {
        let seed = seed(0xc0de);
        let mut rng = Rng::new(seed);
        let mut full = FerrousDB::in_memory();
        fill(&mut full);
        let mut accepted = 0;
        for step in 0..rounds(4000) {
            let depth = rng.below(4);
            let mut text = condition(&mut rng, depth);
            while rng.one_in(2) {
                text = damage(&mut rng, &text);
            }
            let context = format!("seed {} step {}: {:?}", seed, step, text);
            let mut db = full.clone();

            let (found, updated) = catch_unwind(AssertUnwindSafe(|| {
                let found = match db.get_page_where("t", Some(&text), 1, 100, None, None) {
                    Ok(PageResult::Page(rows)) => Some(rows.len()),
                    Ok(_) => Some(usize::MAX),
                    Err(_) => None,
                };
                let set = values(&[("a", DataType::Integer(7))]);
                let updated = db.update("t", set, Some(text.clone())).ok();
                if updated.is_none() {
                    assert!(db.delete_from("t", Some(text.clone())).is_err());
                }
                (found, updated)
            }))
            .unwrap_or_else(|_| panic!("{}: panic", context));

            // All of them read a condition the same way.
            assert_eq!(updated, found, "{}", context);
            assert!(updated.is_some() || db == full, "{}: changed", context);
            accepted += updated.is_some() as usize;
        }
        assert!(accepted > 500, "only {} conditions were accepted", accepted);
    });
}

#[test]
fn pages_of_any_number_and_size_are_answered() {
    const EDGES: &[usize] = &[
        0,
        1,
        2,
        3,
        4,
        1000,
        usize::MAX / 2,
        usize::MAX - 1,
        usize::MAX,
    ];
    let mut db = FerrousDB::in_memory();
    fill(&mut db);
    db.execute_sql("CREATE TABLE empty (a INT)").unwrap();
    for &number in EDGES {
        for &size in EDGES {
            for (name, table) in &db.tables {
                let rows = match db.get_page(name, number, size, None, None) {
                    PageResult::Page(rows) => rows.len(),
                    PageResult::PageOutOfRange => 0,
                    PageResult::TableNotFound => panic!("{} was not found", name),
                };
                assert!(rows <= size);
                let _ = table.get_page(number, size);
                let _ = db.total_pages(name, size);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Deep nesting
// ---------------------------------------------------------------------------

/// SQL that grows with `n`, by nesting or by repetition.
struct Shape {
    name: &'static str,
    sql: fn(usize) -> String,
}

const fn shape(name: &'static str, sql: fn(usize) -> String) -> Shape {
    Shape { name, sql }
}

/// `open` and `close` repeated `n` times around `middle`.
fn nest(before: &str, open: &str, middle: &str, close: &str, n: usize) -> String {
    format!("{}{}{}{}", before, open.repeat(n), middle, close.repeat(n))
}

const DELETE: &str = "DELETE FROM t WHERE ";
const SELECT: &str = "SELECT * FROM t WHERE ";
const VALUE: &str = "INSERT INTO t (a) VALUES (";
const COLUMN: &str = "CREATE TABLE d (a ";

/// Shapes that are answered at any size.
const SAFE_SHAPES: &[Shape] = &[
    shape("parentheses in DELETE", |n| {
        nest(DELETE, "(", "a = 1", ")", n)
    }),
    shape("parentheses in SELECT", |n| {
        nest(SELECT, "(", "a = 1", ")", n)
    }),
    shape("parentheses in UPDATE", |n| {
        nest("UPDATE t SET a = 1 WHERE ", "(", "a = 1", ")", n)
    }),
    shape("unclosed parentheses", |n| {
        nest(DELETE, "(", "a = 1", "", n)
    }),
    shape("parentheses around a value", |n| {
        nest(VALUE, "(", "1)", ")", n)
    }),
    shape("NOT", |n| nest(DELETE, "NOT ", "b", "", n)),
    shape("NOT and parentheses", |n| {
        nest(DELETE, "NOT (", "b", ")", n)
    }),
    shape("minus", |n| nest(VALUE, "- ", "1)", "", n)),
    shape("CASE", |n| {
        nest(DELETE, "CASE WHEN 1 THEN ", "1", " END", n)
    }),
    shape("array literals", |n| nest(VALUE, "[", "1", "]", n) + ")"),
    shape("tuples", |n| nest(VALUE, "(", "1, 2)", ")", n)),
    shape("dictionaries", |n| nest(VALUE, "{'a': ", "1", "}", n) + ")"),
    shape("parenthesized query", |n| nest("", "(", "SELECT 1", ")", n)),
    shape("parenthesized VALUES", |n| {
        nest("INSERT INTO t (a) ", "(", "VALUES (1)", ")", n)
    }),
    shape("WITH", |n| nest("", "WITH x AS (", "SELECT 1", ") ", n)),
    shape("PREPARE", |n| nest("", "PREPARE p AS ", "SELECT 1", "", n)),
    shape("EXPLAIN", |n| nest("", "EXPLAIN ", "SELECT 1", "", n)),
    shape("GROUP BY", |n| {
        nest("SELECT * FROM t GROUP BY ", "(", "a", ")", n)
    }),
    shape("semicolons", |n| ";".repeat(n)),
    shape("comments", |n| nest("", "/*", "SELECT 1", "*/", n)),
    shape("names with many parts", |n| {
        nest("SELECT * FROM a", ".a", "", "", n)
    }),
    shape("joins", |n| {
        nest("SELECT * FROM t", " JOIN t ON a = 1", "", "", n)
    }),
    shape("quotes", |n| {
        nest("SELECT * FROM t WHERE n = '", "''", "'", "", n)
    }),
    shape("many columns", |n| {
        let columns: Vec<String> = (0..n).map(|column| format!("c{} INT", column)).collect();
        format!("CREATE TABLE d ({})", columns.join(", "))
    }),
    shape("many items", |n| nest("SELECT a", ", a", " FROM t", "", n)),
    shape("many sort keys", |n| {
        nest("SELECT * FROM t ORDER BY a", ", a", "", "", n)
    }),
    shape("many group keys", |n| {
        nest("SELECT COUNT(*) FROM t GROUP BY a", ", a", "", "", n)
    }),
    shape("many values", |n| nest(VALUE, "1, ", "1)", "", n)),
    shape("parentheses in CHECK", |n| {
        nest("CREATE TABLE d (a INT CHECK (", "(", "a = 1))", ")", n)
    }),
    shape("parentheses in HAVING", |n| {
        let group = "SELECT COUNT(*) FROM t GROUP BY a HAVING ";
        nest(group, "(", "COUNT(*) > 0", ")", n)
    }),
    shape("a long name", |n| {
        format!("CREATE TABLE {} (a INT)", "x".repeat(n))
    }),
    shape("a long number", |n| format!("{}{})", VALUE, "9".repeat(n))),
];

/// Long chains. The parser reads them in a loop but builds one level of tree
/// per operator, and whatever walks that tree recurses, even to free it.
const CHAINS: &[Shape] = &[
    shape("OR", |n| nest(DELETE, "a = 1 OR ", "a = 1", "", n)),
    shape("AND", |n| nest(DELETE, "a = 1 AND ", "a = 1", "", n)),
    shape("AND and OR", |n| {
        nest(DELETE, "a = 1 AND b OR ", "a = 1", "", n)
    }),
    shape("OR in SELECT", |n| {
        nest(SELECT, "a = 1 OR ", "a = 1", "", n)
    }),
    shape("comparisons", |n| nest(DELETE, "a = ", "a", "", n)),
    shape("additions", |n| nest(VALUE, "1 + ", "1)", "", n)),
    shape("IS NULL", |n| nest(DELETE, "", "a", " IS NULL", n)),
    shape("LIKE", |n| nest(DELETE, "", "a", " LIKE 'x'", n)),
    shape("BETWEEN", |n| nest(DELETE, "", "a", " BETWEEN 1 AND 2", n)),
    shape("AT TIME ZONE", |n| {
        nest(DELETE, "", "a", " AT TIME ZONE 'x'", n)
    }),
    shape("casts", |n| nest(VALUE, "", "1", "::int", n) + ")"),
    shape("subscripts", |n| nest(VALUE, "", "a", "[1]", n) + ")"),
    shape("array types", |n| nest(COLUMN, "", "INT", "[]", n) + ")"),
    shape("OR in CHECK", |n| {
        nest(
            "CREATE TABLE d (a INT, b BOOL, CHECK (",
            "a = 1 OR ",
            "b))",
            "",
            n,
        )
    }),
    shape("OR in HAVING", |n| {
        let group = "SELECT a FROM t GROUP BY a HAVING ";
        nest(group, "COUNT(*) = 1 OR ", "a = 1", "", n)
    }),
    shape("UNION", |n| {
        nest("SELECT 1", " UNION SELECT 1", "", "", n * 10)
    }),
];

/// Nesting the parser itself follows without counting, or counts with a limit
/// that lets it use more stack than a thread has.
const UNCOUNTED: &[Shape] = &[
    shape("parentheses in FROM", |n| {
        nest("SELECT * FROM ", "(", "t", ")", n)
    }),
    shape("subqueries in FROM", |n| {
        nest("SELECT * FROM ", "(SELECT * FROM ", "t", ") AS x", n)
    }),
    shape("joins in parentheses", |n| {
        nest("SELECT * FROM ", "(", "t", " JOIN t ON true)", n)
    }),
    shape("EXISTS", |n| {
        nest(DELETE, "EXISTS (SELECT * FROM t WHERE ", "1", ")", n)
    }),
    shape("IN", |n| nest(DELETE, "a IN (", "1", ")", n)),
    shape("function calls", |n| nest(DELETE, "f(", "1", ")", n)),
    shape("lambdas", |n| nest(VALUE, "x -> ", "1)", "", n)),
    shape("intervals", |n| nest(DELETE, "INTERVAL ", "1", "", n)),
    shape("ARRAY types", |n| {
        nest(COLUMN, "ARRAY<", "INT", ">", n) + ")"
    }),
    shape("STRUCT types", |n| {
        nest(COLUMN, "STRUCT<x ", "INT", ">", n) + ")"
    }),
    shape("MAP types", |n| {
        nest(COLUMN, "MAP(INT, ", "INT", ")", n) + ")"
    }),
    shape("Nullable types", |n| {
        nest(COLUMN, "Nullable(", "INT", ")", n) + ")"
    }),
    shape("Tuple types", |n| {
        nest(COLUMN, "Tuple(", "INT", ")", n) + ")"
    }),
];

/// Sizes tried: around the parser's own limit of 50, and far beyond it.
const SIZES: &[usize] = &[10, 40, 49, 55, 200, 5000];

/// Runs one shape at every size on a stack of 2 MiB, which is what Rust gives
/// a thread.
fn run_nested_shape(name: &str) {
    let shape = [SAFE_SHAPES, CHAINS, UNCOUNTED]
        .into_iter()
        .flatten()
        .find(|shape| shape.name == name)
        .unwrap_or_else(|| panic!("there is no shape {:?}", name));
    for &size in SIZES {
        say(&format!("size {}", size));
        let sql = (shape.sql)(size);
        thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || {
                let mut db = FerrousDB::in_memory();
                run_all(
                    &mut db,
                    &[
                        "CREATE TABLE t (a INT, b BOOLEAN, n TEXT)",
                        "INSERT INTO t (a, b) VALUES (1, true)",
                    ],
                );
                let _ = check(&mut db, &sql, "nested");
            })
            .unwrap()
            .join()
            .unwrap();
    }
}

/// Runs each shape in a process of its own, four at a time.
fn assert_survived(shapes: &'static [Shape]) {
    let workers: Vec<_> = shapes
        .chunks(shapes.len().div_ceil(4))
        .map(|shapes| {
            thread::spawn(move || {
                shapes
                    .iter()
                    .filter_map(|shape| {
                        let outcome = run(child("child_process", shape.name, None));
                        (!outcome.finished())
                            .then(|| format!("{}: {}", shape.name, outcome.describe()))
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let crashes: Vec<String> = workers
        .into_iter()
        .flat_map(|worker| worker.join().unwrap())
        .collect();
    assert!(crashes.is_empty(), "\n{}", crashes.join("\n"));
}

#[test]
fn deep_nesting_is_answered() {
    assert_survived(SAFE_SHAPES);
}

#[test]
fn long_chains_are_answered() {
    assert_survived(CHAINS);
}

#[test]
fn nesting_the_parser_does_not_count_is_answered() {
    assert_survived(UNCOUNTED);
}

#[test]
fn a_condition_of_reasonable_size_works() {
    let nested = nest("", "(", "a = 1", ")", 40);
    let chain: Vec<String> = (0..1000).map(|n| format!("a = {}", n)).collect();
    for (condition, expected) in [(nested, 1), (chain.join(" OR "), 2)] {
        let mut db = FerrousDB::in_memory();
        fill(&mut db);
        let sql = format!("UPDATE t SET n = 'found' WHERE {}", condition);
        db.execute_sql(&sql).unwrap();
        let found = db.tables["t"]
            .rows
            .iter()
            .filter(|row| db.tables["t"].value(row, "n") == Some(&text("found")))
            .count();
        assert_eq!(found, expected, "{}", condition);
    }
}

// ---------------------------------------------------------------------------
// Values and names mean what was written
// ---------------------------------------------------------------------------

/// Texts made of the characters that quoting, escaping and comments use.
fn hostile_texts() -> Vec<String> {
    let mut texts: Vec<String> = [
        "",
        " ",
        " x ",
        "'",
        "''",
        "'''",
        "O'Brien",
        "a''b",
        "a'b",
        "a'",
        "'a",
        "\\",
        "\\\\",
        "\\'",
        "a\\'b",
        "\\' OR 1=1 --",
        "' OR '1'='1",
        "x' --",
        "\"",
        "\"\"",
        "a\"b",
        "--",
        "/* */",
        ";",
        "; DELETE FROM t",
        "%",
        "_",
        "1",
        "true",
        "NULL",
        "null",
        "ação",
        "数",
        "😀",
        "\u{202e}rtl",
        "e\u{301}",
        "é",
        "\0",
        "a\0b",
        "\n",
        "\r\n",
        "\t",
        "$1",
        "?",
        ":p",
        "`",
        "[a]",
        "${x}",
        "\u{feff}",
    ]
    .map(str::to_string)
    .to_vec();
    let mut rng = Rng::new(seed(0x7ec5));
    texts.extend((0..rounds(150)).map(|_| hostile_text(&mut rng)));
    texts.sort();
    texts.dedup();
    texts
}

/// A table `t` with one row per text, in order.
fn table_of_texts(texts: &[String]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    db.execute_sql("CREATE TABLE t (n TEXT, a INT)").unwrap();
    for text in texts {
        let sql = format!("INSERT INTO t (n, a) VALUES ({}, 0)", quote(text));
        db.execute_sql(&sql)
            .unwrap_or_else(|err| panic!("{:?}: {}", sql, err));
    }
    db
}

fn texts_of(db: &FerrousDB) -> Vec<String> {
    db.tables["t"]
        .rows
        .iter()
        .map(|row| db.tables["t"].value(row, "n").unwrap().get_value())
        .collect()
}

#[test]
fn any_text_can_be_inserted_and_assigned() {
    let texts = hostile_texts();
    assert_eq!(texts_of(&table_of_texts(&texts)), texts);

    let mut db = table_of_texts(&["old".to_string()]);
    for value in &texts {
        db.execute_sql(&format!("UPDATE t SET n = {}", quote(value)))
            .unwrap();
        assert_eq!(texts_of(&db), [value.as_str()]);
    }
}

/// Texts that once changed the condition they were in.
#[test]
fn a_quote_in_a_condition_does_not_end_the_text() {
    let texts = ["a'b", "a''b", "x"].map(str::to_string);
    for (condition, left) in [
        ("n = 'a''''b'", &["a'b", "x"][..]),
        ("n = 'a''b'", &["a''b", "x"]),
        // The text is \' OR 1=1 --, which no row has.
        ("n = '\\'' OR 1=1 --'", &["a'b", "a''b", "x"]),
    ] {
        let mut db = table_of_texts(&texts);
        let result = db.execute_sql(&format!("DELETE FROM t WHERE {}", condition));
        assert_eq!(texts_of(&db), left, "{} gave {:?}", condition, result);
    }
}

#[test]
fn a_text_in_a_condition_selects_the_rows_with_that_text() {
    let texts = hostile_texts();
    let full = table_of_texts(&texts);
    let mut wrong = Vec::new();
    for (position, value) in texts.iter().enumerate() {
        let mut rest = texts.clone();
        rest.remove(position);
        let condition = format!("n = {}", quote(value));

        let mut db = full.clone();
        let result = db.execute_sql(&format!("DELETE FROM t WHERE {}", condition));
        if texts_of(&db) != rest {
            wrong.push(format!("{:?} gave {:?}", condition, result));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of {} texts:\n{}",
        wrong.len(),
        texts.len(),
        wrong.join("\n")
    );
}

/// The same through the API, which takes the text of the condition.
#[test]
fn a_text_in_an_api_condition_selects_the_rows_with_that_text() {
    let texts = hostile_texts();
    let db = table_of_texts(&texts);
    for value in &texts {
        let condition = format!("n = {}", quote(value));
        match db.get_page_where("t", Some(&condition), 1, 10, None, None) {
            Ok(PageResult::Page(rows)) => {
                assert_eq!(rows.len(), 1, "{:?}", condition);
                assert_eq!(db.tables["t"].value(rows[0], "n"), Some(&text(value)));
            }
            Ok(_) => panic!("{:?}: no page", condition),
            Err(err) => panic!("{:?}: {}", condition, err),
        }
    }
}

#[test]
fn integers_keep_their_whole_range() {
    let edges = [
        i64::MIN,
        i64::MIN + 1,
        i64::from(i32::MIN) - 1,
        -1,
        0,
        1,
        i64::from(i32::MAX) + 1,
        i64::MAX - 1,
        i64::MAX,
    ];
    let mut db = FerrousDB::in_memory();
    db.execute_sql("CREATE TABLE t (a INT)").unwrap();
    for value in edges {
        db.execute_sql(&format!("INSERT INTO t (a) VALUES ({})", value))
            .unwrap();
    }
    assert_eq!(common::integers(&db, "t", "a"), edges);
    for (position, value) in edges.iter().enumerate() {
        let mut copy = db.clone();
        copy.execute_sql(&format!("DELETE FROM t WHERE a < {}", value))
            .unwrap();
        assert_eq!(common::integers(&copy, "t", "a"), edges[position..]);
    }
    let before = db.clone();
    for out_of_range in ["9223372036854775808", "-9223372036854775809"] {
        for sql in [
            format!("INSERT INTO t (a) VALUES ({})", out_of_range),
            format!("UPDATE t SET a = {}", out_of_range),
            format!("DELETE FROM t WHERE a < {}", out_of_range),
        ] {
            assert!(db.execute_sql(&sql).is_err(), "{}", sql);
        }
    }
    assert!(db == before);
}

#[test]
fn unsupported_conditions_are_errors_in_every_statement() {
    let mut db = FerrousDB::in_memory();
    fill(&mut db);
    for condition in [
        "n LIKE 1",
        "a LIKE 'x%'",
        "n ILIKE a",
        "n LIKE 'x%' ESCAPE 'ab'",
        "a IN (1, 'x')",
        "a IN ()",
        "a IN (SELECT a FROM u)",
        "a BETWEEN 1 AND 'x'",
        "a + n = 2",
        "a = 1 + 'x'",
        "n * 2 > 1",
        "-n = 1",
        "a % b = 0",
        "a || 'x' = 'xx'",
        "a ^ 2 = 1",
        "n & 1 = 1",
        "a -> 1 = 1",
        "lower(a) = 'x'",
        "nothing(n) = 'x'",
        "CAST(b AS INTEGER) = 1",
        "CAST(n AS DATE) = 1",
        "a::TEXT = '1'",
        "CASE WHEN b THEN 1 ELSE 2 END",
        "CASE WHEN b THEN true ELSE 2 END",
        "CASE WHEN a THEN true END",
        "CASE n WHEN 1 THEN true WHEN b THEN false END",
        "CASE n WHEN a THEN true END",
        "EXISTS (SELECT * FROM u)",
        "a = (SELECT 1)",
        "a = ANY (SELECT 1)",
        "a = 1e999",
        "a = 1 = 1",
        "a < 1 < 2",
        "a = ?",
        "n = E'x'",
        "n ~ 'x'",
        "(a, n) = (1, 'x')",
        "a = 1 XOR b",
        "a IS DISTINCT FROM 'x'",
        "n GLOB 1",
        "a COLLATE NOCASE = 1",
        "b IS TRUE",
        "a IS NULL = true",
        "a = 1 AND n SIMILAR TO 'x%'",
        "a = 1 OR n SIMILAR TO 'x%'",
        "NOT n SIMILAR TO 'x%'",
        "(n SIMILAR TO 'x%')",
        "missing = 1",
        "a = missing",
        "missing IS NULL",
        "missing",
        "a = 1 AND missing = 1",
        "a = 'x'",
        "a = true",
        "b = 1",
        "a",
        "n",
        "1",
        "'x'",
        "",
        "a =",
        "a = 1 AND",
        "a = 1 n = 'x'",
    ] {
        for sql in [
            format!("SELECT * FROM t WHERE {}", condition),
            format!("UPDATE t SET a = 9 WHERE {}", condition),
            format!("DELETE FROM t WHERE {}", condition),
        ] {
            assert!(check(&mut db, &sql, "").is_err(), "{}", sql);
        }
    }
}

/// `"n"` is the column `n`, as it is in CREATE TABLE and in the column list
/// of an INSERT. Refusing it is also fine; reading it as the text `n` makes
/// `"n" <> 'Bob'` true for every row.
#[test]
fn a_quoted_column_in_a_condition_is_not_text() {
    for (condition, left) in [
        ("\"n\" <> 'Bob'", &["Bob"][..]),
        ("\"n\" = 'Bob'", &["Al"]),
        ("\"a\" < '2'", &["Al"]),
        ("\"a\" = 1", &["Al"]),
    ] {
        let mut db = FerrousDB::in_memory();
        run_all(
            &mut db,
            &[
                "CREATE TABLE t (n TEXT, a INT)",
                "INSERT INTO t (\"n\", \"a\") VALUES ('Bob', 1)",
                "INSERT INTO t (\"n\", \"a\") VALUES ('Al', 2)",
            ],
        );
        match db.execute_sql(&format!("DELETE FROM t WHERE {}", condition)) {
            Ok(_) => assert_eq!(texts_of(&db), left, "{}", condition),
            Err(_) => assert_eq!(texts_of(&db), ["Bob", "Al"], "{}", condition),
        }
    }
}

#[test]
fn quoted_names_work_in_every_statement() {
    let mut wrong = Vec::new();
    for name in [
        "plain", "a b", "select", "a=b", "ação", "a'b", "a.b", "Ab", "a\"\"b",
    ] {
        let mut db = FerrousDB::in_memory();
        for sql in [
            format!("CREATE TABLE \"{0}\" (\"{0}\" INT)", name),
            format!("INSERT INTO \"{0}\" (\"{0}\") VALUES (1)", name),
            format!("UPDATE \"{0}\" SET \"{0}\" = 2", name),
            format!("UPDATE \"{0}\" SET \"{0}\" = 3 WHERE \"{0}\" = 2", name),
            format!("DELETE FROM \"{0}\" WHERE \"{0}\" = 3", name),
        ] {
            if let Err(err) = db.execute_sql(&sql) {
                wrong.push(format!("{}: {}", sql, err));
            }
        }
        if db.tables.values().any(|table| !table.rows.is_empty()) {
            wrong.push(format!("the row of {:?} was not deleted", name));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[test]
fn quotes_are_not_part_of_the_name_of_a_table() {
    let mut db = FerrousDB::in_memory();
    run_all(
        &mut db,
        &[
            "CREATE TABLE \"t\" (a INT)",
            "INSERT INTO t (a) VALUES (1)",
            "INSERT INTO \"t\" (a) VALUES (2)",
        ],
    );
    assert_eq!(common::integers(&db, "t", "a"), [1, 2]);
    assert!(db.execute_sql("CREATE TABLE t (a INT)").is_err());
}

// ---------------------------------------------------------------------------
// What is not supported is an error
// ---------------------------------------------------------------------------

/// Checks that none of `statements` is carried out as if the part the
/// database does not know were not there. A statement that becomes supported
/// leaves its list.
fn assert_refused(statements: &[&str]) {
    let mut accepted = Vec::new();
    for sql in statements {
        let mut db = FerrousDB::in_memory();
        run_all(
            &mut db,
            &[
                "CREATE TABLE t (a INT, b INT)",
                "CREATE TABLE u (a INT)",
                "INSERT INTO t (a, b) VALUES (1, 1)",
                "INSERT INTO t (a, b) VALUES (2, 1)",
                "INSERT INTO u (a) VALUES (1)",
            ],
        );
        if let Ok(answer) = check(&mut db, sql, "") {
            accepted.push(format!("{} -> {}", sql, answer));
        }
    }
    assert!(
        accepted.is_empty(),
        "{} of {} were accepted:\n{}",
        accepted.len(),
        statements.len(),
        accepted.join("\n")
    );
}

#[test]
fn a_delete_with_an_unknown_clause_is_refused() {
    assert_refused(&[
        "DELETE FROM t LIMIT 1",
        "DELETE FROM t ORDER BY a LIMIT 1",
        "DELETE FROM t WHERE b = 1 LIMIT 1",
        "DELETE FROM t USING u",
        "DELETE FROM t JOIN u ON t.a = u.a",
        "DELETE FROM t RETURNING *",
        "DELETE FROM t, u",
    ]);
}

#[test]
fn an_update_with_an_unknown_clause_is_refused() {
    assert_refused(&[
        "UPDATE t SET a = 5 FROM u",
        "UPDATE t SET a = 5 RETURNING a",
        "UPDATE t JOIN u ON t.a = u.a SET a = 5",
        "UPDATE t SET a = 5 LIMIT 1",
    ]);
}

#[test]
fn an_insert_with_an_unknown_clause_is_refused() {
    assert_refused(&[
        "INSERT INTO t (a) VALUES (1) ON CONFLICT DO NOTHING",
        "INSERT INTO t (a) VALUES (1) ON CONFLICT (a) DO UPDATE SET a = 2",
        "INSERT INTO t (a) VALUES (1) ON DUPLICATE KEY UPDATE a = 2",
        "INSERT INTO t (a) VALUES (1) RETURNING a",
        "REPLACE INTO t (a) VALUES (1)",
        "INSERT OVERWRITE t (a) VALUES (1)",
        "INSERT IGNORE INTO t (a) VALUES (1)",
        "INSERT INTO t (a) VALUES (1) LIMIT 0",
        "INSERT INTO t (a) VALUES (1) ORDER BY 1",
        "INSERT INTO t (a) WITH x AS (SELECT 1) VALUES (1)",
        "INSERT INTO t (a) SELECT a FROM u UNION SELECT a FROM u",
    ]);
}

#[test]
fn a_select_with_an_unknown_clause_is_refused() {
    assert_refused(&[
        "SELECT missing FROM t",
        "SELECT a ^ 1 FROM t",
        "SELECT a + 'x' FROM t",
        "SELECT a + missing FROM t",
        "SELECT lower(a) FROM t",
        "SELECT soundex(a) FROM t",
        "SELECT (SELECT 1) FROM t",
        "SELECT a, a + COUNT(*) FROM t",
        "SELECT SUM(COUNT(*)) FROM t",
        "SELECT a + 1 FROM t GROUP BY a * 2",
        "SELECT a",
        "SELECT *",
        "SELECT COUNT(a)",
        "SELECT MEDIAN(a) FROM t",
        "SELECT COUNT(*) OVER () FROM t",
        "SELECT COUNT(*) FILTER (WHERE a = 1) FROM t",
        "SELECT a, COUNT(*) FROM t",
        "SELECT a FROM t GROUP BY b",
        "SELECT DISTINCT ON (a) * FROM t",
        "SELECT * EXCLUDE (a) FROM t",
        "SELECT TOP 1 * FROM t",
        "SELECT * INTO v FROM t",
        "SELECT * FROM t, u",
        "SELECT * FROM t RIGHT JOIN u ON t.a = u.a",
        "SELECT * FROM t(1)",
        "SELECT * FROM t PREWHERE a = 2",
        "SELECT * FROM t GROUP BY a + 1",
        "SELECT a FROM t GROUP BY 'a'",
        "SELECT a FROM t GROUP BY SUM(a)",
        "SELECT * FROM t GROUP BY ALL",
        "SELECT * FROM t GROUP BY missing",
        "SELECT * FROM t QUALIFY a = 1",
        "SELECT * FROM t ORDER BY a + 'x'",
        "SELECT * FROM t ORDER BY 'a'",
        "SELECT DISTINCT a FROM t ORDER BY b",
        "SELECT * FROM t ORDER BY missing",
        "SELECT * FROM t CLUSTER BY a",
        "SELECT * FROM t FETCH FIRST 1 ROWS ONLY",
        "SELECT * FROM t FOR UPDATE",
        "WITH x AS (SELECT 1) SELECT * FROM t",
        "SELECT * FROM t UNION SELECT * FROM t",
    ]);
}

#[test]
fn a_limit_that_cannot_be_read_is_refused() {
    assert_refused(&[
        "SELECT * FROM t LIMIT 1 + 1",
        "SELECT * FROM t LIMIT 'x'",
        "SELECT * FROM t LIMIT -1",
        "SELECT * FROM t LIMIT 1.5",
        "SELECT * FROM t LIMIT 99999999999999999999999",
        "SELECT * FROM t LIMIT 1 BY a",
        "SELECT * FROM t LIMIT 1 OFFSET 1 + 1",
        "SELECT * FROM t LIMIT 1 OFFSET -1",
        "SELECT * FROM t OFFSET 99999999999999999999999",
    ]);
}

#[test]
fn a_create_table_that_cannot_be_honoured_is_refused() {
    assert_refused(&[
        "CREATE TABLE d",
        "CREATE TABLE d ()",
        "CREATE TABLE d (a INT, a TEXT)",
        "CREATE TABLE d AS SELECT * FROM t",
        "CREATE TABLE d (a INT) AS SELECT a FROM t",
        "CREATE TABLE d LIKE t",
        "CREATE TEMPORARY TABLE d (a INT)",
        "CREATE EXTERNAL TABLE d (a INT) STORED AS PARQUET LOCATION 'x'",
        "CREATE OR REPLACE TABLE t (a INT)",
        "CREATE TABLE d (a INT DEFAULT 'x')",
        "CREATE TABLE d (a INT DEFAULT b)",
        "CREATE TABLE d (a INT DEFAULT 1 DEFAULT 2)",
        "CREATE TABLE d (a INT COLLATE x)",
        "CREATE TABLE d (a INT REFERENCES missing (a))",
        "CREATE TABLE d (a INT CHECK (missing > 0))",
        "CREATE TABLE d (a INT CHECK (a LIKE 'x'))",
        "CREATE TABLE d (a INT) WITHOUT ROWID",
        "CREATE TABLE d (a INT) PARTITION BY (a)",
    ]);
}

#[test]
fn an_empty_name_is_refused() {
    assert_refused(&["CREATE TABLE \"\" (a INT)", "CREATE TABLE d (\"\" INT)"]);
}

/// Whether it is honoured or refused, a table that exists stays as it is.
#[test]
fn create_table_if_not_exists_leaves_a_table_that_exists_alone() {
    let mut db = FerrousDB::in_memory();
    fill(&mut db);
    let before = db.clone();
    let _ = db.execute_sql("CREATE TABLE IF NOT EXISTS t (other TEXT)");
    assert!(db == before);
}

/// A constraint that is declared is either enforced or refused.
#[test]
fn a_declared_constraint_is_not_dropped() {
    let mut dropped = Vec::new();
    for (columns, first, second) in [
        ("a INT PRIMARY KEY", "a) VALUES (1", "a) VALUES (1"),
        ("a INT UNIQUE", "a) VALUES (1", "a) VALUES (1"),
        ("a INT, UNIQUE (a)", "a) VALUES (1", "a) VALUES (1"),
        ("a INT, PRIMARY KEY (a)", "a) VALUES (1", "a) VALUES (1"),
        ("a INT NOT NULL, b INT", "a) VALUES (1", "b) VALUES (1"),
        ("a INT PRIMARY KEY, b INT", "a) VALUES (1", "b) VALUES (1"),
        ("a INT CHECK (a > 0)", "a) VALUES (1", "a) VALUES (-1"),
        ("a INT, CHECK (a > 0)", "a) VALUES (1", "a) VALUES (-1"),
        ("a INT REFERENCES u (a)", "a) VALUES (1", "a) VALUES (9"),
        (
            "a INT, FOREIGN KEY (a) REFERENCES u (a)",
            "a) VALUES (1",
            "a) VALUES (9",
        ),
    ] {
        let mut db = FerrousDB::in_memory();
        run_all(
            &mut db,
            &["CREATE TABLE u (a INT)", "INSERT INTO u (a) VALUES (1)"],
        );
        if db
            .execute_sql(&format!("CREATE TABLE d ({})", columns))
            .is_err()
        {
            continue;
        }
        db.execute_sql(&format!("INSERT INTO d ({})", first))
            .unwrap_or_else(|err| panic!("{}: {}", columns, err));
        let before = db.clone();
        if db
            .execute_sql(&format!("INSERT INTO d ({})", second))
            .is_ok()
        {
            dropped.push(columns);
        } else {
            assert!(db == before, "{}", columns);
        }
    }
    assert!(dropped.is_empty(), "not enforced: {:?}", dropped);
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

#[test]
fn a_select_survives_the_end_of_whoever_reads_its_output() {
    let mut command = child("child_process", "closed stdout", None);
    command.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let lines = listen(&mut child);
    let said = |line: String| line.strip_prefix('@').map(str::to_string);

    let ready = lines.iter().find_map(said);
    assert_eq!(ready.as_deref(), Some("ready"));
    drop(child.stdout.take());
    child.stdin.take().unwrap().write_all(b"go\n").unwrap();

    let answer = lines.iter().find_map(said);
    child.wait().unwrap();
    assert_eq!(answer.as_deref(), Some("survived"));
}

fn select_with_a_closed_stdout() {
    let mut db = FerrousDB::in_memory();
    fill(&mut db);
    say("ready");
    io::stdin().read_line(&mut String::new()).unwrap();
    let result = catch_unwind(AssertUnwindSafe(|| db.execute_sql("SELECT * FROM t")));
    say(match result {
        Ok(_) => "survived",
        Err(_) => "panicked",
    });
    // The test harness cannot print its summary either.
    std::process::exit(0);
}
