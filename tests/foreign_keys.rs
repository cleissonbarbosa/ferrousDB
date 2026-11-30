//! What happens to rows when those their foreign keys point to change.

mod common;

use std::collections::HashMap;

use common::{run_all, Rng, TempDir};
use ferrous_db::{
    Action, Constraint, DataType, FerrousDB, FerrousDBError, Reference, RowEdits, RowUpdate,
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
        assert!(db.check_integrity().problems.is_empty(), "{sql}");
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

/// A change that would be followed for ever is an error.
#[test]
fn keys_that_follow_one_another_do_not_go_on_for_ever() {
    let mut db = db(&[
        "CREATE TABLE t (id INT PRIMARY KEY REFERENCES t (id) ON UPDATE CASCADE)",
        "INSERT INTO t VALUES (1), (2)",
        "UPDATE t SET id = 3 WHERE id = 1",
    ]);
    assert_eq!(rows(&db, "SELECT id FROM t"), ["3", "2"]);
    // Two that swap would swap back, and so on.
    refused(
        &mut db,
        &[("UPDATE t SET id = 5 - id", "followed by others more than")],
    );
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
        let mut db = FerrousDB::in_memory();
        run_all(
            &mut db,
            &[&format!(
                "CREATE TABLE t (id INT PRIMARY KEY, up INT REFERENCES t (id){clauses})"
            )],
        );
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
            match random.below(4) {
                0 | 1 => {
                    let up = random.one_in(2).then(|| random.below(12) as i64);
                    let value = up.map_or("NULL".to_string(), |up| up.to_string());
                    sql = format!("INSERT INTO t VALUES ({id}, {value})");
                    next.push((id, up));
                }
                2 => {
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
                    let to = random.below(12) as i64;
                    sql = format!("UPDATE t SET id = {to} WHERE id = {id}");
                    let found = next.iter_mut().find(|(one, _)| *one == id);
                    if let Some((one, _)) = found.filter(|_| to != id) {
                        *one = to;
                        for (_, up) in &mut next {
                            match on_update {
                                "CASCADE" if *up == Some(id) => *up = Some(to),
                                "SET NULL" if *up == Some(id) => *up = None,
                                _ => {}
                            }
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
            let before = db.clone();
            match db.execute(&sql) {
                Ok(_) => {
                    assert!(is_sound, "{sql} was accepted: {told}");
                    model = next;
                }
                Err(err) => {
                    assert!(!is_sound, "{sql}: {err}: {told}");
                    assert!(db == before, "{sql}: {told}");
                }
            }
            let expected: Vec<String> = (model.iter())
                .map(|(one, up)| format!("{one}|{}", up.map_or("NULL".into(), |up| up.to_string())))
                .collect();
            assert_eq!(rows(&db, "SELECT * FROM t"), expected, "{sql}: {told}");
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
