//! Opening and closing databases, menus, tabs, shortcuts and what is
//! remembered, driven without a display.

mod common;

use std::path::Path;

use common::*;
use egui::{accesskit::Role, Event, Key, Modifiers, Theme};
use egui_kittest::{kittest::Queryable as _, SnapshotResults};
use ferrous_db::FerrousDB;
use ferrous_gui::{
    app::{App, Content},
    settings::{SavedTab, Settings, ThemeChoice},
};

fn shift() -> Modifiers {
    Modifiers::COMMAND | Modifiers::SHIFT
}

/// A window that remembers things in `dir` and picks the given files.
fn window_in(dir: &TempDir, picks: &[&Path]) -> Window {
    let app = App::new(Some(dir.join("gui.json"))).with_picker(picker(&answers(picks)));
    show(app, Theme::Light)
}

// ---------------------------------------------------------------- looks

#[test]
fn looks_right() {
    let dir = TempDir::new("looks");
    let mut results = SnapshotResults::new();
    for (mode, name) in [
        (Theme::Light, "inicio-claro"),
        (Theme::Dark, "inicio-escuro"),
    ] {
        let mut settings = Settings {
            theme: match mode {
                Theme::Light => ThemeChoice::Light,
                Theme::Dark => ThemeChoice::Dark,
            },
            ..Default::default()
        };
        for path in ["/dados/antigo.ferrous", "/dados/vendas/estoque.ferrous"] {
            settings.opened(Path::new(path));
        }
        settings
            .save(&Settings::default(), &dir.join("gui.json"))
            .unwrap();
        let mut window = show(App::new(Some(dir.join("gui.json"))), mode);
        window.snapshot(name);
        results.extend_harness(&mut window);
    }

    let mut window = empty_window();
    window.snapshot("inicio-vazio");
    results.extend_harness(&mut window);

    let mut window = shop_window(Theme::Light);
    press(&mut window, Key::F10);
    press(&mut window, Key::ArrowDown);
    for _ in 0..5 {
        press(&mut window, Key::ArrowRight);
    }
    window.snapshot("menu-claro");
    press(&mut window, Key::Escape);
    press(&mut window, Key::F1);
    window.snapshot("atalhos-claro");
    results.extend_harness(&mut window);

    let mut window = shop_window(Theme::Dark);
    run_sql(
        &mut window,
        "SELECT cidade, COUNT(*) AS clientes, MAX(idade) AS maior\nFROM clientes\nGROUP BY cidade\nORDER BY clientes DESC, cidade",
    );
    // The time it took is not the same in every run.
    if let Content::Query(query) = &mut session(&mut window).active_tab_mut().unwrap().content {
        query.script.steps[0].took = std::time::Duration::from_millis(3);
    }
    window.run_ok();
    window.snapshot("resultado-escuro");
    run_sql(&mut window, "SELECT nada FROM clientes");
    window.snapshot("erro-escuro");
    results.extend_harness(&mut window);

    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 1, 1);
    press(&mut window, Key::Delete);
    ctrl(&mut window, Key::S);
    window.snapshot("gravar-falhou-claro");
    ctrl(&mut window, Key::W);
    window.snapshot("nao-gravadas-claro");
    results.extend_harness(&mut window);

    let mut app = App::new(None);
    app.show_database(Path::new("/dados/novo.ferrous"), FerrousDB::in_memory());
    let mut window = show(app, Theme::Light);
    window.snapshot("banco-vazio");
    results.extend_harness(&mut window);

    let mut window = window_in(&dir, &[&dir.join("sumiu.ferrous")]);
    ctrl(&mut window, Key::O);
    window.snapshot("abrir-falhou");
    results.extend_harness(&mut window);

    let mut app = App::new(None);
    app.show_database(Path::new("/dados/loja.ferrous"), shop());
    let mut window = show_sized(app, Theme::Light, egui::vec2(720.0, 480.0));
    session(&mut window).open_table("leituras");
    for _ in 0..4 {
        ctrl(&mut window, Key::T);
    }
    session(&mut window).open_table("leituras");
    settle(&mut window);
    window.snapshot("janela-pequena");
    results.extend_harness(&mut window);
}

