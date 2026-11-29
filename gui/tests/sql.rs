//! Writing, running, saving and finding again SQL in the whole window, driven
//! without a display.

mod common;

use std::path::Path;

use common::*;
use egui::{accesskit::Role, Event, Key, Modifiers, Theme};
use egui_kittest::{kittest::Queryable as _, SnapshotResults};
use ferrous_gui::{app::App, engine::Answer, library, settings::Settings};

const SHIFT: Modifiers = Modifiers::SHIFT;

fn ctrl_shift() -> Modifiers {
    Modifiers::COMMAND | SHIFT
}

/// A window with a small database and a query with `sql` in it.
fn query(sql: &str) -> Window {
    let mut window = shop_window(Theme::Light);
    session(&mut window).open_query(sql);
    settle(&mut window);
    window
}

fn text(window: &mut Window) -> String {
    session(window).active_query().unwrap().editor.text.clone()
}

/// Puts the cursor at a place in the text, or selects up to another.
fn select(window: &mut Window, from: &str, to: &str) {
    let query = session(window).active_query().unwrap();
    let start = query.editor.text.find(from).expect("the start");
    let end = match to {
        "" => start,
        to => query.editor.text.find(to).expect("the end") + to.len(),
    };
    query.editor.select(start..end);
    settle(window);
}

fn shown(window: &mut Window) -> usize {
    session(window).active_query().unwrap().shown
}

fn offered(window: &mut Window) -> Vec<String> {
    let query = session(window).active_query().unwrap();
    let items = query.editor.popup_items();
    items.into_iter().map(str::to_string).collect()
}

