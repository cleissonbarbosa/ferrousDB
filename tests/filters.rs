//! A `WHERE` is tested no later than it can be, and an index answers what a
//! column is equal to. The rows are the same either way, and so is what fails.

mod common;

use common::{rounds, run_all, seed, Rng};
use ferrous_db::{params, DataType, FerrousDB};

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

/// What a query gives, or what it fails with.
fn answer(db: &FerrousDB, sql: &str) -> Result<Vec<Vec<Option<DataType>>>, String> {
    match db.query(sql) {
        Ok(result) => Ok(result.rows),
        Err(err) => Err(err.to_string()),
    }
}

fn assert_sound(db: &FerrousDB, what: &str) {
    let problems = db.check_integrity().problems;
    assert!(problems.is_empty(), "{what}: {problems:?}");
}

/// People, of whom Cy has no city and Di one that is not there, and pets, of
/// which one is of nobody.
fn town() -> FerrousDB {
    db(&[
        "CREATE TABLE cities (id INT PRIMARY KEY, name TEXT, big BOOLEAN)",
        "CREATE TABLE people (id INT PRIMARY KEY, name TEXT, city INT, age INT)",
        "CREATE TABLE pets (id INT PRIMARY KEY, owner INT, kind TEXT)",
        "CREATE VIEW adults AS SELECT id, name, city FROM people WHERE age >= 18",
        "INSERT INTO cities VALUES (1, 'Rio', true), (2, 'Porto', false), (3, 'Faro', NULL)",
        "INSERT INTO people VALUES (1, 'Ann', 1, 30), (2, 'Bob', 2, 17), (3, 'Cy', NULL, 40), \
         (4, 'Di', 9, NULL), (5, 'Ed', 1, 17)",
        "INSERT INTO pets VALUES (1, 1, 'cat'), (2, 1, 'dog'), (3, 2, 'cat'), (4, 5, 'fish'), \
         (5, NULL, 'cat')",
    ])
}

const TOWN_INDEXES: [&str; 6] = [
    "CREATE INDEX ON people (city)",
    "CREATE INDEX ON people (age)",
    "CREATE INDEX ON people (name)",
    "CREATE INDEX ON cities (id)",
    "CREATE INDEX ON pets (owner)",
    "CREATE INDEX p_kind ON pets USING HASH (kind)",
];

#[test]
fn a_where_selects_the_same_rows_of_a_join() {
    let people = "FROM people p JOIN cities c ON c.id = p.city";
    let all = "FROM people p LEFT JOIN cities c ON c.id = p.city";
    let cases: [(String, &[&str]); 16] = [
        // A part for each table.
        (
            format!("SELECT p.name, c.name {people} WHERE p.age = 17 AND c.big"),
            &["Ed|Rio"],
        ),
        (
            format!("SELECT p.name, c.name {people} WHERE c.big AND p.age = 17"),
            &["Ed|Rio"],
        ),
        // What is on the left of a LEFT JOIN is tested before it.
        (
            format!("SELECT p.name, c.name {all} WHERE p.age > 20"),
            &["Ann|Rio", "Cy|NULL"],
        ),
        // What is on its right is tested on the rows that go with none too.
        (
            format!("SELECT p.name, c.name {all} WHERE c.name = 'Rio'"),
            &["Ann|Rio", "Ed|Rio"],
        ),
        (
            format!("SELECT p.name {all} WHERE c.id IS NULL"),
            &["Cy", "Di"],
        ),
        (
            format!("SELECT p.name {all} WHERE c.big IS NULL OR p.age = 30"),
            &["Ann", "Cy", "Di"],
        ),
        (
            format!("SELECT p.name {all} WHERE c.id IS NULL AND p.age IS NULL"),
            &["Di"],
        ),
        // A part of two tables waits for the second.
        (
            format!("SELECT p.name, c.name {people} WHERE p.age = 30 OR c.name = 'Porto'"),
            &["Ann|Rio", "Bob|Porto"],
        ),
        (
            "SELECT p.name, c.name FROM people p CROSS JOIN cities c \
             WHERE c.id = p.city AND p.id < 3"
                .to_string(),
            &["Ann|Rio", "Bob|Porto"],
        ),
        (
            "SELECT a.name, b.name FROM people a JOIN people b ON b.city = a.city \
             WHERE a.id < b.id AND a.age = 30"
                .to_string(),
            &["Ann|Ed"],
        ),
        // Three tables.
        (
            format!(
                "SELECT p.name, c.name, t.kind {people} JOIN pets t ON t.owner = p.id \
                 WHERE t.kind = 'cat' AND c.big AND p.age > 18"
            ),
            &["Ann|Rio|cat"],
        ),
        (
            "SELECT p.name, t.kind, c.name FROM people p LEFT JOIN pets t ON t.owner = p.id \
             JOIN cities c ON c.id = p.city WHERE t.kind IS NULL OR t.kind = 'fish'"
                .to_string(),
            &["Ed|fish|Rio"],
        ),
        // Parts that name no table.
        (
            "SELECT COUNT(*) FROM people p CROSS JOIN cities c WHERE 1 = 2".to_string(),
            &["0"],
        ),
        (
            "SELECT COUNT(*) FROM people p CROSS JOIN cities c WHERE 1 = 1 AND p.id = 1"
                .to_string(),
            &["3"],
        ),
        // A view, and what comes after the rows are found.
        (
            "SELECT a.name, c.name FROM adults a JOIN cities c ON c.id = a.city \
             WHERE a.name = 'Ann'"
                .to_string(),
            &["Ann|Rio"],
        ),
        (
            format!(
                "SELECT c.name, COUNT(*) {people} WHERE p.age IS NOT NULL \
                 GROUP BY c.name ORDER BY 2 DESC, 1 LIMIT 5"
            ),
            &["Rio|2", "Porto|1"],
        ),
    ];
    let plain = town();
    let mut indexed = town();
    run_all(&mut indexed, &TOWN_INDEXES);
    for (sql, expected) in &cases {
        for db in [&plain, &indexed] {
            assert_eq!(rows(db, sql), *expected, "{sql}");
        }
    }
}