// ------------------------------------------------------ opening and closing

#[test]
fn a_database_is_opened_with_the_keyboard_and_remembered() {
    let dir = TempDir::new("open");
    let path = dir.join("pessoas.ferrous");
    people_file(&path);
    let mut window = window_in(&dir, &[&path]);
    assert!(window.state().session().is_none());

    ctrl(&mut window, Key::O);
    assert_eq!(active_name(&window), "pessoas");
    window.get_by_label("pessoas, linha 1 de 3, coluna id: 1");
    assert!(window.get_by_role(Role::Grid).is_focused(), "ready to use");
    assert_eq!(window.state().settings().recent[0].path, path);

    // The file is locked while it is open here, and free after.
    assert!(FerrousDB::open(&path).is_err());
    press(&mut window, Key::F10);
    for _ in 0..3 {
        press(&mut window, Key::ArrowDown);
    }
    assert_eq!(
        focused(&window).as_deref(),
        Some("Menu Arquivo, Fechar banco")
    );
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert!(window.state().session().is_none(), "closed by the menu");
    assert!(FerrousDB::open(&path).is_ok());

    // The recent list has the keyboard, so Enter opens it again.
    assert_eq!(
        focused(&window).as_deref(),
        Some("Recentes, pessoas.ferrous")
    );
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(active_name(&window), "pessoas");
}

#[test]
fn what_cannot_be_opened_is_explained_and_nothing_is_lost() {
    let dir = TempDir::new("refused");
    let good = dir.join("pessoas.ferrous");
    people_file(&good);
    let junk = dir.join("lixo.ferrous");
    std::fs::write(&junk, b"isto nao e um banco").unwrap();
    let locked = dir.join("preso.ferrous");
    people_file(&locked);
    let held = FerrousDB::open(&locked).unwrap();

    let mut window = window_in(&dir, &[&good, &junk, &locked, &good]);
    ctrl(&mut window, Key::O);
    for (why, words) in [
        ("junk", "não é um banco do FerrousDB"),
        ("locked", "já está aberto em outro programa"),
        ("the same", "já está aberto nesta janela"),
    ] {
        ctrl(&mut window, Key::O);
        let notice = window.state().notice().unwrap_or_default().to_string();
        assert!(notice.contains(words), "{why}: {notice}");
        assert_eq!(active_name(&window), "pessoas", "{why}");
    }
    click(&mut window, "Dispensar");
    assert_eq!(window.state().notice(), None);
    drop(held);
}

#[test]
fn giving_up_the_file_dialog_changes_nothing() {
    let dir = TempDir::new("giveup");
    let mut window = window_in(&dir, &[]);
    ctrl(&mut window, Key::O);
    assert!(window.state().session().is_none());
    assert_eq!(window.state().notice(), None);
    assert!(!window.state().is_working());
}

#[test]
fn a_new_database_gets_its_file_with_the_first_table() {
    let dir = TempDir::new("new");
    let mut window = window_in(&dir, &[&dir.join("loja")]);
    ctrl(&mut window, Key::N);
    let path = dir.join("loja.ferrous");
    assert!(window.state().notice().unwrap().contains("Banco novo"));
    assert!(!path.exists());
    assert!(tab_names(&window).is_empty());

    ctrl(&mut window, Key::T);
    type_text(
        &mut window,
        "CREATE TABLE itens (id INTEGER PRIMARY KEY, nome TEXT)",
    );
    ctrl(&mut window, Key::Enter);
    assert_eq!(outcome(&mut window), "Comando executado.");
    assert!(path.exists());
    assert_eq!(session(&mut window).tables[0].name, "itens");
}

