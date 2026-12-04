//! Triggers: statements run for each row that another one changes.

mod common;

use std::collections::HashMap;

use common::{child, child_job, run, run_all, say, text, values, Rng, TempDir};
use ferrous_db::{
    params, DataType, Fault, FerrousDB, FerrousDBError, RowEdits, RowUpdate, Trigger, TriggerEvent,
};

fn db(statements: &[&str]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    run_all(&mut db, statements);
    db
}

/// The rows of a query as text, the values of each with a bar between them.
fn rows(db: &FerrousDB, sql: &str) -> Vec<String> {
    let result = db.query(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    let text = |value: &Option<DataType>| match value {
        Some(value) => value.get_value(),
        None => "NULL".to_string(),
    };
    let rows = result.rows.iter();
    rows.map(|row| row.iter().map(text).collect::<Vec<_>>().join("|"))
        .collect()
}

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

const ITEMS: &str = "CREATE TABLE items (id INT PRIMARY KEY, name TEXT, n INT)";
const LOG: &str = "CREATE TABLE log (what TEXT, id INT, old TEXT, new TEXT)";

/// A table of items whose changes are written to another.
fn logged() -> FerrousDB {
    db(&[
        ITEMS,
        LOG,
        "CREATE TRIGGER added AFTER INSERT ON items BEGIN \
         INSERT INTO log VALUES ('added', NEW.id, NULL, NEW.name); END",
        "CREATE TRIGGER changed AFTER UPDATE ON items FOR EACH ROW BEGIN \
         INSERT INTO log VALUES ('changed', OLD.id, OLD.name, NEW.name); END",
        "CREATE TRIGGER gone AFTER DELETE ON items BEGIN \
         INSERT INTO log (what, id, old) VALUES ('gone', OLD.id, OLD.name); END",
    ])
}

#[test]
fn they_are_fired_for_each_row() {
    let mut db = logged();
    run_all(
        &mut db,
        &[
            "INSERT INTO items VALUES (1, 'a', 1), (2, 'b', 2), (3, NULL, 3)",
            "UPDATE items SET name = name || '!' WHERE id > 1",
            "UPDATE items SET n = n WHERE id = 1",
            "DELETE FROM items WHERE id <> 2",
            // Of no rows.
            "UPDATE items SET n = 0 WHERE id = 99",
            "DELETE FROM items WHERE id = 99",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT * FROM log"),
        [
            "added|1|NULL|a",
            "added|2|NULL|b",
            "added|3|NULL|NULL",
            "changed|2|b|b!",
            "changed|3|NULL|NULL",
            "changed|1|a|a",
            "gone|1|a|NULL",
            "gone|3|NULL|NULL",
        ]
    );
}

#[test]
fn only_the_rows_that_were_asked_for_are_counted() {
    let mut db = logged();
    let output = db.execute("INSERT INTO items VALUES (1, 'a', 1), (2, 'b', 2)");
    assert_eq!(
        output.unwrap().to_string(),
        "2 row(s) inserted into table 'items'"
    );
    let output = db.execute("DELETE FROM items").unwrap();
    assert_eq!(output.to_string(), "2 row(s) deleted from table 'items'");
}

/// Whatever is in a value, it is not read as SQL.
#[test]
fn a_value_is_never_read_as_sql() {
    let mut db = logged();
    for (id, name) in (10..).zip([
        "it's",
        "'; DELETE FROM items; --",
        "NEW.name",
        "\"x\"",
        "a;b\nEND;",
        "?1 $1 :x",
        "",
        "\u{1f600}\0",
    ]) {
        db.execute_with("INSERT INTO items VALUES (?, ?, 0)", params![id, name])
            .unwrap();
        let kept = db
            .query_with("SELECT new FROM log WHERE id = ?", params![id])
            .unwrap();
        assert_eq!(kept.rows, [[Some(text(name))]]);
    }
    run_all(
        &mut db,
        &[
            "CREATE TABLE kinds (i INT, r REAL, b BOOLEAN, t TEXT, x BLOB)",
            "CREATE TABLE copies (i INT, r REAL, b BOOLEAN, t TEXT, x BLOB, same BOOLEAN)",
            "CREATE TRIGGER copy AFTER INSERT ON kinds WHEN NEW.i IS NULL OR NEW.i <> 5 BEGIN \
             INSERT INTO copies VALUES (NEW.i, NEW.r, NEW.b, NEW.t, NEW.x, NEW.r > -1e300 AND NOT NEW.b); END",
            "INSERT INTO kinds VALUES (-9223372036854775808, -0.5, true, 'a''b', x'00ff'), \
             (5, 1, false, 'not this', x''), (9, 1e300, false, '', x''), (NULL, NULL, NULL, NULL, NULL)",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT * FROM copies"),
        [
            "-9223372036854775808|-0.5|true|a'b|x'00FF'|false",
            "9|1e300|false||x''|true",
            "NULL|NULL|NULL|NULL|NULL|NULL",
        ]
    );
}

#[test]
fn a_condition_says_which_rows() {
    let mut db = db(&[
        ITEMS,
        LOG,
        "CREATE TRIGGER up AFTER UPDATE ON items WHEN NEW.n > OLD.n AND NEW.name IS NOT NULL BEGIN \
         INSERT INTO log VALUES ('up', NEW.id, CAST(OLD.n AS TEXT), CAST(NEW.n AS TEXT)); END",
        "INSERT INTO items VALUES (1, 'a', 1), (2, 'b', 5), (3, NULL, 1), (4, 'd', NULL)",
        "UPDATE items SET n = 3",
    ]);
    assert_eq!(rows(&db, "SELECT * FROM log"), ["up|1|1|3"]);
    // One that has no value fails the statement.
    run_all(
        &mut db,
        &["CREATE TRIGGER part AFTER DELETE ON items WHEN 10 / OLD.n > 1 BEGIN DELETE FROM log; END"],
    );
    run_all(&mut db, &["UPDATE items SET n = 0 WHERE id = 1"]);
    refused(
        &mut db,
        &[(
            "DELETE FROM items",
            "10 / 0 divides by zero (in trigger 'part')",
        )],
    );
}

#[test]
fn one_of_some_columns_is_fired_when_they_are_set() {
    let mut db = db(&[
        "CREATE TABLE t (a INT, b INT, c INT, twice INT AS (a * 2) STORED)",
        LOG,
        "CREATE TRIGGER x AFTER UPDATE OF a, c ON t BEGIN INSERT INTO log (what) VALUES ('a or c'); END",
        "INSERT INTO t (a, b, c) VALUES (1, 1, 1)",
        "UPDATE t SET b = 5",
    ]);
    assert!(rows(&db, "SELECT what FROM log").is_empty());
    // Also when it is the same value.
    run_all(
        &mut db,
        &["UPDATE t SET a = a", "UPDATE t SET b = 1, c = DEFAULT"],
    );
    assert_eq!(rows(&db, "SELECT what FROM log"), ["a or c", "a or c"]);
}

/// The trigger of the script that first asked for them.
#[test]
fn a_trigger_is_not_fired_by_what_it_does() {
    let mut db = db(&[
        "CREATE TABLE t (id TEXT PRIMARY KEY, v INT NOT NULL DEFAULT 1, at TEXT)",
        "CREATE TRIGGER IF NOT EXISTS audit\nAFTER UPDATE ON t -- a comment; with one\nFOR EACH ROW\n\
         WHEN NEW.v = OLD.v\nBEGIN\n  UPDATE t\n  SET at = CURRENT_TIMESTAMP, /* and one */\n\
         v = OLD.v + 1\n  WHERE id = NEW.id;\nEND;",
        "INSERT INTO t (id) VALUES ('a'), ('b')",
        "UPDATE t SET id = 'c' WHERE id = 'a'",
    ]);
    assert_eq!(
        rows(&db, "SELECT id, v, at IS NULL FROM t"),
        ["c|2|false", "b|1|true"]
    );
    run_all(
        &mut db,
        &[
            "UPDATE t SET at = NULL",
            "UPDATE t SET v = 50 WHERE id = 'b'",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT id, v, at = CURRENT_TIMESTAMP FROM t"),
        ["c|3|true", "b|50|true"]
    );
    // Without a condition it would go on for ever.
    run_all(
        &mut db,
        &[
            "DROP TRIGGER audit",
            "CREATE TRIGGER more AFTER UPDATE ON t BEGIN UPDATE t SET v = v + 1; END",
            "UPDATE t SET v = 0",
        ],
    );
    assert_eq!(rows(&db, "SELECT v FROM t"), ["2", "2"]);
}

#[test]
fn they_are_fired_by_one_another() {
    let mut db = db(&[
        "CREATE TABLE a (n INT)",
        "CREATE TABLE b (n INT)",
        "CREATE TABLE c (n INT)",
        "CREATE TRIGGER ab AFTER INSERT ON a BEGIN INSERT INTO b VALUES (NEW.n + 1); END",
        "CREATE TRIGGER bc AFTER INSERT ON b BEGIN INSERT INTO c VALUES (NEW.n * 10); END",
        // Back to the first, which is not fired again.
        "CREATE TRIGGER ca AFTER INSERT ON c BEGIN INSERT INTO a VALUES (NEW.n); DELETE FROM b WHERE n = 2; END",
        "INSERT INTO a VALUES (1), (2)",
    ]);
    assert_eq!(rows(&db, "SELECT n FROM a"), ["1", "2", "20", "30"]);
    assert_eq!(rows(&db, "SELECT n FROM b"), ["3"]);
    assert_eq!(rows(&db, "SELECT n FROM c"), ["20", "30"]);
    // Those of one table are fired in the order of their names.
    run_all(
        &mut db,
        &[
            LOG,
            "DROP TRIGGER ab",
            "CREATE TRIGGER z AFTER INSERT ON a BEGIN INSERT INTO log (what) VALUES ('z'); END",
            "CREATE TRIGGER m AFTER INSERT ON a BEGIN INSERT INTO log (what) VALUES ('m1'); \
             INSERT INTO log (what) VALUES ('m2'); END",
            "INSERT INTO a VALUES (7)",
        ],
    );
    assert_eq!(rows(&db, "SELECT what FROM log"), ["m1", "m2", "z"]);
}

#[test]
fn a_long_line_of_them_is_refused_and_not_run_out_of_stack() {
    const JOB: &str = "triggers";
    if child_job().as_deref() == Some(JOB) {
        let mut db = FerrousDB::in_memory();
        for n in 0..40 {
            run_all(&mut db, &[&format!("CREATE TABLE t{n} (a INT)")]);
        }
        for n in 0..39 {
            let next = n + 1;
            run_all(
                &mut db,
                &[&format!(
                    "CREATE TRIGGER g{n} AFTER INSERT ON t{n} WHEN NEW.a > 0 BEGIN \
                     INSERT INTO t{next} VALUES (NEW.a + 1); END"
                )],
            );
        }
        let before = db.clone();
        // On the stack that a thread has by itself.
        let handle = std::thread::spawn(move || {
            let err = db.execute("INSERT INTO t0 VALUES (1)").unwrap_err();
            assert!(
                err.to_string().contains("through more than 16 others"),
                "{err}"
            );
            assert!(db == before);
            let count = db.execute("INSERT INTO t30 VALUES (1)").unwrap();
            assert_eq!(
                count.to_string(),
                "Data inserted into table 't30' successfully"
            );
            assert_eq!(rows(&db, "SELECT a FROM t39"), ["10"]);
        });
        handle.join().unwrap();
        say("done");
        return;
    }
    let outcome = run(child(
        "a_long_line_of_them_is_refused_and_not_run_out_of_stack",
        JOB,
        None,
    ));
    assert!(outcome.finished(), "{}", outcome.describe());
}

/// They are fired when the statement has made all its changes.
#[test]
fn they_see_the_rows_as_the_statement_leaves_them() {
    let db = db(&[
        "CREATE TABLE t (n INT)",
        "CREATE TABLE sums (n INT, big INT)",
        "INSERT INTO sums VALUES (0, 0)",
        "CREATE TRIGGER x AFTER INSERT ON t BEGIN \
         UPDATE t SET n = n + 100 WHERE n < 10; UPDATE sums SET n = n + NEW.n, big = big + 1; END",
        "INSERT INTO t VALUES (1), (2), (3)",
    ]);
    // The first one changes them all, and each still has the row it is for.
    assert_eq!(rows(&db, "SELECT n FROM t"), ["101", "102", "103"]);
    assert_eq!(rows(&db, "SELECT * FROM sums"), ["6|3"]);
}

#[test]
fn what_fails_in_one_leaves_nothing_of_the_statement() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            ITEMS,
            "CREATE TABLE small (id INT PRIMARY KEY CHECK (id < 10), item INT REFERENCES items (id))",
            "CREATE INDEX by_item ON small (item)",
            "CREATE TRIGGER x AFTER INSERT ON items BEGIN \
             UPDATE items SET n = 0 WHERE id = NEW.id; INSERT INTO small VALUES (NEW.id, NEW.id); END",
            "CREATE TRIGGER y AFTER DELETE ON items BEGIN \
             DELETE FROM small WHERE item = OLD.id; INSERT INTO small VALUES (OLD.n, NULL); END",
            "INSERT INTO items VALUES (1, 'a', 5), (2, 'b', 6)",
        ],
    );
    assert_eq!(rows(&db, "SELECT * FROM small"), ["1|1", "2|2"]);
    let saved = std::fs::read(dir.db_file()).unwrap();
    refused(
        &mut db,
        &[
            (
                "INSERT INTO items VALUES (3, 'c', 1), (10, 'd', 1)",
                "CHECK constraint failed: id < 10 (in trigger 'x')",
            ),
            // What the statement itself breaks is told before.
            (
                "INSERT INTO items VALUES (1, 'a', 1)",
                "PRIMARY KEY constraint failed: id",
            ),
            (
                "INSERT INTO items VALUES (3, 'c', 1), (3, 'd', 1)",
                "PRIMARY KEY constraint failed: id",
            ),
        ],
    );
    run_all(&mut db, &["BEGIN", "INSERT INTO items VALUES (4, 'x', 0)"]);
    refused(
        &mut db,
        &[(
            "INSERT INTO items VALUES (5, 'y', 0), (12, 'z', 0)",
            "in trigger 'x'",
        )],
    );
    assert_eq!(rows(&db, "SELECT id FROM small"), ["1", "2", "4"]);
    run_all(&mut db, &["ROLLBACK"]);
    assert_eq!(rows(&db, "SELECT id FROM small"), ["1", "2"]);
    assert_eq!(std::fs::read(dir.db_file()).unwrap(), saved);
    // A row that is still pointed to when the triggers come cannot go.
    refused(
        &mut db,
        &[("DELETE FROM items", "small.item references items.id")],
    );
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn the_rows_that_foreign_keys_change_fire_them_too() {
    let mut db = db(&[
        "CREATE TABLE p (id INT PRIMARY KEY)",
        "CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p (id) ON DELETE SET NULL ON UPDATE CASCADE)",
        "CREATE TABLE d (p INT REFERENCES p (id) ON DELETE CASCADE)",
        LOG,
        "CREATE TRIGGER c_changed AFTER UPDATE OF p ON c BEGIN \
         INSERT INTO log VALUES ('c', NEW.id, CAST(OLD.p AS TEXT), CAST(NEW.p AS TEXT)); END",
        "CREATE TRIGGER d_gone AFTER DELETE ON d BEGIN INSERT INTO log (what, old) VALUES ('d', CAST(OLD.p AS TEXT)); END",
        "CREATE TRIGGER p_gone AFTER DELETE ON p BEGIN INSERT INTO log (what, id) VALUES ('p', OLD.id); END",
        "INSERT INTO p VALUES (1), (2)",
        "INSERT INTO c VALUES (10, 1), (11, 2)",
        "UPDATE p SET id = 5 WHERE id = 1",
    ]);
    run_all(
        &mut db,
        &[
            "INSERT INTO d VALUES (2), (2)",
            "DELETE FROM p WHERE id = 2",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT * FROM log"),
        [
            "c|10|1|5",
            "p|2|NULL|NULL",
            "d|NULL|2|NULL",
            "d|NULL|2|NULL",
            "c|11|2|NULL",
        ]
    );
}

#[test]
fn the_rows_that_are_edited_fire_them_too() {
    let mut db = logged();
    run_all(
        &mut db,
        &[
            "INSERT INTO items VALUES (1, 'a', 1), (2, 'b', 2)",
            "DELETE FROM log",
        ],
    );
    let name = |name: &str| HashMap::from([("name".to_string(), Some(text(name)))]);
    let edits = RowEdits {
        updates: vec![RowUpdate {
            row: 1,
            values: name("x"),
        }],
        deletes: vec![2],
        inserts: vec![HashMap::from([(
            "id".to_string(),
            Some(DataType::Integer(3)),
        )])],
    };
    db.edit_rows(&[("items", &edits)]).unwrap();
    assert_eq!(
        rows(&db, "SELECT * FROM log"),
        ["changed|1|a|x", "gone|2|b|NULL", "added|3|NULL|NULL"]
    );
    db.insert_many("items", vec![values(&[("id", DataType::Integer(4))])])
        .unwrap();
    db.update(
        "items",
        values(&[("name", text("y"))]),
        Some("id = 4".to_string()),
    )
    .unwrap();
    db.delete_from("items", Some("id = 4".to_string())).unwrap();
    assert_eq!(
        rows(&db, "SELECT * FROM log OFFSET 3"),
        ["added|4|NULL|NULL", "changed|4|NULL|y", "gone|4|y|NULL"]
    );

    // All of it or nothing.
    run_all(
        &mut db,
        &["CREATE TRIGGER no AFTER INSERT ON log WHEN NEW.id = 8 BEGIN INSERT INTO log VALUES ('x', 1 / 0, 'x', 'x'); END"],
    );
    let before = db.clone();
    let edits = RowEdits {
        inserts: vec![HashMap::from([(
            "id".to_string(),
            Some(DataType::Integer(8)),
        )])],
        ..RowEdits::default()
    };
    let err = db.edit_rows(&[("items", &edits)]).unwrap_err();
    assert!(
        matches!(&err.error, FerrousDBError::Evaluation(why) if why.contains("(in trigger 'no')")),
        "{err}"
    );
    assert!(db == before);
}

#[test]
fn those_that_make_no_sense_are_refused() {
    let mut db = db(&[
        ITEMS,
        LOG,
        "CREATE VIEW v AS SELECT id FROM items",
        "CREATE TRIGGER there AFTER INSERT ON items BEGIN DELETE FROM log; END",
    ]);
    let of = |event: &str, rest: &str| format!("CREATE TRIGGER g AFTER {event} ON items {rest}");
    let does = |body: &str| of("UPDATE", &format!("BEGIN {body}; END"));
    let cases = [
        (
            "CREATE TRIGGER there AFTER INSERT ON items BEGIN DELETE FROM log; END".to_string(),
            "Trigger 'there' already exists",
        ),
        (
            "CREATE TRIGGER g BEFORE INSERT ON items BEGIN DELETE FROM log; END".to_string(),
            "A BEFORE trigger is not supported",
        ),
        (
            "CREATE TRIGGER g INSTEAD OF INSERT ON v BEGIN DELETE FROM log; END".to_string(),
            "An INSTEAD OF trigger is not supported",
        ),
        (
            "CREATE TRIGGER g INSERT ON items BEGIN DELETE FROM log; END".to_string(),
            "A trigger that does not say AFTER",
        ),
        (
            "CREATE TEMP TRIGGER g AFTER INSERT ON items BEGIN DELETE FROM log; END".to_string(),
            "TEMP in CREATE TRIGGER",
        ),
        (
            "CREATE OR REPLACE TRIGGER g AFTER INSERT ON items BEGIN DELETE FROM log; END"
                .to_string(),
            "OR in CREATE TRIGGER",
        ),
        (
            "CREATE TRIGGER main.g AFTER INSERT ON items BEGIN DELETE FROM log; END".to_string(),
            "A schema before the name",
        ),
        (
            "CREATE TRIGGER \"\" AFTER INSERT ON items BEGIN DELETE FROM log; END".to_string(),
            "A trigger needs a name",
        ),
        (
            "CREATE TRIGGER g AFTER INSERT ON v BEGIN DELETE FROM log; END".to_string(),
            "'v' is a view, not a table",
        ),
        (
            "CREATE TRIGGER g AFTER INSERT ON nope BEGIN DELETE FROM log; END".to_string(),
            "Table 'nope' not found",
        ),
        (
            of("TRUNCATE", "BEGIN DELETE FROM log; END"),
            "Expected INSERT, UPDATE or DELETE",
        ),
        (
            of("INSERT OR UPDATE", "BEGIN DELETE FROM log; END"),
            "fired by several events",
        ),
        (
            of("UPDATE OF nope", "BEGIN DELETE FROM log; END"),
            "Column 'nope' not found",
        ),
        (
            of("UPDATE OF n, n", "BEGIN DELETE FROM log; END"),
            "Column n is listed more than once",
        ),
        (
            of("UPDATE", "FOR EACH STATEMENT BEGIN DELETE FROM log; END"),
            "FOR EACH STATEMENT",
        ),
        (
            of("UPDATE", "FOR EACH ROW EXECUTE FUNCTION f()"),
            "EXECUTE in CREATE TRIGGER",
        ),
        (
            of("UPDATE", "WHEN BEGIN DELETE FROM log; END"),
            "WHEN needs a condition",
        ),
        (
            of("UPDATE", "WHEN n > 1 BEGIN DELETE FROM log; END"),
            "Unsupported value n",
        ),
        (
            of("UPDATE", "WHEN NEW.nope > 1 BEGIN DELETE FROM log; END"),
            "Column 'NEW.nope' not found",
        ),
        (
            of("UPDATE", "WHEN NEW.name > 1 BEGIN DELETE FROM log; END"),
            "Cannot compare",
        ),
        (
            of("UPDATE", "WHEN NEW.n + 1 BEGIN DELETE FROM log; END"),
            "not a condition",
        ),
        (
            of(
                "UPDATE",
                "WHEN EXISTS (SELECT 1) BEGIN DELETE FROM log; END",
            ),
            "EXISTS",
        ),
        (
            of("INSERT", "WHEN OLD.n > 1 BEGIN DELETE FROM log; END"),
            "A trigger on INSERT has no OLD.n",
        ),
        (
            of("INSERT", "BEGIN DELETE FROM log WHERE id = OLD.id; END"),
            "A trigger on INSERT has no OLD.id",
        ),
        (
            of("DELETE", "BEGIN DELETE FROM log WHERE id = NEW.id; END"),
            "A trigger on DELETE has no NEW.id",
        ),
        (of("UPDATE", "BEGIN END"), "A trigger needs a statement"),
        (of("UPDATE", "BEGIN ; END"), "Unexpected ; in the trigger"),
        (
            of("UPDATE", "BEGIN DELETE FROM log END"),
            "Expected a ; after a statement",
        ),
        (
            of("UPDATE", "BEGIN DELETE FROM log;"),
            "Expected the END of the trigger",
        ),
        (
            of("UPDATE", "BEGIN DELETE FROM log; END extra"),
            "Unexpected extra after the trigger",
        ),
        (does("SELECT 1"), "SELECT in a trigger is not supported"),
        (
            does("SELECT RAISE(ABORT, 'no')"),
            "SELECT in a trigger is not supported",
        ),
        (does("DROP TABLE log"), "DROP in a trigger is not supported"),
        (does("BEGIN"), "BEGIN in a trigger is not supported"),
        (does("COMMIT"), "COMMIT in a trigger is not supported"),
        (
            does("INSERT INTO log SELECT 1"),
            "INSERT ... SELECT in a trigger is not supported",
        ),
        (
            does("INSERT INTO log (nope) VALUES (1)"),
            "Column 'nope' not found",
        ),
        (
            does("INSERT INTO log (id) VALUES (NEW.name)"),
            "Type mismatch for column 'id'",
        ),
        (
            does("INSERT INTO log VALUES (NEW.name)"),
            "has 4 columns but a row has 1 values",
        ),
        (
            does("INSERT INTO log (id) VALUES (NEW.rowid)"),
            "Column 'NEW.rowid' not found",
        ),
        (
            does("INSERT INTO v VALUES (1)"),
            "'v' is a view, not a table",
        ),
        (
            does("UPDATE log SET id = NEW.name"),
            "Type mismatch for column 'id'",
        ),
        (
            does("UPDATE log SET id = id + NEW.name"),
            "+ takes INTEGER or REAL",
        ),
        (does("UPDATE log SET NEW.id = 1"), "Parse error"),
        (
            does("UPDATE log SET id = 1 WHERE what = NEW.x"),
            "Column 'NEW.x' not found",
        ),
        (
            does("UPDATE log SET id = 1 WHERE what = NEW."),
            "needs a column",
        ),
        (
            does("UPDATE log SET id = 1 WHERE nope = 1"),
            "Column 'nope' not found",
        ),
        (
            does("UPDATE log SET id = 1 FROM items"),
            "A trigger can only INSERT, UPDATE and DELETE",
        ),
        (does("DELETE FROM nope"), "Table 'nope' not found"),
        (does("DELETE FROM log WHERE id = ?"), "parameter"),
        (does("DELETE FROM log WHERE what = $$x$$"), "Parse error"),
    ];
    let cases: Vec<(&str, &str)> = (cases.iter())
        .map(|(sql, words)| (sql.as_str(), *words))
        .collect();
    refused(&mut db, &cases);
    refused(
        &mut db,
        &[
            ("DROP TRIGGER nope", "Trigger 'nope' not found"),
            ("DROP TRIGGER there ON items", "ON in DROP TRIGGER"),
            ("DROP TRIGGER there CASCADE", "CASCADE in DROP TRIGGER"),
            ("DROP TRIGGER", "Expected the name of the trigger"),
            (
                "DROP TRIGGER there, other",
                "Unexpected , after DROP TRIGGER",
            ),
        ],
    );
    assert!(db
        .execute_with(
            "CREATE TRIGGER g AFTER INSERT ON items BEGIN DELETE FROM log WHERE id = ?; END",
            params![1]
        )
        .is_err());
    // What has no value with some values may have one with others.
    run_all(
        &mut db,
        &[&does(
            "UPDATE items SET n = 10 / (OLD.n - 1), name = CAST(CAST(NEW.name AS INTEGER) AS TEXT)",
        )],
    );
    let output = db.execute("DROP TRIGGER IF EXISTS nope").unwrap();
    assert_eq!(output.to_string(), "Trigger 'nope' does not exist");
    run_all(&mut db, &["drop trigger if exists there restrict;"]);
    assert!(!db.triggers.contains_key("there"));
}

/// What a trigger needs cannot be taken from it, nor come to mean another
/// thing.
#[test]
fn what_they_need_stays() {
    let mut db = db(&[
        ITEMS,
        LOG,
        "CREATE TABLE other (id INT, n INT)",
        "CREATE TRIGGER g AFTER UPDATE OF n ON items WHEN NEW.n > 1 BEGIN \
         INSERT INTO log (what, id) VALUES (NEW.name, OLD.id); END",
    ]);
    let used = "trigger 'g' uses what it has";
    refused(
        &mut db,
        &[
            ("DROP TABLE log", "Table 'log' cannot be dropped: trigger 'g' uses it"),
            ("ALTER TABLE log RENAME TO logs", used),
            ("ALTER TABLE log RENAME COLUMN what TO kind", used),
            ("ALTER TABLE log DROP COLUMN id", used),
            ("ALTER TABLE log MODIFY COLUMN id TEXT", used),
            ("ALTER TABLE items RENAME TO things", used),
            ("ALTER TABLE items RENAME COLUMN n TO m", used),
            ("ALTER TABLE items DROP COLUMN name", used),
            ("ALTER TABLE items MODIFY COLUMN name INT", used),
            // The names are there, but they are of other columns.
            ("ALTER TABLE log RENAME COLUMN what TO x, RENAME COLUMN old TO what", used),
            ("ALTER TABLE items RENAME COLUMN n TO x, RENAME COLUMN id TO n, RENAME COLUMN x TO id", used),
        ],
    );
    run_all(
        &mut db,
        &[
            "ALTER TABLE log DROP COLUMN old, ADD COLUMN more TEXT DEFAULT 'x' FIRST, MODIFY COLUMN new TEXT",
            "ALTER TABLE items ADD COLUMN extra INT, MODIFY COLUMN n INT NOT NULL",
            "ALTER TABLE other RENAME COLUMN n TO what, RENAME TO others",
            "INSERT INTO items VALUES (1, 'a', 1, NULL)",
            "UPDATE items SET n = 2",
        ],
    );
    assert_eq!(rows(&db, "SELECT * FROM log"), ["x|a|1|NULL"]);
    // Those of a table go with it.
    run_all(&mut db, &["BEGIN", "DROP TABLE items"]);
    assert!(db.triggers.is_empty());
    run_all(&mut db, &["ROLLBACK"]);
    assert!(db.triggers.contains_key("g"));
    run_all(&mut db, &["DROP TABLE items", "DROP TABLE log"]);
}

#[test]
fn they_are_written_back_and_kept_in_the_file() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE \"a t\" (\"x y\" INT, b TEXT)",
            "CREATE TRIGGER \"the one\"\nAFTER UPDATE OF \"x y\",b ON \"a t\"\n  FOR EACH ROW -- of them\n\
             WHEN (NEW.\"x y\" > 1)\nAND OLD.b <> 'it''s; END' BEGIN\n\
             UPDATE \"a t\" SET b = CASE WHEN NEW.b='x' THEN 'y''' ELSE \"b\" END /* ; */ WHERE `x y`=OLD.\"x y\";\n\
             DELETE\tFROM \"a t\" WHERE b IS NULL;\nEND;",
            "create trigger plain after insert on \"a t\" begin delete from \"a t\" where b = new . b; end",
        ],
    );
    let expected = [
        (
            "the one",
            "CREATE TRIGGER \"the one\" AFTER UPDATE OF \"x y\", b ON \"a t\" FOR EACH ROW WHEN (NEW.\"x y\" > 1) \
             AND OLD.b <> 'it''s; END' BEGIN UPDATE \"a t\" SET b = CASE WHEN NEW.b='x' THEN 'y''' ELSE \"b\" END \
             WHERE \"x y\"=OLD.\"x y\"; DELETE FROM \"a t\" WHERE b IS NULL; END",
        ),
        (
            "plain",
            "CREATE TRIGGER plain AFTER INSERT ON \"a t\" FOR EACH ROW BEGIN delete from \"a t\" where b = new . \
             b; END",
        ),
    ];
    let saved = db.to_bytes().unwrap();
    drop(db);
    assert_eq!(std::fs::read(dir.db_file()).unwrap(), saved);
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(db.to_bytes().unwrap(), saved);
    let mut copy = FerrousDB::in_memory();
    run_all(&mut copy, &["CREATE TABLE \"a t\" (\"x y\" INT, b TEXT)"]);
    for (name, sql) in expected {
        assert_eq!(db.triggers[name].to_sql(), sql);
        run_all(&mut copy, &[sql]);
    }
    assert_eq!(copy.triggers, db.triggers);
    run_all(
        &mut db,
        &["INSERT INTO \"a t\" VALUES (5, 'gone'), (6, NULL)"],
    );
    assert_eq!(rows(&db, "SELECT * FROM \"a t\""), ["6|NULL"]);

    // One that can no longer be fired is told, and is in nobody's way until it
    // would be.
    let trigger = db.triggers.get_mut("plain").unwrap();
    trigger.body = vec!["DELETE FROM nope".to_string()];
    let problems = db.check_integrity().problems;
    assert!(
        matches!(&problems[..], [one] if matches!(&one.fault, Fault::UnsoundTrigger(name, why)
            if name == "plain" && why.contains("nope"))),
        "{problems:?}"
    );
    refused(
        &mut db,
        &[(
            "INSERT INTO \"a t\" VALUES (1, 'x')",
            "Table 'nope' not found",
        )],
    );
    run_all(&mut db, &["DELETE FROM \"a t\"", "DROP TRIGGER plain"]);

    for at in 0..saved.len() {
        let mut damaged = saved.clone();
        damaged[at] ^= 4;
        assert!(FerrousDB::from_bytes(&damaged).is_err(), "byte {at}");
    }
    // A database without any is what it always was.
    let mut plain = self::db(&["CREATE TABLE t (a INT)"]);
    let before = plain.to_bytes().unwrap();
    run_all(
        &mut plain,
        &[
            "CREATE TRIGGER g AFTER INSERT ON t BEGIN DELETE FROM t; END",
            "DROP TRIGGER g",
        ],
    );
    assert_eq!(plain.to_bytes().unwrap(), before);
}

