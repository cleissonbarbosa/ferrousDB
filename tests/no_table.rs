//! A `SELECT` without `FROM`: what it gives, with aggregates and without them,
//! in both engines, as text and prepared. One of values alone is read and run
//! in another way than the others, which must not be seen: what it gives is
//! compared with the same of a table that has one row.

mod common;

use std::{thread, time::Duration};

use common::{text, TempDir};
use ferrous_db::{
    params, Connection, DataType, Database, ExecutionLimits, FerrousDB, FerrousDBError, Output,
    Param, ResultSet,
};

const SETUP: &[&str] = &[
    "CREATE TABLE one (k INTEGER)",
    "INSERT INTO one VALUES (7)",
    "CREATE TABLE t (n INTEGER, s TEXT)",
    "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (4, 'c')",
];

/// The two engines, with the same in both.
struct Both {
    memory: FerrousDB,
    paged: Connection,
}

impl Both {
    fn new() -> Both {
        let (memory, paged) = (FerrousDB::in_memory(), Database::in_memory().connect());
        let mut both = Both { memory, paged };
        for sql in SETUP {
            both.run(sql);
        }
        both
    }

    fn run(&mut self, sql: &str) {
        for done in [self.memory.execute(sql), self.paged.execute(sql)] {
            done.unwrap_or_else(|err| panic!("{sql}: {err}"));
        }
    }

    /// What each way there is to run `sql` gives, twice for a prepared one.
    fn each(&mut self, sql: &str) -> Vec<Result<ResultSet, FerrousDBError>> {
        let rows = |done: Result<Output, FerrousDBError>| {
            done.map(|output| match output {
                Output::Rows(rows) => rows,
                other => panic!("{sql}: {other}"),
            })
        };
        let none = || [] as [Param; 0];
        let mut all = vec![
            self.memory.query(sql),
            self.paged.query(sql),
            rows(self.memory.execute(sql)),
            rows(self.paged.execute(sql)),
            self.paged.query_with(sql, none()),
        ];
        if let Ok(prepared) = self.paged.prepare(sql) {
            for _ in 0..2 {
                all.push(prepared.query(&self.memory, none()));
                all.push(prepared.query_on(&self.paged, none()));
                all.push(rows(prepared.execute(&mut self.memory, none())));
                all.push(rows(prepared.execute_on(&mut self.paged, none())));
            }
        }
        all
    }

    /// The names and the rows of `sql`, which are the same in every way.
    fn rows(&mut self, sql: &str) -> ResultSet {
        let mut all = self.each(sql).into_iter().map(|one| match one {
            Ok(rows) => rows,
            Err(err) => panic!("{sql}: {err}"),
        });
        let first = all.next().unwrap();
        for (way, other) in all.enumerate() {
            assert_eq!(first, other, "{sql}, way {way}");
        }
        first
    }

    fn refuses(&mut self, sql: &str, words: &str) {
        for (way, done) in self.each(sql).into_iter().enumerate() {
            match done {
                Ok(rows) => panic!("{sql} was accepted, way {way}: {rows}"),
                Err(err) => assert!(err.to_string().contains(words), "{sql}, way {way}: {err}"),
            }
        }
    }
}

/// The rows as text: `|` between values and `;` between rows.
fn shown(rows: &ResultSet) -> String {
    let value = |value: &Option<DataType>| value.as_ref().map_or("NULL".into(), DataType::to_sql);
    let row = |row: &Vec<Option<DataType>>| row.iter().map(value).collect::<Vec<_>>().join("|");
    rows.rows.iter().map(row).collect::<Vec<_>>().join(";")
}

#[test]
fn aggregates_without_a_table_are_over_one_row() {
    let mut both = Both::new();
    for (items, expected) in [
        ("COUNT(*)", "1"),
        ("MAX(4)", "4"),
        ("MIN('b')", "'b'"),
        ("- 27 * COUNT(*) + SUM(3)", "-24"),
        ("COUNT(DISTINCT 5), SUM(DISTINCT 2)", "1|2"),
        ("SUM(4), AVG(6), TOTAL(1)", "4|6.0|1.0"),
        ("SUM(1.5), MAX(1.5)", "1.5|1.5"),
        ("GROUP_CONCAT('x'), STRING_AGG('y', ', ')", "'x'|'y'"),
        ("GROUP_CONCAT('x', '-')", "'x'"),
        (
            "COUNT(NULL), MAX(NULL), SUM(NULL), TOTAL(NULL)",
            "0|NULL|NULL|0.0",
        ),
        (
            "COUNT(*) FILTER (WHERE 1 = 2), COUNT(*) FILTER (WHERE 1 = 1)",
            "0|1",
        ),
        ("CASE WHEN COUNT(*) = 1 THEN 'one' ELSE 'none' END", "'one'"),
        ("COALESCE(NULL, MAX(3)), NULLIF(COUNT(*), 1)", "3|NULL"),
        ("MAX(1 + 2) * 2, 5, 'a' || MAX('b')", "6|5|'ab'"),
        ("COUNT(*) IN (1, 2), MAX(3) BETWEEN 4 AND 5", "true|false"),
        ("CAST(MAX(3) AS TEXT), ABS(MIN(-3))", "'3'|3"),
        // Of several values they are of those, and no aggregates.
        ("MAX(1, 2), MIN(1, 2)", "2|1"),
        (
            "1 + 1, 'a' || 'b', NULL, 1 = 2, NOT 1 = 2",
            "2|'ab'|NULL|false|true",
        ),
    ] {
        let rows = both.rows(&format!("SELECT {items}"));
        assert_eq!(shown(&rows), expected, "{items}");
        // With the same names and types as of a table that has one row.
        let of_table = both.rows(&format!("SELECT {items} FROM one"));
        assert_eq!(rows, of_table, "{items}");
    }
}