#[test]
fn a_new_database_never_takes_the_place_of_a_file() {
    let dir = TempDir::new("existing");
    let path = dir.join("pessoas.ferrous");
    people_file(&path);
    let before = std::fs::read(&path).unwrap();
    let mut window = window_in(&dir, &[&path]);
    ctrl(&mut window, Key::N);
    let notice = window.state().notice().unwrap();
    assert!(notice.contains("Já existe um arquivo"), "{notice}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn a_recent_database_that_is_gone_can_be_taken_off_the_list() {
    let dir = TempDir::new("gone");
    let mut settings = Settings::default();
    settings.opened(&dir.join("sumiu.ferrous"));
    settings
        .save(&Settings::default(), &dir.join("gui.json"))
        .unwrap();
    let mut window = window_in(&dir, &[]);
    press(&mut window, Key::Enter);
    settle(&mut window);
    let notice = window.state().notice().unwrap();
    assert!(notice.contains("O arquivo não existe"), "{notice}");
    assert!(
        !dir.join("sumiu.ferrous").exists(),
        "not created by opening it"
    );

    assert_eq!(focused(&window).as_deref(), Some("Recentes, sumiu.ferrous"));
    press(&mut window, Key::Delete);
    assert!(window.state().settings().recent.is_empty());
    assert!(Settings::load(&dir.join("gui.json")).recent.is_empty());
}

#[test]
fn a_dropped_file_is_opened() {
    #[derive(Debug)]
    struct File(std::path::PathBuf);
    impl egui::DroppedFile for File {
        fn path(&self) -> &Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            Err("not read".to_string())
        }
    }
    let dir = TempDir::new("drop");
    let path = dir.join("pessoas.ferrous");
    people_file(&path);
    let mut window = window_in(&dir, &[]);
    window.input_mut().dropped_files = vec![std::sync::Arc::new(File(path))];
    window.step();
    settle(&mut window);
    assert_eq!(active_name(&window), "pessoas");
}

// ---------------------------------------------------------------- saving

#[test]
fn saved_changes_are_in_the_file() {
    let dir = TempDir::new("save");
    let path = dir.join("pessoas.ferrous");
    people_file(&path);
    let mut window = window_in(&dir, &[&path]);
    ctrl(&mut window, Key::O);
    focus_cell(&mut window, 1, 1);
    type_text(&mut window, "Ivone");
    press(&mut window, Key::Enter);
    press_with(&mut window, Modifiers::SHIFT, Key::Delete);
    // Typed and not confirmed: saving keeps it too.
    focus_cell(&mut window, 0, 1);
    type_text(&mut window, "Anabela");
    ctrl(&mut window, Key::S);
    assert_eq!(window.state().notice(), Some("3 alterações gravadas."));
    assert!(pending_sql(&mut window).is_empty());
    assert!(window.get_by_role(Role::Grid).is_focused());
    drop(window);

    let db = FerrousDB::open(&path).unwrap();
    let rows = db.query("SELECT nome FROM pessoas ORDER BY id").unwrap();
    let names: Vec<String> = (rows.rows.iter())
        .map(|row| row[0].as_ref().unwrap().get_value())
        .collect();
    assert_eq!(names, ["Anabela", "Ivone"]);
}

#[test]
fn a_change_that_breaks_a_rule_is_shown_and_nothing_is_written() {
    let dir = TempDir::new("fail");
    let path = dir.join("pessoas.ferrous");
    people_file(&path);
    let before = std::fs::read(&path).unwrap();
    let mut window = window_in(&dir, &[&path]);
    ctrl(&mut window, Key::O);
    focus_cell(&mut window, 0, 1);
    type_text(&mut window, "Outra");
    press(&mut window, Key::Enter);
    focus_cell(&mut window, 2, 1);
    press(&mut window, Key::Delete);
    click(&mut window, "Gravar 2 alterações");
    window.get_by_label("Nada foi gravado. A coluna nome não pode ficar sem valor.");
    assert_eq!(pending_sql(&mut window).len(), 2, "the changes still wait");
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let (table, _) = session(&mut window).active_table().unwrap();
    assert_eq!(table.failed.as_ref().unwrap().change, Some(1));
}

