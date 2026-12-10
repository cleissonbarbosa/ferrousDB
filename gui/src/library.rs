//! The queries a person saved, and the ones that were run, of each database.

use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::store;

/// Runs kept of each database.
const MOST_RUNS: usize = 300;
/// Longest text kept of a run, in bytes.
const LONGEST: usize = 20_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Library {
    shelves: Vec<Shelf>,
    /// What was done here and is not in the file yet. It is done again to what
    /// the file has by then: another window may have written it.
    #[serde(skip)]
    changes: Vec<Change>,
    #[serde(skip)]
    changed: bool,
    /// Databases whose queries are kept only in this window, and never
    /// written: those whose file is encrypted.
    #[serde(skip)]
    only_here: HashSet<PathBuf>,
}

/// Something done to what there is of one database.
#[derive(Debug, Clone)]
struct Change {
    path: PathBuf,
    what: What,
}

#[derive(Debug, Clone)]
enum What {
    Keep(SavedQuery),
    Rename { old: String, new: String },
    Forget(String),
    Note(Run),
    ForgetRuns,
}

/// What there is of one database.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Shelf {
    path: PathBuf,
    pub saved: Vec<SavedQuery>,
    /// The last one comes first.
    pub runs: Vec<Run>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedQuery {
    pub name: String,
    pub sql: String,
}

/// Something that was run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub sql: String,
    /// Seconds since 1970.
    pub when: u64,
    pub milliseconds: u64,
    /// What it gave, in few words.
    pub outcome: String,
    pub failed: bool,
}

impl Library {
    /// Reads the library. When it cannot be read, it is empty.
    pub fn load(path: &Path) -> Library {
        match store::read(path) {
            Ok(Some(library)) => library,
            Ok(None) | Err(_) => Library::default(),
        }
    }

    /// Writes what was done since this was last called, and takes what other
    /// windows wrote.
    pub fn save(&mut self, path: &Path) -> io::Result<()> {
        let mut all = self.shelves.clone();
        store::update(path, |file: Option<Library>| {
            // What the file has of a database kept only here stays as it is.
            let mut untouched = Vec::new();
            if let Some(file) = file {
                let not_kept = file
                    .shelves
                    .iter()
                    .filter(|shelf| !self.is_kept(&shelf.path));
                untouched = not_kept.cloned().collect();
                all = self.with(file);
            }
            let mut kept = all.clone();
            kept.retain(|shelf| self.is_kept(&shelf.path));
            kept.extend(untouched);
            Library {
                shelves: kept,
                ..Default::default()
            }
        })?;
        self.shelves = all;
        self.changes.clear();
        Ok(())
    }

    /// Takes what other windows wrote, without writing.
    pub fn refresh(&mut self, path: &Path) {
        if let Ok(Some(file)) = store::read(path) {
            self.shelves = self.with(file);
        }
    }

    /// What the file has, with what was done here.
    fn with(&self, file: Library) -> Vec<Shelf> {
        let mut shelves = file.shelves;
        shelves.retain(|shelf| self.is_kept(&shelf.path));
        for change in self.changes.iter().filter(|one| self.is_kept(&one.path)) {
            apply(&mut shelves, change);
        }
        let only_here = self
            .shelves
            .iter()
            .filter(|shelf| !self.is_kept(&shelf.path));
        shelves.extend(only_here.cloned());
        shelves
    }

    /// Keeps the queries of the database at `path` only in this window, from
    /// now on: they are never written. What there was of it stays.
    pub fn keep_only_here(&mut self, path: &Path) {
        self.only_here.insert(path.to_path_buf());
    }

    /// Whether what there is of the database at `path` is written.
    fn is_kept(&self, path: &Path) -> bool {
        is_unicode(path) && !self.only_here.contains(path)
    }

    pub fn shelf(&self, path: &Path) -> Option<&Shelf> {
        self.shelves.iter().find(|shelf| shelf.path == path)
    }

    pub fn saved(&self, path: &Path) -> &[SavedQuery] {
        self.shelf(path).map_or(&[], |shelf| &shelf.saved)
    }

    pub fn runs(&self, path: &Path) -> &[Run] {
        self.shelf(path).map_or(&[], |shelf| &shelf.runs)
    }

    pub fn find(&self, path: &Path, name: &str) -> Option<&SavedQuery> {
        self.saved(path).iter().find(|query| query.name == name)
    }

    /// Whether it changed since this was asked last.
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    fn change(&mut self, path: &Path, what: What) {
        let change = Change {
            path: path.to_path_buf(),
            what,
        };
        apply(&mut self.shelves, &change);
        self.changes.push(change);
        self.changed = true;
    }

    /// Keeps a query under a name, in the place of the one that had it.
    pub fn keep(&mut self, path: &Path, name: &str, sql: &str) {
        let (name, sql) = (name.to_string(), sql.to_string());
        self.change(path, What::Keep(SavedQuery { name, sql }));
    }

