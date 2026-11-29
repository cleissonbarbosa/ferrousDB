//! End-to-end checks of `SELECT`, from the SQL text to the rows returned.

use std::{cmp::Ordering, collections::HashMap, process::Command};

use ferrous_db::{DataType, FerrousDB, FerrousDBError, Output, PageResult, ResultSet, Row};

fn integer(value: i64) -> Option<DataType> {
    Some(DataType::Integer(value))
}

fn text(value: &str) -> Option<DataType> {
    Some(DataType::Text(value.to_string()))
}

/// A database on which each of `statements` was run.
fn database(statements: &[&str]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    for statement in statements {
        db.execute_sql(statement)
            .unwrap_or_else(|err| panic!("{}: {}", statement, err));
    }
    db
}

fn users() -> FerrousDB {
    database(&[
        "CREATE TABLE users (name TEXT, age INT, city TEXT)",
        "INSERT INTO users (name, age, city) VALUES ('Alice', 30, 'Porto')",
        "INSERT INTO users (city, age, name) VALUES ('Lisboa', 9, 'Bob')",
        "INSERT INTO users (name, age) VALUES ('', 100)",
        "INSERT INTO users (name, city) VALUES ('Dávid', 'Porto')",
    ])
}

fn query(db: &FerrousDB, sql: &str) -> ResultSet {
    db.query(sql)
        .unwrap_or_else(|err| panic!("{}: {}", sql, err))
}

fn page(result: PageResult<'_>) -> Vec<&Row> {
    match result {
        PageResult::Page(rows) => rows,
        PageResult::TableNotFound => panic!("table not found"),
        PageResult::PageOutOfRange => panic!("page out of range"),
    }
}

#[test]
fn execute_returns_what_each_kind_of_statement_produced() {
    let mut db = users();

    assert_eq!(
        db.execute("CREATE TABLE logs (msg TEXT)").unwrap(),
        Output::Done("Table 'logs' created successfully".to_string())
    );
    assert!(matches!(
        db.execute("INSERT INTO logs (msg) VALUES ('x')").unwrap(),
        Output::Affected { rows: 1, .. }
    ));
    assert!(matches!(
        db.execute("UPDATE users SET age = 31 WHERE age > 9")
            .unwrap(),
        Output::Affected { rows: 2, .. }
    ));
    assert!(matches!(
        db.execute("DELETE FROM users WHERE city = 'Lisboa'")
            .unwrap(),
        Output::Affected { rows: 1, .. }
    ));
    assert_eq!(
        db.execute("SELECT name, age FROM users ORDER BY name DESC")
            .unwrap(),
        Output::Rows(ResultSet {
            columns: vec!["name".to_string(), "age".to_string()],
            rows: vec![
                vec![text("Dávid"), None],
                vec![text("Alice"), integer(31)],
                vec![text(""), integer(31)],
            ],
        })
    );
}

#[test]
fn execute_sql_returns_the_rows_as_an_aligned_table() {
    let mut db = users();

    assert_eq!(
        db.execute_sql("SELECT * FROM users").unwrap(),
        "name  |  age | city\n\
         ------+------+-------\n\
         Alice |   30 | Porto\n\
         Bob   |    9 | Lisboa\n\
         \u{20}     |  100 | NULL\n\
         Dávid | NULL | Porto\n\
         (4 rows)"
    );
    assert_eq!(
        db.execute_sql("SELECT COUNT(*) AS n FROM users").unwrap(),
        "n\n-\n4\n(1 row)"
    );
    assert_eq!(
        db.execute_sql("DELETE FROM users WHERE age = 9").unwrap(),
        "1 row(s) deleted from table 'users'"
    );
}

