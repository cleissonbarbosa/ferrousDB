mod common;

use std::fs;

use common::{run_all, TempDir};
use ferrous_db::{
    command::{SQLCommand, SourceQuery},
    params,
    sql_parser::parse_sql,
    FerrousDB, Output, Real,
};

#[test]
fn inserts_grouped_rows_from_a_join_and_a_view_in_select_order() {
    let mut db = FerrousDB::in_memory();
    run_all(
        &mut db,
        &[
            "CREATE TABLE teams (id INT, name TEXT)",
            "INSERT INTO teams VALUES (1, 'one'), (2, 'two'), (3, 'three'), (4, 'four')",
            "CREATE TABLE scores (team INT, points INT)",
            "INSERT INTO scores VALUES (1, 40), (1, 10), (2, 30), (3, 20), (4, 15), (4, 1)",
            "CREATE VIEW positive AS SELECT * FROM scores WHERE points > 0",
            "CREATE TABLE totals (name TEXT, tag TEXT DEFAULT 'new', total REAL,
             doubled REAL GENERATED ALWAYS AS (total * 2) STORED)",
        ],
    );
    let output = db
        .execute_with(
            "INSERT INTO totals (total, name)
             SELECT SUM(s.points) AS points, t.name FROM positive AS s
             JOIN teams AS t ON s.team = t.id WHERE s.points >= ?
             GROUP BY t.name HAVING SUM(s.points) >= ?
             ORDER BY points DESC LIMIT 2 OFFSET 1",
            params![10, 15],
        )
        .unwrap();
    assert!(matches!(output, Output::Affected { rows: 2, .. }));
    let real = |value| Some(Real::new(value).unwrap().into());
    assert_eq!(
        db.query("SELECT * FROM totals ORDER BY rowid")
            .unwrap()
            .rows,
        [
            [
                Some("two".into()),
                Some("new".into()),
                real(30.0),
                real(60.0)
            ],
            [
                Some("three".into()),
                Some("new".into()),
                real(20.0),
                real(40.0)
            ],
        ]
    );

    db.execute("INSERT INTO totals (name, tag, total) SELECT 'null tag', NULL, 1")
        .unwrap();
    assert_eq!(
        db.query("SELECT tag FROM totals WHERE total = 1")
            .unwrap()
            .rows,
        [[None]]
    );
}

#[test]
fn reading_the_target_through_a_view_uses_the_rows_before_the_insert() {
    let mut db = FerrousDB::in_memory();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (id INT PRIMARY KEY, label TEXT)",
            "INSERT INTO t VALUES (1, 'a'), (2, 'b')",
            "CREATE VIEW source AS SELECT * FROM t",
            "CREATE TABLE audit (id INT)",
            "CREATE TRIGGER copy AFTER INSERT ON t BEGIN INSERT INTO audit VALUES (NEW.id); END",
        ],
    );
    let output = db
        .execute("INSERT INTO t SELECT id + 10, label FROM source ORDER BY id DESC")
        .unwrap();
    assert!(matches!(output, Output::Affected { rows: 2, .. }));
    assert_eq!(
        db.query("SELECT * FROM t ORDER BY rowid").unwrap().rows,
        [
            [Some(1.into()), Some("a".into())],
            [Some(2.into()), Some("b".into())],
            [Some(12.into()), Some("b".into())],
            [Some(11.into()), Some("a".into())],
        ]
    );
    assert_eq!(
        db.query("SELECT id FROM audit ORDER BY rowid")
            .unwrap()
            .rows,
        [[Some(12.into())], [Some(11.into())]]
    );
}

#[test]
fn an_empty_result_still_checks_the_target_columns_and_width() {
    let mut db = FerrousDB::in_memory();
    run_all(
        &mut db,
        &[
            "CREATE TABLE src (a INT, b INT)",
            "CREATE TABLE dst (a INT, b INT, c INT GENERATED ALWAYS AS (a + b) STORED)",
        ],
    );
    let before = db.to_bytes().unwrap();
    for (sql, message) in [
        (
            "INSERT INTO dst (a) SELECT * FROM src",
            "1 target columns but SELECT returns 2",
        ),
        (
            "INSERT INTO dst SELECT src.* FROM src",
            "3 target columns but SELECT returns 2",
        ),
        (
            "INSERT INTO dst (a,b) SELECT a FROM src",
            "2 target columns but SELECT returns 1",
        ),
        ("INSERT INTO dst (c) SELECT a FROM src", "is generated"),
        ("INSERT INTO dst SELECT a, b, NULL FROM src", "is generated"),
        (
            "INSERT INTO dst (missing) SELECT a FROM src",
            "Column 'missing' not found",
        ),
    ] {
        let error = db.execute(sql).unwrap_err().to_string();
        assert!(error.contains(message), "{sql}: {error}");
    }
    let output = db
        .execute("INSERT INTO dst (a, b) SELECT * FROM src")
        .unwrap();
    assert!(matches!(output, Output::Affected { rows: 0, .. }));
    assert_eq!(db.to_bytes().unwrap(), before);
}

