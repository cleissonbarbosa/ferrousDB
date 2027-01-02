//! The tables that a query with `WITH`, `UNION`, a subquery or a window
//! function reads.
//!
//! Its parts are run as `SELECT`s of tables, some of which are those of the
//! database and the others what a part before gave. Of a database that is
//! kept in pages, a table is copied only when a part has to read it whole,
//! once for the query, and its indexes are made only when it is read often.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use super::{
    kept::{Part, Parts},
    Evaluated, Stored,
};
use crate::core::{
    clock,
    condition::{Comparison, Condition},
    db::FerrousDB,
    error_handling::FerrousDBError,
    index::Index,
    join::{Source, Sources},
    paged_join::{has_its_types, Again, WithSubqueries},
    query::{Prepared, Relation, ResultSet, Select, SelectItem, Term},
    row::{DataType, Slot, ROW_ID},
    scalar::{Column, Scalar},
    table::{ColumnSchema, Constraint, Table},
    view::{without_rows, View},
    wanted::{self, Wanted},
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

/// How many `SELECT`s of one query read all the rows of a table of a database
/// kept in pages, and only the columns that they need, before the table is
/// copied for the others.
const WHOLE: usize = 2;

/// One in how many of the rows of a table may be looked up by their values,
/// and the most values.
const LOOKED_UP: (usize, usize) = (16, 1000);

/// How many rows of a table are read in the time that one `SELECT` of those
/// with a value takes.
const ONE_BY_ONE: usize = 100;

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
    /// What the query was read as, if it is one that is kept.
    pub(super) parts: Option<&'s Parts>,
    view_depth: usize,
    schema_only: bool,
    dependencies: Vec<String>,
}

/// A database that is not copied, as one kept in pages, and what was read of it.
struct Paged<'s> {
    stored: &'s dyn Stored,
    /// How many `SELECT`s read each table whose rows were read and whose
    /// indexes were not made.
    read: HashMap<String, usize>,
    /// What each view reads, once it was asked.
    views: HashMap<String, Vec<String>>,
    /// The tables that a part of the query read whole from the pages, without
    /// a copy of them being made.
    passed: HashSet<String>,
    /// How many `SELECT`s that join a table read all its rows.
    joined: HashMap<String, usize>,
}

impl<'s> Tables<'s> {
    /// The tables of a database that is in memory. What the query reads of it
    /// alone is read there, and a table is copied only for a part that reads
    /// one made for the query with it.
    pub(super) fn lent(db: &'s FerrousDB) -> Self {
        Tables::stored(db.views.clone(), db)
    }

    pub(super) fn view(db: &FerrousDB, depth: usize, schema_only: bool) -> Self {
        let db = if schema_only {
            db.schema_for_query()
        } else {
            db.clone()
        };
        Self {
            view_depth: depth,
            schema_only,
            ..Self::new(db)
        }
    }