#[test]
fn a_query_needs_no_mutable_access_and_only_runs_select() {
    let db = users();

    assert_eq!(
        query(&db, "SELECT age, name AS who, age FROM users LIMIT 1"),
        ResultSet {
            columns: ["age", "who", "age"].map(str::to_string).to_vec(),
            rows: vec![vec![integer(30), text("Alice"), integer(30)]],
        }
    );
    for sql in [
        "DELETE FROM users",
        "UPDATE users SET age = 1",
        "INSERT INTO users (name) VALUES ('x')",
        "CREATE TABLE logs (msg TEXT)",
        "SELECT nome FROM users",
        "SELECT * FROM missing",
    ] {
        assert!(db.query(sql).is_err(), "{}", sql);
    }
    assert!(matches!(
        db.query("SELECT * FROM missing"),
        Err(FerrousDBError::TableNotFound(table)) if table == "missing"
    ));
}

#[test]
fn a_select_that_fails_changes_nothing() {
    let mut db = users();
    let before = db.clone();
    for sql in [
        "SELECT nome FROM users",
        "SELECT name FROM users ORDER BY nome",
        "SELECT name FROM users GROUP BY city",
        "SELECT AVG(age) FROM users",
        "SELECT name FROM users LIMIT 'x'",
        "SELECT name FROM users JOIN users ON true",
        "SELECT name FROM users FETCH FIRST 1 ROWS ONLY",
        "SELECT SUM(name) FROM users",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{}", sql);
    }
    assert!(db == before);
}

#[test]
fn without_a_limit_every_row_is_returned() {
    let mut db = database(&["CREATE TABLE numbers (n INT)"]);
    let table = db.tables.get_mut("numbers").unwrap();
    table.rows = (0..2500)
        .map(|n| Row {
            data: HashMap::from([("n".to_string(), DataType::Integer(n))]),
        })
        .collect();

    assert_eq!(query(&db, "SELECT * FROM numbers").rows.len(), 2500);
    assert_eq!(
        query(&db, "SELECT n FROM numbers OFFSET 2499").rows,
        [[integer(2499)]]
    );
    assert_eq!(
        query(
            &db,
            "SELECT n FROM numbers ORDER BY n DESC LIMIT 1 OFFSET 7"
        )
        .rows,
        [[integer(2492)]]
    );
    assert_eq!(
        query(&db, "SELECT COUNT(*), SUM(n) FROM numbers").rows,
        [[integer(2500), integer(2499 * 1250)]]
    );
}

#[test]
fn a_sum_out_of_range_is_an_error_and_not_a_panic() {
    let db = database(&[
        "CREATE TABLE t (n INT)",
        "INSERT INTO t (n) VALUES (9223372036854775807)",
        "INSERT INTO t (n) VALUES (1)",
    ]);
    let err = db.query("SELECT SUM(n) FROM t").unwrap_err().to_string();
    assert!(err.contains("SUM(n)"), "{}", err);
    assert_eq!(
        query(&db, "SELECT SUM(n) FROM t WHERE n > 1").rows,
        [[integer(i64::MAX)]]
    );
}

#[test]
fn the_library_prints_nothing_of_its_own() {
    const CHILD: &str = "FERROUS_DB_SELECT_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let mut db = users();
        db.execute_sql("SELECT * FROM users").unwrap();
        db.execute_sql("SELECT * FROM users LIMIT 1 OFFSET 1")
            .unwrap();
        return;
    }
    // The same test again, with the output of the library left uncaptured.
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["the_library_prints_nothing_of_its_own", "--exact"])
        .arg("--nocapture")
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("1 passed"), "{}", stdout);
    assert!(!stdout.contains("Alice"), "{}", stdout);
    assert!(!stdout.contains("Page"), "{}", stdout);
}

