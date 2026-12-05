//! The tables that a query with `WITH`, `UNION`, a subquery or a window
//! function reads.
//!
//! Its parts are run as `SELECT`s of tables, some of which are those of the
//! database and the others what a part before gave. Of a database that is
//! kept in pages, a table is copied only when a part has to read it whole,
//! once for the query, and its indexes are made only when it is read often.

use std::collections::{HashMap, HashSet};

use super::Stored;
use crate::core::{
    db::FerrousDB,
    error_handling::FerrousDBError,
    index::Index,
    parser::{command::SQLCommand, sql_parser::parse_sql},
    query::{ResultSet, Select},
    table::Table,
};

/// How many `SELECT`s of one query read a table of a database kept in pages
/// before the indexes of the table are made.
///
/// One `SELECT` is not run sooner with them than they take to make: it tests
/// each row once, or looks rows up in a table of them that it makes. A
/// subquery that is run for each row of another table is, and so is the step
/// of a recursive `WITH`: they are told from the few `SELECT`s that a query
/// is made of by how many they are, and until then each costs no more than
/// the indexes would.
const OFTEN: usize = 8;

/// The tables that a query reads: those of the database, and those made for
/// the query, which are what its parts give.
///
/// Its fields are of this module alone, so that no part of a query reads a
/// table of the database whose rows were not read from its pages.
pub(super) struct Tables<'s> {
    /// The views of the database, the tables made for the query, and the
    /// tables of the database. Of a database kept in pages, a table that the
    /// query may read is here only once its rows were read.
    db: FerrousDB,
    /// The names of the tables made for the query.
    made: HashSet<String>,
    /// The tables of the database that one made for the query hides, each
    /// with its indexes, which are not of the rows of the one that hides it.
    hidden: HashMap<String, (Table, Vec<(String, Index)>)>,
    paged: Option<Paged<'s>>,
}

/// A database that is kept in pages, and what was read of it.
struct Paged<'s> {
    stored: &'s dyn Stored,
    /// The tables that the query may read.
    names: HashSet<String>,
    /// The indexes that were not made, by table.
    indexes: HashMap<String, Vec<(String, Index)>>,
    /// How many `SELECT`s read each table whose rows were read and whose
    /// indexes were not made.
    read: HashMap<String, usize>,
    /// What each view reads, once it was asked.
    views: HashMap<String, Vec<String>>,
    /// The tables that a part of the query read whole from the pages, without
    /// a copy of them being made.
    passed: HashSet<String>,
}

impl<'s> Tables<'s> {
    /// The tables of a database that is in memory, which are copied.
    pub(super) fn copied(db: &FerrousDB) -> Self {
        Tables {
            db: db.clone(),
            made: HashSet::new(),
            hidden: HashMap::new(),
            paged: None,
        }
    }

    /// The tables of a database that is kept in pages. `schema` has its
    /// views, and its tables and indexes without their rows; `names` are the
    /// tables that the query may read.
    pub(super) fn stored(
        mut schema: FerrousDB,
        stored: &'s dyn Stored,
        names: HashSet<String>,
    ) -> Self {
        let mut indexes: HashMap<String, Vec<(String, Index)>> = HashMap::new();
        for (name, index) in schema.indexes.drain() {
            if names.contains(index.table_name()) {
                let of_table = indexes.entry(index.table_name().to_string());
                of_table.or_default().push((name, index));
            }
        }
        // One that is not read yet is not there, rather than there without
        // its rows: what reads it without asking for them fails.
        schema.tables.retain(|name, _| !names.contains(name));
        Tables {
            db: schema,
            made: HashSet::new(),
            hidden: HashMap::new(),
            paged: Some(Paged {
                stored,
                names,
                indexes,
                read: HashMap::new(),
                views: HashMap::new(),
                passed: HashSet::new(),
            }),
        }
    }

