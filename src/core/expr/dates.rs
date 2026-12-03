//! Dates and times as SQLite's `DATE`, `TIME`, `DATETIME`, `STRFTIME`,
//! `JULIANDAY` and `UNIXEPOCH` read, change and write them, following its
//! `date.c`.
//!
//! A moment is kept as SQLite keeps it: in milliseconds since the noon that
//! starts julian day 0, which was 24 November 4714 BC in the calendar of
//! today. It is read from a text such as `2024-03-15 10:20:30.5`,
//! `2024-03-15T10:20Z`, `-0001-12-31`, `2024-03-15` or `10:20`, from a number
//! of julian days, or is `'now'`, the time of the statement. Then each
//! modifier, such as `+1 month` or `start of day`, changes it. There is no
//! time zone but UTC.
//!
//! What SQLite gives NULL for is an error here: a text that is no time, a
//! day that its month does not have, a modifier that it does not know and a
//! moment before julian day 0 (-4713-11-24 12:00:00) or after 9999, which is
//! checked after each modifier.

use crate::core::{clock, format};

/// Milliseconds in a day.
const DAY: i64 = 86_400_000;

/// The moment 1970-01-01 00:00:00.
const UNIX_START: i64 = 210_866_760_000_000;

/// The first moment after 9999-12-31 23:59:59.999.
const END: i64 = 464_269_060_800_000;

/// Julian days that a number can be: those of the moments above.
const MOST_DAYS: f64 = 5_373_484.5;

/// What a time is read from.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Time<'a> {
    /// The time of the statement.
    Now,
    Text(&'a str),
    /// A number of julian days, or of seconds since 1970 with `unixepoch`.
    Number(f64),
}

/// A moment that a time and its modifiers are.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Moment {
    at: i64,
    /// The seconds as they were written, which SQLite writes back as they
    /// are while no modifier changes the time.
    seconds: Option<f64>,
    /// Whether it is written with milliseconds: the modifier `subsec`.
    subsec: bool,
}

/// What is known of a time while its modifiers are applied.
#[derive(Debug, Clone, Copy)]
struct State {
    at: Option<i64>,
    /// A number that is not yet read as days or seconds.
    raw: Option<f64>,
    seconds: Option<f64>,
    /// The days that the last month or year that was added went past the end
    /// of its month, as `floor` takes them back.
    overflow: i64,
    subsec: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Unit {
    Second,
    Minute,
    Hour,
    Day,
    Month,
    Year,
}

impl Unit {
    /// Its name, and its seconds, a month being 30 days and a year 365 for
    /// what is not whole of them, and how many of it SQLite takes at most.
    fn of(self) -> (&'static str, f64, f64) {
        match self {
            Unit::Second => ("second", 1.0, 4.6427e14),
            Unit::Minute => ("minute", 60.0, 7.7379e12),
            Unit::Hour => ("hour", 3600.0, 1.2897e11),
            Unit::Day => ("day", 86_400.0, 5_373_485.0),
            Unit::Month => ("month", 2_592_000.0, 176_546.0),
            Unit::Year => ("year", 31_536_000.0, 14_713.0),
        }
    }
}

/// A change of a moment.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Modifier {
    /// So many of a unit, as in `+1.5 hours`.
    Add(f64, Unit),
    /// `±HH:MM[:SS.SSS]`, in milliseconds.
    Clock(i64),
    /// `±YYYY-MM-DD`, and maybe a time after it in milliseconds.
    Calendar {
        negative: bool,
        years: i64,
        months: i64,
        days: i64,
        millis: i64,
    },
    StartOf(Unit),
    EndOf(Unit),
    /// To the next day that is this one of the week, where 0 is Sunday,
    /// unless it is that day; to the one before with a minus.
    Weekday(i64, bool),
    UnixEpoch,
    JulianDay,
    Auto,
    Subsec,
    Ceiling,
    Floor,
}

const MODIFIERS: &str = "use +N days, hours, minutes, seconds, months or years, +HH:MM, \
                         +YYYY-MM-DD, start of or end of day, month or year, weekday N, \
                         unixepoch, julianday, auto, subsec, ceiling or floor";

/// Whether a character is a space, as SQLite's `sqlite3Isspace` tells.
fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r')
}

