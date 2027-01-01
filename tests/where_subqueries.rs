//! `UPDATE` and `DELETE` whose `WHERE` has a subquery: they change the rows
//! that a `SELECT` with the same `WHERE` gives, in both engines, and what the
//! subqueries read is what there was before any row was changed.

mod common;

use common::{rounds, seed, Rng, TempDir};
use ferrous_db::{
    params, Connection, DataType, Database, ExecutionLimits, FerrousDB, FerrousDBError, Output,
    PageResult, Param, ResultSet,
};

/// The same database in memory and in pages.
struct Both {
    memory: FerrousDB,
    paged: Connection,
}

impl Both {
    fn new(statements: &[&str]) -> Self {
        let mut both = Both {
            memory: FerrousDB::in_memory(),
            paged: Database::in_memory().connect(),
        };
        for sql in statements {
            both.run(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
        }
        both
    }

    /// Runs a statement in both, which have to do the same. Gives how many
    /// rows it changed.
    fn run(&mut self, sql: &str) -> Result<usize, String> {
        self.run_with(sql, params![])
    }

    fn run_with(&mut self, sql: &str, values: Vec<Param>) -> Result<usize, String> {
        let changed = |output: Result<Output, FerrousDBError>| match output {
            Ok(Output::Affected { rows, .. }) => Ok(rows),
            Ok(_) => Ok(0),
            Err(err) => Err(err.to_string()),
        };
        let memory = changed(self.memory.execute_with(sql, values.clone()));
        let paged = changed(self.paged.execute_with(sql, values));
        assert_eq!(memory, paged, "{sql}");
        memory
    }

    /// The rows of a query, which are the same in both.
    fn rows(&self, sql: &str) -> Vec<String> {
        self.rows_with(sql, params![])
    }

    fn rows_with(&self, sql: &str, values: Vec<Param>) -> Vec<String> {
        let memory = self.memory.query_with(sql, values.clone());
        let memory = written(memory.unwrap_or_else(|err| panic!("{sql}: {err}")));
        let paged = self.paged.query_with(sql, values);
        let paged = written(paged.unwrap_or_else(|err| panic!("{sql}: {err}")));
        assert_eq!(memory, paged, "{sql}");
        memory
    }
}

/// Each row as `1|text|NULL`.
fn written(found: ResultSet) -> Vec<String> {
    let value = |value: Option<DataType>| match value {
        Some(DataType::Text(text)) => text,
        Some(value) => value.to_string(),
        None => "NULL".to_string(),
    };
    let rows = found.rows.into_iter();
    rows.map(|row| row.into_iter().map(value).collect::<Vec<_>>().join("|"))
        .collect()
}

/// Alerts, and what was sent about them.
fn alerts() -> Both {
    Both::new(&[
        "CREATE TABLE a (id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL)",
        "CREATE TABLE n (id INTEGER PRIMARY KEY AUTOINCREMENT, alert_id INTEGER REFERENCES a(id))",
        "INSERT INTO a (kind) VALUES ('old'), ('other'), ('old')",
        "INSERT INTO n (alert_id) VALUES (1), (2), (NULL), (3), (2)",
    ])
}

/// What issue 17 asks for: the rows of a child table that belong to a set of
/// rows of its parent, in one statement.
#[test]
fn the_rows_of_a_set_of_parents_are_deleted_or_let_go() {
    let mut db = alerts();
    assert!(db.run("DELETE FROM a WHERE kind = 'old'").is_err());
    let children = "DELETE FROM n WHERE alert_id IN (SELECT id FROM a WHERE kind = 'old')";
    assert_eq!(db.run(children), Ok(2));
    assert_eq!(
        db.rows("SELECT id, alert_id FROM n"),
        ["2|2", "3|NULL", "5|2"]
    );
    assert_eq!(db.run("DELETE FROM a WHERE kind = 'old'"), Ok(2));

    let mut db = alerts();
    let let_go = "UPDATE n SET alert_id = NULL \
                  WHERE alert_id IN (SELECT id FROM a WHERE kind = 'old')";
    assert_eq!(db.run(let_go), Ok(2));
    assert_eq!(
        db.rows("SELECT id, alert_id FROM n"),
        ["1|NULL", "2|2", "3|NULL", "4|NULL", "5|2"]
    );
    assert_eq!(db.run("DELETE FROM a WHERE kind = 'old'"), Ok(2));
}

/// Every place of a `WHERE` that a subquery can be in, with the rows of `n`
/// that are left.
#[test]
fn a_subquery_is_read_where_a_select_reads_it() {
    for (condition, left) in [
        (
            "alert_id NOT IN (SELECT id FROM a WHERE kind = 'old')",
            "1 3 4",
        ),
        // Nothing is known of what is not in a list with a NULL.
        ("id NOT IN (SELECT alert_id FROM n)", "1 2 3 4 5"),
        ("id IN (SELECT id FROM a WHERE kind = 'none')", "1 2 3 4 5"),
        ("id NOT IN (SELECT id FROM a WHERE kind = 'none')", ""),
        ("EXISTS (SELECT 1 FROM a WHERE kind = 'none')", "1 2 3 4 5"),
        ("NOT EXISTS (SELECT 1 FROM a WHERE kind = 'none')", ""),
        (
            "EXISTS (SELECT 1 FROM a WHERE a.id = n.alert_id AND a.kind = 'old')",
            "2 3 5",
        ),
        (
            "NOT EXISTS (SELECT 1 FROM a WHERE a.id = n.alert_id)",
            "1 2 4 5",
        ),
        ("id = (SELECT MAX(id) FROM a)", "1 2 4 5"),
        (
            "id > (SELECT MAX(id) FROM a WHERE kind = 'none')",
            "1 2 3 4 5",
        ),
        (
            "(SELECT kind FROM a WHERE a.id = n.alert_id) = 'other'",
            "1 3 4",
        ),
        (
            "(SELECT COUNT(*) FROM n AS o WHERE o.alert_id = n.alert_id) > 1",
            "1 3 4",
        ),
        (
            "id BETWEEN (SELECT MIN(id) FROM a) + 1 AND (SELECT MAX(id) FROM a)",
            "1 4 5",
        ),
        (
            "(SELECT kind FROM a WHERE a.id = n.alert_id) LIKE 'o%d'",
            "2 3 5",
        ),
        (
            "CAST(id AS TEXT) || 'x' IN (SELECT CAST(id AS TEXT) || 'x' FROM a WHERE id < 3)",
            "3 4 5",
        ),
        (
            "CASE WHEN id IN (SELECT id FROM a) THEN id = 2 ELSE id = 4 END",
            "1 3 5",
        ),
        (
            "SUBSTR((SELECT kind FROM a WHERE a.id = n.alert_id), 1, 2) = 'ot'",
            "1 3 4",
        ),
        (
            "id = 1 OR alert_id IN (SELECT id FROM a WHERE kind = 'other')",
            "3 4",
        ),
        (
            "id > 1 AND alert_id IN (SELECT id FROM a WHERE kind = 'old')",
            "1 2 3 5",
        ),
        (
            "alert_id IN (SELECT id FROM a WHERE kind IN (SELECT kind FROM a WHERE id = 1))",
            "2 3 5",
        ),
        (
            "alert_id IN (WITH old AS (SELECT id FROM a WHERE kind = 'old') SELECT id FROM old)",
            "2 3 5",
        ),
        (
            "alert_id IN (SELECT id FROM a WHERE id = 1 UNION SELECT id FROM a WHERE id = 3)",
            "2 3 5",
        ),
        ("id IN (SELECT id FROM n ORDER BY id DESC LIMIT 2)", "1 2 3"),
        (
            "id IN (SELECT id FROM (SELECT id, ROW_NUMBER() OVER (ORDER BY id DESC) AS at FROM n) \
             AS w WHERE at > 2)",
            "4 5",
        ),
        (
            "alert_id IN (SELECT a.id FROM a JOIN n AS o ON o.alert_id = a.id WHERE o.id = 5)",
            "1 3 4",
        ),
    ] {
        let mut db = alerts();
        let given = db.rows(&format!("SELECT id FROM n WHERE {condition}"));
        let deleted = db.run(&format!("DELETE FROM n WHERE {condition}"));
        assert_eq!(deleted, Ok(given.len()), "{condition}");
        assert_eq!(db.rows("SELECT id FROM n").join(" "), left, "{condition}");

        let mut db = alerts();
        let updated = db.run(&format!("UPDATE n SET alert_id = NULL WHERE {condition}"));
        assert_eq!(updated, Ok(given.len()), "{condition}");
        let expected = ["1|1", "2|2", "3|NULL", "4|3", "5|2"].map(|before| {
            let (id, _) = before.split_once('|').unwrap();
            match left.split(' ').any(|left| left == id) {
                true => before.to_string(),
                false => format!("{id}|NULL"),
            }
        });
        assert_eq!(
            db.rows("SELECT id, alert_id FROM n"),
            expected,
            "{condition}"
        );
    }
}

/// A statement that reads the table it changes sees it as it was before.
#[test]
fn the_rows_are_chosen_before_any_is_changed() {
    let mut db = Both::new(&[
        "CREATE TABLE t (id INT PRIMARY KEY, v INT)",
        "INSERT INTO t VALUES (1, 5), (2, 4), (3, 3), (4, 2), (5, 1)",
    ]);
    // Taking the greatest away does not make the next one the greatest.
    let sql = "DELETE FROM t WHERE v = (SELECT MAX(v) FROM t)";
    assert_eq!(db.run(sql), Ok(1));
    let sql = "UPDATE t SET v = v + 10 WHERE NOT EXISTS (SELECT 1 FROM t AS o WHERE o.v > t.v)";
    assert_eq!(db.run(sql), Ok(1));
    let sql = "UPDATE t SET v = 0 WHERE v < (SELECT AVG(v) FROM t)";
    assert_eq!(db.run(sql), Ok(3));
    assert_eq!(
        db.rows("SELECT id, v FROM t"),
        ["2|14", "3|0", "4|0", "5|0"]
    );
}

/// The rows left of each value are the first ones, told by their row ids.
#[test]
fn repeated_rows_are_taken_away_by_their_row_id() {
    let start = [
        "CREATE TABLE t (name TEXT, v INT)",
        "INSERT INTO t VALUES ('x', 0), ('a', 1), ('a', 2), ('b', 3), ('a', 4), ('b', 5)",
        "DELETE FROM t WHERE name = 'x'",
    ];
    for condition in [
        "rowid NOT IN (SELECT MIN(rowid) FROM t GROUP BY name)",
        "EXISTS (SELECT 1 FROM t AS o WHERE o.name = t.name AND o.rowid < t.rowid)",
        "rowid > (SELECT MIN(o.rowid) FROM t AS o WHERE o.name = t.name)",
    ] {
        let mut db = Both::new(&start);
        let sql = format!("DELETE FROM t WHERE {condition}");
        assert_eq!(db.run(&sql), Ok(3), "{sql}");
        assert_eq!(
            db.rows("SELECT rowid, name, v FROM t"),
            ["2|a|1", "4|b|3"],
            "{sql}"
        );
    }
}

/// A table may call a column of its own `rowid`, which is then not the id of
/// the row.
#[test]
fn a_column_called_rowid_is_not_taken_for_the_id_of_the_row() {
    let mut db = Both::new(&[
        "CREATE TABLE t (rowid TEXT, v INT)",
        "INSERT INTO t VALUES ('c', 1), ('a', 2), ('b', 3)",
        "CREATE TABLE o (name TEXT, v INT)",
        "INSERT INTO o VALUES ('a', 2), ('b', 9)",
    ]);
    let sql = "DELETE FROM t WHERE EXISTS (SELECT 1 FROM o WHERE o.name = t.rowid AND o.v = t.v)";
    assert_eq!(db.run(sql), Ok(1));
    assert_eq!(db.rows("SELECT rowid, v FROM t"), ["c|1", "b|3"]);
    let sql = "UPDATE t SET v = 0 WHERE rowid IN (SELECT name FROM o)";
    assert_eq!(db.run(sql), Ok(1));
    assert_eq!(db.rows("SELECT rowid, v FROM t"), ["c|1", "b|0"]);
}

/// The row id beside a subquery that reads the row is that of the row, in a
/// `SELECT` too.
#[test]
fn a_select_gives_the_row_ids_of_its_table_beside_a_correlated_subquery() {
    let db = Both::new(&[
        "CREATE TABLE t (id INT, v INT)",
        "INSERT INTO t VALUES (10, 1), (20, 2), (30, 3)",
        "CREATE TABLE o (id INT, v INT)",
        "INSERT INTO o VALUES (1, 2), (2, 3)",
        "CREATE VIEW shown AS SELECT id, v FROM t",
    ]);
    for sql in [
        // Run once for all the rows, and once for each.
        "SELECT rowid, id FROM t WHERE EXISTS (SELECT 1 FROM o WHERE o.v = t.v)",
        "SELECT rowid, id FROM t WHERE EXISTS (SELECT 1 FROM o WHERE o.v + 0 = t.v)",
        "SELECT rowid, id FROM t WHERE EXISTS (SELECT 1 FROM o WHERE o.id + 1 = t.rowid)",
    ] {
        assert_eq!(db.rows(sql), ["2|20", "3|30"], "{sql}");
    }
    // A view has none.
    let sql = "SELECT rowid FROM shown WHERE EXISTS (SELECT 1 FROM o WHERE o.v = shown.v)";
    assert!(db.memory.query(sql).is_err());
    assert!(db.paged.query(sql).is_err());
}

/// Values that end a text early if they are written back without care.
const HOSTILE: [&str; 10] = [
    "a",
    "it's",
    "a''b",
    "'",
    "''",
    "\\",
    "\\'",
    "x\\' OR 1=1 --",
    "x\\') OR 1=1 --",
    "'' OR 1=1 --",
];

/// The value of a parameter is a value, and a text means what is written,
/// wherever a query is kept as text until it runs.
#[test]
fn a_text_is_never_read_as_sql() {
    let mut db = Both::new(&[
        "CREATE TABLE t (id INT, name TEXT)",
        "CREATE TABLE o (name TEXT)",
    ]);
    for (id, name) in HOSTILE.iter().enumerate() {
        let values = params![id as i64, *name];
        assert_eq!(db.run_with("INSERT INTO t VALUES (?, ?)", values), Ok(1));
    }
    let quoted = |text: &str| format!("'{}'", text.replace('\'', "''"));
    for (id, name) in HOSTILE.iter().enumerate() {
        let one = [id.to_string()];
        for sql in [
            "SELECT id FROM t WHERE name = ? UNION SELECT id FROM t WHERE id < 0",
            "SELECT id FROM t WHERE name IN (SELECT name FROM t WHERE name = ?)",
            "SELECT id FROM t WHERE EXISTS (SELECT 1 FROM t AS o WHERE o.id = t.id AND o.name = ?)",
            "WITH w AS (SELECT * FROM t WHERE name = ?) SELECT id FROM w",
            "SELECT id FROM (SELECT * FROM t WHERE CASE WHEN id < 0 THEN 1 = 2 ELSE name = ? END) \
             AS w",
        ] {
            assert_eq!(db.rows_with(sql, params![*name]), one, "{sql}: {name:?}");
            let sql = sql.replace('?', &quoted(name));
            assert_eq!(db.rows(&sql), one, "{sql}");
        }

        // Each is undone, so that the next has the same rows.
        for sql in [
            "DELETE FROM t WHERE name IN (SELECT name FROM t WHERE name = ?)",
            "UPDATE t SET name = 'z' WHERE name IN (SELECT name FROM t WHERE name = ?)",
            "UPDATE t SET name = ?1 || '!' FROM (SELECT 1 AS one) AS w WHERE t.name = ?1",
        ] {
            db.run("BEGIN").unwrap();
            let changed = db.run_with(sql, params![*name]);
            assert_eq!(changed, Ok(1), "{sql}: {name:?}");
            let left = format!("SELECT COUNT(*) FROM t WHERE name = {}", quoted(name));
            assert_eq!(db.rows(&left), ["0"], "{sql}: {name:?}");
            db.run("ROLLBACK").unwrap();
        }
        let sql = "INSERT INTO o SELECT name FROM t WHERE name = ? \
                   UNION SELECT name FROM t WHERE id < 0";
        assert_eq!(db.run_with(sql, params![*name]), Ok(1), "{name:?}");
    }
    assert_eq!(db.rows("SELECT name FROM o"), HOSTILE);
}

/// A number that is given to a parameter keeps its sign, also after a minus.
#[test]
fn a_negative_parameter_after_a_minus_is_not_a_comment() {
    let mut db = Both::new(&[
        "CREATE TABLE t (id INT)",
        "INSERT INTO t VALUES (-5), (5), (7)",
    ]);
    let sql = "DELETE FROM t WHERE id IN (SELECT id FROM t WHERE id = -?) AND id > 0";
    assert_eq!(db.run_with(sql, params![-5]), Ok(1));
    assert_eq!(db.rows("SELECT id FROM t"), ["-5", "7"]);
    let sql = "DELETE FROM t WHERE id IN (SELECT id FROM t WHERE id = ?)";
    assert_eq!(db.run_with(sql, params![-5]), Ok(1));
    assert_eq!(db.rows("SELECT id FROM t"), ["7"]);
}

/// A statement that is read once and run many times has its values in the
/// subquery each time.
#[test]
fn a_prepared_statement_takes_new_values_in_its_subquery() {
    let mut db = alerts();
    let sql = "DELETE FROM n WHERE alert_id IN (SELECT id FROM a WHERE kind = ? AND id > ?)";
    let memory = db.memory.prepare(sql).unwrap();
    let paged = db.paged.prepare(sql).unwrap();
    for (values, left) in [
        (params!["old", 1], "1 2 3 5"),
        (params!["it's", 0], "1 2 3 5"),
        (params!["other", 0], "1 3"),
        (params!["old", 0], "3"),
    ] {
        memory.execute(&mut db.memory, values.clone()).unwrap();
        paged.execute_on(&mut db.paged, values).unwrap();
        assert_eq!(db.rows("SELECT id FROM n").join(" "), left);
    }
}

/// So has an `UPDATE ... FROM`, in every part of it.
#[test]
fn a_prepared_update_from_takes_new_values() {
    let mut db = alerts();
    let sql = "UPDATE a SET kind = ? FROM (SELECT alert_id FROM n WHERE id > ?) AS w \
               WHERE w.alert_id = a.id AND a.kind = ?";
    let memory = db.memory.prepare(sql).unwrap();
    let paged = db.paged.prepare(sql).unwrap();
    for (values, kinds) in [
        (params!["it's", 1, "old"], ["old", "other", "it's"]),
        (
            params!["x\\' OR 1=1 --", 0, "none"],
            ["old", "other", "it's"],
        ),
        (params!["x\\' --", 0, "old"], ["x\\' --", "other", "it's"]),
    ] {
        memory.execute(&mut db.memory, values.clone()).unwrap();
        paged.execute_on(&mut db.paged, values).unwrap();
        assert_eq!(db.rows("SELECT kind FROM a"), kinds);
    }
    let sql = "UPDATE a SET kind = 'z' FROM n WHERE n.alert_id = a.id AND a.id = 1 \
               RETURNING id, ? AS given";
    let paged = db.paged.prepare(sql).unwrap();
    for given in ["a", "it's"] {
        match paged.execute_on(&mut db.paged, params![given]).unwrap() {
            Output::Rows(rows) => assert_eq!(written(rows), [format!("1|{given}")]),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn returning_gives_the_rows_that_a_subquery_chose() {
    let mut db = alerts().paged;
    let mut rows = |sql: &str| match db.execute(sql) {
        Ok(Output::Rows(rows)) => written(rows),
        other => panic!("{sql}: {other:?}"),
    };
    let sql = "UPDATE n SET alert_id = 2 WHERE alert_id IN (SELECT id FROM a WHERE kind = 'old') \
               RETURNING id, alert_id";
    assert_eq!(rows(sql), ["1|2", "4|2"]);
    let sql = "DELETE FROM n WHERE NOT EXISTS (SELECT 1 FROM a WHERE a.id = n.alert_id) \
               RETURNING id";
    assert_eq!(rows(sql), ["3"]);
    let sql = "DELETE FROM n WHERE id IN (SELECT id FROM n ORDER BY id LIMIT 2) RETURNING id";
    assert_eq!(rows(sql), ["1", "2"]);
}

/// The subquery reads what the open transaction has written, and what is
/// undone is as it was.
#[test]
fn a_subquery_reads_its_own_transaction() {
    let mut db = alerts();
    db.run("BEGIN").unwrap();
    db.run("INSERT INTO a VALUES (7, 'new')").unwrap();
    db.run("INSERT INTO n VALUES (9, 7)").unwrap();
    let sql = "DELETE FROM n WHERE alert_id IN (SELECT id FROM a WHERE kind = 'new')";
    assert_eq!(db.run(sql), Ok(1));
    db.run("ROLLBACK").unwrap();
    assert_eq!(db.run(sql), Ok(0));
    assert_eq!(db.rows("SELECT COUNT(*) FROM n"), ["5"]);
}

/// A statement that fails changes nothing: neither when the subquery fails,
/// nor when the change is refused after it.
#[test]
fn a_statement_that_fails_changes_nothing() {
    let mut db = alerts();
    for (sql, why) in [
        (
            "DELETE FROM a WHERE id IN (SELECT alert_id FROM n)",
            "references",
        ),
        (
            "DELETE FROM n WHERE id = (SELECT id FROM a)",
            "more than one row",
        ),
        (
            "DELETE FROM n WHERE id IN (SELECT id, kind FROM a)",
            "exactly 1 column",
        ),
        (
            "DELETE FROM n WHERE id IN (SELECT id FROM missing)",
            "missing",
        ),
        (
            "DELETE FROM n WHERE id IN (SELECT nothing FROM a)",
            "nothing",
        ),
        (
            "DELETE FROM n WHERE nothing IN (SELECT id FROM a)",
            "nothing",
        ),
        (
            "DELETE FROM missing WHERE id IN (SELECT id FROM a)",
            "missing",
        ),
        (
            "DELETE FROM n WHERE alert_id IN (SELECT kind FROM a)",
            "Type mismatch",
        ),
        ("UPDATE n SET id = 1 WHERE id IN (SELECT id FROM a)", "id"),
    ] {
        let err = db.run(sql).unwrap_err();
        assert!(err.contains(why), "{sql}: {err}");
        assert_eq!(
            db.rows("SELECT id, alert_id FROM n"),
            ["1|1", "2|2", "3|NULL", "4|3", "5|2"],
            "{sql}"
        );
        assert_eq!(db.rows("SELECT COUNT(*) FROM a"), ["3"], "{sql}");
    }
}

/// What cannot be carried out is refused, and never left out.
#[test]
fn what_is_not_supported_in_or_beside_a_subquery_is_refused() {
    let mut db = alerts();
    for (sql, why) in [
        (
            "DELETE FROM n WHERE id IN (SELECT id FROM a FETCH FIRST 1 ROWS ONLY)",
            "FETCH",
        ),
        (
            "DELETE FROM n WHERE id IN (SELECT id FROM a FOR UPDATE)",
            "FOR UPDATE",
        ),
        (
            "DELETE FROM n WHERE EXISTS (SELECT 1 FROM a WHERE a.id IN \
             (SELECT id FROM a FETCH FIRST 1 ROWS ONLY))",
            "FETCH",
        ),
        (
            "DELETE FROM n WHERE n.id = 1 AND id IN (SELECT id FROM a)",
            "without its table",
        ),
        (
            "DELETE FROM n WHERE id SIMILAR TO 'x' AND id IN (SELECT id FROM a)",
            "SIMILAR",
        ),
        (
            "DELETE FROM n WHERE COUNT(*) = 1 AND id IN (SELECT id FROM a)",
            "COUNT",
        ),
        (
            "UPDATE n SET alert_id = (SELECT MAX(id) FROM a)",
            "Subqueries are not supported",
        ),
        (
            "UPDATE n SET alert_id = (SELECT MAX(id) FROM a) WHERE id IN (SELECT id FROM a)",
            "Subqueries are not supported",
        ),
        (
            "CREATE TRIGGER gone AFTER DELETE ON a BEGIN \
             DELETE FROM n WHERE alert_id IN (SELECT id FROM a); END",
            "subquery in a trigger",
        ),
        (
            "CREATE TRIGGER gone AFTER DELETE ON a BEGIN \
             UPDATE n SET alert_id = NULL WHERE alert_id IN (SELECT id FROM a); END",
            "subquery in a trigger",
        ),
        (
            "CREATE TABLE c (a INT CHECK (a IN (SELECT id FROM a)))",
            "IN (SELECT id FROM a)",
        ),
    ] {
        let err = db.run(sql).unwrap_err();
        assert!(err.contains(why), "{sql}: {err}");
    }
    assert_eq!(db.rows("SELECT COUNT(*) FROM n"), ["5"]);
    // The same clauses, in the subquery of a SELECT.
    for sql in [
        "SELECT id FROM n WHERE id IN (SELECT id FROM a FETCH FIRST 1 ROWS ONLY)",
        "SELECT id FROM n WHERE id IN (SELECT id FROM a FOR UPDATE)",
        "SELECT (SELECT id FROM a FETCH FIRST 1 ROWS ONLY) FROM n",
        "SELECT kind FROM a GROUP BY kind \
         HAVING kind IN (SELECT kind FROM a FETCH FIRST 1 ROWS ONLY)",
    ] {
        assert!(db.memory.query(sql).is_err(), "{sql}");
        assert!(db.paged.query(sql).is_err(), "{sql}");
    }
}

/// What a connection does not allow is not allowed with a subquery either,
/// which is one more `WHERE`.
#[test]
fn limits_and_previews_hold_with_a_subquery() {
    let sql = "DELETE FROM n WHERE alert_id IN (SELECT id FROM a WHERE kind = 'old')";
    let count = |db: &Connection| written(db.query("SELECT COUNT(*) FROM n").unwrap());

    let mut db = alerts().paged;
    assert_eq!(db.preview(sql).unwrap().rows_affected, 2);
    assert_eq!(count(&db), ["5"]);

    db.set_limits(ExecutionLimits {
        allow_write: false,
        ..ExecutionLimits::default()
    });
    assert!(db.execute(sql).is_err());
    db.set_limits(ExecutionLimits {
        max_rows_affected: Some(1),
        ..ExecutionLimits::default()
    });
    assert!(db.execute(sql).is_err());
    assert_eq!(count(&db), ["5"]);
    db.set_limits(ExecutionLimits {
        max_rows_affected: Some(2),
        allow_unfiltered_write: false,
        ..ExecutionLimits::default()
    });
    db.execute(sql).unwrap();
    assert_eq!(count(&db), ["3"]);
}

/// Triggers fire and foreign keys follow for the rows that a subquery chose.
#[test]
fn triggers_and_cascades_follow_the_rows_chosen() {
    let mut db = Both::new(&[
        "CREATE TABLE p (id INT PRIMARY KEY, kind TEXT)",
        "CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p(id) ON DELETE CASCADE)",
        "CREATE TABLE gone (what TEXT, id INT)",
        "CREATE TRIGGER p_gone AFTER DELETE ON p BEGIN INSERT INTO gone VALUES ('p', OLD.id); END",
        "CREATE TRIGGER c_gone AFTER DELETE ON c BEGIN INSERT INTO gone VALUES ('c', OLD.id); END",
        "INSERT INTO p VALUES (1, 'x'), (2, 'y'), (3, 'x')",
        "INSERT INTO c VALUES (1, 1), (2, 2), (3, 3), (4, 3)",
    ]);
    let sql = "DELETE FROM p WHERE id IN (SELECT p FROM c GROUP BY p HAVING COUNT(*) > 1)";
    assert_eq!(db.run(sql), Ok(1));
    let sql = "SELECT what, id FROM gone ORDER BY what, id";
    assert_eq!(db.rows(sql), ["c|3", "c|4", "p|3"]);
    assert_eq!(db.rows("SELECT id FROM c"), ["1", "2"]);
}

/// The text of a condition is also given to the engine by itself.
#[test]
fn the_methods_that_take_a_condition_take_one_with_a_subquery() {
    let mut db = alerts().memory;
    let old = "alert_id in (select id from a where kind = 'old')";
    let all = "exists (select 1 from a where a.id = n.alert_id)";
    for (condition, found) in [(old, [4, 1]), (all, [5, 4])] {
        let by_id = Some(("id".to_string(), false));
        let page = db.get_page_where("n", Some(condition), 1, 2, None, by_id);
        let Ok(PageResult::Page(rows)) = page else {
            panic!("{condition}");
        };
        assert_eq!(rows.iter().map(|row| row.id).collect::<Vec<_>>(), found);
    }
    let mut delete = |condition: &str| db.delete_from("n", Some(condition.to_string()));
    assert_eq!(delete(old).unwrap(), 2);
    assert_eq!(delete(all).unwrap(), 2);
    assert!(delete("id in (select").is_err());
    assert!(delete("id in (select id from a) id").is_err());
}

/// On a file, after it is closed and opened again.
#[test]
fn a_database_on_disk_keeps_what_a_subquery_changed() {
    let dir = TempDir::new();
    let path = dir.db_file();
    {
        let mut db = Database::open(&path).unwrap().connect();
        for sql in [
            "CREATE TABLE a (id INT PRIMARY KEY, kind TEXT)",
            "CREATE TABLE n (id INT PRIMARY KEY, a INT)",
            "CREATE INDEX n_a ON n (a)",
            "INSERT INTO a VALUES (1, 'old'), (2, 'new')",
            "INSERT INTO n VALUES (1, 1), (2, 2), (3, 1), (4, NULL)",
            "DELETE FROM n WHERE a IN (SELECT id FROM a WHERE kind = 'old')",
        ] {
            db.execute(sql).unwrap();
        }
    }
    let db = Database::open(&path).unwrap().connect();
    let found = |sql: &str| written(db.query(sql).unwrap());
    assert_eq!(found("SELECT id FROM n ORDER BY id"), ["2", "4"]);
    assert_eq!(found("SELECT COUNT(*) FROM n WHERE a = 1"), ["0"]);
}

/// A condition as long as the parser reads does not overflow the stack where
/// it has a subquery.
#[test]
fn a_long_condition_beside_a_subquery_is_computed() {
    let mut db = alerts();
    for terms in [1_000, 8_000] {
        let long = "id = 1 OR ".repeat(terms);
        let condition = format!("{long} id IN (SELECT id FROM a WHERE kind = 'other')");
        let given = db.rows(&format!("SELECT id FROM n WHERE {condition}"));
        assert_eq!(given, ["1", "2"]);
        db.run("BEGIN").unwrap();
        let deleted = db.run(&format!("DELETE FROM n WHERE {condition}"));
        assert_eq!(deleted, Ok(2));
        db.run("ROLLBACK").unwrap();
    }
}

/// What is of all the rows that a subquery which reads the row chose, and not
/// of each of them: these once gave a row for each.
#[test]
fn an_aggregate_or_an_order_is_of_all_the_rows_chosen() {
    let mut db = Both::new(&[
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, x INTEGER)",
        "CREATE TABLE o (id INTEGER PRIMARY KEY, name TEXT, x INTEGER)",
        "CREATE TABLE none (id INTEGER PRIMARY KEY, name TEXT)",
        "INSERT INTO t VALUES (1, 'a', 5), (2, 'b', 4), (3, 'a', 3), (4, NULL, 2), (5, 'c', 9)",
        "INSERT INTO o VALUES (1, 'a', 1), (2, 'c', 8), (3, 'd', 4)",
        "CREATE VIEW counted AS SELECT COUNT(*) AS n, MAX(x) AS most FROM t \
         WHERE EXISTS (SELECT 1 FROM o WHERE o.x < t.x AND o.id > 1)",
        "CREATE VIEW odd AS SELECT * FROM t WHERE id % 2 = 1",
    ]);
    for (sql, rows) in [
        (
            "SELECT COUNT(*) FROM t WHERE EXISTS (SELECT 1 FROM o WHERE o.name = t.name)",
            "3",
        ),
        (
            "SELECT COUNT(*), SUM(x) FROM t WHERE NOT EXISTS (SELECT 1 FROM o WHERE o.name = t.name)",
            "2|6",
        ),
        (
            "SELECT COUNT(*) FROM t WHERE EXISTS (SELECT 1 FROM o WHERE o.x > t.x)",
            "4",
        ),
        (
            "SELECT MIN(x), COUNT(*) FROM t WHERE x > (SELECT MIN(x) FROM o WHERE o.id < t.id)",
            "2|4",
        ),
        ("SELECT * FROM counted", "2|9"),
        (
            "SELECT COUNT(*) FROM odd WHERE EXISTS (SELECT 1 FROM o WHERE o.x > odd.x)",
            "2",
        ),
        (
            "SELECT COUNT(*), MAX(name) FROM none \
             WHERE EXISTS (SELECT 1 FROM o WHERE o.x > none.id)",
            "0|NULL",
        ),
        (
            "SELECT COUNT(*) FROM none WHERE EXISTS (SELECT 1 FROM o WHERE o.name = none.name)",
            "0",
        ),
        (
            "SELECT group_concat(CAST(id AS TEXT)) FROM (SELECT id FROM t \
             WHERE EXISTS (SELECT 1 FROM o WHERE o.x > t.x) ORDER BY x)",
            "4,3,2,1",
        ),
        (
            "SELECT group_concat(CAST(id AS TEXT)) FROM (SELECT id FROM t \
             WHERE NOT EXISTS (SELECT 1 FROM none WHERE none.id < t.id) ORDER BY x DESC LIMIT 2)",
            "5,1",
        ),
    ] {
        assert_eq!(db.rows(sql), [rows], "{sql}");
    }

    let sql = "SELECT SUM((SELECT COUNT(*) FROM o WHERE o.x > t.x)) FROM t";
    let refused = db.memory.query(sql).unwrap_err().to_string();
    assert!(
        refused.contains("beside or inside an aggregate"),
        "{refused}"
    );
    assert_eq!(db.paged.query(sql).unwrap_err().to_string(), refused);
    assert_eq!(
        db.run("DELETE FROM t WHERE EXISTS (SELECT 1 FROM o WHERE o.x > t.x)"),
        Ok(4)
    );
}

/// Many rows are taken out of the pages of a table and of its indexes at once.
#[test]
fn the_indexes_have_no_row_that_was_deleted_with_many_others() {
    let mut rng = Rng::new(seed(0x1d));
    for round in 0..rounds(6) {
        let mut db = Both::new(&[
            "CREATE TABLE big (id INTEGER PRIMARY KEY, code TEXT UNIQUE, a INTEGER, b TEXT, r REAL)",
            "CREATE INDEX of_a ON big (a)",
            "CREATE INDEX of_both ON big (a, b DESC)",
            "CREATE INDEX of_some ON big (r) WHERE a > 3",
            "CREATE INDEX of_lower ON big (LOWER(b))",
            "CREATE TABLE gone (id INTEGER PRIMARY KEY, big_id INTEGER, code TEXT)",
        ]);
        const ROWS: usize = 900;
        let (mut rows, mut gone) = (Vec::new(), Vec::new());
        let nth = [2, 10, 1][round % 3];
        for id in 0..ROWS {
            let text = "Long ".repeat(rng.below(if id % 97 == 0 { 1_500 } else { 12 }));
            let a = rng.below(9);
            let a = if a == 8 {
                "NULL".to_string()
            } else {
                a.to_string()
            };
            let real = rng.below(50) as f64 / 4.0;
            rows.push(format!("({id}, 'c{id}', {a}, '{text}{a}', {real:?})"));
            if rng.below(nth) == 0 {
                gone.push(format!("({id}, {id}, 'c{id}')"));
            }
        }
        for (table, rows) in [("big", &rows), ("gone", &gone)] {
            for some in rows.chunks(100) {
                db.run(&format!("INSERT INTO {table} VALUES {}", some.join(", ")))
                    .unwrap();
            }
        }
        let which = [
            "id IN (SELECT big_id FROM gone)",
            "code IN (SELECT code FROM gone)",
            "EXISTS (SELECT 1 FROM gone WHERE gone.big_id = big.id)",
            "EXISTS (SELECT 1 FROM gone WHERE gone.code = big.code)",
        ][round % 4];
        let deleted = db.run(&format!("DELETE FROM big WHERE {which}"));
        assert_eq!(deleted, Ok(gone.len()), "{which}");

        db.paged.check_physical_integrity().unwrap();
        assert!(db.paged.check_integrity().unwrap().problems.is_empty());
        let left = (ROWS - gone.len()).to_string();
        for sql in [
            "SELECT COUNT(*) FROM big",
            "SELECT COUNT(*) FROM big WHERE id >= 0",
            "SELECT COUNT(*) FROM big WHERE code > 'c'",
        ] {
            assert_eq!(db.rows(sql), [left.as_str()], "{sql}");
        }
        for value in 0..9 {
            for sql in [
                format!("SELECT id FROM big WHERE a = {value} ORDER BY id"),
                format!("SELECT id FROM big WHERE a = {value} AND b < 'Long M' ORDER BY id"),
                format!("SELECT id FROM big WHERE r = {value}.25 AND a > 3 ORDER BY id"),
                format!("SELECT id FROM big WHERE LOWER(b) = 'long {value}' ORDER BY id"),
            ] {
                db.rows(&sql);
            }
        }
        // The rows can be put back where they were.
        let back: Vec<&String> = rows.iter().take(300).collect();
        for row in back {
            let _ = db.run(&format!("INSERT INTO big VALUES {row}"));
        }
        assert!(db.paged.check_integrity().unwrap().problems.is_empty());
        db.rows("SELECT * FROM big ORDER BY id");
    }
}

/// Conditions made of these, at random, change the rows that they give.
#[test]
fn a_change_is_of_the_rows_that_a_select_gives() {
    let mut rng = Rng::new(seed(0x17));
    for _ in 0..rounds(40) {
        let mut db = random_tables(&mut rng);
        for _ in 0..8 {
            let condition = condition(&mut rng, 2);
            let given = db.rows(&format!("SELECT id FROM t WHERE {condition}"));
            let before = db.rows("SELECT id, k, v, name FROM t");
            let (changed, kept): (Vec<String>, Vec<String>) =
                before.iter().cloned().partition(|row| {
                    let (id, _) = row.split_once('|').unwrap();
                    given.iter().any(|given| given == id)
                });
            assert_eq!(changed.len(), given.len(), "{condition}");

            db.run("BEGIN").unwrap();
            let sql = format!("DELETE FROM t WHERE {condition}");
            assert_eq!(db.run(&sql), Ok(given.len()), "{sql}");
            assert_eq!(db.rows("SELECT id, k, v, name FROM t"), kept, "{sql}");
            db.run("ROLLBACK").unwrap();

            db.run("BEGIN").unwrap();
            let sql = format!("UPDATE t SET v = 99 WHERE {condition}");
            assert_eq!(db.run(&sql), Ok(given.len()), "{sql}");
            let left = db.rows("SELECT id, k, v, name FROM t WHERE v IS NULL OR v <> 99");
            assert_eq!(left, kept, "{sql}");
            db.run("ROLLBACK").unwrap();
            assert_eq!(db.rows("SELECT id, k, v, name FROM t"), before, "{sql}");
        }
    }
}

/// `t` and `o`, with few values, so that many are in both.
fn random_tables(rng: &mut Rng) -> Both {
    let small = |rng: &mut Rng| match rng.one_in(5) {
        true => "NULL".to_string(),
        false => rng.below(6).to_string(),
    };
    let name = |rng: &mut Rng| ["'a'", "'b'", "'it''s'", "''''''", "NULL"][rng.below(5)];

    let mut statements = vec![
        "CREATE TABLE t (id INT PRIMARY KEY, k INT, v INT, name TEXT)".to_string(),
        "CREATE TABLE o (id INT PRIMARY KEY, k INT, name TEXT)".to_string(),
    ];
    if rng.one_in(2) {
        statements.push("CREATE INDEX t_k ON t (k)".to_string());
    }
    for row in 0..12 {
        // The keys are not the ids of the rows.
        let id = 40 - 3 * row;
        let (k, v, name) = (small(rng), small(rng), name(rng));
        statements.push(format!("INSERT INTO t VALUES ({id}, {k}, {v}, {name})"));
    }
    for id in 0..rng.below(6) {
        let (k, name) = (small(rng), name(rng));
        statements.push(format!("INSERT INTO o VALUES ({id}, {k}, {name})"));
    }
    Both::new(&statements.iter().map(String::as_str).collect::<Vec<_>>())
}

/// A condition on `t`, most often with a subquery.
fn condition(rng: &mut Rng, depth: usize) -> String {
    let not = if rng.one_in(2) { "NOT " } else { "" };
    let n = rng.below(6);
    match rng.below(if depth == 0 { 9 } else { 12 }) {
        0 => format!("k {not}IN (SELECT k FROM o)"),
        1 => format!("k {not}IN (SELECT k FROM o WHERE k IS NOT NULL AND id < {n})"),
        2 => format!("{not}EXISTS (SELECT 1 FROM o WHERE o.k = t.k)"),
        3 => format!("{not}EXISTS (SELECT 1 FROM o WHERE o.name = t.name AND o.id >= {n})"),
        4 => format!("v < (SELECT MAX(k) FROM o WHERE id <= {n})"),
        5 => "v = (SELECT COUNT(*) FROM o WHERE o.k = t.k)".to_string(),
        6 => format!("rowid {not}IN (SELECT MIN(rowid) FROM t GROUP BY name)"),
        7 => format!("name {not}IN (SELECT name FROM o)"),
        8 => format!("k = {n}"),
        9 => format!("NOT ({})", condition(rng, depth - 1)),
        joined => {
            let word = if joined == 10 { "AND" } else { "OR" };
            let (left, right) = (condition(rng, depth - 1), condition(rng, depth - 1));
            format!("({left}) {word} ({right})")
        }
    }
}
