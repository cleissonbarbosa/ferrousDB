//! Reading and writing CSV, as in RFC 4180 and with other separators.
//!
//! An empty field has no value; an empty text is written between quotes, so
//! what is written is read back the same.

use std::io::{self, Write};

use super::{column_names, BadFile, Sheet, SheetRow};

/// What can be between the fields, and what it is called in Portuguese and
/// in English. `separator_name` says it in the language of the window.
pub const SEPARATORS: [(char, &str, &str); 4] = [
    (',', "Vírgula", "Comma"),
    (';', "Ponto e vírgula", "Semicolon"),
    ('\t', "Tabulação", "Tab"),
    ('|', "Barra vertical", "Vertical bar"),
];

/// What a separator is called, in the language of the window. Empty for one
/// that is not in `SEPARATORS`.
pub fn separator_name(separator: char) -> &'static str {
    let found = SEPARATORS.iter().find(|one| one.0 == separator);
    found.map_or("", |&(_, portuguese, english)| tr!(portuguese, english))
}

/// Lines looked at to tell what separates the fields.
const SEEN: usize = 30;

/// What most likely separates the fields: what there is the same number of
/// in all the first lines, the more the better.
pub fn guess_separator(text: &str) -> char {
    let score = |separator: char| {
        let records = records(text, separator, SEEN).0;
        let counts: Vec<usize> = records.iter().map(|record| record.1.len()).collect();
        let first = counts.first().copied().unwrap_or(1);
        let alike = counts.iter().filter(|count| **count == first).count();
        (first > 1, alike * 100 / counts.len().max(1), first)
    };
    let mut best = SEPARATORS[0].0;
    for (separator, ..) in SEPARATORS {
        if score(separator) > score(best) {
            best = separator;
        }
    }
    best
}

/// The line it starts in and the fields.
type Record = (usize, Vec<Option<String>>);

/// Reads up to `most` records. The second says where a quote opens that is
/// never closed.
fn records(text: &str, separator: char, most: usize) -> (Vec<Record>, Option<usize>) {
    let mut records = Vec::new();
    let mut line = 1;
    let mut chars = text.chars().peekable();
    while chars.peek().is_some() && records.len() < most {
        let start = line;
        let mut fields = Vec::new();
        loop {
            let mut field = String::new();
            let mut quoted = false;
            if chars.peek() == Some(&'"') {
                quoted = true;
                let opened = line;
                chars.next();
                loop {
                    match chars.next() {
                        None => {
                            fields.push(Some(field));
                            records.push((start, fields));
                            return (records, Some(opened));
                        }
                        Some('"') if chars.peek() == Some(&'"') => {
                            chars.next();
                            field.push('"');
                        }
                        Some('"') => break,
                        Some(c) => {
                            line += usize::from(c == '\n');
                            field.push(c);
                        }
                    }
                }
            }
            // What follows the quotes, if anything, is part of the field.
            while let Some(&c) = chars.peek() {
                if c == separator || c == '\n' || c == '\r' {
                    break;
                }
                field.push(c);
                chars.next();
            }
            fields.push((quoted || !field.is_empty()).then_some(field));
            if chars.peek() == Some(&separator) {
                chars.next();
                continue;
            }
            if chars.peek() == Some(&'\r') {
                chars.next();
            }
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            line += 1;
            break;
        }
        records.push((start, fields));
    }
    (records, None)
}

