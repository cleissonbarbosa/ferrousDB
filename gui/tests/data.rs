//! Sorting, filtering, pasting, finding and undoing in the whole window,
//! driven without a display.

mod common;

use std::path::Path;

use common::*;
use egui::{accesskit::Role, Event, Key, Modifiers, OutputCommand, PointerButton, Theme};
use egui_kittest::{kittest::Queryable as _, SnapshotResults};
use ferrous_db::{DataType, FerrousDB};
use ferrous_gui::{
    app::App,
    grid::{Area, CellPos, RowSource as _},
    pending::SortKey,
};

const SHIFT: Modifiers = Modifiers::SHIFT;

fn at(row: usize, column: usize) -> CellPos {
    CellPos { row, column }
}

/// A window with one small table that has every kind of value.
fn small() -> Window {
    let mut db = FerrousDB::in_memory();
    for statement in [
        "CREATE TABLE itens (id INTEGER PRIMARY KEY, nome TEXT, preco INTEGER, novo BOOLEAN)",
        "INSERT INTO itens VALUES (1, 'Pão', 30, true), (2, 'Açúcar', NULL, false), (3, 'pao de mel', 12, NULL), (4, NULL, 30, true), (5, 'Água', 7, false)",
    ] {
        db.execute(statement).unwrap();
    }
    let mut app = App::new(None);
    app.show_database(Path::new("/dados/itens.ferrous"), db);
    show(app, Theme::Light)
}

/// The text of a cell, as it is shown.
fn cell(window: &mut Window, row: usize, column: usize) -> Option<String> {
    let (table, db) = session(window).active_table().unwrap();
    let overlay = table.overlay(&db);
    overlay.cell(row, column)
}

/// The shown values of a column.
fn column(window: &mut Window, column: usize) -> Vec<String> {
    let (table, db) = session(window).active_table().unwrap();
    let overlay = table.overlay(&db);
    (0..overlay.row_count())
        .map(|row| overlay.cell(row, column).unwrap_or("NULL".to_string()))
        .collect()
}

/// A stored value, by the key.
fn stored(window: &mut Window, id: usize, column: &str) -> Option<DataType> {
    let db = session(window).db.clone().unwrap();
    let sql = format!("SELECT {column} FROM itens WHERE id = {id}");
    db.query(&sql).unwrap().rows[0][0].clone()
}

fn text(value: &str) -> Option<DataType> {
    Some(DataType::Text(value.to_string()))
}

fn number(value: i64) -> Option<DataType> {
    Some(DataType::Integer(value))
}

fn selection(window: &mut Window) -> Area {
    grid(window).selection()
}

fn paste(window: &mut Window, text: &str) {
    window.event(Event::Paste(text.to_string()));
    settle(window);
}

/// What copying puts in the clipboard.
fn copied(window: &mut Window) -> Option<String> {
    window.event(Event::Copy);
    window.step();
    let commands = window.output().platform_output.commands.clone();
    window.run_ok();
    commands.into_iter().find_map(|command| match command {
        OutputCommand::CopyText(text) => Some(text),
        _ => None,
    })
}

fn set_filter(window: &mut Window, filter: &str) {
    press_with(window, Modifiers::COMMAND | SHIFT, Key::F);
    assert_eq!(focused(window).as_deref(), Some("Filtrar linhas"));
    ctrl(window, Key::A);
    if filter.is_empty() {
        press(window, Key::Delete);
    } else {
        type_text(window, filter);
    }
    press(window, Key::Enter);
    settle(window);
}

fn pointer(window: &mut Window, pos: egui::Pos2, pressed: bool) {
    window.event(Event::PointerMoved(pos));
    window.event(Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    });
    window.run_ok();
}

/// Presses and lets go at once. A slow click is not one.
fn right_click(window: &mut Window, pos: egui::Pos2) {
    window.event(Event::PointerMoved(pos));
    for pressed in [true, false] {
        window.event(Event::PointerButton {
            pos,
            button: PointerButton::Secondary,
            pressed,
            modifiers: Modifiers::NONE,
        });
    }
    window.run_ok();
}

/// The middle of the cell the cursor is put on.
fn place_of(window: &mut Window, row: usize, column: usize) -> egui::Pos2 {
    focus_cell(window, row, column);
    grid(window).cursor_rect().unwrap().center()
}

// ---------------------------------------------------------------- looks

#[test]
fn looks_right() {
    let mut results = SnapshotResults::new();
    let mut window = shop_window(Theme::Light);
    set_filter(&mut window, "idade > 30 AND ativo = true");
    focus_cell(&mut window, 0, 3);
    press_with(&mut window, Modifiers::ALT, Key::ArrowUp);
    settle(&mut window);
    focus_cell(&mut window, 2, 3);
    for _ in 0..3 {
        press_with(&mut window, SHIFT, Key::ArrowDown);
    }
    press_with(&mut window, SHIFT, Key::ArrowRight);
    window.snapshot("ordenado-filtrado-claro");
    set_filter(&mut window, "idade >");
    window.snapshot("filtro-errado-claro");
    results.extend_harness(&mut window);

    let mut window = shop_window(Theme::Dark);
    ctrl(&mut window, Key::H);
    type_text(&mut window, "recife");
    settle(&mut window);
    press(&mut window, Key::Enter);
    window.snapshot("busca-escuro");
    results.extend_harness(&mut window);

    let mut app = App::new(None);
    app.show_database(Path::new("/dados/loja.ferrous"), shop());
    let mut window = show_sized(app, Theme::Light, egui::vec2(720.0, 480.0));
    ctrl(&mut window, Key::H);
    type_text(&mut window, "luís");
    settle(&mut window);
    window.snapshot("busca-pequena");
    results.extend_harness(&mut window);

    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 4, 2);
    press_with(&mut window, SHIFT, Key::F10);
    press(&mut window, Key::ArrowDown);
    window.snapshot("menu-celula-claro");
    press(&mut window, Key::Escape);
    ctrl(&mut window, Key::E);
    window.snapshot("texto-claro");
    results.extend_harness(&mut window);
}

