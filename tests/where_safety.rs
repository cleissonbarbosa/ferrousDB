//! Conditions select exactly the rows they were written for, whatever text
//! they hold, and no statement, however long or deep, aborts the process.

use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

use ferrous_db::{
    command::{Inserted, SQLCommand},
    sql_parser::parse_sql,
    ColumnSchema, Constraint, DataType, FerrousDB, FerrousDBError, PageResult,
};

/// A directory of its own for one test, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ferrous_db-where-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn db_file(&self) -> PathBuf {
        self.0.join("data.ferrous")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A small generator of repeatable pseudo-random numbers (xorshift64).
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }

    /// A short text made mostly of the characters that are easy to get wrong.
    fn text(&mut self) -> String {
        const PIECES: [&str; 24] = [
            "'",
            "'",
            "''",
            "\"",
            "\\",
            "\\'",
            "`",
            "\n",
            "\r\n",
            "\t",
            "\0",
            " ",
            "a",
            "B",
            "0",
            "é",
            "漢",
            "😀",
            "%",
            "--",
            "/*",
            ";",
            " OR 1 = 1",
            "NULL",
        ];
        let length = self.below(6);
        (0..length)
            .map(|_| PIECES[self.below(PIECES.len())])
            .collect()
    }
}

/// `text` as an SQL literal.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn run(db: &mut FerrousDB, statement: &str) -> String {
    db.execute_sql(statement)
        .unwrap_or_else(|err| panic!("{}: {}", statement, err))
}

fn db_with(statements: &[&str]) -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    for statement in statements {
        run(&mut db, statement);
    }
    db
}

/// The `id`s of the rows of `t` that `condition` selects, in row order, going
/// through the whole path of a SELECT and through the text it keeps.
fn select(db: &FerrousDB, condition: &str) -> Vec<String> {
    let statement = format!("SELECT id FROM t WHERE {}", condition);
    let result = db
        .query(&statement)
        .unwrap_or_else(|err| panic!("{}: {}", statement, err));
    let ids: Vec<String> = result
        .rows
        .iter()
        .map(|row| row[0].as_ref().unwrap().get_value())
        .collect();

    let Ok(SQLCommand::SelectFrom(select)) = parse_sql(&statement) else {
        panic!("{} is not a SELECT", statement);
    };
    let text = select.condition.expect("the condition was lost");
    match db.get_page_where("t", Some(&text), 1, 100_000, None, None) {
        Ok(PageResult::Page(rows)) => {
            let in_page: Vec<String> = (rows.iter())
                .map(|row| db.tables["t"].value(row, "id").unwrap().get_value())
                .collect();
            assert_eq!(in_page, ids, "{} was kept as {}", statement, text);
        }
        _ => panic!("{} was kept as {}", statement, text),
    }
    ids
}

/// The error of a SELECT with `condition`, whichever step finds it.
fn select_error(db: &mut FerrousDB, condition: &str) -> FerrousDBError {
    let statement = format!("SELECT * FROM t WHERE {}", condition);
    match db.execute_sql(&statement) {
        Ok(_) => panic!("{} was accepted", statement),
        Err(err) => err,
    }
}

fn people() -> FerrousDB {
    db_with(&[
        "CREATE TABLE t (id INT, name TEXT, age INT, active BOOLEAN)",
        "INSERT INTO t (id, name, age, active) VALUES (1, 'Alice', 30, true)",
        "INSERT INTO t (id, name, age, active) VALUES (2, 'Bob', 25, false)",
        "INSERT INTO t (id, name, age, active) VALUES (3, 'name', 41, true)",
        "INSERT INTO t (id, name, active) VALUES (4, '30', false)",
    ])
}

