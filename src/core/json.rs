//! JSON in texts: telling whether a text is JSON, and finding values in it.
//!
//! A text is never made into a tree. It is read once to tell whether it is
//! JSON, with a list of the brackets that are open in the place of recursion,
//! and what is looked for in it is then found by going over the text. So what
//! is found comes out as it is written, with the digits of its numbers and the
//! order of its keys.
//!
//! JSON is that of RFC 8259: no comments, no commas at the end and no names
//! without quotes.

use std::borrow::Cow;

/// Most brackets that can be open at the same time.
const MAX_DEPTH: usize = 1000;

/// Why there is no value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fault {
    /// The text is not JSON.
    NotJson,
    /// It has half of a character, as in `"\ud800"`, which no text can have.
    HalfCharacter,
}

/// Where a value is in a text that is JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Path(Vec<Step>);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// The value of a key of an object.
    Key(String),
    /// An element of an array, from 0.
    Element(usize),
    /// One counted from the end, where 1 is the last.
    FromEnd(usize),
}

impl Path {
    /// Reads a path such as `$.owner`, `$."a b"[0].c` and `$[#-1]`.
    pub(super) fn parse(text: &str) -> Option<Self> {
        let mut rest = text.strip_prefix('$')?;
        let mut steps = Vec::new();
        while !rest.is_empty() {
            if let Some(after) = rest.strip_prefix(".\"") {
                // The quote that ends it is the first that is not escaped.
                let end = end_of_string(after.as_bytes(), 0)?;
                let key = unescaped(&after[..end - 1]).ok()?;
                steps.push(Step::Key(key.into_owned()));
                rest = &after[end..];
            } else if let Some(after) = rest.strip_prefix('.') {
                let end = after.find(['.', '[']).unwrap_or(after.len());
                if end == 0 {
                    return None;
                }
                steps.push(Step::Key(after[..end].to_string()));
                rest = &after[end..];
            } else {
                let (inside, after) = rest.strip_prefix('[')?.split_once(']')?;
                let digits = |text: &str| {
                    let all = !text.is_empty() && text.bytes().all(|c| c.is_ascii_digit());
                    all.then(|| text.parse().unwrap_or(usize::MAX))
                };
                steps.push(match inside.strip_prefix('#') {
                    // The place after the last one, where there is nothing.
                    Some("") => Step::FromEnd(0),
                    Some(from_end) => Step::FromEnd(digits(from_end.strip_prefix('-')?)?),
                    None => Step::Element(digits(inside)?),
                });
                rest = after;
            }
        }
        Some(Path(steps))
    }

    /// The value of a key of an object.
    pub(super) fn key(name: &str) -> Self {
        Path(vec![Step::Key(name.to_string())])
    }

    /// An element of an array, from 0 at the start or from -1 at the end.
    pub(super) fn element(at: i64) -> Self {
        Path(vec![match usize::try_from(at) {
            Ok(at) => Step::Element(at),
            Err(_) => Step::FromEnd(usize::try_from(at.unsigned_abs()).unwrap_or(usize::MAX)),
        }])
    }

    /// The text of the value at this path in `json`, if there is one.
    fn find<'a>(&self, json: &'a str) -> Result<Option<&'a str>, Fault> {
        let whole = value_of(json).ok_or(Fault::NotJson)?;
        let mut found = whole;
        for step in &self.0 {
            let mut inside = Parts::of(found);
            let next = match step {
                Step::Key(key) => inside.find_map(|(name, value)| {
                    let name = unescaped(name?).ok()?;
                    (name == key.as_str()).then_some(value)
                }),
                Step::Element(_) | Step::FromEnd(_) if !found.starts_with('[') => None,
                Step::Element(at) => inside.nth(*at).map(|(_, value)| value),
                Step::FromEnd(back) => {
                    let at = inside.clone().count().checked_sub(*back);
                    at.and_then(|at| inside.nth(at)).map(|(_, value)| value)
                }
            };
            match next {
                Some(value) => found = value,
                None => return Ok(None),
            }
        }
        Ok(Some(found))
    }
}

/// Whether a text is JSON.
pub(super) fn is_json(text: &str) -> bool {
    value_of(text).is_some()
}

