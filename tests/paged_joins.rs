//! Joins on a database that is kept in pages, which puts the tables together
//! in the order that costs the least, next to the engine in memory, which
//! does it in the order that they are written in. The rows, and the order that
//! they come in, have to be the same.

mod common;

use common::{rounds, seed, Rng, TempDir};
use ferrous_db::{
    params, Connection, DataType, Database, ExecutionLimits, FerrousDB, FerrousDBError,
    PhysicalPlan, ResultSet,
};

/// The same tables in both engines.
struct Both {
    memory: FerrousDB,
    pages: Connection,
    /// What made them, to print when they differ.
    script: Vec<String>,
}

impl Both {
    fn new() -> Self {
        Both {
            memory: FerrousDB::in_memory(),
            pages: Database::in_memory().connect(),
            script: Vec::new(),
        }
    }

    fn of(statements: &[&str]) -> Self {
        let mut both = Both::new();
        for sql in statements {
            both.run(sql);
        }
        both
    }

    fn run(&mut self, sql: &str) {
        self.script.push(format!("{sql};"));
        let memory = self.memory.execute(sql).map(|_| ());
        let pages = self.pages.execute(sql).map(|_| ());
        assert_eq!(
            memory.map_err(|err| err.to_string()),
            pages.map_err(|err| err.to_string()),
            "{sql}"
        );
    }

    /// Runs a query in both, and says what is not the same.
    /// What a statement gives in both, or `None` if it fails in both for the
    /// same reason.
    fn check(&self, sql: &str) -> Result<Option<ResultSet>, String> {
        let memory = self.memory.query(sql);
        let pages = self.pages.query(sql);
        let plan = || match self.plan(sql) {
            Ok(steps) => steps.join("\n"),
            Err(err) => err.to_string(),
        };
        match (memory, pages) {
            (Ok(memory), Ok(pages)) if memory == pages => Ok(Some(memory)),
            (Ok(memory), Ok(pages)) => Err(format!(
                "{sql}\n{}\nin memory:\n{memory}\nin pages:\n{pages}",
                plan()
            )),
            (Err(memory), Err(pages)) if memory.to_string() == pages.to_string() => Ok(None),
            (memory, pages) => Err(format!(
                "{sql}\n{}\nin memory: {memory:?}\nin pages: {pages:?}",
                plan()
            )),
        }
    }

    fn same(&self, sql: &str) -> ResultSet {
        let rows = (self.check(sql)).unwrap_or_else(|err| panic!("{err}"));
        rows.unwrap_or_else(|| panic!("{sql} fails"))
    }

    fn plan(&self, sql: &str) -> Result<Vec<String>, FerrousDBError> {
        let steps = self.pages.query(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let detail = |row: &Vec<Option<DataType>>| row[2].as_ref().map(DataType::get_value);
        Ok(steps.rows.iter().filter_map(detail).collect())
    }
}

/// A table of a random database, and what it can be joined by.
struct Made {
    name: String,
    /// Its columns of whole numbers, of which the first is its key if it has
    /// one.
    numbers: Vec<&'static str>,
}

const WORDS: [&str; 6] = ["a", "b", "ab", "", "ção", "B"];

/// Between two and six tables of no more than a few dozen rows, with NULLs,
/// values that are there many times, keys and indexes.
fn random_tables(rng: &mut Rng) -> (Both, Vec<Made>) {
    let mut both = Both::new();
    let mut tables = Vec::new();
    for at in 0..2 + rng.below(4) {
        let name = format!("t{at}");
        let key = rng.pick(&[
            "id INTEGER PRIMARY KEY",
            "id INTEGER PRIMARY KEY",
            "id INTEGER PRIMARY KEY",
            "id INTEGER",
            "id INTEGER UNIQUE",
            "id INTEGER NOT NULL",
        ]);
        let more = rng.pick(&[
            "",
            "",
            "",
            ", UNIQUE (x, y)",
            ", g INTEGER AS (x * 2) VIRTUAL",
        ]);
        // An index of one column has all the rows only where there is no NULL.
        let strict = rng.one_in(2);
        let has = if strict { " NOT NULL" } else { "" };
        both.run(&format!(
            "CREATE TABLE {name} ({key}, x INTEGER{has}, y INTEGER{has}, r REAL{has}, s TEXT, \
             b BOOLEAN{more})"
        ));
        let count = rng.pick(&[0, 1, 3, 8, 8, 20, 40]);
        let apart = rng.pick(&[1, 1, 3, 1000]);
        let values = 1 + rng.below(12);
        let number = |rng: &mut Rng| match rng.one_in(6) && !strict {
            true => "NULL".to_string(),
            false => rng.below(values).to_string(),
        };
        for row in 0..count {
            let id = match (
                key.contains("PRIMARY") || key.contains("NOT NULL"),
                rng.below(8),
            ) {
                (false, 0) => "NULL".to_string(),
                _ => (row * apart).to_string(),
            };
            let real = match rng.below(6) {
                0 if !strict => "NULL".to_string(),
                1 => format!("{}.5", rng.below(values)),
                _ => format!("{}.0", rng.below(values)),
            };
            let word = match rng.below(6) {
                0 => "NULL".to_string(),
                _ => format!("'{}'", rng.pick(&WORDS)),
            };
            let flag = rng.pick(&["true", "false", "NULL"]);
            let (x, y) = (number(rng), number(rng));
            let columns = "id, x, y, r, s, b";
            let values = format!("{id}, {x}, {y}, {real}, {word}, {flag}");
            let sql = format!("INSERT INTO {name} ({columns}) VALUES ({values})");
            if more.contains("UNIQUE") && both.memory.clone().execute(&sql).is_err() {
                continue;
            }
            both.run(&sql);
        }
        for index in 0..rng.below(3) {
            let on = rng.pick(&[
                "x",
                "y",
                "x, y",
                "y DESC, x",
                "r",
                "s",
                "s, x",
                "b",
                "x DESC",
            ]);
            let sql = format!("CREATE INDEX i{at}_{index} ON {name} ({on})");
            // The engine in memory refuses a second one of the same column.
            if both.memory.clone().execute(&sql).is_ok() {
                both.run(&sql);
            }
        }
        if rng.one_in(4) {
            both.run(&format!(
                "DELETE FROM {name} WHERE y = {}",
                rng.below(values)
            ));
        }
        if rng.one_in(4) {
            // Rows whose ids are not their keys.
            both.run(&format!("UPDATE {name} SET id = id + 1000 WHERE x = 1"));
            both.run(&format!("UPDATE {name} SET id = id - 1000 WHERE id > 1000"));
        }
        let mut numbers = vec!["id", "x", "y"];
        if more.contains("VIRTUAL") {
            numbers.push("g");
        }
        tables.push(Made { name, numbers });
    }
    if rng.one_in(3) {
        both.pages.execute("ANALYZE").unwrap();
    }
    (both, tables)
}

/// A table in the `FROM`, by the name that the query gives it.
struct Read {
    name: String,
    numbers: Vec<&'static str>,
}

impl Read {
    fn number(&self, rng: &mut Rng) -> String {
        format!("{}.{}", self.name, rng.pick(&self.numbers))
    }

