//! Text shown to the person.

/// `n` with the thousands separated the Brazilian way, as in `100.000`.
pub fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push('.');
        }
        out.push(digit);
    }
    out
}

/// `n` followed by the noun in the right number, as in `1 linha`.
pub fn count(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", thousands(n), if n == 1 { one } else { many })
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
    fn nouns_agree_with_the_count() {
        assert_eq!(count(1, "linha", "linhas"), "1 linha");
        assert_eq!(count(1_200, "linha", "linhas"), "1.200 linhas");
    }
}