#[test]
fn pages_are_sorted_by_type_and_grouped_in_insertion_order() {
    let db = users();
    let ages = |rows: Vec<&Row>| -> Vec<String> {
        rows.iter()
            .map(|row| match row.data.get("age") {
                Some(age) => age.get_value(),
                None => "-".to_string(),
            })
            .collect()
    };
    let by = |column: &str, ascending| Some((column.to_string(), ascending));

    let sorted = page(db.get_page("users", 1, 10, None, by("age", true)));
    assert_eq!(ages(sorted), ["-", "9", "30", "100"]);
    let sorted = page(db.get_page("users", 1, 10, None, by("age", false)));
    assert_eq!(ages(sorted), ["100", "30", "9", "-"]);
    let sorted = page(
        db.get_page_where("users", Some("age > 0"), 2, 2, None, by("age", true))
            .unwrap(),
    );
    assert_eq!(ages(sorted), ["100"]);

    // The first row of Porto, of Lisboa and of no city, every time.
    for _ in 0..20 {
        let grouped = page(db.get_page("users", 1, 10, Some("city".to_string()), None));
        assert_eq!(ages(grouped), ["30", "9", "100"]);
    }
    let grouped = page(db.get_page("users", 1, 2, Some("city".to_string()), by("age", false)));
    assert_eq!(ages(grouped), ["100", "30"]);

    // There is no way to report an unknown column but in `get_page_where`.
    let ignored = db.get_page("users", 1, 10, Some("x".to_string()), by("y", false));
    assert_eq!(ages(page(ignored)), ["30", "9", "100", "-"]);
    assert!(matches!(
        db.get_page_where("users", None, 1, 10, None, by("y", true)),
        Err(FerrousDBError::ColumnNotFound(column)) if column == "y"
    ));
    assert!(matches!(
        db.get_page_where("users", None, 1, 10, Some("x".to_string()), None),
        Err(FerrousDBError::ColumnNotFound(column)) if column == "x"
    ));
    assert!(matches!(
        db.get_page("users", 3, 2, None, None),
        PageResult::PageOutOfRange
    ));
    assert!(matches!(
        db.get_page("users", usize::MAX, usize::MAX, None, by("age", true)),
        PageResult::PageOutOfRange
    ));
    assert_eq!(db.total_pages("users", 3), Some(2));
}

/// A small generator of numbers that are the same on every run.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: u64) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) % bound
    }

    fn one_in(&mut self, bound: u64) -> bool {
        self.below(bound) == 0
    }

    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }
}

const COLUMNS: [&str; 4] = ["id", "n", "word", "flag"];

type Record = Vec<Option<DataType>>;

/// Rows with many repeated values and `NULL`s in all columns but the first,
/// in a database and as a plain list. `n` is small or one of `extremes`.
fn random_table(random: &mut Random, count: u64, extremes: &[i64]) -> (FerrousDB, Vec<Record>) {
    let mut db = database(&["CREATE TABLE t (id INT, n INT, word TEXT, flag BOOLEAN)"]);
    let words = ["", "a", "B", "b", "ab", "é", "10", "9"];
    let mut records = Vec::new();
    for id in 0..count {
        let n = match random.below(10) {
            0 | 1 => None,
            2 => integer(random.pick(extremes)),
            _ => integer(random.below(25) as i64 - 12),
        };
        let word = match random.one_in(5) {
            true => None,
            false => text(random.pick(&words)),
        };
        let flag = match random.one_in(4) {
            true => None,
            false => Some(DataType::Boolean(random.one_in(2))),
        };
        records.push(vec![integer(id as i64), n, word, flag]);
    }
    db.tables.get_mut("t").unwrap().rows = records
        .iter()
        .map(|record| Row {
            data: COLUMNS
                .iter()
                .zip(record)
                .filter_map(|(name, value)| Some((name.to_string(), value.clone()?)))
                .collect(),
        })
        .collect();
    (db, records)
}

#[derive(Clone)]
struct ModelKey {
    column: usize,
    descending: bool,
    /// `None` when the statement says nothing about it.
    nulls_first: Option<bool>,
}

impl ModelKey {
    fn random(random: &mut Random, columns: &[usize]) -> Self {
        ModelKey {
            column: random.pick(columns),
            descending: random.one_in(2),
            nulls_first: random.pick(&[None, Some(true), Some(false)]),
        }
    }

    fn sql(&self, name: &str) -> String {
        let order = if self.descending { " DESC" } else { "" };
        let nulls = match self.nulls_first {
            None => "",
            Some(true) => " NULLS FIRST",
            Some(false) => " NULLS LAST",
        };
        format!("{}{}{}", name, order, nulls)
    }

