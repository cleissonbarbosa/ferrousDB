//! A view makes no more rows than what reads it wants. The result is that of a
//! table with all the rows of the view, and a view that fails still does.

mod common;

use common::{rounds, run_all, seed, Rng};
use ferrous_db::{params, DataType, FerrousDB, Table};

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

type Rows = Vec<Vec<Option<DataType>>>;

/// What a query gives, with the names of its columns, or what it fails with.
fn answer(db: &FerrousDB, sql: &str) -> Result<(Vec<String>, Rows), String> {
    match db.query(sql) {
        Ok(result) => Ok((result.columns, result.rows)),
        Err(err) => Err(err.to_string()),
    }
}

const ZERO: &str = "Evaluation error: 10 / 0 divides by zero";

/// Rows of `a`, of which some have nothing to divide by, and of `b`, which
/// point to them.
fn ratios() -> FerrousDB {
    db(&[
        "CREATE TABLE a (id INT, n INT)",
        "CREATE TABLE b (id INT, a INT, ok BOOLEAN)",
        "INSERT INTO a VALUES (1, 5), (2, 0), (3, 0), (NULL, 0)",
        "INSERT INTO b VALUES (10, 1, true), (11, 2, false), (12, 1, NULL)",
        "CREATE VIEW plain AS SELECT id, n FROM a",
        "CREATE VIEW ratio AS SELECT id, n, 10 / n AS r FROM a",
        "CREATE VIEW ordered AS SELECT id, n FROM a ORDER BY 10 / n",
        "CREATE VIEW tested AS SELECT id, n FROM a WHERE 10 / n > 1",
        "CREATE VIEW guarded AS SELECT id, n FROM a WHERE n <> 0 AND 10 / n > 1",
        "CREATE VIEW unsure AS SELECT id, n FROM a WHERE id > 0 AND 10 / n > 1",
        "CREATE VIEW joined AS SELECT b.id, b.ok FROM b JOIN a ON b.a = 10 / a.n",
        "CREATE VIEW grouped AS SELECT n, COUNT(10 / n) AS c FROM a GROUP BY n",
        "CREATE VIEW keyed AS SELECT 10 / n AS k, COUNT(*) AS c FROM a GROUP BY 10 / n",
        "CREATE VIEW parted AS SELECT n, COUNT(*) AS c FROM a GROUP BY n, 10 / n",
        "CREATE VIEW held AS SELECT n, COUNT(*) AS c FROM a GROUP BY n HAVING 10 / n > 1",
        "CREATE VIEW totals AS SELECT id, SUM(n) AS t FROM a GROUP BY id",
        "CREATE VIEW above AS SELECT * FROM ratio",
    ])
}

