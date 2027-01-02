//! Running the queries that are more than one `SELECT` of tables: those with
//! `WITH`, `UNION`, a subquery or a window function.
//!
//! A connection keeps the last ones that it read, by their text, so that one
//! that is run again is not read again.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, PoisonError, Weak},
};

use ferrous_storage::PageReader;

use super::{execute_select_paged, Connection, StoredTables};
use crate::core::{
    advanced_sql::{
        execute_advanced_sql_stored,
        kept::{Parts, ReadQuery},
    },
    clock,
    error_handling::FerrousDBError,
    paged::{CatalogState, PagedReadView},
    paged_join::{ForEach, Keeping},
    query::ResultSet,
    view::View,
};

/// The most queries that a connection keeps, and the longest text of one, in
/// bytes.
const KEPT: usize = 16;
const LONGEST: usize = 16 * 1024;

/// The queries that a connection read last.
#[derive(Default)]
pub(super) struct ReadQueries(Mutex<Queries>);

#[derive(Default)]
struct Queries {
    /// Each with when it was last asked for.
    kept: Vec<(u64, Arc<KeptQuery>)>,
    times: u64,
}

/// A query that was read, and what is known of it in a database.
struct KeptQuery {
    sql: String,
    read: ReadQuery,
    known: Mutex<Option<Arc<Known>>>,
}

/// What a query has to do with the tables and views of a catalog.
struct Known {
    /// It is another one as soon as anything in it changes, and while it is
    /// held here none is in its place.
    catalog: Weak<CatalogState>,
    parts: Parts,
    /// How all of it is run, where it is a `SELECT` with subqueries that is
    /// planned with them, once that was asked. There is none of any other.
    each: OnceLock<Option<ForEach>>,
}

impl ReadQueries {
    /// The query that `sql` is, which is read if it is not one of the last
    /// ones. There is `None` of one that is not kept.
    fn find(&self, sql: &str) -> Result<Option<Arc<KeptQuery>>, FerrousDBError> {
        if sql.len() > LONGEST {
            return Ok(None);
        }
        let mut queries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        queries.times += 1;
        let now = queries.times;
        let mut kept = queries.kept.iter_mut();
        if let Some((last, query)) = kept.find(|(_, one)| one.sql == sql) {
            *last = now;
            return Ok(Some(Arc::clone(query)));
        }
        drop(queries);
        let Some(read) = ReadQuery::of(sql)? else {
            return Ok(None);
        };
        let query = Arc::new(KeptQuery {
            sql: sql.to_string(),
            read,
            known: Mutex::default(),
        });
        let one = (now, Arc::clone(&query));
        let mut queries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if queries.kept.len() < KEPT {
            queries.kept.push(one);
        } else if let Some(oldest) = queries.kept.iter_mut().min_by_key(|one| one.0) {
            *oldest = one;
        }
        Ok(Some(query))
    }
}

impl KeptQuery {
    fn known(&self, view: &PagedReadView, catalog: &Arc<CatalogState>) -> Arc<Known> {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        let is_of = |known: &&Arc<Known>| Weak::as_ptr(&known.catalog) == Arc::as_ptr(catalog);
        if let Some(known) = known.as_ref().filter(is_of) {
            return Arc::clone(known);
        }
        let of_this = Arc::new(Known {
            catalog: Arc::downgrade(catalog),
            parts: self.read.parts(&StoredTables::new(view, catalog)),
            each: OnceLock::new(),
        });
        *known = Some(Arc::clone(&of_this));
        of_this
    }
}

impl Known {
    fn run(
        &self,
        view: &PagedReadView,
        catalog: &Arc<CatalogState>,
    ) -> Result<ResultSet, FerrousDBError> {
        let each = self.each.get();
        if let Some(Some(each)) = each {
            let _running = clock::start();
            if let Ok(Some(found)) = each.run(view, catalog) {
                return Ok(found);
            }
        }
        let stored = StoredTables {
            version: Some(view.version()),
            keeps: Some(Keeping::new(matches!(each, Some(None)))),
            ..StoredTables::new(view, catalog)
        };
        if let Some((select, found)) = self.parts.only_select(&stored) {
            return match found {
                Some(rows) => Ok(rows),
                None => execute_select_paged(view, catalog.as_ref(), select),
            };
        }
        let found = self.parts.run(views_of(catalog), &stored)?;
        if let Some(each) = stored.keeps.and_then(Keeping::told) {
            // Who ran it in the meantime found out the same.
            let _ = self.each.set(each);
        }
        Ok(found)
    }
}

/// The views of a database, as a query reads them.
pub(super) fn views_of(catalog: &CatalogState) -> HashMap<String, View> {
    let views = catalog.views.iter();
    views
        .map(|(name, meta)| (name.clone(), meta.view.clone()))
        .collect()
}

impl Connection {
    pub(super) fn run_extended_query(&self, sql: &str) -> Result<ResultSet, FerrousDBError> {
        let kept = self.read_queries.find(sql)?;
        if let Some(active) = &self.active_tx {
            let (reader, catalog) = (&active.tx, &active.catalog);
            return match kept {
                Some(query) => {
                    let stored = StoredTables::new(reader, catalog);
                    query.read.parts(&stored).run(views_of(catalog), &stored)
                }
                None => execute_extended_paged(reader, catalog, sql),
            };
        }
        let view = self.db.backend.begin_read()?;
        let catalog = self.db.load_catalog_shared(&view)?;
        match kept {
            Some(query) => query.known(&view, &catalog).run(&view, &catalog),
            None => execute_extended_paged(&view, &catalog, sql),
        }
    }
}

/// Runs a query with `WITH`, `UNION`, a subquery or a window function. The
/// rows of a table are copied only when a part of it has to read them all,
/// once for the query.
pub(super) fn execute_extended_paged<R: PageReader + Sync>(
    reader: &R,
    catalog: &CatalogState,
    sql: &str,
) -> Result<ResultSet, FerrousDBError> {
    let stored = StoredTables::new(reader, catalog);
    execute_advanced_sql_stored(views_of(catalog), &stored, sql)
}