/// Rows of `a`, of which some have nothing to divide by, and of `b`, which
/// point to them.
fn ratios() -> FerrousDB {
    db(&[
        "CREATE TABLE a (id INT, n INT)",
        "CREATE TABLE b (id INT, a INT, ok BOOLEAN)",
        "CREATE TABLE c (x INT)",
        "INSERT INTO a VALUES (1, 5), (2, 0), (3, 0), (NULL, 0)",
        "INSERT INTO b VALUES (10, 1, true), (11, 2, false), (12, 1, NULL)",
        "INSERT INTO c VALUES (2), (5)",
    ])
}

const RATIO_INDEXES: [&str; 3] = [
    "CREATE INDEX ON a (id)",
    "CREATE INDEX ON a (n)",
    "CREATE INDEX ON b (a)",
];

#[test]
fn what_may_fail_is_tested_on_the_rows_it_is_written_for() {
    const ZERO: &str = "Evaluation error: 10 / 0 divides by zero";
    let both = "FROM a JOIN b ON b.a = a.id";
    let cases: [(String, Result<&[&str], &str>); 16] = [
        // The division is of no row that the part before it is false for,
        // although it names the first table alone.
        (
            format!("SELECT b.id {both} WHERE b.ok AND 10 / a.n > 1"),
            Ok(&["10"]),
        ),
        (
            format!("SELECT b.id {both} WHERE 10 / a.n > 1 AND b.ok"),
            Err(ZERO),
        ),
        (
            format!("SELECT b.id {both} WHERE a.n <> 0 AND 10 / a.n > 1"),
            Ok(&["10", "12"]),
        ),
        (
            format!("SELECT b.id {both} WHERE 10 / a.n > 1 AND a.n <> 0"),
            Err(ZERO),
        ),
        // A part that is unknown leaves the row to the division, also when
        // it is tested before the tables are joined.
        (
            "SELECT b.id FROM a CROSS JOIN b WHERE a.id = 1 AND 10 / a.n > 1".to_string(),
            Err(ZERO),
        ),
        (
            "SELECT b.id FROM a CROSS JOIN b \
             WHERE a.id IS NOT NULL AND a.id = 1 AND 10 / a.n > 1"
                .to_string(),
            Ok(&["10", "11", "12"]),
        ),
        // Nor of a row that goes with none of the other table.
        (
            "SELECT b.id FROM a JOIN b ON b.a = a.id AND b.ok WHERE 10 / a.n > 1".to_string(),
            Ok(&["10"]),
        ),
        // An ON is tested before the WHERE, whatever that leaves out.
        (
            "SELECT b.id FROM a JOIN b ON 10 / a.n = b.a WHERE a.n <> 0".to_string(),
            Err(ZERO),
        ),
        (
            format!("SELECT b.id {both} JOIN c ON 10 / a.n = c.x WHERE a.n <> 0"),
            Err(ZERO),
        ),
        (
            "SELECT b.id FROM a JOIN b ON 10 / a.n = b.a WHERE a.id = 1".to_string(),
            Err(ZERO),
        ),
        (
            format!("SELECT b.id, c.x {both} JOIN c ON c.x = a.n WHERE a.n <> 0 AND 10 / a.n = 2"),
            Ok(&["10|5", "12|5"]),
        ),
        // One table: the row without an id is unknown, and AND goes past it.
        (
            "SELECT n FROM a WHERE id = 1 AND 10 / n > 1".to_string(),
            Err(ZERO),
        ),
        (
            "SELECT n FROM a WHERE id IS NOT NULL AND id = 1 AND 10 / n > 1".to_string(),
            Ok(&["5"]),
        ),
        (
            "SELECT n FROM a WHERE id = 1 AND n > 1".to_string(),
            Ok(&["5"]),
        ),
        (
            "SELECT id FROM a WHERE n = 0 AND 10 / n > 1".to_string(),
            Err(ZERO),
        ),
        (
            "SELECT id FROM a WHERE n = 5 AND 10 / n > 1".to_string(),
            Ok(&["1"]),
        ),
    ];
    let plain = ratios();
    let mut indexed = ratios();
    run_all(&mut indexed, &RATIO_INDEXES);
    for (sql, expected) in &cases {
        for db in [&plain, &indexed] {
            match (expected, db.query(sql)) {
                (Ok(expected), Ok(_)) => assert_eq!(rows(db, sql), *expected, "{sql}"),
                (Err(expected), Err(err)) => assert_eq!(err.to_string(), *expected, "{sql}"),
                (expected, found) => panic!("{sql}: {found:?} and not {expected:?}"),
            }
        }
    }

    for mut db in [plain, indexed] {
        // What is unknown does not decide an AND, so the division is reached.
        run_all(&mut db, &["INSERT INTO b VALUES (13, 3, NULL)"]);
        let sql = format!("SELECT b.id {both} WHERE b.ok AND 10 / a.n > 1");
        assert_eq!(db.query(&sql).unwrap_err().to_string(), ZERO);

        // A change that fails changes nothing.
        let before = db.clone();
        for sql in [
            "DELETE FROM a WHERE id = 1 AND 10 / n > 1",
            "UPDATE a SET n = 1 WHERE id = 2 AND 10 / n > 1",
        ] {
            assert_eq!(db.execute(sql).unwrap_err().to_string(), ZERO, "{sql}");
            assert!(db == before, "{sql}");
        }
        run_all(&mut db, &["DELETE FROM a WHERE id = 1 AND n > 1"]);
        assert_eq!(rows(&db, "SELECT id FROM a"), ["2", "3", "NULL"]);
    }
}

