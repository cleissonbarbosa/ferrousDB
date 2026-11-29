use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};

use super::{
    condition::Condition,
    constraints::{self, ReferencedKeys},
    error_handling::FerrousDBError,
    file::{self, Unreadable},
    generated::{self, Changed, Generated},
    index::{Index, IndexType},
    lock::{self, DatabaseLock},
    params::{self, Param},
    permissions::keep_permissions,
    query::{self, Output, ResultSet},
    row::Row,
    scalar::{Kind, Scalar},
    table::{canonical_type, kept_as, ColumnSchema, Table},
    transaction::Transaction,
    undo::{Attempt, Scope},
    view::View,
    write_ahead_log::WriteAheadLog,
};
use crate::{
    core::parser::{
        command::{Assignment, Inserted, SQLCommand},
        sql_parser::parse_sql_with,
    },
    params, DataType,
};

/// File used by [`FerrousDB::new`], relative to the current directory.
const DEFAULT_PATH: &str = "data.ferrous";

/// Name of the statement log of [`DEFAULT_PATH`], kept in the same directory.
const LOG_FILE_NAME: &str = "ferrousdb.log";

/// Rows an UPDATE moves one by one in an index. Moving a row costs as much as
/// the number of rows with the same value, so for more rows than these the
/// index is built again, which costs less than the UPDATE has already spent
/// on looking for them.
const MAX_INDEX_MOVES: usize = 64;

/// What an UPDATE writes: the columns and the values for them, in the same
/// order for every row.
enum NewValues {
    /// The same for all the rows.
    Same(Vec<(usize, Option<DataType>)>),
    /// Those of each row.
    Each(Vec<Vec<(usize, Option<DataType>)>>),
}

impl NewValues {
    /// Those of the row that is the `n`th to be written.
    fn of(&self, n: usize) -> &[(usize, Option<DataType>)] {
        match self {
            NewValues::Same(values) => values,
            NewValues::Each(rows) => &rows[n],
        }
    }
}

pub enum PageResult<'a> {
    TableNotFound,
    PageOutOfRange,
    Page(Vec<&'a Row>),
}

/// A database.
#[derive(Clone, PartialEq, Debug)]
pub struct FerrousDB {
    pub tables: HashMap<String, Table>,
    pub indexes: HashMap<String, Index>,
    pub views: HashMap<String, View>,
    /// File the database is saved to, or `None` for a database that lives
    /// only in memory. It is not part of the saved data.
    path: Option<PathBuf>,
    /// Keeps other sessions from opening the file. Shared by the copies of
    /// the database, and not part of the saved data.
    lock: DatabaseLock,
    /// The transaction that is open, if there is one. It is not part of the
    /// saved data.
    pub(super) transaction: Option<Transaction>,
}

impl Default for FerrousDB {
    fn default() -> Self {
        Self::new()
    }
}

impl FerrousDB {
    /// Opens the database kept in `data.ferrous` in the current directory.
    ///
    /// # Panics
    ///
    /// Panics if the file exists but cannot be read as a database, or if it
    /// is already open. Use [`FerrousDB::open`] to handle that case instead.
    pub fn new() -> Self {
        match Self::open(DEFAULT_PATH) {
            Ok(db) => db,
            Err(err) => panic!("failed to open {}: {}", DEFAULT_PATH, err),
        }
    }

