//! `CREATE TABLE ... AS SELECT`, in both engines: the types of its columns,
//! its rows, and that it is one statement.

mod common;

use std::collections::BTreeMap;

use common::{rounds, seed, Rng, TempDir};
use ferrous_db::{
    CdcEvent, Connection, DataType, Database, ExecutionLimits, FerrousDB, FerrousDBError, Output,
    Real,
};

/// The same statements in both engines.
struct Both {
    memory: FerrousDB,
    paged: Connection,
}

impl Both {
    fn new(setup: &[&str]) -> Self {
        let mut both = Both {
            memory: FerrousDB::in_memory(),
            paged: Database::in_memory().connect(),
        };
        for sql in setup {
            both.run(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
        }
        both
    }

    /// Runs a statement in both, which have to say the same of it.
    fn run(&mut self, sql: &str) -> Result<Output, FerrousDBError> {
        let said = [self.memory.execute(sql), self.paged.execute(sql)];
        let [memory, paged] = said.each_ref().map(|said| match said {
            Ok(output) => format!("{output:?}"),
            Err(err) => err.to_string(),
        });
        assert_eq!(memory, paged, "{sql}");
        let [_, paged] = said;
        paged
    }

    /// The columns of a table, as `name TYPE`.
    fn columns(&self, table: &str) -> Vec<String> {
        let named = |columns: &[ferrous_db::ColumnSchema]| -> Vec<String> {
            let column = |c: &ferrous_db::ColumnSchema| format!("{} {}", c.name, c.data_type);
            columns.iter().map(column).collect()
        };
        let memory = named(&self.memory.tables[table].schema);
        let paged = self.paged.table_schema(table).unwrap();
        assert_eq!(memory, named(&paged.unwrap().columns), "{table}");
        memory
    }

    fn rows(&self, sql: &str) -> Vec<Vec<Option<DataType>>> {
        let memory = self.memory.query(sql).unwrap().rows;
        assert_eq!(memory, self.paged.query(sql).unwrap().rows, "{sql}");
        memory
    }

    /// The columns of a table made of a query, which is taken away again.
    fn made_of(&mut self, query: &str) -> Vec<String> {
        self.run(&format!("CREATE TABLE made AS {query}"))
            .unwrap_or_else(|err| panic!("{query}: {err}"));
        let columns = self.columns("made");
        self.run("DROP TABLE made").unwrap();
        columns
    }
}

const TABLE: &str = "CREATE TABLE t (i INTEGER, r REAL, s TEXT, b BLOB, f BOOLEAN)";
const ROWS: &str = "INSERT INTO t VALUES (1, 1.5, 'one', x'01', TRUE), \
                    (2, 2.0, 'two', x'02', FALSE), (NULL, NULL, NULL, NULL, NULL)";

#[test]
fn a_table_made_of_no_rows_takes_what_the_columns_it_was_made_of_take() {
    let mut both = Both::new(&[
        "CREATE TABLE t (a INTEGER, r REAL)",
        "CREATE TABLE c AS SELECT a, r FROM t",
        "INSERT INTO c VALUES (1, 2.0)",
    ]);
    assert_eq!(both.columns("c"), ["a INTEGER", "r REAL"]);
    let wrong = both.run("INSERT INTO c VALUES ('x', 2.0)").unwrap_err();
    assert!(wrong.to_string().contains("column 'a'"), "{wrong}");
    assert_eq!(both.rows("SELECT * FROM c").len(), 1);
}

#[test]
fn every_declared_type_gives_its_own_with_and_without_rows() {
    let mut both = Both::new(&[
        "CREATE TABLE t (i INT, n BIGINT, r DOUBLE, s VARCHAR(10), c CHAR(3), \
         day DATE, at TIMESTAMP, f BOOLEAN, b BLOB, v VECTOR(2))",
        "CREATE VIEW w AS SELECT * FROM t",
    ]);
    let types = both.made_of("SELECT * FROM t");
    for column in [
        "i INTEGER",
        "n INTEGER",
        "r REAL",
        "s TEXT",
        "f BOOLEAN",
        "b BLOB",
    ] {
        assert!(types.contains(&column.to_string()), "{types:?}");
    }
    assert_eq!(both.made_of("SELECT * FROM w"), types);
    let values = "INSERT INTO t VALUES (1, 2, 1.5, 'x', 'y', '2026-01-02', \
                  '2026-01-02 10:00:00', TRUE, x'00', x'0000803f00000040')";
    both.run(values).unwrap();
    assert_eq!(both.made_of("SELECT * FROM t"), types);
    assert_eq!(both.made_of("SELECT * FROM w"), types);
    both.run("CREATE TABLE c AS SELECT * FROM t").unwrap();
    assert_eq!(both.rows("SELECT * FROM c"), both.rows("SELECT * FROM t"));
}

#[test]
fn the_type_of_what_a_query_computes_is_the_same_with_and_without_rows() {
    let queries: &[(&str, &[&str])] = &[
        (
            "SELECT i + 1 AS a, i * r AS b, s || 'x' AS c, i > 1 AS d FROM t",
            &["a INTEGER", "b REAL", "c TEXT", "d BOOLEAN"],
        ),
        ("SELECT CAST(i AS REAL) AS a FROM t", &["a REAL"]),
        ("SELECT CAST(i AS TEXT) AS a FROM t", &["a TEXT"]),
        // Of both types of number, each is one that is not whole.
        ("SELECT COALESCE(r, i) AS a FROM t", &["a REAL"]),
        (
            "SELECT CASE WHEN i = 1 THEN i ELSE r END AS a FROM t",
            &["a REAL"],
        ),
        (
            "SELECT COUNT(*) AS n, SUM(i) AS s, AVG(i) AS a, MAX(s) AS m FROM t GROUP BY f",
            &["n INTEGER", "s INTEGER", "a REAL", "m TEXT"],
        ),
        ("SELECT rowid AS id, b FROM t", &["id INTEGER", "b BLOB"]),
        (
            "SELECT i, s FROM t ORDER BY r DESC LIMIT 2",
            &["i INTEGER", "s TEXT"],
        ),
        ("SELECT DISTINCT f FROM t", &["f BOOLEAN"]),
        (
            "SELECT x.i, y.r FROM t AS x JOIN t AS y ON x.i = y.i",
            &["i INTEGER", "r REAL"],
        ),
        (
            "SELECT x.i, y.r FROM t AS x LEFT JOIN t AS y ON x.i = y.i + 1",
            &["i INTEGER", "r REAL"],
        ),
        ("SELECT i FROM t UNION SELECT i + 1 FROM t", &["i INTEGER"]),
        // Whole numbers go with those that are not, on any side.
        ("SELECT i FROM t UNION SELECT r FROM t", &["i REAL"]),
        ("SELECT r FROM t UNION ALL SELECT i FROM t", &["r REAL"]),
        (
            "SELECT i FROM t UNION ALL SELECT i FROM t UNION ALL SELECT r FROM t",
            &["i REAL"],
        ),
        (
            "SELECT i, r FROM t UNION SELECT r, i FROM t ORDER BY 1",
            &["i REAL", "r REAL"],
        ),
        (
            "SELECT * FROM (SELECT r, s FROM t) AS w",
            &["r REAL", "s TEXT"],
        ),
        (
            "WITH RECURSIVE n (x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 3) \
             SELECT x, i FROM n LEFT JOIN t ON t.i = n.x",
            &["x INTEGER", "i INTEGER"],
        ),
        (
            "WITH w AS (SELECT r, s FROM t) SELECT * FROM w",
            &["r REAL", "s TEXT"],
        ),
        (
            "SELECT i FROM t WHERE i IN (SELECT i FROM t)",
            &["i INTEGER"],
        ),
        (
            "SELECT s, ROW_NUMBER() OVER (ORDER BY i) AS n FROM t",
            &["s TEXT", "n INTEGER"],
        ),
    ];
    for &(query, types) in queries {
        let mut both = Both::new(&[TABLE]);
        assert_eq!(both.made_of(query), types, "{query}, without rows");
        both.run(ROWS).unwrap();
        assert_eq!(both.made_of(query), types, "{query}, with rows");
        both.run(&format!("CREATE TABLE made AS {query}")).unwrap();
        // Whole numbers are equal to what they are in a column of REAL.
        let shown = |sql: &str| {
            let rows = both.rows(sql).into_iter();
            let mut rows: Vec<_> = rows
                .map(|row| {
                    row.iter()
                        .map(|value| value.as_ref().map(DataType::get_value))
                        .collect::<Vec<_>>()
                })
                .collect();
            rows.sort();
            format!("{rows:?}").replace(".0\"", "\"")
        };
        assert_eq!(shown("SELECT * FROM made"), shown(query), "{query}");
    }
}

#[test]
fn what_nothing_tells_the_type_of_is_told_by_its_values_and_is_text_without_any() {
    let mut both = Both::new(&[TABLE, ROWS]);
    assert_eq!(both.made_of("SELECT NULL AS x"), ["x TEXT"]);
    assert_eq!(
        both.made_of("SELECT NULL AS x, i FROM t"),
        ["x TEXT", "i INTEGER"]
    );
    assert_eq!(
        both.made_of("SELECT NULL AS x UNION ALL SELECT 1"),
        ["x INTEGER"]
    );
    assert_eq!(
        both.made_of("SELECT 1 AS x UNION ALL SELECT NULL"),
        ["x INTEGER"]
    );
    assert_eq!(
        both.made_of("SELECT 1 AS a, 'x' AS b, 2.5 AS c"),
        ["a INTEGER", "b TEXT", "c REAL"]
    );
}

#[test]
fn a_statement_that_fails_leaves_no_table() {
    let mut both = Both::new(&[TABLE, ROWS]);
    for (query, why) in [
        (
            "SELECT i FROM t UNION ALL SELECT s FROM t",
            "Type mismatch for column 'i'",
        ),
        (
            "SELECT i FROM t UNION ALL SELECT f FROM t",
            "Type mismatch for column 'i'",
        ),
        // A whole number that no REAL is the same as.
        (
            "SELECT 9007199254740993 AS n UNION ALL SELECT 1.5",
            "column 'n'",
        ),
        ("SELECT i, 4 / (i - 2) AS d FROM t", "divides by zero"),
        (
            "SELECT i + 9223372036854775806 AS n FROM t",
            "does not fit an INTEGER",
        ),
        ("SELECT i, r AS i FROM t", "i"),
        ("SELECT nothing FROM t", "nothing"),
        ("SELECT * FROM made", "made"),
    ] {
        let said = both.run(&format!("CREATE TABLE made AS {query}"));
        let Err(said) = said else {
            panic!("{query}: it was made");
        };
        let said = said.to_string();
        assert!(said.contains(why), "{query}: {said}");
        assert!(!both.memory.tables.contains_key("made"), "{query}");
        assert!(
            both.paged.table_schema("made").unwrap().is_none(),
            "{query}"
        );
        assert!(!both.paged.in_transaction(), "{query}");
    }
    let again = both.run("CREATE TABLE t AS SELECT 1 AS a").unwrap_err();
    assert!(again.to_string().contains("'t'"), "{again}");
    assert_eq!(both.rows("SELECT * FROM t").len(), 3);
}

#[test]
fn a_table_that_is_there_already_stays_as_it_is() {
    let mut both = Both::new(&[TABLE, ROWS]);
    let said = both
        .run("CREATE TABLE IF NOT EXISTS t AS SELECT 1 AS a")
        .unwrap();
    assert!(matches!(said, Output::Done(text) if text == "Table 't' already exists"));
    assert_eq!(both.columns("t").len(), 5);
    both.run("CREATE TABLE IF NOT EXISTS u AS SELECT i FROM t")
        .unwrap();
    assert_eq!(both.rows("SELECT * FROM u").len(), 3);
}

#[test]
fn a_temporary_table_that_was_there_before_it_is_not_taken_away() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute(TABLE).unwrap();
    conn.execute(ROWS).unwrap();
    {
        let mut other = db.connect();
        other
            .execute("CREATE TEMP TABLE IF NOT EXISTS t (a INTEGER)")
            .unwrap();
        other
            .execute("CREATE TEMP TABLE IF NOT EXISTS t AS SELECT 1 AS a")
            .unwrap();
        other
            .execute("CREATE TEMP TABLE mine AS SELECT i FROM t")
            .unwrap();
        other
            .execute("CREATE TEMP TABLE IF NOT EXISTS mine AS SELECT i FROM t")
            .unwrap();
    }
    assert_eq!(conn.query("SELECT * FROM t").unwrap().rows.len(), 3);
    assert!(conn.table_schema("mine").unwrap().is_none());
}