// ----------------------------------------------------------- selecting

#[test]
fn cells_are_selected_with_the_keyboard() {
    let mut window = shop_window(Theme::Light);
    focus_cell(&mut window, 10, 2);
    press_with(&mut window, SHIFT, Key::ArrowDown);
    press_with(&mut window, SHIFT, Key::ArrowDown);
    press_with(&mut window, SHIFT, Key::ArrowLeft);
    let area = Area::between(at(10, 1), at(12, 2));
    assert_eq!(selection(&mut window), area);
    assert_eq!(grid(&mut window).cursor(), at(10, 2), "the cursor stays");
    let label = "clientes, linha 11 de 2.000, coluna email: ";
    assert!(focused(&window).unwrap().starts_with(label));
    assert!(focused(&window)
        .unwrap()
        .ends_with("6 células selecionadas"));

    press(&mut window, Key::Escape);
    assert_eq!(selection(&mut window), Area::one(at(10, 2)));
    assert!(window.get_by_role(Role::Grid).is_focused());

    press_with(&mut window, SHIFT, Key::Space);
    assert_eq!(
        selection(&mut window),
        Area::between(at(10, 0), at(10, 5)),
        "the whole row"
    );
    press(&mut window, Key::ArrowRight);
    press_with(&mut window, Modifiers::COMMAND, Key::Space);
    let last = CUSTOMERS - 1;
    assert_eq!(selection(&mut window), Area::between(at(0, 1), at(last, 1)));
    ctrl(&mut window, Key::A);
    assert_eq!(selection(&mut window), Area::between(at(0, 0), at(last, 5)));
    press(&mut window, Key::ArrowDown);
    assert_eq!(selection(&mut window).cells(), 1, "moving gives it up");

    focus_cell(&mut window, 5, 4);
    press_with(&mut window, Modifiers::COMMAND | SHIFT, Key::ArrowDown);
    assert_eq!(selection(&mut window), Area::between(at(5, 4), at(last, 4)));
}

#[test]
fn cells_are_selected_with_the_mouse() {
    let mut window = shop_window(Theme::Light);
    let to = place_of(&mut window, 6, 3);
    let from = place_of(&mut window, 2, 1);
    pointer(&mut window, from, true);
    window.event(Event::PointerMoved(from + egui::vec2(20.0, 5.0)));
    window.run_ok();
    window.event(Event::PointerMoved(to));
    window.run_ok();
    pointer(&mut window, to, false);
    assert_eq!(selection(&mut window), Area::between(at(2, 1), at(6, 3)));
    assert_eq!(grid(&mut window).cursor(), at(2, 1));

    // The gutter takes whole rows.
    let gutter = egui::pos2(window.get_by_role(Role::Grid).rect().left() + 12.0, from.y);
    pointer(&mut window, gutter, true);
    pointer(&mut window, gutter, false);
    assert_eq!(selection(&mut window), Area::between(at(2, 0), at(2, 5)));
}

#[test]
fn many_rows_are_marked_for_deletion_and_kept_again() {
    let mut window = small();
    focus_cell(&mut window, 1, 1);
    press_with(&mut window, SHIFT, Key::ArrowDown);
    press_with(&mut window, SHIFT, Key::ArrowDown);
    press_with(&mut window, SHIFT, Key::Delete);
    let sql = pending_sql(&mut window);
    assert_eq!(sql.len(), 3);
    assert!(sql[0].ends_with("WHERE id = 2;") && sql[2].ends_with("WHERE id = 4;"));
    press_with(&mut window, SHIFT, Key::Delete);
    assert!(pending_sql(&mut window).is_empty());

    press(&mut window, Key::Delete);
    let sql = pending_sql(&mut window);
    assert_eq!(
        sql,
        [
            "UPDATE itens SET nome = NULL WHERE id = 2;",
            "UPDATE itens SET nome = NULL WHERE id = 3;",
        ],
        "the fourth has none already"
    );
}

// -------------------------------------------------------------- sorting

#[test]
fn headers_sort_up_down_and_not_at_all() {
    let mut window = small();
    let natural = ["1", "2", "3", "4", "5"];
    click(&mut window, "Coluna preco");
    assert_eq!(column(&mut window, 2), ["NULL", "7", "12", "30", "30"]);
    assert_eq!(column(&mut window, 0), ["2", "5", "3", "1", "4"]);
    click(&mut window, "Coluna preco, em ordem crescente");
    assert_eq!(column(&mut window, 2), ["30", "30", "12", "7", "NULL"]);
    assert_eq!(
        column(&mut window, 0),
        ["1", "4", "3", "5", "2"],
        "equal rows keep their order"
    );
    click(&mut window, "Coluna preco, em ordem decrescente");
    assert_eq!(column(&mut window, 0), natural);
    window.get_by_label("Coluna preco");
}

