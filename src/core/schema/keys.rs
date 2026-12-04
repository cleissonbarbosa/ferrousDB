//! The indexes that a table keeps of its keys: one for each PRIMARY KEY and
//! UNIQUE, on one column or on several.
//!
//! They tell where the rows with a value are in O(log rows), which is what
//! checking a key or a foreign key asks, and what `WHERE id = ?` and a `JOIN`
//! on a key ask. They are made from the rows, so they are not in the file:
//! they are made again when it is read, and whenever the definition of the
//! table changes. Every change of rows keeps them up to date, as it does the
//! indexes of the database.
//!
//! A row that has NULL in a column of a key is in none of its indexes: no two
//! such rows are the same, so there is nothing to find them by.

use std::fmt;

use crate::core::{
    index::{Field, Index, IndexType, Place},
    row::Row,
    table::{ColumnSchema, Constraint, Table, TableRule},
};

/// The indexes of the keys of a table.
///
/// Two tables with the same rows have the same keys, however they were made,
/// so they do not count when tables are compared.
#[derive(Clone, Default)]
pub(crate) struct Keys {
    keys: Vec<Key>,
}

#[derive(Clone)]
struct Key {
    /// Where its columns are, in the order of the key.
    columns: Vec<usize>,
    index: Index,
}

/// The keys whose places a change of some columns moves, and where a row was
/// in each of them.
pub(crate) struct Moving {
    keys: Vec<usize>,
}

impl PartialEq for Keys {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl fmt::Debug for Keys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let columns = self.keys.iter().map(|key| &key.columns);
        f.debug_list().entries(columns).finish()
    }
}

impl Keys {
    /// Those of the definition of `table`, with its rows in them.
    pub(crate) fn of(table: &Table) -> Keys {
        let mut keys: Vec<Key> = Vec::new();
        let mut add = |columns: Vec<usize>| {
            if !columns.is_empty() && !keys.iter().any(|key| key.columns == columns) {
                keys.push(Key::new(&table.name, &table.schema, columns));
            }
        };
        for (at, column) in table.schema.iter().enumerate() {
            let is_key =
                |one: &Constraint| matches!(one, Constraint::PrimaryKey | Constraint::Unique);
            if column.constraints.iter().any(is_key) {
                add(vec![at]);
            }
        }
        for constraint in &table.constraints {
            if let TableRule::Unique(names) | TableRule::PrimaryKey(names) = &constraint.rule {
                let columns = names.iter().map(|name| table.position(name));
                // One on a column that is not there is told by the checks.
                if let Some(columns) = columns.collect::<Option<Vec<usize>>>() {
                    add(columns);
                }
            }
        }
        let mut keys = Keys { keys };
        keys.rebuild(&table.rows);
        keys
    }

    /// The index of the key on exactly these columns, if it is up to date with
    /// what they are called in `schema`.
    pub(crate) fn on(&self, schema: &[ColumnSchema], columns: &[usize]) -> Option<&Index> {
        let key = self.keys.iter().find(|key| key.columns == columns)?;
        key.is_of(schema).then_some(&key.index)
    }

