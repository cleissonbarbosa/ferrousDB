//! Putting the database back as it was when a statement fails.
//!
//! Statements change the database in place and are only checked afterwards,
//! so each one runs inside an [`Attempt`]. The attempt keeps what the
//! statement can change, and not the whole database: copying every row for
//! each row inserted would make loading a table quadratic.

use std::{collections::HashMap, mem};

use super::{
    db::FerrousDB,
    index::Index,
    row::Row,
    table::{ColumnSchema, Table},
    view::View,
};

/// What a statement can change. It must not change anything else.
pub(super) enum Scope<'a> {
    /// Rows added after those the table has, and the indexes of the table.
    NewRows(&'a str),
    /// The rows at these positions, in ascending order, which are either all
    /// changed or all deleted, and the indexes of the table.
    Rows(&'a str, &'a [usize]),
    /// The table and its indexes, including whether they exist.
    Table(&'a str),
    /// The same, with the table maybe under another name, and the columns of
    /// all the other tables.
    Definition {
        table: &'a str,
        renamed: Option<&'a str>,
    },
    /// The views.
    Views,
}

/// A statement being run. Unless it is kept, everything it did is undone when
/// it is dropped, be it because of an error or of a panic.
pub(super) struct Attempt<'a> {
    pub(super) db: &'a mut FerrousDB,
    /// `None` once there is nothing to undo.
    before: Option<Before>,
}

/// What was there before the statement.
enum Before {
    Rows {
        table: String,
        /// How many rows the table had, and the id of the next one.
        count: usize,
        next_id: i64,
        /// The rows that were in place of those that can change.
        rows: Vec<(usize, Row)>,
    },
    Table {
        name: String,
        table: Option<Table>,
        indexes: HashMap<String, Index>,
        /// Another name the table can be under, which none was.
        renamed: Option<String>,
        /// The columns of the other tables, if they can change.
        columns: HashMap<String, Vec<ColumnSchema>>,
    },
    Views(HashMap<String, View>),
}

impl<'a> Attempt<'a> {
    pub(super) fn new(db: &'a mut FerrousDB, scope: Scope<'_>) -> Self {
        let before = match scope {
            Scope::NewRows(table) => Before::rows(db, table, &[]),
            Scope::Rows(table, positions) => Before::rows(db, table, positions),
            Scope::Table(name) => Before::table(db, name, None, HashMap::new()),
            Scope::Definition { table, renamed } => {
                let renamed = renamed.filter(|renamed| !db.tables.contains_key(*renamed));
                let others = db.tables.iter().filter(|(name, _)| *name != table);
                let columns = others
                    .map(|(name, other)| (name.clone(), other.schema.clone()))
                    .collect();
                Before::table(db, table, renamed, columns)
            }
            Scope::Views => Before::Views(db.views.clone()),
        };
        Attempt {
            db,
            before: Some(before),
        }
    }

    /// Whether the statement left anything different from how it was.
    pub(super) fn changed(&self) -> bool {
        match &self.before {
            None => false,
            Some(Before::Views(views)) => self.db.views != *views,
            Some(Before::Rows {
                table, count, rows, ..
            }) => {
                let now = rows_of(self.db, table);
                now.len() != *count
                    || rows
                        .iter()
                        .any(|(position, row)| now.get(*position) != Some(row))
            }
            Some(Before::Table {
                name,
                table,
                indexes,
                renamed,
                columns,
            }) => {
                let is_there = |name: &String| self.db.tables.contains_key(name);
                let now = || indexes_of_either(self.db, name, renamed.as_deref());
                now().count() != indexes.len()
                    || now().any(|(key, index)| indexes.get(key) != Some(index))
                    || self.db.tables.get(name) != table.as_ref()
                    || renamed.as_ref().is_some_and(is_there)
                    || columns.iter().any(|(name, before)| {
                        let other = self.db.tables.get(name);
                        other.map(|other| &other.schema) != Some(before)
                    })
            }
        }
    }

    /// Makes what the statement did final.
    pub(super) fn keep(mut self) {
        self.before = None;
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        match self.before.take() {
            None => {}
            Some(Before::Views(views)) => self.db.views = views,
            Some(Before::Rows {
                table,
                count,
                next_id,
                rows,
            }) => {
                restore_rows(self.db, &table, count, rows);
                if let Some(table) = self.db.tables.get_mut(&table) {
                    table.next_id = next_id;
                }
            }
            Some(Before::Table {
                name,
                table,
                indexes,
                renamed,
                columns,
            }) => {
                self.db
                    .indexes
                    .retain(|_, index| !is_on_either(index, &name, renamed.as_deref()));
                self.db.indexes.extend(indexes);
                if let Some(renamed) = renamed {
                    self.db.tables.remove(&renamed);
                }
                match table {
                    Some(table) => self.db.tables.insert(name, table),
                    None => self.db.tables.remove(&name),
                };
                for (name, columns) in columns {
                    if let Some(other) = self.db.tables.get_mut(&name) {
                        other.schema = columns;
                    }
                }
            }
        }
    }
}

