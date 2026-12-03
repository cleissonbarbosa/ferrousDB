//! Triggers: statements that are run for each row that another one inserts,
//! updates or deletes.
//!
//! A trigger is kept as SQL text. Where its text has `NEW.a` or `OLD.a`, the
//! value that the row has is put in its place when the text has already been
//! split in tokens, as with the parameters of a statement: a value is never
//! read as SQL.
//!
//! Triggers are fired when the statement has made all its changes and its
//! constraints were checked. What they do is part of the statement: if one of
//! them fails, nothing of it is left. A trigger is not fired by what it does
//! itself.

use std::collections::HashSet;

use sqlparser::{
    parser::Parser,
    tokenizer::{Token, TokenWithLocation},
};

use crate::core::{
    condition::Condition,
    db::{FerrousDB, InsertSource},
    error_handling::FerrousDBError,
    names::sql_name,
    params::token_of,
    parser::{
        command::SQLCommand,
        limits::{parse_tokens, parser_error},
        sql_parser::parse_sql_for_row,
    },
    row::{DataType, Real, Row},
    scalar::{NoColumns, NoNames},
    table::{canonical_type, Table},
    undo::{Attempt, Scope},
};

/// What gives the value of a column of a row: of `NEW` with true, and of `OLD`
/// with false.
pub(crate) type RowValues<'a> = dyn Fn(bool, &str) -> Result<Option<DataType>, FerrousDBError> + 'a;

/// Triggers that can be fired by one another.
const MAX_DEPTH: usize = 16;

/// Statements that are run for each row that a statement changes in a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trigger {
    pub name: String,
    pub table: String,
    pub event: TriggerEvent,
    /// The condition on `NEW` and `OLD` that has to be true, as SQL.
    pub condition: Option<String>,
    /// The statements, as SQL.
    pub body: Vec<String>,
}

/// What a trigger is fired by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerEvent {
    Insert,
    /// Of any of these columns or, without any, of whatever column.
    Update(Vec<String>),
    Delete,
}

impl TriggerEvent {
    pub(crate) fn has_new(&self) -> bool {
        !matches!(self, TriggerEvent::Delete)
    }

    pub(crate) fn has_old(&self) -> bool {
        !matches!(self, TriggerEvent::Insert)
    }
}

impl std::fmt::Display for TriggerEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TriggerEvent::Insert => f.write_str("INSERT"),
            TriggerEvent::Delete => f.write_str("DELETE"),
            TriggerEvent::Update(columns) if columns.is_empty() => f.write_str("UPDATE"),
            TriggerEvent::Update(columns) => {
                let columns: Vec<String> = columns.iter().map(|name| sql_name(name)).collect();
                write!(f, "UPDATE OF {}", columns.join(", "))
            }
        }
    }
}

impl Trigger {
    /// The statement that creates it, up to what it does.
    pub fn header(&self) -> String {
        let condition = match &self.condition {
            Some(condition) => format!(" WHEN {condition}"),
            None => String::new(),
        };
        format!(
            "CREATE TRIGGER {} AFTER {} ON {} FOR EACH ROW{condition}",
            sql_name(&self.name),
            self.event,
            sql_name(&self.table)
        )
    }

    /// The statement that creates it.
    pub fn to_sql(&self) -> String {
        format!("{} BEGIN {}; END", self.header(), self.body.join("; "))
    }

    /// The texts it is made of.
    fn texts(&self) -> impl Iterator<Item = &String> {
        self.condition.iter().chain(&self.body)
    }

    /// The tables it is about: its own, and those its statements change.
    fn targets(&self, db: &FerrousDB) -> HashSet<String> {
        let mut targets = HashSet::from([self.table.clone()]);
        let Some(table) = db.tables.get(&self.table) else {
            return targets;
        };
        let sample = Sample::of(table);
        for text in &self.body {
            let read = parse_sql_for_row(text, &|is_new, name| sample.value(self, is_new, name));
            if let Ok(
                SQLCommand::InsertInto { table, .. }
                | SQLCommand::Update { table, .. }
                | SQLCommand::DeleteFrom { table, .. },
            ) = read
            {
                targets.insert(table);
            }
        }
        targets
    }

