//! Looking at and changing the structure of tables in the whole window, driven
//! without a display.

mod common;

use std::path::Path;

use common::*;
use egui::{accesskit::Role, pos2, vec2, Event, Key, Modifiers, Theme};
use egui_kittest::{kittest::Queryable as _, SnapshotResults};
use ferrous_db::FerrousDB;
use ferrous_gui::{
    app::{App, Content, StructureTab},
    settings::Settings,
};

const SHIFT: Modifiers = Modifiers::SHIFT;

/// A shop whose tables point to one another.
fn store() -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    for statement in [
        "CREATE TABLE cidades (id INTEGER PRIMARY KEY, nome TEXT NOT NULL UNIQUE, estado TEXT NOT NULL)",
        "CREATE TABLE clientes (id INTEGER PRIMARY KEY, nome TEXT NOT NULL, email TEXT UNIQUE, idade INTEGER CHECK (idade >= 0), cidade_id INTEGER REFERENCES cidades (id), ativo BOOLEAN NOT NULL)",
        "CREATE TABLE categorias (id INTEGER PRIMARY KEY, nome TEXT NOT NULL, acima_de INTEGER REFERENCES categorias (id))",
        "CREATE TABLE produtos (id INTEGER PRIMARY KEY, nome TEXT NOT NULL, centavos INTEGER NOT NULL CHECK (centavos > 0), categoria_id INTEGER NOT NULL REFERENCES categorias (id))",
        "CREATE TABLE pedidos (id INTEGER PRIMARY KEY, cliente_id INTEGER NOT NULL REFERENCES clientes (id), data TEXT NOT NULL, pago BOOLEAN)",
        "CREATE TABLE itens (pedido_id INTEGER NOT NULL REFERENCES pedidos (id), produto_id INTEGER NOT NULL REFERENCES produtos (id), quantidade INTEGER NOT NULL CHECK (quantidade > 0))",
        "CREATE TABLE notas (texto TEXT)",
        "CREATE INDEX por_cidade ON clientes (cidade_id)",
        "CREATE INDEX por_nome ON clientes USING HASH (nome)",
        "INSERT INTO cidades VALUES (1, 'Recife', 'PE'), (2, 'Belém', 'PA')",
        "INSERT INTO clientes VALUES (1, 'Marina', 'm@x', 41, 1, true), (2, 'Ravi', NULL, NULL, 2, false)",
        "INSERT INTO pedidos VALUES (1, 1, '2026-11-01', true)",
    ] {
        db.execute(statement).unwrap();
    }
    db
}

fn store_window(mode: Theme) -> Window {
    window_with(store(), mode, vec2(1360.0, 820.0))
}

fn window_with(db: FerrousDB, mode: Theme, size: egui::Vec2) -> Window {
    let mut app = App::new(None);
    app.show_database(Path::new("/dados/loja.ferrous"), db);
    show_sized(app, mode, size)
}

/// A window with the structure of a table.
fn structure_of(table: &str) -> Window {
    let mut window = store_window(Theme::Light);
    session(&mut window).open_structure(table);
    settle(&mut window);
    window
}

fn structure(window: &mut Window) -> &mut StructureTab {
    match &mut session(window).active_tab_mut().expect("a tab").content {
        Content::Structure(structure) => structure,
        _ => panic!("the active tab is no structure"),
    }
}

fn statements(window: &mut Window) -> Vec<String> {
    let known = structure(window).known().expect("it was shown");
    known.statements.clone()
}

fn problem(window: &mut Window) -> Option<String> {
    structure(window)
        .known()
        .expect("it was shown")
        .problem
        .clone()
}

fn columns(window: &mut Window, table: &str) -> Vec<String> {
    let db = session(window).db.clone().unwrap();
    let schema = &db.tables[table].schema;
    schema.iter().map(|column| column.to_sql()).collect()
}

/// Writes something in the place of what a field has.
fn write(window: &mut Window, label: &str, text: &str) {
    window.get_by_label(label).click();
    window.run_ok();
    press_with(window, Modifiers::COMMAND, Key::A);
    press(window, Key::Delete);
    type_text(window, text);
    press(window, Key::Enter);
    settle(window);
}

fn pick(window: &mut Window, cell: &str, option: &str) {
    window.get_by_label(cell).click();
    window.run_ok();
    window.run_ok();
    window
        .get_by_role_and_label(Role::ListBoxOption, option)
        .click();
    settle(window);
}

// ---------------------------------------------------------------- looks