#[test]
fn a_view_that_fails_for_some_row_fails_whatever_is_asked_of_it() {
    let mut plain = ratios();
    run_all(&mut plain, &["CREATE INDEX ON b (id)"]);
    let mut indexed = plain.clone();
    run_all(
        &mut indexed,
        &["CREATE INDEX ON a (id)", "CREATE INDEX ON a (n)"],
    );
    for db in [&plain, &indexed] {
        for sql in [
            "SELECT * FROM ratio WHERE id = 1",
            "SELECT id FROM ratio WHERE n = 5",
            "SELECT id FROM ratio WHERE r = 2",
            "SELECT id FROM ratio WHERE id = 99",
            "SELECT COUNT(*) FROM ratio",
            "SELECT id FROM ratio LIMIT 1",
            "SELECT id FROM ratio LIMIT 0",
            "SELECT id FROM above WHERE id = 1",
            "SELECT id FROM above LIMIT 1",
            "SELECT b.id FROM b JOIN ratio r ON r.id = b.a WHERE b.id = 10",
            "SELECT b.id FROM b JOIN above r ON r.id = b.a AND r.id = 1",
            "SELECT b.id FROM b LEFT JOIN ratio r ON r.id = b.a WHERE b.id = 99",
            "SELECT b.id FROM ratio r JOIN b ON r.id = b.a WHERE b.id = 10",
            "SELECT id FROM ordered WHERE id = 1",
            "SELECT id FROM ordered LIMIT 1",
            "SELECT id FROM tested WHERE id = 1",
            "SELECT id FROM tested WHERE n <> 0",
            "SELECT id FROM tested LIMIT 1",
            "SELECT id FROM unsure WHERE id = 1",
            "SELECT id FROM joined WHERE ok",
            "SELECT id FROM joined WHERE id = 10",
            "SELECT id FROM joined LIMIT 1",
            "SELECT c FROM grouped WHERE n = 5",
            "SELECT n FROM grouped WHERE n = 5",
            "SELECT c FROM keyed WHERE k = 2",
            "SELECT c FROM parted WHERE n = 5",
            "SELECT c FROM held WHERE n = 5",
            "SELECT b.id FROM b CROSS JOIN plain p WHERE p.id = 1 AND 10 / p.n > 1",
            "SELECT b.id FROM b JOIN plain p ON 10 / p.n = b.a WHERE p.id = 1",
            "SELECT a.id FROM a JOIN plain p ON 10 / a.n > 0 AND p.id = 99",
            "SELECT a.id FROM a LEFT JOIN plain p ON 10 / a.n > 0 AND p.id = 99",
            "SELECT b.id FROM a JOIN b ON b.a = a.id WHERE 10 / a.n > 0 LIMIT 1",
            "SELECT b.id FROM a JOIN b ON b.a + 1 = 10 / a.n LIMIT 1",
            "SELECT b.id FROM plain p JOIN b ON b.a = p.id WHERE 10 / p.n > 0 LIMIT 1",
            "SELECT id FROM plain WHERE id = 1 AND 10 / n > 1",
            "SELECT id FROM plain WHERE 10 / n > 1 AND id = 1",
        ] {
            let err = db.query(sql).map(|found| found.rows).unwrap_err();
            assert_eq!(err.to_string(), ZERO, "{sql}");
        }
        for (sql, expected) in [
            ("SELECT * FROM guarded WHERE id = 1", &["1|5"] as &[&str]),
            ("SELECT * FROM guarded WHERE id = 2", &[]),
            (
                "SELECT b.id FROM b JOIN plain p ON p.id = b.a WHERE p.n <> 0 AND 10 / p.n = 2",
                &["10", "12"],
            ),
            ("SELECT n FROM plain WHERE n <> 0 AND 10 / n > 1", &["5"]),
            ("SELECT t FROM totals WHERE id = 1", &["5"]),
        ] {
            assert_eq!(rows(db, sql), expected, "{sql}");
        }
    }

    // A total that does not fit is of a row that nobody asked for.
    let mut db = plain;
    let most = i64::MAX;
    run_all(
        &mut db,
        &[&format!("INSERT INTO a VALUES (7, {most}), (7, {most})")],
    );
    let err = db.query("SELECT t FROM totals WHERE id = 1").unwrap_err();
    assert!(err.to_string().contains("does not fit an INTEGER"), "{err}");
    run_all(&mut db, &["DELETE FROM a WHERE id = 7"]);
    assert_eq!(rows(&db, "SELECT t FROM totals WHERE id = 1"), ["5"]);
}

