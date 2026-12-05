//! The window in English, which a system that asks for English gets.
//!
//! A file of its own, so a program of its own: the language is one for the
//! whole program, and the other files test the window in Portuguese at the
//! same time. Here the tests take turns, because some change it.

mod common;

use std::{
    path::Path,
    sync::{Mutex, MutexGuard},
};

use common::*;
use egui::{accesskit::Role, Key, Modifiers, Theme};
use egui_kittest::{
    kittest::{NodeT as _, Queryable as _},
    SnapshotResults,
};
use ferrous_db::FerrousDB;
use ferrous_gui::{
    app::App,
    i18n::Language,
    settings::{LanguageChoice, Settings},
};

fn one_at_a_time() -> MutexGuard<'static, ()> {
    static TURN: Mutex<()> = Mutex::new(());
    TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn in_english(app: App) -> Window {
    show(app.with_system_language(Language::English), Theme::Light)
}

/// A shop whose names and rows have no Portuguese in them, so that what is
/// in Portuguese on the screen can only be the window's.
fn store() -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    for statement in [
        "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, city TEXT, age INTEGER CHECK (age >= 0), active BOOLEAN)",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER REFERENCES customers (id), total REAL)",
        "CREATE INDEX by_city ON customers (city)",
        "CREATE VIEW grown AS SELECT name FROM customers WHERE age >= 18",
        "INSERT INTO customers VALUES (1, 'Ann', 'Leeds', 34, true), (2, 'Ivo', 'York', 19, false), (3, 'Zoe', NULL, 52, true)",
        "INSERT INTO orders VALUES (1, 1, 12.5), (2, 3, 40)",
    ] {
        db.execute(statement).unwrap();
    }
    db
}

fn store_window() -> Window {
    let mut app = App::new(None).with_picker(picker(&answers(&[])));
    app.show_database(Path::new("/data/store.ferrous"), store());
    let mut window = in_english(app);
    settle(&mut window);
    window
}

/// Whether a text has letters or words that are Portuguese and not English.
fn portuguese(text: &str) -> bool {
    const LETTERS: &str = "ãõçáéíóúâêôàÃÕÇÁÉÍÓÚÂÊÔÀ";
    const WORDS: &[&str] = &[
        "não",
        "de",
        "da",
        "das",
        "dos",
        "uma",
        "um",
        "para",
        "com",
        "sem",
        "que",
        "ou",
        "em",
        "tabela",
        "tabelas",
        "banco",
        "consulta",
        "linha",
        "linhas",
        "coluna",
        "colunas",
        "valor",
        "gravar",
        "salvar",
        "abrir",
        "fechar",
        "novo",
        "nova",
        "excluir",
        "executar",
        "cancelar",
        "arquivo",
        "editar",
        "dados",
        "exibir",
        "ajuda",
        "esquema",
        "estrutura",
        "erro",
    ];
    text.chars().any(|c| LETTERS.contains(c))
        || (text.split(|c: char| !c.is_alphanumeric()))
            .any(|word| WORDS.iter().any(|known| known.eq_ignore_ascii_case(word)))
}

/// Everything the screen tells a screen reader.
fn texts(window: &Window) -> Vec<String> {
    let root = window.root();
    let mut texts = Vec::new();
    for node in root.query_all_by(|_| true) {
        let node = node.accesskit_node();
        texts.extend(node.label().map(|text| text.to_string()));
        texts.extend(node.value().map(|text| text.to_string()));
    }
    texts
}

#[track_caller]
fn assert_english(window: &Window, screen: &str) {
    if std::env::var_os("DUMP_TEXTS").is_some() {
        eprintln!("=== {screen}\n{:?}", texts(window));
    }
    let left: Vec<String> = texts(window)
        .into_iter()
        // The name of the other language is in its own words.
        .filter(|text| text != "Português" && portuguese(text))
        .collect();
    assert!(left.is_empty(), "in Portuguese on {screen}: {left:#?}");
}

#[test]
fn the_check_for_portuguese_knows_it() {
    for text in [
        "Gravar alterações",
        "A tabela x não existe.",
        "Nova tabela",
        "Erro",
    ] {
        assert!(portuguese(text), "{text}");
    }
    for text in [
        "Save changes",
        "Table x does not exist.",
        "New table",
        "no value (NULL)",
    ] {
        assert!(!portuguese(text), "{text}");
    }
}