/// The names in the list of objects.
fn objects(window: &Window) -> Vec<String> {
    let nodes = window.query_all_by_role(Role::TreeItem);
    use egui_kittest::kittest::NodeT as _;
    nodes
        .map(|node| {
            node.accesskit_node()
                .label()
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

fn all(window: &mut Window) {
    press(window, Key::F5);
    settle(window);
}

/// Runs of other times, in the place of the ones there were.
fn past(window: &mut Window) {
    let path = session(window).path.clone();
    let library = window.state_mut().library_mut();
    library.forget_runs(&path);
    for (sql, age, outcome, failed) in [
        ("SELECT COUNT(*) FROM leituras", 200_000, "1 linha", false),
        (
            "UPDATE leituras SET alarme = false\nWHERE temperatura < 900",
            9_000,
            "412 linhas alteradas",
            false,
        ),
        (
            "SELECT cidade, COUNT(*)\nFROM clientes\nGROUP BY cidade\nORDER BY cidade",
            320,
            "14 linhas",
            false,
        ),
        (
            "SELECT nada FROM clientes",
            20,
            "A coluna nada não existe.",
            true,
        ),
    ] {
        library.note(
            &path,
            library::Run {
                sql: sql.to_string(),
                when: library::now() - age,
                milliseconds: 4,
                outcome: outcome.to_string(),
                failed,
            },
        );
    }
}

// ---------------------------------------------------------------- looks

#[test]
fn looks_right() {
    let mut results = SnapshotResults::new();
    let mut window = query("SELECT id, nome, cidade FROM clientes WHERE idade > 60;\n\n-- e um erro\nSELECT nome,\n       cidde\nFROM clientes;\n\nSELECT COUNT(*) FROM leituras;");
    all(&mut window);
    for step in &mut session(&mut window).active_query().unwrap().script.steps {
        step.took = std::time::Duration::from_millis(2);
    }
    window.run_ok();
    window.snapshot("sql-erro-claro");
    results.extend_harness(&mut window);

    // What is selected is what runs, so it is seen without the keyboard too.
    let mut window = query(THREE);
    select(&mut window, "leituras WHERE", "sensor");
    click(&mut window, "Executar tudo");
    press(&mut window, Key::F6);
    for step in &mut session(&mut window).active_query().unwrap().script.steps {
        step.took = std::time::Duration::from_millis(2);
    }
    window.run_ok();
    window.snapshot("sql-selecao-claro");
    results.extend_harness(&mut window);

    let mut window = shop_window(Theme::Dark);
    session(&mut window).open_query("SELECT c.\nFROM clientes c\nWHERE c.ativo = true");
    settle(&mut window);
    select(&mut window, "\nFROM", "");
    window.snapshot("sql-colunas-escuro");
    results.extend_harness(&mut window);

    let mut window = query("SELECT cidade, COUNT(*)\nFROM clientes\nGROUP BY cidade");
    ctrl(&mut window, Key::Enter);
    ctrl(&mut window, Key::S);
    type_text(&mut window, "Clientes por cidade");
    press(&mut window, Key::Enter);
    past(&mut window);
    press_with(&mut window, ctrl_shift(), Key::H);
    press(&mut window, Key::ArrowDown);
    window.snapshot("historico-claro");
    results.extend_harness(&mut window);
}

// -------------------------------------------------------------- running

const THREE: &str = "SELECT id FROM clientes WHERE id < 3;\nSELECT id FROM leituras WHERE id < 6;\n\nSELECT sensor FROM leituras WHERE id = 1";

#[test]
fn the_statement_the_cursor_is_in_is_run() {
    let mut window = query(THREE);
    select(&mut window, "leituras WHERE id < 6", "");
    ctrl(&mut window, Key::Enter);
    assert_eq!(outcome(&mut window), "5 linhas");
    select(&mut window, "SELECT id FROM clientes", "");
    ctrl(&mut window, Key::Enter);
    assert_eq!(outcome(&mut window), "2 linhas");
    click(&mut window, "Executar");
    assert_eq!(outcome(&mut window), "2 linhas");
    assert_eq!(focused(&window).as_deref(), Some("Comando SQL"));
}

#[test]
fn what_is_selected_is_run() {
    let mut window = query(THREE);
    select(&mut window, "SELECT id FROM leituras", "WHERE id = 1");
    ctrl(&mut window, Key::Enter);
    assert_eq!(outcomes(&mut window), ["5 linhas", "1 linhas"]);
    select(&mut window, "SELECT id FROM clientes", "FROM clientes");
    ctrl(&mut window, Key::Enter);
    assert_eq!(outcome(&mut window), "2000 linhas", "only the part");
}

#[test]
fn what_is_selected_stays_so_when_the_button_runs_it() {
    let mut window = query(THREE);
    select(&mut window, "SELECT id FROM leituras", "WHERE id = 1");
    for _ in 0..2 {
        click(&mut window, "Executar");
        assert_eq!(outcomes(&mut window), ["5 linhas", "1 linhas"]);
        assert_eq!(focused(&window).as_deref(), Some("Comando SQL"));
    }
    click(&mut window, "Executar tudo");
    assert_eq!(outcomes(&mut window).len(), 3);
    ctrl(&mut window, Key::Enter);
    assert_eq!(outcomes(&mut window).len(), 2, "it is still selected");
}

#[test]
fn many_results_can_be_gone_through() {
    let mut window = query(&"SELECT texto FROM notas;\n".repeat(400));
    all(&mut window);
    assert_eq!(outcomes(&mut window).len(), 400);
    let there = |window: &Window, label: &str| window.query_by_label(label).is_some();
    assert!(there(&window, "400  SELECT 0 linhas"));
    assert!(!there(&window, "1  SELECT 0 linhas"));
    press(&mut window, Key::F6);
    press(&mut window, Key::Home);
    assert!(there(&window, "1  SELECT 0 linhas"));
    assert!(!there(&window, "400  SELECT 0 linhas"));
    for _ in 0..5 {
        press(&mut window, Key::ArrowRight);
    }
    click(&mut window, "8  SELECT 0 linhas");
    assert_eq!(shown(&mut window), 7);
    window.get_by_label("Resultados, 8  SELECT 0 linhas");
}

#[test]
fn everything_is_run_and_each_result_is_shown() {
    let mut window = query(THREE);
    all(&mut window);
    assert_eq!(outcomes(&mut window), ["2 linhas", "5 linhas", "1 linhas"]);
    assert_eq!(shown(&mut window), 2, "the last one");
    window.get_by_label("Resultado 3, linha 1 de 1, coluna sensor: forno-12");
    click(&mut window, "2  SELECT 5 linhas");
    window.get_by_label("Resultado 2, linha 1 de 5, coluna id: 1");

    // With the keyboard, the arrows go from one to the next.
    window.get_by_label("Comando SQL").focus();
    window.run_ok();
    press(&mut window, Key::F6);
    assert_eq!(
        focused(&window).as_deref(),
        Some("Resultados, 2  SELECT 5 linhas")
    );
    press(&mut window, Key::ArrowLeft);
    assert_eq!(shown(&mut window), 0);
    press(&mut window, Key::F6);
    assert!(focused(&window).unwrap().starts_with("Resultado 1, "));
}

#[test]
fn a_text_without_statements_is_told() {
    for sql in ["-- só um comentário", ";;", "/* aberto"] {
        let mut window = query(sql);
        all(&mut window);
        assert_eq!(
            outcome(&mut window),
            "erro: Não há comando para executar aqui.",
            "{sql}"
        );
    }
    let mut window = query("");
    all(&mut window);
    assert!(outcomes(&mut window).is_empty());
}

#[test]
fn together_a_failure_takes_back_what_came_before() {
    let sql = "INSERT INTO notas VALUES ('um');\nSELECT nada FROM notas;";
    let mut window = query(sql);
    all(&mut window);
    assert_eq!(
        outcomes(&mut window),
        [
            "1 linha inserida. (desfeito)",
            "erro: A coluna nada não existe."
        ]
    );
    window.get_by_label("Nada foi gravado: o que veio antes do erro foi desfeito.");
    let rows = |window: &mut Window| {
        let tables = &session(window).tables;
        tables
            .iter()
            .find(|table| table.name == "notas")
            .unwrap()
            .rows
    };
    assert_eq!(rows(&mut window), 0);

    click(&mut window, "Tudo ou nada");
    assert!(!window.state().settings().together);
    all(&mut window);
    assert_eq!(outcomes(&mut window)[0], "1 linha inserida.");
    window.get_by_label("Um comando antes do erro já foi gravado.");
    assert_eq!(rows(&mut window), 1);
}

#[test]
fn a_statement_that_writes_waits_for_the_changes_in_the_grid() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 0, 3);
    press(&mut window, Key::Delete);
    session(&mut window).open_query("SELECT id FROM notas; INSERT INTO notas VALUES ('x')");
    settle(&mut window);
    all(&mut window);
    assert!(outcome(&mut window).contains("não gravadas"));
    select(&mut window, "SELECT id", "");
    let query = session(&mut window).active_query().unwrap();
    query.editor.text = "SELECT texto FROM notas".to_string();
    ctrl(&mut window, Key::Enter);
    assert_eq!(outcome(&mut window), "0 linhas", "reading is fine");
}

// --------------------------------------------------------------- errors

#[test]
fn an_error_is_marked_in_the_text_and_can_be_gone_to() {
    let sql = "SELECT SOUNDEX('ção') AS x;\nSELECT nome,\n  cidde\nFROM clientes";
    let mut window = query("SELECT nome,\n  cidde\nFROM clientes");
    session(&mut window).active_query().unwrap().editor.text = sql.to_string();
    all(&mut window);
    // The first one fails already: the engine has no such function.
    let query = session(&mut window).active_query().unwrap();
    assert!(query.script.steps[0].result.is_err());

    select(&mut window, "FROM clientes", "");
    ctrl(&mut window, Key::Enter);
    assert_eq!(outcome(&mut window), "erro: A coluna cidde não existe.");
    let query = session(&mut window).active_query().unwrap();
    let error = query.editor.error().expect("it is marked");
    assert_eq!(&sql[error.clone()], "cidde");
    press(&mut window, Key::F8);
    let query = session(&mut window).active_query().unwrap();
    assert_eq!(query.editor.selected(), Some(error));
    assert_eq!(focused(&window).as_deref(), Some("Comando SQL"));

    // Typing over it fixes it, and the mark goes.
    type_text(&mut window, "cidade");
    let query = session(&mut window).active_query().unwrap();
    assert_eq!(query.editor.error(), None);
    ctrl(&mut window, Key::Enter);
    assert_eq!(outcome(&mut window), "2000 linhas");
}

#[test]
fn the_button_of_an_error_goes_to_it() {
    let mut window = query("SELECT *\nFORM clientes");
    ctrl(&mut window, Key::Enter);
    click(&mut window, "Ir para o erro");
    let query = session(&mut window).active_query().unwrap();
    let selected = query
        .editor
        .selected()
        .map(|range| &query.editor.text[range]);
    assert_eq!(selected, Some("FORM"));
}

// ----------------------------------------------------------- completing

#[test]
fn completions_are_those_of_the_place() {
    let mut window = query("");
    type_text(&mut window, "sel");
    assert_eq!(offered(&mut window), ["select"]);
    press(&mut window, Key::Enter);
    type_text(&mut window, " * from cl");
    assert_eq!(offered(&mut window), ["clientes"]);
    press(&mut window, Key::Enter);
    type_text(&mut window, " where ida");
    assert_eq!(offered(&mut window), ["idade"], "of that table");
    press(&mut window, Key::Tab);
    type_text(&mut window, " > 30 or");
    assert_eq!(offered(&mut window), ["or", "order by"]);
    press(&mut window, Key::ArrowDown);
    press(&mut window, Key::Enter);
    type_text(&mut window, " ida");
    press(&mut window, Key::Enter);
    let written = "select * from clientes where idade > 30 order by idade";
    assert_eq!(text(&mut window), written);
    ctrl(&mut window, Key::Enter);
    assert!(outcome(&mut window).ends_with(" linhas"));
}

#[test]
fn completions_follow_the_cursor_and_the_text() {
    let mut window = query("");
    type_text(&mut window, "select * from cl");
    assert_eq!(offered(&mut window), ["clientes"]);
    press(&mut window, Key::ArrowLeft);
    assert!(offered(&mut window).is_empty(), "inside a word");
    press(&mut window, Key::ArrowRight);
    assert_eq!(offered(&mut window), ["clientes"]);
    // The same place in another text.
    let query = session(&mut window).active_query().unwrap();
    query.editor.text = "select * from le".to_string();
    window.run_ok();
    assert_eq!(offered(&mut window), ["leituras"]);
}

#[test]
fn completions_can_be_asked_for_and_given_up() {
    let mut window = query("SELECT * FROM ");
    press_with(&mut window, Modifiers::COMMAND, Key::End);
    assert!(offered(&mut window).is_empty());
    ctrl(&mut window, Key::Space);
    assert_eq!(offered(&mut window), ["clientes", "leituras", "notas"]);
    type_text(&mut window, "l");
    assert_eq!(
        offered(&mut window),
        ["leituras"],
        "one letter is enough now"
    );
    press(&mut window, Key::Escape);
    assert!(offered(&mut window).is_empty());
    press(&mut window, Key::ArrowLeft);
    assert!(offered(&mut window).is_empty());

    // In a grid the same keys select a column.
    session(&mut window).activate(0);
    settle(&mut window);
    ctrl(&mut window, Key::Space);
    assert_eq!(grid(&mut window).selection().rows(), CUSTOMERS);
}

#[test]
fn a_completion_can_be_clicked() {
    let mut window = query("SELECT c. FROM clientes c");
    select(&mut window, " FROM", "");
    assert_eq!(offered(&mut window).len(), 6);
    click(&mut window, "cidade");
    assert_eq!(text(&mut window), "SELECT c.cidade FROM clientes c");
    assert_eq!(focused(&window).as_deref(), Some("Comando SQL"));
    type_text(&mut window, ", c.ida");
    press(&mut window, Key::Enter);
    assert_eq!(
        text(&mut window),
        "SELECT c.cidade, c.idade FROM clientes c"
    );
}

#[test]
fn lines_are_commented_with_the_keyboard() {
    let mut window = query("SELECT id\nFROM clientes\nWHERE id = 1");
    select(&mut window, "WHERE", "");
    ctrl(&mut window, Key::Slash);
    assert_eq!(
        text(&mut window),
        "SELECT id\nFROM clientes\n-- WHERE id = 1"
    );
    ctrl(&mut window, Key::Enter);
    assert_eq!(outcome(&mut window), "2000 linhas");
    ctrl(&mut window, Key::Slash);
    assert_eq!(text(&mut window), "SELECT id\nFROM clientes\nWHERE id = 1");
    ctrl(&mut window, Key::Z);
    assert!(text(&mut window).contains("-- WHERE"), "it can be undone");
}

// --------------------------------------------------------------- saving

#[test]
fn a_query_is_saved_with_a_name_and_opened_from_the_list() {
    let mut window = query("SELECT id FROM clientes");
    assert!(objects(&window).contains(&"Consulta 1".to_string()));
    ctrl(&mut window, Key::S);
    assert_eq!(focused(&window).as_deref(), Some("Nome"));
    type_text(&mut window, "Todos");
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(window.state().notice(), Some("Consulta Todos salva."));
    assert_eq!(active_name(&window), "Todos");
    assert!(objects(&window).contains(&"Todos".to_string()));
    assert!(!objects(&window).contains(&"Consulta 1".to_string()));
    assert_eq!(focused(&window).as_deref(), Some("Comando SQL"));

    // The next time there is nothing to ask.
    press_with(&mut window, Modifiers::COMMAND, Key::End);
    type_text(&mut window, " WHERE id = 1");
    press(&mut window, Key::Escape);
    ctrl(&mut window, Key::S);
    let path = session(&mut window).path.clone();
    let saved = window.state().library().find(&path, "Todos").unwrap();
    assert_eq!(saved.sql, "SELECT id FROM clientes WHERE id = 1");

    ctrl(&mut window, Key::W);
    assert_eq!(tab_names(&window), ["clientes"]);
    click(&mut window, "Todos");
    assert_eq!(tab_names(&window), ["clientes", "Todos"]);
    click(&mut window, "Todos");
    assert_eq!(tab_names(&window).len(), 2, "it is open already");
}

#[test]
fn names_are_not_repeated_or_empty() {
    let mut window = query("SELECT 1");
    ctrl(&mut window, Key::S);
    type_text(&mut window, "Uma");
    press(&mut window, Key::Enter);
    session(&mut window).open_query("SELECT 2");
    settle(&mut window);
    press_with(&mut window, ctrl_shift(), Key::S);
    type_text(&mut window, "Uma");
    press(&mut window, Key::Enter);
    settle(&mut window);
    window.get_by_label("Já há uma consulta salva com este nome.");
    ctrl(&mut window, Key::A);
    press(&mut window, Key::Delete);
    press(&mut window, Key::Enter);
    window.get_by_label("Nome da consulta");
    type_text(&mut window, "Duas");
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(tab_names(&window), ["clientes", "Uma", "Duas"]);
}

#[test]
fn a_saved_query_that_changed_is_not_closed_without_asking() {
    let mut window = query("SELECT 1");
    ctrl(&mut window, Key::S);
    type_text(&mut window, "Uma");
    press(&mut window, Key::Enter);
    settle(&mut window);
    ctrl(&mut window, Key::W);
    assert_eq!(tab_names(&window), ["clientes"], "it was as it was saved");
    click(&mut window, "Uma");
    press_with(&mut window, Modifiers::COMMAND, Key::End);
    type_text(&mut window, "0");
    ctrl(&mut window, Key::W);
    window.get_by_label("A consulta Uma mudou desde que foi salva.");
    press(&mut window, Key::Escape);
    assert_eq!(tab_names(&window).len(), 2);
    ctrl(&mut window, Key::W);
    assert_eq!(focused(&window).as_deref(), Some("Salvar"));
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(tab_names(&window).len(), 1);
    let path = session(&mut window).path.clone();
    let saved = window.state().library().find(&path, "Uma").unwrap();
    assert_eq!(saved.sql, "SELECT 10");
}

#[test]
fn saved_queries_are_renamed_and_deleted() {
    let mut window = query("SELECT 1");
    ctrl(&mut window, Key::S);
    type_text(&mut window, "Uma");
    press(&mut window, Key::Enter);
    settle(&mut window);
    click(&mut window, "Consulta");
    click(&mut window, "Renomear consulta…");
    type_text(&mut window, "Outra");
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(active_name(&window), "Outra");
    let path = session(&mut window).path.clone();
    assert!(window.state().library().find(&path, "Uma").is_none());

    // In the list, with the keyboard.
    for _ in 0..6 {
        if focused(&window).unwrap_or_default().starts_with("Objetos") {
            break;
        }
        press(&mut window, Key::F6);
    }
    type_text(&mut window, "o");
    assert!(focused(&window).unwrap().contains("Outra"));
    press(&mut window, Key::Delete);
    assert_eq!(focused(&window).as_deref(), Some("Cancelar"));
    press(&mut window, Key::Enter);
    assert!(window.state().library().find(&path, "Outra").is_some());
    press(&mut window, Key::Delete);
    press(&mut window, Key::ArrowLeft);
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert!(window.state().library().find(&path, "Outra").is_none());
    assert_eq!(text(&mut window), "SELECT 1", "the tab goes on with it");
}

#[test]
fn saved_queries_and_history_come_back() {
    let dir = TempDir::new("library");
    let path = dir.join("pessoas.ferrous");
    people_file(&path);
    let open = || {
        let mut app = App::new(Some(dir.join("gui.json")));
        app.open(&egui::Context::default(), &path);
        let mut window = show(app, Theme::Light);
        settle(&mut window);
        window
    };
    let mut window = open();
    run_sql(&mut window, "SELECT nome FROM pessoas");
    ctrl(&mut window, Key::S);
    type_text(&mut window, "Nomes");
    press(&mut window, Key::Enter);
    settle(&mut window);
    window.state_mut().remember(None);
    drop(window);

    let mut window = open();
    assert_eq!(tab_names(&window), ["pessoas", "Nomes"]);
    let query = session(&mut window).active_query().unwrap();
    assert_eq!(query.saved.as_deref(), Some("Nomes"));
    let runs = window.state().library().runs(&path);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].sql, "SELECT nome FROM pessoas");
    assert_eq!(runs[0].outcome, "3 linhas");
    assert!(library::beside(&dir.join("gui.json")).exists());
    assert!(Settings::load(&dir.join("gui.json")).together);
}