    /// Opens the database stored at `path` and loads its contents.
    ///
    /// A missing file is not an error: the database starts empty and the file
    /// is created by the first change.
    ///
    /// The database is locked until it and all its copies are dropped. Opening
    /// it again before that, from any process, is a
    /// [`FerrousDBError::DatabaseLocked`]. The lock is on a file beside it,
    /// `<path>.lock`, which is not removed.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, FerrousDBError> {
        let path = lock::resolve(path.as_ref())?;
        if path.is_dir() {
            // Locking it first would leave a lock file beside the directory.
            return Err(io::Error::from(io::ErrorKind::IsADirectory).into());
        }
        // Locked before it is read, or another session could still change it.
        let lock = DatabaseLock::acquire(&path)?;
        let mut db = match fs::read(&path) {
            Ok(bytes) => Self::decode(&bytes, path.display())?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => Self::in_memory(),
            Err(err) => return Err(err.into()),
        };
        db.path = Some(path);
        db.lock = lock;
        Ok(db)
    }

    /// Creates an empty database that lives only in memory and is never
    /// written to disk.
    pub fn in_memory() -> Self {
        FerrousDB {
            tables: HashMap::new(),
            indexes: HashMap::new(),
            views: HashMap::new(),
            path: None,
            lock: DatabaseLock::default(),
            transaction: None,
        }
    }

    /// Runs `change`, which changes nothing outside `scope`, and keeps what it
    /// did only if it succeeds and is saved. On any error the database stays
    /// exactly as it was, in memory and on disk, however much `change` did
    /// before it failed.
    ///
    /// In a transaction nothing is saved until it is committed.
    pub(super) fn apply<T>(
        &mut self,
        scope: Scope<'_>,
        change: impl FnOnce(&mut FerrousDB) -> Result<T, FerrousDBError>,
    ) -> Result<T, FerrousDBError> {
        let attempt = Attempt::new(self, scope);
        let result = change(attempt.db)?;
        if attempt.db.transaction.is_none() && attempt.changed() {
            attempt.db.save()?;
        }
        attempt.keep();
        Ok(result)
    }

    pub fn create_table(
        &mut self,
        name: &str,
        columns: Vec<ColumnSchema>,
    ) -> Result<(), FerrousDBError> {
        self.apply(Scope::Table(name), |db| {
            db.create_table_in_place(name, columns)
        })
    }

    fn create_table_in_place(
        &mut self,
        name: &str,
        columns: Vec<ColumnSchema>,
    ) -> Result<(), FerrousDBError> {
        self.check_free(name)?;
        if name.is_empty() || columns.iter().any(|column| column.name.is_empty()) {
            return Err(FerrousDBError::ParseError(
                "A table and its columns need a name".to_string(),
            ));
        }
        // Store one spelling per type, so `INT`, `integer` and `INTEGER`
        // columns all accept integers.
        let columns = columns.into_iter().map(ColumnSchema::stored);
        let columns = columns.collect::<Result<Vec<_>, _>>()?;

        let table = Table::new(name.to_string(), columns);
        constraints::check_schema(&self.tables, &table)?;
        self.tables.insert(name.to_string(), table);
        Ok(())
    }

    pub fn create_index(
        &mut self,
        table_name: &str,
        column_name: &str,
        index_type: IndexType,
    ) -> Result<(), FerrousDBError> {
        self.apply(Scope::Table(table_name), |db| {
            db.add_unnamed_index(table_name, column_name, index_type)
        })?;
        Ok(())
    }

    pub fn insert_into(
        &mut self,
        table_name: &str,
        values: HashMap<String, DataType>,
    ) -> Result<(), FerrousDBError> {
        self.insert_many(table_name, vec![values]).map(|_| ())
    }

    /// Inserts all the rows or, if one of them cannot be, none. Returns how
    /// many they are.
    ///
    /// A column that a row leaves out has its default in it or, without one,
    /// is NULL. A generated column is computed, and a row that has a value for
    /// one is refused. The rows are checked as a whole, so they can reference
    /// one another in any order.
    pub fn insert_many(
        &mut self,
        table_name: &str,
        rows: Vec<HashMap<String, DataType>>,
    ) -> Result<usize, FerrousDBError> {
        let table = self.table(table_name)?;
        let rows = rows
            .into_iter()
            .map(|row| {
                let values = row.into_iter();
                fitted_row(table, values.map(|(column, value)| (column, Some(value))))
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.insert_listed(table_name, rows)
    }

    /// Inserts rows of values in the order of the schema, which are of its
    /// types. What the generated columns have in them is computed here.
    fn insert_listed(
        &mut self,
        table_name: &str,
        mut rows: Vec<Vec<Option<DataType>>>,
    ) -> Result<usize, FerrousDBError> {
        let generated = Generated::of(self.table(table_name)?)?;
        if !generated.is_empty() {
            for row in &mut rows {
                generated.fill(row)?;
            }
        }
        self.apply(Scope::NewRows(table_name), |db| {
            db.insert_in_place(table_name, rows)
        })
    }

    fn insert_in_place(
        &mut self,
        table_name: &str,
        rows: Vec<Vec<Option<DataType>>>,
    ) -> Result<usize, FerrousDBError> {
        let table = self
            .tables
            .get_mut(table_name)
            .ok_or_else(|| FerrousDBError::TableNotFound(table_name.to_string()))?;
        let first = table.rows.len();
        for row in rows {
            table.add_row(row)?;
        }

        let Some(table) = self.tables.get(table_name) else {
            return Ok(0);
        };
        let positions: Vec<usize> = (first..table.rows.len()).collect();
        // The columns that any of the rows has a value in.
        let added = &table.rows[first..];
        let written = table.schema.iter().enumerate();
        let written = written.filter(|(at, _)| added.iter().any(|row| row.get(*at).is_some()));
        let written: HashSet<&str> = written.map(|(_, column)| column.name.as_str()).collect();
        constraints::check_rows(&self.tables, table_name, &positions, &written)?;

        for index in self.indexes.values_mut() {
            if index.table_name() != table_name {
                continue;
            }
            let Some(column) = table.position(index.column_name()) else {
                continue;
            };
            for (position, row) in table.rows.iter().enumerate().skip(first) {
                if let Some(value) = row.get(column) {
                    index.insert(value.clone(), position);
                }
            }
        }
        Ok(positions.len())
    }

    /// Inserts rows of values that are for `columns` or, without them, for all
    /// the columns of the table in their order.
    fn insert_values(
        &mut self,
        table_name: &str,
        columns: Option<Vec<String>>,
        rows: Vec<Vec<Inserted>>,
    ) -> Result<usize, FerrousDBError> {
        let table = self.table(table_name)?;
        let defaults = table.defaults();
        let columns: Vec<usize> = match columns {
            Some(columns) => {
                let columns = columns
                    .iter()
                    .map(|column| query::check_column(table, column));
                columns.collect::<Result<_, _>>()?
            }
            None => (0..table.schema.len()).collect(),
        };
        let mut data = Vec::with_capacity(rows.len());
        for row in rows {
            if row.len() != columns.len() {
                return Err(FerrousDBError::ParseError(format!(
                    "Table '{}' has {} columns but a row has {} values",
                    table_name,
                    columns.len(),
                    row.len()
                )));
            }
            let mut values = defaults.clone();
            for (&column, value) in columns.iter().zip(row) {
                // The word DEFAULT is what a generated column can be given.
                if let Inserted::Value(value) = value {
                    generated::refuse_value(&table.schema[column])?;
                    let value = value.map(|value| fitted_at(table, column, value));
                    values[column] = value.transpose()?;
                }
            }
            data.push(values);
        }
        self.insert_listed(table_name, data)
    }

    /// The table called `name`.
    pub(super) fn table(&self, name: &str) -> Result<&Table, FerrousDBError> {
        self.tables
            .get(name)
            .ok_or_else(|| match self.views.contains_key(name) {
                true => FerrousDBError::ParseError(format!("'{name}' is a view, not a table")),
                false => FerrousDBError::TableNotFound(name.to_string()),
            })
    }

    pub fn update(
        &mut self,
        table_name: &str,
        assignments: HashMap<String, DataType>,
        condition: Option<String>,
    ) -> Result<usize, FerrousDBError> {
        let assignments = assignments
            .into_iter()
            .map(|(column, value)| (column, Some(value)))
            .collect();
        self.update_values(table_name, assignments, condition)
    }

    /// Like [`FerrousDB::update`], but can also set columns to NULL, written
    /// as `None`. The generated columns that are made from those that are set
    /// are computed again, and none can be set.
    pub fn update_values(
        &mut self,
        table_name: &str,
        assignments: HashMap<String, Option<DataType>>,
        condition: Option<String>,
    ) -> Result<usize, FerrousDBError> {
        let assignments = assignments
            .into_iter()
            .map(|(column, value)| (column, Assignment::Value(value)))
            .collect();
        self.assign(table_name, assignments, condition)
    }

    /// Sets columns of the rows that satisfy `condition`. What is computed is
    /// of the rows as they are before any of them changes, but for the
    /// generated columns, which are of the rows as they are left.
    fn assign(
        &mut self,
        table_name: &str,
        assignments: HashMap<String, Assignment>,
        condition: Option<String>,
    ) -> Result<usize, FerrousDBError> {
        let table = self.table(table_name)?;
        let generated = Generated::of(table)?;
        let mut values = Vec::with_capacity(assignments.len());
        let mut expressions = Vec::new();
        // The generated columns that are set to DEFAULT.
        let mut asked = Vec::new();
        for (column, assignment) in assignments {
            match assignment {
                Assignment::Value(value) => values.push(fitted(table, &column, value)?),
                Assignment::Default => {
                    let column = query::check_column(table, &column)?;
                    match generated.has(column) {
                        true => asked.push(column),
                        false => {
                            values.push((column, table.schema[column].default_value().cloned()))
                        }
                    }
                }
                Assignment::Expr(text) => {
                    let column = query::check_column(table, &column)?;
                    generated::refuse_value(&table.schema[column])?;
                    let mut expression = Scalar::read(&text)?;
                    let kind = expression.bind(table)?;
                    check_fits(table, column, kind)?;
                    expressions.push((column, expression));
                }
            }
        }
        let updated = matching_rows(table, condition.as_deref())?;
        if updated.is_empty() {
            return Ok(0);
        }
        let written = values.iter().map(|(column, _)| *column);
        let written: Vec<usize> =
            (written.chain(expressions.iter().map(|(column, _)| *column))).collect();
        let computed = generated.following(&written, &asked);
        let new = match expressions.is_empty() && computed.is_empty() {
            true => NewValues::Same(values),
            false => {
                let mut each = Vec::with_capacity(updated.len());
                for &position in &updated {
                    let row = &table.rows[position];
                    let mut values = values.clone();
                    for (column, expression) in &expressions {
                        let value = expression.eval(row)?.map(Cow::into_owned);
                        let value = value.map(|value| fitted_at(table, *column, value));
                        values.push((*column, value.transpose()?));
                    }
                    let mut made = Vec::with_capacity(computed.len());
                    for one in &computed {
                        let changed = Changed { row, new: &values };
                        made.push((one.position(), one.value(changed)?));
                    }
                    values.append(&mut made);
                    each.push(values);
                }
                NewValues::Each(each)
            }
        };
        self.apply(Scope::Rows(table_name, &updated), |db| {
            db.update_in_place(table_name, &updated, &new)
        })?;
        Ok(updated.len())
    }

    /// Writes the values in `new` to the rows at the positions in `updated`.
    fn update_in_place(
        &mut self,
        table_name: &str,
        updated: &[usize],
        new: &NewValues,
    ) -> Result<(), FerrousDBError> {
        let keys = ReferencedKeys::before(&self.tables, table_name);
        let table = self
            .tables
            .get_mut(table_name)
            .ok_or_else(|| FerrousDBError::TableNotFound(table_name.to_string()))?;
        // Each with the place of its column among the new values.
        let mut indexes: Vec<(&mut Index, usize, usize)> = self
            .indexes
            .values_mut()
            .filter(|index| index.table_name() == table_name)
            .filter_map(|index| {
                let column = table.position(index.column_name())?;
                let mut written = new.of(0).iter();
                let place = written.position(|(at, _)| *at == column)?;
                Some((index, column, place))
            })
            .collect();
        let columns = table.schema.len();
        for (n, &position) in updated.iter().enumerate() {
            let row = &mut table.rows[position];
            let new = new.of(n);
            if updated.len() <= MAX_INDEX_MOVES {
                for (index, column, place) in &mut indexes {
                    match (row.get(*column), new[*place].1.clone()) {
                        (Some(old), Some(new)) => index.update(old, new, position),
                        (Some(old), None) => index.remove(old, position),
                        (None, Some(new)) => index.insert(new, position),
                        (None, None) => {}
                    }
                }
            }
            row.values.resize(columns, None);
            for (column, value) in new {
                row.values[*column].clone_from(value);
            }
        }
        if updated.len() > MAX_INDEX_MOVES {
            for (index, ..) in indexes {
                index.rebuild(table);
            }
        }
        let table = self.table(table_name)?;
        let rows = match new {
            NewValues::Same(_) => 1,
            NewValues::Each(rows) => rows.len(),
        };
        let written = (0..rows).flat_map(|n| new.of(n));
        let written = written.filter(|(_, value)| value.is_some());
        let written = written.map(|(column, _)| table.schema[*column].name.as_str());
        constraints::check_rows(&self.tables, table_name, updated, &written.collect())?;
        keys.check_after(&self.tables, table_name)
    }

    pub fn delete_from(
        &mut self,
        table_name: &str,
        condition: Option<String>,
    ) -> Result<usize, FerrousDBError> {
        let table = self.table(table_name)?;
        let deleted = matching_rows(table, condition.as_deref())?;
        if deleted.is_empty() {
            return Ok(0);
        }
        self.apply(Scope::Rows(table_name, &deleted), |db| {
            db.delete_in_place(table_name, &deleted)
        })?;
        Ok(deleted.len())
    }

    /// Deletes the rows at the positions in `deleted`, which are in ascending
    /// order.
    fn delete_in_place(
        &mut self,
        table_name: &str,
        deleted: &[usize],
    ) -> Result<(), FerrousDBError> {
        let keys = ReferencedKeys::before(&self.tables, table_name);
        let table = self
            .tables
            .get_mut(table_name)
            .ok_or_else(|| FerrousDBError::TableNotFound(table_name.to_string()))?;

        let mut position = 0;
        let mut next = deleted.iter().copied().peekable();
        table.rows.retain(|_| {
            let keep = next.next_if_eq(&position).is_none();
            position += 1;
            keep
        });

        // The rows after a deleted one move up, so the positions kept by the
        // table's indexes are built again.
        for index in self.indexes.values_mut() {
            if index.table_name() == table_name {
                index.rebuild(table);
            }
        }
        keys.check_after(&self.tables, table_name)
    }

    /// One page of the rows of `table_name`. Pages are numbered from 1.
    ///
    /// `order_by` is a column and whether to sort it in ascending order, as
    /// `ORDER BY` does. `group_by` keeps the first row with each value of a
    /// column. A column the table does not have is ignored, as there is no
    /// way to report it; [`FerrousDB::get_page_where`] does.
    pub fn get_page(
        &self,
        table_name: &str,
        page_number: usize,
        page_size: usize,
        group_by: Option<String>,
        order_by: Option<(String, bool)>,
    ) -> PageResult<'_> {
        let Some(table) = self.tables.get(table_name) else {
            return PageResult::TableNotFound;
        };
        let group_by = group_by.and_then(|column| table.position(&column));
        let order_by =
            order_by.and_then(|(column, ascending)| Some((table.position(&column)?, ascending)));
        page_of(
            table.rows.iter(),
            page_number,
            page_size,
            group_by,
            order_by,
        )
    }

    /// Like [`FerrousDB::get_page`], but only over the rows that satisfy
    /// `condition`, the text of a `WHERE` clause such as
    /// `age >= 18 AND name != 'Bob'`. A column the table does not have is an
    /// error.
    pub fn get_page_where(
        &self,
        table_name: &str,
        condition: Option<&str>,
        page_number: usize,
        page_size: usize,
        group_by: Option<String>,
        order_by: Option<(String, bool)>,
    ) -> Result<PageResult<'_>, FerrousDBError> {
        let Some(table) = self.tables.get(table_name) else {
            return Ok(PageResult::TableNotFound);
        };
        let filter = condition
            .map(|condition| Condition::parse(table, condition))
            .transpose()?;
        let group_by = group_by
            .map(|column| query::check_column(table, &column))
            .transpose()?;
        let order_by = order_by
            .map(|(column, ascending)| Ok((query::check_column(table, &column)?, ascending)))
            .transpose()
            .map_err(|err: FerrousDBError| err)?;
        let mut failed = Ok(());
        let rows = query::matching(&table.rows, filter.as_ref(), &mut failed);
        let page = page_of(rows, page_number, page_size, group_by, order_by);
        failed.map(|()| page)
    }

    pub fn total_pages(&self, table_name: &str, page_size: usize) -> Option<usize> {
        self.tables
            .iter()
            .find(|t| t.1.name == table_name)
            .map(|table| table.1.total_pages(page_size))
    }

    /// Runs a `SELECT` without changing anything, not even the statement log.
    /// Any other statement is an error.
    pub fn query(&self, sql: &str) -> Result<ResultSet, FerrousDBError> {
        self.query_with(sql, params![])
    }

    /// Like [`FerrousDB::query`], with a value for each parameter in `sql`:
    /// see [`FerrousDB::execute_with`].
    pub fn query_with<P: Into<Param>>(
        &self,
        sql: &str,
        params: impl IntoIterator<Item = P>,
    ) -> Result<ResultSet, FerrousDBError> {
        match parse_sql_with(sql, &params::values_of(params)?)? {
            SQLCommand::SelectFrom(select) => self.select(&select),
            _ => Err(FerrousDBError::ParseError(
                "Only SELECT can be run as a query".to_string(),
            )),
        }
    }

    /// Runs one statement and returns its outcome as text: the rows of a
    /// `SELECT` as a table, or a message for the others.
    ///
    /// [`FerrousDB::execute`] returns the values themselves.
    pub fn execute_sql(&mut self, sql: &str) -> Result<String, FerrousDBError> {
        self.execute(sql).map(|output| output.to_string())
    }

    /// Runs one statement.
    pub fn execute(&mut self, sql: &str) -> Result<Output, FerrousDBError> {
        self.execute_with(sql, params![])
    }

    /// Runs one statement with a value for each parameter in it.
    ///
    /// A parameter is `?`, where the values are taken in order, or `?1`, `?2`
    /// and so on, which can be used more than once. One can be wherever a value
    /// can in a `SELECT`, `INSERT`, `UPDATE` or `DELETE`. The values are never
    /// read as SQL, so there is nothing to quote or escape in them.
    /// [`params!`](crate::params) makes a list of values of different types.
    ///
    /// ```
    /// # use ferrous_db::{params, FerrousDB};
    /// # let mut db = FerrousDB::in_memory();
    /// # db.execute("CREATE TABLE people (id INT, name TEXT)")?;
    /// db.execute_with("INSERT INTO people VALUES (?, ?)", params![1, "O'Brien"])?;
    /// # Ok::<(), ferrous_db::FerrousDBError>(())
    /// ```
    pub fn execute_with<P: Into<Param>>(
        &mut self,
        sql: &str,
        params: impl IntoIterator<Item = P>,
    ) -> Result<Output, FerrousDBError> {
        let command = parse_sql_with(sql, &params::values_of(params)?)?;
        self.run(command)
    }

    fn run(&mut self, command: SQLCommand) -> Result<Output, FerrousDBError> {
        self.log_command(&command)?;
        match command {
            SQLCommand::CreateTable {
                name,
                columns,
                if_not_exists,
            } => {
                if if_not_exists && self.tables.contains_key(&name) {
                    return Ok(Output::Done(format!("Table '{}' already exists", name)));
                }
                self.create_table(&name, columns)?;
                Ok(Output::Done(format!(
                    "Table '{}' created successfully",
                    name
                )))
            }
            SQLCommand::InsertInto {
                table,
                columns,
                rows,
            } => {
                let count = self.insert_values(&table, columns, rows)?;
                Ok(Output::Affected {
                    rows: count,
                    message: match count {
                        1 => format!("Data inserted into table '{}' successfully", table),
                        _ => format!("{} row(s) inserted into table '{}'", count, table),
                    },
                })
            }
            SQLCommand::SelectFrom(select) => self.select(&select).map(Output::Rows),
            SQLCommand::DeleteFrom { table, condition } => {
                match self.delete_from(&table, condition) {
                    Ok(count) => Ok(Output::Affected {
                        rows: count,
                        message: format!("{} row(s) deleted from table '{}'", count, table),
                    }),
                    Err(e) => Err(e),
                }
            }
            SQLCommand::Update {
                table,
                assignments,
                condition,
            } => match self.assign(&table, assignments, condition) {
                Ok(count) => Ok(Output::Affected {
                    rows: count,
                    message: format!("{} row(s) updated in table '{}'", count, table),
                }),
                Err(e) => Err(e),
            },
            SQLCommand::DropTable { name, if_exists } => {
                let is_there = self.tables.contains_key(&name) || self.views.contains_key(&name);
                if if_exists && !is_there {
                    return Ok(Output::Done(format!("Table '{}' does not exist", name)));
                }
                self.drop_table(&name)?;
                Ok(Output::Done(format!("Table '{}' dropped", name)))
            }
            SQLCommand::AlterTable { table, changes } => {
                self.alter_table(&table, &changes)?;
                Ok(Output::Done(format!("Table '{}' altered", table)))
            }
            SQLCommand::CreateIndex {
                name,
                table,
                column,
                index_type,
                if_not_exists,
            } => {
                let name = match name {
                    Some(name) if if_not_exists && self.indexes.contains_key(&name) => {
                        return Ok(Output::Done(format!("Index '{}' already exists", name)));
                    }
                    Some(name) => {
                        self.create_named_index(&name, &table, &column, index_type)?;
                        name
                    }
                    None => self.apply(Scope::Table(&table), |db| {
                        db.add_unnamed_index(&table, &column, index_type)
                    })?,
                };
                let message = format!("Index '{}' created on {}.{}", name, table, column);
                Ok(Output::Done(message))
            }
            SQLCommand::DropIndex { name, if_exists } => {
                if if_exists && !self.indexes.contains_key(&name) {
                    return Ok(Output::Done(format!("Index '{}' does not exist", name)));
                }
                self.drop_index(&name)?;
                Ok(Output::Done(format!("Index '{}' dropped", name)))
            }
            SQLCommand::CreateView {
                name,
                columns,
                query,
                if_not_exists,
            } => {
                if if_not_exists && self.views.contains_key(&name) {
                    return Ok(Output::Done(format!("View '{}' already exists", name)));
                }
                self.add_view(&name, columns, &query)?;
                Ok(Output::Done(format!("View '{}' created", name)))
            }
            SQLCommand::DropView { name, if_exists } => {
                let is_there = self.views.contains_key(&name) || self.tables.contains_key(&name);
                if if_exists && !is_there {
                    return Ok(Output::Done(format!("View '{}' does not exist", name)));
                }
                self.drop_view(&name)?;
                Ok(Output::Done(format!("View '{}' dropped", name)))
            }
            SQLCommand::Begin => {
                self.begin()?;
                Ok(Output::Done("Transaction started".to_string()))
            }
            SQLCommand::Commit => {
                self.commit()?;
                Ok(Output::Done("Transaction committed".to_string()))
            }
            SQLCommand::Rollback => {
                self.rollback()?;
                Ok(Output::Done("Transaction rolled back".to_string()))
            }
        }
    }

    /// Appends `command` to the statement log kept beside the database file.
    /// A database that lives only in memory has no log.
    ///
    /// A change is refused if it cannot be logged, but nothing is ever read
    /// back from the log, so a `SELECT` goes on without it. So do `COMMIT` and
    /// `ROLLBACK`: refusing the first could lose a whole transaction, and the
    /// second is the way out of one that cannot be committed.
    fn log_command(&self, command: &SQLCommand) -> Result<(), FerrousDBError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let logged = WriteAheadLog::new(&log_path(path), path).and_then(|mut wal| wal.log(command));
        match command {
            SQLCommand::SelectFrom { .. } | SQLCommand::Commit | SQLCommand::Rollback => Ok(()),
            _ => Ok(logged?),
        }
    }

    /// Writes the database to its file. Does nothing for a database that
    /// lives only in memory.
    ///
    /// The new contents go to a temporary file that is flushed to disk and
    /// then renamed over the database file, so a crash leaves either the old
    /// file or the new one, never a partial one.
    ///
    /// An error means that the file was not touched.
    pub(super) fn save(&self) -> Result<(), FerrousDBError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        self.lock.check()?;
        Ok(replace_file(path, &self.to_bytes()?, path)?)
    }

    /// The contents of a file with the database. Equal databases give equal
    /// bytes.
    pub fn to_bytes(&self) -> Result<Vec<u8>, FerrousDBError> {
        file::encode(self)
    }

    /// Reads what [`FerrousDB::to_bytes`] gives, or the contents of a database
    /// file, as a database that lives only in memory.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, FerrousDBError> {
        Self::decode(bytes, "the database")
    }

    /// Reads the contents of the file at `path`.
    fn decode(bytes: &[u8], path: impl ToString) -> Result<Self, FerrousDBError> {
        file::decode(bytes).map_err(|err| match err {
            Unreadable::Newer(version) => FerrousDBError::NewerDatabase {
                path: path.to_string(),
                version,
            },
            err => FerrousDBError::CorruptDatabase {
                path: path.to_string(),
                reason: err.to_string(),
            },
        })
    }

    /// The file of the database, if it has one.
    pub(super) fn path(&self) -> Option<&PathBuf> {
        self.path.as_ref()
    }
}

