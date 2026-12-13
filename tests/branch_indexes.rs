//! What becomes of the indexes of a branch: when it is merged, and in what a
//! diff, a preview and the snapshot of the schema say of them.

mod common;

use common::{
    branches::{applied_without_conflicts, kinds, Branches},
    rounds, seed, Rng,
};
use ferrous_db::{
    schema_diff_sql, Database, FerrousDBError, IndexSchema, MergeConflict, MergeReport,
    MergeStrategy,
};

/// The only conflict there is, which is about a unique index.
#[track_caller]
fn repeat(report: &MergeReport) -> &MergeConflict {
    assert_eq!(kinds(report), ["unique_index_conflict"], "{report:?}");
    &report.conflicts[0]
}

const TABLE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT)";

/// An index of each kind, as it is written back, in the order of their names.
const INDEXES: [&str; 8] = [
    "CREATE INDEX \"a index\" ON t (a)",
    "CREATE INDEX desc_one ON t (a DESC)",
    "CREATE INDEX hash_one ON t USING HASH (a)",
    "CREATE INDEX some ON t (a DESC, b) WHERE b IS NOT NULL",
    "CREATE UNIQUE INDEX u_hash ON t USING HASH (b)",
    "CREATE UNIQUE INDEX u_lower ON t (LOWER(b), (a + 1) DESC)",
    "CREATE UNIQUE INDEX u_one ON t (a)",
    "CREATE UNIQUE INDEX u_some ON t (b DESC, a) WHERE a > 5",
];

#[test]
fn a_merge_brings_the_indexes_as_they_are_on_the_branch() {
    let mut db = Branches::new(
        &[TABLE, "INSERT INTO t VALUES (1, 1, 'x'), (2, 2, NULL)"],
        &INDEXES,
        &["INSERT INTO t VALUES (3, NULL, NULL)"],
    );
    let preview = db.preview(MergeStrategy::Fail);
    assert_eq!(preview.schema_changes, INDEXES);
    assert!(preview.conflicts.is_empty(), "{preview:?}");

    let report = db.merge(MergeStrategy::Fail);
    applied_without_conflicts(&report);
    assert_eq!(report.schema_changes, INDEXES);
    assert_eq!(db.indexes(), INDEXES);
    db.refuses("u_one", "INSERT INTO t VALUES (4, 1, 'y')");
    db.refuses("u_hash", "INSERT INTO t VALUES (4, 4, 'x')");
    db.run(&["INSERT INTO t VALUES (4, NULL, NULL)"]);

    // There is nothing more to bring.
    let again = db.merge(MergeStrategy::Fail);
    applied_without_conflicts(&again);
    assert_eq!(again.schema_changes, [""; 0]);

    // It is in the file, and not only in what is open.
    let Branches { conn, dir } = db;
    drop(conn);
    let conn = Database::open(dir.db_file()).unwrap().connect();
    let mut db = Branches { conn, dir };
    assert_eq!(db.indexes(), INDEXES);
    db.refuses("u_one", "INSERT INTO t VALUES (5, 1, 'y')");
}

#[test]
fn a_table_that_the_branch_made_comes_with_its_indexes() {
    let mut db = Branches::new(
        &["CREATE TABLE other (id INTEGER PRIMARY KEY)"],
        &[
            TABLE,
            "CREATE UNIQUE INDEX u ON t (a)",
            "INSERT INTO t VALUES (1, 1, 'x'), (2, 2, 'y')",
        ],
        &[],
    );
    applied_without_conflicts(&db.merge(MergeStrategy::Fail));
    assert_eq!(db.indexes(), ["CREATE UNIQUE INDEX u ON t (a)"]);
    db.refuses("u", "INSERT INTO t VALUES (3, 2, 'z')");
}

/// The index is made after the rows are merged, so that it finds them as the
/// branch left them.
#[test]
fn a_branch_that_ends_the_repeats_can_make_the_index_unique() {
    let mut db = Branches::new(
        &[
            TABLE,
            "INSERT INTO t VALUES (1, 1, 'x'), (2, 1, 'y'), (3, 1, 'z'), (4, 4, 'w')",
        ],
        &[
            "UPDATE t SET a = 2 WHERE id = 2",
            "DELETE FROM t WHERE id = 3",
            "CREATE UNIQUE INDEX u ON t (a)",
        ],
        &[],
    );
    assert!(db.preview(MergeStrategy::Fail).conflicts.is_empty());
    let report = db.merge(MergeStrategy::Fail);
    applied_without_conflicts(&report);
    assert_eq!(report.schema_changes, ["CREATE UNIQUE INDEX u ON t (a)"]);
    assert_eq!(db.texts("SELECT a FROM t ORDER BY id"), ["1", "2", "4"]);
    db.refuses("u", "UPDATE t SET a = 1");
}

