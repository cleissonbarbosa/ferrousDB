//! A prepared `INSERT` in a transaction writes its cells at once where nothing
//! is in the way. Whatever runs between two of them, it does what the same row
//! written as text does: the same error, the same rows, the same indexes.

mod common;

use common::{quote, rounds, seed, Rng, TempDir};
use ferrous_db::{Connection, DataType, Database, FerrousDBError, Output, Param, Real, Statement};

const SCHEMA: [&str; 5] = [
    "CREATE TABLE makers (id INTEGER PRIMARY KEY, name TEXT UNIQUE)",
    "CREATE TABLE parts (id INTEGER PRIMARY KEY, maker INTEGER NOT NULL REFERENCES makers (id), \
     code TEXT UNIQUE, price REAL, note TEXT)",
    "CREATE INDEX parts_maker ON parts (maker)",
    "CREATE INDEX parts_price ON parts (price)",
    "CREATE TABLE loose (word TEXT, number INTEGER, raw BLOB, yes BOOLEAN)",
];

/// The statements that are prepared, with the table of each.
const INSERTS: [(&str, &str); 4] = [
    ("makers", "INSERT INTO makers VALUES (?, ?)"),
    ("parts", "INSERT INTO parts VALUES (?, ?, ?, ?, ?)"),
    (
        "parts",
        "INSERT INTO parts (id, maker, code, price, note) VALUES (?1, ?2, ?3, ?4, ?5)",
    ),
    ("loose", "INSERT INTO loose VALUES (?, ?, ?, ?)"),
];

type Values = Vec<Option<DataType>>;

/// Two databases that are to be the same: in one the rows are put with
/// statements that were prepared, and in the other as text.
struct Pair {
    prepared: Connection,
    text: Connection,
    statements: Vec<Statement>,
    fine: usize,
    refused: usize,
}

fn outcome(result: Result<Output, FerrousDBError>) -> String {
    match result {
        Ok(output) => format!("{output:?}"),
        Err(err) => format!("error: {err}"),
    }
}

fn real(number: f64) -> Option<DataType> {
    Real::new(number).map(DataType::Real)
}

fn written(value: &DataType) -> String {
    match value {
        DataType::Text(text) => quote(text),
        DataType::Integer(number) => number.to_string(),
        DataType::Real(number) => format!("{:?}", number.get()),
        DataType::Boolean(yes) => yes.to_string(),
        DataType::Blob(bytes) => {
            let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            format!("x'{digits}'")
        }
    }
}

impl Pair {
    fn new() -> Self {
        let open = || Database::in_memory().connect();
        let mut pair = Pair {
            prepared: open(),
            text: open(),
            statements: Vec::new(),
            fine: 0,
            refused: 0,
        };
        for sql in SCHEMA {
            pair.both(sql);
        }
        for (_, sql) in INSERTS {
            pair.statements.push(pair.prepared.prepare(sql).unwrap());
        }
        pair
    }

    /// Runs the same text in both.
    fn both(&mut self, sql: &str) -> String {
        let expected = outcome(self.text.execute(sql));
        assert_eq!(outcome(self.prepared.execute(sql)), expected, "{sql}");
        expected
    }

    fn put(&mut self, which: usize, values: Values) {
        let table = INSERTS[which].0;
        let row: Vec<String> = values
            .iter()
            .map(|value| value.as_ref().map_or("NULL".to_string(), written))
            .collect();
        let sql = format!("INSERT INTO {table} VALUES ({})", row.join(", "));
        let expected = outcome(self.text.execute(&sql));
        let values: Vec<Param> = values.into_iter().map(Param::from).collect();
        let found = outcome(self.statements[which].execute_on(&mut self.prepared, values));
        let short: String = sql.chars().take(200).collect();
        assert_eq!(found, expected, "{short}");
        match expected.starts_with("error") {
            true => self.refused += 1,
            false => self.fine += 1,
        }
    }

    fn check(&self) {
        let rows = |conn: &Connection, sql: &str| match conn.query(sql) {
            Ok(found) => format!("{:?}", found.rows),
            Err(err) => format!("error: {err}"),
        };
        for sql in [
            "SELECT * FROM makers ORDER BY id",
            "SELECT * FROM parts ORDER BY id",
            "SELECT * FROM loose",
            "SELECT maker, COUNT(*), SUM(price) FROM parts GROUP BY maker ORDER BY maker",
            "SELECT id FROM parts WHERE maker = 3 ORDER BY id",
            "SELECT id FROM parts WHERE price < 10 ORDER BY id",
        ] {
            let (found, expected) = (rows(&self.prepared, sql), rows(&self.text, sql));
            assert!(found == expected, "{sql}");
        }
        for conn in [&self.prepared, &self.text] {
            let found = conn.check_integrity().unwrap();
            assert!(found.problems.is_empty(), "{:?}", found.problems);
            conn.check_physical_integrity().unwrap();
        }
    }
}