/// Puts `bytes` in the file at `path`, with the permissions of `original`. An
/// error means that the file was not touched.
pub(super) fn replace_file(path: &Path, bytes: &[u8], original: &Path) -> io::Result<()> {
    // Opened first, because after the rename it is too late to fail.
    let parent = ParentDir::of(path)?;
    let tmp = temp_path(path);
    let written =
        write_and_sync(&tmp, bytes, original).and_then(|()| move_into_place(&tmp, path, &parent));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Path of the statement log of the database at `path`. It is named after the
/// database, so that those in one directory do not share a log. The default
/// database keeps [`LOG_FILE_NAME`].
fn log_path(path: &Path) -> PathBuf {
    match path.file_name() {
        Some(name) if *name != *DEFAULT_PATH => {
            let mut log_name = OsString::from("ferrousdb-");
            log_name.push(name);
            log_name.push(".log");
            path.with_file_name(log_name)
        }
        _ => path.with_file_name(LOG_FILE_NAME),
    }
}

/// Path of the temporary file used while saving `path`. It sits in the same
/// directory so the final rename stays on one filesystem.
pub(super) fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".tmp");
    PathBuf::from(name)
}

/// Writes `bytes` to `path`, with the permissions of `original`, which it is
/// about to replace.
fn write_and_sync(path: &Path, bytes: &[u8], original: &Path) -> io::Result<()> {
    let mut file = File::create(path)?;
    keep_permissions(original, &file)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Renames `tmp` over `path`, which is in `parent`. An error means that the
/// rename was not done.
///
/// Once it is, the new contents are what everybody reads. Failing then, for
/// the directory not being flushed, would leave the statement undone in memory
/// and done in the file. It is done in both instead, and what is lost is that
/// a power failure before the system flushes the directory by itself can bring
/// the old file back.
fn move_into_place(tmp: &Path, path: &Path, parent: &ParentDir) -> io::Result<()> {
    fs::rename(tmp, path)?;
    let _ = parent.sync();
    Ok(())
}

/// The directory of a file, open to be flushed after the file is replaced.
struct ParentDir {
    #[cfg(unix)]
    dir: File,
}

#[cfg(unix)]
impl ParentDir {
    fn of(path: &Path) -> io::Result<Self> {
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let dir = File::open(parent).map_err(|err| {
            let context = format!("cannot open the directory '{}'", parent.display());
            io::Error::new(err.kind(), format!("{context}: {err}"))
        })?;
        Ok(ParentDir { dir })
    }

    /// Flushes the directory entry created by a rename, so the new file
    /// survives a power loss.
    fn sync(&self) -> io::Result<()> {
        self.dir.sync_all()
    }
}

#[cfg(not(unix))]
impl ParentDir {
    fn of(_path: &Path) -> io::Result<Self> {
        Ok(ParentDir {})
    }

    fn sync(&self) -> io::Result<()> {
        Ok(())
    }
}

/// One page of `rows`, grouped and ordered as asked.
fn page_of<'a>(
    rows: impl Iterator<Item = &'a Row>,
    page_number: usize,
    page_size: usize,
    group_by: Option<usize>,
    order_by: Option<(usize, bool)>,
) -> PageResult<'a> {
    // Pages are numbered from 1; page 0 is read as the first page.
    let start = page_number.saturating_sub(1).saturating_mul(page_size);

    let page: Vec<&Row> = if group_by.is_none() && order_by.is_none() {
        rows.skip(start).take(page_size).collect()
    } else {
        let mut rows = match group_by {
            Some(column) => query::first_of_each_group(rows, column),
            None => rows.collect(),
        };
        if let Some((column, ascending)) = order_by {
            query::sort_rows(&mut rows, column, ascending);
        }
        rows.into_iter().skip(start).take(page_size).collect()
    };

    // The first page of an empty table is empty, not out of range.
    if page.is_empty() && page_number > 1 && page_size > 0 {
        PageResult::PageOutOfRange
    } else {
        PageResult::Page(page)
    }
}

