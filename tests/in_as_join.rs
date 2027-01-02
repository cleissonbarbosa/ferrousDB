//! The rows that an `IN (SELECT ...)` has, which a database in pages may read
//! as a join of both. The one in memory makes a list of what the subquery gives,
//! as it is written: both give the same.

#[path = "common/both.rs"]
mod both;
mod common;

use both::Both;
use common::{rounds, seed, Rng};

/// `a`, whose rows are asked for, `b` with some rows of it each, and `c` with
/// some of `b`. They have columns with the same names, and some are NULL.
fn tables(rng: &mut Rng) -> Both {
    let mut statements = vec![
        "CREATE TABLE a (id INT PRIMARY KEY, x INT, name TEXT)".to_string(),
        "CREATE TABLE b (id INT PRIMARY KEY, a INT REFERENCES a (id), x INT, name TEXT)"
            .to_string(),
        "CREATE TABLE c (id INT PRIMARY KEY, b INT, x INT, kind INT)".to_string(),
    ];
    for index in [
        "b (a)",
        "b (x)",
        "c (b)",
        "c (kind)",
        "a (x)",
        "c (x, kind)",
    ] {
        if !rng.one_in(3) {
            let at = statements.len();
            statements.push(format!("CREATE INDEX i{at} ON {index}"));
        }
    }
    let sizes = [60, 300, 900].map(|most| most / 2 + rng.below(most));
    let or_null = |rng: &mut Rng, value: usize| match rng.one_in(9) {
        true => "NULL".to_string(),
        false => value.to_string(),
    };
    let mut rows = Vec::new();
    for id in 1..=sizes[0] {
        let x = rng.below(12);
        rows.push(format!("({id}, {}, 'n{}')", or_null(rng, x), id % 7));
    }
    statements.push(format!("INSERT INTO a VALUES {}", rows.join(", ")));
    rows.clear();
    for id in 1..=sizes[1] {
        let (a, x) = (1 + rng.below(sizes[0]), rng.below(40));
        let (a, x) = (or_null(rng, a), or_null(rng, x));
        rows.push(format!("({id}, {a}, {x}, 'n{}')", id % 9));
    }
    statements.push(format!("INSERT INTO b VALUES {}", rows.join(", ")));
    rows.clear();
    for id in 1..=sizes[2] {
        let (b, x, kind) = (1 + rng.below(sizes[1]), rng.below(30), rng.below(80));
        rows.push(format!("({id}, {}, {x}, {kind})", or_null(rng, b)));
    }
    statements.push(format!("INSERT INTO c VALUES {}", rows.join(", ")));
    let statements: Vec<&str> = statements.iter().map(String::as_str).collect();
    Both::new(&statements)
}

/// A query that gives ids of `a`, a few of them most often.
fn ids_of_a(rng: &mut Rng, depth: usize) -> String {
    let few = rng.below(60);
    let distinct = rng.pick(&["", "", "DISTINCT "]);
    match rng.below(8) {
        0 => format!("SELECT {distinct}a FROM b WHERE id < {few}"),
        1 => format!("SELECT {distinct}b.a FROM b WHERE b.x = {}", few % 40),
        2 => format!("SELECT {distinct}b.a FROM b, c WHERE c.b = b.id AND kind = {few}"),
        3 => "SELECT one.a AS name FROM b AS one JOIN c ON c.b = one.id AND c.kind < 4".to_string(),
        4 => format!(
            "SELECT b.a FROM b LEFT JOIN c ON c.b = b.id AND c.kind = {few} WHERE b.id < {few}"
        ),
        5 if depth < 2 => {
            let inner = ids_of_b(rng);
            format!("SELECT a FROM b WHERE id IN ({inner})")
        }
        6 => format!("SELECT a.id FROM a WHERE a.x = {} AND a.id > 5", few % 12),
        _ => format!("SELECT a.id FROM a, b WHERE a.x = b.x AND b.id = {few}"),
    }
}

fn ids_of_b(rng: &mut Rng) -> String {
    let few = rng.below(80);
    match rng.below(4) {
        0 => format!("SELECT b FROM c WHERE kind = {few}"),
        1 => format!(
            "SELECT c.b FROM c WHERE c.x < 2 AND c.kind BETWEEN {few} AND {}",
            few + 5
        ),
        2 => format!("SELECT x FROM c WHERE id < {few}"),
        _ => format!(
            "SELECT c.b FROM c WHERE c.id IN (SELECT id FROM b WHERE b.x = {})",
            few % 40
        ),
    }
}