#[test]
fn a_failure_in_another_tab_is_shown_there() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 1, 1);
    press(&mut window, Key::Delete);
    session(&mut window).open_table("leituras");
    settle(&mut window);
    focus_cell(&mut window, 0, 1);
    type_text(&mut window, "forno-99");
    press(&mut window, Key::Enter);
    ctrl(&mut window, Key::Q);
    window.get_by_label("Nas tabelas clientes (1 alteração), leituras (1 alteração).");
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(active_name(&window), "clientes");
    window.get_by_label("Nada foi gravado. A coluna nome não pode ficar sem valor.");
    assert!(!window.state().is_leaving());
    session(&mut window).activate(1);
    settle(&mut window);
    assert_eq!(
        pending_sql(&mut window).len(),
        1,
        "the other one waits as well"
    );
}

fn change_first_name(window: &mut Window) {
    focus_cell(window, 0, 1);
    type_text(window, "Outra");
    press(window, Key::Enter);
}

#[test]
fn closing_with_changes_asks_first() {
    let dir = TempDir::new("unsaved");
    let path = dir.join("pessoas.ferrous");
    people_file(&path);
    let mut window = window_in(&dir, &[&path]);
    ctrl(&mut window, Key::O);
    change_first_name(&mut window);

    ctrl(&mut window, Key::W);
    window.get_by_label("Na tabela pessoas (1 alteração).");
    assert_eq!(focused(&window).as_deref(), Some("Gravar"));
    press(&mut window, Key::Escape);
    assert!(window.get_by_role(Role::Grid).is_focused());
    assert_eq!(tab_names(&window), ["pessoas"], "Esc gives up closing");
    assert_eq!(pending_sql(&mut window).len(), 1);

    // The shortcuts of the window wait for the answer.
    ctrl(&mut window, Key::W);
    ctrl(&mut window, Key::T);
    assert_eq!(tab_names(&window), ["pessoas"]);
    press(&mut window, Key::ArrowRight);
    assert_eq!(focused(&window).as_deref(), Some("Descartar"));
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert!(tab_names(&window).is_empty());

    press_with(&mut window, shift(), Key::T);
    settle(&mut window);
    assert_eq!(tab_names(&window), ["pessoas"], "the closed tab comes back");
    assert!(pending_sql(&mut window).is_empty());

    change_first_name(&mut window);
    ctrl(&mut window, Key::W);
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert!(tab_names(&window).is_empty(), "saved and closed");
    drop(window);
    let db = FerrousDB::open(&path).unwrap();
    let rows = db.query("SELECT nome FROM pessoas WHERE id = 1").unwrap();
    assert_eq!(rows.rows[0][0].as_ref().unwrap().get_value(), "Outra");
}

#[test]
fn the_window_does_not_close_over_changes() {
    let mut window = shop_window(Theme::Light);
    assert!(!close_window(&mut window), "there is nothing to ask");
    focus_cell(&mut window, 0, 3);
    press(&mut window, Key::Delete);
    assert!(close_window(&mut window));
    window.get_by_label("Há alterações não gravadas");
    press(&mut window, Key::Escape);
    assert!(!window.state().is_leaving());

    // Text that is not confirmed yet counts as well.
    click(&mut window, "Descartar");
    focus_cell(&mut window, 0, 3);
    type_text(&mut window, "Goiânia");
    assert!(close_window(&mut window));
    press(&mut window, Key::ArrowRight);
    press(&mut window, Key::Enter);
    assert!(window.state().is_leaving());
}

