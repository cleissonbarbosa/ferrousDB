//! The statements in a text, which are separated by semicolons.

use std::ops::Range;

use ferrous_db::statement_end::StatementEnd;

use super::highlight::{is_name, pieces, Kind};

/// Where each statement is in `sql`, in bytes: without the spaces around it,
/// its semicolon and the comments before it. Comments after it are kept: one
/// that is not closed has to reach the engine, which refuses it. Without it, a
/// statement could lose the end it has inside, such as its condition.
///
/// A semicolon in a text, a quoted name or a comment separates nothing. Texts
/// that the engine reads and then refuses, such as `$$a;b$$` and triggers, are
/// kept whole too, so that no part of one is taken for a statement.
pub fn statements(sql: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut start = None;
    let mut end = 0;
    let mut follow = StatementEnd::default();
    for piece in pieces(sql) {
        match piece.kind {
            Kind::Comment => {
                if start.is_some() {
                    end = piece.range.end;
                }
            }
            Kind::Plain => {
                // The quotes of the name this is in, and where the word starts
                // that is in none.
                let mut quote = None;
                let mut word = None;
                for (at, c) in sql[piece.range.clone()].char_indices() {
                    let at = piece.range.start + at;
                    let in_word = quote.is_none() && is_name(c);
                    if in_word {
                        word.get_or_insert(at);
                    } else if let Some(from) = word.take() {
                        follow.word(&sql[from..at]);
                    }
                    if c == ';' && quote.is_none() {
                        match follow.semicolon() {
                            true => found.extend(start.take().map(|start| start..end)),
                            false => end = at + 1,
                        }
                        continue;
                    }
                    match quote {
                        Some(open) if c == open => quote = None,
                        None if matches!(c, '"' | '`') => quote = Some(c),
                        _ => {}
                    }
                    if !c.is_whitespace() {
                        start.get_or_insert(at);
                        end = at + c.len_utf8();
                        if !in_word {
                            follow.other();
                        }
                    }
                }
                if let Some(from) = word {
                    follow.word(&sql[from..piece.range.end]);
                }
            }
            Kind::Keyword | Kind::Text | Kind::Number => {
                match piece.kind {
                    Kind::Keyword => follow.word(&sql[piece.range.clone()]),
                    _ => follow.other(),
                }
                start.get_or_insert(piece.range.start);
                end = piece.range.end;
            }
        }
    }
    found.extend(start.map(|start| start..end));
    found
}

/// The statement a place in the text belongs to: the one it is in, or else
/// the one before it on the same line, or else the next one.
pub fn at(sql: &str, statements: &[Range<usize>], place: usize) -> Option<usize> {
    let after = statements.partition_point(|one| one.start <= place);
    let Some(before) = after.checked_sub(1) else {
        return (!statements.is_empty()).then_some(0);
    };
    let one = &statements[before];
    if place <= one.end {
        return Some(before);
    }
    let same_line = !sql[one.end..place.min(sql.len())].contains('\n');
    if same_line || after == statements.len() {
        return Some(before);
    }
    Some(after)
}

/// The first word of a statement, in capitals.
pub fn verb(sql: &str) -> String {
    let first = pieces(sql)
        .into_iter()
        .find(|piece| piece.kind != Kind::Comment && !sql[piece.range.clone()].trim().is_empty());
    let start = first.map_or("", |piece| sql[piece.range].trim_start());
    let word = start.chars().take_while(|c| c.is_alphabetic());
    word.collect::<String>().to_uppercase()
}