#[test]
fn every_kind_of_view_gives_the_rows_that_are_asked_for() {
    let mut db = db(&[
        "CREATE TABLE people (id INT, name TEXT, town TEXT, age INT)",
        "CREATE TABLE towns (name TEXT, big BOOLEAN)",
        "INSERT INTO people VALUES (1, 'Ann', 'Rio', 30), (2, 'Bob', 'Faro', 17), \
         (3, 'Cy', NULL, 40), (4, 'Di', 'Rio', NULL), (5, 'Ed', 'Nowhere', 17)",
        "INSERT INTO towns VALUES ('Rio', true), ('Faro', false), ('Porto', NULL)",
        "CREATE VIEW who (id, called, place, kind) AS SELECT id, UPPER(name), town, \
         CASE WHEN age >= 18 THEN 'adult' WHEN age < 18 THEN 'child' END FROM people",
        "CREATE VIEW homes AS SELECT w.called, w.kind, t.name AS town, \
         COALESCE(t.big, false) AS big FROM who w LEFT JOIN towns t ON t.name = w.place",
        "CREATE VIEW ages AS SELECT DISTINCT age, age IS NULL AS secret FROM people",
        "CREATE VIEW oldest AS SELECT name, age FROM people ORDER BY age DESC, name",
        "CREATE VIEW two AS SELECT name, age FROM people ORDER BY age DESC, name LIMIT 2",
        "CREATE VIEW later AS SELECT name, age FROM people ORDER BY age DESC, name OFFSET 2",
        "CREATE VIEW by_town AS SELECT town, COUNT(*) AS n, MIN(name) AS low, MAX(age) AS top \
         FROM people GROUP BY town HAVING COUNT(*) < 9",
        "CREATE VIEW counted AS SELECT COUNT(*) AS n, 'all' AS what FROM people",
        "CREATE VIEW one AS SELECT 1 AS a, 'x' AS b",
    ]);
    let cases: [(&str, &[&str]); 53] = [
        ("SELECT * FROM who WHERE id = 1", &["1|ANN|Rio|adult"]),
        (
            "SELECT id FROM who WHERE kind = 'child' AND called > 'C'",
            &["5"],
        ),
        ("SELECT id FROM who WHERE kind IS NULL", &["4"]),
        ("SELECT id FROM who WHERE NOT kind = 'child'", &["1", "3"]),
        (
            "SELECT kind, COUNT(*) FROM who WHERE id < 5 GROUP BY kind ORDER BY kind",
            &["NULL|1", "adult|2", "child|1"],
        ),
        ("SELECT COUNT(*) FROM who", &["5"]),
        (
            "SELECT COUNT(place), MAX(called) FROM who WHERE id > 2",
            &["2|ED"],
        ),
        ("SELECT called, called FROM who WHERE id = 2", &["BOB|BOB"]),
        ("SELECT kind, id FROM who WHERE id = 2", &["child|2"]),
        ("SELECT id FROM who LIMIT 2 OFFSET 1", &["2", "3"]),
        ("SELECT id FROM who LIMIT 0", &[]),
        ("SELECT id FROM who WHERE id > 1 LIMIT 1", &["2"]),
        ("SELECT id FROM who ORDER BY called DESC LIMIT 1", &["5"]),
        (
            "SELECT DISTINCT kind FROM who LIMIT 3",
            &["adult", "child", "NULL"],
        ),
        (
            "SELECT kind, COUNT(*) FROM who GROUP BY kind LIMIT 1",
            &["adult|2"],
        ),
        ("SELECT COUNT(*) FROM who LIMIT 1", &["5"]),
        ("SELECT id FROM who WHERE id * 1 = 3 LIMIT 1", &["3"]),
        (
            "SELECT w.id, t.big FROM who w JOIN towns t ON t.name = w.place LIMIT 3",
            &["1|true", "2|false", "4|true"],
        ),
        (
            "SELECT w.id, t.name FROM who w JOIN towns t ON t.name < w.place LIMIT 1 OFFSET 2",
            &["4|Faro"],
        ),
        (
            "SELECT w.id, o.name FROM towns t JOIN who w ON w.place = t.name \
             JOIN towns o ON o.name > w.place LIMIT 1",
            &["2|Rio"],
        ),
        (
            "SELECT kind, place, called, id FROM who WHERE id = 2",
            &["child|Faro|BOB|2"],
        ),
        (
            "SELECT * FROM homes WHERE town = 'Rio'",
            &["ANN|adult|Rio|true", "DI|NULL|Rio|true"],
        ),
        (
            "SELECT called FROM homes WHERE town IS NULL AND kind = 'adult'",
            &["CY"],
        ),
        (
            "SELECT called FROM homes WHERE NOT big",
            &["BOB", "CY", "ED"],
        ),
        ("SELECT called FROM homes LIMIT 1 OFFSET 4", &["ED"]),
        ("SELECT * FROM ages WHERE age = 17", &["17|false"]),
        ("SELECT age FROM ages WHERE secret", &["NULL"]),
        (
            "SELECT secret FROM ages",
            &["false", "false", "false", "true"],
        ),
        ("SELECT age FROM ages LIMIT 2", &["30", "17"]),
        (
            "SELECT name FROM oldest WHERE age < 40",
            &["Ann", "Bob", "Ed"],
        ),
        ("SELECT age FROM oldest LIMIT 2", &["40", "30"]),
        ("SELECT name FROM two WHERE age < 40", &["Ann"]),
        ("SELECT name FROM two WHERE age = 17", &[]),
        ("SELECT name FROM later WHERE age = 17", &["Bob", "Ed"]),
        ("SELECT name FROM later WHERE age > 17", &[]),
        ("SELECT name FROM later LIMIT 1", &["Bob"]),
        ("SELECT name FROM two LIMIT 9", &["Cy", "Ann"]),
        ("SELECT name FROM two LIMIT 1", &["Cy"]),
        ("SELECT name FROM two LIMIT 1 OFFSET 1", &["Ann"]),
        (
            "SELECT * FROM by_town WHERE town = 'Rio'",
            &["Rio|2|Ann|30"],
        ),
        ("SELECT n, top FROM by_town WHERE town IS NULL", &["1|40"]),
        ("SELECT town FROM by_town WHERE n = 2", &["Rio"]),
        (
            "SELECT town FROM by_town WHERE low > 'B' AND town > 'A'",
            &["Faro", "Nowhere"],
        ),
        ("SELECT n FROM by_town LIMIT 2", &["2", "1"]),
        ("SELECT n FROM counted WHERE n = 5", &["5"]),
        ("SELECT n FROM counted WHERE n = 4", &[]),
        ("SELECT n FROM counted WHERE what = 'all'", &["5"]),
        ("SELECT n FROM counted WHERE what = 'some'", &[]),
        ("SELECT b FROM one WHERE a = 1", &["x"]),
        ("SELECT b FROM one WHERE a = 2", &[]),
        (
            "SELECT t.name, w.id FROM towns t LEFT JOIN who w ON w.place = t.name \
             WHERE w.kind IS NULL",
            &["Rio|4", "Porto|NULL"],
        ),
        (
            "SELECT t.name, w.id FROM towns t LEFT JOIN who w ON w.place = t.name AND w.id = 1",
            &["Rio|1", "Faro|NULL", "Porto|NULL"],
        ),
        (
            "SELECT w.id, t.n FROM towns o JOIN who w ON w.place = o.name \
             LEFT JOIN by_town t ON t.town = w.place AND t.n > 1 WHERE o.big IS NOT NULL",
            &["1|2", "4|2", "2|NULL"],
        ),
    ];
    for indexed in [false, true] {
        if indexed {
            run_all(
                &mut db,
                &[
                    "CREATE INDEX ON people (id)",
                    "CREATE INDEX ON people (town)",
                    "CREATE INDEX ON people (age)",
                    "CREATE INDEX ON towns (name)",
                ],
            );
        }
        for (sql, expected) in cases {
            assert_eq!(rows(&db, sql), expected, "{sql}");
        }
        // Reading less of it once takes nothing from it.
        assert_eq!(db.view_table("who").unwrap().rows.len(), 5);
        assert_eq!(rows(&db, "SELECT * FROM who").len(), 5);
    }
}

