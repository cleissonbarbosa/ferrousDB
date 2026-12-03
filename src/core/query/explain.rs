//! `EXPLAIN QUERY PLAN`: how a `SELECT` reads what it reads, without running
//! it.
//!
//! Its rows are the steps, in the order they are taken, each with an `id` and
//! the `id` of the step it is a part of, or 0: the reading of a view is a
//! part of the step that reads it. The `detail` says, for each table, whether
//! every row of it is read (`SCAN`) or an index finds them (`SEARCH`), and
//! what the index is asked. The words are close to SQLite's, not the same.
//!
//! The steps are what the statement would do, since they are told by what
//! decides it: [`crate::core::query::Query::how_read`] for a table read alone and
//! [`Sources::how_joined`] for a join, which ask [`crate::core::filter::found`]. Which of several indexes is used depends on how
//! many rows each finds, so it depends on the rows too.

use std::ops::Bound;

use crate::core::{
    db::FerrousDB,
    filter::{Found, Lookup},
    index::Index,
    join::{HowFound, Source, Sources},
    query::{Ordered, ResultSet},
    row::DataType,
    table::{Constraint, Table},
};

/// A step, with those it is made of.
pub(crate) struct Step {
    detail: String,
    parts: Vec<Step>,
}

impl Step {
    pub(crate) fn new(detail: String) -> Self {
        Step {
            detail,
            parts: Vec::new(),
        }
    }

    /// The same, made of `parts`.
    pub(crate) fn of(detail: String, parts: Vec<Step>) -> Self {
        Step { detail, parts }
    }
}

/// The rows of `EXPLAIN QUERY PLAN` for the steps.
pub(crate) fn result(steps: Vec<Step>) -> ResultSet {
    let mut rows = Vec::new();
    // Each step before those it is made of, with the id of the one it is of.
    let mut left: Vec<(i64, Step)> = steps.into_iter().rev().map(|step| (0, step)).collect();
    while let Some((parent, step)) = left.pop() {
        let id = rows.len() as i64 + 1;
        rows.push(vec![
            Some(DataType::Integer(id)),
            Some(DataType::Integer(parent)),
            Some(DataType::Text(step.detail)),
        ]);
        left.extend(step.parts.into_iter().rev().map(|part| (id, part)));
    }
    let columns = ["id", "parent", "detail"].map(String::from).to_vec();
    ResultSet { columns, rows }
}

/// Words for how the rows of the tables of a database are read.
pub(crate) struct Words<'d>(pub(crate) &'d FerrousDB);

