//! Changing many rows at once, each in its own way.
//!
//! One `UPDATE` per row reads the whole table once for each of them: to find
//! the row and to check the constraints. Here the rows are known by their
//! ids and the constraints are checked once, on the rows as all the
//! changes together leave them. Two rows can therefore swap their keys, and a
//! row can refer to another that is added with it, in any table.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt,
};

use super::{
    constraints::{check_rows, ReferencedKeys},
    db::{fitted, fitted_row, FerrousDB},
    error_handling::FerrousDBError,
    generated::{Changed, Generated},
    row::DataType,
    table::Table,
    undo::Scope,
};

/// Changes to the rows of one table.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RowEdits {
    pub updates: Vec<RowUpdate>,
    /// Ids of the rows to delete.
    pub deletes: Vec<i64>,
    /// Rows to add at the end: the value of each column, where `None` is NULL.
    /// A column that is left out has its default. A generated column has to
    /// be left out, and is computed.
    pub inserts: Vec<HashMap<String, Option<DataType>>>,
}

/// New values of some columns of a row.
#[derive(Debug, Clone, PartialEq)]
pub struct RowUpdate {
    /// Id of the row.
    pub row: i64,
    /// The new value of each column, where `None` is NULL. None of them is a
    /// generated column: those that are made from these are computed again.
    pub values: HashMap<String, Option<DataType>>,
}

impl RowEdits {
    pub fn is_empty(&self) -> bool {
        self.updates.is_empty() && self.deletes.is_empty() && self.inserts.is_empty()
    }
}

/// One of the rows that were to be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditedRow {
    /// Index in [`RowEdits::updates`].
    Update(usize),
    /// Index in [`RowEdits::inserts`].
    Insert(usize),
}

/// Why none of the changes were made.
#[derive(Debug)]
pub struct EditError {
    /// The table the problem is in, when it is in one.
    pub table: Option<String>,
    /// The first row that cannot be written, when it is the fault of one.
    pub row: Option<EditedRow>,
    pub error: FerrousDBError,
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for EditError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Where the problem is, while it is being found out.
#[derive(Default)]
struct Fault {
    table: Option<String>,
    row: Option<EditedRow>,
}

impl FerrousDB {
    /// Makes all the changes to the rows of the tables, or none of them, and
    /// saves once.
    ///
    /// Constraints are checked when all the changes are made. A table can be
    /// listed once. Changes to more than one table are a transaction of their
    /// own, so they cannot be part of another.
    pub fn edit_rows(&mut self, edits: &[(&str, &RowEdits)]) -> Result<(), EditError> {
        let mut fault = Fault::default();
        let result = match edits {
            [] => Ok(()),
            [(table, _)] => self.apply(Scope::Table(table), |db| {
                db.edit_in_place(edits, &mut fault)
            }),
            _ => self.transaction(|db| db.edit_in_place(edits, &mut fault)),
        };
        result.map_err(|error| EditError {
            table: fault.table,
            row: fault.row,
            error,
        })
    }

    fn edit_in_place(
        &mut self,
        edits: &[(&str, &RowEdits)],
        fault: &mut Fault,
    ) -> Result<(), FerrousDBError> {
        let mut seen = HashSet::new();
        let mut keys = Vec::new();
        let mut written = Vec::new();
        for (name, _) in edits {
            fault.table = Some(name.to_string());
            if !seen.insert(*name) {
                return Err(mistake(format!("Table '{name}' is listed more than once")));
            }
            keys.push(ReferencedKeys::before(&self.tables, name));
        }
        for (name, edits) in edits {
            fault.table = Some(name.to_string());
            let table = self
                .tables
                .get_mut(*name)
                .ok_or_else(|| FerrousDBError::TableNotFound(name.to_string()))?;
            let planned = plan(table, edits, fault)?;
            fault.row = None;
            written.push(change(table, planned)?);
            for index in self.indexes.values_mut() {
                if index.table_name() == *name {
                    index.rebuild(table);
                }
            }
        }
        for ((name, _), groups) in edits.iter().zip(&written) {
            fault.table = Some(name.to_string());
            for (columns, rows) in groups {
                self.check_written(name, columns, rows, fault)?;
            }
        }
        for ((name, _), keys) in edits.iter().zip(keys) {
            fault.table = Some(name.to_string());
            keys.check_after(&self.tables, name)?;
        }
        Ok(())
    }