    fn column(&self, rng: &mut Rng) -> String {
        match rng.below(6) {
            0 => format!("{}.r", self.name),
            1 => format!("{}.s", self.name),
            2 => format!("{}.b", self.name),
            _ => self.number(rng),
        }
    }
}

/// What may be said of one table, and never fails.
fn of_one(rng: &mut Rng, one: &Read) -> String {
    let (number, name) = (one.number(rng), &one.name);
    let value = rng.below(12);
    match rng.below(14) {
        0..=3 => format!("{number} = {value}"),
        4 => format!("{number} > {value}"),
        5 => format!("{value} >= {number}"),
        6 => format!("{number} BETWEEN {} AND {value}", value / 2),
        7 => format!("{number} IN ({value}, 3, 1)"),
        8 => format!("{number} IS NULL"),
        9 => format!("{number} IS NOT NULL"),
        10 => format!("{name}.s = '{}'", rng.pick(&WORDS)),
        11 => format!("{name}.b"),
        12 => format!("({number} = {value} OR {name}.s LIKE 'a%')"),
        _ => format!("{name}.r <= {value}.5"),
    }
}

/// What may be said of two tables, which is most often that something of them
/// is equal.
fn of_two(rng: &mut Rng, one: &Read, other: &Read) -> String {
    let (left, right) = (one.number(rng), other.number(rng));
    let (a, b) = (&one.name, &other.name);
    match rng.below(20) {
        0..=10 => format!("{left} = {right}"),
        11 => format!("{a}.s = {b}.s"),
        12 => format!("{a}.r = {b}.r"),
        13 => format!("{left} = {b}.r"),
        14 => format!("{a}.r = {right}"),
        15 => format!("{left} < {right}"),
        16 => format!("{left} <> {right}"),
        17 => format!("({left} & 3) = {right}"),
        18 => format!("{left} IS {right}"),
        _ => format!("({left} = {right} OR {a}.y = {b}.y)"),
    }
}

/// A join of some of the tables, each possibly more than once, without a part
/// that may fail.
fn random_select(rng: &mut Rng, tables: &[Made]) -> String {
    let mut from = String::new();
    let mut read: Vec<Read> = Vec::new();
    let mut asked: Vec<String> = Vec::new();
    for at in 0..2 + rng.below(5) {
        let table = &tables[rng.below(tables.len())];
        let one = Read {
            name: format!("q{at}"),
            numbers: table.numbers.clone(),
        };
        let relation = format!("{} {}", table.name, one.name);
        if at == 0 {
            from = relation;
            read.push(one);
            continue;
        }
        let mut says = Vec::new();
        for _ in 0..rng.pick(&[1, 1, 1, 1, 2, 2, 3]) {
            let other = &read[rng.below(read.len())];
            says.push(match rng.below(16) {
                0 => of_one(rng, &one),
                1 => of_one(rng, other),
                2..=8 => of_two(rng, &one, other),
                _ => of_two(rng, other, &one),
            });
        }
        match rng.below(10) {
            0..=3 => from += &format!(" JOIN {relation} ON {}", says.join(" AND ")),
            4..=6 => from += &format!(" LEFT JOIN {relation} ON {}", says.join(" AND ")),
            _ => {
                from += &format!(" CROSS JOIN {relation}");
                // At times nothing links it, where that is not too many rows.
                if at > 2 || !rng.one_in(6) {
                    asked.extend(says);
                }
            }
        }
        read.push(one);
    }
    for _ in 0..rng.below(3) {
        let one = &read[rng.below(read.len())];
        asked.push(of_one(rng, one));
    }
    if rng.one_in(20) {
        asked.push(rng.pick(&["1 = 1", "1 = 0", "NULL = 1"]).to_string());
    }
    // In any order.
    for at in (1..asked.len()).rev() {
        asked.swap(at, rng.below(at + 1));
    }
    let mut sql = from;
    if !asked.is_empty() {
        sql += &format!(" WHERE {}", asked.join(" AND "));
    }

    let column = |rng: &mut Rng| {
        let one = &read[rng.below(read.len())];
        one.column(rng)
    };
    let columns = |rng: &mut Rng, most: usize| {
        let count = 1 + rng.below(most);
        let columns: Vec<String> = (0..count).map(|_| column(rng)).collect();
        columns.join(", ")
    };
    let number = |rng: &mut Rng| {
        let one = &read[rng.below(read.len())];
        one.number(rng)
    };
    let order = |rng: &mut Rng, by: String| {
        let way = rng.pick(&["", " DESC", " DESC NULLS LAST", " ASC NULLS LAST"]);
        format!(" ORDER BY {by}{way}")
    };
    let limit = |rng: &mut Rng| match rng.below(3) {
        0 => String::new(),
        1 => format!(" LIMIT {}", rng.below(8)),
        _ => format!(" LIMIT {} OFFSET {}", 1 + rng.below(5), rng.below(5)),
    };
    match rng.below(10) {
        0 => format!("SELECT COUNT(*) FROM {sql}"),
        1 => {
            let real = format!("{}.r", read[rng.below(read.len())].name);
            let text = format!("{}.s", read[rng.below(read.len())].name);
            format!(
                "SELECT COUNT(*), COUNT({}), SUM({}), SUM({real}), MIN({}), GROUP_CONCAT({text}) \
                 FROM {sql}",
                column(rng),
                number(rng),
                column(rng),
            )
        }
        2 | 3 => {
            let by = column(rng);
            let order = match rng.one_in(2) {
                true => order(rng, by.clone()),
                false => String::new(),
            };
            format!(
                "SELECT {by}, COUNT(*), SUM({}), MAX({}) FROM {sql} GROUP BY {by}{order}{}",
                number(rng),
                column(rng),
                limit(rng)
            )
        }
        4 => format!(
            "SELECT DISTINCT {} FROM {sql}{}",
            columns(rng, 2),
            limit(rng)
        ),
        5 | 6 => {
            let by = match rng.one_in(2) {
                true => number(rng),
                false => column(rng),
            };
            format!(
                "SELECT {} FROM {sql}{}{}",
                columns(rng, 4),
                order(rng, by),
                limit(rng)
            )
        }
        7 => format!("SELECT * FROM {sql}{}", limit(rng)),
        _ => format!("SELECT {} FROM {sql}{}", columns(rng, 4), limit(rng)),
    }
}

/// How many of the random statements were run in each way: the test says little
/// of one that none of them was.
#[derive(Debug, Default)]
struct Seen {
    all: usize,
    with_rows: usize,
    in_another_order: usize,
    by_an_index: usize,
    by_their_values: usize,
    by_all_the_entries: usize,
    in_the_order_of_an_index: usize,
}

impl Seen {
    fn count(&mut self, both: &Both, sql: &str, rows: &ResultSet) {
        let plan = both.plan(sql).unwrap();
        let has = |words: &str| usize::from(plan.iter().any(|step| step.contains(words)));
        self.all += 1;
        self.with_rows += usize::from(!rows.rows.is_empty());
        self.by_an_index += has("SEARCH") - has("SEARCH").min(has("HASH TABLE"));
        self.by_their_values += has("HASH TABLE");
        self.in_the_order_of_an_index += has(", IN ");
        let scans = plan.iter().filter(|step| step.starts_with("SCAN"));
        let entries = scans.filter(|step| step.contains("USING") && !step.contains(", IN "));
        self.by_all_the_entries += entries.count();
        // A table is called by another name, `a0` for the first one.
        let names: Vec<usize> = (plan.iter())
            .filter_map(|step| {
                step.split_once(" AS ")?
                    .1
                    .split(' ')
                    .next()?
                    .get(1..)?
                    .parse()
                    .ok()
            })
            .collect();
        self.in_another_order += usize::from(!names.is_sorted());
    }

