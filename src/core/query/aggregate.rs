//! Functions over the rows of a group, such as `COUNT(*)` and `SUM(price)`.

use std::{borrow::Cow, cmp::Ordering, collections::HashSet};

use sqlparser::ast;

use crate::core::{
    condition::{Condition, Writer},
    error_handling::FerrousDBError,
    names,
    parser::sql_parser::literal,
    query::{refuse, unsupported},
    row::{DataType, Real},
    scalar::{self, Column, Columns, Kind, Names, Record, Scalar, NUMBERS},
};

/// An aggregate of the rows of a group.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Aggregate {
    function: AggregateFunction,
    /// Whether equal values count only once.
    distinct: bool,
    /// What it is computed on, or `None` for `COUNT(*)`.
    on: Option<Box<Scalar>>,
    /// What `GROUP_CONCAT` and `STRING_AGG` put between texts, if it is
    /// written.
    separator: Option<String>,
    /// Optional `FILTER (WHERE ...)` predicate restricting which rows enter the aggregate.
    filter: Option<Box<Condition>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AggregateFunction {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    /// A sum that is always a REAL, and 0.0 of no rows.
    Total,
    /// The texts one after the other, with a separator between them.
    GroupConcat,
    /// The same, with a separator that has to be written.
    StringAgg,
}

impl AggregateFunction {
    fn named(name: &str) -> Option<Self> {
        names::in_capitals(name, AggregateFunction::named_in_capitals)
    }

    fn named_in_capitals(name: &str) -> Option<Self> {
        Some(match name {
            "COUNT" => AggregateFunction::Count,
            "SUM" => AggregateFunction::Sum,
            "AVG" => AggregateFunction::Avg,
            "MIN" => AggregateFunction::Min,
            "MAX" => AggregateFunction::Max,
            "TOTAL" => AggregateFunction::Total,
            "GROUP_CONCAT" => AggregateFunction::GroupConcat,
            "STRING_AGG" => AggregateFunction::StringAgg,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            AggregateFunction::Count => "COUNT",
            AggregateFunction::Sum => "SUM",
            AggregateFunction::Avg => "AVG",
            AggregateFunction::Min => "MIN",
            AggregateFunction::Max => "MAX",
            AggregateFunction::Total => "TOTAL",
            AggregateFunction::GroupConcat => "GROUP_CONCAT",
            AggregateFunction::StringAgg => "STRING_AGG",
        }
    }

    /// Whether it puts texts together.
    fn joins(self) -> bool {
        matches!(
            self,
            AggregateFunction::GroupConcat | AggregateFunction::StringAgg
        )
    }
}

/// Whether `name` is that of an aggregate.
pub(crate) fn is_aggregate(name: &str) -> bool {
    AggregateFunction::named(name).is_some()
}

/// The names of what an aggregate is computed on, which is no aggregate.
struct Inside<'a>(&'a dyn Names);

impl Names for Inside<'_> {
    fn column(&self, parts: &[ast::Ident]) -> Result<Column, FerrousDBError> {
        self.0.column(parts)
    }
}

