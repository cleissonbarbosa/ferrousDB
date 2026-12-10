//! What is done away from the screen: opening, writing and running.

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use egui::Context;
use ferrous_db::FerrousDB;

use super::{
    find::{self, Moment, Wanted},
    import::ImportState,
    script::ScriptState,
    session,
    transfer::{Done, Transfer},
    App, Content, Then,
};
use crate::{
    engine::{self, Answer, Arrangement, NotOpened, SaveError, Script, Statement, TableEdits},
    exchange::import::ImportError,
    files::{self, Pick},
    format::{count, count as plural},
    grid::{CellPos, RowSource as _},
    job::{Job, Poll},
    library::{self, Run},
    pending::Overlay,
    schema::Draft,
};

/// Work being done away from the screen.
pub(super) enum Work {
    Open {
        path: PathBuf,
        job: Job<Result<FerrousDB, NotOpened>>,
    },
    Save {
        /// The tabs whose changes are being written, and how many each has.
        tabs: Vec<(u64, usize)>,
        then: Option<Then>,
        job: Job<(FerrousDB, Result<(), SaveError>)>,
    },
    Run {
        tab: u64,
        request: Request,
        job: Job<Ran>,
    },
    /// Changing definitions.
    Define {
        change: Change,
        job: Job<(FerrousDB, Result<(), String>)>,
    },
    /// Writing to other files, or looking at everything.
    Transfer {
        /// As it is told in the status.
        what: String,
        job: Job<Done>,
    },
    /// Taking the rows of a file.
    Import {
        state: Box<ImportState>,
        job: Job<(FerrousDB, Result<usize, ImportError>)>,
    },
    /// Running a file of SQL.
    RunFile {
        state: Box<ScriptState>,
        job: Job<(FerrousDB, Script, Duration)>,
    },
    /// Sorting and filtering the rows of a tab.
    Arrange {
        tab: u64,
        arrangement: Arrangement,
        job: Job<Arranged>,
    },
    /// Looking for a text in the rows of a tab.
    Find {
        tab: u64,
        wanted: Wanted,
        moment: Moment,
        job: Job<Vec<CellPos>>,
    },
}

/// Rows that were arranged.
pub(super) struct Arranged {
    /// Those of a view, when they had to be read.
    pub own: Option<FerrousDB>,
    /// Their positions, or why they could not be arranged.
    pub rows: Result<Option<Vec<usize>>, String>,
}

impl Work {
    /// Whether it only reads, so the window goes on as usual meanwhile.
    pub fn only_reads(&self) -> bool {
        matches!(
            self,
            Work::Arrange { .. } | Work::Find { .. } | Work::Transfer { .. }
        )
    }
}

/// What was asked for while something else was being done, and waits for it.
pub(super) enum Queued {
    Save(Vec<u64>, Option<Then>),
    Run(u64, Request),
    /// The changes of a structure, as they were when they were asked for.
    Apply(u64, Box<Draft>, Option<Then>),
    Define(Change),
    Transfer(Transfer),
    Import(Box<ImportState>),
    RunFile(Box<ScriptState>),
    Then(Then),
}

/// A change to the definitions, as it was asked for.
pub(super) struct Change {
    /// The tab it comes from, if it comes from one.
    pub tab: Option<u64>,
    pub statements: Vec<String>,
    /// The name of the table before it and after it, when it is there.
    pub before: Option<String>,
    pub after: Option<String>,
    /// What is told when it is made.
    pub told: String,
    pub then: Option<Then>,
}

/// What is to be run, as it was when it was asked for.
#[derive(Clone)]
pub(super) struct Request {
    pub statements: Vec<Statement>,
    /// All of the text it was taken from.
    pub text: String,
    /// The part that is run.
    pub part: String,
}

/// What running a query gave.
pub(super) struct Ran {
    /// The database, when the statements could change it.
    db: Option<FerrousDB>,
    script: Script,
    took: Duration,
}

