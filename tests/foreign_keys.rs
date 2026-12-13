//! What happens to rows when those their foreign keys point to change.

mod common;

use std::collections::HashMap;

use common::{run_all, Rng, TempDir};
use ferrous_db::{
    Action, Connection, Constraint, DataType, Database, FerrousDB, FerrousDBError, Reference,
    ResultSet, RowEdits, RowUpdate,
};

fn db(statements: &[&str]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    run_all(&mut db, statements);
    db
}

/// The rows of a query as text, the values of each with a bar between them.
fn rows(db: &FerrousDB, sql: &str) -> Vec<String> {
    told(sql, db.query(sql))
}

fn told(sql: &str, result: Result<ResultSet, FerrousDBError>) -> Vec<String> {
    let result = result.unwrap_or_else(|err| panic!("{sql}: {err}"));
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
        assert!(db.check_integrity().problems.is_empty(), "{sql}");
    }
}

/// The same database in the engine that keeps all in memory and in the one that
/// works on pages. Whatever is done to them, both have to say the same.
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
        both.fine(statements);
        both
    }

    /// What a statement says, or why it fails.
    fn run(&mut self, sql: &str) -> Result<String, String> {
        let memory = self.memory.execute(sql).map(|output| output.to_string());
        let paged = self.paged.execute(sql).map(|output| output.to_string());
        let [memory, paged] = [memory, paged].map(|said| said.map_err(|err| err.to_string()));
        assert_eq!(memory, paged, "{sql}: in memory, and in pages");
        self.are_sound(sql);
        memory
    }

    fn fine(&mut self, statements: &[&str]) {
        for sql in statements {
            self.run(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
        }
    }

    fn refused(&mut self, sql: &str, words: &str) {
        let before = self.memory.clone();
        let err = match self.run(sql) {
            Ok(output) => panic!("{sql} was accepted: {output}"),
            Err(err) => err,
        };
        assert!(err.contains(words), "{sql}: {err}");
        assert!(self.memory == before, "{sql}");
        for table in before.tables.keys() {
            self.rows(&format!("SELECT * FROM {table}"));
        }
    }

    fn edit(&mut self, edits: &[(&str, &RowEdits)]) {
        self.memory.edit_rows(edits).unwrap();
        self.paged.edit_rows(edits).unwrap();
        self.are_sound("the edits");
    }

    fn rows(&self, sql: &str) -> Vec<String> {
        let memory = rows(&self.memory, sql);
        let paged = told(sql, self.paged.query(sql));
        assert_eq!(memory, paged, "{sql}: in memory, and in pages");
        memory
    }

    fn are_sound(&self, after: &str) {
        let memory = self.memory.check_integrity().problems;
        assert!(memory.is_empty(), "{after}: {memory:?}");
        let paged = self.paged.check_integrity().unwrap().problems;
        assert!(paged.is_empty(), "{after}: {paged:?}");
    }
}

/// Teams, players of a team with something on delete and on update, and games
/// of a player.
fn teams(on_delete: &str, on_update: &str) -> FerrousDB {
    let players = format!(
        "CREATE TABLE players (id INT PRIMARY KEY, team INT REFERENCES teams (id) {on_delete} {on_update})"
    );
    db(&[
        "CREATE TABLE teams (id INT PRIMARY KEY, name TEXT)",
        &players,
        "INSERT INTO teams VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        "INSERT INTO players VALUES (10, 1), (11, 1), (12, 2), (13, NULL)",
    ])
}

