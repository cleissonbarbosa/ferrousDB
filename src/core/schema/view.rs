//! Views: a `SELECT` with a name, which is read as a table.
//!
//! What a view shows is found each time it is read. What it needs cannot be
//! taken from it: a change to the tables that would leave a view that cannot
//! be read is refused.

use std::{borrow::Cow, collections::HashMap};

use crate::core::{
    advanced_sql::{describe_view_query, execute_view_query},
    clock,
    db::FerrousDB,
    error_handling::FerrousDBError,
    explain::{self, Step, Told, Words},
    join::{Source, Sources},
    names::sql_name,
    parser::{
        command::{SQLCommand, SourceQuery},
        sql_parser::parse_sql,
    },
    query::{Prepared, ResultSet, Select},
    table::{ColumnSchema, Table},
    undo::Scope,
    wanted,
};

/// Views that can be read through one another.
const MAX_DEPTH: usize = 32;

/// A `SELECT` with a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub name: String,
    /// The names of its columns, or none for those that the `SELECT` gives.
    pub columns: Vec<String>,
    /// The `SELECT`, as SQL.
    pub query: String,
}

impl View {
    /// The statement that creates it.
    pub fn to_sql(&self) -> String {
        let columns = match self.columns.as_slice() {
            [] => String::new(),
            columns => {
                let columns: Vec<String> = columns.iter().map(|name| sql_name(name)).collect();
                format!(" ({})", columns.join(", "))
            }
        };
        let name = sql_name(&self.name);
        format!("CREATE VIEW {name}{columns} AS {}", self.query)
    }

    /// Relations that may need to be loaded for this view. The advanced
    /// evaluator resolves its own aliases and CTEs when it binds the query.
    pub(crate) fn referenced_names(&self) -> Vec<String> {
        match parse_view_query(&self.query) {
            Ok(SourceQuery::Select(select)) => select
                .relations()
                .map(|relation| relation.table.clone())
                .collect(),
            Ok(SourceQuery::Extended(sql)) => crate::core::advanced_sql::query_words(&sql),
            _ => Vec::new(),
        }
    }
}

impl FerrousDB {
    /// Creates a view of what a `SELECT` gives. `columns` are the names of its
    /// columns, or none for those that the `SELECT` gives.
    pub fn create_view(
        &mut self,
        name: &str,
        columns: Vec<String>,
        query: &str,
    ) -> Result<(), FerrousDBError> {
        self.add_view(name, columns, &parse_view_query(query)?)
    }

    pub(crate) fn add_view(
        &mut self,
        name: &str,
        columns: Vec<String>,
        source: &SourceQuery,
    ) -> Result<(), FerrousDBError> {
        let (query, sources) = match source {
            SourceQuery::Select(select) => {
                let query = select.to_string();
                if !matches!(parse_view_query(&query), Ok(SourceQuery::Select(read)) if &read == select)
                {
                    return Err(error("The SELECT cannot be written as text"));
                }
                let sources: Vec<_> = select
                    .relations()
                    .map(|relation| relation.table.clone())
                    .collect();
                (query, sources)
            }
            SourceQuery::Extended(query) => (query.clone(), Vec::new()),
        };
        self.apply(Scope::Views, |db| {
            if name.is_empty() || columns.iter().any(String::is_empty) {
                return Err(error("A view and its columns need a name"));
            }
            db.check_free(name)?;
            for source in sources {
                db.relation(&source, false, 0)?;
            }
            let view = View {
                name: name.to_string(),
                columns,
                query,
            };
            db.views.insert(name.to_string(), view);
            db.relation(name, false, 0).map(|_| ())
        })
    }

    /// Removes a view. Fails if another is made of it.
    pub fn drop_view(&mut self, name: &str) -> Result<(), FerrousDBError> {
        self.apply(Scope::Views, |db| {
            let needed = db.readable_views();
            if db.views.remove(name).is_none() {
                return Err(match db.tables.contains_key(name) {
                    true => error(&format!("'{name}' is a table, not a view")),
                    false => FerrousDBError::ViewNotFound(name.to_string()),
                });
            }
            let needed: Vec<String> = needed.into_iter().filter(|other| other != name).collect();
            db.check_views(&needed, |view| {
                format!("View '{name}' cannot be dropped: view '{view}' uses it")
            })
        })
    }