    fn check(&self) {
        eprintln!("{self:?}");
        let Seen { all, .. } = *self;
        for (some, least) in [
            (self.with_rows, all / 4),
            (self.in_another_order, all / 20),
            (self.by_an_index, all / 20),
            (self.by_their_values, all / 20),
            (self.by_all_the_entries, all / 200),
        ] {
            assert!(some >= least, "{self:?}");
        }
    }
}

#[test]
fn any_join_gives_the_same_rows_in_the_same_order_as_in_memory() {
    let seed = seed(20270101);
    let mut seen = Seen::default();
    for round in 0..rounds(60) {
        let mut rng = Rng::new(seed.wrapping_add(round as u64));
        let (both, tables) = random_tables(&mut rng);
        for _ in 0..40 {
            let sql = random_select(&mut rng, &tables);
            match both.check(&sql) {
                Ok(Some(rows)) => seen.count(&both, &sql, &rows),
                Ok(None) => panic!("{sql} fails"),
                Err(err) => panic!(
                    "seed {seed}, round {round}\n{}\n{err}",
                    both.script.join("\n")
                ),
            }
        }
    }
    seen.check();
}

/// A query that gives what a table has, in a way that it is not put inside of
/// the one that reads it: its rows are made first. At times a column has values
/// of more than one type, or the values of another one.
fn that_is_made(rng: &mut Rng, of: &Made) -> String {
    let name = &of.name;
    let columns = match of.numbers.contains(&"g") {
        true => "id, x, y, r, s, b, g",
        false => "id, x, y, r, s, b",
    };
    let more = columns.strip_prefix("id, x, y, r, s, b").unwrap();
    match rng.below(12) {
        0..=2 => format!("SELECT DISTINCT {columns} FROM {name}"),
        3 | 4 => format!("SELECT {columns} FROM {name} LIMIT {}", rng.below(30)),
        5 | 6 => format!("SELECT {columns} FROM {name} ORDER BY x DESC, id LIMIT 9"),
        7 | 8 => {
            let more = more.replace("g", "x AS g");
            format!(
                "SELECT x AS id, COUNT(*) AS x, MAX(y) AS y, MIN(r) AS r, MAX(s) AS s, x > 3 AS b\
                 {more} FROM {name} GROUP BY x"
            )
        }
        9 => format!("SELECT {columns} FROM {name} UNION ALL SELECT {columns} FROM {name}"),
        10 => format!(
            "SELECT {columns} FROM {name} UNION ALL SELECT id, r, y, x, s, b{more} FROM {name}"
        ),
        _ => format!(
            "SELECT {columns} FROM {name} WHERE id < 9 UNION ALL \
             SELECT id, s, y, x, s, b{more} FROM {name}"
        ),
    }
}

/// What a statement makes is joined with what is stored as if it were a table
/// of the database: the same rows, in the same order.
/// A `SELECT` of some tables and of what its `WITH` and the queries in its
/// `FROM` make of them.
fn random_select_of_made(rng: &mut Rng, tables: &[Made]) -> String {
    let count = tables.len();
    let same = |made: &Made| Made {
        name: made.name.clone(),
        numbers: made.numbers.clone(),
    };
    let mut hidden = None;
    let mut with = Vec::new();
    let mut made = Vec::new();
    for at in 0..1 + rng.below(3) {
        let of = rng.below(count);
        let query = that_is_made(rng, &tables[of]);
        let name = match rng.one_in(3) {
            true => format!("({query})"),
            false => {
                // At times over a table of the database that it hides.
                let hides = rng.one_in(6) && at == 0;
                hidden = hidden.or((0..count).rfind(|&one| one != of && hides));
                let name = match hidden.filter(|_| at == 0) {
                    Some(hidden) => tables[hidden].name.clone(),
                    None => format!("w{at}"),
                };
                with.push(format!("{name} AS ({query})"));
                name
            }
        };
        let numbers = tables[of].numbers.clone();
        made.push(Made { name, numbers });
    }
    // They are read as often as the others.
    let stored = (0..count).filter(|at| Some(*at) != hidden);
    let mut read: Vec<Made> = stored.map(|at| same(&tables[at])).collect();
    read.extend(made);
    let sql = random_select(rng, &read);
    match with.is_empty() {
        true => sql,
        false => format!("WITH {} {sql}", with.join(", ")),
    }
}

#[test]
fn what_a_statement_made_is_joined_with_what_is_stored_as_in_memory() {
    let seed = seed(20270107);
    let (mut ran, mut failed, mut with_rows) = (0, 0, 0);
    for round in 0..rounds(60) {
        let mut rng = Rng::new(seed.wrapping_add(round as u64));
        let (both, tables) = random_tables(&mut rng);
        for _ in 0..30 {
            let sql = random_select_of_made(&mut rng, &tables);
            match both.check(&sql) {
                Ok(Some(rows)) => {
                    ran += 1;
                    with_rows += usize::from(!rows.rows.is_empty());
                }
                Ok(None) => failed += 1,
                Err(err) => panic!(
                    "seed {seed}, round {round}\n{}\n{err}",
                    both.script.join("\n")
                ),
            }
        }
    }
    eprintln!("{ran} ran, {with_rows} with rows, {failed} failed");
    assert!(with_rows > ran / 5 && failed < ran / 5);
}

/// A recursion whose steps join the rows of the one before with some tables.
fn random_recursion(rng: &mut Rng, tables: &[Made]) -> String {
    let mut read = vec![Read {
        name: "q".to_string(),
        numbers: vec!["id", "x", "y", "d"],
    }];
    let mut from = vec!["w q".to_string()];
    for at in 0..rng.below(3) {
        let table = &tables[rng.below(tables.len())];
        let one = Read {
            name: format!("q{at}"),
            numbers: table.numbers.clone(),
        };
        let place = rng.below(from.len() + 1);
        from.insert(place, format!("{} {}", table.name, one.name));
        read.push(one);
    }
    // Each says something of one before it, and at times with a LEFT
    // JOIN, on either side.
    let mut asked = vec![format!("q.d < {}", 2 + rng.below(3))];
    let mut joined = from[0].clone();
    let name = |relation: &str| relation.rsplit(' ').next().unwrap_or("").to_string();
    let of = |name: &str| read.iter().find(|one| one.name == name).unwrap();
    for at in 1..from.len() {
        let (one, before) = (name(&from[at]), name(&from[rng.below(at)]));
        let says = of_two(rng, of(&one), of(&before));
        match rng.below(4) {
            0 => joined += &format!(" LEFT JOIN {} ON {says}", from[at]),
            1 => joined += &format!(" JOIN {} ON {says}", from[at]),
            _ => {
                joined += &format!(", {}", from[at]);
                asked.push(says);
            }
        }
    }
    for _ in 0..rng.pick(&[0, 0, 0, 1, 1, 2]) {
        let one = &read[rng.below(read.len())];
        let at = rng.below(asked.len() + 1);
        asked.insert(at, of_one(rng, one));
    }
    let pick = |rng: &mut Rng| &read[rng.below(read.len())];
    let id = pick(rng).number(rng);
    let x = match rng.below(8) {
        // Another type than the one of the first rows.
        0 => format!("{}.r", pick(rng).name),
        1 => format!("{}.x + 1", pick(rng).name),
        _ => pick(rng).number(rng),
    };
    let y = pick(rng).number(rng);
    let [r, s, b] = ["r", "s", "b"].map(|column| {
        let one = pick(rng);
        format!("{}.{column}", one.name)
    });
    let first = &tables[rng.below(tables.len())].name;
    let all = rng.pick(&["", " ALL", " ALL"]);
    let limit = match rng.below(5) {
        0 => format!(" LIMIT {}", 1 + rng.below(40)),
        // It may have very many rows otherwise.
        _ => " LIMIT 3000".to_string(),
    };
    let start = of_one(
        rng,
        &Read {
            name: first.clone(),
            numbers: vec!["id", "x", "y"],
        },
    );
    format!(
        "WITH RECURSIVE w (id, x, y, r, s, b, d) AS (\
         SELECT id, x, y, r, s, b, 0 FROM {first} WHERE {start} UNION{all} \
         SELECT {id}, {x}, {y}, {r}, {s}, {b}, q.d + 1 FROM {joined} WHERE {}{limit}) \
         SELECT * FROM w",
        asked.join(" AND ")
    )
}

/// The step of a recursion reads the rows of the one before it, which are
/// other ones each time, with the tables of the database.
#[test]
fn each_step_of_a_recursion_gives_the_same_rows_as_in_memory() {
    let seed = seed(20270108);
    let (mut ran, mut failed, mut with_steps) = (0, 0, 0);
    for round in 0..rounds(80) {
        let mut rng = Rng::new(seed.wrapping_add(round as u64));
        let (both, tables) = random_tables(&mut rng);
        for _ in 0..25 {
            let sql = random_recursion(&mut rng, &tables);
            match both.check(&sql) {
                Ok(Some(rows)) => {
                    ran += 1;
                    let step = |row: &Vec<Option<DataType>>| matches!(row[6], Some(DataType::Integer(step)) if step > 1);
                    with_steps += usize::from(rows.rows.iter().any(step));
                }
                Ok(None) => failed += 1,
                Err(err) => panic!(
                    "seed {seed}, round {round}\n{}\n{err}",
                    both.script.join("\n")
                ),
            }
        }
    }
    eprintln!("{ran} ran, {with_steps} with steps, {failed} failed");
    assert!(with_steps > ran / 20 && failed < ran / 5);
}

/// Something that changes a table: rows where they are, which leaves the
/// catalog of the database as it is, or how many there are.
fn random_write(rng: &mut Rng, tables: &[Made]) -> String {
    let table = &tables[rng.below(tables.len())].name;
    let (some, other) = (rng.below(12), rng.below(12));
    match rng.below(7) {
        0 => format!("UPDATE {table} SET y = {some} WHERE x = {other}"),
        1 => format!("UPDATE {table} SET s = 'changed {some}' WHERE y < {other}"),
        2 => format!("UPDATE {table} SET x = y, r = {some}.5 WHERE id = {other}"),
        3 => format!("UPDATE {table} SET x = NULL WHERE x = {other}"),
        4 => format!("DELETE FROM {table} WHERE id = {other}"),
        5 => format!(
            "INSERT INTO {table} (id, x, y) VALUES ({}, {some}, {other})",
            100 + some
        ),
        _ => format!("UPDATE {table} SET id = id + 50 WHERE id = {other}"),
    }
}

/// How a join was run the last time is kept with its statement, and so are the
/// pages that it read. Neither may outlive what it is of.
#[test]
fn a_join_that_is_run_again_reads_what_was_written_since() {
    let seed = seed(20270102);
    for round in 0..rounds(40) {
        let mut rng = Rng::new(seed.wrapping_add(round as u64));
        let (mut both, tables) = random_tables(&mut rng);
        let mut other = both.pages.database().connect();
        let selects: Vec<String> = (0..8).map(|_| random_select(&mut rng, &tables)).collect();
        let prepared = selects.iter().map(|sql| both.pages.prepare(sql).unwrap());
        let prepared: Vec<_> = prepared.collect();
        for _ in 0..12 {
            for (sql, prepared) in selects.iter().zip(&prepared) {
                let told = |err: String| -> String {
                    let script = both.script.join("\n");
                    format!("seed {seed}, round {round}\n{script}\n{err}")
                };
                // As text it is read once from the second time on.
                let rows = both.check(sql);
                let again = prepared.query_on(&both.pages, params![]);
                match (rows, again) {
                    (Ok(rows), Ok(again)) => assert_eq!(rows, Some(again), "{}", told(sql.clone())),
                    (Err(one), Err(other)) if one == other.to_string() => {}
                    (rows, again) => panic!("{}", told(format!("{sql}\n{rows:?}\n{again:?}"))),
                }
            }
            let write = random_write(&mut rng, &tables);
            both.script.push(format!("{write};"));
            let memory = both.memory.execute(&write).map(|done| done.to_string());
            let pages = match rng.below(2) {
                0 => both.pages.execute(&write),
                _ => other.execute(&write),
            };
            let pages = pages.map(|done| done.to_string());
            assert_eq!(
                memory.map_err(|err| err.to_string()),
                pages.map_err(|err| err.to_string()),
                "{}",
                both.script.join("\n")
            );
        }
    }
}

/// The type of a column that is made is that of its first value. What does not
/// fail for that type may fail for the values of another that come after it.
#[test]
fn a_column_made_of_two_types_fails_for_the_same_rows_as_in_memory() {
    let mut both = Both::new();
    both.run("CREATE TABLE a (id INTEGER PRIMARY KEY, n INTEGER, r REAL, s TEXT)");
    both.run("CREATE TABLE b (id INTEGER PRIMARY KEY, n INTEGER, y INTEGER)");
    both.run("INSERT INTO a VALUES (1, 1, 1.5, 'x'), (2, 2, 2.5, 'y')");
    both.run("INSERT INTO b VALUES (1, 1, 4), (2, 2, 5), (3, 3, 3)");
    let mut failed = 0;
    for other in ["r", "s", "n", "NULL"] {
        for on in ["(w.v & 3) = b.n", "w.v = b.n", "w.v + 1 > b.n", "w.v < 2"] {
            for rest in ["b.y = 3", "b.y = 9", "b.id > 5", "b.y = 4", "b.y > 0"] {
                let made = format!("SELECT id, n AS v FROM a UNION ALL SELECT id, {other} FROM a");
                for from in [
                    format!("WITH w AS ({made}) SELECT w.id, b.id FROM w JOIN b"),
                    format!("WITH w AS ({made}) SELECT w.id, b.id FROM b JOIN w"),
                    format!("SELECT w.id, b.id FROM b JOIN ({made}) w"),
                ] {
                    for more in [
                        "WHERE",
                        "LEFT JOIN a o ON o.n = w.id CROSS JOIN a z WHERE z.n = o.n AND",
                        "JOIN a o ON o.n = b.y WHERE o.id = w.id AND",
                    ] {
                        let sql = format!("{from} ON w.id <= b.id AND {on} {more} {rest}");
                        let rows = both.check(&sql).unwrap_or_else(|err| panic!("{err}"));
                        failed += usize::from(rows.is_none());
                    }
                }
            }
        }
    }
    assert!(failed > 20, "{failed} failed");
}

/// As in SQLite, a row that the first `SELECT` gives twice is there once too.
#[test]
fn a_recursion_with_union_has_no_row_twice() {
    let mut both = Both::new();
    both.run("CREATE TABLE t (id INTEGER PRIMARY KEY, up INTEGER)");
    both.run("INSERT INTO t VALUES (1, 1), (2, 1), (3, 2), (4, NULL), (5, NULL)");
    for (first, union, expected) in [
        (
            "SELECT up FROM t",
            "UNION",
            vec![Some(1), Some(2), None, Some(3)],
        ),
        ("VALUES (2), (2)", "UNION", vec![Some(2), Some(3)]),
        (
            "VALUES (2), (2)",
            "UNION ALL",
            [2, 2, 3, 3].map(Some).to_vec(),
        ),
    ] {
        let sql = format!(
            "WITH RECURSIVE w (id) AS ({first} {union} \
             SELECT t.id FROM w JOIN t ON t.up = w.id) SELECT id FROM w"
        );
        let rows = both.check(&sql).unwrap().unwrap().rows;
        let expected = expected.iter().map(|id| vec![id.map(DataType::Integer)]);
        assert_eq!(rows, expected.collect::<Vec<_>>(), "{sql}");
    }
}

/// What a step is planned with is what the rows of the one before are like. A
/// later one may give no value, or one of another type, where those had one.
#[test]
fn a_step_of_a_recursion_may_give_other_values_than_the_ones_before() {
    let mut both = Both::new();
    both.run("CREATE TABLE t (id INTEGER PRIMARY KEY, up INTEGER, n INTEGER, s TEXT)");
    both.run("CREATE INDEX by_up ON t (up)");
    both.run("CREATE INDEX by_n ON t (n)");
    let rows = (1..=30).map(|id| {
        let n = match id % 5 == 3 {
            true => "NULL".to_string(),
            false => (id % 20).to_string(),
        };
        format!("({id}, {}, {n}, 's{}')", id / 2, id % 9)
    });
    let rows: Vec<String> = rows.collect();
    both.run(&format!("INSERT INTO t VALUES {}", rows.join(", ")));
    // What the step gives for `v`, from the row of the table and the last `v`.
    let values = [
        "t.n",
        "NULLIF(w.v, 1)",
        "CASE WHEN w.d > 1 THEN NULL ELSE w.v END",
        "CASE WHEN t.id > 24 THEN NULL ELSE w.v END",
        "t.s",
        "CASE WHEN w.d > 1 THEN NULL ELSE t.s END",
        "CAST(w.v AS TEXT)",
        "w.v * 0.5",
        "w.v > 0",
    ];
    // What is done with it.
    let conditions = [
        "t.up = w.id",
        "t.up = w.id AND w.v IS NOT NULL",
        "t.up = w.id AND w.v IS NULL OR w.d = 0 AND t.id = 2",
        "t.up = w.id AND (w.v + 1 > 0 OR w.v IS NULL)",
        "t.up = w.id AND w.v <> 7",
        "t.up = w.id AND t.n >= w.v",
        "t.n = w.v AND t.id > w.id * 2",
        "t.s = w.v AND t.id > w.id * 2",
        "t.up = w.id AND w.v <> 's4'",
        "t.up = w.id AND w.v || 'x' <> t.s",
        // They fail for the row 26 where the first part is unknown, and are not
        // asked where that is false.
        "w.v <> 7 AND 10 / (t.id - 26) < 100 AND t.up = w.id",
        "t.up = w.id AND w.v <> 7 AND 10 / (t.id - 26) < 100",
        "w.v <> 7 AND 10 / (t.id - w.d - 23) < 100 AND t.up = w.id",
        "t.up = w.id AND w.v <> 7 AND 10 / (t.id - w.d - 23) < 100",
        "t.up = w.id AND ABS(w.v) < 100",
        "t.up = w.id AND 10 / (w.v + 1) >= 0 AND t.n < 15",
    ];
    let (mut ran, mut failed) = (0, 0);
    for first in ["1", "NULL", "(SELECT n FROM t WHERE id = 4)"] {
        for value in values {
            for condition in conditions {
                for from in ["w, t WHERE", "t, w WHERE", "w JOIN t ON"] {
                    let sql = format!(
                        "WITH RECURSIVE w (id, d, v) AS (SELECT 1, 0, {first} UNION ALL \
                         SELECT t.id, w.d + 1, {value} FROM {from} ({condition}) AND w.d < 6) \
                         SELECT id, d, v, TYPEOF(v) FROM w"
                    );
                    match both.check(&sql).unwrap_or_else(|err| panic!("{err}")) {
                        Some(_) => ran += 1,
                        None => failed += 1,
                    }
                }
            }
        }
    }
    eprintln!("{ran} ran, {failed} failed");
    assert!(ran > 100 && failed > 20, "{ran} ran, {failed} failed");
}

/// A query that is run again is not read again, nor is it planned again. What
/// it reads is what there is then, whatever was changed since.
#[test]
fn a_query_that_is_run_again_reads_what_was_changed_since() {
    let seed = seed(20270109);
    let view = |rng: &mut Rng, of: &str| {
        let most = rng.below(12);
        format!("CREATE VIEW seen AS SELECT id, x, y, r, s, b FROM {of} WHERE x < {most}")
    };
    for round in 0..rounds(30) {
        let mut rng = Rng::new(seed.wrapping_add(round as u64));
        let (mut both, mut tables) = random_tables(&mut rng);
        let stored: Vec<String> = tables.iter().map(|one| one.name.clone()).collect();
        both.run(&view(&mut rng, &stored[0]));
        tables.push(Made {
            name: "seen".to_string(),
            numbers: vec!["id", "x", "y"],
        });
        let selects = (0..8).map(|_| match rng.below(3) {
            0 => random_recursion(&mut rng, &tables),
            _ => random_select_of_made(&mut rng, &tables),
        });
        let selects: Vec<String> = selects.collect();
        tables.pop();
        let prepared = selects.iter().map(|sql| both.pages.prepare(sql).unwrap());
        let prepared: Vec<_> = prepared.collect();
        let (mut is_open, mut is_indexed) = (false, false);
        for _ in 0..10 {
            for (sql, prepared) in selects.iter().zip(&prepared) {
                let told = |err: String| -> String {
                    let script = both.script.join("\n");
                    format!("seed {seed}, round {round}\n{script}\n{err}")
                };
                let rows = both.check(sql);
                let again = prepared.query_on(&both.pages, params![]);
                match (rows, again) {
                    (Ok(rows), Ok(again)) => assert_eq!(rows, Some(again), "{}", told(sql.clone())),
                    (Ok(None), Err(_)) => {}
                    (rows, again) => panic!("{}", told(format!("{sql}\n{rows:?}\n{again:?}"))),
                }
            }
            let table = &stored[rng.below(stored.len())];
            match rng.below(10) {
                0 => {
                    both.run("DROP VIEW seen");
                    both.run(&view(&mut rng, table));
                }
                1 if is_indexed => both.run("DROP INDEX later"),
                1 => both.run(&format!("CREATE INDEX later ON {table} (y, x)")),
                2 | 3 if is_open => both.run(rng.pick(&["ROLLBACK", "COMMIT"])),
                2 | 3 => both.run("BEGIN"),
                _ => {
                    let write = random_write(&mut rng, &tables);
                    both.run(&write);
                }
            }
            let last = both.script.last().unwrap();
            is_open = match last.as_str() {
                "BEGIN;" => true,
                "ROLLBACK;" | "COMMIT;" => false,
                _ => is_open,
            };
            is_indexed = both.memory.indexes.contains_key("later");
        }
    }
}

/// A plan that was made for some values of the parameters is not run for
/// others, whatever they are.
#[test]
fn a_join_that_is_run_again_takes_the_values_it_is_given() {
    let both = Both::of(&[
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER, r REAL, s TEXT)",
        "CREATE TABLE b (id INTEGER PRIMARY KEY, a INTEGER, s TEXT)",
        "CREATE INDEX b_a ON b (a)",
        "INSERT INTO a VALUES (1, 5, 1.0, '1'), (2, 5, 2.5, 'two'), (3, NULL, NULL, NULL)",
        "INSERT INTO b VALUES (1, 1, '1'), (2, 2, 'two'), (3, 2, 'x'), (4, 3, NULL), (5, 9, '5')",
    ]);
    let values = [
        Some(DataType::Integer(1)),
        Some(DataType::Integer(2)),
        Some(DataType::Integer(2)),
        None,
        Some(DataType::Real(2.0.try_into().unwrap())),
        Some(DataType::Real(2.5.try_into().unwrap())),
        Some(DataType::Text("1".to_string())),
        Some(DataType::Text("two".to_string())),
        Some(DataType::Integer(3)),
    ];
    for condition in [
        "a.id = ?",
        "b.a = ?",
        "a.r > ?",
        "a.s = ?",
        "b.id + 1 > ?",
        "a.id <= ?",
    ] {
        let sql = format!(
            "SELECT a.id, b.id, b.s FROM a JOIN b ON b.a = a.id WHERE {condition} ORDER BY b.id"
        );
        let prepared = both.pages.prepare(&sql).unwrap();
        for value in &values {
            let told = |rows: Result<ResultSet, FerrousDBError>| match rows {
                Ok(rows) => rows.to_string(),
                Err(err) => err.to_string(),
            };
            let expected = told(both.memory.query_with(&sql, [value.clone()]));
            let given = prepared.query_on(&both.pages, [value.clone()]);
            assert_eq!(told(given), expected, "{sql} of {value:?}");
            let given = both.pages.query_with(&sql, [value.clone()]);
            assert_eq!(told(given), expected, "{sql} of {value:?}, as text");
        }
    }
}

