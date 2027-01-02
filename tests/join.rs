//! `SELECT` over several tables.

mod common;

use common::{run_all, seed, text, Rng, TempDir};
use ferrous_db::{params, DataType, FerrousDB, FerrousDBError};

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

fn columns(db: &FerrousDB, sql: &str) -> Vec<String> {
    let result = db.query(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    result.columns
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

/// People, of whom Cy has no city and Di one that is not there, and orders, of
/// which one is of nobody.
fn shop() -> FerrousDB {
    db(&[
        "CREATE TABLE cities (id INT PRIMARY KEY, name TEXT, big BOOLEAN)",
        "CREATE TABLE people (id INT PRIMARY KEY, name TEXT, city INT, boss INT)",
        "CREATE TABLE orders (id INT PRIMARY KEY, person INT, total REAL, code TEXT)",
        "INSERT INTO cities VALUES (1, 'Rio', true), (2, 'Porto', false), (3, 'Faro', NULL)",
        "INSERT INTO people VALUES (1, 'Ann', 1, NULL), (2, 'Bob', 2, 1), (3, 'Cy', NULL, 1), \
         (4, 'Di', 9, 2), (5, 'Ed', 1, 2)",
        "INSERT INTO orders VALUES (10, 1, 2.5, 'a'), (11, 1, 10, 'b'), (12, 2, 1, NULL), \
         (13, NULL, 7, 'c'), (14, 5, NULL, 'a')",
    ])
}

/// The rows of `SELECT select FROM people p join cities c on`.
fn of_people(db: &FerrousDB, select: &str, join: &str, on: &str) -> Vec<String> {
    let sql = format!("SELECT {select} FROM people p {join} cities c ON {on}");
    rows(db, &sql)
}

#[test]
fn an_inner_join_has_the_rows_that_go_together() {
    let db = shop();
    for join in ["JOIN", "INNER JOIN", "join"] {
        assert_eq!(
            of_people(&db, "p.name, c.name", join, "p.city = c.id"),
            ["Ann|Rio", "Bob|Porto", "Ed|Rio"]
        );
    }
    // Whatever is on which side of the equality.
    assert_eq!(
        of_people(&db, "p.id", "JOIN", "c.id = p.city AND p.id > 1"),
        ["2", "5"]
    );
    // Conditions that are no equality of columns.
    assert_eq!(
        of_people(&db, "p.id", "JOIN", "c.big AND p.city = c.id"),
        ["1", "5"]
    );
    assert_eq!(
        of_people(&db, "p.id", "JOIN", "p.city = c.id OR p.name LIKE 'C%'"),
        ["1", "2", "3", "3", "3", "5"]
    );
    assert_eq!(
        of_people(&db, "p.id", "JOIN", "p.city + 1 = c.id * 2"),
        ["1", "5"]
    );
    assert!(of_people(&db, "p.id", "JOIN", "false").is_empty());
    assert!(of_people(&db, "p.id", "JOIN", "NULL").is_empty());
    // One table with itself.
    let sql = "SELECT a.name, b.name FROM people a JOIN people b \
               ON a.id < b.id AND a.id + b.id = 5";
    assert_eq!(rows(&db, sql), ["Ann|Di", "Bob|Cy"]);
}

#[test]
fn a_left_join_has_every_row_on_its_left() {
    let mut db = shop();
    for join in ["LEFT JOIN", "LEFT OUTER JOIN"] {
        assert_eq!(
            of_people(&db, "p.name, c.name, c.big", join, "p.city = c.id"),
            [
                "Ann|Rio|true",
                "Bob|Porto|false",
                "Cy|NULL|NULL",
                "Di|NULL|NULL",
                "Ed|Rio|true"
            ]
        );
    }
    // What is in ON decides what goes together, and WHERE what is kept.
    assert_eq!(
        of_people(&db, "p.id, c.id", "LEFT JOIN", "p.city = c.id AND p.id > 2"),
        ["1|NULL", "2|NULL", "3|NULL", "4|NULL", "5|1"]
    );
    assert_eq!(
        of_people(&db, "p.id", "LEFT JOIN", "p.city = c.id WHERE c.id IS NULL"),
        ["3", "4"]
    );
    assert_eq!(
        of_people(&db, "p.id", "LEFT JOIN", "p.city = c.id WHERE c.big"),
        ["1", "5"]
    );
    assert_eq!(
        of_people(
            &db,
            "p.id",
            "LEFT JOIN",
            "p.city = c.id WHERE COALESCE(c.name, '?') = '?' AND p.id < 4"
        ),
        ["3"]
    );
    // A table without rows.
    run_all(&mut db, &["CREATE TABLE none (id INT, x TEXT)"]);
    let of_none = |from: &str| rows(&db, &format!("SELECT p.id, x FROM {from} ON n.id = p.id"));
    assert_eq!(of_none("people p LEFT JOIN none n").len(), 5);
    assert!(of_none("none n LEFT JOIN people p").is_empty());
    assert!(of_none("people p JOIN none n").is_empty());
}

#[test]
fn a_cross_join_has_every_pair() {
    let db = shop();
    let pairs = rows(
        &db,
        "SELECT cities.id, orders.id FROM cities CROSS JOIN orders",
    );
    assert_eq!(pairs.len(), 15);
    assert_eq!(pairs[..3], ["1|10", "1|11", "1|12"]);
    let sql = "SELECT p.id, c.id FROM people p CROSS JOIN cities c WHERE p.city = c.id";
    assert_eq!(rows(&db, sql), ["1|1", "2|2", "5|1"]);
    let sql = "SELECT COUNT(*) FROM people a JOIN people b ON true";
    assert_eq!(rows(&db, sql), ["25"]);
}

#[test]
fn several_tables_are_joined_from_left_to_right() {
    let db = shop();
    let sql = "SELECT p.name, c.name, o.code FROM people p JOIN cities c ON p.city = c.id \
               JOIN orders o ON o.person = p.id ORDER BY o.id DESC";
    assert_eq!(
        rows(&db, sql),
        ["Ed|Rio|a", "Bob|Porto|NULL", "Ann|Rio|b", "Ann|Rio|a"]
    );
    let sql = "SELECT p.name, boss.name, big.name FROM people p LEFT JOIN people boss \
               ON p.boss = boss.id LEFT JOIN cities big ON boss.city = big.id AND big.big";
    assert_eq!(
        rows(&db, sql),
        [
            "Ann|NULL|NULL",
            "Bob|Ann|Rio",
            "Cy|Ann|Rio",
            "Di|Bob|NULL",
            "Ed|Bob|NULL"
        ]
    );
    // A row that the first join left alone can be told by the second.
    let sql = "SELECT p.id, c.id, o.id FROM people p LEFT JOIN cities c ON p.city = c.id \
               JOIN orders o ON o.person = p.id AND c.id = 1";
    assert_eq!(rows(&db, sql), ["1|1|10", "1|1|11", "5|1|14"]);
}

#[test]
fn names_are_told_apart() {
    let mut db = shop();
    // Those that only one table has need no more than that.
    let sql = "SELECT people.name, code FROM people JOIN orders ON person = people.id \
               WHERE total > 1 AND city = 1 ORDER BY total";
    assert_eq!(rows(&db, sql), ["Ann|a", "Ann|b"]);
    for (select, names) in [
        ("p.id, c.big, p.boss AS chief", &["id", "big", "chief"][..]),
        ("p.id, c.id", &["p.id", "c.id"]),
        ("p.id, c.id AS id", &["p.id", "id"]),
        ("p.id, city, p.id AS id", &["p.id", "city", "id"]),
        (
            "*",
            &["p.id", "p.name", "city", "boss", "c.id", "c.name", "big"],
        ),
        ("c.*, p.boss", &["id", "name", "big", "boss"]),
        (
            "COUNT(*), MAX(p.id), COUNT(DISTINCT boss)",
            &["COUNT(*)", "MAX(p.id)", "COUNT(DISTINCT boss)"],
        ),
    ] {
        let sql = format!("SELECT {select} FROM people p JOIN cities c ON p.city = c.id");
        assert_eq!(columns(&db, &sql), names, "{select}");
    }
    let of = |rest: &str| format!("FROM people p JOIN cities c ON {rest}");
    for (sql, words) in [
        (
            format!("SELECT id {}", of("p.city = c.id")),
            "The name 'id' is ambiguous",
        ),
        (
            format!("SELECT big {}", of("city = id")),
            "'id' is ambiguous",
        ),
        (
            format!("SELECT big {}", of("city = c.id WHERE name = 'x'")),
            "'name' is ambiguous",
        ),
        (
            format!("SELECT big {}", of("city = c.id ORDER BY name")),
            "'name' is ambiguous",
        ),
        (
            format!("SELECT COUNT(*) {}", of("city = c.id GROUP BY name")),
            "'name' is ambiguous",
        ),
        (
            format!("SELECT big {}", of("city = c.id WHERE people.id = 1")),
            "Column 'people.id' not found",
        ),
        (
            format!("SELECT x.id {}", of("city = c.id")),
            "Column 'x.id' not found",
        ),
        (
            format!("SELECT c.city {}", of("city = c.id")),
            "Column 'c.city' not found",
        ),
        (
            format!("SELECT x.* {}", of("city = c.id")),
            "Table 'x' not found",
        ),
        // What is joined later is not known yet.
        (
            format!("SELECT p.id {}", of("c.id = o.id JOIN orders o ON true")),
            "Column 'o.id' not found",
        ),
        (
            format!("SELECT p.id {}", of("total = 1 JOIN orders o ON true")),
            "Column 'total' not found",
        ),
    ] {
        refused(&mut db, &[(&sql, words)]);
    }
    refused(
        &mut db,
        &[
            (
                "SELECT p.id FROM people p JOIN nothing n ON true",
                "Table 'nothing' not found",
            ),
            (
                "SELECT people.id FROM people JOIN people ON true",
                "two tables called people",
            ),
            (
                "SELECT p.id FROM people p JOIN cities p ON true",
                "two tables called p",
            ),
        ],
    );
}

#[test]
fn types_are_checked() {
    let mut db = shop();
    for (on, words) in [
        ("p.name = c.id", "Type mismatch for column 'p.name'"),
        (
            "p.name + 1 = c.id",
            "+ takes INTEGER or REAL, and p.name is TEXT",
        ),
        ("p.id", "Type mismatch"),
        ("p.id = 'x'", "Type mismatch for column 'p.id'"),
        ("COUNT(*) = 1", "COUNT(*) cannot be used here"),
        ("p.id / (c.id - 1) = 1", "1 / 0 divides by zero"),
    ] {
        let sql = format!("SELECT p.id FROM people p JOIN cities c ON {on}");
        refused(&mut db, &[(&sql, words)]);
    }
    // Numbers of different types are equal when they are the same number.
    let sql = "SELECT o.id, p.id FROM orders o JOIN people p ON o.total = p.id";
    assert_eq!(rows(&db, sql), ["12|1"]);
    // NULL is equal to nothing, not even to NULL.
    let sql = "SELECT a.id, b.id FROM people a JOIN people b ON a.city = b.city \
               WHERE a.id <= b.id";
    assert_eq!(rows(&db, sql), ["1|1", "1|5", "2|2", "4|4", "5|5"]);
}

#[test]
fn every_clause_works_on_them() {
    let db = shop();
    let sql = "SELECT c.name, COUNT(*) AS n, SUM(o.total) FROM people p JOIN cities c \
               ON p.city = c.id LEFT JOIN orders o ON o.person = p.id \
               GROUP BY c.name HAVING COUNT(o.id) > 0 ORDER BY n DESC, c.name";
    assert_eq!(rows(&db, sql), ["Rio|3|12.5", "Porto|1|1.0"]);
    let sql = "SELECT c.id, MAX(p.name) FROM cities c LEFT JOIN people p ON p.city = c.id \
               GROUP BY c.id HAVING c.id <> 2 ORDER BY c.id DESC";
    assert_eq!(rows(&db, sql), ["3|NULL", "1|Ed"]);
    let sql = "SELECT DISTINCT c.name FROM people p JOIN cities c ON p.city = c.id \
               ORDER BY c.name";
    assert_eq!(rows(&db, sql), ["Porto", "Rio"]);
    let sql = "SELECT p.id, o.id FROM people p CROSS JOIN orders o ORDER BY p.id DESC, o.id \
               LIMIT 2 OFFSET 4";
    assert_eq!(rows(&db, sql), ["5|14", "4|10"]);
    let sql = "SELECT p.name AS who FROM people p JOIN orders o ON o.person = p.id \
               WHERE o.total BETWEEN 1 AND 3 OR o.code IN ('b') ORDER BY who DESC";
    assert_eq!(rows(&db, sql), ["Bob", "Ann", "Ann"]);
    let sql = "SELECT o.id FROM people p JOIN orders o ON o.person = p.id AND p.name = ? \
               WHERE o.total > ?";
    let found = db.query_with(sql, params!["Ann", 5]).unwrap();
    assert_eq!(found.rows, [[Some(DataType::Integer(11))]]);
    assert_eq!(found.columns, ["id"]);
    // A column that is not grouped is named with its table.
    let sql = "SELECT p.id FROM people p JOIN cities c ON true GROUP BY c.id";
    let err = db.query(sql).unwrap_err().to_string();
    assert!(err.contains("Column 'p.id' has to be in GROUP BY"), "{err}");
}

#[test]
fn what_is_not_a_join_of_this_kind_is_refused() {
    let mut db = shop();
    for (from, words) in [
        ("people p JOIN cities c USING (id)", "USING"),
        ("people p NATURAL JOIN cities c", "NATURAL JOIN"),
        ("people p JOIN cities c", "JOIN without ON"),
        (
            "people p LEFT JOIN (orders o JOIN cities c ON true) ON true",
            "parentheses in FROM around these tables",
        ),
        (
            "(people p JOIN cities c ON true) AS j",
            "a name for parentheses in FROM",
        ),
    ] {
        let sql = format!("SELECT p.id FROM {from}");
        let words = format!("SELECT does not support {words}");
        refused(&mut db, &[(&sql, &words)]);
    }
    let no_id = "The rows of a JOIN have no rowid";
    refused(
        &mut db,
        &[
            ("SELECT rowid FROM people p JOIN cities c ON true", no_id),
            (
                "SELECT p.id FROM people p JOIN cities c ON p.rowid = c.rowid",
                no_id,
            ),
            (
                "SELECT p.id FROM people p JOIN cities c ON true ORDER BY c.rowid",
                no_id,
            ),
            (
                "UPDATE people JOIN cities ON true SET boss = 1",
                "JOIN in UPDATE",
            ),
            ("DELETE FROM people JOIN cities ON true", "JOIN in DELETE"),
        ],
    );
    // A column of that name is one.
    run_all(
        &mut db,
        &["CREATE TABLE r (rowid INT)", "INSERT INTO r VALUES (7)"],
    );
    let sql = "SELECT rowid, r.rowid FROM r JOIN cities c ON c.id = 1";
    assert_eq!(rows(&db, sql), ["7|7"]);
}

#[test]
fn views_are_joined_and_made_of_joins() {
    let dir = TempDir::new();
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (id INT PRIMARY KEY, a TEXT)",
            "CREATE TABLE u (id INT, t INT, \"b c\" REAL)",
            "INSERT INTO t VALUES (1, 'x'), (2, 'y')",
            "INSERT INTO u VALUES (1, 1, 1.5), (2, 1, 2), (3, 9, 4)",
            "CREATE VIEW v AS SELECT u.id, t.a, \"b c\" FROM u LEFT JOIN t ON u.t = t.id \
             AND t.a LIKE 'x%' WHERE u.id < 9",
            "CREATE VIEW w AS SELECT one.a, COUNT(two.a) AS n FROM v AS one JOIN v two \
             ON one.id <= two.id GROUP BY one.a",
        ],
    );
    let check = |db: &FerrousDB| {
        let of_v = ["1|x|1.5", "2|x|2.0", "3|NULL|4.0"];
        assert_eq!(rows(db, "SELECT * FROM v"), of_v);
        assert_eq!(rows(db, "SELECT * FROM w"), ["x|3", "NULL|0"]);
        let sql = "SELECT v.id, t.id FROM t JOIN v ON v.a = t.a";
        assert_eq!(rows(db, sql), ["1|1", "2|1"]);
        assert_eq!(db.sources_of_view("v"), ["u", "t"]);
        assert_eq!(db.sources_of_view("w"), ["v"]);
        let columns = db.view_columns("v").unwrap();
        let types: Vec<_> = columns.iter().map(|one| one.data_type.as_str()).collect();
        assert_eq!(types, ["INTEGER", "TEXT", "REAL"]);
        assert!(db.check_integrity().problems.is_empty());
    };
    check(&db);
    drop(db);
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    check(&db);
    refused(
        &mut db,
        &[
            ("DROP TABLE t", "view 'v' uses it"),
            ("DROP VIEW v", "view 'w' uses it"),
            ("ALTER TABLE u DROP COLUMN t", "view 'v'"),
            (
                "CREATE VIEW z AS SELECT * FROM t JOIN z ON true",
                "Table 'z' not found",
            ),
            (
                "SELECT v.rowid FROM v JOIN t ON true",
                "Column 'v.rowid' not found",
            ),
        ],
    );
    // The names of its columns are told apart.
    run_all(
        &mut db,
        &["CREATE VIEW both AS SELECT * FROM t JOIN u ON u.t = t.id"],
    );
    let columns = db.view_columns("both").unwrap();
    let names: Vec<_> = columns.iter().map(|one| one.name.as_str()).collect();
    assert_eq!(names, ["t.id", "a", "u.id", "t", "b c"]);
    assert_eq!(rows(&db, "SELECT \"u.id\" FROM both"), ["1", "2"]);
}

