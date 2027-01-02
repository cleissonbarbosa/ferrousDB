//! Subqueries that read the row of the `SELECT` around them. A database that is
//! kept in pages reads one once, with a plan that is run for each row, and the
//! one in memory as it is written: the two have to give the same.

#[path = "common/both.rs"]
mod both;
mod common;

use both::Both;
use common::{rounds, seed, Rng};
use ferrous_db::{params, Connection, DataType, Database};

fn values(rng: &mut Rng, of: &[&str]) -> String {
    let values: Vec<&str> = of
        .iter()
        .map(|list| {
            let list: Vec<&str> = list.split(' ').collect();
            let at = rng.below(list.len());
            list[at]
        })
        .collect();
    values.join(", ")
}

/// Three tables with few values, so that many rows go together, and at times
/// with indexes of what they are put together by.
fn tables(rng: &mut Rng) -> Both {
    let mut statements = vec![
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER, y INTEGER, s TEXT, r REAL)".to_string(),
        "CREATE TABLE b (id INTEGER PRIMARY KEY, a INTEGER, c INTEGER, n INTEGER, t TEXT, r REAL)"
            .to_string(),
        "CREATE TABLE c (id INTEGER PRIMARY KEY, k INTEGER, m INTEGER NOT NULL, t TEXT)"
            .to_string(),
    ];
    let whole = "NULL 1 2 3 4 5 6 7 8";
    let text = "NULL 'a' 'b' 'c' 'B'";
    let real = "NULL 0.0 1.0 2.5 3.0";
    for (table, most, columns) in [
        ("a", 30, [whole, whole, text, real].as_slice()),
        ("b", 60, &[whole, whole, "NULL 0 1 2 3 4 5 9", text, real]),
        ("c", 20, &[whole, "0 1 2 3 4 5", text]),
    ] {
        for id in 1..=rng.below(most) {
            let values = values(rng, columns);
            statements.push(format!("INSERT INTO {table} VALUES ({id}, {values})"));
        }
    }
    for (name, of) in [
        ("b_a", "b (a)"),
        ("b_a_n", "b (a, n)"),
        ("b_t", "b (t)"),
        ("b_n", "b (n)"),
        ("c_k", "c (k)"),
        ("a_y", "a (y)"),
    ] {
        if rng.below(3) == 0 {
            statements.push(format!("CREATE INDEX {name} ON {of}"));
        }
    }
    if rng.below(3) == 0 {
        statements.push("ANALYZE".to_string());
    }
    let statements: Vec<&str> = statements.iter().map(String::as_str).collect();
    Both::new(&statements)
}

/// A subquery after what it gives, which may have a `LIMIT`.
fn from_where(rng: &mut Rng, with_c: bool, may_fail: bool) -> String {
    let from = match with_c {
        false => "b",
        true => rng.pick(&[
            "b, c",
            "b JOIN c ON c.id = b.c",
            "c JOIN b ON b.c = c.k",
            "b LEFT JOIN c ON c.id = b.c",
            "b LEFT JOIN c ON c.k = b.n AND c.m > 1",
        ]),
    };
    let mut said = vec![match with_c && rng.below(4) == 0 {
        true => rng.pick(&["c.k = o.y", "c.id = o.x AND b.n = o.y", "c.t = o.s"]),
        false => rng.pick(&[
            "b.a = o.id",
            "b.a = o.x",
            "o.x = b.a",
            "o.x = b.a AND b.n > o.y",
            "b.a = o.x AND b.c = o.y",
            "b.t = o.s",
            "b.r = o.r",
            "b.r = o.x",
            "b.n < o.y",
            "b.id = o.x",
            "b.a + 1 = o.x",
            "b.a = o.x + o.y",
            "b.a IS o.x",
            "(b.a = o.x OR b.n = o.y)",
            "b.n IN (o.x, o.y)",
            "b.a BETWEEN o.x AND o.y",
            "b.a = o.x AND o.y > 3",
            "b.a = o.x AND o.y IS NULL",
        ]),
    }];
    for _ in 0..rng.below(3) {
        said.push(match with_c && rng.below(2) == 0 {
            true => rng.pick(&["c.m > 2", "c.id = b.c", "c.t IS NOT NULL"]),
            false => rng.pick(&["b.n > 3", "b.t <> 'b'", "b.id < 30", "b.n = NULL", "1 = 1"]),
        });
    }
    if may_fail && rng.below(3) == 0 {
        let at = rng.below(said.len() + 1);
        said.insert(at, rng.pick(&["100 / b.n > 5", "6 / (o.y - 4) > 0"]));
    }
    format!("FROM {from} WHERE {}", said.join(" AND "))
}

