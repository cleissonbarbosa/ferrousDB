//! `IN` with more values than are compared one by one: they are looked up, in
//! both engines. The rows are those that the same comparisons joined with `OR`
//! give, and so is what is unknown and what fails.

mod common;

use common::{rounds, seed, Rng};
use ferrous_db::{Connection, DataType, Database, FerrousDB, FerrousDBError, Output};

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
        let changed = |output: Result<Output, FerrousDBError>| match output {
            Ok(Output::Affected { rows, .. }) => Ok(rows),
            Ok(_) => Ok(0),
            Err(err) => Err(err.to_string()),
        };
        let memory = changed(self.memory.execute(sql));
        let paged = changed(self.paged.execute(sql));
        assert_eq!(memory, paged, "{sql}");
        memory
    }

    /// The rows of a query, each as `1|text|NULL`, or what it fails with. It
    /// is the same in both.
    fn answer(&self, sql: &str) -> Result<Vec<String>, String> {
        let written = |value: &Option<DataType>| match value {
            Some(value) => value.get_value(),
            None => "NULL".to_string(),
        };
        let row = |row: &Vec<Option<DataType>>| row.iter().map(written).collect::<Vec<_>>();
        let [memory, paged] =
            [self.memory.query(sql), self.paged.query(sql)].map(|found| match found {
                Ok(found) => Ok(found.rows.iter().map(|one| row(one).join("|")).collect()),
                Err(err) => Err(err.to_string()),
            });
        assert_eq!(memory, paged, "{sql}");
        memory
    }

    fn rows(&self, sql: &str) -> Vec<String> {
        self.answer(sql)
            .unwrap_or_else(|err| panic!("{sql}: {err}"))
    }
}

/// The numbers `from` to `to` with a comma between them.
fn numbers(from: i64, to: i64) -> String {
    let numbers: Vec<String> = (from..=to).map(|number| number.to_string()).collect();
    numbers.join(", ")
}

/// Values of a type as they are written, some of which are equal and some of
/// which nearly are.
fn written(kind: &str) -> &'static [&'static str] {
    match kind {
        "INTEGER" => &[
            "-9223372036854775807",
            "-9007199254740993",
            "-9007199254740992",
            "-3",
            "0",
            "1",
            "2",
            "3",
            "4",
            "5",
            "9007199254740992",
            "9007199254740993",
            "9223372036854775807",
        ],
        "REAL" => &[
            "-1e300",
            "-9007199254740992.0",
            "-3.0",
            "-0.5",
            "0.0",
            "0.5",
            "1.0",
            "2.0",
            "2.5",
            "3.0",
            "9007199254740992.0",
            "9223372036854775808.0",
        ],
        "TEXT" => &[
            "''", "' '", "'a'", "'A'", "'a '", "'A  '", "'ab'", "'aB'", "'b'", "'é'", "'É'",
            "'it''s'", "'1'", "'NULL'",
        ],
        "BOOLEAN" => &["true", "false"],
        "BLOB" => &["x''", "x'00'", "x'61'", "x'6100'", "x'ff'"],
        _ => unreachable!("{kind}"),
    }
}