fn statement(rng: &mut Rng) -> String {
    let in_b = rng.one_in(4);
    let (from, id, columns) = match rng.below(5) {
        0 => ("a", "id", "id, name"),
        1 => ("a", "a.id", "a.*"),
        2 => ("b o JOIN a ON a.id = o.a", "a.id", "o.id, a.name, o.name"),
        3 => ("a p LEFT JOIN b q ON q.a = p.id AND q.x < 9", "p.id", "*"),
        _ => ("a p, a q", "p.id", "p.id, q.name"),
    };
    let mut parts = vec![format!("{id} IN ({})", ids_of_a(rng, 0))];
    if from == "a p, a q" {
        parts.push("q.id = p.x".to_string());
    }
    if in_b && from.starts_with("b o") {
        parts.push(format!("o.id IN ({})", ids_of_b(rng)));
    }
    if rng.one_in(4) {
        parts.push(format!("{id} IN ({})", ids_of_a(rng, 1)));
    }
    if rng.one_in(3) {
        parts.push(format!("{id} > {}", rng.below(30)));
    }
    if rng.one_in(8) {
        parts.push(format!("{id} NOT IN ({})", ids_of_a(rng, 0)));
    }
    let at = rng.below(parts.len());
    parts.swap(0, at);
    let filter = parts.join(" AND ");
    let order = format!("ORDER BY {id} DESC");
    match rng.below(9) {
        0 => format!("SELECT COUNT(*) FROM {from} WHERE {filter}"),
        1 => format!("SELECT {id} % 5 AS rest, COUNT(*), SUM({id}) FROM {from} WHERE {filter} GROUP BY {id} % 5"),
        2 => format!("SELECT DISTINCT {id} % 5 FROM {from} WHERE {filter}"),
        3 => format!("SELECT {columns} FROM {from} WHERE {filter} LIMIT {}", rng.below(6)),
        4 if from == "a" => {
            format!("SELECT {columns} FROM {from} WHERE {filter} {order} LIMIT 3 OFFSET 1")
        }
        5 if from == "a" => format!("SELECT {id} * 2 AS twice FROM {from} WHERE {filter} ORDER BY twice DESC"),
        6 => format!("SELECT GROUP_CONCAT({id}) FROM {from} WHERE {filter}"),
        _ => format!("SELECT {columns} FROM {from} WHERE {filter}"),
    }
}

#[test]
fn the_rows_that_an_in_has_are_the_same_as_a_list_and_as_a_join() {
    let seed = seed(1);
    println!("FERROUS_TEST_SEED={seed}");
    let mut rng = Rng::new(seed);
    let mut with_rows = 0;
    let rounds = rounds(12);
    for _ in 0..rounds {
        let both = tables(&mut rng);
        for _ in 0..40 {
            let sql = statement(&mut rng);
            let [(_, memory), (_, paged)] = both.answers(&sql);
            assert_eq!(paged, memory, "{sql}");
            with_rows += usize::from(memory.is_ok_and(|(_, rows)| !rows.is_empty()));
        }
    }
    assert!(with_rows > rounds * 20, "{with_rows}");
}

/// What the names stand for is not changed by the tables of the subquery, and
/// what is refused still is.
#[test]
fn a_name_is_looked_up_where_it_is_written() {
    let mut statements = vec![
        "CREATE TABLE people (id INT PRIMARY KEY, name TEXT, city INT)".to_string(),
        "CREATE TABLE notes (id INT PRIMARY KEY, person INT, size INT, text TEXT)".to_string(),
        "CREATE INDEX notes_person ON notes (person)".to_string(),
    ];
    let people = (1..=3000).map(|id| format!("({id}, 'p{id}', {})", id % 9));
    let people: Vec<String> = people.collect();
    statements.push(format!("INSERT INTO people VALUES {}", people.join(", ")));
    let notes = (1..=3000).map(|id| format!("({id}, {}, {}, '{id}')", id / 2 + 7, id % 5));
    let notes: Vec<String> = notes.collect();
    statements.push(format!("INSERT INTO notes VALUES {}", notes.join(", ")));
    let statements: Vec<&str> = statements.iter().map(String::as_str).collect();
    let both = Both::new(&statements);

    let few = "(SELECT person FROM notes WHERE id < 5)";
    for (sql, expected) in [
        (format!("SELECT id FROM people WHERE id IN {few}"), "7 8 9"),
        (
            format!("SELECT * FROM people WHERE id IN {few} AND city = 8"),
            "8|p8|8",
        ),
        (
            format!("SELECT people.* FROM people WHERE id IN {few} LIMIT 1"),
            "7|p7|7",
        ),
        // `size` is a name given here, and a column there.
        (
            format!("SELECT city AS size FROM people WHERE id IN {few} ORDER BY size"),
            "0 7 8",
        ),
        (
            format!("SELECT -id AS id FROM people WHERE id IN {few} ORDER BY id"),
            "-9 -8 -7",
        ),
        (
            format!("SELECT COUNT(*) FROM people WHERE id IN {few}"),
            "3",
        ),
        (
            format!("SELECT COUNT(*), MAX(name) FROM people WHERE id IN {few}"),
            "3|p9",
        ),
        (
            format!("SELECT notes.id FROM people notes WHERE notes.id IN {few}"),
            "7 8 9",
        ),
        (
            "SELECT id FROM people WHERE id IN (SELECT notes.id FROM notes WHERE notes.id = 3)"
                .to_string(),
            "3",
        ),
        // The values are of another type, or none.
        (
            "SELECT id FROM people WHERE id IN (SELECT NULL FROM notes WHERE id < 5)".to_string(),
            "",
        ),
        (
            "SELECT id FROM people WHERE id IN (SELECT 8 FROM notes WHERE id < 5)".to_string(),
            "8",
        ),
    ] {
        assert_eq!(both.rows(&sql).join(" "), expected, "{sql}");
    }
    for (sql, words) in [
        ("SELECT id FROM people WHERE id IN (SELECT nope FROM notes WHERE id < 5)", "nope"),
        ("SELECT id FROM people WHERE nope IN (SELECT person FROM notes WHERE id < 5)", "nope"),
        ("SELECT person FROM people WHERE id IN (SELECT person FROM notes WHERE id < 5)", "person"),
        ("SELECT id FROM people WHERE id IN (SELECT person FROM notes WHERE id < 5) AND size = 1", "size"),
        ("SELECT id FROM people WHERE id IN (SELECT person, size FROM notes WHERE id < 5)", "column"),
        ("SELECT id FROM people WHERE id IN (SELECT person FROM notes WHERE id < 5) ORDER BY text", "text"),
        ("SELECT id FROM people WHERE id IN (SELECT person FROM notes WHERE 1 / (id - 4) > -9)", "zero"),
    ] {
        both.refused(sql, words);
    }
}

