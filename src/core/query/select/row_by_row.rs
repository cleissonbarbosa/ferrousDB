//! A `SELECT` that gives a row of its result for each row of one table, or
//! none, and looks at no other row for it.

use super::*;

impl Prepared {
    /// What it computes of each row that its `WHERE` is true of, where that is
    /// all it does: it reads one table, and has no groups, order, `DISTINCT`,
    /// `LIMIT` or `OFFSET`.
    pub(crate) fn row_by_row(self) -> Option<(Option<Condition>, Vec<Scalar>)> {
        let Prepared {
            joins,
            filter,
            wanted,
            query,
        } = self;
        let Query {
            outputs: _,
            grouping,
            plan,
        } = query;
        let Plan {
            outputs,
            order,
            distinct,
            limit,
            offset,
        } = plan;
        let each = joins.is_empty() && grouping.is_none() && order.is_empty() && !distinct;
        if !each || limit.is_some() || offset > 0 {
            return None;
        }
        let wanted = wanted.into_iter().map(|one| one.condition);
        let filter = Condition::all(filter.into_iter().chain(wanted));
        Some((filter, outputs))
    }
}