#[test]
fn opening_another_database_keeps_the_changes_if_it_fails() {
    let dir = TempDir::new("swap");
    let path = dir.join("pessoas.ferrous");
    people_file(&path);
    let junk = dir.join("lixo.ferrous");
    std::fs::write(&junk, b"isto nao e um banco").unwrap();
    let mut window = window_in(&dir, &[&path, &junk]);
    ctrl(&mut window, Key::O);
    change_first_name(&mut window);
    ctrl(&mut window, Key::O);
    press(&mut window, Key::ArrowRight);
    assert_eq!(focused(&window).as_deref(), Some("Descartar"));
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert!(window.state().notice().unwrap().contains("lixo.ferrous"));
    assert_eq!(pending_sql(&mut window).len(), 1);
}

// ---------------------------------------------------------------- queries

#[test]
fn queries_show_rows_messages_and_errors() {
    let mut window = shop_window(Theme::Light);
    run_sql(&mut window, "SELECT * FROM clientes WHERE id <= 12");
    assert_eq!(outcome(&mut window), "12 linhas");
    window.get_by_label("Resultado, linha 1 de 12, coluna id: 1");

    run_sql(&mut window, "INSERT INTO notas VALUES ('a'), ('b')");
    assert_eq!(outcome(&mut window), "2 linhas inseridas.");
    let notes = session(&mut window)
        .tables
        .iter()
        .find(|t| t.name == "notas");
    assert_eq!(notes.unwrap().rows, 2, "the list is up to date");

    run_sql(&mut window, "SELECT nada FROM clientes");
    assert_eq!(outcome(&mut window), "erro: A coluna nada não existe.");
    run_sql(&mut window, "BEGIN");
    assert_eq!(outcome(&mut window), "Transação aberta.");
    // None is left open.
    window.get_by_label("A transação não teve COMMIT, e por isso foi desfeita.");
}

#[test]
fn a_query_can_have_any_number_for_a_name() {
    let mut window = shop_window(Theme::Light);
    for name in ["Consulta 18446744073709551615", "Consulta 7", "Consulta -1"] {
        session(&mut window).open_saved(&SavedTab::Query {
            name: name.to_string(),
            text: "x".to_string(),
            saved: None,
        });
    }
    session(&mut window).open_query("");
    settle(&mut window);
    assert_eq!(tab_names(&window).last().unwrap(), "Consulta 8");
}

#[test]
fn a_result_cannot_be_edited() {
    let mut window = shop_window(Theme::Light);
    run_sql(&mut window, "SELECT * FROM clientes");
    press(&mut window, Key::F6);
    assert_eq!(
        focused(&window).as_deref(),
        Some("Resultado, linha 1 de 2.000, coluna id: 1")
    );
    for key in [Key::Delete, Key::Insert] {
        press(&mut window, key);
    }
    type_text(&mut window, "x");
    assert!(window.query_by_role(Role::TextInput).is_none());
    // Enter shows the whole text, to be read.
    press(&mut window, Key::Enter);
    assert_eq!(focused(&window).as_deref(), Some("id, linha 1"));
    assert!(window.query_by_label("Aplicar").is_none());
    press(&mut window, Key::Escape);
    press(&mut window, Key::ArrowDown);
    window.get_by_label("Resultado, linha 2 de 2.000, coluna id: 2");
}

#[test]
fn a_statement_that_writes_waits_for_the_changes_in_the_grid() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 0, 3);
    press(&mut window, Key::Delete);
    run_sql(&mut window, "DELETE FROM clientes WHERE id = 1");
    assert!(outcome(&mut window).contains("não gravadas"));
    assert_eq!(session(&mut window).tables[0].rows, CUSTOMERS);
    run_sql(&mut window, "SELECT id FROM clientes WHERE id <= 2");
    assert_eq!(outcome(&mut window), "2 linhas", "reading is fine");
}