/// The positions of the rows of `table` that satisfy `condition`, or of all of
/// them without one, in ascending order.
fn matching_rows(table: &Table, condition: Option<&str>) -> Result<Vec<usize>, FerrousDBError> {
    let Some(condition) = condition else {
        return Ok((0..table.rows.len()).collect());
    };
    let filter = Condition::parse(table, condition)?;
    let mut matching = Vec::new();
    for (position, row) in table.rows.iter().enumerate() {
        if filter.matches(row)? {
            matching.push(position);
        }
    }
    Ok(matching)
}

/// A value as the column of `table` at a position keeps it, if it is one that
/// the column can keep.
fn fitted_at(table: &Table, column: usize, value: DataType) -> Result<DataType, FerrousDBError> {
    let schema = &table.schema[column];
    canonical_type(&schema.data_type)
        .and_then(|data_type| kept_as(data_type, value))
        .ok_or_else(|| FerrousDBError::TypeMismatch(schema.name.clone()))
}

/// Fails if no value of type `kind` can be kept by the column of `table` at a
/// position.
fn check_fits(table: &Table, column: usize, kind: Kind) -> Result<(), FerrousDBError> {
    let schema = &table.schema[column];
    let fits = match (canonical_type(&schema.data_type), kind) {
        (Some("REAL"), Some("INTEGER")) | (_, None) => true,
        (declared, kind) => declared == kind,
    };
    match fits {
        true => Ok(()),
        false => Err(FerrousDBError::TypeMismatch(schema.name.clone())),
    }
}