    /// Puts a table made for the query where its parts read it by this name,
    /// in the place of the one that was made with the name before. A table of
    /// the database with the name is hidden until [`Tables::take`].
    pub(super) fn put(&mut self, name: String, table: Table) {
        if self.made.insert(name.clone()) {
            self.hide(&name);
        }
        self.db.tables.insert(name, table);
    }

    /// Takes away the table made for the query with this name, if there is
    /// one. The table of the database that it hid is seen again.
    pub(super) fn take(&mut self, name: &str) {
        if !self.made.remove(name) {
            return;
        }
        self.db.tables.remove(name);
        if let Some((table, indexes)) = self.hidden.remove(name) {
            self.db.tables.insert(name.to_string(), table);
            self.db.indexes.extend(indexes);
        }
    }

    /// A copy of the table made for the query with this name, if there is
    /// one, to put it back after another took its place.
    pub(super) fn made(&self, name: &str) -> Option<Table> {
        match self.made.contains(name) {
            true => self.db.tables.get(name).cloned(),
            false => None,
        }
    }

    /// The table of this name with its rows: the one made for the query, or
    /// else that of the database.
    pub(super) fn table(&mut self, name: &str) -> Result<Option<&Table>, FerrousDBError> {
        self.read(name)?;
        Ok(self.db.tables.get(name))
    }

    pub(super) fn is_view(&self, name: &str) -> bool {
        self.db.views.contains_key(name)
    }

    /// The rows that a view shows, as [`FerrousDB::view_table`] gives them.
    pub(super) fn view_table(&mut self, name: &str) -> Result<Table, FerrousDBError> {
        let read = self.read_by(vec![name.to_string()]);
        self.read_for_a_select(&read)?;
        self.db.view_table(name)
    }

    /// Runs a `SELECT` of tables and views.
    pub(super) fn select(&mut self, select: &Select) -> Result<ResultSet, FerrousDBError> {
        if self.paged.is_some() {
            let read = self.read_by(relations(select));
            // One that reads nothing made for the query is the same alone,
            // and need not be run on copies of its tables.
            if !read.iter().any(|name| self.made.contains(name)) {
                if let Some(found) = self.select_on_pages(select, &read) {
                    return Ok(found);
                }
            }
            self.read_for_a_select(&read)?;
        }
        self.db.select(select)
    }

    /// What a `SELECT` of tables of the database gives, where it is not run
    /// on copies of them, and `None` where it is.
    ///
    /// It is read from the pages where an index, a `LIMIT` or the catalog
    /// tells the part of its tables that it reads, and where it reads them
    /// whole and no part of the query did so before: a table is copied for
    /// the second part that reads it whole. Once all its tables were copied
    /// it reads the copies, which cost nothing more to read.
    fn select_on_pages(&mut self, select: &Select, read: &[String]) -> Option<ResultSet> {
        let paged = self.paged.as_mut()?;
        let tables = read.iter().filter(|name| paged.names.contains(*name));
        let tables: Vec<&String> = tables.collect();
        let copied = |name: &String| self.db.tables.contains_key(name);
        if !tables.is_empty() && tables.iter().all(|name| copied(name)) {
            return None;
        }
        if let Some(found) = paged.stored.select_part(select) {
            return Some(found);
        }
        let read_before = |name: &String| copied(name) || paged.passed.contains(name);
        if tables.iter().any(|name| read_before(name)) {
            return None;
        }
        let found = paged.stored.select_whole(select)?;
        paged.passed.extend(tables.into_iter().cloned());
        Some(found)
    }

    /// As [`Tables::select`], with the type of each column where it has one.
    pub(super) fn select_with_kinds(
        &mut self,
        select: &Select,
    ) -> Result<(ResultSet, Vec<Option<String>>), FerrousDBError> {
        if self.paged.is_some() {
            let read = self.read_by(relations(select));
            self.read_for_a_select(&read)?;
        }
        self.db.select_with_kinds(select)
    }