#[test]
fn the_library_makes_them() {
    let mut db = db(&[ITEMS, LOG]);
    let trigger = Trigger {
        name: "g".to_string(),
        table: "items".to_string(),
        event: TriggerEvent::Update(vec!["n".to_string()]),
        condition: None,
        body: vec!["INSERT INTO log (id) VALUES (NEW.n)".to_string()],
    };
    db.create_trigger(trigger.clone()).unwrap();
    assert_eq!(
        trigger.header(),
        "CREATE TRIGGER g AFTER UPDATE OF n ON items FOR EACH ROW"
    );
    assert!(db.create_trigger(trigger.clone()).is_err());
    let wrong = Trigger {
        name: "h".to_string(),
        body: vec!["SELECT 1".to_string()],
        ..trigger
    };
    assert!(db.create_trigger(wrong).is_err());
    run_all(
        &mut db,
        &[
            "INSERT INTO items VALUES (1, 'a', 1)",
            "UPDATE items SET n = 8",
        ],
    );
    assert_eq!(rows(&db, "SELECT id FROM log"), ["8"]);
    db.drop_trigger("g").unwrap();
    assert!(db.drop_trigger("g").is_err());
}

/// A trigger per row finds its row by reading them all, but nothing else is
/// done for each of them that takes as long.
#[test]
fn many_rows_fire_them_in_a_reasonable_time() {
    let mut db = db(&[
        "CREATE TABLE t (id INT PRIMARY KEY, up INT REFERENCES t (id) ON UPDATE CASCADE, v INT DEFAULT 0)",
        "CREATE TRIGGER g AFTER UPDATE ON t WHEN NEW.v = OLD.v BEGIN \
         UPDATE t SET v = OLD.v + 1 WHERE id = NEW.id; END",
    ]);
    let count = 1_000;
    let values: Vec<String> = (0..count).map(|id| format!("({id}, 0)")).collect();
    let started = std::time::Instant::now();
    run_all(
        &mut db,
        &[
            &format!("INSERT INTO t (id, up) VALUES {}", values.join(", ")),
            "UPDATE t SET up = up",
        ],
    );
    assert_eq!(rows(&db, "SELECT DISTINCT v FROM t"), ["1"]);
    assert!(started.elapsed() < std::time::Duration::from_secs(60));
}

