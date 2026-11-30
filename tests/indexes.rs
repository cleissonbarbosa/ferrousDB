//! Indexes on several columns, on expressions and of some of the rows.

mod common;

use common::{run_all, text, Rng, TempDir};
use ferrous_db::{
    DataType, Fault, FerrousDB, Index, IndexKey, IndexType, IndexedValue, Real, RowEdits,
};

fn db(statements: &[&str]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    run_all(&mut db, statements);
    db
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

fn int(value: i64) -> Option<DataType> {
    Some(DataType::Integer(value))
}

fn txt(value: &str) -> Option<DataType> {
    Some(text(value))
}

/// The rows that an index has for some values.
fn found(db: &FerrousDB, index: &str, values: &[Option<DataType>]) -> Vec<usize> {
    let found = db.indexes[index].find_all(values);
    found.cloned().unwrap_or_default()
}

/// Fails if an index is not what one made from the rows there are would be.
fn assert_up_to_date(db: &FerrousDB) {
    for (name, index) in &db.indexes {
        let mut fresh = index.emptied();
        fresh.rebuild(&db.tables[index.table_name()]);
        assert!(fresh == *index, "{name}: {index:?}");
    }
    assert!(db.check_integrity().problems.is_empty());
}

#[test]
fn they_list_the_rows_by_all_that_they_are_on() {
    let db = db(&[
        "CREATE TABLE t (a INT, b TEXT, n REAL)",
        "CREATE INDEX both ON t (a, b DESC)",
        "CREATE INDEX lower ON t (lower(b))",
        "CREATE INDEX sum ON t ((a + n) DESC, b)",
        "CREATE INDEX some ON t (a) WHERE b IS NOT NULL AND n > 1",
        "INSERT INTO t VALUES (1, 'X', 1), (1, 'x', 2), (2, NULL, 3), (NULL, 'X', 4), (1, 'x', 5), (NULL, NULL, 6)",
    ]);
    assert_eq!(found(&db, "both", &[int(1), txt("x")]), [1, 4]);
    assert_eq!(found(&db, "both", &[int(2), None]), [2]);
    // With several keys, a row is in the index whatever it has.
    assert_eq!(found(&db, "both", &[None, None]), [5]);
    assert_eq!(found(&db, "both", &[None, txt("X")]), [3]);
    assert_eq!(found(&db, "both", &[int(1)]), [0; 0]);
    assert_eq!(found(&db, "lower", &[txt("x")]), [0, 1, 3, 4]);
    assert_eq!(
        db.indexes["lower"].find(&text("x")),
        Some(&vec![0, 1, 3, 4])
    );
    assert_eq!(found(&db, "lower", &[None]), [0; 0]);
    let real = |value: f64| Real::new(value).map(DataType::Real);
    assert_eq!(found(&db, "sum", &[real(3.0), txt("x")]), [1]);
    assert_eq!(found(&db, "sum", &[None, txt("X")]), [3]);
    // Only of the rows that the condition is true for.
    assert_eq!(found(&db, "some", &[int(1)]), [1, 4]);
    assert_eq!(found(&db, "some", &[int(2)]), [0; 0]);
    assert!(db.indexes["both"].iter_ordered().is_none());
    assert!(db.indexes["both"].find(&DataType::Integer(1)).is_none());
    assert_up_to_date(&db);
}

#[test]
fn they_follow_the_rows() {
    let mut db = db(&[
        "CREATE TABLE t (a INT, b TEXT, big TEXT AS (UPPER(b)) VIRTUAL)",
        "CREATE INDEX both ON t (a DESC, b)",
        "CREATE INDEX made ON t (big, a)",
        "CREATE INDEX some ON t (LENGTH(b)) WHERE a > 1",
        "INSERT INTO t (a, b) VALUES (1, 'x'), (2, 'yy'), (3, 'zzz')",
        "UPDATE t SET a = a + 1 WHERE b <> 'yy'",
    ]);
    assert_eq!(found(&db, "some", &[int(1)]), [0]);
    assert_eq!(found(&db, "both", &[int(4), txt("zzz")]), [2]);
    run_all(&mut db, &["UPDATE t SET b = 'q' WHERE a = 2"]);
    assert_eq!(found(&db, "made", &[txt("Q"), int(2)]), [0, 1]);
    run_all(&mut db, &["DELETE FROM t WHERE b = 'q'"]);
    assert_eq!(found(&db, "both", &[int(4), txt("zzz")]), [0]);
    assert_eq!(found(&db, "some", &[int(3)]), [0]);
    let edits = RowEdits {
        inserts: vec![[("a".to_string(), int(9)), ("b".to_string(), txt("new"))].into()],
        deletes: vec![3],
        ..RowEdits::default()
    };
    db.edit_rows(&[("t", &edits)]).unwrap();
    assert_eq!(found(&db, "made", &[txt("NEW"), int(9)]), [0]);
    assert_up_to_date(&db);

    // More rows than are moved one by one.
    let values: Vec<String> = (0..500).map(|n| format!("({n}, 'r{}')", n % 7)).collect();
    run_all(
        &mut db,
        &[
            &format!("INSERT INTO t (a, b) VALUES {}", values.join(", ")),
            "UPDATE t SET a = a % 10, b = b || 'x'",
            "DELETE FROM t WHERE a % 3 = 0",
        ],
    );
    assert_up_to_date(&db);

    run_all(
        &mut db,
        &[
            "BEGIN",
            "DELETE FROM t",
            "INSERT INTO t (a, b) VALUES (1, 'q')",
        ],
    );
    assert_up_to_date(&db);
    run_all(&mut db, &["ROLLBACK"]);
    assert_up_to_date(&db);
}

/// An expression can have no value for a row, which is refused as a whole.
#[test]
fn a_row_without_a_place_is_refused() {
    let mut db = db(&[
        "CREATE TABLE t (a INT, j TEXT)",
        "CREATE INDEX parts ON t ((100 / a))",
        "CREATE INDEX kinds ON t (json_extract(j, '$.type')) WHERE a > 5",
        "INSERT INTO t VALUES (1, '{\"type\": \"x\"}'), (9, '{\"type\": \"y\"}')",
    ]);
    assert_eq!(found(&db, "kinds", &[txt("y")]), [1]);
    let no_place =
        "Evaluation error: Index 'parts' has no place for a row: 100 / 0 divides by zero";
    refused(
        &mut db,
        &[
            ("INSERT INTO t VALUES (0, NULL)", no_place),
            ("INSERT INTO t VALUES (3, NULL), (0, NULL)", no_place),
            ("UPDATE t SET a = a - 1", no_place),
            (
                "INSERT INTO t VALUES (7, 'nope')",
                "Index 'kinds' has no place for a row: JSON_EXTRACT takes JSON",
            ),
        ],
    );
    run_all(&mut db, &["INSERT INTO t VALUES (2, 'nope')"]);
    refused(
        &mut db,
        &[
            (
                "UPDATE t SET a = 10 WHERE a = 2",
                "Index 'kinds' has no place",
            ),
            (
                "CREATE INDEX all_kinds ON t (json_extract(j, '$.type'))",
                "Index 'all_kinds' has no place for a row",
            ),
        ],
    );
    // More rows than are moved one by one.
    let values: Vec<String> = (1..300).map(|n| format!("({n}, NULL)")).collect();
    run_all(
        &mut db,
        &[&format!("INSERT INTO t VALUES {}", values.join(", "))],
    );
    refused(&mut db, &[("UPDATE t SET a = a - 299", no_place)]);
    assert_up_to_date(&db);
}

#[test]
fn those_that_make_no_sense_are_refused() {
    let mut db = db(&[
        "CREATE TABLE t (a INT, b TEXT)",
        "CREATE INDEX i ON t (a)",
        "CREATE INDEX j ON t (a, LOWER(b) DESC) WHERE a > 1",
        "CREATE VIEW v AS SELECT a FROM t",
    ]);
    refused(
        &mut db,
        &[
            (
                "CREATE INDEX k ON t (a)",
                "Column a of table 't' already has an index, 'i'",
            ),
            (
                "CREATE INDEX k ON t USING HASH (a)",
                "already has an index, 'i'",
            ),
            (
                "CREATE INDEX k ON t (a, lower(b) DESC) WHERE (a>1)",
                "Table 't' already has an index on (a, LOWER(b) DESC) WHERE a > 1, 'j'",
            ),
            ("CREATE INDEX i ON t (b)", "Index 'i' already exists"),
            ("CREATE INDEX k ON t (nope)", "Column 'nope' not found"),
            ("CREATE INDEX k ON t (b, nope)", "Column 'nope' not found"),
            (
                "CREATE INDEX k ON t (lower(nope))",
                "Column 'nope' not found",
            ),
            (
                "CREATE INDEX k ON t (a) WHERE nope > 1",
                "Column 'nope' not found",
            ),
            (
                "CREATE INDEX k ON t (a, b, a DESC)",
                "An index on a DESC more than once",
            ),
            (
                "CREATE INDEX k ON t (lower(a))",
                "LOWER takes TEXT, and a is INTEGER",
            ),
            (
                "CREATE INDEX k ON t (a) WHERE a + 1",
                "which is not a condition",
            ),
            (
                "CREATE INDEX k ON t ('a')",
                "the same for every row: name a column",
            ),
            (
                "CREATE INDEX k ON t ((1 + 1))",
                "the same for every row: name a column",
            ),
            (
                "CREATE INDEX k ON t (a) WHERE 1 = 1",
                "The WHERE of an index has to name a column",
            ),
            ("CREATE INDEX k ON t (rowid)", "Column 'rowid' not found"),
            (
                "CREATE INDEX k ON t ((rowid + a))",
                "Column 'rowid' not found",
            ),
            (
                "CREATE INDEX k ON t (a) WHERE rowid > 1",
                "Column 'rowid' not found",
            ),
            (
                "CREATE INDEX k ON t ((b || CURRENT_TIMESTAMP))",
                "An index cannot use CURRENT_TIMESTAMP",
            ),
            (
                "CREATE INDEX k ON t (a) WHERE b < CURRENT_TIMESTAMP",
                "The WHERE of an index cannot use CURRENT_TIMESTAMP",
            ),
            (
                "CREATE INDEX ON t (lower(b))",
                "An index on an expression needs a name",
            ),
            ("CREATE INDEX k ON v (a)", "'v' is a view, not a table"),
            (
                "CREATE UNIQUE INDEX k ON t (a, b)",
                "UNIQUE in CREATE INDEX",
            ),
            (
                "CREATE INDEX k ON t (a NULLS LAST, b)",
                "NULLS FIRST or LAST",
            ),
        ],
    );
    // Others on the same column are others.
    run_all(
        &mut db,
        &[
            "CREATE INDEX k ON t (a DESC)",
            "CREATE INDEX l ON t (a) WHERE b IS NULL",
            "CREATE INDEX ON t (b, a)",
            "CREATE INDEX IF NOT EXISTS k ON t (b)",
        ],
    );
    assert!(db.indexes.contains_key("t_b_a"));
    assert_eq!(db.indexes["k"].to_sql("k"), "CREATE INDEX k ON t (a DESC)");
}

#[test]
fn they_are_written_back_and_kept_in_the_file() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE \"a t\" (\"x y\" INT, b TEXT)",
            "INSERT INTO \"a t\" VALUES (1, 'p'), (2, NULL)",
            "CREATE INDEX one ON \"a t\" (\"x y\")",
            "CREATE INDEX two ON \"a t\" (b, \"x y\" DESC) WHERE \"x y\" > 1 OR b = 'it''s'",
            "CREATE INDEX three ON \"a t\" ((\"x y\" * 2), upper(b) DESC)",
            "CREATE INDEX four ON \"a t\" (b DESC)",
        ],
    );
    let expected = [
        ("one", "CREATE INDEX one ON \"a t\" (\"x y\")"),
        (
            "two",
            "CREATE INDEX two ON \"a t\" (b, \"x y\" DESC) WHERE \"x y\" > 1 OR b = 'it''s'",
        ),
        (
            "three",
            "CREATE INDEX three ON \"a t\" ((\"x y\" * 2), UPPER(b) DESC)",
        ),
        ("four", "CREATE INDEX four ON \"a t\" (b DESC)"),
    ];
    let saved = db.to_bytes().unwrap();
    drop(db);
    assert_eq!(std::fs::read(dir.db_file()).unwrap(), saved);
    let db = FerrousDB::open(dir.db_file()).unwrap();
    assert_eq!(db.to_bytes().unwrap(), saved);
    assert_up_to_date(&db);
    let mut copy = FerrousDB::in_memory();
    run_all(
        &mut copy,
        &[
            "CREATE TABLE \"a t\" (\"x y\" INT, b TEXT)",
            "INSERT INTO \"a t\" VALUES (1, 'p'), (2, NULL)",
        ],
    );
    for (name, sql) in expected {
        assert_eq!(db.indexes[name].to_sql(name), sql);
        run_all(&mut copy, &[sql]);
    }
    assert_eq!(copy.indexes, db.indexes);
    assert_eq!(copy.to_bytes().unwrap(), saved);
    for at in 0..saved.len() {
        let mut damaged = saved.clone();
        damaged[at] ^= 0x10;
        assert!(FerrousDB::from_bytes(&damaged).is_err(), "byte {at}");
    }
}