    /// Gives a query another name, unless something else has it.
    pub fn rename(&mut self, path: &Path, name: &str, new: &str) {
        let (old, new) = (name.to_string(), new.to_string());
        self.change(path, What::Rename { old, new });
    }

    pub fn forget(&mut self, path: &Path, name: &str) {
        self.change(path, What::Forget(name.to_string()));
    }

    /// Notes something that was run. Running the same again only brings it to
    /// the top.
    pub fn note(&mut self, path: &Path, run: Run) {
        if run.sql.len() <= LONGEST && !run.sql.trim().is_empty() {
            self.change(path, What::Note(run));
        }
    }

    pub fn forget_runs(&mut self, path: &Path) {
        self.change(path, What::ForgetRuns);
    }
}

/// A path that is not Unicode cannot be written in JSON.
fn is_unicode(path: &Path) -> bool {
    path.to_str().is_some()
}

fn apply(shelves: &mut Vec<Shelf>, change: &Change) {
    let at = match shelves.iter().position(|shelf| shelf.path == change.path) {
        Some(at) => at,
        None => {
            shelves.push(Shelf {
                path: change.path.clone(),
                ..Default::default()
            });
            shelves.len() - 1
        }
    };
    let Shelf { saved, runs, .. } = &mut shelves[at];
    match &change.what {
        What::Keep(query) => {
            saved.retain(|old| old.name != query.name);
            saved.push(query.clone());
        }
        What::Rename { old, new } => {
            let taken = saved.iter().any(|query| &query.name == new);
            let query = saved.iter_mut().find(|query| &query.name == old);
            if let Some(query) = query.filter(|_| !taken) {
                query.name.clone_from(new);
            }
        }
        What::Forget(name) => saved.retain(|query| &query.name != name),
        What::Note(run) => {
            runs.retain(|old| old.sql != run.sql);
            runs.insert(0, run.clone());
            runs.truncate(MOST_RUNS);
        }
        What::ForgetRuns => runs.clear(),
    }
    saved.sort_by_key(|query| (query.name.to_lowercase(), query.name.clone()));
}

/// Seconds since 1970.
pub fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| since.as_secs())
}

