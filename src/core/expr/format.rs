//! The formats of `PRINTF`, the rounding of `ROUND` and the SQL text from
//! `QUOTE`.
//!
//! The stored binary value is rounded half away from zero to the requested
//! precision, with at most 16 significant digits for `PRINTF` and 20 for
//! `ROUND` with a positive precision. Thus `0.125` with two decimals is
//! `0.13`, and the float for `2.675` is just below the midpoint and gives
//! `2.67`. `PRINTF` pads with zeros beyond its significant digits.
//!
//! User-supplied widths and precisions are checked against the output limit
//! before allocating the text.

use crate::core::row::{hex, DataType};

/// The rounded significant digits of a number and where its decimal point is.
#[derive(Debug, Clone, PartialEq)]
struct Decoded {
    /// At least one, and no zero at the end.
    digits: Vec<u8>,
    /// How many of the digits are before the point; it may be more than there
    /// are, or less than none.
    point: i64,
}

/// Rounds the magnitude to `round` significant digits if positive, or to
/// `-round` decimals otherwise. `most` caps the significant digits.
fn decode(number: f64, round: i64, most: usize) -> Decoded {
    if number == 0.0 || !number.is_finite() {
        return Decoded {
            digits: vec![b'0'],
            point: 1,
        };
    }
    let number = number.abs();
    // Keep guard digits beyond either significant-digit limit.
    let scientific = format!("{number:.23e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let mut digits: Vec<u8> = mantissa.bytes().filter(u8::is_ascii_digit).collect();
    let mut point = exponent.parse::<i64>().unwrap_or(0) + 1;
    let wanted = if round <= 0 {
        point.saturating_sub(round)
    } else {
        round
    };
    let kept = (wanted.max(0) as usize).min(most);
    let up = wanted >= 0
        && match digits.get(kept..) {
            Some([b'5', rest @ ..]) if rest.iter().all(|&digit| digit == b'0') => {
                // The guard digits can still round a value onto the midpoint.
                // A 53-bit significand times at most 5^1074 needs at most 767
                // decimal digits, so this spelling gives the exact next digit.
                format!("{number:.766e}")
                    .bytes()
                    .filter(u8::is_ascii_digit)
                    .nth(kept)
                    .unwrap()
                    >= b'5'
            }
            Some([next, ..]) => *next >= b'5',
            _ => false,
        };
    digits.truncate(kept);
    if up {
        let mut at = kept;
        loop {
            if at == 0 {
                digits.insert(0, b'1');
                point += 1;
                break;
            }
            at -= 1;
            if digits[at] == b'9' {
                digits[at] = b'0';
            } else {
                digits[at] += 1;
                break;
            }
        }
    }
    if digits.is_empty() {
        digits.push(b'0');
        point = 1;
    }
    while digits.len() > 1 && digits.last() == Some(&b'0') {
        digits.pop();
    }
    Decoded { digits, point }
}

impl Decoded {
    /// How many bytes it takes with `decimals` decimals.
    fn length(&self, decimals: usize) -> usize {
        let whole = usize::try_from(self.point.max(1)).unwrap_or(usize::MAX);
        let fraction = match decimals {
            0 => 0,
            decimals => decimals.saturating_add(1),
        };
        whole.saturating_add(fraction)
    }

    /// It with `decimals` decimals, as `%f` writes it.
    fn fixed(&self, decimals: usize) -> String {
        let mut text = String::with_capacity(self.length(decimals));
        let digit = |at: usize| char::from(self.digits.get(at).copied().unwrap_or(b'0'));
        let mut used = 0;
        if self.point <= 0 {
            text.push('0');
        } else {
            for at in 0..self.point as usize {
                text.push(digit(at));
            }
            used = (self.point as usize).min(self.digits.len());
        }
        if decimals == 0 {
            return text;
        }
        text.push('.');
        let zeros = usize::try_from(-self.point).unwrap_or(0).min(decimals);
        text.extend(std::iter::repeat_n('0', zeros));
        for at in 0..decimals - zeros {
            text.push(digit(used + at));
        }
        text
    }
}

/// `number` written with `decimals` decimals, as `printf('%.Nf')` writes a
/// number that is not negative: from no more than 16 significant digits.
pub(crate) fn fixed(number: f64, decimals: usize) -> String {
    decode(number, -(decimals as i64), 16).fixed(decimals)
}

/// What `ROUND` gives: `number` with no more than `digits` decimals, of
/// which SQLite keeps 30 at most.
pub(crate) fn round(number: f64, digits: u64) -> f64 {
    // It has no fraction to round.
    if number.abs() > 4_503_599_627_370_496.0 {
        return number;
    }
    match digits.min(30) as usize {
        // As SQLite computes it: (i64)(r + 0.5) for a positive r.
        0 => {
            let half = if number < 0.0 { -0.5 } else { 0.5 };
            ((number + half) as i64) as f64
        }
        digits => {
            let text = decode(number, -(digits as i64), 20).fixed(digits);
            let value: f64 = text.parse().unwrap_or(number.abs());
            if number < 0.0 {
                -value
            } else {
                value
            }
        }
    }
}

/// A number with `digits` significant digits and no zeros after them, as
/// SQLite's `%.16g` writes it.
pub(crate) fn general(number: f64, digits: usize) -> String {
    let decoded = decode(number, digits as i64, digits);
    let sign = if number < 0.0 { "-" } else { "" };
    let exponent = decoded.point - 1;
    if exponent < -4 || exponent >= digits as i64 {
        let mut mantissa = String::new();
        mantissa.push(char::from(decoded.digits[0]));
        if decoded.digits.len() > 1 {
            mantissa.push('.');
            mantissa.extend(decoded.digits[1..].iter().map(|&digit| char::from(digit)));
        }
        let exponent_sign = if exponent < 0 { '-' } else { '+' };
        return format!("{sign}{mantissa}e{exponent_sign}{:02}", exponent.abs());
    }
    let decimals = usize::try_from(digits as i64 - 1 - exponent).unwrap_or(0);
    let text = decoded.fixed(decimals);
    let text = match text.contains('.') {
        true => text.trim_end_matches('0').trim_end_matches('.'),
        false => &text,
    };
    format!("{sign}{text}")
}

/// What `QUOTE` gives: the value as it is written in SQL.
pub(crate) fn quote(value: Option<&DataType>) -> String {
    match value {
        None => "NULL".to_string(),
        Some(DataType::Text(text)) => format!("'{}'", text.replace('\'', "''")),
        Some(DataType::Blob(bytes)) => format!("X'{}'", hex::encode(bytes)),
        Some(other) => other.to_sql(),
    }
}

/// A part of a format of `PRINTF`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Piece<'a> {
    Text(&'a str),
    Value(Spec),
}

/// How a value is written, as in `%-08.2f`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Spec {
    /// `-`: on the left of its width.
    left: bool,
    /// `+` or a space: what a number that is not negative has before it.
    sign: Option<char>,
    /// `0`: zeros on the left of a number, up to its width.
    zeros: bool,
    width: usize,
    precision: Option<usize>,
    pub(crate) conversion: Conversion,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Conversion {
    /// `%d` and `%i`.
    Decimal,
    /// `%f`.
    Fixed,
    /// `%s`.
    Text,
    /// `%x`, `%X` and `%o`, of the 64 bits of a number.
    Hex,
    UpperHex,
    Octal,
    /// `%%`, which takes no value.
    Percent,
}

impl Conversion {
    /// The types of the values it writes.
    pub(crate) fn takes(self) -> &'static [&'static str] {
        match self {
            Conversion::Fixed => &["INTEGER", "REAL"],
            Conversion::Text => &["TEXT"],
            _ => &["INTEGER"],
        }
    }

    fn letter(self) -> char {
        match self {
            Conversion::Decimal => 'd',
            Conversion::Fixed => 'f',
            Conversion::Text => 's',
            Conversion::Hex => 'x',
            Conversion::UpperHex => 'X',
            Conversion::Octal => 'o',
            Conversion::Percent => '%',
        }
    }
}

