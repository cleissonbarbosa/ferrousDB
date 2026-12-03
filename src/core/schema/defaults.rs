//! What a row has in the columns that a statement leaves out.
//!
//! A default that is always the same is kept as a value, in
//! [`Constraint::Default`]. One that is another for each row, such as
//! `RANDOMBLOB(16)`, is kept as the text of its expression, in
//! [`Constraint::DefaultExpression`], and computed for each of them.

use std::borrow::Cow;

use crate::core::{
    error_handling::FerrousDBError,
    row::{DataType, Slot},
    scalar::{Kind, NoColumns, NoNames, Record, Scalar},
    table::{canonical_type, kept_as, ColumnSchema, Constraint, Table},
};

/// The defaults of a table, ready to be given to rows.
pub(crate) struct Defaults {
    /// Those that are always the same, for each column.
    values: Vec<Option<DataType>>,
    /// The others, each with the position of its column.
    computed: Vec<(usize, Computed)>,
}

/// A default that is computed for each row.
pub(crate) struct Computed {
    column: String,
    data_type: &'static str,
    expression: Scalar,
}

/// A row with nothing in it, which is all that a default needs.
#[derive(Clone, Copy)]
struct Nothing;

impl<'a> Record<'a> for Nothing {
    fn at(self, _: Slot) -> Option<Cow<'a, DataType>> {
        None
    }
}

impl Defaults {
    pub(crate) fn of(table: &Table) -> Result<Self, FerrousDBError> {
        let mut computed = Vec::new();
        for (position, column) in table.schema.iter().enumerate() {
            if let Some(one) = Computed::of(column)? {
                computed.push((position, one));
            }
        }
        let columns = table.schema.iter();
        Ok(Defaults {
            values: columns
                .map(|column| column.default_value().cloned())
                .collect(),
            computed,
        })
    }

    /// Evaluates the default for one column at `position`.
    pub(crate) fn value(&self, position: usize) -> Result<Option<DataType>, FerrousDBError> {
        if let Some((_, one)) = self.computed.iter().find(|(col, _)| *col == position) {
            return one.value();
        }
        Ok(self.values.get(position).cloned().flatten())
    }

    /// The values of a new row, of which some are given with the positions of
    /// their columns.
    pub(crate) fn row(
        &self,
        given: Vec<(usize, Option<DataType>)>,
    ) -> Result<Vec<Option<DataType>>, FerrousDBError> {
        let mut values = self.values.clone();
        for (position, one) in &self.computed {
            if !given.iter().any(|(column, _)| column == position) {
                values[*position] = one.value()?;
            }
        }
        for (column, value) in given {
            values[column] = value;
        }
        Ok(values)
    }
}

impl Computed {
    /// The default of a column, if it is computed for each row. Fails if what
    /// it computes cannot be in the column.
    pub(crate) fn of(column: &ColumnSchema) -> Result<Option<Self>, FerrousDBError> {
        let Some(text) = column.default_expression() else {
            return Ok(None);
        };
        let data_type = canonical_type(&column.data_type)
            .ok_or_else(|| FerrousDBError::UnsupportedType(column.data_type.clone()))?;
        let mut expression = Scalar::read(text)?;
        let kind = expression.bind(&NoColumns)?;
        let fits = match (data_type, kind) {
            ("REAL", Some("INTEGER")) | (_, None) => true,
            (declared, Some(kind)) => declared == kind,
        };
        match fits {
            true => Ok(Some(Computed {
                column: column.name.clone(),
                data_type,
                expression,
            })),
            false => Err(FerrousDBError::TypeMismatch(column.name.clone())),
        }
    }

    /// What a row gets, where `None` is NULL.
    pub(crate) fn value(&self) -> Result<Option<DataType>, FerrousDBError> {
        let Some(value) = self.expression.eval(Nothing)? else {
            return Ok(None);
        };
        kept_as(self.data_type, value.into_owned())
            .map(Some)
            .ok_or_else(|| FerrousDBError::TypeMismatch(self.column.clone()))
    }
}

/// The constraint that gives a column a default, or none if that is NULL,
/// which is what there is without one.
pub(crate) fn constraint(expression: Scalar) -> Result<Option<Constraint>, FerrousDBError> {
    if expression.volatile().is_none() {
        return Ok(expression.constant()?.map(Constraint::Default));
    }
    let mut bound = expression.clone();
    let _: Kind = bound.bind(&NoColumns)?;
    Ok(Some(Constraint::DefaultExpression(expression.to_sql()?)))
}

/// The one constraint there is for the default that `text` is.
pub(crate) fn canonical(text: &str) -> Result<Option<Constraint>, FerrousDBError> {
    constraint(Scalar::read_with(text, &NoNames)?)
}