fn scalar(rng: &mut Rng, may_fail: bool) -> String {
    let with_c = rng.below(3) == 0;
    let from = from_where(rng, with_c, may_fail);
    if may_fail && rng.below(4) == 0 {
        let what = rng.pick(&[
            "b.n",
            "SUM(b.n * 2305843009213693952)",
            "MAX(10 / b.n)",
            "MIN(6 / (o.y - 3))",
        ]);
        return format!("(SELECT {what} {from})");
    }
    match rng.below(5) {
        0 => {
            let what = rng.pick(&["b.n", "b.t", "b.id", "o.y", "b.n + o.x", "b.r"]);
            let order = rng.pick(&["", "ORDER BY b.n, b.id", "ORDER BY b.t DESC, b.id"]);
            let limit = rng.pick(&["1", "1 OFFSET 1", "0"]);
            format!("(SELECT {what} {from} {order} LIMIT {limit})")
        }
        _ => {
            let what = rng.pick(&[
                "COUNT(*)",
                "COUNT(*)",
                "COUNT(b.n)",
                "COUNT(DISTINCT b.n)",
                "SUM(b.n)",
                "AVG(b.n)",
                "AVG(b.r)",
                "TOTAL(b.n)",
                "MIN(b.t)",
                "MAX(b.n)",
                "MAX(b.n) + o.x",
                "COUNT(*) + MAX(o.y)",
                "SUM(b.r)",
                "GROUP_CONCAT(b.t)",
            ]);
            format!("(SELECT {what} {from})")
        }
    }
}

fn exists(rng: &mut Rng, may_fail: bool) -> String {
    let with_c = rng.below(3) == 0;
    let from = from_where(rng, with_c, may_fail);
    let what = rng.pick(&["1", "*", "b.n", "b.id"]);
    let more = rng.pick(&["", "", "", " LIMIT 1", " LIMIT 1 OFFSET 1", " ORDER BY b.n"]);
    let not = rng.pick(&["", "NOT "]);
    format!("{not}EXISTS (SELECT {what} {from}{more})")
}

/// What a statement gives, what it says of the rows, and in which order they
/// come.
struct Statement {
    given: String,
    said: String,
    rest: String,
}

impl Statement {
    fn sql(&self) -> String {
        let Statement { given, said, rest } = self;
        format!("SELECT {given} FROM a o{said}{rest}")
    }

    /// The same of the rows that it is for, which another one found.
    fn of_its_rows(&self, both: &Both) -> Option<String> {
        let ids = both
            .memory
            .query(&format!("SELECT o.id FROM a o{}", self.said));
        let mut among = "-1".to_string();
        for id in ids.ok()?.rows.iter().flatten().flatten() {
            among = format!("{among}, {}", id.get_value());
        }
        let (given, rest) = (&self.given, &self.rest);
        Some(format!(
            "SELECT {given} FROM a o WHERE o.id IN ({among}){rest}"
        ))
    }
}

