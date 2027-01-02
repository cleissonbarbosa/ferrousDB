//! Tables with a comma between them in `FROM`: a `CROSS JOIN`, whose condition
//! is in the `WHERE`.

#[path = "common/both.rs"]
mod both;
mod common;

use both::{shop, Both};
use common::{rounds, seed, Rng};
use ferrous_db::DataType;

#[test]
fn a_comma_is_a_cross_join() {
    let shop = shop();
    assert_eq!(
        shop.rows("SELECT p.name, c.name FROM people p, cities c WHERE c.id = p.city"),
        ["Ann|Rio", "Bob|Porto", "Ed|Rio"]
    );
    for (commas, joins) in [
        (
            "SELECT * FROM people, cities",
            "SELECT * FROM people CROSS JOIN cities",
        ),
        (
            "SELECT p.id, o.id FROM people p, orders AS o WHERE o.person = p.id",
            "SELECT p.id, o.id FROM people p JOIN orders o ON o.person = p.id",
        ),
        // The last one is of a table that the others depend on.
        (
            "SELECT o.id, p.name, c.name FROM orders o, people p, cities c \
             WHERE c.id = p.city AND o.person = p.id AND c.big",
            "SELECT o.id, p.name, c.name FROM orders o JOIN people p ON o.person = p.id \
             JOIN cities c ON c.id = p.city WHERE c.big",
        ),
        (
            "SELECT b.name, p.name FROM people p, people b WHERE p.boss = b.id ORDER BY 1, 2",
            "SELECT b.name, p.name FROM people p JOIN people b ON p.boss = b.id ORDER BY 1, 2",
        ),
        (
            "SELECT p.id, o.id FROM people p, orders o WHERE p.id < o.id AND o.total > 3 LIMIT 4",
            "SELECT p.id, o.id FROM people p CROSS JOIN orders o \
             WHERE p.id < o.id AND o.total > 3 LIMIT 4",
        ),
        (
            "SELECT c.name, COUNT(*), SUM(o.total) FROM orders o, cities c, people p \
             WHERE p.city = c.id AND o.person = p.id GROUP BY c.name HAVING COUNT(*) > 1",
            "SELECT c.name, COUNT(*), SUM(o.total) FROM orders o JOIN people p ON o.person = p.id \
             JOIN cities c ON p.city = c.id GROUP BY c.name HAVING COUNT(*) > 1",
        ),
        // They and JOINs are read from left to right, and an ON may name what
        // is before the comma, and only that in some of its parts.
        (
            "SELECT p.id, b.id, o.id FROM people p, people b LEFT JOIN orders o \
             ON o.person = b.id AND p.boss = b.id",
            "SELECT p.id, b.id, o.id FROM people p CROSS JOIN people b LEFT JOIN orders o \
             ON o.person = b.id AND p.boss + 0 = b.id",
        ),
        (
            "SELECT p.id, c.id, o.id FROM people p, cities c LEFT JOIN orders o \
             ON o.person = p.id AND o.total > 3 WHERE c.id = p.city",
            "SELECT p.id, c.id, o.id FROM people p JOIN cities c ON c.id = p.city \
             LEFT JOIN orders o ON o.person = p.id AND o.total > 3",
        ),
        (
            "SELECT p.id, c.id, o.id FROM people p LEFT JOIN cities c ON c.id = p.city, orders o \
             WHERE o.person = p.id",
            "SELECT p.id, c.id, o.id FROM people p LEFT JOIN cities c ON c.id = p.city \
             JOIN orders o ON o.person = p.id",
        ),
    ] {
        shop.same(commas, joins);
    }
}