/// Whatever a statement and its triggers did before one of them failed is
/// undone, in all the tables.
#[test]
fn random_statements_that_fail_leave_no_trace() {
    let mut random = Rng::new(common::seed(0x0dd0_1234_5678_9abc));
    for _ in 0..common::rounds(4) {
        let dir = TempDir::new();
        let mut db = FerrousDB::open(dir.db_file()).unwrap();
        run_all(
            &mut db,
            &[
                "CREATE TABLE p (id INT PRIMARY KEY, n INT CHECK (n < 30))",
                "CREATE TABLE c (id INT, p INT REFERENCES p (id) ON DELETE CASCADE ON UPDATE CASCADE, \
                 big INT AS (p * 10) VIRTUAL, UNIQUE (id, p))",
                "CREATE TABLE total (n INT CHECK (n BETWEEN -40 AND 60))",
                "CREATE INDEX i ON c ((100 / (id - 3)), p DESC)",
                "CREATE INDEX j ON p (n) WHERE id > 4",
                "INSERT INTO total VALUES (0)",
                "CREATE TRIGGER a AFTER INSERT ON p BEGIN \
                 INSERT INTO c (id, p) VALUES (NEW.n, NEW.id); UPDATE total SET n = n + NEW.n; END",
                "CREATE TRIGGER b AFTER DELETE ON c BEGIN UPDATE total SET n = n - 5; END",
                "CREATE TRIGGER d AFTER UPDATE OF p ON c WHEN NEW.p > 6 BEGIN \
                 UPDATE p SET n = n + 10 WHERE id = NEW.p; INSERT INTO c VALUES (OLD.p, NULL, DEFAULT); END",
            ],
        );
        let (mut done, mut failed) = (0, 0);
        for _ in 0..150 {
            let (x, y) = (random.below(10), random.below(12));
            let sql = match random.below(6) {
                0 | 1 => format!("INSERT INTO p VALUES ({x}, {y}), ({}, {x})", x + 10),
                2 => format!("INSERT INTO c (id, p) VALUES ({x}, {y})"),
                3 => format!("UPDATE p SET id = {x} WHERE id = {y}"),
                4 => format!("DELETE FROM p WHERE n > {x} AND id <> {y}"),
                _ => format!("UPDATE c SET id = id + 1, p = {x} WHERE id < {y}"),
            };
            let before = db.clone();
            let saved = std::fs::read(dir.db_file()).unwrap();
            match db.execute(&sql) {
                Ok(_) => done += 1,
                Err(_) => {
                    failed += 1;
                    assert!(db == before, "{sql}");
                    assert_eq!(std::fs::read(dir.db_file()).unwrap(), saved, "{sql}");
                }
            }
            let found = db.check_integrity();
            assert!(found.problems.is_empty(), "{sql}: {:?}", found.problems);
        }
        assert!(done > 10 && failed > 10, "{done} done, {failed} failed");
        let saved = db.to_bytes().unwrap();
        drop(db);
        assert!(FerrousDB::open(dir.db_file()).unwrap().to_bytes().unwrap() == saved);
    }
}