#[test]
fn its_clauses_are_about_the_one_row() {
    let mut both = Both::new();
    for (rest, expected) in [
        ("COUNT(*) WHERE 1 = 1", "1"),
        ("COUNT(*) WHERE 1 = 2", "0"),
        ("COUNT(*) WHERE NULL = 1", "0"),
        ("MAX(4), 5 WHERE 1 = 2", "NULL|5"),
        ("1 WHERE 1 = 2", ""),
        ("COUNT(*) AS c HAVING c = 1", "1"),
        ("COUNT(*) AS c HAVING c > 1", ""),
        ("COUNT(*) HAVING MAX(3) = 3", "1"),
        ("COUNT(*) WHERE 1 = 2 HAVING COUNT(*) = 0", "0"),
        ("1 AS a, COUNT(*) GROUP BY a", "1|1"),
        ("1 AS a, COUNT(*) WHERE 1 = 2 GROUP BY a", ""),
        ("DISTINCT COUNT(*)", "1"),
        ("ALL COUNT(*)", "1"),
        ("COUNT(*) ORDER BY 1", "1"),
        ("COUNT(*) AS c ORDER BY c DESC LIMIT 1", "1"),
        ("COUNT(*) LIMIT 0", ""),
        ("COUNT(*) LIMIT 1 OFFSET 1", ""),
    ] {
        let rows = both.rows(&format!("SELECT {rest}"));
        assert_eq!(shown(&rows), expected, "{rest}");
    }
}

#[test]
fn it_is_read_wherever_a_select_is() {
    let mut both = Both::new();
    for sql in [
        "CREATE VIEW v AS SELECT COUNT(*) AS c, MAX(4) AS m, 'x' || 'y' AS s",
        "CREATE VIEW none AS SELECT COUNT(*) AS c WHERE 1 = 2",
        "INSERT INTO t SELECT MAX(9), 'z'",
    ] {
        both.run(sql);
    }
    for (sql, expected) in [
        ("SELECT * FROM v", "1|4|'xy'"),
        ("SELECT c FROM none", "0"),
        ("SELECT n, s FROM t ORDER BY n", "1|'a';2|'b';4|'c';9|'z'"),
        ("SELECT n FROM t WHERE n = (SELECT MAX(4))", "4"),
        ("SELECT n FROM t WHERE n IN (SELECT COUNT(*))", "1"),
        (
            "SELECT s FROM t WHERE EXISTS (SELECT COUNT(*) WHERE 1 = 2) AND n = 2",
            "'b'",
        ),
        ("SELECT COUNT(*) UNION ALL SELECT MAX(2)", "1;2"),
        ("SELECT COUNT(*) UNION SELECT MAX(1)", "1"),
        (
            "WITH one AS (SELECT COUNT(*) AS c) SELECT c + 1 FROM one",
            "2",
        ),
        ("SELECT c FROM (SELECT COUNT(*) AS c) AS d", "1"),
        (
            "SELECT t.n, d.c FROM t JOIN (SELECT COUNT(*) AS c) AS d ON t.n = d.c",
            "1|1",
        ),
        ("SELECT (SELECT COUNT(*)) AS c", "1"),
    ] {
        assert_eq!(shown(&both.rows(sql)), expected, "{sql}");
    }
}

#[test]
fn a_view_of_one_is_kept_in_the_file() {
    let dir = TempDir::new();
    let db = Database::open(dir.db_file()).unwrap();
    db.connect()
        .execute("CREATE VIEW v AS SELECT COUNT(*) AS c, MAX(4) AS m")
        .unwrap();
    drop(db);
    let db = Database::open(dir.db_file()).unwrap();
    assert_eq!(
        shown(&db.connect().query("SELECT m, c FROM v").unwrap()),
        "4|1"
    );
}