#[test]
fn what_is_the_same_in_a_statement_is_so_in_its_views() {
    let mut db = db(&[
        "CREATE TABLE t (id INT)",
        "INSERT INTO t VALUES (1), (2), (3)",
        "CREATE VIEW stamped AS SELECT id, CURRENT_TIMESTAMP AS moment FROM t",
        "CREATE VIEW token AS SELECT id, HEX(RANDOMBLOB(16)) AS code FROM t",
    ]);
    for _ in 0..200 {
        let same = "SELECT COUNT(*) FROM stamped a JOIN stamped b ON b.moment = a.moment \
                    WHERE a.moment = CURRENT_TIMESTAMP AND b.moment <= CURRENT_TIMESTAMP";
        assert_eq!(rows(&db, same), ["9"]);
    }
    // Each row has one of its own, which is made once.
    let mut codes = rows(&db, "SELECT code FROM token WHERE LENGTH(code) = 32");
    codes.dedup();
    assert_eq!(codes.len(), 3);
    let twice = "SELECT COUNT(*) FROM token WHERE code = code AND code LIKE code";
    assert_eq!(rows(&db, twice), ["3"]);
    let sql = "SELECT id FROM stamped WHERE id = ? AND moment > ?";
    let found = db.query_with(sql, params![2, ""]).unwrap();
    assert_eq!(found.rows, [[Some(DataType::Integer(2))]]);

    // So are the rows there are in a transaction.
    run_all(
        &mut db,
        &[
            "BEGIN",
            "INSERT INTO t VALUES (4)",
            "DELETE FROM t WHERE id = 2",
        ],
    );
    let some = "SELECT id FROM stamped WHERE id IN (2, 4)";
    assert_eq!(rows(&db, some), ["4"]);
    run_all(&mut db, &["ROLLBACK"]);
    assert_eq!(rows(&db, some), ["2"]);
}