#[test]
fn looks_right() {
    let mut results = SnapshotResults::new();

    let mut window = structure_of("clientes");
    window.snapshot("estrutura-claro");
    results.extend_harness(&mut window);

    for (mode, name) in [
        (Theme::Light, "estrutura-mudancas-claro"),
        (Theme::Dark, "estrutura-mudancas-escuro"),
    ] {
        let mut window = store_window(mode);
        session(&mut window).open_structure("clientes");
        settle(&mut window);
        structure(&mut window).selected = Some(3);
        structure(&mut window).toggle_drop();
        structure(&mut window).step(|draft| {
            draft.columns[3].name = "anos".to_string();
            draft.columns[1].unique = true;
            let id = draft.add_column(Some(4));
            let column = draft.column_mut(id).unwrap();
            column.name = "telefone".to_string();
        });
        structure(&mut window).step(|draft| draft.settle_names());
        structure(&mut window).add_index();
        settle(&mut window);
        window.snapshot(name);
        results.extend_harness(&mut window);
    }

    let mut window = structure_of("cidades");
    structure(&mut window).toggle_drop();
    settle(&mut window);
    window.snapshot("estrutura-erro-claro");
    window.get_by_label("Aponta para, coluna 2").click();
    window.run_ok();
    window.run_ok();
    window.snapshot("estrutura-lista-claro");
    results.extend_harness(&mut window);

    let mut window = store_window(Theme::Dark);
    click(&mut window, "Nova tabela");
    window.snapshot("nova-tabela-escuro");
    results.extend_harness(&mut window);

    let mut window = window_with(store(), Theme::Light, vec2(760.0, 560.0));
    session(&mut window).open_structure("clientes");
    settle(&mut window);
    window.snapshot("estrutura-pequena");
    results.extend_harness(&mut window);

    for (mode, name) in [
        (Theme::Light, "diagrama-claro"),
        (Theme::Dark, "diagrama-escuro"),
    ] {
        let mut window = store_window(mode);
        press(&mut window, Key::F7);
        settle(&mut window);
        if mode == Theme::Dark {
            click(&mut window, "produtos, 4 colunas, aponta para categorias");
        }
        window.snapshot(name);
        results.extend_harness(&mut window);
    }

    let mut window = store_window(Theme::Light);
    window
        .get_by_role_and_label(Role::TreeItem, "notas")
        .click_secondary();
    settle(&mut window);
    window.snapshot("menu-tabela-claro");
    press(&mut window, Key::ArrowUp);
    press(&mut window, Key::Enter);
    settle(&mut window);
    window.snapshot("excluir-tabela-claro");
    results.extend_harness(&mut window);

    let mut window = window_with(FerrousDB::in_memory(), Theme::Light, vec2(900.0, 560.0));
    window.snapshot("banco-sem-tabelas");
    results.extend_harness(&mut window);
}

// ------------------------------------------------------------ structure

#[test]
fn the_same_key_goes_to_the_structure_and_back() {
    let mut window = store_window(Theme::Light);
    session(&mut window).open_table("clientes");
    settle(&mut window);
    press(&mut window, Key::F4);
    settle(&mut window);
    assert_eq!(active_name(&window), "Estrutura de clientes");
    assert_eq!(focused(&window).as_deref(), Some("Nome, coluna 1"));
    press(&mut window, Key::F4);
    settle(&mut window);
    assert_eq!(active_name(&window), "clientes");
    press(&mut window, Key::F4);
    settle(&mut window);
    assert_eq!(
        tab_names(&window),
        ["categorias", "clientes", "Estrutura de clientes"],
        "each is opened once"
    );
}

#[test]
fn a_column_is_added_renamed_and_kept() {
    let mut window = structure_of("clientes");
    write(&mut window, "Nome, coluna 4", "anos");
    assert_eq!(
        statements(&mut window),
        ["ALTER TABLE clientes RENAME COLUMN idade TO anos;"]
    );
    click(&mut window, "Nova coluna");
    assert_eq!(focused(&window).as_deref(), Some("Nome, coluna 5"));
    type_text(&mut window, "telefone");
    settle(&mut window);
    ctrl(&mut window, Key::S);
    assert_eq!(
        columns(&mut window, "clientes"),
        [
            "id INTEGER PRIMARY KEY",
            "nome TEXT NOT NULL",
            "email TEXT UNIQUE",
            "anos INTEGER CHECK (anos >= 0)",
            "telefone TEXT",
            "cidade_id INTEGER REFERENCES cidades (id)",
            "ativo BOOLEAN NOT NULL",
        ]
    );
    assert_eq!(window.state().notice(), Some("2 mudanças aplicadas."));
    assert!(!structure(&mut window).is_changed());
    assert!(!structure(&mut window).can_undo(), "it is done");
    // What ran is in the history.
    let path = session(&mut window).path.clone();
    let runs = window.state().library().runs(&path);
    assert!(runs[0].sql.starts_with("ALTER TABLE clientes"));
    assert!(!runs[0].failed);
}

