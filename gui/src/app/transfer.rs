//! Taking data from other files and giving it to them, away from the screen.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

use egui::Context;
use ferrous_db::{FerrousDB, Integrity};

use super::{
    check::CheckState,
    export::{ExportState, Request, Source},
    import::ImportState,
    script::ScriptState,
    session,
    table_tab::TableTab,
    work::{Queued, Work},
    App, Command, Content, Dialog, Session, NOTICE,
};
use crate::{
    editor::statements::line_of,
    engine::{self, Script, Statement},
    exchange::{
        export::{self, Format},
        import::{self, ImportError},
    },
    explain::io_message,
    files::{self, Pick},
    format::count,
    job::Job,
};

/// Work that only reads the database.
pub(super) enum Transfer {
    Export(Box<Request>, PathBuf),
    Copy(PathBuf),
    Check,
}

/// What it gave.
pub(super) enum Done {
    Exported {
        path: PathBuf,
        rows: Result<usize, String>,
    },
    Copied {
        path: PathBuf,
        result: Result<(), String>,
    },
    Checked(Integrity, Duration),
}

/// Why rows or statements are not taken now.
fn waiting() -> &'static str {
    tr!(
        "Há alterações não gravadas na grade. Grave ou descarte antes de continuar.",
        "There are unsaved changes in the grid. Save or discard them before going on."
    )
}

impl App {
    /// Asks for a file to take rows or statements from.
    pub(super) fn ask_import(&mut self, ctx: &Context) {
        self.pick(ctx, Pick::Import, None);
    }

    /// Shows what is in a file, to be taken.
    pub(super) fn begin_import(&mut self, ctx: &Context, path: &Path) {
        let Some(session) = &self.session else {
            let told = tr!(
                "Abra um banco antes de importar.",
                "Open a database before importing."
            );
            return self.tell(told, true);
        };
        let offered = session.current_table().map(String::from);
        let dialog = match files::extension(path).as_str() {
            "sql" => Dialog::Script(Box::new(ScriptState::read(ctx, path))),
            _ => Dialog::Import(Box::new(ImportState::read(ctx, path, offered))),
        };
        self.ask(ctx, dialog);
    }

    /// Takes the rows as they were asked for.
    pub(super) fn import(&mut self, ctx: &Context, mut state: Box<ImportState>) {
        if self.work.is_some() {
            self.queued.push_back(Queued::Import(state));
            return;
        }
        let Some(session) = &mut self.session else {
            return;
        };
        let Some((sheet, plan)) = state.request() else {
            return;
        };
        if !session.changed_tables().is_empty() {
            state.error = Some(waiting().to_string());
            return self.ask(ctx, Dialog::Import(state));
        }
        let Some(mut db) = session.take_db() else {
            return;
        };
        let job = Job::start(ctx, move || {
            let result = engine::import(&mut db, &sheet, &plan);
            (db, result)
        });
        self.work = Some(Work::Import { state, job });
        self.poll(ctx);
    }

    pub(super) fn imported(
        &mut self,
        ctx: &Context,
        db: FerrousDB,
        result: Result<usize, ImportError>,
        mut state: Box<ImportState>,
    ) {
        let Some(session) = &mut self.session else {
            return;
        };
        session.give_back(db, true);
        match result {
            Ok(rows) => {
                let table = state.request().map(|(_, plan)| match plan.target {
                    import::Target::New(name) => name.trim().to_string(),
                    import::Target::Table(name) => name,
                });
                let table = table.unwrap_or_default();
                session.open_table(&table);
                self.tell(&imported(rows, &table), false);
            }
            Err(error) => {
                state.error = Some(tr!(
                    format!("Nada foi importado. {error}"),
                    format!("Nothing was imported. {error}")
                ));
                self.quit_when_done = false;
                self.later(ctx, Dialog::Import(state));
            }
        }
    }