/// Every form of `IN` with a list of up to 40 values, some of them NULL, next
/// to the comparisons that it stands for.
#[test]
fn a_list_of_any_length_gives_what_its_comparisons_do() {
    let seed = seed(20_261_226);
    let mut random = Rng::new(seed);
    // How often each test was true, false and unknown.
    let mut told = [0; 3];
    for round in 0..rounds(60) {
        let mut db = Both::new(&[
            "CREATE TABLE t (id INTEGER PRIMARY KEY, i INTEGER, r REAL, s TEXT, b BOOLEAN, \
             x BLOB, marked BOOLEAN)",
        ]);
        let kinds = ["INTEGER", "REAL", "TEXT", "BOOLEAN", "BLOB"];
        for id in 1..=30 {
            let values = kinds.map(|kind| match random.one_in(6) {
                true => "NULL",
                false => random.pick(written(kind)),
            });
            let sql = format!("INSERT INTO t VALUES ({id}, {}, false)", values.join(", "));
            db.run(&sql).unwrap();
        }
        for column in ["i", "r", "s"] {
            if random.one_in(3) {
                db.run(&format!("CREATE INDEX t_{column} ON t ({column})"))
                    .unwrap();
            }
        }

        let (operand, kind) = random.pick(&[
            ("i", "INTEGER"),
            ("i", "REAL"),
            ("i + 0", "INTEGER"),
            ("r", "REAL"),
            ("r", "INTEGER"),
            ("s", "TEXT"),
            ("LOWER(s)", "TEXT"),
            ("s COLLATE NOCASE", "TEXT"),
            ("s COLLATE RTRIM", "TEXT"),
            ("s COLLATE BINARY", "TEXT"),
            ("b", "BOOLEAN"),
            ("x", "BLOB"),
        ]);
        // Few enough different ones that some rows have none of them.
        let some: Vec<&str> = (0..1 + random.below(6))
            .map(|_| random.pick(written(kind)))
            .collect();
        let has_null = random.one_in(3);
        let list: Vec<&str> = (0..1 + random.below(40))
            .map(|_| match has_null && random.one_in(10) {
                true => "NULL",
                false => random.pick(&some),
            })
            .collect();
        let of = format!("round {round} of seed {seed}: {operand} IN {list:?}");

        db.run(&format!("CREATE TABLE listed (v {kind})")).unwrap();
        let values = list.iter().map(|value| format!("({value})"));
        let values = values.collect::<Vec<_>>().join(", ");
        db.run(&format!("INSERT INTO listed VALUES {values}"))
            .unwrap();
        let compared = list.iter().map(|value| format!("{operand} = {value}"));
        let compared = format!("({})", compared.collect::<Vec<_>>().join(" OR "));

        // What it is for each row, and not only whether it is true.
        let wanted = db.rows(&format!("SELECT id, {compared} FROM t ORDER BY id"));
        for row in &wanted {
            told[match row.split_once('|').unwrap().1 {
                "true" => 0,
                "false" => 1,
                _ => 2,
            }] += 1;
        }
        let ids = |of: &str| -> Vec<String> {
            let rows = wanted.iter().filter_map(|row| row.split_once('|'));
            rows.filter(|(_, is_in)| *is_in == of)
                .map(|(id, _)| id.to_string())
                .collect()
        };
        for inside in [list.join(", "), "SELECT v FROM listed".to_string()] {
            let is_in = format!("{operand} IN ({inside})");
            let sql = format!("SELECT id, {is_in} FROM t ORDER BY id");
            assert_eq!(db.rows(&sql), wanted, "{of}: {sql}");
            for (condition, chosen) in [
                (is_in.clone(), ids("true")),
                (format!("{operand} NOT IN ({inside})"), ids("false")),
                (format!("NOT {is_in}"), ids("false")),
                (format!("{is_in} AND id > 0"), ids("true")),
            ] {
                let sql = format!("SELECT id FROM t WHERE {condition} ORDER BY id");
                assert_eq!(db.rows(&sql), chosen, "{of}: {sql}");

                db.run("BEGIN").unwrap();
                let sql = format!("UPDATE t SET marked = true WHERE {condition}");
                assert_eq!(db.run(&sql), Ok(chosen.len()), "{of}: {sql}");
                let marked = db.rows("SELECT id FROM t WHERE marked ORDER BY id");
                assert_eq!(marked, chosen, "{of}: {sql}");
                let sql = format!("DELETE FROM t WHERE {condition}");
                assert_eq!(db.run(&sql), Ok(chosen.len()), "{of}: {sql}");
                let left = db.rows("SELECT id FROM t WHERE marked");
                assert_eq!(left, Vec::<String>::new(), "{of}: {sql}");
                db.run("ROLLBACK").unwrap();
            }
        }
    }
    assert!(told.iter().all(|&times| times > 100), "{told:?}");
}