/// What a column is computed from is seen in a table that has such a column,
/// and goes on being so through the other changes.
#[test]
fn what_a_column_is_computed_from_is_seen_and_kept() {
    let mut db = store();
    db.execute(
        "ALTER TABLE produtos ADD COLUMN reais REAL GENERATED ALWAYS AS (centavos / 100.0) STORED",
    )
    .unwrap();
    let mut window = window_with(db, Theme::Light, vec2(1360.0, 820.0));
    session(&mut window).open_structure("produtos");
    settle(&mut window);
    use egui_kittest::kittest::NodeT as _;
    let field = window.get_by_label("Calculada de, coluna 5");
    let node = field.accesskit_node();
    assert_eq!(node.value().as_deref(), Some("centavos / 100.0"));
    assert!(node.is_disabled(), "it is not written here");
    assert!(window.query_by_label("Calculada de, coluna 1").is_none());
    assert!(statements(&mut window).is_empty());

    write(&mut window, "Nome, coluna 3", "preco");
    click(&mut window, "Única, coluna 5");
    assert_eq!(
        statements(&mut window),
        ["ALTER TABLE produtos\n    RENAME COLUMN centavos TO preco,\n    MODIFY COLUMN reais REAL UNIQUE GENERATED ALWAYS AS (preco / 100.0) STORED;"]
    );
    ctrl(&mut window, Key::S);
    assert_eq!(problem(&mut window), None);
    assert_eq!(
        columns(&mut window, "produtos")[2..],
        [
            "preco INTEGER NOT NULL CHECK (preco > 0)",
            "categoria_id INTEGER NOT NULL REFERENCES categorias (id)",
            "reais REAL UNIQUE GENERATED ALWAYS AS (preco / 100.0) STORED",
        ]
    );
    let field = window.get_by_label("Calculada de, coluna 5");
    assert_eq!(
        field.accesskit_node().value().as_deref(),
        Some("preco / 100.0")
    );

    // A table without one has no place for it.
    session(&mut window).open_structure("cidades");
    settle(&mut window);
    assert!(window.query_by_label("Calculada de, coluna 1").is_none());
}

#[test]
fn boxes_and_lists_change_the_definition() {
    let mut window = structure_of("clientes");
    click(&mut window, "Única, coluna 2");
    click(&mut window, "Única, coluna 3");
    click(&mut window, "Obrigatória, coluna 6");
    pick(&mut window, "Tipo, coluna 6", "TEXT");
    write(&mut window, "Condição, coluna 4", "idade < 200");
    pick(&mut window, "Aponta para, coluna 5", "cidades.id");
    assert_eq!(
        statements(&mut window),
        ["ALTER TABLE clientes\n    MODIFY COLUMN nome TEXT NOT NULL UNIQUE,\n    MODIFY COLUMN email TEXT,\n    MODIFY COLUMN idade INTEGER CHECK (idade < 200),\n    MODIFY COLUMN cidade_id INTEGER,\n    MODIFY COLUMN ativo TEXT;"]
    );
    assert_eq!(problem(&mut window), None);
    ctrl(&mut window, Key::S);
    assert_eq!(
        columns(&mut window, "clientes")[5],
        "ativo TEXT",
        "with its values"
    );
    let db = session(&mut window).db.clone().unwrap();
    let rows = db.query("SELECT ativo FROM clientes").unwrap().rows;
    assert_eq!(rows[0][0].as_ref().unwrap().get_value(), "true");
}

#[test]
fn the_key_is_one_and_implies_the_others() {
    let mut window = structure_of("notas");
    click(&mut window, "Chave, coluna 1");
    assert_eq!(
        statements(&mut window),
        ["ALTER TABLE notas MODIFY COLUMN texto TEXT PRIMARY KEY;"]
    );
    // It needs a value and does not repeat, so there is nothing to choose.
    let before = statements(&mut window);
    click(&mut window, "Única, coluna 1");
    click(&mut window, "Obrigatória, coluna 1");
    assert_eq!(statements(&mut window), before);
    click(&mut window, "Nova coluna");
    type_text(&mut window, "id");
    click(&mut window, "Chave, coluna 2");
    let keys = structure(&mut window).draft.columns.iter();
    assert_eq!(keys.filter(|column| column.primary).count(), 1);
}

#[test]
fn undo_and_redo_go_step_by_step() {
    let mut window = structure_of("clientes");
    click(&mut window, "Única, coluna 2");
    write(&mut window, "Nome, coluna 4", "anos");
    press(&mut window, Key::Escape);
    ctrl(&mut window, Key::Z);
    assert_eq!(
        statements(&mut window),
        ["ALTER TABLE clientes MODIFY COLUMN nome TEXT NOT NULL UNIQUE;"]
    );
    ctrl(&mut window, Key::Z);
    assert!(!structure(&mut window).is_changed());
    assert!(!structure(&mut window).can_undo(), "one step each");
    press_with(&mut window, Modifiers::COMMAND | SHIFT, Key::Z);
    press_with(&mut window, Modifiers::COMMAND | SHIFT, Key::Z);
    settle(&mut window);
    assert_eq!(structure(&mut window).change_count(), 2);
    click(&mut window, "Descartar");
    assert!(!structure(&mut window).is_changed());
}