#[test]
fn a_condition_compares_with_exactly_the_text_written() {
    let mut random = Random(0x5eed);
    let mut texts: HashSet<String> = ["", "'", "''", "a'b", "a''b", "a'''b", "\\", "\\'", "'\\"]
        .map(String::from)
        .into_iter()
        .collect();
    while texts.len() < 150 {
        texts.insert(random.text());
    }
    let texts: Vec<String> = texts.into_iter().collect();

    let mut db = db_with(&["CREATE TABLE t (id INT, n TEXT, hits INT)"]);
    for (id, text) in texts.iter().enumerate() {
        let statement = format!(
            "INSERT INTO t (id, n, hits) VALUES ({}, {}, 0)",
            id,
            quoted(text)
        );
        run(&mut db, &statement);
    }

    for (id, text) in texts.iter().enumerate() {
        let id = id.to_string();
        assert_eq!(
            select(&db, &format!("n = {}", quoted(text))),
            [id.as_str()],
            "{text:?}"
        );
        let others = select(&db, &format!("NOT ({} = n)", quoted(text)));
        assert_eq!(others.len(), texts.len() - 1, "{text:?}");
        assert!(!others.contains(&id), "{text:?}");
        let smaller = texts.iter().filter(|other| *other < text).count();
        assert_eq!(
            select(&db, &format!("n < {}", quoted(text))).len(),
            smaller,
            "{text:?}"
        );

        let update = format!("UPDATE t SET hits = {} WHERE n = {}", id, quoted(text));
        assert_eq!(run(&mut db, &update), "1 row(s) updated in table 't'");
        let table = &db.tables["t"];
        let row = &table.rows[id.parse::<usize>().unwrap()];
        let hits = table.value(row, "hits").unwrap().get_value();
        assert_eq!(hits, id, "{text:?}");
    }

    let mut left: HashSet<&String> = texts.iter().collect();
    for text in &texts {
        let delete = format!("DELETE FROM t WHERE n = {}", quoted(text));
        assert_eq!(run(&mut db, &delete), "1 row(s) deleted from table 't'");
        left.remove(text);
        let table = &db.tables["t"];
        assert_eq!(table.rows.len(), left.len());
        let n = |row| table.value(row, "n").unwrap().get_value();
        assert!(
            table.rows.iter().all(|row| left.contains(&n(row))),
            "{text:?}"
        );
    }
}

#[test]
fn a_backslash_before_a_quote_does_not_end_the_text() {
    let mut db = db_with(&["CREATE TABLE t (id INT, b TEXT)"]);
    let others = [r"x\", r"x\'", "x", "", r"x\'' OR 1=1 --"];
    for (id, text) in others.iter().enumerate() {
        let insert = format!("INSERT INTO t (id, b) VALUES ({}, {})", id, quoted(text));
        run(&mut db, &insert);
    }

    let condition = r"b = 'x\'' OR 1=1 --'";
    assert_eq!(
        run(&mut db, &format!("DELETE FROM t WHERE {}", condition)),
        "0 row(s) deleted from table 't'"
    );
    assert_eq!(
        run(&mut db, &format!("UPDATE t SET id = 9 WHERE {}", condition)),
        "0 row(s) updated in table 't'"
    );
    assert!(select(&db, condition).is_empty());
    let having = r"SELECT b FROM t GROUP BY b HAVING b = 'x\'' OR 1=1 --'";
    assert!(db.query(having).unwrap().rows.is_empty());

    run(
        &mut db,
        r"INSERT INTO t (id, b) VALUES (7, 'x\'' OR 1=1 --')",
    );
    assert_eq!(select(&db, condition), ["7"]);
    assert_eq!(db.query(having).unwrap().rows.len(), 1);
    assert_eq!(
        run(&mut db, r"DELETE FROM t WHERE b = 'x\'' OR 1=1 --'"),
        "1 row(s) deleted from table 't'"
    );
    assert_eq!(db.tables["t"].rows.len(), others.len());
}

#[test]
fn nothing_after_a_statement_is_left_unread() {
    let mut db = people();
    let before = db.clone();
    for rest in [
        "END",
        "END WHERE id = 2",
        "END; DELETE FROM t",
        "END garbage 'x'",
        "; END WHERE id = 2",
        "WHERE id = 2 END",
        "WHERE id = 2 END AND id = 3",
        "WHERE id = 2 END OR 1 = 1",
        "WHERE id = 2 garbage",
        "WHERE id = 2 1_000",
        "WHERE id = 2 'x'",
        "WHERE id = 2)",
        "; DELETE FROM t WHERE id = 2",
        "; garbage",
    ] {
        for statement in [
            "DELETE FROM t",
            "UPDATE t SET age = 1",
            "SELECT * FROM t",
            "CREATE TABLE u (a INT)",
            "INSERT INTO t (id) VALUES (9)",
        ] {
            let statement = format!("{} {}", statement, rest);
            assert!(
                matches!(
                    db.execute_sql(&statement),
                    Err(FerrousDBError::ParseError(_))
                ),
                "{}",
                statement
            );
            assert!(db == before, "{}", statement);
        }
        assert!(db
            .delete_from("t", Some(format!("id = 2 {}", rest)))
            .is_err());
        assert!(db == before);
    }

    // What ends a statement, or means nothing, may follow it.
    for rest in ["", ";", " ; ;", " -- END", " /* END */ ;", "\n\n"] {
        let statement = format!("DELETE FROM t WHERE id = 100{}", rest);
        assert_eq!(run(&mut db, &statement), "0 row(s) deleted from table 't'");
    }
    // `END` is also a name.
    run(&mut db, "CREATE TABLE v (\"end\" INT)");
    run(&mut db, "DELETE FROM v WHERE \"end\" = 1");
}

#[test]
fn words_the_parser_reads_and_forgets_are_refused_in_a_create_table() {
    let mut db = db_with(&[]);
    for statement in [
        "CREATE OR ALTER TABLE t (a INT)",
        "CREATE LOCAL TABLE t (a INT)",
        "CREATE TABLE t (a INT GENERATED)",
        "CREATE TABLE t (a INT GENERATED, b INT)",
        "CREATE TABLE t (a INT NOT NULL GENERATED ALWAYS AS)",
        "CREATE TABLE t LIKE x. (a INT)",
        "CREATE TABLE t CLONE x. (a INT)",
    ] {
        assert!(
            matches!(
                db.execute_sql(statement),
                Err(FerrousDBError::ParseError(_))
            ),
            "{}",
            statement
        );
    }
    assert!("a INT GENERATED".parse::<ColumnSchema>().is_err());
    assert!(db.tables.is_empty());

    // The same words, where they mean something.
    run(
        &mut db,
        "create table t (generated int not null, \"LIKE\" text check (\"LIKE\" <> 'GENERATED ''x'' \\'),
         clone integer primary key, -- CLONE
         unique (generated), alter bool)",
    );
    assert_eq!(db.tables["t"].schema.len(), 4);
}

