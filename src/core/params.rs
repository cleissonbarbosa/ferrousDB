//! Values for the parameters of a statement, the `?` and `?1` in it.
//!
//! They take the place of the parameters when the text has already been split
//! in tokens, so a value is never read as SQL, whatever is in it. The tokens
//! they become are those the parser only takes for values: it reads 'text' in
//! quotes as a name where one is expected, but not these.

use sqlparser::{
    ast::{Expr, Value},
    tokenizer::{Token, TokenWithLocation},
};

use super::{
    error_handling::FerrousDBError,
    row::{hex, DataType, Real},
};

/// A value for a parameter of a statement.
///
/// Integers, `f64`, `bool`, text and bytes become one, and so does an `Option`
/// of them, where `None` is NULL. [`params!`](crate::params) makes a list.
#[derive(Debug, Clone, PartialEq)]
pub struct Param(Result<Option<DataType>, f64>);

impl Param {
    pub const NULL: Param = Param(Ok(None));
}

impl From<DataType> for Param {
    fn from(value: DataType) -> Self {
        Param(Ok(Some(value)))
    }
}

/// One that is infinite or not a number is refused when the statement is run.
impl From<f64> for Param {
    fn from(number: f64) -> Self {
        Param(match Real::new(number) {
            Some(real) => Ok(Some(DataType::Real(real))),
            None => Err(number),
        })
    }
}

impl<T: Into<Param>> From<Option<T>> for Param {
    fn from(value: Option<T>) -> Self {
        value.map_or(Param::NULL, Into::into)
    }
}

macro_rules! values_from {
    ($($from:ty => |$value:ident| $to:expr;)*) => {$(
        impl From<$from> for DataType {
            fn from($value: $from) -> Self {
                $to
            }
        }

        impl From<$from> for Param {
            fn from(value: $from) -> Self {
                DataType::from(value).into()
            }
        }
    )*};
}

values_from! {
    i64 => |value| DataType::Integer(value);
    i32 => |value| DataType::Integer(value.into());
    i16 => |value| DataType::Integer(value.into());
    i8 => |value| DataType::Integer(value.into());
    u32 => |value| DataType::Integer(value.into());
    u16 => |value| DataType::Integer(value.into());
    u8 => |value| DataType::Integer(value.into());
    Real => |value| DataType::Real(value);
    bool => |value| DataType::Boolean(value);
    &str => |value| DataType::Text(value.to_string());
    String => |value| DataType::Text(value);
    &String => |value| DataType::Text(value.clone());
    &[u8] => |value| DataType::Blob(value.into());
    Vec<u8> => |value| DataType::Blob(value.into());
}