impl App {
    /// Takes the answers of what is being done away from the screen.
    pub(super) fn poll(&mut self, ctx: &Context) {
        // A file that is chosen waits for the question that is open.
        let picking = match self.dialog {
            None => self.picking.take(),
            Some(_) => None,
        };
        if let Some((pick, mut job)) = picking {
            match job.poll_now() {
                Poll::Running => self.picking = Some((pick, job)),
                Poll::Done(Some(path)) => match pick {
                    Pick::Create => {
                        let path = files::with_extension(path, files::EXTENSION);
                        self.leave(ctx, Then::Open(path, pick));
                    }
                    Pick::Open => self.leave(ctx, Then::Open(path, pick)),
                    Pick::Import | Pick::Export(_) | Pick::Copy | Pick::Load | Pick::Save => {
                        self.picked(ctx, pick, path)
                    }
                },
                Poll::Done(None) => {}
                Poll::Died => {
                    self.tell(
                        tr!(
                            "O sistema não conseguiu mostrar a janela de arquivos.",
                            "The system could not show the file dialog."
                        ),
                        true,
                    );
                }
            }
        }
        match self.work.take() {
            None => {}
            Some(Work::Open { path, mut job }) => match job.poll() {
                Poll::Running => self.work = Some(Work::Open { path, job }),
                Poll::Done(Ok(db)) => {
                    let new = !path.exists();
                    self.start_session(path, db);
                    if new {
                        self.tell(
                                tr!(
                                    "Banco novo. O arquivo é criado quando a primeira tabela for gravada.",
                                    "New database. The file is created when the first table is saved."
                                ),
                                false,
                            );
                    }
                }
                Poll::Done(Err(NotOpened::Encrypted)) => self.ask_key(ctx, path, None),
                Poll::Done(Err(NotOpened::WrongKey(error))) => {
                    self.ask_key(ctx, path, Some(error));
                }
                Poll::Done(Err(NotOpened::Said(error))) => {
                    let name = files::name(&path);
                    self.start.look_again();
                    let told = tr!(
                        format!("{name} não foi aberto. {error}"),
                        format!("{name} was not opened. {error}")
                    );
                    self.tell(&told, true);
                }
                Poll::Died => self.tell(
                    tr!(
                        "O banco não pôde ser aberto.",
                        "The database could not be opened."
                    ),
                    true,
                ),
            },
            Some(Work::Save {
                tabs,
                then,
                mut job,
            }) => match job.poll() {
                Poll::Running => self.work = Some(Work::Save { tabs, then, job }),
                Poll::Done((db, result)) => self.saved(ctx, db, result, tabs, then),
                Poll::Died => self.lost_database(),
            },
            Some(Work::Transfer { what, mut job }) => match job.poll() {
                Poll::Running => self.work = Some(Work::Transfer { what, job }),
                Poll::Done(done) => self.transferred(ctx, done),
                Poll::Died => {
                    self.quit_when_done = false;
                    let told = tr!(
                        format!("{what}: o motor parou."),
                        format!("{what}: the engine stopped.")
                    );
                    self.tell(&told, true);
                }
            },
            Some(Work::Import { state, mut job }) => match job.poll() {
                Poll::Running => self.work = Some(Work::Import { state, job }),
                Poll::Done((db, result)) => self.imported(ctx, db, result, state),
                Poll::Died => self.lost_database(),
            },
            Some(Work::RunFile { state, mut job }) => match job.poll() {
                Poll::Running => self.work = Some(Work::RunFile { state, job }),
                Poll::Done((db, script, took)) => self.file_ran(ctx, db, &script, took, state),
                Poll::Died => self.lost_database(),
            },
            Some(Work::Define { change, mut job }) => match job.poll() {
                Poll::Running => self.work = Some(Work::Define { change, job }),
                Poll::Done((db, result)) => {
                    let took = job.elapsed();
                    self.defined(ctx, db, result, change, took);
                }
                Poll::Died => self.lost_database(),
            },
            Some(Work::Arrange {
                tab,
                arrangement,
                mut job,
            }) => match job.poll() {
                Poll::Running => {
                    self.work = Some(Work::Arrange {
                        tab,
                        arrangement,
                        job,
                    });
                }
                Poll::Done(rows) => self.arranged(tab, arrangement, rows),
                Poll::Died => {
                    let error = tr!(
                        "As linhas não puderam ser organizadas.",
                        "The rows could not be arranged."
                    )
                    .to_string();
                    let rows = Arranged {
                        own: None,
                        rows: Err(error),
                    };
                    self.arranged(tab, arrangement, rows);
                }
            },
            Some(Work::Find {
                tab,
                wanted,
                moment,
                mut job,
            }) => match job.poll_now() {
                Poll::Running => {
                    self.work = Some(Work::Find {
                        tab,
                        wanted,
                        moment,
                        job,
                    });
                }
                Poll::Done(cells) => self.found(tab, wanted, moment, cells),
                Poll::Died => self.found(tab, wanted, moment, Vec::new()),
            },
            Some(Work::Run {
                tab,
                request,
                mut job,
            }) => match job.poll() {
                Poll::Running => self.work = Some(Work::Run { tab, request, job }),
                Poll::Done(ran) => self.ran(tab, request, ran),
                Poll::Died => self.lost_database(),
            },
        }
        // What is asked for in a dialog may be about the rows as they are.
        while self.work.is_none() && self.dialog.is_none() {
            match self.queued.pop_front() {
                Some(Queued::Save(tabs, then)) => self.save(ctx, tabs, then),
                Some(Queued::Run(tab, request)) => self.start_run(ctx, tab, request),
                Some(Queued::Apply(tab, draft, then)) => {
                    self.apply_queued(ctx, tab, &draft, then);
                }
                Some(Queued::Define(change)) => self.define(ctx, change),
                Some(Queued::Transfer(transfer)) => self.transfer(ctx, transfer),
                Some(Queued::Import(state)) => self.import(ctx, state),
                Some(Queued::RunFile(state)) => self.run_file(ctx, state),
                Some(Queued::Then(then)) => self.proceed(ctx, then),
                None => break,
            }
        }
        if self.work.is_none() && std::mem::take(&mut self.quit_when_done) {
            self.leave(ctx, Then::Quit);
        }
    }

