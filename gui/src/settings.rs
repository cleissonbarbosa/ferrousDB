//! What the window remembers between one use and the next.

use std::{
    collections::BTreeMap,
    env, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{exchange::export, i18n::Language, store};

const FILE: &str = "gui.json";
const MAX_RECENT: usize = 40;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeChoice {
    pub fn preference(self) -> egui::ThemePreference {
        match self {
            ThemeChoice::System => egui::ThemePreference::System,
            ThemeChoice::Light => egui::ThemePreference::Light,
            ThemeChoice::Dark => egui::ThemePreference::Dark,
        }
    }
}

/// The language of the window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LanguageChoice {
    #[serde(rename = "pt")]
    Portuguese,
    #[serde(rename = "en")]
    English,
    /// The one the system asks for. Also what a language this version does
    /// not know is read as, which serde wants last.
    #[default]
    #[serde(rename = "system", other)]
    System,
}

impl LanguageChoice {
    /// The language the window is in, when the system asks for `system`.
    pub fn language(self, system: Language) -> Language {
        match self {
            LanguageChoice::System => system,
            LanguageChoice::Portuguese => Language::Portuguese,
            LanguageChoice::English => Language::English,
        }
    }
}

/// Size of the window, in points of the screen.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowSize {
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

/// A tab that was open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SavedTab {
    Table(String),
    Query {
        name: String,
        text: String,
        /// The name of the saved query it is.
        #[serde(default)]
        saved: Option<String>,
    },
    /// The structure of a table.
    Structure(String),
    Diagram,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recent {
    pub path: PathBuf,
    #[serde(default)]
    pub tabs: Vec<SavedTab>,
    #[serde(default)]
    pub active: usize,
    /// Where the tables are in the diagram.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub diagram: BTreeMap<String, (i32, i32)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: ThemeChoice,
    pub language: LanguageChoice,
    pub zoom: f32,
    pub sidebar: bool,
    /// Whether statements run together are kept all or not at all.
    pub together: bool,
    /// How data was last exported.
    pub export: export::Options,
    pub window: Option<WindowSize>,
    pub recent: Vec<Recent>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: ThemeChoice::System,
            language: LanguageChoice::System,
            zoom: 1.0,
            sidebar: true,
            together: true,
            export: export::Options::default(),
            window: None,
            recent: Vec::new(),
        }
    }
}

impl Settings {
    /// Reads the settings. When they cannot be read, they are the usual ones.
    pub fn load(path: &Path) -> Settings {
        let mut settings = match store::read(path) {
            Ok(Some(settings)) => settings,
            Ok(None) | Err(_) => Settings::default(),
        };
        settings.zoom = settings.zoom.clamp(0.5, 3.0);
        settings
    }

    /// Writes the settings. Only what is not as in `base`, what the file had
    /// when this window last saw it: another window may have written the rest.
    /// Takes the databases the other one opened.
    pub fn save(&mut self, base: &Settings, path: &Path) -> io::Result<()> {
        let mut recent = Vec::new();
        store::update(path, |file: Option<Settings>| {
            let mut all = match &file {
                Some(file) => self.merged(base, file),
                None => self.clone(),
            };
            recent.clone_from(&all.recent);
            // A path that is not Unicode cannot be written in JSON.
            all.recent.retain(|recent| recent.path.to_str().is_some());
            all
        })?;
        self.recent = recent;
        Ok(())
    }

    /// Takes the databases that other windows opened, without writing.
    pub fn refresh(&mut self, base: &mut Settings, path: &Path) {
        if let Ok(Some(file)) = store::read(path) {
            self.recent = self.merged_recent(base, &file);
            base.recent = file.recent;
        }
    }

