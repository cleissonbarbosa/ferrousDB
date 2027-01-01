//! Whether what may fail does, for the rows that there are.

use super::{JoinedRow, Sources};
use crate::core::{
    condition::Condition,
    row::{DataType, Slot},
    scalar::{Operator, Scalar},
};

/// Half of what an INTEGER goes up to, which leaves room for what a REAL
/// rounds.
const MOST: f64 = (1_i64 << 62) as f64;

/// Whether a condition fails for no row that there can be of the sources.
///
/// `i.n + 1 > 0` fails for the largest number there is. But a row of a join
/// has one of `i` in it, or none, so it is enough that it does not fail for
/// any of those, which are fewer than the rows of the join: what is written
/// after it may then be tested before it, or tell which rows to put together.
/// Of `i.n * p.price` it is enough to know how far from zero each goes.
pub(crate) fn fails_for_none(sources: &Sources, condition: &Condition) -> bool {
    let is_sure = |scalar: &Scalar| scalar.never_fails() || goes_to(sources, scalar).is_some();
    condition.never_fails()
        || match condition {
            Condition::Compare(left, _, right) | Condition::Is { left, right, .. } => {
                is_sure(left) && is_sure(right)
            }
            Condition::Test(operand) | Condition::IsNull { operand, .. } => is_sure(operand),
            Condition::In { operand, list, .. } => is_sure(operand) && list.iter().all(is_sure),
            Condition::Between {
                operand, low, high, ..
            } => [operand, low, high].into_iter().all(is_sure),
            Condition::And(parts) | Condition::Or(parts) => {
                parts.iter().all(|part| fails_for_none(sources, part))
            }
            Condition::Not(inner) => fails_for_none(sources, inner),
            Condition::Like { .. } | Condition::Glob { .. } => false,
        }
}

/// How far from zero a scalar may be for the rows that there are, or infinity
/// for one that is no number. `None` if it may fail, as far as is known.
fn goes_to(sources: &Sources, scalar: &Scalar) -> Option<f64> {
    if scalar.volatile().is_some() || scalar.is_random() {
        return None;
    }
    let mut of = Vec::new();
    let mut is_known = true;
    scalar.visit(&mut |scalar| match scalar {
        Scalar::Column(column) => match column.slot {
            Some(Slot::Column(at)) => of.extend(sources.columns.get(at).map(|(source, _)| *source)),
            _ => is_known = false,
        },
        Scalar::Aggregate(_) => is_known = false,
        _ => {}
    });
    of.sort_unstable();
    of.dedup();
    if !is_known || of.iter().any(|one| !sources.sources[*one].rows_known) {
        return None;
    }
    match (of.as_slice(), scalar) {
        ([] | [_], _) => goes_to_in_each(sources, of.first().copied(), scalar),
        (_, Scalar::Negative(inner)) => goes_to(sources, inner),
        (_, Scalar::Chain(first, rest)) => {
            let mut most = goes_to(sources, first)?;
            for (operator, operand) in rest {
                most = match operator {
                    Operator::Add | Operator::Subtract => most + goes_to(sources, operand)?,
                    Operator::Multiply => most * goes_to(sources, operand)?,
                    _ => return None,
                };
                // Zero times what is no number is NaN.
                if most.is_nan() || most >= MOST {
                    return None;
                }
            }
            Some(most)
        }
        _ => None,
    }
}

/// The same for one that is of a source alone, or of none: it is computed for
/// each of the rows.
fn goes_to_in_each(sources: &Sources, of: Option<usize>, scalar: &Scalar) -> Option<f64> {
    let mut parts = vec![None; sources.sources.len()];
    let mut most: f64 = 0.0;
    let mut add = |row| {
        if let Some(of) = of {
            parts[of] = row;
        }
        let record = JoinedRow {
            parts: &parts,
            columns: &sources.columns,
        };
        let far = match scalar.eval(record).ok()?.as_deref() {
            Some(DataType::Integer(number)) => (*number as f64).abs(),
            Some(DataType::Real(number)) => number.get().abs(),
            Some(_) => f64::INFINITY,
            None => 0.0,
        };
        most = most.max(far);
        Some(())
    };
    // A `LEFT JOIN` may have none of its rows.
    add(None)?;
    if let Some(of) = of {
        let rows = &sources.sources[of].table.rows;
        rows.iter().try_for_each(|row| add(Some(row)))?;
    }
    Some(most)
}