#[test]
fn a_comma_is_read_wherever_a_select_is() {
    let shop = shop().with(&[
        "CREATE VIEW homes AS SELECT p.id, p.name, c.name AS city FROM people p, cities c \
         WHERE c.id = p.city",
        "CREATE VIEW homes_joined AS SELECT p.id, p.name, c.name AS city FROM people p \
         JOIN cities c ON c.id = p.city",
        "CREATE TABLE made AS SELECT p.name, o.total FROM people p, orders o \
         WHERE o.person = p.id AND o.total > 2",
        "CREATE TABLE copied (name TEXT, total REAL)",
        "INSERT INTO copied SELECT p.name, o.total FROM people p, orders o \
         WHERE o.person = p.id AND o.total > 2",
    ]);
    assert_eq!(
        shop.rows("SELECT * FROM homes"),
        ["1|Ann|Rio", "2|Bob|Porto", "5|Ed|Rio"]
    );
    for table in ["made", "copied"] {
        let sql = format!("SELECT * FROM {table}");
        assert_eq!(shop.rows(&sql), ["Ann|2.5", "Ann|10.0", "Ed|4.0"]);
    }

    // Each has `{}` where the two ways to write the same are put.
    let commas = "people p, orders o WHERE o.person = p.id AND";
    let joins = "people p JOIN orders o ON o.person = p.id WHERE";
    for sql in [
        // A WITH, and a table made in the FROM.
        "WITH w AS (SELECT p.name, o.total FROM {} true) SELECT name, total FROM w",
        "WITH w AS (SELECT p.city, COUNT(*) AS n FROM {} true GROUP BY p.city) SELECT * FROM w",
        "SELECT x.name FROM (SELECT p.name, o.total FROM {} o.total > 2) x WHERE x.total < 9",
        // Each side of a UNION.
        "SELECT p.name FROM {} true UNION SELECT name FROM cities ORDER BY 1",
        "SELECT name FROM cities UNION ALL SELECT p.name FROM {} o.total > 2",
        // Subqueries of each kind.
        "SELECT name FROM people WHERE id IN (SELECT p.boss FROM {} true)",
        "SELECT (SELECT SUM(o.total) FROM {} p.city = 1) AS n",
        "SELECT c.name FROM cities c WHERE EXISTS (SELECT 1 FROM {} p.city = c.id AND o.total > 3)",
        "SELECT c.name, (SELECT SUM(o.total) FROM {} p.city = c.id) AS n FROM cities c",
        "SELECT o.id FROM {} p.city IN (SELECT id FROM cities WHERE big)",
        // Window functions.
        "SELECT o.id, SUM(o.total) OVER (PARTITION BY p.id ORDER BY o.id) AS s FROM {} true",
    ] {
        shop.same(&sql.replace("{}", commas), &sql.replace("{}", joins));
    }
    for (commas, joins) in [
        // Views, and what reads them.
        ("SELECT * FROM homes", "SELECT * FROM homes_joined"),
        (
            "SELECT h.city, o.id FROM homes h, orders o WHERE o.person = h.id AND h.city = 'Rio'",
            "SELECT h.city, o.id FROM homes_joined h JOIN orders o ON o.person = h.id \
             WHERE h.city = 'Rio'",
        ),
        // Tables made for the query, beside those of the database.
        (
            "WITH n AS (SELECT person, COUNT(*) AS n FROM orders GROUP BY person) \
             SELECT p.name, n.n FROM n, people p WHERE p.id = n.person",
            "WITH n AS (SELECT person, COUNT(*) AS n FROM orders GROUP BY person) \
             SELECT p.name, n.n FROM n JOIN people p ON p.id = n.person",
        ),
        (
            "SELECT p.name, x.most FROM people p, (SELECT person, MAX(total) AS most FROM orders \
             GROUP BY person) x WHERE x.person = p.id",
            "SELECT p.name, x.most FROM people p JOIN (SELECT person, MAX(total) AS most \
             FROM orders GROUP BY person) x ON x.person = p.id",
        ),
        (
            "WITH RECURSIVE up (id, far) AS (SELECT 5, 0 UNION ALL SELECT p.boss, up.far + 1 \
             FROM up, people p WHERE p.id = up.id AND p.boss IS NOT NULL) SELECT * FROM up",
            "WITH RECURSIVE up (id, far) AS (SELECT 5, 0 UNION ALL SELECT p.boss, up.far + 1 \
             FROM up JOIN people p ON p.id = up.id WHERE p.boss IS NOT NULL) SELECT * FROM up",
        ),
    ] {
        shop.same(commas, joins);
    }
}