/// A number as SQLite's `sqlite3AtoF` reads one: spaces around it, a sign,
/// digits with a point and an exponent.
fn number(text: &str) -> Option<f64> {
    let text = text.trim_matches(is_space);
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (mantissa, exponent) = match digits.find(['e', 'E']) {
        Some(at) => (&digits[..at], Some(&digits[at + 1..])),
        None => (digits, None),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let all_digits = |part: &str| part.bytes().all(|c| c.is_ascii_digit());
    let valid = !(whole.is_empty() && fraction.is_empty())
        && all_digits(whole)
        && all_digits(fraction)
        && exponent.is_none_or(|exponent| {
            let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
            !exponent.is_empty() && all_digits(exponent)
        });
    let number: f64 = valid.then(|| text.parse().ok()).flatten()?;
    number.is_finite().then_some(number)
}

impl Modifier {
    fn read(text: &str) -> Result<Modifier, String> {
        let unknown = || format!("'{text}' is not a modifier of a time: {MODIFIERS}");
        let lower = text.to_ascii_lowercase();
        match lower.as_str() {
            "unixepoch" => return Ok(Modifier::UnixEpoch),
            "julianday" => return Ok(Modifier::JulianDay),
            "auto" => return Ok(Modifier::Auto),
            "subsec" | "subsecond" => return Ok(Modifier::Subsec),
            "ceiling" => return Ok(Modifier::Ceiling),
            "floor" => return Ok(Modifier::Floor),
            "localtime" | "utc" => {
                return Err(format!(
                    "'{text}' cannot be computed: there is no time zone but UTC"
                ))
            }
            _ => {}
        }
        for (start, is_start) in [("start of ", true), ("end of ", false)] {
            if let Some(unit) = lower.strip_prefix(start) {
                let unit = match unit {
                    "day" => Unit::Day,
                    "month" => Unit::Month,
                    "year" => Unit::Year,
                    _ => return Err(unknown()),
                };
                return Ok(match is_start {
                    true => Modifier::StartOf(unit),
                    false => Modifier::EndOf(unit),
                });
            }
        }
        if let Some(day) = lower.strip_prefix("weekday ") {
            return match number(day) {
                Some(found) if (-6.0..=6.0).contains(&found) && found.fract() == 0.0 => {
                    Ok(Modifier::Weekday((found as i64).abs(), day.contains('-')))
                }
                _ => Err(format!(
                    "'{text}' needs a day of the week, from 0 for Sunday to 6"
                )),
            };
        }
        if !text.starts_with(|c: char| c == '+' || c == '-' || c.is_ascii_digit()) {
            return Err(unknown());
        }
        if let Some(calendar) = calendar(text) {
            return calendar.ok_or_else(unknown);
        }
        // As SQLite reads it: a number, then a time or spaces and a unit.
        let end = text
            .find(|c: char| c == ':' || is_space(c))
            .unwrap_or(text.len());
        let (written, rest) = text.split_at(end);
        let value = number(written).ok_or_else(unknown)?;
        if rest.starts_with(':') {
            let clock = text.trim_start_matches(['+', '-']);
            let (millis, after) = time_of_day(clock).ok_or_else(unknown)?;
            if !after.trim_matches(is_space).is_empty() {
                return Err(unknown());
            }
            return Ok(Modifier::Clock(match text.starts_with('-') {
                true => -millis,
                false => millis,
            }));
        }
        let mut unit = rest.trim_start_matches(is_space);
        if !(3..=10).contains(&unit.len()) {
            return Err(unknown());
        }
        if unit.ends_with(['s', 'S']) {
            unit = &unit[..unit.len() - 1];
        }
        let unit = [
            Unit::Second,
            Unit::Minute,
            Unit::Hour,
            Unit::Day,
            Unit::Month,
            Unit::Year,
        ]
        .into_iter()
        .find(|known| known.of().0.eq_ignore_ascii_case(unit))
        .ok_or_else(unknown)?;
        let (_, _, limit) = unit.of();
        if value.abs() >= limit {
            return Err(format!("'{text}' moves a time too far"));
        }
        Ok(Modifier::Add(value, unit))
    }
}

/// `±YYYY-MM-DD[ HH:MM[:SS]]`, if `text` is written so: `None` if it is not,
/// and `Some(None)` if it is but is not one.
fn calendar(text: &str) -> Option<Option<Modifier>> {
    let negative = text.starts_with('-');
    let digits = text.strip_prefix(['+', '-'])?;
    let bytes = digits.as_bytes();
    let year_digits = bytes.iter().take_while(|c| c.is_ascii_digit()).count();
    if !matches!(year_digits, 4 | 5) || bytes.get(year_digits) != Some(&b'-') {
        return None;
    }
    let years = parse_digits(bytes, 0, year_digits);
    let months = parse_digits(bytes, year_digits + 1, 2);
    let days = parse_digits(bytes, year_digits + 4, 2);
    let (Some(years), Some(months), Some(days)) = (years, months, days) else {
        return Some(None);
    };
    if bytes.get(year_digits + 3) != Some(&b'-') || years > 14712 || months >= 12 || days >= 31 {
        return Some(None);
    }
    let rest = &digits[year_digits + 6..];
    let millis = match rest.chars().next() {
        None => 0,
        Some(c) if is_space(c) => match time_of_day(&rest[c.len_utf8()..]) {
            Some((millis, after)) if after.trim_matches(is_space).is_empty() => millis,
            _ => return Some(None),
        },
        Some(_) => return Some(None),
    };
    Some(Some(Modifier::Calendar {
        negative,
        years,
        months,
        days,
        millis,
    }))
}

/// Fails if `text` is not a modifier, as a check of what is written.
pub(crate) fn check_modifier(text: &str) -> Result<(), String> {
    Modifier::read(text).map(|_| ())
}

/// Whether a modifier is `subsec`, which makes `UNIXEPOCH` a `REAL`.
pub(crate) fn is_subsec(text: &str) -> bool {
    matches!(Modifier::read(text), Ok(Modifier::Subsec))
}

/// The moment that `time` is, changed by `modifiers` in order.
pub(crate) fn moment(time: Time, modifiers: &[&str]) -> Result<Moment, String> {
    let mut state = start(time)?;
    for (at, text) in modifiers.iter().enumerate() {
        let modifier = Modifier::read(text)?;
        apply(&mut state, text, modifier, at == 0)?;
        if let Some(at) = state.at {
            in_range(at)?;
        }
    }
    let at = match (state.at, state.raw) {
        (Some(at), None) => at,
        (_, Some(raw)) => match julian_day(raw) {
            Some(at) => at,
            None => return Err(format!("{raw} is not a julian day of a time")),
        },
        (None, None) => return Err("The time is not one".to_string()),
    };
    in_range(at)?;
    Ok(Moment {
        at,
        seconds: state.seconds,
        subsec: state.subsec,
    })
}

fn in_range(at: i64) -> Result<(), String> {
    match (0..END).contains(&at) {
        true => Ok(()),
        false => Err(
            "The time is before julian day 0, -4713-11-24 12:00:00, or after 9999-12-31"
                .to_string(),
        ),
    }
}

fn julian_day(days: f64) -> Option<i64> {
    (0.0..MOST_DAYS)
        .contains(&days)
        .then_some((days * DAY as f64 + 0.5) as i64)
}

/// What a time is, before any modifier.
fn start(time: Time) -> Result<State, String> {
    let mut state = State {
        at: None,
        raw: None,
        seconds: None,
        overflow: 0,
        subsec: false,
    };
    match time {
        Time::Now => state.at = Some(clock::now_millis() + UNIX_START),
        Time::Number(number) => state.raw = Some(number),
        Time::Text(text) => match read(text) {
            Some((at, seconds)) => {
                state.at = Some(at);
                state.seconds = seconds;
            }
            None => match number(text) {
                Some(number) => state.raw = Some(number),
                None => return Err(not_a_time(text)),
            },
        },
    }
    if let Some(raw) = state.raw {
        state.at = julian_day(raw);
    }
    Ok(state)
}

fn not_a_time(text: &str) -> String {
    let text: String = text.chars().take(60).collect();
    format!(
        "'{text}' is not a time: write it as 2024-03-15, 2024-03-15 10:20:30, 10:20 or a number \
         of julian days"
    )
}

/// A time written as text, in UTC, and its seconds as they are written if
/// it is of UTC.
fn read(text: &str) -> Option<(i64, Option<f64>)> {
    let (negative, digits) = match text.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, text),
    };
    let bytes = digits.as_bytes();
    let (day, rest) = match bytes.get(4) {
        Some(b'-') => {
            let year = parse_digits(bytes, 0, 4)?;
            let (month, day) = (parse_digits(bytes, 5, 2)?, parse_digits(bytes, 8, 2)?);
            if bytes.get(7) != Some(&b'-') || !(1..=12).contains(&month) {
                return None;
            }
            let year = if negative { -year } else { year };
            // SQLite takes 2024-02-30 for 2024-03-01.
            if !(1..=days_in_month(year, month)).contains(&day) || !(-4713..=9999).contains(&year) {
                return None;
            }
            let rest = digits[10..].trim_start_matches(|c: char| is_space(c) || c == 'T');
            if rest.is_empty() {
                return Some((days_from_civil(year, month, day) * DAY + UNIX_START, None));
            }
            (days_from_civil(year, month, day), rest)
        }
        // A time without a date is of 2000-01-01.
        _ if !negative => (days_from_civil(2000, 1, 1), text),
        _ => return None,
    };
    let (millis, seconds, rest) = clock_time(rest)?;
    let offset = zone(rest)?;
    let at = (day * DAY + millis - offset * 60_000).checked_add(UNIX_START)?;
    Some((at, (offset == 0).then_some(seconds)))
}

