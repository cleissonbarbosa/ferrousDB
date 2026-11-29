//! Choosing a file with the system's own dialog.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub const EXTENSION: &str = "ferrous";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// A database that exists.
    Open,
    /// Where a new database goes.
    Create,
}

/// Asks the person for a file. `None` when they give up.
pub type Picker = Arc<dyn Fn(Pick, Option<&Path>) -> Option<PathBuf> + Send + Sync>;

/// The dialog of the system.
pub fn system_picker() -> Picker {
    Arc::new(|pick, folder| {
        let mut dialog = rfd::FileDialog::new()
            .add_filter("Bancos do FerrousDB", &[EXTENSION])
            .add_filter("Todos os arquivos", &["*"]);
        if let Some(folder) = folder {
            dialog = dialog.set_directory(folder);
        }
        match pick {
            Pick::Open => dialog.set_title("Abrir banco").pick_file(),
            Pick::Create => dialog
                .set_title("Novo banco")
                .set_file_name(format!("banco.{EXTENSION}"))
                .save_file(),
        }
    })
}

/// `path` with the usual extension, when it has none.
pub fn with_extension(mut path: PathBuf) -> PathBuf {
    if path.extension().is_none() {
        path.set_extension(EXTENSION);
    }
    path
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
            with_extension("/a/loja".into()),
            Path::new("/a/loja.ferrous")
        );
        assert_eq!(with_extension("/a/loja.db".into()), Path::new("/a/loja.db"));
    }

    #[test]
    fn the_home_folder_is_shortened() {
        let home = Some(Path::new("/home/ana"));
        assert_eq!(
            folder(Path::new("/home/ana/dados/a.ferrous"), home),
            "~/dados"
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
