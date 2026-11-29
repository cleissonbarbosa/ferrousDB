//! Changing the definition of a table: its name and its columns.
//!
//! The changes are made to a [`Plan`] first, which is a copy of the definition
//! that knows where each column comes from. The rows are then changed once,
//! however many the changes are, and only what changed is tested.

use std::{collections::HashMap, fmt};

use super::{
    condition,
    constraints::{check_constraint, check_foreign_key, check_schema, references_to},
    db::FerrousDB,
    error_handling::FerrousDBError,
    names::sql_name,
    row::{Row, ROW_ID},
    table::{canonical_type, ColumnSchema, Constraint, Table},
    undo::Scope,
};

/// One change to the definition of a table.
#[derive(Debug, Clone, PartialEq)]
pub enum Alteration {
    RenameTable(String),
    RenameColumn {
        from: String,
        to: String,
    },
    /// Adds a column, at the end unless there is a place for it. The rows have
    /// no value in it.
    AddColumn {
        column: ColumnSchema,
        place: Option<Place>,
    },
    /// Removes a column, with its values, its index and the conditions that
    /// are about it alone.
    DropColumn(String),
    /// Gives the column of this name just this type and these constraints,
    /// and maybe another place. The values are converted to the type.
    ModifyColumn {
        column: ColumnSchema,
        place: Option<Place>,
    },
}

/// Where a column goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    First,
    /// After the column of this name.
    After(String),
}

/// Writes the change the way it is written in an `ALTER TABLE`.
impl fmt::Display for Alteration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Alteration::RenameTable(to) => write!(f, "RENAME TO {}", sql_name(to)),
            Alteration::RenameColumn { from, to } => {
                write!(f, "RENAME COLUMN {} TO {}", sql_name(from), sql_name(to))
            }
            Alteration::DropColumn(name) => write!(f, "DROP COLUMN {}", sql_name(name)),
            Alteration::AddColumn { column, place } => {
                write!(f, "ADD COLUMN {}", column.to_sql())?;
                write_place(f, place.as_ref())
            }
            Alteration::ModifyColumn { column, place } => {
                write!(f, "MODIFY COLUMN {}", column.to_sql())?;
                write_place(f, place.as_ref())
            }
        }
    }
}

fn write_place(f: &mut fmt::Formatter<'_>, place: Option<&Place>) -> fmt::Result {
    match place {
        None => Ok(()),
        Some(Place::First) => write!(f, " FIRST"),
        Some(Place::After(name)) => write!(f, " AFTER {}", sql_name(name)),
    }
}

impl FerrousDB {
    /// Changes the definition of a table, all the changes or none.
    ///
    /// They are made one after the other: each sees the names the ones before
    /// it gave. What they leave is checked at the end, so a change can need a
    /// later one. The foreign keys and the conditions follow the names.
    ///
    /// A column that a foreign key points to cannot be dropped, nor can one
    /// that is in a condition about other columns too. No change is made that
    /// would leave a view that cannot be read.
    pub fn alter_table(
        &mut self,
        name: &str,
        changes: &[Alteration],
    ) -> Result<(), FerrousDBError> {
        let renamed = changes.iter().rev().find_map(|change| match change {
            Alteration::RenameTable(to) => Some(to.as_str()),
            _ => None,
        });
        let scope = Scope::Definition {
            table: name,
            renamed,
        };
        self.apply(scope, |db| db.alter_in_place(name, changes))
    }

