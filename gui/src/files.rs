//! Choosing a file with the system's own dialog.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{exchange::export::Format, explain::io_message, format::thousands};

pub const EXTENSION: &str = "ferrous";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// A database that exists.
    Open,
    /// Where a new database goes.
    Create,
    /// A file to take data from.
    Import,
    /// Where data goes.
    Export(Format),
    /// Where a copy of the database goes.
    Copy,
    /// A file to be the value of a cell.
    Load,
    /// Where the value of a cell goes.
    Save,
}

/// Asks the person for a file. `None` when they give up. Starts in a folder,
/// or with a name for what is to be written.
pub type Picker = Arc<dyn Fn(Pick, Option<&Path>) -> Option<PathBuf> + Send + Sync>;

/// The dialog of the system.
pub fn system_picker() -> Picker {
    Arc::new(|pick, start| {
        let mut dialog = rfd::FileDialog::new();
        dialog = match pick {
            Pick::Open | Pick::Create | Pick::Copy => {
                let name = tr!("Bancos do FerrousDB", "FerrousDB databases");
                dialog.add_filter(name, &[EXTENSION])
            }
            Pick::Import => dialog.add_filter(tr!("Dados", "Data"), &DATA),
            Pick::Export(format) => dialog.add_filter(format.name(), &[format.extension()]),
            Pick::Load | Pick::Save => dialog,
        };
        dialog = dialog.add_filter(tr!("Todos os arquivos", "All files"), &["*"]);
        match pick {
            Pick::Open | Pick::Import | Pick::Load => {
                if let Some(folder) = start {
                    dialog = dialog.set_directory(folder);
                }
            }
            Pick::Create | Pick::Export(_) | Pick::Copy | Pick::Save => {
                if let Some(folder) = start.and_then(Path::parent) {
                    dialog = dialog.set_directory(folder);
                }
                if let Some(name) = start.and_then(Path::file_name) {
                    dialog = dialog.set_file_name(name.to_string_lossy());
                }
            }
        }
        match pick {
            Pick::Open => (dialog.set_title(tr!("Abrir banco", "Open database"))).pick_file(),
            Pick::Create => (dialog.set_title(tr!("Novo banco", "New database"))).save_file(),
            Pick::Import => dialog.set_title(tr!("Importar", "Import")).pick_file(),
            Pick::Export(_) => dialog.set_title(tr!("Exportar", "Export")).save_file(),
            Pick::Copy => {
                let title = tr!("Salvar cópia do banco", "Save a copy of the database");
                dialog.set_title(title).save_file()
            }
            Pick::Load => {
                let title = tr!("Carregar na célula", "Load into the cell");
                dialog.set_title(title).pick_file()
            }
            Pick::Save => {
                let title = tr!("Salvar os bytes da célula", "Save the bytes of the cell");
                dialog.set_title(title).save_file()
            }
        }
    })
}

/// `path` with an extension, when it has none.
pub fn with_extension(mut path: PathBuf, extension: &str) -> PathBuf {
    if path.extension().is_none() {
        path.set_extension(extension);
    }
    path
}

/// What data can be taken from.
pub const DATA: [&str; 7] = ["csv", "tsv", "txt", "json", "jsonl", "ndjson", "sql"];

/// The extension of a file, in small letters.
pub fn extension(path: &Path) -> String {
    let extension = path.extension().unwrap_or_default();
    extension.to_string_lossy().to_lowercase()
}

/// The name of a file without its extension.
pub fn stem(path: &Path) -> String {
    let stem = path.file_stem().unwrap_or_default();
    stem.to_string_lossy().trim().to_string()
}

/// What is in a file, unless it has more than `most` bytes.
pub fn read(path: &Path, most: u64) -> Result<Vec<u8>, String> {
    let metadata = fs::metadata(path).map_err(|err| io_message(&err))?;
    if !metadata.is_file() {
        // Reading a pipe or a device could wait forever.
        return Err(tr!(
            "Isto não é um arquivo comum.",
            "This is not a regular file."
        )
        .to_string());
    }
    if metadata.len() > most {
        let megabytes = |bytes: u64| thousands((bytes >> 20) as usize);
        let (size, most) = (megabytes(metadata.len()), megabytes(most));
        return Err(tr!(
            format!("O arquivo tem {size} MB, e dá para ler até {most} MB."),
            format!("The file has {size} MB, and at most {most} MB can be read.")
        ));
    }
    fs::read(path).map_err(|err| io_message(&err))
}

