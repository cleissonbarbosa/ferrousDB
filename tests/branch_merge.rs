//! What a merge of a branch leaves: the rows of both branches, and the tables,
//! views, indexes and triggers that either of them made, changed or dropped.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::{
    branches::{applied_without_conflicts, kinds, Branches},
    rounds, seed, Rng,
};
use ferrous_db::{
    ExecutionLimits, FerrousDBError, MergeReport,
    MergeStrategy::{self, Fail, Ours, Theirs},
    RowChange,
};
use serde_json::Value;

const TABLE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER)";
const TWO_ROWS: &str = "INSERT INTO t VALUES (1, 1), (2, 2)";

/// What the only conflict there is says, which is of this kind.
#[track_caller]
fn conflict<'a>(report: &'a MergeReport, kind: &str) -> &'a str {
    assert_eq!(kinds(report), [kind], "{report:?}");
    &report.conflicts[0].detail
}

/// Nothing is merged, and what there was is as it was.
#[track_caller]
fn refuses_to_merge(db: &mut Branches, strategy: MergeStrategy) -> MergeReport {
    let before = db.contents();
    let report = db.merge(strategy);
    assert!(!report.applied, "{report:?}");
    assert_eq!(db.contents(), before);
    report
}

// ---------------------------------------------------------------------------
// The definition of a table and its rows are told apart
// ---------------------------------------------------------------------------

#[test]
fn the_rows_of_both_branches_come_together() {
    for strategy in [Fail, Ours, Theirs] {
        let mut db = Branches::new(
            &[TABLE, TWO_ROWS],
            &[
                "INSERT INTO t VALUES (3, 3)",
                "UPDATE t SET a = 10 WHERE id = 1",
            ],
            &["INSERT INTO t VALUES (4, 4), (5, 5)"],
        );
        let preview = db.preview(strategy);
        let report = db.merge(strategy);
        applied_without_conflicts(&report);
        assert_eq!(report.row_changes, preview.row_changes);
        assert_eq!(report.row_changes.len(), 2);
        assert!(report.schema_changes.is_empty());
        assert_eq!(
            db.rows("SELECT * FROM t ORDER BY id"),
            ["1 10", "2 2", "3 3", "4 4", "5 5"]
        );
    }
}

#[test]
fn a_table_dropped_on_the_branch_goes_only_if_main_did_not_change_it() {
    for ours in ["INSERT INTO t VALUES (3, 3)", "UPDATE t SET a = 9"] {
        let mut db = Branches::new(&[TABLE, TWO_ROWS], &["DROP TABLE t"], &[ours]);
        let report = refuses_to_merge(&mut db, Fail);
        assert_eq!(
            conflict(&report, "schema_drop_conflict"),
            "Table 't' was dropped on 'b' but modified on 'main'"
        );

        let before = db.contents();
        assert!(db.merge(Ours).applied);
        assert_eq!(db.contents(), before);
        let report = db.merge(Theirs);
        assert_eq!(report.schema_changes, ["DROP TABLE t"]);
        assert!(db.contents().0.is_empty());
    }
    let mut db = Branches::new(&[TABLE, TWO_ROWS], &["DROP TABLE t"], &[]);
    applied_without_conflicts(&db.merge(Fail));
    assert!(db.contents().0.is_empty());
}

#[test]
fn a_table_dropped_on_main_does_not_lose_the_rows_of_the_branch_unsaid() {
    let new = || {
        Branches::new(
            &[TABLE, "CREATE INDEX i ON t (a)", TWO_ROWS],
            &["INSERT INTO t VALUES (3, 3)"],
            &["DROP TABLE t"],
        )
    };
    let report = refuses_to_merge(&mut new(), Fail);
    assert_eq!(
        conflict(&report, "schema_drop_conflict"),
        "Table 't' was dropped on 'main' but modified on 'b'"
    );

    let mut db = new();
    assert!(db.merge(Ours).applied);
    assert!(db.contents().0.is_empty());
    let report = db.merge(Theirs);
    assert_eq!(report.schema_changes, [TABLE, "CREATE INDEX i ON t (a)"]);
    assert_eq!(db.rows("SELECT * FROM t"), ["1 1", "2 2", "3 3"]);

    // Without a change on the branch there is nothing to say.
    let mut db = Branches::new(&[TABLE, TWO_ROWS], &[], &["DROP TABLE t"]);
    applied_without_conflicts(&db.merge(Fail));
    assert!(db.contents().0.is_empty());
}

#[test]
fn a_table_changed_on_both_stays_as_it_is_on_main() {
    let mut db = Branches::new(
        &[TABLE, TWO_ROWS],
        &[
            "ALTER TABLE t ADD COLUMN c TEXT",
            "INSERT INTO t VALUES (3, 3, 'x')",
            "CREATE INDEX i ON t (c)",
        ],
        &["ALTER TABLE t ADD COLUMN d TEXT"],
    );
    for strategy in [Fail, Theirs] {
        let report = refuses_to_merge(&mut db, strategy);
        let detail = conflict(&report, "schema_modify_conflict");
        assert!(detail.contains("without the rows"), "{detail}");
    }
    let report = db.merge(Ours);
    assert!(report.applied && report.schema_changes.is_empty());
    assert_eq!(db.rows("SELECT * FROM t"), ["1 1 NULL", "2 2 NULL"]);
}

#[test]
fn a_change_that_is_not_a_new_column_has_to_be_made_by_hand() {
    for change in [
        "ALTER TABLE t DROP COLUMN a",
        "ALTER TABLE t RENAME COLUMN a TO b",
        "ALTER TABLE t MODIFY COLUMN a TEXT",
        "ALTER TABLE t ADD CONSTRAINT more CHECK (a > 0)",
        "ALTER TABLE t ADD COLUMN c INTEGER, ADD CONSTRAINT one UNIQUE (c)",
    ] {
        let later = "INSERT INTO t (id) VALUES (3)";
        let mut db = Branches::new(&[TABLE, TWO_ROWS], &[change, later], &[]);
        for strategy in [Fail, Theirs] {
            let report = refuses_to_merge(&mut db, strategy);
            conflict(&report, "schema_alter_unsupported");
        }
        assert!(db.merge(Ours).applied);
        assert_eq!(db.rows("SELECT id, a FROM t"), ["1 1", "2 2"]);

        db.run(&[change]);
        applied_without_conflicts(&db.merge(Fail));
        assert_eq!(db.rows("SELECT id FROM t"), ["1", "2", "3"]);
    }
}

#[test]
fn new_columns_come_where_they_are_on_the_branch() {
    let mut db = Branches::new(
        &[TABLE, TWO_ROWS],
        &[
            "ALTER TABLE t ADD COLUMN last TEXT DEFAULT 'l'",
            "ALTER TABLE t ADD COLUMN one INTEGER FIRST",
            "ALTER TABLE t ADD COLUMN two INTEGER AFTER one",
            "ALTER TABLE t ADD COLUMN twice INTEGER AS (a * 2) STORED AFTER a",
            "INSERT INTO t (one, two, id, a) VALUES (7, 8, 3, 3)",
            "UPDATE t SET two = 6 WHERE id = 1",
        ],
        &["INSERT INTO t VALUES (4, 4)", "DELETE FROM t WHERE id = 2"],
    );
    let report = db.merge(Fail);
    applied_without_conflicts(&report);
    assert_eq!(
        report.schema_changes,
        ["ALTER TABLE t ADD COLUMN one INTEGER FIRST, \
             ADD COLUMN two INTEGER AFTER one, \
             ADD COLUMN twice INTEGER GENERATED ALWAYS AS (a * 2) STORED, \
             ADD COLUMN last TEXT DEFAULT 'l'"]
    );
    assert_eq!(
        db.rows("SELECT * FROM t ORDER BY id"),
        ["NULL 6 1 1 2 l", "7 8 3 3 6 l", "NULL NULL 4 4 8 l"]
    );
    let diff = db.conn.branch_diff("main", "b").unwrap();
    assert_eq!(diff.schema_changes, [""; 0]);
}

#[test]
fn a_column_dropped_on_main_does_not_move_the_values() {
    let base = [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, x INTEGER, y INTEGER)",
        "INSERT INTO t VALUES (1, 1, 1), (2, 2, 2)",
    ];
    let drop = ["ALTER TABLE t DROP COLUMN x"];
    let mut db = Branches::new(&base, &["UPDATE t SET y = 5 WHERE id = 1"], &drop);
    applied_without_conflicts(&db.merge(Theirs));
    assert_eq!(db.rows("SELECT * FROM t"), ["1 5", "2 2"]);

    // What the branch wrote in it has nowhere to go.
    let theirs = [
        "UPDATE t SET x = 10, y = 5 WHERE id = 1",
        "INSERT INTO t VALUES (3, 3, 3)",
    ];
    let mut db = Branches::new(&base, &theirs, &drop);
    for strategy in [Fail, Theirs] {
        let report = refuses_to_merge(&mut db, strategy);
        let detail = conflict(&report, "schema_modify_conflict");
        assert!(detail.starts_with("Column 'x' of 't' was dropped on 'main'"));
    }
    assert!(db.merge(Ours).applied);
    assert_eq!(db.rows("SELECT * FROM t"), ["1 5", "2 2", "3 3"]);
}