    fn alter_in_place(&mut self, name: &str, changes: &[Alteration]) -> Result<(), FerrousDBError> {
        let not_found = || FerrousDBError::TableNotFound(name.to_string());
        let mut plan = Plan::of(self.table(name)?);
        let views = self.readable_views();
        for change in changes {
            plan.make(change, &self.tables)?;
        }
        let why = |view: &str| {
            format!("Table '{name}' cannot be changed like this: view '{view}' uses what it has")
        };
        self.check_row_id(name, &plan, &views, why)?;
        if let Some(reason) = plan.columns.iter().find_map(|column| column.broken.first()) {
            return Err(FerrousDBError::ConstraintViolation(reason.clone()));
        }

        let mut table = self.tables.remove(name).ok_or_else(not_found)?;
        plan.change_rows(&mut table)?;
        table.name.clone_from(&plan.name);
        table.schema = plan
            .columns
            .iter()
            .map(|column| column.schema.clone())
            .collect();
        self.follow(&plan, &table);
        if plan.name != name {
            self.check_free(&plan.name)?;
        }
        self.tables.insert(plan.name.clone(), table);
        plan.check(&self.tables)?;
        self.check_views(&views, why)
    }

    /// Fails if a view would read something else by the name of the row id,
    /// which is that of a column in a table that has one called like this.
    fn check_row_id(
        &mut self,
        name: &str,
        plan: &Plan,
        views: &[String],
        why: impl Fn(&str) -> String,
    ) -> Result<(), FerrousDBError> {
        let table = self.table(name)?;
        let had = table.position(ROW_ID).is_some();
        let has = (plan.columns.iter()).any(|column| column.schema.name == ROW_ID);
        if had == has {
            return Ok(());
        }
        // As if the name were of nothing.
        let mut without = Table::new(name.to_string(), table.schema.clone());
        without.is_view = true;
        for column in &mut without.schema {
            if column.name == ROW_ID {
                column.name.clear();
            }
        }
        let table = self.tables.insert(name.to_string(), without);
        let checked = self.check_views(views, why);
        self.tables
            .extend(table.map(|table| (name.to_string(), table)));
        checked
    }

    /// Makes the indexes of the table and the foreign keys of the others go
    /// where the plan takes it. `table` is already there.
    fn follow(&mut self, plan: &Plan, table: &Table) {
        let names = plan.new_names();
        for other in self.tables.values_mut() {
            for constraint in all_constraints(&mut other.schema) {
                if let Constraint::ForeignKey {
                    ref_table,
                    ref_column,
                } = constraint
                {
                    if *ref_table == plan.before {
                        ref_table.clone_from(&plan.name);
                        if let Some(column) = names.get(ref_column.as_str()) {
                            *ref_column = column.to_string();
                        }
                    }
                }
            }
        }
        self.indexes.retain(|_, index| {
            if index.table_name() != plan.before {
                // One that was left by a table that is gone.
                return index.table_name() != plan.name;
            }
            let Some(column) = plan.column_from(index.column_name()) else {
                return false;
            };
            index.rename(&plan.name, &column.schema.name);
            if column.is_converted() {
                index.rebuild(table);
            }
            true
        });
    }
}

/// The definition a table is being given.
struct Plan {
    /// The name the table had.
    before: String,
    name: String,
    columns: Vec<Planned>,
}

struct Planned {
    schema: ColumnSchema,
    /// The column it was, unless it is a new one.
    source: Option<Source>,
    /// The constraints it had, with the names things have now.
    old: Vec<Constraint>,
    /// Whether it was given another definition.
    modified: bool,
    /// Why the table cannot be left as it is: what it lost because another
    /// column was dropped. Giving it another definition settles that.
    broken: Vec<String>,
}

struct Source {
    name: String,
    data_type: String,
}

impl Planned {
    fn is_converted(&self) -> bool {
        self.source.as_ref().is_some_and(|source| {
            canonical_type(&source.data_type) != canonical_type(&self.schema.data_type)
        })
    }

    /// Its constraints, as they are and as they were.
    fn constraints_mut(&mut self) -> impl Iterator<Item = &mut Constraint> {
        self.schema.constraints.iter_mut().chain(&mut self.old)
    }

    /// Takes out of both lists the constraints that `gone` is true for.
    fn drop_constraints(&mut self, gone: impl Fn(&Constraint) -> bool) {
        self.schema
            .constraints
            .retain(|constraint| !gone(constraint));
        self.old.retain(|constraint| !gone(constraint));
    }
}