#[test]
fn source_errors_constraints_and_triggers_are_atomic_in_a_transaction() {
    let dir = TempDir::new();
    let path = dir.db_file();
    let mut db = FerrousDB::open(&path).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE src (id INT, parent INT, divisor INT)",
            "INSERT INTO src VALUES (2, 3, 1), (3, 1, 1), (4, 99, 1), (5, 1, 0), (6, 1, 1)",
            "CREATE TABLE dst (id INT PRIMARY KEY, parent INT REFERENCES dst (id))",
            "CREATE INDEX parents ON dst (parent)",
            "CREATE TABLE audit (id INT CHECK (id <> 6))",
            "CREATE TRIGGER copied AFTER INSERT ON dst BEGIN INSERT INTO audit VALUES (NEW.id); END",
        ],
    );
    let on_disk = fs::read(&path).unwrap();
    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO dst SELECT 1, NULL").unwrap();
    let in_transaction = db.clone();
    for (sql, message) in [
        (
            "INSERT INTO dst SELECT id, 1 / divisor FROM src WHERE id IN (3, 5)",
            "divides by zero",
        ),
        (
            "INSERT INTO dst SELECT id, CAST(parent AS TEXT) FROM src",
            "Type mismatch",
        ),
        (
            "INSERT INTO dst SELECT id, parent FROM src WHERE id <= 4",
            "FOREIGN KEY",
        ),
        (
            "INSERT INTO dst SELECT id, parent FROM src WHERE id >= 5 ORDER BY id",
            "in trigger 'copied'",
        ),
    ] {
        let error = db.execute(sql).unwrap_err().to_string();
        assert!(error.contains(message), "{sql}: {error}");
        assert_eq!(db, in_transaction, "{sql}");
        assert_eq!(fs::read(&path).unwrap(), on_disk, "{sql}");
    }

    // Row 2 references row 3, which is written by the same statement.
    db.execute("INSERT INTO dst SELECT id, parent FROM src WHERE id <= 3 ORDER BY id")
        .unwrap();
    assert_eq!(fs::read(&path).unwrap(), on_disk);
    db.execute("COMMIT").unwrap();
    drop(in_transaction);
    drop(db);
    let mut db = FerrousDB::open(&path).unwrap();
    assert_eq!(
        db.query("SELECT id FROM audit ORDER BY rowid")
            .unwrap()
            .rows,
        [[Some(1.into())], [Some(2.into())], [Some(3.into())]]
    );
    assert_eq!(
        db.query("SELECT id FROM dst WHERE parent = 3")
            .unwrap()
            .rows,
        [[Some(2.into())]]
    );
    let committed = db.to_bytes().unwrap();
    let error = db
        .execute("INSERT INTO dst SELECT id, parent FROM src WHERE id >= 5 ORDER BY id")
        .unwrap_err();
    assert!(error.to_string().contains("in trigger 'copied'"));
    assert_eq!(db.to_bytes().unwrap(), committed);
    assert_eq!(fs::read(&path).unwrap(), committed);

    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO dst SELECT 7, 1").unwrap();
    db.execute("ROLLBACK").unwrap();
    assert_eq!(db.to_bytes().unwrap(), committed);
    assert_eq!(fs::read(&path).unwrap(), committed);
}