/// Enter keeps the keyboard where it is, Esc gives up what was written, and
/// what goes away does not take the keyboard with it.
#[test]
fn the_keyboard_always_has_a_place() {
    let mut window = structure_of("clientes");
    let name = Some("Nome, coluna 1");
    assert_eq!(focused(&window).as_deref(), name);
    type_text(&mut window, "x");
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(focused(&window).as_deref(), name);
    assert!(structure(&mut window).can_undo());
    type_text(&mut window, "yz");
    press(&mut window, Key::Escape);
    settle(&mut window);
    assert_eq!(structure(&mut window).draft.columns[0].name, "idx");

    let ctrl_shift = Modifiers::COMMAND | SHIFT;
    press_with(&mut window, ctrl_shift, Key::D);
    settle(&mut window);
    assert_eq!(focused(&window).as_deref(), Some("Coluna 1, idx"));
    press_with(&mut window, ctrl_shift, Key::D);
    settle(&mut window);
    assert_eq!(focused(&window).as_deref(), name);
    press_with(&mut window, ctrl_shift, Key::N);
    settle(&mut window);
    assert_eq!(focused(&window).as_deref(), Some("Nome, coluna 2"));
    press_with(&mut window, ctrl_shift, Key::D);
    settle(&mut window);
    assert_eq!(
        focused(&window).as_deref(),
        Some("Nome, coluna 2"),
        "the next"
    );
    click(&mut window, "Descartar");
    assert!(focused(&window).unwrap().starts_with("Nome, coluna"));
    ctrl(&mut window, Key::S);
    assert!(focused(&window).is_some());
}

/// A column that is moved is still seen, however many there are.
#[test]
fn a_moved_column_stays_in_sight_and_keeps_the_keyboard() {
    let mut db = FerrousDB::in_memory();
    let columns: Vec<String> = (1..=60).map(|n| format!("c{n} INTEGER")).collect();
    db.execute(&format!("CREATE TABLE larga ({})", columns.join(", ")))
        .unwrap();
    let mut window = window_with(db, Theme::Light, vec2(1100.0, 600.0));
    session(&mut window).open_structure("larga");
    settle(&mut window);
    for at in 2..=40 {
        press_with(&mut window, Modifiers::ALT | SHIFT, Key::ArrowDown);
        settle(&mut window);
        let label = format!("Nome, coluna {at}");
        assert_eq!(focused(&window), Some(label));
    }
    let rect = window.get_by_label("Nome, coluna 40").rect();
    assert!(rect.top() > 100.0 && rect.bottom() < 400.0, "{rect:?}");
    // Tab goes on to what is not seen yet.
    for _ in 0..60 {
        press(&mut window, Key::Tab);
        settle(&mut window);
    }
    assert!(focused(&window).unwrap().contains("coluna 4"));
}

/// A name that was accepted, with the condition that follows it, is one step.
#[test]
fn an_accepted_field_is_one_step() {
    let mut window = structure_of("clientes");
    write(&mut window, "Nome, coluna 4", "anos");
    click(&mut window, "Única, coluna 2");
    let check = |window: &mut Window| structure(window).draft.columns[3].check.clone();
    assert_eq!(check(&mut window), "anos >= 0");
    ctrl(&mut window, Key::Z);
    assert_eq!(check(&mut window), "anos >= 0");
    ctrl(&mut window, Key::Z);
    assert_eq!(check(&mut window), "idade >= 0");
    assert!(!structure(&mut window).can_undo());
}

#[test]
fn columns_are_moved_with_the_keyboard() {
    let mut window = structure_of("itens");
    let alt_shift = Modifiers::ALT | SHIFT;
    press_with(&mut window, alt_shift, Key::ArrowDown);
    press_with(&mut window, alt_shift, Key::ArrowDown);
    press_with(&mut window, alt_shift, Key::ArrowDown);
    settle(&mut window);
    assert_eq!(
        statements(&mut window),
        ["ALTER TABLE itens\n    MODIFY COLUMN pedido_id INTEGER NOT NULL REFERENCES pedidos (id) AFTER quantidade;"]
    );
    ctrl(&mut window, Key::S);
    assert_eq!(
        columns(&mut window, "itens")[2],
        "pedido_id INTEGER NOT NULL REFERENCES pedidos (id)"
    );
}

/// What the engine would refuse is told before, and what only the rows refuse
/// is told when they do.
#[test]
fn what_cannot_be_done_is_told_and_changes_nothing() {
    let mut window = structure_of("cidades");
    click(&mut window, "Excluir coluna");
    let told = "A coluna cidades.id não pode ser excluída: clientes.cidade_id aponta para ela.";
    assert_eq!(problem(&mut window).as_deref(), Some(told));
    window.get_by_label(told);
    ctrl(&mut window, Key::S);
    assert_eq!(columns(&mut window, "cidades").len(), 3);
    click(&mut window, "Manter coluna");

    write(&mut window, "Condição, coluna 2", "nome <> 'Recife'");
    ctrl(&mut window, Key::S);
    let failed = structure(&mut window).failed.clone().unwrap();
    assert_eq!(
        failed,
        "Há linhas que não atendem à condição nome <> 'Recife'."
    );
    window.get_by_label(&format!("Nada foi aplicado. {failed}"));
    let path = session(&mut window).path.clone();
    let runs = window.state().library().runs(&path);
    assert!(runs[0].failed && runs[0].outcome == failed);
    assert_eq!(
        columns(&mut window, "cidades")[1],
        "nome TEXT NOT NULL UNIQUE"
    );
    assert!(structure(&mut window).is_changed(), "nothing is lost");
    // Writing again takes the message away.
    write(&mut window, "Condição, coluna 2", "nome <> 'x'");
    assert_eq!(structure(&mut window).failed, None);
    ctrl(&mut window, Key::S);
    assert!(!structure(&mut window).is_changed());
}