#[test]
fn rows_are_read_with_the_type_that_a_column_has_on_main() {
    let base = [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT)",
        "INSERT INTO t VALUES (1, '1'), (2, '2')",
    ];
    let retyped = ["ALTER TABLE t MODIFY COLUMN a INTEGER"];
    let theirs = [
        "INSERT INTO t VALUES (3, '30')",
        "DELETE FROM t WHERE id = 2",
    ];
    let mut db = Branches::new(&base, &theirs, &retyped);
    applied_without_conflicts(&db.merge(Fail));
    assert_eq!(db.rows("SELECT * FROM t WHERE a < 100"), ["1 1", "3 30"]);

    let theirs = [
        "UPDATE t SET a = 'x' WHERE id = 1",
        "CREATE INDEX i ON t (a)",
    ];
    let mut db = Branches::new(&base, &theirs, &retyped);
    for strategy in [Fail, Theirs] {
        let report = refuses_to_merge(&mut db, strategy);
        let detail = conflict(&report, "schema_modify_conflict");
        assert!(detail.starts_with("Column 'a' of 't' is of another type"));
    }
    let report = db.merge(Ours);
    assert!(report.applied && report.schema_changes.is_empty());
    assert_eq!(db.rows("SELECT * FROM t"), ["1 1", "2 2"]);
}

// ---------------------------------------------------------------------------
// Which rows are the same one
// ---------------------------------------------------------------------------

#[test]
fn rows_are_the_same_by_their_primary_key() {
    // It has another row id on each branch.
    let mut db = Branches::new(
        &[TABLE, TWO_ROWS],
        &[
            "DELETE FROM t WHERE id = 1",
            "INSERT INTO t VALUES (1, 100)",
        ],
        &["INSERT INTO t VALUES (3, 3)"],
    );
    let report = db.merge(Fail);
    applied_without_conflicts(&report);
    assert!(matches!(
        &report.row_changes[..],
        [RowChange::Update { row_id: 1, .. }]
    ));
    assert_eq!(db.rows("SELECT * FROM t"), ["1 100", "2 2", "3 3"]);

    // The same ones added on both, in another order.
    let mut db = Branches::new(
        &[TABLE],
        &["INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)"],
        &["INSERT INTO t VALUES (3, 3), (2, 2), (4, 4)"],
    );
    let report = db.merge(Fail);
    applied_without_conflicts(&report);
    assert_eq!(report.row_changes.len(), 1);
    assert_eq!(db.rows("SELECT * FROM t"), ["3 3", "2 2", "4 4", "1 1"]);
}

#[test]
fn a_key_added_on_both_with_other_values_is_a_conflict() {
    let new = || {
        Branches::new(
            &["CREATE TABLE t (x TEXT, y INTEGER, a INTEGER, PRIMARY KEY (x, y))"],
            &["INSERT INTO t VALUES ('k', 1, 10), ('k', 2, 20)"],
            &["INSERT INTO t VALUES ('k', 3, 30), ('k', 1, 11)"],
        )
    };
    let report = refuses_to_merge(&mut new(), Fail);
    assert_eq!(
        conflict(&report, "row_conflict"),
        "A row with x = 'k', y = 1 was added to 't' on both 'main' and 'b', with other values on each"
    );
    let told = &report.conflicts[0];
    assert_eq!(told.row_id, Some(2));
    assert_eq!(told.ours.as_ref().unwrap()[2], 11);
    assert_eq!(told.theirs.as_ref().unwrap()[2], 10);

    for (strategy, merged) in [(Ours, "k 1 11"), (Theirs, "k 1 10")] {
        let mut db = new();
        assert!(db.merge(strategy).applied);
        assert_eq!(db.rows("SELECT * FROM t"), ["k 3 30", merged, "k 2 20"]);
    }
}

#[test]
fn a_row_whose_key_changed_is_still_the_same() {
    let base = [
        TABLE,
        TWO_ROWS,
        "CREATE TABLE child (id INTEGER PRIMARY KEY, \
         t_id INTEGER REFERENCES t (id) ON UPDATE CASCADE ON DELETE CASCADE)",
        "INSERT INTO child VALUES (1, 1), (2, 2)",
    ];
    let mut db = Branches::new(
        &base,
        &["UPDATE t SET id = 10 WHERE id = 1"],
        &[
            "UPDATE t SET a = 5 WHERE id = 2",
            "INSERT INTO child VALUES (3, 1)",
        ],
    );
    applied_without_conflicts(&db.merge(Fail));
    assert_eq!(db.rows("SELECT * FROM t"), ["10 1", "2 5"]);
    // The one that only main has follows it too.
    assert_eq!(db.rows("SELECT * FROM child"), ["1 10", "2 2", "3 10"]);

    let mut db = Branches::new(
        &base,
        &["UPDATE t SET id = 10 WHERE id = 1"],
        &["UPDATE t SET id = 11 WHERE id = 1"],
    );
    let report = refuses_to_merge(&mut db, Fail);
    assert_eq!(kinds(&report), ["row_conflict", "row_conflict"]);
    assert_eq!(
        report.conflicts[1].detail,
        "Row 1 in 't' was modified on both 'main' and 'b'"
    );
    assert!(db.merge(Theirs).applied);
    assert_eq!(db.rows("SELECT * FROM t"), ["10 1", "2 2"]);
    assert_eq!(db.rows("SELECT * FROM child"), ["1 10", "2 2"]);

    // Two that swap them, which no order of two updates can do.
    let mut db = Branches::new(
        &[TABLE, TWO_ROWS],
        &[
            "UPDATE t SET id = 3 WHERE id = 1",
            "UPDATE t SET id = 1 WHERE id = 2",
            "UPDATE t SET id = 2 WHERE id = 3",
        ],
        &["INSERT INTO t VALUES (9, 9)"],
    );
    applied_without_conflicts(&db.merge(Fail));
    assert_eq!(
        db.rows("SELECT * FROM t ORDER BY id"),
        ["1 2", "2 1", "9 9"]
    );
}

#[test]
fn a_row_deleted_on_one_branch_and_changed_on_the_other_is_a_conflict() {
    let new = |theirs, ours| Branches::new(&[TABLE, TWO_ROWS], &[theirs], &[ours]);
    let [delete, update] = [
        "DELETE FROM t WHERE id = 1",
        "UPDATE t SET a = 7 WHERE id = 1",
    ];
    let mut db = new(delete, update);
    let report = refuses_to_merge(&mut db, Fail);
    assert_eq!(
        conflict(&report, "row_conflict"),
        "Row 1 in 't' was modified on 'main' and deleted on 'b'"
    );
    assert!(db.merge(Theirs).applied);
    assert_eq!(db.rows("SELECT * FROM t"), ["2 2"]);

    let mut db = new(update, delete);
    let report = refuses_to_merge(&mut db, Fail);
    assert_eq!(
        conflict(&report, "row_conflict"),
        "Row 1 in 't' was deleted on 'main' and modified on 'b'"
    );
    assert!(db.merge(Theirs).applied);
    assert_eq!(db.rows("SELECT * FROM t ORDER BY id"), ["1 7", "2 2"]);

    let report = new(delete, delete).merge(Fail);
    applied_without_conflicts(&report);
    assert!(report.row_changes.is_empty());
}

#[test]
fn without_a_key_rows_added_on_both_are_the_same_by_their_values() {
    let mut db = Branches::new(
        &[
            "CREATE TABLE n (a INTEGER, b TEXT)",
            "INSERT INTO n VALUES (1, 'x'), (1, 'x'), (2, NULL)",
        ],
        &[
            "INSERT INTO n VALUES (5, NULL), (6, 'b'), (5, NULL), (7, 'b')",
            "UPDATE n SET b = 'b' WHERE a = 2",
            "DELETE FROM n WHERE rowid = 1",
        ],
        &["INSERT INTO n VALUES (8, 'm'), (5, NULL), (7, 'b')"],
    );
    applied_without_conflicts(&db.merge(Fail));
    // Main had one of the two that are the same.
    assert_eq!(
        db.rows("SELECT * FROM n"),
        ["1 x", "2 b", "8 m", "5 NULL", "7 b", "6 b", "5 NULL"]
    );
}

#[test]
fn a_second_merge_brings_nothing_again() {
    let mut db = Branches::new(
        &[
            TABLE,
            TWO_ROWS,
            "CREATE TABLE n (a INTEGER)",
            "INSERT INTO n VALUES (1)",
        ],
        &[
            "INSERT INTO t VALUES (3, 3)",
            "DELETE FROM t WHERE id = 1",
            "INSERT INTO n VALUES (2), (2)",
            "ALTER TABLE t ADD COLUMN c TEXT DEFAULT 'c'",
            "CREATE TABLE z (id INTEGER PRIMARY KEY)",
            "INSERT INTO z VALUES (9)",
            "CREATE VIEW v AS SELECT id FROM z",
            "CREATE UNIQUE INDEX i ON t (a)",
        ],
        &["INSERT INTO t VALUES (4, 4)", "INSERT INTO n VALUES (3)"],
    );
    applied_without_conflicts(&db.merge(Fail));
    let merged = db.contents();
    for strategy in [Fail, Ours, Theirs] {
        let again = db.merge(strategy);
        applied_without_conflicts(&again);
        assert!(again.schema_changes.is_empty() && again.row_changes.is_empty());
        assert_eq!(db.contents(), merged);
    }
}

