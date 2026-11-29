//! Changing many rows at once with `FerrousDB::edit_rows`.

mod common;

use std::collections::HashMap;

use common::{quote, rounds, run_all, seed, text, Rng, TempDir};
use ferrous_db::{DataType, EditError, EditedRow, FerrousDB, FerrousDBError, RowEdits, RowUpdate};

fn int(value: i64) -> DataType {
    DataType::Integer(value)
}

fn row(values: &[(&str, DataType)]) -> HashMap<String, Option<DataType>> {
    (values.iter())
        .map(|(column, value)| (column.to_string(), Some(value.clone())))
        .collect()
}

fn update(row: i64, values: &[(&str, Option<DataType>)]) -> RowUpdate {
    RowUpdate {
        row,
        values: (values.iter())
            .map(|(column, value)| (column.to_string(), value.clone()))
            .collect(),
    }
}

fn db(statements: &[&str]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    run_all(&mut db, statements);
    db
}

fn people() -> FerrousDB {
    db(&[
        "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INTEGER CHECK (age >= 0))",
        "CREATE INDEX by_name ON people (name)",
        "INSERT INTO people VALUES (1, 'Ana', 30), (2, 'Ivo', NULL), (3, 'Bia', 5), (4, 'Lia', 9)",
    ])
}

fn all(db: &FerrousDB, table: &str) -> Vec<Vec<Option<DataType>>> {
    db.query(&format!("SELECT * FROM {table}")).unwrap().rows
}

/// The index finds exactly the rows that have each name.
fn check_index(db: &FerrousDB) {
    let rows = &db.tables["people"].rows;
    let index = &db.indexes["by_name"];
    for (position, row) in rows.iter().enumerate() {
        let name = row.get(1).unwrap();
        assert!(index.find(name).unwrap().contains(&position));
    }
    let listed: usize = (index.iter_ordered().unwrap())
        .map(|(_, rows)| rows.len())
        .sum();
    assert_eq!(listed, rows.len());
}

#[test]
fn updates_deletes_and_inserts_are_made_together() {
    let mut db = people();
    let edits = RowEdits {
        updates: vec![
            update(1, &[("name", Some(text("Anabela"))), ("age", None)]),
            update(4, &[("age", Some(int(10)))]),
        ],
        deletes: vec![3],
        inserts: vec![row(&[("id", int(3)), ("name", text("Zé"))])],
    };
    db.edit_rows(&[("people", &edits)]).unwrap();
    assert_eq!(
        all(&db, "people"),
        [
            vec![Some(int(1)), Some(text("Anabela")), None],
            vec![Some(int(2)), Some(text("Ivo")), None],
            vec![Some(int(4)), Some(text("Lia")), Some(int(10))],
            vec![Some(int(3)), Some(text("Zé")), None],
        ]
    );
    check_index(&db);
}

#[test]
fn rows_are_deleted_in_whatever_order_they_are_listed() {
    let mut db = people();
    let edits = RowEdits {
        updates: vec![update(2, &[("age", Some(int(7)))])],
        deletes: vec![4, 1, 3],
        ..Default::default()
    };
    db.edit_rows(&[("people", &edits)]).unwrap();
    assert_eq!(
        all(&db, "people"),
        [vec![Some(int(2)), Some(text("Ivo")), Some(int(7))]]
    );
    check_index(&db);
    let gone = RowEdits {
        updates: vec![update(1, &[("age", None)])],
        ..Default::default()
    };
    let error = db.edit_rows(&[("people", &gone)]).unwrap_err();
    assert!(
        error.to_string().contains("no row with the id 1"),
        "{error}"
    );
}

#[test]
fn rows_can_swap_their_keys() {
    let mut db = people();
    let edits = RowEdits {
        updates: vec![
            update(1, &[("id", Some(int(2)))]),
            update(2, &[("id", Some(int(1)))]),
        ],
        ..Default::default()
    };
    db.edit_rows(&[("people", &edits)]).unwrap();
    let ids: Vec<_> = all(&db, "people")
        .into_iter()
        .map(|row| row[0].clone())
        .collect();
    assert_eq!(ids, [2, 1, 3, 4].map(|id| Some(int(id))));
}

