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
//!
//! A database that is kept in pages reads its tables as its own planner
//! says, and its steps are those of the plan that it runs ([`of_plan`]).

use std::ops::Bound;

use ferrous_storage::{PageId, PageReader};

use crate::core::{
    db::FerrousDB,
    error_handling::FerrousDBError,
    executor::vector_index_has_the_first,
    filter::{Found, Lookup},
    index::Index,
    join::{HowFound, Source, Sources},
    paged::{CatalogState, IndexMeta, TableMeta},
    paged_join::Told as By,
    planner::{IndexKeyRange, PhysicalPlan, Then},
    query::{Ordered, ResultSet, Select},
    row::DataType,
    table::{Constraint, Table, TableRule},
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
            HowFound::Index(_, position, index) | HowFound::Computed(_, position, Some(index)) => {
                let index = self.index(table, index);
                format!("SEARCH {name} USING {index} ({} = ?)", column(position))
            }
            HowFound::Computed(_, position, None) => format!(
                "SEARCH {name} USING A HASH TABLE OF ITS ROWS ({} = ?)",
                column(position)
            ),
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
    named(&source.table.name, &source.qualifier)
}

/// A table as a statement that calls it `qualifier` names it.
fn named(table: &str, qualifier: &str) -> String {
    match qualifier == table {
        true => table.to_string(),
        false => format!("{table} AS {qualifier}"),
    }
}

/// What an index was asked of the column at `column`.
fn asked(table: &Table, column: usize, by: &Lookup) -> String {
    let column = table.schema.get(column).map_or("?", |one| &one.name);
    match by {
        Lookup::Values(values) => format!("({})", one_of(column, values.len())),
        Lookup::Range(low, high) => format!("({})", within(column, low, high).join(" AND ")),
    }
}

/// A column that is asked to be one of `count` values.
fn one_of(column: &str, count: usize) -> String {
    match count {
        1 => format!("{column} = ?"),
        _ => format!("{column} IN ({})", vec!["?"; count].join(", ")),
    }
}

/// A column that is asked to be within bounds, a part for each bound.
fn within<T>(column: &str, low: &Bound<T>, high: &Bound<T>) -> Vec<String> {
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
    low.into_iter().chain(high).collect()
}

/// How the tables of a `SELECT` are read by what does not read them as
/// [`Words`] tells: a database that is kept in pages.
pub(crate) struct Told {
    /// The steps that read the tables, in the order they are taken.
    pub(crate) steps: Vec<String>,
    /// Whether the rows are read in the order of the `ORDER BY`, and so are
    /// not sorted.
    pub(crate) in_order: bool,
}

/// The steps that a database kept in pages takes to read the tables of
/// `select` when it runs `plan`, which is the plan that
/// [`crate::core::planner::CostBasedPlanner`] gives for it. `None` is of a
/// `SELECT` that is not read from the pages: it is run on copies of its
/// tables, which have no index, as [`FerrousDB::explain`] of them tells.
pub(crate) fn of_plan<R: PageReader>(
    reader: &R,
    catalog: &CatalogState,
    plan: &PhysicalPlan,
    select: &Select,
) -> Result<Option<Told>, FerrousDBError> {
    let stored = Stored(catalog);
    let first = select.from.as_ref();
    let first = |table: &str| named(table, first.map_or(table, |from| from.qualifier()));
    let mut in_order = false;
    let steps = match plan {
        PhysicalPlan::GeneralFallback => return Ok(None),
        PhysicalPlan::O1TableCount { table, .. } => {
            vec![format!("STORED ROW COUNT OF {}", first(table))]
        }
        PhysicalPlan::IndexOnlyRangeCount { table, ranges, .. } => {
            let search = ranges.first().map_or_else(String::new, |range| {
                stored.search(&first(table), table, range)
            });
            vec![format!("{search}, COUNTING ITS ENTRIES")]
        }
        PhysicalPlan::IndexPrefixScan {
            table,
            qualifier,
            ranges,
            ..
        } => match ranges.first() {
            Some(range) => vec![stored.search(&named(table, qualifier), table, range)],
            None => vec![format!("SCAN {}", named(table, qualifier))],
        },
        PhysicalPlan::IndexOrderLimit {
            table,
            qualifier,
            root_page,
            descending,
            ..
        } => {
            in_order = true;
            let index = stored.index(table, *root_page);
            let order = match descending {
                true => "IN REVERSE ORDER",
                false => "IN ORDER",
            };
            vec![format!(
                "SCAN {} USING {index}, {order}",
                named(table, qualifier)
            )]
        }
        PhysicalPlan::TopNTableScan {
            table, qualifier, ..
        }
        | PhysicalPlan::StreamingFilterLimit {
            table, qualifier, ..
        }
        | PhysicalPlan::StreamingTableScan {
            table, qualifier, ..
        } => vec![format!("SCAN {}", named(table, qualifier))],
        PhysicalPlan::PagedJoin { plan } => {
            let steps = plan.told().map(|(table, qualifier, by)| {
                let name = named(table, qualifier);
                let equal = |columns: &[String]| {
                    let asked: Vec<String> =
                        columns.iter().map(|one| format!("{one} = ?")).collect();
                    asked.join(" AND ")
                };
                match by {
                    By::All => format!("SCAN {name}"),
                    By::Entries(root) => {
                        format!("SCAN {name} USING {}", stored.index(table, root))
                    }
                    By::Sorted(root, range, backwards) => {
                        in_order = true;
                        let order = match backwards {
                            true => "IN REVERSE ORDER",
                            false => "IN ORDER",
                        };
                        match range {
                            Some(range) => {
                                format!("{}, {order}", stored.search(&name, table, range))
                            }
                            None => {
                                let index = stored.index(table, root);
                                format!("SCAN {name} USING {index}, {order}")
                            }
                        }
                    }
                    By::Range(range) => stored.search(&name, table, range),
                    By::Index(root, count) => {
                        let index = stored.index(table, root);
                        let columns = stored.columns(root).into_iter().take(count);
                        let columns: Vec<String> = columns.map(str::to_string).collect();
                        format!("SEARCH {name} USING {index} ({})", equal(&columns))
                    }
                    By::Values(columns) => format!(
                        "SEARCH {name} USING A HASH TABLE OF ITS ROWS ({})",
                        equal(columns)
                    ),
                }
            });
            steps.collect()
        }
        PhysicalPlan::FullTextIndexScan {
            table,
            qualifier,
            index_name,
            ..
        } => vec![format!(
            "SEARCH {} USING FULLTEXT INDEX {index_name}",
            named(table, qualifier)
        )],
        PhysicalPlan::VectorKnnScan {
            table,
            qualifier,
            index_name,
            ..
        } => {
            let name = named(table, qualifier);
            let has_the_first = match catalog.tables.get(table) {
                Some(tmeta) => vector_index_has_the_first(reader, tmeta, plan)?,
                None => true,
            };
            match has_the_first {
                true => {
                    in_order = true;
                    vec![format!(
                        "SEARCH {name} USING VECTOR INDEX {index_name}, FOR THE NEAREST ROWS"
                    )]
                }
                false => vec![format!("SCAN {name}")],
            }
        }
    };
    Ok(Some(Told { steps, in_order }))
}