#[test]
fn what_has_no_meaning_without_a_table_is_refused() {
    let mut both = Both::new();
    for (sql, words) in [
        ("SELECT a", "there is no table for column 'a'"),
        ("SELECT COUNT(a)", "there is no table for column 'a'"),
        ("SELECT MAX(4) + a", "there is no table for column 'a'"),
        (
            "SELECT COUNT(*) WHERE a = 1",
            "there is no table for column 'a'",
        ),
        ("SELECT *", "No FROM clause in SELECT statement"),
        ("SELECT rowid", "No FROM clause in SELECT statement"),
        (
            "SELECT COUNT(*), rowid",
            "No FROM clause in SELECT statement",
        ),
        (
            "SELECT SUM('a')",
            "SUM takes INTEGER or REAL, and 'a' is TEXT",
        ),
        ("SELECT SUM(COUNT(*))", "COUNT(*) cannot be used"),
        ("SELECT 1 WHERE COUNT(*) = 1", "COUNT(*)"),
        ("SELECT SUM(*)", "SUM(*)"),
        ("SELECT 1 / 0", "divides by zero"),
        ("SELECT MAX(1 / 0)", "divides by zero"),
        (
            "SELECT 9223372036854775807 + COUNT(*)",
            "does not fit an INTEGER",
        ),
        ("SELECT 1 + 'a'", "'a' is TEXT"),
        ("SELECT 1 WHERE 1", "1"),
        // The rows that it would be over are of the SELECT outside.
        (
            "SELECT n FROM t WHERE n = (SELECT MAX(t.n))",
            "goes in that SELECT, outside of the subquery",
        ),
    ] {
        both.refuses(sql, words);
    }
}

#[test]
fn a_prepared_one_gives_what_its_parameters_are() {
    let both = Both::new();
    let (memory, conn) = (&both.memory, &both.paged);
    for (sql, values, expected) in [
        ("SELECT ?", params![5], "5"),
        ("SELECT ?", params![-5], "-5"),
        ("SELECT ?", params!["it's ?"], "'it''s ?'"),
        ("SELECT ?", params![None::<i64>], "NULL"),
        ("SELECT ?", params![vec![1u8, 2]], "x'0102'"),
        ("SELECT ? + 1, UPPER(?)", params![5, "a"], "6|'A'"),
        ("SELECT MAX(?), COUNT(*)", params![5], "5|1"),
        ("SELECT COUNT(*) WHERE ? = 1", params![2], "0"),
        ("SELECT COUNT(*) WHERE ? = 1", params![1], "1"),
        ("SELECT ?2, ?1", params![1, 2], "2|1"),
        ("SELECT LENGTH(?)", params!["now"], "3"),
    ] {
        let prepared = conn.prepare(sql).unwrap();
        for _ in 0..2 {
            for (way, rows) in [
                conn.query_with(sql, values.clone()),
                memory.query_with(sql, values.clone()),
                prepared.query_on(conn, values.clone()),
                prepared.query(memory, values.clone()),
            ]
            .into_iter()
            .enumerate()
            {
                let rows = rows.unwrap_or_else(|err| panic!("{sql}, way {way}: {err}"));
                assert_eq!(shown(&rows), expected, "{sql}, way {way}");
            }
        }
    }
    // One statement, with one value after another.
    let prepared = conn.prepare("SELECT ? || 'b'").unwrap();
    for value in ["a", "'", "", "?"] {
        let rows = prepared.query_on(conn, [value]).unwrap();
        assert_eq!(rows.rows, [[Some(text(&format!("{value}b")))]]);
    }
    assert!(prepared.query_on(conn, [1]).is_err());
    // Too many values or too few.
    for (sql, count) in [
        ("SELECT 1", 1),
        ("SELECT ?", 0),
        ("SELECT ?", 2),
        ("SELECT MAX(?)", 2),
    ] {
        let prepared = conn.prepare(sql).unwrap();
        let _ = prepared.query_on(conn, [] as [Param; 0]);
        let values = || vec![Param::from(1); count];
        for err in [
            conn.query_with(sql, values()).unwrap_err(),
            memory.query_with(sql, values()).unwrap_err(),
            prepared.query_on(conn, values()).unwrap_err(),
            prepared.query(memory, values()).unwrap_err(),
        ] {
            assert!(
                err.to_string().contains("parameter"),
                "{sql}, {count}: {err}"
            );
        }
    }
}