impl Spec {
    /// How it is called in a message, as `%d`.
    pub(crate) fn name(self) -> String {
        format!("%{}", self.conversion.letter())
    }
}

const CONVERSIONS: &str = "use %d, %i, %f, %s, %x, %X, %o and %%, with the flags -, +, space \
                           and 0, a width and a precision";

/// The parts of a format of `PRINTF`.
pub(crate) fn pieces(format: &str) -> Result<Vec<Piece<'_>>, String> {
    let mut pieces = Vec::new();
    let mut rest = format;
    while let Some(percent) = rest.find('%') {
        if percent > 0 {
            pieces.push(Piece::Text(&rest[..percent]));
        }
        let spec = &rest[percent + 1..];
        // A `%` at the end is itself, as in SQLite.
        if spec.is_empty() {
            pieces.push(Piece::Text("%"));
            return Ok(pieces);
        }
        let bytes = spec.as_bytes();
        let mut at = 0;
        let (mut left, mut sign, mut zeros) = (false, None, false);
        loop {
            match bytes.get(at) {
                Some(b'-') => left = true,
                Some(b'+') => sign = Some('+'),
                Some(b' ') => sign = sign.or(Some(' ')),
                Some(b'0') => zeros = true,
                Some(flag @ (b'#' | b',' | b'!')) => {
                    return Err(format!(
                        "PRINTF does not support the flag {}: {CONVERSIONS}",
                        char::from(*flag)
                    ))
                }
                _ => break,
            }
            at += 1;
        }
        let number = |at: &mut usize| -> Option<usize> {
            let start = *at;
            while bytes.get(*at).is_some_and(u8::is_ascii_digit) {
                *at += 1;
            }
            let digits = &spec[start..*at];
            // One that does not fit asks for more than any text can be.
            (!digits.is_empty()).then(|| digits.parse().unwrap_or(usize::MAX))
        };
        let width = number(&mut at).unwrap_or(0);
        let precision = match bytes.get(at) {
            Some(b'.') => {
                at += 1;
                Some(number(&mut at).unwrap_or(0))
            }
            _ => None,
        };
        if bytes.get(at) == Some(&b'*') {
            return Err(format!(
                "PRINTF does not take a width or a precision from a value: {CONVERSIONS}"
            ));
        }
        // What C writes for a long number, which changes nothing in SQL.
        for _ in 0..2 {
            if bytes.get(at) == Some(&b'l') {
                at += 1;
            }
        }
        let conversion = match bytes.get(at) {
            Some(b'%') => Conversion::Percent,
            Some(b'd' | b'i') => Conversion::Decimal,
            Some(b'f') => Conversion::Fixed,
            Some(b's') => Conversion::Text,
            Some(b'x') => Conversion::Hex,
            Some(b'X') => Conversion::UpperHex,
            Some(b'o') => Conversion::Octal,
            _ => {
                let written: String = spec.chars().take(at + 1).collect();
                return Err(format!("PRINTF does not support %{written}: {CONVERSIONS}"));
            }
        };
        pieces.push(Piece::Value(Spec {
            left,
            sign,
            zeros,
            width,
            precision,
            conversion,
        }));
        rest = &spec[at + 1..];
    }
    if !rest.is_empty() {
        pieces.push(Piece::Text(rest));
    }
    Ok(pieces)
}