#[test]
fn a_new_column_that_rows_cannot_have_is_told() {
    let mut window = structure_of("clientes");
    click(&mut window, "Nova coluna");
    type_text(&mut window, "cpf");
    click(&mut window, "Obrigatória, coluna 2");
    assert!(problem(&mut window).unwrap().contains("já tem linhas"));
    click(&mut window, "Obrigatória, coluna 2");
    assert_eq!(problem(&mut window), None);
}

#[test]
fn changes_wait_for_the_rows_that_were_not_written() {
    let mut window = store_window(Theme::Light);
    session(&mut window).open_table("notas");
    settle(&mut window);
    window.state_mut().run(
        &egui::Context::default(),
        ferrous_gui::app::Command::InsertRow,
    );
    focus_cell(&mut window, 0, 0);
    type_text(&mut window, "oi");
    press(&mut window, Key::Enter);
    press(&mut window, Key::F4);
    settle(&mut window);
    write(&mut window, "Nome, coluna 1", "corpo");
    ctrl(&mut window, Key::S);
    let failed = structure(&mut window).failed.clone().unwrap();
    assert!(failed.contains("não gravadas na grade"), "{failed}");
    press(&mut window, Key::F4);
    settle(&mut window);
    ctrl(&mut window, Key::S);
    press(&mut window, Key::F4);
    settle(&mut window);
    ctrl(&mut window, Key::S);
    assert_eq!(columns(&mut window, "notas"), ["corpo TEXT"]);
    press(&mut window, Key::F4);
    settle(&mut window);
    let (table, db) = session(&mut window).active_table().unwrap();
    use ferrous_gui::grid::RowSource as _;
    assert_eq!(table.overlay(&db).cell(0, 0).as_deref(), Some("oi"));
}

#[test]
fn a_renamed_table_keeps_its_tabs_and_its_place() {
    let mut window = store_window(Theme::Light);
    session(&mut window).open_table("clientes");
    session(&mut window).open_structure("clientes");
    let places = &mut session(&mut window).places;
    places.insert("clientes".to_string(), (10, 20));
    settle(&mut window);
    write(&mut window, "Nome da tabela", "gente");
    ctrl(&mut window, Key::S);
    assert_eq!(
        tab_names(&window),
        ["categorias", "gente", "Estrutura de gente"]
    );
    assert_eq!(session(&mut window).places["gente"], (10, 20));
    let pedidos = columns(&mut window, "pedidos");
    assert!(pedidos[1].ends_with("REFERENCES gente (id)"));
    // Both go on working.
    write(&mut window, "Nome, coluna 2", "nome completo");
    ctrl(&mut window, Key::S);
    press(&mut window, Key::F4);
    settle(&mut window);
    assert_eq!(active_name(&window), "gente");
    assert_eq!(
        columns(&mut window, "gente")[1],
        "\"nome completo\" TEXT NOT NULL"
    );
}

#[test]
fn indexes_are_made_and_dropped_with_the_rest() {
    let mut window = window_with(store(), Theme::Light, vec2(1360.0, 1100.0));
    session(&mut window).open_structure("clientes");
    settle(&mut window);
    click(&mut window, "Excluir o índice por_nome");
    click(&mut window, "Novo índice");
    assert_eq!(focused(&window).as_deref(), Some("Nome do índice em nome"));
    type_text(&mut window, "por_email");
    press(&mut window, Key::Enter);
    pick(&mut window, "Coluna do índice", "email");
    pick(&mut window, "Tipo do índice", "HASH");
    assert_eq!(
        statements(&mut window),
        [
            "DROP INDEX por_nome;",
            "CREATE INDEX por_email ON clientes USING HASH (email);"
        ]
    );
    ctrl(&mut window, Key::S);
    let db = session(&mut window).db.clone().unwrap();
    let mut names: Vec<&String> = db.indexes.keys().collect();
    names.sort();
    assert_eq!(names, ["por_cidade", "por_email"]);
    drop(db);
    click(
        &mut window,
        "Manter o índice por_cidade"
            .replace("Manter", "Excluir")
            .as_str(),
    );
    click(&mut window, "Manter o índice por_cidade");
    assert!(!structure(&mut window).is_changed());
    // A new one is called as it would be, and takes no keyboard with it.
    click(&mut window, "Novo índice");
    window
        .get_by_label("Excluir o índice clientes_nome")
        .focus();
    window.run_ok();
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(focused(&window).as_deref(), Some("Novo índice"));
}

#[test]
fn who_points_to_a_table_is_a_way_to_it() {
    let mut window = structure_of("cidades");
    click(&mut window, "clientes.cidade_id aponta para id");
    assert_eq!(active_name(&window), "Estrutura de clientes");
}

