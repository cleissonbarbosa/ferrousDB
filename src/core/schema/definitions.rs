//! Creating and dropping indexes, and dropping tables.
//!
//! The indexes of a table are found by the table and what they are on. The
//! name an index is kept under says nothing: `a_b_c` is the name given to the
//! index on `a (b_c)` and also to the ones on `a_b (c)` and `a (b, c)`.

use crate::core::{
    changes::placed,
    constraints::check_unique_index,
    db::FerrousDB,
    error_handling::FerrousDBError,
    index::{Index, IndexKey, IndexType, IndexedValue, Reader},
    undo::{indexes_of, Scope},
};

impl FerrousDB {
    /// Removes a table and its indexes. Fails if another table has a foreign
    /// key to it, whatever the rows of that table, or if a view uses it.
    pub fn drop_table(&mut self, name: &str) -> Result<(), FerrousDBError> {
        self.apply(Scope::Table(name), |db| {
            db.table(name)?;
            let views = db.readable_views();
            let triggers = db.sound_triggers();
            if let Some((child, column)) = db.reference_to(name) {
                return Err(FerrousDBError::ConstraintViolation(format!(
                    "Table '{}' cannot be dropped: {}.{} references it",
                    name, child, column
                )));
            }
            db.tables.remove(name);
            db.indexes.retain(|_, index| index.table_name() != name);
            db.triggers.retain(|_, trigger| trigger.table != name);
            let left = triggers.into_iter();
            let left: Vec<String> = left.filter(|one| db.triggers.contains_key(one)).collect();
            db.check_triggers(&left, |trigger| {
                format!("Table '{name}' cannot be dropped: trigger '{trigger}' uses it")
            })?;
            db.check_views(&views, |view| {
                format!("Table '{name}' cannot be dropped: view '{view}' uses it")
            })
        })
    }

    /// Creates an index under a name of its own, where
    /// [`FerrousDB::create_index`] picks one.
    pub fn create_named_index(
        &mut self,
        index_name: &str,
        table_name: &str,
        column_name: &str,
        index_type: IndexType,
    ) -> Result<(), FerrousDBError> {
        let column = IndexKey::column(column_name);
        let index = Index::on(table_name.to_string(), vec![column], None, index_type);
        self.create_index_on(Some(index_name.to_string()), index)
            .map(|_| ())
    }

    /// Creates an index, whatever it is on and without any rows in it, under a
    /// name or, without one, under one that is picked. Returns the name.
    pub fn create_index_on(
        &mut self,
        name: Option<String>,
        index: Index,
    ) -> Result<String, FerrousDBError> {
        let table_name = index.table_name().to_string();
        self.apply(Scope::Table(&table_name), |db| {
            let name = match name {
                Some(name) if name.is_empty() => {
                    return Err(FerrousDBError::ParseError(
                        "An index needs a name".to_string(),
                    ))
                }
                Some(name) if db.indexes.contains_key(&name) => {
                    return Err(FerrousDBError::ParseError(format!(
                        "Index '{name}' already exists"
                    )))
                }
                Some(name) => name,
                None => db.free_index_name(&index)?,
            };
            db.add_index(name.clone(), index)?;
            Ok(name)
        })
    }

    /// Removes an index by its name. The rows are left alone.
    pub fn drop_index(&mut self, index_name: &str) -> Result<(), FerrousDBError> {
        let table_name = match self.indexes.get(index_name) {
            Some(index) => index.table_name().to_string(),
            None => return Err(FerrousDBError::IndexNotFound(index_name.to_string())),
        };
        self.apply(Scope::Table(&table_name), |db| {
            db.indexes.remove(index_name);
            Ok(())
        })
    }

    /// The name `<table>_<column>`, with all the columns that an index is on,
    /// or if another index has it, the first free one of
    /// `<table>_<column>_2`, `_3` and so on.
    fn free_index_name(&self, index: &Index) -> Result<String, FerrousDBError> {
        let mut base = index.table_name().to_string();
        for key in index.keys() {
            match &key.on {
                IndexedValue::Column(name) => base = format!("{base}_{name}"),
                IndexedValue::Expression(_) => {
                    return Err(FerrousDBError::ParseError(
                        "An index on an expression needs a name".to_string(),
                    ))
                }
            }
        }
        let mut name = base.clone();
        let mut number = 2;
        while self.indexes.contains_key(&name) {
            name = format!("{}_{}", base, number);
            number += 1;
        }
        Ok(name)
    }

    /// Creates an index under a name that is free. A second one on the same
    /// would have nothing to add to the first, so it is refused, unless it is
    /// unique and the first is not.
    fn add_index(&mut self, index_name: String, index: Index) -> Result<(), FerrousDBError> {
        let table = self.table(index.table_name())?;
        if index.keys().is_empty() {
            return Err(FerrousDBError::ParseError(
                "An index needs a column".to_string(),
            ));
        }
        for (at, key) in index.keys().iter().enumerate() {
            if index.keys()[..at].iter().any(|other| other.on == key.on) {
                return Err(FerrousDBError::ParseError(format!(
                    "An index on {} more than once",
                    key.to_sql()
                )));
            }
        }
        let mut index = index.emptied();
        // Before anything else is told of it.
        Reader::of(&index, table)?;
        let is_enough = |other: &Index| {
            other.keys() == index.keys()
                && other.condition() == index.condition()
                && (other.is_unique() || !index.is_unique())
        };
        let existing = indexes_of(self, index.table_name())
            .find(|(_, other)| is_enough(other))
            .map(|(name, _)| name);
        if let Some(existing) = existing {
            return Err(FerrousDBError::ParseError(match index.column_name() {
                Some(column) => format!(
                    "Column {column} of table '{}' already has an index, '{existing}'",
                    index.table_name()
                ),
                None => format!(
                    "Table '{}' already has an index on {}, '{existing}'",
                    index.table_name(),
                    index.on_sql()
                ),
            }));
        }
        placed(&index_name, index.try_rebuild(table))?;
        check_unique_index(&index_name, &index)?;
        self.indexes.insert(index_name, index);
        Ok(())
    }

    /// A table other than `name` with a foreign key to it, and the column the
    /// key is on. Of several, the first by name: an error says the same each
    /// time.
    fn reference_to(&self, name: &str) -> Option<(&str, &str)> {
        let tables = self.tables.iter().filter(|(child, _)| *child != name);
        let references = tables.filter_map(|(child, table)| {
            let key = table.foreign_keys().find(|key| key.to.table == name)?;
            Some((child.as_str(), key.column))
        });
        references.min_by_key(|(child, _)| *child)
    }
}