/// A join looks rows up only in an index that has them all.
#[test]
fn a_join_is_the_same_whatever_indexes_there_are() {
    let tables = [
        "CREATE TABLE a (id INT PRIMARY KEY, n INT)",
        "CREATE TABLE b (n INT, s TEXT)",
        "INSERT INTO a VALUES (1, 1), (2, 2), (3, 2), (4, NULL)",
        "INSERT INTO b VALUES (1, 'x'), (2, 'y'), (2, 'z'), (NULL, 'w'), (3, 'v')",
    ];
    let query = "SELECT a.id, b.s FROM a JOIN b ON a.n = b.n";
    let plain = db(&tables).query(query).unwrap();
    for index in [
        "CREATE INDEX i ON b (n) WHERE s <> 'y'",
        "CREATE INDEX i ON b (n, s)",
        "CREATE INDEX i ON b ((n + 0))",
        "CREATE INDEX i ON b (n DESC)",
        "CREATE INDEX i ON b (n)",
    ] {
        let mut db = db(&tables);
        run_all(&mut db, &[index]);
        assert_eq!(db.query(query).unwrap(), plain, "{index}");
    }
}

#[test]
fn they_follow_the_names_of_tables_and_columns() {
    let mut db = db(&[
        "CREATE TABLE t (a INT, b TEXT, c INT)",
        "CREATE INDEX both ON t (a, b)",
        "CREATE INDEX made ON t ((a * 2)) WHERE b <> 'a' AND a > 0",
        "CREATE INDEX alone ON t ((c + 1)) WHERE c > 0",
        "INSERT INTO t VALUES (1, 'x', 5), (2, 'a', 6)",
        // The two at the same time.
        "ALTER TABLE t RENAME COLUMN a TO z, RENAME COLUMN b TO a, RENAME COLUMN z TO b, RENAME TO u",
    ]);
    assert_eq!(db.indexes["both"].to_sql("i"), "CREATE INDEX i ON u (b, a)");
    assert_eq!(
        db.indexes["made"].to_sql("i"),
        "CREATE INDEX i ON u ((b * 2)) WHERE a <> 'a' AND b > 0"
    );
    assert_eq!(found(&db, "made", &[int(2)]), [0]);
    assert_up_to_date(&db);
    let on_others = "index 'both' is on it and on others";
    refused(
        &mut db,
        &[
            ("ALTER TABLE u DROP COLUMN a", "on it and on others"),
            (
                "ALTER TABLE u MODIFY COLUMN b TEXT",
                "* takes INTEGER or REAL, and b is TEXT",
            ),
        ],
    );
    run_all(&mut db, &["DROP INDEX made"]);
    refused(&mut db, &[("ALTER TABLE u DROP COLUMN a", on_others)]);
    run_all(&mut db, &["ALTER TABLE u MODIFY COLUMN b TEXT"]);
    assert_eq!(found(&db, "both", &[txt("1"), txt("x")]), [0]);
    // One that is only on what goes away goes with it.
    run_all(&mut db, &["ALTER TABLE u DROP COLUMN c"]);
    assert!(!db.indexes.contains_key("alone"));
    assert_up_to_date(&db);
    run_all(&mut db, &["DROP TABLE u"]);
    assert!(db.indexes.is_empty());
}