/// The values of a row, nearly always ones that fit their columns.
fn row(rng: &mut Rng, which: usize, next: &mut i64) -> Values {
    let long = |rng: &mut Rng, most: usize| {
        let len = match rng.below(60) {
            0 => rng.below(most),
            1..=6 => rng.below(most / 10),
            _ => rng.below(12),
        };
        let text = format!("{}{}", rng.below(5_000), "é".repeat(len / 2));
        Some(DataType::Text(text))
    };
    let id = match rng.below(12) {
        // Mostly in order, and at times one that may be there.
        0 => rng.below(400) as i64,
        1 => rng.next() as i64,
        _ => {
            *next += 1;
            *next
        }
    };
    let maker = rng.below(90) as i64;
    let mut values = match INSERTS[which].0 {
        "makers" => vec![
            Some(DataType::Integer(if rng.one_in(3) { id } else { maker })),
            long(rng, 3_000),
        ],
        "parts" => vec![
            Some(DataType::Integer(id)),
            Some(DataType::Integer(maker)),
            long(rng, 3_000),
            real(rng.below(4_000) as f64 / 4.0 - 20.0),
            long(rng, 12_000),
        ],
        _ => vec![
            long(rng, 9_000),
            Some(DataType::Integer(rng.next() as i64)),
            Some(DataType::Blob(vec![7; rng.below(30)].into())),
            Some(DataType::Boolean(rng.one_in(2))),
        ],
    };
    if rng.one_in(25) {
        let at = rng.below(values.len());
        values[at] = match rng.below(4) {
            0 | 1 => None,
            2 => Some(DataType::Integer(maker)),
            _ => Some(DataType::Text("word".to_string())),
        };
    }
    values
}

/// What may run between two rows: what changes the rows that the next ones
/// depend on, or the schema, or takes back what was done.
fn between(rng: &mut Rng) -> String {
    let n = rng.below(90);
    let sql = match rng.below(26) {
        0..=3 => "BEGIN",
        4 => "COMMIT",
        5 => "ROLLBACK",
        6 | 7 => "SAVEPOINT a",
        8 => "ROLLBACK TO a",
        9 => "RELEASE a",
        10..=12 => return format!("DELETE FROM makers WHERE id = {n}"),
        13 => return format!("DELETE FROM parts WHERE maker = {n}"),
        14 => return format!("DELETE FROM parts WHERE maker > {n}"),
        15 => return format!("UPDATE makers SET id = id + 90 WHERE id = {n}"),
        16 => return format!("UPDATE parts SET maker = maker + 1 WHERE id < {n}"),
        17 => "CREATE INDEX parts_code ON parts (code)",
        18 => "DROP INDEX parts_code",
        19 => "DROP INDEX parts_price",
        20 => SCHEMA[3],
        21 => {
            "CREATE TRIGGER told AFTER INSERT ON parts BEGIN \
             INSERT INTO loose VALUES (NEW.code, NEW.id, NULL, NULL); END"
        }
        22 => "DROP TRIGGER told",
        23 => rng.pick(&[
            "ALTER TABLE loose ADD COLUMN more INTEGER",
            "ALTER TABLE loose DROP COLUMN more",
            "ALTER TABLE loose RENAME TO lost",
            "ALTER TABLE lost RENAME TO loose",
            "CREATE UNIQUE INDEX loose_number ON loose (number)",
            "DROP TABLE loose",
        ]),
        24 => SCHEMA[4],
        _ => return format!("INSERT INTO makers VALUES ({n}, 'm{n}')"),
    };
    sql.to_string()
}

#[test]
fn a_prepared_insert_is_the_insert_of_its_text() {
    let seed = seed(0xb0d1);
    let mut rng = Rng::new(seed);
    println!("seed {seed}");
    let (mut fine, mut refused) = (0, 0);
    for _ in 0..rounds(4) {
        let mut pair = Pair::new();
        let mut next = 0;
        let mut which = 0;
        for step in 0..2_500 {
            // Loads are long runs of the same statement.
            if rng.one_in(30) {
                which = rng.below(INSERTS.len());
            }
            if rng.one_in(15) {
                pair.both(&between(&mut rng));
            } else {
                pair.put(which, row(&mut rng, which, &mut next));
            }
            if step % 250 == 0 {
                pair.check();
            }
        }
        pair.check();
        if pair.text.in_transaction() {
            pair.both("COMMIT");
        }
        pair.check();
        fine += pair.fine;
        refused += pair.refused;
    }
    assert!(fine > 3_000 && refused > 300, "{fine} {refused}");
}

