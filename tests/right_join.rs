//! `RIGHT JOIN` and `FULL JOIN`, which are joins as any other: what their
//! columns are called, what may be said of them, and which rows they have.

#[path = "common/both.rs"]
mod both;
mod common;

use both::{shop, Both};
use common::{rounds, seed, Rng};
use ferrous_db::DataType;

/// The names of the columns of a query, which are the same in both engines.
fn columns(both: &Both, sql: &str) -> Vec<String> {
    let [memory, paged] = both.answers(sql).map(|(engine, found)| {
        let found = found.unwrap_or_else(|err| panic!("{engine}: {sql}: {err}"));
        found.0
    });
    assert_eq!(memory, paged, "{sql}");
    memory
}

/// Two columns that would have the same name both have the one of their table
/// before it, and no other has.
#[test]
fn the_columns_are_called_as_in_any_other_join() {
    let shop = shop();
    for sql in [
        "SELECT people.name, cities.name FROM people JOIN cities ON city = cities.id",
        "SELECT people.name, cities.id FROM people JOIN cities ON city = cities.id",
        "SELECT * FROM people JOIN cities ON city = cities.id",
        "SELECT * FROM people p JOIN cities c ON city = c.id",
        "SELECT *, 1 AS one FROM people p JOIN cities c ON city = c.id JOIN orders o ON person = p.id",
        "SELECT p.* FROM people p JOIN cities c ON city = c.id",
        "SELECT c.*, p.* FROM people p JOIN cities c ON city = c.id",
        "SELECT p.*, c.name AS x FROM people p JOIN cities c ON city = c.id",
        "SELECT big, COUNT(*), MAX(p.name) FROM people p JOIN cities c ON city = c.id GROUP BY big",
        "SELECT upper(p.name), p.name || c.name FROM people p JOIN cities c ON city = c.id",
        "SELECT p.name, c.name, ROW_NUMBER() OVER (ORDER BY p.id, c.id) FROM people p \
         JOIN cities c ON city = c.id",
    ] {
        let expected = columns(&shop, sql);
        for kind in ["RIGHT JOIN", "FULL JOIN", "RIGHT OUTER JOIN", "FULL OUTER JOIN"] {
            let sql = sql.replacen("JOIN", kind, 1);
            assert_eq!(columns(&shop, &sql), expected, "{sql}");
        }
    }
    assert_eq!(
        columns(
            &shop,
            "SELECT people.name, cities.name FROM people RIGHT JOIN cities ON city = cities.id"
        ),
        ["people.name", "cities.name"]
    );
}

#[test]
fn every_column_of_one_table_may_be_asked_for() {
    let shop = shop();
    assert_eq!(
        shop.rows("SELECT p.* FROM people p RIGHT JOIN cities c ON city = c.id"),
        [
            "1|Ann|1|NULL",
            "2|Bob|2|1",
            "5|Ed|1|2",
            "NULL|NULL|NULL|NULL"
        ]
    );
    assert_eq!(
        shop.rows("SELECT p.*, c.name AS x FROM people p RIGHT JOIN cities c ON city = c.id"),
        [
            "1|Ann|1|NULL|Rio",
            "2|Bob|2|1|Porto",
            "5|Ed|1|2|Rio",
            "NULL|NULL|NULL|NULL|Faro"
        ]
    );
    assert_eq!(
        shop.rows("SELECT c.*, p.id FROM people p FULL JOIN cities c ON city = c.id"),
        [
            "1|Rio|true|1",
            "2|Porto|false|2",
            "NULL|NULL|NULL|3",
            "NULL|NULL|NULL|4",
            "1|Rio|true|5",
            "3|Faro|NULL|NULL"
        ]
    );
    shop.refused(
        "SELECT q.* FROM people p RIGHT JOIN cities c ON city = c.id",
        "Table 'q' not found",
    );
    shop.refused(
        "SELECT id FROM people p RIGHT JOIN cities c ON city = c.id",
        "ambiguous",
    );
}

/// The other parts of a statement read it as they do any join.
#[test]
fn the_rest_of_the_statement_is_as_with_any_join() {
    let shop = shop().with(&[
        "CREATE VIEW homes AS SELECT p.id AS person, c.id AS city, c.name AS name \
         FROM people p FULL JOIN cities c ON p.city = c.id",
    ]);
    assert_eq!(
        shop.rows(
            "SELECT c.name, COUNT(p.id) AS n FROM people p RIGHT JOIN cities c ON city = c.id \
             GROUP BY c.name HAVING COUNT(p.id) < 2 ORDER BY n DESC"
        ),
        ["Porto|1", "Faro|0"]
    );
    assert_eq!(
        shop.rows(
            "SELECT DISTINCT big FROM people p FULL JOIN cities c ON city = c.id \
             ORDER BY big NULLS LAST LIMIT 2 OFFSET 1"
        ),
        ["true", "NULL"]
    );
    assert_eq!(
        shop.rows(
            "SELECT p.id, c.id FROM people p RIGHT JOIN cities c ON city = c.id \
             WHERE c.id IN (SELECT city FROM people WHERE boss IS NULL) OR p.id IS NULL"
        ),
        ["1|1", "5|1", "NULL|3"]
    );
    assert_eq!(
        shop.rows(
            "SELECT c.id, SUM(p.id) OVER (PARTITION BY c.id) FROM people p \
             RIGHT JOIN cities c ON city = c.id WHERE c.id <> 2 ORDER BY c.id, p.id"
        ),
        ["1|6", "1|6", "3|NULL"]
    );
    assert_eq!(
        shop.rows("SELECT person, name FROM homes WHERE city = 1"),
        ["1|Rio", "5|Rio"]
    );
    assert_eq!(
        shop.rows("SELECT person FROM homes WHERE city IS NULL"),
        ["3", "4"]
    );
    assert_eq!(
        shop.rows("SELECT h.name, c.id FROM homes h RIGHT JOIN cities c ON h.city = c.id + 1"),
        ["Porto|1", "Faro|2", "NULL|3"]
    );
    assert_eq!(
        shop.rows(
            "SELECT p.id, (SELECT COUNT(*) FROM orders o RIGHT JOIN cities c ON o.id = c.id \
             WHERE c.id = p.city) FROM people p"
        ),
        ["1|1", "2|1", "3|0", "4|0", "5|1"]
    );
    shop.refused(
        "SELECT p.id FROM people p RIGHT JOIN cities c USING (id)",
        "USING in JOIN; use ON",
    );
    shop.refused(
        "SELECT p.id FROM people p NATURAL FULL JOIN cities c",
        "NATURAL JOIN",
    );
}