/// Indexes of every kind: only those of one column and of all the rows can
/// answer.
const STOCK_INDEXES: [&str; 8] = [
    "CREATE INDEX ON stock (n)",
    "CREATE INDEX by_name ON stock USING HASH (name)",
    "CREATE INDEX ON stock (price)",
    "CREATE INDEX ON stock (ok)",
    "CREATE INDEX ON stock (raw)",
    "CREATE INDEX some ON stock (id) WHERE n IS NOT NULL",
    "CREATE INDEX low ON stock (lower(name))",
    "CREATE INDEX ON stock (n, name)",
];

const STOCK_QUERIES: [&str; 80] = [
    "SELECT id FROM stock WHERE n = 0",
    "SELECT id FROM stock WHERE n = 1",
    "SELECT id FROM stock WHERE 2 = n",
    "SELECT id FROM stock WHERE n = 7",
    "SELECT id FROM stock WHERE n = '2'",
    "SELECT id FROM stock WHERE n = 2.0",
    "SELECT id FROM stock WHERE n = 2.5",
    "SELECT id FROM stock WHERE n = NULL",
    "SELECT id FROM stock WHERE n IN (1, 3)",
    "SELECT id FROM stock WHERE n IN (3, 1, 3, NULL)",
    "SELECT id FROM stock WHERE n NOT IN (1, 3)",
    "SELECT id FROM stock WHERE n IN (1, 2.0)",
    "SELECT id FROM stock WHERE n = 1 OR name = 'a'",
    "SELECT id FROM stock WHERE n = 1 AND name = 'a'",
    "SELECT id FROM stock WHERE name = 'a' AND n IN (0, 1) AND price > 1",
    "SELECT id FROM stock WHERE name = 'a'",
    "SELECT id FROM stock WHERE 'B' = name",
    "SELECT id FROM stock WHERE name IN ('a', 'B', NULL)",
    "SELECT id FROM stock WHERE lower(name) = 'b'",
    "SELECT id FROM stock WHERE price = 2",
    "SELECT id FROM stock WHERE price = 2.5",
    "SELECT id FROM stock WHERE price IN (2.5, 10.0)",
    "SELECT id FROM stock WHERE ok",
    "SELECT id FROM stock WHERE ok = true",
    "SELECT id FROM stock WHERE ok = 'false'",
    "SELECT id FROM stock WHERE raw = x'00'",
    "SELECT id FROM stock WHERE id = 3",
    "SELECT id FROM stock WHERE id IN (2, 4, 6) AND n IS NULL",
    "SELECT rowid, n FROM stock WHERE n = 2",
    "SELECT id FROM stock WHERE n = 1 ORDER BY id DESC LIMIT 2 OFFSET 1",
    "SELECT DISTINCT name FROM stock WHERE n = 1",
    "SELECT COUNT(*), SUM(price), MIN(name) FROM stock WHERE n IN (0, 1)",
    "SELECT id FROM stock WHERE n = 1 AND 10 / n > 1",
    "SELECT id FROM stock WHERE n = 0 AND 10 / n > 1",
    // Ranges.
    "SELECT id FROM stock WHERE n > 1",
    "SELECT id FROM stock WHERE n >= 1 AND n < 3",
    "SELECT id FROM stock WHERE n BETWEEN 1 AND 2",
    "SELECT id FROM stock WHERE n BETWEEN 2 AND 1",
    "SELECT id FROM stock WHERE 1 < n AND n <= 3",
    "SELECT id FROM stock WHERE n > 1 AND n > 2",
    "SELECT id FROM stock WHERE n > 1.5",
    "SELECT id FROM stock WHERE n < '2'",
    "SELECT id FROM stock WHERE n > NULL",
    "SELECT id FROM stock WHERE n NOT BETWEEN 1 AND 2",
    "SELECT id FROM stock WHERE price > 2",
    "SELECT id FROM stock WHERE price BETWEEN 2 AND 10",
    "SELECT id FROM stock WHERE price <= 2.5 AND n > 0",
    "SELECT id FROM stock WHERE name > 'a'",
    "SELECT id FROM stock WHERE ok > false",
    "SELECT id FROM stock WHERE raw >= x'01'",
    "SELECT id FROM stock WHERE id > 30",
    "SELECT id FROM stock WHERE id BETWEEN 5 AND 9 AND n IS NOT NULL",
    "SELECT id FROM stock WHERE n > 1 AND 10 / n > 1",
    "SELECT id FROM stock WHERE n < 1 AND 10 / n > 1",
    // The first rows in the order of an index.
    "SELECT id, n FROM stock ORDER BY n LIMIT 5",
    "SELECT id, n FROM stock ORDER BY n DESC LIMIT 5 OFFSET 2",
    "SELECT id, n FROM stock ORDER BY n NULLS LAST LIMIT 4",
    "SELECT id, n FROM stock ORDER BY n DESC NULLS FIRST LIMIT 4",
    "SELECT id, price FROM stock ORDER BY price DESC, id DESC LIMIT 3",
    "SELECT id FROM stock WHERE n > 0 ORDER BY n LIMIT 3",
    "SELECT id FROM stock WHERE n > 0 ORDER BY n DESC LIMIT 3 OFFSET 1",
    "SELECT id FROM stock WHERE price > 2 ORDER BY n DESC LIMIT 3",
    "SELECT id FROM stock WHERE n = 1 ORDER BY price LIMIT 2",
    "SELECT id FROM stock ORDER BY id DESC LIMIT 3",
    "SELECT id FROM stock ORDER BY n, 10 / n LIMIT 2",
    "SELECT name FROM stock ORDER BY name LIMIT 3",
    "SELECT id FROM stock ORDER BY n LIMIT 0",
    "SELECT DISTINCT n FROM stock ORDER BY n LIMIT 2",
    "SELECT n, COUNT(*) FROM stock GROUP BY n ORDER BY n LIMIT 2",
    "SELECT id, 10 / n FROM stock ORDER BY n DESC LIMIT 2",
    "SELECT id FROM stock WHERE n IS 1",
    "SELECT id FROM stock WHERE n IS NOT 1 AND name IS 'a'",
    "SELECT id FROM stock WHERE name GLOB 'a*' OR name GLOB '[B]'",
    "SELECT id FROM stock WHERE name = 'b' COLLATE NOCASE",
    "SELECT id FROM stock WHERE name COLLATE NOCASE IN ('A', 'b')",
    "SELECT id FROM stock WHERE n & 1 = 1 AND n = 3",
    "SELECT id FROM stock WHERE +n = 2",
    "SELECT id FROM stock WHERE iif(ok, n, 0) = 1",
    "SELECT name FROM stock WHERE n = 1 ORDER BY name COLLATE NOCASE, id",
    "SELECT group_concat(name), total(price) FROM stock WHERE n IN (0, 1)",
];