// ---------------------------------------------------------------------------
// Keys and constraints of the rows of both
// ---------------------------------------------------------------------------

#[test]
fn rows_of_both_with_the_same_in_a_unique_column_are_a_conflict() {
    let tables: [(&[&str], &str); 3] = [
        (
            &["CREATE TABLE t (id INTEGER PRIMARY KEY, mail TEXT UNIQUE)"],
            "UNIQUE (mail)",
        ),
        (
            &["CREATE TABLE t (id INTEGER PRIMARY KEY, mail TEXT, CONSTRAINT one UNIQUE (mail))"],
            "UNIQUE (mail)",
        ),
        (
            &[
                "CREATE TABLE t (id INTEGER PRIMARY KEY, mail TEXT)",
                "CREATE UNIQUE INDEX u ON t (LOWER(mail))",
            ],
            "the unique index 'u'",
        ),
    ];
    for (table, told) in tables {
        let base = [table, &["INSERT INTO t VALUES (1, 'a'), (2, NULL)"]].concat();
        let new = || {
            Branches::new(
                &base,
                &[
                    "INSERT INTO t VALUES (3, 'm'), (4, NULL)",
                    "UPDATE t SET mail = 'b' WHERE id = 1",
                ],
                &["INSERT INTO t VALUES (5, 'm'), (6, 'n')"],
            )
        };
        let report = refuses_to_merge(&mut new(), Fail);
        assert_eq!(
            conflict(&report, "unique_conflict"),
            format!("In 't', row 3 on 'b' and row 3 on 'main' would have the same in {told}")
        );
        for (strategy, merged) in [
            (Ours, ["1 b", "2 NULL", "4 NULL", "5 m", "6 n"]),
            (Theirs, ["1 b", "2 NULL", "3 m", "4 NULL", "6 n"]),
        ] {
            let mut db = new();
            assert!(db.merge(strategy).applied);
            assert_eq!(db.rows("SELECT * FROM t ORDER BY id"), merged);
        }
    }
}

#[test]
fn what_only_main_wants_to_be_unique_can_be_more_than_the_branch_has() {
    let mut db = Branches::new(
        &[TABLE, TWO_ROWS],
        &["INSERT INTO t VALUES (3, 7), (4, 7)"],
        &["CREATE UNIQUE INDEX u ON t (a)"],
    );
    for strategy in [Fail, Theirs] {
        let report = refuses_to_merge(&mut db, strategy);
        assert_eq!(
            conflict(&report, "unique_conflict"),
            "In 't', row 3 on 'b' and row 4 on 'b' would have the same in the unique index 'u'"
        );
    }
    assert!(db.merge(Ours).applied);
    assert_eq!(db.rows("SELECT * FROM t"), ["1 1", "2 2"]);

    // It is told once, though settling another has them looked at again.
    let mut db = Branches::new(
        &[TABLE, TWO_ROWS],
        &["INSERT INTO t VALUES (3, 7), (4, 7), (5, 5)"],
        &[
            "CREATE UNIQUE INDEX u ON t (a)",
            "INSERT INTO t VALUES (6, 5)",
        ],
    );
    let report = refuses_to_merge(&mut db, Theirs);
    assert_eq!(kinds(&report), ["unique_conflict"; 2], "{report:?}");
}

#[test]
fn an_index_that_the_branch_dropped_does_not_hold_its_rows() {
    let unique = "CREATE UNIQUE INDEX u ON t (a)";
    for again in [None, Some("CREATE INDEX u ON t (a)")] {
        let theirs = ["DROP INDEX u", "INSERT INTO t VALUES (3, 7)"];
        let theirs: Vec<&str> = theirs.into_iter().chain(again).collect();
        let mut db = Branches::new(
            &[TABLE, TWO_ROWS, unique],
            &theirs,
            &["INSERT INTO t VALUES (4, 7)"],
        );
        applied_without_conflicts(&db.merge(Fail));
        assert_eq!(db.rows("SELECT * FROM t"), ["1 1", "2 2", "4 7", "3 7"]);
        assert_eq!(db.indexes(), Vec::from_iter(again));
    }
}

#[test]
fn tables_and_rows_come_in_an_order_that_their_foreign_keys_allow() {
    let mut db = Branches::new(
        &[TABLE],
        &[
            "CREATE TABLE z (id INTEGER PRIMARY KEY)",
            "CREATE TABLE y (id INTEGER PRIMARY KEY, z INTEGER REFERENCES z (id))",
            "CREATE TABLE a (id INTEGER PRIMARY KEY, y INTEGER REFERENCES y (id), \
             up INTEGER REFERENCES a (id))",
            "ALTER TABLE t ADD COLUMN z INTEGER REFERENCES z (id)",
            "INSERT INTO z VALUES (1)",
            "INSERT INTO y VALUES (1, 1)",
            "INSERT INTO a VALUES (2, 1, NULL)",
            "INSERT INTO a VALUES (1, 1, 2)",
            "UPDATE a SET up = 1 WHERE id = 2",
            "INSERT INTO t VALUES (1, 1, 1)",
        ],
        &[],
    );
    let report = db.merge(Fail);
    applied_without_conflicts(&report);
    let made = |sql: &str| {
        let mut changes = report.schema_changes.iter();
        changes.position(|change| change.starts_with(sql)).unwrap()
    };
    assert!(made("CREATE TABLE z") < made("CREATE TABLE y"));
    assert!(made("CREATE TABLE y") < made("CREATE TABLE a"));
    assert!(made("CREATE TABLE z") < made("ALTER TABLE t"));
    assert_eq!(db.rows("SELECT * FROM a"), ["2 1 1", "1 1 2"]);

    // And they go the other way round.
    let mut db = Branches::new(
        &[
            "CREATE TABLE a (id INTEGER PRIMARY KEY)",
            "CREATE TABLE b (id INTEGER PRIMARY KEY, a INTEGER REFERENCES a (id))",
            "INSERT INTO a VALUES (1)",
            "INSERT INTO b VALUES (1, 1)",
        ],
        &["DROP TABLE b", "DROP TABLE a"],
        &[],
    );
    let report = db.merge(Fail);
    applied_without_conflicts(&report);
    assert_eq!(report.schema_changes, ["DROP TABLE b", "DROP TABLE a"]);
}

#[test]
fn a_merge_that_breaks_a_constraint_changes_nothing() {
    for (base, theirs, ours, told) in [
        (
            "CREATE TABLE child (t_id INTEGER REFERENCES t (id))",
            "INSERT INTO child VALUES (2)",
            "DELETE FROM t WHERE id = 2",
            "FOREIGN KEY",
        ),
        (
            "CREATE TABLE other (a INTEGER)",
            "INSERT INTO t VALUES (3, -3)",
            "ALTER TABLE t ADD CONSTRAINT more CHECK (a > 0)",
            "CHECK",
        ),
        (
            "CREATE TABLE other (a INTEGER)",
            "INSERT INTO t VALUES (3, NULL)",
            "ALTER TABLE t MODIFY COLUMN a INTEGER NOT NULL",
            "NULL",
        ),
    ] {
        for strategy in [Fail, Ours, Theirs] {
            let mut db = Branches::new(
                &[TABLE, TWO_ROWS, base],
                &[theirs, "CREATE TABLE z (a INTEGER)"],
                &[ours],
            );
            let before = db.contents();
            let refused = db.conn.branch_merge("b", strategy, false).unwrap_err();
            assert!(refused.to_string().contains(told), "{refused}");
            assert!(!db.conn.in_transaction());
            assert_eq!(db.contents(), before);
        }
    }
}

// ---------------------------------------------------------------------------
// Tables that are made again
// ---------------------------------------------------------------------------

#[test]
fn a_table_that_is_replaced_has_all_the_rows_of_the_branch() {
    let of_b = "CREATE TRIGGER of_b AFTER INSERT ON t FOR EACH ROW BEGIN INSERT INTO other VALUES (1); END";
    let writes = "CREATE TRIGGER writes AFTER INSERT ON other FOR EACH ROW \
                  BEGIN DELETE FROM t WHERE id = NEW.a; END";
    let reads = "CREATE VIEW reads AS SELECT \"id\" FROM t";
    let reads_it = "CREATE VIEW reads_it AS SELECT \"id\" FROM \"reads\"";
    let on_b = "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT)";
    let new = || {
        Branches::new(
            &["CREATE TABLE other (a INTEGER)"],
            &[
                on_b,
                "INSERT INTO t VALUES (1, 'b'), (2, 'b'), (3, 'b')",
                of_b,
            ],
            &[
                "CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT, c INTEGER)",
                "INSERT INTO t VALUES (1, 'b', 1), (7, 'm', 1)",
                "CREATE INDEX of_main ON t (c)",
                reads,
                reads_it,
                writes,
            ],
        )
    };
    let report = refuses_to_merge(&mut new(), Fail);
    conflict(&report, "schema_add_conflict");

    let mut db = new();
    let report = db.merge(Theirs);
    assert!(report.applied);
    assert_eq!(
        report.schema_changes,
        [
            "DROP TRIGGER writes",
            "DROP VIEW reads_it",
            "DROP VIEW reads",
            "DROP TABLE t",
            on_b,
            reads,
            reads_it,
            writes,
            of_b,
        ]
    );
    assert_eq!(
        db.rows("SELECT rowid, * FROM t"),
        ["1 1 b", "2 2 b", "3 3 b"]
    );
    assert_eq!(db.rows("SELECT * FROM reads_it"), ["1", "2", "3"]);
    assert!(db.indexes().is_empty());

    let mut db = new();
    let before = db.contents();
    assert!(db.merge(Ours).applied);
    assert_eq!(db.contents(), before);
}