fn statement(rng: &mut Rng, may_fail: bool) -> Statement {
    let mut said = Vec::new();
    for _ in 0..rng.below(4) {
        said.push(match rng.below(7) {
            0 | 1 => exists(rng, may_fail),
            2 => {
                let value = scalar(rng, may_fail);
                // A text is not compared with a number: one that is written
                // is refused.
                let is = match value.contains("SELECT b.t") || value.contains("(b.t)") {
                    true => rng.pick(&["IS NULL", "IS NOT NULL"]),
                    false => rng.pick(&["> 2", "IS NULL", "= o.x", "IS NOT NULL", "< 5"]),
                };
                format!("{value} {is}")
            }
            3 => format!("(o.y > 4 OR {})", exists(rng, may_fail)),
            4 if may_fail => "10 / (o.y - 2) > 1".to_string(),
            5 => "o.x IN (SELECT k FROM c WHERE m > 2)".to_string(),
            _ => rng
                .pick(&["o.y > 3", "o.id < 12", "o.s = 'a'", "o.x = NULL"])
                .to_string(),
        });
    }
    let has_one = said.iter().any(|one| one.contains("SELECT"));
    let mut given = vec![rng
        .pick(&["o.id", "*", "o.*", "o.s, o.id AS number"])
        .to_string()];
    for _ in 0..rng.below(3) + usize::from(!has_one) {
        given.push(match rng.below(5) {
            0 => exists(rng, may_fail),
            1 => format!("{} IS NULL AS other", scalar(rng, may_fail)),
            2 => format!(
                "o.x + {} AS more",
                "(SELECT COUNT(*) FROM b WHERE b.a = o.x)"
            ),
            _ => scalar(rng, may_fail),
        });
    }
    let of_rows = given.len() == 1 && rng.below(4) == 0;
    if of_rows {
        given = vec![rng
            .pick(&["COUNT(*)", "SUM(o.y), COUNT(*)", "MAX(o.s)"])
            .to_string()];
    }
    let said = match said.is_empty() {
        true => String::new(),
        false => format!(" WHERE {}", said.join(" AND ")),
    };
    let order = rng.pick(&[
        "",
        "",
        " ORDER BY o.id DESC",
        " ORDER BY o.y, o.id",
        " ORDER BY 1",
    ]);
    let limit = rng.pick(&["", "", "", " LIMIT 5", " LIMIT 3 OFFSET 2", " LIMIT 0"]);
    Statement {
        given: given.join(", "),
        said,
        rest: match of_rows {
            true => String::new(),
            false => format!("{order}{limit}"),
        },
    }
}

#[test]
fn a_subquery_that_reads_its_row_gives_the_same_planned_once_and_as_it_is_written() {
    let seed = seed(1);
    let mut rng = Rng::new(seed);
    let (mut right, mut wrong) = (0, 0);
    for _ in 0..rounds(8) {
        let both = tables(&mut rng);
        for at in 0..40 {
            let statement = statement(&mut rng, at % 4 == 0);
            let sql = statement.sql();
            let [(_, mut memory), (_, paged)] = both.answers(&sql);
            // The one in memory computes what the statement gives for the rows
            // that a subquery in its WHERE then leaves out as well.
            if memory.is_err() && paged.is_ok() {
                let of_its_rows = statement.of_its_rows(&both).unwrap_or_default();
                let [(_, again), _] = both.answers(&of_its_rows);
                memory = again;
            }
            assert_eq!(memory, paged, "seed {seed}: {sql}");
            match memory {
                Ok(_) => right += 1,
                Err(_) => wrong += 1,
            }
        }
    }
    assert!(right > wrong * 2, "{wrong} of {} fail", right + wrong);
    assert!(wrong > 10, "{wrong} of {} fail", right + wrong);
}

