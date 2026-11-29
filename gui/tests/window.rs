//! The grid, the review of changes and the SQL editor in the whole window,
//! driven without a display.

mod common;

use common::*;
use egui::{accesskit::Role, Event, Key, Modifiers, Theme};
use egui_kittest::{kittest::Queryable as _, SnapshotResults};
use ferrous_gui::grid::CellPos;

/// Leaves an edit, a deletion and a new row waiting.
fn with_changes(window: &mut Window) {
    focus_cell(window, 2, 3);
    type_text(window, "Caruaru");
    press(window, Key::Enter);
    focus_cell(window, 5, 3);
    press_with(window, Modifiers::SHIFT, Key::Delete);
    focus_cell(window, 2, 3);
}

#[test]
fn looks_right_in_light_and_dark() {
    let mut results = SnapshotResults::new();
    let mut light = shop_window(Theme::Light);
    light.snapshot("dados-claro");
    with_changes(&mut light);
    light.snapshot("alteracoes-claro");
    results.extend_harness(&mut light);

    let mut dark = shop_window(Theme::Dark);
    with_changes(&mut dark);
    dark.snapshot("alteracoes-escuro");
    results.extend_harness(&mut dark);

    for (mode, name) in [(Theme::Light, "sql-claro"), (Theme::Dark, "sql-escuro")] {
        let mut sql = shop_window(mode);
        let text = "SELECT cidade, COUNT(*) AS clientes\nFROM clientes\nWHERE ativo = true AND cidade IS NOT NULL\nGROUP BY cidade\nORDER BY cidade";
        session(&mut sql).open_query(text);
        settle(&mut sql);
        press_with(&mut sql, Modifiers::COMMAND, Key::End);
        type_text(&mut sql, ", cli");
        sql.snapshot(name);
        results.extend_harness(&mut sql);
    }
}

#[test]
fn an_edit_waits_until_it_is_written() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 2, 3);
    type_text(&mut window, "Goiânia");
    assert!(grid(&mut window).is_editing());
    press(&mut window, Key::Enter);
    assert_eq!(
        pending_sql(&mut window),
        ["UPDATE clientes SET cidade = 'Goiânia' WHERE id = 3;"]
    );
    // Enter went down one row and the keyboard is still in the grid.
    let cursor = grid(&mut window).cursor();
    assert_eq!(cursor, CellPos { row: 3, column: 3 });
    press(&mut window, Key::ArrowDown);
    assert_eq!(grid(&mut window).cursor().row, 4);

    click(&mut window, "Descartar");
    assert_eq!(pending_sql(&mut window), [""; 0]);
}

/// The grid never covers the panel below it, whatever the number of changes.
#[test]
fn the_review_panel_takes_its_own_clicks() {
    for changes in 1..=7 {
        let mut window = shop_window(Theme::Light);
        for row in 0..changes {
            focus_cell(&mut window, row, 0);
            press_with(&mut window, Modifiers::SHIFT, Key::Delete);
        }
        assert_eq!(pending_sql(&mut window).len(), changes);
        let grid = window.get_by_role(Role::Grid).rect();
        let button = window.get_by_label("Descartar").rect();
        assert!(grid.bottom() <= button.top(), "{changes} changes");
        click(&mut window, "Descartar");
        assert!(pending_sql(&mut window).is_empty(), "{changes} changes");
    }
}

#[test]
fn enter_opens_the_editor_and_escape_gives_up() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 0, 1);
    press(&mut window, Key::Enter);
    assert!(grid(&mut window).is_editing());
    type_text(&mut window, "Outro Nome");
    press(&mut window, Key::Escape);
    assert!(!grid(&mut window).is_editing());
    assert!(pending_sql(&mut window).is_empty());
    press(&mut window, Key::ArrowDown);
    assert_eq!(grid(&mut window).cursor().row, 1);
}

/// Looking at a NULL in the editor does not turn it into an empty text.
#[test]
fn closing_the_editor_without_typing_changes_nothing() {
    let mut window = shop_window(Theme::Light);
    let null = (0..CUSTOMERS)
        .find(|&row| {
            let (table, db) = session(&mut window).active_table().unwrap();
            let stored = table.stored(&db);
            ferrous_gui::grid::RowSource::cell(&stored, row, 4).is_none()
        })
        .expect("a customer without age");
    focus_cell(&mut window, null, 4);
    press(&mut window, Key::Enter);
    assert!(grid(&mut window).is_editing());
    press(&mut window, Key::Enter);
    assert!(!grid(&mut window).is_editing());
    assert_eq!(edit_error(&mut window), None);
    assert!(pending_sql(&mut window).is_empty());
}