#[test]
fn rows_are_sorted_by_more_than_one_column() {
    let mut window = small();
    let (table, _) = session(&mut window).active_table().unwrap();
    table.sort_by_header(3, false);
    table.sort_by_header(2, true);
    table.sort_by_header(2, true);
    settle(&mut window);
    let (table, _) = session(&mut window).active_table().unwrap();
    let key = |column, descending| SortKey { column, descending };
    assert_eq!(table.applied().sort, [key(3, false), key(2, true)]);
    assert_eq!(column(&mut window, 0), ["3", "5", "2", "1", "4"]);
    let (table, _) = session(&mut window).active_table().unwrap();
    table.sort_by_header(3, true);
    table.sort_by_header(3, true);
    settle(&mut window);
    assert_eq!(
        column(&mut window, 0),
        ["1", "4", "3", "5", "2"],
        "one is left"
    );
}

#[test]
fn the_cursor_follows_its_row_when_sorted_with_the_keyboard() {
    let mut window = small();
    focus_cell(&mut window, 4, 1);
    press_with(&mut window, Modifiers::ALT, Key::ArrowUp);
    settle(&mut window);
    assert_eq!(
        column(&mut window, 1),
        ["NULL", "Açúcar", "Pão", "pao de mel", "Água"]
    );
    assert_eq!(cell(&mut window, 4, 0).as_deref(), Some("5"));
    assert_eq!(grid(&mut window).cursor(), at(4, 1));
    press_with(&mut window, Modifiers::ALT, Key::ArrowDown);
    settle(&mut window);
    assert_eq!(grid(&mut window).cursor(), at(0, 1), "it is first now");
    assert!(window.get_by_role(Role::Grid).is_focused());
}

/// The place of a row on the screen says nothing about which row it is.
#[test]
fn what_is_changed_in_sorted_rows_is_written_to_the_right_ones() {
    let mut window = small();
    click(&mut window, "Coluna preco");
    // Shown: 2, 5, 3, 1, 4.
    focus_cell(&mut window, 1, 1);
    type_text(&mut window, "Água mineral");
    press(&mut window, Key::Enter);
    focus_cell(&mut window, 2, 1);
    press_with(&mut window, SHIFT, Key::Delete);
    let sql = pending_sql(&mut window);
    assert!(sql[0].ends_with("WHERE id = 3;"), "{sql:?}");
    assert!(sql[1].ends_with("WHERE id = 5;"), "{sql:?}");
    // Sorting again does not lose them.
    click(&mut window, "Coluna id");
    assert_eq!(cell(&mut window, 4, 1).as_deref(), Some("Água mineral"));
    ctrl(&mut window, Key::S);
    assert_eq!(window.state().notice(), Some("2 alterações gravadas."));
    assert_eq!(stored(&mut window, 5, "nome"), text("Água mineral"));
    assert_eq!(stored(&mut window, 1, "nome"), text("Pão"));
    assert_eq!(column(&mut window, 0), ["1", "2", "4", "5"], "still sorted");
}

// ------------------------------------------------------------ filtering

#[test]
fn a_filter_is_written_as_a_condition() {
    let mut window = small();
    set_filter(&mut window, "preco >= 12 AND novo = true");
    assert_eq!(column(&mut window, 0), ["1", "4"]);
    assert!(window.get_by_role(Role::Grid).is_focused());
    let (table, _) = session(&mut window).active_table().unwrap();
    assert_eq!(table.filtered(), Some(2));
    set_filter(&mut window, "");
    assert_eq!(column(&mut window, 0).len(), 5);

    set_filter(&mut window, "nome = 'nada disso'");
    assert!(column(&mut window, 0).is_empty());
    window.get_by_label("itens, sem linhas");
    click(&mut window, "Limpar");
    assert_eq!(column(&mut window, 0).len(), 5);
}

#[test]
fn a_filter_that_is_wrong_says_why_and_changes_nothing() {
    let mut window = small();
    set_filter(&mut window, "preco = 30");
    set_filter(&mut window, "preco = 30 AND");
    let (table, _) = session(&mut window).active_table().unwrap();
    let error = table.filter_error.clone().unwrap();
    assert!(error.contains("O filtro está incompleto"), "{error}");
    window.get_by_label(&error);
    assert_eq!(column(&mut window, 0), ["1", "4"], "the one before is kept");
    press_with(&mut window, Modifiers::COMMAND | SHIFT, Key::F);
    press(&mut window, Key::Escape);
    let (table, _) = session(&mut window).active_table().unwrap();
    assert_eq!(table.filter, "preco = 30");
    assert!(table.filter_error.is_none());
    assert!(window.get_by_role(Role::Grid).is_focused());
}

#[test]
fn the_value_of_a_cell_can_be_the_filter() {
    let mut window = small();
    focus_cell(&mut window, 0, 2);
    window.state_mut().run(
        &egui::Context::default(),
        ferrous_gui::app::Command::FilterByValue,
    );
    settle(&mut window);
    assert_eq!(column(&mut window, 0), ["1", "4"]);
    focus_cell(&mut window, 1, 1);
    press_with(&mut window, SHIFT, Key::F10);
    assert_eq!(focused(&window).as_deref(), Some("Menu da célula"));
    for _ in 0..5 {
        press(&mut window, Key::ArrowDown);
    }
    assert_eq!(
        focused(&window).as_deref(),
        Some("Menu da célula, Só as linhas com este valor")
    );
    press(&mut window, Key::Enter);
    settle(&mut window);
    let (table, _) = session(&mut window).active_table().unwrap();
    assert_eq!(table.filter, "(preco = 30) AND nome IS NULL");
    assert_eq!(column(&mut window, 0), ["4"]);
}