#[test]
fn a_table_that_others_need_is_not_replaced() {
    let mut db = Branches::new(
        &[TABLE],
        &["CREATE TABLE new (id TEXT PRIMARY KEY)"],
        &[
            "CREATE TABLE new (id INTEGER PRIMARY KEY)",
            "CREATE TABLE child (n INTEGER REFERENCES new (id))",
        ],
    );
    let report = refuses_to_merge(&mut db, Theirs);
    assert_eq!(
        kinds(&report),
        ["schema_add_conflict", "schema_change_refused"]
    );
    let detail = &report.conflicts[1].detail;
    assert!(detail.contains("child.n references it"), "{detail}");

    // Of several it is always the same one that is told, the first by name.
    db.run(&[
        "CREATE TABLE a_child (n INTEGER REFERENCES new (id))",
        "CREATE TABLE z_child (n INTEGER REFERENCES new (id))",
    ]);
    for _ in 0..8 {
        let report = refuses_to_merge(&mut db, Theirs);
        let detail = &report.conflicts[1].detail;
        assert!(detail.contains("a_child.n references it"), "{detail}");
    }
}

// ---------------------------------------------------------------------------
// Views, indexes and triggers
// ---------------------------------------------------------------------------

#[test]
fn views_that_read_each_other_come_in_the_order_that_they_need() {
    let views = [
        "CREATE VIEW z AS SELECT id FROM t",
        "CREATE VIEW m AS SELECT id FROM z WHERE id > 0",
        "CREATE VIEW a AS SELECT z.id FROM z JOIN m ON z.id = m.id",
        "CREATE VIEW q AS WITH one AS (SELECT id FROM a) SELECT id FROM one",
        "CREATE VIEW b AS SELECT id FROM q UNION ALL SELECT id FROM m",
    ];
    // A map of them has another order each time.
    for _ in 0..8 {
        let mut db = Branches::new(&[TABLE, TWO_ROWS], &views, &[]);
        let report = db.merge(Fail);
        applied_without_conflicts(&report);
        assert_eq!(report.schema_changes.len(), views.len());
        assert_eq!(db.rows("SELECT COUNT(*) FROM b"), ["4"]);
    }
    let base = [&[TABLE, TWO_ROWS], &views[..]].concat();
    let drops = [
        "DROP VIEW b",
        "DROP VIEW q",
        "DROP VIEW a",
        "DROP VIEW m",
        "DROP VIEW z",
    ];
    let mut db = Branches::new(&base, &drops, &[]);
    applied_without_conflicts(&db.merge(Fail));
    assert_eq!(db.contents().0, [TABLE]);
}

#[test]
fn a_view_that_changed_is_made_again_with_those_that_read_it() {
    let [was, now, other] = [
        "CREATE VIEW v AS SELECT id FROM t",
        "CREATE VIEW v AS SELECT id FROM t WHERE id > 1",
        "CREATE VIEW v AS SELECT a FROM t",
    ];
    let reads = "CREATE VIEW w AS SELECT \"id\" FROM v";
    let of_main = "CREATE VIEW of_main AS SELECT COUNT(*) AS n FROM w";
    let mut db = Branches::new(
        &[TABLE, TWO_ROWS, was, reads],
        &["DROP VIEW w", "DROP VIEW v", now, reads],
        &[of_main],
    );
    applied_without_conflicts(&db.merge(Fail));
    assert_eq!(db.rows("SELECT n FROM of_main"), ["1"]);

    // One of main that could not read it any more is told.
    let mut db = Branches::new(&[TABLE, TWO_ROWS, was], &["DROP VIEW v", other], &[reads]);
    for strategy in [Fail, Theirs] {
        let report = refuses_to_merge(&mut db, strategy);
        let detail = conflict(&report, "schema_change_refused");
        assert!(detail.contains("in view 'v' cannot be made"), "{detail}");
        assert!(detail.contains(reads), "{detail}");
    }
    assert!(db.merge(Ours).applied);
    assert_eq!(db.rows("SELECT * FROM w"), ["1", "2"]);
}

#[test]
fn what_a_trigger_did_on_the_branch_is_not_done_again() {
    let log = "CREATE TABLE log (id INTEGER)";
    let trigger = "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log VALUES (NEW.id); END";
    let insert = "INSERT INTO t VALUES (3, 3)";

    // One that the branch made, and one that both have.
    let sides: [(&[&str], &[&str]); 2] = [
        (&[TABLE, log], &[trigger, insert]),
        (&[TABLE, log, trigger], &[insert]),
    ];
    for (base, theirs) in sides {
        let mut db = Branches::new(base, theirs, &[]);
        let report = db.merge(Fail);
        applied_without_conflicts(&report);
        assert_eq!(report.row_changes.len(), 2);
        assert_eq!(db.rows("SELECT * FROM log"), ["3"]);
        // It is there for the next row.
        db.run(&["INSERT INTO t VALUES (4, 4)"]);
        assert_eq!(db.rows("SELECT * FROM log"), ["3", "4"]);
    }

    // One that only main has did nothing on the branch.
    let mut db = Branches::new(&[TABLE, log], &[insert], &[trigger]);
    applied_without_conflicts(&db.merge(Fail));
    assert_eq!(db.rows("SELECT * FROM log"), ["3"]);

    // A row that follows a key is one that the branch does not know of.
    let mut db = Branches::new(
        &[
            TABLE,
            TWO_ROWS,
            log,
            "CREATE TABLE child (t_id INTEGER REFERENCES t (id) ON DELETE CASCADE)",
            "INSERT INTO child VALUES (1), (2)",
            "CREATE TRIGGER gone AFTER DELETE ON child \
             BEGIN INSERT INTO log VALUES (OLD.t_id * 10); END",
        ],
        &["DELETE FROM t WHERE id = 1"],
        &["INSERT INTO child VALUES (1)"],
    );
    applied_without_conflicts(&db.merge(Fail));
    assert_eq!(db.rows("SELECT * FROM child"), ["2"]);
    assert_eq!(db.rows("SELECT * FROM log"), ["10", "10"]);
}

#[test]
fn what_needs_a_column_that_only_the_branch_has_is_left_out() {
    // The table stays as it is on main, without the column. An index or a
    // trigger of its own is told with it.
    let needs = [
        ("CREATE INDEX i ON t (c)", false),
        ("CREATE FULLTEXT INDEX f ON t (c)", false),
        (
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE other SET a = NEW.c; END",
            false,
        ),
        ("CREATE VIEW v AS SELECT c FROM t", true),
        (
            "CREATE TRIGGER tr AFTER INSERT ON other BEGIN UPDATE t SET c = NEW.a; END",
            true,
        ),
    ];
    for (sql, on_another) in needs {
        let mut db = Branches::new(
            &["CREATE TABLE other (a TEXT)"],
            &[
                "CREATE TABLE t (id INTEGER PRIMARY KEY, c TEXT)",
                "INSERT INTO other VALUES ('b')",
                sql,
            ],
            &[TABLE, TWO_ROWS],
        );
        let mut expected = vec!["schema_add_conflict"];
        expected.extend(on_another.then_some("schema_change_refused"));
        let report = refuses_to_merge(&mut db, Fail);
        assert_eq!(kinds(&report), expected, "{sql}");
        let report = db.merge(Ours);
        assert_eq!(kinds(&report), expected, "{sql}");
        assert!(report.applied && report.schema_changes.is_empty(), "{sql}");
        assert_eq!(db.rows("SELECT * FROM t"), ["1 1", "2 2"]);
        assert_eq!(db.rows("SELECT * FROM other"), ["b"]);
    }

    // It was dropped on main, and is in an index of the branch.
    let mut db = Branches::new(
        &[TABLE, TWO_ROWS],
        &["CREATE INDEX i ON t (a)", "INSERT INTO t (id) VALUES (3)"],
        &["ALTER TABLE t DROP COLUMN a"],
    );
    for strategy in [Fail, Theirs] {
        let report = refuses_to_merge(&mut db, strategy);
        assert_eq!(
            conflict(&report, "schema_change_refused"),
            "The change that 'b' made in index 'i' cannot be made on 'main'. Column 'a' not \
             found: CREATE INDEX i ON t (a). The strategy 'ours' merges without it"
        );
    }
    let report = db.merge(Ours);
    assert!(report.applied && report.schema_changes.is_empty());
    assert_eq!(db.rows("SELECT * FROM t"), ["1", "2", "3"]);
}

