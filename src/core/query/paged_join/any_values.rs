//! Plans that are right whatever the values of the parameters are.
//!
//! Finding out how to run a statement takes longer than running it, when it
//! finds a few rows by their keys, and most often it is found out to be the same
//! for other values. So a statement that is run with others is planned once more
//! with their types alone ([`Slot::Given`]), and where that gives the same plan
//! the values are put after those of the columns in the row that the plan makes,
//! where its conditions find them.
//!
//! It is done only for what is compared with a column of its own type, which
//! reads the same whatever it is.

use ferrous_storage::PageId;

use crate::core::{
    condition::Condition,
    join::Sources,
    paged::CatalogState,
    planner::IndexKeyRange,
    row::{DataType, Slot},
    scalar::{Column, Columns, Scalar},
    table::canonical_type,
};

use super::{sought::Sought, By, JoinPlan, Kept, Key, Place};

/// The place of a value that is given, if it is one.
fn given(scalar: &Scalar) -> Option<Slot> {
    match scalar {
        Scalar::Column(Column {
            slot: Some(slot @ Slot::Given(_)),
            ..
        }) => Some(*slot),
        _ => None,
    }
}

/// Whether a condition says the same of each value that it is given as it does
/// with the value written in it.
pub(super) fn can_take(condition: &Condition, sources: &Sources) -> bool {
    // Whether all of them are compared with a column of their type, and one is
    // given.
    let are_alike = |column: &Scalar, others: &[&Scalar]| {
        let Scalar::Column(Column {
            slot: Some(slot @ Slot::Column(_)),
            ..
        }) = column
        else {
            return false;
        };
        let kind = sources.kind(*slot);
        kind.is_some()
            && others.iter().all(|other| match given(other) {
                Some(slot) => sources.kind(slot) == kind,
                None => !has_given(other),
            })
    };
    match condition {
        Condition::And(parts) | Condition::Or(parts) => {
            parts.iter().all(|part| can_take(part, sources))
        }
        Condition::Not(inner) => can_take(inner, sources),
        Condition::Compare(left, _, right)
            if are_alike(left, &[right]) || are_alike(right, &[left]) =>
        {
            true
        }
        Condition::Between {
            operand, low, high, ..
        } if are_alike(operand, &[low, high]) => true,
        other => !asks_given(other),
    }
}

fn has_given(scalar: &Scalar) -> bool {
    let mut found = false;
    scalar.visit(&mut |one| found |= given(one).is_some());
    found
}

/// Whether a condition asks for something that is given.
fn asks_given(condition: &Condition) -> bool {
    let mut found = false;
    condition.visit(&mut |scalar| found |= given(scalar).is_some());
    found
}

/// The first columns of the index at `root`, and whether each is descending.
fn columns_of(catalog: &CatalogState, root: PageId) -> Option<Vec<(&str, bool)>> {
    let mut indexes = catalog.indexes.values().chain(catalog.key_indexes.values());
    indexes
        .find(|index| index.root_page == root)?
        .plain_columns()
}

/// The type of each value, unless one is NULL: that one has none, and is
/// equal to nothing.
pub(super) fn kinds_of(values: &[Option<DataType>]) -> Option<Vec<&'static str>> {
    let kinds = values.iter().map(|value| Some(value.as_ref()?.get_type()));
    kinds.collect()
}