    /// Sorts, filters and looks in the rows of the active table, if that has
    /// to be done.
    pub(super) fn read_rows(&mut self, ctx: &Context) {
        if self.work.is_some() {
            return;
        }
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(id) = session.active_tab().map(|tab| tab.id) else {
            return;
        };
        let all = session.db.clone();
        let Some((table, db)) = session.active_table() else {
            return;
        };
        if let Some(arrangement) = table.to_arrange(&db) {
            let (name, wanted) = (table.name.clone(), arrangement.clone());
            let view = all.filter(|_| table.is_unread());
            let job = Job::start(ctx, move || match view {
                None => Arranged {
                    own: None,
                    rows: engine::arrange(&db, &name, &wanted).map(Some),
                },
                Some(all) => match engine::read_view(&all, &name, &wanted) {
                    Ok((own, rows)) => Arranged {
                        own: Some(own),
                        rows,
                    },
                    Err(error) => Arranged {
                        own: None,
                        rows: Err(error),
                    },
                },
            });
            self.work = Some(Work::Arrange {
                tab: id,
                arrangement,
                job,
            });
            return self.poll(ctx);
        }
        let moment = table.moment();
        if table.find.is_due(moment) {
            let wanted = table.find.wanted.clone();
            let (name, columns) = (table.name.clone(), table.columns.clone());
            let (pending, view) = (table.pending.snapshot(), table.view());
            let what = wanted.clone();
            let job = Job::start(ctx, move || {
                let stored = engine::StoredRows {
                    columns: &columns,
                    rows: db.tables.get(&name).map_or(&[], |table| &table.rows),
                };
                let overlay = Overlay {
                    view: view.as_ref().map(|view| view.as_slice()),
                    ..Overlay::new(stored, &pending)
                };
                find::search(&overlay, &what)
            });
            self.work = Some(Work::Find {
                tab: id,
                wanted,
                moment,
                job,
            });
        }
    }

    fn arranged(&mut self, tab: u64, arrangement: Arrangement, arranged: Arranged) {
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(db) = session.db.clone() else {
            return;
        };
        if let Some(Content::Table(table)) = session.tab_mut(tab).map(|tab| &mut tab.content) {
            match (arranged.own, &arranged.rows) {
                (Some(own), _) => table.read(own),
                (None, Err(why)) if table.is_unread() => return table.not_read(why.clone()),
                _ => {}
            }
            let db = table.rows_db(&db);
            table.arranged(&db, arrangement, arranged.rows);
        }
    }

    fn found(&mut self, tab: u64, wanted: Wanted, moment: Moment, cells: Vec<CellPos>) {
        let tab = (self.session.as_mut()).and_then(|session| session.tab_mut(tab));
        if let Some(Content::Table(table)) = tab.map(|tab| &mut tab.content) {
            table.find.found(wanted, moment, cells);
        }
    }