/// A part of a condition on `tables`, each of which has `id`, `x` and `y`. One
/// in a few may fail.
fn part(tables: &[&str], rng: &mut Rng) -> String {
    let table = tables[rng.below(tables.len())];
    let column = |rng: &mut Rng| if rng.one_in(2) { "x" } else { "y" };
    let (one, number) = (column(rng), rng.below(4));
    match rng.below(9) {
        0 | 1 => {
            let other = tables[rng.below(tables.len())];
            let second = column(rng);
            format!("{table}.{one} = {other}.{second}")
        }
        2 => format!("{table}.{one} IS NULL"),
        3 => format!("{table}.{one} IS NOT NULL"),
        4 => format!("{table}.{one} > {number}"),
        5 => format!("{table}.id = {}", number + 1),
        6 => format!("{table}.{one} IN ({number}, 1)"),
        7 => format!("({table}.{one} < {number} OR {table}.id IS NULL)"),
        _ => match rng.one_in(2) {
            true => format!("6 / {table}.{one} > {number}"),
            false => format!("{table}.{one} IS DISTINCT FROM {number}"),
        },
    }
}

/// What a `WHERE` says of one table may be tested before the joins, and tells
/// which rows of a table are read. The rows are those of the whole join that it
/// is true for, in their order, and it fails where that does.
#[test]
fn a_where_leaves_out_the_rows_of_the_join_that_it_is_not_true_for() {
    let mut rng = Rng::new(seed(0x5_1647));
    let (mut found_some, mut failed_some) = (0, 0);
    for _ in 0..rounds(12) {
        let mut made = Vec::new();
        for name in ["a", "b", "c"] {
            made.push(format!(
                "CREATE TABLE {name} (id INTEGER PRIMARY KEY, x INTEGER, y INTEGER)"
            ));
            if rng.one_in(2) {
                made.push(format!("CREATE INDEX {name}_x ON {name} (x)"));
            }
            for id in 0..rng.below(7) {
                let mut value = || match rng.one_in(5) {
                    true => "NULL".to_string(),
                    false => rng.below(4).to_string(),
                };
                made.push(format!(
                    "INSERT INTO {name} VALUES ({}, {}, {})",
                    id + 1,
                    value(),
                    value()
                ));
            }
        }
        let made: Vec<&str> = made.iter().map(String::as_str).collect();
        let both = Both::new(&made);
        for _ in 0..25 {
            let kinds = ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"];
            let mut kind = || kinds[rng.below(4)];
            let (first, second) = (kind(), kind());
            let mut parts = |tables: &[&str]| {
                let parts = (0..1 + rng.below(2)).map(|_| part(tables, &mut rng));
                parts.collect::<Vec<String>>().join(" AND ")
            };
            let joined = format!(
                "a {first} b ON {} {second} c ON {}",
                parts(&["a", "b"]),
                parts(&["a", "b", "c"])
            );
            let filter = parts(&["a", "b", "c"]);
            let all = format!("SELECT a.id, b.id, c.id, ({filter}) FROM {joined}");
            let some = format!("SELECT a.id, b.id, c.id FROM {joined} WHERE {filter}");
            let [(_, all), (_, all_paged)] = both.answers(&all);
            assert_eq!(all.is_ok(), all_paged.is_ok(), "{joined}");
            for (engine, found) in both.answers(&some) {
                match (&all, found) {
                    (Ok((_, all)), Ok((_, found))) => {
                        let is_true = |row: &&Vec<_>| row[3] == Some(DataType::Boolean(true));
                        let expected = all.iter().filter(is_true);
                        let expected: Vec<_> = expected.map(|row| row[..3].to_vec()).collect();
                        assert_eq!(found, expected, "{engine}: {some}\n{made:#?}");
                        found_some += 1;
                    }
                    (Err(_), Err(_)) => failed_some += 1,
                    (all, found) => {
                        panic!("{engine}: {some}\n{found:?}\nand not {all:?}\n{made:#?}")
                    }
                }
            }
        }
    }
    assert!(
        found_some > 100 && failed_some > 10,
        "{found_some} {failed_some}"
    );
}