/// Expressions of a source, `{}`. The last ones may fail.
const NUMBERS: [&str; 12] = [
    "{}.id",
    "{}.k",
    "{}.n",
    "{}.k",
    "{}.id",
    "COALESCE({}.k, 1)",
    "COALESCE({}.n, {}.id)",
    "CASE WHEN {}.s = 'a' THEN {}.k ELSE {}.n END",
    "LENGTH({}.s)",
    "NULLIF({}.k, 2)",
    "{}.k + 1",
    "10 / {}.n",
];

const TEXTS: [&str; 8] = [
    "{}.s",
    "{}.s",
    "{}.s",
    "UPPER({}.s)",
    "SUBSTR({}.s, 1, 1)",
    "COALESCE({}.s, 'b')",
    "CASE {}.k WHEN 1 THEN 'a' WHEN 2 THEN {}.s END",
    "CAST({}.k AS TEXT)",
];

/// Parts of a condition.
const PARTS: [&str; 24] = [
    "{}.k = 1",
    "{}.k = 2",
    "{}.id = 3",
    "{}.k IN (0, 2)",
    "{}.k NOT IN (0, NULL)",
    "{}.s = 'a'",
    "{}.s IN ('a', 'b', NULL)",
    "{}.s LIKE 'a%'",
    "{}.s IS NULL",
    "{}.n IS NOT NULL",
    "{}.n <> 0",
    "{}.n > 1",
    "{}.k = {}.n",
    "{}.n BETWEEN 1 AND 2",
    "({}.k = 1 OR {}.s = 'b')",
    "NOT ({}.k = 1 AND {}.n > 0)",
    "COALESCE({}.n, 0) = 0",
    "LENGTH({}.s) = 1",
    "{}.n = 2.0",
    "{}.id < 5",
    "1 = 1",
    "10 / {}.n > 2",
    "{}.k * 2 = {}.n",
    "{}.s = {}.s",
];

/// Parts of a condition of two sources, `{}` and `[]`.
const BOTH: [&str; 14] = [
    "{}.k = [].k",
    "{}.k = [].k",
    "{}.id = [].k",
    "{}.id = [].id",
    "{}.s = [].s",
    "{}.n = [].id",
    "{}.k = [].k AND {}.s = 'a'",
    "{}.k = [].k AND [].n > 0",
    "{}.id = [].id AND {}.n IS NULL",
    "{}.k < [].k",
    "({}.k = [].k OR {}.s = [].s)",
    "{}.k = 1 AND [].k = 1",
    "10 / {}.n = [].k",
    "{}.k = [].k AND 10 / [].n > 0",
];

/// A text with the names of what it is of.
fn of(text: &str, name: &str, other: &str) -> String {
    text.replace("{}", name).replace("[]", other)
}

fn some_of(texts: &[&str], name: &str, rng: &mut Rng) -> String {
    of(rng.pick(texts), name, name)
}

/// Up to `most` parts of a condition, few of which fail.
fn parts_of(texts: &[&str], names: &[&str], most: usize, rng: &mut Rng) -> Vec<String> {
    let mut parts = Vec::new();
    for _ in 0..rng.below(most + 1) {
        let text = rng.pick(texts);
        if !text.contains("10 /") || rng.one_in(2) {
            let (name, other) = (rng.pick(names), rng.pick(names));
            parts.push(of(text, name, other));
        }
    }
    parts
}