/// Where the library is, beside the settings.
pub fn beside(settings: &Path) -> PathBuf {
    settings.with_file_name("consultas.json")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn run(sql: &str, when: u64) -> Run {
        Run {
            sql: sql.to_string(),
            when,
            milliseconds: 3,
            outcome: "2 linhas".to_string(),
            failed: false,
        }
    }

    const A: &str = "/dados/a.ferrous";
    const B: &str = "/dados/b.ferrous";

    #[test]
    fn queries_are_kept_by_name_for_each_database() {
        let (a, b) = (Path::new(A), Path::new(B));
        let mut library = Library::default();
        library.keep(a, "Zeta", "SELECT 1");
        library.keep(a, "ação", "SELECT 2");
        library.keep(b, "Zeta", "SELECT 3");
        library.keep(a, "Zeta", "SELECT 4");
        let names = |path| -> Vec<&str> {
            let saved = library.saved(path).iter();
            saved.map(|query| query.name.as_str()).collect()
        };
        assert_eq!(names(a), ["ação", "Zeta"]);
        assert_eq!(library.find(a, "Zeta").unwrap().sql, "SELECT 4");
        assert_eq!(library.find(b, "Zeta").unwrap().sql, "SELECT 3");
        library.rename(a, "Zeta", "Alfa");
        assert!(library.find(a, "Zeta").is_none());
        assert_eq!(library.saved(a)[0].name, "Alfa");
        library.forget(a, "Alfa");
        assert_eq!(library.saved(a).len(), 1);
        assert_eq!(library.saved(b).len(), 1);
    }

    #[test]
    fn runs_come_last_first_and_once() {
        let a = Path::new(A);
        let mut library = Library::default();
        for (at, sql) in ["um", "dois", "um", "  "].into_iter().enumerate() {
            library.note(a, run(sql, at as u64));
        }
        let sql: Vec<&str> = library.runs(a).iter().map(|run| run.sql.as_str()).collect();
        assert_eq!(sql, ["um", "dois"]);
        assert_eq!(library.runs(a)[0].when, 2);
        library.note(a, run(&"x".repeat(LONGEST + 1), 9));
        assert_eq!(library.runs(a).len(), 2, "too long to be kept");
        for at in 0..MOST_RUNS + 20 {
            library.note(a, run(&format!("SELECT {at}"), at as u64));
        }
        assert_eq!(library.runs(a).len(), MOST_RUNS);
        library.forget_runs(a);
        assert!(library.runs(a).is_empty());
        assert!(library.runs(Path::new(B)).is_empty());
    }

    #[test]
    fn the_library_comes_back_as_it_was_saved() {
        let folder = std::env::temp_dir().join(format!("ferrous-gui-lib-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let path = beside(&folder.join("gui.json"));
        assert!(Library::load(&path).shelves.is_empty());
        let mut library = Library::default();
        library.keep(Path::new(A), "Vendas", "SELECT 'é'\n-- fim");
        library.note(Path::new(A), run("SELECT 1", 7));
        assert!(library.take_changed() && !library.take_changed());
        library.save(&path).unwrap();
        assert_eq!(Library::load(&path).shelves, library.shelves);
        fs::write(&path, "{ isto nao").unwrap();
        assert!(Library::load(&path).shelves.is_empty());
        assert!(folder.join("consultas.json.invalido").exists());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn two_windows_do_not_lose_what_the_other_one_kept() {
        let folder = std::env::temp_dir().join(format!("ferrous-gui-two-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let path = beside(&folder.join("gui.json"));
        let (a, b) = (Path::new(A), Path::new(B));
        let (mut one, mut two) = (Library::load(&path), Library::load(&path));
        one.keep(a, "Vendas", "SELECT 1");
        one.note(a, run("SELECT 1", 7));
        one.save(&path).unwrap();
        two.keep(b, "Compras", "SELECT 2");
        two.save(&path).unwrap();
        one.keep(a, "Outra", "SELECT 3");
        one.save(&path).unwrap();
        for library in [&one, &Library::load(&path)] {
            assert_eq!(library.saved(a).len(), 2);
            assert_eq!(library.runs(a).len(), 1);
            assert_eq!(library.saved(b).len(), 1);
        }

        // One closes a database and the other one opens it.
        two.refresh(&path);
        assert!(two.find(a, "Outra").is_some());
        two.rename(a, "Outra", "Nova");
        two.forget(a, "Vendas");
        two.forget_runs(a);
        two.save(&path).unwrap();
        one.note(b, run("SELECT 4", 8));
        one.save(&path).unwrap();
        let names: Vec<&str> = one.saved(a).iter().map(|one| one.name.as_str()).collect();
        assert_eq!(names, ["Nova"]);
        assert!(one.runs(a).is_empty() && one.runs(b).len() == 1);

        // What could not be written is written the next time.
        fs::rename(&path, folder.join("longe")).unwrap();
        fs::create_dir(&path).unwrap();
        one.keep(a, "Tarde", "SELECT 5");
        assert!(one.save(&path).is_err());
        fs::remove_dir(&path).unwrap();
        fs::rename(folder.join("longe"), &path).unwrap();
        two.keep(b, "Cedo", "SELECT 6");
        two.save(&path).unwrap();
        one.save(&path).unwrap();
        let now = Library::load(&path);
        assert!(now.find(a, "Tarde").is_some() && now.find(b, "Cedo").is_some());
        // The file went away, and so did not what is in the window.
        fs::remove_file(&path).unwrap();
        one.note(a, run("SELECT 7", 9));
        one.save(&path).unwrap();
        assert!(Library::load(&path).find(b, "Cedo").is_some());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn what_is_kept_only_here_is_never_written() {
        let folder = std::env::temp_dir().join(format!("ferrous-gui-here-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let path = beside(&folder.join("gui.json"));
        let (a, b) = (Path::new(A), Path::new(B));
        // What the file had of it before stays as it was.
        let mut before = Library::default();
        before.keep(a, "Antes", "SELECT 0");
        before.save(&path).unwrap();

        let mut library = Library::load(&path);
        library.keep_only_here(a);
        library.keep(a, "Cofre", "SELECT 'segredo'");
        library.note(a, run("SELECT 'outro segredo'", 7));
        library.note(b, run("SELECT 1", 8));
        library.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("segredo"), "{text}");
        assert_eq!(Library::load(&path).saved(a), before.saved(a));
        assert_eq!(Library::load(&path).runs(b).len(), 1);
        // In the window it is all there, and stays after taking the file again.
        library.refresh(&path);
        assert!(library.find(a, "Cofre").is_some() && library.find(a, "Antes").is_some());
        assert_eq!(library.runs(a).len(), 1);
        assert_eq!(
            library
                .shelves
                .iter()
                .filter(|shelf| shelf.path == a)
                .count(),
            1
        );
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn a_name_is_never_taken_from_another_query() {
        let a = Path::new(A);
        let mut library = Library::default();
        library.keep(a, "um", "SELECT 1");
        library.keep(a, "dois", "SELECT 2");
        library.rename(a, "um", "dois");
        assert_eq!(library.find(a, "um").unwrap().sql, "SELECT 1");
        assert_eq!(library.find(a, "dois").unwrap().sql, "SELECT 2");
    }
}