#[test]
fn what_changes_by_itself_is_computed_each_time() {
    let both = Both::new();
    let conn = &both.paged;
    for sql in [
        "SELECT RANDOM()",
        "SELECT 1, RANDOM() + 0.5",
        "SELECT MAX(RANDOM())",
        "SELECT 1 WHERE RANDOM() IS NOT NULL AND 1 = 1 AND RANDOM() <> 0",
        "SELECT JULIANDAY('now')",
        "SELECT JULIANDAY()",
        "SELECT STRFTIME('%f', 'now')",
    ] {
        let prepared = conn.prepare(sql).unwrap();
        let first = prepared.query_on(conn, [] as [Param; 0]).unwrap();
        thread::sleep(Duration::from_millis(5));
        let second = prepared.query_on(conn, [] as [Param; 0]).unwrap();
        let of_text = conn.query(sql).unwrap();
        assert_eq!(first.columns, of_text.columns, "{sql}");
        if !sql.contains("WHERE") {
            assert_ne!(first.rows, second.rows, "{sql}");
            assert_ne!(first.rows, of_text.rows, "{sql}");
        }
    }
    // All of a statement is of one moment.
    let rows = conn.query("SELECT JULIANDAY('now') = JULIANDAY('now'), MAX(CURRENT_TIMESTAMP) = CURRENT_TIMESTAMP").unwrap();
    assert_eq!(shown(&rows), "true|true");
}

#[test]
fn what_a_prepared_one_keeps_is_never_old() {
    let db = Database::in_memory();
    let (mut one, other) = (db.connect(), db.connect());
    let (kept, column) = (one.prepare("SELECT MAX(4) AS n, 'a'").unwrap(), "SELECT n");
    let none = || [] as [Param; 0];
    let refused = one.prepare(column);
    for sql in [
        "CREATE TABLE n (n INTEGER)",
        "INSERT INTO n VALUES (1)",
        "BEGIN",
        "ALTER TABLE n ADD COLUMN m INTEGER",
        "ROLLBACK",
        "DROP TABLE n",
    ] {
        one.execute(sql).unwrap();
        // It is the same in each connection, and whoever has the rows of it
        // may change them.
        for conn in [&one, &other] {
            let mut rows = kept.query_on(conn, none()).unwrap();
            assert_eq!(
                (shown(&rows).as_str(), rows.columns[0].as_str()),
                ("4|'a'", "n")
            );
            rows.rows.clear();
            rows.columns[0].push('x');
        }
        // What is refused is not accepted for what there is later.
        assert!(one.query(column).is_err(), "{sql}");
        if let Ok(refused) = &refused {
            assert!(refused.query_on(&one, none()).is_err(), "{sql}");
        }
    }
    // One that is large, which is not kept, and one that fails.
    let long = format!("SELECT '{}' AS a", "a".repeat(5_000));
    let (long, fails) = (
        one.prepare(&long).unwrap(),
        one.prepare("SELECT 1 / 0").unwrap(),
    );
    for _ in 0..3 {
        assert_eq!(shown(&long.query_on(&one, none()).unwrap()).len(), 5_002);
        assert!(fails.query_on(&one, none()).is_err());
    }
}

#[test]
fn the_limits_of_a_connection_are_for_these_too() {
    let mut conn = Database::in_memory().connect();
    let none = || [] as [Param; 0];
    let statements = [
        "SELECT 1",
        "SELECT COUNT(*)",
        "SELECT RANDOM()",
        "SELECT 1 LIMIT 1",
    ];
    let prepared = statements.map(|sql| conn.prepare(sql).unwrap());
    for prepared in &prepared {
        prepared.query_on(&conn, none()).unwrap();
    }
    let no_time = ExecutionLimits {
        timeout_ms: Some(0),
        ..ExecutionLimits::default()
    };
    let no_reads = ExecutionLimits {
        allow_read: false,
        ..ExecutionLimits::default()
    };
    for (limits, words) in [
        (no_time, "timeout_ms"),
        (no_reads, "read queries are disallowed"),
    ] {
        conn.set_limits(limits);
        for (sql, prepared) in statements.iter().zip(&prepared) {
            for err in [
                conn.query(sql).unwrap_err(),
                conn.execute(sql).unwrap_err(),
                prepared.query_on(&conn, none()).unwrap_err(),
                prepared.execute_on(&mut conn, none()).unwrap_err(),
            ] {
                assert!(err.to_string().contains(words), "{sql}: {err}");
            }
        }
    }
    // And the statement after has none of it.
    conn.set_limits(ExecutionLimits::default());
    for prepared in &prepared {
        prepared.query_on(&conn, none()).unwrap();
    }
}

#[test]
fn it_is_in_the_log_of_statements_as_any_other() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    db.execute("SELECT 41 + 1").unwrap();
    db.execute("SELECT 43 WHERE 1 = 1 LIMIT 1").unwrap();
    db.prepare("SELECT COUNT(*) + 44")
        .unwrap()
        .execute(&mut db, [] as [Param; 0])
        .unwrap();
    let log = std::fs::read_to_string(dir.path().join("ferrousdb.log")).unwrap();
    for part in ["41 + 1", "43", "COUNT(*) + 44"] {
        assert!(log.contains(part), "{part}: {log}");
    }
}