#[test]
fn rows_go_with_the_one_they_point_to() {
    let mut db = teams("ON DELETE CASCADE", "");
    let output = db.execute("DELETE FROM teams WHERE id = 1").unwrap();
    // Only those that were asked for are counted.
    assert_eq!(output.to_string(), "1 row(s) deleted from table 'teams'");
    assert_eq!(rows(&db, "SELECT * FROM players"), ["12|2", "13|NULL"]);
    refused(
        &mut db,
        &[(
            "UPDATE teams SET id = 9 WHERE id = 2",
            "FOREIGN KEY constraint failed: players.team references teams.id",
        )],
    );
    run_all(&mut db, &["DELETE FROM teams"]);
    assert_eq!(rows(&db, "SELECT * FROM players"), ["13|NULL"]);
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn rows_lose_what_they_pointed_to() {
    let mut db = teams("ON DELETE SET NULL", "ON UPDATE SET NULL");
    run_all(
        &mut db,
        &[
            "DELETE FROM teams WHERE id = 1",
            "UPDATE teams SET name = 'x'",
            "UPDATE teams SET id = id",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT * FROM players"),
        ["10|NULL", "11|NULL", "12|2", "13|NULL"]
    );
    run_all(&mut db, &["UPDATE teams SET id = id + 10"]);
    assert_eq!(rows(&db, "SELECT id FROM teams"), ["12", "13"]);
    assert_eq!(rows(&db, "SELECT team FROM players"), ["NULL"; 4]);
}

#[test]
fn rows_follow_the_key_they_point_to() {
    let mut db = teams("", "ON UPDATE CASCADE");
    run_all(&mut db, &["UPDATE teams SET id = id * 100 WHERE id < 3"]);
    assert_eq!(
        rows(&db, "SELECT * FROM players"),
        ["10|100", "11|100", "12|200", "13|NULL"]
    );
    // Those that swap their keys take their rows with them.
    run_all(&mut db, &["UPDATE teams SET id = 300 - id WHERE id > 50"]);
    assert_eq!(
        rows(
            &db,
            "SELECT name, team FROM teams JOIN players ON team = teams.id"
        ),
        ["a|200", "a|200", "b|100"]
    );
    refused(
        &mut db,
        &[("DELETE FROM teams WHERE id = 100", "FOREIGN KEY")],
    );
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn a_key_that_becomes_null_is_followed_too() {
    let mut db = db(&[
        "CREATE TABLE p (k INT UNIQUE)",
        "CREATE TABLE c (k INT REFERENCES p (k) ON UPDATE CASCADE)",
        "INSERT INTO p VALUES (1), (2)",
        "INSERT INTO c VALUES (1), (2), (2)",
        "UPDATE p SET k = NULL WHERE k = 2",
    ]);
    assert_eq!(rows(&db, "SELECT k FROM c"), ["1", "NULL", "NULL"]);
    refused(&mut db, &[("INSERT INTO c VALUES (2)", "FOREIGN KEY")]);
}

/// The new key of a row may be the old one of another, which moves too.
#[test]
fn rows_follow_a_key_that_another_row_takes() {
    for (key, index) in [
        ("id INTEGER PRIMARY KEY", None),
        ("n INTEGER, id INTEGER UNIQUE", None),
        (
            "id INTEGER PRIMARY KEY",
            Some("CREATE INDEX by_item ON notes (item)"),
        ),
    ] {
        let with = |action: &str| {
            let mut both = Both::new(&[
                &format!("CREATE TABLE items ({key})"),
                &format!(
                    "CREATE TABLE notes (id INTEGER PRIMARY KEY, \
                     item INTEGER REFERENCES items (id) {action})"
                ),
                "INSERT INTO items (id) VALUES (10), (13), (16)",
                "INSERT INTO notes VALUES (1, 10), (2, 13), (3, 16), (4, 13), (5, NULL)",
            ]);
            both.fine(index.as_slice());
            both
        };
        let notes = "SELECT * FROM notes";

        let mut both = with("ON UPDATE CASCADE");
        both.fine(&["UPDATE items SET id = id - 3"]);
        assert_eq!(both.rows(notes), ["1|7", "2|10", "3|13", "4|10", "5|NULL"]);
        assert_eq!(
            both.rows("SELECT id FROM notes WHERE item = 10"),
            ["2", "4"]
        );
        // The other way, where SQLite finds the key of the next row taken.
        both.fine(&["UPDATE items SET id = id + 3"]);
        assert_eq!(both.rows(notes), ["1|10", "2|13", "3|16", "4|13", "5|NULL"]);
        // The first and the last swap, and the one between stays.
        both.fine(&["UPDATE items SET id = 26 - id"]);
        assert_eq!(both.rows(notes), ["1|16", "2|13", "3|10", "4|13", "5|NULL"]);
        // Only some of them move.
        both.fine(&[
            "UPDATE items SET id = 9 WHERE id = 10",
            "UPDATE items SET id = id - 3 WHERE id > 10",
        ]);
        assert_eq!(both.rows(notes), ["1|13", "2|10", "3|9", "4|10", "5|NULL"]);

        let mut both = with("ON UPDATE SET NULL");
        both.fine(&["UPDATE items SET id = id - 3 WHERE id < 16"]);
        assert_eq!(
            both.rows(notes),
            ["1|NULL", "2|NULL", "3|16", "4|NULL", "5|NULL"]
        );

        // With no action, it is enough that there is such a key.
        let mut both = with("");
        both.refused("UPDATE items SET id = id - 3", "notes.item references");
        both.fine(&[
            "DELETE FROM notes WHERE item <> 13",
            "UPDATE items SET id = id - 3",
        ]);
        assert_eq!(both.rows(notes), ["2|13", "4|13", "5|NULL"]);
    }
}

/// A row is moved once, whatever the number of ways that lead to it.
#[test]
fn rows_do_not_follow_a_key_twice() {
    let follows = "INTEGER PRIMARY KEY REFERENCES a (id) ON UPDATE CASCADE";
    let mut both = Both::new(&[
        "CREATE TABLE a (id INTEGER PRIMARY KEY)",
        &format!("CREATE TABLE b (id {follows})"),
        &format!("CREATE TABLE c (id {follows})"),
        // Two tables that follow the same one.
        "CREATE TABLE d (x INTEGER REFERENCES b (id) ON UPDATE CASCADE, \
         FOREIGN KEY (x) REFERENCES c (id) ON UPDATE CASCADE)",
        // A table and the one that it follows.
        "CREATE TABLE e (x INTEGER REFERENCES a (id) ON UPDATE CASCADE, \
         FOREIGN KEY (x) REFERENCES b (id) ON UPDATE CASCADE)",
    ]);
    for table in ["a", "b", "c", "d", "e"] {
        both.fine(&[&format!("INSERT INTO {table} VALUES (1), (2), (3)")]);
    }
    for (change, expected) in [
        ("id - 1", ["0", "1", "2"]),
        ("id + 1", ["1", "2", "3"]),
        ("4 - id", ["3", "2", "1"]),
    ] {
        both.fine(&[&format!("UPDATE a SET id = {change}")]);
        for table in ["a", "b", "c", "d", "e"] {
            let found = both.rows(&format!("SELECT * FROM {table}"));
            assert_eq!(found, expected, "{change}: {table}");
        }
    }
}

/// Keys of a table that points to itself, all of them moved at once.
#[test]
fn a_table_follows_the_keys_it_moves() {
    let with = |on_update: &str| {
        Both::new(&[
            &format!(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, \
                 up INTEGER REFERENCES t (id) ON UPDATE {on_update})"
            ),
            "INSERT INTO t VALUES (1, NULL), (2, 1), (3, 2), (4, 4), (5, 3)",
        ])
    };
    let all = "SELECT * FROM t";
    let moved = ["0|NULL", "1|0", "2|1", "3|3", "4|2"];
    let mut both = with("CASCADE");
    both.fine(&["UPDATE t SET id = id - 1"]);
    assert_eq!(both.rows(all), moved);
    // What the statement itself writes is of the new keys.
    let mut both = with("CASCADE");
    both.fine(&["UPDATE t SET id = id - 1, up = up - 1"]);
    assert_eq!(both.rows(all), moved);
    // And of the old ones where there is no such key any more.
    both.fine(&["UPDATE t SET id = id + 10, up = 2"]);
    assert_eq!(
        both.rows(all),
        ["10|12", "11|12", "12|12", "13|12", "14|12"]
    );

    let mut both = with("SET NULL");
    both.fine(&["UPDATE t SET id = id - 1 WHERE id < 4"]);
    assert_eq!(
        both.rows(all),
        ["0|NULL", "1|NULL", "2|NULL", "4|4", "5|NULL"]
    );

    // A key that points to itself has followed itself already.
    let mut both = Both::new(&[
        "CREATE TABLE t (id INT PRIMARY KEY REFERENCES t (id) ON UPDATE CASCADE)",
        "INSERT INTO t VALUES (1), (2)",
        "UPDATE t SET id = id - 1",
    ]);
    assert_eq!(both.rows(all), ["0", "1"]);
    both.fine(&["UPDATE t SET id = 1 - id"]);
    assert_eq!(both.rows(all), ["1", "0"]);
    both.fine(&["UPDATE t SET id = 3 WHERE id = 1"]);
    assert_eq!(both.rows(all), ["3", "0"]);
}

/// Edits can take a row away and give its key to another one.
#[test]
fn rows_go_with_the_one_they_pointed_to_and_not_with_its_key() {
    for (on_delete, left) in [
        ("CASCADE", vec!["3|1", "4|NULL"]),
        ("SET NULL", vec!["1|NULL", "2|NULL", "3|1", "4|NULL"]),
    ] {
        let with = || {
            Both::new(&[
                "CREATE TABLE p (id INTEGER PRIMARY KEY)",
                &format!(
                    "CREATE TABLE c (n INTEGER, p INTEGER REFERENCES p (id) \
                     ON DELETE {on_delete} ON UPDATE CASCADE)"
                ),
                "INSERT INTO p VALUES (1), (2)",
                "INSERT INTO c VALUES (1, 1), (2, 1), (3, 2), (4, NULL)",
            ])
        };
        let id = |value| HashMap::from([("id".to_string(), Some(DataType::Integer(value)))]);
        // To a row that is there.
        let mut both = with();
        let edits = RowEdits {
            updates: vec![RowUpdate {
                row: 2,
                values: id(1),
            }],
            deletes: vec![1],
            ..RowEdits::default()
        };
        both.edit(&[("p", &edits)]);
        assert_eq!(both.rows("SELECT * FROM p"), ["1"]);
        assert_eq!(both.rows("SELECT * FROM c"), left, "{on_delete}");

        // To a new one, with a row that points to it.
        let mut both = with();
        let edits = RowEdits {
            deletes: vec![1],
            inserts: vec![id(1)],
            ..RowEdits::default()
        };
        let n = |value| ("n".to_string(), Some(DataType::Integer(value)));
        let to_one = ("p".to_string(), Some(DataType::Integer(1)));
        let more = RowEdits {
            inserts: vec![HashMap::from([n(5), to_one])],
            ..RowEdits::default()
        };
        both.edit(&[("p", &edits), ("c", &more)]);
        assert_eq!(both.rows("SELECT * FROM p"), ["2", "1"]);
        let mut left = left.clone();
        left.push("5|1");
        let of_two = left.iter_mut().find(|row| **row == "3|1");
        *of_two.unwrap() = "3|2";
        assert_eq!(both.rows("SELECT * FROM c"), left, "{on_delete}");
    }
}

/// What an edit writes in a foreign key is of the rows as it leaves them, also
/// where the key was of a row that it takes away.
#[test]
fn a_row_sent_to_a_key_that_is_given_again_stays() {
    let one =
        |column: &str, value| HashMap::from([(column.to_string(), Some(DataType::Integer(value)))]);
    let set = |row, column: &str, value| RowUpdate {
        row,
        values: one(column, value),
    };
    let deletes = |row| RowEdits {
        deletes: vec![row],
        ..RowEdits::default()
    };
    // What is done to `p`, whose keys are 1, 2 and 3, and what is in `c`.
    let cases = [
        // Another row takes the key of the one that is deleted.
        (
            RowEdits {
                updates: vec![set(2, "id", 1)],
                ..deletes(1)
            },
            ["2|1", "3|1", "4|3"],
        ),
        // A new row does.
        (
            RowEdits {
                inserts: vec![one("id", 1)],
                ..deletes(1)
            },
            ["2|2", "3|1", "4|3"],
        ),
        // The row that had it has another now, and a new one takes it.
        (
            RowEdits {
                updates: vec![set(1, "id", 9)],
                inserts: vec![one("id", 1)],
                ..RowEdits::default()
            },
            ["2|2", "3|1", "4|3"],
        ),
        // Nobody does, so it goes with the row that had it.
        (deletes(1), ["2|2", "4|3", ""]),
    ];
    for (of_p, left) in &cases {
        for on_delete in ["CASCADE", "SET NULL"] {
            let actions = format!("ON DELETE {on_delete} ON UPDATE CASCADE");
            let mut both = Both::new(&[
                "CREATE TABLE p (id INTEGER PRIMARY KEY)",
                // Through these two, it is the same.
                &format!("CREATE TABLE q (id INTEGER UNIQUE REFERENCES p (id) {actions})"),
                &format!("CREATE TABLE r (id INTEGER UNIQUE REFERENCES q (id) {actions})"),
                &format!("CREATE TABLE c (n INTEGER, p INTEGER REFERENCES p (id) {actions})"),
                &format!("CREATE TABLE d (n INTEGER, r INTEGER REFERENCES r (id) {actions})"),
                "INSERT INTO p VALUES (1), (2), (3)",
                "INSERT INTO q VALUES (1), (2), (3)",
                "INSERT INTO r VALUES (1), (2), (3)",
                "INSERT INTO c VALUES (1, 1), (2, 2), (3, 3), (4, 3)",
                "INSERT INTO d VALUES (1, 1), (2, 2), (3, 3), (4, 3)",
            ]);
            let third = |column| RowEdits {
                updates: vec![set(3, column, 1)],
                ..RowEdits::default()
            };
            both.edit(&[("p", of_p), ("c", &third("p"))]);
            let of_one = match of_p.deletes.is_empty() {
                true => Some("1|9"),
                false => (on_delete == "SET NULL").then_some("1|NULL"),
            };
            let mut expected: Vec<&str> = of_one.into_iter().chain(*left).collect();
            expected.retain(|row| !row.is_empty());
            if left[2].is_empty() && on_delete == "SET NULL" {
                expected.insert(2, "3|NULL");
            }
            assert_eq!(both.rows("SELECT * FROM c"), expected, "{of_p:?} {actions}");

            // The keys of `r` follow those of `p`, and a new one has nothing
            // there that has its key.
            if of_p.inserts.is_empty() && !of_p.updates.is_empty() {
                let mut both = Both::new(&[
                    "CREATE TABLE p (id INTEGER PRIMARY KEY)",
                    &format!("CREATE TABLE q (id INTEGER UNIQUE REFERENCES p (id) {actions})"),
                    &format!("CREATE TABLE r (id INTEGER UNIQUE REFERENCES q (id) {actions})"),
                    &format!("CREATE TABLE d (n INTEGER, r INTEGER REFERENCES r (id) {actions})"),
                    "INSERT INTO p VALUES (1), (2), (3)",
                    "INSERT INTO q VALUES (1), (2), (3)",
                    "INSERT INTO r VALUES (1), (2), (3)",
                    "INSERT INTO d VALUES (1, 1), (2, 2), (3, 3), (4, 3)",
                ]);
                both.edit(&[("p", of_p), ("d", &third("r"))]);
                assert_eq!(both.rows("SELECT * FROM d"), expected, "{of_p:?} {actions}");
            }
        }
    }
}

/// Who has a key is known when an edit has done all that it does.
#[test]
fn an_edit_looks_at_who_has_a_key_in_the_end() {
    let one =
        |column: &str, value| HashMap::from([(column.to_string(), Some(DataType::Integer(value)))]);
    let edit = |row, column: &str, value, deletes: &[i64]| RowEdits {
        updates: vec![RowUpdate {
            row,
            values: one(column, value),
        }],
        deletes: deletes.to_vec(),
        ..RowEdits::default()
    };
    let cascade = "ON DELETE CASCADE ON UPDATE CASCADE";

    // Key 1 of `r` is gone at once, and comes back through `q`.
    let mut db = db(&[
        "CREATE TABLE p (id INTEGER PRIMARY KEY)",
        &format!("CREATE TABLE q (id INTEGER UNIQUE REFERENCES p (id) {cascade})"),
        &format!("CREATE TABLE r (id INTEGER UNIQUE REFERENCES q (id) {cascade})"),
        &format!("CREATE TABLE d (n INTEGER, r INTEGER REFERENCES r (id) {cascade})"),
        "INSERT INTO p VALUES (1), (2), (3)",
        "INSERT INTO q VALUES (1), (2), (3)",
        "INSERT INTO r VALUES (1), (2), (3)",
        "INSERT INTO d VALUES (1, 1), (2, 2), (3, 3), (4, 3)",
    ]);
    let of_r = RowEdits {
        deletes: vec![1],
        ..RowEdits::default()
    };
    let edits = [
        ("p", &edit(2, "id", 1, &[1])),
        ("r", &of_r),
        ("d", &edit(3, "r", 1, &[])),
    ];
    db.edit_rows(&edits).unwrap();
    assert_eq!(rows(&db, "SELECT * FROM d"), ["2|1", "3|1", "4|3"]);

    // A new row does not go with the one it is to point to: it is refused.
    let new = RowEdits {
        inserts: vec![one("r", 3)],
        ..RowEdits::default()
    };
    let before = db.clone();
    let err = (db.edit_rows(&[("p", &edit(2, "id", 1, &[3])), ("d", &new)])).unwrap_err();
    let FerrousDBError::ConstraintViolation(why) = &err.error else {
        panic!("{err}");
    };
    assert_eq!(why, "FOREIGN KEY constraint failed: r references r.id");
    assert!(db == before);

    // Row 4 takes key 2 and then goes with row 3, which goes with row 1. What
    // points to 2 pointed to row 2, and stays.
    let mut db = self::db(&[
        &format!("CREATE TABLE t (id INTEGER PRIMARY KEY, up INTEGER REFERENCES t (id) {cascade})"),
        "INSERT INTO t VALUES (1, NULL), (2, 2), (3, 1), (4, 3), (5, 2)",
    ]);
    db.edit_rows(&[("t", &edit(4, "id", 2, &[1]))]).unwrap();
    assert_eq!(rows(&db, "SELECT * FROM t"), ["2|2", "5|2"]);

    // Row 2 takes key 4 and goes with row 1. Row 3 follows it there, and goes.
    let mut db = self::db(&[
        &format!("CREATE TABLE t (id INTEGER PRIMARY KEY, up INTEGER REFERENCES t (id) {cascade})"),
        "INSERT INTO t VALUES (1, NULL), (2, 1), (3, 2), (5, NULL)",
    ]);
    db.edit_rows(&[("t", &edit(2, "id", 4, &[1]))]).unwrap();
    assert_eq!(rows(&db, "SELECT * FROM t"), ["5|NULL"]);

    // Key 1 of `r` becomes NULL before another row has it.
    let mut db = self::db(&[
        "CREATE TABLE p (id INTEGER PRIMARY KEY)",
        &format!("CREATE TABLE q (id INTEGER UNIQUE REFERENCES p (id) {cascade})"),
        "CREATE TABLE r (id INTEGER UNIQUE REFERENCES q (id) ON DELETE SET NULL ON UPDATE CASCADE)",
        &format!("CREATE TABLE d (n INTEGER, r INTEGER REFERENCES r (id) {cascade})"),
        "INSERT INTO p VALUES (1), (2), (3)",
        "INSERT INTO q VALUES (1), (2), (3)",
        "INSERT INTO r VALUES (1), (2), (3)",
        "INSERT INTO d VALUES (1, 1), (2, 2), (3, 3)",
    ]);
    let edits = [("p", &edit(2, "id", 1, &[1])), ("d", &edit(3, "r", 1, &[]))];
    db.edit_rows(&edits).unwrap();
    assert_eq!(rows(&db, "SELECT * FROM r"), ["NULL", "1", "3"]);
    assert_eq!(rows(&db, "SELECT * FROM d"), ["1|NULL", "2|1", "3|1"]);
}

/// One change is followed by another, in as many tables as there are.
#[test]
fn what_follows_is_followed() {
    let mut db = db(&[
        "CREATE TABLE a (id TEXT PRIMARY KEY)",
        "CREATE TABLE b (id TEXT PRIMARY KEY REFERENCES a (id) ON DELETE CASCADE ON UPDATE CASCADE)",
        "CREATE TABLE c (id TEXT UNIQUE REFERENCES b (id) ON DELETE SET NULL ON UPDATE CASCADE, n INT)",
        "CREATE TABLE d (id TEXT REFERENCES c (id) ON UPDATE CASCADE, big TEXT AS (UPPER(id)) STORED)",
        "CREATE TABLE e (id TEXT REFERENCES c (id) ON UPDATE SET NULL)",
        "CREATE INDEX by_big ON d (big)",
        "INSERT INTO a VALUES ('x'), ('y')",
        "INSERT INTO b VALUES ('x'), ('y')",
        "INSERT INTO c VALUES ('x', 1), ('y', 2)",
        "INSERT INTO d (id) VALUES ('x'), ('y'), ('x')",
        "INSERT INTO e VALUES ('x'), ('y')",
        "UPDATE a SET id = 'z' WHERE id = 'x'",
    ]);
    for table in ["a", "b", "c"] {
        assert_eq!(
            rows(&db, &format!("SELECT id FROM {table}")),
            ["z", "y"],
            "{table}"
        );
    }
    assert_eq!(rows(&db, "SELECT * FROM d"), ["z|Z", "y|Y", "z|Z"]);
    assert_eq!(rows(&db, "SELECT * FROM e"), ["NULL", "y"]);
    let z = DataType::Text("Z".to_string());
    assert_eq!(db.indexes["by_big"].find(&z), Some(&vec![0, 2]));

    run_all(&mut db, &["DELETE FROM a WHERE id = 'z'"]);
    assert_eq!(rows(&db, "SELECT id FROM b"), ["y"]);
    assert_eq!(rows(&db, "SELECT * FROM c"), ["NULL|1", "y|2"]);
    assert_eq!(
        rows(&db, "SELECT * FROM d"),
        ["NULL|NULL", "y|Y", "NULL|NULL"]
    );
    assert!(db.check_integrity().problems.is_empty());
}

/// The same when the keys of a table take the place of one another.
#[test]
fn what_follows_keys_that_others_take_is_followed() {
    let mut both = Both::new(&[
        "CREATE TABLE a (id INTEGER PRIMARY KEY)",
        "CREATE TABLE b (n INTEGER, id INTEGER UNIQUE REFERENCES a (id) \
         ON UPDATE CASCADE ON DELETE SET NULL)",
        "CREATE TABLE c (id INTEGER PRIMARY KEY REFERENCES b (id) \
         ON UPDATE CASCADE ON DELETE CASCADE, more INTEGER AS (id * 100) STORED)",
        "CREATE TABLE d (n INTEGER, c INTEGER REFERENCES c (id) ON UPDATE SET NULL)",
        "CREATE TABLE e (c INTEGER REFERENCES c (id) ON UPDATE CASCADE ON DELETE CASCADE)",
        "CREATE INDEX by_more ON c (more)",
        "INSERT INTO a VALUES (1), (2), (3)",
        "INSERT INTO b VALUES (1, 1), (2, 2), (3, 3)",
        "INSERT INTO c (id) VALUES (1), (2), (3)",
        "INSERT INTO d VALUES (1, 1), (2, 2), (3, 3)",
        "INSERT INTO e VALUES (1), (2), (3), (2)",
        "UPDATE a SET id = id - 1 WHERE id < 3",
    ]);
    assert_eq!(both.rows("SELECT * FROM b"), ["1|0", "2|1", "3|3"]);
    assert_eq!(both.rows("SELECT * FROM c"), ["0|0", "1|100", "3|300"]);
    assert_eq!(both.rows("SELECT id FROM c WHERE more = 100"), ["1"]);
    assert_eq!(both.rows("SELECT * FROM d"), ["1|NULL", "2|NULL", "3|3"]);
    assert_eq!(both.rows("SELECT * FROM e"), ["0", "1", "3", "1"]);

    both.refused(
        "DELETE FROM a WHERE id = 1",
        "PRIMARY KEY constraint failed",
    );
    both.refused("DELETE FROM b WHERE id = 3", "d.c references c.id");
    both.fine(&["DELETE FROM b WHERE id = 1"]);
    assert_eq!(both.rows("SELECT id FROM c"), ["0", "3"]);
    assert_eq!(both.rows("SELECT * FROM e"), ["0", "3"]);
}

#[test]
fn a_tree_goes_with_its_root() {
    let mut db =
        db(&["CREATE TABLE t (id INT PRIMARY KEY, up INT REFERENCES t (id) ON DELETE CASCADE)"]);
    let count = 1_500;
    db.begin().unwrap();
    for id in 0..count {
        let up = match id {
            0 => "NULL".to_string(),
            _ => (id - 1).to_string(),
        };
        db.execute(&format!("INSERT INTO t VALUES ({id}, {up})"))
            .unwrap();
    }
    db.commit().unwrap();
    // As deep as it is long, and done in one pass.
    run_all(&mut db, &["DELETE FROM t WHERE id = 10"]);
    assert_eq!(rows(&db, "SELECT COUNT(*) FROM t"), ["10"]);
    run_all(
        &mut db,
        &[
            // One that points to itself, and two that point to one another.
            "INSERT INTO t VALUES (100, 100), (101, NULL), (102, 101)",
            "UPDATE t SET up = 102 WHERE id = 101",
            "DELETE FROM t WHERE id IN (100, 102)",
        ],
    );
    assert_eq!(rows(&db, "SELECT MAX(id) FROM t"), ["9"]);
}

#[test]
fn a_row_can_point_to_its_own_table() {
    let mut db = db(&[
        "CREATE TABLE t (id TEXT PRIMARY KEY, up TEXT, CONSTRAINT up_is_one FOREIGN KEY (up) \
         REFERENCES t (id) ON DELETE SET NULL ON UPDATE CASCADE, CONSTRAINT not_itself CHECK (up <> id))",
        "INSERT INTO t VALUES ('a', NULL), ('b', 'a'), ('c', 'a'), ('d', 'b')",
        "UPDATE t SET id = id || '!'",
    ]);
    assert_eq!(
        rows(&db, "SELECT * FROM t"),
        ["a!|NULL", "b!|a!", "c!|a!", "d!|b!"]
    );
    refused(
        &mut db,
        &[
            (
                "UPDATE t SET up = id WHERE id = 'd!'",
                "not_itself (up <> id)",
            ),
            (
                "INSERT INTO t VALUES ('e', 'nope')",
                "FOREIGN KEY constraint failed: up_is_one (up references t.id)",
            ),
        ],
    );
    run_all(&mut db, &["DELETE FROM t WHERE id IN ('a!', 'd!')"]);
    assert_eq!(rows(&db, "SELECT * FROM t"), ["b!|NULL", "c!|NULL"]);
}

/// What the rows are left with has to satisfy their constraints.
#[test]
fn what_follows_is_checked() {
    let mut db = db(&[
        "CREATE TABLE p (id INT PRIMARY KEY)",
        "CREATE TABLE needed (p INT NOT NULL REFERENCES p (id) ON DELETE SET NULL)",
        "CREATE TABLE small (p INT CHECK (p < 100) REFERENCES p (id) ON UPDATE CASCADE)",
        "CREATE TABLE once (a INT UNIQUE REFERENCES p (id) ON UPDATE SET NULL, b INT AS (10 / a) STORED)",
        "CREATE TABLE kept (p INT REFERENCES p (id))",
        "CREATE TABLE gone (p INT REFERENCES p (id) ON DELETE CASCADE)",
        "INSERT INTO p VALUES (1), (2), (3), (4), (5)",
        "INSERT INTO needed VALUES (1)",
        "INSERT INTO small VALUES (2)",
        "INSERT INTO once (a) VALUES (3)",
        "INSERT INTO kept VALUES (4)",
        "INSERT INTO gone VALUES (4), (5)",
    ]);
    refused(
        &mut db,
        &[
            (
                "DELETE FROM p WHERE id = 1",
                "NOT NULL constraint failed: p",
            ),
            (
                "DELETE FROM p WHERE id IN (5, 1)",
                "NOT NULL constraint failed: p",
            ),
            (
                "UPDATE p SET id = 100 WHERE id = 2",
                "CHECK constraint failed: p < 100",
            ),
            (
                "DELETE FROM p WHERE id = 4",
                "FOREIGN KEY constraint failed: kept.p references p.id",
            ),
        ],
    );
    run_all(&mut db, &["UPDATE p SET id = 30 WHERE id = 3"]);
    assert_eq!(rows(&db, "SELECT * FROM once"), ["NULL|NULL"]);
    run_all(
        &mut db,
        &[
            "CREATE TABLE parts (p INT REFERENCES p (id) ON UPDATE CASCADE, q INT AS (10 / (p - 50)) STORED)",
            "INSERT INTO parts (p) VALUES (5)",
        ],
    );
    refused(
        &mut db,
        &[(
            "UPDATE p SET id = 50 WHERE id = 5",
            "Column 'q' cannot be generated: 10 / 0 divides by zero",
        )],
    );
}

/// A change that is followed through too many tables is an error.
#[test]
fn keys_that_follow_one_another_do_not_go_on_for_ever() {
    let mut both = Both::new(&["CREATE TABLE t0 (id INT PRIMARY KEY)"]);
    let tables = 102;
    for at in 1..tables {
        both.fine(&[&format!(
            "CREATE TABLE t{at} (id INT PRIMARY KEY REFERENCES t{} (id) ON UPDATE CASCADE)",
            at - 1
        )]);
    }
    for at in 0..tables {
        both.fine(&[&format!("INSERT INTO t{at} VALUES (1)")]);
    }
    both.refused(
        "UPDATE t0 SET id = 2",
        "FOREIGN KEY constraint failed: the changes are followed by others more than 100 times",
    );
    both.fine(&["UPDATE t50 SET id = 1", "DELETE FROM t101"]);
}

#[test]
fn the_rows_that_are_edited_are_followed_too() {
    let mut db = teams("ON DELETE CASCADE", "ON UPDATE CASCADE");
    let int = |value| Some(DataType::Integer(value));
    let values = |pairs: &[(&str, Option<DataType>)]| -> HashMap<String, Option<DataType>> {
        let pairs = pairs.iter().cloned();
        pairs
            .map(|(name, value)| (name.to_string(), value))
            .collect()
    };
    // Swaps two keys, adds a row and a player for it, and takes one away.
    let of_teams = RowEdits {
        updates: vec![
            RowUpdate {
                row: 1,
                values: values(&[("id", int(2))]),
            },
            RowUpdate {
                row: 2,
                values: values(&[("id", int(1))]),
            },
        ],
        deletes: vec![3],
        inserts: vec![values(&[("id", int(4))])],
    };
    let of_players = RowEdits {
        updates: vec![RowUpdate {
            row: 4,
            values: values(&[("team", int(3))]),
        }],
        inserts: vec![values(&[("id", int(20)), ("team", int(4))])],
        ..RowEdits::default()
    };
    db.edit_rows(&[("teams", &of_teams), ("players", &of_players)])
        .unwrap();
    assert_eq!(rows(&db, "SELECT id FROM teams"), ["2", "1", "4"]);
    // The one that was sent to a team that goes away went with it.
    assert_eq!(
        rows(&db, "SELECT * FROM players"),
        ["10|2", "11|2", "12|1", "20|4"]
    );
    assert!(db.check_integrity().problems.is_empty());

    // All of it or nothing.
    run_all(
        &mut db,
        &[
            "CREATE TABLE strict (team INT NOT NULL REFERENCES teams (id) ON DELETE SET NULL)",
            "INSERT INTO strict VALUES (4)",
        ],
    );
    let before = db.clone();
    let edits = RowEdits {
        deletes: vec![4],
        ..RowEdits::default()
    };
    let err = db.edit_rows(&[("teams", &edits)]).unwrap_err();
    assert_eq!(err.table.as_deref(), Some("strict"));
    assert!(
        matches!(&err.error, FerrousDBError::ConstraintViolation(why) if why.contains("NOT NULL"))
    );
    assert!(db == before);
}

#[test]
fn they_are_written_back_and_kept_in_the_file() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE p (id INT PRIMARY KEY)",
            "CREATE TABLE c (a INT REFERENCES p (id) ON UPDATE CASCADE ON DELETE SET NULL, \
             b INT REFERENCES p (id) ON DELETE CASCADE ON UPDATE NO ACTION, \
             d INT REFERENCES p (id) ON DELETE RESTRICT, \
             CONSTRAINT \"the last\" FOREIGN KEY (d) REFERENCES p (id) ON UPDATE SET NULL)",
            "INSERT INTO p VALUES (1), (2)",
            "INSERT INTO c VALUES (1, 2, 1)",
        ],
    );
    let sql = "CREATE TABLE c (a INTEGER REFERENCES p (id) ON DELETE SET NULL ON UPDATE CASCADE, \
               b INTEGER REFERENCES p (id) ON DELETE CASCADE, d INTEGER REFERENCES p (id), \
               CONSTRAINT \"the last\" FOREIGN KEY (d) REFERENCES p (id) ON UPDATE SET NULL)";
    assert_eq!(db.tables["c"].to_sql(), sql);
    let reference = Reference {
        on_delete: Action::SetNull,
        on_update: Action::Cascade,
        ..Reference::new("p", "id")
    };
    assert_eq!(
        db.tables["c"].schema[0].constraints,
        [Constraint::ForeignKey(reference)]
    );
    let saved = db.to_bytes().unwrap();
    drop(db);

    assert_eq!(std::fs::read(dir.db_file()).unwrap(), saved);
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(db.to_bytes().unwrap(), saved);
    refused(
        &mut db,
        &[("UPDATE p SET id = 5 WHERE id = 2", "c.b references p.id")],
    );
    // One that does nothing is what it always was, byte by byte.
    let mut copy = FerrousDB::in_memory();
    run_all(&mut copy, &["CREATE TABLE p (id INT PRIMARY KEY)", sql]);
    assert_eq!(copy.tables["c"].schema, db.tables["c"].schema);
    let plain = |action: &str| {
        let sql = format!("CREATE TABLE c (a INT REFERENCES p (id) {action})");
        self::db(&["CREATE TABLE p (id INT PRIMARY KEY)", &sql])
            .to_bytes()
            .unwrap()
    };
    assert_eq!(plain("ON DELETE NO ACTION ON UPDATE RESTRICT"), plain(""));
}