impl Before {
    fn table(
        db: &FerrousDB,
        name: &str,
        renamed: Option<&str>,
        columns: HashMap<String, Vec<ColumnSchema>>,
    ) -> Self {
        Before::Table {
            name: name.to_string(),
            table: db.tables.get(name).cloned(),
            indexes: indexes_of_either(db, name, renamed)
                .map(|(key, index)| (key.clone(), index.clone()))
                .collect(),
            renamed: renamed.map(String::from),
            columns,
        }
    }

    fn rows(db: &FerrousDB, table: &str, positions: &[usize]) -> Self {
        let now = rows_of(db, table);
        Before::Rows {
            table: table.to_string(),
            count: now.len(),
            next_id: db.tables.get(table).map_or(1, |table| table.next_id),
            rows: positions
                .iter()
                .filter_map(|&position| Some((position, now.get(position)?.clone())))
                .collect(),
        }
    }
}

/// Puts back `rows` at the positions they had, in a table that had `count`
/// rows.
fn restore_rows(db: &mut FerrousDB, name: &str, count: usize, rows: Vec<(usize, Row)>) {
    let Some(table) = db.tables.get_mut(name) else {
        return;
    };
    let indexes = db
        .indexes
        .values_mut()
        .filter(|index| index.table_name() == name);

    if table.rows.len() > count {
        for index in indexes {
            let Some(column) = table.position(index.column_name()) else {
                continue;
            };
            // From the last row, so that the list of the rows of a value only
            // ever loses its end.
            for (position, row) in table.rows.iter().enumerate().skip(count).rev() {
                if let Some(value) = row.get(column) {
                    index.remove(value, position);
                }
            }
        }
        table.rows.truncate(count);
        return;
    }

    if table.rows.len() < count {
        let mut left = mem::take(&mut table.rows).into_iter();
        for (position, row) in rows {
            let before = position.saturating_sub(table.rows.len());
            table.rows.extend(left.by_ref().take(before));
            table.rows.push(row);
        }
        table.rows.extend(left);
    } else {
        for (position, row) in rows {
            table.rows[position] = row;
        }
    }
    for index in indexes {
        index.rebuild(table);
    }
}

fn rows_of<'a>(db: &'a FerrousDB, table: &str) -> &'a [Row] {
    db.tables.get(table).map_or(&[], |table| &table.rows)
}

/// The indexes of `table`, with the names they have.
pub(super) fn indexes_of<'a>(
    db: &'a FerrousDB,
    table: &'a str,
) -> impl Iterator<Item = (&'a String, &'a Index)> {
    db.indexes
        .iter()
        .filter(move |(_, index)| index.table_name() == table)
}

fn is_on_either(index: &Index, table: &str, renamed: Option<&str>) -> bool {
    index.table_name() == table || Some(index.table_name()) == renamed
}

