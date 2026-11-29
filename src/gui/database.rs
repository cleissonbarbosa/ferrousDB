//! The open database, as held by the application state.

use std::cell::RefCell;
use std::rc::Rc;

use druid::Data;
use ferrous_db::FerrousDB;

/// Handle to the one open database.
///
/// Druid copies the application state once per widget and compares the copies
/// on every event. Copies of a handle share the database, so a copy is cheap,
/// and no copy can go stale and save old contents over newer ones. They are
/// compared by revision, never by contents.
#[derive(Clone)]
pub struct Database {
    shared: Rc<RefCell<Shared>>,
    /// Revision this copy of the state was made at.
    revision: u64,
}

struct Shared {
    db: FerrousDB,
    /// Counts the calls to [`Database::write`] over all copies.
    revision: u64,
}

impl Database {
    pub fn new(db: FerrousDB) -> Self {
        Database {
            shared: Rc::new(RefCell::new(Shared { db, revision: 0 })),
            revision: 0,
        }
    }

    /// Runs `read` on the database. `read` must not use this handle again.
    pub fn read<T>(&self, read: impl FnOnce(&FerrousDB) -> T) -> T {
        read(&self.shared.borrow().db)
    }

    /// Runs `write` on the database and marks this copy as changed, so the
    /// widgets showing it are updated. `write` must not use this handle again.
    pub fn write<T>(&mut self, write: impl FnOnce(&mut FerrousDB) -> T) -> T {
        let mut shared = self.shared.borrow_mut();
        shared.revision += 1;
        self.revision = shared.revision;
        write(&mut shared.db)
    }
}

impl Data for Database {
    fn same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.shared, &other.shared) && self.revision == other.revision
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrous_db::ColumnSchema;

    fn create(db: &mut FerrousDB, name: &str) {
        let columns = vec![ColumnSchema::new("a".to_string(), "INTEGER".to_string())];
        db.create_table(name, columns).unwrap();
    }

    #[test]
    fn copies_share_the_database() {
        let mut first = Database::new(FerrousDB::in_memory());
        let mut second = first.clone();

        first.write(|db| create(db, "from_first"));
        second.write(|db| create(db, "from_second"));

        for handle in [&first, &second] {
            assert!(handle.read(|db| db.tables.contains_key("from_first")));
            assert!(handle.read(|db| db.tables.contains_key("from_second")));
        }
    }

    #[test]
    fn a_write_is_the_only_thing_that_makes_copies_differ() {
        let mut db = Database::new(FerrousDB::in_memory());
        let before = db.clone();
        assert!(db.same(&before));

        db.read(|db| db.tables.len());
        assert!(db.same(&before));

        db.write(|db| create(db, "t"));
        assert!(!db.same(&before));
        assert!(db.same(&db.clone()));
    }

    #[test]
    fn writes_through_different_copies_are_different_revisions() {
        let mut first = Database::new(FerrousDB::in_memory());
        let mut second = first.clone();
        first.write(|db| create(db, "a"));
        second.write(|db| create(db, "b"));
        assert!(!first.same(&second));
    }

    #[test]
    fn separate_databases_are_never_the_same() {
        let first = Database::new(FerrousDB::in_memory());
        let second = Database::new(FerrousDB::in_memory());
        assert!(!first.same(&second));
    }
}
