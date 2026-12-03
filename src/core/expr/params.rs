//! Values for the parameters of a statement, the `?` and `?1` in it.
//!
//! They take the place of the parameters when the text has already been split
//! in tokens, so a value is never read as SQL, whatever is in it. The tokens
//! they become are those the parser only takes for values: it reads 'text' in
//! quotes as a name where one is expected, but not these.

use std::{
    cell::RefCell,
    sync::{Arc, OnceLock},
};

use sqlparser::{
    ast::{Expr, Value},
    tokenizer::{Token, TokenWithLocation},
};

use crate::core::{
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

/// The parameters of a statement, in the order they are written, for a
/// statement that is read once and given values each time it is run.
#[derive(Debug, Clone)]
pub(crate) struct Shape {
    /// Whether they are numbered, as `?1` is.
    numbered: bool,
    /// The number of each, and how it is written.
    numbers: Vec<(usize, String)>,
}

impl Shape {
    /// Those of `tokens`. Fails as [`bind`] does for what no values can make
    /// right.
    pub(crate) fn of(tokens: &[TokenWithLocation]) -> Result<Shape, FerrousDBError> {
        let mut numbers = Vec::new();
        let mut unnumbered = 0;
        let mut numbered = false;
        for TokenWithLocation { token, .. } in tokens {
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
                    let number = digits.parse().ok().filter(|number| *number > 0);
                    let number = number.ok_or_else(|| {
                        error(format!("Unsupported parameter {name}: they start at ?1"))
                    })?;
                    // No statement can be given more values.
                    if number > MOST_PARAMETERS {
                        return Err(error(format!(
                            "Unsupported parameter {name}: the most is ?{MOST_PARAMETERS}"
                        )));
                    }
                    number
                }
                None => return Err(error(format!("Unsupported parameter {name}: use ? or ?1"))),
            };
            if numbered && unnumbered > 0 {
                return Err(error(
                    "A statement cannot have both ? and numbered parameters such as ?1",
                ));
            }
            numbers.push((number, name.clone()));
        }
        Ok(Shape { numbered, numbers })
    }

    /// How many values it takes.
    pub(crate) fn count(&self) -> usize {
        let numbers = self.numbers.iter().map(|(number, _)| *number);
        numbers.max().unwrap_or(0)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.numbers.is_empty()
    }

    /// The number of each parameter, in the order they are written.
    pub(crate) fn numbers(&self) -> impl Iterator<Item = usize> + '_ {
        self.numbers.iter().map(|(number, _)| *number)
    }

    /// Fails as [`bind`] does if `count` values are not one for each
    /// parameter.
    pub(crate) fn check(&self, count: usize) -> Result<(), FerrousDBError> {
        if self.numbered {
            if let Some((_, name)) = self.numbers.iter().find(|(number, _)| *number > count) {
                let given = match count {
                    1 => "1 was".to_string(),
                    count => format!("{count} were"),
                };
                return Err(error(format!(
                    "Parameter {name} has no value: {given} given"
                )));
            }
        } else if self.numbers.len() != count {
            let parameters = counted(self.numbers.len(), "parameter");
            let given = match count {
                1 => "1 value was".to_string(),
                count => format!("{count} values were"),
            };
            return Err(error(format!(
                "The statement has {parameters} but {given} given"
            )));
        }
        let is_used = |value: &usize| self.numbers.iter().any(|(number, _)| number == value);
        match (1..=count).find(|value| !is_used(value)) {
            Some(unused) => Err(error(format!(
                "Value {unused} is not for any parameter of the statement"
            ))),
            None => Ok(()),
        }
    }
}

/// The highest number of a parameter of a statement that is read once.
const MOST_PARAMETERS: usize = u32::MAX as usize;

/// Values that stand for the parameters of statements that are read once: a
/// blob that no SQL has, which each is replaced with when its statement runs.
///
/// Each process has its own, of bytes nobody can tell beforehand, followed by
/// the number of the parameter.
pub(crate) struct Marks;

/// Bytes of a mark: those of the process and four for the number.
const MARK_BYTES: usize = 20;

impl Marks {
    fn process() -> &'static [u8; 16] {
        static BYTES: OnceLock<[u8; 16]> = OnceLock::new();
        BYTES.get_or_init(|| {
            let mut bytes = [0; 16];
            // Without bytes from the system, those of the time and the
            // process still differ from what a statement has.
            #[cfg(not(target_arch = "wasm32"))]
            if getrandom::fill(&mut bytes).is_err() {
                let now = std::time::SystemTime::now();
                let since = now
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                bytes[..8].copy_from_slice(&since.as_nanos().to_le_bytes()[..8]);
                bytes[8..12].copy_from_slice(&std::process::id().to_le_bytes());
                bytes[12..].copy_from_slice(b"mark");
            }
            #[cfg(target_arch = "wasm32")]
            {
                bytes.copy_from_slice(b"ferrous_wasmmark");
            }
            bytes
        })
    }

    /// The mark of the parameter with this number.
    pub(crate) fn of(number: usize) -> Box<[u8]> {
        let mut bytes = Vec::with_capacity(MARK_BYTES);
        bytes.extend_from_slice(Marks::process());
        bytes.extend_from_slice(&(number as u32).to_be_bytes());
        bytes.into()
    }

    /// The token of the mark of a parameter.
    pub(crate) fn token(number: usize) -> Token {
        Token::HexStringLiteral(hex::encode(&Marks::of(number)))
    }

    /// The number of the parameter that some bytes are the mark of.
    pub(crate) fn number(bytes: &[u8]) -> Option<usize> {
        let (process, number) = bytes.split_at_checked(16)?;
        let number: [u8; 4] = number.try_into().ok()?;
        (process == Marks::process()).then(|| u32::from_be_bytes(number) as usize)
    }

    /// Whether a text has the mark of a parameter.
    pub(crate) fn are_in(text: &str) -> bool {
        text.contains(&hex::encode(Marks::process()))
    }

    /// The same for the digits of a blob, as a token has them.
    pub(crate) fn number_in_digits(digits: &str) -> Option<usize> {
        if digits.len() != 2 * MARK_BYTES {
            return None;
        }
        Marks::number(&hex::decode(digits)?)
    }
}

/// A statement that is read once, while it runs: the texts it keeps, as of a
/// `WHERE`, which have marks, and the values of its parameters.
struct Bound {
    texts: Arc<[String]>,
    values: Vec<Option<DataType>>,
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
    pub(crate) fn with(texts: Arc<[String]>, values: Vec<Option<DataType>>) -> Running {
        RUNNING.with(|running| running.borrow_mut().push(Bound { texts, values }));
        Running(())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.with(|running| running.borrow_mut().pop());
    }
}

/// Puts the values of the statement that is running in the place of their
/// marks among the `tokens` of `sql`, if `sql` is one of its texts: as tokens
/// of values, as [`bind`] does. What any other text has, such as the values of
/// a row that a trigger is given, is left as it is.
pub(crate) fn fill_marks(sql: &str, tokens: &mut [TokenWithLocation]) {
    RUNNING.with(|running| {
        let running = running.borrow();
        let Some(bound) = running.last() else {
            return;
        };
        if !bound.texts.iter().any(|text| text == sql) {
            return;
        }
        for TokenWithLocation { token, .. } in tokens {
            let Token::HexStringLiteral(digits) = token else {
                continue;
            };
            let number = Marks::number_in_digits(digits);
            let value = number.and_then(|number| bound.values.get(number.checked_sub(1)?));
            if let Some(value) = value {
                *token = token_of(value.as_ref());
            }
        }
    });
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