// -------------------------------------------------------------- history

#[test]
fn what_was_run_is_found_and_used_again() {
    let mut window = shop_window(Theme::Light);
    run_sql(&mut window, "SELECT id FROM clientes");
    run_sql(&mut window, "SELECT sensor FROM leituras");
    run_sql(&mut window, "SELECT nada FROM notas");
    press_with(&mut window, ctrl_shift(), Key::H);
    assert_eq!(focused(&window).as_deref(), Some("Buscar no histórico"));
    let line = |window: &Window, sql: &str| {
        let nodes = window.query_all_by_role_and_label(Role::ListBoxOption, sql);
        nodes.count()
    };
    assert_eq!(line(&window, "SELECT nada FROM notas"), 1);
    type_text(&mut window, "SENSOR");
    assert_eq!(line(&window, "SELECT nada FROM notas"), 0);
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(text(&mut window), "SELECT sensor FROM leituras");
    assert_eq!(tab_names(&window).len(), 5, "in a query of its own");

    // In an empty one, it goes there.
    session(&mut window).open_query("");
    settle(&mut window);
    press_with(&mut window, ctrl_shift(), Key::H);
    press(&mut window, Key::ArrowDown);
    press(&mut window, Key::ArrowDown);
    click(&mut window, "Usar");
    assert_eq!(text(&mut window), "SELECT id FROM clientes");
    assert_eq!(tab_names(&window).len(), 6);
    assert_eq!(focused(&window).as_deref(), Some("Comando SQL"));
}