/// Reads a file. With `header`, its first line has the names of the columns.
pub fn read(text: &str, separator: char, header: bool) -> Result<Sheet, BadFile> {
    let (mut records, open) = records(text, separator, usize::MAX);
    if let Some(line) = open {
        return Err(BadFile::at(
            line,
            tr!(
                "as aspas que abrem aqui não fecham.",
                "the quotes that open here are never closed."
            ),
        ));
    }
    let widest = records.iter().map(|record| record.1.len()).max();
    let Some(widest) = widest else {
        return Err(BadFile {
            line: None,
            message: tr!("O arquivo está vazio.", "The file is empty.").to_string(),
        });
    };
    if widest > 1 {
        // A blank line is not a row.
        records.retain(|(_, fields)| fields.len() > 1 || fields[0].is_some());
    }
    let width = match records.first() {
        Some((_, fields)) if header => fields.len(),
        _ => widest,
    };
    let mut records = records.into_iter();
    let names = match records.next() {
        Some((_, fields)) if header => fields.into_iter().map(Option::unwrap_or_default).collect(),
        Some(first) => {
            let rest: Vec<Record> = records.collect();
            records = std::iter::once(first)
                .chain(rest)
                .collect::<Vec<_>>()
                .into_iter();
            vec![String::new(); width]
        }
        None => Vec::new(),
    };
    let mut rows = Vec::with_capacity(records.len());
    for (line, mut cells) in records {
        // Empty fields at the end are often left by spreadsheets.
        while cells.len() > width && cells.last() == Some(&None) {
            cells.pop();
        }
        if cells.len() > width {
            let fields = cells.len();
            let message = tr!(
                format!("a linha tem {fields} campos, e o arquivo tem {width} colunas."),
                format!("the line has {fields} fields, and the file has {width} columns.")
            );
            return Err(BadFile::at(line, message));
        }
        cells.resize(width, None);
        rows.push(SheetRow { line, cells });
    }
    Ok(Sheet {
        columns: column_names(names),
        rows,
    })
}

/// How a file is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    pub separator: char,
    /// Whether the first line has the names of the columns.
    pub header: bool,
    /// Whether it starts with the mark that tells Excel that it is UTF-8.
    pub mark: bool,
}

pub struct Writer<W> {
    out: W,
    separator: char,
}

impl<W: Write> Writer<W> {
    pub fn new(mut out: W, style: Style) -> io::Result<Self> {
        if style.mark {
            out.write_all("\u{feff}".as_bytes())?;
        }
        Ok(Writer {
            out,
            separator: style.separator,
        })
    }

