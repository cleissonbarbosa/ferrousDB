//! A statement that is run again is run by the plan that was made before, if
//! nothing that it was made of changed, whatever the values of its parameters
//! are. It gives what it does when nothing is kept, whatever happens between two
//! runs of it.

mod common;

use std::thread;

use common::{quote, rounds, seed, Rng, TempDir};
use ferrous_db::{
    Connection, DataType, Database, ExecutionLimits, FerrousDB, FerrousDBError, Param, Real,
    ResultSet, Statement,
};

const SCHEMA: [&str; 9] = [
    "CREATE TABLE makers (id INTEGER PRIMARY KEY, name TEXT, city INTEGER)",
    "CREATE TABLE parts (id INTEGER PRIMARY KEY, maker INTEGER, code TEXT UNIQUE, price REAL, \
     size INTEGER NOT NULL)",
    "CREATE TABLE sales (id INTEGER PRIMARY KEY, part INTEGER, day TEXT NOT NULL, n INTEGER)",
    "CREATE TABLE cities (code INTEGER, name TEXT)",
    "CREATE INDEX parts_maker ON parts (maker)",
    "CREATE INDEX parts_size ON parts (size)",
    "CREATE INDEX parts_price ON parts (price)",
    "CREATE INDEX sales_part ON sales (part, n)",
    "CREATE INDEX sales_day ON sales (day, n DESC)",
];

/// What is changed between two runs, each in both databases.
const CHANGES: [&str; 20] = [
    "DROP INDEX parts_maker",
    "CREATE INDEX parts_maker ON parts (maker)",
    "DROP INDEX parts_size",
    "CREATE INDEX parts_size ON parts (size)",
    "DROP INDEX sales_part",
    "CREATE INDEX sales_part ON sales (part, n)",
    "DROP INDEX sales_part",
    "CREATE INDEX sales_part ON sales (part DESC, n)",
    "DROP INDEX parts_price",
    "CREATE INDEX parts_price ON parts (price)",
    "CREATE INDEX cities_code ON cities (code)",
    "DROP INDEX cities_code",
    "ALTER TABLE parts ADD COLUMN extra INTEGER DEFAULT 3",
    "ALTER TABLE parts DROP COLUMN extra",
    "DELETE FROM makers WHERE id > 20",
    "UPDATE parts SET id = id + 1000 WHERE id BETWEEN 30 AND 40",
    "UPDATE parts SET id = id - 1000 WHERE id > 1000",
    "UPDATE parts SET maker = NULL WHERE id < 5",
    "UPDATE sales SET n = n + 1 WHERE part = 7",
    "DELETE FROM sales WHERE id > 400",
];

/// What a parameter is most often.
#[derive(Clone, Copy)]
enum Of {
    Id,
    Few,
    Price,
    Day,
    Code,
}

use Of::*;