/// The line of a place in the text, from 1.
pub fn line_of(sql: &str, place: usize) -> usize {
    sql[..place.min(sql.len())].matches('\n').count() + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(sql: &str) -> Vec<&str> {
        let ranges = statements(sql);
        ranges.into_iter().map(|range| &sql[range]).collect()
    }

    #[test]
    fn semicolons_separate_statements() {
        assert_eq!(split("SELECT 1"), ["SELECT 1"]);
        assert_eq!(split(" SELECT 1 ;\n\nSELECT 2;"), ["SELECT 1", "SELECT 2"]);
        assert_eq!(split(";;  ;"), [""; 0]);
        assert_eq!(split(""), [""; 0]);
        assert_eq!(split("a;b;c"), ["a", "b", "c"]);
    }

    #[test]
    fn semicolons_inside_something_do_not() {
        for sql in [
            "SELECT 'a;b'",
            "SELECT 'it''s;' FROM t",
            "SELECT \"a;b\" FROM \"x;\"\"y\"",
            "SELECT `a;b`",
            "SELECT 1 /* ; */ FROM t",
            "SELECT 1 /* /* ; */ ; */ FROM t",
            "SELECT 1 -- ;\nFROM t",
        ] {
            assert_eq!(split(sql), [sql]);
        }
    }

    /// The statements inside a trigger are part of it, up to its own end.
    #[test]
    fn a_trigger_is_one_statement() {
        let body = "UPDATE t SET a = CASE WHEN a > 1 THEN 2 ELSE 3 END;\n  DELETE FROM t WHERE b = 'END;';";
        for start in [
            "CREATE TRIGGER g AFTER UPDATE ON t",
            "create trigger if not exists g before insert on t for each row when new.a = old.a",
            "CREATE TEMP TRIGGER \"end;\" INSTEAD OF DELETE ON t",
            "CREATE OR REPLACE TRIGGER g AFTER UPDATE OF a ON t -- BEGIN; END;\n",
            "CREATE /* TABLE */ CONSTRAINT TRIGGER g AFTER INSERT ON t",
        ] {
            for end in ["END", "end", "END /* ; */", "END\n"] {
                let trigger = format!("{start}\nBEGIN\n  {body}\n{end}");
                let sql = format!("SELECT 1; {trigger}; SELECT 2;");
                assert_eq!(
                    split(&sql),
                    ["SELECT 1", trigger.trim_end(), "SELECT 2"],
                    "{sql}"
                );
            }
        }
        // One inside another.
        let nested = "CREATE TRIGGER g AFTER UPDATE ON t BEGIN BEGIN SELECT 1; END; SELECT 2; END";
        assert_eq!(split(&format!("{nested}; SELECT 3")), [nested, "SELECT 3"]);
        // Without a body there is nothing to keep together.
        let call = "CREATE TRIGGER g AFTER UPDATE ON t FOR EACH ROW EXECUTE FUNCTION f()";
        assert_eq!(split(&format!("{call}; SELECT 1;")), [call, "SELECT 1"]);
        // What is not ended may have anything in it, and runs nothing.
        let open = "CREATE TRIGGER g AFTER UPDATE ON t BEGIN UPDATE t SET a = 1; SELECT 1;";
        assert_eq!(split(open), [open]);
    }

    /// Words that are not those of a trigger keep nothing together.
    #[test]
    fn what_is_no_trigger_is_split_as_ever() {
        assert_eq!(
            split("BEGIN; UPDATE t SET a = 1; END; SELECT 1"),
            ["BEGIN", "UPDATE t SET a = 1", "END", "SELECT 1"]
        );
        assert_eq!(
            split("CREATE TABLE trigger (begin INT); SELECT 1; END"),
            ["CREATE TABLE trigger (begin INT)", "SELECT 1", "END"]
        );
        assert_eq!(
            split("CREATE \"TRIGGER\" g BEGIN; SELECT 1; END"),
            ["CREATE \"TRIGGER\" g BEGIN", "SELECT 1", "END"]
        );
        assert_eq!(
            split("DROP TRIGGER g; BEGIN; COMMIT"),
            ["DROP TRIGGER g", "BEGIN", "COMMIT"]
        );
        assert_eq!(
            split("SELECT 'CREATE TRIGGER g BEGIN'; SELECT 1"),
            ["SELECT 'CREATE TRIGGER g BEGIN'", "SELECT 1"]
        );
    }

    #[test]
    fn comments_around_statements_are_left_out() {
        assert_eq!(
            split("-- primeiro\nSELECT 1; -- depois\n/* outro */ SELECT 2 -- fim"),
            ["SELECT 1", "SELECT 2 -- fim"]
        );
        assert_eq!(split("-- só isto;\n/* e isto; */"), [""; 0]);
    }

    /// What is cut out of something that is not closed is refused whole.
    #[test]
    fn half_typed_text_never_makes_a_shorter_statement_that_runs() {
        use ferrous_db::FerrousDB;
        for sql in [
            "UPDATE t SET a = 1 /* ; */ WHERE a = 2",
            "UPDATE t SET a = 1 /* /* ; */ WHERE a = 2",
            "UPDATE t SET a = 1 /* WHERE a = 2",
            "UPDATE t SET a = 1 /* WHERE a = 2;\nSELECT a FROM t",
            "UPDATE t SET a = 1 WHERE b = 'x;",
            "UPDATE t SET a = 1 WHERE b = $$;$$",
            "UPDATE t SET b = $$x;UPDATE t SET a = 1;$$ WHERE a = 1",
            "UPDATE t SET b = $tag$x;UPDATE t SET a = 1;$$ $tag$ WHERE a = 1",
            "UPDATE t SET b = E'x\\';UPDATE t SET a = 1;' WHERE a = 1",
            "UPDATE t SET b = R'''x';UPDATE t SET a = 1;''' WHERE a = 1",
            "UPDATE t SET b = $1;$ WHERE a = 1",
            "UPDATE t SET a = 1 WHERE b = E'\\';'",
            "UPDATE t SET a = 1 WHERE \"b;\" = 'x'",
            "UPDATE t SET a = 1 WHERE `b;` = 'x'",
            "UPDATE t SET a = 1 WHERE b = N'a;b'",
            "UPDATE t SET a = 1 WHERE b = '''; '",
        ] {
            let mut db = FerrousDB::in_memory();
            db.execute("CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
            db.execute("INSERT INTO t VALUES (5, 'y')").unwrap();
            for part in split(sql) {
                let _ = db.execute(part);
            }
            let rows = db.query("SELECT a FROM t WHERE a = 5").unwrap().rows;
            assert_eq!(rows.len(), 1, "{sql}");
        }
    }

    /// A long text takes time in proportion to it, whatever is in it.
    #[test]
    fn long_texts_do_not_take_long() {
        let start = std::time::Instant::now();
        let names = format!("SELECT {}", "\"a;b\", ".repeat(50_000));
        let many = "INSERT INTO t VALUES (1);\n".repeat(40_000);
        for text in ["a;".repeat(200_000), many, names] {
            assert!(!statements(&text).is_empty());
        }
        // It took minutes when it was not so.
        assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
    }

    #[test]
    fn the_cursor_is_in_a_statement() {
        let sql = "SELECT 1; SELECT 2;\n\nSELECT 3\n-- fim\n";
        let found = statements(sql);
        let at = |place: usize| super::at(sql, &found, place);
        assert_eq!(at(0), Some(0));
        assert_eq!(at(8), Some(0));
        assert_eq!(at(9), Some(0), "after its semicolon");
        assert_eq!(at(10), Some(1));
        assert_eq!(at(19), Some(1), "at the end of the line");
        assert_eq!(at(20), Some(2), "on an empty line, the next one");
        assert_eq!(at(21), Some(2));
        assert_eq!(at(sql.len()), Some(2), "after the last one");
        assert_eq!(super::at("", &[], 0), None);
        let late = "\n\nSELECT 1";
        assert_eq!(super::at(late, &statements(late), 0), Some(0));
    }

    #[test]
    fn lines_and_verbs() {
        assert_eq!(line_of("a\nb\nc", 0), 1);
        assert_eq!(line_of("a\nb\nc", 4), 3);
        assert_eq!(line_of("a", 99), 1);
        assert_eq!(verb("  -- x\n select * from t"), "SELECT");
        assert_eq!(verb("/* a */"), "");
        assert_eq!(verb("(SELECT 1)"), "");
    }
}