    pub fn row<'a>(&mut self, fields: impl Iterator<Item = Option<&'a str>>) -> io::Result<()> {
        for (at, field) in fields.enumerate() {
            if at > 0 {
                write!(self.out, "{}", self.separator)?;
            }
            let Some(field) = field else {
                continue;
            };
            let special = |c| c == self.separator || matches!(c, '"' | '\n' | '\r');
            let edge = |c: Option<char>| c.is_some_and(char::is_whitespace);
            let quoted = field.is_empty()
                || field.contains(special)
                || edge(field.chars().next())
                || edge(field.chars().next_back())
                || field.starts_with('\u{feff}');
            if quoted {
                write!(self.out, "\"{}\"", field.replace('"', "\"\""))?;
            } else {
                self.out.write_all(field.as_bytes())?;
            }
        }
        self.out.write_all(b"\r\n")
    }

    pub fn finish(mut self) -> io::Result<W> {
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
    fn fields_are_read_with_their_quotes_and_lines() {
        let text = "id,nome,nota\r\n1,\"Ana, a \"\"grande\"\"\",\"duas\nlinhas\"\r\n2,,\"\"\n\n3,x";
        let sheet = read(text, ',', true).unwrap();
        assert_eq!(sheet.columns, ["id", "nome", "nota"]);
        assert_eq!(
            cells(&sheet),
            [
                [Some("1"), Some("Ana, a \"grande\""), Some("duas\nlinhas")],
                [Some("2"), None, Some("")],
                [Some("3"), Some("x"), None],
            ]
        );
        let lines: Vec<usize> = sheet.rows.iter().map(|row| row.line).collect();
        assert_eq!(lines, [2, 4, 6]);
    }

    #[test]
    fn a_file_without_names_gives_them() {
        let sheet = read("1;a\n2;b;", ';', false).unwrap();
        assert_eq!(sheet.columns, ["coluna_1", "coluna_2", "coluna_3"]);
        assert_eq!(sheet.rows.len(), 2);
        let sheet = read("nome\nAna\n\nIvo\n", ',', true).unwrap();
        assert_eq!(cells(&sheet), [[Some("Ana")], [None], [Some("Ivo")]]);
    }

    #[test]
    fn what_makes_no_sense_is_told_with_its_line() {
        let err = read("a,b\n1,2\n1,2,3\n", ',', true).unwrap_err();
        assert_eq!(err.line, Some(3));
        let err = read("a,b\n1,\"x\n2,y\n", ',', true).unwrap_err();
        assert_eq!(err.line, Some(2));
        assert!(read("", ',', true).is_err());
        let only_names = read("a,b\n", ',', true).unwrap();
        assert!(only_names.rows.is_empty());
        // Empty fields that a spreadsheet leaves do no harm.
        assert!(read("a,b\n1,2,,\n", ',', true).is_ok());
    }

    #[test]
    fn what_makes_no_sense_is_told_in_english() {
        use crate::i18n::{with, Language};
        with(Language::English, || {
            let say = |text: &str| read(text, ',', true).unwrap_err().to_string();
            assert_eq!(
                say("a,b\n1,2\n1,2,3\n"),
                "Line 3: the line has 3 fields, and the file has 2 columns."
            );
            assert_eq!(
                say("a,b\n1,\"x\n2,y\n"),
                "Line 2: the quotes that open here are never closed."
            );
            assert_eq!(say(""), "The file is empty.");
            let names: Vec<&str> = SEPARATORS.iter().map(|one| separator_name(one.0)).collect();
            assert_eq!(names, ["Comma", "Semicolon", "Tab", "Vertical bar"]);
        });
        assert_eq!(separator_name(';'), "Ponto e vírgula");
        assert_eq!(separator_name('x'), "");
    }

    #[test]
    fn the_separator_is_told_from_the_first_lines() {
        for (text, separator) in [
            ("a,b,c\n1,2,3\n", ','),
            ("a;b\n\"1;5\";2,5\n3;4,5\n", ';'),
            ("a\tb\n1\t2\n", '\t'),
            ("a|b|c\n1|2|3\n", '|'),
            ("nome\nAna\n", ','),
            ("", ','),
            ("nome;nota\nAna;um, dois, três\nIvo;x\n", ';'),
        ] {
            assert_eq!(guess_separator(text), separator, "{text}");
        }
    }

    #[test]
    fn what_is_written_is_read_back_the_same() {
        let odd = [
            Some(""),
            None,
            Some("a,b;c|d\te"),
            Some("\"aspas\""),
            Some("duas\nlinhas\r\ne outra"),
            Some(" espaço "),
            Some("\u{feff}marca"),
            Some("ção 😀"),
            Some("="),
        ];
        for (separator, ..) in SEPARATORS {
            for mark in [false, true] {
                let style = Style {
                    separator,
                    header: true,
                    mark,
                };
                let mut writer = Writer::new(Vec::new(), style).unwrap();
                let names: Vec<String> = (0..odd.len()).map(|n| format!("c{n}")).collect();
                writer
                    .row(names.iter().map(|name| Some(name.as_str())))
                    .unwrap();
                writer.row(odd.into_iter()).unwrap();
                writer.row(odd.into_iter().rev()).unwrap();
                let bytes = writer.finish().unwrap();
                let (text, _) = super::super::text::decode(bytes).unwrap();
                let sheet = read(&text, separator, true).unwrap();
                assert_eq!(cells(&sheet)[0], odd);
                assert_eq!(guess_separator(&text), separator);
            }
        }
        // Other programs take the spaces at the ends away.
        let style = Style {
            separator: ',',
            header: false,
            mark: false,
        };
        let mut writer = Writer::new(Vec::new(), style).unwrap();
        let fields = [Some(" a"), Some("b "), Some("c d"), Some("")];
        writer.row(fields.into_iter()).unwrap();
        assert_eq!(writer.finish().unwrap(), b"\" a\",\"b \",c d,\"\"\r\n");
        // A column alone keeps the rows that have no value.
        let style = Style {
            separator: ',',
            header: true,
            mark: false,
        };
        let mut writer = Writer::new(Vec::new(), style).unwrap();
        for field in [Some("nome"), None, Some(""), Some("x"), None] {
            writer.row([field].into_iter()).unwrap();
        }
        let text = String::from_utf8(writer.finish().unwrap()).unwrap();
        let sheet = read(&text, ',', true).unwrap();
        assert_eq!(cells(&sheet), [[None], [Some("")], [Some("x")], [None]]);
    }
}