/// Rows that another program changes where they are leave the catalog as it is,
/// and the counter of the file too.
#[test]
fn a_join_that_is_run_again_reads_what_another_program_wrote() {
    let dir = TempDir::new();
    let path = dir.path().join("shared.ferrous");
    let here = Database::open(&path).unwrap();
    let mut ours = here.connect();
    for sql in [
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER)",
        "CREATE TABLE b (id INTEGER PRIMARY KEY, a INTEGER, s TEXT)",
        "INSERT INTO a VALUES (1, 10), (2, 20)",
        "INSERT INTO b VALUES (1, 1, 'aaa'), (2, 2, 'bbb')",
    ] {
        ours.execute(sql).unwrap();
    }
    let there = Database::open(&path).unwrap();
    let mut theirs = there.connect();
    let sql = "SELECT a.x, b.s FROM b JOIN a ON a.id = b.a WHERE b.id = 2";
    let prepared = ours.prepare(sql).unwrap();
    for turn in 0..6 {
        let (x, s) = (30 + turn, format!("t{turn:02}"));
        theirs
            .execute(&format!("UPDATE a SET x = {x} WHERE id = 2"))
            .unwrap();
        theirs
            .execute(&format!("UPDATE b SET s = '{s}' WHERE id = 2"))
            .unwrap();
        let expected = vec![vec![Some(DataType::Integer(x)), Some(DataType::Text(s))]];
        assert_eq!(prepared.query_on(&ours, params![]).unwrap().rows, expected);
        assert_eq!(ours.query(sql).unwrap().rows, expected);
    }
}

