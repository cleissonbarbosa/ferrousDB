//! A database in both engines, for what has to be the same in them.

#![allow(dead_code)]

use super::common::run_all;
use ferrous_db::{DataType, Database, FerrousDB};

pub type Answer = Result<(Vec<String>, Vec<Vec<Option<DataType>>>), String>;

/// The same database in both engines.
pub struct Both {
    pub memory: FerrousDB,
    pub paged: Database,
}

impl Both {
    pub fn new(statements: &[&str]) -> Self {
        let both = Both {
            memory: FerrousDB::in_memory(),
            paged: Database::in_memory(),
        };
        both.with(statements)
    }

    pub fn with(mut self, statements: &[&str]) -> Self {
        run_all(&mut self.memory, statements);
        let mut conn = self.paged.connect();
        for sql in statements {
            conn.execute(sql)
                .unwrap_or_else(|err| panic!("{sql}: {err}"));
        }
        self
    }

    /// What a query gives in each engine. It is run again as well, as how it
    /// was run is kept for that, and has to give the same.
    pub fn answers(&self, sql: &str) -> [(&'static str, Answer); 2] {
        let memory = self.memory.query(sql);
        let conn = self.paged.connect();
        let paged = conn.query(sql);
        for time in 2..=4 {
            let [again, first] = [&conn.query(sql), &paged].map(|found| match found {
                Ok(found) => Ok((found.columns.clone(), found.rows.clone())),
                Err(err) => Err(err.to_string()),
            });
            assert_eq!(again, first, "{sql}, time {time}");
        }
        [("FerrousDB", memory), ("Database", paged)].map(|(engine, found)| {
            let found = found.map(|found| (found.columns, found.rows));
            (engine, found.map_err(|err| err.to_string()))
        })
    }

    /// The rows of a query as text, which are the same in both.
    pub fn rows(&self, sql: &str) -> Vec<String> {
        let [(_, memory), (_, paged)] = self.answers(sql);
        assert_eq!(memory, paged, "{sql}");
        let (_, rows) = memory.unwrap_or_else(|err| panic!("{sql}: {err}"));
        let text = |value: &Option<DataType>| match value {
            Some(value) => value.get_value(),
            None => "NULL".to_string(),
        };
        let rows = rows.iter();
        rows.map(|row| row.iter().map(text).collect::<Vec<_>>().join("|"))
            .collect()
    }

    /// Two ways to write a query give the same, in order.
    pub fn same(&self, sql: &str, other: &str) {
        let others = self.answers(other);
        for ((engine, found), (_, expected)) in self.answers(sql).into_iter().zip(others) {
            let expected = expected.unwrap_or_else(|err| panic!("{engine}: {other}: {err}"));
            let found = found.unwrap_or_else(|err| panic!("{engine}: {sql}: {err}"));
            assert_eq!(found, expected, "{engine}: {sql}");
        }
    }

    pub fn refused(&self, sql: &str, words: &str) {
        let mut memory = self.memory.clone();
        let errors = [
            memory.execute(sql).map(drop),
            self.paged.connect().execute(sql).map(drop),
        ];
        for err in errors {
            let err = err.expect_err(sql).to_string();
            assert!(err.contains(words), "{sql}: {err}");
        }
    }
}

/// People, of whom Cy has no city and Di one that is not there, and orders, of
/// which one is of nobody.
pub fn shop() -> Both {
    Both::new(&[
        "CREATE TABLE cities (id INTEGER PRIMARY KEY, name TEXT, big BOOLEAN)",
        "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT, city INTEGER, boss INTEGER)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, person INTEGER, total REAL)",
        "INSERT INTO cities VALUES (1, 'Rio', true), (2, 'Porto', false), (3, 'Faro', NULL)",
        "INSERT INTO people VALUES (1, 'Ann', 1, NULL), (2, 'Bob', 2, 1), (3, 'Cy', NULL, 1), \
         (4, 'Di', 9, 2), (5, 'Ed', 1, 2)",
        "INSERT INTO orders VALUES (10, 1, 2.5), (11, 1, 10.0), (12, 2, 1.0), (13, NULL, 7.0), \
         (14, 5, NULL), (15, 5, 4.0)",
        "CREATE INDEX orders_person ON orders (person)",
    ])
}