#[test]
fn a_check_compares_with_exactly_the_text_written() {
    let mut random = Random(0xc4ec);
    let dir = TempDir::new();
    let texts: HashSet<String> = (0..20).map(|_| random.text()).collect();
    {
        let mut db = FerrousDB::open(dir.db_file()).unwrap();
        for (number, text) in texts.iter().enumerate() {
            let statement = format!(
                "CREATE TABLE t{} (n TEXT CHECK (n = {}))",
                number,
                quoted(text)
            );
            run(&mut db, &statement);
        }
    }
    // The CHECK is read back from the file.
    let mut db = FerrousDB::open(dir.db_file()).unwrap();
    for (number, text) in texts.iter().enumerate() {
        let insert =
            |value: &str| format!("INSERT INTO t{} (n) VALUES ({})", number, quoted(value));
        for other in texts.iter().filter(|other| *other != text) {
            assert!(
                db.execute_sql(&insert(other)).is_err(),
                "{other:?} {text:?}"
            );
        }
        run(&mut db, &insert(text));
    }
}

#[test]
fn double_quotes_in_a_condition_mark_a_name_on_both_sides() {
    let mut db = people();

    assert_eq!(select(&db, "\"age\" = 30"), ["1"]);
    assert_eq!(select(&db, "30 = \"age\""), ["1"]);
    assert_eq!(select(&db, "\"name\" = 'name'"), ["3"]);
    // Compares the column with itself, not with the text.
    assert_eq!(select(&db, "name = \"name\""), ["1", "2", "3", "4"]);
    assert_eq!(select(&db, "\"active\" AND NOT \"age\" = 41"), ["1"]);
    assert_eq!(select(&db, "\"age\" IS NULL"), ["4"]);
    for condition in [
        "name = \"Alice\"",
        "\"Alice\" = name",
        "\"nome\" IS NULL",
        "\"on\"",
    ] {
        assert!(
            matches!(
                select_error(&mut db, condition),
                FerrousDBError::ColumnNotFound(_)
            ),
            "{}",
            condition
        );
    }

    assert_eq!(
        run(&mut db, "DELETE FROM t WHERE \"name\" <> 'Alice'"),
        "3 row(s) deleted from table 't'"
    );
    assert_eq!(
        run(&mut db, "UPDATE t SET age = 31 WHERE \"name\" = 'Alice'"),
        "1 row(s) updated in table 't'"
    );
    // So they do in SET, and in VALUES, where there is no column to mean.
    let before = db.clone();
    run(&mut db, "UPDATE t SET name = \"name\" WHERE id = 1");
    assert!(db == before);
    assert!(matches!(
        db.execute_sql("UPDATE t SET name = \"x y\""),
        Err(FerrousDBError::ColumnNotFound(name)) if name == "x y"
    ));
    let err = db.execute_sql("INSERT INTO t (id, name) VALUES (9, \"name\")");
    let err = err.unwrap_err().to_string();
    assert!(err.contains("text goes in single quotes"), "{err}");
    assert!(db == before);
    run(&mut db, "INSERT INTO t (id, name) VALUES (9, 'name')");
    assert_eq!(select(&db, "name = 'name'"), ["9"]);
    // The text the library takes follows the same rule.
    assert!(matches!(
        db.delete_from("t", Some("name = \"Alice\"".to_string())),
        Err(FerrousDBError::ColumnNotFound(_))
    ));
    assert_eq!(
        db.delete_from("t", Some("\"id\" = 9".to_string())).unwrap(),
        1
    );
}