impl Aggregate {
    /// Reads a call of a function that is an aggregate.
    pub(crate) fn from_function(
        function: &ast::Function,
        names: &dyn Names,
    ) -> Result<Aggregate, FerrousDBError> {
        let ast::Function {
            name,
            parameters,
            args,
            filter,
            null_treatment,
            over,
            within_group,
        } = function;
        // One that a SELECT gives is computed before any of it gets here.
        if over.is_some() {
            return Err(FerrousDBError::ParseError(format!(
                "The window function {function} cannot be used here"
            )));
        }
        refuse(null_treatment.is_some(), "IGNORE NULLS or RESPECT NULLS")?;
        let filter = filter
            .as_deref()
            .map(|expr| Condition::from_expr(expr, &Inside(names)))
            .transpose()?
            .map(Box::new);
        refuse(!within_group.is_empty(), "WITHIN GROUP")?;
        refuse(
            !matches!(parameters, ast::FunctionArguments::None),
            "functions with parameters",
        )?;

        let function = AggregateFunction::named(&names::plain(name, "a function")?)
            .ok_or_else(|| unsupported(format!("the function {name}")))?;
        let wrong_arguments = || unsupported(format!("{name}{args}"));
        let ast::FunctionArguments::List(list) = args else {
            return Err(wrong_arguments());
        };
        let ast::FunctionArgumentList {
            duplicate_treatment,
            args: values,
            clauses,
        } = list;
        if !clauses.is_empty() {
            return Err(wrong_arguments());
        }
        let distinct = matches!(duplicate_treatment, Some(ast::DuplicateTreatment::Distinct));
        let (on, separator) = match values.as_slice() {
            [ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Wildcard)]
                if function == AggregateFunction::Count && !distinct =>
            {
                (None, None)
            }
            [ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(expr))]
                if function != AggregateFunction::StringAgg =>
            {
                (
                    Some(Box::new(Scalar::from_expr(expr, &Inside(names))?)),
                    None,
                )
            }
            [ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(expr)), ast::FunctionArg::Unnamed(ast::FunctionArgExpr::Expr(separator))]
                if function.joins() =>
            {
                if distinct {
                    return Err(FerrousDBError::ParseError(
                        "DISTINCT aggregates must have exactly one argument, as in SQLite"
                            .to_string(),
                    ));
                }
                let on = Scalar::from_expr(expr, &Inside(names))?;
                // It is the same for all the rows, as it is written.
                let separator = match literal(separator) {
                    Ok(DataType::Text(separator)) => separator,
                    _ => {
                        return Err(FerrousDBError::ParseError(format!(
                            "{} takes what goes between the texts as a text in quotes, such as \
                             ', ', and not {separator}",
                            function.name()
                        )))
                    }
                };
                (Some(Box::new(on)), Some(separator))
            }
            _ => return Err(wrong_arguments()),
        };
        Ok(Aggregate {
            function,
            distinct,
            on,
            separator,
            filter,
        })
    }

    /// The aggregate `name` of `arguments`, of which there is none in
    /// `COUNT(*)`, as [`Aggregate::from_function`] reads it. There is `None`
    /// where that fails.
    pub(crate) fn read(name: &str, distinct: bool, arguments: Vec<Scalar>) -> Option<Aggregate> {
        let function = AggregateFunction::named(name)?;
        let mut arguments = arguments.into_iter();
        let (on, separator, more) = (arguments.next(), arguments.next(), arguments.next());
        let separator = match (&on, separator, more) {
            (None, None, None) if function == AggregateFunction::Count && !distinct => None,
            (Some(_), None, None) if function != AggregateFunction::StringAgg => None,
            (Some(_), Some(Scalar::Value(DataType::Text(separator))), None)
                if function.joins() && !distinct =>
            {
                Some(separator)
            }
            _ => return None,
        };
        Some(Aggregate {
            function,
            distinct,
            on: on.map(Box::new),
            separator,
            filter: None,
        })
    }

    /// Its value for a group that has only `row`, or that has none.
    pub(crate) fn of_one<'r, R: Record<'r>>(
        &self,
        row: Option<R>,
    ) -> Result<Option<DataType>, FerrousDBError> {
        let mut total = Total::new(self);
        if let Some(row) = row {
            total.add(row)?;
        }
        Ok(total.finish()?.map(Cow::into_owned))
    }

    /// What it is computed on, unless that is all the rows.
    pub(crate) fn on(&self) -> Option<&Scalar> {
        self.on.as_deref()
    }

    pub(crate) fn on_mut(&mut self) -> Option<&mut Scalar> {
        self.on.as_deref_mut()
    }

    pub(crate) fn filter(&self) -> Option<&Condition> {
        self.filter.as_deref()
    }

    pub(crate) fn filter_mut(&mut self) -> Option<&mut Condition> {
        self.filter.as_deref_mut()
    }

    /// Whether it counts the rows, whatever is in them.
    pub(crate) fn counts_rows(&self) -> bool {
        let is_any = match self.on() {
            None => true,
            Some(on) => matches!(on, Scalar::Value(_)) && !self.distinct,
        };
        self.function == AggregateFunction::Count && is_any && self.filter.is_none()
    }

    /// Whether it may not be the same when the rows come in another order:
    /// it puts texts one after the other, or numbers that are rounded when
    /// they are added.
    pub(crate) fn tells_order(&self, columns: &dyn Columns) -> bool {
        match self.function {
            AggregateFunction::Count => false,
            // Texts that a collation says are equal may not be the same one.
            AggregateFunction::Min | AggregateFunction::Max => {
                !matches!(self.on(), Some(Scalar::Column(_)))
            }
            AggregateFunction::GroupConcat | AggregateFunction::StringAgg => true,
            AggregateFunction::Sum | AggregateFunction::Avg | AggregateFunction::Total => {
                !self.is_of_whole_numbers(columns)
            }
        }
    }

    /// What it is computed on for a row, unless the row is left out of it or
    /// has no value for it.
    #[inline]
    pub(crate) fn value<'a, 'r: 'a>(
        &'a self,
        row: &'r crate::core::row::Row,
    ) -> Result<Option<Cow<'a, DataType>>, FerrousDBError> {
        if let Some(filter) = &self.filter {
            if !filter.matches(row)? {
                return Ok(None);
            }
        }
        let Some(on) = &self.on else {
            return Ok(None);
        };
        match on.simple(row) {
            Some(value) => Ok(value),
            None => on.eval(row),
        }
    }

    /// Whether it has a value, or NULL, for every group there can be. A total
    /// may not fit. See [`Scalar::never_fails`].
    pub(crate) fn never_fails(&self) -> bool {
        let filter_ok = self.filter.as_deref().is_none_or(Condition::never_fails);
        filter_ok
            && match self.function {
                // A text may get too long.
                AggregateFunction::Sum | AggregateFunction::Avg | AggregateFunction::Total => false,
                AggregateFunction::GroupConcat | AggregateFunction::StringAgg => false,
                AggregateFunction::Count | AggregateFunction::Min | AggregateFunction::Max => {
                    self.on().is_none_or(Scalar::never_fails)
                }
            }
    }

    /// The same with the types of the columns: the average of whole numbers is
    /// no larger than they are, and a REAL has room for any total of them.
    pub(crate) fn never_fails_with(&self, columns: &dyn Columns) -> bool {
        let is_real = matches!(
            self.function,
            AggregateFunction::Avg | AggregateFunction::Total
        );
        let filter_ok = self.filter.as_deref().is_none_or(Condition::never_fails);
        self.never_fails()
            || (is_real
                && filter_ok
                && self.on().is_some_and(Scalar::never_fails)
                && self.is_of_whole_numbers(columns))
    }

    fn is_of_whole_numbers(&self, columns: &dyn Columns) -> bool {
        let kind = self.on.as_deref().map(|on| on.clone().bind(columns));
        matches!(kind, Some(Ok(Some("INTEGER"))))
    }

    pub(crate) fn write(&self, text: &mut String, sql_name: &dyn Writer) {
        text.push_str(self.function.name());
        text.push('(');
        if self.distinct {
            text.push_str("DISTINCT ");
        }
        match &self.on {
            Some(on) => on.write(text, sql_name),
            None => text.push('*'),
        }
        if let Some(separator) = &self.separator {
            text.push_str(", ");
            text.push_str(&DataType::Text(separator.clone()).to_sql());
        }
        text.push(')');
        if let Some(filter) = &self.filter {
            text.push_str(" FILTER (WHERE ");
            filter.write(text, sql_name);
            text.push(')');
        }
    }

    /// It as it is called in the result and in messages.
    pub(crate) fn plain(&self) -> String {
        let mut text = String::new();
        self.write(&mut text, &Column::plain);
        text
    }

    /// Looks for the columns it is computed on, checks their types and gives
    /// that of the result.
    pub(crate) fn bind(&mut self, columns: &dyn Columns) -> Result<Kind, FerrousDBError> {
        if let Some(filter) = &mut self.filter {
            filter.bind(columns)?;
        }
        let Some(on) = &mut self.on else {
            return Ok(Some("INTEGER"));
        };
        let kind = on.bind(columns)?;
        match self.function {
            AggregateFunction::Count => Ok(Some("INTEGER")),
            AggregateFunction::Min | AggregateFunction::Max => Ok(kind),
            AggregateFunction::GroupConcat | AggregateFunction::StringAgg => {
                scalar::needs(self.function.name(), on, kind, &["TEXT"])?;
                Ok(Some("TEXT"))
            }
            AggregateFunction::Sum | AggregateFunction::Avg | AggregateFunction::Total => {
                if kind.is_some_and(|kind| !NUMBERS.contains(&kind)) {
                    if let Scalar::Column(column) = &**on {
                        return Err(FerrousDBError::TypeMismatch(column.name.clone()));
                    }
                }
                crate::core::scalar::needs(self.function.name(), on, kind, NUMBERS)?;
                Ok(match self.function {
                    AggregateFunction::Avg | AggregateFunction::Total => Some("REAL"),
                    _ => kind,
                })
            }
        }
    }
}