#[test]
fn rows_that_do_not_fit_the_filter_anymore_leave_when_they_are_written() {
    let mut window = small();
    set_filter(&mut window, "preco = 30");
    focus_cell(&mut window, 1, 2);
    type_text(&mut window, "99");
    press(&mut window, Key::Enter);
    assert_eq!(column(&mut window, 0), ["1", "4"], "not while it waits");
    ctrl(&mut window, Key::S);
    assert_eq!(stored(&mut window, 4, "preco"), number(99));
    assert_eq!(column(&mut window, 0), ["1"]);
}

#[test]
fn a_new_row_is_shown_whatever_the_filter() {
    let mut window = small();
    set_filter(&mut window, "preco = 30");
    press(&mut window, Key::Insert);
    assert_eq!(grid(&mut window).cursor(), at(2, 0));
    type_text(&mut window, "9");
    press(&mut window, Key::Enter);
    ctrl(&mut window, Key::S);
    assert_eq!(column(&mut window, 0), ["1", "4"]);
    set_filter(&mut window, "id = 9");
    assert_eq!(column(&mut window, 0), ["9"]);
}

#[test]
fn an_arrangement_survives_statements_and_goes_with_its_column() {
    let mut window = small();
    set_filter(&mut window, "preco = 30");
    run_sql(&mut window, "UPDATE itens SET preco = 30 WHERE id = 5");
    session(&mut window).activate(0);
    settle(&mut window);
    assert_eq!(column(&mut window, 0), ["1", "4", "5"]);
}

// -------------------------------------------------------------- pasting

#[test]
fn a_block_is_pasted_from_the_cursor() {
    let mut window = small();
    focus_cell(&mut window, 1, 1);
    paste(&mut window, "Mel\t40\r\nSal\t5\r\n");
    assert_eq!(
        pending_sql(&mut window),
        [
            "UPDATE itens SET nome = 'Mel', preco = 40 WHERE id = 2;",
            "UPDATE itens SET nome = 'Sal', preco = 5 WHERE id = 3;",
        ]
    );
    assert_eq!(selection(&mut window), Area::between(at(1, 1), at(2, 2)));
    ctrl(&mut window, Key::Z);
    assert!(pending_sql(&mut window).is_empty(), "one step");
}

#[test]
fn rows_past_the_last_one_are_added() {
    let mut window = small();
    focus_cell(&mut window, 4, 0);
    paste(&mut window, "5\tÁgua\n6\tVinagre\t9\ttrue\n7\t\t\t");
    assert_eq!(
        pending_sql(&mut window),
        [
            "INSERT INTO itens (id, nome, preco, novo) VALUES (6, 'Vinagre', 9, true);",
            "INSERT INTO itens (id, nome) VALUES (7, '');",
        ]
    );
    ctrl(&mut window, Key::S);
    assert_eq!(column(&mut window, 0).len(), 7);
    assert_eq!(stored(&mut window, 7, "preco"), None);
    assert_eq!(stored(&mut window, 7, "nome"), text(""));
}

#[test]
fn a_paste_that_does_not_fit_is_refused_whole() {
    let mut window = small();
    focus_cell(&mut window, 3, 1);
    paste(&mut window, "Um\t1\nDois\tdois\nTrês\t3");
    assert!(pending_sql(&mut window).is_empty());
    assert_eq!(column(&mut window, 0).len(), 5, "no row was added");
    assert_eq!(
        note(&mut window).as_deref(),
        Some(
            "Linha 5: A coluna preco aceita só números inteiros, e não \"dois\". Nada foi colado."
        )
    );
    press(&mut window, Key::ArrowUp);
    assert_eq!(note(&mut window), None);

    focus_cell(&mut window, 0, 2);
    paste(&mut window, "1\ttrue\tsobra\tsobra");
    assert_eq!(
        note(&mut window).as_deref(),
        Some("2 colunas a mais não couberam na tabela.")
    );
    assert_eq!(pending_sql(&mut window).len(), 1);
}

#[test]
fn one_value_fills_the_selection_and_a_block_repeats_in_it() {
    let mut window = small();
    focus_cell(&mut window, 0, 2);
    for _ in 0..3 {
        press_with(&mut window, SHIFT, Key::ArrowDown);
    }
    paste(&mut window, "8");
    assert_eq!(column(&mut window, 2), ["8", "8", "8", "8", "7"]);
    paste(&mut window, "1\n2");
    assert_eq!(column(&mut window, 2), ["1", "2", "1", "2", "7"]);
    paste(&mut window, "5\n6\n7");
    assert_eq!(
        column(&mut window, 2),
        ["5", "6", "7", "2", "7"],
        "it does not repeat exactly"
    );
}

