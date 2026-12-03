//! Putting the database back as it was when a statement fails.
//!
//! Statements change the database in place and are only checked afterwards,
//! so each one runs inside an [`Attempt`]. The attempt keeps what the
//! statement can change, and not the whole database: copying every row for
//! each row inserted would make loading a table quadratic.

use std::{collections::HashMap, mem};

use crate::core::{
    db::FerrousDB,
    index::{Index, Reader},
    row::Row,
    table::{ColumnSchema, Table, TableConstraint},
    trigger::Trigger,
    view::View,
};

/// What a statement can change. It must not change anything else.
pub(crate) enum Scope<'a> {
    /// Rows added after those the table has, and the indexes of the table.
    NewRows(&'a str),
    /// The rows at these positions, in ascending order, which are either all
    /// changed or all deleted, and the indexes of the table.
    Rows(&'a str, &'a [usize]),
    /// The table and its indexes, including whether they exist.
    Table(&'a str),
    /// The same, with the table maybe under another name, and the columns and
    /// constraints of all the other tables.
    Definition {
        table: &'a str,
        renamed: Option<&'a str>,
    },
    /// The views.
    Views,
    /// The triggers.
    Triggers,
}

/// A statement being run. Unless it is kept, everything it did is undone when
/// it is dropped, be it because of an error or of a panic.
///
/// A statement can change rows in several steps, such as those of the rows that
/// point to the ones it deletes and those of the triggers. Each of them says
/// what it is about to change, and they are undone from the last to the first.
pub(crate) struct Attempt<'a> {
    pub(crate) db: &'a mut FerrousDB,
    /// What was there before each step.
    before: Vec<Before>,
    /// The triggers whose statements are being run, each inside the one before.
    pub(crate) firing: Vec<String>,
}

/// What was there before a step.
enum Before {
    Rows {
        table: String,
        /// How many rows the table had, and the id of the next one.
        count: usize,
        next_id: i64,
        /// The rows that were in place of those that can change.
        rows: Vec<(usize, Row)>,
    },
    Table(Box<TableBefore>),
    Views(HashMap<String, View>),
    Triggers(HashMap<String, Trigger>),
}

struct TableBefore {
    name: String,
    table: Option<Table>,
    indexes: HashMap<String, Index>,
    triggers: HashMap<String, Trigger>,
    /// Another name the table can be under, which none was.
    renamed: Option<String>,
    /// The columns and the constraints of the other tables, if they can change.
    others: HashMap<String, Definition>,
}

type Definition = (Vec<ColumnSchema>, Vec<TableConstraint>);

impl<'a> Attempt<'a> {
    pub(crate) fn new(db: &'a mut FerrousDB) -> Self {
        Attempt {
            db,
            before: Vec::new(),
            firing: Vec::new(),
        }
    }

    /// Keeps what a step that is about to be made can change.
    pub(crate) fn about_to_change(&mut self, scope: Scope<'_>) {
        let before = Before::of(self.db, scope);
        self.before.push(before);
    }

    /// Whether the statement left anything different from how it was. It can
    /// be that it did not, when a step takes back what another did.
    pub(crate) fn changed(&self) -> bool {
        self.before.iter().any(|before| before.changed(self.db))
    }

    /// Makes what the statement did final.
    pub(crate) fn keep(mut self) {
        self.before.clear();
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        while let Some(before) = self.before.pop() {
            before.restore(self.db);
        }
    }
}

impl Before {
    fn of(db: &FerrousDB, scope: Scope<'_>) -> Self {
        match scope {
            Scope::NewRows(table) => Before::rows(db, table, &[]),
            Scope::Rows(table, positions) => Before::rows(db, table, positions),
            Scope::Table(name) => Before::table(db, name, None, HashMap::new()),
            Scope::Definition { table, renamed } => {
                let renamed = renamed.filter(|renamed| !db.tables.contains_key(*renamed));
                let others = db.tables.iter().filter(|(name, _)| *name != table);
                let definition = |other: &Table| (other.schema.clone(), other.constraints.clone());
                let others = others.map(|(name, other)| (name.clone(), definition(other)));
                Before::table(db, table, renamed, others.collect())
            }
            Scope::Views => Before::Views(db.views.clone()),
            Scope::Triggers => Before::Triggers(db.triggers.clone()),
        }
    }