    /// The same tables and views, without a row, for a part of the query that
    /// is only asked for the types of what it gives.
    pub(super) fn without_rows(&self) -> Tables<'static> {
        let mut db = self.db.schema_for_query();
        let hidden = self.hidden.iter();
        let mut hidden: HashMap<_, _> = hidden
            .map(|(name, (table, _))| (name.clone(), (without_rows(table), Vec::new())))
            .collect();
        if let Some(paged) = &self.paged {
            for name in paged.stored.names() {
                let is_hidden = self.made.contains(name);
                if !is_hidden && db.tables.contains_key(name) {
                    continue;
                }
                let Some(columns) = paged.stored.columns(name) else {
                    continue;
                };
                let table = Table::new(name.to_string(), columns.to_vec());
                match is_hidden {
                    true => drop(hidden.insert(name.to_string(), (table, Vec::new()))),
                    false => drop(db.tables.insert(name.to_string(), table)),
                }
            }
        }
        Tables {
            made: self.made.clone(),
            hidden,
            view_depth: self.view_depth.max(1),
            schema_only: true,
            ..Tables::new(db)
        }
    }

    fn new(db: FerrousDB) -> Self {
        Self {
            db,
            made: HashSet::new(),
            hidden: HashMap::new(),
            paged: None,
            parts: None,
            view_depth: 0,
            schema_only: false,
            dependencies: Vec::new(),
        }
    }

    pub(super) fn schema_only(&self) -> bool {
        self.schema_only
    }

    pub(super) fn view_mode(&self) -> bool {
        self.view_depth != 0
    }

    pub(super) fn replace_schema_only(&mut self, only: bool) -> bool {
        std::mem::replace(&mut self.schema_only, only)
    }

    pub(super) fn take_dependencies(&mut self) -> Vec<String> {
        std::mem::take(&mut self.dependencies)
    }

    fn record(&mut self, name: &str) {
        if self.schema_only
            && !self.made.contains(name)
            && !self.dependencies.iter().any(|seen| seen == name)
        {
            self.dependencies.push(name.to_string());
        }
    }

    /// The tables of a database that is kept in pages, and its `views`.
    pub(super) fn stored(views: HashMap<String, View>, stored: &'s dyn Stored) -> Self {
        // A table that is not read yet is not there, rather than there without
        // its rows: what reads it without asking for them fails.
        let mut db = FerrousDB::in_memory();
        db.views = views;
        Tables {
            paged: Some(Paged {
                stored,
                read: HashMap::new(),
                views: HashMap::new(),
                passed: HashSet::new(),
                joined: HashMap::new(),
            }),
            ..Tables::new(db)
        }
    }

    /// The columns of the table of the database that is read by this name, if
    /// that is what is, and how many rows it has.
    pub(super) fn stored_table(&self, name: &str) -> Option<(&'s [ColumnSchema], usize)> {
        let stored = self.paged.as_ref()?.stored;
        match self.made.contains(name) {
            true => None,
            false => stored.columns(name).zip(stored.rows(name)),
        }
    }

    /// The names of the columns of the table that is read by this name. There
    /// are none of a view.
    pub(super) fn columns_of(&self, name: &str) -> Option<Vec<String>> {
        let columns = match self.db.tables.get(name) {
            Some(table) => &table.schema,
            None => self.stored_table(name)?.0,
        };
        Some(columns.iter().map(|column| column.name.clone()).collect())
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
        self.record(name);
        self.read(name)?;
        Ok(self.db.tables.get(name))
    }

    pub(super) fn is_view(&self, name: &str) -> bool {
        !self.made.contains(name) && self.db.views.contains_key(name)
    }

    /// The rows that a view shows, as [`FerrousDB::view_table`] gives them.
    pub(super) fn view_table(&mut self, name: &str) -> Result<Table, FerrousDBError> {
        let read = self.read_by(vec![name.to_string()]);
        self.read_for_a_select(&read)?;
        let views = self.view_database(vec![name.to_string()])?;
        views.as_ref().unwrap_or(&self.db).view_table_at_depth(
            name,
            !self.schema_only,
            self.view_depth,
        )
    }

    /// Runs a `SELECT` of tables and views.
    pub(super) fn select(&mut self, select: &Select) -> Result<ResultSet, FerrousDBError> {
        self.select_again(select, &mut Again::default())
    }

    /// The same of one that was run before, or may be run again, with what
    /// `again` knows of it.
    fn select_again(
        &mut self,
        select: &Select,
        again: &mut Again,
    ) -> Result<ResultSet, FerrousDBError> {
        if self.paged.is_some() {
            let read = self.read_by(relations(select));
            // One that reads nothing made for the query is the same alone,
            // and need not be run on copies of its tables.
            let found = match read.iter().any(|name| self.made.contains(name)) {
                true if select.joins.is_empty() => None,
                true => self.select_beside(select, again),
                false => self.select_on_pages(select, &read),
            };
            if let Some(found) = found {
                return Ok(found);
            }
            if let Some(found) = self.select_of_parts(select)? {
                return Ok(found);
            }
            self.read_for_a_select(&read)?;
        }
        let views = self.views_read_by(select)?;
        if self.view_depth == 0 && views.is_none() {
            return self.db.select(select);
        }
        self.db
            .select_at_depth(
                select,
                !self.schema_only,
                self.view_depth,
                views.as_ref().unwrap_or(&self.db),
            )
            .map(|(result, _)| result)
    }

    pub(super) fn evaluate(&mut self, select: &Select) -> Result<Evaluated, FerrousDBError> {
        self.evaluate_again(select, &mut Again::default())
    }

    /// The same of one that was run before, or may be run again, with what
    /// `again` knows of it.
    pub(super) fn evaluate_again(
        &mut self,
        select: &Select,
        again: &mut Again,
    ) -> Result<Evaluated, FerrousDBError> {
        let (result, kinds) = if self.view_mode() {
            self.select_with_kinds(select)?
        } else {
            (self.select_again(select, again)?, Vec::new())
        };
        Ok(Evaluated {
            result,
            kinds,
            dependencies: Vec::new(),
        })
    }

    /// What the step of a recursion reads besides the rows of the one before,
    /// which it calls `working`, where the tables of the database are read from
    /// the pages.
    pub(super) fn beside(&self, step: &Select, working: &str) -> Option<Beside<'_>> {
        if self.view_depth != 0 || self.schema_only {
            return None;
        }
        let stored = self.paged.as_ref()?.stored;
        let (mut before, mut after): (Vec<&Table>, Vec<&Table>) = Default::default();
        let mut is_after = false;
        for name in step.relations().map(|relation| relation.table.as_str()) {
            let known = before.iter().chain(&after).any(|table| table.name == name);
            if name == working {
                is_after = true;
            } else if self.made.contains(name) && !known {
                let table = self.db.tables.get(name)?;
                match is_after {
                    true => after.push(table),
                    false => before.push(table),
                }
            }
        }
        is_after.then_some(Beside {
            stored,
            before,
            after,
        })
    }

    /// As [`Tables::evaluate`], of a part of a query that is kept.
    pub(super) fn evaluate_part(&mut self, part: &Part) -> Result<Evaluated, FerrousDBError> {
        let select = &part.select;
        let reads_made = |one: &Relation| self.made.contains(&one.table);
        if !self.view_mode() && (!select.joins.is_empty() || select.relations().any(reads_made)) {
            let version = self.version();
            let mut again = part.take(version);
            let found = match self.select_beside(select, &mut again) {
                Some(result) => Ok(Evaluated::typed(result, Vec::new())),
                None => self.evaluate_again(select, &mut again),
            };
            part.leave(version, again);
            return found;
        }
        self.evaluate(select)
    }

    /// What the pages of the database are as of, where that is known.
    pub(super) fn version(&self) -> Option<(u64, u32)> {
        self.paged.as_ref()?.stored.version()
    }

    /// What a `SELECT` gives that reads tables made for the query, or that
    /// joins some, where those of the database are read from the pages.
    fn select_beside(&mut self, select: &Select, again: &mut Again) -> Option<ResultSet> {
        if self.view_depth != 0 || self.schema_only {
            return None;
        }
        let paged = self.paged.as_mut()?;
        let (mut made, mut stored): (Vec<&Table>, Vec<&String>) = Default::default();
        for name in select.relations().map(|relation| &relation.table) {
            match self.made.contains(name) {
                true if made.iter().any(|table| table.name == *name) => {}
                true => made.push(self.db.tables.get(name)?),
                false => stored.push(name),
            }
        }
        // Once they were copied the copies are read, which costs less.
        let is_copied = |name: &&String| self.db.tables.contains_key(*name);
        if !stored.is_empty() && stored.iter().all(is_copied) {
            return None;
        }
        // As in `select_on_pages`, and in `select_of_parts`.
        let was_read = |name: &&String| match made.is_empty() {
            true => self.db.tables.contains_key(*name) || paged.passed.contains(*name),
            false => (paged.joined.get(*name)).is_some_and(|times| *times >= WHOLE),
        };
        let may_read_whole = !stored.iter().any(was_read);
        let _running = clock::start();
        let found = (paged.stored).select_beside(select, &made, may_read_whole, again)?;
        if again.reads_whole() {
            for name in stored {
                match made.is_empty() {
                    true => drop(paged.passed.insert(name.clone())),
                    false => *paged.joined.entry(name.clone()).or_default() += 1,
                }
            }
        }
        Some(found)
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
        let tables = read.iter().filter(|name| paged.stored.has(name));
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

    /// What a `SELECT` with subqueries that read its row gives, where that is
    /// run on the pages. All that it reads are tables of the database. It may be
    /// all of the statement.
    pub(super) fn for_each(&self, asked: WithSubqueries, is_all: bool) -> Option<ResultSet> {
        self.paged.as_ref()?.stored.for_each(asked, is_all)
    }

    /// Whether there may be anything that [`Self::for_each`] gives.
    pub(super) fn may_run_each(&self) -> bool {
        !self.schema_only
            && self.view_depth == 0
            && (self.paged.as_ref()).is_some_and(|paged| paged.stored.may_run_each())
    }

    /// What a `SELECT` of several tables gives, where those of the database
    /// that it reads need not be copied: of each, only the rows that may be in
    /// the result are read, and only the columns that it needs. `None` where
    /// they are copied, as it or others read them whole too often.
    fn select_of_parts(&mut self, select: &Select) -> Result<Option<ResultSet>, FerrousDBError> {
        if select.joins.is_empty() || self.schema_only || self.view_depth != 0 {
            return Ok(None);
        }
        let Some(stored) = self.paged.as_ref().map(|paged| paged.stored) else {
            return Ok(None);
        };
        let is_here = |name: &String| self.db.tables.contains_key(name);
        if select.relations().all(|relation| is_here(&relation.table)) {
            return Ok(None);
        }
        // Which rows are read is told by what does not fail for the types.
        let mut made = (select.relations())
            .filter(|relation| self.made.contains(&relation.table))
            .filter_map(|relation| self.db.tables.get(&relation.table));
        if !made.all(has_its_types) {
            return Ok(None);
        }
        for relation in select.relations() {
            self.count_read(&relation.table);
        }
        let _running = clock::start();
        let mut sources = Vec::new();
        let mut unread: Vec<(usize, &str, usize)> = Vec::new();
        for (at, relation) in select.relations().enumerate() {
            let name = relation.table.as_str();
            let known = match self.db.tables.get(name) {
                Some(table) => Some((table, self.db.indexes_on(name))),
                None => stored.lent(name),
            };
            let (table, indexes, rows_known) = match known {
                Some((table, indexes)) => (Cow::Borrowed(table), indexes, true),
                None => {
                    let Some((columns, rows)) = stored.columns(name).zip(stored.rows(name)) else {
                        return Ok(None);
                    };
                    unread.push((at, name, rows));
                    let table = Table::new(name.to_string(), columns.to_vec());
                    (Cow::Owned(table), Vec::new(), false)
                }
            };
            sources.push(Source {
                qualifier: relation.qualifier().to_string(),
                table,
                indexes,
                rows_known,
            });
        }
        let mut sources = Sources::new(sources);
        let prepared = Prepared::new(select, &sources)?;
        let columns = prepared.columns_read();
        let mut read_whole = Vec::new();
        while !unread.is_empty() {
            // First one that is looked up by a few values, as its rows may
            // tell the few of the next one, and then the smallest.
            let wanted = unread.iter().enumerate().map(|(place, (at, name, rows))| {
                let few = (rows / LOOKED_UP.0).clamp(wanted::FEW, LOOKED_UP.1);
                let wanted = prepared.wanted_of(&sources, *at, *rows, few, true);
                let looked_up = wanted.iter().any(|one| self.is_looked_up(name, one));
                (!looked_up, *rows, place, wanted)
            });
            let Some((_, _, place, wanted)) = wanted.min_by_key(|one| (one.0, one.1)) else {
                break;
            };
            let (at, name, _) = unread.remove(place);
            let schema = stored.columns(name).unwrap_or_default();
            let mut needed: Vec<usize> = sources.positions(at, &columns).into_iter().collect();
            needed.sort_unstable();
            let wanted: Vec<Condition> = wanted.into_iter().map(|one| one.condition).collect();
            let part = part_of(name, schema, &needed, &wanted)?;
            let found = stored.select_part(&part).map(|found| found.rows);
            let found = match found {
                Some(rows) => Some(rows),
                None => one_by_one(stored, name, &needed, &wanted)?,
            };
            let rows = match found {
                Some(rows) => rows,
                None => {
                    let paged = self.paged.as_ref();
                    let times = paged.and_then(|paged| paged.joined.get(name));
                    if times.is_some_and(|times| *times >= WHOLE) {
                        return Ok(None);
                    }
                    let Some(found) = stored.select_whole(&part) else {
                        return Ok(None);
                    };
                    read_whole.push(name);
                    found.rows
                }
            };
            sources.fill_columns(at, &needed, rows);
        }
        let found = prepared.run(sources)?;
        if let Some(paged) = &mut self.paged {
            for name in read_whole {
                *paged.joined.entry(name.to_string()).or_default() += 1;
            }
        }
        Ok(Some(found))
    }

    /// Whether what is wanted of a table of the database is to be looked up in
    /// an index of it.
    fn is_looked_up(&self, name: &str, wanted: &Wanted) -> bool {
        let Some((Column { slot, .. }, _)) = wanted.condition.one_of() else {
            return false;
        };
        let Some(paged) = &self.paged else {
            return false;
        };
        let columns = paged.stored.columns(name).unwrap_or_default();
        let Some(column) = slot.and_then(|slot| match slot {
            Slot::Column(at) => columns.get(at),
            Slot::RowId | Slot::Given(_) => None,
        }) else {
            return false;
        };
        let is_key = |one: &Constraint| matches!(one, Constraint::PrimaryKey | Constraint::Unique);
        column.constraints.iter().any(is_key) || paged.stored.is_indexed(name, &column.name)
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
        for relation in select.relations() {
            self.record(&relation.table);
        }
        let views = self.views_read_by(select)?;
        self.db.select_at_depth(
            select,
            !self.schema_only,
            self.view_depth,
            views.as_ref().unwrap_or(&self.db),
        )
    }

    fn views_read_by(&self, select: &Select) -> Result<Option<FerrousDB>, FerrousDBError> {
        if self.made.is_empty() || self.db.views.is_empty() {
            return Ok(None);
        }
        let views = relations(select)
            .into_iter()
            .filter(|name| self.is_view(name))
            .collect();
        self.view_database(views)
    }

    /// A stored view resolves its own names against the database, outside
    /// the scope of any CTEs in the query that reads the view.
    fn view_database(&self, mut names: Vec<String>) -> Result<Option<FerrousDB>, FerrousDBError> {
        if names.is_empty()
            || !self.made.iter().any(|name| {
                self.hidden.contains_key(name)
                    || self.db.views.contains_key(name)
                    || self
                        .paged
                        .as_ref()
                        .is_some_and(|paged| paged.stored.has(name))
            })
        {
            return Ok(None);
        }

        let mut db = FerrousDB::in_memory();
        let mut seen = HashSet::new();
        while let Some(name) = names.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            let table = if self.made.contains(&name) {
                self.hidden.get(&name).map(|(table, _)| table)
            } else {
                self.db.tables.get(&name)
            };
            if let Some(table) = table {
                db.tables.insert(name, table.clone());
            } else if let Some(paged) = self.paged.as_ref().filter(|paged| paged.stored.has(&name))
            {
                if let Some(table) = paged.stored.table(&name)? {
                    db.tables.insert(name, table);
                }
            } else if let Some(view) = self.db.views.get(&name) {
                names.extend(view.referenced_names());
                db.views.insert(name, view.clone());
            }
        }
        Ok(Some(db))
    }

    /// Hides the table of the database called `name`, over which one is made
    /// for the query. Its indexes are not of the rows of that one.
    fn hide(&mut self, name: &str) {
        let stored = (self.paged.as_ref()).is_some_and(|paged| paged.stored.has(name));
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
        if self.db.tables.contains_key(name) || !paged.stored.has(name) {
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
                || (self.paged.as_ref()).is_some_and(|paged| paged.stored.has(&name));
            if !is_table {
                if let Some(view) = self.db.views.get(&name) {
                    let of_view = || view.referenced_names();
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
            self.count_read(name);
        }
        Ok(())
    }

    /// Counts a `SELECT` that reads the copy of a table of the database, if
    /// there is one, and makes its indexes if there were many.
    fn count_read(&mut self, name: &str) {
        let times = self.paged.as_mut().and_then(|paged| {
            let times = paged.read.get_mut(name)?;
            *times += 1;
            Some(*times)
        });
        if times.is_some_and(|times| times >= OFTEN) {
            self.index(name);
        }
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
        for (index_name, mut index) in paged.stored.indexes(name) {
            // One that has no place for a row is left out, and what would
            // ask it reads the table.
            if index.try_rebuild(table).is_ok() {
                self.db.indexes.insert(index_name, index);
            }
        }
    }
}

/// The tables that the step of a recursion reads, but for the rows of the step
/// before: those of the database, and those made for the query that it names
/// before and after them.
pub(super) struct Beside<'t> {
    stored: &'t dyn Stored,
    before: Vec<&'t Table>,
    after: Vec<&'t Table>,
}