#[test]
fn in_a_transaction_it_reads_what_was_changed_and_is_undone_with_it() {
    let dir = TempDir::new();
    let db = Database::open(dir.path().join("t.ferrous")).unwrap();
    let mut conn = db.connect();
    conn.execute(TABLE).unwrap();
    let count = |conn: &Connection, sql: &str| conn.query(sql).unwrap().rows.len();
    for begin in ["BEGIN", "BEGIN CONCURRENT"] {
        conn.execute(begin).unwrap();
        conn.execute(ROWS).unwrap();
        conn.execute("CREATE TABLE a AS SELECT * FROM t").unwrap();
        conn.execute("SAVEPOINT s").unwrap();
        conn.execute("INSERT INTO a SELECT * FROM t").unwrap();
        conn.execute("CREATE TABLE b AS SELECT i, s FROM a")
            .unwrap();
        assert_eq!(count(&conn, "SELECT * FROM b"), 6);
        // One that fails takes only itself away.
        conn.execute("CREATE TABLE c AS SELECT 1 / (i - 2) AS x FROM a")
            .unwrap_err();
        assert_eq!(count(&conn, "SELECT * FROM b"), 6);
        conn.execute("ROLLBACK TO s").unwrap();
        assert!(conn.table_schema("b").unwrap().is_none());
        assert_eq!(count(&conn, "SELECT * FROM a"), 3);
        conn.execute("ROLLBACK").unwrap();
        assert!(conn.table_schema("a").unwrap().is_none());
        assert_eq!(count(&conn, "SELECT * FROM t"), 0);
        conn.check_physical_integrity().unwrap();
    }
    conn.execute("BEGIN CONCURRENT").unwrap();
    conn.execute(ROWS).unwrap();
    conn.execute("CREATE TABLE a AS SELECT * FROM t").unwrap();
    conn.execute("COMMIT").unwrap();
    assert_eq!(count(&conn, "SELECT * FROM a"), 3);
    assert!(conn.check_integrity().unwrap().problems.is_empty());
}