#[test]
fn null_and_empty_texts_are_not_mixed_up_by_copying() {
    let mut window = small();
    focus_cell(&mut window, 3, 1);
    press_with(&mut window, SHIFT, Key::ArrowDown);
    press_with(&mut window, SHIFT, Key::ArrowRight);
    let block = copied(&mut window).unwrap();
    assert_eq!(block, "\t30\nÁgua\t7\n");
    focus_cell(&mut window, 0, 1);
    paste(&mut window, &block);
    assert_eq!(cell(&mut window, 0, 1), None, "NULL was copied here");
    assert_eq!(cell(&mut window, 1, 1).as_deref(), Some("Água"));
    ctrl(&mut window, Key::Z);
    // The same cells from another program say nothing about NULL.
    paste(&mut window, "\t30\nOutra\t7");
    assert_eq!(cell(&mut window, 0, 1).as_deref(), Some(""));
    ctrl(&mut window, Key::Z);
    focus_cell(&mut window, 0, 2);
    paste(&mut window, "\ttrue");
    assert_eq!(cell(&mut window, 0, 2), None, "nothing is not a number");
}

#[test]
fn texts_with_tabs_and_lines_are_copied_whole() {
    let mut window = small();
    let odd = "com\ttab, \"aspas\"\ne linha";
    let (table, db) = session(&mut window).active_table().unwrap();
    let row = table.overlay(&db).row_id(0);
    table.set(&db, row, 1, Some(odd.to_string())).unwrap();
    focus_cell(&mut window, 0, 1);
    assert_eq!(
        copied(&mut window).as_deref(),
        Some(odd),
        "one cell as it is"
    );
    press_with(&mut window, SHIFT, Key::ArrowRight);
    let block = copied(&mut window).unwrap();
    assert_eq!(block, "\"com\ttab, \"\"aspas\"\"\ne linha\"\t30\n");
    focus_cell(&mut window, 2, 1);
    paste(&mut window, &block);
    assert_eq!(cell(&mut window, 2, 1).as_deref(), Some(odd));
    assert_eq!(cell(&mut window, 2, 2).as_deref(), Some("30"));
}

#[test]
fn pasting_in_filtered_rows_changes_only_the_ones_shown() {
    let mut window = small();
    set_filter(&mut window, "novo = true");
    focus_cell(&mut window, 0, 1);
    paste(&mut window, "Um\nQuatro");
    assert_eq!(
        pending_sql(&mut window),
        [
            "UPDATE itens SET nome = 'Um' WHERE id = 1;",
            "UPDATE itens SET nome = 'Quatro' WHERE id = 4;",
        ]
    );
}

#[test]
fn too_many_cells_are_told_and_left_alone() {
    let mut db = FerrousDB::in_memory();
    db.execute("CREATE TABLE t (a INTEGER, b INTEGER, c INTEGER)")
        .unwrap();
    let rows = (0..70_000).map(|_| Default::default()).collect();
    db.insert_many("t", rows).unwrap();
    let mut app = App::new(None);
    app.show_database(Path::new("/dados/t.ferrous"), db);
    let mut window = show(app, Theme::Light);
    focus_cell(&mut window, 0, 0);
    ctrl(&mut window, Key::A);
    assert_eq!(copied(&mut window), None);
    let text = note(&mut window).unwrap();
    assert!(
        text.contains("210.000") && text.contains("200.000"),
        "{text}"
    );
}

// -------------------------------------------------------------- undoing

#[test]
fn steps_are_undone_and_done_again_with_the_keyboard() {
    let mut window = small();
    focus_cell(&mut window, 0, 1);
    type_text(&mut window, "Um");
    press(&mut window, Key::Enter);
    press(&mut window, Key::Delete);
    focus_cell(&mut window, 4, 2);
    ctrl(&mut window, Key::Z);
    assert_eq!(grid(&mut window).cursor(), at(1, 1), "where it happened");
    assert_eq!(pending_sql(&mut window).len(), 1);
    ctrl(&mut window, Key::Z);
    assert!(pending_sql(&mut window).is_empty());
    ctrl(&mut window, Key::Z);
    ctrl(&mut window, Key::Y);
    assert_eq!(pending_sql(&mut window).len(), 1);
    press_with(&mut window, Modifiers::COMMAND | SHIFT, Key::Z);
    assert_eq!(pending_sql(&mut window).len(), 2);

    click(&mut window, "Descartar");
    assert!(pending_sql(&mut window).is_empty());
    ctrl(&mut window, Key::Z);
    assert_eq!(pending_sql(&mut window).len(), 2, "even discarding");
}

#[test]
fn a_text_field_undoes_its_own_typing() {
    let mut window = small();
    focus_cell(&mut window, 0, 1);
    press(&mut window, Key::Delete);
    press_with(&mut window, Modifiers::COMMAND | SHIFT, Key::F);
    type_text(&mut window, "preco");
    ctrl(&mut window, Key::Z);
    assert_eq!(pending_sql(&mut window).len(), 1, "the grid is left alone");
}

#[test]
fn what_is_written_cannot_be_undone() {
    let mut window = small();
    focus_cell(&mut window, 0, 1);
    type_text(&mut window, "Um");
    press(&mut window, Key::Enter);
    ctrl(&mut window, Key::S);
    ctrl(&mut window, Key::Z);
    assert!(pending_sql(&mut window).is_empty());
    assert_eq!(stored(&mut window, 1, "nome"), text("Um"));
}

/// The steps are about rows by their position, which a statement changes.
#[test]
fn steps_are_forgotten_when_a_statement_changes_the_rows() {
    let mut window = small();
    focus_cell(&mut window, 4, 1);
    type_text(&mut window, "Cinco");
    press(&mut window, Key::Enter);
    ctrl(&mut window, Key::Z);
    run_sql(&mut window, "UPDATE itens SET preco = 1");
    session(&mut window).activate(0);
    settle(&mut window);
    ctrl(&mut window, Key::Y);
    assert!(pending_sql(&mut window).is_empty());
}