#[test]
fn the_row_that_breaks_a_constraint_is_named_and_nothing_is_changed() {
    let before = people();
    let good = || update(1, &[("name", Some(text("Outra")))]);
    let cases: Vec<(RowEdits, EditedRow, &str)> = vec![
        (
            RowEdits {
                updates: vec![good(), update(3, &[("id", Some(int(4)))])],
                ..Default::default()
            },
            EditedRow::Update(1),
            "PRIMARY KEY",
        ),
        (
            RowEdits {
                updates: vec![good(), update(3, &[("name", None)])],
                deletes: vec![2],
                ..Default::default()
            },
            EditedRow::Update(1),
            "NOT NULL",
        ),
        (
            RowEdits {
                updates: (1..=4)
                    .map(|row| update(row, &[("age", Some(int(row - 2)))]))
                    .rev()
                    .collect(),
                ..Default::default()
            },
            EditedRow::Update(3),
            "CHECK",
        ),
        (
            RowEdits {
                inserts: vec![
                    row(&[("id", int(8)), ("name", text("x"))]),
                    row(&[("id", int(9)), ("name", text("y"))]),
                    row(&[("id", int(8)), ("name", text("z"))]),
                ],
                ..Default::default()
            },
            EditedRow::Insert(0),
            "PRIMARY KEY",
        ),
        (
            RowEdits {
                updates: vec![good()],
                inserts: vec![row(&[("id", text("um"))])],
                ..Default::default()
            },
            EditedRow::Insert(0),
            "Type mismatch",
        ),
    ];
    for (edits, broken, words) in cases {
        let mut db = people();
        let error = db.edit_rows(&[("people", &edits)]).unwrap_err();
        assert_eq!(error.row, Some(broken), "{error}");
        assert_eq!(error.table.as_deref(), Some("people"));
        assert!(error.to_string().contains(words), "{error}");
        assert!(db == before, "{words}");
        check_index(&db);
    }
}

#[test]
fn tables_are_changed_together_whatever_their_order() {
    let shop = || {
        db(&[
            "CREATE TABLE clients (id INTEGER PRIMARY KEY)",
            "CREATE TABLE orders (id INTEGER PRIMARY KEY, client INTEGER REFERENCES clients (id))",
            "INSERT INTO clients VALUES (1), (2)",
            "INSERT INTO orders VALUES (10, 1)",
        ])
    };
    let orders = RowEdits {
        updates: vec![update(1, &[("client", Some(int(3)))])],
        inserts: vec![row(&[("id", int(11)), ("client", int(3))])],
        ..Default::default()
    };
    let clients = RowEdits {
        deletes: vec![1],
        inserts: vec![row(&[("id", int(3))])],
        ..Default::default()
    };
    for edits in [
        [("orders", &orders), ("clients", &clients)],
        [("clients", &clients), ("orders", &orders)],
    ] {
        let mut db = shop();
        db.edit_rows(&edits).unwrap();
        assert_eq!(
            all(&db, "clients"),
            [vec![Some(int(2))], vec![Some(int(3))]]
        );
        assert_eq!(all(&db, "orders").len(), 2);
        assert!(!db.in_transaction());
    }

    // Without the order that changes, the client is still needed.
    let mut db = shop();
    let before = shop();
    let error = db.edit_rows(&[("clients", &clients)]).unwrap_err();
    assert!(
        matches!(&error.error, FerrousDBError::ConstraintViolation(text) if text.contains("FOREIGN KEY"))
    );
    assert!(db == before);
    let nothing = RowEdits::default();
    assert!(db
        .edit_rows(&[("orders", &nothing), ("clients", &clients)])
        .is_err());
    assert!(db == before);
}

#[test]
fn mistakes_of_the_caller_are_errors() {
    let twice = RowEdits {
        updates: vec![update(1, &[]), update(1, &[])],
        ..Default::default()
    };
    let both = RowEdits {
        updates: vec![update(2, &[])],
        deletes: vec![2],
        ..Default::default()
    };
    let deleted_twice = RowEdits {
        deletes: vec![2, 2],
        ..Default::default()
    };
    let beyond = RowEdits {
        deletes: vec![5],
        ..Default::default()
    };
    let unknown = RowEdits {
        updates: vec![update(1, &[("nope", None)])],
        ..Default::default()
    };
    let before = people();
    for edits in [&twice, &both, &deleted_twice, &beyond, &unknown] {
        let mut db = people();
        assert!(db.edit_rows(&[("people", edits)]).is_err(), "{edits:?}");
        assert!(db == before);
    }
    let mut db = people();
    let fine = RowEdits::default();
    assert!(db
        .edit_rows(&[("people", &fine), ("people", &fine)])
        .is_err());
    assert!(db.edit_rows(&[("nobody", &fine)]).is_err());
    assert!(db.edit_rows(&[]).is_ok());
}

