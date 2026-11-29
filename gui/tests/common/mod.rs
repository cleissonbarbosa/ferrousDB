//! What the window tests share: databases with data and a window without a
//! display.
#![allow(dead_code)]

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use egui::{Event, Key, Modifiers, Theme};
use egui_kittest::{
    kittest::{NodeT as _, Queryable as _},
    Harness,
};
use ferrous_db::{DataType, FerrousDB};
use ferrous_gui::{
    app::{App, Content, Session},
    files::{Pick, Picker},
    grid::{CellPos, GridState, RowSource},
    sample::SampleTable,
    theme,
};

pub type Window = Harness<'static, App>;

/// A folder that goes away with the test.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ferrous-gui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path.canonicalize().unwrap())
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fill(db: &mut FerrousDB, create: &str, sample: &SampleTable) {
    db.execute(create).unwrap();
    let columns = sample.columns();
    let names = columns
        .iter()
        .map(|column| column.name.clone())
        .collect::<Vec<_>>();
    let rows = (0..sample.row_count())
        .map(|row| {
            (columns.iter().enumerate())
                .map(|(c, column)| {
                    sample
                        .cell(row, c)
                        .map(|text| match column.data_type.as_str() {
                            "INTEGER" => DataType::Integer(text.parse().unwrap()),
                            "BOOLEAN" => DataType::Boolean(text == "true"),
                            _ => DataType::Text(text),
                        })
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    // As statements of many rows, which is what a person would run.
    for chunk in rows.chunks(500) {
        let values: Vec<String> = chunk
            .iter()
            .map(|row| {
                let cells: Vec<String> = row
                    .iter()
                    .map(|value| match value {
                        None => "NULL".to_string(),
                        Some(DataType::Text(text)) => format!("'{}'", text.replace('\'', "''")),
                        Some(value) => value.get_value(),
                    })
                    .collect();
                format!("({})", cells.join(", "))
            })
            .collect();
        let table = sample.name;
        let names = names.join(", ");
        db.execute(&format!(
            "INSERT INTO {table} ({names}) VALUES {}",
            values.join(", ")
        ))
        .unwrap();
    }
}

pub const CUSTOMERS: usize = 2_000;

/// A shop: customers, sensor readings and notes, with an index.
pub fn shop() -> FerrousDB {
    static SHOP: OnceLock<FerrousDB> = OnceLock::new();
    SHOP.get_or_init(|| {
        let mut db = FerrousDB::in_memory();
        fill(
            &mut db,
            "CREATE TABLE clientes (id INTEGER PRIMARY KEY, nome TEXT NOT NULL, email TEXT, cidade TEXT, idade INTEGER CHECK (idade >= 0), ativo BOOLEAN)",
            &SampleTable::customers(CUSTOMERS),
        );
        fill(
            &mut db,
            "CREATE TABLE leituras (id INTEGER PRIMARY KEY, sensor TEXT, temperatura INTEGER, pressao INTEGER, alarme BOOLEAN)",
            &SampleTable::readings(1_000),
        );
        db.execute("CREATE TABLE notas (texto TEXT)").unwrap();
        db.execute("CREATE INDEX por_cidade ON clientes (cidade)").unwrap();
        db
    })
    .clone()
}

/// Writes a small database at `path` and closes it.
pub fn write_database(path: &Path, statements: &[&str]) {
    let mut db = FerrousDB::open(path).unwrap();
    for statement in statements {
        db.execute(statement).unwrap();
    }
}

pub fn people_file(path: &Path) {
    write_database(
        path,
        &[
            "CREATE TABLE pessoas (id INTEGER PRIMARY KEY, nome TEXT NOT NULL)",
            "INSERT INTO pessoas VALUES (1, 'Ana'), (2, 'Ivo'), (3, 'Zuleica')",
        ],
    );
}

pub fn show(app: App, mode: Theme) -> Window {
    show_sized(app, mode, egui::vec2(1360.0, 820.0))
}

pub fn show_sized(app: App, mode: Theme, size: egui::Vec2) -> Window {
    let mut window = Harness::builder()
        .with_size(size)
        .with_theme(mode)
        .with_context_setup(theme::install)
        .wgpu()
        .build_ui_state(|ui, app: &mut App| app.ui(ui), app);
    window.run_ok();
    window
}

/// A window without a database.
pub fn empty_window() -> Window {
    show(App::new(None), Theme::Light)
}

/// A window with the shop open.
pub fn shop_window(mode: Theme) -> Window {
    let mut app = App::new(None);
    app.show_database(Path::new("/dados/loja.ferrous"), shop());
    show(app, mode)
}

/// A picker that answers what is put in the list, the last one first.
pub fn picker(answers: &Arc<Mutex<Vec<Option<PathBuf>>>>) -> Picker {
    let answers = Arc::clone(answers);
    Arc::new(move |_: Pick, _: Option<&Path>| answers.lock().unwrap().pop().flatten())
}

pub fn answers(paths: &[&Path]) -> Arc<Mutex<Vec<Option<PathBuf>>>> {
    let paths = paths.iter().rev().map(|path| Some(path.to_path_buf()));
    Arc::new(Mutex::new(paths.collect()))
}

/// Runs frames until nothing is being done away from the screen.
pub fn settle(window: &mut Window) {
    for _ in 0..2_000 {
        window.run_ok();
        if !window.state().is_working() {
            window.run_ok();
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the work did not end");
}

pub fn session(window: &mut Window) -> &mut Session {
    window.state_mut().session_mut().expect("an open database")
}

pub fn tab_names(window: &Window) -> Vec<String> {
    let session = window.state().session().expect("an open database");
    session
        .tabs
        .iter()
        .map(|tab| tab.name().to_string())
        .collect()
}

pub fn active_name(window: &Window) -> String {
    let session = window.state().session().expect("an open database");
    session
        .active_tab()
        .expect("an open tab")
        .name()
        .to_string()
}

/// The grid of the active table.
pub fn grid(window: &mut Window) -> &mut GridState {
    match &mut session(window).active_tab_mut().expect("a tab").content {
        Content::Table(table) => &mut table.grid,
        _ => panic!("the active tab has no grid"),
    }
}

/// The SQL of the changes that wait in the active table.
pub fn pending_sql(window: &mut Window) -> Vec<String> {
    let (table, db) = session(window).active_table().expect("a table");
    let changes = table.changes(&db);
    changes.iter().map(|change| change.sql.clone()).collect()
}

/// What the status tells about the cell the cursor is on.
pub fn note(window: &mut Window) -> Option<String> {
    let (table, _) = session(window).active_table().expect("a table");
    table.note.as_ref().map(|note| note.text.clone())
}

pub fn edit_error(window: &mut Window) -> Option<String> {
    let (table, _) = session(window).active_table().expect("a table");
    table.error.clone()
}

/// Puts the keyboard in the grid, with the cursor on `row` and `column`.
pub fn focus_cell(window: &mut Window, row: usize, column: usize) {
    window.get_by_role(egui::accesskit::Role::Grid).focus();
    window.run_ok();
    grid(window).move_to(CellPos { row, column });
    window.run_ok();
}

pub fn press(window: &mut Window, key: Key) {
    window.key_press(key);
    window.run_ok();
}

pub fn press_with(window: &mut Window, modifiers: Modifiers, key: Key) {
    window.key_press_modifiers(modifiers, key);
    window.run_ok();
}

pub fn ctrl(window: &mut Window, key: Key) {
    press_with(window, Modifiers::COMMAND, key);
    settle(window);
}

pub fn type_text(window: &mut Window, text: &str) {
    window.event(Event::Text(text.to_string()));
    window.run_ok();
}

pub fn click(window: &mut Window, label: &str) {
    window.get_by_label(label).click();
    settle(window);
}

/// Puts the pointer over something.
pub fn hover(window: &mut Window, label: &str) {
    window.get_by_label(label).hover();
    window.run_ok();
}

/// The label of what has the keyboard.
pub fn focused(window: &Window) -> Option<String> {
    let root = window.root();
    let node = root.query_all_by(|node| node.is_focused()).last()?;
    Some(
        node.accesskit_node()
            .label()
            .unwrap_or_default()
            .to_string(),
    )
}

/// Opens a query with `sql` in it and runs it.
pub fn run_sql(window: &mut Window, sql: &str) {
    session(window).open_query(sql);
    settle(window);
    ctrl(window, Key::Enter);
}

/// Asks the window to close, as its frame does. Returns whether it refused.
pub fn close_window(window: &mut Window) -> bool {
    let id = window.input_mut().viewport_id;
    let info = window.input_mut().viewports.entry(id).or_default();
    info.events.push(egui::ViewportEvent::Close);
    window.step();
    let commands = &window.output().viewport_output[&id].commands;
    let refused = commands.contains(&egui::ViewportCommand::CancelClose);
    let info = window.input_mut().viewports.entry(id).or_default();
    info.events.clear();
    window.run_ok();
    refused
}

/// What each step of a query's last run gave, as text.
pub fn outcomes(window: &mut Window) -> Vec<String> {
    use ferrous_gui::engine::Answer;
    let query = session(window).active_query().expect("a query");
    (query.script.steps.iter())
        .map(|step| {
            let text = match &step.result {
                Err(failure) => format!("erro: {}", failure.message),
                Ok(Answer::Message(text)) => text.clone(),
                Ok(Answer::Rows(rows)) => format!("{} linhas", rows.row_count()),
            };
            match step.undone {
                true => format!("{text} (desfeito)"),
                false => text,
            }
        })
        .collect()
}

/// What the last run of one statement gave.
pub fn outcome(window: &mut Window) -> String {
    let outcomes = outcomes(window);
    assert_eq!(outcomes.len(), 1, "{outcomes:?}");
    outcomes[0].clone()
}