const SELECTS: &[(&str, &[Of])] = &[
    ("SELECT * FROM parts WHERE id = ?", &[Id]),
    ("SELECT code, size + 1 FROM parts WHERE id = ?", &[Id]),
    (
        "SELECT rowid, size FROM parts WHERE id = ? AND size <> ?",
        &[Id, Few],
    ),
    ("SELECT id FROM parts WHERE maker = ?", &[Few]),
    (
        "SELECT id, price FROM parts WHERE maker = ? AND size > ?",
        &[Few, Few],
    ),
    (
        "SELECT id FROM parts WHERE maker = ?1 AND size = ?1",
        &[Few],
    ),
    (
        "SELECT id FROM parts WHERE ? = maker ORDER BY price DESC, id LIMIT 3",
        &[Few],
    ),
    ("SELECT COUNT(*) FROM parts WHERE maker = ?", &[Few]),
    (
        "SELECT COUNT(*) AS n FROM sales WHERE part = ? AND n >= ?",
        &[Few, Few],
    ),
    (
        "SELECT COUNT(*) FROM parts WHERE id BETWEEN ? AND ?",
        &[Id, Id],
    ),
    (
        "SELECT COUNT(*) FROM parts WHERE id > ? AND id > ?",
        &[Id, Id],
    ),
    (
        "SELECT MAX(size), COUNT(*) FROM parts WHERE maker = ?",
        &[Few],
    ),
    (
        "SELECT id, code FROM parts WHERE id BETWEEN ? AND ?",
        &[Id, Id],
    ),
    (
        "SELECT id FROM parts WHERE id BETWEEN ? AND ? AND size < ?",
        &[Id, Id, Few],
    ),
    (
        "SELECT id, size FROM parts WHERE id >= ? ORDER BY id LIMIT 5",
        &[Id],
    ),
    (
        "SELECT id, size FROM parts WHERE id < ? ORDER BY id DESC LIMIT 5",
        &[Id],
    ),
    (
        "SELECT id, size FROM parts WHERE size > ? ORDER BY size LIMIT 7 OFFSET 2",
        &[Few],
    ),
    (
        "SELECT id FROM parts WHERE size >= ? AND size < ? ORDER BY size DESC LIMIT 7",
        &[Few, Few],
    ),
    (
        "SELECT id FROM parts WHERE maker = ? ORDER BY id LIMIT 4",
        &[Few],
    ),
    (
        "SELECT id FROM parts WHERE size <> ? ORDER BY id LIMIT 4",
        &[Few],
    ),
    (
        "SELECT id FROM parts WHERE price > ? ORDER BY price LIMIT 4",
        &[Price],
    ),
    ("SELECT id FROM parts WHERE price = ?", &[Price]),
    ("SELECT id, size FROM parts WHERE code = ?", &[Code]),
    (
        "SELECT id FROM parts WHERE code >= ? ORDER BY code LIMIT 3",
        &[Code],
    ),
    (
        "SELECT id FROM parts WHERE code > ? AND code <= ?",
        &[Code, Code],
    ),
    ("SELECT id FROM parts WHERE maker IN (?, ?)", &[Few, Few]),
    ("SELECT id FROM parts WHERE id IN (3, 9, ?)", &[Id]),
    (
        "SELECT id, n FROM sales WHERE part = ? AND n > ?",
        &[Few, Few],
    ),
    (
        "SELECT id, n FROM sales WHERE part = ? AND n BETWEEN ? AND ?",
        &[Few, Few, Few],
    ),
    ("SELECT id, n FROM sales WHERE day = ?", &[Day]),
    (
        "SELECT id, n FROM sales WHERE day = ? AND n < ?",
        &[Day, Few],
    ),
    (
        "SELECT id, n FROM sales WHERE day > ? AND n < ?",
        &[Day, Few],
    ),
    (
        "SELECT id FROM sales WHERE day < ? AND day >= ?",
        &[Day, Day],
    ),
    ("SELECT 10 / size FROM parts WHERE id = ?", &[Id]),
    (
        "SELECT id FROM parts WHERE id = ? AND 10 / size > ?",
        &[Id, Few],
    ),
    ("SELECT id FROM parts WHERE id = ? OR maker = ?", &[Id, Few]),
    (
        "SELECT p.id, m.name FROM parts p JOIN makers m ON m.id = p.maker WHERE p.id = ?",
        &[Id],
    ),
    (
        "SELECT p.id, m.name FROM parts p LEFT JOIN makers m ON m.id = p.maker WHERE p.id = ?",
        &[Id],
    ),
    (
        "SELECT m.name, p.id FROM makers m JOIN parts p ON p.maker = m.id WHERE m.id = ?",
        &[Few],
    ),
    (
        "SELECT m.name, p.id FROM makers m JOIN parts p ON p.maker = m.id AND p.size > ? \
         WHERE m.id = ?",
        &[Few, Few],
    ),
    (
        "SELECT m.name, p.id FROM makers m LEFT JOIN parts p ON p.maker = m.id AND p.size > ? \
         WHERE m.id = ?",
        &[Few, Few],
    ),
    (
        "SELECT p.id, s.id, m.name FROM parts p JOIN sales s ON s.part = p.id \
         JOIN makers m ON m.id = p.maker WHERE p.id = ? AND s.n <= ?",
        &[Few, Few],
    ),
    (
        "SELECT p.id, s.id FROM parts p JOIN sales s ON s.part = p.id WHERE p.id BETWEEN ? AND ?",
        &[Id, Id],
    ),
    (
        "SELECT COUNT(*), SUM(s.n) FROM parts p, sales s WHERE s.part = p.id AND p.maker = ?",
        &[Few],
    ),
    (
        "SELECT p.id, c.name FROM parts p JOIN makers m ON m.id = p.maker \
         JOIN cities c ON c.code = m.city WHERE p.size = ? ORDER BY p.id LIMIT 6",
        &[Few],
    ),
    (
        "SELECT p.id, s.id FROM parts p JOIN sales s ON s.part = p.id WHERE p.id >= ? \
         ORDER BY p.id LIMIT 6",
        &[Id],
    ),
    (
        "SELECT a.id, b.id FROM parts a, parts b WHERE a.id = ? AND b.id = ?",
        &[Id, Id],
    ),
    (
        "SELECT part, COUNT(*), SUM(n) FROM sales GROUP BY part HAVING COUNT(*) > ?",
        &[Few],
    ),
    (
        "SELECT part, COUNT(*) FROM sales WHERE part > ? GROUP BY part HAVING SUM(n) < ?",
        &[Few, Few],
    ),
    (
        "SELECT p.maker, COUNT(*) FROM parts p JOIN sales s ON s.part = p.id WHERE s.n > ? \
         GROUP BY p.maker HAVING MAX(s.n) > ? ORDER BY p.maker LIMIT 5",
        &[Few, Few],
    ),
    (
        "SELECT maker, MIN(rowid) FROM parts WHERE size <> ? GROUP BY maker",
        &[Few],
    ),
];