/// What the value at a path is called, if there is one.
pub(super) fn kind(json: &str, path: &Path) -> Result<Option<&'static str>, Fault> {
    let found = path.find(json)?;
    Ok(found.map(|value| match value.as_bytes()[0] {
        b'{' => "object",
        b'[' => "array",
        b'"' => "text",
        b't' => "true",
        b'f' => "false",
        b'n' => "null",
        _ if value.contains(['.', 'e', 'E']) => "real",
        _ => "integer",
    }))
}

/// The value at a path as a text: that of a text, the digits of a number,
/// `true` and `false`, or JSON without spaces for what has others in it. There
/// is none for `null`, nor where there is nothing.
pub(super) fn extract(json: &str, path: &Path) -> Result<Option<String>, Fault> {
    let Some(value) = path.find(json)? else {
        return Ok(None);
    };
    match value.as_bytes()[0] {
        b'n' => Ok(None),
        b'"' => Ok(Some(unescaped(&value[1..value.len() - 1])?.into_owned())),
        b'{' | b'[' => Ok(Some(without_spaces(value))),
        _ => Ok(Some(value.to_string())),
    }
}

/// The JSON at a path, without spaces, as `->` gives it: also `null`.
pub(super) fn found(json: &str, path: &Path) -> Result<Option<String>, Fault> {
    Ok(path.find(json)?.map(without_spaces))
}

/// The JSON that a text is, without spaces.
pub(super) fn minified(json: &str) -> Result<String, Fault> {
    value_of(json).map(without_spaces).ok_or(Fault::NotJson)
}

/// How many elements the array at a path has, or 0 if it is no array.
pub(super) fn array_length(json: &str, path: &Path) -> Result<Option<usize>, Fault> {
    let found = path.find(json)?;
    Ok(found.map(|value| match value.starts_with('[') {
        true => Parts::of(value).count(),
        false => 0,
    }))
}

/// A text as a string of JSON, in quotes.
pub(super) fn quoted(text: &str) -> String {
    let mut json = String::with_capacity(text.len() + 2);
    json.push('"');
    for c in text.chars() {
        match c {
            '"' => json.push_str("\\\""),
            '\\' => json.push_str("\\\\"),
            '\n' => json.push_str("\\n"),
            '\r' => json.push_str("\\r"),
            '\t' => json.push_str("\\t"),
            '\u{8}' => json.push_str("\\b"),
            '\u{c}' => json.push_str("\\f"),
            c if c < ' ' => json.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => json.push(c),
        }
    }
    json.push('"');
    json
}

/// What `text` is without the spaces around it, if that is one value.
fn value_of(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let start = after_spaces(bytes, 0);
    let end = end_of_value(bytes, start)?;
    (after_spaces(bytes, end) == bytes.len()).then(|| &text[start..end])
}