/// How many rows each value of a list has is not known before the index is
/// asked, which is given up for the whole table when they are many: at once, or
/// after some of the values. The rows are the same, and so are the errors.
#[test]
fn an_index_that_is_given_up_half_way_gives_the_same_rows() {
    let seed = seed(3);
    println!("FERROUS_TEST_SEED={seed}");
    let mut rng = Rng::new(seed);
    let mut statements = vec![
        "CREATE TABLE things (id INT PRIMARY KEY, kind INT, part INT, n INT)".to_string(),
        "CREATE INDEX things_kind ON things (kind)".to_string(),
        "CREATE INDEX things_part ON things (part, kind)".to_string(),
        "CREATE TABLE lists (id INT PRIMARY KEY, list INT, kind INT)".to_string(),
        "CREATE INDEX lists_list ON lists (list)".to_string(),
    ];
    // The first kinds and the last ones have many rows each, the others a few.
    let things = (1..=4000).map(|id| {
        let kind = match id % 4 {
            0 => 10 + id / 4 % 100,
            1 => id / 4 % 5,
            _ => 110 + id / 4 % 5,
        };
        let kind = match id % 50 {
            0 => "NULL".to_string(),
            _ => kind.to_string(),
        };
        format!("({id}, {kind}, {}, {})", id % 3, id % 700)
    });
    let things: Vec<String> = things.collect();
    statements.push(format!("INSERT INTO things VALUES {}", things.join(", ")));
    let mut lists = Vec::new();
    for list in 0..16 {
        let first = [0, 10, 10, 60][list % 4];
        let most = [115, 110, 115, 120][list % 4];
        for _ in 0..1 + rng.below(50) {
            let (id, kind) = (lists.len(), first + rng.below(most - first));
            lists.push((id, list, kind));
        }
    }
    let rows = lists.iter().map(|one| format!("{one:?}"));
    let rows: Vec<String> = rows.collect();
    statements.push(format!("INSERT INTO lists VALUES {}", rows.join(", ")));
    let statements: Vec<&str> = statements.iter().map(String::as_str).collect();
    let both = Both::new(&statements);

    let (mut with_rows, mut refused) = (0, 0);
    for list in 0..16 {
        let kinds = lists.iter().filter(|one| one.1 == list);
        let kinds: Vec<String> = kinds.map(|one| one.2.to_string()).collect();
        for within in [
            kinds.join(", "),
            format!("SELECT kind FROM lists WHERE list = {list}"),
        ] {
            for sql in [
                format!("SELECT id FROM things WHERE kind IN ({within})"),
                format!("SELECT id, n FROM things WHERE kind IN ({within}) AND part = 1"),
                format!("SELECT COUNT(*) FROM things WHERE kind IN ({within})"),
                format!("SELECT COUNT(*) FROM things WHERE kind IN ({within}) AND part = 2"),
                format!("SELECT SUM(n), MAX(id) FROM things WHERE kind IN ({within}) AND n < 300"),
                format!("SELECT id FROM things WHERE kind IN ({within}) ORDER BY n, id LIMIT 7"),
                format!("SELECT t.id, l.id FROM things t JOIN lists l ON l.kind = t.part WHERE t.kind IN ({within})"),
                // `n` is 0 for a few rows, which only some of the lists have.
                format!("SELECT id FROM things WHERE kind IN ({within}) AND 9 / n > 1"),
                format!("SELECT id, 9 / n FROM things WHERE kind IN ({within})"),
            ] {
                let [(_, memory), (_, paged)] = both.answers(&sql);
                assert_eq!(paged, memory, "{sql}");
                match memory {
                    Ok((_, rows)) => with_rows += usize::from(!rows.is_empty()),
                    Err(_) => refused += 1,
                }
            }
        }
    }
    assert!(with_rows > 150 && refused > 5, "{with_rows} {refused}");
}
