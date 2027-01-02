//! How a `SELECT` was run the last time, kept with the statement that it is of.
//!
//! Most of the time of one that finds a few rows by their keys goes to finding
//! out how to, and much of the rest to asking for the pages that the rows are
//! in. A statement that is run again on the same database is run in the same
//! way, and finds the pages at hand that it read the last time if nothing was
//! written since.
//!
//! A join is planned in the same way whether or not its plan is kept. One table
//! is not: it has its own ways to be read, and only one that is looked up by an
//! index is run as a join of one table, from the second time on, so that a
//! statement that is run once costs what it did.

use std::sync::{Arc, Mutex, MutexGuard, TryLockError, Weak};

use crate::core::{
    error_handling::FerrousDBError,
    known,
    paged::{CatalogState, PagedReadView},
    planner::{CostBasedPlanner, PhysicalPlan},
    query::{ResultSet, Select},
    row::DataType,
};

use super::{
    any_values::kinds_of,
    run::{run_again, AtHand, PagesAtHand},
    How, JoinPlan,
};

/// How a statement was run the last time, and what is kept of that. Each thread
/// that runs it at the same time as another has one of its own, if there is one
/// left.
#[derive(Default)]
pub(crate) struct Remembered([Mutex<Option<Box<Last>>>; 4]);

struct Last {
    /// Of what it was planned for. It is another one as soon as anything in
    /// it changes, and while it is held here none is in its place.
    catalog: Weak<CatalogState>,
    /// How often it was run since without a plan that is kept.
    times: u32,
    values: Vec<Option<DataType>>,
    way: Way,
    any_values: AnyValues,
    /// How often it was looked for a plan for any values.
    tries: u32,
    at_hand: AtHand,
}

/// How it is run with the last values that it was planned for.
enum Way {
    Unknown,
    /// Not by a plan that is kept here.
    Other,
    Plan(Box<JoinPlan>),
}

/// How it is run with any values of some types.
enum AnyValues {
    Unknown,
    /// That depends on the values.
    Other(Vec<&'static str>),
    Plan(Vec<&'static str>, Box<JoinPlan>),
}

/// After how many runs on the same tables it is found out how to run a
/// statement of one table faster, which takes about as long as they did.
const RUNS: u32 = 4;

/// The most times that a plan for any values is looked for.
const TRIES: u32 = 4;

fn are_of(kinds: &[&'static str], values: &[Option<DataType>]) -> bool {
    kinds.len() == values.len()
        && kinds.iter().zip(values).all(|(kind, value)| {
            let value = value.as_ref();
            value.is_some_and(|value| value.get_type() == *kind)
        })
}

/// What [`Remembered::run`] makes of a statement.
pub(crate) enum Ran {
    Rows(ResultSet),
    /// It is to be run as if nothing was kept, with its values, and it is to be
    /// found out how to run it if it `is_due`.
    Not {
        values: Vec<Option<DataType>>,
        is_due: bool,
    },
}

impl Last {
    fn new(catalog: &Arc<CatalogState>) -> Self {
        Last {
            catalog: Arc::downgrade(catalog),
            times: 0,
            values: Vec::new(),
            way: Way::Unknown,
            any_values: AnyValues::Unknown,
            tries: 0,
            at_hand: AtHand::default(),
        }
    }

    /// The one that is `kept`, or a new one if that is of other tables.
    fn of<'k>(kept: &'k mut Option<Box<Last>>, catalog: &Arc<CatalogState>) -> &'k mut Last {
        let is_it = |last: &Last| Weak::as_ptr(&last.catalog) == Arc::as_ptr(catalog);
        if !kept.as_deref().is_some_and(is_it) {
            *kept = None;
        }
        kept.get_or_insert_with(|| Box::new(Last::new(catalog)))
    }

    /// The plan for these values, if it is known, and what the last run of it
    /// left at hand.
    fn plan(&mut self, values: &[Option<DataType>]) -> Option<(&JoinPlan, &mut AtHand)> {
        let plan = match (&self.any_values, &self.way) {
            (AnyValues::Plan(kinds, plan), _) if are_of(kinds, values) => plan,
            (_, Way::Plan(plan)) if self.values == values => plan,
            _ => return None,
        };
        Some((plan, &mut self.at_hand))
    }

    /// Whether something may come of planning it with these values, and not in
    /// the way in which it is run when nothing is kept.
    fn is_due(&self, select: &Select, values: &[Option<DataType>]) -> bool {
        if matches!(self.way, Way::Other) && self.values == values {
            return false;
        }
        !select.joins.is_empty()
            || (self.times >= RUNS && (values.is_empty() || self.may_take_any(values)))
    }

    /// Whether there may be a plan for any values of the types of these, which
    /// was not looked for.
    fn may_take_any(&self, values: &[Option<DataType>]) -> bool {
        let is_known = match &self.any_values {
            AnyValues::Unknown => false,
            AnyValues::Other(kinds) | AnyValues::Plan(kinds, _) => are_of(kinds, values),
        };
        !is_known && self.tries < TRIES && !values.is_empty() && !values.contains(&None)
    }
}

impl Remembered {
    /// What is kept for who runs it now, if anything can be.
    fn one(&self) -> Option<MutexGuard<'_, Option<Box<Last>>>> {
        self.0.iter().find_map(|one| match one.try_lock() {
            Ok(one) => Some(one),
            Err(TryLockError::Poisoned(one)) => Some(one.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        })
    }