#[test]
fn an_update_reads_several_tables_with_commas() {
    let update = |from: &str| {
        let sql = format!(
            "UPDATE people SET name = c.name || CAST(o.id AS TEXT) FROM {from} \
             WHERE c.id = people.city AND o.person = people.id AND o.total > 3"
        );
        let changed = shop().with(&[&sql]);
        changed.rows("SELECT name FROM people ORDER BY id")
    };
    let expected = ["Rio11", "Bob", "Cy", "Di", "Rio15"];
    assert_eq!(update("cities c, orders o"), expected);
    assert_eq!(update("cities c CROSS JOIN orders o"), expected);
}

/// `a, b RIGHT JOIN c` is `(a, b) RIGHT JOIN c`, and the rows of `c` that go
/// with none come once.
#[test]
fn commas_are_before_a_right_join_as_a_whole() {
    let shop = shop();
    assert_eq!(
        shop.rows(
            "SELECT p.id, o.id, c.id FROM people p, orders o RIGHT JOIN cities c \
             ON c.id = p.city AND o.person = p.id ORDER BY c.id, p.id, o.id"
        ),
        [
            "1|10|1",
            "1|11|1",
            "5|14|1",
            "5|15|1",
            "2|12|2",
            "NULL|NULL|3"
        ]
    );
    let of_both = [
        "1|1|10",
        "2|2|10",
        "3|NULL|10",
        "4|NULL|10",
        "5|1|10",
        "NULL|3|10",
    ];
    assert_eq!(
        shop.rows(
            "SELECT p.id, c.id, o.id FROM people p FULL JOIN cities c ON c.id = p.city, orders o \
             WHERE o.id = 10"
        ),
        of_both
    );
    // An ON that fails does for the pairs that it is written for.
    shop.refused(
        "SELECT p.id FROM people p, orders o RIGHT JOIN cities c ON 1 / (p.id - 1) = c.id",
        "divides by zero",
    );
}

#[test]
fn brackets_that_change_nothing_are_opened() {
    let shop = shop();
    for (brackets, plain) in [
        (
            "SELECT p.id, c.id FROM (people p CROSS JOIN cities c)",
            "SELECT p.id, c.id FROM people p CROSS JOIN cities c",
        ),
        (
            "SELECT p.id, c.id FROM (people p LEFT JOIN cities c ON c.id = p.city)",
            "SELECT p.id, c.id FROM people p LEFT JOIN cities c ON c.id = p.city",
        ),
        (
            "SELECT p.id, c.id, o.id FROM (people p JOIN cities c ON c.id = p.city) \
             LEFT JOIN orders o ON o.person = p.id",
            "SELECT p.id, c.id, o.id FROM people p JOIN cities c ON c.id = p.city \
             LEFT JOIN orders o ON o.person = p.id",
        ),
        (
            "SELECT p.id, c.id, o.id FROM cities c, (people p LEFT JOIN orders o \
             ON o.person = p.id) WHERE c.id = p.city",
            "SELECT p.id, c.id, o.id FROM cities c CROSS JOIN people p LEFT JOIN orders o \
             ON o.person = p.id WHERE c.id = p.city",
        ),
        (
            "SELECT COUNT(*) FROM (people), ((cities)), (orders o)",
            "SELECT COUNT(*) FROM people CROSS JOIN cities CROSS JOIN orders o",
        ),
    ] {
        shop.same(brackets, plain);
    }
    for from in [
        "people p LEFT JOIN (cities c JOIN orders o ON true) ON o.person = p.id",
        "people p, (cities c RIGHT JOIN orders o ON o.id = c.id)",
        // SQLite does not find `p` there.
        "people p, (cities c JOIN orders o ON o.person = p.id)",
    ] {
        shop.refused(
            &format!("SELECT COUNT(*) FROM {from}"),
            "SELECT does not support parentheses in FROM around these tables",
        );
    }
    shop.refused(
        "SELECT COUNT(*) FROM (people p CROSS JOIN cities c) AS j",
        "a name for parentheses in FROM",
    );
}