#[test]
fn changes_are_in_the_file_and_a_failure_leaves_it_as_it_was() {
    let dir = TempDir::new();
    let path = dir.db_file();
    let mut db = FerrousDB::open(&path).unwrap();
    db.execute("CREATE TABLE t (a INTEGER UNIQUE)").unwrap();
    db.execute("INSERT INTO t VALUES (1), (2), (3)").unwrap();
    let edits = RowEdits {
        updates: vec![update(2, &[("a", Some(int(20)))])],
        deletes: vec![1],
        ..Default::default()
    };
    db.edit_rows(&[("t", &edits)]).unwrap();
    let saved = std::fs::read(&path).unwrap();
    let broken = RowEdits {
        updates: vec![update(2, &[("a", Some(int(3)))])],
        ..Default::default()
    };
    let error = db.edit_rows(&[("t", &broken)]).unwrap_err();
    assert_eq!(error.row, Some(EditedRow::Update(0)), "{error}");
    assert_eq!(std::fs::read(&path).unwrap(), saved);
    drop(db);
    let db = FerrousDB::open(&path).unwrap();
    assert_eq!(all(&db, "t"), [vec![Some(int(20))], vec![Some(int(3))]]);
}

#[test]
fn inside_a_transaction_one_table_can_be_changed_and_rolled_back() {
    let mut db = people();
    let before = people();
    let edits = RowEdits {
        deletes: vec![1, 2],
        ..Default::default()
    };
    db.begin().unwrap();
    db.edit_rows(&[("people", &edits)]).unwrap();
    assert_eq!(all(&db, "people").len(), 2);
    db.rollback().unwrap();
    assert!(db == before);
}

/// The same changes as one statement for each row. Keys are never swapped or
/// given to another row, which is where the two differ on purpose.
#[test]
fn it_does_what_one_statement_for_each_row_does() {
    let mut rng = Rng::new(seed(20261129));
    for round in 0..rounds(150) {
        let mut db = people();
        let mut key = 5;
        for _ in 0..rng.below(12) {
            let name = rng.pick(&["a", "b'c", "ção", ""]);
            db.execute(&format!(
                "INSERT INTO people VALUES ({key}, {}, {})",
                quote(name),
                rng.below(50)
            ))
            .unwrap();
            key += 1;
        }
        let mut one_by_one = db.clone();
        let mut edits = RowEdits::default();
        let mut statements = Vec::new();
        for row in &db.tables["people"].rows {
            let id = row.get(0).unwrap().get_value();
            match rng.below(4) {
                0 => {
                    edits.deletes.push(row.id);
                    statements.insert(0, format!("DELETE FROM people WHERE id = {id}"));
                }
                1 => {
                    let name = rng.pick(&["x", "it's", "é"]);
                    let age = rng.below(60) as i64 - 4;
                    edits.updates.push(update(
                        row.id,
                        &[("name", Some(text(name))), ("age", Some(int(age)))],
                    ));
                    statements.push(format!(
                        "UPDATE people SET name = {}, age = {age} WHERE id = {id}",
                        quote(name)
                    ));
                }
                2 => {
                    edits.updates.push(update(row.id, &[("age", None)]));
                    statements.push(format!("UPDATE people SET age = NULL WHERE id = {id}"));
                }
                _ => {}
            }
        }
        for _ in 0..rng.below(4) {
            // Sometimes a key that exists.
            let id = if rng.one_in(6) { 1 } else { key };
            key += 1;
            edits
                .inserts
                .push(row(&[("id", int(id)), ("name", text("novo"))]));
            statements.push(format!(
                "INSERT INTO people (id, name) VALUES ({id}, 'novo')"
            ));
        }

        let by_statements = one_by_one.transaction(|db| {
            for statement in &statements {
                db.execute(statement)?;
            }
            Ok(())
        });
        let together: Result<(), EditError> = db.edit_rows(&[("people", &edits)]);
        assert_eq!(
            by_statements.is_ok(),
            together.is_ok(),
            "round {round}: {statements:?} {by_statements:?} {together:?}"
        );
        assert_eq!(
            all(&db, "people"),
            all(&one_by_one, "people"),
            "round {round}"
        );
        check_index(&db);
    }
}