/// What `x` can be: as it is in the snapshot, and as each of the branches can
/// have changed it.
const DEFINITIONS: [(&str, [&str; 3]); 5] = [
    (
        "INDEX",
        [
            "CREATE INDEX x ON t (a)",
            "CREATE INDEX x ON t (a DESC)",
            "CREATE INDEX x ON other (b)",
        ],
    ),
    (
        "INDEX",
        [
            "CREATE FULLTEXT INDEX x ON t (b)",
            "CREATE FULLTEXT INDEX x ON t (c)",
            "CREATE FULLTEXT INDEX x ON other (b)",
        ],
    ),
    (
        "INDEX",
        [
            "CREATE VECTOR INDEX x ON t (v) USING cosine",
            "CREATE VECTOR INDEX x ON t (v) USING l2",
            "CREATE VECTOR INDEX x ON t (w) USING l2",
        ],
    ),
    (
        "VIEW",
        [
            "CREATE VIEW x AS SELECT a FROM t",
            "CREATE VIEW x AS SELECT b FROM t",
            "CREATE VIEW x AS SELECT c FROM t",
        ],
    ),
    (
        "TRIGGER",
        [
            "CREATE TRIGGER x AFTER INSERT ON t FOR EACH ROW BEGIN DELETE FROM other; END",
            "CREATE TRIGGER x AFTER DELETE ON t FOR EACH ROW BEGIN DELETE FROM other; END",
            "CREATE TRIGGER x AFTER INSERT ON other FOR EACH ROW BEGIN DELETE FROM t; END",
        ],
    ),
];

#[test]
fn what_either_branch_made_dropped_or_changed_is_merged_or_told() {
    for (kind, [was, one, two]) in DEFINITIONS {
        let all = [None, Some(was), Some(one), Some(two)];
        for was in [None, Some(was)] {
            for (is, gives) in all.into_iter().flat_map(|is| all.map(|gives| (is, gives))) {
                for strategy in [Fail, Ours, Theirs] {
                    merge_of_x(kind, was, is, gives, strategy);
                }
            }
        }
    }
}

/// Merges a branch that has `x` as `gives` into a `main` that has it as `is`.
fn merge_of_x(
    kind: &str,
    was: Option<&str>,
    is: Option<&str>,
    gives: Option<&str>,
    strategy: MergeStrategy,
) {
    let at = format!("from {was:?}, {is:?} on main and {gives:?} on b, {strategy:?}");
    let drop = format!("DROP {kind} x");
    let change = |now| {
        let drops = was.filter(|_| was != now).map(|_| drop.as_str());
        let makes = now.filter(|_| was != now);
        drops.into_iter().chain(makes).collect::<Vec<&str>>()
    };
    let tables = [
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT, c TEXT, v BLOB, w BLOB)",
        "CREATE TABLE other (b TEXT)",
    ];
    let base: Vec<&str> = tables.into_iter().chain(was).collect();
    let mut db = Branches::new(&base, &change(gives), &change(is));
    // A diff with one that never has it tells what main has, which for an
    // index of words or of vectors nothing else does.
    db.conn.branch_create("without").unwrap();
    db.conn.branch_switch("without").unwrap();
    db.run(&Vec::from_iter(is.map(|_| drop.as_str())));
    db.conn.branch_switch("main").unwrap();

    let what = match (was, is, gives) {
        _ if gives == was || gives == is || is == was => None,
        (None, _, _) => Some("add"),
        (_, Some(_), Some(_)) => Some("modify"),
        _ => Some("drop"),
    };
    let expected = match what {
        None if gives == was => is,
        None => gives,
        Some(_) if strategy == Theirs => gives,
        Some(_) => is,
    };
    let preview = db.preview(strategy);
    let report = db.merge(strategy);
    assert_eq!(report.conflicts, preview.conflicts, "{at}");
    assert_eq!(report.schema_changes, preview.schema_changes, "{at}");
    assert_eq!(report.applied, what.is_none() || strategy != Fail, "{at}");
    let told = what.map(|what| format!("{}_{what}_conflict", kind.to_ascii_lowercase()));
    assert_eq!(kinds(&report), Vec::from_iter(told), "{at}: {report:?}");

    let diff = db.conn.branch_diff("without", "main").unwrap();
    let has: Vec<&str> = (diff.schema_changes.iter())
        .map(|sql| sql.trim_end_matches(';'))
        .collect();
    assert_eq!(has, Vec::from_iter(expected), "{at}");
}

#[test]
fn an_index_goes_with_the_table_that_the_branch_dropped() {
    let base = [TABLE, TWO_ROWS, "CREATE INDEX i ON t (a)"];
    let mut db = Branches::new(&base, &["DROP TABLE t"], &[]);
    let report = db.merge(Fail);
    applied_without_conflicts(&report);
    assert_eq!(report.schema_changes, ["DROP TABLE t"]);

    // Where the table stays, so does the index.
    let mut db = Branches::new(&base, &["DROP TABLE t"], &["UPDATE t SET a = 5"]);
    let report = db.merge(Ours);
    assert!(report.applied && report.schema_changes.is_empty());
    assert_eq!(db.indexes(), ["CREATE INDEX i ON t (a)"]);
}

#[test]
fn a_full_text_index_has_the_rows_of_both_branches() {
    let index = "CREATE FULLTEXT INDEX f ON t (b)";
    let mut db = Branches::new(
        &[
            "CREATE TABLE t (id INTEGER PRIMARY KEY, b TEXT)",
            "INSERT INTO t VALUES (1, 'red fox')",
        ],
        &["INSERT INTO t VALUES (2, 'blue fox')", index],
        &["INSERT INTO t VALUES (3, 'grey fox')"],
    );
    let diff = db.conn.branch_diff("main", "b").unwrap();
    assert_eq!(diff.schema_changes, [format!("{index};")]);
    let back = db.conn.branch_diff("b", "main").unwrap();
    assert_eq!(back.schema_changes, ["DROP INDEX f;"]);

    let report = db.merge(Fail);
    applied_without_conflicts(&report);
    assert_eq!(report.schema_changes, [index]);
    let found = "SELECT id FROM t WHERE FTS_MATCH(b, 'fox') ORDER BY id";
    assert_eq!(db.rows(found), ["1", "2", "3"]);
}

// ---------------------------------------------------------------------------
// The merge as a whole
// ---------------------------------------------------------------------------

#[test]
fn a_branch_takes_what_is_new_in_the_one_it_was_made_from() {
    let index = "CREATE INDEX i ON t (a)";
    let mut db = Branches::new(
        &[TABLE, TWO_ROWS],
        &["INSERT INTO t VALUES (3, 3)", index],
        &["INSERT INTO t VALUES (4, 4)", "DELETE FROM t WHERE id = 1"],
    );
    db.conn.branch_switch("b").unwrap();
    // One that is made from a branch is still of what that was made from.
    db.conn.branch_create("c").unwrap();
    db.run(&["DELETE FROM t WHERE id = 3"]);
    db.conn.branch_switch("c").unwrap();
    db.run(&["UPDATE t SET a = 9 WHERE id = 2"]);
    for (source, rows) in [
        ("main", ["2 9", "3 3", "4 4"].as_slice()),
        ("b", &["2 9", "4 4"]),
    ] {
        let report = db.conn.branch_merge(source, Fail, false).unwrap();
        applied_without_conflicts(&report);
        assert_eq!(db.rows("SELECT * FROM t ORDER BY id"), rows, "{source}");
        assert_eq!(db.indexes(), [index]);
    }
    // And what both changed is told.
    db.conn.branch_switch("main").unwrap();
    db.run(&["UPDATE t SET a = 8 WHERE id = 2"]);
    db.conn.branch_switch("c").unwrap();
    let report = db.conn.branch_merge("main", Fail, false).unwrap();
    assert_eq!(
        conflict(&report, "row_conflict"),
        "Row 2 in 't' was modified on both 'c' and 'main'"
    );
}

/// What is written beside the database of each branch, as `change` leaves it.
fn change_metadata(db: &Branches, change: impl Fn(&str, &mut serde_json::Map<String, Value>)) {
    let mut branches = db.dir.db_file().into_os_string();
    branches.push(".branches");
    for entry in std::fs::read_dir(branches).unwrap() {
        let path = entry.unwrap().path();
        let file = path.file_name().unwrap().to_str().unwrap();
        let Some(name) = file.strip_suffix(".meta.json") else {
            continue;
        };
        let mut meta = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        change(name, &mut meta);
        std::fs::write(&path, serde_json::to_vec(&meta).unwrap()).unwrap();
    }
}

/// Every branch is as if made in the same millisecond, as some are when a
/// program makes them.
fn made_at_the_same_time(db: &Branches) {
    change_metadata(db, |_, meta| {
        for time in ["created_at_ms", "snapshot_at_ms"] {
            if let Some(at) = meta.get_mut(time) {
                *at = 1.into();
            }
        }
    });
}