#[test]
fn what_is_wrong_with_commas_is_told_as_with_joins() {
    let shop = shop();
    let told = |sql: &str| shop.answers(sql).map(|(_, found)| found.unwrap_err());
    for (sql, words) in [
        ("SELECT 1 FROM people, people", "people"),
        ("SELECT 1 FROM people p, orders p", "p"),
        ("SELECT name FROM people, cities", "'name' is ambiguous"),
        (
            "SELECT 1 FROM people p, cities c WHERE id = 1",
            "'id' is ambiguous",
        ),
        ("SELECT zip FROM people, cities", "Column 'zip' not found"),
        ("SELECT 1 FROM people, towns", "towns"),
    ] {
        let errors = told(sql);
        assert!(errors[0].contains(words), "{sql}: {errors:?}");
        assert_eq!(errors, told(&sql.replace(", ", " CROSS JOIN ")), "{sql}");
    }
    // One table is changed at a time.
    for sql in [
        "DELETE FROM people, cities",
        "UPDATE people, cities SET name = 'x'",
    ] {
        shop.refused(sql, "");
    }
}

/// A part that may fail is asked of each row that the parts before it leave,
/// though the ones after it say that it goes with none of the other table.
#[test]
fn what_may_fail_does_for_the_rows_that_it_is_written_for() {
    let both = Both::new(&[
        "CREATE TABLE a (id INTEGER, n INTEGER)",
        "CREATE TABLE b (id INTEGER PRIMARY KEY, a INTEGER)",
        "CREATE TABLE none (id INTEGER)",
        "INSERT INTO a VALUES (1, 5), (2, 2), (3, 0)",
        "INSERT INTO b VALUES (10, 1), (11, 2), (12, 2)",
        "CREATE TABLE big (id INTEGER, n INTEGER)",
        "INSERT INTO big VALUES (1, 1), (3, 9223372036854775807)",
    ]);
    for (sql, rows) in [
        // No row of `b` goes with the one of `a` that has 0.
        (
            "SELECT b.id FROM a, b WHERE 10 / a.n > 1 AND b.a = a.id",
            None,
        ),
        (
            "SELECT b.id FROM b, a WHERE 10 / a.n > 1 AND b.id = a.id + 9",
            None,
        ),
        // It is left out before.
        (
            "SELECT b.id FROM a, b WHERE a.n <> 0 AND 10 / a.n > 1 AND b.a = a.id",
            Some(vec!["10", "11", "12"]),
        ),
        (
            "SELECT b.id FROM a, b WHERE b.a = a.id AND 10 / a.n > 2",
            Some(vec!["11", "12"]),
        ),
        // It fails for none.
        (
            "SELECT b.id FROM a, b WHERE a.n + 1 > 3 AND b.a = a.id",
            Some(vec!["10"]),
        ),
        (
            "SELECT b.id FROM a, b WHERE a.n + 1 > 0 AND b.id = a.id + 9",
            Some(vec!["10", "11", "12"]),
        ),
        // Of both: whether it fits an INTEGER is known from the largest ones.
        (
            "SELECT b.id FROM a, b WHERE a.n * b.id - a.id > 20 AND b.a = a.id",
            Some(vec!["10", "12"]),
        ),
        (
            "SELECT big.id FROM a, big WHERE -(a.n * big.n) < 0 AND big.id = a.id",
            None,
        ),
        (
            "SELECT big.id FROM a, big WHERE a.n + big.n > 0 AND big.id = a.id",
            None,
        ),
        (
            "SELECT big.id FROM a, big WHERE big.id = a.id AND -(a.n * big.n) <= 0",
            Some(vec!["1", "3"]),
        ),
        // There is no row at all to ask it of.
        (
            "SELECT a.id FROM a, none WHERE 10 / a.n > 1 AND none.id = a.id",
            Some(vec![]),
        ),
    ] {
        match rows {
            Some(rows) => assert_eq!(both.rows(sql), rows, "{sql}"),
            None => both.refused(sql, "Evaluation error"),
        }
    }
}

/// What a `WHERE` may say of two of the tables. The last ones may fail.
const OF_TWO: [&str; 9] = [
    "{}.k = [].k",
    "{}.k = [].k",
    "{}.k = [].n",
    "{}.r = [].k",
    "{}.s = [].s",
    "{}.k < [].n",
    "({}.k = [].k OR {}.n = 1)",
    "{}.k = [].k + 1",
    "{}.n + [].n > 1",
];