/// Where only the first rows are needed of those sorted by a column that has an
/// index, they are read in its order. Those of the same value come in the order
/// of the `FROM` all the same.
#[test]
fn the_first_rows_of_a_sorted_join_are_the_same_as_in_memory() {
    let seed = seed(20270103);
    let mut in_order = 0;
    for round in 0..rounds(12) {
        let mut rng = Rng::new(seed.wrapping_add(round as u64));
        let has = rng.pick(&["NOT NULL", "NOT NULL", ""]);
        let mut both = Both::new();
        both.run(&format!(
            "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER {has}, s TEXT {has})"
        ));
        both.run(&format!(
            "CREATE TABLE b (id INTEGER PRIMARY KEY, a INTEGER {has}, z REAL {has})"
        ));
        let many = rng.pick(&[2, 20, 400]);
        let rows = 100 + rng.below(200);
        for (table, text) in [("a", true), ("b", false)] {
            let values: Vec<String> = (0..rows)
                .map(|id| {
                    let (one, other) = (rng.below(many), rng.below(many));
                    let one = match has.is_empty() && rng.one_in(9) {
                        true => "NULL".to_string(),
                        false => one.to_string(),
                    };
                    match text {
                        true => format!("({id}, {one}, 'w{other}')"),
                        false => format!("({id}, {one}, {other}.5)"),
                    }
                })
                .collect();
            both.run(&format!("INSERT INTO {table} VALUES {}", values.join(", ")));
        }
        for (index, on) in ["a (x)", "a (s)", "b (a)", "b (z)"].iter().enumerate() {
            if !rng.one_in(4) {
                both.run(&format!("CREATE INDEX i{index} ON {on}"));
            }
        }
        for _ in 0..40 {
            let from = rng.pick(&[
                "a JOIN b ON b.a = a.id",
                "b JOIN a ON b.a = a.id",
                "b LEFT JOIN a ON b.a = a.id",
                "a LEFT JOIN b ON b.a = a.id AND b.id > 20",
                "a JOIN b ON b.a = a.id LEFT JOIN a c ON c.id = b.id",
                "b CROSS JOIN a",
            ]);
            let only = match rng.below(5) {
                0 => format!(" WHERE a.x < {}", rng.below(many + 1)),
                1 => format!(" WHERE b.id > {}", rng.below(rows)),
                2 => format!(" WHERE a.s >= 'w{}' AND b.z < 30", rng.below(many)),
                _ => String::new(),
            };
            let by = rng.pick(&["a.id", "a.x", "a.s", "b.id", "b.a", "b.z"]);
            let way = rng.pick(&[
                "",
                "",
                " DESC",
                " DESC",
                " ASC NULLS LAST",
                " DESC NULLS FIRST",
            ]);
            let sql = format!(
                "SELECT a.id, b.id, {by} FROM {from}{only} ORDER BY {by}{way} LIMIT {} OFFSET {}",
                1 + rng.below(6),
                rng.below(4)
            );
            if let Err(err) = both.check(&sql) {
                panic!(
                    "seed {seed}, round {round}\n{}\n{err}",
                    both.script.join("\n")
                );
            }
            let plan = both.plan(&sql).unwrap();
            in_order += usize::from(plan[0].contains(", IN "));
        }
    }
    assert!(
        in_order >= rounds(12) * 40 / 5,
        "only {in_order} were read in order"
    );
}