#[test]
fn odd_names_are_joined_too() {
    let mut db = db(&[
        "CREATE TABLE \"a b\" (\"select\" INT, \"x.y\" TEXT)",
        "CREATE TABLE \"order\" (\"select\" INT, \"a \"\"q\"\"\" TEXT)",
        "INSERT INTO \"a b\" VALUES (1, 'one')",
        "INSERT INTO \"order\" VALUES (1, 'uno'), (2, 'dos')",
    ]);
    let sql = "SELECT \"a b\".\"x.y\", o.\"a \"\"q\"\"\", `a b`.* FROM \"a b\" \
               JOIN \"order\" AS o ON o.\"select\" = \"a b\".\"select\"";
    assert_eq!(rows(&db, sql), ["one|uno|1|one"]);
    run_all(
        &mut db,
        &[
            "CREATE VIEW v (p, q) AS SELECT \"a b\".\"select\", \"order\".\"select\" \
           FROM \"a b\" JOIN \"order\" ON \"a b\".\"select\" < \"order\".\"select\"",
        ],
    );
    assert_eq!(rows(&db, "SELECT p, q FROM v"), ["1|2"]);
    let sql = db.views["v"].to_sql();
    assert!(sql.contains("JOIN \"order\" ON"), "{sql}");
}

/// The values of a row: a number and a text.
type Values = (Option<i64>, Option<String>);