/// What it may say of one. The last ones may fail, and often do.
const OF_ONE: [&str; 11] = [
    "{}.k = 2",
    "{}.n IS NULL",
    "{}.n IS NOT NULL",
    "{}.s <> 'a'",
    "{}.k IN (0, 1, 3)",
    "{}.r >= 1",
    "1 = 1",
    "{}.n + 1 > 1",
    "10 / {}.n > 2",
    "10 / {}.n > 2",
    "10 % {}.k < 9",
];

/// Statements that make a table with a few random rows, and some indexes.
fn table(name: &str, rng: &mut Rng) -> Vec<String> {
    let key = rng.pick(&["id INTEGER PRIMARY KEY", "id INTEGER"]);
    let mut statements = vec![format!(
        "CREATE TABLE {name} ({key}, k INTEGER, n INTEGER, r REAL, s TEXT)"
    )];
    let mut value = |values: &[&'static str]| match rng.one_in(6) {
        true => "NULL",
        false => rng.pick(values),
    };
    for id in 0..6 {
        let (k, n) = (value(&["0", "1", "2", "3"]), value(&["0", "1", "2"]));
        let (r, s) = (value(&["0.5", "1.0", "2.0"]), value(&["'a'", "'b'", "'A'"]));
        statements.push(format!(
            "INSERT INTO {name} VALUES ({id}, {k}, {n}, {r}, {s})"
        ));
    }
    for column in ["k", "s"] {
        if rng.one_in(3) {
            statements.push(format!("CREATE INDEX {name}_{column} ON {name} ({column})"));
        }
    }
    statements
}

fn shuffle<T>(items: &mut [T], rng: &mut Rng) {
    for at in (1..items.len()).rev() {
        items.swap(at, rng.below(at + 1));
    }
}

/// A condition on some of the tables, of which most are joined with one before
/// them.
fn condition(names: &[&str], rng: &mut Rng) -> String {
    let mut parts = Vec::new();
    for (at, name) in names.iter().enumerate().skip(1) {
        if rng.one_in(6) {
            continue;
        }
        let other = names[rng.below(at)];
        let (one, other) = match rng.one_in(2) {
            true => (*name, other),
            false => (other, *name),
        };
        let most = if rng.one_in(3) { OF_TWO.len() } else { 5 };
        let part = OF_TWO[rng.below(most)];
        parts.push(part.replace("{}", one).replace("[]", other));
    }
    for _ in 0..rng.below(3) {
        let most = if rng.one_in(2) { OF_ONE.len() } else { 6 };
        let part = OF_ONE[rng.below(most)];
        parts.push(part.replace("{}", rng.pick(names)));
    }
    shuffle(&mut parts, rng);
    match parts.is_empty() {
        true => String::new(),
        false => format!(" WHERE {}", parts.join(" AND ")),
    }
}