/// Something that may fail for some of the rows: the largest number there is
/// twice, or a division by zero.
fn that_may_fail(rng: &mut Rng, read: &[&str]) -> String {
    let (one, other) = (rng.pick(read), rng.pick(read));
    let (x, y) = (rng.pick(&["id", "x", "y"]), rng.pick(&["id", "x", "y"]));
    let least = rng.below(9);
    match rng.below(9) {
        0..=2 => format!("{one}.{x} * 2 > {least}"),
        7 => format!("{one}.{x} % 3 = {}", rng.below(3)),
        8 => format!("{one}.{x} / {} < {other}.{y}", rng.pick(&["2", "-1", "3"])),
        3 => format!("{one}.{x} + {other}.{y} > {least}"),
        4 => format!("{other}.{y} = {one}.{x} + 1"),
        5 => format!("12 / {one}.{x} < {least}"),
        _ => format!("({one}.{x} - 1 = {least} OR {other}.{y} IS NULL)"),
    }
}

/// What may fail is not tested for a row that something else leaves out as it is
/// written, and is for all the others: a join fails for the same rows, and says
/// the same, in whatever order its tables are read.
#[test]
fn a_join_with_what_may_fail_fails_for_the_same_rows_as_in_memory() {
    let seed = seed(20270104);
    let (mut failed, mut ran, mut with_rows, mut planned) = (0, 0, 0, 0);
    for round in 0..rounds(80) {
        let mut rng = Rng::new(seed.wrapping_add(round as u64));
        let mut both = Both::new();
        let names = ["a", "b", "c", "d"];
        let largest = rng.one_in(2);
        for name in names {
            let has = rng.pick(&["", "", "NOT NULL"]);
            both.run(&format!(
                "CREATE TABLE {name} (id INTEGER PRIMARY KEY, x INTEGER {has}, y INTEGER {has})"
            ));
            let first = rng.below(2);
            for id in 0..rng.pick(&[0, 1, 4, 9, 9, 16]) {
                let mut number = || match rng.below(24) {
                    0 | 1 if has.is_empty() => "NULL".to_string(),
                    2..=4 if largest => i64::MAX.to_string(),
                    _ => (first + rng.below(8)).to_string(),
                };
                let (x, y) = (number(), number());
                both.run(&format!("INSERT INTO {name} VALUES ({}, {x}, {y})", id + 1));
            }
            if rng.one_in(2) {
                both.run(&format!("CREATE INDEX {name}_x ON {name} (x)"));
            }
            if rng.one_in(3) {
                both.run(&format!("CREATE INDEX {name}_y ON {name} (y, x)"));
            }
        }
        for _ in 0..40 {
            let count = 2 + rng.below(3);
            let mut from = "a".to_string();
            let mut asked = Vec::new();
            for at in 1..count {
                let (one, read) = (names[at], &names[..=at]);
                let other = names[rng.below(at)];
                let x = rng.pick(&["id", "x", "y"]);
                let y = rng.pick(&["id", "x", "y"]);
                let mut says = vec![format!("{one}.{x} = {other}.{y}")];
                let way = rng.below(7);
                if rng.one_in(4) && way != 0 {
                    let at = rng.below(2);
                    says.insert(at, that_may_fail(&mut rng, read));
                }
                if rng.one_in(6) {
                    says.push(format!("{other}.x < {}", rng.below(9)));
                }
                match way {
                    0 | 1 => from += &format!(" LEFT JOIN {one} ON {}", says.join(" AND ")),
                    2..=4 => from += &format!(" JOIN {one} ON {}", says.join(" AND ")),
                    _ => {
                        from += &format!(" CROSS JOIN {one}");
                        asked.extend(says);
                    }
                }
            }
            let read = &names[..count];
            for _ in 0..1 + rng.below(2) {
                let at = rng.below(asked.len() + 1);
                asked.insert(at, that_may_fail(&mut rng, read));
            }
            for _ in 0..rng.below(3) {
                let at = rng.below(asked.len() + 1);
                let (one, x) = (rng.pick(read), rng.pick(&["id", "x", "y"]));
                let way = rng.pick(&["=", "=", "<", ">=", "<>", "IS NOT"]);
                asked.insert(at, format!("{one}.{x} {way} {}", rng.below(9)));
            }
            let only = match asked.is_empty() {
                true => String::new(),
                false => format!(" WHERE {}", asked.join(" AND ")),
            };
            let one = rng.pick(read);
            let what = rng.pick(&["COUNT(*)", "*", "a.id, b.x", "a.id, b.x * 3", "SUM(b.y)"]);
            let mut sql = format!("SELECT {what} FROM {from}{only}");
            if !what.contains('(') {
                let way = rng.pick(&["", " DESC"]);
                sql += &match rng.below(5) {
                    0 => format!(" ORDER BY {one}.x{way}"),
                    1 => format!(" ORDER BY {one}.id{way} LIMIT {}", rng.below(4)),
                    2 => format!(" LIMIT {} OFFSET {}", rng.below(4), rng.below(2)),
                    _ => String::new(),
                };
            }
            match both.check(&sql) {
                Ok(None) => failed += 1,
                Ok(Some(rows)) => {
                    ran += 1;
                    with_rows += usize::from(!rows.rows.is_empty() && what != "COUNT(*)");
                }
                Err(err) => panic!(
                    "seed {seed}, round {round}\n{}\n{err}",
                    both.script.join("\n")
                ),
            }
            let plan = both.pages.plan_select(&sql).unwrap();
            planned += usize::from(matches!(plan, PhysicalPlan::PagedJoin { .. }));
        }
    }
    let all = failed + ran;
    let seen = format!("{all}: {failed} fail, {with_rows} give rows, {planned} are planned");
    eprintln!("{seen}");
    assert!(
        failed > all / 40 && with_rows > all / 10 && planned > all / 2,
        "{seen}"
    );
}