    /// The thread that had the database ended without giving it back.
    fn lost_database(&mut self) {
        let away = (self.session.as_ref()).is_some_and(|session| session.db.is_none());
        if away {
            self.keep_tabs();
            self.session = None;
            self.start.look_again();
        }
        self.tell(
            tr!(
                "O motor parou de forma inesperada. Abra o banco de novo; o que já tinha sido gravado continua no arquivo.",
                "The engine stopped unexpectedly. Open the database again; what had already been saved is still in the file."
            ),
            true,
        );
    }

    /// Writes the changes of `tabs`, all of them or none.
    pub(super) fn save(&mut self, ctx: &Context, tabs: Vec<u64>, then: Option<Then>) {
        if self.work.is_some() {
            self.queued.push_back(Queued::Save(tabs, then));
            return;
        }
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(db) = session.db.clone() else {
            return;
        };
        // The definitions change after the rows, which are as the tables are
        // now.
        let is_structure = |id: &u64| session.structure_mut(*id).is_some();
        let (structures, tabs): (Vec<u64>, Vec<u64>) = tabs.into_iter().partition(is_structure);
        let then = match structures.is_empty() {
            true => then,
            false => Some(Then::Define(structures, then.map(Box::new))),
        };
        let mut tables: Vec<TableEdits> = Vec::new();
        let mut counts = Vec::new();
        for id in tabs {
            if let Some(Content::Table(table)) = session.tab_mut(id).map(|tab| &mut tab.content) {
                table.failed = None;
                let edits = table.pending.row_edits(&table.columns);
                if !edits.is_empty() {
                    counts.push((id, table.changes(&db).len()));
                    tables.push(TableEdits {
                        table: table.name.clone(),
                        edits,
                    });
                }
            }
        }
        drop(db);
        if tables.is_empty() {
            if let Some(then) = then {
                self.proceed(ctx, then);
            }
            return;
        }
        let Some(mut db) = session.take_db() else {
            return;
        };
        let job = Job::start(ctx, move || {
            let result = engine::save(&mut db, &tables);
            (db, result)
        });
        self.work = Some(Work::Save {
            tabs: counts,
            then,
            job,
        });
        self.poll(ctx);
    }

    fn saved(
        &mut self,
        ctx: &Context,
        db: FerrousDB,
        result: Result<(), SaveError>,
        tabs: Vec<(u64, usize)>,
        then: Option<Then>,
    ) {
        let Some(session) = &mut self.session else {
            return;
        };
        match result {
            Ok(()) => {
                for &(id, _) in &tabs {
                    if let Some(Content::Table(table)) =
                        session.tab_mut(id).map(|tab| &mut tab.content)
                    {
                        table.written();
                    }
                }
                session.give_back(db, false);
                let written: usize = tabs.iter().map(|(_, count)| count).sum();
                let text = format!(
                    "{}.",
                    count(
                        written,
                        tr!("alteração gravada", "change saved"),
                        tr!("alterações gravadas", "changes saved")
                    )
                );
                self.tell(&text, false);
                match then {
                    Some(then) => self.proceed(ctx, then),
                    None => {
                        if let Some(session) = &mut self.session {
                            session.focus_content();
                        }
                    }
                }
            }
            Err(error) => {
                session.give_back(db, false);
                // The tab the problem is in, or the first one.
                let is_it = |tab: &session::Tab| match &tab.content {
                    Content::Table(table) => Some(&table.name) == error.table.as_ref(),
                    _ => false,
                };
                let at_fault = session.tabs.iter().find(|tab| is_it(tab)).map(|tab| tab.id);
                let Some(id) = at_fault.or(tabs.first().map(|(id, _)| *id)) else {
                    return self.tell(&error.message, true);
                };
                if let Some(index) = session.position(id) {
                    session.activate(index);
                }
                if let Some(Content::Table(table)) = session.tab_mut(id).map(|tab| &mut tab.content)
                {
                    table.failed = Some(error);
                    table.show_failed = true;
                }
            }
        }
    }