#[test]
fn the_history_can_be_cleared() {
    let mut window = query("SELECT id FROM clientes");
    ctrl(&mut window, Key::Enter);
    click(&mut window, "Histórico");
    click(&mut window, "Limpar histórico");
    let path = session(&mut window).path.clone();
    let runs = |window: &Window| window.state().library().runs(&path).len();
    window.get_by_label_contains("O histórico deste banco tem 1 execução.");
    // Enter on the button that has the keyboard changes nothing.
    press(&mut window, Key::Enter);
    window.get_by_label("Buscar no histórico");
    assert_eq!(runs(&window), 1);
    click(&mut window, "Limpar histórico");
    press(&mut window, Key::Escape);
    window.get_by_label("Buscar no histórico");
    assert_eq!(runs(&window), 1);
    click(&mut window, "Limpar histórico");
    click(&mut window, "Limpar");
    window.get_by_label("Buscar no histórico");
    assert_eq!(runs(&window), 0);
    press(&mut window, Key::Escape);
    assert!(window.query_by_label("Buscar no histórico").is_none());
}

#[test]
fn the_history_tells_what_was_not_kept() {
    let mut window = query("BEGIN; INSERT INTO notas VALUES ('x')");
    all(&mut window);
    let last = |window: &mut Window| {
        let path = session(window).path.clone();
        window.state().library().runs(&path)[0].clone()
    };
    let run = last(&mut window);
    assert!(run.failed && run.outcome.contains("não teve COMMIT"));
    let query = session(&mut window).active_query().unwrap();
    query.editor.text += "; ROLLBACK";
    all(&mut window);
    let run = last(&mut window);
    assert!(!run.failed, "it was asked for");
    assert_eq!(
        outcomes(&mut window)[1..],
        ["1 linha inserida. (desfeito)", "Transação desfeita."]
    );
    window.get_by_label("2  INSERT desfeito");
}