// -------------------------------------------------------------- finding

#[test]
fn a_text_is_found_whatever_its_accents() {
    let mut window = small();
    ctrl(&mut window, Key::F);
    assert_eq!(focused(&window).as_deref(), Some("Buscar"));
    type_text(&mut window, "PAO");
    settle(&mut window);
    window.get_by_label("2 células");
    press(&mut window, Key::Enter);
    assert_eq!(grid(&mut window).cursor(), at(0, 1));
    window.get_by_label("1 de 2");
    press(&mut window, Key::Enter);
    assert_eq!(grid(&mut window).cursor(), at(2, 1));
    press(&mut window, Key::F3);
    assert_eq!(grid(&mut window).cursor(), at(0, 1), "it goes around");
    press_with(&mut window, SHIFT, Key::F3);
    assert_eq!(grid(&mut window).cursor(), at(2, 1));
    click(&mut window, "Maiúsculas e acentos iguais");
    window.get_by_label("nada encontrado");
    window.get_by_label("Buscar").focus();
    window.run_ok();
    press(&mut window, Key::Escape);
    assert!(window.query_by_label("Buscar").is_none(), "Esc closes it");
    assert!(window.get_by_role(Role::Grid).is_focused());
}

#[test]
fn finding_sees_what_is_shown_and_not_written_yet() {
    let mut window = small();
    focus_cell(&mut window, 4, 1);
    type_text(&mut window, "Farinha");
    press(&mut window, Key::Enter);
    press(&mut window, Key::Insert);
    let row = grid(&mut window).cursor().row;
    focus_cell(&mut window, row, 1);
    type_text(&mut window, "farinha de milho");
    press(&mut window, Key::Enter);
    ctrl(&mut window, Key::F);
    type_text(&mut window, "farinha");
    settle(&mut window);
    window.get_by_label("2 de 2");
    set_filter(&mut window, "id = 1");
    window.get_by_label("1 de 1");
}

#[test]
fn replacing_changes_cells_that_take_the_new_text() {
    let mut window = small();
    ctrl(&mut window, Key::H);
    type_text(&mut window, "pao");
    settle(&mut window);
    window.get_by_label("Trocar por").focus();
    window.run_ok();
    type_text(&mut window, "Bolo");
    click(&mut window, "Trocar");
    assert_eq!(
        grid(&mut window).cursor(),
        at(0, 1),
        "the first one, to be seen"
    );
    assert!(pending_sql(&mut window).is_empty());
    click(&mut window, "Trocar");
    assert_eq!(
        pending_sql(&mut window),
        ["UPDATE itens SET nome = 'Bolo' WHERE id = 1;"]
    );
    click(&mut window, "Trocar todas");
    assert_eq!(column(&mut window, 1)[2], "Bolo de mel");
    window.get_by_label("1 célula trocada.");
}

#[test]
fn replacing_everything_is_one_step_and_tells_what_was_refused() {
    let mut window = small();
    ctrl(&mut window, Key::H);
    type_text(&mut window, "3");
    settle(&mut window);
    window.get_by_label("3 células");
    window.get_by_label("Trocar por").focus();
    window.run_ok();
    type_text(&mut window, "três ");
    click(&mut window, "Trocar todas");
    window.get_by_label("0 células trocadas; 3 não aceitam o texto novo.");
    assert!(pending_sql(&mut window).is_empty());

    window.get_by_label("Trocar por").focus();
    window.run_ok();
    ctrl(&mut window, Key::A);
    type_text(&mut window, "8");
    click(&mut window, "Trocar todas");
    assert_eq!(column(&mut window, 2), ["80", "NULL", "12", "80", "7"]);
    assert_eq!(column(&mut window, 0)[2], "8");
    let (table, db) = session(&mut window).active_table().unwrap();
    table.undo(&db);
    assert!(pending_sql(&mut window).is_empty(), "all of it at once");
}

// --------------------------------------------------------------- texts

#[test]
fn a_text_of_many_lines_has_a_window_of_its_own() {
    let mut window = small();
    let (table, db) = session(&mut window).active_table().unwrap();
    let row = table.overlay(&db).row_id(0);
    table
        .set(&db, row, 1, Some("uma\nduas".to_string()))
        .unwrap();
    focus_cell(&mut window, 0, 1);
    press(&mut window, Key::Enter);
    assert!(!grid(&mut window).is_editing(), "it would lose the lines");
    assert_eq!(focused(&window).as_deref(), Some("nome, linha 1"));
    press_with(&mut window, Modifiers::COMMAND, Key::End);
    type_text(&mut window, "\ntrês");
    ctrl(&mut window, Key::Enter);
    assert_eq!(cell(&mut window, 0, 1).as_deref(), Some("uma\nduas\ntrês"));
    assert!(window.get_by_role(Role::Grid).is_focused());

    ctrl(&mut window, Key::E);
    type_text(&mut window, "não vale");
    press(&mut window, Key::Escape);
    assert_eq!(cell(&mut window, 0, 1).as_deref(), Some("uma\nduas\ntrês"));
    ctrl(&mut window, Key::E);
    click(&mut window, "Deixar sem valor");
    assert_eq!(cell(&mut window, 0, 1), None);

    // The only way to an empty text in a cell that has none.
    ctrl(&mut window, Key::E);
    click(&mut window, "Aplicar");
    assert_eq!(cell(&mut window, 0, 1).as_deref(), Some(""));
}