    /// Runs a file of SQL.
    pub(super) fn run_file(&mut self, ctx: &Context, mut state: Box<ScriptState>) {
        if self.work.is_some() {
            self.queued.push_back(Queued::RunFile(state));
            return;
        }
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(loaded) = state.loaded.clone() else {
            return;
        };
        if !session.changed_tables().is_empty() {
            state.error = Some(waiting().to_string());
            return self.ask(ctx, Dialog::Script(state));
        }
        let Some(mut db) = session.take_db() else {
            return;
        };
        let job = Job::start(ctx, move || {
            let start = Instant::now();
            let statements = (loaded.statements.iter())
                .map(|range| Statement {
                    start: range.start,
                    sql: loaded.text[range.clone()].to_string(),
                })
                .collect();
            let script = engine::run_script(&mut db, statements, true);
            (db, script, start.elapsed())
        });
        self.work = Some(Work::RunFile { state, job });
        self.poll(ctx);
    }

    pub(super) fn file_ran(
        &mut self,
        ctx: &Context,
        db: FerrousDB,
        script: &Script,
        took: Duration,
        mut state: Box<ScriptState>,
    ) {
        let Some(session) = &mut self.session else {
            return;
        };
        session.give_back(db, true);
        if script.is_fine() {
            let name = files::name(&state.path);
            return self.tell(&ran(&name, script.steps.len(), took), false);
        }
        let failed = script.steps.iter().find_map(|step| {
            let failure = step.result.as_ref().err()?;
            let text = state
                .loaded
                .as_ref()
                .map(|loaded| Arc::clone(&loaded.text))?;
            let at = failure
                .at
                .as_ref()
                .map_or(step.statement.start, |at| at.start);
            let line = line_of(&text, at);
            let message = &failure.message;
            Some(tr!(
                format!("Linha {line}: {message}"),
                format!("Line {line}: {message}")
            ))
        });
        let told: Vec<String> = failed.into_iter().chain(script.note.clone()).collect();
        state.error = Some(told.join(" "));
        self.quit_when_done = false;
        self.later(ctx, Dialog::Script(state));
    }

    /// Opens a file of SQL in an editor.
    pub(super) fn edit_file(&mut self, state: &ScriptState) {
        if let (Some(session), Some(loaded)) = (&mut self.session, &state.loaded) {
            session.open_query(&loaded.text);
        }
    }

    /// Asks how something is to be written: the table called `table`, or what
    /// the active tab shows.
    pub(super) fn ask_export(&mut self, ctx: &Context, table: Option<&str>) {
        let source = match table {
            Some(table) => self.table_source(table),
            None => self.shown_source(),
        };
        if let Some(source) = source {
            let state = ExportState::new(source, self.settings.export);
            self.ask(ctx, Dialog::Export(Box::new(state)));
        }
    }

    pub(super) fn ask_export_database(&mut self, ctx: &Context) {
        let Some(session) = &self.session else {
            return;
        };
        let source = Source::Database {
            name: files::stem(&session.path),
            tables: session.tables.len(),
            rows: session.tables.iter().map(|table| table.rows).sum(),
        };
        let state = ExportState::new(source, self.settings.export);
        self.ask(ctx, Dialog::Export(Box::new(state)));
    }

    fn table_source(&self, name: &str) -> Option<Source> {
        let session = self.session.as_ref()?;
        let is_view = session.is_view(name);
        // How it is arranged, if it is being looked at.
        let tab = session.active_tab().and_then(|tab| match &tab.content {
            Content::Table(table) if table.name == name => Some(table),
            _ => None,
        });
        // What is shown of a view, unless it has to be read again.
        let is_read = |table: &TableTab| !table.is_unread() && table.view_error().is_none();
        let shown = tab.filter(|table| is_view && is_read(table));
        let own = shown.zip(session.db.as_ref());
        let own = own.map(|(table, db)| table.rows_db(db));
        let rows = match &own {
            Some(own) => own.tables.get(name).map(|table| table.rows.len()),
            None => {
                let info = session.tables.iter().find(|table| table.name == name);
                info.map(|info| info.rows)
            }
        };
        if rows.is_none() && !is_view {
            return None;
        }
        Some(Source::Table {
            name: name.to_string(),
            rows,
            is_view,
            own,
            view: tab
                .filter(|table| !is_view || is_read(table))
                .and_then(|table| table.view()),
            of: session.db.as_ref().map_or_else(Weak::new, Arc::downgrade),
            pending: (session.tabs.iter())
                .map(|tab| match &tab.content {
                    Content::Table(table) if table.name == name => table.change_count(),
                    _ => 0,
                })
                .sum(),
        })
    }