    /// Checks rows that had the same columns written.
    fn check_written(
        &self,
        table: &str,
        columns: &BTreeSet<usize>,
        rows: &[(usize, EditedRow)],
        fault: &mut Fault,
    ) -> Result<(), FerrousDBError> {
        let schema = &self.table(table)?.schema;
        let written: HashSet<&str> = (columns.iter())
            .map(|column| schema[*column].name.as_str())
            .collect();
        let check = |rows: &[(usize, EditedRow)]| {
            let positions: Vec<usize> = rows.iter().map(|(position, _)| *position).collect();
            check_rows(&self.tables, table, &positions, &written)
        };
        let error = match check(rows) {
            Ok(()) => return Ok(()),
            Err(error @ FerrousDBError::ConstraintViolation(_)) => error,
            // Not the fault of a row.
            Err(error) => return Err(error),
        };
        // Some row breaks a constraint whatever the others are, so halving
        // the rows finds the first one that does.
        let (mut first, mut count) = (0, rows.len());
        while count > 1 {
            let half = count / 2;
            if check(&rows[first..first + half]).is_ok() {
                first += half;
                count -= half;
            } else {
                count = half;
            }
        }
        fault.row = Some(rows[first].1);
        // What is wrong with that row, which may not be the only one.
        Err(check(&rows[first..=first]).err().unwrap_or(error))
    }
}

/// The new values of a row, each with the position of its column.
type NewValues = Vec<(usize, Option<DataType>)>;

/// What to do to the rows, by their positions.
struct Planned {
    /// For each update, the row and its new values.
    updates: Vec<(usize, NewValues)>,
    /// In ascending order.
    deletes: Vec<usize>,
    inserts: Vec<Vec<Option<DataType>>>,
}

/// Finds the rows, and checks what can be before anything is changed.
fn plan(table: &Table, edits: &RowEdits, fault: &mut Fault) -> Result<Planned, FerrousDBError> {
    let find = |id: i64| {
        table.row_with_id(id).ok_or_else(|| {
            mistake(format!(
                "Table '{}' has no row with the id {id}",
                table.name
            ))
        })
    };
    let generated = Generated::of(table)?;
    let mut changed = HashSet::new();
    let mut deletes = Vec::with_capacity(edits.deletes.len());
    for &id in &edits.deletes {
        deletes.push(find(id)?);
        if !changed.insert(id) {
            return Err(mistake(format!(
                "The row with the id {id} is deleted twice"
            )));
        }
    }
    deletes.sort_unstable();
    let mut updates = Vec::with_capacity(edits.updates.len());
    for (at, update) in edits.updates.iter().enumerate() {
        fault.row = Some(EditedRow::Update(at));
        let row = find(update.row)?;
        if !changed.insert(update.row) {
            return Err(mistake(format!(
                "The row with the id {} is changed more than once",
                update.row
            )));
        }
        let mut values = Vec::with_capacity(update.values.len());
        for (column, value) in &update.values {
            values.push(fitted(table, column, value.clone())?);
        }
        if !generated.is_empty() {
            let written: Vec<usize> = values.iter().map(|(column, _)| *column).collect();
            let mut made = Vec::new();
            for one in generated.following(&written, &[]) {
                let changed = Changed {
                    row: &table.rows[row],
                    new: &values,
                };
                made.push((one.position(), one.value(changed)?));
            }
            values.append(&mut made);
        }
        updates.push((row, values));
    }
    let mut inserts = Vec::with_capacity(edits.inserts.len());
    for (at, values) in edits.inserts.iter().enumerate() {
        fault.row = Some(EditedRow::Insert(at));
        let mut values = fitted_row(table, values.clone())?;
        generated.fill(&mut values)?;
        inserts.push(values);
    }
    Ok(Planned {
        updates,
        deletes,
        inserts,
    })
}

/// The rows written, by the columns that were given a value in them, with the
/// positions they have now.
type Written = BTreeMap<BTreeSet<usize>, Vec<(usize, EditedRow)>>;

/// Changes the rows, without checking anything.
fn change(table: &mut Table, planned: Planned) -> Result<Written, FerrousDBError> {
    let mut written = Written::new();
    let Planned {
        updates,
        deletes,
        inserts,
    } = planned;

    for (at, (row, values)) in updates.into_iter().enumerate() {
        let given = values.iter().filter(|(_, value)| value.is_some());
        let columns = given.map(|(column, _)| *column).collect();
        table.rows[row].values.resize(table.schema.len(), None);
        for (column, value) in values {
            table.rows[row].values[column] = value;
        }
        // The rows before it that are deleted bring it forward.
        let position = row - deletes.partition_point(|&deleted| deleted < row);
        let rows = written.entry(columns).or_default();
        rows.push((position, EditedRow::Update(at)));
    }

    let mut position = 0;
    let mut next = deletes.into_iter().peekable();
    table.rows.retain(|_| {
        let keep = next.next_if_eq(&position).is_none();
        position += 1;
        keep
    });

    for (at, values) in inserts.into_iter().enumerate() {
        let given = values
            .iter()
            .enumerate()
            .filter(|(_, value)| value.is_some());
        let columns = given.map(|(column, _)| column).collect();
        let rows = written.entry(columns).or_default();
        rows.push((table.rows.len(), EditedRow::Insert(at)));
        table.add_row(values)?;
    }
    Ok(written)
}

fn mistake(message: String) -> FerrousDBError {
    FerrousDBError::ParseError(message)
}