    /// The indexes of the keys on one column, which are of the rows that have
    /// a value in it.
    pub(crate) fn single<'a>(
        &'a self,
        schema: &'a [ColumnSchema],
    ) -> impl Iterator<Item = &'a Index> + 'a {
        let single = self.keys.iter().filter(|key| key.columns.len() == 1);
        let single = single.filter(move |key| key.is_of(schema));
        single.map(|key| &key.index)
    }

    /// Adds the rows at the end of the table, from `first` on.
    pub(crate) fn added(&mut self, rows: &[Row], first: usize) {
        for key in &mut self.keys {
            for (n, row) in rows.iter().enumerate() {
                if let Some(place) = key.place(row) {
                    key.index.add(place, first + n);
                }
            }
        }
    }

    /// The keys that a change of the columns at `written` moves rows in.
    pub(crate) fn moving(&self, written: &[usize]) -> Moving {
        let keys = self.keys.iter().enumerate();
        let keys = keys.filter(|(_, key)| key.columns.iter().any(|at| written.contains(at)));
        Moving {
            keys: keys.map(|(at, _)| at).collect(),
        }
    }

    /// Where a row is in the keys that are `moving`.
    pub(crate) fn places(&self, moving: &Moving, row: &Row) -> Vec<Option<Place>> {
        let keys = moving.keys.iter().map(|at| &self.keys[*at]);
        keys.map(|key| key.place(row)).collect()
    }

    /// Moves the row at `position` from the places it had, which `places`
    /// gave, to those of what it has now.
    pub(crate) fn moved(
        &mut self,
        moving: &Moving,
        before: Vec<Option<Place>>,
        row: &Row,
        position: usize,
    ) {
        for (at, before) in moving.keys.iter().zip(before) {
            let key = &mut self.keys[*at];
            let now = key.place(row);
            key.index.move_row(before, now, position);
        }
    }

    /// Takes out the rows at some positions, in ascending order, which were
    /// deleted. Those after them move up.
    pub(crate) fn deleted(&mut self, positions: &[usize]) {
        for key in &mut self.keys {
            key.index.rows_deleted(positions);
        }
    }

    /// Puts back the `rows` at some positions, in ascending order, as they
    /// were before they were deleted. The table has them already.
    pub(crate) fn put_back(&mut self, rows: &[Row], positions: &[usize]) {
        for key in &mut self.keys {
            key.index.rows_put_back(positions);
            for &position in positions {
                if let Some(place) = rows.get(position).and_then(|row| key.place(row)) {
                    key.index.add(place, position);
                }
            }
        }
    }

    /// Takes out the rows from `count` on, which are about to go.
    pub(crate) fn truncated(&mut self, rows: &[Row], count: usize) {
        for key in &mut self.keys {
            // From the last row, so that the list of the rows of a value only
            // ever loses its end.
            for (position, row) in rows.iter().enumerate().skip(count).rev() {
                if let Some(place) = key.place(row) {
                    key.index.take(&place, position);
                }
            }
        }
    }

    /// Makes the same keys again from `rows`.
    pub(crate) fn rebuild(&mut self, rows: &[Row]) {
        for key in &mut self.keys {
            let places = rows.iter().enumerate();
            let places = places.filter_map(|(position, row)| Some((key.place(row)?, position)));
            let places: Vec<(Place, usize)> = places.collect();
            key.index.fill_with(places.into_iter());
        }
    }
}

impl Keys {
    /// The cached keys that differ from the current schema or rows.
    pub(crate) fn stale(&self, table: &Table) -> Vec<String> {
        let rebuilt = Keys::of(table);
        let changed = self.keys.iter().filter(|key| {
            !rebuilt
                .keys
                .iter()
                .any(|fresh| fresh.columns == key.columns && fresh.index == key.index)
        });
        let missing = rebuilt
            .keys
            .iter()
            .filter(|fresh| !self.keys.iter().any(|key| key.columns == fresh.columns));
        changed
            .chain(missing)
            .map(|key| key.written(table))
            .collect()
    }
}

impl Key {
    /// It as it is written: `PRIMARY KEY (id)` or `UNIQUE (a, b)`.
    fn written(&self, table: &Table) -> String {
        let names: Vec<&str> = (self.columns.iter())
            .filter_map(|at| table.schema.get(*at).map(|column| column.name.as_str()))
            .collect();
        let is_primary = match self.columns.as_slice() {
            [at] => (table.schema.get(*at))
                .is_some_and(|column| column.constraints.contains(&Constraint::PrimaryKey)),
            _ => false,
        };
        let kind = if is_primary { "PRIMARY KEY" } else { "UNIQUE" };
        format!("{kind} ({})", names.join(", "))
    }

    fn new(table: &str, schema: &[ColumnSchema], columns: Vec<usize>) -> Key {
        let names = columns.iter().map(|at| schema[*at].name.clone());
        let keys = names.map(crate::core::index::IndexKey::column).collect();
        Key {
            columns,
            index: Index::on(table.to_string(), keys, None, IndexType::BTree),
        }
    }

    /// Whether its columns are where it says, by their names.
    fn is_of(&self, schema: &[ColumnSchema]) -> bool {
        let names = self.index.keys().iter().map(|key| &key.on);
        self.columns.iter().zip(names).all(|(at, on)| {
            let name = schema.get(*at).map(|column| column.name.as_str());
            matches!(on, crate::core::index::IndexedValue::Column(named) if Some(named.as_str()) == name)
        })
    }

    /// Where a row is in it, unless it has NULL in one of its columns.
    fn place(&self, row: &Row) -> Option<Place> {
        if let [column] = self.columns.as_slice() {
            return row.get(*column).cloned().map(Place::One);
        }
        let values = self.columns.iter().map(|at| row.get(*at).cloned());
        let fields = values.map(|value| value.map(|value| Field::Ascending(Some(value))));
        fields.collect::<Option<Vec<Field>>>().map(Place::Several)
    }
}