/// A `FROM` of some of the relations, and the names that they have in it.
fn from(relations: &[String], rng: &mut Rng) -> (String, Vec<&'static str>) {
    const NAMES: [&str; 3] = ["x", "y", "z"];
    let count = [1, 1, 2, 2, 3][rng.below(5)];
    let mut text = String::new();
    for (at, name) in NAMES.into_iter().enumerate().take(count) {
        // The last ones are views, and views of others.
        let last = relations.len() - 1;
        let relation = &relations[match rng.one_in(3) {
            true => rng.below(last + 1),
            false => last - rng.below(last.min(4) + 1),
        }];
        if at == 0 {
            text = format!("FROM {relation} {name}");
            continue;
        }
        const KINDS: [&str; 6] = ["JOIN", "JOIN", "LEFT JOIN", "LEFT JOIN", "CROSS JOIN", ","];
        let kind = rng.pick(&KINDS);
        text += &format!(" {kind} {relation} {name}");
        if ["CROSS JOIN", ","].contains(&kind) {
            continue;
        }
        let mut on = rng.pick(&BOTH);
        if on.contains("10 /") && !rng.one_in(3) {
            on = BOTH[0];
        }
        let other = NAMES[rng.below(at)];
        let (one, other) = match rng.one_in(2) {
            true => (name, other),
            false => (other, name),
        };
        text += &format!(" ON {}", of(on, one, other));
        if rng.one_in(4) {
            text += &format!(" AND {}", some_of(&PARTS[..20], name, rng));
        }
    }
    (text, NAMES[..count].to_vec())
}

fn where_of(names: &[&str], rng: &mut Rng) -> String {
    let mut parts = parts_of(&PARTS, names, 3, rng);
    if names.len() > 1 && rng.one_in(4) {
        parts.extend(parts_of(&BOTH, names, 1, rng));
    }
    match parts.is_empty() {
        true => String::new(),
        false => format!(" WHERE {}", parts.join(" AND ")),
    }
}

/// A `SELECT` of two numbers, a text and a number, most of which never fail.
fn view(relations: &[String], rng: &mut Rng) -> String {
    let (from, names) = from(relations, rng);
    let condition = match rng.one_in(3) {
        true => String::new(),
        false => where_of(&names, rng),
    };
    let may_fail = rng.one_in(3);
    let number = |rng: &mut Rng| {
        let of = match may_fail {
            true => &NUMBERS[9..],
            false => &NUMBERS[..10],
        };
        some_of(of, rng.pick(&names), rng)
    };
    let text = |rng: &mut Rng| {
        let of = if may_fail { &TEXTS[..] } else { &TEXTS[..7] };
        some_of(of, rng.pick(&names), rng)
    };
    if rng.one_in(4) {
        let (key, word) = (number(rng), text(rng));
        let all = ["COUNT(*)", "MIN({})", "MAX({})", "COUNT({})", "SUM({})"];
        let first = rng.pick(&all).replace("{}", &number(rng));
        let last = rng.pick(&all[..4]).replace("{}", &number(rng));
        let grouped = format!("{from}{condition}");
        return match rng.below(4) {
            0 => format!("SELECT {first}, {key}, {word}, {last} {grouped} GROUP BY {key}, {word}"),
            1 => format!("SELECT {first}, {key}, MAX({word}), {last} {grouped} GROUP BY {key}"),
            2 => format!(
                "SELECT {key}, {first}, {word}, {last} {grouped} GROUP BY 1, 3 \
                 HAVING COUNT(*) > 1 ORDER BY 2 DESC"
            ),
            _ => format!("SELECT {first}, {last}, MIN({word}), COUNT(*) {grouped}"),
        };
    }
    let distinct = if rng.one_in(5) { "DISTINCT " } else { "" };
    let (id, k, s, n) = (number(rng), number(rng), text(rng), number(rng));
    let mut sql = format!("SELECT {distinct}{id}, {k}, {s}, {n} {from}{condition}");
    if rng.one_in(3) {
        sql += &format!(" ORDER BY {}, 1 DESC", 2 + rng.below(3));
    }
    if rng.one_in(8) {
        sql += &format!(" LIMIT {}", rng.below(6));
        if rng.one_in(2) {
            sql += &format!(" OFFSET {}", rng.below(3));
        }
    }
    sql
}

