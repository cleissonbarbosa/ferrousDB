//! Columns whose values are computed from the others of their row.
//!
//! The expression of a generated column is kept as SQL text, in
//! [`Constraint::Generated`], and its values are kept in the rows like those
//! of any other column. Whatever writes rows reads the text again against the
//! table and computes the column before the constraints are checked. Nothing
//! else gives it a value.
//!
//! One that is [`Constraint::Virtual`] is the same but in the file, which does
//! not have its values. They are computed when it is read, which is the same
//! as whenever a row is: they are only made from what is in the row.
//!
//! An expression names plain columns of its own row. None names another
//! generated column, so they are computed in any order.

use std::{borrow::Cow, collections::HashMap};

use super::{
    condition,
    constraints::not_the_same,
    error_handling::FerrousDBError,
    names,
    row::{DataType, Row, Slot},
    scalar::{Column, Record, Scalar},
    table::{canonical_type, kept_as, ColumnSchema, Constraint, Table},
};

/// The generated columns of a table, ready to be computed.
pub(crate) struct Generated(Vec<Computed>);

/// A generated column of a table.
pub(crate) struct Computed {
    position: usize,
    name: String,
    data_type: &'static str,
    expression: Scalar,
    /// Where the columns it names are, in ascending order.
    from: Vec<usize>,
}

/// The values of a row that is not in a table yet.
#[derive(Clone, Copy)]
struct Values<'a>(&'a [Option<DataType>]);

impl<'a> Record<'a> for Values<'a> {
    #[inline]
    fn at(self, slot: Slot) -> Option<Cow<'a, DataType>> {
        match slot {
            Slot::Column(position) => self.0.get(position)?.as_ref().map(Cow::Borrowed),
            // No expression is about the id, which the row does not have yet.
            Slot::RowId => None,
        }
    }
}

/// A row as a statement is about to leave it, with new values in some of its
/// columns.
#[derive(Clone, Copy)]
pub(crate) struct Changed<'a> {
    pub(crate) row: &'a Row,
    /// The new values, each with the position of its column.
    pub(crate) new: &'a [(usize, Option<DataType>)],
}

impl<'a> Record<'a> for Changed<'a> {
    #[inline]
    fn at(self, slot: Slot) -> Option<Cow<'a, DataType>> {
        if let Slot::Column(position) = slot {
            let new = self.new.iter().find(|(column, _)| *column == position);
            if let Some((_, value)) = new {
                return value.as_ref().map(Cow::Borrowed);
            }
        }
        self.row.at(slot)
    }
}

impl Generated {
    /// Reads the expressions of the generated columns of a table. It fails if
    /// one of them is not an expression that the column can be made from.
    pub(crate) fn of(table: &Table) -> Result<Self, FerrousDBError> {
        let mut columns = Vec::new();
        for (position, column) in table.schema.iter().enumerate() {
            if let Some(text) = column.generated() {
                columns.push(Computed::read(table, position, text)?);
            }
        }
        Ok(Generated(columns))
    }