/// Whether the keys of every table are those that its definition and its
/// rows make, which the comparison of tables does not tell.
#[cfg(test)]
pub(crate) fn are_up_to_date(db: &crate::FerrousDB) -> bool {
    db.tables.values().all(|table| {
        let made = Keys::of(table);
        let have = &table.keys;
        made.keys.len() == have.keys.len()
            && made
                .keys
                .iter()
                .zip(&have.keys)
                .all(|(made, have)| made.columns == have.columns && made.index == have.index)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DataType, FerrousDB, FerrousDBError};

    fn db() -> FerrousDB {
        let mut db = FerrousDB::in_memory();
        for sql in [
            "CREATE TABLE t (id INT PRIMARY KEY, u TEXT UNIQUE, a INT, b INT, UNIQUE (a, b))",
            "INSERT INTO t VALUES (1, 'x', 1, 1), (2, NULL, 1, NULL), (3, 'z', NULL, 2)",
        ] {
            db.execute(sql).unwrap();
        }
        db
    }

    #[test]
    fn a_table_has_a_key_for_each_primary_key_and_unique() {
        let db = db();
        let table = &db.tables["t"];
        assert_eq!(format!("{:?}", table.keys), "[[0], [1], [2, 3]]");
        let id = table.keys.on(&table.schema, &[0]).unwrap();
        assert_eq!(id.find(&DataType::Integer(2)), Some(&vec![1]));
        let u = table.keys.on(&table.schema, &[1]).unwrap();
        // NULL is in no key.
        assert_eq!(u.iter_ordered().unwrap().count(), 2);
        let ab = table.keys.on(&table.schema, &[2, 3]).unwrap();
        let one = Some(DataType::Integer(1));
        assert_eq!(ab.find_all(&[one.clone(), one]), Some(&vec![0]));
        assert_eq!(table.keys.single(&table.schema).count(), 2);
    }

    #[test]
    fn a_key_whose_columns_moved_is_not_used() {
        let mut db = db();
        let table = db.tables.get_mut("t").unwrap();
        table.schema.swap(0, 1);
        assert!(table.keys.on(&table.schema, &[0]).is_none());
        assert!(table.keys.on(&table.schema, &[1]).is_none());
        assert!(table.keys.on(&table.schema, &[2, 3]).is_some());
    }

    #[test]
    fn every_change_keeps_the_keys_up_to_date() {
        let mut db = db();
        for sql in [
            "INSERT INTO t VALUES (4, 'w', 5, 5)",
            "UPDATE t SET id = id + 10 WHERE id < 3",
            "UPDATE t SET u = NULL WHERE id = 3",
            "DELETE FROM t WHERE id = 11",
            "INSERT INTO t VALUES (20, 'v', 1, 1)",
            "UPDATE t SET id = 4",
            "ALTER TABLE t RENAME COLUMN u TO v",
            "ALTER TABLE t ADD COLUMN c INT UNIQUE",
            "UPDATE t SET c = id",
            "ALTER TABLE t DROP COLUMN a",
            "BEGIN",
            "INSERT INTO t (id, v) VALUES (30, 'q')",
            "DELETE FROM t WHERE id = 4",
            "ROLLBACK",
        ] {
            // Some fail, and are undone.
            let _ = db.execute(sql);
            assert!(are_up_to_date(&db), "after {sql}");
        }
        let reopened = FerrousDB::from_bytes(&db.to_bytes().unwrap()).unwrap();
        assert!(are_up_to_date(&reopened));
    }

    /// A small generator of numbers, the same in every run.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }

        fn value(&mut self, n: u64) -> String {
            match self.below(8) {
                0 => "NULL".to_string(),
                _ => self.below(n).to_string(),
            }
        }
    }

    const SCHEMA: [&str; 8] = [
        "CREATE TABLE p (id INT PRIMARY KEY, u INT UNIQUE, a INT, b TEXT, r REAL UNIQUE, \
         UNIQUE (a, b))",
        "CREATE TABLE c (n INT PRIMARY KEY, pid INT REFERENCES p (id) ON DELETE CASCADE \
         ON UPDATE CASCADE, pu INT REFERENCES p (u) ON DELETE SET NULL ON UPDATE SET NULL, \
         x INT UNIQUE)",
        "CREATE TABLE log (id INT PRIMARY KEY, w TEXT, k INT)",
        "CREATE INDEX c_pid ON c (pid)",
        "CREATE TRIGGER t_ins AFTER INSERT ON p WHEN NEW.a = 1 BEGIN \
         INSERT INTO log VALUES (NEW.id + 1000, 'ins', NEW.u); END",
        "CREATE TRIGGER t_upd AFTER UPDATE OF u ON p BEGIN \
         UPDATE c SET x = NEW.u WHERE pid = NEW.id; END",
        "CREATE TRIGGER t_del AFTER DELETE ON c WHEN OLD.x = 2 BEGIN \
         INSERT INTO log VALUES (OLD.n, 'del', OLD.x); END",
        "CREATE TRIGGER t_pdel AFTER DELETE ON p WHEN OLD.a = 2 BEGIN \
         INSERT INTO p VALUES (OLD.id + 50, OLD.u, 3, OLD.b, OLD.r); END",
    ];

    /// A statement that changes keys, which often fails.
    fn statement(rng: &mut Rng) -> String {
        let (x, y) = (rng.below(12), rng.below(12));
        let text = ["NULL", "'a'", "'b'", "'c'"][rng.below(4) as usize];
        let real = ["NULL", "0.5", "1.0", "2.5", "1"][rng.below(5) as usize];
        match rng.below(20) {
            0..=2 => format!(
                "INSERT INTO p VALUES ({x}, {}, {}, {text}, {real})",
                rng.value(12),
                rng.value(4)
            ),
            3 | 4 => format!(
                "INSERT INTO c VALUES ({x}, {}, {}, {})",
                rng.value(12),
                rng.value(12),
                rng.value(6)
            ),
            5 => format!("UPDATE p SET id = id + {} WHERE id > {x}", rng.below(3)),
            6 => format!("UPDATE p SET u = {} WHERE id = {x}", rng.value(12)),
            7 => "UPDATE p SET u = u + 1".to_string(),
            8 => format!(
                "UPDATE p SET a = {}, b = {text} WHERE u < {x}",
                rng.value(4)
            ),
            9 => format!("DELETE FROM p WHERE id BETWEEN {x} AND {y}"),
            10 => format!("DELETE FROM c WHERE n = {x} OR x = {}", rng.below(6)),
            11 => ["BEGIN", "COMMIT", "ROLLBACK"][rng.below(3) as usize].to_string(),
            12 => format!(
                "UPDATE c SET pid = {}, x = {} WHERE n = {x}",
                rng.value(12),
                rng.value(6)
            ),
            13 => format!("UPDATE p SET r = {real} WHERE id = {x}"),
            14 => [
                "ALTER TABLE p RENAME COLUMN u TO uu",
                "ALTER TABLE p RENAME COLUMN uu TO u",
                "ALTER TABLE log ADD COLUMN z INT UNIQUE",
                "ALTER TABLE log DROP COLUMN z",
                "DROP TABLE log",
                "CREATE TABLE log (id INT PRIMARY KEY, w TEXT, k INT)",
            ][rng.below(6) as usize]
                .to_string(),
            15 => format!(
                "UPDATE p SET u = 1 / (u - {}) WHERE id > {}",
                rng.below(6),
                rng.below(6)
            ),
            16 => format!(
                "INSERT INTO log VALUES ({x}, 'x', {}), ({y}, 'y', 3)",
                rng.value(5)
            ),
            17 => "UPDATE c SET x = 7 - x".to_string(),
            18 => "UPDATE p SET u = 5".to_string(),
            _ => format!("DELETE FROM p WHERE u = {x} AND 10 / (id - {y}) > 0"),
        }
    }

    /// Rows of `p` changed and deleted, as the GUI does, all or none.
    fn edit(db: &mut FerrousDB, rng: &mut Rng) {
        use crate::{RowEdits, RowUpdate};
        use std::collections::HashMap;
        let Some(table) = db.tables.get("p") else {
            return;
        };
        let ids: Vec<i64> = table.rows.iter().map(|row| row.id).collect();
        let mut edits = RowEdits::default();
        for _ in 0..rng.below(4) {
            let Some(&row) = ids.get(rng.below(ids.len().max(1) as u64) as usize) else {
                break;
            };
            if edits.deletes.contains(&row) || edits.updates.iter().any(|one| one.row == row) {
                continue;
            }
            match rng.below(3) {
                0 => edits.deletes.push(row),
                _ => {
                    let id = Some(DataType::Integer(rng.below(14) as i64));
                    let values = HashMap::from([("id".to_string(), id)]);
                    edits.updates.push(RowUpdate { row, values });
                }
            }
        }
        let id = Some(DataType::Integer(rng.below(14) as i64));
        edits.inserts.push(HashMap::from([("id".to_string(), id)]));
        let _ = db.edit_rows(&[("p", &edits)]);
    }

    /// Changes of the rows of `p` that are given up in the middle by a panic.
    fn panic_in_the_middle(db: &mut FerrousDB, rng: &mut Rng) {
        use crate::core::changes::{Done, NewValues};
        use std::panic::{catch_unwind, AssertUnwindSafe};
        let Some(table) = db.tables.get("p") else {
            return;
        };
        let (count, width) = (table.rows.len(), table.schema.len());
        let picked: Vec<usize> = (0..count).filter(|_| rng.below(2) == 0).collect();
        let doomed: Vec<usize> = (0..count).filter(|_| rng.below(4) == 0).collect();
        let (steps, value) = (rng.below(4), rng.below(14) as i64);
        let many = rng.below(3) == 0;
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _ = db.attempt(|attempt| -> Result<(), FerrousDBError> {
                let mut done = Done::default();
                let row = |id: i64| {
                    let mut row = vec![None; width];
                    row[0] = Some(DataType::Integer(id));
                    row[1] = Some(DataType::Integer(value));
                    row
                };
                let rows = match many {
                    true => (0..80).map(|n| row(100 + n)).collect(),
                    false => vec![row(value)],
                };
                attempt.add_rows("p", rows, &mut done)?;
                let same = |at: usize| NewValues::Same(vec![(at, Some(DataType::Integer(value)))]);
                if steps > 0 {
                    attempt.write_rows("p", &picked, &same(1), &[1], &mut done)?;
                }
                if steps > 1 {
                    attempt.write_rows("p", &picked, &same(0), &[0], &mut done)?;
                }
                if steps > 2 {
                    attempt.take_rows(vec![("p", doomed.clone())], &mut done)?;
                }
                panic!("on purpose");
            });
        }));
    }

    /// Random statements, many of which fail and are undone, with triggers,
    /// foreign keys that follow keys, changes of definitions, edits of rows and
    /// panics in the middle of changes between them.
    #[test]
    fn random_changes_keep_the_keys_up_to_date() {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let mut failed = None;
        'seeds: for seed in [0x2545_F491_4F6C_DD1D, 0x9E37_79B9_7F4A_7C15, 7] {
            let mut rng = Rng(seed);
            let mut db = FerrousDB::in_memory();
            for sql in SCHEMA {
                db.execute(sql).unwrap();
            }
            let mut history = Vec::new();
            for _ in 0..600 {
                let sql = statement(&mut rng);
                let _ = db.execute(&sql);
                history.push(sql);
                match rng.below(6) {
                    0 => {
                        edit(&mut db, &mut rng);
                        history.push("(edits)".to_string());
                    }
                    1 => {
                        panic_in_the_middle(&mut db, &mut rng);
                        history.push("(a panic)".to_string());
                    }
                    _ => {}
                }
                if !are_up_to_date(&db) {
                    failed = Some(format!("{seed}: after {history:#?}"));
                    break 'seeds;
                }
            }
            let reopened = FerrousDB::from_bytes(&db.to_bytes().unwrap()).unwrap();
            if !are_up_to_date(&reopened) {
                failed = Some(format!("{seed}: reopened"));
                break;
            }
        }
        std::panic::set_hook(previous);
        if let Some(failed) = failed {
            panic!("{failed}");
        }
    }

    /// Adding a row reads the rows of the keys it has, and not every row: the
    /// rows read grow with the rows, and not with their square.
    #[test]
    fn loading_rows_reads_no_more_rows_than_it_adds() {
        let read = |size: i64| {
            let mut db = FerrousDB::in_memory();
            for sql in [
                "CREATE TABLE p (id INT PRIMARY KEY)",
                "CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p (id), a INT, b TEXT, \
                 UNIQUE (a, b))",
                "BEGIN",
            ] {
                db.execute(sql).unwrap();
            }
            let parent = db.prepare("INSERT INTO p VALUES (?)").unwrap();
            let child = db.prepare("INSERT INTO c VALUES (?, ?, ?, ?)").unwrap();
            let ((), read) = crate::core::filter::rows_read(|| {
                for id in 0..size / 10 {
                    parent.execute(&mut db, crate::params![id]).unwrap();
                }
                for id in 0..size {
                    let p = id % (size / 10);
                    let values = crate::params![id, p, id / 3, (id % 3).to_string()];
                    child.execute(&mut db, values).unwrap();
                }
            });
            read
        };
        let (small, large) = (read(1_000), read(4_000));
        // Each row is read a few times by the checks of what is added.
        assert!(large <= 4 * small + 100, "{small} and then {large}");
        assert!(large < 4 * 4_000, "{large}");
    }
}