/// The indexes of `table`, under any of its names.
fn indexes_of_either<'a>(
    db: &'a FerrousDB,
    table: &'a str,
    renamed: Option<&'a str>,
) -> impl Iterator<Item = (&'a String, &'a Index)> {
    db.indexes
        .iter()
        .filter(move |(_, index)| is_on_either(index, table, renamed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DataType, FerrousDBError, IndexType};
    use std::panic::{catch_unwind, AssertUnwindSafe};

    /// Tables `t` and `other`, with the same ten rows and an index on `n`.
    fn db() -> FerrousDB {
        let mut db = FerrousDB::in_memory();
        for table in ["t", "other"] {
            db.execute_sql(&format!("CREATE TABLE {} (n INT, s TEXT)", table))
                .unwrap();
            db.create_index(table, "n", IndexType::BTree).unwrap();
            for n in 0..10 {
                db.execute_sql(&format!("INSERT INTO {} VALUES ({}, 'x')", table, n % 3))
                    .unwrap();
            }
        }
        db
    }

    fn row(id: i64, n: i64) -> Row {
        Row {
            id,
            values: vec![Some(DataType::Integer(n)), None],
        }
    }

    /// Runs a change that fails after it was made, by an error and by a panic,
    /// and checks that it left nothing behind.
    fn undone(scope: impl Fn() -> Scope<'static>, change: impl Fn(&mut FerrousDB)) {
        let mut db = db();
        let before = db.clone();

        let result: Result<(), _> = db.apply(scope(), |db| {
            change(db);
            assert!(*db != before, "the change changes nothing");
            Err(FerrousDBError::RecoveryError("failed".to_string()))
        });
        assert!(matches!(result, Err(FerrousDBError::RecoveryError(_))));
        assert!(db == before, "after an error");

        let panicked = catch_unwind(AssertUnwindSafe(|| {
            db.apply(scope(), |db| -> Result<(), FerrousDBError> {
                change(db);
                panic!("on purpose");
            })
        }));
        assert!(panicked.is_err());
        assert!(db == before, "after a panic");
    }

    #[test]
    fn new_rows_are_taken_back_with_their_index_entries() {
        undone(
            || Scope::NewRows("t"),
            |db| {
                let rows = &mut db.tables.get_mut("t").unwrap().rows;
                let index = db.indexes.get_mut("t_n").unwrap();
                for n in [1, 7, 1] {
                    index.insert(DataType::Integer(n), rows.len());
                    rows.push(row(rows.len() as i64 + 1, n));
                }
            },
        );
        // The rows alone, when they are refused before they are indexed.
        undone(
            || Scope::NewRows("t"),
            |db| db.tables.get_mut("t").unwrap().rows.push(row(11, 1)),
        );
    }

    #[test]
    fn changed_rows_get_their_values_back() {
        undone(
            || Scope::Rows("t", &[0, 4, 9]),
            |db| {
                let table = db.tables.get_mut("t").unwrap();
                table.rows[0] = row(1, 2);
                table.rows[4] = row(5, 50);
                table.rows[9].values.fill(None);
                db.indexes.get_mut("t_n").unwrap().rebuild(table);
            },
        );
    }

    #[test]
    fn deleted_rows_go_back_to_where_they_were() {
        for positions in [
            &[0][..],
            &[9],
            &[0, 1, 2],
            &[0, 3, 4, 9],
            &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9],
        ] {
            undone(
                move || Scope::Rows("t", positions),
                |db| {
                    let table = db.tables.get_mut("t").unwrap();
                    for &position in positions.iter().rev() {
                        table.rows.remove(position);
                    }
                    let index = db.indexes.get_mut("t_n").unwrap();
                    index.rebuild(table);
                },
            );
        }
    }

    #[test]
    fn a_table_comes_back_or_goes_away_with_its_indexes() {
        undone(
            || Scope::Table("t"),
            |db| {
                db.tables.remove("t");
                db.indexes.remove("t_n");
            },
        );
        undone(
            || Scope::Table("new"),
            |db| {
                let mut table = db.tables["t"].clone();
                table.name = "new".to_string();
                db.tables.insert("new".to_string(), table);
                let index = Index::new("new".to_string(), "n".to_string(), IndexType::Hash);
                db.indexes.insert("new_n".to_string(), index);
            },
        );
        undone(
            || Scope::Table("t"),
            |db| {
                let mut index = Index::new("t".to_string(), "s".to_string(), IndexType::Hash);
                index.rebuild(&db.tables["t"]);
                db.indexes.insert("another".to_string(), index);
            },
        );
    }

    #[test]
    fn a_renamed_table_gets_its_name_back() {
        let scope = || Scope::Definition {
            table: "t",
            renamed: Some("new"),
        };
        let rename = |db: &mut FerrousDB| {
            let mut table = db.tables.remove("t").unwrap();
            table.name = "new".to_string();
            table.schema.pop();
            db.tables.insert("new".to_string(), table);
            let mut index = db.indexes.remove("t_n").unwrap();
            index.rename("new", "m");
            db.indexes.insert("t_n".to_string(), index);
            db.tables.get_mut("other").unwrap().schema.clear();
        };
        undone(scope, rename);
        // The name of another table is not its to take back.
        undone(
            || Scope::Definition {
                table: "t",
                renamed: Some("other"),
            },
            |db| {
                db.tables.get_mut("t").unwrap().schema.pop();
                db.tables.get_mut("other").unwrap().schema.pop();
            },
        );
        undone(scope, |db| {
            db.tables.get_mut("other").unwrap().schema.clear();
        });
    }

    #[test]
    fn a_change_is_told_from_none() {
        let mut db = db();
        for scope in [
            Scope::NewRows("t"),
            Scope::Rows("t", &[0, 9]),
            Scope::Table("t"),
            Scope::Table("missing"),
            Scope::NewRows("missing"),
            Scope::Definition {
                table: "t",
                renamed: Some("new"),
            },
            Scope::Definition {
                table: "t",
                renamed: Some("other"),
            },
        ] {
            assert!(!Attempt::new(&mut db, scope).changed());
        }

        let changed = |scope, change: fn(&mut FerrousDB)| {
            let mut db = self::db();
            let attempt = Attempt::new(&mut db, scope);
            change(attempt.db);
            attempt.changed()
        };
        fn rows(db: &mut FerrousDB) -> &mut Vec<Row> {
            &mut db.tables.get_mut("t").unwrap().rows
        }
        assert!(changed(Scope::NewRows("t"), |db| rows(db).push(row(11, 1))));
        assert!(changed(Scope::Rows("t", &[9]), |db| rows(db)[9] = row(10, 1)));
        assert!(changed(Scope::Rows("t", &[0]), |db| {
            rows(db).remove(0);
        }));
        assert!(changed(Scope::Table("t"), |db| {
            db.indexes.remove("t_n");
        }));
        assert!(changed(Scope::Table("t"), |db| {
            db.tables.remove("t");
        }));
        let definition = || Scope::Definition {
            table: "t",
            renamed: Some("new"),
        };
        assert!(changed(definition(), |db| {
            let other = db.tables["other"].clone();
            db.tables.insert("new".to_string(), other);
        }));
        assert!(changed(definition(), |db| {
            db.tables.get_mut("other").unwrap().schema.clear();
        }));
        assert!(changed(definition(), |db| {
            db.indexes.get_mut("t_n").unwrap().rename("new", "n");
        }));
    }
}
