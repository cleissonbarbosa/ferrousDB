//! Text shown to the person.

/// `n` with the thousands separated the Brazilian way, as in `100.000`.
pub fn thousands(n: usize) -> String {
    signed(n as i128)
}

/// A number that may be negative, with the thousands separated.
pub fn signed(n: i128) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut out = String::new();
    if n < 0 {
        out.push('-');
    }
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push('.');
        }
        out.push(digit);
    }
    out
}

/// A number with a fraction, with the thousands separated and a comma, as in
/// `1.012,75`. The last digits of a sum are noise, so they are not shown.
pub fn fraction(n: f64) -> String {
    const DIGITS: usize = 12;
    if n != 0.0 && !(1e-4..1e15).contains(&n.abs()) {
        return format!("{n:.3e}").replace('.', ",");
    }
    let whole = format!("{:.0}", n.abs().trunc()).len();
    let text = format!("{:.*}", DIGITS.saturating_sub(whole), n.abs());
    let (whole, rest) = text.split_once('.').unwrap_or((&text, ""));
    let whole = signed(whole.parse().unwrap_or(0));
    let rest = rest.trim_end_matches('0');
    let sign = if n < 0.0 && (whole != "0" || !rest.is_empty()) {
        "-"
    } else {
        ""
    };
    match rest {
        "" => format!("{sign}{whole}"),
        rest => format!("{sign}{whole},{rest}"),
    }
}

/// `n` followed by the noun in the right number, as in `1 linha`.
pub fn count(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", thousands(n), if n == 1 { one } else { many })
}

/// How long something took, as in `3 ms` or `1,2 s`.
pub fn duration(time: std::time::Duration) -> String {
    let milliseconds = time.as_secs_f64() * 1e3;
    if milliseconds < 1.0 {
        "menos de 1 ms".to_string()
    } else if milliseconds < 1e3 {
        format!("{milliseconds:.0} ms")
    } else {
        format!("{:.1} s", milliseconds / 1e3).replace('.', ",")
    }
}

/// How long ago something was, from its age in seconds.
pub fn ago(seconds: u64) -> String {
    match seconds {
        0..60 => "agora há pouco".to_string(),
        60..3_600 => format!("há {} min", seconds / 60),
        3_600..86_400 => format!("há {} h", seconds / 3_600),
        _ => format!("há {}", count((seconds / 86_400) as usize, "dia", "dias")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thousands_are_separated_by_dots() {
        for (n, text) in [
            (0, "0"),
            (999, "999"),
            (1_000, "1.000"),
            (100_000, "100.000"),
            (1_000_000, "1.000.000"),
        ] {
            assert_eq!(thousands(n), text);
        }
    }

    #[test]
    fn durations_are_short() {
        use std::time::Duration;
        assert_eq!(duration(Duration::from_micros(300)), "menos de 1 ms");
        assert_eq!(duration(Duration::from_micros(3_400)), "3 ms");
        assert_eq!(duration(Duration::from_millis(1_240)), "1,2 s");
    }

    #[test]
    fn negative_numbers_keep_their_sign() {
        assert_eq!(signed(-1_234_567), "-1.234.567");
        assert_eq!(signed(-12), "-12");
        assert_eq!(signed(0), "0");
    }

    #[test]
    fn fractions_are_written_as_in_portuguese_and_without_noise() {
        for (n, text) in [
            (0.0, "0"),
            (-0.0, "0"),
            (2.5, "2,5"),
            (-1012.75, "-1.012,75"),
            (0.1 + 0.2, "0,3"),
            (1.0 / 3.0, "0,33333333333"),
            (1_000_000.0, "1.000.000"),
            (123_456_789_012_345.6, "123.456.789.012.346"),
            (-0.5, "-0,5"),
            (1e300, "1,000e300"),
            (-2.5e-9, "-2,500e-9"),
        ] {
            assert_eq!(fraction(n), text, "{n}");
        }
    }

    #[test]
    fn ages_are_in_the_largest_unit() {
        assert_eq!(ago(5), "agora há pouco");
        assert_eq!(ago(60), "há 1 min");
        assert_eq!(ago(7_300), "há 2 h");
        assert_eq!(ago(86_400), "há 1 dia");
        assert_eq!(ago(864_000), "há 10 dias");
    }

    #[test]
    fn nouns_agree_with_the_count() {
        assert_eq!(count(1, "linha", "linhas"), "1 linha");
        assert_eq!(count(1_200, "linha", "linhas"), "1.200 linhas");
    }
}