/// Random rows of every type, some without a value. With `keyed`, `id` is a
/// PRIMARY KEY, which has an index.
fn stock(rng: &mut Rng, keyed: bool) -> FerrousDB {
    let key = if keyed { " PRIMARY KEY" } else { "" };
    let create = format!(
        "CREATE TABLE stock (id INT{key}, n INT, name TEXT, price REAL, ok BOOLEAN, raw BLOB)"
    );
    let mut db = db(&[&create]);
    for id in 0..rng.below(40) as i64 {
        add_stock(&mut db, id, rng);
    }
    db
}

fn add_stock(db: &mut FerrousDB, id: i64, rng: &mut Rng) {
    let n = (!rng.one_in(5)).then(|| rng.below(4) as i64);
    let name = (!rng.one_in(5)).then(|| rng.pick(&["", "a", "b", "B"]));
    let price = (!rng.one_in(5)).then(|| rng.pick(&[2.0, 2.5, 10.0]));
    let ok = (!rng.one_in(4)).then(|| rng.one_in(2));
    let raw = (!rng.one_in(3)).then(|| vec![rng.below(2) as u8]);
    db.execute_with(
        "INSERT INTO stock VALUES (?, ?, ?, ?, ?, ?)",
        params![id, n, name, price, ok, raw],
    )
    .unwrap();
}