    /// Whether a word is written in it.
    fn names(&self, word: &str) -> bool {
        self.texts().any(|text| {
            let found = parse_tokens(text, Ok, |parser| {
                let mut found = false;
                loop {
                    match parser.next_token().token {
                        Token::EOF => return Ok(found),
                        Token::Word(written) => found |= written.value == word,
                        _ => {}
                    }
                }
            });
            found.unwrap_or(true)
        })
    }
}

/// A row that was changed, for which triggers may be fired.
pub(crate) struct Event {
    table: String,
    row_id: i64,
    old: Option<Vec<Option<DataType>>>,
    new: Option<Vec<Option<DataType>>>,
    /// Where the columns that the statement set are.
    set: Vec<usize>,
}

impl Event {
    pub(crate) fn insert(table: &str, row: &Row) -> Self {
        Event {
            table: table.to_string(),
            row_id: row.id,
            old: None,
            new: Some(row.values.clone()),
            set: Vec::new(),
        }
    }

    pub(crate) fn update(table: &str, old: Row, new: &Row, set: &[usize]) -> Self {
        Event {
            table: table.to_string(),
            row_id: new.id,
            old: Some(old.values),
            new: Some(new.values.clone()),
            set: set.to_vec(),
        }
    }

    pub(crate) fn delete(table: &str, row: &Row) -> Self {
        Event {
            table: table.to_string(),
            row_id: row.id,
            old: Some(row.values.clone()),
            new: None,
            set: Vec::new(),
        }
    }

    pub(crate) fn table(&self) -> &str {
        &self.table
    }

    pub(crate) fn to_cdc_event(&self, lsn: u64) -> Option<crate::core::cdc::CdcEvent> {
        match (&self.old, &self.new) {
            (None, Some(new)) => Some(crate::core::cdc::CdcEvent::Insert {
                lsn,
                table: self.table.clone(),
                row_id: self.row_id,
                values: new.clone(),
            }),
            (Some(old), Some(new)) => Some(crate::core::cdc::CdcEvent::Update {
                lsn,
                table: self.table.clone(),
                row_id: self.row_id,
                old: old.clone(),
                new: new.clone(),
            }),
            (Some(old), None) => Some(crate::core::cdc::CdcEvent::Delete {
                lsn,
                table: self.table.clone(),
                row_id: self.row_id,
                old: old.clone(),
            }),
            (None, None) => None,
        }
    }

    pub(crate) fn fires(&self, trigger: &Trigger, table: &Table) -> bool {
        let is_set = |name: &String| {
            let position = table.position(name);
            position.is_some_and(|position| self.set.contains(&position))
        };
        match (&trigger.event, &self.old, &self.new) {
            (TriggerEvent::Insert, None, Some(_)) | (TriggerEvent::Delete, Some(_), None) => true,
            (TriggerEvent::Update(columns), Some(_), Some(_)) => {
                columns.is_empty() || columns.iter().any(is_set)
            }
            _ => false,
        }
    }

    /// What `NEW.name` or `OLD.name` is.
    pub(crate) fn value(
        &self,
        table: &Table,
        is_new: bool,
        name: &str,
    ) -> Result<Option<DataType>, FerrousDBError> {
        let row = match is_new {
            true => &self.new,
            false => &self.old,
        };
        let position = table
            .position(name)
            .ok_or_else(|| FerrousDBError::ColumnNotFound(named(is_new, name)))?;
        let value = row.as_ref().and_then(|row| row.get(position));
        Ok(value.cloned().flatten())
    }
}

fn named(is_new: bool, name: &str) -> String {
    format!("{}.{name}", if is_new { "NEW" } else { "OLD" })
}

/// A row with some value of its type in each column, which what a trigger does
/// is tried with.
struct Sample<'a>(&'a Table);

impl<'a> Sample<'a> {
    fn of(table: &'a Table) -> Self {
        Sample(table)
    }

    fn value(
        &self,
        trigger: &Trigger,
        is_new: bool,
        name: &str,
    ) -> Result<Option<DataType>, FerrousDBError> {
        let is_there = match is_new {
            true => trigger.event.has_new(),
            false => trigger.event.has_old(),
        };
        if !is_there {
            return Err(error(format!(
                "A trigger on {} has no {}",
                trigger.event,
                named(is_new, name)
            )));
        }
        let position = (self.0.position(name))
            .ok_or_else(|| FerrousDBError::ColumnNotFound(named(is_new, name)))?;
        let declared = canonical_type(&self.0.schema[position].data_type);
        Ok(match declared {
            Some("INTEGER") => Some(DataType::Integer(1)),
            Some("REAL") => Real::new(1.5).map(DataType::Real),
            Some("BOOLEAN") => Some(DataType::Boolean(true)),
            Some("BLOB") => Some(DataType::Blob(vec![1].into())),
            _ => Some(DataType::Text("1".to_string())),
        })
    }
}