/// A merge that no snapshot can tell is refused, and changes nothing.
#[track_caller]
fn has_no_snapshot_for(db: &mut Branches, source: &str) {
    let before = db.contents();
    for strategy in [Fail, Ours, Theirs] {
        let merged = db.conn.branch_merge(source, strategy, false);
        assert_eq!(db.contents(), before, "{merged:?}");
        let refused = merged.unwrap_err().to_string();
        assert!(refused.contains("was deleted"), "{refused}");
    }
}

#[test]
fn branches_are_in_the_order_they_were_made_whatever_the_clock_says() {
    // In the same millisecond, and with a clock that was set back in between.
    for times in [[1, 1, 1], [3, 2, 1]] {
        for (target, source) in [("a", "e"), ("e", "a")] {
            let mut db = Branches::new(&[TABLE], &[], &[]);
            db.conn.branch_create("a").unwrap();
            db.run(&["INSERT INTO t VALUES (3, 3)"]);
            db.conn.branch_create("e").unwrap();
            change_metadata(&db, |name, meta| {
                if let Some(at) = ["main", "a", "e"].iter().position(|one| *one == name) {
                    meta["created_at_ms"] = times[at].into();
                }
            });
            db.conn.branch_switch(target).unwrap();
            let at = format!("{source} into {target}, made at {times:?}");
            let merged = db.conn.branch_merge(source, Fail, false);
            applied_without_conflicts(&merged.unwrap_or_else(|err| panic!("{at}: {err}")));
            assert_eq!(db.rows("SELECT * FROM t"), ["3 3"], "{at}");
        }
    }
}

#[test]
fn branches_of_an_earlier_version_are_in_the_order_of_their_times() {
    // The times of those are all there is, and may be ahead of the clock now.
    for first in [1, 9_000_000_000_000_u64] {
        for (target, source) in [("a", "e"), ("e", "a"), ("a", "new"), ("new", "a")] {
            let mut db = Branches::new(&[TABLE], &[], &[]);
            db.conn.branch_create("a").unwrap();
            db.run(&["INSERT INTO t VALUES (3, 3)"]);
            db.conn.branch_create("e").unwrap();
            let made = ["main", "b", "a", "e"];
            change_metadata(&db, |name, meta| {
                let known = ["name", "parent", "created_at_ms", "git_commit"];
                meta.retain(|field, _| known.contains(&field.as_str()));
                let at = made.iter().position(|one| *one == name).unwrap();
                meta["created_at_ms"] = (first + at as u64).into();
            });
            db.conn.branch_create("new").unwrap();
            db.conn.branch_switch(target).unwrap();
            let at = format!("{source} into {target}, the first made at {first}");
            let merged = db.conn.branch_merge(source, Fail, false);
            applied_without_conflicts(&merged.unwrap_or_else(|err| panic!("{at}: {err}")));
            assert_eq!(db.rows("SELECT * FROM t"), ["3 3"], "{at}");
        }
    }
}

/// `c` is made from `main`, with row 3. Then `main` is deleted, and another one
/// of its name made from `b`, which has row 4 and never had row 3.
fn another_main() -> Branches {
    let mut db = Branches::new(
        &[TABLE],
        &["INSERT INTO t VALUES (4, 4)"],
        &["INSERT INTO t VALUES (3, 3)"],
    );
    db.conn.branch_create("c").unwrap();
    db.conn.branch_switch("b").unwrap();
    db.conn.branch_delete("main").unwrap();
    db.conn.branch_create("main").unwrap();
    db.conn.branch_switch("c").unwrap();
    made_at_the_same_time(&db);
    db
}

#[test]
fn a_branch_is_not_of_another_that_took_the_name_of_its_parent() {
    let mut db = another_main();
    has_no_snapshot_for(&mut db, "main");

    // Nor is one that was left the snapshot of `c`, made before this `main`.
    db.conn.branch_create("d").unwrap();
    db.conn.branch_switch("d").unwrap();
    db.conn.branch_delete("c").unwrap();
    has_no_snapshot_for(&mut db, "main");

    // And this `main` does not leave its own, which has row 4, to `d`. What `d`
    // and `b` come from is the first `main`, as it was when `b` was made.
    db.conn.branch_delete("main").unwrap();
    applied_without_conflicts(&db.merge(Fail));
    assert_eq!(db.rows("SELECT * FROM t ORDER BY id"), ["3 3", "4 4"]);
}

/// A branch `c` made from `b`, with a row of its own as `b` has.
fn branch_of_a_branch() -> Branches {
    let theirs = ["INSERT INTO t VALUES (3, 3)", "DELETE FROM t WHERE id = 1"];
    let mut db = Branches::new(
        &[TABLE, TWO_ROWS],
        &theirs,
        &["INSERT INTO t VALUES (5, 5)"],
    );
    db.conn.branch_switch("b").unwrap();
    db.conn.branch_create("c").unwrap();
    db.conn.branch_switch("c").unwrap();
    db.run(&["INSERT INTO t VALUES (4, 4)"]);
    db.conn.branch_switch("main").unwrap();
    db
}

#[test]
fn a_branch_of_a_branch_brings_what_both_did() {
    for deletes in [false, true] {
        let mut db = branch_of_a_branch();
        if deletes {
            db.conn.branch_delete("b").unwrap();
            let branches = db.conn.branch_list().unwrap();
            let c = branches.iter().find(|branch| branch.name == "c").unwrap();
            assert_eq!(c.parent.as_deref(), Some("main"));
        }
        let report = db.conn.branch_merge("c", Fail, false).unwrap();
        applied_without_conflicts(&report);
        assert_eq!(db.rows("SELECT * FROM t"), ["2 2", "5 5", "3 3", "4 4"]);
    }
}

#[test]
fn a_snapshot_that_was_passed_on_is_as_old_as_it_was() {
    let mut db = Branches::new(&[TABLE, TWO_ROWS], &[], &[]);
    db.run(&["INSERT INTO t VALUES (3, 3)"]);
    db.conn.branch_create("later").unwrap();
    // `c` is the last to be made, but has of `main` only what `b` had.
    db.conn.branch_switch("b").unwrap();
    db.conn.branch_create("c").unwrap();
    db.conn.branch_switch("c").unwrap();
    made_at_the_same_time(&db);
    db.conn.branch_delete("b").unwrap();
    let report = db.conn.branch_merge("later", Fail, false).unwrap();
    applied_without_conflicts(&report);
    assert_eq!(db.rows("SELECT * FROM t"), ["1 1", "2 2", "3 3"]);
}

#[test]
fn a_merge_without_a_snapshot_in_common_is_refused() {
    // As a version before this one left it when `b` was deleted.
    let mut db = branch_of_a_branch();
    let mut branches = db.dir.db_file().into_os_string();
    branches.push(".branches");
    let branches = std::path::PathBuf::from(branches);
    for file in ["b.ferrous", "b.base.ferrous", "b.meta.json"] {
        std::fs::remove_file(branches.join(file)).unwrap();
    }
    let before = db.contents();
    for strategy in [Fail, Ours, Theirs] {
        let refused = db.conn.branch_merge("c", strategy, false).unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("Compare them with .diff main c"),
            "{refused}"
        );
        assert_eq!(db.contents(), before);
    }
}

/// Rows that are only added are all there after a merge, whatever the two
/// branches come from, and whichever were deleted since.
#[test]
fn random_branches_of_branches_lose_no_row() {
    let seed = seed(0xb4a2);
    let mut rng = Rng::new(seed);
    let names = ["main", "a", "b", "c", "d", "e"];
    let [mut merged, mut refused] = [0, 0];
    for round in 0..rounds(20) {
        let mut db = Branches::new(&[TABLE], &[], &[]);
        db.conn.branch_delete("b").unwrap();
        let mut current = "main";
        let mut rows: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        rows.insert(current, BTreeSet::new());
        let mut done = Vec::new();
        let mut lost_main = false;
        for step in 0..60 {
            let name = rng.pick(&names);
            let there = rows.contains_key(name);
            let what = rng.below(10);
            if what < 3 {
                db.run(&[&format!("INSERT INTO t VALUES ({step}, 0)")]);
                rows.get_mut(current).unwrap().insert(step.to_string());
                done.push(format!("{step} in {current}"));
            } else if !there {
                db.conn.branch_create(name).unwrap();
                rows.insert(name, rows[current].clone());
                done.push(format!("{name} from {current}"));
                // The clock tells nothing of the order in which they were made.
                if round % 2 == 0 {
                    made_at_the_same_time(&db);
                }
            } else if name == current {
                continue;
            } else if what < 6 {
                db.conn.branch_switch(name).unwrap();
                current = name;
            } else if what < 7 && (name != "main" || rng.one_in(4)) {
                db.conn.branch_delete(name).unwrap();
                rows.remove(name);
                done.push(format!("{name} deleted"));
                lost_main |= name == "main";
            } else {
                done.push(format!("{name} into {current}"));
                let at = format!("seed {seed}, round {round}: {done:#?}");
                match db.conn.branch_merge(name, Fail, false) {
                    Ok(report) => {
                        assert!(report.applied, "{at}: {report:?}");
                        let theirs = rows[name].clone();
                        rows.get_mut(current).unwrap().extend(theirs);
                        merged += 1;
                    }
                    // Only `main` comes from none to pass its branches on to.
                    Err(err) => {
                        assert!(lost_main, "{at}: {err}");
                        refused += 1;
                    }
                }
                let there = db.rows("SELECT id FROM t").into_iter().collect();
                assert_eq!(rows[current], there, "{at}");
            }
        }
    }
    // Where a seed deletes `main` early, one is refused for every seven merged.
    assert!(merged > 5 * refused, "{merged} merged, {refused} refused");
}