/// An item that has to be computed is computed only for the rows that no item
/// before it is equal to, and fails for no others.
#[test]
fn an_item_that_fails_does_so_for_the_rows_that_reach_it() {
    let mut db = Both::new(&[
        "CREATE TABLE t (n INTEGER)",
        "INSERT INTO t VALUES (0), (3), (15), (40), (NULL)",
    ]);
    let of = |list: &str| format!("SELECT n FROM t WHERE n IN ({list}) ORDER BY n");
    let up_to_20 = numbers(0, 20);
    let from_1 = numbers(1, 20);

    // 0 is found before the division by it.
    let found = db.rows(&of(&format!("{up_to_20}, 1600 / n")));
    assert_eq!(found, ["0", "3", "15", "40"]);
    // It is not in the list, or only after the division.
    for list in [
        format!("{from_1}, 1600 / n"),
        format!("1600 / n, {up_to_20}"),
        format!("{from_1}, 1600 / n, {up_to_20}"),
    ] {
        let err = db.answer(&of(&list)).unwrap_err();
        assert!(err.contains("1600 / 0"), "{list}: {err}");
        let not_in = format!("SELECT n FROM t WHERE n NOT IN ({list})");
        assert_eq!(db.answer(&not_in), Err(err.clone()), "{list}");
        for sql in ["DELETE FROM t", "UPDATE t SET n = 1"] {
            let failed = db.run(&format!("{sql} WHERE n IN ({list})"));
            assert_eq!(failed, Err(err.clone()), "{list}");
        }
    }
    db.run("DELETE FROM t WHERE n = 0").unwrap();
    let found = db.rows(&of(&format!("{from_1}, 1600 / n, {up_to_20}")));
    assert_eq!(found, ["3", "15", "40"]);
    let not_in = format!("SELECT n FROM t WHERE n NOT IN ({from_1}, NULL, 1600 / n)");
    assert_eq!(db.rows(&not_in), Vec::<String>::new());
}

/// A value of a list is read as one of the type of the column, or refused, as
/// it is in a short one.
#[test]
fn the_values_of_a_long_list_have_the_type_of_the_column() {
    let db = Both::new(&[
        "CREATE TABLE t (n INTEGER, s TEXT)",
        "INSERT INTO t VALUES (7, '7'), (30, '30'), (NULL, NULL)",
    ]);
    let many = numbers(1, 20);
    let found = db.rows(&format!("SELECT n FROM t WHERE n IN ({many}, ' 30 ')"));
    assert_eq!(found, ["7", "30"]);
    assert_eq!(
        db.rows(&format!("SELECT n FROM t WHERE s IN ({many})")),
        ["7"]
    );
    for (short, long) in [
        ("n IN ('abc')", format!("n IN ({many}, 'abc')")),
        ("n NOT IN (true)", format!("n NOT IN ({many}, true)")),
        ("n + 0 IN ('7')", format!("n + 0 IN ({many}, '7')")),
    ] {
        let of = |condition: &str| db.answer(&format!("SELECT n FROM t WHERE {condition}"));
        let short = of(short).unwrap_err();
        assert_eq!(of(&long), Err(short), "{long}");
    }
}