    /// Runs `select`, which it is of, with these values, if how to is known.
    pub(crate) fn run(
        &self,
        view: &PagedReadView,
        catalog: &Arc<CatalogState>,
        select: &Select,
        mut values: Vec<Option<DataType>>,
        pages: &mut PagesAtHand,
    ) -> Result<Ran, FerrousDBError> {
        let mut is_due = false;
        if let Some(mut kept) = self.one() {
            let last = Last::of(&mut kept, catalog);
            if let Some((plan, at_hand)) = last.plan(&values) {
                if let Some(rows) = run_again(view, catalog, plan, &mut values, pages, at_hand)? {
                    return Ok(Ran::Rows(rows));
                }
            } else {
                last.times = last.times.saturating_add(1);
                is_due = last.is_due(select, &values);
            }
        }
        Ok(Ran::Not { values, is_due })
    }

    /// Finds out how to run `select` with these values, keeps that, and runs it
    /// so.
    fn find_out(
        &self,
        view: &PagedReadView,
        catalog: &Arc<CatalogState>,
        select: &Select,
        values: &[Option<DataType>],
        pages: &mut PagesAtHand,
    ) -> Result<Option<ResultSet>, FerrousDBError> {
        let Some(mut kept) = self.one() else {
            return Ok(None);
        };
        let last = Last::of(&mut kept, catalog);
        let plan = match select.joins.is_empty() {
            true => JoinPlan::of_one(catalog, select),
            false => JoinPlan::new(catalog, select),
        };
        // The first time there is no telling if it is run with others.
        if last.times > 1 && last.may_take_any(values) {
            if let Some(kinds) = kinds_of(values) {
                let how = match plan.as_ref().is_some_and(JoinPlan::is_by_entries) {
                    true => How::ByEntries,
                    false => How::Once,
                };
                let any =
                    known::for_any_values(|| JoinPlan::beside(catalog, select, &[], how, &kinds));
                let any = any.zip(plan.as_ref());
                let any = any.and_then(|(any, plan)| any.like(plan, catalog, &kinds));
                let any = any.and_then(|any| any.place_given(kinds.len()));
                last.tries += 1;
                last.any_values = match any {
                    Some(any) => AnyValues::Plan(kinds, Box::new(any)),
                    None => AnyValues::Other(kinds),
                };
            }
        }
        last.values = values.to_vec();
        let Some(plan) = plan else {
            last.way = Way::Other;
            return Ok(None);
        };
        let rows = run_again(view, catalog, &plan, &mut [], pages, &mut last.at_hand);
        last.way = Way::Plan(Box::new(plan));
        rows
    }
}

/// Finds out how to run `select` in a way that is kept, and runs it so, if it is
/// the statement that is running: see [`Remembered::run`]. Otherwise, and where
/// it is not run so, there is `None`.
pub(crate) fn find_out(
    view: &PagedReadView,
    catalog: &Arc<CatalogState>,
    select: &Select,
    pages: &mut PagesAtHand,
) -> Result<Option<ResultSet>, FerrousDBError> {
    known::plan_of(select, |kept, values| {
        kept.find_out(view, catalog, select, values, pages)
    })
    .unwrap_or(Ok(None))
}

impl JoinPlan {
    /// How `select`, which is of one table, is run if an index finds its rows,
    /// and it is the one that would be asked if nothing was kept.
    fn of_one(catalog: &CatalogState, select: &Select) -> Option<JoinPlan> {
        match CostBasedPlanner::plan_select(catalog, select).ok()? {
            PhysicalPlan::IndexPrefixScan { ranges, .. } => {
                JoinPlan::by_ranges(catalog, select, &ranges)
            }
            PhysicalPlan::IndexOnlyRangeCount { ranges, .. } => {
                let mut plan = JoinPlan::beside(catalog, select, &[], How::Once, &[])?;
                let own = &mut plan.steps.first_mut()?.own;
                (own.ranges, own.cover) = (ranges, None);
                plan.counts_entries = true;
                plan.counts.then_some(plan)
            }
            PhysicalPlan::PagedJoin { plan } => Arc::into_inner(plan),
            _ => None,
        }
    }
}