    /// Whether anything is different now.
    fn changed(&self, db: &FerrousDB) -> bool {
        match self {
            Before::Views(views) => db.views != *views,
            Before::Triggers(triggers) => db.triggers != *triggers,
            Before::Rows {
                table, count, rows, ..
            } => {
                let now = rows_of(db, table);
                now.len() != *count
                    || rows
                        .iter()
                        .any(|(position, row)| now.get(*position) != Some(row))
            }
            Before::Table(before) => {
                let TableBefore {
                    name,
                    table,
                    indexes,
                    triggers,
                    renamed,
                    others,
                } = &**before;
                let is_there = |name: &String| db.tables.contains_key(name);
                let now = || indexes_of_either(db, name, renamed.as_deref());
                now().count() != indexes.len()
                    || now().any(|(key, index)| indexes.get(key) != Some(index))
                    || triggers_of(db, name) != *triggers
                    || db.tables.get(name) != table.as_ref()
                    || renamed.as_ref().is_some_and(is_there)
                    || others.iter().any(|(name, (schema, constraints))| {
                        let other = db.tables.get(name);
                        !other.is_some_and(|other| {
                            other.schema == *schema && other.constraints == *constraints
                        })
                    })
            }
        }
    }

    /// Puts back what was there.
    fn restore(self, db: &mut FerrousDB) {
        match self {
            Before::Views(views) => db.views = views,
            Before::Triggers(triggers) => db.triggers = triggers,
            Before::Rows {
                table,
                count,
                next_id,
                rows,
            } => {
                restore_rows(db, &table, count, rows);
                if let Some(table) = db.tables.get_mut(&table) {
                    table.next_id = next_id;
                }
            }
            Before::Table(before) => {
                let TableBefore {
                    name,
                    table,
                    indexes,
                    triggers,
                    renamed,
                    others,
                } = *before;
                db.indexes
                    .retain(|_, index| !is_on_either(index, &name, renamed.as_deref()));
                db.indexes.extend(indexes);
                db.triggers.retain(|_, trigger| trigger.table != name);
                db.triggers.extend(triggers);
                if let Some(renamed) = renamed {
                    db.tables.remove(&renamed);
                }
                match table {
                    Some(table) => db.tables.insert(name, table),
                    None => db.tables.remove(&name),
                };
                for (name, (schema, constraints)) in others {
                    if let Some(other) = db.tables.get_mut(&name) {
                        other.schema = schema;
                        other.constraints = constraints;
                    }
                }
            }
        }
    }

    fn table(
        db: &FerrousDB,
        name: &str,
        renamed: Option<&str>,
        others: HashMap<String, Definition>,
    ) -> Self {
        Before::Table(Box::new(TableBefore {
            name: name.to_string(),
            table: db.tables.get(name).cloned(),
            indexes: indexes_of_either(db, name, renamed)
                .map(|(key, index)| (key.clone(), index.clone()))
                .collect(),
            triggers: triggers_of(db, name),
            renamed: renamed.map(String::from),
            others,
        }))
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
        table.keys.truncated(&table.rows, count);
        for index in indexes {
            let Ok(reader) = Reader::of(index, table) else {
                continue;
            };
            // From the last row, so that the list of the rows of a value only
            // ever loses its end.
            for (position, row) in table.rows.iter().enumerate().skip(count).rev() {
                // One that has no place never got one.
                if let Ok(Some(place)) = reader.place(row) {
                    index.take(&place, position);
                }
            }
        }
        table.rows.truncate(count);
        return;
    }

