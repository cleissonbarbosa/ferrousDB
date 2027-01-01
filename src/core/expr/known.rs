//! The conditions and expressions of a statement that is read once.
//!
//! A statement keeps them as text, which is read again each time that it runs.
//! What was read of a text the first time is kept here, with the marks of its
//! parameters in it ([`params::Marks`]), and later runs take a copy that has
//! the values in their place. It is what reading the text with the values in it
//! gives, so it is done only where a value is read the same whatever it is, as
//! what is compared with or added to something: not where `NULL` makes another
//! condition, as after `IS`, nor where a function looks at what it is given.

use std::{cell::RefCell, sync::Arc, sync::OnceLock};

use crate::core::{
    condition::Condition,
    error_handling::FerrousDBError,
    paged_join::Remembered,
    params::Marks,
    query::Select,
    row::{DataType, Slot},
    scalar::{Column, Scalar},
};

/// A text of a statement that is read once, and what was read of it.
#[derive(Debug)]
pub(crate) struct KnownText {
    sql: String,
    /// `None` inside where it has to be read each time.
    condition: OnceLock<Option<Condition>>,
    scalar: OnceLock<Option<Scalar>>,
}

impl KnownText {
    pub(crate) fn new(sql: String) -> Self {
        KnownText {
            sql,
            condition: OnceLock::new(),
            scalar: OnceLock::new(),
        }
    }
}

/// A statement that is read once, while it runs: its texts and the values of
/// its parameters.
struct Bound {
    texts: Arc<[KnownText]>,
    values: Vec<Option<DataType>>,
    /// Whether a text has where the values are, and not what they are, in the
    /// place of their marks: see [`for_any_values`].
    any_values: bool,
    /// Where it is, if it is a `SELECT`, and how it was run the last time.
    select: Option<(*const Select, Arc<Remembered>)>,
}

thread_local! {
    /// The statements that are read once and are running on this thread, the
    /// last one inside the others.
    static RUNNING: RefCell<Vec<Bound>> = const { RefCell::new(Vec::new()) };
}

/// A statement that is read once, while it runs. When one of its `texts` is
/// read in the meantime, it has the values in the place of their marks.
pub(crate) struct Running(());

impl Running {
    pub(crate) fn with(texts: Arc<[KnownText]>, values: Vec<Option<DataType>>) -> Running {
        Running::start(texts, values, None)
    }

    /// The same for a `SELECT`, which is run where it is kept, with how it was
    /// run the last time: see [`plan_of`].
    pub(crate) fn select(
        texts: Arc<[KnownText]>,
        values: Vec<Option<DataType>>,
        select: &Select,
        plans: &Arc<Remembered>,
    ) -> Running {
        Running::start(texts, values, Some((select, Arc::clone(plans))))
    }

    fn start(
        texts: Arc<[KnownText]>,
        values: Vec<Option<DataType>>,
        select: Option<(*const Select, Arc<Remembered>)>,
    ) -> Running {
        RUNNING.with(|running| {
            running.borrow_mut().push(Bound {
                texts,
                values,
                any_values: false,
                select,
            })
        });
        Running(())
    }

    /// The values of the statement that is running, if `sql` is one of its
    /// texts.
    pub(crate) fn values_for<T>(
        sql: &str,
        take: impl FnOnce(&[Option<DataType>]) -> T,
    ) -> Option<T> {
        RUNNING.with(|running| {
            let running = running.borrow();
            let bound = running.last()?;
            let is_its = bound.texts.iter().any(|text| text.sql == sql);
            is_its.then(|| take(&bound.values))
        })
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.with(|running| running.borrow_mut().pop());
    }
}

/// What `take` makes of how `select` was run the last time, and of the values
/// of its parameters, if it is the statement that is running and not a part of
/// it or of a view.
pub(crate) fn plan_of<T>(
    select: &Select,
    take: impl FnOnce(&Remembered, &[Option<DataType>]) -> T,
) -> Option<T> {
    let (plans, values) = RUNNING.with(|running| {
        let running = running.borrow();
        let bound = running.last()?;
        let (is, plans) = bound.select.as_ref()?;
        std::ptr::eq(*is, select).then(|| (Arc::clone(plans), bound.values.clone()))
    })?;
    Some(take(&plans, &values))
}

/// What `make` makes of the texts of the statement that is running when they
/// have [`Slot::Given`] in the place of each parameter, if they can: they were
/// read before, and only those of its conditions have parameters.
pub(crate) fn for_any_values<T>(make: impl FnOnce() -> Option<T>) -> Option<T> {
    let set = |any_values: bool| {
        RUNNING.with(|running| {
            let mut running = running.borrow_mut();
            let bound = running.last_mut()?;
            let is_condition = |text: &KnownText| {
                let scalar = text.scalar.get();
                scalar.is_none() && matches!(text.condition.get(), Some(Some(_)))
            };
            let mut texts = bound.texts.iter();
            let can = texts.all(|text| is_condition(text) || !Marks::are_in(&text.sql));
            bound.any_values = any_values;
            can.then_some(())
        })
    };
    let made = set(true).and_then(|()| make());
    set(false);
    made
}