/// The rows of a query as text, one after the other.
fn rows(conn: &Connection, sql: &str) -> String {
    let found = conn.query(sql).unwrap_or_else(|err| panic!("{sql}: {err}"));
    let text = |value: &Option<DataType>| match value {
        Some(value) => value.get_value(),
        None => "NULL".to_string(),
    };
    let rows = found.rows.iter();
    rows.map(|row| row.iter().map(text).collect::<Vec<_>>().join("|"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn people() -> (Database, Connection) {
    let db = Database::in_memory();
    let mut conn = db.connect();
    for sql in [
        "CREATE TABLE people (id INT PRIMARY KEY, name TEXT)",
        "CREATE TABLE notes (id INT PRIMARY KEY, person INT, size INT)",
        "CREATE INDEX notes_person ON notes (person)",
        "INSERT INTO people VALUES (1, 'Ana'), (2, 'Bia'), (3, 'Caio')",
        "INSERT INTO notes VALUES (1, 1, 10), (2, 1, 20), (3, 2, 30)",
    ] {
        conn.execute(sql).unwrap();
    }
    (db, conn)
}

#[test]
fn exists_checks_the_columns_it_selects_and_orders_by_before_writing() {
    let (_, mut conn) = people();
    conn.execute("CREATE TABLE selected (id INT)").unwrap();
    for (subquery, reason) in [
        (
            "NOT EXISTS (SELECT n.missing FROM notes n WHERE n.person = p.id)",
            "missing",
        ),
        (
            "EXISTS (SELECT n.missing FROM notes n WHERE n.person <= p.id)",
            "missing",
        ),
        (
            "EXISTS (SELECT 1 FROM notes n WHERE n.person = p.id ORDER BY n.missing)",
            "missing",
        ),
        (
            "EXISTS (SELECT 1 FROM notes n WHERE n.person = p.id ORDER BY 1 / (n.size - 10))",
            "divides by zero",
        ),
    ] {
        let sql = format!("INSERT INTO selected SELECT p.id FROM people p WHERE {subquery}");
        let err = conn.execute(&sql).unwrap_err().to_string();
        assert!(err.contains(reason), "{sql}: {err}");
        assert_eq!(rows(&conn, "SELECT COUNT(*) FROM selected"), "0");
    }
}

/// How a statement is run is kept by its connection, which is for the database
/// as it was.
#[test]
fn a_subquery_that_reads_its_row_sees_what_changed_since_it_was_run() {
    let (db, mut conn) = people();
    let other = db.connect();
    let count = "SELECT p.name, (SELECT COUNT(*) FROM notes n WHERE n.person = p.id) FROM people p";
    let most = "SELECT p.id FROM people p \
                WHERE (SELECT MAX(n.size) FROM notes n WHERE n.person = p.id) >= 20";
    let check = |conn: &Connection, counts: &str, ids: &str| {
        for _ in 0..3 {
            assert_eq!(rows(conn, count), counts);
            assert_eq!(rows(conn, most), ids);
        }
    };
    check(&conn, "Ana|2 Bia|1 Caio|0", "1 2");
    check(&other, "Ana|2 Bia|1 Caio|0", "1 2");

    conn.execute("INSERT INTO notes VALUES (4, 3, 40)").unwrap();
    check(&conn, "Ana|2 Bia|1 Caio|1", "1 2 3");
    check(&other, "Ana|2 Bia|1 Caio|1", "1 2 3");

    // What an open transaction changed is there for its connection alone.
    conn.begin().unwrap();
    conn.execute("DELETE FROM notes WHERE person = 1").unwrap();
    check(&conn, "Ana|0 Bia|1 Caio|1", "2 3");
    check(&other, "Ana|2 Bia|1 Caio|1", "1 2 3");
    conn.rollback().unwrap();
    check(&conn, "Ana|2 Bia|1 Caio|1", "1 2 3");

    // Its pages are others.
    conn.execute("DROP INDEX notes_person").unwrap();
    check(&conn, "Ana|2 Bia|1 Caio|1", "1 2 3");
    conn.execute("CREATE INDEX notes_all ON notes (person, size)")
        .unwrap();
    check(&conn, "Ana|2 Bia|1 Caio|1", "1 2 3");
    conn.execute("DROP TABLE notes").unwrap();
    let err = conn.query(count).unwrap_err().to_string();
    assert!(err.contains("notes"), "{err}");
    conn.execute("CREATE TABLE notes (size INT, person INT)")
        .unwrap();
    conn.execute("INSERT INTO notes VALUES (5, 2)").unwrap();
    check(&conn, "Ana|0 Bia|1 Caio|0", "");
    check(&other, "Ana|0 Bia|1 Caio|0", "");
}

/// A value is not part of the text of a statement, and another one is asked for
/// each time.
#[test]
fn a_subquery_that_reads_its_row_takes_the_values_of_each_run() {
    let (_, conn) = people();
    let sql = "SELECT p.id FROM people p \
               WHERE EXISTS (SELECT 1 FROM notes n WHERE n.person = p.id AND n.size > ?)";
    let statement = conn.prepare(sql).unwrap();
    for _ in 0..2 {
        for (size, expected) in [(5, 2), (15, 2), (25, 1), (35, 0)] {
            let found = conn.query_with(sql, params![size]).unwrap();
            assert_eq!(found.rows.len(), expected, "{size}");
            let found = statement.query_on(&conn, params![size]).unwrap();
            assert_eq!(found.rows.len(), expected, "{size}, prepared");
        }
    }
}

/// What the time is now is asked each time that the statement is run, also where
/// an index finds the rows by it.
#[test]
fn a_subquery_that_reads_its_row_is_of_the_time_that_it_is_run() {
    for index in ["", "notes (at)", "notes (person, at)"] {
        let (_, mut conn) = people();
        conn.execute("DROP TABLE notes").unwrap();
        conn.execute("CREATE TABLE notes (person INT, at TEXT)")
            .unwrap();
        if !index.is_empty() {
            conn.execute(&format!("CREATE INDEX i ON {index}")).unwrap();
        }
        conn.execute("INSERT INTO notes VALUES (1, DATETIME('now', '+2 seconds')), (2, '2020')")
            .unwrap();
        let sql = "SELECT p.id FROM people p WHERE EXISTS \
                   (SELECT 1 FROM notes n WHERE n.person = p.id AND n.at <= CURRENT_TIMESTAMP)";
        assert_eq!(rows(&conn, sql), "2", "{index}");
        assert_eq!(rows(&conn, sql), "2", "{index}");
        std::thread::sleep(std::time::Duration::from_millis(3100));
        assert_eq!(rows(&conn, sql), "1 2", "{index}");
    }
}

/// A part of a statement is not taken for all of it when it is run again.
#[test]
fn a_part_of_a_statement_is_not_kept_for_all_of_it() {
    let (_, mut conn) = people();
    // So many that the few rows asked for are looked up.
    let more: Vec<String> = (4..2000).map(|id| format!("({id}, 'x')")).collect();
    conn.execute(&format!("INSERT INTO people VALUES {}", more.join(", ")))
        .unwrap();
    let more: Vec<String> = (4..2000).map(|id| format!("({id}, {id}, 1)")).collect();
    conn.execute(&format!("INSERT INTO notes VALUES {}", more.join(", ")))
        .unwrap();
    let with_notes = "SELECT p.id FROM people p WHERE p.id < 4 \
                      AND EXISTS (SELECT 1 FROM notes n WHERE n.person = p.id)";
    let noted = "SELECT p.id FROM people p WHERE p.id IN (SELECT person FROM notes WHERE id < 4)";
    for part in [with_notes, noted] {
        for (sql, expected) in [
            (format!("{part} UNION ALL SELECT 99"), "1 2 99"),
            (format!("SELECT 99 UNION ALL {part}"), "99 1 2"),
            (format!("{part} EXCEPT SELECT 1"), "2"),
            (format!("SELECT COUNT(*) FROM ({part}) x"), "2"),
            (format!("WITH x AS ({part}) SELECT MAX(id) FROM x"), "2"),
            (
                format!("SELECT id FROM people WHERE id < 4 AND id NOT IN ({part})"),
                "3",
            ),
            (format!("SELECT (SELECT COUNT(*) FROM ({part}) x)"), "2"),
            (format!("{part} UNION ALL {part}"), "1 2 1 2"),
        ] {
            for time in 1..=3 {
                assert_eq!(rows(&conn, &sql), expected, "{sql}, time {time}");
            }
        }
    }
}