/// Tables that are each joined to the next one by its key, written in some
/// order, of ten rows each.
fn a_chain(count: usize) -> Both {
    let mut both = Both::new();
    for at in 1..=count {
        both.run(&format!(
            "CREATE TABLE t{at} (id INTEGER PRIMARY KEY, next INTEGER, v TEXT)"
        ));
        let rows: Vec<String> = (1..=10)
            .map(|id| format!("({id}, {}, 'v{at}-{id}')", 1 + (id * 3 + at) % 10))
            .collect();
        both.run(&format!("INSERT INTO t{at} VALUES {}", rows.join(", ")));
    }
    both
}

#[test]
fn a_long_chain_is_joined_in_whatever_order_it_is_written() {
    for count in [10, 64] {
        let both = a_chain(count);
        let mut rng = Rng::new(7);
        let mut names: Vec<usize> = (1..=count).collect();
        for way in ["as it is linked", "backwards", "in any order"] {
            match way {
                "backwards" => names.reverse(),
                "in any order" => (1..count)
                    .rev()
                    .for_each(|at| names.swap(at, rng.below(at + 1))),
                _ => {}
            }
            // Each ON has what links it to those that are written before it.
            let mut from = format!("t{}", names[0]);
            for at in 1..count {
                let (one, before) = (names[at], &names[..at]);
                let mut says = Vec::new();
                if before.contains(&(one + 1)) {
                    says.push(format!("t{one}.next = t{}.id", one + 1));
                }
                if before.contains(&(one - 1)) {
                    says.push(format!("t{}.next = t{one}.id", one - 1));
                }
                if says.is_empty() {
                    says.push("1 = 1".to_string());
                }
                from += &format!(" JOIN t{one} ON {}", says.join(" AND "));
            }
            let sql = format!("SELECT t1.id, t{count}.v FROM {from} WHERE t1.id = 3");
            let steps = both.plan(&sql).unwrap();
            assert_eq!(steps.len(), count, "{way}: {steps:?}");
            assert!(
                steps.iter().all(|step| !step.starts_with("SCAN")),
                "{way}: {steps:?}"
            );
            // The engine in memory goes through all the pairs of those that
            // are written far from what links them.
            let found = match way {
                "in any order" => both.pages.query(&sql).unwrap(),
                _ => both.same(&sql),
            };
            assert_eq!(found.rows.len(), 1, "{way}");
        }
    }
}

#[test]
fn more_tables_than_are_planned_are_joined_as_they_are_written() {
    let both = a_chain(65);
    let mut from = "t1".to_string();
    for at in 2..=65 {
        from += &format!(" JOIN t{at} ON t{at}.id = t{}.next", at - 1);
    }
    let sql = format!("SELECT t1.id, t65.v FROM {from} ORDER BY t1.id");
    let plan = both.pages.plan_select(&sql).unwrap();
    assert!(matches!(plan, PhysicalPlan::GeneralFallback), "{plan:?}");
    assert_eq!(both.same(&sql).rows.len(), 10);
}

#[test]
fn a_row_without_another_is_kept_once_by_a_left_join() {
    let both = Both::of(&[
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER)",
        "CREATE TABLE b (id INTEGER PRIMARY KEY, a INTEGER, y INTEGER)",
        "CREATE INDEX b_a ON b (a)",
        "CREATE TABLE c (id INTEGER PRIMARY KEY, b INTEGER)",
        "INSERT INTO a VALUES (1, 1), (2, NULL), (3, 3), (4, 4)",
        "INSERT INTO b VALUES (1, 1, 5), (2, 1, 6), (3, 3, NULL), (4, NULL, 7)",
        "INSERT INTO c VALUES (1, 1), (2, 2), (3, 2), (4, NULL)",
    ]);
    let count = |sql: &str| both.same(sql).rows.len();
    assert_eq!(count("SELECT * FROM a LEFT JOIN b ON b.a = a.id"), 5);
    assert_eq!(
        count("SELECT * FROM a LEFT JOIN b ON b.a = a.id AND b.y > 5"),
        4
    );
    assert_eq!(
        count("SELECT * FROM a LEFT JOIN b ON b.a = a.id WHERE b.id IS NULL"),
        2
    );
    assert_eq!(
        count("SELECT * FROM a LEFT JOIN b ON b.a = a.id WHERE b.y > 5"),
        1
    );
    // What the ON says of the first table leaves no row of it out.
    assert_eq!(
        count("SELECT * FROM a LEFT JOIN b ON b.a = a.id AND a.id > 2"),
        4
    );
    assert_eq!(count("SELECT * FROM a LEFT JOIN b ON 1 = 0"), 4);
    let chain = "a LEFT JOIN b ON b.a = a.id LEFT JOIN c ON c.b = b.id";
    assert_eq!(count(&format!("SELECT * FROM {chain}")), 6);
    assert_eq!(
        count(&format!("SELECT * FROM {chain} WHERE c.id IS NULL")),
        3
    );
    let counts = both.same(&format!(
        "SELECT a.id, COUNT(b.id), COUNT(c.id), COUNT(*) FROM {chain} GROUP BY a.id"
    ));
    let number = |number| Some(DataType::Integer(number));
    assert_eq!(counts.rows[0], [number(1), number(3), number(3), number(3)]);
    assert_eq!(counts.rows[1], [number(2), number(0), number(0), number(1)]);
}

#[test]
fn a_join_that_takes_long_is_stopped() {
    let mut conn = Database::in_memory().connect();
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, x INTEGER)")
        .unwrap();
    let rows: Vec<String> = (0..3000).map(|id| format!("({id}, {})", id % 7)).collect();
    conn.execute(&format!("INSERT INTO t VALUES {}", rows.join(", ")))
        .unwrap();
    conn.set_limits(ExecutionLimits {
        timeout_ms: Some(50),
        ..ExecutionLimits::default()
    });
    for sql in [
        "SELECT COUNT(*) FROM t a CROSS JOIN t b CROSS JOIN t c WHERE a.x + b.x = c.x",
        "SELECT COUNT(*) FROM t a CROSS JOIN t b CROSS JOIN t c WHERE a.x <> b.x AND b.x < c.x",
        "SELECT a.id FROM t a JOIN t b ON b.x = a.x JOIN t c ON c.x = b.x ORDER BY c.id",
        "SELECT a.x, SUM(c.id) FROM t a JOIN t b ON b.x = a.x LEFT JOIN t c ON c.x = b.x GROUP BY a.x",
        "WITH a AS (SELECT DISTINCT id, x FROM t) \
         SELECT COUNT(*) FROM a, t b, t c WHERE a.x <> b.x AND b.x < c.x",
        // It does not end: each step finds the row that the next one starts from.
        "WITH RECURSIVE w (id, n) AS (SELECT 1, 0 UNION ALL \
         SELECT t.id, w.n + 1 FROM w JOIN t ON t.id = w.id) SELECT COUNT(*) FROM w",
        "WITH RECURSIVE w (id, n) AS (SELECT 1, 0 UNION ALL \
         SELECT t.id, w.n + 1 FROM w JOIN t ON t.id % 2900 = w.id) SELECT COUNT(*) FROM w",
    ] {
        let started = std::time::Instant::now();
        let result = conn.query(sql);
        let took = started.elapsed();
        assert!(matches!(result, Err(FerrousDBError::LimitExceeded(_))), "{sql}: {result:?}");
        assert!(took.as_secs() < 5, "{sql}: {took:?}");
    }
}

