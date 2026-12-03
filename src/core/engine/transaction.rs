//! Transactions: changes that stay in memory until a COMMIT writes all of
//! them at once or a ROLLBACK gives them up.
//!
//! Nothing is written between BEGIN and COMMIT, so a process that dies in
//! between leaves the file as it was at BEGIN, and so does one that drops the
//! database. COMMIT writes the file once, whatever the number of statements,
//! which is also why a transaction is the way to load many rows.
//!
//! Each savepoint keeps a snapshot of the full contents in memory. A savepoint
//! that opens a transaction shares its snapshot with the transaction itself.
//! Releasing that savepoint commits the transaction.

use std::{collections::HashMap, sync::Arc};

use crate::core::{
    db::FerrousDB, error_handling::FerrousDBError, index::Index, table::Table, trigger::Trigger,
    view::View,
};

/// A transaction that is open. It is not part of the saved data.
#[derive(Debug)]
pub(crate) struct Transaction {
    /// What ROLLBACK puts back. Shared, because the database is copied.
    before: Arc<Contents>,
    origin: Origin,
    savepoints: Vec<Savepoint>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Origin {
    Begin,
    Scoped,
    Savepoint,
}

#[derive(Clone, Debug)]
struct Savepoint {
    name: String,
    before: Arc<Contents>,
}

impl Transaction {
    fn new(before: Arc<Contents>, origin: Origin) -> Self {
        Self {
            before,
            origin,
            savepoints: Vec::new(),
        }
    }
}

impl PartialEq for Savepoint {
    fn eq(&self, other: &Self) -> bool {
        self.name.eq_ignore_ascii_case(&other.name)
            && (Arc::ptr_eq(&self.before, &other.before) || self.before == other.before)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Contents {
    tables: HashMap<String, Table>,
    indexes: HashMap<String, Index>,
    views: HashMap<String, View>,
    triggers: HashMap<String, Trigger>,
}

impl Contents {
    fn of(db: &FerrousDB) -> Self {
        Self {
            tables: db.tables.clone(),
            indexes: db.indexes.clone(),
            views: db.views.clone(),
            triggers: db.triggers.clone(),
        }
    }

    fn restore(self, db: &mut FerrousDB) {
        db.tables = self.tables;
        db.indexes = self.indexes;
        db.views = self.views;
        db.triggers = self.triggers;
    }
}

/// The function that ends the transaction of a database does not see the
/// copies of it, so those have one that is ended as any other.
impl Clone for Transaction {
    fn clone(&self) -> Self {
        Transaction {
            before: Arc::clone(&self.before),
            origin: match self.origin {
                Origin::Scoped => Origin::Begin,
                origin => origin,
            },
            savepoints: self.savepoints.clone(),
        }
    }
}

/// Compare what rollback and release would do. The scope of a closure is
/// ignored so that a database and its clone compare equal inside the closure.
impl PartialEq for Transaction {
    fn eq(&self, other: &Self) -> bool {
        (self.origin == Origin::Savepoint) == (other.origin == Origin::Savepoint)
            && (Arc::ptr_eq(&self.before, &other.before) || self.before == other.before)
            && self.savepoints == other.savepoints
    }
}

impl FerrousDB {
    /// Opens a transaction. Until it ends, changes are seen through this
    /// database but not written to its file.
    ///
    /// A statement that fails undoes only itself; the transaction goes on. A
    /// copy of the database has the transaction open too, as one of its own.
    /// Dropping the database is the same as [`FerrousDB::rollback`].
    ///
    /// Fails if a transaction is already open.
    pub fn begin(&mut self) -> Result<(), FerrousDBError> {
        self.start(Origin::Begin)
    }

    /// Writes every change in the open transaction to the file, all or none,
    /// and ends the transaction.
    ///
    /// If they cannot be written, nothing changes: the transaction stays open,
    /// with its changes, and can be committed again or rolled back.
    pub fn commit(&mut self) -> Result<(), FerrousDBError> {
        self.check_can_end("COMMIT")?;
        self.write_changes()
    }

    /// Restores the state before the transaction opened and ends it.
    pub fn rollback(&mut self) -> Result<(), FerrousDBError> {
        self.check_can_end("ROLLBACK")?;
        self.give_up_changes();
        Ok(())
    }

    /// Whether a transaction is open.
    pub fn in_transaction(&self) -> bool {
        self.transaction.is_some()
    }

    /// Runs `work` in a transaction, which is committed if it succeeds. If it
    /// fails or panics, or if its changes cannot be written, the database goes
    /// back to how it was before.
    ///
    /// `work` cannot end the transaction by itself: it returns an error to
    /// have it rolled back. It can use SQL savepoints within the transaction.
    pub fn transaction<T>(
        &mut self,
        work: impl FnOnce(&mut FerrousDB) -> Result<T, FerrousDBError>,
    ) -> Result<T, FerrousDBError> {
        self.start(Origin::Scoped)?;
        let scope = RollbackOnDrop(self);
        let result = work(scope.0)?;
        scope.0.write_changes()?;
        Ok(result)
    }

    pub(crate) fn savepoint(&mut self, name: String) {
        let before = Arc::new(Contents::of(self));
        let transaction = self
            .transaction
            .get_or_insert_with(|| Transaction::new(Arc::clone(&before), Origin::Savepoint));
        transaction.savepoints.push(Savepoint { name, before });
    }

    pub(crate) fn rollback_to(&mut self, name: &str) -> Result<(), FerrousDBError> {
        let (transaction, at) = self.find_savepoint(name)?;
        let before = Contents::clone(&transaction.savepoints[at].before);
        transaction.savepoints.truncate(at + 1);
        before.restore(self);
        Ok(())
    }

    pub(crate) fn release(&mut self, name: &str) -> Result<(), FerrousDBError> {
        let (transaction, at) = self.find_savepoint(name)?;
        if at == 0 && transaction.origin == Origin::Savepoint {
            // Keep every savepoint until the commit succeeds, so it can be retried.
            self.write_changes()
        } else {
            transaction.savepoints.truncate(at);
            Ok(())
        }
    }

    fn find_savepoint(&mut self, name: &str) -> Result<(&mut Transaction, usize), FerrousDBError> {
        let missing = || error(&format!("No such savepoint: {name}"));
        let transaction = self.transaction.as_mut().ok_or_else(missing)?;
        let at = transaction
            .savepoints
            .iter()
            .rposition(|savepoint| savepoint.name.eq_ignore_ascii_case(name))
            .ok_or_else(missing)?;
        Ok((transaction, at))
    }

    fn start(&mut self, origin: Origin) -> Result<(), FerrousDBError> {
        if self.in_transaction() {
            return Err(error("A transaction is already open"));
        }
        self.transaction = Some(Transaction::new(Arc::new(Contents::of(self)), origin));
        Ok(())
    }

    fn check_can_end(&self, statement: &str) -> Result<(), FerrousDBError> {
        match &self.transaction {
            None => Err(error(&format!("There is no transaction to {}", statement))),
            Some(transaction) if transaction.origin == Origin::Scoped => Err(error(&format!(
                "{} cannot end a transaction begun by FerrousDB::transaction",
                statement
            ))),
            Some(_) => Ok(()),
        }
    }

    /// Saves the database and ends the transaction, or changes nothing.
    fn write_changes(&mut self) -> Result<(), FerrousDBError> {
        let Some(Transaction { before, .. }) = &self.transaction else {
            return Err(error("There is no transaction to COMMIT"));
        };
        let is_same = self.tables == before.tables
            && self.indexes == before.indexes
            && self.views == before.views
            && self.triggers == before.triggers;
        if !is_same {
            self.save()?;
        }
        self.transaction = None;
        Ok(())
    }

    /// Ends the transaction without saving, if there is one.
    fn give_up_changes(&mut self) {
        if let Some(transaction) = self.transaction.take() {
            let Transaction {
                before, savepoints, ..
            } = transaction;
            drop(savepoints);
            Arc::unwrap_or_clone(before).restore(self);
        }
    }
}

/// Rolls the database back, unless its transaction was committed.
struct RollbackOnDrop<'a>(&'a mut FerrousDB);

impl Drop for RollbackOnDrop<'_> {
    fn drop(&mut self) {
        self.0.give_up_changes();
    }
}

fn error(message: &str) -> FerrousDBError {
    FerrousDBError::ParseError(message.to_string())
}
