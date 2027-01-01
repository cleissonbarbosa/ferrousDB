//! What time it is for a statement.
//!
//! All that a statement computes is of one moment, however long it takes: a
//! row that is inserted with two columns of `CURRENT_TIMESTAMP` has the same
//! in both, and so have the rows its triggers write.

use std::{
    cell::Cell,
    time::{SystemTime, UNIX_EPOCH},
};

thread_local! {
    static MOMENT: Cell<Moment> = const { Cell::new(Moment::None) };
}

/// The moment of the statement this thread is running.
#[derive(Clone, Copy)]
enum Moment {
    /// It is running none.
    None,
    /// It was not asked for yet: most statements never do, and asking the
    /// system takes as long as finding a row.
    Unasked,
    At(SystemTime),
}

impl Moment {
    /// The one of the statement, which stays the same once it is known.
    fn known() -> Option<SystemTime> {
        match MOMENT.get() {
            Moment::None => None,
            Moment::Unasked => {
                let now = system_now();
                MOMENT.set(Moment::At(now));
                Some(now)
            }
            Moment::At(moment) => Some(moment),
        }
    }
}

/// A statement being run. Until it is dropped, the time is that of when it was
/// first asked for.
#[must_use]
pub(crate) struct Running {
    /// Whether it is not part of another one.
    outermost: bool,
}

fn system_now() -> SystemTime {
    #[cfg(not(target_arch = "wasm32"))]
    {
        SystemTime::now()
    }
    #[cfg(target_arch = "wasm32")]
    {
        UNIX_EPOCH + std::time::Duration::from_millis(host::now_ms().unwrap_or(0))
    }
}

/// What time it is, for what runs WebAssembly to say: there is no clock in it.
#[cfg(target_arch = "wasm32")]
mod host {
    use std::sync::OnceLock;

    static CLOCK: OnceLock<fn() -> f64> = OnceLock::new();

    /// Gives the engine a clock, which says how many milliseconds went by since
    /// the start of 1970. Without one it is always that moment, and a statement
    /// with a limit of time is refused. The first one given stays.
    pub fn set_host_clock(now_ms: fn() -> f64) {
        let _ = CLOCK.set(now_ms);
    }

    pub(super) fn now_ms() -> Option<u64> {
        CLOCK.get().map(|now_ms| now_ms() as u64)
    }
}

#[cfg(target_arch = "wasm32")]
pub use host::set_host_clock;

/// A moment to count time from.
#[derive(Clone, Copy)]
pub(crate) struct Steady {
    #[cfg(not(target_arch = "wasm32"))]
    at: std::time::Instant,
    #[cfg(target_arch = "wasm32")]
    at: u64,
}

impl Steady {
    /// Now, if there is a clock.
    pub(crate) fn now() -> Option<Self> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let at = std::time::Instant::now();
            Some(Self { at })
        }
        #[cfg(target_arch = "wasm32")]
        {
            host::now_ms().map(|at| Self { at })
        }
    }

    pub(crate) fn elapsed_ms(self) -> u64 {
        #[cfg(not(target_arch = "wasm32"))]
        {
            u64::try_from(self.at.elapsed().as_millis()).unwrap_or(u64::MAX)
        }
        #[cfg(target_arch = "wasm32")]
        {
            host::now_ms().map_or(u64::MAX, |now| now.saturating_sub(self.at))
        }
    }
}

/// Starts a statement, or a part of the one that is being run.
pub(crate) fn start() -> Running {
    start_at(None)
}

/// As [`start`], for a part that runs in a thread of its own: at the `moment`
/// of the statement, if one is being run.
pub(crate) fn start_at(moment: Option<SystemTime>) -> Running {
    let outermost = matches!(MOMENT.get(), Moment::None);
    if outermost {
        MOMENT.set(moment.map_or(Moment::Unasked, Moment::At));
    }
    Running { outermost }
}

/// The moment of the statement that this thread is running, if it is running
/// one, for a part of it that runs in another.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn moment() -> Option<SystemTime> {
    Moment::known()
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.outermost {
            MOMENT.set(Moment::None);
        }
    }
}