    fn shown_source(&self) -> Option<Source> {
        let session = self.session.as_ref()?;
        if let Some(Content::Query(query)) = session.active_tab().map(|tab| &tab.content) {
            let (columns, rows) = query.rows()?.share();
            return Some(Source::Result { columns, rows });
        }
        let name = session.current_table().or_else(|| session.current_view());
        self.table_source(name?)
    }

    /// Whether there is something to export.
    pub(super) fn can_export(&self) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        match session.active_tab().map(|tab| &tab.content) {
            Some(Content::Query(query)) => query.rows().is_some(),
            _ => session.current_table().is_some() || session.current_view().is_some(),
        }
    }

    /// Asks where what was asked for goes.
    pub(super) fn choose_export(&mut self, ctx: &Context, state: &ExportState) {
        let request = state.request();
        // What a database is written in says nothing about the next table.
        let kept = self.settings.export.format;
        self.settings.export = request.options;
        if matches!(request.source, Source::Database { .. }) {
            self.settings.export.format = kept;
        }
        let format = request.options.format;
        let name = format!("{}.{}", request.source.stem(), format.extension());
        self.exporting = Some(Box::new(request));
        self.pick(ctx, Pick::Export(format), Some(&name));
    }

    /// Asks where a copy of the database goes.
    pub(super) fn ask_copy(&mut self, ctx: &Context) {
        let Some(session) = &self.session else {
            return;
        };
        let today = files::date(crate::library::now());
        let name = format!(
            "{}-{today}.{}",
            files::stem(&session.path),
            files::EXTENSION
        );
        self.pick(ctx, Pick::Copy, Some(&name));
    }

    /// Does what waited for a file to be chosen.
    pub(super) fn picked(&mut self, ctx: &Context, pick: Pick, path: PathBuf) {
        match pick {
            Pick::Import => self.begin_import(ctx, &path),
            Pick::Copy => {
                let whole = files::with_extension(path.clone(), files::EXTENSION);
                self.unless_there(ctx, &path, Transfer::Copy(whole));
            }
            Pick::Export(format) => {
                if let Some(request) = self.exporting.take() {
                    let whole = files::with_extension(path.clone(), format.extension());
                    self.unless_there(ctx, &path, Transfer::Export(request, whole));
                }
            }
            Pick::Load => self.load_bytes(&path),
            Pick::Save => self.save_bytes(&path),
            Pick::Open | Pick::Create => {}
        }
    }

    /// Does it, after asking about a file that the person did not see: the
    /// system asked about the name without the extension.
    fn unless_there(&mut self, ctx: &Context, picked: &Path, transfer: Transfer) {
        let path = match &transfer {
            Transfer::Export(_, path) | Transfer::Copy(path) => path,
            Transfer::Check => return self.transfer(ctx, transfer),
        };
        if path != picked && path.symlink_metadata().is_ok() {
            self.ask(ctx, Dialog::Replace(Box::new(transfer)));
        } else {
            self.transfer(ctx, transfer);
        }
    }

    pub(super) fn transfer(&mut self, ctx: &Context, transfer: Transfer) {
        if self.work.is_some() {
            self.queued.push_back(Queued::Transfer(transfer));
            return;
        }
        let Some(session) = &self.session else {
            return;
        };
        let Some(db) = session.db.clone() else {
            return;
        };
        if let Transfer::Export(_, path) | Transfer::Copy(path) = &transfer {
            if is_of_database(path, &session.path) {
                let told = tr!(
                    "Este é um arquivo do banco que está aberto. Escolha outro nome.",
                    "This is a file of the open database. Choose another name."
                );
                return self.tell(told, true);
            }
        }
        if let Transfer::Export(request, path) = &transfer {
            // The rows that were shown are known by their places.
            if let Source::Table {
                view: Some(_),
                of,
                own: None,
                ..
            } = &request.source
            {
                let now = Arc::downgrade(&db);
                if request.only_view && !Weak::ptr_eq(of, &now) {
                    let name = files::name(path);
                    self.quit_when_done = false;
                    let told = tr!(
                        format!(
                            "{name} não foi escrito. As linhas mudaram depois do pedido: exporte de novo."
                        ),
                        format!(
                            "{name} was not written. The rows changed after the request: export again."
                        )
                    );
                    return self.tell(&told, true);
                }
            }
        }
        let what = match &transfer {
            Transfer::Export(_, path) => {
                let name = files::name(path);
                tr!(format!("Exportando {name}"), format!("Exporting {name}"))
            }
            Transfer::Copy(path) => {
                let name = files::name(path);
                tr!(
                    format!("Copiando para {name}"),
                    format!("Copying to {name}")
                )
            }
            Transfer::Check => tr!("Verificando o banco", "Checking the database").to_string(),
        };
        let job = Job::start(ctx, move || match transfer {
            Transfer::Export(request, path) => {
                let rows = write(&db, &request, &path).map_err(|err| match err.kind() {
                    // Said here, and not by the system.
                    std::io::ErrorKind::Other => err.to_string(),
                    _ => io_message(&err),
                });
                Done::Exported { path, rows }
            }
            Transfer::Copy(path) => {
                let result = engine::save_copy(&db, &path);
                Done::Copied { path, result }
            }
            Transfer::Check => {
                let start = Instant::now();
                let found = db.check_integrity();
                Done::Checked(found, start.elapsed())
            }
        });
        self.work = Some(Work::Transfer { what, job });
        self.poll(ctx);
    }

    pub(super) fn transferred(&mut self, ctx: &Context, done: Done) {
        let failed = match &done {
            Done::Exported { rows, .. } => rows.is_err(),
            Done::Copied { result, .. } => result.is_err(),
            Done::Checked(found, _) => !found.problems.is_empty(),
        };
        // What went wrong is to be seen.
        self.quit_when_done &= !failed;
        match done {
            Done::Exported { path, rows } => {
                let name = files::name(&path);
                match rows {
                    Ok(rows) => self.tell_too(&exported(rows, &name), false),
                    Err(error) => {
                        let told = tr!(
                            format!("{name} não foi escrito. {error}"),
                            format!("{name} was not written. {error}")
                        );
                        self.tell_too(&told, true);
                    }
                }
            }
            Done::Copied { path, result } => match result {
                Ok(()) => {
                    let path = path.display();
                    let told = tr!(
                        format!("Cópia salva em {path}."),
                        format!("Copy saved to {path}.")
                    );
                    self.tell_too(&told, false);
                }
                Err(error) => {
                    let told = tr!(
                        format!("A cópia não foi feita. {error}"),
                        format!("The copy was not made. {error}")
                    );
                    self.tell_too(&told, true);
                }
            },
            Done::Checked(found, took) => {
                let state = CheckState::new(found, took);
                self.later(ctx, Dialog::Check(Box::new(state)));
            }
        }
    }

    /// Shows where a problem is.
    pub(super) fn go_to_problem(&mut self, state: &CheckState, at: usize) {
        let Some(problem) = state.found.problems.get(at) else {
            return;
        };
        let (Some(session), Some(table)) = (&mut self.session, &problem.table) else {
            return;
        };
        let Some(&row) = problem.rows.first() else {
            return session.open_structure(table);
        };
        session.open_table(table);
        if let Some((tab, db)) = session.active_table() {
            let is_it =
                |column: &crate::grid::Column| Some(&column.name) == problem.column.as_ref();
            let column = tab.columns.iter().position(is_it);
            let table = db.tables.get(&tab.name);
            if let Some(row) = table.and_then(|table| table.rows.get(row)) {
                let id = crate::pending::RowId::Stored(row.id);
                tab.go_to(&db, id, column.unwrap_or(0));
            }
        }
    }

    /// Tells something without taking the place of an error that was not seen
    /// yet.
    fn tell_too(&mut self, text: &str, error: bool) {
        let before = self.notice.as_ref().filter(|notice| notice.error);
        let fresh = before.filter(|notice| notice.since.elapsed() < NOTICE);
        match fresh.map(|notice| notice.text.clone()) {
            Some(before) => self.tell(&format!("{before} {text}"), true),
            None => self.tell(text, error),
        }
    }

    /// Shows a dialog when none is open.
    fn later(&mut self, ctx: &Context, dialog: Dialog) {
        if self.dialog.is_none() {
            self.ask(ctx, dialog);
        } else {
            self.next_dialogs.push_back(dialog);
        }
    }

    /// Whether a file that was dropped on the window is one to take data from.
    pub(super) fn is_data(path: &Path) -> bool {
        let extension = files::extension(path);
        ["csv", "tsv", "txt", "json", "jsonl", "ndjson", "sql"].contains(&extension.as_str())
    }

    pub(super) fn run_transfer(&mut self, ctx: &Context, command: Command) {
        match command {
            Command::Import => self.ask_import(ctx),
            Command::Export => {
                let table = self.session.as_ref().and_then(Session::current_table);
                match table.map(String::from) {
                    Some(table) => self.ask_export(ctx, Some(&table)),
                    None => self.ask_export(ctx, None),
                }
            }
            Command::ExportDatabase => self.ask_export_database(ctx),
            Command::SaveCopy => self.ask_copy(ctx),
            Command::Check => self.transfer(ctx, Transfer::Check),
            _ => {}
        }
    }
}

