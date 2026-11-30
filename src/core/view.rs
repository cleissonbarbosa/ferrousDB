//! Views: a `SELECT` with a name, which is read as a table.
//!
//! What a view shows is found each time it is read. What it needs cannot be
//! taken from it: a change to the tables that would leave a view that cannot
//! be read is refused.

use std::borrow::Cow;

use super::{
    clock,
    db::FerrousDB,
    error_handling::FerrousDBError,
    join::{Source, Sources},
    names::sql_name,
    parser::{command::SQLCommand, sql_parser::parse_sql},
    query::{self, Select},
    table::{ColumnSchema, Table},
    undo::Scope,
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
        let select = read(query)?;
        self.add_view(name, columns, &select)
    }

    pub(super) fn add_view(
        &mut self,
        name: &str,
        columns: Vec<String>,
        select: &Select,
    ) -> Result<(), FerrousDBError> {
        self.apply(Scope::Views, |db| {
            if name.is_empty() || columns.iter().any(String::is_empty) {
                return Err(error("A view and its columns need a name"));
            }
            db.check_free(name)?;
            // It cannot be made of itself.
            for relation in select.relations() {
                db.relation(&relation.table, false, 0)?;
            }
            let query = select.to_string();
            // It is this text that is kept.
            if !read(&query).is_ok_and(|read| read == *select) {
                return Err(error("The SELECT cannot be written as text"));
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
        match self.views.contains_key(name) {
            true => Ok(self.relation(name, true, 0)?.into_owned()),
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
        let view = self.views.get(name);
        let Some(Ok(select)) = view.map(|view| read(&view.query)) else {
            return Vec::new();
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
    pub(super) fn select(&self, select: &Select) -> Result<query::ResultSet, FerrousDBError> {
        let _running = clock::start();
        query::run(select, &self.sources(select, true, 0)?)
    }

    /// What a `SELECT` reads, as [`FerrousDB::relation`] gives it.
    fn sources(
        &self,
        select: &Select,
        rows: bool,
        depth: usize,
    ) -> Result<Sources<'_>, FerrousDBError> {
        let sources = select.relations().map(|relation| {
            let table = self.relation(&relation.table, rows, depth)?;
            // They are of the rows of the table, which there have to be.
            let indexes = match table {
                Cow::Borrowed(_) => (self.indexes.values())
                    .filter(|index| index.table_name() == relation.table)
                    .collect(),
                Cow::Owned(_) => Vec::new(),
            };
            Ok(Source {
                qualifier: relation.qualifier().to_string(),
                table,
                indexes,
            })
        });
        let sources = sources.collect::<Result<_, FerrousDBError>>()?;
        Ok(Sources::new(sources))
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
                false => Cow::Owned(Table {
                    is_view: table.is_view,
                    ..Table::new(table.name.clone(), table.schema.clone())
                }),
            });
        }
        let view = (self.views.get(name))
            .ok_or_else(|| FerrousDBError::TableNotFound(name.to_string()))?;
        if depth == MAX_DEPTH {
            return Err(error(&format!(
                "View '{name}' is read through more than {MAX_DEPTH} others"
            )));
        }
        let select = read(&view.query)?;
        let sources = self.sources(&select, rows, depth + 1)?;
        let (result, types) = query::run_typed(&select, &sources)?;

        let names = match view.columns.is_empty() {
            true => result.columns,
            false if view.columns.len() == result.columns.len() => view.columns.clone(),
            false => {
                return Err(error(&format!(
                    "View '{name}' names {} columns and its SELECT gives {}",
                    view.columns.len(),
                    result.columns.len()
                )))
            }
        };
        let mut table = Table::new(name.to_string(), Vec::new());
        table.is_view = true;
        for (column, data_type) in names.into_iter().zip(types) {
            if table.position(&column).is_some() {
                return Err(error(&format!(
                    "Column {column} is listed more than once in view '{name}'"
                )));
            }
            let data_type = data_type.ok_or_else(|| {
                error(&format!(
                    "Column {column} of view '{name}' has no type: give it one with CAST"
                ))
            })?;
            table.schema.push(ColumnSchema::new(column, data_type));
        }
        for values in result.rows {
            table.add_row(values)?;
        }
        Ok(Cow::Owned(table))
    }

    /// Fails if there is a table or a view of this name.
    pub(super) fn check_free(&self, name: &str) -> Result<(), FerrousDBError> {
        if self.tables.contains_key(name) {
            return Err(FerrousDBError::TableExists(name.to_string()));
        }
        match self.views.contains_key(name) {
            true => Err(error(&format!("View '{name}' already exists"))),
            false => Ok(()),
        }
    }

    /// Why a view cannot be read, if it cannot.
    pub(super) fn fault_of_view(&self, name: &str) -> Option<FerrousDBError> {
        self.relation(name, false, 0).err()
    }

    /// The views that can be read, in order.
    pub(super) fn readable_views(&self) -> Vec<String> {
        let mut names: Vec<String> = (self.views.keys())
            .filter(|name| self.fault_of_view(name).is_none())
            .cloned()
            .collect();
        names.sort_unstable();
        names
    }

    /// Fails if one of the views cannot be read. `why` says what that is to a
    /// person, by the name of the view.
    pub(super) fn check_views(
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

fn read(query: &str) -> Result<Select, FerrousDBError> {
    match parse_sql(query)? {
        SQLCommand::SelectFrom(select) => Ok(select),
        _ => Err(error("A view is made of a SELECT")),
    }
}

fn error(message: &str) -> FerrousDBError {
    FerrousDBError::ParseError(message.to_string())
}