/// A value for a column of `table` and the position of the column. A
/// generated column takes none, not even NULL.
pub(super) fn fitted(
    table: &Table,
    column: &str,
    value: Option<DataType>,
) -> Result<(usize, Option<DataType>), FerrousDBError> {
    let column = query::check_column(table, column)?;
    generated::refuse_value(&table.schema[column])?;
    let value = value.map(|value| fitted_at(table, column, value));
    Ok((column, value.transpose()?))
}

/// The values of a new row, in the order of the schema, of which some are given
/// by the name of their column.
pub(super) fn fitted_row(
    table: &Table,
    values: impl IntoIterator<Item = (String, Option<DataType>)>,
) -> Result<Vec<Option<DataType>>, FerrousDBError> {
    let mut row = table.defaults();
    for (column, value) in values {
        let (column, value) = fitted(table, &column, value)?;
        row[column] = value;
    }
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A directory of its own for one test, removed when dropped, so tests
    /// never share a database file.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "ferrous_db-test-{}-{}",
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

    fn users_schema() -> Vec<ColumnSchema> {
        vec![
            ColumnSchema::new("name".to_string(), "TEXT".to_string()),
            ColumnSchema::new("age".to_string(), "INTEGER".to_string()),
        ]
    }

    fn user(name: &str, age: i64) -> HashMap<String, DataType> {
        HashMap::from([
            ("name".to_string(), DataType::Text(name.to_string())),
            ("age".to_string(), DataType::Integer(age)),
        ])
    }

    /// A database with a `users (name TEXT, age INTEGER)` table holding
    /// `users`, written to `path` if one is given.
    fn users_db(path: Option<&Path>, users: &[(&str, i64)]) -> FerrousDB {
        let mut db = match path {
            Some(path) => FerrousDB::open(path).unwrap(),
            None => FerrousDB::in_memory(),
        };
        db.create_table("users", users_schema()).unwrap();
        for (name, age) in users {
            db.insert_into("users", user(name, *age)).unwrap();
        }
        db
    }

    /// The `(name, age)` of every user, in row order.
    fn users(db: &FerrousDB) -> Vec<(String, String)> {
        db.tables["users"]
            .rows
            .iter()
            .map(|row| {
                let text = |column| row.get(column).unwrap().get_value();
                (text(0), text(1))
            })
            .collect()
    }

    fn pairs(users: &[(&str, &str)]) -> Vec<(String, String)> {
        users
            .iter()
            .map(|(name, age)| (name.to_string(), age.to_string()))
            .collect()
    }

    #[test]
    fn test_create_table() {
        let mut db = FerrousDB::in_memory();
        let result = db.create_table("users", users_schema());
        assert!(result.is_ok());
        assert_eq!(db.tables.len(), 1);
        assert_eq!(db.tables.get("users").unwrap().schema, users_schema());
    }

    #[test]
    fn test_insert_into() {
        let mut db = FerrousDB::in_memory();
        db.create_table("users", users_schema()).unwrap();

        let insert_result = db.insert_into("users", user("Alice", 30));
        assert!(insert_result.is_ok());

        assert_eq!(db.tables.get("users").unwrap().rows.len(), 1);
        let row = &db.tables.get("users").unwrap().rows[0];
        assert_eq!(row.get(0).unwrap().get_value(), "Alice");
        assert_eq!(row.get(1).unwrap().get_value(), "30");
    }

    #[test]
    fn test_select_from_with_limit_and_offset() {
        let mut db = FerrousDB::in_memory();
        db.create_table("users", users_schema()).unwrap();

        // Insert 5 users
        for i in 1..=5 {
            db.insert_into("users", user(&format!("User{}", i), 20 + i))
                .unwrap();
        }

        // Test with limit 2 and offset 1
        let table = db.get_page("users", 2, 2, None, None);
        match table {
            PageResult::Page(rows) => {
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0].get(0).unwrap().get_value(), "User3");
                assert_eq!(rows[1].get(0).unwrap().get_value(), "User4");
            }
            _ => panic!("Expected PageResult::Page"),
        };

        // Test with limit 3 and offset 3
        let table = db.get_page("users", 3, 2, None, None);
        match table {
            PageResult::Page(rows) => {
                assert_eq!(rows.len(), 1); // Only 1 row left
                assert_eq!(rows[0].get(0).unwrap().get_value(), "User5");
            }
            _ => panic!("Expected PageResult::Page"),
        };
    }

    #[test]
    fn test_update() {
        let mut db = users_db(None, &[("Alice", 30)]);

        let assignments = HashMap::from([("age".to_string(), DataType::Integer(31))]);
        let update_result = db.update("users", assignments, Some("name = 'Alice'".to_string()));
        assert_eq!(update_result.unwrap(), 1); // Should update exactly 1 row

        assert_eq!(users(&db), pairs(&[("Alice", "31")]));
    }

    #[test]
    fn test_delete_from() {
        let mut db = users_db(None, &[("Alice", 30)]);

        let delete_result = db.delete_from("users", Some("name = 'Alice'".to_string()));
        assert_eq!(delete_result.unwrap(), 1);

        assert_eq!(db.tables.get("users").unwrap().rows.len(), 0);
    }

    #[test]
    fn get_page_handles_empty_tables_page_zero_and_size_zero() {
        let empty = users_db(None, &[]);
        assert!(
            matches!(empty.get_page("users", 1, 10, None, None), PageResult::Page(rows) if rows.is_empty())
        );
        assert!(matches!(
            empty.get_page("users", 2, 10, None, None),
            PageResult::PageOutOfRange
        ));

        let db = users_db(None, &[("Alice", 30), ("Bob", 25)]);
        assert!(
            matches!(db.get_page("users", 0, 10, None, None), PageResult::Page(rows) if rows.len() == 2)
        );
        assert!(
            matches!(db.get_page("users", 1, 0, None, None), PageResult::Page(rows) if rows.is_empty())
        );
        assert_eq!(db.total_pages("users", 0), Some(0));
        assert_eq!(db.total_pages("users", 1), Some(2));
    }

    #[test]
    fn column_types_accept_the_usual_spellings() {
        let mut db = FerrousDB::in_memory();
        db.create_table(
            "t",
            vec![
                ColumnSchema::new("a".to_string(), "int".to_string()),
                ColumnSchema::new("b".to_string(), "VARCHAR(50)".to_string()),
                ColumnSchema::new("c".to_string(), "Bool".to_string()),
                ColumnSchema::new("d".to_string(), "Double Precision".to_string()),
                ColumnSchema::new("e".to_string(), "float(24)".to_string()),
                ColumnSchema::new("f".to_string(), "blob".to_string()),
            ],
        )
        .unwrap();
        let types: Vec<&str> = db.tables["t"]
            .schema
            .iter()
            .map(|column| column.data_type.as_str())
            .collect();
        assert_eq!(
            types,
            ["INTEGER", "TEXT", "BOOLEAN", "REAL", "REAL", "BLOB"]
        );

        let row = HashMap::from([
            ("a".to_string(), DataType::Integer(1)),
            ("b".to_string(), DataType::Text("x".to_string())),
            ("c".to_string(), DataType::Boolean(true)),
        ]);
        db.insert_into("t", row).unwrap();

        let unsupported = vec![ColumnSchema::new("a".to_string(), "DATE".to_string())];
        assert!(matches!(
            db.create_table("u", unsupported),
            Err(FerrousDBError::UnsupportedType(name)) if name == "DATE"
        ));
        assert!(!db.tables.contains_key("u"));
    }

    #[test]
    fn a_statement_that_fails_changes_nothing() {
        let mut db = users_db(None, &[("Alice", 30), ("Bob", 25)]);
        db.create_index("users", "age", IndexType::Hash).unwrap();
        let before = db.clone();

        let wrong_type = HashMap::from([("age".to_string(), DataType::Text("x".to_string()))]);
        assert!(matches!(
            db.insert_into("users", wrong_type.clone()),
            Err(FerrousDBError::TypeMismatch(column)) if column == "age"
        ));
        assert!(matches!(
            db.update("users", wrong_type, None),
            Err(FerrousDBError::TypeMismatch(column)) if column == "age"
        ));
        let unknown = HashMap::from([("height".to_string(), DataType::Integer(1))]);
        assert!(matches!(
            db.update("users", unknown, None),
            Err(FerrousDBError::ColumnNotFound(column)) if column == "height"
        ));
        assert!(matches!(
            db.create_table("users", users_schema()),
            Err(FerrousDBError::TableExists(_))
        ));
        assert!(matches!(
            db.delete_from("missing", None),
            Err(FerrousDBError::TableNotFound(_))
        ));

        assert!(db == before);
    }

    #[test]
    fn conditions_name_an_existing_column_and_ignore_the_quotes_of_text() {
        let mut db = users_db(None, &[("O'Brien", 30), ("a=b", 25), ("Carol", 41)]);
        let age = |n| HashMap::from([("age".to_string(), DataType::Integer(n))]);

        assert!(matches!(
            db.update("users", age(1), Some("nome = 'Carol'".to_string())),
            Err(FerrousDBError::ColumnNotFound(column)) if column == "nome"
        ));
        assert!(matches!(
            db.delete_from("users", Some("nome = 'Carol'".to_string())),
            Err(FerrousDBError::ColumnNotFound(_))
        ));

        let updated = db.update("users", age(31), Some("name = 'O''Brien'".to_string()));
        assert_eq!(updated.unwrap(), 1);
        let deleted = db.delete_from("users", Some("name = 'a=b'".to_string()));
        assert_eq!(deleted.unwrap(), 1);
        let deleted = db.delete_from("users", Some("age = 41".to_string()));
        assert_eq!(deleted.unwrap(), 1);

        assert_eq!(users(&db), pairs(&[("O'Brien", "31")]));
    }

    #[test]
    fn deleting_rows_keeps_the_indexes_on_the_right_rows() {
        let mut db = users_db(None, &[("Alice", 30), ("Bob", 25), ("Carol", 41)]);
        db.create_index("users", "name", IndexType::Hash).unwrap();

        db.delete_from("users", Some("name = 'Alice'".to_string()))
            .unwrap();

        let index = &db.indexes["users_name"];
        assert_eq!(index.find(&DataType::Text("Alice".to_string())), None);
        assert_eq!(
            index.find(&DataType::Text("Bob".to_string())),
            Some(&vec![0])
        );
        assert_eq!(
            index.find(&DataType::Text("Carol".to_string())),
            Some(&vec![1])
        );
    }

    #[test]
    fn execute_sql_runs_a_whole_session() {
        let mut db = FerrousDB::in_memory();
        let statements = [
            "CREATE TABLE users (name VARCHAR(40), age INT)",
            "INSERT INTO users (name, age) VALUES ('Alice', 30)",
            "INSERT INTO users (name, age) VALUES ('Bob', -5)",
            "INSERT INTO users (age, name) VALUES (41, 'Carol')",
            "UPDATE users SET age = 31 WHERE name = 'Alice'",
            "DELETE FROM users WHERE age = -5",
            "SELECT * FROM users ORDER BY name LIMIT 10",
        ];
        for statement in statements {
            db.execute_sql(statement)
                .unwrap_or_else(|err| panic!("{}: {}", statement, err));
        }

        assert_eq!(users(&db), pairs(&[("Alice", "31"), ("Carol", "41")]));
    }

    #[test]
    fn where_picks_the_rows_of_select_update_and_delete() {
        let mut db = users_db(
            None,
            &[("Alice", 30), ("Bob", 25), ("Carol", 41), ("Dave", 17)],
        );
        let names = |db: &FerrousDB, condition: &str| -> Vec<String> {
            let order = Some(("name".to_string(), true));
            match db.get_page_where("users", Some(condition), 1, 10, None, order) {
                Ok(PageResult::Page(rows)) => rows
                    .iter()
                    .map(|row| row.get(0).unwrap().get_value())
                    .collect(),
                _ => panic!("expected a page for {}", condition),
            }
        };

        assert_eq!(names(&db, "age >= 30"), ["Alice", "Carol"]);
        assert_eq!(names(&db, "age < 30 AND name != 'Bob'"), ["Dave"]);
        assert_eq!(
            names(&db, "name = 'Alice' OR (age > 20 AND age < 30)"),
            ["Alice", "Bob"]
        );
        assert_eq!(names(&db, "age > 100"), Vec::<String>::new());

        let updated = db.execute_sql("UPDATE users SET age = 18 WHERE age < 18 OR name = 'Bob'");
        assert_eq!(updated.unwrap(), "2 row(s) updated in table 'users'");
        let deleted = db.execute_sql("DELETE FROM users WHERE NOT (age = 18)");
        assert_eq!(deleted.unwrap(), "2 row(s) deleted from table 'users'");
        assert_eq!(users(&db), pairs(&[("Bob", "18"), ("Dave", "18")]));

        assert!(db
            .execute_sql("SELECT * FROM users WHERE age = 18 AND name > 'C'")
            .is_ok());
        assert!(matches!(
            db.get_page_where("users", Some("height > 1"), 1, 10, None, None),
            Err(FerrousDBError::ColumnNotFound(_))
        ));
        assert!(matches!(
            db.get_page_where("missing", Some("age > 1"), 1, 10, None, None),
            Ok(PageResult::TableNotFound)
        ));
    }

    #[test]
    fn execute_sql_reports_errors_instead_of_panicking() {
        let mut db = users_db(None, &[("Alice", 30), ("Bob", 25)]);
        let before = db.clone();
        let rejected = [
            "",
            "SELEC * FROM users",
            "CREATE TABLE users (name TEXT)",
            "CREATE TABLE other (a DATE)",
            "INSERT INTO users (name, age) VALUES (30, 'Alice')",
            "INSERT INTO users (name, height) VALUES ('Carol', 170)",
            "INSERT INTO missing (a) VALUES (1)",
            "INSERT INTO users (name, age) VALUES ('Carol', 41), ('Dave', 'x')",
            "INSERT INTO users VALUES ('Carol')",
            "INSERT INTO users (name, age) VALUES (Carol, 41)",
            "UPDATE users SET age = 99 WHERE name LIKE 5",
            "UPDATE users SET age = 99 WHERE 1 / 0 = age",
            "UPDATE users SET age = 99 WHERE age = 'thirty'",
            "UPDATE users SET age = name",
            "UPDATE users SET age = age / 0",
            "UPDATE users SET age = 1.5",
            "DELETE FROM users WHERE age = 30 OR height = 1",
            "DELETE FROM users WHERE name = Alice",
            "DELETE FROM missing",
            "SELECT * FROM missing",
            "SELECT * FROM users WHERE height = 30",
            "SELECT * FROM users WHERE age IN (SELECT 25)",
        ];
        for statement in rejected {
            assert!(db.execute_sql(statement).is_err(), "{}", statement);
        }
        assert!(db == before);

        assert!(db.execute_sql("SELECT * FROM users LIMIT 0").is_ok());
        assert!(db
            .execute_sql("SELECT * FROM users LIMIT 0 OFFSET 3")
            .is_ok());
        assert!(db.execute_sql("DELETE FROM users").is_ok());
        assert!(db.execute_sql("SELECT * FROM users").is_ok());
    }

    #[test]
    fn reopening_keeps_the_data_and_leaves_no_temporary_file() {
        let dir = TempDir::new();
        drop(users_db(Some(&dir.db_file()), &[("Alice", 30)]));
        {
            // A new session that writes before it ever reads.
            let mut db = FerrousDB::open(dir.db_file()).unwrap();
            db.execute_sql("CREATE TABLE logs (msg TEXT)").unwrap();
            db.execute_sql("INSERT INTO users (name, age) VALUES ('Bob', 25)")
                .unwrap();
        }

        let db = FerrousDB::open(dir.db_file()).unwrap();
        assert!(db.tables.contains_key("logs"));
        assert_eq!(users(&db), pairs(&[("Alice", "30"), ("Bob", "25")]));
        assert!(!temp_path(&dir.db_file()).exists());
        // The statement log sits beside the database, not in the current directory.
        assert!(dir.0.join(LOG_FILE_NAME).exists());
    }

    #[test]
    fn opening_a_directory_is_an_error_and_leaves_nothing_beside_it() {
        let dir = TempDir::new();
        fs::create_dir(dir.db_file()).unwrap();

        assert!(matches!(
            FerrousDB::open(dir.db_file()),
            Err(FerrousDBError::IoError(_))
        ));
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn open_reports_a_damaged_file_instead_of_panicking() {
        let dir = TempDir::new();
        drop(users_db(Some(&dir.db_file()), &[("Alice", 30)]));
        let bytes = fs::read(dir.db_file()).unwrap();

        fs::write(dir.db_file(), &bytes[..bytes.len() / 2]).unwrap();
        assert!(matches!(
            FerrousDB::open(dir.db_file()),
            Err(FerrousDBError::CorruptDatabase { .. })
        ));

        fs::write(dir.db_file(), [0xff; 64]).unwrap();
        assert!(matches!(
            FerrousDB::open(dir.db_file()),
            Err(FerrousDBError::CorruptDatabase { .. })
        ));

        // The start of both reads as a whole database.
        let mut longer = bytes.clone();
        longer.push(0);
        for contents in [vec![0; 4096], longer] {
            fs::write(dir.db_file(), &contents).unwrap();
            assert!(matches!(
                FerrousDB::open(dir.db_file()),
                Err(FerrousDBError::CorruptDatabase { .. })
            ));
            assert_eq!(fs::read(dir.db_file()).unwrap(), contents);
        }
    }

    /// `/dev/null` can be opened but not flushed.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_in_place_is_not_an_error_when_its_directory_cannot_be_flushed() {
        let dir = TempDir::new();
        let path = dir.db_file();
        fs::write(&path, "old").unwrap();
        fs::write(temp_path(&path), "new").unwrap();
        let parent = ParentDir {
            dir: File::open("/dev/null").unwrap(),
        };
        assert!(parent.sync().is_err());

        move_into_place(&temp_path(&path), &path, &parent).unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert!(!temp_path(&path).exists());
    }

    #[test]
    fn a_failed_save_changes_neither_memory_nor_the_file() {
        let dir = TempDir::new();
        let mut db = users_db(Some(&dir.db_file()), &[("Alice", 30)]);
        let before = db.clone();
        // A directory sitting where the temporary file goes makes every
        // following save fail.
        fs::create_dir(temp_path(&dir.db_file())).unwrap();

        assert!(matches!(
            db.insert_into("users", user("Bob", 25)),
            Err(FerrousDBError::IoError(_))
        ));
        assert!(matches!(
            db.delete_from("users", None),
            Err(FerrousDBError::IoError(_))
        ));
        assert!(matches!(
            db.create_table("logs", users_schema()),
            Err(FerrousDBError::IoError(_))
        ));

        assert!(db == before);
        drop((db, before));
        let on_disk = FerrousDB::open(dir.db_file()).unwrap();
        assert_eq!(users(&on_disk), pairs(&[("Alice", "30")]));
        assert!(!on_disk.tables.contains_key("logs"));
    }
}