/// The values that a format writes: all but `%%`.
pub(crate) fn specs<'a>(pieces: &'a [Piece]) -> impl Iterator<Item = Spec> + 'a {
    pieces.iter().filter_map(|piece| match piece {
        Piece::Value(spec) if spec.conversion != Conversion::Percent => Some(*spec),
        _ => None,
    })
}

/// What `PRINTF` gives for values that are of the types the format takes, if
/// it is no longer than `most` bytes.
pub(crate) fn printf(
    pieces: &[Piece],
    values: &[&DataType],
    most: usize,
) -> Result<String, String> {
    let wanted = specs(pieces).count();
    if wanted != values.len() {
        return Err(counted(wanted, values.len()));
    }
    let too_long = || format!("PRINTF would make a text of more than {most} bytes");
    let mut values = values.iter();
    let mut text = String::new();
    for piece in pieces {
        let room = most - text.len();
        match piece {
            Piece::Text(written) if written.len() <= room => text.push_str(written),
            Piece::Text(_) => return Err(too_long()),
            Piece::Value(spec) if spec.conversion == Conversion::Percent => {
                spec.write(&mut text, "%", room).ok_or_else(too_long)?;
            }
            Piece::Value(spec) => {
                let value = values.next().copied();
                spec.value(&mut text, value, room)?.ok_or_else(too_long)?;
            }
        }
    }
    Ok(text)
}