#[test]
fn tabs_follow_what_statements_do_to_their_tables() {
    let mut window = shop_window(Theme::Light);
    session(&mut window).open_table("notas");
    run_sql(&mut window, "DROP TABLE notas");
    assert_eq!(tab_names(&window), ["clientes", "Consulta 1"]);
    run_sql(&mut window, "DROP TABLE clientes");
    run_sql(&mut window, "CREATE TABLE clientes (so TEXT)");
    session(&mut window).open_table("clientes");
    settle(&mut window);
    window.get_by_label("clientes, sem linhas");
}

// ------------------------------------------------- the keyboard everywhere

#[test]
fn f6_goes_around_the_parts_of_the_window() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 0, 3);
    press(&mut window, Key::Delete);
    let mut seen = Vec::new();
    for _ in 0..5 {
        press(&mut window, Key::F6);
        seen.push(focused(&window).unwrap_or_default());
    }
    assert_eq!(
        seen,
        [
            "Gravar 1 alteração",
            "Alterações, 1 de 1, UPDATE clientes SET cidade = NULL WHERE id = 1;",
            "Objetos do banco, clientes, 2.000",
            "Abas, clientes",
            "clientes, linha 1 de 2.000, coluna cidade: NULL",
        ]
    );
    press_with(&mut window, Modifiers::SHIFT, Key::F6);
    assert_eq!(focused(&window).as_deref(), Some("Abas, clientes"));
}

/// Puts the keyboard in the list of objects.
fn focus_objects(window: &mut Window) {
    let label = |window: &Window| focused(window).unwrap_or_default();
    for _ in 0..4 {
        if label(window).starts_with("Objetos") {
            return;
        }
        press(window, Key::F6);
    }
    panic!("the list was not reached");
}

#[test]
fn the_list_of_objects_works_with_the_keyboard() {
    let mut window = shop_window(Theme::Light);
    focus_objects(&mut window);
    assert_eq!(
        focused(&window).as_deref(),
        Some("Objetos do banco, clientes, 2.000")
    );
    press(&mut window, Key::ArrowDown);
    assert_eq!(
        focused(&window).as_deref(),
        Some("Objetos do banco, leituras, 1.000")
    );
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(active_name(&window), "leituras");
    assert!(window.get_by_role(Role::Grid).is_focused());

    // A letter goes to the next name that starts with it.
    focus_objects(&mut window);
    type_text(&mut window, "p");
    assert_eq!(
        focused(&window).as_deref(),
        Some("Objetos do banco, por_cidade, clientes.cidade")
    );
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(active_name(&window), "clientes");
    assert_eq!(grid(&mut window).cursor().column, 3, "the indexed column");
}

#[test]
fn tabs_work_with_the_keyboard() {
    let mut window = shop_window(Theme::Light);
    session(&mut window).open_table("leituras");
    ctrl(&mut window, Key::T);
    assert_eq!(tab_names(&window), ["clientes", "leituras", "Consulta 1"]);
    ctrl(&mut window, Key::Tab);
    assert_eq!(active_name(&window), "clientes");
    press_with(&mut window, shift(), Key::Tab);
    assert_eq!(active_name(&window), "Consulta 1");
    ctrl(&mut window, Key::PageUp);
    assert_eq!(active_name(&window), "leituras");
    assert!(window.get_by_role(Role::Grid).is_focused());

    press_with(&mut window, Modifiers::SHIFT, Key::F6);
    assert_eq!(focused(&window).as_deref(), Some("Abas, leituras"));
    press(&mut window, Key::ArrowLeft);
    assert_eq!(
        focused(&window).as_deref(),
        Some("Abas, clientes"),
        "still in the strip"
    );
    press(&mut window, Key::End);
    assert_eq!(active_name(&window), "Consulta 1");
    press(&mut window, Key::Delete);
    settle(&mut window);
    assert_eq!(tab_names(&window), ["clientes", "leituras"]);
    ctrl(&mut window, Key::W);
    ctrl(&mut window, Key::W);
    assert!(tab_names(&window).is_empty());
    press_with(&mut window, shift(), Key::T);
    settle(&mut window);
    assert_eq!(tab_names(&window), ["clientes"]);
}