type Values = Vec<Option<DataType>>;

fn real(number: f64) -> Option<DataType> {
    Real::new(number).map(DataType::Real)
}

fn value(rng: &mut Rng, of: Of) -> Option<DataType> {
    // One of another type, or none, once in a while.
    match rng.below(40) {
        0 => return None,
        1 => return real(rng.below(30) as f64 / 2.0),
        2 => return Some(DataType::Text(format!("c{}", rng.below(30)))),
        3 => return Some(DataType::Integer(i64::MAX)),
        4 => return Some(DataType::Integer(i64::MIN)),
        _ => {}
    }
    match of {
        Id => Some(DataType::Integer(rng.below(140) as i64 - 5)),
        Few => Some(DataType::Integer(rng.below(14) as i64 - 1)),
        Price => real(rng.below(40) as f64 / 4.0),
        Day => Some(DataType::Text(format!("2026-01-{:02}", rng.below(30)))),
        Code => Some(DataType::Text(format!("c{}", rng.below(130)))),
    }
}

/// `sql` with the values in the place of its parameters.
fn written(sql: &str, values: &Values) -> String {
    let mut next = values.iter().cycle();
    let mut text = String::new();
    for part in sql.replace("?1", "?").split_inclusive('?') {
        text.push_str(part.trim_end_matches('?'));
        if part.ends_with('?') {
            let value = next.next().unwrap().as_ref();
            text.push_str(&value.map_or("NULL".to_string(), DataType::to_sql));
        }
    }
    text
}

fn outcome(result: Result<ResultSet, FerrousDBError>) -> String {
    match result {
        Ok(rows) => format!("{:?} {:?}", rows.columns, rows.rows),
        Err(err) => format!("error: {err}"),
    }
}