/// The time of the statement, in UTC, as `2026-11-29 18:05:00`.
pub(crate) fn now() -> String {
    written(now_millis().div_euclid(1000))
}

/// The time of the statement, in milliseconds since the start of 1970.
pub(crate) fn now_millis() -> i64 {
    let moment = Moment::known().unwrap_or_else(system_now);
    match moment.duration_since(UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_millis()).unwrap_or(i64::MAX),
        // A part of a millisecond before it is in the millisecond before.
        Err(before) => {
            let before = before.duration();
            let whole = i64::try_from(before.as_millis()).unwrap_or(i64::MAX);
            -whole - i64::from(before.subsec_nanos() % 1_000_000 > 0)
        }
    }
}

/// A number of seconds since the start of 1970 as a date and a time.
fn written(seconds: i64) -> String {
    const DAY: i64 = 24 * 60 * 60;
    let (year, month, day) = civil(seconds.div_euclid(DAY));
    let second = seconds.rem_euclid(DAY);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        second / 3600,
        second / 60 % 60,
        second % 60
    )
}

/// The year, the month and the day that comes a number of days after the first
/// of 1970, in the calendar of today.
///
/// Years are counted from March, so that the day a leap year adds is the last
/// one. The calendar repeats itself every 400 of them.
pub(crate) fn civil(days: i64) -> (i64, i64, i64) {
    const CYCLE: i64 = 146_097;
    let days = days + 719_468;
    let day_of_cycle = days.rem_euclid(CYCLE);
    let year_of_cycle = (day_of_cycle - day_of_cycle / 1_460 + day_of_cycle / 36_524
        - day_of_cycle / (CYCLE - 1))
        / 365;
    let day_of_year =
        day_of_cycle - (365 * year_of_cycle + year_of_cycle / 4 - year_of_cycle / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = match month_from_march {
        0..=9 => month_from_march + 3,
        _ => month_from_march - 9,
    };
    let year = days.div_euclid(CYCLE) * 400 + year_of_cycle + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seconds_are_dates_in_the_calendar() {
        for (seconds, expected) in [
            (0, "1970-01-01 00:00:00"),
            (-1, "1969-12-31 23:59:59"),
            (86_399, "1970-01-01 23:59:59"),
            (951_782_400, "2000-02-29 00:00:00"),
            (951_868_800, "2000-03-01 00:00:00"),
            (1_709_210_096, "2024-02-29 12:34:56"),
            (1_735_689_599, "2024-12-31 23:59:59"),
            (4_107_542_399, "2100-02-28 23:59:59"),
            (4_107_542_400, "2100-03-01 00:00:00"),
            (-2_203_891_200, "1900-03-01 00:00:00"),
            (253_402_300_799, "9999-12-31 23:59:59"),
        ] {
            assert_eq!(written(seconds), expected, "{seconds}");
        }
    }

    /// Every day follows the one before it.
    #[test]
    fn no_day_is_left_out() {
        let mut before = civil(-1_000_000);
        for days in -999_999..1_000_000 {
            let (year, month, day) = civil(days);
            let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            let length = |month| match month {
                2 => 28 + i64::from(leap),
                4 | 6 | 9 | 11 => 30,
                _ => 31,
            };
            let follows = match before {
                _ if day > 1 => (year, month, day - 1),
                _ if month > 1 => (year, month - 1, length(month - 1)),
                _ => (year - 1, 12, 31),
            };
            assert_eq!(before, follows, "{days}");
            before = (year, month, day);
        }
    }

    #[test]
    fn a_statement_has_one_time() {
        MOMENT.set(Moment::At(UNIX_EPOCH));
        {
            let _part = start();
            assert_eq!(now(), "1970-01-01 00:00:00");
        }
        // What is inside another statement does not end it.
        assert_eq!(now(), "1970-01-01 00:00:00");
        MOMENT.set(Moment::None);
        {
            let _statement = start();
            assert!(now().as_str() > "2024");
            let first = moment();
            std::thread::sleep(std::time::Duration::from_millis(2));
            assert!(first.is_some());
            assert_eq!(moment(), first);
        }
        assert_eq!(moment(), None);
    }
}