impl Words<'_> {
    /// How the rows of `source` are read: through what an index `found`, in
    /// the order of an index, or all of them.
    pub(crate) fn read(
        &self,
        source: &Source,
        found: Option<&Found>,
        ordered: Option<&Ordered>,
    ) -> String {
        let name = name_of(source);
        let table = &source.table;
        if let Some(ordered) = ordered {
            let order = match ordered.descending {
                true => "IN REVERSE ORDER",
                false => "IN ORDER",
            };
            let index = self.index(table, ordered.index);
            return match &ordered.bounds {
                (Bound::Unbounded, Bound::Unbounded) => {
                    format!("SCAN {name} USING {index}, {order}")
                }
                (low, high) => {
                    let bounds = Lookup::Range(low.clone(), high.clone());
                    let asked = asked(table, ordered.column, &bounds);
                    format!("SEARCH {name} USING {index} {asked}, {order}")
                }
            };
        }
        match found {
            Some(found) => {
                let index = self.index(table, found.index);
                let asked = asked(table, found.column, &found.by);
                format!("SEARCH {name} USING {index} {asked}")
            }
            None if table.is_view => format!("SCAN VIEW {name}"),
            None => format!("SCAN {name}"),
        }
    }

    /// What is read of `source` before the rows in the order of an index:
    /// every row, for those without a value, if some have none and they come
    /// first.
    pub(crate) fn nulls(&self, source: &Source, ordered: &Ordered) -> Option<String> {
        let column = source.table.schema.get(ordered.column)?;
        let name = name_of(source);
        ordered
            .reads_nulls_first()
            .then(|| format!("SCAN {name} FOR NULL IN {}", column.name))
    }

    pub(crate) fn nulls_last(&self, source: &Source, ordered: &Ordered) -> String {
        let name = name_of(source);
        let column = &source.table.schema[ordered.column].name;
        format!("SCAN {name} FOR NULL IN {column} IF MORE ROWS ARE NEEDED")
    }

    /// How the rows of the source at `at` that go with each row of those
    /// before it are found.
    pub(crate) fn joined(&self, sources: &Sources, at: usize, how: &HowFound) -> String {
        let Some(source) = sources.get(at) else {
            return String::new();
        };
        let name = name_of(source);
        let table = &source.table;
        let column = |position: &usize| (table.schema.get(*position)).map_or("?", |one| &one.name);
        match how {
            HowFound::All if table.is_view => format!("SCAN VIEW {name}"),
            HowFound::All => format!("SCAN {name}"),
            HowFound::Index(_, position, index) => {
                let index = self.index(table, index);
                format!("SEARCH {name} USING {index} ({} = ?)", column(position))
            }
            HowFound::Hash(pairs) => {
                let asked = pairs
                    .iter()
                    .map(|(_, position)| format!("{} = ?", column(position)));
                let asked: Vec<String> = asked.collect();
                format!(
                    "SEARCH {name} USING A HASH TABLE OF ITS ROWS ({})",
                    asked.join(" AND ")
                )
            }
        }
    }

    /// What an index of `table` is called.
    fn index(&self, table: &Table, index: &Index) -> String {
        let is_it = |other: &Index| std::ptr::eq(other, index);
        if table.keys.single(&table.schema).any(is_it) {
            let column = index.column_name().and_then(|name| table.position(name));
            let column = column.and_then(|at| table.schema.get(at));
            let constraints = column.map_or(&[][..], |column| &column.constraints);
            return match constraints.contains(&Constraint::PrimaryKey) {
                true => "PRIMARY KEY".to_string(),
                false => "UNIQUE KEY".to_string(),
            };
        }
        let named = self.0.indexes.iter().find(|(_, other)| is_it(other));
        named.map_or_else(
            || "AN INDEX".to_string(),
            |(name, _)| format!("INDEX {name}"),
        )
    }
}

/// A source as a statement names it.
fn name_of(source: &Source) -> String {
    match source.qualifier == source.table.name {
        true => source.table.name.clone(),
        false => format!("{} AS {}", source.table.name, source.qualifier),
    }
}