    /// The rows of a view, as a table.
    pub fn view_table(&self, name: &str) -> Result<Table, FerrousDBError> {
        self.view_table_at_depth(name, true, 0)
    }

    pub(crate) fn view_table_at_depth(
        &self,
        name: &str,
        rows: bool,
        depth: usize,
    ) -> Result<Table, FerrousDBError> {
        match self.views.contains_key(name) {
            true => Ok(self.relation(name, rows, depth)?.into_owned()),
            false => Err(FerrousDBError::ViewNotFound(name.to_string())),
        }
    }

    /// The columns of a view, without looking at any row.
    pub fn view_columns(&self, name: &str) -> Result<Vec<ColumnSchema>, FerrousDBError> {
        match self.views.contains_key(name) {
            true => Ok(self.relation(name, false, 0)?.into_owned().schema),
            false => Err(FerrousDBError::ViewNotFound(name.to_string())),
        }
    }

    /// The tables and views that a view is made of.
    pub fn sources_of_view(&self, name: &str) -> Vec<String> {
        let Some(Ok(query)) = self
            .views
            .get(name)
            .map(|view| parse_view_query(&view.query))
        else {
            return Vec::new();
        };
        let select = match query {
            SourceQuery::Select(select) => select,
            SourceQuery::Extended(sql) => {
                return describe_view_query(self, &sql, 1)
                    .map_or_else(|_| Vec::new(), |found| found.dependencies)
            }
        };
        let mut sources = Vec::new();
        for relation in select.relations() {
            if !sources.contains(&relation.table) {
                sources.push(relation.table.clone());
            }
        }
        sources
    }

    /// Runs a `SELECT` over tables and views.
    pub(crate) fn select(&self, select: &Select) -> Result<ResultSet, FerrousDBError> {
        let _running = clock::start();
        self.reading(select, true, 0)?.run()
    }

    /// Runs a `SELECT` as [`FerrousDB::select`] does, and gives with its rows
    /// the type of each of their columns, where it has one.
    pub(crate) fn select_at_depth(
        &self,
        select: &Select,
        rows: bool,
        depth: usize,
        view_db: &Self,
    ) -> Result<(ResultSet, Vec<Option<String>>), FerrousDBError> {
        let _running = clock::start();
        let reading = self.reading_with_views(select, rows, depth, view_db)?;
        let (columns, kinds) = reading.column_types();
        let result = if rows {
            reading.run()?
        } else {
            reading.check_joins()?;
            ResultSet {
                columns,
                rows: Vec::new(),
            }
        };
        Ok((result, kinds))
    }

    /// The type of each column that a query gives, where it has one, without
    /// looking at any row: what a view of it would have.
    pub(crate) fn types_of_query(
        &self,
        query: &SourceQuery,
    ) -> Result<Vec<Option<String>>, FerrousDBError> {
        match query {
            SourceQuery::Select(select) => Ok(self.reading(select, false, 1)?.column_types().1),
            SourceQuery::Extended(sql) => Ok(describe_view_query(self, sql, 1)?.kinds),
        }
    }

    pub(crate) fn schema_for_query(&self) -> FerrousDB {
        let mut schema = FerrousDB::in_memory();
        schema.views.clone_from(&self.views);
        schema.tables.extend(
            self.tables
                .iter()
                .map(|(name, table)| (name.clone(), without_rows(table))),
        );
        schema
    }

    /// The steps that a `SELECT` takes to read what it reads, as the rows of
    /// `EXPLAIN QUERY PLAN`.
    pub(crate) fn explain(&self, select: &Select) -> Result<ResultSet, FerrousDBError> {
        let _running = clock::start();
        let reading = self.reading(select, true, 0)?;
        Ok(explain::result(reading.explain(&Words(self), None)?))
    }

    /// As [`FerrousDB::explain`], of a `SELECT` whose tables are read as
    /// `told` and not as this database would read them. The `SELECT` is
    /// read against this database all the same, and one that is wrong
    /// fails.
    pub(crate) fn explain_told(
        &self,
        select: &Select,
        told: Told,
    ) -> Result<ResultSet, FerrousDBError> {
        let _running = clock::start();
        let reading = self.reading(select, true, 0)?;
        Ok(explain::result(reading.explain(&Words(self), Some(told))?))
    }