fn after_spaces(bytes: &[u8], mut at: usize) -> usize {
    while matches!(bytes.get(at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        at += 1;
    }
    at
}

/// Where the value that starts at `at` ends, if it is one.
fn end_of_value(bytes: &[u8], mut at: usize) -> Option<usize> {
    // The brackets that are open.
    let mut open: Vec<u8> = Vec::new();
    loop {
        // Here a value has to start.
        match bytes.get(at)? {
            bracket @ (b'{' | b'[') => {
                at = after_spaces(bytes, at + 1);
                let close = bracket + 2;
                if bytes.get(at) == Some(&close) {
                    at += 1;
                } else {
                    if open.len() == MAX_DEPTH {
                        return None;
                    }
                    open.push(close);
                    if close == b'}' {
                        at = end_of_key(bytes, at)?;
                    }
                    continue;
                }
            }
            b'"' => at = end_of_string(bytes, at + 1)?,
            b't' => at = end_of_word(bytes, at, b"true")?,
            b'f' => at = end_of_word(bytes, at, b"false")?,
            b'n' => at = end_of_word(bytes, at, b"null")?,
            _ => at = end_of_number(bytes, at)?,
        }
        // Here one has ended, and maybe what it is in.
        loop {
            let Some(close) = open.last() else {
                return Some(at);
            };
            at = after_spaces(bytes, at);
            match bytes.get(at)? {
                b',' => {
                    at = after_spaces(bytes, at + 1);
                    if *close == b'}' {
                        at = end_of_key(bytes, at)?;
                    }
                    break;
                }
                found if found == close => {
                    at += 1;
                    open.pop();
                }
                _ => return None,
            }
        }
    }
}

/// Where the value of the key that starts at `at` starts.
fn end_of_key(bytes: &[u8], at: usize) -> Option<usize> {
    if bytes.get(at) != Some(&b'"') {
        return None;
    }
    let at = after_spaces(bytes, end_of_string(bytes, at + 1)?);
    match bytes.get(at) {
        Some(b':') => Some(after_spaces(bytes, at + 1)),
        _ => None,
    }
}

/// What is after the quote that ends a string, whose first character is at
/// `at`.
fn end_of_string(bytes: &[u8], mut at: usize) -> Option<usize> {
    loop {
        match bytes.get(at)? {
            b'"' => return Some(at + 1),
            b'\\' => match bytes.get(at + 1)? {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => at += 2,
                b'u' => {
                    let digits = bytes.get(at + 2..at + 6)?;
                    if !digits.iter().all(u8::is_ascii_hexdigit) {
                        return None;
                    }
                    at += 6;
                }
                _ => return None,
            },
            0..=0x1f => return None,
            _ => at += 1,
        }
    }
}

fn end_of_word(bytes: &[u8], at: usize, word: &[u8]) -> Option<usize> {
    bytes[at..].starts_with(word).then_some(at + word.len())
}

fn end_of_number(bytes: &[u8], mut at: usize) -> Option<usize> {
    let digits = |from: usize| {
        let count = bytes[from..].iter().take_while(|c| c.is_ascii_digit());
        match count.count() {
            0 => None,
            count => Some(from + count),
        }
    };
    if bytes.get(at) == Some(&b'-') {
        at += 1;
    }
    let end = digits(at)?;
    // No number starts with a zero that it does not need.
    if bytes[at] == b'0' && end > at + 1 {
        return None;
    }
    at = end;
    if bytes.get(at) == Some(&b'.') {
        at = digits(at + 1)?;
    }
    if matches!(bytes.get(at), Some(b'e' | b'E')) {
        let sign = matches!(bytes.get(at + 1), Some(b'+' | b'-'));
        at = digits(at + 1 + usize::from(sign))?;
    }
    Some(at)
}

/// What is inside an object or an array that is JSON: the key, as it is
/// written between its quotes, and the value. Nothing is inside other values.
#[derive(Clone)]
struct Parts<'a> {
    text: &'a str,
    at: usize,
    is_object: bool,
}

impl<'a> Parts<'a> {
    fn of(text: &'a str) -> Self {
        let at = match text.starts_with(['{', '[']) {
            true => 1,
            false => text.len(),
        };
        Parts {
            text,
            at,
            is_object: text.starts_with('{'),
        }
    }
}

impl<'a> Iterator for Parts<'a> {
    type Item = (Option<&'a str>, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.text.as_bytes();
        let mut at = after_spaces(bytes, self.at);
        if matches!(bytes.get(at), None | Some(b'}' | b']')) {
            return None;
        }
        let mut key = None;
        if self.is_object {
            let end = end_of_string(bytes, at + 1)?;
            key = Some(&self.text[at + 1..end - 1]);
            at = end_of_key(bytes, at)?;
        }
        let end = end_of_value(bytes, at)?;
        let value = &self.text[at..end];
        let after = after_spaces(bytes, end);
        let comma = bytes.get(after) == Some(&b',');
        self.at = after + usize::from(comma);
        Some((key, value))
    }
}

/// What a string is, from how it is written between its quotes.
fn unescaped(written: &str) -> Result<Cow<'_, str>, Fault> {
    if !written.contains('\\') {
        return Ok(Cow::Borrowed(written));
    }
    let mut text = String::with_capacity(written.len());
    let mut rest = written;
    while let Some((before, after)) = rest.split_once('\\') {
        text.push_str(before);
        let (escape, after) = after.split_at(1);
        rest = after;
        text.push(match escape {
            "b" => '\u{8}',
            "f" => '\u{c}',
            "n" => '\n',
            "r" => '\r',
            "t" => '\t',
            "u" => {
                let first = unit(&mut rest)?;
                // A character that does not fit one is written as two.
                let units = match first {
                    0xd800..=0xdbff => {
                        rest = rest.strip_prefix("\\u").ok_or(Fault::HalfCharacter)?;
                        vec![first, unit(&mut rest)?]
                    }
                    _ => vec![first],
                };
                let mut characters = char::decode_utf16(units);
                match (characters.next(), characters.next()) {
                    (Some(Ok(character)), None) => character,
                    _ => return Err(Fault::HalfCharacter),
                }
            }
            // A quote, or a bar of either kind.
            itself => itself.chars().next().ok_or(Fault::NotJson)?,
        });
    }
    text.push_str(rest);
    Ok(Cow::Owned(text))
}