/// Tells how many rows were taken, and into which table.
fn imported(rows: usize, table: &str) -> String {
    tr!(
        format!(
            "{} em {table}.",
            count(rows, "linha importada", "linhas importadas")
        ),
        format!(
            "{} into {table}.",
            count(rows, "row imported", "rows imported")
        )
    )
}

/// Tells how many statements of a file were run, and how long it took.
fn ran(name: &str, statements: usize, took: Duration) -> String {
    let took = crate::format::duration(took);
    tr!(
        format!(
            "{name}: {} em {took}.",
            count(statements, "comando executado", "comandos executados")
        ),
        format!(
            "{name}: {} in {took}.",
            count(statements, "statement run", "statements run")
        )
    )
}

/// Tells how many rows were written, and to which file.
fn exported(rows: usize, name: &str) -> String {
    tr!(
        format!(
            "{} para {name}.",
            count(rows, "linha exportada", "linhas exportadas")
        ),
        format!(
            "{} to {name}.",
            count(rows, "row exported", "rows exported")
        )
    )
}

/// Whether a file is the one of the open database, or one of those beside it
/// that it needs.
pub(super) fn is_of_database(path: &Path, database: &Path) -> bool {
    if session::same_file(path, database) {
        return true;
    }
    let (Some(name), Some(of)) = (path.file_name(), database.file_name()) else {
        return false;
    };
    let folder = |path: &Path| path.parent().map(Path::to_path_buf).unwrap_or_default();
    let (name, of) = (name.to_string_lossy(), of.to_string_lossy());
    let beside = [
        format!("{of}.lock"),
        format!("{of}.tmp"),
        format!("ferrousdb-{of}.log"),
        "ferrousdb.log".to_string(),
    ];
    session::same_file(&folder(path), &folder(database)) && beside.contains(&name.into_owned())
}

