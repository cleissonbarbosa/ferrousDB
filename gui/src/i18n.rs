//! The language of what the person reads.
//!
//! Every text shown is written in both languages where it is used, with
//! `tr!(portuguese, english)`, so neither can be left out. The language is one
//! for the whole program, so that the functions that word things do not each
//! take it.

use std::{
    cell::Cell,
    sync::atomic::{AtomicU8, Ordering},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Portuguese = 0,
    English = 1,
}

static LANGUAGE: AtomicU8 = AtomicU8::new(Language::Portuguese as u8);

thread_local! {
    /// The language of this thread alone, while `with` runs.
    static HERE: Cell<Option<Language>> = const { Cell::new(None) };
}

/// The language texts are written in now.
pub fn current() -> Language {
    HERE.with(Cell::get)
        .unwrap_or_else(|| match LANGUAGE.load(Ordering::Relaxed) {
            1 => Language::English,
            _ => Language::Portuguese,
        })
}

/// Sets the language of the whole program.
pub fn set(language: Language) {
    LANGUAGE.store(language as u8, Ordering::Relaxed);
}

/// Runs `f` with texts in `language`, in this thread alone, so that tests in
/// both languages can run side by side.
pub fn with<R>(language: Language, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Language>);
    impl Drop for Restore {
        fn drop(&mut self) {
            HERE.with(|here| here.set(self.0));
        }
    }
    let _restore = Restore(HERE.with(|here| here.replace(Some(language))));
    f()
}

/// The language the system asks for.
pub fn system() -> Language {
    from_tags(sys_locale::get_locales())
}

/// The first of the languages, in the order they are preferred, that the
/// window is written in. English when there is none.
pub fn from_tags<S: AsRef<str>>(tags: impl IntoIterator<Item = S>) -> Language {
    for tag in tags {
        let tag = tag.as_ref().trim().to_ascii_lowercase();
        match tag.split(['-', '_', '.', '@']).next() {
            Some("pt") => return Language::Portuguese,
            Some("en") => return Language::English,
            _ => {}
        }
    }
    Language::English
}

/// The text in the language of the window: `tr!("Abrir", "Open")`. Only the
/// one chosen is computed.
macro_rules! tr {
    ($portuguese:expr, $english:expr $(,)?) => {
        match $crate::i18n::current() {
            $crate::i18n::Language::Portuguese => $portuguese,
            $crate::i18n::Language::English => $english,
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_language_known_is_taken() {
        for (tags, language) in [
            (&["pt-BR"][..], Language::Portuguese),
            (&["pt_PT.UTF-8"], Language::Portuguese),
            (&["PT"], Language::Portuguese),
            (&["en-US"], Language::English),
            (&["en_GB.UTF-8@euro"], Language::English),
            (&["es-ES"], Language::English),
            (&["C"], Language::English),
            (&[], Language::English),
            (&["es", "pt-BR", "en"], Language::Portuguese),
            (&["fr", "en-US", "pt-BR"], Language::English),
            (&["C", "pt-BR"], Language::Portuguese),
            // Not Portuguese because it starts the same way.
            (&["pti"], Language::English),
        ] {
            assert_eq!(from_tags(tags.iter()), language, "{tags:?}");
        }
    }

    #[test]
    fn a_thread_can_have_its_own_language() {
        assert_eq!(current(), Language::Portuguese);
        let inside = with(Language::English, || {
            let other = std::thread::spawn(current).join().unwrap();
            (current(), tr!("sim", "yes"), other)
        });
        assert_eq!(inside, (Language::English, "yes", Language::Portuguese));
        assert_eq!(current(), Language::Portuguese);
        assert_eq!(tr!("sim", "yes"), "sim");
    }

    #[test]
    fn the_language_comes_back_after_a_panic() {
        let result = std::panic::catch_unwind(|| with(Language::English, || panic!("on purpose")));
        assert!(result.is_err());
        assert_eq!(current(), Language::Portuguese);
    }
}