#[test]
fn the_library_makes_them_and_tells_those_that_are_wrong() {
    let mut db = db(&[
        "CREATE TABLE t (a INT, b TEXT)",
        "INSERT INTO t VALUES (1, 'x')",
    ]);
    let keys = vec![
        IndexKey {
            on: IndexedValue::Expression("lower( b )".to_string()),
            descending: true,
        },
        IndexKey::column("a"),
    ];
    let index = Index::on(
        "t".to_string(),
        keys,
        Some("a > 0".to_string()),
        IndexType::BTree,
    );
    assert!(db.create_index_on(None, index.clone()).is_err());
    let name = db.create_index_on(Some("i".to_string()), index).unwrap();
    assert_eq!(name, "i");
    assert_eq!(db.indexes["i"].column_name(), None);
    assert_eq!(db.indexes["i"].condition(), Some("a > 0"));
    assert_eq!(db.indexes["i"].columns(), ["a", "b"]);
    assert_eq!(found(&db, "i", &[txt("x"), int(1)]), [0]);
    assert!(db.check_integrity().problems.is_empty());

    db.indexes
        .insert("empty".to_string(), db.indexes["i"].emptied());
    let lost = Index::on(
        "t".to_string(),
        vec![IndexKey::column("a"), IndexKey::column("nope")],
        None,
        IndexType::BTree,
    );
    db.indexes.insert("lost".to_string(), lost);
    let faults: Vec<Fault> = (db.check_integrity().problems.into_iter())
        .map(|problem| problem.fault)
        .collect();
    assert_eq!(
        faults,
        [
            Fault::IndexOutOfDate("empty".to_string()),
            Fault::IndexOnNothing("lost".to_string())
        ]
    );
    // They are in nobody's way.
    run_all(
        &mut db,
        &[
            "INSERT INTO t VALUES (2, 'y')",
            "UPDATE t SET a = a + 1",
            "DELETE FROM t",
        ],
    );
}