/// The minutes that a time zone at the end of a time is ahead of UTC.
fn zone(rest: &str) -> Option<i64> {
    let rest = rest.trim_start_matches(is_space);
    let (minutes, after) = match rest.as_bytes().first() {
        None => return Some(0),
        Some(b'Z' | b'z') => (0, &rest[1..]),
        Some(sign @ (b'+' | b'-')) => {
            let bytes = rest.as_bytes();
            let (hours, minutes) = (parse_digits(bytes, 1, 2)?, parse_digits(bytes, 4, 2)?);
            if bytes.get(3) != Some(&b':') || hours > 14 || minutes > 59 {
                return None;
            }
            let minutes = hours * 60 + minutes;
            let minutes = if *sign == b'+' { minutes } else { -minutes };
            (minutes, &rest[6..])
        }
        Some(_) => return None,
    };
    after.trim_matches(is_space).is_empty().then_some(minutes)
}

/// `HH:MM`, `HH:MM:SS` or `HH:MM:SS.SSS` at the start of `text`, in
/// milliseconds and in seconds, and what is after it. `24:00` is the end of
/// the day.
fn clock_time(text: &str) -> Option<(i64, f64, &str)> {
    let bytes = text.as_bytes();
    let (hours, minutes) = (parse_digits(bytes, 0, 2)?, parse_digits(bytes, 3, 2)?);
    if bytes.get(2) != Some(&b':') || hours > 24 || minutes > 59 {
        return None;
    }
    let mut seconds = 0.0;
    let mut at = 5;
    if bytes.get(at) == Some(&b':') {
        let whole = parse_digits(bytes, 6, 2)?;
        if whole > 59 {
            return None;
        }
        seconds = whole as f64;
        at = 8;
        if bytes.get(at) == Some(&b'.') && bytes.get(at + 1).is_some_and(u8::is_ascii_digit) {
            let count = bytes[at + 1..]
                .iter()
                .take_while(|c| c.is_ascii_digit())
                .count();
            let fraction: f64 = format!("0.{}", &text[at + 1..at + 1 + count.min(18)])
                .parse()
                .unwrap_or(0.0);
            // As SQLite does, which leaves no room for a rounding up to the
            // next second.
            seconds += fraction.min(0.999);
            at += 1 + count;
        }
    }
    if hours == 24 && (minutes != 0 || seconds != 0.0) {
        return None;
    }
    let millis = (hours * 60 + minutes) * 60_000 + (seconds * 1000.0 + 0.5) as i64;
    Some((millis, seconds, &text[at..]))
}