/// A parent that was found many times is looked for again once it may have
/// gone, whatever took it.
#[test]
fn a_parent_that_goes_is_no_longer_one() {
    let part = |id: i64| -> Values {
        vec![
            Some(DataType::Integer(id)),
            Some(DataType::Integer(5)),
            Some(DataType::Text(format!("c{id}"))),
            real(1.5),
            Some(DataType::Text("note".to_string())),
        ]
    };
    let rest = "DELETE FROM parts";
    let cases: [(&str, &[&str]); 5] = [
        ("", &[rest, "DELETE FROM makers WHERE id = 5"]),
        ("", &[rest, "UPDATE makers SET id = 50 WHERE id = 5"]),
        ("", &[rest, "DELETE FROM makers"]),
        ("SAVEPOINT a", &["ROLLBACK TO a"]),
        (
            "SAVEPOINT a",
            &["RELEASE a", rest, "DELETE FROM makers WHERE id = 5"],
        ),
    ];
    for (before, takes) in cases {
        let mut pair = Pair::new();
        pair.both("BEGIN");
        pair.both("INSERT INTO makers VALUES (6, 'other')");
        if !before.is_empty() {
            pair.both(before);
        }
        pair.both("INSERT INTO makers VALUES (5, 'five')");
        for id in 0..100 {
            pair.put(1, part(id));
        }
        assert_eq!((pair.fine, pair.refused), (100, 0));
        for sql in takes {
            let said = pair.both(sql);
            assert!(!said.starts_with("error"), "{said}");
        }
        pair.put(1, part(200));
        assert_eq!((pair.fine, pair.refused), (100, 1), "{takes:?}");
        // It is a parent again when there is one.
        pair.both("INSERT INTO makers VALUES (5, 'again')");
        pair.put(1, part(200));
        assert_eq!((pair.fine, pair.refused), (101, 1), "{takes:?}");
        pair.both("COMMIT");
        pair.check();
    }
}

/// The rows go in the indexes that there are, also when those changed and the
/// change was taken back between two rows.
#[test]
fn an_index_that_comes_back_has_the_rows_that_came_after() {
    let maker = |id: i64| -> Values {
        let name = DataType::Text(format!("name {id}"));
        vec![Some(DataType::Integer(id)), Some(name)]
    };
    let make = "CREATE INDEX names ON makers (name)";
    let drop = "DROP INDEX names";
    for (before, change) in [(Some(make), drop), (None, make)] {
        for undone in [true, false] {
            let mut pair = Pair::new();
            pair.both("BEGIN");
            before.map(|sql| pair.both(sql));
            let mut ids = 0..;
            let mut put = |pair: &mut Pair| {
                for id in ids.by_ref().take(50) {
                    pair.put(0, maker(id));
                }
            };
            put(&mut pair);
            pair.both("SAVEPOINT a");
            put(&mut pair);
            pair.both(change);
            put(&mut pair);
            pair.both(if undone { "ROLLBACK TO a" } else { "RELEASE a" });
            put(&mut pair);
            assert_eq!((pair.fine, pair.refused), (200, 0));
            pair.check();
            pair.both("COMMIT");
            pair.check();
        }
    }
}

/// The rows of a load are there once it is committed, and only then, with
/// trees that split many times over.
#[test]
fn a_load_is_there_once_it_is_committed() {
    let dir = TempDir::new();
    let path = dir.db_file();
    let open = || Database::open(&path).unwrap().connect();
    open().execute(SCHEMA[0]).unwrap();
    let mut there = 0;
    for (rows, commit) in [(3_000, true), (3_000, false), (40, true), (6_000, true)] {
        let mut conn = open();
        let put = conn.prepare(INSERTS[0].1).unwrap();
        conn.execute("BEGIN").unwrap();
        for id in there..there + rows {
            // In no order, and of many lengths.
            let name = format!(
                "{:06}{}",
                id * 7_919 % 100_003,
                "x".repeat(id as usize % 70)
            );
            let values = vec![Param::from(id), Param::from(name)];
            put.execute_on(&mut conn, values).unwrap();
        }
        if commit {
            conn.execute("COMMIT").unwrap();
            there += rows;
        }
        drop(conn);

        let conn = open();
        let found = conn
            .query("SELECT COUNT(*), MAX(id) FROM makers")
            .unwrap()
            .rows;
        let expected = [there, there - 1].map(|n| Some(DataType::Integer(n)));
        assert_eq!(found, [expected.to_vec()]);
        assert!(conn.check_integrity().unwrap().problems.is_empty());
        conn.check_physical_integrity().unwrap();
    }
}