#[test]
fn two_windows_keep_each_its_own_queries() {
    let dir = TempDir::new("windows");
    let (a, b) = (dir.join("a.ferrous"), dir.join("b.ferrous"));
    people_file(&a);
    people_file(&b);
    let open = || App::new(Some(dir.join("gui.json")));
    // Both start before either has written anything.
    let (mut one, mut two) = (open(), open());
    one.open(&egui::Context::default(), &a);
    two.open(&egui::Context::default(), &b);
    let (mut one, mut two) = (show(one, Theme::Light), show(two, Theme::Light));
    for (window, name) in [(&mut one, "Da primeira"), (&mut two, "Da segunda")] {
        run_sql(window, "SELECT id FROM pessoas");
        ctrl(window, Key::S);
        type_text(window, name);
        press(window, Key::Enter);
    }
    run_sql(&mut one, "SELECT nome FROM pessoas");
    one.state_mut().remember(None);
    two.state_mut().remember(None);
    drop((one, two));

    let library = library::Library::load(&library::beside(&dir.join("gui.json")));
    assert_eq!(library.saved(&a)[0].name, "Da primeira");
    assert_eq!(library.runs(&a).len(), 2);
    assert_eq!(library.saved(&b)[0].name, "Da segunda");
    let mut settings = Settings::load(&dir.join("gui.json"));
    settings.recent.sort_by(|a, b| a.path.cmp(&b.path));
    let tabs: Vec<usize> = settings.recent.iter().map(|one| one.tabs.len()).collect();
    assert_eq!(tabs, [3, 2], "a table and the queries");
}