    /// Makes a `SELECT` ready to be run. `rows` and `depth` are as in
    /// [`FerrousDB::relation`].
    pub(crate) fn reading(
        &self,
        select: &Select,
        rows: bool,
        depth: usize,
    ) -> Result<Reading<'_>, FerrousDBError> {
        self.reading_with_views(select, rows, depth, self)
    }

    fn reading_with_views<'a>(
        &'a self,
        select: &Select,
        rows: bool,
        depth: usize,
        view_db: &'a Self,
    ) -> Result<Reading<'a>, FerrousDBError> {
        let mut sources = Vec::new();
        let mut views = Vec::new();
        for (at, relation) in select.relations().enumerate() {
            let name = &relation.table;
            let mut indexes = Vec::new();
            let mut rows_known = false;
            let table = match self.tables.get(name) {
                Some(table) if rows => {
                    indexes = self.indexes_on(name);
                    rows_known = true;
                    Cow::Borrowed(table)
                }
                Some(table) => Cow::Owned(without_rows(table)),
                None => {
                    let (table, reading) = view_db.reading_of_view(name, rows, depth)?;
                    views.push((at, reading));
                    Cow::Owned(table)
                }
            };
            sources.push(Source {
                qualifier: relation.qualifier().to_string(),
                rows_known,
                table,
                indexes,
            });
        }
        let sources = Sources::new(sources);
        Ok(Reading {
            prepared: Prepared::new(select, &sources)?,
            sources,
            views,
        })
    }

    /// The columns that the view called `name` shows, as a table without rows,
    /// and what gives its rows.
    fn reading_of_view(
        &self,
        name: &str,
        rows: bool,
        depth: usize,
    ) -> Result<(Table, ViewReading<'_>), FerrousDBError> {
        let view = (self.views.get(name))
            .ok_or_else(|| FerrousDBError::TableNotFound(name.to_string()))?;
        if depth == MAX_DEPTH {
            return Err(error(&format!(
                "View '{name}' is read through more than {MAX_DEPTH} others"
            )));
        }
        let (names, kinds, reading) = match parse_view_query(&view.query)? {
            SourceQuery::Select(select) => {
                let reading = self.reading(&select, rows, depth + 1)?;
                let (names, kinds) = reading.column_types();
                (names, kinds, ViewReading::Plain(Box::new(reading)))
            }
            SourceQuery::Extended(sql) => {
                let found = describe_view_query(self, &sql, depth + 1)?;
                (
                    found.result.columns,
                    found.kinds,
                    ViewReading::Advanced {
                        db: self,
                        sql,
                        depth: depth + 1,
                        rows,
                    },
                )
            }
        };
        if !view.columns.is_empty() && view.columns.len() != names.len() {
            return Err(error(&format!(
                "View '{name}' names {} columns and its SELECT gives {}",
                view.columns.len(),
                names.len()
            )));
        }
        let mut table = Table::new(name.to_string(), Vec::new());
        table.is_view = true;
        for (at, (column, data_type)) in names.into_iter().zip(kinds).enumerate() {
            let column = view.columns.get(at).map_or(column.as_str(), String::as_str);
            if table.position(column).is_some() {
                return Err(error(&format!(
                    "Column {column} is listed more than once in view '{name}'"
                )));
            }
            let data_type = data_type.ok_or_else(|| {
                error(&format!(
                    "Column {column} of view '{name}' has no type: give it one with CAST"
                ))
            })?;
            let column = ColumnSchema::new(column.to_string(), data_type);
            table.schema.push(column);
        }
        Ok((table, reading))
    }

    /// The table called `name`, or what the view called `name` shows. Without
    /// `rows` there may be none, as when only its columns matter.
    fn relation(
        &self,
        name: &str,
        rows: bool,
        depth: usize,
    ) -> Result<Cow<'_, Table>, FerrousDBError> {
        if let Some(table) = self.tables.get(name) {
            return Ok(match rows {
                true => Cow::Borrowed(table),
                false => Cow::Owned(without_rows(table)),
            });
        }
        let (mut table, reading) = self.reading_of_view(name, rows, depth)?;
        for values in reading.run()?.rows {
            table.add_row(values)?;
        }
        Ok(Cow::Owned(table))
    }

    /// Fails if there is a table or a view of this name.
    pub(crate) fn check_free(&self, name: &str) -> Result<(), FerrousDBError> {
        if self.tables.contains_key(name) {
            return Err(FerrousDBError::TableExists(name.to_string()));
        }
        match self.views.contains_key(name) {
            true => Err(error(&format!("View '{name}' already exists"))),
            false => Ok(()),
        }
    }

    /// Why a view cannot be read, if it cannot.
    pub(crate) fn fault_of_view(&self, name: &str) -> Option<FerrousDBError> {
        self.relation(name, false, 0).err()
    }

    /// The views that can be read, in order.
    pub(crate) fn readable_views(&self) -> Vec<String> {
        let mut names: Vec<String> = (self.views.keys())
            .filter(|name| self.fault_of_view(name).is_none())
            .cloned()
            .collect();
        names.sort_unstable();
        names
    }

    /// Fails if one of the views cannot be read. `why` says what that is to a
    /// person, by the name of the view.
    pub(crate) fn check_views(
        &self,
        views: &[String],
        why: impl Fn(&str) -> String,
    ) -> Result<(), FerrousDBError> {
        let broken = views.iter().find(|name| self.fault_of_view(name).is_some());
        match broken {
            Some(view) => Err(FerrousDBError::ConstraintViolation(why(view))),
            None => Ok(()),
        }
    }
}