/// The pointer over a button is also over what the button belongs to.
#[test]
fn buttons_that_show_under_the_pointer_can_be_clicked() {
    let mut window = shop_window(Theme::Light);
    session(&mut window).open_table("leituras");
    settle(&mut window);
    hover(&mut window, "Aba clientes");
    click(&mut window, "Fechar aba clientes");
    assert_eq!(tab_names(&window), ["leituras"]);

    let dir = TempDir::new("forget");
    let mut settings = Settings::default();
    settings.opened(&dir.join("um.ferrous"));
    settings.opened(&dir.join("dois.ferrous"));
    settings
        .save(&Settings::default(), &dir.join("gui.json"))
        .unwrap();
    let mut window = window_in(&dir, &[]);
    hover(&mut window, "um.ferrous");
    click(&mut window, "Remover um.ferrous da lista");
    assert_eq!(window.state().settings().recent.len(), 1);
    assert_eq!(window.state().notice(), None, "it was not opened");
}

#[test]
fn menus_work_with_the_keyboard_and_give_it_back() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 4, 2);
    press(&mut window, Key::F10);
    assert_eq!(focused(&window).as_deref(), Some("Menu Arquivo"));
    press(&mut window, Key::ArrowRight);
    assert_eq!(focused(&window).as_deref(), Some("Menu Editar"));
    press(&mut window, Key::ArrowDown);
    // With nothing to undo or save, the first line that can be chosen is
    // another.
    assert_eq!(focused(&window).as_deref(), Some("Menu Editar, Copiar"));
    press(&mut window, Key::ArrowUp);
    assert_eq!(
        focused(&window).as_deref(),
        Some("Menu Editar, Buscar e trocar"),
        "it goes around"
    );
    for _ in 0..2 {
        press(&mut window, Key::ArrowUp);
    }
    assert_eq!(
        focused(&window).as_deref(),
        Some("Menu Editar, Excluir linha")
    );
    press(&mut window, Key::ArrowLeft);
    assert_eq!(
        focused(&window).as_deref(),
        Some("Menu Arquivo, Novo banco…")
    );
    press(&mut window, Key::Escape);
    assert_eq!(focused(&window).as_deref(), Some("Menu Arquivo"));
    press(&mut window, Key::Escape);
    assert!(window.get_by_role(Role::Grid).is_focused());

    press(&mut window, Key::F10);
    press(&mut window, Key::ArrowRight);
    press(&mut window, Key::Enter);
    for _ in 0..3 {
        press(&mut window, Key::ArrowUp);
    }
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(
        pending_sql(&mut window),
        ["DELETE FROM clientes WHERE id = 5;"]
    );
    assert!(window.get_by_role(Role::Grid).is_focused());
}

#[test]
fn menus_work_with_the_mouse() {
    let mut window = shop_window(Theme::Light);
    click(&mut window, "Exibir");
    click(&mut window, "Tema escuro");
    assert_eq!(window.state().settings().theme, ThemeChoice::Dark);
    assert!(
        window.query_by_label("Tema escuro").is_none(),
        "the menu closed"
    );

    click(&mut window, "Arquivo");
    window.get_by_label("Sair");
    let outside = egui::pos2(700.0, 500.0);
    for pressed in [true, false] {
        window.event(Event::PointerMoved(outside));
        window.event(Event::PointerButton {
            pos: outside,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        window.run_ok();
    }
    assert!(
        window.query_by_label("Sair").is_none(),
        "a click outside closes it"
    );
}

#[test]
fn a_command_that_does_nothing_now_cannot_be_used() {
    let mut window = empty_window();
    click(&mut window, "Editar");
    click(&mut window, "Gravar alterações");
    // The line is off, so the menu is still there.
    window.get_by_label("Gravar alterações");
    for key in [Key::S, Key::W, Key::T, Key::Enter, Key::Tab] {
        ctrl(&mut window, key);
    }
    assert!(window.state().session().is_none());
}

#[test]
fn the_list_of_shortcuts_opens_and_gives_the_keyboard_back() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 0, 0);
    press(&mut window, Key::F1);
    window.get_by_label("Na grade");
    assert_eq!(focused(&window).as_deref(), Some("Fechar"));
    // Neither the arrows nor Tab reach what is behind it.
    for key in [Key::ArrowUp, Key::ArrowDown, Key::Tab, Key::Tab] {
        press(&mut window, key);
        assert!(!window.get_by_role(Role::Grid).is_focused());
    }
    press(&mut window, Key::Escape);
    assert!(window.query_by_label("Na grade").is_none());
    assert!(window.get_by_role(Role::Grid).is_focused());
}