impl Plan {
    fn of(table: &Table) -> Self {
        let columns = table.schema.iter().map(|schema| Planned {
            schema: schema.clone(),
            source: Some(Source {
                name: schema.name.clone(),
                data_type: schema.data_type.clone(),
            }),
            old: schema.constraints.clone(),
            modified: false,
            broken: Vec::new(),
        });
        Plan {
            before: table.name.clone(),
            name: table.name.clone(),
            columns: columns.collect(),
        }
    }

    fn make(
        &mut self,
        change: &Alteration,
        tables: &HashMap<String, Table>,
    ) -> Result<(), FerrousDBError> {
        match change {
            Alteration::RenameTable(to) => self.rename_table(to, tables),
            Alteration::RenameColumn { from, to } => self.rename_column(from, to),
            Alteration::AddColumn { column, place } => {
                self.check_free(&column.name)?;
                let added = Planned {
                    schema: with_canonical_type(column)?,
                    source: None,
                    old: Vec::new(),
                    modified: false,
                    broken: Vec::new(),
                };
                let at = self.position_of(place.as_ref(), self.columns.len())?;
                self.columns.insert(at, added);
                Ok(())
            }
            Alteration::DropColumn(name) => self.drop_column(name, tables),
            Alteration::ModifyColumn { column, place } => {
                let at = self.position(&column.name)?;
                let mut modified = self.columns.remove(at);
                modified.schema = with_canonical_type(column)?;
                modified.modified = true;
                modified.broken.clear();
                let at = self.position_of(place.as_ref(), at)?;
                self.columns.insert(at, modified);
                Ok(())
            }
        }
    }

    fn position(&self, name: &str) -> Result<usize, FerrousDBError> {
        (self.columns.iter())
            .position(|column| column.schema.name == name)
            .ok_or_else(|| FerrousDBError::ColumnNotFound(name.to_string()))
    }

    /// Where a column goes, which is `otherwise` when that is not said.
    fn position_of(
        &self,
        place: Option<&Place>,
        otherwise: usize,
    ) -> Result<usize, FerrousDBError> {
        match place {
            None => Ok(otherwise),
            Some(Place::First) => Ok(0),
            Some(Place::After(name)) => Ok(self.position(name)? + 1),
        }
    }

    fn check_free(&self, name: &str) -> Result<(), FerrousDBError> {
        check_named(name)?;
        match self.position(name) {
            Ok(_) => Err(FerrousDBError::ParseError(format!(
                "Table '{}' already has a column '{}'",
                self.name, name
            ))),
            Err(_) => Ok(()),
        }
    }

    fn rename_table(
        &mut self,
        to: &str,
        tables: &HashMap<String, Table>,
    ) -> Result<(), FerrousDBError> {
        check_named(to)?;
        // It can get back the name it had.
        let taken = tables.contains_key(to) && to != self.before;
        if taken || to == self.name {
            return Err(FerrousDBError::TableExists(to.to_string()));
        }
        for constraint in self.columns.iter_mut().flat_map(Planned::constraints_mut) {
            if let Constraint::ForeignKey { ref_table, .. } = constraint {
                if *ref_table == self.name {
                    *ref_table = to.to_string();
                }
            }
        }
        self.name = to.to_string();
        Ok(())
    }