/// What an index was asked of the column at `column`.
fn asked(table: &Table, column: usize, by: &Lookup) -> String {
    let column = table.schema.get(column).map_or("?", |one| &one.name);
    match by {
        Lookup::Values(values) if values.len() == 1 => format!("({column} = ?)"),
        Lookup::Values(values) => {
            let marks = vec!["?"; values.len()];
            format!("({column} IN ({}))", marks.join(", "))
        }
        Lookup::Range(low, high) => {
            let low = match low {
                Bound::Included(_) => Some(format!("{column} >= ?")),
                Bound::Excluded(_) => Some(format!("{column} > ?")),
                Bound::Unbounded => None,
            };
            let high = match high {
                Bound::Included(_) => Some(format!("{column} <= ?")),
                Bound::Excluded(_) => Some(format!("{column} < ?")),
                Bound::Unbounded => None,
            };
            let both: Vec<String> = low.into_iter().chain(high).collect();
            format!("({})", both.join(" AND "))
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{core::filter::rows_read, DataType, FerrousDB};

    const ROWS: i64 = 300;

    fn db() -> FerrousDB {
        let mut db = FerrousDB::in_memory();
        for sql in [
            "CREATE TABLE t (id INT PRIMARY KEY, k INT NOT NULL, n INT, s TEXT)",
            "CREATE TABLE u (id INT PRIMARY KEY, t INT)",
            "CREATE INDEX t_k ON t (k)",
            "CREATE INDEX t_n ON t (n)",
            "BEGIN",
        ] {
            db.execute(sql).unwrap();
        }
        let insert = db.prepare("INSERT INTO t VALUES (?, ?, ?, ?)").unwrap();
        let other = db.prepare("INSERT INTO u VALUES (?, ?)").unwrap();
        for id in 0..ROWS {
            let n = (id % 7 != 0).then_some(id % 50);
            let s = ["a", "b", "c"][(id % 3) as usize];
            insert
                .execute(&mut db, crate::params![id, id % 10, n, s])
                .unwrap();
            other
                .execute(&mut db, crate::params![id, (id * 7) % ROWS])
                .unwrap();
        }
        db.execute("COMMIT").unwrap();
        db
    }

    fn plan(db: &FerrousDB, sql: &str) -> Vec<String> {
        let rows = db.query(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap().rows;
        let detail = |row: &Vec<Option<DataType>>| match &row[2] {
            Some(DataType::Text(detail)) => detail.clone(),
            other => panic!("{other:?}"),
        };
        rows.iter().map(detail).collect()
    }

    /// A step that reads every row of its table, as opposed to one that an
    /// index answers.
    fn is_whole(step: &str) -> bool {
        step.starts_with("SCAN") && !step.contains("USING")
    }

    /// What a statement reads is what its plan says: every row of a table it
    /// scans, and few of one that an index answers.
    #[test]
    fn the_plan_is_what_runs() {
        let db = db();
        let one_table = [
            "SELECT * FROM t",
            "SELECT * FROM t WHERE id = 5",
            "SELECT * FROM t WHERE id > 290",
            "SELECT * FROM t WHERE k BETWEEN 2 AND 3 AND s = 'a'",
            "SELECT * FROM t WHERE k = 2 AND 10 / n > 0",
            "SELECT * FROM t WHERE s = 'a'",
            "SELECT id FROM t ORDER BY k LIMIT 5",
            "SELECT id FROM t ORDER BY k DESC LIMIT 5 OFFSET 3",
            "SELECT id FROM t ORDER BY n LIMIT 5",
            "SELECT id FROM t ORDER BY n DESC LIMIT 5",
            "SELECT id FROM t WHERE n > 40 ORDER BY n LIMIT 5",
            "SELECT id FROM t ORDER BY s LIMIT 5",
        ];
        for sql in one_table {
            let steps = plan(&db, sql);
            let (found, read) = rows_read(|| db.query(sql));
            found.unwrap_or_else(|err| panic!("{sql}: {err}"));
            match steps.iter().any(|step| is_whole(step)) {
                true => assert!(read >= ROWS as usize, "{sql}: {steps:?}, {read} rows"),
                false => assert!(read < ROWS as usize / 2, "{sql}: {steps:?}, {read} rows"),
            }
        }
        let joins = [
            "SELECT * FROM t JOIN u ON u.id = t.k",
            "SELECT * FROM u JOIN t ON t.id = u.t WHERE u.id < 10",
            "SELECT * FROM t JOIN u ON u.t = t.n",
            "SELECT count(*) FROM t CROSS JOIN u",
        ];
        for sql in joins {
            let steps = plan(&db, sql);
            let (found, read) = rows_read(|| db.query(sql));
            found.unwrap_or_else(|err| panic!("{sql}: {err}"));
            let all = ROWS as usize;
            let first = match is_whole(&steps[0]) {
                true => all,
                false => 10,
            };
            match is_whole(&steps[1]) {
                true => assert!(read >= first * all, "{sql}: {steps:?}, {read} rows"),
                false => assert!(read <= first + all, "{sql}: {steps:?}, {read} rows"),
            }
        }
    }
}
