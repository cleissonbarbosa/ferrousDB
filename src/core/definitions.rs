//! Creating and dropping indexes, and dropping tables.
//!
//! The indexes of a table are found by the table and column they are on. The
//! name an index is kept under says nothing: `a_b_c` is the name given to the
//! index on `a (b_c)` and also to the one on `a_b (c)`.

use super::{
    db::FerrousDB,
    error_handling::FerrousDBError,
    index::{Index, IndexType},
    table::Constraint,
    undo::{indexes_of, Scope},
};

impl FerrousDB {
    /// Removes a table and its indexes. Fails if another table has a foreign
    /// key to it, whatever the rows of that table.
    pub fn drop_table(&mut self, name: &str) -> Result<(), FerrousDBError> {
        self.apply(Scope::Table(name), |db| {
            if !db.tables.contains_key(name) {
                return Err(FerrousDBError::TableNotFound(name.to_string()));
            }
            if let Some((child, column)) = db.reference_to(name) {
                return Err(FerrousDBError::ConstraintViolation(format!(
                    "Table '{}' cannot be dropped: {}.{} references it",
                    name, child, column
                )));
            }
            db.tables.remove(name);
            db.indexes.retain(|_, index| index.table_name() != name);
            Ok(())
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
        self.apply(Scope::Table(table_name), |db| {
            if index_name.is_empty() {
                return Err(FerrousDBError::ParseError(
                    "An index needs a name".to_string(),
                ));
            }
            if db.indexes.contains_key(index_name) {
                return Err(FerrousDBError::ParseError(format!(
                    "Index '{}' already exists",
                    index_name
                )));
            }
            db.add_index(index_name.to_string(), table_name, column_name, index_type)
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

    /// Creates an index under the name `<table>_<column>` or, if another index
    /// has it, the first free one of `<table>_<column>_2`, `_3` and so on.
    pub(super) fn add_unnamed_index(
        &mut self,
        table_name: &str,
        column_name: &str,
        index_type: IndexType,
    ) -> Result<String, FerrousDBError> {
        let base = format!("{}_{}", table_name, column_name);
        let mut name = base.clone();
        let mut number = 2;
        while self.indexes.contains_key(&name) {
            name = format!("{}_{}", base, number);
            number += 1;
        }
        self.add_index(name.clone(), table_name, column_name, index_type)?;
        Ok(name)
    }

    /// Creates an index under a name that is free. A second index on a column
    /// would have nothing to add to the first, so it is refused.
    fn add_index(
        &mut self,
        index_name: String,
        table_name: &str,
        column_name: &str,
        index_type: IndexType,
    ) -> Result<(), FerrousDBError> {
        let table = self
            .tables
            .get(table_name)
            .ok_or_else(|| FerrousDBError::TableNotFound(table_name.to_string()))?;
        if !table.schema.iter().any(|col| col.name == column_name) {
            return Err(FerrousDBError::ColumnNotFound(column_name.to_string()));
        }
        let existing = indexes_of(self, table_name)
            .find(|(_, index)| index.column_name() == column_name)
            .map(|(name, _)| name);
        if let Some(existing) = existing {
            return Err(FerrousDBError::ParseError(format!(
                "Column {} of table '{}' already has an index, '{}'",
                column_name, table_name, existing
            )));
        }

        let mut index = Index::new(table_name.to_string(), column_name.to_string(), index_type);
        index.rebuild(&table.rows);
        self.indexes.insert(index_name, index);
        Ok(())
    }

    /// A table other than `name` with a foreign key to it, and the column the
    /// key is on.
    fn reference_to(&self, name: &str) -> Option<(&str, &str)> {
        self.tables
            .iter()
            .filter(|(child, _)| *child != name)
            .flat_map(|(child, table)| table.schema.iter().map(move |column| (child, column)))
            .find(|(_, column)| {
                column.constraints.iter().any(|constraint| {
                    matches!(constraint, Constraint::ForeignKey { ref_table, .. } if ref_table == name)
                })
            })
            .map(|(child, column)| (child.as_str(), column.name.as_str()))
    }
}
