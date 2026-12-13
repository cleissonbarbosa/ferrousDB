//! Changing the definition of a table: its name and its columns.
//!
//! The changes are made to a [`Plan`] first, which is a copy of the definition
//! that knows where each column comes from. The rows are then changed once,
//! however many the changes are, and only what changed is tested.

use std::{collections::HashMap, fmt};

use crate::core::{
    changes::placed,
    clock, condition,
    constraints::{
        check_constraint, check_foreign_key, check_key, check_schema, check_table_constraint,
        check_unique_index, references_to,
    },
    db::FerrousDB,
    defaults,
    error_handling::FerrousDBError,
    generated::{self, Generated},
    index::Reader,
    names::sql_name,
    row::{DataType, Row, ROW_ID},
    table::{
        canonical_type, ColumnSchema, Constraint, Reference, Table, TableConstraint, TableRule,
    },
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
    /// Adds a column, at the end unless there is a place for it. The rows get
    /// its default or, without one, have no value in it. A generated column
    /// is computed for them.
    AddColumn {
        column: ColumnSchema,
        place: Option<Place>,
    },
    /// Removes a column, with its values, its index and the conditions that
    /// are about it alone.
    DropColumn(String),
    /// Gives the column of this name just this type and these constraints,
    /// and maybe another place. The values are converted to the type. Those
    /// of a column that is generated from now on are computed, in the place
    /// of the ones it had, and one that no longer is keeps its values.
    ModifyColumn {
        column: ColumnSchema,
        place: Option<Place>,
    },
    /// Adds a constraint that is kept in no column.
    AddConstraint(TableConstraint),
    /// Removes the constraint of this name.
    DropConstraint(String),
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
            Alteration::AddConstraint(constraint) => write!(f, "ADD {}", constraint.to_sql()),
            Alteration::DropConstraint(name) => {
                write!(f, "DROP CONSTRAINT {}", sql_name(name))
            }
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
    /// later one. The foreign keys, the conditions and the expressions of
    /// generated columns follow the names.
    ///
    /// A column that a foreign key points to cannot be dropped, nor can one
    /// that is in a condition about other columns too, or that a generated
    /// column is made from. No change is made that would leave a view that
    /// cannot be read.
    ///
    /// A generated column is computed again for every row when it is new or
    /// has another definition, and when a column it is made from has another
    /// type.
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
        let _running = clock::start();
        self.apply(scope, |db| db.alter_in_place(name, changes))
    }

    fn alter_in_place(&mut self, name: &str, changes: &[Alteration]) -> Result<(), FerrousDBError> {
        let not_found = || FerrousDBError::TableNotFound(name.to_string());
        let mut plan = Plan::of(self.table(name)?);
        let views = self.readable_views();
        let triggers = self.sound_triggers();
        for change in changes {
            plan.make(change, &self.tables)?;
        }
        let lost: Vec<&str> = plan.lost_names(self.table(name)?);
        let cannot = |trigger: &str| {
            format!(
                "Table '{name}' cannot be changed like this: trigger '{trigger}' uses what it has"
            )
        };
        // One of them may not be told from the others by whether it can still
        // be fired: another column may have the name.
        if let Some(trigger) = self.trigger_naming(name, &lost) {
            return Err(FerrousDBError::ConstraintViolation(cannot(&trigger)));
        }
        let why = |view: &str| {
            format!("Table '{name}' cannot be changed like this: view '{view}' uses what it has")
        };
        self.check_row_id(name, &plan, &views, why)?;
        let of_columns = plan.columns.iter().map(|column| &column.broken);
        let of_rules = plan.rules.iter().map(|rule| &rule.broken);
        if let Some(reason) = of_columns.chain(of_rules).flatten().next() {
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
        table.constraints = (plan.rules.iter())
            .map(|rule| rule.constraint.clone())
            .collect();
        self.follow(&plan)?;
        if plan.name != name {
            self.check_free(&plan.name)?;
        }
        table.rebuild_keys();
        self.tables.insert(plan.name.clone(), table);
        plan.check_definition(&self.tables)?;
        let computed = self.compute(&plan)?;
        // Those that were computed have other values.
        if !computed.is_empty() {
            if let Some(table) = self.tables.get_mut(&plan.name) {
                table.rebuild_keys();
            }
        }
        plan.check_rows(&self.tables, &computed)?;
        self.remake_indexes(&plan, &computed)?;
        self.check_triggers(&triggers, cannot)?;
        self.check_views(&views, why)
    }

    /// Computes the generated columns that the plan leaves with other values:
    /// the new ones, those given another definition, and those made from a
    /// column of another type. Gives their names. The table is already there,
    /// with a definition that was checked.
    fn compute(&mut self, plan: &Plan) -> Result<Vec<String>, FerrousDBError> {
        let not_found = || FerrousDBError::TableNotFound(plan.name.clone());
        let table = self.tables.get_mut(&plan.name).ok_or_else(not_found)?;
        let generated = Generated::of(table)?;
        let again: Vec<_> = (generated.iter())
            .filter(|one| {
                let column = &plan.columns[one.position()];
                let converted = |from: &usize| plan.columns[*from].is_converted();
                column.source.is_none() || column.modified || one.from().iter().any(converted)
            })
            .collect();
        if again.is_empty() {
            return Ok(Vec::new());
        }
        let mut made = Vec::with_capacity(again.len());
        for row in &mut table.rows {
            for one in &again {
                made.push((one.position(), one.value(&*row)?));
            }
            for (position, value) in made.drain(..) {
                row.values[position] = value;
            }
        }
        Ok(again.iter().map(|one| one.name().to_string()).collect())
    }

    /// Makes again the indexes of the table that are on columns with other
    /// values: those of another type, and those that were `computed`. No two
    /// rows are left with the same in a unique one.
    fn remake_indexes(&mut self, plan: &Plan, computed: &[String]) -> Result<(), FerrousDBError> {
        let not_found = || FerrousDBError::TableNotFound(plan.name.clone());
        let table = self.tables.get(&plan.name).ok_or_else(not_found)?;
        let is_other =
            |column: &Planned| column.is_converted() || computed.contains(&column.schema.name);
        let others: Vec<usize> = (plan.columns.iter().enumerate())
            .filter(|(_, column)| is_other(column))
            .map(|(at, _)| at)
            .collect();
        for (name, index) in &mut self.indexes {
            if index.table_name() != plan.name {
                continue;
            }
            let reader = Reader::of(index, table).map_err(|err| {
                FerrousDBError::ConstraintViolation(format!(
                    "Table '{}' cannot be changed like this: index '{name}' uses what it has \
                     ({err})",
                    plan.before
                ))
            })?;
            if reader.is_on(&others) {
                placed(name, index.try_rebuild(table))?;
            }
            check_unique_index(name, index)?;
        }
        Ok(())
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
    /// where the plan takes it.
    fn follow(&mut self, plan: &Plan) -> Result<(), FerrousDBError> {
        let names = plan.new_names();
        for to in self.tables.values_mut().flat_map(Table::references_mut) {
            if to.table == plan.before {
                to.table.clone_from(&plan.name);
                if let Some(column) = names.get(to.column.as_str()) {
                    to.column = column.to_string();
                }
            }
        }
        // Those that were left by a table that is gone.
        (self.indexes).retain(|_, index| {
            index.table_name() == plan.before || index.table_name() != plan.name
        });
        let names: HashMap<String, String> = (names.into_iter())
            .map(|(from, to)| (from.to_string(), to.to_string()))
            .collect();
        let mut gone = Vec::new();
        for (name, index) in &mut self.indexes {
            if index.table_name() != plan.before {
                continue;
            }
            let columns = index.columns();
            let is_lost = |column: &&String| !names.contains_key(*column);
            match columns.iter().find(is_lost) {
                None => index.rename(&plan.name, &names)?,
                // It goes with the only column it is on.
                Some(_) if columns.iter().all(|column| is_lost(&column)) => gone.push(name.clone()),
                Some(lost) => {
                    return Err(FerrousDBError::ConstraintViolation(format!(
                        "Column '{}.{lost}' cannot be dropped: index '{name}' is on it and on \
                         others",
                        plan.before
                    )))
                }
            }
        }
        for name in gone {
            self.indexes.remove(&name);
        }
        Ok(())
    }
}

/// The definition a table is being given.
struct Plan {
    /// The name the table had.
    before: String,
    name: String,
    columns: Vec<Planned>,
    rules: Vec<PlannedRule>,
    /// Whether one of the rules is gone, which others may have needed.
    lost_rule: bool,
}

/// A constraint that is kept in no column.
struct PlannedRule {
    constraint: TableConstraint,
    /// Whether the rows are still to be tested.
    is_new: bool,
    /// Why the table cannot be left with it.
    broken: Vec<String>,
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
            rules: (table.constraints.iter())
                .map(|constraint| PlannedRule {
                    constraint: constraint.clone(),
                    is_new: false,
                    broken: Vec::new(),
                })
                .collect(),
            lost_rule: false,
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
                    schema: column.clone().stored()?,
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
            Alteration::AddConstraint(constraint) => {
                self.rules.push(PlannedRule {
                    constraint: constraint.clone(),
                    is_new: true,
                    broken: Vec::new(),
                });
                Ok(())
            }
            Alteration::DropConstraint(name) => {
                let is_it = |rule: &PlannedRule| rule.constraint.name.as_ref() == Some(name);
                let at = self.rules.iter().position(is_it).ok_or_else(|| {
                    FerrousDBError::ParseError(format!(
                        "Table '{}' has no constraint called '{name}'",
                        self.name
                    ))
                })?;
                self.rules.remove(at);
                self.lost_rule = true;
                Ok(())
            }
            Alteration::ModifyColumn { column, place } => {
                let at = self.position(&column.name)?;
                let mut modified = self.columns.remove(at);
                modified.schema = column.clone().stored()?;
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
        let before = self.name.clone();
        // It can get back the name it had.
        let taken = tables.contains_key(to) && to != self.before;
        if taken || to == self.name {
            return Err(FerrousDBError::TableExists(to.to_string()));
        }
        for reference in self.references_mut() {
            if reference.table == before {
                reference.table = to.to_string();
            }
        }
        self.name = to.to_string();
        Ok(())
    }

    /// What its foreign keys point to.
    fn references_mut(&mut self) -> impl Iterator<Item = &mut Reference> {
        let columns = self.columns.iter_mut().flat_map(Planned::constraints_mut);
        let columns = columns.filter_map(|constraint| match constraint {
            Constraint::ForeignKey(to) => Some(to),
            _ => None,
        });
        let rules = self.rules.iter_mut();
        columns.chain(rules.filter_map(|rule| match &mut rule.constraint.rule {
            TableRule::ForeignKey(_, to) => Some(to),
            _ => None,
        }))
    }

    fn rename_column(&mut self, from: &str, to: &str) -> Result<(), FerrousDBError> {
        let at = self.position(from)?;
        self.check_free(to)?;
        self.columns[at].schema.name = to.to_string();
        let names = HashMap::from([(from.to_string(), to.to_string())]);
        let table = self.name.clone();
        for reference in self.references_mut() {
            if reference.table == table && reference.column == from {
                reference.column = to.to_string();
            }
        }
        for rule in &mut self.rules {
            let renamed = match &mut rule.constraint.rule {
                TableRule::Unique(columns) | TableRule::PrimaryKey(columns) => {
                    columns.iter_mut().find(|column| *column == from)
                }
                TableRule::ForeignKey(column, _) => Some(column).filter(|column| *column == from),
                TableRule::Check(text) => {
                    // One that cannot be read is found in the end.
                    if let Ok(renamed) = condition::rename_in_condition(text, &names) {
                        *text = renamed;
                    }
                    None
                }
            };
            if let Some(column) = renamed {
                *column = to.to_string();
            }
        }
        for constraint in self.columns.iter_mut().flat_map(Planned::constraints_mut) {
            match constraint {
                Constraint::Check(text) if may_name(text, from) => {
                    // One that cannot be read is found in the end.
                    if let Ok(renamed) = condition::rename_in_condition(text, &names) {
                        *text = renamed;
                    }
                }
                Constraint::Generated(text) | Constraint::Virtual(text) if may_name(text, from) => {
                    if let Ok(renamed) = generated::rename_in_expression(text, &names) {
                        *text = renamed;
                    }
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
                .find(|(child, key)| child.name != self.before && key.to.column == source.name);
            if let Some((child, key)) = child {
                let why = format!("{}.{} references it", child.name, key.column);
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
                    Constraint::Generated(text) | Constraint::Virtual(text)
                        if is_made_from(text, name) =>
                    {
                        format!("{} is generated from it", column.schema.name)
                    }
                    Constraint::ForeignKey(to) if to.table == self.name && to.column == name => {
                        format!("{}.{} references it", self.name, column.schema.name)
                    }
                    _ => continue,
                };
                broken.push((column.schema.name.clone(), needed(why)));
            }
        }

        // The constraints that are about it alone go with it, and the others
        // have to be dropped too.
        let mut rules = Vec::with_capacity(self.rules.len());
        for mut rule in std::mem::take(&mut self.rules) {
            let (names_it, names_others) = match &rule.constraint.rule {
                TableRule::Unique(columns) | TableRule::PrimaryKey(columns) => {
                    let names_it = columns.iter().any(|column| column == name);
                    (names_it, columns.len() > 1)
                }
                TableRule::Check(text) => (is_named_in(text, name), is_about_others(text, name)),
                TableRule::ForeignKey(column, to) => {
                    let points_to_it = to.table == self.name && to.column == name;
                    let is_on_it = column == name;
                    (is_on_it || points_to_it, points_to_it && !is_on_it)
                }
            };
            if names_it && !names_others {
                self.lost_rule = true;
                continue;
            }
            if names_it {
                let why = format!("{} names it", rule.constraint.to_sql());
                rule.broken.push(needed(why));
            }
            rules.push(rule);
        }
        self.rules = rules;

        self.columns.remove(at);
        let table = &self.name;
        for column in &mut self.columns {
            column.drop_constraints(|constraint| match constraint {
                Constraint::Check(text) => is_named_in(text, name),
                Constraint::ForeignKey(to) => to.table == *table && to.column == name,
                _ => false,
            });
            let reasons = broken.iter().filter(|(of, _)| *of == column.schema.name);
            column
                .broken
                .extend(reasons.map(|(_, reason)| reason.clone()));
        }
        Ok(())
    }

    /// The names that no longer are of the columns of `table`, which is how it
    /// was, that had them.
    fn lost_names<'a>(&self, table: &'a Table) -> Vec<&'a str> {
        let names = self.new_names();
        let schema = table.schema.iter().map(|column| column.name.as_str());
        schema
            .filter(|name| names.get(name) != Some(name))
            .collect()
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
            /// Where the value was, if the column is not new and keeps it.
            from: Option<usize>,
            to: &'a str,
            /// The type to convert the value to, if it has another.
            convert: Option<&'a str>,
            /// What the rows have in a column that is new.
            default: Option<&'a DataType>,
            /// The same, if it is computed for each of them.
            computed: Option<defaults::Computed>,
        }
        let moves = (self.columns.iter())
            .map(|column| {
                let source = column.source.as_ref();
                let data_type = column.schema.data_type.as_str();
                // Its values are not kept, so they need not be of its type.
                let replaced = column.modified && column.schema.generated().is_some();
                let kept = source.filter(|_| !replaced);
                Ok(Move {
                    from: kept.and_then(|source| table.position(&source.name)),
                    to: &column.schema.name,
                    convert: column.is_converted().then_some(data_type),
                    default: column.schema.default_value().filter(|_| source.is_none()),
                    computed: match source {
                        None => defaults::Computed::of(&column.schema)?,
                        Some(_) => None,
                    },
                })
            })
            .collect::<Result<Vec<Move>, FerrousDBError>>()?;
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
                    (None, _) => match &one.computed {
                        Some(computed) => computed.value()?,
                        None => one.default.cloned(),
                    },
                    (value, _) => value,
                });
            }
            row.values = values;
        }
        Ok(())
    }

    /// Checks the definition that the changes left.
    fn check_definition(&self, tables: &HashMap<String, Table>) -> Result<(), FerrousDBError> {
        let table = tables
            .get(&self.name)
            .ok_or_else(|| FerrousDBError::TableNotFound(self.name.clone()))?;
        for (child, key) in references_to(tables, &self.name) {
            let name = &key.to.column;
            let is_modified = |column: &Planned| column.modified && column.schema.name == *name;
            let may_be_wrong = self.lost_rule || self.columns.iter().any(is_modified);
            if child.name == self.name || !may_be_wrong {
                continue;
            }
            if check_foreign_key(tables, child, key.column, key.to).is_err() {
                return Err(FerrousDBError::ConstraintViolation(format!(
                    "Column '{}.{}' cannot be changed: {}.{} references it",
                    self.name, name, child.name, key.column
                )));
            }
        }
        check_schema(tables, table)
    }

    /// Checks the rows that the changes left. Only what is new is tested:
    /// what was added, and what is about the columns that have other values,
    /// which are those of another type and those in `computed`.
    fn check_rows(
        &self,
        tables: &HashMap<String, Table>,
        computed: &[String],
    ) -> Result<(), FerrousDBError> {
        let table = tables
            .get(&self.name)
            .ok_or_else(|| FerrousDBError::TableNotFound(self.name.clone()))?;
        let is_other =
            |column: &Planned| column.is_converted() || computed.contains(&column.schema.name);
        let others: Vec<&str> = (self.columns.iter())
            .filter(|column| is_other(column))
            .map(|column| column.schema.name.as_str())
            .collect();
        let rows: Vec<&Row> = table.rows.iter().collect();
        for column in &self.columns {
            let all = column.source.is_none() || is_other(column);
            for constraint in &column.schema.constraints {
                let is_new = all || !column.old.contains(constraint);
                // It may be another for other values.
                let is_about_others = match constraint {
                    Constraint::Check(text) => {
                        others.iter().any(|column| is_named_in(text, column))
                    }
                    _ => false,
                };
                if is_new || is_about_others {
                    check_constraint(tables, table, &rows, &column.schema.name, constraint, true)?;
                }
            }
        }
        for rule in &self.rules {
            let is_other = |column: &str| others.contains(&column);
            let is_about_others = match &rule.constraint.rule {
                TableRule::Unique(columns) | TableRule::PrimaryKey(columns) => {
                    columns.iter().any(|column| is_other(column))
                }
                TableRule::ForeignKey(column, _) => is_other(column),
                TableRule::Check(text) => others.iter().any(|column| is_named_in(text, column)),
            };
            let to_test = rule.is_new || is_about_others;
            check_table_constraint(tables, table, &rows, &rule.constraint, to_test)?;
        }
        // What points to a column that was computed again has to find there
        // the keys it found before.
        for (child, key) in references_to(tables, &self.name) {
            if computed.contains(&key.to.column) {
                check_key(tables, child, key)?;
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

/// Whether the expression of a generated column names `column`.
fn is_made_from(text: &str, column: &str) -> bool {
    may_name(text, column) && {
        let columns = generated::columns_in_expression(text);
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

fn check_named(name: &str) -> Result<(), FerrousDBError> {
    if name.is_empty() {
        return Err(FerrousDBError::ParseError(
            "A table and its columns need a name".to_string(),
        ));
    }
    Ok(())
}