/// Puts the values of a row in the place of `NEW.a` and `OLD.a`. `value` gives
/// that of a column, of the first with `true`.
pub(crate) fn bind_row(
    tokens: Vec<TokenWithLocation>,
    value: &RowValues,
) -> Result<Vec<TokenWithLocation>, FerrousDBError> {
    let is_space = |token: &Token| matches!(token, Token::Whitespace(_));
    let row = |token: &Token| match token {
        Token::Word(word) if word.quote_style.is_none() => {
            let is = |name: &str| word.value.eq_ignore_ascii_case(name);
            match (is("NEW"), is("OLD")) {
                (true, _) => Some(true),
                (_, true) => Some(false),
                _ => None,
            }
        }
        _ => None,
    };
    let mut bound: Vec<TokenWithLocation> = Vec::with_capacity(tokens.len());
    let mut rest = tokens.into_iter().peekable();
    while let Some(token) = rest.next() {
        let Some(is_new) = row(&token.token) else {
            bound.push(token);
            continue;
        };
        // What may be a column of a table called so has another before it.
        let follows = bound.iter().rev().find(|one| !is_space(&one.token));
        let follows_period = follows.is_some_and(|one| one.token == Token::Period);
        let mut between = Vec::new();
        while let Some(space) = rest.next_if(|one| is_space(&one.token)) {
            between.push(space);
        }
        if follows_period || rest.next_if(|one| one.token == Token::Period).is_none() {
            bound.push(token);
            bound.append(&mut between);
            continue;
        }
        while rest.next_if(|one| is_space(&one.token)).is_some() {}
        match rest.next() {
            Some(TokenWithLocation {
                token: Token::Word(column),
                location,
            }) => bound.push(TokenWithLocation {
                token: token_of(value(is_new, &column.value)?.as_ref()),
                location,
            }),
            _ => return Err(error(format!("{} needs a column", named(is_new, "")))),
        }
    }
    Ok(bound)
}

/// Reads the condition of a trigger, with the values of a row.
pub(crate) fn read_condition(text: &str, value: &RowValues) -> Result<Condition, FerrousDBError> {
    let mut condition = parse_tokens(
        text,
        |tokens| bind_row(tokens, value),
        |parser: &mut Parser| {
            let expr = parser.parse_expr().map_err(parser_error)?;
            let next = parser.peek_token();
            if next.token != Token::EOF {
                return Err(error(format!(
                    "Unexpected {} after the condition of a trigger",
                    next.token
                )));
            }
            Condition::from_expr(&expr, &NoNames)
        },
    )?;
    condition.bind(&NoColumns)?;
    Ok(condition)
}