    /// Whether `left` goes strictly before `right`.
    fn is_before(&self, left: &Option<DataType>, right: &Option<DataType>) -> bool {
        let nulls_first = self.nulls_first.unwrap_or(!self.descending);
        match (left, right) {
            (None, None) => false,
            (None, Some(_)) => nulls_first,
            (Some(_), None) => !nulls_first,
            (Some(left), Some(right)) => {
                let ordering = match (left, right) {
                    (DataType::Integer(left), DataType::Integer(right)) => left.cmp(right),
                    (DataType::Text(left), DataType::Text(right)) => {
                        left.chars().cmp(right.chars())
                    }
                    (DataType::Boolean(left), DataType::Boolean(right)) => {
                        u8::from(*left).cmp(&u8::from(*right))
                    }
                    _ => panic!("a column holds {:?} and {:?}", left, right),
                };
                match self.descending {
                    true => ordering == Ordering::Greater,
                    false => ordering == Ordering::Less,
                }
            }
        }
    }
}

/// `records` in the order of `keys`: an insertion sort, which is plainly
/// stable.
fn model_sort(records: &[Record], keys: &[ModelKey]) -> Vec<Record> {
    let is_before = |left: &Record, right: &Record| {
        for key in keys {
            let (left, right) = (&left[key.column], &right[key.column]);
            if key.is_before(left, right) {
                return true;
            }
            if key.is_before(right, left) {
                return false;
            }
        }
        false
    };
    let mut sorted: Vec<Record> = Vec::new();
    for record in records {
        let mut position = sorted.len();
        while position > 0 && is_before(record, &sorted[position - 1]) {
            position -= 1;
        }
        sorted.insert(position, record.clone());
    }
    sorted
}

fn model_distinct(records: Vec<Record>) -> Vec<Record> {
    let mut distinct: Vec<Record> = Vec::new();
    for record in records {
        if !distinct.contains(&record) {
            distinct.push(record);
        }
    }
    distinct
}

/// A `LIMIT` and `OFFSET` as SQL, and what they leave of `records`.
fn random_slice(random: &mut Random, records: Vec<Record>) -> (String, Vec<Record>) {
    let most = records.len() as u64 + 3;
    let limit = match random.one_in(3) {
        true => None,
        false => Some(random.below(most) as usize),
    };
    let offset = match random.one_in(3) {
        true => None,
        false => Some(random.below(most) as usize),
    };
    let mut sql = String::new();
    if let Some(limit) = limit {
        sql.push_str(&format!(" LIMIT {}", limit));
    }
    if let Some(offset) = offset {
        sql.push_str(&format!(" OFFSET {}", offset));
    }
    let mut kept = Vec::new();
    for (position, record) in records.into_iter().enumerate() {
        let offset = offset.unwrap_or(0);
        if position >= offset && limit.is_none_or(|limit| position - offset < limit) {
            kept.push(record);
        }
    }
    (sql, kept)
}

#[test]
fn random_queries_agree_with_a_simple_model() {
    let mut random = Random(0x5EED_0001);
    for round in 0..400 {
        let count = random.pick(&[0, 1, 7, 60]);
        let (db, records) = random_table(&mut random, count, &[i64::MIN, i64::MAX]);

        let selected: Vec<usize> = (0..1 + random.below(4))
            .map(|_| random.below(4) as usize)
            .collect();
        let distinct = random.one_in(3);
        // DISTINCT can only be ordered by what it selects.
        let sortable = if distinct {
            selected.clone()
        } else {
            vec![0, 1, 2, 3]
        };
        let keys: Vec<ModelKey> = (0..random.below(4))
            .map(|_| ModelKey::random(&mut random, &sortable))
            .collect();

        let mut expected: Vec<Record> = model_sort(&records, &keys)
            .iter()
            .map(|record| selected.iter().map(|c| record[*c].clone()).collect())
            .collect();
        if distinct {
            expected = model_distinct(expected);
        }
        let (slice, expected) = random_slice(&mut random, expected);

        let names: Vec<&str> = selected.iter().map(|column| COLUMNS[*column]).collect();
        let mut sql = format!(
            "SELECT {}{} FROM t",
            if distinct { "DISTINCT " } else { "" },
            names.join(", ")
        );
        if !keys.is_empty() {
            let keys: Vec<String> = keys
                .iter()
                .map(|key| key.sql(COLUMNS[key.column]))
                .collect();
            sql.push_str(&format!(" ORDER BY {}", keys.join(", ")));
        }
        sql.push_str(&slice);

        let result = query(&db, &sql);
        assert_eq!(result.columns, names, "round {}: {}", round, sql);
        assert_eq!(result.rows, expected, "round {}: {}", round, sql);
    }
}