#[test]
fn rows_of_the_target_that_repeat_are_a_conflict() {
    let mut db = Branches::new(
        &[TABLE, "INSERT INTO t VALUES (1, 1, 'x'), (2, 2, 'y')"],
        &[
            "CREATE UNIQUE INDEX u ON t (a)",
            "CREATE INDEX h ON t USING HASH (b)",
            "UPDATE t SET b = 'theirs' WHERE id = 2",
        ],
        &["UPDATE t SET a = 2 WHERE id = 1"],
    );
    let before = db.contents();

    // Neither branch has a version of the rows that would do, so the merge
    // goes on only without the index.
    for strategy in [MergeStrategy::Fail, MergeStrategy::Theirs] {
        let preview = db.preview(strategy);
        let conflict = repeat(&preview);
        let says = "Index 'u' is unique on 'b', but rows 1 and 2 of 't' would have the same in \
                    it on 'main'. ";
        assert!(conflict.detail.starts_with(says), "{conflict:?}");
        assert_eq!(conflict.table, "t");

        let report = db.merge(strategy);
        assert!(!report.applied);
        assert_eq!(report.conflicts, preview.conflicts);
        assert_eq!(db.contents(), before, "{strategy:?}");
    }

    let preview = db.preview(MergeStrategy::Ours);
    let report = db.merge(MergeStrategy::Ours);
    repeat(&report);
    assert!(report.applied);
    assert_eq!(report.conflicts, preview.conflicts);
    let others = ["CREATE INDEX h ON t USING HASH (b)"];
    assert_eq!(report.schema_changes, others);
    assert_eq!(db.indexes(), others);
    assert_eq!(db.texts("SELECT b FROM t ORDER BY id"), ["x", "theirs"]);

    // Once nothing repeats, the same merge brings the index.
    db.run(&["UPDATE t SET a = 1 WHERE id = 1"]);
    let report = db.merge(MergeStrategy::Fail);
    assert_eq!(report.schema_changes, ["CREATE UNIQUE INDEX u ON t (a)"]);
    db.refuses("u", "UPDATE t SET a = 2");
}

/// No branch repeats a value: what they changed, put together, does.
#[test]
fn rows_that_repeat_only_once_merged_are_a_conflict() {
    let mut db = Branches::new(
        &[
            TABLE,
            "INSERT INTO t VALUES (1, 1, NULL), (2, 2, NULL), (3, 3, NULL), (4, 4, NULL)",
        ],
        &[
            "CREATE UNIQUE INDEX u ON t (a)",
            "UPDATE t SET a = a * 10 WHERE id < 3",
        ],
        &["UPDATE t SET a = (a - 2) * 10 WHERE id > 2"],
    );
    let before = db.contents();
    let report = db.merge(MergeStrategy::Fail);
    let detail = &repeat(&report).detail;
    let says = "rows 1 and 3 of 't' would have the same in it on 'main', and 2 values repeat";
    assert!(detail.contains(says), "{detail}");
    assert_eq!(db.contents(), before);
}

#[test]
fn what_the_index_does_not_compare_is_no_conflict() {
    let mut db = Branches::new(
        &[TABLE, "INSERT INTO t VALUES (1, 1, 'x'), (2, 2, 'y')"],
        &[
            "CREATE UNIQUE INDEX both ON t (a, b)",
            "CREATE UNIQUE INDEX some ON t (b) WHERE a > 1",
            "CREATE UNIQUE INDEX u ON t (a)",
        ],
        &["INSERT INTO t VALUES (3, NULL, 'x'), (4, NULL, 'x')"],
    );
    applied_without_conflicts(&db.merge(MergeStrategy::Fail));
    assert_eq!(db.indexes().len(), 3);
}