    /// Hides the table of the database called `name`, over which one is made
    /// for the query. Its indexes are not of the rows of that one.
    fn hide(&mut self, name: &str) {
        let stored = (self.paged.as_ref()).is_some_and(|paged| paged.names.contains(name));
        let table = self.db.tables.remove(name);
        if table.is_none() && !stored {
            return;
        }
        let names = self.db.indexes.iter();
        let names = names.filter(|(_, index)| index.table_name() == name);
        let names: Vec<String> = names.map(|(index, _)| index.clone()).collect();
        let mut indexes: Vec<(String, Index)> = Vec::with_capacity(names.len());
        for index in names {
            if let Some(held) = self.db.indexes.remove(&index) {
                indexes.push((index, held));
            }
        }
        match (&mut self.paged, table) {
            // Its rows are read again when it is seen and read again.
            (Some(paged), _) if stored => {
                paged.read.remove(name);
                let unmade = paged.indexes.entry(name.to_string()).or_default();
                unmade.extend(indexes);
            }
            (_, Some(table)) => {
                self.hidden.insert(name.to_string(), (table, indexes));
            }
            (_, None) => {}
        }
    }

    /// Reads the rows of a table of the database from its pages, if the
    /// query may read it and they were not read yet.
    fn read(&mut self, name: &str) -> Result<(), FerrousDBError> {
        let Some(paged) = &mut self.paged else {
            return Ok(());
        };
        if self.db.tables.contains_key(name) || !paged.names.contains(name) {
            return Ok(());
        }
        if let Some(table) = paged.stored.table(name)? {
            self.db.tables.insert(name.to_string(), table);
            paged.read.insert(name.to_string(), 0);
        }
        Ok(())
    }

    /// The tables and views that reading those of `names` reads: they, and
    /// what the views among them read.
    fn read_by(&mut self, names: Vec<String>) -> Vec<String> {
        let mut read: Vec<String> = Vec::new();
        let mut left = names;
        while let Some(name) = left.pop() {
            if read.contains(&name) {
                continue;
            }
            // A table is read before a view of the same name.
            let is_table = self.db.tables.contains_key(&name)
                || (self.paged.as_ref()).is_some_and(|paged| paged.names.contains(&name));
            if !is_table {
                if let Some(view) = self.db.views.get(&name) {
                    let query = &view.query;
                    let of_view = || match parse_sql(query) {
                        Ok(SQLCommand::SelectFrom(select)) => relations(&select),
                        _ => Vec::new(),
                    };
                    match &mut self.paged {
                        Some(paged) => {
                            let known = paged.views.entry(name.clone()).or_insert_with(of_view);
                            left.extend(known.iter().cloned());
                        }
                        None => left.extend(of_view()),
                    }
                }
            }
            read.push(name);
        }
        read
    }

    /// Reads the rows of the tables of the database among `read`, which a
    /// `SELECT` is about to read, and makes the indexes of one that was read
    /// often.
    fn read_for_a_select(&mut self, read: &[String]) -> Result<(), FerrousDBError> {
        for name in read {
            self.read(name)?;
            let times = self.paged.as_mut().and_then(|paged| {
                let times = paged.read.get_mut(name)?;
                *times += 1;
                Some(*times)
            });
            if times.is_some_and(|times| times >= OFTEN) {
                self.index(name);
            }
        }
        Ok(())
    }

    /// Makes the indexes of a table of the database whose rows were read.
    fn index(&mut self, name: &str) {
        let Some(paged) = &mut self.paged else {
            return;
        };
        paged.read.remove(name);
        let Some(table) = self.db.tables.get_mut(name) else {
            return;
        };
        table.rebuild_keys();
        for (index_name, mut index) in paged.indexes.remove(name).unwrap_or_default() {
            // One that has no place for a row is left out, and what would
            // ask it reads the table.
            if index.try_rebuild(table).is_ok() {
                self.db.indexes.insert(index_name, index);
            }
        }
    }
}

fn relations(select: &Select) -> Vec<String> {
    let relations = select.relations();
    relations.map(|relation| relation.table.clone()).collect()
}