/// The entries of an index are in the order of their values, and the groups
/// are in the order of their first rows.
#[test]
fn a_group_by_that_an_index_answers_gives_the_same_rows_as_in_memory() {
    let seed = seed(20270110);
    let (mut asked, mut by_entries) = (0, 0);
    for round in 0..rounds(12) {
        let mut rng = Rng::new(seed.wrapping_add(round as u64));
        let never_null = rng.pick(&["", " NOT NULL"]);
        let mut both = Both::new();
        both.run(&format!(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, x INTEGER{never_null}, y INTEGER, r REAL)"
        ));
        both.run("CREATE TABLE names (id INTEGER PRIMARY KEY, name TEXT)");
        let on = rng.pick(&["x", "x, y", "y, x", "x DESC, y", "r, x", "x, r"]);
        both.run(&format!("CREATE INDEX one ON t ({on})"));
        if rng.one_in(2) {
            both.run("CREATE INDEX other ON t (y)");
        }
        let count = 257 + rng.below(200);
        let mut ids: Vec<usize> = (1..=count).collect();
        for at in 1..count {
            ids.swap(at, rng.below(at + 1));
        }
        let values = 2 + rng.below(40);
        let rows = ids.iter().map(|id| {
            let x = match never_null.is_empty() && rng.one_in(9) {
                true => "NULL".to_string(),
                false => rng.below(values).to_string(),
            };
            let y = match rng.one_in(9) {
                true => "NULL".to_string(),
                false => rng.below(5).to_string(),
            };
            format!("({id}, {x}, {y}, {}.5)", rng.below(6))
        });
        let rows: Vec<String> = rows.collect();
        both.run(&format!("INSERT INTO t VALUES {}", rows.join(", ")));
        let names: Vec<String> = (0..40).map(|id| format!("({id}, 'n{}')", id % 7)).collect();
        both.run(&format!("INSERT INTO names VALUES {}", names.join(", ")));
        for select in [
            "SELECT x, COUNT(*) FROM t GROUP BY x",
            "SELECT x, COUNT(*), COUNT(1) FROM t GROUP BY x HAVING COUNT(*) > 3",
            "SELECT x FROM t GROUP BY x LIMIT 3 OFFSET 1",
            "SELECT x, COUNT(y), SUM(y), MIN(y), MAX(x) FROM t GROUP BY x",
            "SELECT x, y, COUNT(*) FROM t GROUP BY x, y",
            "SELECT y, x, COUNT(*) AS n FROM t GROUP BY y, x ORDER BY n DESC LIMIT 7",
            "SELECT x, COUNT(DISTINCT y) FROM t GROUP BY x",
            "SELECT x + 1, COUNT(*) FROM t WHERE x > 1 GROUP BY x + 1",
            "SELECT x, AVG(r) FROM t GROUP BY x",
            "SELECT x, COUNT(*) FROM t WHERE y = 2 OR y IS NULL GROUP BY x",
            "SELECT x, COUNT(*) FROM t GROUP BY x ORDER BY x",
            "SELECT x, MIN(id), COUNT(*) FROM t GROUP BY x",
            "SELECT x, 10 / x FROM t GROUP BY x",
            "SELECT x, MIN(rowid), MAX(rowid) FROM t GROUP BY x",
            "SELECT x, COUNT(*) FROM t WHERE rowid % 3 = 1 GROUP BY x",
            "SELECT x, COUNT(*) FROM t GROUP BY x, rowid LIMIT 20",
            "WITH g AS (SELECT x, COUNT(*) AS n FROM t GROUP BY x) \
             SELECT g.x, n.name, g.n FROM g, names n WHERE n.id = g.x",
            "SELECT n.name, g.n FROM names n LEFT JOIN \
             (SELECT x, COUNT(*) AS n FROM t GROUP BY x) g ON g.x = n.id",
            "SELECT a.x, a.n, b.n FROM (SELECT x, COUNT(*) AS n FROM t GROUP BY x) a \
             JOIN (SELECT y, COUNT(*) AS n FROM t GROUP BY y) b ON b.y = a.x",
        ] {
            let told = |err: String| format!("seed {seed}, round {round}, on ({on})\n{err}");
            let rows = both
                .check(select)
                .unwrap_or_else(|err| panic!("{}", told(err)));
            let again = both
                .check(select)
                .unwrap_or_else(|err| panic!("{}", told(err)));
            assert_eq!(rows, again, "{}", told(select.to_string()));
            asked += 1;
            by_entries += match both.pages.plan_select(select) {
                Ok(PhysicalPlan::PagedJoin { .. }) => 1,
                _ => 0,
            };
        }
    }
    eprintln!("{asked} asked, {by_entries} by the entries of an index");
    assert!(by_entries > asked / 8, "{by_entries} of {asked}");
}

/// An index of one column has no entry for a row without a value there, and
/// one of several does.
#[test]
fn rows_without_a_value_are_counted_whatever_index_there_is() {
    for index in ["b (x)", "b (x, y)", "b (y, x)", "b (x DESC)"] {
        let both = Both::of(&[
            "CREATE TABLE a (id INTEGER PRIMARY KEY)",
            "CREATE TABLE b (x INTEGER, y INTEGER)",
            &format!("CREATE INDEX i ON {index}"),
            "INSERT INTO a VALUES (1), (2)",
            "INSERT INTO b VALUES (1, NULL), (NULL, 1), (NULL, NULL), (1, 1), (1, 1), (2, 3)",
        ]);
        for (sql, expected) in [
            ("SELECT COUNT(*) FROM a CROSS JOIN b", 12),
            ("SELECT COUNT(b.x) FROM a CROSS JOIN b", 8),
            ("SELECT COUNT(*) FROM a JOIN b ON b.x = a.id", 4),
            ("SELECT COUNT(*) FROM a CROSS JOIN b WHERE b.x IS NULL", 4),
            ("SELECT COUNT(*) FROM a LEFT JOIN b ON b.y = a.id", 4),
        ] {
            let found = both.same(sql);
            assert_eq!(
                found.rows[0][0],
                Some(DataType::Integer(expected)),
                "{index}: {sql}"
            );
        }
        both.same("SELECT b.x, COUNT(*) FROM a CROSS JOIN b GROUP BY b.x");
        both.same("SELECT a.id, b.x FROM a CROSS JOIN b ORDER BY b.x DESC LIMIT 5");
    }
}

/// What a number that is written divides always has a value, so that it is not
/// waited for. Only the smallest number divided by -1 has none.
#[test]
fn what_may_fail_is_asked_of_every_row_that_it_is_written_for() {
    let both = Both::of(&[
        "CREATE TABLE a (id INTEGER PRIMARY KEY, x INTEGER NOT NULL)",
        "CREATE TABLE b (id INTEGER PRIMARY KEY, a INTEGER NOT NULL, y INTEGER NOT NULL)",
        "CREATE INDEX b_a ON b (a)",
        "INSERT INTO a VALUES (1, 5), (2, 6), (3, 7)",
        "INSERT INTO b VALUES (1, 1, 4), (2, 1, -9223372036854775807 - 1), (3, 2, 9), (4, 9, 0)",
    ]);
    let first = |sql: &str| both.plan(sql).unwrap()[0].clone();
    let by_key = "SEARCH a USING PRIMARY KEY (id = ?)";
    // Nothing of these may fail.
    for says in ["b.y % 2 = 0", "b.y / 2 < 9", "b.y % -1 = 0"] {
        let sql =
            format!("SELECT a.id, b.id FROM a JOIN b ON b.a = a.id AND {says} WHERE a.id = 1");
        assert_eq!(first(&sql), by_key, "{says}");
        assert_eq!(both.same(&sql).rows.len(), 2, "{says}");
    }
    // It is written after what leaves the rows out that it fails for.
    let sql = "SELECT b.id FROM a CROSS JOIN b WHERE a.id = 2 AND b.a = a.id AND b.y / -1 < 0";
    assert_eq!(first(sql), by_key);
    assert_eq!(both.same(sql).rows.len(), 1);
    // And here before it.
    for sql in [
        "SELECT b.id FROM a CROSS JOIN b WHERE b.a = a.id AND b.y / -1 < 0 AND a.id = 2",
        "SELECT b.id FROM a JOIN b ON b.a = a.id AND b.y / -1 < 0 WHERE a.id = 2",
        "SELECT b.id FROM a CROSS JOIN b WHERE 1 / b.y < 2 AND b.a = a.id",
        "SELECT b.id FROM a CROSS JOIN b WHERE b.a = a.id AND b.y - 1 < 9 LIMIT 1",
    ] {
        assert_eq!(both.check(sql), Ok(None), "{sql}");
    }
    // No row of `a` goes with the one that it fails for.
    let sql = "SELECT b.id FROM a CROSS JOIN b WHERE b.a = a.id AND 1 / b.y = 0";
    assert_eq!(both.same(sql).rows.len(), 3);
}
