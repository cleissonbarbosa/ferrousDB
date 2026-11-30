//! Transactions: changes that stay in memory until a COMMIT writes all of
//! them at once or a ROLLBACK gives them up.
//!
//! Nothing is written between BEGIN and COMMIT, so a process that dies in
//! between leaves the file as it was at BEGIN, and so does one that drops the
//! database. COMMIT writes the file once, whatever the number of statements,
//! which is also why a transaction is the way to load many rows.

use std::{collections::HashMap, sync::Arc};

use super::{
    db::FerrousDB, error_handling::FerrousDBError, index::Index, table::Table, trigger::Trigger,
    view::View,
};

/// A transaction that is open. It is not part of the saved data.
#[derive(Debug)]
pub(super) struct Transaction {
    /// What ROLLBACK puts back. Shared, because the database is copied.
    before: Arc<Contents>,
    /// Begun by [`FerrousDB::transaction`], the only one that can end it.
    scoped: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct Contents {
    tables: HashMap<String, Table>,
    indexes: HashMap<String, Index>,
    views: HashMap<String, View>,
    triggers: HashMap<String, Trigger>,
}

/// The function that ends the transaction of a database does not see the
/// copies of it, so those have one that is ended as any other.
impl Clone for Transaction {
    fn clone(&self) -> Self {
        Transaction {
            before: Arc::clone(&self.before),
            scoped: false,
        }
    }
}

/// Two databases are only equal if rolling them back leaves them equal too.
impl PartialEq for Transaction {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.before, &other.before) || self.before == other.before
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
        self.start(false)
    }

    /// Writes every change made since [`FerrousDB::begin`] to the file, all or
    /// none, and ends the transaction.
    ///
    /// If they cannot be written, nothing changes: the transaction stays open,
    /// with its changes, and can be committed again or rolled back.
    pub fn commit(&mut self) -> Result<(), FerrousDBError> {
        self.check_can_end("COMMIT")?;
        self.write_changes()
    }

    /// Puts the database back as it was at [`FerrousDB::begin`] and ends the
    /// transaction.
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
    /// have it rolled back.
    pub fn transaction<T>(
        &mut self,
        work: impl FnOnce(&mut FerrousDB) -> Result<T, FerrousDBError>,
    ) -> Result<T, FerrousDBError> {
        self.start(true)?;
        let scope = RollbackOnDrop(self);
        let result = work(scope.0)?;
        scope.0.write_changes()?;
        Ok(result)
    }

    fn start(&mut self, scoped: bool) -> Result<(), FerrousDBError> {
        if self.in_transaction() {
            return Err(error("A transaction is already open"));
        }
        self.transaction = Some(Transaction {
            before: Arc::new(Contents {
                tables: self.tables.clone(),
                indexes: self.indexes.clone(),
                views: self.views.clone(),
                triggers: self.triggers.clone(),
            }),
            scoped,
        });
        Ok(())
    }

    fn check_can_end(&self, statement: &str) -> Result<(), FerrousDBError> {
        match &self.transaction {
            None => Err(error(&format!("There is no transaction to {}", statement))),
            Some(transaction) if transaction.scoped => Err(error(&format!(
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
            let before = Arc::unwrap_or_clone(transaction.before);
            self.tables = before.tables;
            self.indexes = before.indexes;
            self.views = before.views;
            self.triggers = before.triggers;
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