#[test]
fn a_snapshot_of_another_branch_of_the_same_name_is_not_taken() {
    let mut db = Branches::new(&[TABLE, TWO_ROWS], &["DELETE FROM t WHERE id = 1"], &[]);
    db.conn.branch_switch("b").unwrap();
    db.conn.branch_create("c").unwrap();
    db.conn.branch_switch("main").unwrap();
    db.conn.branch_delete("b").unwrap();
    db.conn.branch_create("b").unwrap();
    made_at_the_same_time(&db);
    db.conn.branch_switch("c").unwrap();
    // This `b` did not add row 1 to what `c` was made from: it had it already.
    let report = db.merge(Fail);
    applied_without_conflicts(&report);
    assert_eq!(db.rows("SELECT * FROM t"), ["2 2"]);
}

#[test]
fn a_merge_is_held_to_the_limits_of_the_connection() {
    type Limit = fn(&mut ExecutionLimits);
    let limits: [(Limit, &str); 4] = [
        (|limits| limits.allow_schema = false, "schema changes"),
        (|limits| limits.allow_drop = false, "DROP statements"),
        (|limits| limits.allow_write = false, "write statements"),
        (|limits| limits.max_rows_affected = Some(1), "2 rows"),
    ];
    for (limit, told) in limits {
        let mut db = Branches::new(
            &[TABLE, TWO_ROWS, "CREATE INDEX i ON t (a)"],
            &["UPDATE t SET a = 9", "DROP INDEX i"],
            &[],
        );
        let before = db.contents();
        let mut limits = ExecutionLimits::default();
        limit(&mut limits);
        db.conn.set_limits(limits);
        let refused = db.conn.branch_merge("b", Fail, false).unwrap_err();
        assert!(
            matches!(&refused, FerrousDBError::LimitExceeded(text) if text.contains(told)),
            "{refused}"
        );
        assert!(!db.conn.in_transaction());
        assert_eq!(db.contents(), before);
    }
}

#[test]
fn a_merge_is_undone_whole() {
    let mut db = Branches::new(
        &[TABLE, TWO_ROWS],
        &[
            "INSERT INTO t VALUES (3, 3)",
            "DELETE FROM t WHERE id = 1",
            "CREATE INDEX i ON t (a)",
        ],
        &["INSERT INTO t VALUES (4, 4)"],
    );
    db.conn.enable_audit("agent", 10);
    let before = db.contents();
    applied_without_conflicts(&db.merge(Fail));
    let mut history = db.conn.audit_history(None).unwrap();
    history.sort_by_key(|entry| entry.id);
    let told: Vec<(&str, usize)> = (history.iter())
        .map(|entry| (entry.sql.as_str(), entry.rows_affected))
        .collect();
    assert_eq!(
        told,
        [
            ("-- rows of branch 'b' merged into 'main'", 2),
            ("CREATE INDEX i ON t (a)", 0),
        ]
    );
    db.conn.undo_steps(1).unwrap();
    assert_eq!(db.contents(), before);
}

// ---------------------------------------------------------------------------
// Random changes on both branches
// ---------------------------------------------------------------------------

type Cells = Vec<String>;

/// The rows of `t` by their keys, with a 5 for the column that only the branch
/// can have where there is none.
fn keyed(db: &Branches) -> BTreeMap<String, Cells> {
    let extra = match db.conn.query("SELECT more FROM t LIMIT 0") {
        Ok(_) => "more",
        Err(_) => "5",
    };
    let sql = format!("SELECT id, a, u, c, {extra} FROM t");
    let rows = db.cells(&sql).into_iter();
    rows.map(|row| (row[0].clone(), row)).collect()
}

/// The rows of `n`, which has no key, by their row ids.
fn by_row_id(db: &Branches) -> BTreeMap<String, Cells> {
    let rows = db.cells("SELECT rowid, a, b FROM n").into_iter();
    rows.map(|row| (row[0].clone(), row[1..].to_vec()))
        .collect()
}

/// Some statements that change rows of `t` and of `n`. Not all of them can be
/// run: a key may be there already.
fn changes_of_rows(rng: &mut Rng, moves_keys: bool) -> Vec<String> {
    let mut change = |_| {
        let [id, a, u, other] = [14, 4, 9, 14].map(|limit| rng.below(limit));
        match rng.below(if moves_keys { 13 } else { 12 }) {
            0..3 => format!("INSERT INTO t (id, a, u) VALUES ({id}, {a}, {u})"),
            3 => format!("INSERT INTO t (id, a, c) VALUES ({id}, {a}, 'other')"),
            4 => format!("UPDATE t SET a = {a} WHERE id = {id}"),
            5 => format!("UPDATE t SET u = {u} WHERE id = {id}"),
            6 => format!("UPDATE t SET a = NULL, c = '{a}' WHERE id < {a}"),
            7 => format!("DELETE FROM t WHERE id = {id}"),
            8..10 => format!("INSERT INTO n VALUES ({a}, {a}), ({u}, NULL)"),
            10 => format!("UPDATE n SET b = {u} WHERE rowid = {id}"),
            11 => format!("DELETE FROM n WHERE rowid = {id}"),
            _ => format!("UPDATE t SET id = {other} WHERE id = {id}"),
        }
    };
    (0..8).map(&mut change).collect()
}

/// What a row is merged to, from what it is in the snapshot, on `main` and on
/// the branch, and whether that is a conflict.
fn three_way<T: PartialEq>(was: T, is: T, gives: T, strategy: MergeStrategy) -> (T, bool) {
    if gives == was || gives == is {
        return (is, false);
    }
    if is == was {
        return (gives, false);
    }
    (if strategy == Theirs { gives } else { is }, true)
}

/// The rows are those that a merge by hand gives, the report tells each change
/// that was made, and what the strategy says of the others is kept.
#[test]
fn random_rows_of_both_branches_are_merged_as_by_hand() {
    let seed = seed(0x3e46e);
    let mut rng = Rng::new(seed);
    let [mut clean, mut rows_told, mut repeats_told] = [0, 0, 0];
    for round in 0..rounds(120) {
        let moves_keys = rng.one_in(4);
        let key = rng.pick(&["INTEGER PRIMARY KEY", "INTEGER PRIMARY KEY AUTOINCREMENT"]);
        let table =
            format!("CREATE TABLE t (id {key}, a INTEGER, u INTEGER UNIQUE, c TEXT DEFAULT 'c')");
        let mut base = vec![table, "CREATE TABLE n (a INTEGER, b INTEGER)".to_string()];
        base.extend((1..5).map(|n| format!("INSERT INTO t VALUES ({n}, {n}, {n}, 'c')")));
        base.extend((1..4).map(|n| format!("INSERT INTO n VALUES ({}, {n})", n / 2)));
        let mut theirs = changes_of_rows(&mut rng, moves_keys);
        if rng.one_in(3) {
            theirs.push("ALTER TABLE t ADD COLUMN more INTEGER DEFAULT 5".to_string());
            theirs.extend((1..9).map(|id| format!("UPDATE t SET more = {id} % 5 WHERE id = {id}")));
        }
        theirs.extend(changes_of_rows(&mut rng, moves_keys));
        let ours = changes_of_rows(&mut rng, moves_keys);

        let new = || Branches::of_those_that_run(&base, &theirs, &ours);
        let mut db = new();
        let main = (keyed(&db), by_row_id(&db));
        db.conn.branch_switch("b").unwrap();
        let b = (keyed(&db), by_row_id(&db));
        let snapshot = Branches::of_those_that_run(&base, &[], &[]);
        let was = (keyed(&snapshot), by_row_id(&snapshot));

        for strategy in [Fail, Ours, Theirs] {
            let at = format!("seed {seed}, round {round}, {strategy:?}: {theirs:#?} {ours:#?}");
            let mut db = new();
            let before = db.contents();
            let rows_before = db.json_rows();
            let preview = db.preview(strategy);
            let report = db.merge(strategy);
            assert_eq!(report.conflicts, preview.conflicts, "{at}");
            assert_eq!(report.row_changes, preview.row_changes, "{at}");
            assert_eq!(report.schema_changes, preview.schema_changes, "{at}");
            let settled = strategy != Fail || report.conflicts.is_empty();
            assert_eq!(report.applied, settled, "{at}");
            if !settled {
                assert_eq!(db.contents(), before, "{at}");
                continue;
            }
            let merged = (keyed(&db), by_row_id(&db));
            db.check_changes(rows_before, &report, &at);
            if report.conflicts.is_empty() {
                clean += 1;
                let again = db.merge(strategy);
                assert!(again.row_changes.is_empty(), "{at}: {again:?}");
            }

            // Those of `n` that were in the snapshot by their ids, and then
            // those that were added, one for each that only the branch has.
            let mut conflicts = 0;
            let mut expected = Vec::new();
            for id in was.1.keys() {
                let [was, is, gives] = [&was.1, &main.1, &b.1].map(|rows| rows.get(id));
                let (row, conflict) = three_way(was, is, gives, strategy);
                expected.extend(row.cloned());
                conflicts += usize::from(conflict);
            }
            let added = |rows: &BTreeMap<String, Cells>| -> Vec<Cells> {
                let new = rows.iter().filter(|(id, _)| !was.1.contains_key(*id));
                new.map(|(_, row)| row.clone()).collect()
            };
            let mut of_main = added(&main.1);
            expected.extend(of_main.clone());
            for row in added(&b.1) {
                match of_main.iter().position(|other| *other == row) {
                    Some(at) => drop(of_main.remove(at)),
                    None => expected.push(row),
                }
            }
            let mut there: Vec<Cells> = merged.1.into_values().collect();
            there.sort_unstable();
            expected.sort_unstable();
            assert_eq!(there, expected, "{at}");
            let told = |table: &str, kind: &str| {
                let conflicts = report.conflicts.iter();
                let of_this = conflicts.filter(|one| one.table == table && one.kind == kind);
                of_this.count()
            };
            assert_eq!(told("n", "row_conflict"), conflicts, "{at}");
            rows_told += told("t", "row_conflict");
            let repeats = told("t", "unique_conflict");
            repeats_told += repeats;
            if moves_keys {
                continue;
            }

            // Those of `t` by their keys, if no two then have the same `u`.
            let mut conflicts = 0;
            let mut expected = BTreeMap::new();
            let keys: BTreeSet<&String> = [&was.0, &main.0, &b.0]
                .into_iter()
                .flat_map(BTreeMap::keys)
                .collect();
            for key in keys {
                let [was, is, gives] = [&was.0, &main.0, &b.0].map(|rows| rows.get(key));
                let (row, conflict) = three_way(was, is, gives, strategy);
                expected.extend(row.map(|row| (key.clone(), row.clone())));
                conflicts += usize::from(conflict);
                // What each changed is as it left it, if the strategy is for it.
                let wins = if strategy == Theirs { gives } else { is };
                if wins != was && (strategy != Fail) {
                    assert_eq!(merged.0.get(key), wins, "{at}");
                }
            }
            assert_eq!(told("t", "row_conflict"), conflicts, "{at}");
            let mut seen = BTreeSet::new();
            let values = expected.values().map(|row| &row[2]);
            let repeated = values.filter(|u| *u != "NULL").any(|u| !seen.insert(u));
            assert_eq!(repeats > 0, repeated, "{at}");
            if !repeated {
                assert_eq!(merged.0, expected, "{at}");
            }
        }
    }
    assert!(
        clean > 20 && rows_told > 20 && repeats_told > 20,
        "{clean} without conflicts, {rows_told} rows and {repeats_told} repeats told"
    );
}