/// The rows of a table as a statement that puts them there.
fn rows_of(rng: &mut Rng, table: &str, ids: std::ops::Range<usize>) -> String {
    let rows = ids.map(|id| match table {
        "makers" => format!("({id}, 'maker {id}', {})", rng.below(6)),
        "parts" => format!(
            "({id}, {}, 'c{id}', {:?}, {})",
            match rng.below(12) {
                0 => "NULL".to_string(),
                maker => maker.to_string(),
            },
            rng.below(40) as f64 / 4.0,
            rng.below(12),
        ),
        "sales" => format!(
            "({id}, {}, {}, {})",
            rng.below(12),
            quote(&format!("2026-01-{:02}", rng.below(30))),
            rng.below(12)
        ),
        _ => format!("({id}, 'city {id}')"),
    });
    let rows: Vec<String> = rows.collect();
    let names = match table {
        "parts" => "(id, maker, code, price, size)",
        _ => "",
    };
    format!("INSERT INTO {table} {names} VALUES {}", rows.join(", "))
}

/// The same database twice: in one the statements are run again and again, and
/// the other is the one in memory, which keeps no plan.
struct Pair {
    paged: Connection,
    memory: FerrousDB,
    statements: Vec<(Statement, Statement)>,
}

impl Pair {
    fn new(rng: &mut Rng, paged: Connection) -> Self {
        let mut pair = Pair {
            paged,
            memory: FerrousDB::in_memory(),
            statements: Vec::new(),
        };
        for sql in SCHEMA {
            pair.change(sql);
        }
        for (table, ids) in [
            ("makers", 0..30),
            ("parts", 1..130),
            ("sales", 1..500),
            ("cities", 0..6),
        ] {
            let rows = rows_of(rng, table, ids);
            assert!(pair.change(&rows), "{rows}");
        }
        for (sql, _) in SELECTS {
            let paged = pair.paged.prepare(sql).unwrap();
            let memory = pair.memory.prepare(sql).unwrap();
            pair.statements.push((paged, memory));
        }
        pair
    }

    /// Changes both, and says whether they were.
    fn change(&mut self, sql: &str) -> bool {
        let paged = self.paged.execute(sql);
        let memory = self.memory.execute(sql);
        assert_eq!(
            paged.is_ok(),
            memory.is_ok(),
            "{sql}\n{paged:?}\n{memory:?}"
        );
        paged.is_ok()
    }

    fn check(&mut self, at: usize, values: &Values, said: &str) {
        let (paged, memory) = &self.statements[at];
        let params = || values.iter().cloned().map(Param::from);
        let paged = outcome(paged.query_on(&self.paged, params()));
        let memory = outcome(memory.query(&self.memory, params()));
        assert_eq!(paged, memory, "{} {values:?}\n{said}", SELECTS[at].0);

        // As a text that is given with its values, and with them written in it.
        let paged = outcome(self.paged.query_with(SELECTS[at].0, params()));
        assert_eq!(paged, memory, "{} {values:?}\n{said}", SELECTS[at].0);
        let sql = written(SELECTS[at].0, values);
        let memory = outcome(self.memory.query(&sql));
        // The very same text is known too, from the third time on.
        for _ in 0..4 {
            let paged = outcome(self.paged.query(&sql));
            assert_eq!(paged, memory, "{sql}\n{said}");
        }
    }
}

fn any_changes(pair: &mut Pair, rng: &mut Rng, steps: usize, said: &str) {
    let mut is_open = false;
    for _ in 0..steps {
        // A few of them, each several times.
        let times = 1 + rng.below(9);
        for _ in 0..3 {
            let at = rng.below(SELECTS.len());
            for _ in 0..times {
                let values = SELECTS[at].1.iter().map(|&of| value(rng, of)).collect();
                pair.check(at, &values, said);
            }
        }
        match rng.below(8) {
            0 if !is_open => is_open = pair.change("BEGIN"),
            0 | 1 if is_open => {
                is_open = !pair.change(rng.pick(&["COMMIT", "ROLLBACK"]));
            }
            2 => {
                let id = 200 + rng.below(4000);
                let table = rng.pick(&["parts", "sales", "makers"]);
                let rows = rows_of(rng, table, id..id + 1);
                pair.change(&rows);
            }
            3 if !is_open => {
                pair.paged.execute("ANALYZE").unwrap();
            }
            _ => {
                pair.change(rng.pick(&CHANGES));
            }
        }
    }
    if is_open {
        pair.change("COMMIT");
    }
}