impl Beside<'_> {
    /// What the step gives for the rows in `working`. There is `None` where it
    /// has to be run in another way.
    pub(super) fn select(
        &self,
        step: &Select,
        working: &Table,
        again: &mut Again,
    ) -> Option<ResultSet> {
        let _running = clock::start();
        if self.before.is_empty() && self.after.is_empty() {
            return self.stored.select_beside(step, &[working], true, again);
        }
        let made = self.before.iter().chain([&working]).chain(&self.after);
        let made: Vec<&Table> = made.copied().collect();
        self.stored.select_beside(step, &made, true, again)
    }
}

fn relations(select: &Select) -> Vec<String> {
    let relations = select.relations();
    relations.map(|relation| relation.table.clone()).collect()
}

/// What [`part_of`] selects, looked up by one value after another where a
/// column has to have one of a few. `None` if that is not done sooner than
/// reading the table whole, or no index tells where they are.
fn one_by_one(
    stored: &dyn Stored,
    name: &str,
    needed: &[usize],
    wanted: &[Condition],
) -> Result<Option<Vec<Vec<Option<DataType>>>>, FerrousDBError> {
    let columns = stored.columns(name).unwrap_or_default();
    let rows = stored.rows(name).unwrap_or(0);
    let few = |one: &Condition| {
        let (column, values) = one.one_of()?;
        let values: Vec<DataType> = values.into_iter().cloned().collect();
        (values.len() > 1 && values.len() <= rows / ONE_BY_ONE).then(|| (column.clone(), values))
    };
    let sought = wanted.iter().enumerate();
    let sought = sought.filter_map(|(at, one)| few(one).map(|few| (at, few)));
    let Some((at, (column, values))) = sought.min_by_key(|(_, (_, values))| values.len()) else {
        return Ok(None);
    };
    // The rows of a value are where they are in the table, and not before or
    // after those of another.
    if columns.iter().any(|column| column.name == ROW_ID) {
        return Ok(None);
    }
    let mut wanted = wanted.to_vec();
    let mut found = Vec::new();
    for value in values {
        let column = Scalar::Column(column.clone());
        wanted[at] = Condition::Compare(column, Comparison::Eq, Scalar::Value(value));
        let mut part = part_of(name, columns, needed, &wanted)?;
        part.items.push(SelectItem::Term {
            term: Term::Column(ROW_ID.to_string()),
            alias: None,
        });
        match stored.select_part(&part) {
            Some(rows) => found.extend(rows.rows),
            None => return Ok(None),
        }
    }
    found.sort_unstable_by(|one, other| one.last().cmp(&other.last()));
    for row in &mut found {
        row.pop();
    }
    Ok(Some(found))
}