    fn merged(&self, base: &Settings, file: &Settings) -> Settings {
        fn newest<T: Clone + PartialEq>(ours: &T, base: &T, file: &T) -> T {
            if ours == base { file } else { ours }.clone()
        }
        Settings {
            theme: newest(&self.theme, &base.theme, &file.theme),
            language: newest(&self.language, &base.language, &file.language),
            zoom: newest(&self.zoom, &base.zoom, &file.zoom),
            sidebar: newest(&self.sidebar, &base.sidebar, &file.sidebar),
            together: newest(&self.together, &base.together, &file.together),
            export: newest(&self.export, &base.export, &file.export),
            window: newest(&self.window, &base.window, &file.window),
            recent: self.merged_recent(base, file),
        }
    }

    /// The databases of the file, with what was done to them here.
    fn merged_recent(&self, base: &Settings, file: &Settings) -> Vec<Recent> {
        let first = |list: &[Recent]| list.first().map(|recent| recent.path.clone());
        let opened = first(&self.recent).filter(|path| Some(path) != first(&base.recent).as_ref());

        let mut recent = file.recent.clone();
        // What was taken out here and is still as it was.
        recent.retain(|one| {
            let here = find(&self.recent, &one.path).is_some();
            here || find(&base.recent, &one.path) != Some(one)
        });
        for one in self.recent.iter().rev() {
            let is_opened = opened.as_ref() == Some(&one.path);
            let is_same = find(&base.recent, &one.path) == Some(one);
            if is_same && !is_opened && one.path.to_str().is_some() {
                continue;
            }
            match recent.iter().position(|old| old.path == one.path) {
                Some(at) if !is_opened => recent[at] = one.clone(),
                at => {
                    at.map(|at| recent.remove(at));
                    recent.insert(0, one.clone());
                }
            }
        }
        recent.truncate(MAX_RECENT);
        recent
    }

    /// Puts a database at the top of the recent ones and returns the tabs it
    /// had when it was last closed.
    pub fn opened(&mut self, path: &Path) -> Recent {
        let at = self.recent.iter().position(|recent| recent.path == path);
        let recent = match at {
            Some(at) => self.recent.remove(at),
            None => Recent {
                path: path.to_path_buf(),
                tabs: Vec::new(),
                active: 0,
                diagram: BTreeMap::new(),
            },
        };
        self.recent.insert(0, recent.clone());
        self.recent.truncate(MAX_RECENT);
        recent
    }

    /// Keeps the tabs of an open database.
    pub fn keep_tabs(&mut self, path: &Path, tabs: Vec<SavedTab>, active: usize) {
        if let Some(recent) = self.recent.iter_mut().find(|recent| recent.path == path) {
            recent.tabs = tabs;
            recent.active = active;
        }
    }

    /// Keeps where the tables of an open database are in the diagram.
    pub fn keep_diagram(&mut self, path: &Path, places: &BTreeMap<String, (i32, i32)>) {
        let recent = self.recent.iter_mut().find(|recent| recent.path == path);
        if let Some(recent) = recent.filter(|recent| recent.diagram != *places) {
            recent.diagram.clone_from(places);
        }
    }

    pub fn forget(&mut self, path: &Path) {
        self.recent.retain(|recent| recent.path != path);
    }
}

fn find<'a>(list: &'a [Recent], path: &Path) -> Option<&'a Recent> {
    list.iter().find(|recent| recent.path == path)
}

/// Where the settings of this person are, following the system's custom.
pub fn default_path() -> Option<PathBuf> {
    let folder = if cfg!(windows) {
        PathBuf::from(env::var_os("APPDATA")?).join("FerrousDB")
    } else if cfg!(target_os = "macos") {
        home()?.join("Library/Application Support/FerrousDB")
    } else {
        let config = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        match config {
            Some(config) => config.join("ferrousdb"),
            None => home()?.join(".config/ferrousdb"),
        }
    };
    Some(folder.join(FILE))
}