#[test]
fn who_asks_for_each_row_is_told_of_those_of_a_new_table() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    conn.execute(TABLE).unwrap();
    conn.execute(ROWS).unwrap();
    let make = "CREATE TABLE made AS SELECT i, r FROM t";

    let seen = conn.preview(make).unwrap();
    assert_eq!(seen.rows_affected, 3);
    assert!(conn.table_schema("made").unwrap().is_none());

    let most = |rows| ExecutionLimits {
        max_rows_affected: Some(rows),
        ..ExecutionLimits::default()
    };
    conn.set_limits(most(2));
    conn.execute(make).unwrap_err();
    assert!(conn.table_schema("made").unwrap().is_none());
    conn.set_limits(most(3));
    conn.execute(make).unwrap();
    let limited = conn.table_schema("made").unwrap().unwrap();
    conn.set_limits(ExecutionLimits::default());
    conn.execute("DROP TABLE made").unwrap();
    // It is the same table, whichever way its rows came.
    conn.execute(make).unwrap();
    let made = conn.table_schema("made").unwrap().unwrap();
    assert_eq!(format!("{limited:?}"), format!("{made:?}"));
    conn.execute("DROP TABLE made").unwrap();

    let changes = db.subscribe_cdc();
    conn.execute(make).unwrap();
    let rows = std::iter::from_fn(|| changes.try_recv().ok());
    let rows =
        rows.filter(|change| matches!(change, CdcEvent::Insert { table, .. } if table == "made"));
    assert_eq!(rows.count(), 3);
}