#[test]
fn a_system_in_english_gets_the_window_in_english() {
    let _turn = one_at_a_time();
    let mut window = in_english(App::new(None));
    for menu in ["File", "Edit", "Data", "Schema", "Query", "View", "Help"] {
        window.get_by_label(menu);
    }
    assert!(window.query_by_label("Arquivo").is_none());
    click(&mut window, "File");
    window.get_by_role_and_label(Role::MenuItem, "Open database…");
    drop(window);

    // Told nothing of the system, the window takes it to be Portuguese.
    let window = show(App::new(None), Theme::Light);
    window.get_by_label("Arquivo");
    // Which the check of the screens sees.
    assert!(texts(&window).iter().any(|text| portuguese(text)));
}

#[test]
fn the_chosen_language_wins_over_the_system_and_is_remembered() {
    let _turn = one_at_a_time();
    let dir = TempDir::new("language");
    let path = dir.join("gui.json");
    let mut window = in_english(App::new(Some(path.clone())));
    window.get_by_label("File");
    click(&mut window, "View");
    click(&mut window, "Português");
    assert_eq!(
        window.state().settings().language,
        LanguageChoice::Portuguese
    );
    window.get_by_label("Arquivo");
    assert!(window.query_by_label("File").is_none());
    window.state_mut().remember(None);
    drop(window);
    assert_eq!(Settings::load(&path).language, LanguageChoice::Portuguese);

    // The system still asks for English the next time.
    let mut window = in_english(App::new(Some(path.clone())));
    window.get_by_label("Arquivo");
    click(&mut window, "Exibir");
    click(&mut window, "Idioma do sistema");
    window.get_by_label("File");
    window.state_mut().remember(None);
    drop(window);
    assert_eq!(Settings::load(&path).language, LanguageChoice::System);
}

#[test]
fn nothing_in_portuguese_is_left_on_the_screens() {
    let _turn = one_at_a_time();
    let window = in_english(App::new(None));
    assert_english(&window, "the start");
    drop(window);

    let mut window = store_window();
    assert_english(&window, "a table");
    for menu in ["File", "Edit", "Data", "Schema", "Query", "View", "Help"] {
        click(&mut window, menu);
        assert_english(&window, &format!("the menu {menu}"));
        press(&mut window, Key::Escape);
    }

    focus_cell(&mut window, 0, 1);
    press_with(&mut window, Modifiers::SHIFT, Key::F10);
    assert_english(&window, "the menu of a cell");
    press(&mut window, Key::Escape);

    press(&mut window, Key::F1);
    assert_english(&window, "the shortcuts");
    press(&mut window, Key::Escape);

    click(&mut window, "File");
    click(&mut window, "Check integrity");
    settle(&mut window);
    assert_english(&window, "the check");
    press(&mut window, Key::Escape);

    click(&mut window, "Schema");
    click(&mut window, "Delete table…");
    assert_english(&window, "deleting a table");
    press(&mut window, Key::Escape);

    press(&mut window, Key::F4);
    settle(&mut window);
    assert_english(&window, "the structure");

    click(&mut window, "Schema");
    click(&mut window, "Diagram");
    settle(&mut window);
    assert_english(&window, "the diagram");

    run_sql(&mut window, "SELECT nam FROM customers");
    settle(&mut window);
    assert_english(&window, "a query that fails");
    run_sql(&mut window, "SELECT name, age FROM customers ORDER BY age");
    settle(&mut window);
    assert_english(&window, "a query");
    run_sql(
        &mut window,
        "INSERT INTO customers VALUES (9, 'Eve', NULL, -1, true)",
    );
    settle(&mut window);
    assert_english(&window, "a refused change");

    session(&mut window).activate(0);
    settle(&mut window);
    focus_cell(&mut window, 1, 2);
    type_text(&mut window, "Bath");
    press(&mut window, Key::Enter);
    focus_cell(&mut window, 2, 2);
    press_with(&mut window, Modifiers::SHIFT, Key::Delete);
    assert_english(&window, "changes waiting");
}