#[test]
fn names_that_need_quotes_can_be_used_in_conditions() {
    let names = [
        "a b", "select", "true", "null", "NOT", "interval", "case", "é", "1st", "x\"y", "x'y",
        "x`y", "a.b", "--", "any", "date", "in",
    ];
    for name in names {
        let column = format!("\"{}\"", name.replace('"', "\"\""));
        let mut db = db_with(&[]);
        let create =
            format!("CREATE TABLE t (id INT, {column} INT CHECK ({column} > 0 OR {column} = -1))");
        run(&mut db, &create);
        for (id, value) in [(1, 5), (2, 7)] {
            let insert = format!("INSERT INTO t (id, {column}) VALUES ({id}, {value})");
            run(&mut db, &insert);
        }
        run(&mut db, "INSERT INTO t (id) VALUES (3)");
        assert!(db
            .execute_sql(&format!("INSERT INTO t (id, {column}) VALUES (4, 0)"))
            .is_err());

        assert_eq!(select(&db, &format!("{column} = 5")), ["1"], "{name}");
        assert_eq!(select(&db, &format!("6 < {column}")), ["2"], "{name}");
        assert_eq!(select(&db, &format!("{column} IS NULL")), ["3"], "{name}");
        assert_eq!(
            select(&db, &format!("NOT {column} = 5 AND {column} = {column}")),
            ["2"],
            "{name}"
        );
        assert_eq!(
            run(&mut db, &format!("DELETE FROM t WHERE {column} <> 5")),
            "1 row(s) deleted from table 't'",
            "{name}"
        );
    }
}

#[test]
fn null_precedence_and_mixed_types_keep_their_meaning() {
    let mut db = people();
    run(
        &mut db,
        "INSERT INTO t (id, name, age) VALUES (5, 'min', -9223372036854775808)",
    );

    // Comparing with NULL is unknown, whatever the other side is.
    for condition in ["age = NULL", "age <> NULL", "NULL = NULL", "NOT age = NULL"] {
        assert!(select(&db, condition).is_empty(), "{}", condition);
    }
    let all = ["1", "2", "3", "4", "5"];
    assert_eq!(select(&db, "NULL IS NULL"), all);
    assert!(select(&db, "NULL IS NOT NULL").is_empty());
    assert!(select(&db, "5 IS NULL").is_empty());
    assert_eq!(select(&db, "age = NULL OR id = 2"), ["2"]);

    assert_eq!(select(&db, "NOT age = 30 AND id < 4"), ["2", "3"]);
    assert_eq!(select(&db, "NOT (NOT age = 30)"), ["1"]);
    assert_eq!(select(&db, "NOT NOT age = 30"), ["1"]);
    assert_eq!(select(&db, "NOT age IS NULL AND id > 3"), ["5"]);
    assert_eq!(select(&db, "id = 1 OR id = 2 AND age = 0"), ["1"]);
    assert!(select(&db, "(id = 1 OR id = 2) AND age = 0").is_empty());
    assert_eq!(select(&db, "age = 0 AND id = 2 OR id = 1"), ["1"]);
    assert_eq!(
        select(&db, "id = 1 OR (id = 2 OR (id = 3 AND active))"),
        ["1", "2", "3"]
    );
    assert_eq!(
        select(&db, "id > 1 AND (id < 5 AND (id <> 3 AND id <> 4))"),
        ["2"]
    );
    assert_eq!(
        select(&db, "NOT (id = 1 OR id = 2) AND NOT (id = 3 AND active)"),
        ["4", "5"]
    );

    assert_eq!(select(&db, "age = -9223372036854775808"), ["5"]);
    assert_eq!(
        select(&db, "-9223372036854775808 < age AND age < 30"),
        ["2"]
    );
    assert!(matches!(
        select_error(&mut db, "age = -9223372036854775809"),
        FerrousDBError::ParseError(_)
    ));

    // A value takes the type of the column it is compared with.
    assert_eq!(select(&db, "name = 30"), ["4"]);
    assert_eq!(select(&db, "age = '30'"), ["1"]);
    assert_eq!(select(&db, "'30' = age"), ["1"]);
    for condition in ["age = 'x'", "name = age", "active = 1", "age", "name"] {
        assert!(
            matches!(
                select_error(&mut db, condition),
                FerrousDBError::TypeMismatch(_)
            ),
            "{}",
            condition
        );
    }
    assert!(matches!(
        select_error(&mut db, "1 = '1'"),
        FerrousDBError::ParseError(_)
    ));
}