/// Takes the four digits that `rest` starts with.
fn unit(rest: &mut &str) -> Result<u16, Fault> {
    let (digits, after) = rest.split_at_checked(4).ok_or(Fault::NotJson)?;
    *rest = after;
    u16::from_str_radix(digits, 16).map_err(|_| Fault::NotJson)
}

fn without_spaces(json: &str) -> String {
    let mut text = String::with_capacity(json.len());
    let mut in_string = false;
    let mut escaped = false;
    for c in json.chars() {
        if in_string {
            in_string = escaped || c != '"';
            escaped = !escaped && c == '\\';
        } else if c == '"' {
            in_string = true;
        } else if c.is_ascii_whitespace() {
            continue;
        }
        text.push(c);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(text: &str) -> Path {
        Path::parse(text).unwrap_or_else(|| panic!("{text} is not a path"))
    }

    fn found(json: &str, at: &str) -> Option<String> {
        extract(json, &path(at)).unwrap()
    }

    #[test]
    fn what_is_json_is_told_from_what_is_not() {
        for json in [
            "{}",
            "[]",
            " \t\r\n{ } ",
            "null",
            "true",
            "false",
            "0",
            "-0",
            "-1.5e+10",
            "1E5",
            "1e-5",
            "\"\"",
            "\"a\\\"b\\\\c\\/\\b\\f\\n\\r\\t\\u00e9\"",
            "\"\u{7f}é\u{10ffff}\"",
            "\"\\ud800\"",
            "[1, [2, [3]], {\"a\": []}]",
            "{\"a\": 1, \"a\": 2, \"\": {}}",
            "{\"a\":[{\"b\":[{}]}],\"c\":\"}\"}",
        ] {
            assert!(is_json(json), "{json}");
        }
        for text in [
            "",
            " ",
            "nope",
            "nul",
            "nulll",
            "True",
            "01",
            "-",
            "+1",
            "1.",
            ".5",
            "1e",
            "1e+",
            "0x1",
            "NaN",
            "\"",
            "\"a",
            "\"\\\"",
            "\"\\x\"",
            "\"\\u12\"",
            "\"\\u12g4\"",
            "\"a\nb\"",
            "'a'",
            "[",
            "]",
            "[1,]",
            "[,1]",
            "[1 2]",
            "[1}",
            "{]",
            "{\"a\"}",
            "{\"a\":}",
            "{\"a\":1,}",
            "{a:1}",
            "{1:1}",
            "{\"a\" 1}",
            "{\"a\":1 \"b\":2}",
            "{} {}",
            "1 2",
            "// x\n1",
            "\u{feff}1",
        ] {
            assert!(!is_json(text), "{text}");
        }
    }

    /// Against another reader, on texts that are nearly JSON.
    #[test]
    fn it_agrees_with_another_reader() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = |limit: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % limit as u64) as usize
        };
        let pieces = [
            "{",
            "}",
            "[",
            "]",
            ",",
            ":",
            "\"a\"",
            "\"\"",
            "1",
            "-2.5",
            "1e3",
            "true",
            "false",
            "null",
            " ",
            "\n",
            "\"\\n\\u0041\"",
            "0",
            "\\",
            "\"",
        ];
        let mut valid = 0;
        for _ in 0..200_000 {
            let count = 1 + random(9);
            let text: String = (0..count).map(|_| pieces[random(pieces.len())]).collect();
            let other = match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(_) => true,
                // It wants numbers that it can keep too.
                Err(err) if err.to_string().contains("out of range") => continue,
                Err(_) => false,
            };
            assert_eq!(is_json(&text), other, "{text}");
            valid += usize::from(other);
        }
        assert!(valid > 1000, "only {valid} of them were JSON");
    }

    #[test]
    fn brackets_do_not_take_up_the_stack() {
        let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        assert!(is_json(&nested(MAX_DEPTH)));
        assert!(!is_json(&nested(MAX_DEPTH + 2)));
        assert!(!is_json(&"[".repeat(1_000_000)));
        assert!(!is_json(&"{\"a\":".repeat(1_000_000)));
        let deep = format!("{}1{}", "{\"a\":[".repeat(400), "]}".repeat(400));
        assert_eq!(
            found(&deep, &format!("${}", ".a[0]".repeat(400))),
            Some("1".into())
        );
    }

    #[test]
    fn values_are_found_by_their_path() {
        let json = r#" { "a" : 1.50 , "b" : [ true , null , { "c" : "x\ty" } ] , "a" : 2,
            "d e" : { "" : [] , "f.g" : "\"" }, "h\u0069" : -0 , "é" : "\ud83d\ude00" } "#;
        for (at, value) in [
            ("$.a", Some("1.50")),
            ("$.b", Some(r#"[true,null,{"c":"x\ty"}]"#)),
            ("$.b[0]", Some("true")),
            ("$.b[1]", None),
            ("$.b[2].c", Some("x\ty")),
            ("$.b[#-1].c", Some("x\ty")),
            ("$.b[#-3]", Some("true")),
            ("$.b[#-4]", None),
            ("$.b[#]", None),
            ("$.b[3]", None),
            ("$.b[99999999999999999999]", None),
            ("$.b.c", None),
            ("$.a.b", None),
            ("$.a[0]", None),
            ("$[0]", None),
            ("$.A", None),
            ("$.\"d e\"", Some(r#"{"":[],"f.g":"\""}"#)),
            ("$.d e.\"f.g\"", Some("\"")),
            ("$.\"d e\".\"\"", Some("[]")),
            ("$.hi", Some("-0")),
            ("$.\"h\\u0069\"", Some("-0")),
            ("$.é", Some("\u{1f600}")),
            ("$.none", None),
        ] {
            assert_eq!(found(json, at).as_deref(), value, "{at}");
        }
        assert_eq!(found("\"x\"", "$").as_deref(), Some("x"));
        assert_eq!(found("[[1,2],[3]]", "$[1][0]").as_deref(), Some("3"));
        assert_eq!(
            found("{\"a\":\"b }\\\\\",\"c\":1}", "$.c").as_deref(),
            Some("1")
        );
    }

    #[test]
    fn what_is_not_a_path_is_told() {
        for text in [
            "", "a", ".a", "$a", "$.", "$..a", "$.a.", "$[", "$[]", "$[a]", "$[-1]", "$[1",
            "$[+1]", "$[#1]", "$[#-]", "$[# - 1]", "$.\"a", "$.\"a\"b", "$ ", "$[1] ",
        ] {
            assert_eq!(Path::parse(text), None, "{text}");
        }
    }

    #[test]
    fn values_are_called_by_their_kind() {
        for (json, name) in [
            ("{}", "object"),
            (" [1] ", "array"),
            ("\"true\"", "text"),
            ("true", "true"),
            ("false", "false"),
            ("null", "null"),
            ("-12", "integer"),
            ("1.0", "real"),
            ("1e2", "real"),
        ] {
            assert_eq!(kind(json, &path("$")), Ok(Some(name)), "{json}");
        }
        assert_eq!(kind("{\"a\":null}", &path("$.a")), Ok(Some("null")));
        assert_eq!(kind("{\"a\":null}", &path("$.b")), Ok(None));
        assert_eq!(kind("nope", &path("$")), Err(Fault::NotJson));
    }

    #[test]
    fn half_a_character_is_no_text() {
        for json in [
            "\"\\ud800\"",
            "\"\\udc00\"",
            "\"\\ud800x\"",
            "\"\\ud800\\u0041\"",
        ] {
            assert_eq!(
                extract(json, &path("$")),
                Err(Fault::HalfCharacter),
                "{json}"
            );
        }
        // It is only in the way of those who want it.
        assert_eq!(
            found("{\"\\ud800\":1,\"a\":2}", "$.a").as_deref(),
            Some("2")
        );
    }
}