/// The `SELECT` of the columns at `needed` of a table, and of the rows that
/// what is wanted of it is true for.
fn part_of(
    name: &str,
    columns: &[ColumnSchema],
    needed: &[usize],
    wanted: &[Condition],
) -> Result<Select, FerrousDBError> {
    let mut conditions = Vec::new();
    for condition in wanted {
        let mut condition = condition.clone();
        // What it was written as is of the statement that wants it.
        condition.change(&mut |scalar| {
            if let Scalar::Column(column) = scalar {
                if let Some(Slot::Column(at)) = column.slot {
                    *column = Column::named(&columns[at].name);
                }
            }
            Ok(false)
        })?;
        // One that no text says, as that of a NULL of a type, is left out: the
        // statement tests the rows again, and only reads more of them here.
        conditions.extend(condition.to_sql());
    }
    let condition = match conditions.as_slice() {
        [_] => conditions.pop(),
        [] => None,
        _ => Some(format!("({})", conditions.join(") AND ("))),
    };
    let term = |term: Term| SelectItem::Term { term, alias: None };
    let needed = needed.iter().map(|at| &columns[*at].name);
    let mut items: Vec<SelectItem> = needed
        .map(|name| term(Term::Column(name.clone())))
        .collect();
    if items.is_empty() {
        // Only how many rows there are is asked.
        items.push(term(Term::Expr("1".to_string())));
    }
    Ok(Select {
        from: Some(Relation {
            table: name.to_string(),
            alias: None,
        }),
        joins: Vec::new(),
        condition,
        distinct: false,
        items,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: 0,
    })
}