#[test]
fn a_statement_run_elsewhere_is_seen_and_never_overwritten() {
    let mut window = structure_of("notas");
    write(&mut window, "Nome, coluna 1", "corpo");
    run_sql(&mut window, "ALTER TABLE notas ADD COLUMN data TEXT");
    let id = session(&mut window).tabs[1].id;
    let index = session(&mut window).position(id).unwrap();
    session(&mut window).activate(index);
    settle(&mut window);
    let stale = structure(&mut window).stale.clone().unwrap();
    assert!(stale.contains("mudou depois"), "{stale}");
    ctrl(&mut window, Key::S);
    assert_eq!(columns(&mut window, "notas"), ["texto TEXT", "data TEXT"]);
    click(&mut window, "Descartar");
    assert_eq!(structure(&mut window).draft.columns.len(), 2);
    // Without changes it just follows.
    run_sql(&mut window, "ALTER TABLE notas DROP COLUMN data");
    session(&mut window).activate(index);
    settle(&mut window);
    assert_eq!(structure(&mut window).draft.columns.len(), 1);
}

#[test]
fn the_sql_is_copied() {
    let mut window = structure_of("notas");
    window.get_by_label("Copiar SQL").click();
    let copied = |window: &Window| {
        let commands = window.output().platform_output.commands.clone();
        commands.into_iter().find_map(|command| match command {
            egui::OutputCommand::CopyText(text) => Some(text),
            _ => None,
        })
    };
    // The pointer moves, presses and lets go, in a frame each.
    let texts: Vec<String> = (0..5)
        .filter_map(|_| {
            window.step();
            copied(&window)
        })
        .collect();
    assert_eq!(texts, ["CREATE TABLE notas (\n    texto TEXT\n);"]);
}

// ------------------------------------------------------------ new and old

#[test]
fn a_table_is_created_from_nothing() {
    let mut window = window_with(FerrousDB::in_memory(), Theme::Light, vec2(1100.0, 720.0));
    // The one of the page, and not the one of the list.
    let buttons = window.get_all_by_label("Nova tabela");
    let page = buttons.max_by(|a, b| a.rect().left().total_cmp(&b.rect().left()));
    page.unwrap().click();
    settle(&mut window);
    type_text(&mut window, "primeira");
    settle(&mut window);
    ctrl(&mut window, Key::S);
    assert_eq!(columns(&mut window, "primeira"), ["id INTEGER PRIMARY KEY"]);
}

#[test]
fn a_new_table_is_created_with_its_columns() {
    let mut window = store_window(Theme::Light);
    click(&mut window, "Nova tabela");
    assert_eq!(focused(&window).as_deref(), Some("Nome da tabela"));
    window.get_by_label("Dê um nome à tabela.");
    ctrl(&mut window, Key::S);
    assert_eq!(session(&mut window).tables.len(), 7, "not without a name");
    type_text(&mut window, "fornecedores");
    click(&mut window, "Nova coluna");
    type_text(&mut window, "cidade");
    pick(&mut window, "Tipo, coluna 2", "INTEGER");
    pick(&mut window, "Aponta para, coluna 2", "cidades.id");
    press(&mut window, Key::Escape);
    click(&mut window, "Criar tabela");
    assert_eq!(
        columns(&mut window, "fornecedores"),
        [
            "id INTEGER PRIMARY KEY",
            "cidade INTEGER REFERENCES cidades (id)"
        ]
    );
    assert_eq!(active_name(&window), "Estrutura de fornecedores");
    assert_eq!(window.state().notice(), Some("Tabela fornecedores criada."));
    press(&mut window, Key::F4);
    settle(&mut window);
    assert_eq!(active_name(&window), "fornecedores");
}

#[test]
fn a_table_is_dropped_only_after_a_yes() {
    let mut window = store_window(Theme::Light);
    window
        .get_by_role_and_label(Role::TreeItem, "notas")
        .click_secondary();
    settle(&mut window);
    window
        .get_by_role_and_label(Role::MenuItem, "Excluir tabela…")
        .click();
    settle(&mut window);
    window.get_by_label("Excluir a tabela notas?");
    assert_eq!(focused(&window).as_deref(), Some("Cancelar"));
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(session(&mut window).tables.len(), 7);

    session(&mut window).open_table("notas");
    session(&mut window).open_structure("notas");
    settle(&mut window);
    let sidebar = window.get_by_role(Role::Tree);
    sidebar.focus();
    window.run_ok();
    press(&mut window, Key::N);
    type_text(&mut window, "n");
    press(&mut window, Key::Delete);
    settle(&mut window);
    let places = &mut session(&mut window).places;
    places.insert("notas".to_string(), (1, 2));
    places.insert("pedidos".to_string(), (3, 4));
    click(&mut window, "Excluir tabela");
    assert_eq!(session(&mut window).tables.len(), 6);
    let places: Vec<&String> = session(&mut window).places.keys().collect();
    assert_eq!(places, ["pedidos"], "with its place");
    assert_eq!(tab_names(&window), ["categorias"], "with its tabs");
    assert_eq!(window.state().notice(), Some("Tabela notas excluída."));
}