/// A `SELECT` that is ready to be run, with what it reads.
pub(crate) struct Reading<'a> {
    prepared: Prepared,
    /// Those that are views have no rows yet.
    sources: Sources<'a>,
    /// What gives the rows of those, by their places.
    views: Vec<(usize, ViewReading<'a>)>,
}

enum ViewReading<'a> {
    Plain(Box<Reading<'a>>),
    Advanced {
        db: &'a FerrousDB,
        sql: String,
        depth: usize,
        rows: bool,
    },
}

impl ViewReading<'_> {
    fn run(self) -> Result<ResultSet, FerrousDBError> {
        match self {
            Self::Plain(reading) => reading.run(),
            Self::Advanced {
                db,
                sql,
                depth,
                rows: true,
            } => execute_view_query(db, &sql, depth),
            Self::Advanced { rows: false, .. } => Ok(ResultSet {
                columns: Vec::new(),
                rows: Vec::new(),
            }),
        }
    }
}

impl Reading<'_> {
    /// A schema check never runs the joins, which normally report invalid ON
    /// clauses when they execute in query order.
    fn check_joins(self) -> Result<(), FerrousDBError> {
        for (_, view) in self.views {
            if let ViewReading::Plain(view) = view {
                view.check_joins()?;
            }
        }
        for join in self.prepared.joins {
            join.on.transpose()?;
        }
        Ok(())
    }

    fn column_types(&self) -> (Vec<String>, Vec<Option<String>>) {
        self.prepared
            .columns(&self.sources)
            .map(|(name, kind)| (name.to_string(), kind.map(str::to_string)))
            .unzip()
    }
    /// The width of the result, including expansions of `*`.
    pub(crate) fn width(&self) -> usize {
        self.prepared.columns(&self.sources).len()
    }

    /// Runs the `SELECT`. A view is asked for no more than it needs of it, but
    /// for what may fail: it fails if the view does.
    pub(crate) fn run(self) -> Result<ResultSet, FerrousDBError> {
        let Reading {
            prepared,
            mut sources,
            views,
        } = self;
        for (at, mut view) in views {
            if let ViewReading::Plain(view) = &mut view {
                view.give_only(&prepared, &sources, at);
            }
            sources.fill(at, view.run()?.rows)?;
        }
        prepared.run(sources)
    }

    /// The steps it takes. No view is read: a view is asked for nothing that
    /// the rows of another view would tell. With `told`, its tables are read
    /// as that says.
    fn explain(self, words: &Words, told: Option<Told>) -> Result<Vec<Step>, FerrousDBError> {
        let Reading {
            mut prepared,
            sources,
            views,
        } = self;
        let mut steps = HashMap::new();
        for (at, view) in views {
            let parts = match view {
                ViewReading::Plain(mut view) => {
                    view.give_only(&prepared, &sources, at);
                    view.explain(words, None)?
                }
                ViewReading::Advanced { .. } => vec![Step::new("EVALUATE VIEW QUERY".to_string())],
            };
            steps.insert(at, parts);
        }
        prepared.explain(&sources, words, steps, told)
    }

    /// Gives no more of the result than what `reader`, which has it at `at` of
    /// what it reads, does not leave out anyway. What may fail is not left out.
    fn give_only(&mut self, reader: &Prepared, sources: &Sources, at: usize) {
        if self.prepared.can_leave_out() {
            let wanted = reader.wanted_of(sources, at, self.rows_read(), wanted::FEW, false);
            self.prepared.leave_out(wanted);
        }
        let read = sources.positions(at, &reader.columns_read());
        self.prepared.leave_out_columns(|at| read.contains(&at));
        if let Some(count) = reader.first_rows_of(sources, at) {
            self.prepared.stop_after(count);
        }
    }

    /// How many rows of tables it reads, if it reads them all.
    fn rows_read(&self) -> usize {
        let views = self.views.iter().filter_map(|(_, view)| match view {
            ViewReading::Plain(view) => Some(view.rows_read()),
            ViewReading::Advanced { .. } => None,
        });
        self.sources.rows() + views.sum::<usize>()
    }
}