impl JoinPlan {
    /// The plan that reads the same tables as `other` in the same order and by
    /// the same indexes, where it is this one, and the same ranges of them, made
    /// of what is given, which has these types.
    pub(super) fn like(
        mut self,
        other: &JoinPlan,
        catalog: &CatalogState,
        kinds: &[&'static str],
    ) -> Option<JoinPlan> {
        if self.steps.len() != other.steps.len() || self.sorted != other.sorted {
            return None;
        }
        let mut starts = Vec::with_capacity(self.tables.len());
        let mut width = 0;
        for table in &self.tables {
            let Place::Stored(at) = table.place else {
                return None;
            };
            let meta = catalog.tables.at(at)?;
            starts.push((width, meta));
            width += meta.schema.len();
        }
        self.counts_entries = other.counts_entries;
        for (step, other) in self.steps.iter_mut().zip(&other.steps) {
            let is_same = step.table == other.table
                && match (&step.by, &other.by) {
                    (By::Index { lookup: one, .. }, By::Index { lookup: other, .. }) => {
                        one.root == other.root && one.keys.len() == other.keys.len()
                    }
                    (By::Kept(_), By::Kept(_)) | (By::Reading(_), By::Reading(_)) => true,
                    _ => self.counts_entries,
                }
                && match (&step.own.sorted, &other.own.sorted) {
                    (Some(one), Some(other)) => one.root == other.root,
                    (None, None) => true,
                    _ => false,
                };
            if !is_same {
                return None;
            }
            // Those of a table that is looked up in an index are not read.
            if matches!(&step.by, By::Index { .. }) && !self.counts_entries {
                continue;
            }
            let [range] = other.own.ranges.as_slice() else {
                // With these values an index may find a few of the rows, which
                // is for who plans with them to say. One that is read in its
                // order is read until there are enough, whatever they are.
                let is_all_read = step.own.sorted.is_none();
                if !other.own.ranges.is_empty()
                    || (is_all_read && step.own.all.iter().any(asks_given))
                {
                    return None;
                }
                continue;
            };
            let (start, meta) = starts[step.table];
            let columns = columns_of(catalog, range.root_page)?.into_iter();
            let columns = columns.map(|(name, descending)| {
                let at = meta.position(name)?;
                let kind = canonical_type(&meta.schema[at].data_type)?;
                Some((start + at, kind, descending))
            });
            let columns: Vec<_> = columns.collect::<Option<_>>()?;
            let sought = Sought::new(range, &columns, &step.own.all, kinds)?;
            if self.counts_entries && !sought.is_all {
                return None;
            }
            (step.own.sought, step.own.cover) = (Some(sought), None);
        }
        Some(self)
    }

    /// Puts what it is given after the columns, in the row that it makes. Is
    /// `None` if something of it is computed where that row is not.
    pub(super) fn place_given(mut self, count: usize) -> Option<JoinPlan> {
        let width = self.width;
        self.width += count;
        self.given = count;
        let put = |scalar: &mut Scalar| {
            if let Scalar::Column(Column {
                slot: Some(slot), ..
            }) = scalar
            {
                if let Slot::Given(at) = *slot {
                    *slot = Slot::Column(width + at);
                }
            }
            Ok(false)
        };
        let put_all = |conditions: &mut Vec<Condition>| {
            for condition in conditions {
                condition.change(&mut { put }).ok()?;
            }
            Some(())
        };
        let put_key = |key: &mut Key| {
            if let Some(Slot::Given(at)) = given(&key.from) {
                key.place = (key.kind == "INTEGER").then_some(width + at);
            }
            key.from.change(&mut { put }).ok()
        };
        let put_kept = |kept: &mut Kept| {
            for (key, own) in &mut kept.keys {
                put_key(key)?;
                if has_given(own) {
                    return None;
                }
            }
            put_all(&mut kept.tests)
        };
        put_all(&mut self.before)?;
        for step in &mut self.steps {
            let own = &mut step.own;
            for conditions in [&mut step.gate, &mut own.tests, &mut own.all, &mut step.then] {
                put_all(conditions)?;
            }
            match &mut step.by {
                By::Reading(rows) | By::Computed(rows) => put_all(&mut rows.tests)?,
                By::Kept(kept) => put_kept(kept)?,
                By::Index {
                    lookup, instead, ..
                } => {
                    lookup.keys.iter_mut().try_for_each(put_key)?;
                    put_all(&mut lookup.rows.tests)?;
                    if let Some((_, kept)) = instead {
                        put_kept(kept)?;
                    }
                }
            }
        }
        Some(self)
    }

    /// Whether all it reads is one table, and it finds its rows by these ranges.
    pub(super) fn is_by(&self, ranges: &[IndexKeyRange]) -> bool {
        let ([step], [first, ..]) = (self.steps.as_slice(), ranges) else {
            return false;
        };
        let own = &step.own;
        match &step.by {
            By::Index { lookup, .. } => ranges.len() == 1 && lookup.root == first.root_page,
            By::Reading(_) if own.cover.is_none() => {
                own.ranges.len() == ranges.len()
                    && own.ranges.iter().zip(ranges).all(|(one, other)| {
                        (one.root_page, &one.low, &one.high)
                            == (other.root_page, &other.low, &other.high)
                    })
            }
            _ => false,
        }
    }
}