/// A `SELECT` of anything.
fn select(relations: &[String], rng: &mut Rng) -> String {
    let (from, names) = from(relations, rng);
    let condition = where_of(&names, rng);
    let name = rng.pick(&names);
    let (number, text) = (some_of(&NUMBERS, name, rng), some_of(&TEXTS, name, rng));
    let mut sql = match rng.below(7) {
        0 => format!("SELECT * {from}{condition}"),
        1 => format!("SELECT COUNT(*) {from}{condition}"),
        2 => format!("SELECT DISTINCT {text} {from}{condition}"),
        3 => format!(
            "SELECT {name}.s, COUNT(*), MAX({number}) {from}{condition} GROUP BY {name}.s \
             HAVING COUNT(*) > {}",
            rng.below(3)
        ),
        4 => format!("SELECT {name}.s, {name}.k {from}{condition}"),
        5 => format!("SELECT {name}.n, {name}.n, 'x' {from}{condition}"),
        _ => format!("SELECT {number}, {text} {from}{condition}"),
    };
    if rng.one_in(4) {
        sql += " ORDER BY 1 DESC";
    }
    if rng.one_in(3) {
        sql += &format!(" LIMIT {}", rng.below(5));
        if rng.one_in(3) {
            sql += &format!(" OFFSET {}", rng.below(3));
        }
    }
    sql
}

/// A table of the given name with a few random rows: a key, a text and a
/// number that in some tables is never 0.
fn fill(db: &mut FerrousDB, table: &str, rng: &mut Rng) {
    let create = format!("CREATE TABLE {table} (id INT, k INT, s TEXT, n INT)");
    run_all(db, &[&create]);
    let insert = format!("INSERT INTO {table} VALUES (?, ?, ?, ?)");
    let least = i64::from(rng.one_in(2));
    for id in 0..(2 + rng.below(7)) as i64 {
        let k = (!rng.one_in(5)).then(|| rng.below(3) as i64);
        let s = (!rng.one_in(5)).then(|| rng.pick(&["", "a", "b", "ab"]));
        let n = (!rng.one_in(6)).then(|| rng.below(4) as i64 + least);
        db.execute_with(&insert, params![id, k, s, n]).unwrap();
    }
}

/// Reading a view gives what reading a table with its rows does.
#[test]
fn a_view_is_read_as_a_table_of_its_rows_whatever_is_left_out() {
    let mut rng = Rng::new(seed(0x71e3));
    let (mut found_some, mut failed_some, mut views_failed) = (0, 0, 0);
    for _ in 0..rounds(40) {
        let mut plain = FerrousDB::in_memory();
        let mut relations = Vec::new();
        for table in ["t", "u"] {
            fill(&mut plain, table, &mut rng);
            relations.push(table.to_string());
        }
        // The same with a table for each view. Those that fail have none.
        let mut stored = plain.clone();
        for at in 0..1 + rng.below(6) {
            let name = format!("v{at}");
            let query = view(&relations, &mut rng);
            let create = format!("CREATE VIEW {name} (id, k, s, n) AS {query}");
            // Some fail without any row, as by what a view of none gives.
            if plain.execute(&create).is_err() {
                continue;
            }
            relations.push(name.clone());
            match stored.query(&query) {
                Ok(result) => {
                    let schema = plain.view_columns(&name).unwrap();
                    let mut table = Table::new(name.clone(), schema);
                    for values in result.rows {
                        table.add_row(values).unwrap();
                    }
                    stored.tables.insert(name, table);
                }
                Err(_) => views_failed += 1,
            }
        }
        let mut indexed = plain.clone();
        run_all(
            &mut indexed,
            &[
                "CREATE INDEX ON t (k)",
                "CREATE INDEX ON t (id)",
                "CREATE INDEX t_s ON t USING HASH (s)",
                "CREATE INDEX ON u (k)",
                "CREATE INDEX ON u (s)",
                "CREATE INDEX ON u (n)",
            ],
        );
        for name in &relations {
            let sql = format!("SELECT * FROM {name}");
            let expected = answer(&stored, &sql).map_err(|_| ());
            for db in [&plain, &indexed] {
                let found = answer(db, &sql).map_err(|_| ());
                assert_eq!(found, expected, "{name}: {:?}", db.views);
                if let Some(view) = db.views.get(name) {
                    let table = db.view_table(name).map_err(|_| ());
                    let rows = table.map(|table| table.rows.into_iter().map(|row| row.values));
                    let rows = rows.map(|rows| rows.collect::<Vec<_>>());
                    assert_eq!(rows, expected.clone().map(|(_, rows)| rows), "{view:?}");
                }
            }
        }
        for _ in 0..25 {
            let sql = select(&relations, &mut rng);
            let expected = answer(&stored, &sql);
            for db in [&plain, &indexed] {
                match (&expected, answer(db, &sql)) {
                    (Ok(expected), Ok(found)) => {
                        assert_eq!(found, *expected, "{sql}: {:?}", db.views);
                        found_some += usize::from(!found.1.is_empty());
                    }
                    (Err(expected), Err(found)) => {
                        // A view that fails is not there.
                        if !expected.contains("not found") {
                            assert_eq!(found, *expected, "{sql}: {:?}", db.views);
                        }
                        failed_some += 1;
                    }
                    (expected, found) => {
                        panic!("{sql}: {found:?} and not {expected:?}: {:?}", db.views)
                    }
                }
            }
        }
    }
    // All of it happens often enough to tell.
    assert!(
        found_some > 300 && failed_some > 40 && views_failed > 1,
        "{found_some} {failed_some} {views_failed}"
    );
}