#[test]
fn prepared_queries_bind_again_and_the_logged_sql_round_trips() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE src (id INT)",
            "INSERT INTO src VALUES (1), (2)",
            r#"CREATE TABLE "the copy" ("item id" INT, label TEXT)"#,
        ],
    );
    let mut replay = FerrousDB::from_bytes(&db.to_bytes().unwrap()).unwrap();
    let insert = db
        .prepare(r#"INSERT INTO "the copy" ("item id", label) SELECT id + ?1, ?2 FROM src WHERE id = ?3"#)
        .unwrap();
    for values in [params![10, "O'Brien", 1], params![-10, None, 2]] {
        let output = insert.execute(&mut db, values).unwrap();
        assert!(matches!(output, Output::Affected { rows: 1, .. }));
    }
    assert!(insert.query(&db, params![0, None, 1]).is_err());
    let limited = db
        .prepare(r#"INSERT INTO "the copy" SELECT id, ? FROM src ORDER BY id DESC LIMIT ?"#)
        .unwrap();
    assert!(matches!(
        limited.execute(&mut db, params!["limited", 1]).unwrap(),
        Output::Affected { rows: 1, .. }
    ));
    assert_eq!(
        db.query(r#"SELECT * FROM "the copy" ORDER BY rowid"#)
            .unwrap()
            .rows,
        [
            [Some(11.into()), Some("O'Brien".into())],
            [Some((-8).into()), None],
            [Some(2.into()), Some("limited".into())],
        ]
    );
    let log = fs::read_to_string(dir.path().join("ferrousdb.log")).unwrap();
    assert_eq!(log.lines().count(), 6);
    for line in log.lines().skip(3) {
        let entry: serde_json::Value = serde_json::from_str(line).unwrap();
        let sql = entry["Command"].as_str().unwrap();
        assert!(matches!(
            parse_sql(sql).unwrap(),
            SQLCommand::InsertSelect { .. }
        ));
        replay.execute(sql).unwrap();
    }
    assert_eq!(db.to_bytes().unwrap(), replay.to_bytes().unwrap());
}

#[test]
fn a_with_before_the_insert_and_other_extended_queries_give_the_rows() {
    let mut db = FerrousDB::in_memory();
    run_all(
        &mut db,
        &[
            "CREATE TABLE src (id INT, tag TEXT)",
            "INSERT INTO src VALUES (1, 'a'), (2, 'b'), (3, 'c')",
            "CREATE TABLE dst (id INT PRIMARY KEY, tag TEXT DEFAULT 'none',
             twice INT GENERATED ALWAYS AS (id * 2) STORED)",
        ],
    );
    let ids = |db: &FerrousDB| {
        let rows = db
            .query("SELECT id, tag, twice FROM dst ORDER BY id")
            .unwrap();
        rows.rows
    };
    let row = |id: i64, tag: &str| [Some(id.into()), Some(tag.into()), Some((id * 2).into())];

    // The tables of the WITH are for the SELECT of the INSERT, a recursive
    // one too, and one that starts from VALUES.
    let output = db
        .execute(
            "WITH RECURSIVE seq (n) AS (VALUES (10) UNION ALL SELECT n + 1 FROM seq WHERE n < 12),
             named (n, tag) AS (SELECT n, 'n' || CAST(n AS TEXT) FROM seq)
             INSERT INTO dst (tag, id) SELECT tag, n FROM named WHERE n <> 11",
        )
        .unwrap();
    assert!(matches!(output, Output::Affected { rows: 2, .. }));
    assert_eq!(ids(&db), [row(10, "n10"), row(12, "n12")]);

    // What the query reads of the target is as it was before the statement.
    db.execute(
        "WITH old AS (SELECT id, tag FROM dst)
         INSERT INTO dst (id, tag) SELECT id + 100, tag FROM old",
    )
    .unwrap();
    assert_eq!(
        ids(&db),
        [
            row(10, "n10"),
            row(12, "n12"),
            row(110, "n10"),
            row(112, "n12")
        ]
    );

    // A WITH of the SELECT itself, a compound query, and subqueries.
    run_all(
        &mut db,
        &[
            "DELETE FROM dst WHERE id >= 10",
            "INSERT INTO dst (id) WITH one (n) AS (SELECT 1) SELECT n FROM one",
            "INSERT INTO dst (id, tag) SELECT id, tag FROM src WHERE id = 2
             UNION ALL VALUES (4, 'v') UNION ALL SELECT 5, 'u' ORDER BY 1 DESC LIMIT 2",
            "INSERT INTO dst (id, tag)
             SELECT (SELECT MAX(id) FROM dst) + s.id, s.tag FROM (SELECT * FROM src) AS s
             WHERE s.id IN (SELECT id FROM src WHERE tag <> 'b')",
        ],
    );
    assert_eq!(
        ids(&db),
        [
            row(1, "none"),
            row(4, "v"),
            row(5, "u"),
            row(6, "a"),
            row(8, "c")
        ]
    );

    // The parameters of the WITH and of the SELECT are numbered together.
    let output = db
        .execute_with(
            "WITH picked AS (SELECT id, tag FROM src WHERE id = ?)
             INSERT INTO dst (id, tag) SELECT id + ?, ? FROM picked",
            params![3, 20, "it's"],
        )
        .unwrap();
    assert!(matches!(output, Output::Affected { rows: 1, .. }));
    assert_eq!(
        db.query("SELECT tag FROM dst WHERE id = 23").unwrap().rows,
        [[Some("it's".into())]]
    );

    // VALUES beside a UNION is a query too: the rows it has twice come once.
    let output = db
        .execute(
            "INSERT INTO dst (id, tag) VALUES (30, 'x') UNION VALUES (30, 'x') UNION VALUES (31, 'y')",
        )
        .unwrap();
    assert!(matches!(output, Output::Affected { rows: 2, .. }));
    assert_eq!(
        db.query("SELECT id, tag FROM dst WHERE id >= 30 ORDER BY id")
            .unwrap()
            .rows,
        [
            [Some(30.into()), Some("x".into())],
            [Some(31.into()), Some("y".into())]
        ]
    );
}

#[test]
fn an_extended_query_is_checked_and_leaves_nothing_when_it_fails() {
    let dir = TempDir::new();
    let path = dir.db_file();
    let mut db = FerrousDB::open(&path).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE src (id INT)",
            "INSERT INTO src VALUES (1), (2), (3)",
            "CREATE TABLE dst (id INT PRIMARY KEY CHECK (id <> 3),
             twice INT GENERATED ALWAYS AS (id * 2) STORED)",
            "CREATE TABLE audit (id INT)",
            "CREATE TRIGGER copied AFTER INSERT ON dst BEGIN INSERT INTO audit VALUES (NEW.id); END",
        ],
    );
    let on_disk = fs::read(&path).unwrap();
    let before = db.clone();
    for (sql, message) in [
        // The columns are counted even when no row comes.
        (
            "WITH s AS (SELECT id, id + 1 AS next FROM src WHERE false)
             INSERT INTO dst (id) SELECT * FROM s",
            "1 target columns but SELECT returns 2",
        ),
        (
            "INSERT INTO dst SELECT id FROM src UNION ALL SELECT 9",
            "2 target columns but SELECT returns 1",
        ),
        (
            "WITH s AS (SELECT id FROM src) INSERT INTO dst (twice) SELECT id FROM s",
            "is generated",
        ),
        (
            "WITH s AS (SELECT id FROM src) INSERT INTO missing SELECT id FROM s",
            "missing",
        ),
        (
            "WITH s AS (SELECT id FROM nowhere) INSERT INTO dst (id) SELECT id FROM s",
            "nowhere",
        ),
        (
            "WITH s AS (SELECT id FROM src) INSERT INTO dst (id) SELECT 10 / (id - 2) FROM s",
            "divides by zero",
        ),
        // The third row breaks the CHECK after two were added.
        (
            "WITH s AS (SELECT id FROM src) INSERT INTO dst (id) SELECT id FROM s",
            "CHECK",
        ),
        (
            "INSERT INTO dst (id) SELECT 1 UNION ALL SELECT 1",
            "PRIMARY KEY",
        ),
    ] {
        let error = db.execute(sql).unwrap_err().to_string();
        assert!(error.contains(message), "{sql}: {error}");
        assert_eq!(db, before, "{sql}");
        assert_eq!(fs::read(&path).unwrap(), on_disk, "{sql}");
    }

    // Its rows go through the same checks and fire the same triggers.
    db.execute("WITH s AS (SELECT id FROM src WHERE id < 3) INSERT INTO dst (id) SELECT id FROM s")
        .unwrap();
    assert_eq!(
        db.query("SELECT id FROM audit ORDER BY id").unwrap().rows,
        [[Some(1.into())], [Some(2.into())]]
    );
    let error = db
        .execute(
            "CREATE TRIGGER again AFTER INSERT ON audit BEGIN
             INSERT INTO src SELECT 1 UNION ALL SELECT 2; END",
        )
        .unwrap_err()
        .to_string();
    assert!(error.contains("INSERT ... SELECT in a trigger"), "{error}");
}