/// What another window saved is there when its database is opened here.
#[test]
fn a_database_takes_its_queries_to_another_window() {
    let dir = TempDir::new("passed");
    let path = dir.join("a.ferrous");
    people_file(&path);
    let open = || App::new(Some(dir.join("gui.json")));
    let (mut one, mut two) = (open(), open());
    one.open(&egui::Context::default(), &path);
    let mut one = show(one, Theme::Light);
    run_sql(&mut one, "SELECT id FROM pessoas");
    ctrl(&mut one, Key::S);
    type_text(&mut one, "Pessoas");
    press(&mut one, Key::Enter);
    one.state_mut().remember(None);
    drop(one);

    two.open(&egui::Context::default(), &path);
    let mut two = show(two, Theme::Light);
    settle(&mut two);
    assert!(tab_names(&two).contains(&"Pessoas".to_string()));
    assert_eq!(text(&mut two), "SELECT id FROM pessoas");
    assert_eq!(two.state().library().runs(&path).len(), 1);
}

#[test]
fn the_history_is_of_each_database() {
    let dir = TempDir::new("shelves");
    let (a, b) = (dir.join("a.ferrous"), dir.join("b.ferrous"));
    people_file(&a);
    people_file(&b);
    let mut app = App::new(Some(dir.join("gui.json")));
    app.open(&egui::Context::default(), &a);
    let mut window = show(app, Theme::Light);
    run_sql(&mut window, "SELECT id FROM pessoas");
    assert_eq!(window.state().library().runs(&a).len(), 1);
    assert!(window.state().library().runs(&b).is_empty());
}