#[test]
fn a_table_that_others_point_to_is_not_dropped() {
    let mut window = store_window(Theme::Light);
    window
        .get_by_role_and_label(Role::TreeItem, "clientes")
        .click_secondary();
    settle(&mut window);
    window
        .get_by_role_and_label(Role::MenuItem, "Excluir tabela…")
        .click();
    settle(&mut window);
    window.get_by_label(
        "Não dá para excluir: pedidos.cliente_id aponta para ela. Tire antes essa referência.",
    );
    assert!(window.query_by_label("Excluir tabela").is_none());
    click(&mut window, "Fechar");
    assert_eq!(session(&mut window).tables.len(), 7);
}

#[test]
fn the_menu_of_a_table_works_with_the_keyboard() {
    let mut window = store_window(Theme::Light);
    window.get_by_role(Role::Tree).focus();
    window.run_ok();
    press(&mut window, Key::ArrowDown);
    press_with(&mut window, SHIFT, Key::F10);
    settle(&mut window);
    press(&mut window, Key::ArrowDown);
    press(&mut window, Key::ArrowDown);
    assert_eq!(
        focused(&window).as_deref(),
        Some("Menu da tabela, Estrutura da tabela")
    );
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(active_name(&window), "Estrutura de cidades");
}

#[test]
fn changes_that_were_not_made_are_asked_about() {
    let mut window = structure_of("notas");
    write(&mut window, "Nome, coluna 1", "corpo");
    assert!(close_window(&mut window), "it does not close");
    window.get_by_label("Na estrutura de notas (1 mudança).");
    click(&mut window, "Cancelar");
    ctrl(&mut window, Key::W);
    click(&mut window, "Gravar");
    assert_eq!(columns(&mut window, "notas"), ["corpo TEXT"]);
    assert_eq!(tab_names(&window), ["categorias"], "and closed");

    // One that cannot be made stays.
    session(&mut window).open_new_table();
    settle(&mut window);
    click(&mut window, "Nova coluna");
    assert!(close_window(&mut window));
    window.get_by_label("Em uma tabela que não foi criada.");
    click(&mut window, "Gravar");
    assert!(!window.state().is_leaving());
    assert_eq!(active_name(&window), "Nova tabela");
    assert!(close_window(&mut window));
    // The one of the question, over the one of the page.
    let buttons = window.get_all_by_label("Descartar");
    let question = buttons.min_by(|a, b| a.rect().top().total_cmp(&b.rect().top()));
    question.unwrap().click();
    settle(&mut window);
    assert!(window.state().is_leaving());
}

#[test]
fn rows_and_structures_are_written_together() {
    let mut window = store_window(Theme::Light);
    session(&mut window).open_table("cidades");
    settle(&mut window);
    focus_cell(&mut window, 0, 2);
    type_text(&mut window, "AL");
    press(&mut window, Key::Enter);
    session(&mut window).open_structure("notas");
    settle(&mut window);
    write(&mut window, "Nome, coluna 1", "corpo");
    session(&mut window).open_structure("cidades");
    settle(&mut window);
    write(&mut window, "Nome, coluna 3", "uf");
    assert!(close_window(&mut window));
    window.get_by_label("Na tabela cidades (1 alteração), na estrutura de notas (1 mudança), na estrutura de cidades (1 mudança).");
    click(&mut window, "Gravar");
    settle(&mut window);
    assert!(window.state().is_leaving());
    assert_eq!(columns(&mut window, "notas"), ["corpo TEXT"]);
    let db = session(&mut window).db.clone().unwrap();
    let rows = db
        .query("SELECT uf FROM cidades WHERE id = 1")
        .unwrap()
        .rows;
    assert_eq!(rows[0][0].as_ref().unwrap().get_value(), "AL");
}

#[test]
fn tabs_and_places_come_back() {
    let dir = TempDir::new("esquema");
    let file = dir.join("loja.ferrous");
    write_database(
        &file,
        &[
            "CREATE TABLE a (id INT PRIMARY KEY)",
            "CREATE TABLE b (a INT REFERENCES a (id))",
        ],
    );
    let settings = dir.join("gui.json");
    {
        let mut window = show(App::new(Some(settings.clone())), Theme::Light);
        let ctx = window.ctx.clone();
        window.state_mut().open(&ctx, &file);
        settle(&mut window);
        session(&mut window).open_new_table();
        session(&mut window).open_diagram();
        session(&mut window).open_structure("b");
        session(&mut window).open_diagram();
        settle(&mut window);
        let places = &mut session(&mut window).places;
        places.insert("a".to_string(), (40, 50));
        places.insert("b".to_string(), (-10, 300));
        window.state_mut().remember(None);
    }
    let kept = Settings::load(&settings);
    assert_eq!(kept.recent[0].diagram["b"], (-10, 300));
    let mut window = show(App::new(Some(settings)), Theme::Light);
    let ctx = window.ctx.clone();
    window.state_mut().open(&ctx, &file);
    settle(&mut window);
    assert_eq!(
        tab_names(&window),
        ["a", "Diagrama", "Estrutura de b"],
        "a table that was not created is not kept"
    );
    assert_eq!(active_name(&window), "Diagrama");
    assert_eq!(session(&mut window).places["a"], (40, 50));
}