/// A time of the day, in milliseconds, and what is after it.
fn time_of_day(text: &str) -> Option<(i64, &str)> {
    let (millis, _, rest) = clock_time(text)?;
    Some((millis, rest))
}

/// The number written with `count` digits at `at`.
fn parse_digits(bytes: &[u8], at: usize, count: usize) -> Option<i64> {
    let digits = bytes.get(at..at + count)?;
    let mut number = 0;
    for digit in digits {
        if !digit.is_ascii_digit() {
            return None;
        }
        number = number * 10 + i64::from(digit - b'0');
    }
    Some(number)
}

fn is_leap(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 => 28 + i64::from(is_leap(year)),
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// The days since 1970-01-01 of a day, which may be after the last of its
/// month: the 31st of April is the first of May.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_from_march = (month + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// A moment in parts.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Parts {
    year: i64,
    month: i64,
    day: i64,
    /// Since the start of the day.
    millis: i64,
    /// Since 1970-01-01.
    days: i64,
}

impl Parts {
    fn of(at: i64) -> Parts {
        let since = at - UNIX_START;
        let days = since.div_euclid(DAY);
        let (year, month, day) = clock::civil(days);
        Parts {
            year,
            month,
            day,
            millis: since.rem_euclid(DAY),
            days,
        }
    }

    /// The moment of a day and a time, where the day may be after the last of
    /// its month. Fails for a year that SQLite does not compute.
    fn at(year: i64, month: i64, day: i64, millis: i64) -> Result<i64, String> {
        if !(-4713..=9999).contains(&year) {
            return Err(format!("The year {year} is not one of a time"));
        }
        Ok(days_from_civil(year, month, day) * DAY + millis + UNIX_START)
    }

    fn hour(self) -> i64 {
        self.millis / 3_600_000
    }

    fn minute(self) -> i64 {
        self.millis / 60_000 % 60
    }

    /// Days since the first of its year.
    fn of_year(self) -> i64 {
        self.days - days_from_civil(self.year, 1, 1)
    }

    /// Days since the Sunday before.
    fn after_sunday(self) -> i64 {
        (self.days + 4).rem_euclid(7)
    }

    /// Days since the Monday before.
    fn after_monday(self) -> i64 {
        (self.days + 3).rem_euclid(7)
    }

    /// The Thursday of its week, whose year and week of the year are those of
    /// the week in ISO 8601.
    fn thursday(self, at: i64) -> Parts {
        Parts::of(at + (3 - self.after_monday()) * DAY)
    }
}

/// The year and the month of a number of months since the year 0.
fn year_and_month(total: i64) -> (i64, i64) {
    (total.div_euclid(12), total.rem_euclid(12) + 1)
}

