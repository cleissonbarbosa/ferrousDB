//! The letters of a file, whatever they were written with.

use super::BadFile;

/// How the letters of a file are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf16,
    /// The one of older programs of Windows.
    Windows,
}

impl Encoding {
    pub fn name(self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF-8",
            Encoding::Utf16 => "UTF-16",
            Encoding::Windows => "Windows-1252",
        }
    }
}

/// The text of a file. What is not UTF-8 nor says that it is UTF-16 is taken
/// for what older programs write, in which any bytes mean something; unless
/// most of it is UTF-8, and then it is damaged.
pub fn decode(bytes: Vec<u8>) -> Result<(String, Encoding), BadFile> {
    let bytes = match bytes.as_slice() {
        [0xff, 0xfe, rest @ ..] => {
            return Ok((utf16(rest, u16::from_le_bytes), Encoding::Utf16));
        }
        [0xfe, 0xff, rest @ ..] => {
            return Ok((utf16(rest, u16::from_be_bytes), Encoding::Utf16));
        }
        [0xef, 0xbb, 0xbf, rest @ ..] => rest.to_vec(),
        _ => bytes,
    };
    let bytes = match String::from_utf8(bytes) {
        Ok(text) => return Ok((text, Encoding::Utf8)),
        Err(err) => err.into_bytes(),
    };
    if bytes.contains(&0) {
        return Err(BadFile {
            line: None,
            message: tr!(
                "Isto não é um arquivo de texto.",
                "This is not a text file."
            )
            .to_string(),
        });
    }
    let (mut letters, mut invalid, mut first) = (0, 0, None);
    let mut at = 0;
    for chunk in bytes.utf8_chunks() {
        letters += chunk.valid().chars().filter(|c| !c.is_ascii()).count();
        at += chunk.valid().len();
        if !chunk.invalid().is_empty() {
            invalid += 1;
            first.get_or_insert(at);
        }
        at += chunk.invalid().len();
    }
    if letters > invalid {
        let before = &bytes[..first.unwrap_or(0)];
        let line = 1 + before.iter().filter(|byte| **byte == b'\n').count();
        return Err(BadFile::at(
            line,
            tr!(
                "o arquivo é UTF-8, mas tem aqui um byte que não é letra nenhuma.",
                "the file is UTF-8, but it has a byte here that is not a letter."
            ),
        ));
    }
    let text = bytes.into_iter().map(windows).collect();
    Ok((text, Encoding::Windows))
}

fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> String {
    let units: Vec<u16> = (bytes.as_chunks().0.iter())
        .map(|pair| unit(*pair))
        .collect();
    String::from_utf16_lossy(&units)
}

/// What a byte is in Windows-1252.
fn windows(byte: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž',
        '\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}',
        'ž', 'Ÿ',
    ];
    match byte {
        0x80..=0x9f => HIGH[usize::from(byte - 0x80)],
        byte => char::from(byte),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_are_read_however_they_were_written() {
        let read = |bytes: &[u8]| decode(bytes.to_vec()).unwrap();
        assert_eq!(read("ação €".as_bytes()), ("ação €".into(), Encoding::Utf8));
        assert_eq!(read(b"\xef\xbb\xbfa"), ("a".into(), Encoding::Utf8));
        assert_eq!(
            read(b"a\xe7\xe3o \x80 \x93x\x94"),
            ("ação € “x”".into(), Encoding::Windows)
        );
        assert_eq!(read(b"\xff\xfea\0\xe7\0"), ("aç".into(), Encoding::Utf16));
        assert_eq!(read(b"\xfe\xff\0a\0\xe7"), ("aç".into(), Encoding::Utf16));
        assert_eq!(read(b""), (String::new(), Encoding::Utf8));
    }

    /// Reading it in another way would change every accent.
    #[test]
    fn a_damaged_file_is_not_taken_for_an_older_one() {
        let mut bytes = "ação\nmais ação\n".as_bytes().to_vec();
        bytes.push(0xff);
        assert_eq!(decode(bytes).unwrap_err().line, Some(3));
        let image = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        assert!(decode(image)
            .unwrap_err()
            .message
            .contains("não é um arquivo de texto"));
    }
}