    fn rename_column(&mut self, from: &str, to: &str) -> Result<(), FerrousDBError> {
        let at = self.position(from)?;
        self.check_free(to)?;
        self.columns[at].schema.name = to.to_string();
        let names = HashMap::from([(from.to_string(), to.to_string())]);
        for constraint in self.columns.iter_mut().flat_map(Planned::constraints_mut) {
            match constraint {
                Constraint::Check(text) if may_name(text, from) => {
                    // One that cannot be read is found in the end.
                    if let Ok(renamed) = condition::rename_in_condition(text, &names) {
                        *text = renamed;
                    }
                }
                Constraint::ForeignKey {
                    ref_table,
                    ref_column,
                } if *ref_table == self.name && ref_column == from => {
                    *ref_column = to.to_string();
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn drop_column(
        &mut self,
        name: &str,
        tables: &HashMap<String, Table>,
    ) -> Result<(), FerrousDBError> {
        let at = self.position(name)?;
        let needed =
            |why: String| format!("Column '{}.{}' cannot be dropped: {}", self.name, name, why);
        if let Some(source) = &self.columns[at].source {
            let child = references_to(tables, &self.before)
                .find(|(child, _, column)| child.name != self.before && *column == source.name);
            if let Some((child, column, _)) = child {
                let why = format!("{}.{} references it", child.name, column.name);
                return Err(FerrousDBError::ConstraintViolation(needed(why)));
            }
        }

        let mut broken: Vec<(String, String)> = Vec::new();
        // What it keeps that is about other columns.
        for constraint in &self.columns[at].schema.constraints {
            let Constraint::Check(text) = constraint else {
                continue;
            };
            let columns = condition::columns_in_condition(text);
            let why = match columns.iter().any(|column| column == name) {
                true => format!("CHECK ({text}) names it"),
                false => format!("it keeps CHECK ({text})"),
            };
            let others = columns.into_iter().filter(|column| column != name);
            broken.extend(others.map(|other| (other, needed(why.clone()))));
        }
        // What the others keep that is about it.
        for (index, column) in self.columns.iter().enumerate() {
            for constraint in &column.schema.constraints {
                let why = match constraint {
                    _ if index == at => continue,
                    Constraint::Check(text) if is_about_others(text, name) => {
                        format!("CHECK ({text}) names it")
                    }
                    Constraint::ForeignKey {
                        ref_table,
                        ref_column,
                    } if *ref_table == self.name && ref_column == name => {
                        format!("{}.{} references it", self.name, column.schema.name)
                    }
                    _ => continue,
                };
                broken.push((column.schema.name.clone(), needed(why)));
            }
        }

        self.columns.remove(at);
        let table = &self.name;
        for column in &mut self.columns {
            column.drop_constraints(|constraint| match constraint {
                Constraint::Check(text) => is_named_in(text, name),
                Constraint::ForeignKey {
                    ref_table,
                    ref_column,
                } => ref_table == table && ref_column == name,
                _ => false,
            });
            let reasons = broken.iter().filter(|(of, _)| *of == column.schema.name);
            column
                .broken
                .extend(reasons.map(|(_, reason)| reason.clone()));
        }
        Ok(())
    }

    /// The column that was called `name`, if it was not dropped.
    fn column_from(&self, name: &str) -> Option<&Planned> {
        self.columns.iter().find(|column| {
            let source = column.source.as_ref();
            source.is_some_and(|source| source.name == name)
        })
    }

    /// The names the columns have, by the names they had.
    fn new_names(&self) -> HashMap<&str, &str> {
        self.columns
            .iter()
            .filter_map(|column| {
                let source = column.source.as_ref()?;
                Some((source.name.as_str(), column.schema.name.as_str()))
            })
            .collect()
    }

    /// Gives the rows the columns of the plan. `table` has those it had.
    fn change_rows(&self, table: &mut Table) -> Result<(), FerrousDBError> {
        struct Move<'a> {
            /// Where the value was, if the column is not new.
            from: Option<usize>,
            to: &'a str,
            /// The type to convert the value to, if it has another.
            convert: Option<&'a str>,
        }
        let moves: Vec<Move> = (self.columns.iter())
            .map(|column| {
                let source = column.source.as_ref();
                let data_type = column.schema.data_type.as_str();
                Move {
                    from: source.and_then(|source| table.position(&source.name)),
                    to: &column.schema.name,
                    convert: column.is_converted().then_some(data_type),
                }
            })
            .collect();
        let stays = |(at, one): (usize, &Move)| one.from == Some(at) && one.convert.is_none();
        if moves.len() == table.schema.len() && moves.iter().enumerate().all(stays) {
            return Ok(());
        }
        for row in &mut table.rows {
            let mut values = Vec::with_capacity(moves.len());
            for one in &moves {
                let place = one.from.and_then(|from| row.values.get_mut(from));
                values.push(match (place.and_then(Option::take), one.convert) {
                    (Some(value), Some(data_type)) => {
                        let value = condition::converted(data_type, value);
                        let mismatch = || FerrousDBError::TypeMismatch(one.to.to_string());
                        Some(value.ok_or_else(mismatch)?)
                    }
                    (value, _) => value,
                });
            }
            row.values = values;
        }
        Ok(())
    }

    /// Checks what the changes left. Only what is new is tested.
    fn check(&self, tables: &HashMap<String, Table>) -> Result<(), FerrousDBError> {
        let table = tables
            .get(&self.name)
            .ok_or_else(|| FerrousDBError::TableNotFound(self.name.clone()))?;
        for column in self.columns.iter().filter(|column| column.modified) {
            let name = &column.schema.name;
            let children = references_to(tables, &self.name)
                .filter(|(child, _, to)| child.name != self.name && to == name);
            for (child, key, _) in children {
                if check_foreign_key(tables, child, key, &self.name, name).is_err() {
                    return Err(FerrousDBError::ConstraintViolation(format!(
                        "Column '{}.{}' cannot be changed: {}.{} references it",
                        self.name, name, child.name, key.name
                    )));
                }
            }
        }
        check_schema(tables, table)?;

        let converted: Vec<&str> = (self.columns.iter())
            .filter(|column| column.is_converted())
            .map(|column| column.schema.name.as_str())
            .collect();
        let rows: Vec<&Row> = table.rows.iter().collect();
        for column in &self.columns {
            let all = column.source.is_none() || column.is_converted();
            for constraint in &column.schema.constraints {
                let is_new = all || !column.old.contains(constraint);
                // It may be another for values of another type.
                let is_other = match constraint {
                    Constraint::Check(text) => {
                        converted.iter().any(|column| is_named_in(text, column))
                    }
                    _ => false,
                };
                if is_new || is_other {
                    check_constraint(tables, table, &rows, &column.schema.name, constraint, true)?;
                }
            }
        }
        Ok(())
    }
}

/// Whether a condition can name `column`, without reading it.
fn may_name(text: &str, column: &str) -> bool {
    // A quote is written twice.
    column.contains('"') || text.contains(column)
}

fn is_named_in(text: &str, column: &str) -> bool {
    may_name(text, column) && {
        let columns = condition::columns_in_condition(text);
        columns.iter().any(|one| one == column)
    }
}

/// Whether a condition names `column` and some other.
fn is_about_others(text: &str, column: &str) -> bool {
    if !may_name(text, column) {
        return false;
    }
    let columns = condition::columns_in_condition(text);
    columns.iter().any(|one| one == column) && columns.iter().any(|one| one != column)
}

fn all_constraints(schema: &mut [ColumnSchema]) -> impl Iterator<Item = &mut Constraint> {
    (schema.iter_mut()).flat_map(|column| &mut column.constraints)
}

fn check_named(name: &str) -> Result<(), FerrousDBError> {
    if name.is_empty() {
        return Err(FerrousDBError::ParseError(
            "A table and its columns need a name".to_string(),
        ));
    }
    Ok(())
}

/// The column with the one spelling its type is stored in.
fn with_canonical_type(column: &ColumnSchema) -> Result<ColumnSchema, FerrousDBError> {
    let data_type = canonical_type(&column.data_type)
        .ok_or_else(|| FerrousDBError::UnsupportedType(column.data_type.clone()))?;
    Ok(ColumnSchema {
        data_type: data_type.to_string(),
        ..column.clone()
    })
}