#[test]
fn a_statement_that_is_run_again_gives_what_it_does_when_nothing_is_kept() {
    for round in 0..rounds(4) {
        let seed = seed(61) + round as u64;
        let rng = &mut Rng::new(seed);
        let mut pair = Pair::new(rng, Database::in_memory().connect());
        any_changes(&mut pair, rng, 120, &format!("seed {seed}"));
    }
}

/// The plan is of the connection that runs the statement, and the rows are
/// changed by another one.
#[test]
fn what_another_connection_changed_is_seen_by_a_plan_that_is_kept() {
    let dir = TempDir::new();
    for db in [
        Database::in_memory(),
        Database::open(dir.db_file()).unwrap(),
    ] {
        let (reader, mut writer) = (db.connect(), db.connect());
        let create = "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)";
        writer.execute(create).unwrap();
        let rows: Vec<String> = (0..300).map(|id| format!("({id}, 0)")).collect();
        let rows = format!("INSERT INTO t VALUES {}", rows.join(", "));
        writer.execute(&rows).unwrap();
        let prepare = |sql: &str| reader.prepare(sql).unwrap();
        let one = prepare("SELECT n FROM t WHERE id = ?");
        let literal = prepare("SELECT n FROM t WHERE id = 7");
        let first = prepare("SELECT id FROM t WHERE id >= ? ORDER BY id LIMIT 1");
        let count = prepare("SELECT COUNT(*) FROM t WHERE id BETWEEN ? AND 9");
        let none: [i64; 0] = [];
        for n in 1..30i64 {
            let changes = [
                format!("UPDATE t SET n = {n} WHERE id = 7"),
                format!("DELETE FROM t WHERE id = {}", 100 + n),
            ];
            for change in &changes {
                writer.execute(change).unwrap();
            }
            let number = |rows: ResultSet| rows.rows[0][0].clone();
            let is = |expected: i64| Some(DataType::Integer(expected));
            assert_eq!(number(one.query_on(&reader, [7]).unwrap()), is(n));
            assert_eq!(number(literal.query_on(&reader, none).unwrap()), is(n));
            assert_eq!(number(first.query_on(&reader, [101]).unwrap()), is(101 + n));
            let counted = count.query_on(&reader, [n % 9]).unwrap();
            assert_eq!(number(counted), is(10 - n % 9));
        }
    }
}

#[test]
fn a_statement_runs_on_two_databases_that_are_not_alike() {
    let conn = |sql: &[&str]| {
        let mut conn = Database::in_memory().connect();
        for sql in sql {
            conn.execute(sql).unwrap();
        }
        conn
    };
    let one = conn(&[
        "CREATE TABLE u (id INTEGER)",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n TEXT)",
        "INSERT INTO t VALUES (1, 'one'), (2, 'two')",
    ]);
    let other = conn(&[
        "CREATE TABLE u (id INTEGER)",
        "CREATE TABLE t (n INTEGER, id INTEGER)",
        "CREATE INDEX t_id ON t (id)",
        "INSERT INTO t VALUES (10, 1), (20, 2), (30, 2)",
    ]);
    let select = one.prepare("SELECT n FROM t WHERE id = ?").unwrap();
    for round in 0..40 {
        // By turns, and then many times on the same.
        let times = if round < 20 { 1 } else { 9 };
        for _ in 0..times {
            let rows = select.query_on(&one, [2]).unwrap().rows;
            assert_eq!(rows, [[Some(DataType::Text("two".into()))]]);
        }
        for _ in 0..times {
            let rows = select.query_on(&other, [2]).unwrap().rows;
            let rows: Vec<_> = rows.into_iter().flatten().flatten().collect();
            assert_eq!(rows, [DataType::Integer(20), DataType::Integer(30)]);
        }
    }
}