/// An aggregate over the rows of a group seen so far.
pub(crate) struct Total<'a> {
    aggregate: &'a Aggregate,
    value: TotalValue<'a>,
    /// The values already counted, when equal ones count only once.
    seen: HashSet<Cow<'a, DataType>>,
}

enum TotalValue<'a> {
    Count(i64),
    Sum(Sum),
    Extreme(Option<Cow<'a, DataType>>),
    Joined(Option<String>),
}

impl<'a> Total<'a> {
    pub(crate) fn new(aggregate: &'a Aggregate) -> Self {
        Total {
            aggregate,
            value: match aggregate.function {
                AggregateFunction::Count => TotalValue::Count(0),
                AggregateFunction::Sum | AggregateFunction::Avg | AggregateFunction::Total => {
                    TotalValue::Sum(Sum::default())
                }
                AggregateFunction::GroupConcat | AggregateFunction::StringAgg => {
                    TotalValue::Joined(None)
                }
                AggregateFunction::Min | AggregateFunction::Max => TotalValue::Extreme(None),
            },
            seen: HashSet::new(),
        }
    }

    pub(crate) fn add<'r: 'a, R: Record<'r>>(&mut self, row: R) -> Result<(), FerrousDBError> {
        if let Some(filter) = &self.aggregate.filter {
            if !filter.matches(row)? {
                return Ok(());
            }
        }
        let Some(on) = &self.aggregate.on else {
            if let TotalValue::Count(count) = &mut self.value {
                *count += 1;
            }
            return Ok(());
        };
        // Aggregates of a column leave out the rows without a value for it.
        let value = match on.simple(row) {
            Some(value) => value,
            None => on.eval(row)?,
        };
        let Some(value) = value else {
            return Ok(());
        };
        if self.aggregate.distinct && !self.seen.insert(value.clone()) {
            return Ok(());
        }
        match (&mut self.value, &*value) {
            (TotalValue::Count(count), _) => *count += 1,
            (TotalValue::Sum(sum), DataType::Integer(number)) => sum.add_whole(*number),
            (TotalValue::Sum(sum), DataType::Real(number)) => sum.add_real(number.get()),
            (TotalValue::Sum(_), _) => {
                return Err(match &**on {
                    Scalar::Column(column) => FerrousDBError::TypeMismatch(column.name.clone()),
                    _ => FerrousDBError::Evaluation(format!(
                        "{} was given a value of the wrong type",
                        self.aggregate.plain()
                    )),
                })
            }
            (TotalValue::Joined(joined), DataType::Text(text)) => match joined {
                None => *joined = Some(text.clone()),
                Some(joined) => {
                    let separator = self.aggregate.separator.as_deref().unwrap_or(",");
                    let length = joined.len() + separator.len() + text.len();
                    scalar::check_length(self.aggregate.function.name(), length)?;
                    joined.push_str(separator);
                    joined.push_str(text);
                }
            },
            (TotalValue::Joined(_), _) => {
                return Err(FerrousDBError::Evaluation(format!(
                    "{} was given a value of the wrong type",
                    self.aggregate.plain()
                )))
            }
            (TotalValue::Extreme(extreme), _) => {
                let better = match self.aggregate.function {
                    AggregateFunction::Min => Ordering::Less,
                    _ => Ordering::Greater,
                };
                let is_better = |extreme: &Cow<DataType>| value.cmp(extreme) == better;
                if extreme.as_ref().is_none_or(is_better) {
                    *extreme = Some(value);
                }
            }
        }
        Ok(())
    }

    /// Streaming variant of [`Total::add`] that borrows `row` temporarily and
    /// clones only values retained across rows (for `MIN`/`MAX`/`DISTINCT`).
    pub(crate) fn add_owned(&mut self, row: &crate::core::row::Row) -> Result<(), FerrousDBError> {
        if let Some(filter) = &self.aggregate.filter {
            if !filter.matches(row)? {
                return Ok(());
            }
        }
        let Some(on) = &self.aggregate.on else {
            if let TotalValue::Count(count) = &mut self.value {
                *count += 1;
            }
            return Ok(());
        };
        let value = match on.simple(row) {
            Some(value) => value,
            None => on.eval(row)?,
        };
        let Some(value) = value else {
            return Ok(());
        };
        self.add_value(value)
    }

    /// Adds `count` rows to an aggregate that [counts
    /// rows](Aggregate::counts_rows).
    #[inline]
    pub(crate) fn add_rows(&mut self, count: u64) {
        if let TotalValue::Count(rows) = &mut self.value {
            *rows = rows.saturating_add_unsigned(count);
        }
    }

    /// Adds what [`Aggregate::value`] gives for a row. Called for each row of
    /// an aggregate: the time of a `SUM` tells whether it is inlined.
    #[inline(always)]
    pub(crate) fn add_value(&mut self, value: Cow<'_, DataType>) -> Result<(), FerrousDBError> {
        if self.aggregate.distinct && !self.seen.insert(Cow::Owned(value.clone().into_owned())) {
            return Ok(());
        }
        match (&mut self.value, &*value) {
            (TotalValue::Count(count), _) => *count += 1,
            (TotalValue::Sum(sum), DataType::Integer(number)) => sum.add_whole(*number),
            (TotalValue::Sum(sum), DataType::Real(number)) => sum.add_real(number.get()),
            (TotalValue::Sum(_), _) => {
                return Err(match self.aggregate.on() {
                    Some(Scalar::Column(column)) => {
                        FerrousDBError::TypeMismatch(column.name.clone())
                    }
                    _ => FerrousDBError::Evaluation(format!(
                        "{} was given a value of the wrong type",
                        self.aggregate.plain()
                    )),
                })
            }
            (TotalValue::Joined(joined), DataType::Text(text)) => match joined {
                None => *joined = Some(text.clone()),
                Some(joined) => {
                    let separator = self.aggregate.separator.as_deref().unwrap_or(",");
                    let length = joined.len() + separator.len() + text.len();
                    scalar::check_length(self.aggregate.function.name(), length)?;
                    joined.push_str(separator);
                    joined.push_str(text);
                }
            },
            (TotalValue::Joined(_), _) => {
                return Err(FerrousDBError::Evaluation(format!(
                    "{} was given a value of the wrong type",
                    self.aggregate.plain()
                )))
            }
            (TotalValue::Extreme(extreme), _) => {
                let better = match self.aggregate.function {
                    AggregateFunction::Min => Ordering::Less,
                    _ => Ordering::Greater,
                };
                let is_better = |extreme: &Cow<DataType>| value.cmp(extreme) == better;
                if extreme.as_ref().is_none_or(is_better) {
                    *extreme = Some(Cow::Owned(value.into_owned()));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<Option<Cow<'a, DataType>>, FerrousDBError> {
        let aggregate = self.aggregate;
        Ok(match self.value {
            TotalValue::Count(count) => Some(Cow::Owned(DataType::Integer(count))),
            TotalValue::Sum(sum) if aggregate.function == AggregateFunction::Total => {
                Some(Cow::Owned(real(aggregate, sum.real())?))
            }
            TotalValue::Sum(sum) if sum.count == 0 => None,
            TotalValue::Sum(sum) => Some(Cow::Owned(match aggregate.function {
                AggregateFunction::Avg => real(aggregate, sum.real() / sum.count as f64)?,
                _ if sum.is_real => real(aggregate, sum.real())?,
                _ => DataType::Integer(i64::try_from(sum.whole).map_err(|_| {
                    FerrousDBError::ParseError(format!(
                        "{} does not fit an INTEGER: {}",
                        aggregate.plain(),
                        sum.whole
                    ))
                })?),
            })),
            TotalValue::Extreme(extreme) => extreme,
            TotalValue::Joined(joined) => joined.map(|joined| Cow::Owned(DataType::Text(joined))),
        })
    }
}

fn real(aggregate: &Aggregate, number: f64) -> Result<DataType, FerrousDBError> {
    let number = Real::new(number).map(DataType::Real);
    number.ok_or_else(|| {
        FerrousDBError::ParseError(format!("{} does not fit a REAL", aggregate.plain()))
    })
}

/// Numbers being added up.
#[derive(Default)]
struct Sum {
    count: usize,
    /// Wide enough for the sum of any number of rows that fits in memory.
    whole: i128,
    is_real: bool,
    fractions: f64,
    /// What `fractions` lost so far by being rounded. Without it the order of
    /// the rows would show in the result, and many small numbers would be lost
    /// beside a large one.
    lost: f64,
}

impl Sum {
    fn add_whole(&mut self, number: i64) {
        self.count += 1;
        self.whole += i128::from(number);
    }

    /// As Neumaier adds.
    fn add_real(&mut self, number: f64) {
        self.count += 1;
        self.is_real = true;
        let sum = self.fractions + number;
        self.lost += match self.fractions.abs() >= number.abs() {
            true => (self.fractions - sum) + number,
            false => (number - sum) + self.fractions,
        };
        self.fractions = sum;
    }

    fn real(&self) -> f64 {
        // What was lost on the way to infinity says nothing.
        match self.fractions.is_finite() {
            true => self.whole as f64 + (self.fractions + self.lost),
            // Nor is it known how far from it the sum would have come back.
            false => self.fractions,
        }
    }
}