fn write(db: &FerrousDB, request: &Request, path: &Path) -> std::io::Result<usize> {
    let options = request.options;
    export::write_file(path, |out| match &request.source {
        Source::Table {
            name,
            view,
            own,
            is_view,
            ..
        } => {
            let view = view.as_ref().filter(|_| request.only_view);
            let view = view.map(|view| view.as_slice());
            match own {
                Some(own) => export::table(out, own, name, view, options),
                None if *is_view => {
                    let natural = engine::Arrangement::default();
                    let (own, _) =
                        engine::read_view(db, name, &natural).map_err(std::io::Error::other)?;
                    export::table(out, &own, name, None, options)
                }
                None => export::table(out, db, name, view, options),
            }
        }
        Source::Result { columns, rows } => export::result(out, columns, rows, options),
        Source::Database { .. } => {
            let options = export::Options {
                format: Format::Sql,
                ..options
            };
            export::database(out, db, options)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{with, Language::English};

    #[test]
    fn what_was_moved_is_told_in_each_language() {
        let took = Duration::from_millis(3);
        assert_eq!(imported(2, "clientes"), "2 linhas importadas em clientes.");
        assert_eq!(ran("a.sql", 1, took), "a.sql: 1 comando executado em 3 ms.");
        assert_eq!(exported(1, "a.csv"), "1 linha exportada para a.csv.");
        with(English, || {
            assert_eq!(imported(1, "clientes"), "1 row imported into clientes.");
            assert_eq!(ran("a.sql", 2, took), "a.sql: 2 statements run in 3 ms.");
            assert_eq!(exported(1_000, "a.csv"), "1,000 rows exported to a.csv.");
            assert!(waiting().starts_with("There are unsaved changes"));
        });
    }
}