// ---------------------------------------------------------------------------
// What a table is made of is what the query gives
// ---------------------------------------------------------------------------

/// An expression of the columns of `t`, and sometimes one that fails.
fn expression(rng: &mut Rng, depth: usize) -> String {
    let numbers = [
        "i",
        "r",
        "k",
        "2",
        "0.5",
        "-3",
        "0",
        "7",
        "9223372036854775807",
    ];
    if depth == 0 || rng.one_in(4) {
        return rng.pick(&numbers).to_string();
    }
    let left = expression(rng, depth - 1);
    let right = expression(rng, depth - 1);
    format!("({left} {} {right})", rng.pick(&["+", "-", "*", "/", "%"]))
}

fn output(rng: &mut Rng) -> String {
    match rng.below(8) {
        0..=2 => rng
            .pick(&["i", "r", "s", "b", "f", "k", "rowid"])
            .to_string(),
        3 | 4 => expression(rng, 2),
        5 => rng
            .pick(&[
                "s || 'x'",
                "'<' || s || '>' || s",
                "s || i",
                "b || s",
                "'' || ''",
            ])
            .to_string(),
        6 => rng
            .pick(&[
                "UPPER(s)",
                "COALESCE(i, r)",
                "i IS NULL",
                "NULL",
                "LENGTH(s)",
            ])
            .to_string(),
        _ => rng.pick(&["r", "k", "i", "s"]).to_string(),
    }
}