fn apply(state: &mut State, text: &str, modifier: Modifier, first: bool) -> Result<(), String> {
    let only_first = || format!("'{text}' has to be the first modifier, after a number");
    let no_time = || format!("'{text}' is of a time, and there is none");
    let at = match modifier {
        Modifier::Subsec => {
            state.subsec = true;
            return Ok(());
        }
        Modifier::UnixEpoch | Modifier::JulianDay | Modifier::Auto if !first => {
            return Err(only_first())
        }
        Modifier::UnixEpoch => {
            let Some(raw) = state.raw else {
                return Err(only_first());
            };
            let at = raw * 1000.0 + UNIX_START as f64;
            if !(0.0..END as f64).contains(&at) {
                return Err(format!("{raw} seconds since 1970 is not a time"));
            }
            state.raw = None;
            state.at = Some((at + 0.5) as i64);
            return Ok(());
        }
        Modifier::JulianDay => {
            if state.raw.is_none() || state.at.is_none() {
                return Err(only_first());
            }
            state.raw = None;
            return Ok(());
        }
        Modifier::Auto => {
            if let (Some(raw), None) = (state.raw, state.at) {
                let seconds = -210_866_760_000.0..=253_402_300_799.0;
                if seconds.contains(&raw) {
                    state.at = Some((raw * 1000.0 + UNIX_START as f64 + 0.5) as i64);
                }
            }
            if state.at.is_some() {
                state.raw = None;
            }
            return Ok(());
        }
        _ => {
            if state.raw.is_some() && state.at.is_none() {
                return Err(no_time());
            }
            state.raw = None;
            state.at.ok_or_else(no_time)?
        }
    };
    let parts = Parts::of(at);
    state.seconds = None;
    let overflow = |year: i64, month: i64, day: i64| (day - days_in_month(year, month)).max(0);
    state.at = Some(match modifier {
        Modifier::Ceiling => {
            state.overflow = 0;
            at
        }
        Modifier::Floor => at - state.overflow * DAY,
        Modifier::StartOf(Unit::Day) => at - parts.millis,
        Modifier::StartOf(Unit::Month) => Parts::at(parts.year, parts.month, 1, 0)?,
        Modifier::StartOf(_) => Parts::at(parts.year, 1, 1, 0)?,
        Modifier::EndOf(Unit::Day) => at - parts.millis + DAY - 1,
        Modifier::EndOf(Unit::Month) => {
            let last_day = days_in_month(parts.year, parts.month);
            Parts::at(parts.year, parts.month, last_day, DAY - 1)?
        }
        Modifier::EndOf(_) => Parts::at(parts.year, 12, 31, DAY - 1)?,
        Modifier::Weekday(day, back) => {
            let today = parts.after_sunday();
            let mut at = at;
            if today != day {
                at += (day - today).rem_euclid(7) * DAY;
                if back {
                    at -= 7 * DAY;
                }
            }
            at
        }
        Modifier::Clock(millis) => at.checked_add(millis).ok_or_else(no_time)?,
        Modifier::Calendar {
            negative,
            years,
            months,
            days,
            millis,
        } => {
            let sign = if negative { -1 } else { 1 };
            let total = (parts.year + sign * years) * 12 + parts.month - 1 + sign * months;
            let (year, month) = year_and_month(total);
            state.overflow = overflow(year, month, parts.day);
            let at = Parts::at(year, month, parts.day, parts.millis)?;
            at + sign * (days * DAY + millis)
        }
        Modifier::Add(number, unit) => {
            state.overflow = 0;
            let whole = number.trunc();
            let (at, left) = match unit {
                // Whole months and years in the calendar, and what is left
                // of them as days.
                Unit::Month | Unit::Year => {
                    let months = whole as i64 * if unit == Unit::Year { 12 } else { 1 };
                    let total = parts.year * 12 + parts.month - 1 + months;
                    let (year, month) = year_and_month(total);
                    state.overflow = overflow(year, month, parts.day);
                    let at = Parts::at(year, month, parts.day, parts.millis)?;
                    (at, number - whole)
                }
                _ => (at, number),
            };
            let (_, seconds, _) = unit.of();
            let rounder = if left < 0.0 { -0.5 } else { 0.5 };
            at.checked_add((left * 1000.0 * seconds + rounder) as i64)
                .ok_or_else(no_time)?
        }
        Modifier::Subsec | Modifier::UnixEpoch | Modifier::JulianDay | Modifier::Auto => at,
    });
    Ok(())
}

impl Moment {
    fn parts(self) -> Parts {
        Parts::of(self.at)
    }

    /// The seconds of its minute.
    fn seconds(self) -> f64 {
        self.seconds
            .unwrap_or_else(|| (self.parts().millis % 60_000) as f64 / 1000.0)
    }

    /// The seconds as `TIME` writes them: whole, or with milliseconds after
    /// `subsec`.
    fn written_seconds(self) -> String {
        match self.subsec {
            true => {
                let millis = (1000.0 * self.seconds() + 0.5) as i64;
                format!("{:02}.{:03}", millis / 1000, millis % 1000)
            }
            false => format!("{:02}", self.seconds() as i64),
        }
    }
}

/// What `DATE` gives, with a sign before the four digits of a year before
/// the year 0.
pub(crate) fn date(moment: Moment) -> String {
    let parts = moment.parts();
    let year = match parts.year {
        ..0 => format!("-{:04}", -parts.year),
        year => format!("{year:04}"),
    };
    format!("{year}-{:02}-{:02}", parts.month, parts.day)
}

/// What `TIME` gives.
pub(crate) fn time(moment: Moment) -> String {
    let parts = moment.parts();
    let (hour, minute) = (parts.hour(), parts.minute());
    format!("{hour:02}:{minute:02}:{}", moment.written_seconds())
}

/// What `DATETIME` gives.
pub(crate) fn datetime(moment: Moment) -> String {
    format!("{} {}", date(moment), time(moment))
}

/// What `JULIANDAY` gives.
pub(crate) fn julian_days(moment: Moment) -> f64 {
    moment.at as f64 / DAY as f64
}

/// What `UNIXEPOCH` gives: whole seconds since 1970, rounded down, or with
/// their fraction after `subsec`.
pub(crate) fn unix_seconds(moment: Moment) -> Result<i64, f64> {
    match moment.subsec {
        true => Err((moment.at - UNIX_START) as f64 / 1000.0),
        false => Ok(moment.at.div_euclid(1000) - UNIX_START / 1000),
    }
}

/// A year as `STRFTIME` writes it, with four digits but for its sign.
fn year(year: i64) -> String {
    format!("{year:04}")
}

/// What `STRFTIME` knows.
const CONVERSIONS: &str = "%d %e %f %F %G %g %H %I %j %J %k %l %m %M %p %P %R %s %S %T %u %U %V \
                           %w %W %Y and %%";