    /// Reads the expression of the column at a position, if it is generated.
    pub(crate) fn column(
        table: &Table,
        position: usize,
    ) -> Result<Option<Computed>, FerrousDBError> {
        let text = table.schema[position].generated();
        text.map(|text| Computed::read(table, position, text))
            .transpose()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Computed> {
        self.0.iter()
    }

    /// Whether the column at a position is one of them.
    pub(crate) fn has(&self, position: usize) -> bool {
        self.0.iter().any(|one| one.position == position)
    }

    /// Computes those that are not in the file for the rows that were read
    /// from it.
    pub(crate) fn fill_virtual(table: &mut Table) -> Result<(), FerrousDBError> {
        let is_virtual = |one: &Computed| table.schema[one.position].is_virtual();
        let mut generated = Generated::of(table)?;
        generated.0.retain(is_virtual);
        if generated.is_empty() {
            return Ok(());
        }
        for row in &mut table.rows {
            generated.fill(&mut row.values)?;
        }
        Ok(())
    }

    /// Computes them all for a row that is new, of values in the order of the
    /// schema.
    pub(crate) fn fill(&self, values: &mut [Option<DataType>]) -> Result<(), FerrousDBError> {
        for one in &self.0 {
            let value = one.value(Values(values))?;
            values[one.position] = value;
        }
        Ok(())
    }

    /// Those to compute again for a row that is given values in the columns
    /// at `written`: the ones made from any of these, and the ones at `asked`.
    pub(crate) fn following(&self, written: &[usize], asked: &[usize]) -> Vec<&Computed> {
        let follows = |one: &&Computed| {
            asked.contains(&one.position) || one.from.iter().any(|from| written.contains(from))
        };
        self.0.iter().filter(follows).collect()
    }
}

impl Computed {
    fn read(table: &Table, position: usize, text: &str) -> Result<Self, FerrousDBError> {
        let column = &table.schema[position];
        let name = &column.name;
        check_alone(column)?;
        let data_type = canonical_type(&column.data_type)
            .ok_or_else(|| FerrousDBError::UnsupportedType(column.data_type.clone()))?;
        let mut expression = read(text)?;
        let kind = expression.bind(table)?;

        let mut from = Vec::new();
        let mut fault = None;
        expression.visit(&mut |scalar| {
            let Scalar::Column(named) = scalar else {
                return;
            };
            let found = match named.slot {
                Some(Slot::Column(at)) if at == position => Err(mistake(format!(
                    "Column '{name}' cannot be generated from itself"
                ))),
                Some(Slot::Column(at)) if table.schema[at].generated().is_some() => {
                    Err(mistake(format!(
                        "Column '{name}' cannot be generated from '{}', which is generated too",
                        table.schema[at].name
                    )))
                }
                Some(Slot::Column(at)) => Ok(at),
                // The id of a row is not one of its values.
                Some(Slot::RowId) | None => Err(named.not_found()),
            };
            match found {
                Ok(at) => from.push(at),
                Err(err) => fault = fault.take().or(Some(err)),
            }
        });
        if let Some(fault) = fault {
            return Err(fault);
        }
        from.sort_unstable();
        from.dedup();

        // As for an expression in SET: a whole number is kept by a column of
        // reals, and NULL by any.
        let fits = match (data_type, kind) {
            ("REAL", Some("INTEGER")) | (_, None) => true,
            (declared, Some(kind)) => declared == kind,
        };
        if !fits {
            return Err(FerrousDBError::TypeMismatch(name.clone()));
        }
        Ok(Computed {
            position,
            name: name.clone(),
            data_type,
            expression,
            from,
        })
    }

