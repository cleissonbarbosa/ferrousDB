//! The whole window, driven without a display: what it looks like and what it
//! does with the mouse and the keyboard.

use egui::{Event, Key, Modifiers, Theme};
use egui_kittest::{kittest::Queryable as _, Harness, SnapshotResults};
use ferrous_gui::{
    app::{App, Tab},
    grid::CellPos,
    theme,
};

fn window(mode: Theme) -> Harness<'static, App> {
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1360.0, 820.0))
        .with_theme(mode)
        .with_context_setup(theme::install)
        .wgpu()
        .build_ui_state(|ui, app: &mut App| app.ui(ui), App::new());
    harness.run_ok();
    harness
}

/// Puts the keyboard in the grid, with the cursor on `row` and `column`.
fn focus_cell(harness: &mut Harness<'static, App>, row: usize, column: usize) {
    harness.get_by_role(egui::accesskit::Role::Grid).focus();
    harness.run_ok();
    harness
        .state_mut()
        .grid_mut(0)
        .move_to(CellPos { row, column });
    harness.run_ok();
}

fn press(harness: &mut Harness<'static, App>, key: Key) {
    harness.key_press(key);
    harness.run_ok();
}

fn press_with(harness: &mut Harness<'static, App>, modifiers: Modifiers, key: Key) {
    harness.key_press_modifiers(modifiers, key);
    harness.run_ok();
}

fn type_text(harness: &mut Harness<'static, App>, text: &str) {
    harness.event(Event::Text(text.to_string()));
    harness.run_ok();
}

/// Leaves an edit, a deletion and a new row waiting.
fn with_changes(harness: &mut Harness<'static, App>) {
    focus_cell(harness, 2, 3);
    type_text(harness, "Caruaru");
    press(harness, Key::Enter);
    focus_cell(harness, 5, 3);
    press_with(harness, Modifiers::SHIFT, Key::Delete);
    focus_cell(harness, 2, 3);
}

#[test]
fn looks_right_in_light_and_dark() {
    let mut results = SnapshotResults::new();
    let mut light = window(Theme::Light);
    light.snapshot("dados-claro");
    with_changes(&mut light);
    light.snapshot("alteracoes-claro");
    results.extend_harness(&mut light);

    let mut dark = window(Theme::Dark);
    with_changes(&mut dark);
    dark.snapshot("alteracoes-escuro");
    results.extend_harness(&mut dark);

    for (mode, name) in [(Theme::Light, "sql-claro"), (Theme::Dark, "sql-escuro")] {
        let mut sql = window(mode);
        sql.state_mut().open(Tab::Query);
        sql.run_ok();
        sql.get_by_label("Comando SQL").focus();
        sql.run_ok();
        press_with(&mut sql, Modifiers::COMMAND, Key::End);
        type_text(&mut sql, ", cli");
        sql.snapshot(name);
        results.extend_harness(&mut sql);
    }
}

#[test]
fn an_edit_waits_until_it_is_written() {
    let mut harness = window(Theme::Light);
    focus_cell(&mut harness, 2, 3);
    type_text(&mut harness, "São Luís");
    assert!(harness.state_mut().grid_mut(0).is_editing());
    press(&mut harness, Key::Enter);
    assert_eq!(
        harness.state().pending_sql(0),
        ["UPDATE clientes SET cidade = 'São Luís' WHERE id = 3;"]
    );
    // Enter went down one row and the keyboard is still in the grid.
    let cursor = harness.state_mut().grid_mut(0).cursor();
    assert_eq!(cursor, CellPos { row: 3, column: 3 });
    press(&mut harness, Key::ArrowDown);
    assert_eq!(harness.state_mut().grid_mut(0).cursor().row, 4);

    harness.get_by_label("Descartar").click();
    harness.run_ok();
    assert_eq!(harness.state().pending_sql(0), [""; 0]);
}

/// The grid never covers the panel below it, whatever the number of changes.
#[test]
fn the_review_panel_takes_its_own_clicks() {
    for changes in 1..=7 {
        let mut harness = window(Theme::Light);
        for row in 0..changes {
            focus_cell(&mut harness, row, 0);
            press_with(&mut harness, Modifiers::SHIFT, Key::Delete);
        }
        assert_eq!(harness.state().pending_sql(0).len(), changes);
        let grid = harness.get_by_role(egui::accesskit::Role::Grid).rect();
        let button = harness.get_by_label("Descartar").rect();
        assert!(grid.bottom() <= button.top(), "{changes} changes");
        harness.get_by_label("Descartar").click();
        harness.run_ok();
        assert!(
            harness.state().pending_sql(0).is_empty(),
            "{changes} changes"
        );
    }
}

#[test]
fn enter_opens_the_editor_and_escape_gives_up() {
    let mut harness = window(Theme::Light);
    focus_cell(&mut harness, 0, 1);
    press(&mut harness, Key::Enter);
    assert!(harness.state_mut().grid_mut(0).is_editing());
    type_text(&mut harness, "Outro Nome");
    press(&mut harness, Key::Escape);
    assert!(!harness.state_mut().grid_mut(0).is_editing());
    assert!(harness.state().pending_sql(0).is_empty());
    press(&mut harness, Key::ArrowDown);
    assert_eq!(harness.state_mut().grid_mut(0).cursor().row, 1);
}