/// The condition that `sql` is, where it was read before for the statement that
/// is running. `read` reads it.
pub(crate) fn condition(
    sql: &str,
    read: impl FnOnce() -> Result<Condition, FerrousDBError>,
) -> Option<Result<Condition, FerrousDBError>> {
    of_text(
        sql,
        |text| &text.condition,
        || read().ok().filter(Condition::takes_values),
        Condition::change,
    )
}

/// Like [`condition`], for an expression.
pub(crate) fn scalar(
    sql: &str,
    read: impl FnOnce() -> Result<Scalar, FerrousDBError>,
) -> Option<Result<Scalar, FerrousDBError>> {
    of_text(
        sql,
        |text| &text.scalar,
        || read().ok().filter(Scalar::takes_values),
        Scalar::change,
    )
}

/// Changes each expression of something, as [`Scalar::change`] does.
type Change<T> = fn(
    &mut T,
    &mut dyn FnMut(&mut Scalar) -> Result<bool, FerrousDBError>,
) -> Result<(), FerrousDBError>;

fn of_text<T: Clone>(
    sql: &str,
    kept: impl Fn(&KnownText) -> &OnceLock<Option<T>>,
    read: impl FnOnce() -> Option<T>,
    change: Change<T>,
) -> Option<Result<T, FerrousDBError>> {
    let (texts, at) = RUNNING.with(|running| {
        let running = running.borrow();
        let texts = &running.last()?.texts;
        let at = texts.iter().position(|text| text.sql == sql)?;
        Some((Arc::clone(texts), at))
    })?;
    let known = kept(&texts[at]).get_or_init(|| {
        // Read as no text of the one that runs, the marks stay in it.
        let _aside = Running::with(Arc::default(), Vec::new());
        read()
    });
    let mut filled = known.clone()?;
    let put = RUNNING.with(|running| {
        let running = running.borrow();
        let values = running.last().map_or(&[][..], |bound| &bound.values);
        let any_values = running.last().is_some_and(|bound| bound.any_values);
        change(&mut filled, &mut |scalar| {
            let Scalar::Value(DataType::Blob(bytes)) = scalar else {
                return Ok(false);
            };
            let number = Marks::number(bytes).and_then(|number| number.checked_sub(1));
            let at = number.filter(|&at| at < values.len());
            if let Some(at) = at.filter(|_| any_values) {
                *scalar = Scalar::Column(Column {
                    qualifier: None,
                    name: format!("?{}", at + 1),
                    slot: Some(Slot::Given(at)),
                });
            } else if let Some(value) = at.map(|at| &values[at]) {
                *scalar = match value {
                    None => Scalar::Null,
                    Some(value) => Scalar::Value(value.clone()),
                };
            }
            Ok(true)
        })
    });
    Some(put.map(|()| filled))
}

impl Scalar {
    /// Whether each mark in it can have any value in its place and be what is
    /// read with the value there.
    fn takes_values(&self) -> bool {
        match self {
            Scalar::Column(_) | Scalar::Value(_) | Scalar::Null => true,
            Scalar::Chain(first, links) => {
                first.takes_values() && links.iter().all(|(_, right)| right.takes_values())
            }
            Scalar::Condition(condition) => condition.takes_values(),
            _ => !self.has_mark(),
        }
    }

    fn has_mark(&self) -> bool {
        let mut found = false;
        self.visit(&mut |scalar| {
            if let Scalar::Value(DataType::Blob(bytes)) = scalar {
                found |= Marks::number(bytes).is_some();
            }
        });
        found
    }
}

