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

use crate::core::{
    changes::{self, Done},
    clock,
    constraints::{check_rows, check_unique_indexes},
    db::{fitted, fitted_row, FerrousDB},
    defaults::Defaults,
    error_handling::FerrousDBError,
    generated::{Changed, Generated},
    row::DataType,
    table::Table,
    undo::Attempt,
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
    /// Constraints are checked when all the changes are made, those of the rows
    /// whose foreign keys follow them included. Triggers are fired after that.
    /// A row that is given a foreign key here points to whoever has that key in
    /// the end, also when the row that had it before is deleted or has another.
    /// A table can be listed once.
    pub fn edit_rows(&mut self, edits: &[(&str, &RowEdits)]) -> Result<(), EditError> {
        let _running = clock::start();
        let mut fault = Fault::default();
        let result = self.attempt(|attempt| attempt.edit(edits, &mut fault));
        result.map_err(|error| EditError {
            table: fault.table,
            row: fault.row,
            error,
        })
    }
}

/// Rows that had the same columns written, by their ids.
struct Group {
    table: String,
    columns: HashSet<String>,
    rows: Vec<(i64, EditedRow)>,
}

impl Attempt<'_> {
    fn edit(
        &mut self,
        edits: &[(&str, &RowEdits)],
        fault: &mut Fault,
    ) -> Result<(), FerrousDBError> {
        let mut seen = HashSet::new();
        let mut plans = Vec::with_capacity(edits.len());
        for (name, edits) in edits {
            fault.table = Some(name.to_string());
            if !seen.insert(*name) {
                return Err(mistake(format!("Table '{name}' is listed more than once")));
            }
            let table = (self.db.tables.get(*name))
                .ok_or_else(|| FerrousDBError::TableNotFound(name.to_string()))?;
            plans.push((*name, plan(table, edits, fault)?));
            fault.row = None;
        }

        let mut done = Done::default();
        let mut groups = Vec::new();
        let mut moved = Vec::new();
        let mut doomed = Vec::new();
        let mut added = Vec::new();
        for (name, planned) in plans {
            fault.table = Some(name.to_string());
            for (columns, rows) in planned.updates {
                let table = self.db.table(name)?;
                let of_row = |(position, _, row): &(usize, NewValues, EditedRow)| {
                    (table.rows[*position].id, *row)
                };
                groups.push(Group {
                    table: name.to_string(),
                    columns: named(table, &columns),
                    rows: rows.iter().map(of_row).collect(),
                });
                let generated = |at: &usize| table.schema[*at].generated().is_some();
                let set: Vec<usize> = columns.into_iter().filter(|at| !generated(at)).collect();
                let (positions, values): (Vec<usize>, Vec<NewValues>) = (rows.into_iter())
                    .map(|(position, values, _)| (position, values))
                    .unzip();
                let new = changes::NewValues::Each(values);
                moved.extend(self.write_rows(name, &positions, &new, &set, &mut done)?);
                // They are checked here, to tell which one is at fault.
                done.forget_last_written();
            }
            if !planned.deletes.is_empty() {
                doomed.push((name, planned.deletes));
            }
            added.push((name, planned.inserts));
        }
        // A row that is added may have the key of one that is deleted or has
        // another now, so it is there before what follows these is looked at.
        for (name, inserts) in added {
            fault.table = Some(name.to_string());
            if inserts.is_empty() {
                continue;
            }
            let table = self.db.table(name)?;
            let mut alike: BTreeMap<BTreeSet<usize>, Vec<(i64, EditedRow)>> = BTreeMap::new();
            for (at, values) in inserts.iter().enumerate() {
                let given = values.iter().enumerate();
                let given = given.filter(|(_, value)| value.is_some());
                let columns = given.map(|(column, _)| column).collect();
                let rows = alike.entry(columns).or_default();
                rows.push((table.next_id + at as i64, EditedRow::Insert(at)));
            }
            groups.extend(alike.into_iter().map(|(columns, rows)| Group {
                table: name.to_string(),
                columns: named(table, &columns),
                rows,
            }));
            self.add_rows(name, inserts, &mut done)?;
            done.forget_last_written();
        }
        moved.extend(self.take_rows(doomed, &mut done)?);
        self.follow(moved, &mut done)?;

        for group in &groups {
            fault.table = Some(group.table.clone());
            self.check_group(group, fault)?;
        }
        self.check_each(&done, &mut |table| fault.table = Some(table.to_string()))?;
        fault.table = None;
        self.finish(done.checked())
    }

    /// Checks rows that had the same columns written.
    fn check_group(&self, group: &Group, fault: &mut Fault) -> Result<(), FerrousDBError> {
        let table = self.db.table(&group.table)?;
        // Some may be gone with the rows they pointed to.
        let rows: Vec<(usize, EditedRow)> = (group.rows.iter())
            .filter_map(|(id, row)| Some((table.row_with_id(*id)?, *row)))
            .collect();
        let columns = group.columns.iter().map(String::as_str).collect();
        let check = |rows: &[(usize, EditedRow)]| {
            let positions: Vec<usize> = rows.iter().map(|(position, _)| *position).collect();
            check_rows(&self.db.tables, &group.table, &positions, &columns)?;
            check_unique_indexes(table, &self.db.indexes, &positions)
        };
        let error = match check(&rows) {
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

/// The names of the columns at some positions.
fn named(table: &Table, columns: &BTreeSet<usize>) -> HashSet<String> {
    let names = columns.iter().map(|column| &table.schema[*column].name);
    names.cloned().collect()
}

/// The new values of a row, each with the position of its column.
type NewValues = changes::RowValues;

/// What to do to the rows, by their positions.
struct Planned {
    /// For each update, the row and its new values, in the order of the rows.
    /// Those that write the same columns are together.
    updates: BTreeMap<BTreeSet<usize>, Vec<(usize, NewValues, EditedRow)>>,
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
    let defaults = Defaults::of(table)?;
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
    let mut updates: BTreeMap<_, Vec<_>> = BTreeMap::new();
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
        let columns: BTreeSet<usize> = values.iter().map(|(column, _)| *column).collect();
        let rows = updates.entry(columns).or_default();
        rows.push((row, values, EditedRow::Update(at)));
    }
    for rows in updates.values_mut() {
        rows.sort_unstable_by_key(|(row, _, _)| *row);
    }
    let mut inserts = Vec::with_capacity(edits.inserts.len());
    for (at, values) in edits.inserts.iter().enumerate() {
        fault.row = Some(EditedRow::Insert(at));
        let mut values = fitted_row(table, &defaults, values.clone())?;
        generated.fill(&mut values)?;
        inserts.push(values);
    }
    Ok(Planned {
        updates,
        deletes,
        inserts,
    })
}

fn mistake(message: String) -> FerrousDBError {
    FerrousDBError::ParseError(message)
}