impl Attempt<'_> {
    /// Fires the triggers for the rows that a statement changed.
    pub(crate) fn fire(&mut self, events: Vec<Event>) -> Result<(), FerrousDBError> {
        for event in events {
            let Some(table) = self.db.tables.get(&event.table) else {
                continue;
            };
            let mut triggers: Vec<Trigger> = (self.db.triggers.values())
                .filter(|trigger| trigger.table == event.table && event.fires(trigger, table))
                .filter(|trigger| !self.firing.contains(&trigger.name))
                .cloned()
                .collect();
            triggers.sort_by(|a, b| a.name.cmp(&b.name));
            for trigger in triggers {
                if self.firing.len() == MAX_DEPTH {
                    return Err(FerrousDBError::ConstraintViolation(format!(
                        "Trigger '{}' is fired through more than {MAX_DEPTH} others",
                        trigger.name
                    )));
                }
                self.firing.push(trigger.name.clone());
                let fired = self.fire_one(&trigger, &event);
                self.firing.pop();
                fired.map_err(|err| within(&trigger.name, err))?;
            }
        }
        Ok(())
    }

    fn fire_one(&mut self, trigger: &Trigger, event: &Event) -> Result<(), FerrousDBError> {
        // Only its columns matter, which no statement changes.
        let table = self.db.table(&trigger.table)?;
        let columns = Table::new(table.name.clone(), table.schema.clone());
        let value = |is_new: bool, name: &str| event.value(&columns, is_new, name);
        if let Some(text) = &trigger.condition {
            let condition = read_condition(text, &value)?;
            let nothing = Row {
                id: 0,
                values: Vec::new(),
            };
            if !condition.matches(&nothing)? {
                return Ok(());
            }
        }
        for text in &trigger.body {
            let command = parse_sql_for_row(text, &value)?;
            self.run_inside(command)?;
        }
        Ok(())
    }

    /// Runs a statement of a trigger.
    fn run_inside(&mut self, command: SQLCommand) -> Result<usize, FerrousDBError> {
        match command {
            SQLCommand::InsertInto {
                table,
                columns,
                rows,
            } => {
                let rows = self
                    .db
                    .planned_insert(&table, columns, InsertSource::Values(rows))?;
                self.insert(&table, rows)
            }
            SQLCommand::Update {
                table,
                assignments,
                condition,
            } => match self.db.planned_update(&table, assignments, condition)? {
                Some(planned) => self.update(&table, &planned),
                None => Ok(0),
            },
            SQLCommand::DeleteFrom { table, condition } => {
                match self.db.planned_delete(&table, condition)? {
                    positions if positions.is_empty() => Ok(0),
                    positions => self.delete(&table, positions),
                }
            }
            _ => Err(not_allowed()),
        }
    }
}

fn not_allowed() -> FerrousDBError {
    error("A trigger can only INSERT, UPDATE and DELETE".to_string())
}

/// Says that an error is of a trigger.
fn within(trigger: &str, err: FerrousDBError) -> FerrousDBError {
    let told = |message: String| format!("{message} (in trigger '{trigger}')");
    match err {
        FerrousDBError::ConstraintViolation(message) => {
            FerrousDBError::ConstraintViolation(told(message))
        }
        FerrousDBError::Evaluation(message) => FerrousDBError::Evaluation(told(message)),
        FerrousDBError::ParseError(message) => FerrousDBError::ParseError(told(message)),
        err => err,
    }
}

impl FerrousDB {
    /// Creates a trigger. Fails if what it does makes no sense for the tables
    /// there are.
    pub fn create_trigger(&mut self, trigger: Trigger) -> Result<(), FerrousDBError> {
        self.apply(Scope::Triggers, |db| {
            if trigger.name.is_empty() {
                return Err(error("A trigger needs a name".to_string()));
            }
            if db.triggers.contains_key(&trigger.name) {
                return Err(error(format!("Trigger '{}' already exists", trigger.name)));
            }
            db.check_trigger(&trigger)?;
            db.triggers.insert(trigger.name.clone(), trigger);
            Ok(())
        })
    }

    /// Removes a trigger by its name.
    pub fn drop_trigger(&mut self, name: &str) -> Result<(), FerrousDBError> {
        self.apply(Scope::Triggers, |db| match db.triggers.remove(name) {
            Some(_) => Ok(()),
            None => Err(error(format!("Trigger '{name}' not found"))),
        })
    }

    pub(crate) fn has_triggers_on_insert(&self, table: &str) -> bool {
        let mut triggers = self.triggers.values();
        triggers.any(|one| one.table == table && one.event == TriggerEvent::Insert)
    }

    pub(crate) fn has_triggers_on_delete(&self, table: &str) -> bool {
        let mut triggers = self.triggers.values();
        triggers.any(|one| one.table == table && one.event == TriggerEvent::Delete)
    }

    /// Whether any is fired when the columns at `set` are.
    pub(crate) fn has_triggers_on_update(&self, table: &str, set: &[usize]) -> bool {
        let is_set = |name: &String| {
            let position = self
                .tables
                .get(table)
                .and_then(|table| table.position(name));
            position.is_some_and(|position| set.contains(&position))
        };
        self.triggers.values().any(|one| match &one.event {
            TriggerEvent::Update(columns) => {
                one.table == table && (columns.is_empty() || columns.iter().any(is_set))
            }
            _ => false,
        })
    }