    /// Makes the changes of a structure, and then what was asked for after
    /// them.
    pub(super) fn apply_structure(&mut self, ctx: &Context, tab: u64, then: Option<Then>) {
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(db) = session.db.clone() else {
            return;
        };
        let Some(structure) = session.structure_mut(tab) else {
            return;
        };
        structure.leave_field();
        structure.failed = None;
        if self.work.is_some() {
            // What is discarded or changed until then is not to be made.
            let draft = Box::new(structure.draft.clone());
            let is_it =
                |queued: &Queued| matches!(queued, Queued::Apply(other, ..) if *other == tab);
            self.queued.retain(|queued| !is_it(queued));
            self.queued.push_back(Queued::Apply(tab, draft, then));
            return;
        }
        let checked = structure.check(&db);
        drop(db);
        let is_wrong = checked.problem.is_some();
        let statements = checked.statements.clone();
        let count = checked.count;
        if is_wrong || structure.stale.is_some() {
            // The tab says what it is.
            if let Some(index) = session.position(tab) {
                session.activate(index);
            }
            return;
        }
        if statements.is_empty() {
            if let Some(then) = then {
                self.proceed(ctx, then);
            }
            return;
        }
        let before = structure.table().map(String::from);
        let after = structure.draft.name.clone();
        let told = match &before {
            None => tr!(
                format!("Tabela {after} criada."),
                format!("Table {after} created.")
            ),
            Some(_) => format!(
                "{}.",
                plural(
                    count,
                    tr!("mudança aplicada", "change applied"),
                    tr!("mudanças aplicadas", "changes applied")
                )
            ),
        };
        self.define(
            ctx,
            Change {
                tab: Some(tab),
                statements,
                before,
                after: Some(after),
                told,
                then,
            },
        );
    }

    /// Makes the changes of a structure that waited, if they are still the
    /// ones that were asked for.
    fn apply_queued(&mut self, ctx: &Context, tab: u64, draft: &Draft, then: Option<Then>) {
        let Some(session) = &mut self.session else {
            return;
        };
        match session.structure_mut(tab) {
            Some(structure) if structure.draft == *draft => self.apply_structure(ctx, tab, then),
            Some(structure) if structure.is_changed() => {
                let told = tr!(
                    "A edição mudou depois do pedido. Confira e aplique de novo.",
                    "The edit changed after it was asked for. Check it and apply it again."
                );
                self.not_defined(Some(tab), told);
            }
            // It was closed, or the changes were discarded.
            _ => {
                if let Some(then) = then {
                    self.proceed(ctx, then);
                }
            }
        }
    }

    /// Changes definitions, all that is asked for or nothing.
    pub(super) fn define(&mut self, ctx: &Context, change: Change) {
        if self.work.is_some() {
            self.queued.push_back(Queued::Define(change));
            return;
        }
        let Some(session) = &mut self.session else {
            return;
        };
        // The changes that wait are tied to the columns as they are now.
        if !session.changed_tables().is_empty() {
            let told = tr!(
                "Há alterações não gravadas na grade. Grave ou descarte antes de mudar a estrutura.",
                "There are unsaved changes in the grid. Save or discard them before changing the structure."
            );
            return self.not_defined(change.tab, told);
        }
        let Some(mut db) = session.take_db() else {
            return;
        };
        let statements = change.statements.clone();
        let job = Job::start(ctx, move || {
            let result = engine::define(&mut db, &statements);
            (db, result)
        });
        self.work = Some(Work::Define { change, job });
        self.poll(ctx);
    }

    fn not_defined(&mut self, tab: Option<u64>, why: &str) {
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(tab) = tab.filter(|tab| session.position(*tab).is_some()) else {
            return self.tell(why, true);
        };
        if let Some(index) = session.position(tab) {
            session.activate(index);
        }
        if let Some(structure) = session.structure_mut(tab) {
            structure.failed = Some(why.to_string());
        }
    }

    fn defined(
        &mut self,
        ctx: &Context,
        db: FerrousDB,
        result: Result<(), String>,
        change: Change,
        took: Duration,
    ) {
        let Some(session) = &mut self.session else {
            return;
        };
        self.library.note(
            &session.path,
            Run {
                sql: change.statements.join("\n\n"),
                when: library::now(),
                milliseconds: took.as_millis().try_into().unwrap_or(u64::MAX),
                outcome: match &result {
                    Ok(()) => change.told.trim_end_matches('.').to_string(),
                    Err(error) => error.clone(),
                },
                failed: result.is_err(),
            },
        );
        if let Err(error) = result {
            session.give_back(db, false);
            return self.not_defined(change.tab, &error);
        }
        if let (Some(before), Some(after)) = (&change.before, &change.after) {
            session.rename_table(before, after);
        }
        session.give_back(db, true);
        let db = session.db.clone();
        let structure = change.tab.and_then(|tab| session.structure_mut(tab));
        if let (Some(structure), Some(after), Some(db)) = (structure, &change.after, &db) {
            structure.applied(db, after);
        }
        drop(db);
        self.tell(&change.told, false);
        match change.then {
            Some(then) => self.proceed(ctx, then),
            None => {
                if let Some(session) = &mut self.session {
                    match change.after.filter(|name| session.is_view(name)) {
                        // A view that was made is what one wants to see.
                        Some(view) => session.open_table(&view),
                        None => session.focus_content(),
                    }
                }
            }
        }
    }