/// Fails if `format` has a conversion that `STRFTIME` does not know.
pub(crate) fn check_format(format: &str) -> Result<(), String> {
    let moment = Moment {
        at: UNIX_START,
        seconds: None,
        subsec: false,
    };
    strftime(format, moment).map(|_| ())
}

/// What `STRFTIME` gives.
pub(crate) fn strftime(format: &str, moment: Moment) -> Result<String, String> {
    let at = moment.at;
    let parts = moment.parts();
    let twelve = match parts.hour() % 12 {
        0 => 12,
        hour => hour,
    };
    let noon = |upper: &'static str, lower: &'static str| match parts.hour() >= 12 {
        true => (upper, lower),
        false => ("AM", "am"),
    };
    let whole_seconds = moment.seconds() as i64;
    let mut text = String::with_capacity(format.len());
    let mut rest = format;
    while let Some(percent) = rest.find('%') {
        text.push_str(&rest[..percent]);
        let mut after = rest[percent + 1..].chars();
        let conversion = after.next();
        rest = after.as_str();
        let written = match conversion {
            Some('d') => format!("{:02}", parts.day),
            Some('e') => format!("{:2}", parts.day),
            // As SQLite's printf writes "%06.3f".
            Some('f') => {
                let seconds = format::fixed(moment.seconds().min(59.999), 3);
                format!("{seconds:0>6}")
            }
            Some('F') => format!("{}-{:02}-{:02}", year(parts.year), parts.month, parts.day),
            Some('G') => year(parts.thursday(at).year),
            Some('g') => format!("{:02}", parts.thursday(at).year % 100),
            Some('H') => format!("{:02}", parts.hour()),
            Some('k') => format!("{:2}", parts.hour()),
            Some('I') => format!("{twelve:02}"),
            Some('l') => format!("{twelve:2}"),
            Some('j') => format!("{:03}", parts.of_year() + 1),
            Some('J') => format::general(julian_days(moment), 16),
            Some('m') => format!("{:02}", parts.month),
            Some('M') => format!("{:02}", parts.minute()),
            Some('p') => noon("PM", "pm").0.to_string(),
            Some('P') => noon("PM", "pm").1.to_string(),
            Some('R') => format!("{:02}:{:02}", parts.hour(), parts.minute()),
            Some('s') => match unix_seconds(moment) {
                Ok(seconds) => seconds.to_string(),
                Err(seconds) => {
                    let sign = if seconds < 0.0 { "-" } else { "" };
                    format!("{sign}{}", format::fixed(seconds.abs(), 3))
                }
            },
            Some('S') => format!("{whole_seconds:02}"),
            Some('T') => format!(
                "{:02}:{:02}:{whole_seconds:02}",
                parts.hour(),
                parts.minute()
            ),
            Some('u') => match parts.after_sunday() {
                0 => "7".to_string(),
                day => day.to_string(),
            },
            Some('w') => parts.after_sunday().to_string(),
            Some('U') => format!("{:02}", (parts.of_year() - parts.after_sunday() + 7) / 7),
            Some('W') => format!("{:02}", (parts.of_year() - parts.after_monday() + 7) / 7),
            Some('V') => format!("{:02}", parts.thursday(at).of_year() / 7 + 1),
            Some('Y') => year(parts.year),
            Some('%') => "%".to_string(),
            Some(other) => {
                return Err(format!(
                    "STRFTIME does not know %{other}: use {CONVERSIONS}"
                ))
            }
            None => {
                return Err(format!(
                    "A format of STRFTIME cannot end with %: use {CONVERSIONS}"
                ))
            }
        };
        text.push_str(&written);
    }
    text.push_str(rest);
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str, modifiers: &[&str]) -> Result<String, String> {
        moment(Time::Text(text), modifiers).map(datetime)
    }

    #[test]
    fn times_are_read_as_sqlite_reads_them() {
        for (text, expected) in [
            ("2024-03-15", "2024-03-15 00:00:00"),
            ("2024-03-15 10:20", "2024-03-15 10:20:00"),
            ("2024-03-15T10:20:30.999", "2024-03-15 10:20:30"),
            ("2024-03-15 10:20:30.123456", "2024-03-15 10:20:30"),
            ("2024-03-15 23:59:59.9999", "2024-03-15 23:59:59"),
            ("2024-03-15 10:20:30Z", "2024-03-15 10:20:30"),
            ("2024-03-15 10:20:30 Z ", "2024-03-15 10:20:30"),
            ("2024-03-15 10:20:30+02:00", "2024-03-15 08:20:30"),
            ("2024-03-15 23:30-01:00", "2024-03-16 00:30:00"),
            ("2024-03-15  T 10:20", "2024-03-15 10:20:00"),
            ("2024-03-05 ", "2024-03-05 00:00:00"),
            ("2024-03-15 24:00", "2024-03-16 00:00:00"),
            ("24:00", "2000-01-02 00:00:00"),
            ("10:20", "2000-01-01 10:20:00"),
            ("2460384.5", "2024-03-15 00:00:00"),
            (" 2460384.5 ", "2024-03-15 00:00:00"),
            ("1e3", "-4710-08-20 12:00:00"),
            ("0000-01-01", "0000-01-01 00:00:00"),
            ("-0001-12-31", "-0001-12-31 00:00:00"),
            ("-4713-11-24 12:00", "-4713-11-24 12:00:00"),
            ("9999-12-31 23:59:59.999", "9999-12-31 23:59:59"),
        ] {
            assert_eq!(at(text, &[]).as_deref(), Ok(expected), "{text}");
        }
        for text in [
            "",
            "now",
            "2024-3-5",
            " 2024-03-05",
            "2024-13-01",
            "2024-02-30",
            "2023-02-29",
            "2024-00-10",
            "24:01",
            "10:60",
            "10:20:61",
            "10:20:30.",
            "2024-03-15 10:20:30+2:00",
            "2024-03-15 10:20:30+15:00",
            "2024/03/15",
            "-1",
            "-4713-11-24 11:59",
            "-4714-01-01",
            ".",
            "+",
            "1e",
        ] {
            assert!(at(text, &[]).is_err(), "{text}");
        }
    }

    #[test]
    fn modifiers_change_a_time_as_in_sqlite() {
        for (text, modifiers, expected) in [
            ("2024-03-15", &["+1 month"][..], "2024-04-15 00:00:00"),
            ("2024-01-31", &["+1 month"], "2024-03-02 00:00:00"),
            ("2024-01-31", &["+1 month", "floor"], "2024-02-29 00:00:00"),
            (
                "2024-01-31",
                &["+1 month", "ceiling"],
                "2024-03-02 00:00:00",
            ),
            ("2024-03-31", &["-1 month"], "2024-03-02 00:00:00"),
            ("2024-02-29", &["+1 year"], "2025-03-01 00:00:00"),
            ("2024-03-15", &["+1.5 months"], "2024-04-30 00:00:00"),
            (
                "2024-03-15",
                &["+90 minutes", "-30 seconds"],
                "2024-03-15 01:29:30",
            ),
            ("2024-03-15", &["-1.25 days"], "2024-03-13 18:00:00"),
            ("2024-03-15", &["1 DAY"], "2024-03-16 00:00:00"),
            ("2024-03-15", &["+1\tday"], "2024-03-16 00:00:00"),
            ("2024-03-15", &["+1e2 days"], "2024-06-23 00:00:00"),
            ("2024-03-15 10:20:30", &["+02:00"], "2024-03-15 12:20:30"),
            ("2024-03-15 10:20:30", &["-01:30:15"], "2024-03-15 08:50:15"),
            ("2024-03-15", &["+0001-02-03"], "2025-05-18 00:00:00"),
            ("2024-03-15", &["-0000-00-01 12:00"], "2024-03-13 12:00:00"),
            ("2024-03-15", &["START OF YEAR"], "2024-01-01 00:00:00"),
            ("2024-02-15", &["end of month"], "2024-02-29 23:59:59"),
            ("2024-03-15", &["end of year"], "2024-12-31 23:59:59"),
            ("2024-03-15 10:00", &["end of day"], "2024-03-15 23:59:59"),
            ("2024-03-15", &["weekday 0 "], "2024-03-17 00:00:00"),
            ("2024-03-15", &["weekday +1"], "2024-03-18 00:00:00"),
            ("2024-03-15", &["weekday -0"], "2024-03-10 00:00:00"),
            ("2024-03-17 10:00", &["weekday 0"], "2024-03-17 10:00:00"),
            ("0000-01-01", &["-1 day"], "-0001-12-31 00:00:00"),
            ("2024-03-15", &["subsec"], "2024-03-15 00:00:00.000"),
            (
                "2024-03-15 10:20:30.123456",
                &["subsec"],
                "2024-03-15 10:20:30.123",
            ),
        ] {
            assert_eq!(
                at(text, modifiers).as_deref(),
                Ok(expected),
                "{text} {modifiers:?}"
            );
        }
        for (text, modifiers) in [
            ("2024-03-15", &["+1"][..]),
            ("2024-03-15", &["+1day"]),
            ("2024-03-15", &[" +1 days"]),
            ("2024-03-15", &["+1 days "]),
            ("2024-03-15", &["+1 fortnight"]),
            ("2024-03-15", &["weekday 7"]),
            ("2024-03-15", &["weekday 1.5"]),
            ("2024-03-15", &["start of days"]),
            ("2024-03-15", &["localtime"]),
            ("2024-03-15", &["utc"]),
            ("2024-03-15", &["unixepoch"]),
            ("2024-03-15", &["auto", "auto"]),
            ("2024-03-15", &["+25:00"]),
            ("2024-03-15", &["+0001-12-00"]),
            ("9999-12-31", &["+1 day"]),
            ("0000-01-01", &["-4713 years"]),
            ("2024-03-15", &["+5373485 days"]),
            ("2000-01-01", &["+14712 years", "+14712 years"]),
        ] {
            assert!(at(text, modifiers).is_err(), "{text} {modifiers:?}");
        }
    }

    #[test]
    fn a_long_list_of_modifiers_fails_without_overflowing() {
        assert!(at("2000-01-01", &["+14712 years"; 20_000]).is_err());
        assert!(at("2000-01-01", &["-5373484 days"; 20_000]).is_err());
        let back_and_forth: Vec<&str> = ["+1 day", "-1 day"].repeat(10_000);
        assert_eq!(
            at("2000-01-01", &back_and_forth).as_deref(),
            Ok("2000-01-01 00:00:00")
        );
    }

    #[test]
    fn numbers_are_julian_days_or_seconds() {
        let at = |number: f64, modifiers: &[&str]| moment(Time::Number(number), modifiers);
        assert_eq!(at(0.0, &[]).map(date).as_deref(), Ok("-4713-11-24"));
        let first = at(0.0, &[]).unwrap();
        assert_eq!(strftime("%Y-%m-%d", first).as_deref(), Ok("-4713-11-24"));
        let before = moment(Time::Text("0000-01-01"), &["-1 day"]).unwrap();
        assert_eq!(strftime("%Y-%m-%d", before).as_deref(), Ok("-001-12-31"));
        for (number, modifier, expected) in [
            (1710460800.5, "unixepoch", "2024-03-15 00:00:00"),
            (-1.0, "unixepoch", "1969-12-31 23:59:59"),
            (1710460800.0, "auto", "2024-03-15 00:00:00"),
            (2460384.5, "auto", "2024-03-15 00:00:00"),
            (2460384.5, "julianday", "2024-03-15 00:00:00"),
        ] {
            let found = at(number, &[modifier]).map(datetime);
            assert_eq!(found.as_deref(), Ok(expected), "{number} {modifier}");
        }
        let text = moment(Time::Text("1710460800"), &["unixepoch"]).map(datetime);
        assert_eq!(text.as_deref(), Ok("2024-03-15 00:00:00"));
        for (number, modifiers) in [
            (-1.0, &[][..]),
            (5_373_484.5, &[]),
            (1e12, &["unixepoch"]),
            (1e15, &["auto"]),
            (1710460800.0, &["julianday"]),
            (1.0, &["unixepoch", "unixepoch"]),
            (1.0, &["+1 day", "unixepoch"]),
            (1e12, &["start of day"]),
        ] {
            assert!(at(number, modifiers).is_err(), "{number} {modifiers:?}");
        }
    }

    #[test]
    fn strftime_writes_what_sqlite_writes() {
        let at = moment(Time::Text("2024-03-05 07:08:09.250"), &[]).unwrap();
        for (format, expected) in [
            ("%d|%e|%f|%H|%j", "05| 5|09.250|07|065"),
            ("%J", "2460374.797329282"),
            ("%m|%M|%s|%S|%w|%W|%Y|%%", "03|08|1709622489|09|2|10|2024|%"),
            ("%Y-%m-%d %T %R", "2024-03-05 07:08:09 07:08"),
        ] {
            assert_eq!(strftime(format, at).as_deref(), Ok(expected), "{format}");
        }
        for (text, format, expected) in [
            (
                "2024-03-05 17:08:09",
                "%u|%U|%k|%l|%I|%p|%P",
                "2|09|17| 5|05|PM|pm",
            ),
            ("2023-01-01", "%W|%U|%V|%G|%g|%j", "00|01|52|2022|22|001"),
            ("2024-12-30", "%W|%U|%V|%G", "53|52|01|2025"),
            ("2024-03-05 00:30", "%l|%I|%p", "12|12|AM"),
            ("2024-03-15 10:20:30.123756", "%f", "30.124"),
            ("2024-03-15 10:20:59.9999", "%f %S", "59.999 59"),
        ] {
            let at = moment(Time::Text(text), &[]).unwrap();
            assert_eq!(strftime(format, at).as_deref(), Ok(expected), "{text}");
        }
        let subsec = moment(Time::Text("2024-03-15 10:20:30.5"), &["subsec"]).unwrap();
        assert_eq!(strftime("%s", subsec).as_deref(), Ok("1710498030.500"));
        assert_eq!(unix_seconds(subsec), Err(1710498030.5));
        for format in ["%q", "%", "a %"] {
            assert!(strftime(format, at).is_err(), "{format}");
            assert!(check_format(format).is_err(), "{format}");
        }
    }

    #[test]
    fn a_moment_is_written_in_each_form() {
        let at = moment(Time::Text("2024-03-15 12:00:00"), &[]).unwrap();
        assert_eq!(julian_days(at), 2460385.0);
        let at = moment(Time::Text("2024-03-15 10:20:30.1236"), &[]).unwrap();
        assert_eq!(at.at % 1000, 124);
        let at = moment(Time::Text("1969-12-31 23:59:59.5"), &[]).unwrap();
        assert_eq!(unix_seconds(at), Ok(-1));
        assert_eq!(
            (date(at).as_str(), time(at).as_str()),
            ("1969-12-31", "23:59:59")
        );
    }

    #[test]
    fn every_day_is_the_one_after_the_day_before() {
        let mut before = days_from_civil(-10, 1, 1) - 1;
        for year in -10..2500 {
            for month in 1..=12 {
                for day in 1..=days_in_month(year, month) {
                    let days = days_from_civil(year, month, day);
                    assert_eq!(days, before + 1, "{year}-{month}-{day}");
                    assert_eq!(clock::civil(days), (year, month, day));
                    before = days;
                }
            }
        }
    }
}