/// Random changes on a table with indexes of all kinds, some of which fail.
#[test]
fn random_changes_keep_them_up_to_date() {
    let mut random = Rng::new(common::seed(0x77aa_1133_9955_2244));
    for _ in 0..common::rounds(8) {
        let mut db = db(&[
            "CREATE TABLE t (a INT, b TEXT, c INT CHECK (c < 20))",
            "CREATE INDEX one ON t (a)",
            "CREATE INDEX two ON t (b DESC, a)",
            "CREATE INDEX three ON t ((a + c)) WHERE b > 'b'",
            "CREATE INDEX four ON t ((60 / (c - 7)), b, a DESC) WHERE c IS NOT NULL",
        ]);
        for _ in 0..120 {
            let number = |random: &mut Rng| match random.below(8) {
                0 => "NULL".to_string(),
                _ => random.below(22).to_string(),
            };
            let letter = random.pick(&["'a'", "'b'", "'c'", "NULL"]);
            let (x, y) = (number(&mut random), number(&mut random));
            let sql = match random.below(5) {
                0 | 1 => format!("INSERT INTO t VALUES ({x}, {letter}, {y}), ({y}, {letter}, {x})"),
                2 => format!("UPDATE t SET a = {x}, b = {letter} WHERE c < {y}"),
                3 => format!("UPDATE t SET c = c + 1 WHERE a > {x}"),
                _ => format!("DELETE FROM t WHERE a = {x} OR c = {y}"),
            };
            let before = db.clone();
            if db.execute(&sql).is_err() {
                assert!(db == before, "{sql}");
            }
            assert_up_to_date(&db);
        }
    }
}