/// Statements that change the schema, in what each of them needs or breaks of
/// the others, and some rows.
const SCHEMA: [&str; 44] = [
    "CREATE TABLE z (id INTEGER PRIMARY KEY)",
    "CREATE TABLE z (id INTEGER PRIMARY KEY)",
    "CREATE TABLE z (id INTEGER PRIMARY KEY, a TEXT)",
    "CREATE TABLE y (id INTEGER PRIMARY KEY, z INTEGER REFERENCES z (id))",
    "DROP TABLE z",
    "DROP TABLE y",
    "DROP TABLE t",
    "ALTER TABLE t ADD COLUMN c TEXT",
    "ALTER TABLE t ADD COLUMN c TEXT",
    "ALTER TABLE t ADD COLUMN c INTEGER DEFAULT 3 FIRST",
    "ALTER TABLE t ADD COLUMN d INTEGER REFERENCES z (id)",
    "ALTER TABLE t DROP COLUMN b",
    "ALTER TABLE t MODIFY COLUMN a TEXT",
    "ALTER TABLE o ADD COLUMN c TEXT",
    "CREATE VIEW v AS SELECT id FROM t",
    "CREATE VIEW v AS SELECT a FROM t",
    "CREATE VIEW v AS SELECT c FROM t",
    "CREATE VIEW w AS SELECT id FROM v",
    "CREATE VIEW w AS SELECT z.id FROM z JOIN t ON t.id = z.id",
    "CREATE VIEW z AS SELECT id FROM t",
    "DROP VIEW v",
    "DROP VIEW w",
    "CREATE INDEX i ON t (a)",
    "CREATE UNIQUE INDEX i ON t (a)",
    "CREATE INDEX i ON t (c)",
    "CREATE INDEX i ON o (a)",
    "CREATE FULLTEXT INDEX i ON t (b)",
    "CREATE FULLTEXT INDEX f ON t (b)",
    "CREATE INDEX f ON z (id)",
    "DROP INDEX i",
    "DROP INDEX f",
    "CREATE TRIGGER g AFTER INSERT ON t BEGIN INSERT INTO o (a) VALUES (NEW.id); END",
    "CREATE TRIGGER g AFTER INSERT ON t BEGIN UPDATE o SET a = NEW.c; END",
    "CREATE TRIGGER g AFTER INSERT ON o BEGIN DELETE FROM z WHERE id = NEW.a; END",
    "DROP TRIGGER g",
    "INSERT INTO t (id, a) VALUES (3, 1)",
    "INSERT INTO t (id, a) VALUES (4, 2), (5, 5)",
    "INSERT INTO z (id) VALUES (1), (2)",
    "INSERT INTO y (id, z) VALUES (1, 1)",
    "INSERT INTO o (a) VALUES (7)",
    "UPDATE t SET a = 2 WHERE id = 1",
    "UPDATE t SET c = 8",
    "DELETE FROM t WHERE id = 2",
    "DELETE FROM z WHERE id = 1",
];

/// Whatever either branch did to the schema, a merge is made whole or says why
/// not, and one into a `main` that did not change leaves it as the branch is.
#[test]
fn random_changes_of_the_schema_are_merged_whole_or_told() {
    let seed = seed(0x5c4e3a);
    let mut rng = Rng::new(seed);
    let [mut same, mut told, mut refused] = [0, 0, 0];
    for round in 0..rounds(250) {
        let mut some = |most: usize| -> Vec<String> {
            let count = rng.below(most + 1);
            (0..count).map(|_| rng.pick(&SCHEMA).to_string()).collect()
        };
        let mut base: Vec<String> = [
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT)",
            "CREATE TABLE o (a INTEGER)",
            "INSERT INTO t VALUES (1, 1, 'x'), (2, 2, 'y')",
        ]
        .map(str::to_string)
        .to_vec();
        base.extend(some(10));
        let theirs = some(8);
        let ours = match round % 3 {
            0 => Vec::new(),
            _ => some(6),
        };
        let new = || Branches::of_those_that_run(&base, &theirs, &ours);

        let mut results = Vec::new();
        for strategy in [Fail, Ours, Theirs] {
            let at = format!(
                "seed {seed}, round {round}, {strategy:?}: {base:#?} {theirs:#?} {ours:#?}"
            );
            let mut db = new();
            let before = db.contents();
            let preview = db.preview(strategy);
            let report = match db.conn.branch_merge("b", strategy, false) {
                Ok(report) => report,
                // The rows of both cannot be together.
                Err(err) => {
                    let text = err.to_string();
                    assert!(
                        matches!(err, FerrousDBError::ConstraintViolation(_)),
                        "{text}: {at}"
                    );
                    assert!(!db.conn.in_transaction(), "{at}");
                    assert_eq!(db.contents(), before, "{at}");
                    refused += 1;
                    continue;
                }
            };
            let problems = db.conn.check_integrity().unwrap().problems;
            assert!(problems.is_empty(), "{problems:?}: {at}");
            assert_eq!(report.conflicts, preview.conflicts, "{at}");
            assert_eq!(report.schema_changes, preview.schema_changes, "{at}");
            assert_eq!(report.row_changes, preview.row_changes, "{at}");
            told += report.conflicts.len();
            match strategy {
                Fail => assert_eq!(report.applied, report.conflicts.is_empty(), "{at}"),
                Ours => assert!(report.applied, "{at}"),
                Theirs => {}
            }
            if !report.applied {
                assert_eq!(db.contents(), before, "{at}");
                continue;
            }
            if report.conflicts.is_empty() {
                results.push(db.contents());
            }
            if ours.is_empty() && report.conflicts.is_empty() {
                let diff = db.conn.branch_diff("main", "b").unwrap();
                assert_eq!(diff.schema_changes, [""; 0], "{at}");
                let merged = db.sorted_rows();
                db.conn.branch_switch("b").unwrap();
                assert_eq!(merged, db.sorted_rows(), "{at}");
                same += 1;
            }
        }
        // Without a conflict there is nothing for the strategy to say.
        assert!(
            results.windows(2).all(|two| two[0] == two[1]),
            "round {round}"
        );
    }
    assert!(
        same > 50 && told > 50,
        "{same} as the branch, {told} conflicts, {refused} refused"
    );
}