/// The values of a prepared statement are not those of the run before.
#[test]
fn a_prepared_list_has_the_values_of_each_run() {
    let mut db = Both::new(&["CREATE TABLE t (n INTEGER)"]);
    let values: Vec<String> = (1..=60).map(|n| format!("({n})")).collect();
    db.run(&format!("INSERT INTO t VALUES {}", values.join(", ")))
        .unwrap();
    let marks = ["?"; 12].join(", ");
    for (sql, inside) in [
        (format!("SELECT COUNT(*) FROM t WHERE n IN ({marks})"), true),
        (
            format!("SELECT COUNT(*) FROM t WHERE n NOT IN ({marks})"),
            false,
        ),
        (
            format!("SELECT COUNT(*) FROM t WHERE n IN (SELECT n FROM t WHERE n IN ({marks}))"),
            true,
        ),
    ] {
        let memory = db.memory.prepare(&sql).unwrap();
        let paged = db.paged.prepare(&sql).unwrap();
        for first in [1, 40, 55, 100, 1] {
            let there = (first..first + 12).filter(|n| *n <= 60).count() as i64;
            let wanted = if inside { there } else { 60 - there };
            let count = vec![vec![Some(DataType::Integer(wanted))]];
            let found = memory.query(&db.memory, first..first + 12).unwrap();
            assert_eq!(found.rows, count, "{sql} from {first}");
            let found = paged.query_on(&db.paged, first..first + 12).unwrap();
            assert_eq!(found.rows, count, "{sql} from {first}");
        }
    }

    let sql = format!("UPDATE t SET n = -n WHERE n IN ({marks})");
    let memory = db.memory.prepare(&sql).unwrap();
    let paged = db.paged.prepare(&sql).unwrap();
    for (first, wanted) in [(1, 12), (1, 0), (55, 6)] {
        let changed = [
            memory.execute(&mut db.memory, first..first + 12).unwrap(),
            paged.execute_on(&mut db.paged, first..first + 12).unwrap(),
        ];
        for output in changed {
            let Output::Affected { rows, .. } = output else {
                panic!("{output:?}");
            };
            assert_eq!(rows, wanted, "{sql} from {first}");
        }
    }
}

/// Wherever a condition is kept and read again, and wherever it is tested.
#[test]
fn a_long_list_is_tested_wherever_a_condition_is() {
    let kinds: Vec<String> = ('a'..='p').map(|kind| format!("'{kind}'")).collect();
    let kinds = kinds.join(", ");
    let mut db = Both::new(&[
        &format!("CREATE TABLE t (id INT PRIMARY KEY, kind TEXT CHECK (kind IN ({kinds})))"),
        "INSERT INTO t VALUES (1, 'a'), (2, 'p'), (3, NULL), (4, 'a')",
        &format!(
            "CREATE VIEW few AS SELECT id, kind FROM t WHERE id IN ({}, -4)",
            numbers(2, 12)
        ),
    ]);
    // A CHECK refuses what it is false for, and not what is unknown.
    let refused = db.run("INSERT INTO t VALUES (5, 'z')").unwrap_err();
    assert!(refused.contains("CHECK"), "{refused}");
    assert!(db.run("UPDATE t SET kind = 'A' WHERE id = 1").is_err());

    let two = numbers(2, 20);
    let five = numbers(5, 20);
    let but_p = kinds.replace("'p'", "'q'");
    for (sql, wanted) in [
        ("SELECT id FROM few ORDER BY id".to_string(), "2 3 4"),
        (
            format!("SELECT kind FROM t GROUP BY kind HAVING COUNT(*) IN ({two})"),
            "a",
        ),
        (
            format!(
                "SELECT a.id FROM t AS a JOIN t AS b ON a.id = b.id AND a.id IN ({two}) \
                 ORDER BY a.id"
            ),
            "2 3 4",
        ),
        (
            format!(
                "SELECT a.id FROM t AS a JOIN t AS b ON a.kind = b.kind \
                 WHERE a.id + b.id IN ({five}) ORDER BY a.id"
            ),
            "1 4 4",
        ),
        (
            format!("SELECT CASE WHEN id IN ({two}) THEN 'in' ELSE 'out' END FROM t ORDER BY id"),
            "out in in in",
        ),
        (
            format!("SELECT id FROM t WHERE kind NOT IN ({but_p}) ORDER BY id"),
            "2",
        ),
    ] {
        assert_eq!(db.rows(&sql).join(" "), wanted, "{sql}");
    }
}
