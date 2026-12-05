//! Reading and writing JSON: a list of objects, or one object after another.
//!
//! The text is read here, and not by a library, for two things it does not
//! keep: the line each object starts in, and the digits of a number as they
//! were written. What is inside a value is checked by the library.

use std::{
    collections::HashMap,
    io::{self, Write},
};

use ferrous_db::DataType;
use serde::de::IgnoredAny;

use super::{column_names, unique_names, BadFile, Sheet, SheetRow};

/// A key and its value, as it is kept in a cell.
type Field = (String, Option<String>);

struct Reader<'a> {
    text: &'a str,
    at: usize,
    line: usize,
}

impl<'a> Reader<'a> {
    fn bad(&self, message: &str) -> BadFile {
        let message = match self.rest().is_empty() {
            true => tr!(
                "o arquivo termina antes da hora.",
                "the file ends too early."
            ),
            false => message,
        };
        BadFile::at(self.line, message)
    }

    fn rest(&self) -> &'a str {
        &self.text[self.at..]
    }

    /// Goes past some bytes, and returns them.
    fn take(&mut self, bytes: usize) -> &'a str {
        let taken = &self.text[self.at..self.at + bytes];
        self.line += taken.matches('\n').count();
        self.at += bytes;
        taken
    }

    fn skip_space(&mut self) {
        let rest = self.rest();
        let space = rest.len() - rest.trim_start_matches([' ', '\t', '\n', '\r']).len();
        self.take(space);
    }

    /// Goes past a sign, if it is there.
    fn eat(&mut self, sign: char) -> bool {
        self.skip_space();
        let is_it = self.rest().starts_with(sign);
        if is_it {
            self.take(sign.len_utf8());
        }
        is_it
    }

    fn expect(&mut self, sign: char) -> Result<(), BadFile> {
        match self.eat(sign) {
            true => Ok(()),
            false => Err(self.bad(&tr!(
                format!("isto não é JSON: falta {sign}"),
                format!("this is not JSON: missing {sign}")
            ))),
        }
    }

    fn object(&mut self) -> Result<Vec<Field>, BadFile> {
        if !self.rest().starts_with('{') {
            return Err(self.bad(tr!(
                "cada item precisa ser um objeto, como {\"nome\": \"Ana\"}.",
                "each item has to be an object, like {\"name\": \"Ana\"}."
            )));
        }
        self.take(1);
        let mut fields = Vec::new();
        if self.eat('}') {
            return Ok(fields);
        }
        loop {
            self.skip_space();
            if !self.rest().starts_with('"') {
                return Err(self.bad(tr!(
                    "isto não é JSON: falta um nome entre aspas.",
                    "this is not JSON: missing a key in quotes."
                )));
            }
            let key = self.string()?;
            self.expect(':')?;
            self.skip_space();
            fields.push((key, self.value()?));
            if self.eat('}') {
                return Ok(fields);
            }
            self.expect(',')?;
        }
    }

    /// A text in quotes, which is next.
    fn string(&mut self) -> Result<String, BadFile> {
        let length = quoted_length(self.rest());
        let Some(length) = length else {
            self.at = self.text.len();
            return Err(self.bad(""));
        };
        let line = self.line;
        let raw = self.take(length);
        serde_json::from_str(raw).map_err(|_| {
            let message = tr!(
                "há um texto que não é válido em JSON.",
                "there is a string that is not valid JSON."
            );
            BadFile::at(line, message)
        })
    }

    /// A value, as text. What is not one value is kept as it was written.
    fn value(&mut self) -> Result<Option<String>, BadFile> {
        let rest = self.rest();
        let line = self.line;
        match rest.chars().next() {
            Some('"') => self.string().map(Some),
            Some('{' | '[') => {
                let raw = nested_length(rest).map(|length| self.take(length));
                let Some(raw) = raw else {
                    self.at = self.text.len();
                    return Err(self.bad(""));
                };
                match serde_json::from_str::<IgnoredAny>(raw) {
                    Ok(_) => Ok(Some(raw.to_string())),
                    Err(_) => Err(BadFile::at(
                        line,
                        tr!(
                            "há um valor que não é válido em JSON.",
                            "there is a value that is not valid JSON."
                        ),
                    )),
                }
            }
            _ => {
                let end = rest.find([',', '}', ']', ' ', '\t', '\n', '\r']);
                let raw = &rest[..end.unwrap_or(rest.len())];
                let is_valid = serde_json::from_str::<IgnoredAny>(raw).is_ok();
                if !is_valid {
                    return Err(self.bad(tr!(
                        "isto não é JSON: falta um valor.",
                        "this is not JSON: missing a value."
                    )));
                }
                self.take(raw.len());
                Ok((raw != "null").then(|| raw.to_string()))
            }
        }
    }
}

