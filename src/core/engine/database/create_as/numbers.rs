//! What is computed of the numbers of a row, for each row of a table.
//!
//! [`Scalar::eval`] makes a value of each step of `a * 2 + 1` and gives it to
//! the next. That takes longer than reading the row, and here it is done for
//! every row that there is. So numbers that are computed of numbers are
//! computed as such, and `Scalar` is asked for all that is not so: NULL, other
//! types, and whatever fails, which has to say why.

use std::cmp::Ordering;

use super::rows::Stored;
use crate::core::{
    condition::Condition,
    row::{DataType, Real, Slot},
    scalar::{Column, Operator, Scalar},
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Number {
    Integer(i64),
    Real(Real),
}

impl Number {
    #[inline]
    fn of(value: &DataType) -> Option<Self> {
        match value {
            DataType::Integer(number) => Some(Self::Integer(*number)),
            DataType::Real(number) => Some(Self::Real(*number)),
            _ => None,
        }
    }

    fn real(self) -> f64 {
        match self {
            Self::Integer(number) => number as f64,
            Self::Real(number) => number.get(),
        }
    }

    /// As `Operator::apply` has it, where that gives a number.
    #[inline]
    fn with(self, operator: Operator, other: Self) -> Option<Self> {
        if let (Self::Integer(left), Self::Integer(right)) = (self, other) {
            let result = match operator {
                Operator::Add => left.checked_add(right),
                Operator::Subtract => left.checked_sub(right),
                Operator::Multiply => left.checked_mul(right),
                Operator::Divide => left.checked_div(right),
                // What is left of the smallest number has no value here, and
                // is zero there.
                Operator::Remainder => left.checked_rem(right),
                _ => None,
            };
            return result.map(Self::Integer);
        }
        let (left, right) = (self.real(), other.real());
        let result = match operator {
            Operator::Add => left + right,
            Operator::Subtract => left - right,
            Operator::Multiply => left * right,
            Operator::Divide if right != 0.0 => left / right,
            Operator::Remainder if right != 0.0 => left % right,
            _ => return None,
        };
        Real::new(result).map(Self::Real)
    }

    fn cmp(self, other: Self) -> Ordering {
        match (self, other) {
            (Self::Integer(left), Self::Integer(right)) => left.cmp(&right),
            (Self::Real(left), Self::Real(right)) => left.cmp(&right),
            (Self::Real(left), Self::Integer(right)) => left.cmp_integer(right),
            (Self::Integer(left), Self::Real(right)) => right.cmp_integer(left).reverse(),
        }
    }
}

/// Whether `scalar` is computed of columns and numbers, by what
/// [`Number::with`] knows.
pub(super) fn is_computed(scalar: &Scalar) -> bool {
    let knows = |operator| {
        use Operator::*;
        matches!(operator, Add | Subtract | Multiply | Divide | Remainder)
    };
    let Scalar::Chain(first, links) = scalar else {
        return false;
    };
    let mut of = std::iter::once(&**first).chain(links.iter().map(|(_, right)| right));
    links.iter().all(|(operator, _)| knows(*operator))
        && of.all(|scalar| is_computed(scalar) || is_given(scalar))
}

fn is_given(scalar: &Scalar) -> bool {
    match scalar {
        Scalar::Column(column) => matches!(column.slot, Some(Slot::Column(_))),
        Scalar::Value(value) => Number::of(value).is_some(),
        _ => false,
    }
}

/// The number that `scalar` is for a row. `None` if only `Scalar::eval` can
/// tell what it is.
#[inline]
pub(super) fn computed(scalar: &Scalar, stored: Stored) -> Option<Number> {
    match scalar {
        Scalar::Column(Column {
            slot: Some(Slot::Column(at)),
            ..
        }) => stored.number(*at),
        Scalar::Value(value) => Number::of(value),
        Scalar::Chain(first, links) => chain(first, links, stored),
        _ => None,
    }
}

fn chain(first: &Scalar, links: &[(Operator, Scalar)], stored: Stored) -> Option<Number> {
    let mut result = computed(first, stored)?;
    for (operator, right) in links {
        result = result.with(*operator, computed(right, stored)?)?;
    }
    Some(result)
}

/// Whether `condition` compares numbers and nothing else.
pub(super) fn is_compared(condition: &Condition) -> bool {
    let is_number = |scalar| is_computed(scalar) || is_given(scalar);
    match condition {
        Condition::Compare(left, _, right) => is_number(left) && is_number(right),
        Condition::And(parts) => parts.iter().all(is_compared),
        _ => false,
    }
}

/// Whether a condition that [`is_compared`] is true for a row, or `None` if
/// only the condition can tell.
#[inline]
pub(super) fn holds(condition: &Condition, stored: Stored) -> Option<bool> {
    match condition {
        Condition::Compare(left, comparison, right) => {
            let ordering = computed(left, stored)?.cmp(computed(right, stored)?);
            Some(comparison.holds(ordering))
        }
        Condition::And(parts) => {
            for part in parts {
                if !holds(part, stored)? {
                    return Some(false);
                }
            }
            Some(true)
        }
        _ => None,
    }
}