    /// Where the column is in the schema.
    pub(crate) fn position(&self) -> usize {
        self.position
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Where the columns it is made from are.
    pub(crate) fn from(&self) -> &[usize] {
        &self.from
    }

    /// What the column has in a row, where `None` is NULL.
    pub(crate) fn value<'r, R: Record<'r>>(
        &self,
        row: R,
    ) -> Result<Option<DataType>, FerrousDBError> {
        let cannot = |err: FerrousDBError| {
            let reason = match err {
                FerrousDBError::Evaluation(reason) => reason,
                other => other.to_string(),
            };
            FerrousDBError::Evaluation(format!(
                "Column '{}' cannot be generated: {}",
                self.name, reason
            ))
        };
        let Some(value) = self.expression.eval(row).map_err(cannot)? else {
            return Ok(None);
        };
        match kept_as(self.data_type, value.into_owned()) {
            Some(value) => Ok(Some(value)),
            None => Err(cannot(FerrousDBError::TypeMismatch(self.name.clone()))),
        }
    }
}

/// Fails if the column is generated, which nothing gives a value to.
pub(crate) fn refuse_value(column: &ColumnSchema) -> Result<(), FerrousDBError> {
    match column.generated() {
        Some(_) => Err(FerrousDBError::ConstraintViolation(format!(
            "Column '{}' is generated and cannot be given a value",
            column.name
        ))),
        None => Ok(()),
    }
}

/// Fails if a generated column has what cannot go with its expression: a
/// second one, or a default.
pub(crate) fn check_alone(column: &ColumnSchema) -> Result<(), FerrousDBError> {
    let constraints = column.constraints.iter();
    let expressions =
        constraints.filter(|one| matches!(one, Constraint::Generated(_) | Constraint::Virtual(_)));
    match expressions.count() {
        0 => Ok(()),
        1 if column.has_default() => Err(with_default(&column.name)),
        1 => Ok(()),
        _ => Err(mistake(format!(
            "Column '{}' has more than one GENERATED",
            column.name
        ))),
    }
}

pub(crate) fn with_default(column: &str) -> FerrousDBError {
    mistake(format!(
        "Column '{column}' is generated and cannot have a DEFAULT"
    ))
}

/// Reads the text of an expression that a column is generated from.
fn read(text: &str) -> Result<Scalar, FerrousDBError> {
    let expression = Scalar::read(text)?;
    if let Some(function) = expression.volatile() {
        return Err(not_the_same("A generated column", function));
    }
    match expression.has_aggregate() {
        true => Err(mistake(format!(
            "A column cannot be generated from the rows of a group, as in \"{text}\""
        ))),
        false => Ok(expression),
    }
}

/// The one text there is for an expression, which is read back as the same.
pub(crate) fn written(expression: &Scalar) -> Result<String, FerrousDBError> {
    let Scalar::Condition(condition) = expression else {
        return expression.to_sql();
    };
    // Alone, a condition needs no brackets. Its names have only the quotes
    // that they need, if that is read as the same.
    let short = |column: &Column| names::sql_name(&column.name);
    let quoted = |column: &Column| condition::sql_column(column, true);
    let names: [&dyn Fn(&Column) -> String; 2] = [&short, &quoted];
    let texts = names.map(|names| condition.to_sql_with_names(names));
    texts
        .into_iter()
        .find(|text| read(text).is_ok_and(|read| read == *expression))
        .ok_or_else(|| mistake("The expression cannot be written as text".to_string()))
}

/// The one text there is for the expression that `text` is.
pub(crate) fn canonical(text: &str) -> Result<String, FerrousDBError> {
    written(&read(text)?)
}

/// The text of the expression of a generated column with other names for the
/// columns, all changed at the same time. Fails if it is not an expression.
pub fn rename_in_expression(
    text: &str,
    names: &HashMap<String, String>,
) -> Result<String, FerrousDBError> {
    let mut expression = read(text)?;
    expression.change(&mut |scalar| {
        if let Scalar::Column(column) = scalar {
            if let Some(new) = names.get(&column.name) {
                column.name.clone_from(new);
            }
        }
        Ok(false)
    })?;
    written(&expression)
}

/// The columns that the expression of a generated column names, or none if it
/// is not an expression.
pub fn columns_in_expression(text: &str) -> Vec<String> {
    let mut columns = Vec::new();
    if let Ok(expression) = read(text) {
        expression.visit(&mut |scalar| {
            if let Scalar::Column(column) = scalar {
                columns.push(column.name.clone());
            }
        });
    }
    columns
}

fn mistake(message: String) -> FerrousDBError {
    FerrousDBError::ParseError(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(columns: &[&str]) -> Table {
        let columns = columns.iter().map(|column| column.parse().unwrap());
        let columns = columns.map(|column: ColumnSchema| column.stored().unwrap());
        Table::new("t".to_string(), columns.collect())
    }

    #[test]
    fn the_text_is_one_for_each_expression() {
        for (text, expected) in [
            ("a+1", "a + 1"),
            ("( a ) + 1", "a + 1"),
            ("\"a\" + 1", "a + 1"),
            ("lower(\"a b\")", "LOWER(\"a b\")"),
            ("a > 1", "a > 1"),
            ("(a > 1)", "a > 1"),
            ("not (a > 1 and b is null)", "NOT (a > 1 AND b IS NULL)"),
            ("\"select\" is null", "\"select\" IS NULL"),
            ("\"a b\" = \"true\"", "\"a b\" = \"true\""),
            (
                "case when a>1 then 'x' else \"select\" end",
                "CASE WHEN a > 1 THEN 'x' ELSE \"select\" END",
            ),
            (
                "cast(a as varchar(3))||'it''s'",
                "CAST(a AS TEXT) || 'it''s'",
            ),
            ("1", "1"),
            ("NULL", "NULL"),
        ] {
            let once = canonical(text).unwrap();
            assert_eq!(once, expected, "{text}");
            assert_eq!(canonical(&once).unwrap(), once, "{text}");
        }
        for text in ["", "a +", "a, b", "COUNT(*)", "SUM(a) + 1", "(SELECT 1)"] {
            assert!(canonical(text).is_err(), "{text}");
        }
    }

    #[test]
    fn the_names_in_it_are_found_and_changed() {
        let text = "CASE WHEN a > 1 AND \"a b\" LIKE 'a%' THEN LOWER(c) ELSE a || 'a' END";
        assert_eq!(columns_in_expression(text), ["a", "a b", "c", "a"]);
        assert!(columns_in_expression("a +").is_empty());
        let names = HashMap::from([
            ("a".to_string(), "c".to_string()),
            ("c".to_string(), "select".to_string()),
        ]);
        assert_eq!(
            rename_in_expression(text, &names).unwrap(),
            "CASE WHEN c > 1 AND \"a b\" LIKE 'a%' THEN LOWER(\"select\") ELSE c || 'a' END"
        );
        assert!(rename_in_expression("a +", &names).is_err());
    }

    #[test]
    fn it_is_computed_for_a_row_and_for_one_that_is_changing() {
        let table = table(&[
            "a INT",
            "twice INT GENERATED ALWAYS AS (a * 2) STORED",
            "b TEXT",
            "both TEXT GENERATED ALWAYS AS (b || CAST(a AS TEXT)) STORED",
            "half REAL GENERATED ALWAYS AS (a) STORED",
        ]);
        let generated = Generated::of(&table).unwrap();
        assert!(!generated.is_empty());
        assert!(generated.has(1) && generated.has(3) && !generated.has(0));
        let from: Vec<&[usize]> = generated.iter().map(Computed::from).collect();
        assert_eq!(from, [&[0][..], &[0, 2], &[0]]);

        let int = DataType::Integer;
        let text = |value: &str| Some(DataType::Text(value.to_string()));
        let mut values = vec![Some(int(4)), Some(int(-1)), text("x"), None, None];
        generated.fill(&mut values).unwrap();
        assert_eq!(values[1], Some(int(8)));
        assert_eq!(values[3], text("x4"));
        let half = values[4].as_ref().map(DataType::get_value);
        assert_eq!(half.as_deref(), Some("4.0"));

        let positions = |computed: Vec<&Computed>| -> Vec<usize> {
            computed.into_iter().map(Computed::position).collect()
        };
        assert_eq!(positions(generated.following(&[2], &[])), [3]);
        assert_eq!(positions(generated.following(&[0], &[])), [1, 3, 4]);
        assert_eq!(positions(generated.following(&[2], &[1])), [1, 3]);
        assert!(generated.following(&[1, 3], &[]).is_empty());

        let row = Row { id: 7, values };
        let new = [(2, text("y")), (0, None)];
        let changed = Changed {
            row: &row,
            new: &new,
        };
        let both = generated.following(&[2], &[])[0];
        assert_eq!(both.name(), "both");
        assert_eq!(both.value(&row).unwrap(), text("x4"));
        assert_eq!(both.value(changed).unwrap(), None);
        let new = [(2, text("y"))];
        let changed = Changed {
            row: &row,
            new: &new,
        };
        assert_eq!(both.value(changed).unwrap(), text("y4"));
    }

    #[test]
    fn a_value_that_cannot_be_kept_is_an_error_with_the_name_of_the_column() {
        let table = table(&[
            "a INT",
            "r REAL GENERATED ALWAYS AS (a) STORED",
            "d INT GENERATED ALWAYS AS (1 / a) STORED",
        ]);
        let generated = Generated::of(&table).unwrap();
        // The first whole number that no real is.
        let mut values = vec![Some(DataType::Integer(9_007_199_254_740_993)), None, None];
        let err = generated.fill(&mut values).unwrap_err().to_string();
        assert!(err.contains("Column 'r' cannot be generated"), "{err}");
        let mut values = vec![Some(DataType::Integer(0)), None, None];
        let err = generated.fill(&mut values).unwrap_err().to_string();
        assert!(err.contains("Column 'd' cannot be generated"), "{err}");
        assert!(err.contains("divides by zero"), "{err}");
        assert_eq!(err.matches("Evaluation error").count(), 1, "{err}");
    }
}