#[test]
fn a_prepared_extended_insert_binds_again_and_its_logged_sql_round_trips() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE src (id INT)",
            "INSERT INTO src VALUES (1), (2)",
            "CREATE TABLE dst (id INT, label TEXT)",
        ],
    );
    let mut replay = FerrousDB::from_bytes(&db.to_bytes().unwrap()).unwrap();
    let insert = db
        .prepare(
            "WITH picked (id) AS (SELECT id + ?1 FROM src WHERE id = ?3)
             INSERT INTO dst SELECT id, ?2 FROM picked",
        )
        .unwrap();
    for values in [params![10, "O'Brien", 1], params![-10, None, 2]] {
        let output = insert.execute(&mut db, values).unwrap();
        assert!(matches!(output, Output::Affected { rows: 1, .. }));
    }
    assert_eq!(
        db.query("SELECT * FROM dst ORDER BY rowid").unwrap().rows,
        [
            [Some(11.into()), Some("O'Brien".into())],
            [Some((-8).into()), None],
        ]
    );
    let log = fs::read_to_string(dir.path().join("ferrousdb.log")).unwrap();
    assert_eq!(log.lines().count(), 5);
    for line in log.lines().skip(3) {
        let entry: serde_json::Value = serde_json::from_str(line).unwrap();
        let sql = entry["Command"].as_str().unwrap();
        assert!(matches!(
            parse_sql(sql).unwrap(),
            SQLCommand::InsertSelect {
                query: SourceQuery::Extended(_),
                ..
            }
        ));
        replay.execute(sql).unwrap();
    }
    assert_eq!(db.to_bytes().unwrap(), replay.to_bytes().unwrap());
}