    if table.rows.len() < count {
        let positions: Vec<usize> = rows.iter().map(|(position, _)| *position).collect();
        let mut left = mem::take(&mut table.rows).into_iter();
        for (position, row) in rows {
            let before = position.saturating_sub(table.rows.len());
            table.rows.extend(left.by_ref().take(before));
            table.rows.push(row);
        }
        table.rows.extend(left);
        table.keys.put_back(&table.rows, &positions);
    } else {
        let all: Vec<usize> = (0..table.schema.len()).collect();
        let keys = table.keys.moving(&all);
        // From the last, so that rows that were all given one value leave its
        // list from its end.
        for (position, row) in rows.into_iter().rev() {
            let now = table.keys.places(&keys, &table.rows[position]);
            table.keys.moved(&keys, now, &row, position);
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

/// The triggers of `table`, with the names they have.
fn triggers_of(db: &FerrousDB, table: &str) -> HashMap<String, Trigger> {
    let triggers = db.triggers.iter();
    let triggers = triggers.filter(|(_, trigger)| trigger.table == table);
    let triggers = triggers.map(|(name, trigger)| (name.clone(), trigger.clone()));
    triggers.collect()
}

/// The indexes of `table`, with the names they have.
pub(crate) fn indexes_of<'a>(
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
    use crate::core::keys::are_up_to_date;
    use crate::{DataType, FerrousDBError, IndexType, TriggerEvent};
    use std::panic::{catch_unwind, AssertUnwindSafe};

    /// Tables `t` and `other`, with the same ten rows, an index on `n` and a
    /// key on `s`.
    fn db() -> FerrousDB {
        let mut db = FerrousDB::in_memory();
        for table in ["t", "other"] {
            db.execute_sql(&format!("CREATE TABLE {} (n INT, s TEXT UNIQUE)", table))
                .unwrap();
            db.create_index(table, "n", IndexType::BTree).unwrap();
            for n in 0..10 {
                let sql = format!("INSERT INTO {} VALUES ({}, 'x{n}')", table, n % 3);
                db.execute_sql(&sql).unwrap();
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
        // Tables are equal whatever their keys.
        assert!(are_up_to_date(&db), "the keys after an error");

        let panicked = catch_unwind(AssertUnwindSafe(|| {
            db.apply(scope(), |db| -> Result<(), FerrousDBError> {
                change(db);
                panic!("on purpose");
            })
        }));
        assert!(panicked.is_err());
        assert!(db == before, "after a panic");
        assert!(are_up_to_date(&db), "the keys after a panic");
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
                    table.keys.deleted(positions);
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
            let names = HashMap::from([("n".to_string(), "m".to_string())]);
            index.rename("new", &names).unwrap();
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
    fn triggers_come_back_or_go_away() {
        let trigger = |name: &str, table: &str| {
            let trigger = Trigger {
                name: name.to_string(),
                table: table.to_string(),
                event: TriggerEvent::Delete,
                condition: None,
                body: vec!["UPDATE t SET n = 1".to_string()],
            };
            (name.to_string(), trigger)
        };
        undone(
            || Scope::Triggers,
            |db| {
                db.triggers
                    .extend([trigger("g", "t"), trigger("h", "other")])
            },
        );
        // Those of a table are part of it.
        undone(
            || Scope::Table("t"),
            |db| {
                db.triggers.extend([trigger("g", "t")]);
                db.tables.remove("t");
                db.indexes.remove("t_n");
            },
        );
    }

    /// A statement is undone from its last step to its first.
    #[test]
    fn steps_are_undone_in_order() {
        let mut db = db();
        let before = db.clone();
        let result: Result<(), _> = db.attempt(|attempt| {
            for step in 0..3 {
                attempt.about_to_change(Scope::Rows("t", &[2, 5]));
                let table = attempt.db.tables.get_mut("t").unwrap();
                table.rows[2] = row(3, step);
                table.rows[5] = row(6, step * 10);
                attempt.db.indexes.get_mut("t_n").unwrap().rebuild(table);
            }
            attempt.about_to_change(Scope::Rows("t", &[0, 2]));
            let table = attempt.db.tables.get_mut("t").unwrap();
            table.rows.remove(2);
            table.rows.remove(0);
            table.keys.deleted(&[0, 2]);
            attempt.db.indexes.get_mut("t_n").unwrap().rebuild(table);
            for id in 11..14 {
                attempt.about_to_change(Scope::NewRows("t"));
                let table = attempt.db.tables.get_mut("t").unwrap();
                table.next_id = id + 1;
                table.rows.push(row(id, 7));
            }
            attempt.about_to_change(Scope::Rows("other", &[0]));
            let other = attempt.db.tables.get_mut("other").unwrap();
            other.rows.remove(0);
            other.keys.deleted(&[0]);
            attempt.about_to_change(Scope::Rows("t", &[8, 10]));
            let table = attempt.db.tables.get_mut("t").unwrap();
            table.rows.remove(10);
            table.rows.remove(8);
            table.keys.deleted(&[8, 10]);
            assert!(attempt.changed());
            Err(FerrousDBError::RecoveryError("failed".to_string()))
        });
        assert!(result.is_err());
        // The other table was left out of its index, which is made again.
        assert!(db == before);
        assert!(are_up_to_date(&db));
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
            let mut attempt = Attempt::new(&mut db);
            attempt.about_to_change(scope);
            assert!(!attempt.changed());
        }

        let changed = |scope, change: fn(&mut FerrousDB)| {
            let mut db = self::db();
            let mut attempt = Attempt::new(&mut db);
            attempt.about_to_change(scope);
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
            let index = db.indexes.get_mut("t_n").unwrap();
            index.rename("new", &HashMap::new()).unwrap();
        }));
    }
}