/// How long a text in quotes is, with them, if it ends.
fn quoted_length(text: &str) -> Option<usize> {
    let mut escaped = false;
    for (at, byte) in text.bytes().enumerate().skip(1) {
        match byte {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'"' => return Some(at + 1),
            _ => {}
        }
    }
    None
}

/// How long a list or an object is, if it ends.
fn nested_length(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let (mut at, mut depth) = (0, 0_usize);
    while at < bytes.len() {
        match bytes[at] {
            b'"' => {
                at += quoted_length(&text[at..])?;
                continue;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at + 1);
                }
            }
            _ => {}
        }
        at += 1;
    }
    None
}

pub fn read(text: &str) -> Result<Sheet, BadFile> {
    let mut reader = Reader {
        text,
        at: 0,
        line: 1,
    };
    reader.skip_space();
    if reader.rest().is_empty() {
        return Err(BadFile {
            line: None,
            message: tr!("O arquivo está vazio.", "The file is empty.").to_string(),
        });
    }
    let mut objects: Vec<(usize, Vec<Field>)> = Vec::new();
    if reader.eat('[') {
        if !reader.eat(']') {
            loop {
                reader.skip_space();
                objects.push((reader.line, reader.object()?));
                if reader.eat(']') {
                    break;
                }
                reader.expect(',')?;
            }
        }
        reader.skip_space();
        if !reader.rest().is_empty() {
            return Err(reader.bad(tr!(
                "há mais alguma coisa depois da lista.",
                "there is something more after the list."
            )));
        }
    } else {
        while !reader.rest().is_empty() {
            objects.push((reader.line, reader.object()?));
            reader.skip_space();
        }
    }

    let mut keys: Vec<String> = Vec::new();
    let mut place: HashMap<String, usize> = HashMap::new();
    for (_, object) in &objects {
        for (key, _) in object {
            if !place.contains_key(key) {
                place.insert(key.clone(), keys.len());
                keys.push(key.clone());
            }
        }
    }
    let rows = objects
        .into_iter()
        .map(|(line, object)| {
            let mut cells = vec![None; keys.len()];
            for (key, value) in object {
                cells[place[&key]] = value;
            }
            SheetRow { line, cells }
        })
        .collect();
    Ok(Sheet {
        columns: column_names(keys),
        rows,
    })
}

/// Writes a list of objects, one in each line.
pub struct Writer<W> {
    out: W,
    keys: Vec<String>,
    any: bool,
}

impl<W: Write> Writer<W> {
    pub fn new(mut out: W, columns: &[String]) -> io::Result<Self> {
        out.write_all(b"[")?;
        // An object cannot have two fields of the same name.
        let given = unique_names(columns.to_vec());
        let keys = (given.iter())
            .map(|name| serde_json::to_string(name).map_err(io::Error::from))
            .collect::<io::Result<_>>()?;
        Ok(Writer {
            out,
            keys,
            any: false,
        })
    }