/// A table with the columns of another.
pub(crate) fn without_rows(table: &Table) -> Table {
    Table {
        is_view: table.is_view,
        ..Table::new(table.name.clone(), table.schema.clone())
    }
}

fn parse_view_query(query: &str) -> Result<SourceQuery, FerrousDBError> {
    match parse_sql(query)? {
        SQLCommand::SelectFrom(select) => Ok(SourceQuery::Select(select)),
        SQLCommand::ExtendedQuery(sql) => Ok(SourceQuery::Extended(sql)),
        _ => Err(error("A view is made of a SELECT")),
    }
}

fn error(message: &str) -> FerrousDBError {
    FerrousDBError::ParseError(message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::scalar::Column;

    fn read(query: &str) -> Result<Select, FerrousDBError> {
        match parse_view_query(query)? {
            SourceQuery::Select(select) => Ok(select),
            _ => Err(error("Expected a plain SELECT")),
        }
    }

    /// What the view that is last in the `FROM` of a `SELECT` tests its rows
    /// for besides what it says itself, in terms of what it is made of.
    fn wanted(db: &FerrousDB, sql: &str) -> Vec<String> {
        let reading = db.reading(&read(sql).unwrap(), true, 0).unwrap();
        let Reading {
            prepared,
            mut sources,
            views,
        } = reading;
        let mut found = Vec::new();
        for (at, view) in views {
            let ViewReading::Plain(mut view) = view else {
                unreachable!()
            };
            view.give_only(&prepared, &sources, at);
            let wanted = view.prepared.wanted.iter();
            let text = wanted.map(|one| one.condition.to_sql_with_names(&Column::plain));
            found = text.collect();
            sources.fill(at, view.run().unwrap().rows).unwrap();
        }
        found
    }

    fn library() -> FerrousDB {
        let mut db = FerrousDB::in_memory();
        for statement in [
            "CREATE TABLE people (id INT, name TEXT, town TEXT)",
            "CREATE TABLE books (id INT, title TEXT, pages INT)",
            "CREATE TABLE loans (id INT, person INT, book INT, day TEXT, fee REAL)",
            "INSERT INTO people VALUES (1, 'Ann', 'Rio'), (2, 'Bob', 'Faro'), (3, 'Cy', 'Rio')",
            "INSERT INTO books VALUES (1, 'Ink', 90), (2, 'Oak', 5), (3, 'Sea', 300)",
            "INSERT INTO loans VALUES (1, 1, 1, '2026-01-05', 1), (2, 3, 1, '2026-02-07', NULL), \
             (3, 1, 3, '2026-02-11', 2.5), (4, 2, 2, '2026-03-01', 4)",
            "CREATE VIEW lent AS SELECT l.id, l.person, b.title, SUBSTR(l.day, 1, 7) AS month, \
             COALESCE(l.fee, 0.0) AS fee FROM loans l JOIN books b ON b.id = l.book",
            "CREATE VIEW cheap (n, who, what) AS \
             SELECT id, person, title FROM lent WHERE fee < 1.0 ORDER BY month",
            "CREATE VIEW by_person AS SELECT person, SUBSTR(day, 1, 4) AS year, COUNT(*) AS n, \
             MAX(day) AS last FROM loans GROUP BY person, SUBSTR(day, 1, 4)",
            "CREATE VIEW paid AS SELECT person, SUM(fee) AS fees FROM loans GROUP BY person",
            "CREATE VIEW towns AS SELECT DISTINCT town FROM people",
            "CREATE VIEW first AS SELECT id, person FROM loans ORDER BY id LIMIT 1",
            "CREATE VIEW rest AS SELECT id, person FROM loans ORDER BY id OFFSET 1",
            "CREATE VIEW pace AS SELECT id, 100 / pages AS pace FROM books",
            "CREATE VIEW total AS SELECT COUNT(*) AS n FROM loans",
        ] {
            let run = db.execute(statement);
            run.unwrap_or_else(|err| panic!("{statement}: {err}"));
        }
        // Too many to be few, and nothing to do with each other.
        for id in 100..200 {
            for statement in [
                format!("INSERT INTO people VALUES ({id}, 'Nobody', 'Far')"),
                format!("INSERT INTO books VALUES ({id}, 'Nothing', 1)"),
                format!(
                    "INSERT INTO loans VALUES ({id}, {}, 99, '2025-01-01', 9)",
                    id + 500
                ),
            ] {
                db.execute(&statement).unwrap();
            }
        }
        db.execute("CREATE TABLE pair (id INT, name TEXT)").unwrap();
        db.execute("INSERT INTO pair VALUES (1, 'Ink'), (3, NULL)")
            .unwrap();
        db
    }

    #[test]
    fn a_where_becomes_one_on_what_the_columns_of_a_view_are_made_of() {
        let db = library();
        let cases: [(&str, &[&str]); 18] = [
            ("SELECT * FROM lent WHERE id = 1", &["l.id = 1"]),
            ("SELECT * FROM lent WHERE id = '1'", &["l.id = 1"]),
            (
                "SELECT x.title FROM lent AS x WHERE x.title LIKE 'I%' AND x.person IN (1, 2)",
                &["b.title LIKE 'I%'", "l.person IN (1, 2)"],
            ),
            (
                "SELECT * FROM lent WHERE month = '2026-01' OR fee > 2",
                &["SUBSTR(l.day, 1, 7) = '2026-01' OR COALESCE(l.fee, 0.0) > 2"],
            ),
            // Whatever else is asked of it.
            (
                "SELECT COUNT(*) FROM lent WHERE id > 1 GROUP BY month ORDER BY 1 LIMIT 1",
                &["l.id > 1"],
            ),
            // Through one view to another, with other names.
            ("SELECT * FROM cheap WHERE who = 1", &["person = 1"]),
            ("SELECT * FROM towns WHERE town = 'Rio'", &["town = 'Rio'"]),
            // The keys of groups are those of their rows.
            (
                "SELECT * FROM by_person WHERE person = 1 AND year = '2026'",
                &["person = 1", "SUBSTR(day, 1, 4) = '2026'"],
            ),
            (
                "SELECT * FROM by_person WHERE year > '2025' AND n > 1 AND last > ''",
                &["SUBSTR(day, 1, 4) > '2025'"],
            ),
            // Nothing is said of any column, or something may fail.
            ("SELECT * FROM lent WHERE 1 = 2", &[]),
            ("SELECT * FROM lent WHERE id = 1 AND 1 / id = 1", &[]),
            ("SELECT * FROM lent WHERE id + 0 = 1", &[]),
            ("SELECT * FROM paid WHERE person = 1", &[]),
            ("SELECT * FROM pace WHERE id = 1", &[]),
            // Other rows would take the place of those.
            ("SELECT * FROM first WHERE person = 3", &[]),
            ("SELECT * FROM rest WHERE person = 3", &[]),
            // It has a row even if there are none.
            ("SELECT * FROM total WHERE n = 7", &[]),
            ("SELECT * FROM lent", &[]),
        ];
        for (sql, expected) in cases {
            assert_eq!(wanted(&db, sql), expected, "{sql}");
        }
    }

    #[test]
    fn a_join_says_what_is_wanted_of_a_view_too() {
        let db = library();
        let cases: [(&str, &[&str]); 26] = [
            (
                "SELECT p.name FROM people p JOIN lent v ON v.person = p.id AND v.fee > 1 \
                 WHERE v.month = '2026-01' AND p.town <> v.title",
                &[
                    "COALESCE(l.fee, 0.0) > 1",
                    "SUBSTR(l.day, 1, 7) = '2026-01'",
                ],
            ),
            (
                "SELECT p.name FROM lent v JOIN people p ON v.person = p.id AND v.fee > 1",
                &["COALESCE(l.fee, 0.0) > 1"],
            ),
            (
                "SELECT p.name FROM lent v CROSS JOIN people p WHERE v.id = 1",
                &["l.id = 1"],
            ),
            // Where there is no row of the view there is one of NULLs.
            (
                "SELECT p.name FROM people p LEFT JOIN lent v ON v.person = p.id AND v.fee > 1",
                &["COALESCE(l.fee, 0.0) > 1"],
            ),
            (
                "SELECT p.name FROM people p LEFT JOIN lent v ON v.person = p.id \
                 WHERE v.title = 'Ink' AND v.fee IS NOT NULL",
                &["b.title = 'Ink'", "COALESCE(l.fee, 0.0) IS NOT NULL"],
            ),
            (
                "SELECT p.name FROM people p LEFT JOIN lent v ON v.person = p.id \
                 WHERE v.id IS NULL AND COALESCE(v.title, 'none') = 'none'",
                &[],
            ),
            // That is only so for the one that is joined like this.
            (
                "SELECT p.name FROM lent v LEFT JOIN people p ON v.person = p.id \
                 WHERE v.id IS NULL",
                &["l.id IS NULL"],
            ),
            (
                "SELECT p.name FROM lent v LEFT JOIN people p ON v.person = p.id AND v.fee > 1",
                &[],
            ),
            // The values that it has to be equal to, if they are few.
            (
                "SELECT v.id FROM people p JOIN lent v ON v.person = p.id WHERE p.town = 'Rio'",
                &["l.person IN (1, 3)"],
            ),
            (
                "SELECT v.id FROM lent v JOIN people p ON v.person = p.id WHERE p.name = 'Cy'",
                &["l.person = 3"],
            ),
            (
                "SELECT v.id FROM people p CROSS JOIN lent v \
                 WHERE p.id = v.person AND p.name = 'none'",
                &["l.person IN ()"],
            ),
            (
                "SELECT v.id FROM people p LEFT JOIN lent v ON v.person = p.id WHERE p.id = 1",
                &["l.person = 1"],
            ),
            (
                "SELECT v.id FROM lent v LEFT JOIN people p ON v.person = p.id WHERE p.id = 1",
                &["l.person = 1"],
            ),
            (
                "SELECT v.person FROM people p JOIN by_person v ON v.person = p.id \
                 WHERE p.id = 2",
                &["person = 2"],
            ),
            // They are those of a view before it, but not of one after it.
            (
                "SELECT a.n FROM cheap a JOIN lent v ON v.id = a.n WHERE a.what = 'Ink'",
                &["l.id = 2"],
            ),
            (
                "SELECT v.id FROM lent v LEFT JOIN people p ON v.person = p.id \
                 WHERE p.name IS NULL",
                &[],
            ),
            (
                "SELECT v.id FROM lent v LEFT JOIN people p ON v.person = p.id",
                &[],
            ),
            // Those of a few rows need no other reason.
            (
                "SELECT v.id FROM pair p LEFT JOIN lent v ON v.person = p.id AND v.month > ''",
                &["SUBSTR(l.day, 1, 7) > ''", "l.person IN (1, 3)"],
            ),
            (
                "SELECT v.id FROM lent v LEFT JOIN pair p ON v.person = p.id",
                &[],
            ),
            (
                "SELECT v.id FROM lent v JOIN pair p ON v.title = p.name",
                &["b.title = 'Ink'"],
            ),
            (
                "SELECT v.id FROM people p JOIN lent v ON v.person = p.id AND v.title = p.name \
                 WHERE v.id = 1 AND p.town = 'Faro'",
                &["l.id = 1", "l.person = 2", "b.title = 'Bob'"],
            ),
            (
                "SELECT v.id FROM pair p JOIN lent v ON v.person > p.id WHERE p.id = 1",
                &[],
            ),
            // With an ON that may fail it has to be tested on all the rows.
            (
                "SELECT v.id FROM people p JOIN lent v ON v.person = p.id AND 1 / p.id > 0 \
                 WHERE p.id = 1 AND v.id = 1",
                &[],
            ),
            // What its own does not match is not tested any more, though.
            (
                "SELECT v.id FROM people p JOIN lent v ON v.person = p.id AND v.fee > 1 \
                 WHERE 1 / p.id > 0",
                &["COALESCE(l.fee, 0.0) > 1"],
            ),
            // Equal numbers of other types are no keys.
            (
                "SELECT v.id FROM people p JOIN lent v ON v.fee = p.id WHERE p.id = 1",
                &[],
            ),
            // An ON that finds no row of its own says nothing of the others.
            (
                "SELECT v.id FROM people p JOIN lent v ON true \
                 LEFT JOIN books b ON v.person = p.id AND b.id = 1 WHERE p.id = 1",
                &[],
            ),
        ];
        for (sql, expected) in cases {
            assert_eq!(wanted(&db, sql), expected, "{sql}");
        }
    }

    #[test]
    fn values_are_looked_for_only_while_they_are_few() {
        let mut db = library();
        let mut run = |sql: &str| db.execute(sql).map(|_| ()).unwrap();
        run("CREATE TABLE keys (k INT, g INT)");
        run("CREATE TABLE things (k INT)");
        let keys: Vec<String> = (0..33).map(|k| format!("({k}, {})", k / 32)).collect();
        run(&format!("INSERT INTO keys VALUES {}", keys.join(", ")));
        run("CREATE VIEW some AS SELECT k FROM things");
        let count = |db: &FerrousDB, sql: &str| match wanted(db, sql).as_slice() {
            [] => None,
            [one] => Some(one.matches(',').count() + 1),
            more => panic!("{more:?}"),
        };
        let few = "SELECT s.k FROM keys JOIN some s ON s.k = keys.k WHERE g = 0";
        let more = "SELECT s.k FROM keys JOIN some s ON s.k = keys.k WHERE g >= 0";
        // The view reads no rows, so that reading others costs more than it.
        assert_eq!((count(&db, few), count(&db, more)), (None, None));
        let things: Vec<String> = (0..40).map(|k| format!("({k})")).collect();
        let fill = format!("INSERT INTO things VALUES {}", things.join(", "));
        db.execute(&fill).unwrap();
        assert_eq!((count(&db, few), count(&db, more)), (Some(32), None));
        // An index finds them without reading the others.
        db.execute("DELETE FROM things WHERE k > 1").unwrap();
        assert_eq!(count(&db, few), None);
        db.execute("CREATE INDEX ON keys (g)").unwrap();
        assert_eq!(count(&db, few), Some(32));
    }

    /// A view of a view of others repeats what it is made of.
    #[test]
    fn what_is_wanted_does_not_get_longer_and_longer() {
        let mut db = FerrousDB::in_memory();
        let mut run = |sql: &str| db.execute(sql).map(|_| ()).unwrap();
        run("CREATE TABLE t (a TEXT, b TEXT)");
        run("INSERT INTO t VALUES ('x', 'y')");
        run("CREATE VIEW v0 AS SELECT COALESCE(a, a, b) AS a, b FROM t");
        // Enough to tell, and to fit in memory if it did get longer.
        for depth in 1..16 {
            run(&format!(
                "CREATE VIEW v{depth} AS SELECT COALESCE(a, a, b) AS a, b FROM v{}",
                depth - 1
            ));
        }
        let reading = db.reading(&read("SELECT b FROM v15 WHERE a = 'x'").unwrap(), true, 0);
        let Reading {
            prepared,
            mut sources,
            mut views,
        } = reading.unwrap();
        let mut reader = prepared;
        let mut lengths = Vec::new();
        while let Some((at, ViewReading::Plain(mut view))) = views.pop() {
            view.give_only(&reader, &sources, at);
            let wanted = view.prepared.wanted.iter();
            let text = wanted.map(|one| one.condition.to_sql_with_names(&Column::plain));
            lengths.push(text.map(|text| text.len()).sum::<usize>());
            (reader, sources, views) = (view.prepared, view.sources, view.views);
        }
        assert_eq!(lengths.len(), 16);
        assert!(lengths[0] > 0 && lengths.iter().all(|length| *length < 4_000));
        assert_eq!(lengths[15], 0, "{lengths:?}");
        let found = db.query("SELECT b FROM v15 WHERE a = 'x'").unwrap();
        assert_eq!(found.rows.len(), 1);
        assert_eq!(
            db.query("SELECT b FROM v15 WHERE a = 'z'")
                .unwrap()
                .rows
                .len(),
            0
        );
    }
}