#[test]
fn rows_that_are_not_wanted_of_a_view_are_not_made() {
    let count: i64 = 2_000;
    let list = |text: &dyn Fn(i64) -> String| {
        let rows: Vec<String> = (0..count).map(text).collect();
        rows.join(", ")
    };
    let mut db = db(&[
        "CREATE TABLE t (id INT, u INT)",
        "CREATE TABLE u (id INT, name TEXT)",
        "CREATE TABLE few (id INT, t INT, g TEXT)",
        &format!(
            "INSERT INTO t VALUES {}",
            list(&|id| format!("({id}, {})", count - id))
        ),
        &format!(
            "INSERT INTO u VALUES {}",
            list(&|id| format!("({id}, 'n{id}')"))
        ),
        "INSERT INTO few VALUES (1, 7, 'a'), (2, 9, 'a'), (3, 7, 'b')",
        // All of these have 4 million rows before anything is left out.
        "CREATE VIEW pairs AS SELECT t.id, u.name, u.id AS other FROM t CROSS JOIN u",
        "CREATE VIEW again AS SELECT * FROM pairs ORDER BY name",
        "CREATE VIEW once AS SELECT DISTINCT id, name FROM pairs",
        "CREATE VIEW counts AS SELECT id, COUNT(*) AS n FROM pairs GROUP BY id",
    ]);
    let started = std::time::Instant::now();
    let cases: [(&str, &[&str]); 12] = [
        (
            "SELECT * FROM pairs WHERE id = 7 AND name = 'n3'",
            &["7|n3|3"],
        ),
        (
            "SELECT id FROM again WHERE name IN ('n3', 'n4') AND id = 7",
            &["7", "7"],
        ),
        ("SELECT * FROM once WHERE name = 'n3' AND id = 7", &["7|n3"]),
        ("SELECT * FROM counts WHERE id = 7", &["7|2000"]),
        (
            "SELECT f.g, p.name FROM few f JOIN pairs p ON p.id = f.t AND p.name = 'n3'",
            &["a|n3", "a|n3", "b|n3"],
        ),
        (
            "SELECT f.g, p.name FROM few f LEFT JOIN pairs p ON p.id = f.t AND p.name = 'n3' \
             WHERE f.id = 1",
            &["a|n3"],
        ),
        (
            "SELECT f.id, c.n FROM few f JOIN counts c ON c.id = f.t WHERE f.g = 'a'",
            &["1|2000", "2|2000"],
        ),
        (
            "SELECT f.id, c.n FROM counts c JOIN few f ON c.id = f.t WHERE f.g = 'a'",
            &["1|2000", "2|2000"],
        ),
        ("SELECT id, other FROM pairs LIMIT 2", &["0|0", "0|1"]),
        ("SELECT other FROM pairs LIMIT 1 OFFSET 2001", &["1"]),
        (
            "SELECT COUNT(*) FROM few f JOIN pairs p ON p.other = f.t AND p.id = f.id \
             WHERE f.g = 'b'",
            &["1"],
        ),
        ("SELECT t.id, u.name FROM t CROSS JOIN u LIMIT 1", &["0|n0"]),
    ];
    for round in 0..6 {
        if round == 3 {
            run_all(
                &mut db,
                &["CREATE INDEX ON t (id)", "CREATE INDEX ON u (name)"],
            );
        }
        for (sql, expected) in cases {
            assert_eq!(rows(&db, sql), expected, "{sql}");
        }
    }
    let seconds = started.elapsed().as_secs();
    assert!(seconds < 20, "{seconds} s");
}