#[test]
fn random_groups_agree_with_a_simple_model() {
    let mut random = Random(0x5EED_0002);
    for round in 0..400 {
        let count = random.pick(&[0, 1, 7, 60]);
        let (db, records) = random_table(&mut random, count, &[-99, 99]);

        let keys: Vec<usize> = (0..random.below(3))
            .map(|_| 1 + random.below(3) as usize)
            .collect();
        let mut groups: Vec<(Record, Vec<&Record>)> = Vec::new();
        if keys.is_empty() {
            groups.push((Vec::new(), Vec::new()));
        }
        for record in &records {
            let key: Record = keys.iter().map(|column| record[*column].clone()).collect();
            match groups.iter_mut().find(|(other, _)| *other == key) {
                Some((_, members)) => members.push(record),
                None => groups.push((key, vec![record])),
            }
        }

        // The keys, then the aggregates in the order they are selected below.
        let rows: Vec<Record> = groups
            .into_iter()
            .map(|(key, members)| {
                let values = |column: usize| -> Vec<DataType> {
                    members
                        .iter()
                        .filter_map(|record| record[column].clone())
                        .collect()
                };
                let numbers: Vec<i64> = values(1)
                    .iter()
                    .map(|value| value.get_value().parse().unwrap())
                    .collect();
                let words: Vec<String> = values(2).iter().map(DataType::get_value).collect();
                let mut flags = values(3);
                flags.sort_by_key(DataType::get_value);
                flags.dedup();

                let mut row = key;
                row.push(integer(members.len() as i64));
                row.push(integer(words.len() as i64));
                row.push(match numbers.is_empty() {
                    true => None,
                    false => integer(numbers.iter().sum()),
                });
                row.push(numbers.iter().min().and_then(|n| integer(*n)));
                row.push(words.iter().max().and_then(|word| text(word)));
                row.push(integer(flags.len() as i64));
                row
            })
            .collect();

        let mut names: Vec<String> = keys.iter().map(|key| COLUMNS[*key].to_string()).collect();
        let group_by = names.join(", ");
        for aggregate in [
            "COUNT(*)",
            "COUNT(word)",
            "SUM(n)",
            "MIN(n)",
            "MAX(word)",
            "COUNT(DISTINCT flag)",
        ] {
            names.push(aggregate.to_string());
        }

        let mut sql = format!("SELECT {} FROM t", names.join(", "));
        if !group_by.is_empty() {
            sql.push_str(&format!(" GROUP BY {}", group_by));
        }
        let least = random.below(4) as i64;
        let rows = if random.one_in(2) {
            sql.push_str(&format!(" HAVING COUNT(*) >= {}", least));
            let count = keys.len();
            rows.into_iter()
                .filter(|row| matches!(row[count], Some(DataType::Integer(n)) if n >= least))
                .collect()
        } else {
            rows
        };
        let columns: Vec<usize> = (0..names.len()).collect();
        let order: Vec<ModelKey> = (0..random.below(4))
            .map(|_| ModelKey::random(&mut random, &columns))
            .collect();
        if !order.is_empty() {
            // Each key by its position or by what it is.
            let order: Vec<String> = order
                .iter()
                .map(|key| match random.one_in(2) {
                    true => key.sql(&(key.column + 1).to_string()),
                    false => key.sql(&names[key.column]),
                })
                .collect();
            sql.push_str(&format!(" ORDER BY {}", order.join(", ")));
        }
        let (slice, expected) = random_slice(&mut random, model_sort(&rows, &order));
        sql.push_str(&slice);

        let result = query(&db, &sql);
        assert_eq!(result.columns, names, "round {}: {}", round, sql);
        assert_eq!(result.rows, expected, "round {}: {}", round, sql);
    }
}