#[test]
fn accents_typed_as_text_or_composed_reach_the_cell() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 0, 3);
    for piece in ["Ma", "ç", "ã", " É"] {
        type_text(&mut window, piece);
    }
    window.event(Event::Ime(egui::ImeEvent::Commit("ô".to_string())));
    window.run_ok();
    press(&mut window, Key::Enter);
    assert_eq!(
        pending_sql(&mut window),
        ["UPDATE clientes SET cidade = 'Maçã Éô' WHERE id = 1;"]
    );
}

#[test]
fn a_refused_value_keeps_the_editor_open_and_says_why() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 0, 4);
    type_text(&mut window, "trinta");
    press(&mut window, Key::Enter);
    assert!(grid(&mut window).is_editing());
    let error = edit_error(&mut window).expect("an error is shown");
    assert!(error.contains("idade"), "{error}");
    assert!(pending_sql(&mut window).is_empty());

    press(&mut window, Key::Escape);
    assert!(!grid(&mut window).is_editing());
    assert_eq!(edit_error(&mut window), None);
}

#[test]
fn delete_sets_null_and_shift_delete_removes_the_row() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 0, 3);
    press(&mut window, Key::Delete);
    focus_cell(&mut window, 1, 3);
    press_with(&mut window, Modifiers::SHIFT, Key::Delete);
    assert_eq!(
        pending_sql(&mut window),
        [
            "DELETE FROM clientes WHERE id = 2;",
            "UPDATE clientes SET cidade = NULL WHERE id = 1;",
        ]
    );
}

#[test]
fn a_new_row_is_brought_into_view_with_the_keyboard_in_it() {
    let mut window = shop_window(Theme::Light);
    click(&mut window, "Nova linha");
    let cursor = grid(&mut window).cursor();
    let last = CellPos {
        row: CUSTOMERS,
        column: 0,
    };
    assert_eq!(cursor, last);
    assert!(window.get_by_role(Role::Grid).is_focused());
    window.snapshot("linha-nova");

    type_text(&mut window, "9001");
    press(&mut window, Key::Tab);
    type_text(&mut window, "Nilo");
    press(&mut window, Key::Enter);
    assert_eq!(
        pending_sql(&mut window),
        ["INSERT INTO clientes (id, nome) VALUES (9001, 'Nilo');"]
    );
}

#[test]
fn a_table_without_rows_can_get_its_first_one_from_the_keyboard() {
    let mut window = shop_window(Theme::Light);
    session(&mut window).open_table("notas");
    settle(&mut window);
    window.get_by_label("notas, sem linhas");
    assert!(window.get_by_role(Role::Grid).is_focused());
    press(&mut window, Key::Insert);
    type_text(&mut window, "primeira");
    press(&mut window, Key::Enter);
    assert_eq!(
        pending_sql(&mut window),
        ["INSERT INTO notas (texto) VALUES ('primeira');"]
    );
}

#[test]
fn the_keyboard_reaches_the_end_of_the_table_and_can_leave_it() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 0, 0);
    press_with(&mut window, Modifiers::COMMAND, Key::End);
    assert_eq!(grid(&mut window).cursor().row, CUSTOMERS - 1);
    window.snapshot("fim-da-tabela");
    assert!(window.get_by_role(Role::Grid).is_focused());
    press(&mut window, Key::Tab);
    assert!(!window.get_by_role(Role::Grid).is_focused());
}

#[test]
fn the_grid_tells_a_screen_reader_the_current_cell() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 1, 0);
    window.get_by_label("clientes, linha 2 de 2.000, coluna id: 2");
}