// -------------------------------------------------------------- diagram

#[test]
fn tables_are_chosen_moved_and_opened_in_the_diagram() {
    let mut window = store_window(Theme::Light);
    press(&mut window, Key::F7);
    settle(&mut window);
    assert_eq!(focused(&window).as_deref(), Some("Diagrama, 7 tabelas"));
    press(&mut window, Key::ArrowRight);
    let label = "Diagrama, categorias, 3 colunas, aponta para categorias";
    assert_eq!(focused(&window).as_deref(), Some(label));
    press(&mut window, Key::ArrowRight);
    let label = "Diagrama, produtos, 4 colunas, aponta para categorias";
    assert_eq!(focused(&window).as_deref(), Some(label));
    assert!(session(&mut window).places.is_empty());
    press_with(&mut window, SHIFT, Key::ArrowDown);
    settle(&mut window);
    assert_eq!(
        session(&mut window).places.len(),
        7,
        "all stay where they are"
    );
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(active_name(&window), "Estrutura de produtos");
    press(&mut window, Key::F7);
    settle(&mut window);
    click(&mut window, "Reorganizar");
    assert!(session(&mut window).places.is_empty());
}

#[test]
fn a_table_is_dragged_with_the_mouse() {
    let mut window = store_window(Theme::Light);
    press(&mut window, Key::F7);
    settle(&mut window);
    let before = window.get_by_label("notas, 1 coluna").rect();
    let start = before.center();
    let to = start + vec2(120.0, 40.0);
    window.event(Event::PointerMoved(start));
    window.run_ok();
    for (pos, pressed) in [(start, true), (to, false)] {
        window.event(Event::PointerMoved(pos));
        window.run_ok();
        window.event(Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        window.run_ok();
    }
    settle(&mut window);
    let after = window.get_by_label("notas, 1 coluna").rect();
    let moved = after.min - before.min;
    assert!((moved - vec2(120.0, 40.0)).length() < 1.5, "{moved:?}");
    assert_eq!(session(&mut window).places.len(), 7);
    let _ = pos2(0.0, 0.0);
}

#[test]
fn the_diagram_follows_the_tables() {
    let mut window = store_window(Theme::Light);
    press(&mut window, Key::F7);
    settle(&mut window);
    run_sql(
        &mut window,
        "CREATE TABLE nova (id INT, cidade INT REFERENCES cidades (id))",
    );
    press(&mut window, Key::F7);
    settle(&mut window);
    window.get_by_label("nova, 2 colunas, aponta para cidades");
    let mut empty = window_with(FerrousDB::in_memory(), Theme::Light, vec2(900.0, 560.0));
    press(&mut empty, Key::F7);
    settle(&mut empty);
    empty.get_by_label("O diagrama aparece quando houver tabelas.");
}

/// What has no field is shown, and nothing that is changed takes it away.
#[test]
fn what_is_defined_in_sql_is_shown_and_kept() {
    let mut db = FerrousDB::in_memory();
    for statement in [
        "CREATE TABLE recursos (id TEXT PRIMARY KEY DEFAULT (LOWER(HEX(RANDOMBLOB(16)))), dono TEXT AS (UPPER(id)) VIRTUAL, pai TEXT, versao INTEGER DEFAULT 1, CONSTRAINT pai_existe FOREIGN KEY (pai) REFERENCES recursos (id) ON DELETE SET NULL ON UPDATE CASCADE, UNIQUE (pai, versao))",
        "CREATE INDEX por_pai ON recursos (pai, versao DESC) WHERE versao > 1",
        "CREATE TRIGGER nova_versao AFTER UPDATE ON recursos WHEN NEW.versao = OLD.versao BEGIN UPDATE recursos SET versao = OLD.versao + 1 WHERE id = NEW.id; END",
        "INSERT INTO recursos (id) VALUES ('a')",
    ] {
        db.execute(statement).unwrap();
    }
    let mut window = window_with(db, Theme::Light, vec2(1360.0, 820.0));
    session(&mut window).open_structure("recursos");
    settle(&mut window);
    let shown = [
        "CONSTRAINT pai_existe FOREIGN KEY (pai) REFERENCES recursos (id) ON DELETE SET NULL ON UPDATE CASCADE",
        "UNIQUE (pai, versao)",
        "INDEX por_pai (pai, versao DESC) WHERE versao > 1",
        "TRIGGER nova_versao AFTER UPDATE ON recursos FOR EACH ROW WHEN NEW.versao = OLD.versao",
    ];
    for text in shown {
        window.get_by_label(text);
    }
    if let Ok(path) = std::env::var("FERROUS_SHOW") {
        window.render().unwrap().save(path).unwrap();
    }

    write(&mut window, "Nome da tabela", "coisas");
    assert!(
        problem(&mut window).is_some_and(|told| told.contains("o gatilho nova_versao")),
        "what a trigger needs is told"
    );
}