#[test]
fn an_index_changes_nothing_but_the_time_a_where_takes() {
    let changes = [
        "UPDATE stock SET n = 9 WHERE n = 1 AND name = 'a'",
        "UPDATE stock SET name = 'a', n = n + 1 WHERE n IN (2, 3) AND ok",
        "DELETE FROM stock WHERE name = 'b'",
        "DELETE FROM stock WHERE n = 0 AND price = 2.5",
        "UPDATE stock SET price = 10 WHERE price = 2.0",
        "UPDATE stock SET n = NULL WHERE n = 9",
        "BEGIN",
        "DELETE FROM stock WHERE n = 2",
        "UPDATE stock SET n = 2 WHERE name = 'a'",
        "ROLLBACK",
    ];
    let mut rng = Rng::new(seed(0xf117));
    for _ in 0..rounds(40) {
        // The same rows, and no index at all in the one.
        let rows = rng.next();
        let mut plain = stock(&mut Rng::new(rows), false);
        let mut indexed = stock(&mut Rng::new(rows), true);
        // Some are made before the rows change, and the rest afterwards.
        let early = rng.below(STOCK_INDEXES.len() + 1);
        run_all(&mut indexed, &STOCK_INDEXES[..early]);
        for _ in 0..rng.below(5) {
            let change = rng.pick(&changes);
            for db in [&mut plain, &mut indexed] {
                // A ROLLBACK may have no BEGIN before it.
                let _ = db.execute(change);
            }
        }
        for db in [&mut plain, &mut indexed] {
            let _ = db.execute("ROLLBACK");
            add_stock(db, 100, &mut Rng::new(early as u64));
        }
        run_all(&mut indexed, &STOCK_INDEXES[early..]);
        assert_sound(&indexed, "the indexes");

        for sql in STOCK_QUERIES {
            assert_eq!(answer(&indexed, sql), answer(&plain, sql), "{sql}");
        }
        let with = indexed.query_with("SELECT id FROM stock WHERE n = ?", params![2]);
        let without = plain.query_with("SELECT id FROM stock WHERE n = ?", params![2]);
        assert_eq!(with.unwrap().rows, without.unwrap().rows);
        let whole = "SELECT * FROM stock";
        assert_eq!(answer(&indexed, whole), answer(&plain, whole));
    }
}

#[test]
fn an_index_finds_the_rows_that_are_asked_for() {
    let mut db = db(&[
        "CREATE TABLE stock (id INT PRIMARY KEY, n INT, name TEXT, price REAL)",
        "INSERT INTO stock VALUES (1, 1, 'pen', 2.5), (2, 2, 'ink', 2), (3, NULL, 'pen', 3), \
         (4, 1, 'cup', 4), (5, 3, 'Pen', 2.5), (6, 2, NULL, NULL)",
        "CREATE INDEX ON stock (n)",
        "CREATE INDEX ON stock (name)",
        "CREATE INDEX ON stock (price)",
        "CREATE VIEW ones AS SELECT id, name FROM stock WHERE n = 1",
    ]);
    let ids = |db: &FerrousDB, condition: &str| {
        rows(db, &format!("SELECT id FROM stock WHERE {condition}"))
    };
    assert_eq!(ids(&db, "n = 1"), ["1", "4"]);
    assert_eq!(ids(&db, "n IN (3, 2)"), ["2", "5", "6"]);
    assert_eq!(ids(&db, "name = 'pen' AND n = 1"), ["1"]);
    assert_eq!(ids(&db, "name = 'pen' AND price > 2.6"), ["3"]);
    assert_eq!(ids(&db, "price = 2"), ["2"], "a whole number among reals");
    assert_eq!(
        ids(&db, "n = 2.0"),
        ["2", "6"],
        "a real among whole numbers"
    );
    assert!(ids(&db, "n = NULL").is_empty());
    assert!(ids(&db, "name = 'PEN'").is_empty());
    assert_eq!(rows(&db, "SELECT * FROM ones"), ["1|pen", "4|cup"]);

    // The index follows the rows.
    run_all(
        &mut db,
        &[
            "UPDATE stock SET n = 1 WHERE name = 'ink'",
            "DELETE FROM stock WHERE n = 1 AND name = 'pen'",
            "INSERT INTO stock VALUES (7, 1, 'pen', 9)",
        ],
    );
    assert_eq!(ids(&db, "n = 1"), ["2", "4", "7"]);
    assert_eq!(ids(&db, "name = 'pen'"), ["3", "7"]);
    assert_eq!(rows(&db, "SELECT * FROM ones"), ["2|ink", "4|cup", "7|pen"]);
    run_all(&mut db, &["BEGIN", "UPDATE stock SET n = 5 WHERE n = 1"]);
    assert_eq!(ids(&db, "n = 5"), ["2", "4", "7"]);
    run_all(&mut db, &["ROLLBACK"]);
    assert!(ids(&db, "n = 5").is_empty());
    assert_eq!(ids(&db, "n = 1"), ["2", "4", "7"]);
}