/// Runs `test` on a thread with the stack Rust gives to threads, which is
/// smaller than that of a main thread.
fn on_a_small_stack(test: impl FnOnce() + Send + 'static) {
    let thread = thread::Builder::new().stack_size(2 * 1024 * 1024);
    if let Err(panic) = thread.spawn(test).unwrap().join() {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn a_thousand_terms_run_through_the_whole_path() {
    on_a_small_stack(|| {
        let dir = TempDir::new();
        let mut db = FerrousDB::open(dir.db_file()).unwrap();
        run(&mut db, "CREATE TABLE t (id INT, a INT)");
        run(&mut db, "INSERT INTO t (id, a) VALUES (1, 5000)");
        run(&mut db, "INSERT INTO t (id, a) VALUES (2, 500)");
        let terms = |operator: &str, word: &str| -> String {
            let terms: Vec<String> = (0..1000).map(|n| format!("a {} {}", operator, n)).collect();
            terms.join(word)
        };

        let none = terms("<>", " AND ");
        let some = terms("=", " OR ");
        assert_eq!(select(&db, &none), ["1"]);
        assert_eq!(select(&db, &some), ["2"]);
        assert_eq!(select(&db, &format!("NOT ({})", none)), ["2"]);
        run(&mut db, &format!("SELECT * FROM t WHERE {}", some));
        assert_eq!(
            run(&mut db, &format!("UPDATE t SET a = 1 WHERE {}", some)),
            "1 row(s) updated in table 't'"
        );
        assert_eq!(db.delete_from("t", Some(some.clone())).unwrap(), 1);
        assert_eq!(
            run(&mut db, &format!("DELETE FROM t WHERE {}", none)),
            "1 row(s) deleted from table 't'"
        );
        // The statements are in the log, whole.
        let log = fs::read_to_string(dir.db_file().with_file_name("ferrousdb.log")).unwrap();
        assert!(log
            .lines()
            .any(|line| line.contains("a = 0 OR") && line.contains("a = 999")));

        run(&mut db, &format!("CREATE TABLE c (a INT CHECK ({}))", none));
        run(&mut db, "INSERT INTO c (a) VALUES (5000)");
        assert!(db.execute_sql("INSERT INTO c (a) VALUES (999)").is_err());
    });
}

#[test]
fn a_thousand_terms_fit_whatever_they_are_made_of() {
    on_a_small_stack(|| {
        for term in [
            // Many usual names are keywords of some kind of SQL.
            "name <> 'x'",
            "date >= 5 AND value < 7",
            "'x' = name",
            "a <> -1",
            "name = -1",
            "NOT value = -1",
            "active = true",
            "active = FALSE",
            "a IS NULL",
            "name IS NOT NULL",
            "(name = 1 OR value = 2 OR -3 = a)",
            "\"order\" <> -1",
        ] {
            let links = 1000 / term.split(" AND ").count();
            let terms = vec![term; links].join(" AND ");
            let statement = format!("SELECT * FROM t WHERE {}", terms);
            parse_sql(&statement).unwrap_or_else(|err| panic!("{}: {}", term, err));
        }
    });
}

/// Statements that get deeper the larger `n` is, each in a way of its own.
fn deep_statements(n: usize) -> Vec<String> {
    let wrap = |before: &str, open: &str, inside: &str, close: &str| {
        format!("{}{}{}{}", before, open.repeat(n), inside, close.repeat(n))
    };
    let chain = |before: &str, link: &str| format!("{}{}", before, link.repeat(n));
    vec![
        chain("SELECT * FROM t WHERE a = 1", " AND a = 1"),
        chain("SELECT * FROM t WHERE a = 1", " OR a = 1 AND a = 2"),
        chain("DELETE FROM t WHERE a = 1", " OR a = 1"),
        chain("UPDATE t SET a = 1 WHERE a = 1", " AND a = 1"),
        chain("UPDATE t SET a = 1", " + 1"),
        chain("INSERT INTO t (a) VALUES (1", " + 1") + ")",
        chain("SELECT 1", "+1"),
        chain("SELECT 1", " UNION SELECT 1"),
        // The commas do not make these lists.
        chain("SELECT 1, 2", " UNION ALL SELECT 1, 2"),
        chain("SELECT 1, 2", " INTERSECT SELECT 1, 2 EXCEPT SELECT 3, 4"),
        chain("CREATE VIEW v AS SELECT 1, 2", " UNION SELECT 1, 2"),
        chain("SELECT a", " IS NULL"),
        chain("SELECT a", "::INT"),
        chain("SELECT a", "[1]"),
        chain("SELECT a", "(1)"),
        chain("SELECT a", " IN (1)"),
        chain("SELECT a", " BETWEEN 1 AND 2"),
        chain("SELECT a", " LIKE 'x' ESCAPE 'y'"),
        chain("SELECT a", " = ANY(b)"),
        chain("SELECT a", " AT TIME ZONE 'x'"),
        chain("SELECT a", " -> 'x'"),
        chain("SELECT a", " ->> 'x' || 'y'"),
        chain("SELECT a", " & 1 | 2 << 3 >> 4"),
        chain("SELECT a", " GLOB 'x'"),
        chain("SELECT a", " NOT GLOB 'x'"),
        chain("SELECT a", " IS 1"),
        chain("SELECT a", " IS NOT DISTINCT FROM 1"),
        chain("SELECT a", " ISNULL"),
        chain("SELECT * FROM t WHERE a", " IS NOT a"),
        chain("SELECT * FROM t WHERE a = 1", " & 1"),
        chain("SELECT * FROM t ORDER BY a", " COLLATE NOCASE"),
        wrap("SELECT ", "~", "1", ""),
        wrap("SELECT ", "~~ ", "1", ""),
        wrap("SELECT ", "+", "1", ""),
        chain("SELECT a", ".b"),
        chain("SELECT a", " || 'x'"),
        chain("SELECT * FROM t", " PIVOT(sum(a) FOR b IN ('x'))"),
        chain("SELECT * FROM t", " JOIN t ON a = b"),
        chain("SELECT * FROM t WHERE a = 1", " + 1"),
        chain("SELECT * FROM t WHERE a = 1", " - 1 + 2"),
        chain("SELECT * FROM t WHERE a = 1", " * 2 % 3 || 'x'"),
        chain("DELETE FROM t WHERE a", " LIKE 'x'"),
        chain("DELETE FROM t WHERE a", " BETWEEN 1 AND 2"),
        chain("DELETE FROM t WHERE a", " IN (1)"),
        chain(
            "DELETE FROM t WHERE a BETWEEN 1 AND 2",
            " AND a BETWEEN 1 AND 2",
        ),
        chain("DELETE FROM t WHERE a", " IS NULL"),
        chain("DELETE FROM t WHERE a", " = a"),
        chain("DELETE FROM t WHERE a", "::INT"),
        wrap("SELECT * FROM t WHERE a = ", "(1 + ", "1", ")"),
        wrap("SELECT * FROM t WHERE a = ", "(1 + 2 * ", "1", ")"),
        wrap("SELECT * FROM t WHERE a = ", "ABS(", "1", ")"),
        wrap("SELECT * FROM t WHERE a = ", "COALESCE(1 + 1, ", "1", ")"),
        wrap("SELECT * FROM t WHERE a = ", "CAST(", "1", " AS INT)"),
        wrap(
            "SELECT * FROM t WHERE ",
            "(1 = ABS(1 + 2 * ",
            "a",
            ")) = true AND true",
        ),
        wrap("CREATE TABLE u (a INT CHECK (a = ", "(1 - ", "a", ")") + "))",
        chain("CREATE TABLE u (a INT", "[]") + ")",
        chain("CREATE TABLE u (a INT DEFAULT 1", " + 1") + ")",
        chain(
            "CREATE TABLE u (a INT, b INT GENERATED ALWAYS AS (a",
            " + 1",
        ) + ") STORED)",
        chain(
            "CREATE TABLE u (a INT, b INT AS (a) STORED",
            " AS (a) STORED",
        ) + ")",
        wrap("CREATE TABLE u (a INT, b INT AS (", "(1 - ", "a", ")") + ") STORED)",
        wrap(
            "CREATE TABLE u (a INT, b INT AS (",
            "CASE WHEN a > 1 THEN 1 ELSE ",
            "a",
            " END",
        ) + ") STORED)",
        chain("CREATE TABLE u (a INT CHECK (a = 1", " OR a = 2") + "))",
        chain("CREATE TABLE u (a INT CHECK (a = 1)", " CHECK (a = 1)") + ")",
        wrap("SELECT * FROM t WHERE ", "(", "a = 1", ")"),
        wrap("SELECT * FROM t WHERE ", "NOT (", "a = 1", ")"),
        wrap(
            "SELECT * FROM t WHERE ",
            "(a = 1 OR a = 2 AND ",
            "a = 1",
            ")",
        ),
        wrap("SELECT * FROM t WHERE ", "NOT ", "a = 1", ""),
        wrap("SELECT * FROM t WHERE a = ", "- ", "1", ""),
        wrap("SELECT ", "(", "1", ")"),
        wrap("SELECT ", "(SELECT ", "1", ")"),
        wrap("SELECT ", "EXISTS (SELECT ", "1", ")"),
        wrap("SELECT ", "f(", "1", ")"),
        wrap("SELECT ", "[", "1", "]"),
        wrap("SELECT ", "{a: ", "1", "}"),
        wrap("SELECT ", "CASE WHEN a THEN ", "1", " END"),
        wrap("SELECT ", "INTERVAL ", "'1'", ""),
        wrap("SELECT f(", "x -> ", "1)", ""),
        wrap("SELECT * FROM ", "(", "t", ")"),
        wrap("SELECT * FROM ", "(SELECT * FROM ", "t", ") x"),
        wrap("SELECT * FROM ", "(t JOIN ", "t", ")"),
        wrap("", "WITH a AS (", "SELECT 1", ") SELECT 1"),
        wrap("", "EXPLAIN ", "SELECT 1", ""),
        wrap("", "PREPARE x AS ", "SELECT 1", ""),
        wrap("", "(", "", ""),
        wrap("", "", "", ")"),
        wrap("CREATE TABLE u (a ", "ARRAY<", "INT", ">") + ")",
        wrap("CREATE TABLE u (a ", "STRUCT<x INT, y ", "INT", ">") + ")",
        wrap("CREATE TABLE u (a ", "Nullable(", "INT", ")") + ")",
        wrap("CREATE TABLE u (a ", "MAP(INT, ", "INT", ")") + ")",
        wrap("SELECT 1 FROM ", "/* ", "", "*/ "),
        wrap("SELECT ", "CASE WHEN true THEN 1 ELSE 1 + ", "1", " END"),
        wrap(
            "SELECT ",
            "CASE 1 WHEN 1 THEN 1 WHEN 2 THEN 2 * ",
            "1",
            " END",
        ),
        chain("SELECT CASE 1", " WHEN 1 THEN 2 + 1") + " END",
        chain("SELECT 1 FROM t ORDER BY a", " + a"),
        chain("SELECT 1 FROM t GROUP BY a", " + a"),
        chain("SELECT SUM(a", " + a") + ") FROM t",
        chain("SELECT SUM(a)", " / COUNT(*)") + " FROM t",
        chain("UPDATE t SET a = a", " + a - a"),
        wrap("", "BEGIN; ", "SELECT 1", ""),
        wrap("", "'", "", ""),
        wrap("", "\"", "", ""),
    ]
}

#[test]
fn deep_statements_never_abort_the_process() {
    on_a_small_stack(|| {
        let mut db = db_with(&["CREATE TABLE t (id INT, a INT)"]);
        for n in [1, 2, 5, 10, 20, 45, 50, 51, 100, 600] {
            for statement in deep_statements(n) {
                let _ = db.execute_sql(&statement);
                // What is not a statement may still be given as a condition.
                let _ = db.delete_from("t", Some(statement.clone()));
                let _ = statement.parse::<ColumnSchema>();
            }
        }
        // As deep as the limit lets one or another be.
        for n in [6_200, 12_400, 24_900] {
            for statement in deep_statements(n) {
                let _ = parse_sql(&statement);
            }
        }
        // The limit is told apart from other errors.
        let err = parse_sql(&format!("SELECT 1{}", "+1".repeat(100_000))).unwrap_err();
        assert!(err.to_string().contains("too complex"), "{err}");
        let err = parse_sql(&format!("SELECT {}1", "(".repeat(100_000))).unwrap_err();
        assert!(err.to_string().contains("too complex"), "{err}");
        let err = parse_sql(&format!("SELECT * FROM t WHERE {}a", "NOT ".repeat(60))).unwrap_err();
        assert!(err.to_string().contains("too complex"), "{err}");
    });
}

#[test]
fn very_long_statements_never_abort_the_process() {
    on_a_small_stack(|| {
        for statement in deep_statements(30_000) {
            assert!(parse_sql(&statement).is_err(), "{}", &statement[..60]);
        }
        let err = parse_sql(&format!("SELECT '{}'", "x".repeat(20 << 20))).unwrap_err();
        assert!(err.to_string().contains("too long"), "{err}");
    });
}

#[test]
fn deep_conditions_given_as_text_never_abort_the_process() {
    on_a_small_stack(|| {
        let mut db = db_with(&[
            "CREATE TABLE t (id INT, a INT)",
            "INSERT INTO t (id, a) VALUES (1, 1)",
        ]);
        let before = db.clone();
        for condition in [
            format!("a = 1{}", " AND a = 1".repeat(30_000)),
            format!("a = 1{}", "+1".repeat(30_000)),
            format!("{}a = 1{}", "(".repeat(30_000), ")".repeat(30_000)),
            format!("{}a = 1", "NOT ".repeat(30_000)),
            format!("a = 1 {}", "OR a = 1 AND a = 2 ".repeat(30_000)),
            format!("a = {}'1'", "INTERVAL ".repeat(30_000)),
        ] {
            let text = Some(condition.clone());
            let assignments = [("a".to_string(), DataType::Integer(2))].into();
            assert!(db.delete_from("t", text.clone()).is_err());
            assert!(db.update("t", assignments, text.clone()).is_err());
            assert!(db
                .get_page_where("t", text.as_deref(), 1, 10, None, None)
                .is_err());
            let column = ColumnSchema::with_constraints(
                "a".to_string(),
                "INT".to_string(),
                vec![Constraint::Check(condition.clone())],
            );
            assert!(db.create_table("u", vec![column]).is_err());
            assert!(format!("a INT CHECK ({})", condition)
                .parse::<ColumnSchema>()
                .is_err());
        }
        assert!(db == before);
    });
}

#[test]
fn wide_statements_are_not_taken_for_deep_ones() {
    on_a_small_stack(|| {
        let list = |item: &dyn Fn(usize) -> String, count: usize| -> String {
            (0..count).map(item).collect::<Vec<_>>().join(", ")
        };

        let columns = list(
            &|n| format!("c{} INT NOT NULL CHECK (c{} <> -{})", n, n, n + 1),
            3000,
        );
        let create = format!("CREATE TABLE t ({})", columns);
        let Ok(SQLCommand::CreateTable { columns, .. }) = parse_sql(&create) else {
            panic!("a wide CREATE TABLE was refused");
        };
        assert_eq!(columns.len(), 3000);

        let insert = format!(
            "INSERT INTO t ({}) VALUES ({})",
            list(&|n| format!("c{}", n), 20_000),
            list(&|n| format!("-{}", n + 1), 20_000)
        );
        let Ok(SQLCommand::InsertInto { columns, rows, .. }) = parse_sql(&insert) else {
            panic!("a wide INSERT was refused");
        };
        assert_eq!(columns.map(|columns| columns.len()), Some(20_000));
        assert_eq!(
            rows[0][19_999],
            Inserted::Value(Some(DataType::Integer(-20_000)))
        );

        let update = format!(
            "UPDATE t SET {}",
            list(&|n| format!("c{} = -{}", n, n + 1), 20_000)
        );
        assert!(parse_sql(&update).is_ok());

        // Whether many rows are supported or not, they are not too complex.
        let rows = list(&|n| format!("(-{}, '-', -{}, true)", n, n + 1), 50_000);
        let insert = format!("INSERT INTO t (a, b, c, d) VALUES {}", rows);
        if let Err(err) = parse_sql(&insert) {
            assert!(!err.to_string().contains("too complex"), "{err}");
        }

        // Nor is text that only looks complex.
        let text = "(((((NOT - + AND UNION ,".repeat(20_000);
        let statement = format!("SELECT * FROM t WHERE a = {}", quoted(&text));
        assert!(parse_sql(&statement).is_ok());
    });
}