    /// Runs the statement the cursor is in, or what is selected; or all of
    /// the text.
    pub(super) fn run_query(&mut self, ctx: &Context, all: bool) {
        let Some(session) = &mut self.session else {
            return;
        };
        let tab = session.active_tab().map(|tab| tab.id);
        let (Some(tab), Some(query)) = (tab, session.active_query()) else {
            return;
        };
        let (part, statements) = query.to_run(all);
        if statements.is_empty() {
            return query.refuse(tr!(
                "Não há comando para executar aqui.",
                "There is no statement to run here."
            ));
        }
        let request = Request {
            statements,
            text: query.editor.text.clone(),
            part,
        };
        if self.work.is_some() {
            self.queued.push_back(Queued::Run(tab, request));
        } else {
            self.start_run(ctx, tab, request);
        }
    }

    fn start_run(&mut self, ctx: &Context, tab: u64, request: Request) {
        let together = self.settings.together;
        let Some(session) = &mut self.session else {
            return;
        };
        if session.position(tab).is_none() {
            // Closed in the meantime, maybe with its database.
            return;
        }
        let statements = request.statements.clone();
        let job = if statements.iter().all(Statement::only_reads) {
            let Some(db) = session.db.clone() else {
                return;
            };
            Job::start(ctx, move || {
                let start = Instant::now();
                let script = engine::query_script(&db, statements);
                Ran {
                    db: None,
                    script,
                    took: start.elapsed(),
                }
            })
        } else {
            // The changes that wait are tied to the rows as they are now.
            if !session.changed_tables().is_empty() {
                if let Some(query) = session.query_mut(tab) {
                    query.refuse(tr!(
                        "Há alterações não gravadas na grade. Grave ou descarte antes de executar um comando que muda o banco.",
                        "There are unsaved changes in the grid. Save or discard them before running a statement that changes the database."
                    ));
                }
                return;
            }
            let Some(mut db) = session.take_db() else {
                return;
            };
            Job::start(ctx, move || {
                let start = Instant::now();
                let script = engine::run_script(&mut db, statements, together);
                Ran {
                    db: Some(db),
                    script,
                    took: start.elapsed(),
                }
            })
        };
        self.work = Some(Work::Run { tab, request, job });
        self.poll(ctx);
    }

    fn ran(&mut self, tab: u64, request: Request, ran: Ran) {
        let Some(session) = &mut self.session else {
            return;
        };
        if let Some(db) = ran.db {
            session.give_back(db, true);
        }
        self.library.note(
            &session.path,
            Run {
                sql: request.part,
                when: library::now(),
                milliseconds: ran.took.as_millis().try_into().unwrap_or(u64::MAX),
                outcome: outcome(&ran.script),
                failed: !ran.script.is_fine(),
            },
        );
        if let Some(query) = session.query_mut(tab) {
            query.take(&request.text, ran.script);
        }
    }
}

/// What a run gave, in few words.
fn outcome(script: &Script) -> String {
    let failure = script
        .steps
        .iter()
        .find_map(|step| step.result.as_ref().err());
    if let Some(failure) = failure {
        return failure.message.clone();
    }
    if let Some(note) = &script.note {
        return note.clone();
    }
    match script.steps.as_slice() {
        [step] => match &step.result {
            Ok(Answer::Rows(rows)) => {
                count(rows.row_count(), tr!("linha", "row"), tr!("linhas", "rows"))
            }
            Ok(Answer::Message(text)) => text.trim_end_matches('.').to_string(),
            Err(failure) => failure.message.clone(),
        },
        steps => count(
            steps.len(),
            tr!("comando", "statement"),
            tr!("comandos", "statements"),
        ),
    }
}