/// A condition, and whether it never fails.
type Part = (&'static str, bool);

const PARTS: [Part; 51] = [
    ("t.k = 1", true),
    ("u.k = 2", true),
    ("v.k = 0", true),
    ("t.id = 3", true),
    ("t.k IN (0, 2)", true),
    ("u.s = 'a'", true),
    ("v.s IS NULL", true),
    ("u.id IS NULL", true),
    ("u.k IS NOT NULL", true),
    ("t.s LIKE 'a%'", true),
    ("t.k = u.k", true),
    ("u.k < v.k", true),
    ("(t.k = 1 OR u.k = 2)", true),
    ("NOT v.s = 'b'", true),
    ("t.k BETWEEN 1 AND 2", true),
    ("t.k > 0", true),
    ("t.k <= 1", true),
    ("u.k >= 1", true),
    ("t.id BETWEEN 2 AND 5", true),
    ("1 < t.n", true),
    ("v.k < 2", true),
    ("u.s > 'a'", true),
    ("t.n >= 1 AND t.n < 3", true),
    ("1 = 1", true),
    ("1 = 2", true),
    ("t.n <> 0", true),
    ("u.n <> 0", true),
    ("LENGTH(u.s) = 1", true),
    ("COALESCE(v.k, 0) = 0", true),
    ("10 / t.n > 1", false),
    ("10 % u.n = 0", false),
    ("t.k + v.k = 2", false),
    ("CAST(u.s AS INTEGER) = 1", false),
    ("(v.n = 0 OR 10 / v.n > 2)", false),
    ("t.s GLOB 'a*'", true),
    ("u.s NOT GLOB '[ab]'", true),
    ("t.k IS u.k", true),
    ("v.s IS NOT 'a'", true),
    ("t.k & 1 = 1", true),
    ("(u.n | t.k) >> 1 = 1", true),
    ("~t.n < -2", true),
    ("t.s COLLATE NOCASE = 'A'", true),
    ("u.s COLLATE NOCASE IN ('A', 'B')", true),
    ("IIF(t.k > 0, t.n, 0) = 1", true),
    ("INSTR(u.s, 'a') = 1 AND MAX(t.k, u.k) = 2", true),
    ("TYPEOF(v.s) = 'null'", true),
    ("CHAR(t.n - 1) = 'a'", false),
    ("UNICODE(u.s) > 0", false),
    ("DATE(t.s) IS NULL", false),
    ("MOD(10, v.n) = 0", false),
    ("u.s -> '$' = '1'", false),
];

const ON_U: [Part; 8] = [
    ("u.k = t.k", true),
    ("u.k IS t.k", true),
    ("u.s GLOB t.s", true),
    ("u.k = t.k AND u.s = t.s", true),
    ("t.k < u.k", true),
    ("u.s = t.s OR u.k = t.k", true),
    ("10 / u.n = t.k", false),
    ("u.k = t.k AND 10 / t.n > 0", false),
];

const ON_V: [Part; 8] = [
    ("v.k = u.k", true),
    // Of the two before it alone.
    ("v.k = u.k AND t.k = u.k", true),
    ("t.id = u.k AND v.s = u.s", true),
    ("v.s COLLATE NOCASE = u.s", true),
    ("v.k = t.k AND v.s = u.s", true),
    ("v.id = t.id", true),
    ("v.k > t.k", true),
    ("10 / t.n = v.k", false),
];

const KINDS: [&str; 5] = ["JOIN", "LEFT JOIN", "CROSS JOIN", ",", ","];

/// A table of the given name with a few random rows: a key, a text and a
/// number that is often 0. With `keyed`, `id` is a PRIMARY KEY, which has an
/// index.
fn fill(db: &mut FerrousDB, table: &str, rng: &mut Rng, keyed: bool) {
    let key = if keyed { " PRIMARY KEY" } else { "" };
    let create = format!("CREATE TABLE {table} (id INT{key}, k INT, s TEXT, n INT)");
    run_all(db, &[&create]);
    let insert = format!("INSERT INTO {table} VALUES (?, ?, ?, ?)");
    for id in 0..rng.below(8) as i64 {
        let k = (!rng.one_in(5)).then(|| rng.below(3) as i64);
        let s = (!rng.one_in(5)).then(|| rng.pick(&["", "a", "b", "1"]));
        let n = (!rng.one_in(6)).then(|| rng.below(4) as i64);
        db.execute_with(&insert, params![id, k, s, n]).unwrap();
    }
}

/// A `JOIN` of `table` with what is before it, and whether its `ON` never
/// fails.
fn join(table: &str, ons: &[Part], rng: &mut Rng) -> (String, bool) {
    match rng.pick(&KINDS) {
        "CROSS JOIN" => (format!(" CROSS JOIN {table}"), true),
        "," => (format!(", {table}"), true),
        kind => {
            let (on, sure) = rng.pick(ons);
            (format!(" {kind} {table} ON {on}"), sure)
        }
    }
}

/// Some of the parts that name only the tables that are read, with AND
/// between them, and whether none may fail.
fn condition(tables: &[&str], rng: &mut Rng) -> (String, bool) {
    let known = |part: &Part| {
        let names = |table: &str| part.0.contains(&format!("{table}."));
        (["t", "u", "v"].iter()).all(|table| !names(table) || tables.contains(table))
    };
    let parts: Vec<Part> = PARTS.iter().copied().filter(known).collect();
    let mut chosen = Vec::new();
    let mut sure = true;
    for _ in 0..1 + rng.below(4) {
        // Most are of those that never fail, which are tested early.
        let (part, is_sure) = rng.pick(&parts);
        if is_sure || rng.one_in(3) {
            chosen.push(part);
            sure &= is_sure;
        }
    }
    if chosen.is_empty() {
        chosen.push("1 = 1");
    }
    (chosen.join(" AND "), sure)
}

/// The rows that the last column, which is a condition, is true for, without
/// it.
fn kept(rows: Vec<Vec<Option<DataType>>>) -> Vec<Vec<Option<DataType>>> {
    let mut rows: Vec<_> = (rows.into_iter())
        .filter(|row| row.last() == Some(&Some(DataType::Boolean(true))))
        .collect();
    for row in &mut rows {
        row.pop();
    }
    rows
}

/// A `WHERE` gives the rows that its condition is true for when it is computed
/// for every row that the tables make, and fails when that does.
#[test]
fn a_where_is_the_condition_on_every_row_whatever_is_tested_first() {
    let mut rng = Rng::new(seed(0xf11e));
    let mut found_some = 0;
    let mut failed_some = 0;
    for round in 0..rounds(20) {
        let mut plain = FerrousDB::in_memory();
        let mut indexed = FerrousDB::in_memory();
        for table in ["t", "u", "v"] {
            // The same rows, with keys in half of the rounds.
            let rows = rng.next();
            fill(&mut plain, table, &mut Rng::new(rows), false);
            fill(&mut indexed, table, &mut Rng::new(rows), round % 2 == 0);
        }
        run_all(
            &mut indexed,
            &[
                "CREATE INDEX ON t (k)",
                "CREATE INDEX ON t (id)",
                "CREATE INDEX t_s ON t USING HASH (s)",
                "CREATE INDEX ON t (n)",
                "CREATE INDEX ON u (k)",
                "CREATE INDEX ON u (s)",
                "CREATE INDEX ON v (k)",
            ],
        );
        for _ in 0..20 {
            let (to_u, sure_u) = join("u", &ON_U, &mut rng);
            let (to_v, sure_v) = match rng.one_in(3) {
                true => (String::new(), true),
                false => join("v", &ON_V, &mut rng),
            };
            let tables: &[&str] = match to_v.is_empty() {
                true => &["t", "u"],
                false => &["t", "u", "v"],
            };
            let ids = tables.iter().map(|table| format!("{table}.id"));
            let ids = ids.collect::<Vec<_>>().join(", ");
            let (condition, sure) = condition(tables, &mut rng);
            let from = format!("FROM t{to_u}{to_v}");
            let sql = format!("SELECT {ids} {from} WHERE {condition}");
            let every = format!("SELECT {ids}, ({condition}) {from}");
            let expected = answer(&plain, &every).map(kept);
            for db in [&plain, &indexed] {
                match (&expected, answer(db, &sql)) {
                    (Ok(expected), Ok(found)) => {
                        assert_eq!(found, *expected, "{sql}");
                        found_some += usize::from(!found.is_empty());
                    }
                    // Which of two things fails first is not the same when
                    // the condition is computed after all the joins.
                    (Err(expected), Err(found)) => {
                        if sure || (sure_u && sure_v) {
                            assert_eq!(found, *expected, "{sql}");
                        }
                        failed_some += 1;
                    }
                    (expected, found) => panic!("{sql}: {found:?} and not {expected:?}"),
                }
            }
        }
    }
    // Both happen often enough to tell.
    assert!(
        found_some > 50 && failed_some > 50,
        "{found_some} {failed_some}"
    );
}

/// The same for one table, and for what an `UPDATE` and a `DELETE` change.
#[test]
fn a_where_on_one_table_is_the_condition_on_every_row() {
    let mut rng = Rng::new(seed(0xf120));
    for round in 0..rounds(60) {
        let rows = rng.next();
        let mut plain = FerrousDB::in_memory();
        fill(&mut plain, "t", &mut Rng::new(rows), false);
        let mut indexed = FerrousDB::in_memory();
        fill(&mut indexed, "t", &mut Rng::new(rows), round % 2 == 0);
        run_all(
            &mut indexed,
            &[
                "CREATE INDEX ON t (k)",
                "CREATE INDEX ON t (id)",
                "CREATE INDEX t_s ON t USING HASH (s)",
                "CREATE INDEX ON t (n)",
            ],
        );
        for _ in 0..30 {
            let (condition, _) = condition(&["t"], &mut rng);
            // The names of the columns alone, as an UPDATE takes them.
            let condition = condition.replace("t.", "");
            let every = format!("SELECT id, ({condition}) FROM t");
            let expected = answer(&plain, &every).map(kept);
            for db in [&plain, &indexed] {
                let sql = format!("SELECT id FROM t WHERE {condition}");
                assert_eq!(answer(db, &sql), expected, "{sql}");

                for change in ["DELETE FROM t", "UPDATE t SET s = 'new', k = 7"] {
                    let sql = format!("{change} WHERE {condition}");
                    let mut changed = db.clone();
                    let result = changed.execute(&sql);
                    let Ok(expected) = &expected else {
                        assert!(result.is_err(), "{sql}");
                        assert!(changed == *db, "{sql}");
                        continue;
                    };
                    result.unwrap_or_else(|err| panic!("{sql}: {err}"));
                    let left = match change {
                        "DELETE FROM t" => "SELECT id FROM t",
                        _ => "SELECT id FROM t WHERE s <> 'new' OR s IS NULL",
                    };
                    let all = answer(db, "SELECT id FROM t").unwrap();
                    let untouched: Vec<_> = (all.into_iter())
                        .filter(|row| !expected.contains(row))
                        .collect();
                    assert_eq!(answer(&changed, left), Ok(untouched), "{sql}");
                    assert_sound(&changed, &sql);
                }
            }
        }
    }
}

/// Reading the rows in the order of an index, as far as a `LIMIT` needs them,
/// gives the rows that sorting all of them does.
#[test]
fn the_first_rows_in_the_order_of_an_index_are_those_of_sorting_them_all() {
    let mut rng = Rng::new(seed(0xf121));
    let mut through = 0;
    for round in 0..rounds(60) {
        let rows = rng.next();
        let mut plain = FerrousDB::in_memory();
        fill(&mut plain, "t", &mut Rng::new(rows), false);
        let mut indexed = FerrousDB::in_memory();
        fill(&mut indexed, "t", &mut Rng::new(rows), round % 2 == 0);
        run_all(
            &mut indexed,
            &[
                "CREATE INDEX ON t (k)",
                "CREATE INDEX ON t (id)",
                "CREATE INDEX t_s ON t USING HASH (s)",
                "CREATE INDEX ON t (n)",
            ],
        );
        for _ in 0..30 {
            let key = rng.pick(&["k", "n", "id", "s"]);
            let direction = rng.pick(&["", " ASC", " DESC"]);
            let nulls = rng.pick(&["", "", " NULLS FIRST", " NULLS LAST"]);
            let then = rng.pick(&["", ", id", ", id DESC", ", s, n", ", 10 / n"]);
            let filter = match rng.below(3) {
                0 => String::new(),
                _ => format!(" WHERE {}", condition(&["t"], &mut rng).0.replace("t.", "")),
            };
            let offset = match rng.one_in(3) {
                true => format!(" OFFSET {}", rng.below(4)),
                false => String::new(),
            };
            let sql = format!(
                "SELECT id, k, s, n FROM t{filter} ORDER BY {key}{direction}{nulls}{then} \
                 LIMIT {}{offset}",
                rng.below(5)
            );
            let expected = answer(&plain, &sql);
            assert_eq!(answer(&indexed, &sql), expected, "{sql}");
            through += usize::from(key != "s" && filter.is_empty() && expected.is_ok());
        }
    }
    assert!(through > 100, "{through}");
}

#[test]
fn rows_that_a_where_leaves_out_are_not_joined() {
    let mut db = db(&[
        "CREATE TABLE t (id INT, u INT)",
        "CREATE TABLE u (id INT, name TEXT)",
    ]);
    let count: i64 = 20_000;
    let of_t: Vec<String> = (0..count)
        .map(|id| format!("({id}, {})", count - id))
        .collect();
    let of_u: Vec<String> = (0..count).map(|id| format!("({id}, 'n{id}')")).collect();
    run_all(
        &mut db,
        &[
            &format!("INSERT INTO t VALUES {}", of_t.join(", ")),
            &format!("INSERT INTO u VALUES {}", of_u.join(", ")),
        ],
    );
    let started = std::time::Instant::now();
    // All the pairs are 400 million.
    let pairs = "SELECT t.id, u.name FROM t CROSS JOIN u WHERE t.id = 7 AND u.name = 'n3'";
    assert_eq!(rows(&db, pairs), ["7|n3"]);
    let wide = "SELECT COUNT(*) FROM t JOIN u ON u.id < t.u WHERE t.u = 3";
    assert_eq!(rows(&db, wide), ["3"]);
    assert!(started.elapsed().as_secs() < 20);

    // With an index a row is found without reading the others, which would
    // be 200 million rows for these.
    run_all(
        &mut db,
        &["CREATE INDEX ON t (id)", "CREATE INDEX ON u (id)"],
    );
    let started = std::time::Instant::now();
    for id in 0..10_000 {
        let found = db
            .query_with("SELECT u FROM t WHERE id = ?", params![id])
            .unwrap();
        assert_eq!(found.rows, [[Some(DataType::Integer(count - id))]]);
    }
    for id in 0..300 {
        let named = format!("UPDATE u SET name = 'new' WHERE id = {id}");
        run_all(&mut db, &[&named]);
    }
    assert_eq!(
        rows(&db, "SELECT COUNT(*) FROM u WHERE name = 'new'"),
        ["300"]
    );
    assert!(started.elapsed().as_secs() < 20);
}