/// Fills a table of the same name with random rows.
fn fill(db: &mut FerrousDB, table: &str, rng: &mut Rng) -> Vec<Values> {
    let insert = format!("INSERT INTO {table} VALUES (?, ?, ?)");
    let mut values = Vec::new();
    for id in 0..rng.below(12) {
        let k = (!rng.one_in(5)).then(|| rng.below(4) as i64);
        let s = (!rng.one_in(5)).then(|| rng.pick(&["", "a", "b", "A"]).to_string());
        db.execute_with(&insert, params![id as i64, k, s.clone()])
            .unwrap();
        values.push((k, s));
    }
    values
}

/// Whether two values are equal, or one less than the other, and not NULL.
fn equal<T: PartialEq>(left: &Option<T>, right: &Option<T>) -> bool {
    left.is_some() && left == right
}

fn less<T: PartialOrd>(left: &Option<T>, right: &Option<T>) -> bool {
    left.is_some() && right.is_some() && left < right
}

/// The same tables with and without indexes give the same rows, which are
/// those that a loop over all the pairs gives.
#[test]
fn an_index_changes_nothing_but_the_time() {
    type Holds = fn(&Values, &Values) -> bool;
    let conditions: [(&str, Holds); 9] = [
        // What a column is equal to is computed from the table on the left.
        ("u.k = t.k + 1", |t, u| equal(&t.0.map(|k| k + 1), &u.0)),
        ("(t.k * 5 + 1) % 4 = u.k AND t.s = u.s", |t, u| {
            equal(&t.0.map(|k| (k * 5 + 1) % 4), &u.0) && equal(&t.1, &u.1)
        }),
        // A number of another type, which is equal to an INTEGER all the same.
        ("u.k = t.k * 1.0", |t, u| equal(&t.0, &u.0)),
        // From the table on the right, which says nothing of where its rows are.
        ("t.k = u.k - 1", |t, u| equal(&t.0, &u.0.map(|k| k - 1))),
        ("t.k = u.k", |t, u| equal(&t.0, &u.0)),
        ("u.k = t.k AND t.s = u.s", |t, u| {
            equal(&t.0, &u.0) && equal(&t.1, &u.1)
        }),
        ("t.s = u.s AND t.k < u.k", |t, u| {
            equal(&t.1, &u.1) && less(&t.0, &u.0)
        }),
        ("t.k >= u.k", |t, u| equal(&t.0, &u.0) || less(&u.0, &t.0)),
        ("t.s = u.s OR t.k = u.k", |t, u| {
            equal(&t.0, &u.0) || equal(&t.1, &u.1)
        }),
    ];
    let mut rng = Rng::new(seed(0x101));
    for _ in 0..60 {
        let mut plain = db(&[
            "CREATE TABLE t (id INT PRIMARY KEY, k INT, s TEXT)",
            "CREATE TABLE u (id INT PRIMARY KEY, k INT, s TEXT)",
        ]);
        let left = fill(&mut plain, "t", &mut rng);
        let mut right = fill(&mut plain, "u", &mut rng);
        let mut indexed = plain.clone();
        run_all(
            &mut indexed,
            &[
                "CREATE INDEX t_k ON t (k)",
                "CREATE INDEX u_k ON u USING HASH (k)",
                "CREATE INDEX u_s ON u (s)",
            ],
        );
        // Moves the rows, and with them what the indexes say.
        if rng.one_in(2) {
            for db in [&mut plain, &mut indexed] {
                run_all(db, &["DELETE FROM u WHERE id % 3 = 0"]);
            }
            let mut id = 0;
            right.retain(|_| {
                id += 1;
                (id - 1) % 3 != 0
            });
        }
        for (on, holds) in conditions {
            for kind in ["JOIN", "LEFT JOIN"] {
                let int = |value: Option<i64>| value.map(DataType::Integer);
                let word = |value: &Option<String>| value.as_deref().map(text);
                let mut expected = Vec::new();
                for t in &left {
                    let before = expected.len();
                    for u in right.iter().filter(|u| holds(t, u)) {
                        expected.push(vec![int(t.0), word(&t.1), int(u.0), word(&u.1)]);
                    }
                    if expected.len() == before && kind == "LEFT JOIN" {
                        expected.push(vec![int(t.0), word(&t.1), None, None]);
                    }
                }
                let sql = format!("SELECT t.k, t.s, u.k, u.s FROM t {kind} u ON {on}");
                for db in [&plain, &indexed] {
                    assert_eq!(db.query(&sql).unwrap().rows, expected, "{sql}");
                }
            }
        }
    }
}