impl Condition {
    /// As [`Scalar::takes_values`].
    fn takes_values(&self) -> bool {
        match self {
            Condition::And(parts) | Condition::Or(parts) => {
                parts.iter().all(Condition::takes_values)
            }
            Condition::Not(inner) => inner.takes_values(),
            Condition::Compare(left, _, right) => left.takes_values() && right.takes_values(),
            Condition::Test(operand) | Condition::IsNull { operand, .. } => operand.takes_values(),
            Condition::In { operand, list, .. } => {
                operand.takes_values() && list.iter().all(Scalar::takes_values)
            }
            Condition::Between {
                operand, low, high, ..
            } => [operand, low, high].into_iter().all(Scalar::takes_values),
            Condition::Is { .. } | Condition::Glob { .. } | Condition::Like { .. } => {
                let mut none = true;
                self.visit(&mut |scalar| none &= !scalar.has_mark());
                none
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Real;

    fn values() -> Vec<Option<DataType>> {
        let reals = [0.0, -0.0, 5.0, -2.5, 1e300, 1e-300, 123456789012345680.0];
        let mut values = vec![
            None,
            Some(DataType::Boolean(true)),
            Some(DataType::Boolean(false)),
            Some(DataType::Integer(0)),
            Some(DataType::Integer(-7)),
            Some(DataType::Integer(i64::MIN)),
            Some(DataType::Integer(i64::MAX)),
            Some(DataType::Text(String::new())),
            Some(DataType::Text("it's 'now' -- NULL\0x'".to_string())),
            Some(DataType::Text("a%".to_string())),
            Some(DataType::Blob([].into())),
            Some(DataType::Blob([1, 2, 255].into())),
        ];
        values.extend(reals.map(|real| Some(DataType::Real(Real::new(real).unwrap()))));
        values
    }

    /// With the marks of two parameters where `?1` and `?2` are.
    fn marked(sql: &str) -> String {
        let mark = |number| DataType::Blob(Marks::of(number)).to_sql();
        sql.replace("?1", &mark(1)).replace("?2", &mark(2))
    }

    /// Reads a text twice as that of a running statement, which keeps it, and
    /// as any text with the values put among its tokens, and compares.
    fn check<T: PartialEq + std::fmt::Debug>(
        sql: &str,
        read: impl Fn(&str) -> Result<T, FerrousDBError>,
        fresh: impl Fn(&str) -> Result<T, FerrousDBError>,
        is_kept: impl Fn(&KnownText) -> bool,
    ) -> bool {
        let text = marked(sql);
        let texts: Arc<[KnownText]> = [KnownText::new(text.clone())].into();
        for one in values() {
            for two in values() {
                let given = vec![one.clone(), two.clone()];
                let _running = Running::with(Arc::clone(&texts), given.clone());
                let wanted = fresh(&text);
                for _ in 0..2 {
                    let told = |err: &FerrousDBError| err.to_string();
                    assert_eq!(
                        read(&text).as_ref().map_err(told),
                        wanted.as_ref().map_err(told),
                        "{sql} with {given:?}"
                    );
                }
            }
        }
        is_kept(&texts[0])
    }

    #[test]
    fn a_kept_condition_is_the_one_its_text_is_read_as() {
        for (sql, kept) in [
            ("id = ?1", true),
            ("?1 = id AND NOT total < ?2", true),
            ("id IN (1, ?1, ?2) OR status = 'a'", true),
            ("total BETWEEN ?1 AND ?2", true),
            ("total - ?1 > total * 2 + ?2", true),
            ("(id + ?1) * 3 = -total", true),
            ("?1", true),
            ("?1 IS NULL OR active", true),
            ("LOWER(name) = ?1", true),
            ("name LIKE 'a%' AND id = ?1", true),
            ("(id = ?1) = (total = ?2)", true),
            ("total IS NULL", true),
            ("id IS ?1", false),
            ("id IS NOT DISTINCT FROM ?1", false),
            ("id = -?1", false),
            ("name LIKE ?1", false),
            ("name GLOB ?1", false),
            ("LOWER(?1) = name", false),
            ("DATE(?1) = name", false),
            ("CAST(?1 AS INTEGER) = id", false),
            ("name = ?1 COLLATE NOCASE", false),
            ("CASE id WHEN ?1 THEN true ELSE active END", false),
        ] {
            let found = check(
                sql,
                |text| Condition::read(text, false),
                |text| Condition::read_again(text, false),
                |text| matches!(text.condition.get(), Some(Some(_))),
            );
            assert_eq!(found, kept, "{sql}");
        }
    }

    #[test]
    fn a_kept_expression_is_the_one_its_text_is_read_as() {
        for (sql, kept) in [
            ("total + 1", true),
            ("total + ?1 - ?2", true),
            ("name || ?1", true),
            ("UPPER(name) || 'x'", true),
            ("id = ?1", true),
            ("CURRENT_TIMESTAMP", true),
            ("-?1", false),
            ("COALESCE(?1, total)", false),
            ("DATETIME(?1)", false),
        ] {
            let found = check(sql, Scalar::read, Scalar::read_again, |text| {
                matches!(text.scalar.get(), Some(Some(_)))
            });
            assert_eq!(found, kept, "{sql}");
        }
    }

    /// One that cannot be read is told of each time, with the values in it.
    #[test]
    fn a_text_that_is_wrong_is_not_kept() {
        let text = marked("id = = ?1");
        let texts: Arc<[KnownText]> = [KnownText::new(text.clone())].into();
        let _running = Running::with(Arc::clone(&texts), vec![Some(DataType::Integer(5))]);
        for _ in 0..2 {
            let err = Condition::read(&text, false).unwrap_err();
            assert!(!Marks::are_in(&err.to_string()), "{err}");
        }
        assert!(matches!(texts[0].condition.get(), Some(None)));
    }
}