    /// Fails if a trigger makes no sense for the tables there are. It is tried
    /// with values of the types of the columns, on tables without rows.
    fn check_trigger(&self, trigger: &Trigger) -> Result<(), FerrousDBError> {
        let table = self.table(&trigger.table)?;
        if let TriggerEvent::Update(columns) = &trigger.event {
            let mut seen = HashSet::new();
            for column in columns {
                if table.position(column).is_none() {
                    return Err(FerrousDBError::ColumnNotFound(column.clone()));
                }
                if !seen.insert(column) {
                    return Err(error(format!("Column {column} is listed more than once")));
                }
            }
        }
        if trigger.body.is_empty() {
            return Err(error("A trigger needs a statement".to_string()));
        }
        let sample = Sample::of(table);
        let value = |is_new: bool, name: &str| sample.value(trigger, is_new, name);
        if let Some(text) = &trigger.condition {
            read_condition(text, &value)?;
        }
        for text in &trigger.body {
            let tried = parse_sql_for_row(text, &value).and_then(|command| self.try_out(command));
            match tried {
                // What has no value with these may have one with others.
                Ok(()) | Err(FerrousDBError::Evaluation(_)) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    /// Fails if a statement makes no sense for the tables there are.
    fn try_out(&self, command: SQLCommand) -> Result<(), FerrousDBError> {
        let without_rows = |name: &str| -> Result<FerrousDB, FerrousDBError> {
            let table = self.table(name)?;
            let mut db = FerrousDB::in_memory();
            let mut empty = Table::new(table.name.clone(), table.schema.clone());
            empty.constraints.clone_from(&table.constraints);
            db.tables.insert(name.to_string(), empty);
            Ok(db)
        };
        match command {
            SQLCommand::InsertInto {
                table,
                columns,
                rows,
            } => {
                let db = without_rows(&table)?;
                db.planned_insert(&table, columns, InsertSource::Values(rows))
                    .map(|_| ())
            }
            SQLCommand::Update {
                table,
                assignments,
                condition,
            } => {
                let db = without_rows(&table)?;
                let planned = db.planned_update(&table, assignments, condition);
                planned.map(|_| ())
            }
            SQLCommand::DeleteFrom { table, condition } => {
                let db = without_rows(&table)?;
                db.planned_delete(&table, condition).map(|_| ())
            }
            _ => Err(not_allowed()),
        }
    }

    /// Why a trigger cannot be fired, if it cannot.
    pub(crate) fn fault_of_trigger(&self, name: &str) -> Option<FerrousDBError> {
        self.check_trigger(self.triggers.get(name)?).err()
    }

    /// The triggers that can be fired, in order.
    pub(crate) fn sound_triggers(&self) -> Vec<String> {
        let names = self.triggers.keys();
        let names = names.filter(|name| self.fault_of_trigger(name).is_none());
        let mut names: Vec<String> = names.cloned().collect();
        names.sort_unstable();
        names
    }

    /// Fails if one of the triggers cannot be fired. `why` says what that is to
    /// a person, by the name of the trigger.
    pub(crate) fn check_triggers(
        &self,
        triggers: &[String],
        why: impl Fn(&str) -> String,
    ) -> Result<(), FerrousDBError> {
        let broken = (triggers.iter()).find(|name| self.fault_of_trigger(name).is_some());
        match broken {
            Some(trigger) => Err(FerrousDBError::ConstraintViolation(why(trigger))),
            None => Ok(()),
        }
    }

    /// A trigger that is about a table and names one of some columns of it. If
    /// they were called something else, it could mean something else too.
    pub(crate) fn trigger_naming(&self, table: &str, columns: &[&str]) -> Option<String> {
        let about = |trigger: &&Trigger| trigger.targets(self).contains(table);
        let names = |trigger: &&Trigger| {
            let of_event = match &trigger.event {
                TriggerEvent::Update(of) => of.iter().any(|one| columns.contains(&one.as_str())),
                _ => false,
            };
            of_event || columns.iter().any(|column| trigger.names(column))
        };
        let mut found: Vec<&Trigger> = (self.triggers.values())
            .filter(about)
            .filter(names)
            .collect();
        found.sort_by(|a, b| a.name.cmp(&b.name));
        found.first().map(|trigger| trigger.name.clone())
    }
}

fn error(message: String) -> FerrousDBError {
    FerrousDBError::ParseError(message)
}