// ---------------------------------------------------------------- copying

#[test]
fn the_rows_of_a_result_are_copied_and_pasted_in_a_table() {
    let mut window = query("SELECT nome FROM clientes WHERE id < 3 ORDER BY id");
    ctrl(&mut window, Key::Enter);
    let query = session(&mut window).active_query().unwrap();
    let Ok(Answer::Rows(_)) = &query.script.steps[0].result else {
        panic!("rows were expected");
    };
    press(&mut window, Key::F6);
    ctrl(&mut window, Key::A);
    window.event(Event::Copy);
    window.run_ok();
    session(&mut window).open_table("notas");
    settle(&mut window);
    press(&mut window, Key::Insert);
    window.event(Event::Paste(
        "Bento Montenegro\nConceição Toledo\n".to_string(),
    ));
    settle(&mut window);
    assert_eq!(pending_sql(&mut window).len(), 2);
}

#[test]
fn a_query_goes_on_working_in_a_small_window() {
    let mut app = App::new(None);
    app.show_database(Path::new("/dados/loja.ferrous"), shop());
    let mut window = show_sized(app, Theme::Light, egui::vec2(720.0, 480.0));
    session(&mut window).open_query(THREE);
    settle(&mut window);
    all(&mut window);
    for step in &mut session(&mut window).active_query().unwrap().script.steps {
        step.took = std::time::Duration::from_millis(2);
    }
    past(&mut window);
    window.run_ok();
    window.snapshot("sql-pequena");
    press_with(&mut window, ctrl_shift(), Key::H);
    window.snapshot("historico-pequena");
}