#[test]
fn what_a_connection_may_do_holds_for_a_plan_that_is_kept() {
    let mut conn = Database::in_memory().connect();
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY)")
        .unwrap();
    conn.execute("INSERT INTO t VALUES (1), (2)").unwrap();
    let select = conn.prepare("SELECT id FROM t WHERE id = ?").unwrap();
    for _ in 0..10 {
        assert_eq!(select.query_on(&conn, [1]).unwrap().rows.len(), 1);
    }
    conn.set_limits(ExecutionLimits {
        allow_read: false,
        ..ExecutionLimits::default()
    });
    let refused = select.query_on(&conn, [1]).unwrap_err();
    let as_text = conn.query("SELECT id FROM t WHERE id = 1").unwrap_err();
    assert_eq!(refused.to_string(), as_text.to_string());
    conn.set_limits(ExecutionLimits::default());
    assert_eq!(select.query_on(&conn, [1]).unwrap().rows.len(), 1);
    // The wrong number of values is told each time.
    assert!(select.query_on(&conn, [1, 2]).is_err());
    conn.execute("DROP TABLE t").unwrap();
    assert!(select.query_on(&conn, [1]).is_err());
}

#[test]
fn a_join_by_a_plan_that_is_kept_can_be_stopped() {
    let mut conn = Database::in_memory().connect();
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)")
        .unwrap();
    let rows: Vec<String> = (0..3000).map(|id| format!("({id}, {})", id % 7)).collect();
    conn.execute(&format!("INSERT INTO t VALUES {}", rows.join(", ")))
        .unwrap();
    let select = "SELECT COUNT(*) FROM t a, t b, t c WHERE a.id > ? AND a.n + b.n + c.n = 4";
    let select = conn.prepare(select).unwrap();
    // The first ones are of no row, and are quick.
    for none in 5000..5004 {
        select.query_on(&conn, [none]).unwrap();
    }
    conn.set_limits(ExecutionLimits {
        timeout_ms: Some(40),
        ..ExecutionLimits::default()
    });
    let stopped = select.query_on(&conn, [0]).unwrap_err();
    assert!(stopped.to_string().contains("40"), "{stopped}");
    select.query_on(&conn, [5000]).unwrap();
}

#[test]
fn several_threads_run_the_same_statement_at_the_same_time() {
    let db = Database::in_memory();
    let mut conn = db.connect();
    for table in [
        "a (id INTEGER PRIMARY KEY, b INTEGER)",
        "b (id INTEGER PRIMARY KEY, n INTEGER)",
    ] {
        conn.execute(&format!("CREATE TABLE {table}")).unwrap();
    }
    let rows = |of: &dyn Fn(i64) -> i64| {
        let rows: Vec<String> = (0..500).map(|id| format!("({id}, {})", of(id))).collect();
        rows.join(", ")
    };
    let of_a = format!("INSERT INTO a VALUES {}", rows(&|id| (id * 7) % 500));
    let of_b = format!("INSERT INTO b VALUES {}", rows(&|id| id + 1));
    conn.execute(&of_a).unwrap();
    conn.execute(&of_b).unwrap();
    let select = "SELECT b.n FROM a JOIN b ON b.id = a.b WHERE a.id = ?";
    let select = conn.prepare(select).unwrap();
    thread::scope(|scope| {
        for part in 0..7i64 {
            let (select, db) = (&select, &db);
            scope.spawn(move || {
                let conn = db.connect();
                for id in (part..500).chain(0..part) {
                    let rows = select.query_on(&conn, [id]).unwrap().rows;
                    assert_eq!(rows, [[Some(DataType::Integer((id * 7) % 500 + 1))]]);
                }
            });
        }
    });
}