fn condition(rng: &mut Rng) -> String {
    let compared = rng.pick(&["=", "<>", "<", "<=", ">", ">="]);
    match rng.below(6) {
        0 => String::new(),
        1 => format!(" WHERE i {compared} 3"),
        2 => format!(" WHERE s {compared} 'm' AND k > 2"),
        3 => " WHERE f OR r IS NULL".to_string(),
        _ => {
            let left = expression(rng, 2);
            let more = rng.pick(&["", "", " AND i < 3", " AND r * 2 > k", " AND 1 / i < 2"]);
            format!(" WHERE {left} {compared} {}{more}", expression(rng, 1))
        }
    }
}

#[test]
fn a_table_has_the_rows_that_the_query_gives_or_fails_as_it_does() {
    let mut rng = Rng::new(seed(27));
    let (mut made, mut failed) = (0, 0);
    for round in 0..rounds(12) {
        let mut both = Both::new(&[
            "CREATE TABLE t (k INTEGER PRIMARY KEY, i INTEGER, r REAL, s TEXT, b BLOB, f BOOLEAN)",
        ]);
        for k in 0..rng.below(30) {
            let i = rng.pick(&[
                "NULL",
                "0",
                "1",
                "2",
                "3",
                "-5",
                "9223372036854775807",
                "-9223372036854775808",
            ]);
            let r = rng.pick(&["NULL", "0.0", "0.5", "-1.5", "3.0", "1e308", "1e-300"]);
            let s = rng.pick(&[
                "NULL",
                "''",
                "'a'",
                "'mm'",
                "'ação'",
                "'a longer text than others'",
            ]);
            let b = rng.pick(&["NULL", "x''", "x'ff00'"]);
            let f = rng.pick(&["NULL", "TRUE", "FALSE"]);
            both.run(&format!(
                "INSERT INTO t VALUES ({k}, {i}, {r}, {s}, {b}, {f})"
            ))
            .unwrap();
        }
        // So that the columns are not always in the order they are stored in.
        for _ in 0..40 {
            let outputs: Vec<String> = (0..1 + rng.below(4))
                .map(|at| format!("{} AS c{at}", output(&mut rng)))
                .collect();
            let all = rng.one_in(6);
            let outputs = if all { "*".into() } else { outputs.join(", ") };
            let mut query = format!("SELECT {outputs} FROM t{}", condition(&mut rng));
            if rng.one_in(5) && !all {
                query = format!("{query} UNION ALL {query}");
            }
            let case = format!("seed {}, round {round}: {query}", seed(27));
            let given = both.paged.query(&query);
            let said = both.run(&format!("CREATE TABLE made AS {query}"));
            match (given, said) {
                (Ok(given), Ok(_)) => {
                    made += 1;
                    let found = both.rows("SELECT * FROM made");
                    let types = both.columns("made");
                    assert_eq!(found.len(), given.rows.len(), "{case}");
                    for (found, given) in found.iter().zip(&given.rows) {
                        for ((found, given), is) in found.iter().zip(given).zip(&types) {
                            // A whole number is a REAL in a column of them.
                            let given = match given {
                                Some(DataType::Integer(n)) if is.ends_with("REAL") => {
                                    Some(DataType::Real(Real::new(*n as f64).unwrap()))
                                }
                                given => given.clone(),
                            };
                            assert_eq!(*found, given, "{case}");
                        }
                    }
                    both.run("DROP TABLE made").unwrap();
                }
                (Err(given), Err(said)) => {
                    failed += 1;
                    assert_eq!(given.to_string(), said.to_string(), "{case}");
                }
                // No column has whole numbers that are no REAL beside others.
                (Ok(_), Err(said)) => {
                    assert!(said.to_string().contains("Type mismatch"), "{case}: {said}");
                }
                (Err(given), Ok(_)) => panic!("{case}: {given}"),
            }
        }
    }
    assert!(made > 100 && failed > 20, "{made} made, {failed} failed");
}

// ---------------------------------------------------------------------------
// The tree that it makes is one as any other
// ---------------------------------------------------------------------------

type Model = BTreeMap<i64, String>;

fn whole(conn: &Connection, model: &Model, case: &str) {
    conn.check_physical_integrity()
        .unwrap_or_else(|err| panic!("{case}: {err}"));
    let found = conn.check_integrity().unwrap();
    assert!(found.problems.is_empty(), "{case}: {:?}", found.problems);
    let rows = conn
        .query("SELECT rowid, s FROM made ORDER BY rowid")
        .unwrap()
        .rows;
    assert_eq!(rows.len(), model.len(), "{case}");
    let count = conn.query("SELECT COUNT(*) FROM made").unwrap().rows;
    assert_eq!(count, [[Some((model.len() as i64).into())]], "{case}");
    for (row, (id, text)) in rows.iter().zip(model) {
        let is = [
            Some(DataType::Integer(*id)),
            Some(DataType::Text(text.clone())),
        ];
        assert!(row[..] == is, "{case}: row {id}");
    }
}