#[test]
fn accents_typed_as_text_or_composed_reach_the_cell() {
    let mut harness = window(Theme::Light);
    focus_cell(&mut harness, 0, 3);
    for piece in ["Ma", "ç", "ã", " É"] {
        type_text(&mut harness, piece);
    }
    harness.event(Event::Ime(egui::ImeEvent::Commit("ô".to_string())));
    harness.run_ok();
    press(&mut harness, Key::Enter);
    assert_eq!(
        harness.state().pending_sql(0),
        ["UPDATE clientes SET cidade = 'Maçã Éô' WHERE id = 1;"]
    );
}

#[test]
fn a_refused_value_keeps_the_editor_open_and_says_why() {
    let mut harness = window(Theme::Light);
    focus_cell(&mut harness, 0, 4);
    type_text(&mut harness, "trinta");
    press(&mut harness, Key::Enter);
    assert!(harness.state_mut().grid_mut(0).is_editing());
    let error = harness.state().error(0).expect("an error is shown");
    assert!(error.contains("idade"), "{error}");
    assert!(harness.state().pending_sql(0).is_empty());

    press(&mut harness, Key::Escape);
    assert!(!harness.state_mut().grid_mut(0).is_editing());
    assert_eq!(harness.state().error(0), None);
}

#[test]
fn delete_sets_null_and_shift_delete_removes_the_row() {
    let mut harness = window(Theme::Light);
    focus_cell(&mut harness, 0, 3);
    press(&mut harness, Key::Delete);
    focus_cell(&mut harness, 1, 3);
    press_with(&mut harness, Modifiers::SHIFT, Key::Delete);
    assert_eq!(
        harness.state().pending_sql(0),
        [
            "UPDATE clientes SET cidade = NULL WHERE id = 1;",
            "DELETE FROM clientes WHERE id = 2;",
        ]
    );
}

#[test]
fn a_new_row_is_brought_into_view() {
    let mut harness = window(Theme::Light);
    harness.get_by_label("Nova linha").click();
    harness.run_ok();
    let cursor = harness.state_mut().grid_mut(0).cursor();
    assert_eq!(
        cursor,
        CellPos {
            row: 100_000,
            column: 0
        }
    );
    harness.snapshot("linha-nova");
}

#[test]
fn the_keyboard_reaches_the_end_of_the_table_and_can_leave_it() {
    let mut harness = window(Theme::Light);
    focus_cell(&mut harness, 0, 0);
    press_with(&mut harness, Modifiers::COMMAND, Key::End);
    assert_eq!(harness.state_mut().grid_mut(0).cursor().row, 99_999);
    harness.snapshot("fim-da-tabela");
    assert!(harness
        .get_by_role(egui::accesskit::Role::Grid)
        .is_focused());
    press(&mut harness, Key::Tab);
    assert!(!harness
        .get_by_role(egui::accesskit::Role::Grid)
        .is_focused());
}

#[test]
fn the_grid_tells_a_screen_reader_the_current_cell() {
    let mut harness = window(Theme::Light);
    focus_cell(&mut harness, 1, 0);
    harness.get_by_label("clientes, linha 2 de 100.000, coluna id: 2");
}

#[test]
fn a_completion_is_accepted_with_enter() {
    let mut harness = window(Theme::Light);
    harness.state_mut().open(Tab::Query);
    harness.state_mut().editor_mut().text.clear();
    harness.run_ok();
    harness.get_by_label("Comando SQL").focus();
    harness.run_ok();
    type_text(&mut harness, "SELECT cid");
    assert_eq!(harness.state().editor().popup_items(), ["cidade"]);
    press(&mut harness, Key::Enter);
    assert_eq!(harness.state().editor().text, "SELECT cidade");
    assert!(harness.state().editor().popup_items().is_empty());
    // With the popup closed, Enter is a line break again.
    press(&mut harness, Key::Enter);
    assert_eq!(harness.state().editor().text, "SELECT cidade\n");
    type_text(&mut harness, "FROM cli");
    press(&mut harness, Key::Escape);
    assert!(harness.state().editor().popup_items().is_empty());
    assert_eq!(harness.state().editor().text, "SELECT cidade\nFROM cli");
}

#[test]
fn the_sql_editor_can_be_left_with_the_keyboard() {
    let mut harness = window(Theme::Light);
    harness.state_mut().open(Tab::Query);
    harness.state_mut().editor_mut().text = "SELECT 1".to_string();
    harness.run_ok();
    harness.get_by_label("Comando SQL").focus();
    harness.run_ok();
    press(&mut harness, Key::Tab);
    assert!(!harness.get_by_label("Comando SQL").is_focused());
    assert_eq!(harness.state().editor().text, "SELECT 1");
}