/// The shop of `common::shop`, in English: the README shows it.
fn english_shop() -> FerrousDB {
    const FIRST: [&str; 16] = [
        "Alice", "Bruno", "Clara", "David", "Elena", "Frank", "Grace", "Henry", "Iris", "Jack",
        "Kate", "Liam", "Maya", "Noah", "Olive", "Paul",
    ];
    const LAST: [&str; 12] = [
        "Adams", "Baker", "Clarke", "Davies", "Evans", "Fisher", "Green", "Hall", "Jones", "King",
        "Moore", "Price",
    ];
    const CITIES: [&str; 10] = [
        "Austin", "Bath", "Boston", "Bristol", "Cardiff", "Denver", "Dublin", "Leeds", "Oxford",
        "York",
    ];
    let mut db = FerrousDB::in_memory();
    for statement in [
        "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, email TEXT, city TEXT, age INTEGER CHECK (age >= 0), active BOOLEAN)",
        "CREATE TABLE readings (id INTEGER PRIMARY KEY, sensor TEXT, temperature INTEGER, pressure INTEGER, alarm BOOLEAN)",
        "CREATE TABLE notes (text TEXT)",
        "CREATE INDEX by_city ON customers (city)",
    ] {
        db.execute(statement).unwrap();
    }
    let ids: Vec<usize> = (1..=CUSTOMERS).collect();
    for chunk in ids.chunks(500) {
        let rows: Vec<String> = (chunk.iter())
            .map(|&id| {
                let (first, last) = (FIRST[id % 16], LAST[id * 7 % 12]);
                let city = match id % 13 {
                    0 => "NULL".to_string(),
                    n => format!("'{}'", CITIES[n % 10]),
                };
                let email = format!("{}.{}@example.com", first, last).to_lowercase();
                let (age, active) = (18 + id * 7 % 60, id % 4 != 0);
                format!("({id}, '{first} {last}', '{email}', {city}, {age}, {active})")
            })
            .collect();
        let values = rows.join(", ");
        db.execute(&format!("INSERT INTO customers VALUES {values}"))
            .unwrap();
    }
    let readings: Vec<String> = (1..=1_000)
        .map(|id| {
            let alarm = id % 17 == 0;
            format!(
                "({id}, 'S{}', {}, {}, {alarm})",
                id % 8,
                15 + id % 20,
                990 + id % 40
            )
        })
        .collect();
    let values = readings.join(", ");
    db.execute(&format!("INSERT INTO readings VALUES {values}"))
        .unwrap();
    db
}

/// The picture of the README: a query being written, with a name to
/// complete. Kept in the repository, as `sql-claro` is.
#[test]
fn the_picture_of_the_readme() {
    let _turn = one_at_a_time();
    let mut results = SnapshotResults::new();
    for (mode, name) in [
        (Theme::Light, "sql-ingles-claro"),
        (Theme::Dark, "sql-ingles-escuro"),
    ] {
        let mut app = App::new(None).with_system_language(Language::English);
        app.show_database(Path::new("/data/shop.ferrous"), english_shop());
        let mut sql = show(app, mode);
        let text = "SELECT city, COUNT(*) AS customers\nFROM customers\nWHERE active = true AND city IS NOT NULL\nGROUP BY city\nORDER BY city";
        session(&mut sql).open_query(text);
        settle(&mut sql);
        press_with(&mut sql, Modifiers::COMMAND, Key::End);
        type_text(&mut sql, ", cus");
        sql.snapshot(name);
        results.extend_harness(&mut sql);
    }
}

/// Kept only on the machine, like the other images: to see that the English
/// fits where the Portuguese did.
#[test]
fn looks_right_in_english() {
    let _turn = one_at_a_time();
    let mut results = SnapshotResults::new();
    let mut start = in_english(App::new(None));
    start.snapshot("ingles-inicio");
    results.extend_harness(&mut start);

    let mut window = store_window();
    focus_cell(&mut window, 1, 2);
    type_text(&mut window, "Bath");
    press(&mut window, Key::Enter);
    window.snapshot("ingles-alteracoes");
    results.extend_harness(&mut window);

    let mut app = App::new(None);
    app.show_database(Path::new("/data/store.ferrous"), store());
    let mut small = show_sized(
        app.with_system_language(Language::English),
        Theme::Light,
        egui::vec2(720.0, 480.0),
    );
    settle(&mut small);
    small.snapshot("ingles-pequena");
    results.extend_harness(&mut small);
}