/// A window with a table that has a column the database computes.
fn risks() -> Window {
    let mut db = FerrousDB::in_memory();
    for statement in [
        "CREATE TABLE riscos (id INTEGER PRIMARY KEY, pontos INTEGER, nivel TEXT GENERATED ALWAYS AS \
         (CASE WHEN pontos >= 90 THEN 'alto' ELSE 'baixo' END) STORED)",
        "INSERT INTO riscos (id, pontos) VALUES (1, 95), (2, 10)",
    ] {
        db.execute(statement).unwrap();
    }
    let mut app = App::new(None);
    app.show_database(Path::new("/dados/riscos.ferrous"), db);
    show(app, Theme::Light)
}

#[test]
fn a_cell_the_database_computes_is_seen_and_not_changed() {
    let told = "A coluna nivel é calculada pelo banco: ela não recebe valor.";
    let mut window = risks();
    assert_eq!(column(&mut window, 2), ["alto", "baixo"]);
    // Typing over it, and taking its value away, are told and change nothing.
    focus_cell(&mut window, 0, 2);
    type_text(&mut window, "x");
    assert!(!grid(&mut window).is_editing());
    assert_eq!(note(&mut window).as_deref(), Some(told));
    press(&mut window, Key::ArrowDown);
    press(&mut window, Key::Delete);
    assert_eq!(note(&mut window).as_deref(), Some(told));
    assert!(pending_sql(&mut window).is_empty());
    // It opens to be read.
    press(&mut window, Key::Enter);
    assert!(!grid(&mut window).is_editing());
    assert_eq!(focused(&window).as_deref(), Some("nivel, linha 2"));
    assert!(window.query_by_label("Aplicar").is_none());
    press(&mut window, Key::Escape);

    // What is pasted over whole rows leaves it out, in the rows there are and
    // in the new ones.
    focus_cell(&mut window, 1, 0);
    paste(&mut window, "2\t91\tqualquer\n3\t5\talto\n");
    assert_eq!(
        pending_sql(&mut window),
        [
            "UPDATE riscos SET pontos = 91 WHERE id = 2;",
            "INSERT INTO riscos (id, pontos) VALUES (3, 5);",
        ]
    );
    focus_cell(&mut window, 0, 2);
    paste(&mut window, "baixo");
    assert_eq!(note(&mut window).as_deref(), Some(told));
    assert_eq!(pending_sql(&mut window).len(), 2);
    // Written, the database computes it.
    ctrl(&mut window, Key::S);
    assert!(pending_sql(&mut window).is_empty());
    assert_eq!(column(&mut window, 2), ["alto", "alto", "baixo"]);
}

#[test]
fn a_text_the_column_does_not_take_is_explained() {
    let mut window = small();
    focus_cell(&mut window, 0, 2);
    ctrl(&mut window, Key::E);
    type_text(&mut window, "trinta");
    click(&mut window, "Aplicar");
    window.get_by_label("A coluna preco aceita só números inteiros, e não \"30trinta\".");
    press(&mut window, Key::Escape);
    assert!(pending_sql(&mut window).is_empty());
}

#[test]
fn a_very_long_text_can_only_be_read() {
    let mut window = small();
    for (length, editable) in [(20_000, true), (250_000, false)] {
        let (table, db) = session(&mut window).active_table().unwrap();
        let row = table.overlay(&db).row_id(0);
        table.set(&db, row, 1, Some("x".repeat(length))).unwrap();
        focus_cell(&mut window, 0, 1);
        press(&mut window, Key::Enter);
        assert!(!grid(&mut window).is_editing(), "{length}");
        assert_eq!(
            window.query_by_label("Aplicar").is_some(),
            editable,
            "{length}"
        );
        press(&mut window, Key::Escape);
    }
}

// -------------------------------------------------------------- review

#[test]
fn each_change_can_be_gone_to_and_given_up() {
    let mut window = small();
    for (row, name) in [(0, "Um"), (2, "Três"), (4, "Cinco")] {
        focus_cell(&mut window, row, 1);
        type_text(&mut window, name);
        press(&mut window, Key::Enter);
    }
    press(&mut window, Key::F6);
    press(&mut window, Key::F6);
    let label = focused(&window).unwrap();
    assert!(label.starts_with("Alterações, 1 de 3, "), "{label}");
    press(&mut window, Key::ArrowDown);
    press(&mut window, Key::Enter);
    assert_eq!(grid(&mut window).cursor(), at(2, 1));
    press(&mut window, Key::Delete);
    assert_eq!(
        pending_sql(&mut window),
        [
            "UPDATE itens SET nome = 'Um' WHERE id = 1;",
            "UPDATE itens SET nome = 'Cinco' WHERE id = 5;",
        ]
    );
    let (table, db) = session(&mut window).active_table().unwrap();
    table.undo(&db);
    assert_eq!(pending_sql(&mut window).len(), 3);

    let sql = "UPDATE itens SET nome = 'Cinco' WHERE id = 5;";
    click(&mut window, sql);
    assert_eq!(grid(&mut window).cursor(), at(4, 1));
    click(&mut window, "Desfazer esta alteração");
    assert_eq!(pending_sql(&mut window).len(), 2);
}