/// Says that a format writes another number of values than it is given.
pub(crate) fn counted(wanted: usize, given: usize) -> String {
    let values = |count: usize| match count {
        1 => "1 value".to_string(),
        count => format!("{count} values"),
    };
    format!(
        "PRINTF writes {} and is given {}",
        values(wanted),
        values(given)
    )
}

fn shown(value: Option<&DataType>) -> String {
    let value = value.map_or_else(|| "NULL".to_string(), DataType::to_sql);
    match value.char_indices().nth(60) {
        Some((end, _)) => format!("{}...", &value[..end]),
        None => value,
    }
}

impl Spec {
    /// Writes a value as it says, in no more than `room` bytes. `Ok(None)` if
    /// it takes more.
    fn value(
        self,
        text: &mut String,
        value: Option<&DataType>,
        room: usize,
    ) -> Result<Option<()>, String> {
        let wrong = || format!("PRINTF {} cannot write {}", self.name(), shown(value));
        let Some(value) = value else {
            return Err(wrong());
        };
        Ok(match (self.conversion, value) {
            (Conversion::Decimal, DataType::Integer(number)) => {
                let sign = if *number < 0 { Some('-') } else { self.sign };
                self.integer(text, sign, &number.unsigned_abs().to_string(), room)
            }
            (Conversion::Hex, DataType::Integer(number)) => {
                self.integer(text, None, &format!("{:x}", *number as u64), room)
            }
            (Conversion::UpperHex, DataType::Integer(number)) => {
                self.integer(text, None, &format!("{:X}", *number as u64), room)
            }
            (Conversion::Octal, DataType::Integer(number)) => {
                self.integer(text, None, &format!("{:o}", *number as u64), room)
            }
            (Conversion::Fixed, DataType::Integer(number)) => self.real(text, *number as f64, room),
            (Conversion::Fixed, DataType::Real(number)) => self.real(text, number.get(), room),
            (Conversion::Text, DataType::Text(written)) => {
                // In bytes, as SQLite counts them.
                let length = self
                    .precision
                    .map_or(written.len(), |most| most.min(written.len()));
                let Some(kept) = written.get(..length) else {
                    return Err(format!(
                        "PRINTF {} would cut a character of {} in two: the precision of %s is in \
                         bytes",
                        self.name(),
                        shown(Some(value))
                    ));
                };
                self.write(text, kept, room)
            }
            _ => return Err(wrong()),
        })
    }

    /// Writes `written` padded with spaces to its width.
    fn write(self, text: &mut String, written: &str, room: usize) -> Option<()> {
        let padding = self.width.saturating_sub(written.len());
        if written.len().saturating_add(padding) > room {
            return None;
        }
        let spaces = std::iter::repeat_n(' ', padding);
        if !self.left {
            text.extend(spaces.clone());
        }
        text.push_str(written);
        if self.left {
            text.extend(spaces);
        }
        Some(())
    }

    /// Writes digits as SQLite writes those of `%d`, `%x` and `%o`: the `0`
    /// flag gives as many digits as the width has room for, also with `-`,
    /// and the precision is the fewest digits.
    fn integer(
        self,
        text: &mut String,
        sign: Option<char>,
        digits: &str,
        room: usize,
    ) -> Option<()> {
        let signs = usize::from(sign.is_some());
        let mut fewest = self.precision.unwrap_or(0);
        if self.zeros && fewest < self.width.saturating_sub(signs) {
            fewest = self.width - signs;
        }
        let length = fewest.max(digits.len()).checked_add(signs)?;
        if length > room || self.width > room {
            return None;
        }
        let zeros = fewest.saturating_sub(digits.len());
        let mut written = String::with_capacity(length);
        written.extend(sign);
        written.extend(std::iter::repeat_n('0', zeros));
        written.push_str(digits);
        self.write(text, &written, room)
    }