/// The rows that `main` keeps get the default of a column that the branch
/// added, which is the same for all.
#[test]
fn a_unique_index_on_a_column_that_the_branch_added() {
    let base = [TABLE, "INSERT INTO t VALUES (1, 1, 'x'), (2, 2, 'y')"];
    for default in ["7", "(3 + 4)"] {
        let column = format!("ALTER TABLE t ADD COLUMN code INTEGER DEFAULT {default}");
        let index = "CREATE UNIQUE INDEX u ON t (code)";
        let theirs = [&column, "UPDATE t SET code = id", index];
        let new = || Branches::new(&base, &theirs, &["UPDATE t SET a = a + 10"]);

        let mut db = new();
        let report = db.merge(MergeStrategy::Ours);
        let conflicts = ["row_conflict", "row_conflict", "unique_index_conflict"];
        assert_eq!(kinds(&report), conflicts, "{default}");
        assert!(report.applied);
        assert!(db.indexes().is_empty());
        assert_eq!(db.texts("SELECT code FROM t"), ["7", "7"]);

        // Those of the branch have one each.
        let mut db = new();
        let report = db.merge(MergeStrategy::Theirs);
        assert_eq!(kinds(&report), conflicts[..2], "{default}");
        assert_eq!(db.indexes(), [index]);
        assert_eq!(db.texts("SELECT code FROM t"), ["1", "2"]);
    }
}

/// A generated column has what is made of the columns that the merge leaves.
#[test]
fn a_unique_index_on_a_generated_column() {
    for kind in ["STORED", "VIRTUAL"] {
        let table = format!(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, \
             half INTEGER GENERATED ALWAYS AS (a / 2) {kind})"
        );
        let base = [
            table.as_str(),
            "INSERT INTO t (id, a) VALUES (1, 2), (2, 4), (3, 6)",
        ];
        let theirs = [
            "CREATE UNIQUE INDEX u ON t (half)",
            "UPDATE t SET a = 8 WHERE id = 1",
        ];
        let mut db = Branches::new(&base, &theirs, &["UPDATE t SET a = 9 WHERE id = 3"]);
        let report = db.merge(MergeStrategy::Fail);
        let detail = &repeat(&report).detail;
        assert!(detail.contains("rows 1 and 3 of 't'"), "{kind}: {detail}");

        let mut db = Branches::new(&base, &theirs, &["UPDATE t SET a = 10 WHERE id = 3"]);
        applied_without_conflicts(&db.merge(MergeStrategy::Fail));
    }
}

/// The same, of one that the branch added and the rows of `main` do not have.
#[test]
fn a_unique_index_on_a_generated_column_that_the_branch_added() {
    let base = [TABLE, "INSERT INTO t VALUES (1, 100, 'x'), (2, 200, 'y')"];
    for kind in ["STORED", "VIRTUAL"] {
        let column = format!(
            "ALTER TABLE t ADD COLUMN hundreds INTEGER GENERATED ALWAYS AS (a / 100) {kind}"
        );
        let index = "CREATE UNIQUE INDEX u ON t (hundreds)";
        for (ours, repeats) in [("SET a = 300 + id", true), ("SET a = a * 2", false)] {
            let ours = format!("UPDATE t {ours}");
            let mut db = Branches::new(&base, &[&column, index], &[&ours]);
            let report = db.merge(MergeStrategy::Ours);
            let found = kinds(&report).contains(&"unique_index_conflict");
            assert_eq!(found, repeats, "{kind}, {ours}: {report:?}");
            assert!(report.applied);
            assert_eq!(db.indexes().is_empty(), repeats, "{kind}, {ours}");
        }
    }
}

#[test]
fn an_index_that_both_branches_made_each_in_its_way_is_a_conflict() {
    let ours = "CREATE INDEX u ON t (a)";
    let theirs = "CREATE UNIQUE INDEX u ON t (a)";
    let base = [TABLE, "INSERT INTO t VALUES (1, 1, 'x')"];

    let mut db = Branches::new(&base, &[theirs], &[ours]);
    let report = db.merge(MergeStrategy::Fail);
    assert_eq!(kinds(&report), ["index_add_conflict"]);
    let detail = &report.conflicts[0].detail;
    assert!(detail.contains(ours) && detail.contains(theirs), "{detail}");
    assert!(!report.applied);
    assert_eq!(db.indexes(), [ours]);

    let report = db.merge(MergeStrategy::Ours);
    assert_eq!(kinds(&report), ["index_add_conflict"]);
    assert!(report.applied);
    assert_eq!(report.schema_changes, [""; 0]);
    assert_eq!(db.indexes(), [ours]);

    let report = db.merge(MergeStrategy::Theirs);
    assert_eq!(kinds(&report), ["index_add_conflict"]);
    assert_eq!(report.schema_changes, ["DROP INDEX u", theirs]);
    assert_eq!(db.indexes(), [theirs]);
    db.refuses("u", "INSERT INTO t VALUES (2, 1, 'y')");

    // Where a value repeats, the index that is there stays.
    let repeated = "INSERT INTO t VALUES (2, 1, 'y')";
    let mut db = Branches::new(&base, &[theirs], &[ours, repeated]);
    let before = db.contents();
    let report = db.merge(MergeStrategy::Theirs);
    let conflicts = ["index_add_conflict", "unique_index_conflict"];
    assert_eq!(kinds(&report), conflicts);
    assert!(!report.applied);
    assert_eq!(report.schema_changes, [""; 0]);
    assert_eq!(db.contents(), before);

    // The same index is no conflict.
    let mut db = Branches::new(&base, &[theirs], &[theirs]);
    applied_without_conflicts(&db.merge(MergeStrategy::Fail));
}

