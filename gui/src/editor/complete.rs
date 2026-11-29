//! Completions for the word being typed.

use super::highlight::{is_name, keywords};

/// A name that can be completed, and what it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    pub text: String,
    pub note: String,
}

/// The names in the open database.
#[derive(Debug, Default)]
pub struct Catalog {
    pub names: Vec<Suggestion>,
}

const LIMIT: usize = 8;
const MIN_PREFIX: usize = 2;

/// The word that ends at `cursor`, a position in characters. `None` when the
/// cursor is not at the end of a word, or is inside a text or a comment.
pub fn prefix(text: &str, cursor: usize) -> Option<&str> {
    let end = byte_at(text, cursor);
    if text[end..].chars().next().is_some_and(is_name) {
        return None;
    }
    let start = text[..end]
        .char_indices()
        .rev()
        .take_while(|&(_, c)| is_name(c))
        .last()
        .map_or(end, |(at, _)| at);
    let word = &text[start..end];
    if word.chars().count() < MIN_PREFIX || word.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let inside = super::highlight::pieces(text).into_iter().any(|piece| {
        use super::highlight::Kind::{Comment, Text};
        matches!(piece.kind, Comment | Text)
            && piece.range.start <= start
            && start < piece.range.end
    });
    (!inside).then_some(word)
}

/// What `prefix` can become: names first, then keywords. Nothing when it is
/// already the only word it could be.
pub fn suggestions(prefix: &str, catalog: &Catalog) -> Vec<Suggestion> {
    let wanted = prefix.to_lowercase();
    let matches = |text: &str| text.to_lowercase().starts_with(&wanted);
    let names = catalog
        .names
        .iter()
        .filter(|name| matches(&name.text))
        .cloned();
    let words = keywords()
        .filter(|word| matches(word))
        .map(|word| Suggestion {
            text: word.to_string(),
            note: String::new(),
        });
    let found: Vec<Suggestion> = names.chain(words).take(LIMIT).collect();
    if found.iter().all(|one| one.text.to_lowercase() == wanted) {
        return Vec::new();
    }
    found
}

/// Replaces the `prefix_chars` characters before `cursor` with `word` and
/// returns the new cursor.
pub fn accept(text: &mut String, cursor: usize, prefix_chars: usize, word: &str) -> usize {
    let start = cursor.saturating_sub(prefix_chars);
    let range = byte_at(text, start)..byte_at(text, cursor);
    text.replace_range(range, word);
    start + word.chars().count()
}

fn byte_at(text: &str, chars: usize) -> usize {
    text.char_indices()
        .nth(chars)
        .map_or(text.len(), |(at, _)| at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Catalog {
        let name = |text: &str, note: &str| Suggestion {
            text: text.to_string(),
            note: note.to_string(),
        };
        Catalog {
            names: vec![
                name("clientes", "tabela"),
                name("cidade", "clientes, TEXT"),
                name("situação", "pedidos, TEXT"),
            ],
        }
    }

    fn texts(prefix: &str) -> Vec<String> {
        let found = suggestions(prefix, &catalog());
        found.into_iter().map(|one| one.text).collect()
    }

    #[test]
    fn the_prefix_is_the_word_before_the_cursor() {
        assert_eq!(prefix("SELECT ci", 9), Some("ci"));
        assert_eq!(prefix("SELECT ci", 8), None, "in the middle of the word");
        assert_eq!(prefix("SELECT c", 8), None, "too short");
        assert_eq!(prefix("LIMIT 10", 8), None, "a number");
        assert_eq!(prefix("SELECT ", 7), None);
        assert_eq!(prefix("", 0), None);
        assert_eq!(prefix("ab", 99), Some("ab"), "a cursor past the end");
    }

    #[test]
    fn the_cursor_counts_characters_not_bytes() {
        assert_eq!(prefix("situaçã", 7), Some("situaçã"));
        let mut text = "SELECT situaçã FROM t".to_string();
        assert_eq!(accept(&mut text, 14, 7, "situação"), 15);
        assert_eq!(text, "SELECT situação FROM t");
    }

    #[test]
    fn nothing_is_offered_inside_texts_and_comments() {
        assert_eq!(prefix("WHERE a = 'se", 13), None);
        assert_eq!(prefix("-- sel", 6), None);
    }

    #[test]
    fn names_come_before_keywords_whatever_the_case() {
        assert_eq!(texts("CI"), ["cidade"]);
        assert_eq!(texts("se"), ["SELECT", "SET"]);
        assert_eq!(texts("cl"), ["clientes"]);
        assert!(texts("xyz").is_empty());
    }

    #[test]
    fn a_finished_word_offers_nothing() {
        assert!(texts("cidade").is_empty());
        assert!(texts("where").is_empty());
    }
}