pub fn home() -> Option<PathBuf> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn folder(name: &str) -> PathBuf {
        let folder = env::temp_dir().join(format!("ferrous-gui-{name}-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[test]
    fn settings_come_back_as_they_were_saved() {
        let folder = folder("settings");
        let path = folder.join("nova").join(FILE);
        assert_eq!(Settings::load(&path), Settings::default());

        let mut settings = Settings {
            theme: ThemeChoice::Dark,
            language: LanguageChoice::English,
            zoom: 1.2,
            sidebar: false,
            together: false,
            export: export::Options {
                separator: ';',
                format: export::Format::Json,
                ..Default::default()
            },
            window: Some(WindowSize {
                width: 1000.0,
                height: 700.0,
                maximized: true,
            }),
            recent: Vec::new(),
        };
        settings.opened(Path::new("/dados/ação.ferrous"));
        let tabs = vec![
            SavedTab::Table("clientes".to_string()),
            SavedTab::Query {
                name: "Consulta 1".to_string(),
                text: "SELECT 'é'\nFROM t".to_string(),
                saved: Some("Vendas".to_string()),
            },
        ];
        settings.keep_tabs(Path::new("/dados/ação.ferrous"), tabs, 1);
        settings.save(&Settings::default(), &path).unwrap();
        assert_eq!(Settings::load(&path), settings);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_damaged_file_is_put_aside() {
        let folder = folder("damaged");
        let path = folder.join(FILE);
        fs::write(&path, "{ isto nao").unwrap();
        assert_eq!(Settings::load(&path), Settings::default());
        assert_eq!(
            fs::read_to_string(folder.join("gui.json.invalido")).unwrap(),
            "{ isto nao"
        );
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn fields_this_version_does_not_have_are_ignored() {
        let settings: Settings =
            serde_json::from_str(r#"{"theme":"light","futuro":[1,2]}"#).unwrap();
        assert_eq!(settings.theme, ThemeChoice::Light);
        assert!(settings.sidebar && settings.together);
        let tab: SavedTab =
            serde_json::from_str(r#"{"query":{"name":"Consulta 1","text":"x"}}"#).unwrap();
        assert!(matches!(tab, SavedTab::Query { saved: None, .. }));
    }

    #[test]
    fn the_language_follows_the_system_unless_chosen() {
        // A file written before there was a choice.
        let settings: Settings = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();
        assert_eq!(settings.language, LanguageChoice::System);
        for (text, choice) in [
            ("system", LanguageChoice::System),
            ("pt", LanguageChoice::Portuguese),
            ("en", LanguageChoice::English),
            // One this version does not know does not lose the rest.
            ("fr", LanguageChoice::System),
        ] {
            let json = format!(r#"{{"theme":"dark","language":"{text}"}}"#);
            let settings: Settings = serde_json::from_str(&json).unwrap();
            assert_eq!(
                (settings.theme, settings.language),
                (ThemeChoice::Dark, choice)
            );
        }
        let written = serde_json::to_string(&LanguageChoice::English).unwrap();
        assert_eq!(written, r#""en""#);

        let (pt, en) = (Language::Portuguese, Language::English);
        assert_eq!(LanguageChoice::System.language(en), en);
        assert_eq!(LanguageChoice::System.language(pt), pt);
        assert_eq!(LanguageChoice::Portuguese.language(en), pt);
        assert_eq!(LanguageChoice::English.language(pt), en);
    }

    #[test]
    fn the_last_opened_comes_first_and_once() {
        let mut settings = Settings::default();
        for name in ["/a", "/b", "/a"] {
            settings.opened(Path::new(name));
        }
        let paths: Vec<_> = settings.recent.iter().map(|r| r.path.clone()).collect();
        assert_eq!(paths, [Path::new("/a"), Path::new("/b")]);
        for n in 0..60 {
            settings.opened(Path::new(&format!("/{n}")));
        }
        assert_eq!(settings.recent.len(), MAX_RECENT);
        settings.forget(Path::new("/59"));
        assert_eq!(settings.recent[0].path, Path::new("/58"));
    }

    /// A window: its settings, and the file as it last saw it.
    struct Window {
        settings: Settings,
        base: Settings,
        path: PathBuf,
    }

    impl Window {
        fn new(path: &Path) -> Self {
            let settings = Settings::load(path);
            Window {
                base: settings.clone(),
                settings,
                path: path.to_path_buf(),
            }
        }

        fn save(&mut self) {
            self.settings.save(&self.base, &self.path).unwrap();
            self.base = self.settings.clone();
        }

        /// Opens a database and leaves a query in it.
        fn open(&mut self, database: &str, text: &str) {
            let database = Path::new(database);
            self.settings.refresh(&mut self.base, &self.path);
            self.settings.opened(database);
            let query = SavedTab::Query {
                name: "Consulta 1".to_string(),
                text: text.to_string(),
                saved: None,
            };
            self.settings.keep_tabs(database, vec![query], 0);
            self.save();
        }

        /// The databases, and what was left in each.
        fn recent(&self) -> Vec<(String, String)> {
            let recent = Settings::load(&self.path).recent.into_iter();
            let text = |tabs: &[SavedTab]| match tabs {
                [SavedTab::Query { text, .. }] => text.clone(),
                _ => String::new(),
            };
            recent
                .map(|one| (one.path.display().to_string(), text(&one.tabs)))
                .collect()
        }
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        (list.iter())
            .map(|(path, text)| (path.to_string(), text.to_string()))
            .collect()
    }

    #[test]
    fn two_windows_do_not_lose_what_the_other_one_kept() {
        let folder = folder("windows");
        let path = folder.join(FILE);
        let (mut a, mut b) = (Window::new(&path), Window::new(&path));
        a.open("/a", "de a");
        b.open("/b", "de b");
        assert_eq!(a.recent(), pairs(&[("/b", "de b"), ("/a", "de a")]));
        // The first one does not know of the other database, and goes on.
        a.open("/a", "de a de novo");
        let both = pairs(&[("/a", "de a de novo"), ("/b", "de b")]);
        assert_eq!(a.recent(), both);

        // Each one changes something else.
        a.settings.theme = ThemeChoice::Dark;
        a.save();
        b.settings.zoom = 1.5;
        b.settings.language = LanguageChoice::English;
        b.save();
        let both = Settings::load(&path);
        assert_eq!(
            (both.theme, both.zoom, both.language),
            (ThemeChoice::Dark, 1.5, LanguageChoice::English)
        );

        // What one forgets is gone, unless the other has changed it since.
        a.settings.forget(Path::new("/b"));
        a.save();
        assert_eq!(a.recent(), pairs(&[("/a", "de a de novo")]));
        b.settings.sidebar = false;
        b.save();
        assert_eq!(a.recent(), pairs(&[("/a", "de a de novo")]));
        b.open("/b", "outra vez");
        a.settings.forget(Path::new("/b"));
        a.settings.together = false;
        a.save();
        assert_eq!(a.recent()[0], pairs(&[("/b", "outra vez")])[0]);
        fs::remove_dir_all(folder).unwrap();
    }

    /// One window closes a database, and another one opens it.
    #[test]
    fn a_database_takes_its_tabs_to_another_window() {
        let folder = folder("passed");
        let path = folder.join(FILE);
        let (mut a, mut b) = (Window::new(&path), Window::new(&path));
        a.open("/a", "deixado");
        b.settings.refresh(&mut b.base, &b.path);
        let tabs = b.settings.opened(Path::new("/a")).tabs;
        assert!(matches!(&tabs[..], [SavedTab::Query { text, .. }] if text == "deixado"));
        // The file went away, and so did not what is in the window.
        fs::remove_file(&path).unwrap();
        b.save();
        assert_eq!(b.recent(), pairs(&[("/a", "deixado")]));
        fs::remove_dir_all(folder).unwrap();
    }
}