/// The day of a moment in seconds since 1970, as in `2026-11-29`.
pub fn date(seconds: u64) -> String {
    // Days since the first of March of the year 0, in a calendar whose years
    // end in February.
    let days = seconds / 86_400 + 719_468;
    let (era, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The name of a file, as the window shows it.
pub fn name(path: &Path) -> String {
    let name = path.file_name().unwrap_or(path.as_os_str());
    name.to_string_lossy().into_owned()
}

/// The folder of a file, with the home folder written as `~`.
pub fn folder(path: &Path, home: Option<&Path>) -> String {
    let parent = path.parent().unwrap_or(Path::new(""));
    match home.and_then(|home| parent.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => Path::new("~").join(rest).to_string_lossy().into_owned(),
        None => parent.to_string_lossy().into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_without_extension_gets_the_usual_one() {
        assert_eq!(
            with_extension("/a/loja".into(), EXTENSION),
            Path::new("/a/loja.ferrous")
        );
        let named = with_extension("/a/loja.db".into(), "csv");
        assert_eq!(named, Path::new("/a/loja.db"));
        assert_eq!(extension(Path::new("/a/Loja.CSV")), "csv");
        assert_eq!(extension(Path::new("/a/loja")), "");
        assert_eq!(stem(Path::new("/a/minha loja.csv")), "minha loja");
    }

    #[test]
    fn days_are_told_from_seconds() {
        for (seconds, day) in [
            (0, "1970-01-01"),
            (951_782_400, "2000-02-29"),
            (951_868_800, "2000-03-01"),
            (1_795_958_399, "2026-11-29"),
            (4_107_542_399, "2100-02-28"),
            (4_107_542_400, "2100-03-01"),
        ] {
            assert_eq!(date(seconds), day);
        }
    }

    #[test]
    fn only_files_that_fit_are_read() {
        let folder = std::env::temp_dir();
        let path = folder.join(format!("ferrous-gui-read-{}", std::process::id()));
        fs::write(&path, vec![b'x'; 3 << 20]).unwrap();
        assert_eq!(read(&path, 4 << 20).unwrap().len(), 3 << 20);
        assert!(read(&path, 2 << 20).unwrap_err().contains("3 MB"));
        assert!(read(&folder, 9).unwrap_err().contains("comum"));
        fs::remove_file(&path).unwrap();
        assert!(read(&path, 9).unwrap_err().contains("não existe"));
    }

    #[test]
    fn what_cannot_be_read_is_told_in_english() {
        use crate::i18n::{with, Language};
        let folder = std::env::temp_dir();
        let path = folder.join(format!("ferrous-gui-read-en-{}", std::process::id()));
        fs::write(&path, vec![b'x'; 3 << 20]).unwrap();
        with(Language::English, || {
            assert_eq!(
                read(&path, 2 << 20).unwrap_err(),
                "The file has 3 MB, and at most 2 MB can be read."
            );
            assert_eq!(read(&folder, 9).unwrap_err(), "This is not a regular file.");
        });
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn the_home_folder_is_shortened() {
        let home = Some(Path::new("/home/ana"));
        assert_eq!(
            folder(Path::new("/home/ana/dados/a.ferrous"), home),
            format!("~{}dados", std::path::MAIN_SEPARATOR)
        );
        assert_eq!(folder(Path::new("/home/ana/a.ferrous"), home), "~");
        assert_eq!(
            folder(Path::new("/home/anabela/a.ferrous"), home),
            "/home/anabela"
        );
        assert_eq!(folder(Path::new("/srv/a.ferrous"), None), "/srv");
        assert_eq!(name(Path::new("/srv/a.ferrous")), "a.ferrous");
    }
}