// ------------------------------------------------------------- remembering

#[test]
fn tabs_theme_and_texts_come_back() {
    let dir = TempDir::new("remember");
    let path = dir.join("pessoas.ferrous");
    people_file(&path);
    let mut window = window_in(&dir, &[&path]);
    ctrl(&mut window, Key::O);
    session(&mut window).open_query("SELECT nome FROM pessoas");
    settle(&mut window);
    click(&mut window, "Exibir");
    click(&mut window, "Tema escuro");
    ctrl(&mut window, Key::Plus);
    ctrl(&mut window, Key::B);
    window.state_mut().remember(None);
    drop(window);

    let settings = Settings::load(&dir.join("gui.json"));
    assert_eq!(settings.theme, ThemeChoice::Dark);
    assert_eq!(settings.zoom, 1.1);
    assert!(!settings.sidebar);
    assert_eq!(
        settings.recent[0].tabs,
        [
            SavedTab::Table("pessoas".to_string()),
            SavedTab::Query {
                name: "Consulta 1".to_string(),
                text: "SELECT nome FROM pessoas".to_string(),
                saved: None,
            },
        ]
    );

    let mut window = window_in(&dir, &[]);
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(tab_names(&window), ["pessoas", "Consulta 1"]);
    assert_eq!(active_name(&window), "Consulta 1");
    ctrl(&mut window, Key::T);
    assert_eq!(active_name(&window), "Consulta 2", "names do not repeat");
}

#[test]
fn a_tab_of_a_table_that_is_gone_is_left_out() {
    let dir = TempDir::new("stale");
    let path = dir.join("pessoas.ferrous");
    people_file(&path);
    let mut settings = Settings::default();
    settings.opened(&path);
    settings.keep_tabs(&path, vec![SavedTab::Table("sumiu".to_string())], 7);
    settings
        .save(&Settings::default(), &dir.join("gui.json"))
        .unwrap();
    let mut window = window_in(&dir, &[]);
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(tab_names(&window), ["pessoas"]);
}

#[test]
fn many_tables_can_be_filtered_and_many_tabs_fit() {
    let mut db = FerrousDB::in_memory();
    for n in 0..40 {
        db.execute(&format!("CREATE TABLE tabela_{n:02} (a INTEGER)"))
            .unwrap();
    }
    let mut app = App::new(None);
    app.show_database(Path::new("/dados/grande.ferrous"), db);
    let mut window = show(app, Theme::Light);
    for n in 0..40 {
        session(&mut window).open_table(&format!("tabela_{n:02}"));
    }
    settle(&mut window);
    window.get_by_label("Aba tabela_39");
    assert!(
        window.query_by_label("Aba tabela_00").is_none(),
        "scrolled away"
    );
    click(&mut window, "Mais abas");
    window.snapshot("muitas-abas");
    press(&mut window, Key::Escape);

    window.get_by_label("Filtrar tabelas").focus();
    window.run_ok();
    type_text(&mut window, "_3");
    let shown = window.query_all_by_role(Role::TreeItem).count();
    assert_eq!(shown, 10);
}