/// The rows, their order and what fails are those of a table that has every
/// row that the tables make, in the order of the `FROM`.
#[test]
fn tables_with_commas_are_filtered_as_a_table_of_all_their_rows() {
    let mut rng = Rng::new(seed(0xc033a));
    let (mut found_some, mut failed_some) = (0, 0);
    for _ in 0..rounds(12) {
        let mut names = ["a", "b", "c", "d"];
        let made = names.map(|name| table(name, &mut rng)).concat();
        let made: Vec<&str> = made.iter().map(String::as_str).collect();
        shuffle(&mut names, &mut rng);
        let names = &names[..2 + rng.below(3)];
        let from = names.join(", ");

        let columns = names.iter().flat_map(|name| {
            let columns = ["id", "k", "n", "r", "s"].iter();
            columns.map(move |column| format!("{name}.{column} AS {name}_{column}"))
        });
        let columns = columns.collect::<Vec<_>>().join(", ");
        let every = format!("CREATE TABLE every AS SELECT {columns} FROM {from}");
        let both = Both::new(&made).with(&[&every]);
        let count = 6usize.pow(names.len() as u32);
        assert_eq!(both.rows("SELECT COUNT(*) FROM every"), [count.to_string()]);

        for _ in 0..40 {
            let condition = condition(names, &mut rng);
            let ids = names.iter().map(|name| format!("{name}.id"));
            let ids = ids.collect::<Vec<_>>().join(", ");
            let first = names[0];
            let (items, rest) = match rng.below(6) {
                0 => (ids, " LIMIT 5 OFFSET 2".to_string()),
                1 => (
                    format!("{first}.k, COUNT(*), SUM({first}.r)"),
                    format!(" GROUP BY {first}.k"),
                ),
                2 => (ids, format!(" ORDER BY {first}.s, {first}.k")),
                _ => (ids, String::new()),
            };
            let sql = format!("SELECT {items} FROM {from}{condition}{rest}");
            let alone = format!("SELECT {items} FROM every{condition}{rest}");
            let alone = names.iter().fold(alone, |text, name| {
                text.replace(&format!("{name}."), &format!("{name}_"))
            });
            let [(_, expected), _] = both.answers(&alone);
            for (engine, found) in both.answers(&sql) {
                match (&expected, found) {
                    (Ok((_, expected)), Ok((_, found))) => {
                        assert_eq!(found, *expected, "{engine}: {sql}\n{made:#?}");
                        found_some += usize::from(!found.is_empty());
                    }
                    (Err(_), Err(_)) => failed_some += 1,
                    // The rows that are needed may be there before the one that
                    // fails, in either.
                    _ if rest.contains("LIMIT") => {}
                    (expected, found) => {
                        panic!("{engine}: {sql}\n{found:?}\nand not {expected:?}\n{made:#?}")
                    }
                }
            }
        }
    }
    assert!(
        found_some > 50 && failed_some > 10,
        "{found_some} {failed_some}"
    );
}

/// A RIGHT JOIN has the pairs that its `ON` is true for, and each row on its
/// right that is in none; a FULL JOIN also those on its left.
#[test]
fn right_and_full_joins_have_the_pairs_of_their_on_and_the_rows_in_none() {
    let mut rng = Rng::new(seed(0xf0_11));
    let (mut found_some, mut failed_some) = (0, 0);
    for _ in 0..rounds(12) {
        let made = ["a", "b", "c"].map(|name| table(name, &mut rng)).concat();
        let made: Vec<&str> = made.iter().map(String::as_str).collect();
        let both = Both::new(&made);
        for _ in 0..20 {
            let condition = condition(&["a", "b", "c"], &mut rng);
            let on = condition.strip_prefix(" WHERE ").unwrap_or("true");
            let is_full = rng.one_in(2);
            let kind = if is_full { "FULL" } else { "RIGHT" };
            let sql = format!("SELECT a.id, b.id, c.id FROM a, b {kind} JOIN c ON {on}");
            let pairs = format!("SELECT a.id, b.id, c.id, ({on}) FROM a, b, c");
            let [(_, pairs), _] = both.answers(&pairs);
            let expected = pairs.map(|(_, rows)| {
                let is_true = |row: &&Vec<_>| row[3] == Some(DataType::Boolean(true));
                let of_ids = |row: &Vec<Option<DataType>>| row[..3].to_vec();
                let mut expected: Vec<_> = rows.iter().filter(is_true).map(of_ids).collect();
                let joined = expected.clone();
                let mut alone: Vec<Vec<Option<DataType>>> = Vec::new();
                for row in rows.iter().map(of_ids) {
                    if joined.iter().all(|one| one[2] != row[2]) {
                        alone.push(vec![None, None, row[2].clone()]);
                    }
                    if is_full && joined.iter().all(|one| one[..2] != row[..2]) {
                        alone.push(vec![row[0].clone(), row[1].clone(), None]);
                    }
                }
                alone.sort();
                alone.dedup();
                expected.extend(alone);
                expected.sort();
                expected
            });
            for (engine, found) in both.answers(&sql) {
                match (&expected, found) {
                    (Ok(expected), Ok((_, mut found))) => {
                        found.sort();
                        assert_eq!(found, *expected, "{engine}: {sql}\n{made:#?}");
                        found_some += 1;
                    }
                    (Err(_), Err(_)) => failed_some += 1,
                    (expected, found) => {
                        panic!("{engine}: {sql}\n{found:?}\nand not {expected:?}\n{made:#?}")
                    }
                }
            }
        }
    }
    assert!(
        found_some > 50 && failed_some > 10,
        "{found_some} {failed_some}"
    );
}