/// The index that `main` has goes with the table that is replaced.
#[test]
fn a_table_that_is_replaced_gets_the_indexes_of_the_branch() {
    let theirs = "CREATE UNIQUE INDEX u ON t (a)";
    for ours in ["CREATE INDEX u ON t (a)", theirs] {
        let mut db = Branches::new(
            &["CREATE TABLE other (id INTEGER PRIMARY KEY)"],
            &[TABLE, theirs],
            &["CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT)", ours],
        );
        let report = db.merge(MergeStrategy::Theirs);
        assert_eq!(kinds(&report), ["schema_add_conflict"], "{ours}");
        assert_eq!(db.indexes(), [theirs], "{ours}");
    }
}

/// What a trigger does as the rows are merged is not known beforehand. The
/// index tells when it is made, and the merge is undone.
#[test]
fn a_repeat_that_a_trigger_makes_undoes_the_merge() {
    let mut db = Branches::new(
        &[
            TABLE,
            "INSERT INTO t VALUES (1, 1, 'x'), (2, 2, 'y')",
            "CREATE TABLE source (id INTEGER PRIMARY KEY)",
        ],
        &[
            "CREATE UNIQUE INDEX u ON t (a)",
            "INSERT INTO source VALUES (1)",
        ],
        &["CREATE TRIGGER g AFTER INSERT ON source BEGIN UPDATE t SET a = 5; END"],
    );
    let before = db.contents();
    let merged = db.conn.branch_merge("b", MergeStrategy::Fail, false);
    match merged {
        Err(FerrousDBError::ConstraintViolation(why)) => {
            assert_eq!(why, "UNIQUE constraint failed: u");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(db.contents(), before);
    assert!(!db.conn.in_transaction());
}

/// Some statements that change a few rows of `t`. Both branches add rows with
/// the same few ids, and one that is there already is left as it is.
fn some_changes(rng: &mut Rng) -> Vec<String> {
    let mut change = |_| {
        let [id, a, b] = [12, 5, 3].map(|limit| rng.below(limit));
        match rng.below(6) {
            0 => format!("DELETE FROM t WHERE id = {id}"),
            1 => format!("INSERT OR IGNORE INTO t (id, a, b) VALUES ({id}, {a}, '{b}')"),
            2 => format!("UPDATE t SET a = NULL WHERE id = {id}"),
            3 => format!("UPDATE t SET b = '{b}' WHERE id = {id}"),
            _ => format!("UPDATE t SET a = {a} WHERE id = {id}"),
        }
    };
    (0..4).map(&mut change).collect()
}

/// A unique index that is told to be a conflict cannot be made on what the
/// merge leaves, and one that is not told is there.
#[test]
fn a_conflict_is_told_exactly_where_the_index_cannot_be_made() {
    let seed = seed(0x0b12);
    let mut rng = Rng::new(seed);
    let [mut made, mut refused] = [0, 0];
    for round in 0..rounds(60) {
        let at = format!("seed {seed}, round {round}");
        let column = rng.pick(&[
            "c INTEGER DEFAULT 4",
            "c INTEGER GENERATED ALWAYS AS (a / 2) STORED",
            "c INTEGER GENERATED ALWAYS AS (a + 1) VIRTUAL",
        ]);
        let mut base = vec![TABLE.to_string()];
        base.extend((1..6).map(|a| format!("INSERT INTO t VALUES ({a}, {a}, '{a}')")));
        let has_column = rng.one_in(3);
        let mut theirs = some_changes(&mut rng);
        if has_column {
            theirs.push(format!("ALTER TABLE t ADD COLUMN {column}"));
        }
        theirs.extend(some_changes(&mut rng));
        let ours = some_changes(&mut rng);
        let [base, theirs, ours] =
            [&base, &theirs, &ours].map(|list| list.iter().map(String::as_str).collect::<Vec<_>>());

        // The indexes are those of these that the branch can have.
        let mut db = Branches::new(&base, &theirs, &ours);
        db.conn.branch_switch("b").unwrap();
        let on_b = [
            "(a)",
            "(a DESC, b)",
            "(a) WHERE b > '1'",
            "((a * 2)) WHERE id > 2",
            if has_column { "(c)" } else { "(b)" },
        ];
        let mut indexes = Vec::new();
        for (n, on) in on_b.iter().enumerate() {
            let sql = format!("CREATE UNIQUE INDEX u{n} ON t {on}");
            if db.conn.execute(&sql).is_ok() {
                indexes.push((format!("u{n}"), sql));
            }
        }
        db.conn.branch_switch("main").unwrap();

        let preview = db.preview(MergeStrategy::Ours);
        let report = db.merge(MergeStrategy::Ours);
        assert_eq!(report.conflicts, preview.conflicts, "{at}");
        let there = db.conn.schema_snapshot().unwrap().indexes;
        for (name, sql) in indexes {
            let told = report.conflicts.iter().any(|conflict| {
                conflict.kind == "unique_index_conflict"
                    && conflict.detail.starts_with(&format!("Index '{name}' "))
            });
            assert_eq!(there.contains_key(&name), !told, "{at}: {sql}");
            match told {
                true => db.refuses(&name, &sql),
                false => made += 1,
            }
            refused += usize::from(told);
        }
    }
    assert!(made > 10 && refused > 10, "{made} made, {refused} refused");
}

#[test]
fn a_diff_tells_the_kind_of_each_index() {
    let db = Branches::new(
        &[
            TABLE,
            "CREATE INDEX same ON t (a, b)",
            "CREATE INDEX was_plain ON t (a)",
            "CREATE INDEX was_tree ON t (b)",
        ],
        &[
            "DROP INDEX was_plain",
            "DROP INDEX was_tree",
            "CREATE UNIQUE INDEX was_plain ON t (a)",
            "CREATE INDEX was_tree ON t USING HASH (b)",
            "CREATE UNIQUE INDEX new ON t (b DESC) WHERE a > 1",
        ],
        &[],
    );
    assert_eq!(
        db.conn.branch_diff("main", "b").unwrap().schema_changes,
        [
            "DROP INDEX was_plain;",
            "DROP INDEX was_tree;",
            "CREATE UNIQUE INDEX new ON t (b DESC) WHERE a > 1;",
            "CREATE UNIQUE INDEX was_plain ON t (a);",
            "CREATE INDEX was_tree ON t USING HASH (b);",
        ]
    );
    assert_eq!(
        db.conn.branch_diff("b", "main").unwrap().schema_changes,
        [
            "DROP INDEX new;",
            "DROP INDEX was_plain;",
            "DROP INDEX was_tree;",
            "CREATE INDEX was_plain ON t (a);",
            "CREATE INDEX was_tree ON t (b);",
        ]
    );
}

#[test]
fn a_preview_tells_the_kind_of_the_index() {
    let mut conn = Database::in_memory().connect();
    conn.execute(TABLE).unwrap();
    for sql in INDEXES {
        let preview = conn.preview(sql).unwrap();
        assert_eq!(preview.schema_changes, [format!("{sql};")]);
    }
}

#[test]
fn the_snapshot_has_all_that_makes_the_index_again() {
    let [mut conn, mut again] = [(); 2].map(|_| Database::in_memory().connect());
    conn.execute(TABLE).unwrap();
    again.execute(TABLE).unwrap();
    for sql in INDEXES {
        conn.execute(sql).unwrap();
    }
    let snapshot = conn.schema_snapshot().unwrap();
    let mut indexes: Vec<&IndexSchema> = snapshot.indexes.values().collect();
    indexes.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(indexes.len(), INDEXES.len());
    for (index, sql) in indexes.into_iter().zip(INDEXES) {
        assert_eq!(index.to_sql(), sql);
        assert_eq!(index.unique, sql.starts_with("CREATE UNIQUE"), "{sql}");
        assert!(sql.ends_with(&index.on_sql()), "{sql}");
        again.execute(&index.to_sql()).unwrap();
    }
    let made = again.schema_snapshot().unwrap();
    assert_eq!(made, snapshot);
    assert_eq!(schema_diff_sql(&snapshot, &made), [""; 0]);
}
