//! Matching of `LIKE`, where `%` stands for any text and `_` for any character.

use std::str::Chars;

/// A piece of a pattern.
enum Piece {
    AnyText,
    AnyChar,
    Char(char),
}

/// The next piece of a pattern that has no `escape` in its end.
fn next_piece(pattern: &mut Chars, escape: Option<char>) -> Option<Piece> {
    let first = pattern.next()?;
    Some(match first {
        _ if escape == Some(first) => Piece::Char(pattern.next()?),
        '%' => Piece::AnyText,
        '_' => Piece::AnyChar,
        _ => Piece::Char(first),
    })
}

/// Whether `text` is like `pattern`, in which what follows `escape` stands for
/// itself. `None` if nothing follows it.
///
/// Without `case`, letters are the same in upper and lower case.
pub(crate) fn is_like(text: &str, pattern: &str, escape: Option<char>, case: bool) -> Option<bool> {
    if let Some(escape) = escape {
        let mut rest = pattern.chars();
        while let Some(first) = rest.next() {
            if first == escape {
                rest.next()?;
            }
        }
    }
    let same = |left: char, right: char| left == right || !case && same_letter(left, right);

    let mut text = text.chars();
    let mut pattern = pattern.chars();
    // What is left of both after the last `%`, which is first taken for as
    // little text as possible. The ones before it never need to take more.
    let mut again: Option<(Chars, Chars)> = None;
    loop {
        let mut after = pattern.clone();
        let matched = match next_piece(&mut after, escape) {
            Some(Piece::AnyText) => {
                again = Some((text.clone(), after.clone()));
                true
            }
            Some(Piece::AnyChar) => text.next().is_some(),
            Some(Piece::Char(wanted)) => text.next().is_some_and(|found| same(found, wanted)),
            None => match text.as_str().is_empty() {
                true => return Some(true),
                false => false,
            },
        };
        if matched {
            pattern = after;
            continue;
        }
        let Some((text_left, pattern_left)) = &mut again else {
            return Some(false);
        };
        if text_left.next().is_none() {
            return Some(false);
        }
        text = text_left.clone();
        pattern = pattern_left.clone();
    }
}

fn same_letter(left: char, right: char) -> bool {
    if left.is_ascii() && right.is_ascii() {
        return left.eq_ignore_ascii_case(&right);
    }
    // Some letters have two of one case, such as the two small sigmas.
    left.to_lowercase().eq(right.to_lowercase()) || left.to_uppercase().eq(right.to_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_stands_for_the_whole_text() {
        for (text, pattern, is_one) in [
            ("", "", true),
            ("", "%", true),
            ("", "_", false),
            ("a", "", false),
            ("a", "_", true),
            ("ab", "_", false),
            ("ab", "a", false),
            ("ab", "b", false),
            ("ab", "a%", true),
            ("ab", "%b", true),
            ("ab", "%a", false),
            ("ab", "%%", true),
            ("ab", "%_%_%", true),
            ("ab", "%_%_%_%", false),
            ("abcabc", "%abc", true),
            ("abcabd", "%abc%d", true),
            ("ababab", "a%ab", true),
            ("aXbXc", "a%b%c", true),
            ("aXbXc", "a%c%b", false),
            ("A", "a", false),
            ("ação", "a__o", true),
            ("😀", "_", true),
            ("e\u{301}", "_", false),
            ("a%b", "a%b", true),
            ("a\nb", "a_b", true),
            ("100%", "100\\%", false),
        ] {
            assert_eq!(
                is_like(text, pattern, None, true),
                Some(is_one),
                "{text} {pattern}"
            );
        }
    }

    #[test]
    fn what_is_escaped_stands_for_itself() {
        for (text, pattern, escape, is_one) in [
            ("100%", "100!%", '!', Some(true)),
            ("1000", "100!%", '!', Some(false)),
            ("a_b", "a!_b", '!', Some(true)),
            ("axb", "a!_b", '!', Some(false)),
            ("a!b", "a!!b", '!', Some(true)),
            ("ab", "a!b", '!', Some(true)),
            ("a%", "a%%", '%', Some(true)),
            ("ab", "a%%", '%', Some(false)),
            ("é", "éé", 'é', Some(true)),
            ("a", "a!", '!', None),
            ("b", "a!", '!', None),
            ("a!", "a!!!", '!', None),
        ] {
            assert_eq!(
                is_like(text, pattern, Some(escape), true),
                is_one,
                "{text} {pattern}"
            );
        }
    }

    #[test]
    fn case_can_be_left_out() {
        for (text, pattern, is_one) in [
            ("ANA", "ana", true),
            ("ana", "A%", true),
            ("AÇÃO", "ação", true),
            ("ΣΟΦΟΣ", "σοφος", true),
            ("ΣΟΦΟΣ", "σοφοσ", true),
            ("ẞ", "ß", true),
            ("a", "á", false),
            ("k", "\u{212a}", true),
            ("SS", "ß", false),
        ] {
            assert_eq!(
                is_like(text, pattern, None, false),
                Some(is_one),
                "{text} {pattern}"
            );
        }
    }

    /// Compares with a slow one that follows the definition.
    #[test]
    fn every_short_pattern_is_matched_as_defined() {
        fn defined(text: &[char], pattern: &[char]) -> bool {
            match pattern.split_first() {
                None => text.is_empty(),
                Some(('%', rest)) => (0..=text.len()).any(|skip| defined(&text[skip..], rest)),
                Some((wanted, rest)) => text.split_first().is_some_and(|(found, text)| {
                    (*wanted == '_' || found == wanted) && defined(text, rest)
                }),
            }
        }
        let words = |letters: &[char], most: usize| {
            let mut words = vec![String::new()];
            let mut last = words.clone();
            for _ in 0..most {
                last = last
                    .iter()
                    .flat_map(|word| letters.iter().map(move |letter| format!("{word}{letter}")))
                    .collect();
                words.extend(last.iter().cloned());
            }
            words
        };
        let texts = words(&['a', 'b'], 6);
        for pattern in words(&['a', 'b', '%', '_'], 4) {
            let pieces: Vec<char> = pattern.chars().collect();
            for text in &texts {
                let chars: Vec<char> = text.chars().collect();
                assert_eq!(
                    is_like(text, &pattern, None, true),
                    Some(defined(&chars, &pieces)),
                    "{text} {pattern}"
                );
            }
        }
    }

    #[test]
    fn many_wildcards_do_not_take_forever() {
        let text = "a".repeat(20_000);
        let pattern = format!("{}b", "a%".repeat(100));
        assert_eq!(is_like(&text, &pattern, None, true), Some(false));
        let pattern = "%a".repeat(100);
        assert_eq!(is_like(&text, &pattern, None, true), Some(true));
    }
}