#[test]
fn a_completion_is_accepted_with_enter() {
    let mut window = shop_window(Theme::Light);
    session(&mut window).open_query("");
    settle(&mut window);
    assert_eq!(focused(&window).as_deref(), Some("Comando SQL"));
    let editor = |window: &mut Window| {
        let tab = session(window).active_tab_mut().unwrap();
        match &tab.content {
            ferrous_gui::app::Content::Query(query) => (
                query.editor.text.clone(),
                query
                    .editor
                    .popup_items()
                    .into_iter()
                    .map(str::to_string)
                    .collect::<Vec<_>>(),
            ),
            _ => unreachable!(),
        }
    };
    type_text(&mut window, "SELECT cid");
    assert_eq!(editor(&mut window).1, ["cidade"]);
    press(&mut window, Key::Enter);
    assert_eq!(editor(&mut window), ("SELECT cidade".to_string(), vec![]));
    // With the popup closed, Enter is a line break again.
    press(&mut window, Key::Enter);
    assert_eq!(editor(&mut window).0, "SELECT cidade\n");
    type_text(&mut window, "FROM cli");
    press(&mut window, Key::Escape);
    assert_eq!(
        editor(&mut window),
        ("SELECT cidade\nFROM cli".to_string(), vec![])
    );
}

#[test]
fn the_sql_editor_can_be_left_with_the_keyboard() {
    let mut window = shop_window(Theme::Light);
    session(&mut window).open_query("SELECT 1");
    settle(&mut window);
    assert_eq!(focused(&window).as_deref(), Some("Comando SQL"));
    press(&mut window, Key::Tab);
    assert_ne!(focused(&window).as_deref(), Some("Comando SQL"));
}

/// Two letters can arrive in one frame, when the window is late.
#[test]
fn letters_that_arrive_together_are_all_kept() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 0, 3);
    for letter in ["M", "a", "ç", "ã"] {
        window.event(Event::Text(letter.to_string()));
    }
    window.run_ok();
    type_text(&mut window, "s");
    press(&mut window, Key::Enter);
    assert_eq!(
        pending_sql(&mut window),
        ["UPDATE clientes SET cidade = 'Maçãs' WHERE id = 1;"]
    );

    // Enter, the text and Enter again, all at once.
    focus_cell(&mut window, 4, 3);
    let key = |key| Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    };
    for event in [
        key(Key::Enter),
        Event::Text("Cuiabx".to_string()),
        key(Key::Backspace),
        Event::Text("á".to_string()),
        key(Key::Enter),
    ] {
        window.event(event);
    }
    window.run_ok();
    assert!(!grid(&mut window).is_editing());
    assert_eq!(grid(&mut window).cursor().row, 5);
    assert_eq!(
        pending_sql(&mut window)[1],
        "UPDATE clientes SET cidade = 'Cuiabá' WHERE id = 5;"
    );
}

#[test]
fn a_held_key_does_not_go_on_switching_or_adding() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 0, 0);
    let held = |window: &mut Window, key, modifiers| {
        for repeat in [false, true, true, true] {
            window.event(Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat,
                modifiers,
            });
            window.run_ok();
        }
    };
    held(&mut window, Key::Delete, Modifiers::SHIFT);
    assert_eq!(
        pending_sql(&mut window),
        ["DELETE FROM clientes WHERE id = 1;"]
    );
    held(&mut window, Key::D, Modifiers::COMMAND | Modifiers::SHIFT);
    assert!(pending_sql(&mut window).is_empty());
    held(&mut window, Key::Insert, Modifiers::NONE);
    assert_eq!(grid(&mut window).cursor().row, CUSTOMERS, "one new row");
    for _ in 0..3 {
        session(&mut window).open_query("SELECT 1");
    }
    settle(&mut window);
    held(&mut window, Key::W, Modifiers::COMMAND);
    assert_eq!(tab_names(&window).len(), 3, "one tab closed");
}

#[test]
fn cutting_copies_the_cell_and_leaves_null() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 0, 3);
    window.event(Event::Cut);
    window.run_ok();
    assert_eq!(
        pending_sql(&mut window),
        ["UPDATE clientes SET cidade = NULL WHERE id = 1;"]
    );
}

#[test]
fn a_completed_name_gets_the_quotes_it_needs() {
    let mut window = shop_window(Theme::Light);
    run_sql(&mut window, "CREATE TABLE \"minha tabela\" (a INTEGER)");
    session(&mut window).open_query("");
    settle(&mut window);
    type_text(&mut window, "SELECT a FROM min");
    press(&mut window, Key::Enter);
    press(&mut window, Key::Escape);
    let text = match &session(&mut window).active_tab_mut().unwrap().content {
        ferrous_gui::app::Content::Query(query) => query.editor.text.clone(),
        _ => unreachable!(),
    };
    assert_eq!(text, "SELECT a FROM \"minha tabela\"");
}