#[test]
fn a_change_outside_the_filter_is_told() {
    let mut window = small();
    focus_cell(&mut window, 0, 1);
    press(&mut window, Key::Delete);
    set_filter(&mut window, "id = 5");
    click(&mut window, "UPDATE itens SET nome = NULL WHERE id = 1;");
    assert_eq!(
        note(&mut window).as_deref(),
        Some("Esta linha está fora do filtro atual.")
    );
}

// ---------------------------------------------------------------- menus

#[test]
fn the_menu_of_the_cells_opens_with_the_right_button() {
    let mut window = small();
    let pos = place_of(&mut window, 2, 1);
    focus_cell(&mut window, 0, 0);
    right_click(&mut window, pos);
    assert_eq!(grid(&mut window).cursor(), at(2, 1), "it picks the cell");
    click(&mut window, "Deixar sem valor (NULL)");
    assert_eq!(cell(&mut window, 2, 1), None);
    assert!(window.query_by_label("Nova linha").is_some());
    assert!(window.query_by_label("Deixar sem valor (NULL)").is_none());

    // Over a selection, it is for all of it.
    focus_cell(&mut window, 0, 2);
    press_with(&mut window, SHIFT, Key::ArrowDown);
    press_with(&mut window, SHIFT, Key::ArrowDown);
    let inside = grid(&mut window).cursor_rect().unwrap().center();
    right_click(&mut window, inside);
    click(&mut window, "Deixar sem valor (NULL)");
    assert_eq!(column(&mut window, 2), ["NULL", "NULL", "NULL", "30", "7"]);
}

/// The text arrives right after it was asked for from the menu.
#[test]
fn pasting_from_the_menu_reaches_the_grid() {
    let mut window = small();
    focus_cell(&mut window, 2, 1);
    press_with(&mut window, SHIFT, Key::F10);
    window.get_by_label("Colar").click();
    window.event(Event::Paste("do menu".to_string()));
    settle(&mut window);
    assert_eq!(cell(&mut window, 2, 1).as_deref(), Some("do menu"));
}

#[test]
fn opening_the_text_keeps_what_is_being_typed() {
    let mut window = small();
    focus_cell(&mut window, 0, 1);
    type_text(&mut window, "Outro");
    ctrl(&mut window, Key::E);
    assert!(!grid(&mut window).is_editing());
    type_text(&mut window, " nome");
    ctrl(&mut window, Key::Enter);
    assert_eq!(cell(&mut window, 0, 1).as_deref(), Some("Outro nome"));

    focus_cell(&mut window, 0, 2);
    type_text(&mut window, "não é número");
    ctrl(&mut window, Key::E);
    assert!(grid(&mut window).is_editing(), "it is not accepted");
    assert!(window.query_by_label("Aplicar").is_none());
}

#[test]
fn the_window_does_not_close_over_a_text_being_written() {
    let mut window = small();
    focus_cell(&mut window, 0, 1);
    ctrl(&mut window, Key::E);
    assert!(!close_window(&mut window), "nothing was written yet");
    type_text(&mut window, " integral");
    assert!(close_window(&mut window));
    window.get_by_label("Aplique ou cancele este texto antes de fechar a janela.");
    press(&mut window, Key::Escape);
    assert!(!close_window(&mut window));
}

#[test]
fn what_is_typed_in_the_filter_is_not_lost_to_a_sort() {
    let mut window = small();
    press_with(&mut window, Modifiers::COMMAND | SHIFT, Key::F);
    type_text(&mut window, "preco >");
    click(&mut window, "Coluna nome");
    let (table, _) = session(&mut window).active_table().unwrap();
    assert_eq!(table.filter, "preco >");
    assert!(table.filter_error.is_none());
}

#[test]
fn the_cursor_stays_where_it_is_after_saving_sorted_rows() {
    let mut window = small();
    click(&mut window, "Coluna preco");
    focus_cell(&mut window, 3, 1);
    press(&mut window, Key::Delete);
    ctrl(&mut window, Key::S);
    assert_eq!(grid(&mut window).cursor(), at(3, 1));
}

#[test]
fn replacing_leaves_rows_to_be_deleted_alone() {
    let mut window = small();
    focus_cell(&mut window, 0, 0);
    press_with(&mut window, SHIFT, Key::Delete);
    ctrl(&mut window, Key::H);
    type_text(&mut window, "pao");
    settle(&mut window);
    window.get_by_label("Trocar por").focus();
    window.run_ok();
    type_text(&mut window, "Bolo");
    click(&mut window, "Trocar todas");
    window.get_by_label("1 célula trocada.");
    // The row can be kept after all, as it was.
    focus_cell(&mut window, 0, 0);
    press_with(&mut window, SHIFT, Key::Delete);
    assert_eq!(cell(&mut window, 0, 1).as_deref(), Some("Pão"));
}

#[test]
fn escape_closes_the_menu_of_the_cells_and_gives_the_keyboard_back() {
    let mut window = small();
    focus_cell(&mut window, 1, 1);
    press_with(&mut window, SHIFT, Key::F10);
    press(&mut window, Key::ArrowUp);
    assert_eq!(
        focused(&window).as_deref(),
        Some("Menu da célula, Excluir linha")
    );
    press(&mut window, Key::Escape);
    assert!(window.get_by_role(Role::Grid).is_focused());
    press(&mut window, Key::ArrowDown);
    assert_eq!(grid(&mut window).cursor(), at(2, 1));
}