    /// Writes a number as SQLite writes `%f`: zeros after the sign with the
    /// `0` flag, but for `-`, which puts spaces after it.
    fn real(self, text: &mut String, number: f64, room: usize) -> Option<()> {
        let decimals = self.precision.unwrap_or(6);
        let sign = if number < 0.0 { Some('-') } else { self.sign };
        let round = -i64::try_from(decimals).unwrap_or(i64::MAX);
        let decoded = decode(number.abs(), round, 16);
        let length = usize::from(sign.is_some()).saturating_add(decoded.length(decimals));
        if length > room || self.width > room {
            return None;
        }
        let mut written = String::with_capacity(length.max(self.width));
        written.extend(sign);
        let padding = self.width.saturating_sub(length);
        if self.zeros && !self.left {
            written.extend(std::iter::repeat_n('0', padding));
        }
        written.push_str(&decoded.fixed(decimals));
        self.write(text, &written, room)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::row::Real;

    fn printed(format: &str, values: &[DataType]) -> Result<String, String> {
        let pieces = pieces(format)?;
        let values: Vec<&DataType> = values.iter().collect();
        printf(&pieces, &values, 1 << 20)
    }

    fn int(number: i64) -> DataType {
        DataType::Integer(number)
    }

    fn real(number: f64) -> DataType {
        DataType::Real(Real::new(number).unwrap())
    }

    fn text(text: &str) -> DataType {
        DataType::Text(text.to_string())
    }

    #[test]
    fn numbers_are_written_from_their_first_digits_as_sqlite_writes_them() {
        for (number, digits, expected) in [
            (0.125, 2, "0.13"),
            (0.375, 2, "0.38"),
            (2.675, 2, "2.67"),
            (2.345, 2, "2.35"),
            (1.005, 2, "1.00"),
            (0.3, 17, "0.30000000000000000"),
            (2.5, 0, "3"),
            (0.5, 0, "1"),
            (9.5, 0, "10"),
            (99.995, 2, "100.00"),
            (1.23456, 6, "1.234560"),
            (0.1, 20, "0.10000000000000000000"),
            (1e15 + 0.125, 2, "1000000000000000.00"),
            (1e20, 6, "100000000000000000000.000000"),
            (0.0, 2, "0.00"),
            (0.001, 1, "0.0"),
            (0.06, 1, "0.1"),
            (123456789.125, 2, "123456789.13"),
        ] {
            assert_eq!(fixed(number, digits), expected, "{number} {digits}");
        }
        for (number, digits, expected) in [
            (2.567, 2, 2.57),
            (2.5, 0, 3.0),
            (-2.5, 0, -3.0),
            (1.15, 1, 1.1),
            (2.675, 2, 2.67),
            (1.005, 2, 1.0),
            (0.125, 2, 0.13),
            (-0.125, 2, -0.13),
            (1e300, 2, 1e300),
            (1e-10, 5, 0.0),
            (5.0, 0, 5.0),
            (0.5, 999, 0.5),
            (0.49999999999999994, 0, 1.0),
            (-0.49999999999999994, 0, -1.0),
        ] {
            assert_eq!(round(number, digits), expected, "{number} {digits}");
        }
        for (number, expected) in [
            (2460374.797329282, "2460374.797329282"),
            (0.5, "0.5"),
            (2460385.0, "2460385"),
            (1e20, "1e+20"),
            (0.00001, "1e-05"),
        ] {
            assert_eq!(general(number, 16), expected, "{number}");
        }
    }

    #[test]
    fn printf_writes_what_sqlite_writes() {
        for (format, values, expected) in [
            (
                "%05.2f|%d|%s",
                vec![real(1.23456), int(42), text("x")],
                "01.23|42|x",
            ),
            ("%s!", vec![text("hi")], "hi!"),
            (
                "%5d|%-5d|%05d|%+d|% d",
                vec![int(42), int(42), int(-42), int(42), int(42)],
                "   42|42   |-0042|+42| 42",
            ),
            (
                "%.3s|%5s|%-5s|",
                vec![text("abcdef"), text("ab"), text("ab")],
                "abc|   ab|ab   |",
            ),
            (
                "%f|%.0f|%10.3f|%-10.2f|%+.1f",
                vec![real(1.23456), real(2.5), real(-1.5), real(1.0), real(2.25)],
                "1.234560|3|    -1.500|1.00      |+2.3",
            ),
            (
                "%x|%X|%o|%%",
                vec![int(255), int(255), int(8)],
                "ff|FF|10|%",
            ),
            ("%x", vec![int(-1)], "ffffffffffffffff"),
            ("%5.1s|", vec![text("xyz")], "    x|"),
            ("%.2d", vec![int(5)], "05"),
            ("%08.3f", vec![real(-1.23456)], "-001.235"),
            ("%f", vec![int(2)], "2.000000"),
            ("%lld %ld", vec![int(1), int(2)], "1 2"),
            ("%-4s|", vec![text("é")], "é  |"),
            ("%5s|", vec![text("é")], "   é|"),
            ("no values", vec![], "no values"),
            ("100%%", vec![], "100%"),
            ("%5%|", vec![], "    %|"),
            ("50%", vec![], "50%"),
            // The flags of SQLite, which are not those of C.
            ("%+x|% x|%+o", vec![int(255), int(255), int(8)], "ff|ff|10"),
            ("%+05x", vec![int(255)], "000ff"),
            ("%-05d|", vec![int(42)], "00042|"),
            ("%-08x", vec![int(255)], "000000ff"),
            ("%+08.3d", vec![int(5)], "+0000005"),
            ("%8.3d|", vec![int(5)], "     005|"),
            ("%05s", vec![text("ab")], "   ab"),
            ("%.0d", vec![int(0)], "0"),
            ("%.2f", vec![real(-0.001)], "-0.00"),
            ("%+.1f|% .1f", vec![real(2.25), real(2.25)], "+2.3| 2.3"),
            ("%-08.2f|", vec![real(1.5)], "1.50    |"),
            ("%d", vec![int(i64::MIN)], "-9223372036854775808"),
        ] {
            assert_eq!(
                printed(format, &values).as_deref(),
                Ok(expected),
                "{format}"
            );
        }
    }

    #[test]
    fn printf_counts_sign_bytes_toward_the_limit() {
        for (format, value, expected) in [
            ("x%+.3d", int(7), "x+007"),
            ("x% .3d", int(7), "x 007"),
            ("x%.3d", int(-7), "x-007"),
            ("x%+.1f", real(7.0), "x+7.0"),
        ] {
            let pieces = pieces(format).unwrap();
            let limit = expected.len() - 1;
            assert_eq!(
                printf(&pieces, &[&value], limit),
                Err(format!(
                    "PRINTF would make a text of more than {limit} bytes"
                ))
            );
            assert_eq!(
                printf(&pieces, &[&value], expected.len()).as_deref(),
                Ok(expected)
            );
        }
    }

    #[test]
    fn printf_refuses_what_it_cannot_write() {
        for (format, values, words) in [
            ("%d", vec![], "writes 1 value and is given 0"),
            ("%d %d", vec![int(1)], "writes 2 values and is given 1"),
            ("x", vec![int(1)], "writes 0 values and is given 1"),
            ("%d", vec![real(3.9)], "%d cannot write 3.9"),
            ("%s", vec![int(12)], "%s cannot write 12"),
            ("%f", vec![text("1")], "%f cannot write '1'"),
            ("%c", vec![int(65)], "does not support %c"),
            ("%e", vec![real(1.0)], "does not support %e"),
            ("%#x", vec![int(1)], "the flag #"),
            ("%*d", vec![int(1)], "from a value"),
            ("%.1s", vec![text("é")], "would cut a character"),
            ("%99999999999d", vec![int(1)], "more than 1048576 bytes"),
            ("%.2000000f", vec![real(1.5)], "more than 1048576 bytes"),
        ] {
            let err = printed(format, &values).unwrap_err();
            assert!(err.contains(words), "{format}: {err}");
        }
        // Wider than Rust's formatter takes.
        let wide = printed("%70000d|%.70000f", &[int(1), real(1.5)]).unwrap();
        assert_eq!(wide.len(), 70000 + 1 + 70002);
        assert!(wide.starts_with(' ') && wide.ends_with('0'));
    }

    #[test]
    fn values_are_quoted_as_sql() {
        assert_eq!(quote(Some(&text("it's"))), "'it''s'");
        assert_eq!(quote(Some(&int(1))), "1");
        assert_eq!(quote(Some(&real(1.5))), "1.5");
        assert_eq!(quote(Some(&DataType::Boolean(true))), "true");
        assert_eq!(quote(Some(&DataType::Blob(vec![10].into()))), "X'0A'");
        assert_eq!(quote(None), "NULL");
    }
}