/// A list of [`Param`], of values that can be of different types. The word
/// `None` in it is NULL.
///
/// ```
/// use ferrous_db::{params, FerrousDB};
///
/// let mut db = FerrousDB::in_memory();
/// db.execute("CREATE TABLE people (id INT, name TEXT, age INT)")?;
/// db.execute_with(
///     "INSERT INTO people VALUES (?, ?, ?)",
///     params![1, "Conan O'Brien; --", None],
/// )?;
/// let found = db.query_with("SELECT name FROM people WHERE id = ?", params![1])?;
/// assert_eq!(found.rows[0][0], Some("Conan O'Brien; --".into()));
/// # Ok::<(), ferrous_db::FerrousDBError>(())
/// ```
///
/// A list of more than a hundred values is best made as a `Vec`.
#[macro_export]
macro_rules! params {
    ($($values:tt)*) => {
        $crate::__params!([] $($values)*)
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __params {
    ([$($done:expr,)*]) => {
        ::std::vec::Vec::<$crate::Param>::from([$($done,)*])
    };
    ([$($done:expr,)*] None $(, $($rest:tt)*)?) => {
        $crate::__params!([$($done,)* $crate::Param::NULL,] $($($rest)*)?)
    };
    ([$($done:expr,)*] $value:expr $(, $($rest:tt)*)?) => {
        $crate::__params!([$($done,)* $crate::Param::from($value),] $($($rest)*)?)
    };
}

/// The values of `params`, if they all are some.
pub(crate) fn values_of<P: Into<Param>>(
    params: impl IntoIterator<Item = P>,
) -> Result<Vec<Option<DataType>>, FerrousDBError> {
    let values = params.into_iter().zip(1..).map(|(param, number)| {
        let Param(value) = param.into();
        value.map_err(|value| {
            error(format!(
                "Value {number} is {value}, which is not a number that can be kept"
            ))
        })
    });
    values.collect()
}

/// Puts the values in the place of the parameters. There has to be a parameter
/// for each value and a value for each parameter.
pub(crate) fn bind(
    mut tokens: Vec<TokenWithLocation>,
    values: &[Option<DataType>],
) -> Result<Vec<TokenWithLocation>, FerrousDBError> {
    let mut unnumbered = 0;
    let mut numbered = false;
    let mut used = vec![false; values.len()];
    for TokenWithLocation { token, .. } in &mut tokens {
        let Token::Placeholder(name) = token else {
            continue;
        };
        let number = match name.strip_prefix('?') {
            Some("") => {
                unnumbered += 1;
                unnumbered
            }
            Some(digits) => {
                numbered = true;
                digits
                    .parse()
                    .ok()
                    .filter(|number| *number > 0)
                    .ok_or_else(|| {
                        error(format!("Unsupported parameter {name}: they start at ?1"))
                    })?
            }
            None => return Err(error(format!("Unsupported parameter {name}: use ? or ?1"))),
        };
        if numbered && unnumbered > 0 {
            return Err(error(
                "A statement cannot have both ? and numbered parameters such as ?1",
            ));
        }
        match values.get(number - 1) {
            Some(value) => {
                used[number - 1] = true;
                *token = token_of(value.as_ref());
            }
            // Those that are not numbered are first counted.
            None if numbered => {
                let given = match values.len() {
                    1 => "1 was".to_string(),
                    count => format!("{count} were"),
                };
                return Err(error(format!(
                    "Parameter {name} has no value: {given} given"
                )));
            }
            None => {}
        }
    }

    if !numbered && unnumbered != values.len() {
        let parameters = counted(unnumbered, "parameter");
        let given = match values.len() {
            1 => "1 value was".to_string(),
            count => format!("{count} values were"),
        };
        return Err(error(format!(
            "The statement has {parameters} but {given} given"
        )));
    }
    match used.iter().position(|used| !used) {
        Some(unused) => Err(error(format!(
            "Value {} is not for any parameter of the statement",
            unused + 1
        ))),
        None => Ok(tokens),
    }
}

/// A token for a value that the parser takes for a value and nothing else, and
/// that no text is read as.
pub(crate) fn token_of(value: Option<&DataType>) -> Token {
    match value {
        None => Token::Placeholder(NULL.to_string()),
        Some(DataType::Boolean(true)) => Token::Placeholder(TRUE.to_string()),
        Some(DataType::Boolean(false)) => Token::Placeholder(FALSE.to_string()),
        Some(DataType::Integer(number)) => Token::Number(number.to_string(), false),
        Some(DataType::Real(number)) => Token::Number(number.to_string(), false),
        Some(DataType::Text(text)) => Token::TripleSingleQuotedString(text.clone()),
        Some(DataType::Blob(bytes)) => Token::HexStringLiteral(hex::encode(bytes)),
    }
}

/// Parameters as they are written start with a sign.
const NULL: &str = "NULL";
const TRUE: &str = "TRUE";
const FALSE: &str = "FALSE";

/// Whether an expression is NULL, as the word or as the value of a parameter.
pub(crate) fn is_null(expr: &Expr) -> bool {
    match expr {
        Expr::Value(Value::Null) => true,
        Expr::Value(Value::Placeholder(name)) => name == NULL,
        _ => false,
    }
}

/// The flag an expression is, as the word or as the value of a parameter.
pub(crate) fn flag(expr: &Expr) -> Option<bool> {
    match expr {
        Expr::Value(Value::Boolean(flag)) => Some(*flag),
        Expr::Value(Value::Placeholder(name)) if name == TRUE => Some(true),
        Expr::Value(Value::Placeholder(name)) if name == FALSE => Some(false),
        _ => None,
    }
}

fn counted(count: usize, what: &str) -> String {
    match count {
        1 => format!("1 {what}"),
        count => format!("{count} {what}s"),
    }
}

fn error(message: impl ToString) -> FerrousDBError {
    FerrousDBError::ParseError(message.to_string())
}