#[test]
fn a_table_that_was_made_at_once_is_changed_as_any_other() {
    let mut rng = Rng::new(seed(41));
    // Of these lengths are the texts: small ones, those that go on in other
    // pages, and all sorts.
    let kinds: [(&str, usize, &[usize]); 7] = [
        ("no row", 0, &[0]),
        ("one row", 1, &[0]),
        ("one long row", 1, &[40_000]),
        ("several levels", 6_000, &[300, 310, 900]),
        ("long rows", 60, &[5_000, 3, 12_000]),
        (
            "rows that fill a page",
            300,
            &[4_050, 4_060, 4_070, 4_080, 2_020, 1_340],
        ),
        (
            "all sorts",
            900,
            &[0, 1, 10, 90, 200, 800, 1_000, 1_010, 1_020, 2_000, 9_000],
        ),
    ];
    for (kind, count, lengths) in kinds {
        let case = format!("seed {}: {kind}", seed(41));
        let dir = TempDir::new();
        let path = dir.path().join("t.ferrous");
        let mut db = Database::open(&path).unwrap();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE t (s TEXT)").unwrap();
        conn.execute("CREATE TABLE log (what TEXT)").unwrap();
        conn.begin().unwrap();
        let mut model = Model::new();
        for id in 1..=count as i64 {
            let length = rng.pick(lengths) + if rng.one_in(3) { rng.below(12) } else { 0 };
            let text = "x".repeat(length);
            conn.execute(&format!("INSERT INTO t VALUES ('{text}')"))
                .unwrap();
            model.insert(id, text);
        }
        conn.commit().unwrap();
        conn.execute("CREATE TABLE made AS SELECT s FROM t")
            .unwrap();
        whole(&conn, &model, &case);

        let steps = 40 * rounds(2);
        for step in 0..steps {
            let case = format!("{case}, step {step}");
            // Some of the changes are undone.
            let undone = rng.one_in(3).then(|| model.clone());
            if undone.is_some() {
                conn.execute("BEGIN").unwrap();
            }
            for _ in 0..1 + rng.below(4) {
                let text = "y".repeat(rng.pick(&[0, 5, 40, 700, 4_000, 9_000]));
                let most = model.last_key_value().map_or(1, |(id, _)| id + 1);
                let id = 1 + rng.below(most as usize) as i64;
                match rng.below(4) {
                    0 => {
                        conn.execute(&format!("INSERT INTO made VALUES ('{text}')"))
                            .unwrap();
                        let new = conn.query("SELECT MAX(rowid) FROM made").unwrap();
                        let Some(DataType::Integer(new)) = new.rows[0][0] else {
                            panic!("{case}")
                        };
                        assert!(model.insert(new, text).is_none(), "{case}");
                    }
                    1 => {
                        conn.execute(&format!("UPDATE made SET s = '{text}' WHERE rowid = {id}"))
                            .unwrap();
                        if let Some(held) = model.get_mut(&id) {
                            *held = text;
                        }
                    }
                    2 => {
                        conn.execute(&format!("DELETE FROM made WHERE rowid = {id}"))
                            .unwrap();
                        model.remove(&id);
                    }
                    _ => {
                        let to = id + rng.below(40) as i64;
                        conn.execute(&format!(
                            "DELETE FROM made WHERE rowid >= {id} AND rowid < {to}"
                        ))
                        .unwrap();
                        model.retain(|at, _| !(id..to).contains(at));
                    }
                }
            }
            if let Some(before) = undone {
                conn.execute("ROLLBACK").unwrap();
                model = before;
            }
            if step % 20 == 0 {
                whole(&conn, &model, &case);
            }
            if step == steps / 2 {
                conn.execute("CREATE INDEX made_s ON made (s)").unwrap();
                drop((conn, db));
                db = Database::open(&path).unwrap();
                conn = db.connect();
                whole(&conn, &model, &case);
            }
        }
        whole(&conn, &model, &case);
        conn.vacuum().unwrap();
        whole(&conn, &model, &case);
        drop((conn, db));
        let db = Database::open(&path).unwrap();
        whole(&db.connect(), &model, &case);
    }
}