    pub fn row<'a>(
        &mut self,
        values: impl Iterator<Item = Option<&'a DataType>>,
    ) -> io::Result<()> {
        self.out
            .write_all(if self.any { b",\n{" } else { b"\n{" })?;
        self.any = true;
        for (at, (key, value)) in self.keys.iter().zip(values).enumerate() {
            if at > 0 {
                self.out.write_all(b", ")?;
            }
            write!(self.out, "{key}: ")?;
            match value {
                None => self.out.write_all(b"null")?,
                Some(DataType::Text(text)) => serde_json::to_writer(&mut self.out, text)?,
                // Its digits and quotes mean nothing in JSON.
                Some(value @ DataType::Blob(_)) => {
                    write!(self.out, "\"{}\"", value.get_value())?;
                }
                Some(value) => self.out.write_all(value.get_value().as_bytes())?,
            }
        }
        self.out.write_all(b"}")
    }

    pub fn finish(mut self) -> io::Result<W> {
        self.out
            .write_all(if self.any { b"\n]\n" } else { b"]\n" })?;
        self.out.flush()?;
        Ok(self.out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(sheet: &Sheet) -> Vec<Vec<Option<&str>>> {
        let rows = sheet.rows.iter();
        rows.map(|row| row.cells.iter().map(Option::as_deref).collect())
            .collect()
    }

    #[test]
    fn objects_are_read_in_the_order_they_were_written() {
        let sheet = read(
            "[{\"z\": 1, \"a\": \"x\"},\n {\"a\": null, \"b\": true, \"z\": -9223372036854775808},\n\n {\"l\": [1, {\"k\": \"]}\"}], \"f\": 1.50, \"g\": 12345678901234567890123, \"f\": 1e2}]",
        )
        .unwrap();
        assert_eq!(sheet.columns, ["z", "a", "b", "l", "f", "g"]);
        assert_eq!(
            cells(&sheet),
            [
                vec![Some("1"), Some("x"), None, None, None, None],
                vec![
                    Some("-9223372036854775808"),
                    None,
                    Some("true"),
                    None,
                    None,
                    None
                ],
                vec![
                    None,
                    None,
                    None,
                    Some("[1, {\"k\": \"]}\"}]"),
                    Some("1e2"),
                    Some("12345678901234567890123")
                ],
            ]
        );
        let lines: Vec<usize> = sheet.rows.iter().map(|row| row.line).collect();
        assert_eq!(lines, [1, 2, 4]);
        // As it is written, digit by digit.
        assert_eq!(cells(&read("{\"a\": 1.10}").unwrap()), [[Some("1.10")]]);
        assert!(read("[]").unwrap().rows.is_empty());
    }

    #[test]
    fn an_object_in_each_line_is_read_with_its_line() {
        let sheet = read("{\"a\": 1}\n\n{\"a\": 2,\n \"b\": 3}\n{\"b\": \"x\\ny\"}\n").unwrap();
        assert_eq!(sheet.columns, ["a", "b"]);
        let lines: Vec<usize> = sheet.rows.iter().map(|row| row.line).collect();
        assert_eq!(lines, [1, 3, 5]);
    }

    #[test]
    fn what_makes_no_sense_is_told_with_its_line() {
        for (text, line, words) in [
            ("[{\"a\": 1},\n{\"a\": }]", Some(2), "falta um valor"),
            ("[1, 2]", Some(1), "precisa ser um objeto"),
            ("[{\"a\": 1}", Some(1), "termina antes"),
            ("{\"a\": 1}\n{\"a\"", Some(2), "termina antes"),
            ("{\"a\": \"x", Some(1), "termina antes"),
            ("{\"a\": [1, {", Some(1), "termina antes"),
            ("  \n", None, "vazio"),
            ("\"x\"", Some(1), "precisa ser um objeto"),
            ("nome,idade", Some(1), "precisa ser um objeto"),
            ("[{\"a\": 1}\n{\"a\": 2}]", Some(2), "falta ,"),
            ("[{\"a\": 1}]\n[]", Some(2), "depois da lista"),
            ("{\"a\" 1}", Some(1), "falta :"),
            ("{a: 1}", Some(1), "falta um nome"),
            ("{\"a\": 01}", Some(1), "falta um valor"),
            ("{\"a\": \"\\x\"}", Some(1), "não é válido"),
            ("{\"a\": [1,]}", Some(1), "não é válido"),
            ("{\"a\": 1,}", Some(1), "falta um nome"),
        ] {
            let err = read(text).unwrap_err();
            assert!(err.message.contains(words), "{text}: {err}");
            assert_eq!(err.line, line, "{text}");
        }
    }

    #[test]
    fn what_makes_no_sense_is_told_in_english() {
        use crate::i18n::{with, Language};
        with(Language::English, || {
            for (text, said) in [
                (
                    "[{\"a\": 1},\n{\"a\": }]",
                    "Line 2: this is not JSON: missing a value.",
                ),
                (
                    "[1, 2]",
                    "Line 1: each item has to be an object, like {\"name\": \"Ana\"}.",
                ),
                ("[{\"a\": 1}", "Line 1: the file ends too early."),
                ("  \n", "The file is empty."),
                (
                    "[{\"a\": 1}\n{\"a\": 2}]",
                    "Line 2: this is not JSON: missing ,",
                ),
                (
                    "[{\"a\": 1}]\n[]",
                    "Line 2: there is something more after the list.",
                ),
                (
                    "{a: 1}",
                    "Line 1: this is not JSON: missing a key in quotes.",
                ),
                (
                    "{\"a\": \"\\x\"}",
                    "Line 1: there is a string that is not valid JSON.",
                ),
                (
                    "{\"a\": [1,]}",
                    "Line 1: there is a value that is not valid JSON.",
                ),
            ] {
                assert_eq!(read(text).unwrap_err().to_string(), said, "{text}");
            }
        });
    }

    #[test]
    fn values_far_inside_others_and_many_keys_are_read() {
        let deep = |n: usize| format!("{{\"a\": {}{}}}", "[".repeat(n), "]".repeat(n));
        for levels in [100, 100_000] {
            let sheet = read(&deep(levels)).unwrap();
            let cell = sheet.rows[0].cells[0].as_ref().unwrap();
            assert_eq!(cell.len(), 2 * levels);
        }
        // Wide files are read in a moment.
        let wide: Vec<String> = (0..60_000).map(|n| format!("\"c{n}\": {n}")).collect();
        let start = std::time::Instant::now();
        assert_eq!(
            read(&format!("{{{}}}", wide.join(",")))
                .unwrap()
                .columns
                .len(),
            60_000
        );
        assert!(start.elapsed().as_secs() < 5);
    }

    #[test]
    fn what_is_written_is_read_back_the_same() {
        let text = |text: &str| Some(DataType::Text(text.to_string()));
        let rows = [
            vec![
                Some(DataType::Integer(i64::MIN)),
                text("\"a\"\n\\ ção 😀"),
                None,
            ],
            vec![None, text(""), Some(DataType::Boolean(false))],
        ];
        let columns = ["id", "no\"me", "id"].map(String::from);
        let mut writer = Writer::new(Vec::new(), &columns).unwrap();
        for row in &rows {
            writer.row(row.iter().map(Option::as_ref)).unwrap();
        }
        let out = String::from_utf8(writer.finish().unwrap()).unwrap();
        let sheet = read(&out).unwrap();
        assert_eq!(sheet.columns, ["id", "no\"me", "id_2"]);
        for (row, sheet) in rows.iter().zip(&sheet.rows) {
            let cells = row
                .iter()
                .map(|value| value.as_ref().map(DataType::get_value));
            assert_eq!(sheet.cells, cells.collect::<Vec<_>>());
        }
        assert_eq!(out.lines().count(), 4, "one object in each line");
        let none = Writer::new(Vec::new(), &columns).unwrap().finish().unwrap();
        assert_eq!(none, b"[]\n");
    }
}