/// Words for the indexes of a database that is kept in pages.
struct Stored<'c>(&'c CatalogState);

impl Stored<'_> {
    /// The index whose entries start at the page `root`.
    fn at(&self, root: PageId) -> Option<&IndexMeta> {
        let indexes = self.0.indexes.values().chain(self.0.key_indexes.values());
        indexes.into_iter().find(|index| index.root_page == root)
    }

    /// The columns of the index at `root`, in its order.
    fn columns(&self, root: PageId) -> Vec<&str> {
        let columns = self.at(root).and_then(IndexMeta::plain_columns);
        let columns = columns.unwrap_or_default().into_iter();
        columns.map(|(column, _)| column).collect()
    }

    /// What the index of `table` at `root` is called.
    fn index(&self, table: &str, root: PageId) -> String {
        match (self.0.tables.get(table), self.at(root)) {
            (Some(table), Some(index)) if index.is_internal_key => match is_primary(table, index) {
                true => "PRIMARY KEY".to_string(),
                false => "UNIQUE KEY".to_string(),
            },
            (_, Some(index)) => format!("INDEX {}", index.name),
            (_, None) => "AN INDEX".to_string(),
        }
    }

    /// The step that finds the rows of `table`, which the statement names
    /// `name`, in a range of an index.
    fn search(&self, name: &str, table: &str, range: &IndexKeyRange) -> String {
        let index = self.index(table, range.root_page);
        let columns = self.columns(range.root_page);
        let equal = columns.iter().take(range.equal);
        let mut asked: Vec<String> = equal.map(|column| format!("{column} = ?")).collect();
        if let Some(column) = columns.get(range.equal) {
            match &range.then {
                Then::Nothing => {}
                Then::OneOf(count) => asked.push(one_of(column, *count)),
                Then::Within(low, high) => asked.extend(within(column, low, high)),
            }
        }
        format!("SEARCH {name} USING {index} ({})", asked.join(" AND "))
    }
}

/// Whether an index that was made for a key is that of the primary key of
/// `table`, and not of a `UNIQUE`.
fn is_primary(table: &TableMeta, index: &IndexMeta) -> bool {
    let of_column = |column: &usize| {
        let column = table.schema.get(*column);
        column.is_some_and(|column| column.constraints.contains(&Constraint::PrimaryKey))
    };
    let of_table = |rule: &TableRule| match rule {
        TableRule::PrimaryKey(names) => {
            let columns = names.iter().map(|name| table.position(name));
            columns.eq(index.key_columns.iter().map(|column| Some(*column)))
        }
        _ => false,
    };
    matches!(index.key_columns.as_slice(), [column] if of_column(column))
        || (table.constraints.iter()).any(|constraint| of_table(&constraint.rule))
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