#[test]
fn they_follow_the_names_of_tables_and_columns() {
    let mut db = teams("ON DELETE SET NULL", "ON UPDATE CASCADE");
    run_all(
        &mut db,
        &[
            "ALTER TABLE teams RENAME COLUMN id TO number, RENAME TO clubs",
            "ALTER TABLE players RENAME COLUMN team TO club",
            "UPDATE clubs SET number = 7 WHERE number = 1",
            "DELETE FROM clubs WHERE number = 2",
        ],
    );
    assert_eq!(
        rows(&db, "SELECT club FROM players"),
        ["7", "7", "NULL", "NULL"]
    );
    assert_eq!(
        db.tables["players"].schema[1].to_sql(),
        "club INTEGER REFERENCES clubs (number) ON DELETE SET NULL ON UPDATE CASCADE"
    );
}

/// A table of rows that point to others of the same table and of another, kept
/// as two lists too, on which random changes are made.
#[test]
fn random_changes_agree_with_a_simple_model() {
    let mut random = Rng::new(common::seed(0x1f2e_3d4c_5b6a_7988));
    for round in 0..common::rounds(60) {
        let actions = ["", "CASCADE", "SET NULL"];
        let (on_delete, on_update) = (random.pick(&actions), random.pick(&actions));
        let clause = |event: &str, action: &str| match action {
            "" => String::new(),
            action => format!(" ON {event} {action}"),
        };
        let clauses = clause("DELETE", on_delete) + &clause("UPDATE", on_update);
        let mut both = Both::new(&[&format!(
            "CREATE TABLE t (id INT PRIMARY KEY, up INT REFERENCES t (id){clauses})"
        )]);
        // The id and what it points to.
        let mut model: Vec<(i64, Option<i64>)> = Vec::new();
        for step in 0..60 {
            let told = format!(
                "seed {:#x}, round {round}, step {step},{clauses}",
                common::seed(0x1f2e_3d4c_5b6a_7988)
            );
            let id = random.below(12) as i64;
            let mut next = model.clone();
            let sql;
            match random.below(6) {
                0..=2 => {
                    let up = random.one_in(2).then(|| random.below(12) as i64);
                    let value = up.map_or("NULL".to_string(), |up| up.to_string());
                    sql = format!("INSERT INTO t VALUES ({id}, {value})");
                    next.push((id, up));
                }
                3 => {
                    sql = format!("DELETE FROM t WHERE id = {id}");
                    let mut gone = vec![id];
                    next.retain(|(one, _)| *one != id);
                    if on_delete == "CASCADE" {
                        loop {
                            let more: Vec<i64> = (next.iter())
                                .filter(|(_, up)| up.is_some_and(|up| gone.contains(&up)))
                                .map(|(one, _)| *one)
                                .collect();
                            if more.is_empty() {
                                break;
                            }
                            next.retain(|(one, _)| !more.contains(one));
                            gone.extend(more);
                        }
                    }
                    for (_, up) in &mut next {
                        if on_delete == "SET NULL" && up.is_some_and(|up| gone.contains(&up)) {
                            *up = None;
                        }
                    }
                }
                _ => {
                    // One key, or several, that may take the place of others.
                    let number = random.below(12) as i64;
                    let (to, new): (String, &dyn Fn(i64) -> i64) = match random.below(4) {
                        0 => (format!("id - {}", number % 4), &|id| id - number % 4),
                        1 => (format!("id + {}", number % 4), &|id| id + number % 4),
                        2 => (format!("{number} - id"), &|id| number - id),
                        _ => (number.to_string(), &|_| number),
                    };
                    let (only, moves): (&str, &dyn Fn(i64) -> bool) = match random.below(3) {
                        0 => ("=", &|one| one == id),
                        1 => (">", &|one| one > id),
                        _ => ("<=", &|one| one <= id),
                    };
                    sql = format!("UPDATE t SET id = {to} WHERE id {only} {id}");
                    for (one, up) in &mut next {
                        let follows = up.filter(|up| moves(*up) && new(*up) != *up);
                        match (on_update, follows) {
                            ("CASCADE", Some(old)) => *up = Some(new(old)),
                            ("SET NULL", Some(_)) => *up = None,
                            _ => {}
                        }
                        if moves(*one) {
                            *one = new(*one);
                        }
                    }
                }
            }
            let mut ids: Vec<i64> = next.iter().map(|(one, _)| *one).collect();
            ids.sort_unstable();
            ids.dedup();
            let is_sound = ids.len() == next.len()
                && next
                    .iter()
                    .all(|(_, up)| up.is_none_or(|up| ids.contains(&up)));
            let before = both.memory.clone();
            match both.run(&sql) {
                Ok(_) => {
                    assert!(is_sound, "{sql} was accepted: {told}");
                    model = next;
                }
                Err(err) => {
                    assert!(!is_sound, "{sql}: {err}: {told}");
                    assert!(both.memory == before, "{sql}: {told}");
                }
            }
            let expected: Vec<String> = (model.iter())
                .map(|(one, up)| format!("{one}|{}", up.map_or("NULL".into(), |up| up.to_string())))
                .collect();
            assert_eq!(both.rows("SELECT * FROM t"), expected, "{sql}: {told}");
        }
    }
}

/// Several tables can be edited in a transaction too, which can be given up.
#[test]
fn tables_are_edited_inside_a_transaction() {
    let mut db = teams("ON DELETE CASCADE", "");
    let before = db.clone();
    run_all(&mut db, &["BEGIN"]);
    let gone = |row: i64| RowEdits {
        deletes: vec![row],
        ..RowEdits::default()
    };
    db.edit_rows(&[("teams", &gone(1)), ("players", &gone(3))])
        .unwrap();
    assert_eq!(rows(&db, "SELECT * FROM players"), ["13|NULL"]);
    run_all(&mut db, &["ROLLBACK"]);
    assert!(db == before);
}