#[test]
fn unsupported_select_and_insert_clauses_are_refused() {
    for (sql, clause) in [
        ("INSERT INTO t (a) (SELECT 1)", "parentheses"),
        (
            "WITH s AS (SELECT 1) INSERT INTO t (a) (SELECT * FROM s)",
            "parentheses",
        ),
        ("INSERT INTO t SELECT 1 INTO s", "INTO"),
        ("INSERT INTO t SELECT 1 FETCH FIRST 1 ROW ONLY", "FETCH"),
        (
            "INSERT INTO t SELECT 1 UNION ALL SELECT 2 FETCH FIRST 1 ROW ONLY",
            "FETCH",
        ),
        // Values read no table, so a WITH before them is for nothing.
        (
            "WITH s AS (SELECT 1) INSERT INTO t VALUES (1)",
            "WITH before INSERT needs a SELECT",
        ),
        (
            "WITH s AS (SELECT 1) INSERT INTO t DEFAULT VALUES",
            "WITH before INSERT needs a SELECT",
        ),
        (
            "WITH s AS (SELECT 1) INSERT INTO t WITH u AS (SELECT 2) SELECT * FROM u",
            "WITH both before INSERT and before its SELECT",
        ),
        (
            "WITH s AS (SELECT 1) INSERT OR IGNORE INTO t SELECT * FROM s",
            "OR in an INSERT after WITH is not supported",
        ),
        (
            "WITH s AS (SELECT 1) INSERT OR REPLACE INTO t SELECT * FROM s",
            "OR in an INSERT after WITH is not supported",
        ),
        // The parser reads this word and keeps no trace of it.
        (
            "WITH RECURSIVE s (a) AS (SELECT (1)), u AS (SELECT 2) \
             INSERT INTO LOCAL t SELECT * FROM s",
            "LOCAL in INSERT is not supported",
        ),
        (
            "WITH s AS (SELECT 1) UPDATE t SET a = 1",
            "WITH before UPDATE is not supported",
        ),
        (
            "WITH s AS (SELECT 1), u AS (SELECT 2) DELETE FROM t",
            "WITH before DELETE is not supported",
        ),
        (
            "WITH s AS (SELECT 1) INSERT INTO t SELECT 1 RETURNING a",
            "RETURNING with INSERT ... SELECT is not supported",
        ),
        (
            "INSERT INTO t SELECT 1 WHERE true ON CONFLICT DO NOTHING",
            "ON CONFLICT",
        ),
        ("INSERT OR IGNORE INTO t SELECT 1", "IGNORE"),
        ("INSERT OR REPLACE INTO t SELECT 1", "REPLACE"),
        ("INSERT INTO t SELECT 1 RETURNING a", "RETURNING"),
    ] {
        let error = parse_sql(sql).unwrap_err().to_string();
        assert!(error.contains(clause), "{sql}: {error}");
    }
}