#[test]
fn large_tables_are_joined_in_no_time() {
    let mut db = db(&[
        "CREATE TABLE t (id INT, u INT)",
        "CREATE TABLE u (id INT, name TEXT)",
    ]);
    let count = 20_000;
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
    let sql = "SELECT COUNT(*), MIN(name) FROM t JOIN u ON t.u = u.id";
    let started = std::time::Instant::now();
    assert_eq!(rows(&db, sql), ["19999|n1"]);
    // All the pairs are 400 million.
    assert!(started.elapsed().as_secs() < 20);
    // And when what is equal is computed, with no index and with one.
    let computed = "SELECT COUNT(*), MIN(name) FROM t JOIN u ON u.id = (t.u * 7 + 3) % 20000";
    let started = std::time::Instant::now();
    assert_eq!(rows(&db, computed), ["20000|n0"]);
    assert!(started.elapsed().as_secs() < 20);
    run_all(&mut db, &["CREATE INDEX ON u (id)"]);
    assert_eq!(rows(&db, sql), ["19999|n1"]);
    assert_eq!(rows(&db, computed), ["20000|n0"]);
}

/// A key that cannot be computed fails the statement where a loop over all
/// the pairs would, and nowhere else.
#[test]
fn what_a_column_is_equal_to_fails_as_it_is_written() {
    let mut db = db(&[
        "CREATE TABLE t (id INT PRIMARY KEY, k INT)",
        "CREATE TABLE u (id INT PRIMARY KEY, k INT)",
        "INSERT INTO t VALUES (1, 2), (2, 0), (3, NULL), (4, 3)",
    ]);
    let sql = |kind: &str| format!("SELECT t.id, u.id FROM t {kind} u ON u.k = 6 / t.k ORDER BY 1");
    for indexed in [false, true] {
        // With no row to ask it of, nothing is computed.
        assert_eq!(rows(&db, &sql("JOIN")), [""; 0]);
        assert_eq!(
            rows(&db, &sql("LEFT JOIN")),
            ["1|NULL", "2|NULL", "3|NULL", "4|NULL"]
        );
        run_all(&mut db, &["INSERT INTO u VALUES (1, 3), (2, 2), (3, NULL)"]);
        for kind in ["JOIN", "LEFT JOIN"] {
            let err = db.query(&sql(kind)).unwrap_err().to_string();
            assert!(err.contains("divides by zero"), "{kind}: {err}");
            // Another part of the ON that fails does, for the rows that go
            // with none as well.
            for on in [
                "6 / t.k > 0 AND u.k = 99",
                "u.k = t.id + 90 AND 6 / t.k > 0",
            ] {
                let sql = format!("SELECT t.id FROM t {kind} u ON {on}");
                let err = db.query(&sql).unwrap_err().to_string();
                assert!(err.contains("divides by zero"), "{sql}: {err}");
            }
        }
        run_all(&mut db, &["UPDATE t SET k = 1 WHERE id = 2"]);
        assert_eq!(rows(&db, &sql("JOIN")), ["1|1", "4|2"]);
        assert_eq!(
            rows(&db, &sql("LEFT JOIN")),
            ["1|1", "2|NULL", "3|NULL", "4|2"]
        );
        if !indexed {
            run_all(
                &mut db,
                &[
                    "DELETE FROM u",
                    "UPDATE t SET k = 0 WHERE id = 2",
                    "CREATE INDEX u_k ON u (k)",
                ],
            );
        }
    }
}

#[test]
fn the_rows_of_an_open_transaction_are_joined() {
    let mut db = shop();
    run_all(
        &mut db,
        &[
            "BEGIN",
            "INSERT INTO cities VALUES (9, 'Braga', true)",
            "CREATE INDEX c_id ON cities (id)",
        ],
    );
    let sql = "SELECT p.name FROM people p JOIN cities c ON p.city = c.id WHERE c.name = 'Braga'";
    assert_eq!(rows(&db, sql), ["Di"]);
    run_all(&mut db, &["ROLLBACK"]);
    assert!(rows(&db, sql).is_empty());
    assert!(matches!(
        db.query("SELECT p.name FROM people p JOIN cities c ON p.city = c.nothing"),
        Err(FerrousDBError::ColumnNotFound(_))
    ));
}
