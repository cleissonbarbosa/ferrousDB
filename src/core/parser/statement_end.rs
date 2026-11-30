//! Telling the semicolons that end a statement from those inside a trigger.
//!
//! A trigger has statements of its own, as in `CREATE TRIGGER g AFTER UPDATE
//! ON t BEGIN UPDATE t SET a = 1; END;`. There are no triggers here, but a text
//! that has one must not be taken to pieces: its statements would be run by
//! themselves, and its `END` would commit a transaction.

/// Follows a text, word by word, to tell whether a semicolon in it ends a
/// statement.
///
/// What is in quotes, in texts and in comments is for the caller to leave out.
#[derive(Debug, Clone, Default)]
pub struct StatementEnd(Place);

#[derive(Debug, Clone, Copy, Default, PartialEq)]
enum Place {
    /// Before the first word of a statement.
    #[default]
    Start,
    /// After `CREATE` and what may come between it and `TRIGGER`.
    Create,
    /// In a statement that ends at the next semicolon.
    Plain,
    /// In a trigger, before its body.
    Header,
    /// In the body of a trigger: how many `BEGIN`s are open, and where in one
    /// of its statements.
    Body(usize, Inside),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Inside {
    /// Before its first word.
    Start,
    Within,
    /// After an `END` that nothing has followed yet.
    End,
}

impl StatementEnd {
    /// Takes a word that is in no quotes.
    pub fn word(&mut self, word: &str) {
        let is = |keyword: &str| word.eq_ignore_ascii_case(keyword);
        let between = ["OR", "REPLACE", "ALTER", "TEMP", "TEMPORARY", "CONSTRAINT"];
        self.0 = match self.0 {
            Place::Start if is("CREATE") => Place::Create,
            Place::Create if is("TRIGGER") => Place::Header,
            Place::Create if between.into_iter().any(is) => Place::Create,
            Place::Start | Place::Create | Place::Plain => Place::Plain,
            Place::Header if is("BEGIN") => Place::Body(1, Inside::Start),
            Place::Header => Place::Header,
            // An END that belongs to a CASE is never where a statement starts.
            Place::Body(open, Inside::Start) if is("END") => Place::Body(open, Inside::End),
            Place::Body(open, Inside::Start) if is("BEGIN") => Place::Body(open + 1, Inside::Start),
            Place::Body(open, _) => Place::Body(open, Inside::Within),
        };
    }

    /// Takes anything else but a semicolon.
    pub fn other(&mut self) {
        self.0 = match self.0 {
            Place::Header => Place::Header,
            Place::Body(open, _) => Place::Body(open, Inside::Within),
            Place::Start | Place::Create | Place::Plain => Place::Plain,
        };
    }

    /// Takes a semicolon. Returns whether the statement ends there.
    pub fn semicolon(&mut self) -> bool {
        self.0 = match self.0 {
            Place::Body(open, Inside::End) if open > 1 => Place::Body(open - 1, Inside::Start),
            Place::Body(_, Inside::End) => Place::Start,
            Place::Body(open, _) => Place::Body(open, Inside::Start),
            _ => Place::Start,
        };
        self.0 == Place::Start
    }

    /// Whether the statement is a trigger.
    pub fn is_trigger(&self) -> bool {
        matches!(self.0, Place::Header | Place::Body(..))
    }

    /// Whether it is a trigger whose body has not started.
    pub fn is_in_header(&self) -> bool {
        self.0 == Place::Header
    }

    /// Whether the body of a trigger has started and needs an `END` yet.
    pub fn is_in_body(&self) -> bool {
        match self.0 {
            Place::Body(open, inside) => open > 1 || inside != Inside::End,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What was told of each semicolon of a text of words and symbols with
    /// spaces between them, and where the text leaves off.
    fn follow(text: &str) -> (Vec<bool>, StatementEnd) {
        let mut end = StatementEnd::default();
        let mut told = Vec::new();
        for piece in text.split_whitespace() {
            match piece {
                ";" => told.push(end.semicolon()),
                _ if piece.starts_with(char::is_alphabetic) => end.word(piece),
                _ => end.other(),
            }
        }
        (told, end)
    }

    #[test]
    fn a_semicolon_ends_what_is_no_trigger() {
        for text in [
            ";",
            "SELECT 1 ;",
            "BEGIN ;",
            "END ;",
            "CREATE TABLE trigger ( begin INT ) ;",
            "DROP TRIGGER g ;",
            "CREATE \"x\" TRIGGER g BEGIN ;",
            "CREATE TRIGGER g AFTER UPDATE ON t EXECUTE FUNCTION f ( ) ;",
        ] {
            let (told, end) = follow(text);
            assert_eq!(told, [true], "{text}");
            assert!(!end.is_trigger() && !end.is_in_body(), "{text}");
        }
    }

    #[test]
    fn a_trigger_ends_after_its_own_end() {
        let body = "BEGIN UPDATE t SET a = CASE WHEN b THEN 1 END ; DELETE ; END ;";
        for start in [
            "CREATE TRIGGER g AFTER UPDATE ON t",
            "create temp trigger g",
            "CREATE OR REPLACE CONSTRAINT TRIGGER \"g\" WHEN NEW . a = 1",
        ] {
            let (told, end) = follow(&format!("{start} {body} SELECT 1 ;"));
            assert_eq!(told, [false, false, true, true], "{start}");
            assert!(!end.is_trigger());
        }
        // A name that is a word of the body, and a body in a body.
        let (told, _) = follow("CREATE TRIGGER begin ON t BEGIN SELECT 1 ; END ;");
        assert_eq!(told, [false, true]);
        let (told, _) = follow("CREATE TRIGGER g BEGIN BEGIN SELECT 1 ; END ; END IF ; END ;");
        assert_eq!(told, [false, false, false, true]);
    }

    #[test]
    fn it_is_known_where_a_text_leaves_off() {
        for (text, is_trigger, is_in_header, is_in_body) in [
            ("", false, false, false),
            ("CREATE", false, false, false),
            ("CREATE TRIGGER", true, true, false),
            ("CREATE TRIGGER g AFTER", true, true, false),
            ("CREATE TRIGGER g BEGIN", true, false, true),
            ("CREATE TRIGGER g BEGIN SELECT 1 ;", true, false, true),
            ("CREATE TRIGGER g BEGIN SELECT 1 ; END", true, false, false),
            (
                "CREATE TRIGGER g BEGIN SELECT 1 ; END IF",
                true,
                false,
                true,
            ),
            (
                "CREATE TRIGGER g BEGIN BEGIN SELECT 1 ; END",
                true,
                false,
                true,
            ),
            (
                "CREATE TRIGGER g BEGIN SELECT 1 ; END ;",
                false,
                false,
                false,
            ),
        ] {
            let (_, end) = follow(text);
            assert_eq!(end.is_trigger(), is_trigger, "{text}");
            assert_eq!(end.is_in_header(), is_in_header, "{text}");
            assert_eq!(end.is_in_body(), is_in_body, "{text}");
        }
    }
}
