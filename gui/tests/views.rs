//! Views, bytes and numbers with a fraction in the whole window, driven
//! without a display.

mod common;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use common::*;
use egui::{accesskit::Role, vec2, Key, Theme};
use egui_kittest::{kittest::Queryable as _, SnapshotResults};
use ferrous_db::{DataType, FerrousDB};
use ferrous_gui::app::{App, Command};

type Answers = Arc<Mutex<Vec<Option<PathBuf>>>>;

/// A shop with prices, pictures and views.
fn store() -> FerrousDB {
    let mut db = FerrousDB::in_memory();
    for statement in [
        "CREATE TABLE produtos (id INTEGER PRIMARY KEY, nome TEXT NOT NULL, preco REAL CHECK (preco > 0), foto BLOB, estoque INTEGER)",
        "INSERT INTO produtos VALUES (1, 'Caderno', 18.9, x'89504E470D0A1A0A', 40), (2, 'Lápis', 2.5, NULL, 310), (3, 'Mochila', 249.0, x'', 7)",
        "INSERT INTO produtos VALUES (4, 'Borracha', 1.75, NULL, 0), (5, 'Estojo', 32.4, NULL, 12), (6, 'Régua', NULL, NULL, 55)",
        "CREATE TABLE medidas (sensor TEXT, valor REAL)",
        "INSERT INTO medidas VALUES ('a', 1.5), ('a', 1.5), ('b', -0.25), ('a', 1.5)",
        "CREATE VIEW baratos AS SELECT nome, preco FROM produtos WHERE preco < 20 ORDER BY preco",
        "CREATE VIEW resumo (itens, total, media) AS SELECT COUNT(*), SUM(preco), AVG(preco) FROM produtos",
    ] {
        db.execute(statement).unwrap();
    }
    let mut picture: Vec<u8> = vec![0x89, b'P', b'N', b'G'];
    picture.extend((0..6_000_u32).map(|n| (n * 7 % 256) as u8));
    let values = [
        ("id".to_string(), DataType::Integer(7)),
        ("nome".to_string(), DataType::Text("Cartaz".into())),
        ("foto".to_string(), DataType::Blob(picture.into())),
    ];
    db.insert_into("produtos", values.into()).unwrap();
    db
}

fn window_with(mode: Theme, size: egui::Vec2) -> (Window, Answers) {
    let answers = answers(&[]);
    let mut app = App::new(None).with_picker(picker(&answers));
    app.show_database(Path::new("/dados/loja.ferrous"), store());
    (show_sized(app, mode, size), answers)
}

fn window() -> (Window, Answers) {
    window_with(Theme::Light, vec2(1360.0, 820.0))
}

fn open(window: &mut Window, name: &str) {
    session(window).open_table(name);
    settle(window);
}

fn run(window: &mut Window, command: Command) {
    let ctx = window.ctx.clone();
    window.state_mut().run(&ctx, command);
    wait(window);
}

fn wait(window: &mut Window) {
    for _ in 0..6 {
        settle(window);
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
}

fn pick_file(answers: &Answers, path: &Path) {
    answers.lock().unwrap().push(Some(path.to_path_buf()));
}

fn told(window: &Window) -> String {
    window.state().notice().unwrap_or_default().to_string()
}

/// The rows the active tab shows, as they are painted.
fn shown(window: &mut Window) -> Vec<String> {
    use ferrous_gui::grid::RowSource as _;
    let (table, db) = session(window).active_table().expect("a table");
    let overlay = table.overlay(&db);
    let cell = |row, column| {
        let text = overlay.glimpse(row, column);
        text.unwrap_or_else(|| "NULL".to_string())
    };
    (0..overlay.row_count())
        .map(|row| {
            let cells: Vec<String> = (0..overlay.columns().len()).map(|c| cell(row, c)).collect();
            cells.join("|")
        })
        .collect()
}

fn database(window: &mut Window) -> Arc<FerrousDB> {
    session(window).db.clone().expect("the database")
}

// ---------------------------------------------------------------- looks

#[test]
fn looks_right() {
    let mut results = SnapshotResults::new();

    let (mut window, _) = window_with(Theme::Light, vec2(1360.0, 820.0));
    open(&mut window, "baratos");
    focus_cell(&mut window, 1, 1);
    window.snapshot("view-claro");
    results.extend_harness(&mut window);

    let (mut window, _) = window_with(Theme::Dark, vec2(1360.0, 820.0));
    open(&mut window, "produtos");
    focus_cell(&mut window, 1, 2);
    window.snapshot("tipos-escuro");
    results.extend_harness(&mut window);

    let (mut window, _) = window_with(Theme::Light, vec2(1360.0, 820.0));
    open(&mut window, "produtos");
    focus_cell(&mut window, 6, 3);
    run(&mut window, Command::OpenText);
    window.snapshot("bytes-claro");
    results.extend_harness(&mut window);

    let (mut window, _) = window_with(Theme::Dark, vec2(720.0, 520.0));
    open(&mut window, "produtos");
    focus_cell(&mut window, 6, 3);
    run(&mut window, Command::OpenText);
    window.snapshot("bytes-pequena");
    results.extend_harness(&mut window);

    let (mut window, _) = window_with(Theme::Light, vec2(1360.0, 820.0));
    session(&mut window).open_query("SELECT nome, estoque FROM produtos WHERE estoque < 50");
    settle(&mut window);
    run(&mut window, Command::CreateView);
    type_text(&mut window, "produtos");
    press(&mut window, Key::Enter);
    settle(&mut window);
    window.snapshot("criar-view-claro");
    results.extend_harness(&mut window);
}

// ---------------------------------------------------------------- views

#[test]
fn a_view_is_listed_and_shows_its_rows() {
    let (mut window, _) = window();
    window.get_by_role_and_label(Role::TreeItem, "resumo");
    window
        .get_by_role_and_label(Role::TreeItem, "baratos")
        .click();
    settle(&mut window);
    assert_eq!(active_name(&window), "baratos");
    assert_eq!(
        shown(&mut window),
        ["Borracha|1.75", "Lápis|2.5", "Caderno|18.9"]
    );
    open(&mut window, "resumo");
    assert_eq!(shown(&mut window), ["7|304.55|60.910000000000004"]);
    // Its columns are of the types of what they are.
    let (table, _) = session(&mut window).active_table().unwrap();
    let types: Vec<&str> = (table.columns.iter())
        .map(|column| column.data_type.as_str())
        .collect();
    assert_eq!(types, ["INTEGER", "REAL", "REAL"]);
}

/// One that a damaged file, or a program, left.
#[test]
fn a_view_that_cannot_be_read_says_why() {
    let mut db = store();
    let view = ferrous_db::View {
        name: "perdida".to_string(),
        columns: Vec::new(),
        query: "SELECT a FROM nada".to_string(),
    };
    db.views.insert(view.name.clone(), view);
    let mut app = App::new(None);
    app.show_database(Path::new("/dados/loja.ferrous"), db);
    let mut window = show_sized(app, Theme::Light, vec2(1360.0, 820.0));
    window
        .get_by_role_and_label(Role::TreeItem, "perdida")
        .click();
    settle(&mut window);
    assert_eq!(
        told(&window),
        "A view perdida não pode ser lida. A tabela nada não existe."
    );
    // Nor is it in what makes the database again.
    let db = database(&mut window);
    let order = ferrous_gui::exchange::export::views_in_order(&db);
    let names: Vec<&str> = order.iter().map(|view| view.name.as_str()).collect();
    assert_eq!(names, ["baratos", "resumo"]);
    drop(order);
    drop(db);
    run(&mut window, Command::Check);
    let found = window.query_all_by_label_contains("Esta view não pode ser lida");
    assert!(found.count() > 0);
}

/// What only the rows can tell, and the columns cannot.
#[test]
fn a_view_whose_rows_cannot_be_read_is_not_exported_empty() {
    let dir = TempDir::new("view-que-falha");
    let (mut window, answers) = window();
    let sql = "CREATE TABLE g (a INTEGER); INSERT INTO g VALUES (9223372036854775807), (1); \
               CREATE VIEW soma AS SELECT SUM(a) AS s FROM g";
    session(&mut window).open_query(sql);
    settle(&mut window);
    run(&mut window, Command::RunAll);
    open(&mut window, "soma");
    let why = "A view não pode ser lida. O resultado de SUM(a) é grande demais para um INTEGER.";
    window.get_by_label(why);
    // Nor is it tried again and again.
    let (table, _) = session(&mut window).active_table().unwrap();
    assert!(!table.is_unread());
    let path = dir.join("soma.csv");
    pick_file(&answers, &path);
    run(&mut window, Command::Export);
    click(&mut window, "Escolher arquivo…");
    wait(&mut window);
    assert_eq!(
        told(&window),
        "soma.csv não foi escrito. O resultado de SUM(a) é grande demais para um INTEGER."
    );
    assert!(!path.exists());
    // Once it can be read it is.
    run_sql(&mut window, "DELETE FROM g WHERE a = 1");
    open(&mut window, "soma");
    assert_eq!(shown(&mut window), ["9223372036854775807"]);
    assert!(window.query_by_label(why).is_none());
    // And what it had is not there when it no longer can.
    run_sql(&mut window, "INSERT INTO g VALUES (2)");
    open(&mut window, "soma");
    window.get_by_label(why);
    assert!(shown(&mut window).is_empty());
}

#[test]
fn the_rows_of_a_view_are_sorted_and_filtered_but_not_changed() {
    let (mut window, _) = window();
    open(&mut window, "baratos");
    focus_cell(&mut window, 0, 0);
    for command in [
        Command::InsertRow,
        Command::DeleteRow,
        Command::SetNull,
        Command::Paste,
        Command::Replace,
        Command::RenameTable,
        Command::NewIndex,
    ] {
        assert!(!window.state().can(command), "{command:?}");
    }
    type_text(&mut window, "x");
    assert!(!grid(&mut window).is_editing());
    press(&mut window, Key::Delete);
    assert!(session(&mut window).changed_tabs().is_empty());
    assert!(window.query_by_label("Nova linha").is_none());
    window.get_by_label("Só leitura");

    run(&mut window, Command::SortDescending);
    assert_eq!(
        shown(&mut window),
        ["Lápis|2.5", "Caderno|18.9", "Borracha|1.75"]
    );
    let (table, _) = session(&mut window).active_table().unwrap();
    table.set_filter("preco > 2");
    settle(&mut window);
    assert_eq!(shown(&mut window), ["Lápis|2.5", "Caderno|18.9"]);
    let (table, _) = session(&mut window).active_table().unwrap();
    table.set_filter("rowid = 1");
    settle(&mut window);
    let (table, _) = session(&mut window).active_table().unwrap();
    let error = table.filter_error.clone().unwrap();
    assert!(error.contains("A coluna rowid não existe"), "{error}");
    // The cell can be read, and only that.
    focus_cell(&mut window, 0, 0);
    run(&mut window, Command::OpenText);
    window.get_by_label("Fechar");
    assert!(window.query_by_label("Aplicar").is_none());
}

#[test]
fn a_view_follows_what_is_written_to_its_table() {
    let (mut window, _) = window();
    open(&mut window, "baratos");
    let (table, _) = session(&mut window).active_table().unwrap();
    table.set_filter("preco < 10");
    settle(&mut window);
    assert_eq!(shown(&mut window).len(), 2);
    // Changed in the grid.
    open(&mut window, "produtos");
    focus_cell(&mut window, 0, 2);
    type_text(&mut window, "3,25");
    press(&mut window, Key::Enter);
    assert_eq!(
        pending_sql(&mut window),
        ["UPDATE produtos SET preco = 3.25 WHERE id = 1;"]
    );
    ctrl(&mut window, Key::S);
    open(&mut window, "baratos");
    assert_eq!(
        shown(&mut window),
        ["Borracha|1.75", "Lápis|2.5", "Caderno|3.25"]
    );
    // And with SQL.
    run_sql(&mut window, "DELETE FROM produtos WHERE id = 2");
    open(&mut window, "baratos");
    assert_eq!(shown(&mut window), ["Borracha|1.75", "Caderno|3.25"]);
    // Other rows are put in the order that was asked for, whenever they come.
    let (table, db) = session(&mut window).active_table().unwrap();
    table.sort_by_header(0, false);
    drop(db);
    settle(&mut window);
    let (table, db) = session(&mut window).active_table().unwrap();
    table.sort_by_header(0, false);
    drop(db);
    settle(&mut window);
    assert_eq!(shown(&mut window), ["Caderno|3.25", "Borracha|1.75"]);
    let (table, db) = session(&mut window).active_table().unwrap();
    table.read((*db).clone());
    assert!(table.is_stale());
    drop(db);
    settle(&mut window);
    assert_eq!(shown(&mut window), ["Caderno|3.25", "Borracha|1.75"]);
    // Another definition is another table to the tab.
    let sql = "DROP VIEW baratos; CREATE VIEW baratos AS SELECT id FROM produtos WHERE preco > 30";
    session(&mut window).open_query(sql);
    settle(&mut window);
    run(&mut window, Command::RunAll);
    open(&mut window, "baratos");
    assert_eq!(shown(&mut window), ["3", "5"]);
    // Without it the tab goes away.
    run_sql(&mut window, "DROP VIEW baratos");
    assert!(!tab_names(&window).contains(&"baratos".to_string()));
    // And a view that takes the place of a table, columns and all, is a view.
    open(&mut window, "medidas");
    let (table, _) = session(&mut window).active_table().unwrap();
    assert!(!table.is_view());
    let sql = "DROP TABLE medidas; \
               CREATE VIEW medidas AS SELECT nome AS sensor, preco AS valor FROM produtos WHERE id = 5";
    session(&mut window).open_query(sql);
    settle(&mut window);
    run(&mut window, Command::RunAll);
    open(&mut window, "medidas");
    let (table, _) = session(&mut window).active_table().unwrap();
    assert!(table.is_view());
    assert_eq!(shown(&mut window), ["Estojo|32.4"]);
}

#[test]
fn a_view_is_made_of_a_query() {
    let (mut window, _) = window();
    session(&mut window).open_query("SELECT 1;\n\nSELECT nome FROM produtos WHERE estoque > 10;");
    settle(&mut window);
    // The statement the cursor is in.
    let query = session(&mut window).active_query().unwrap();
    let length = query.editor.text.len();
    query.editor.select(length - 5..length - 5);
    settle(&mut window);
    run(&mut window, Command::CreateView);
    for (name, why) in [
        ("produtos", "Já existe uma tabela chamada produtos"),
        ("resumo", "Já existe uma view chamada resumo"),
    ] {
        ctrl(&mut window, Key::A);
        type_text(&mut window, name);
        press(&mut window, Key::Enter);
        settle(&mut window);
        assert!(
            window.query_by_label_contains(why).is_some(),
            "{name} was accepted"
        );
    }
    ctrl(&mut window, Key::A);
    type_text(&mut window, "com estoque");
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(told(&window), "View com estoque criada.");
    assert_eq!(active_name(&window), "com estoque");
    assert_eq!(shown(&mut window), ["Caderno", "Lápis", "Estojo", "Régua"]);
    let db = database(&mut window);
    assert!(db.views["com estoque"].query.contains("estoque > 10"));
    drop(db);
    // Nor does what ends it matter.
    session(&mut window).open_query("SELECT id FROM produtos ;; ");
    settle(&mut window);
    let query = session(&mut window).active_query().unwrap();
    query.editor.select(0..27);
    settle(&mut window);
    run(&mut window, Command::CreateView);
    ctrl(&mut window, Key::A);
    type_text(&mut window, "ids");
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(told(&window), "View ids criada.");

    // Nothing else can be one.
    for sql in [
        "DELETE FROM produtos",
        "SELECT nome FROM produtos; SELECT 1",
        "x",
    ] {
        session(&mut window).open_query(sql);
        settle(&mut window);
        let query = session(&mut window).active_query().unwrap();
        let length = query.editor.text.len();
        query.editor.select(0..length);
        settle(&mut window);
        run(&mut window, Command::CreateView);
        assert!(window.query_by_label("Nome da view").is_none(), "{sql}");
        assert!(
            told(&window).contains("Uma view é feita de um SELECT"),
            "{sql}"
        );
    }
}

#[test]
fn the_definition_of_a_view_is_seen_copied_and_changed() {
    let (mut window, _) = window();
    open(&mut window, "baratos");
    click(&mut window, "SQL da view");
    let text = session(&mut window)
        .active_query()
        .unwrap()
        .editor
        .text
        .clone();
    assert!(text.starts_with("DROP VIEW baratos;\n\nCREATE VIEW baratos AS SELECT"));
    let query = session(&mut window).active_query().unwrap();
    query.editor.text = text.replace("< 20", "< 2.0");
    settle(&mut window);
    run(&mut window, Command::RunAll);
    open(&mut window, "baratos");
    assert_eq!(shown(&mut window), ["Borracha|1.75"]);
    // The same key as for the structure of a table.
    press(&mut window, Key::F4);
    settle(&mut window);
    assert!(active_name(&window).starts_with("Consulta"));
    open(&mut window, "baratos");
    run(&mut window, Command::CopyDefinition);
    assert_eq!(told(&window), "A definição de baratos foi copiada.");
}

#[test]
fn what_a_view_is_made_of_is_not_dropped() {
    let (mut window, _) = window();
    session(&mut window).open_query("CREATE VIEW nomes AS SELECT nome FROM baratos");
    settle(&mut window);
    run(&mut window, Command::RunAll);
    open(&mut window, "produtos");
    run(&mut window, Command::DropTable);
    window.get_by_label_contains("as views baratos, resumo são feitas dela");
    click(&mut window, "Fechar");
    open(&mut window, "baratos");
    run(&mut window, Command::DropTable);
    window.get_by_label("Excluir a view baratos?");
    window.get_by_label_contains("a view nomes é feita dela");
    click(&mut window, "Fechar");
    open(&mut window, "nomes");
    run(&mut window, Command::DropTable);
    window.get_by_label("DROP VIEW nomes;");
    click(&mut window, "Excluir view");
    assert_eq!(told(&window), "View nomes excluída.");
    assert!(!tab_names(&window).contains(&"nomes".to_string()));
    let db = database(&mut window);
    assert_eq!(db.views.len(), 2);
}

#[test]
fn a_view_is_exported_as_it_is_shown() {
    let dir = TempDir::new("view-exportada");
    let (mut window, answers) = window();
    open(&mut window, "baratos");
    let (table, _) = session(&mut window).active_table().unwrap();
    table.set_filter("preco > 2");
    settle(&mut window);
    let path = dir.join("baratos.csv");
    pick_file(&answers, &path);
    run(&mut window, Command::Export);
    assert!(window.query_by_label("SQL").is_none(), "it is no table");
    click(&mut window, "Escolher arquivo…");
    wait(&mut window);
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "nome,preco\r\nLápis,2.5\r\nCaderno,18.9\r\n"
    );
    pick_file(&answers, &path);
    run(&mut window, Command::Export);
    click(&mut window, "Todas (3)");
    click(&mut window, "Escolher arquivo…");
    wait(&mut window);
    assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 4);

    // With the whole database, after what they are made of.
    run_sql(&mut window, "CREATE VIEW z AS SELECT nome FROM baratos");
    run_sql(&mut window, "CREATE VIEW b AS SELECT nome FROM z");
    run_sql(&mut window, "CREATE VIEW a AS SELECT nome FROM b");
    let path = dir.join("tudo.sql");
    pick_file(&answers, &path);
    run(&mut window, Command::ExportDatabase);
    click(&mut window, "Escolher arquivo…");
    wait(&mut window);
    let sql = fs::read_to_string(&path).unwrap();
    let mut again = FerrousDB::in_memory();
    for range in ferrous_gui::editor::statements::statements(&sql) {
        again.execute(&sql[range]).unwrap();
    }
    let db = database(&mut window);
    assert!(again.views == db.views);
    assert!(again.tables["produtos"].rows == db.tables["produtos"].rows);
}

// ---------------------------------------------------------------- bytes

#[test]
fn bytes_come_from_a_file_and_go_to_one() {
    let dir = TempDir::new("bytes");
    let (mut window, answers) = window();
    open(&mut window, "produtos");
    let file = dir.join("foto.png");
    let bytes: Vec<u8> = (0..=255).cycle().take(3_000).collect();
    fs::write(&file, &bytes).unwrap();

    focus_cell(&mut window, 1, 3);
    run(&mut window, Command::OpenText);
    window.get_by_label("sem valor (NULL)");
    assert!(window.query_by_label("Salvar em arquivo…").is_none());
    assert_eq!(focused(&window).as_deref(), Some("Fechar"));
    pick_file(&answers, &file);
    click(&mut window, "Carregar arquivo…");
    wait(&mut window);
    let sql = pending_sql(&mut window);
    assert!(
        sql[0].starts_with("UPDATE produtos SET foto = x'000102"),
        "{sql:?}"
    );
    // The grid and the review show only the start of them.
    let part = "3.000 bytes: x'000102";
    assert!(shown(&mut window)[1].contains(part));
    // It can be taken back like any other change.
    ctrl(&mut window, Key::Z);
    assert!(pending_sql(&mut window).is_empty());
    ctrl(&mut window, Key::Y);
    ctrl(&mut window, Key::S);
    let db = database(&mut window);
    assert_eq!(
        db.tables["produtos"].rows[1].get(3),
        Some(&DataType::Blob(bytes.clone().into()))
    );
    drop(db);

    let copy = dir.join("copia.png");
    focus_cell(&mut window, 1, 3);
    run(&mut window, Command::OpenText);
    window.get_by_label("3.000 bytes");
    pick_file(&answers, &copy);
    click(&mut window, "Salvar em arquivo…");
    wait(&mut window);
    assert_eq!(told(&window), "3.000 bytes para copia.png.");
    assert_eq!(fs::read(&copy).unwrap(), bytes);

    focus_cell(&mut window, 1, 3);
    run(&mut window, Command::OpenText);
    click(&mut window, "Deixar sem valor");
    assert_eq!(
        pending_sql(&mut window),
        ["UPDATE produtos SET foto = NULL WHERE id = 2;"]
    );
    let (table, db) = session(&mut window).active_table().unwrap();
    let before = table.changes(&db)[0].before.clone().unwrap();
    assert!(before.starts_with(part) && before.len() < 100, "{before}");
    drop(db);
    // Nothing, when nothing is chosen.
    ctrl(&mut window, Key::Z);
    focus_cell(&mut window, 1, 3);
    run(&mut window, Command::OpenText);
    click(&mut window, "Carregar arquivo…");
    wait(&mut window);
    assert!(pending_sql(&mut window).is_empty());
    // Nor what cannot be read.
    focus_cell(&mut window, 1, 3);
    run(&mut window, Command::OpenText);
    pick_file(&answers, &dir.join("nada.png"));
    click(&mut window, "Carregar arquivo…");
    wait(&mut window);
    assert!(told(&window).contains("nada.png não foi carregado"));
    // Nor over the database that is open.
    focus_cell(&mut window, 1, 3);
    run(&mut window, Command::OpenText);
    pick_file(&answers, Path::new("/dados/loja.ferrous.lock"));
    click(&mut window, "Salvar em arquivo…");
    wait(&mut window);
    assert!(told(&window).contains("arquivo do banco que está aberto"));
}

/// The cell the file was asked for may be of another row by then.
#[test]
fn bytes_are_not_loaded_when_the_rows_changed_meanwhile() {
    let dir = TempDir::new("bytes-tarde");
    let file = dir.join("foto.png");
    fs::write(&file, [1, 2, 3]).unwrap();
    let (choose, chosen) = std::sync::mpsc::channel::<()>();
    let chosen = Mutex::new(chosen);
    let slow = move |_, _: Option<&Path>| {
        chosen.lock().unwrap().recv().ok()?;
        Some(file.clone())
    };
    let mut app = App::new(None).with_picker(Arc::new(slow));
    app.show_database(Path::new("/dados/loja.ferrous"), store());
    let mut window = show_sized(app, Theme::Light, vec2(1360.0, 820.0));
    open(&mut window, "produtos");
    for changed in [true, false] {
        focus_cell(&mut window, 1, 3);
        run(&mut window, Command::OpenText);
        window.get_by_label("Carregar arquivo…").click();
        window.run_ok();
        if changed {
            let (table, _) = session(&mut window).active_table().unwrap();
            table.rows_changed();
        }
        choose.send(()).unwrap();
        wait(&mut window);
        assert_eq!(pending_sql(&mut window).is_empty(), changed);
        assert_eq!(told(&window).contains("As linhas mudaram"), changed);
    }
}

#[test]
fn bytes_are_typed_in_the_grid_and_seen_in_part() {
    let (mut window, _) = window();
    open(&mut window, "produtos");
    let rows = shown(&mut window);
    assert!(rows[0].ends_with("x'89504E470D0A1A0A'|40"), "{}", rows[0]);
    assert!(rows[6].contains("|6.004 bytes: x'89504E47"), "{}", rows[6]);
    focus_cell(&mut window, 1, 3);
    for (text, accepted) in [("xyz", false), ("0aFF", true)] {
        type_text(&mut window, text);
        press(&mut window, Key::Enter);
        settle(&mut window);
        assert_eq!(edit_error(&mut window).is_none(), accepted, "{text}");
        if !accepted {
            let error = edit_error(&mut window).unwrap();
            assert!(error.contains("só bytes"), "{error}");
            press(&mut window, Key::Escape);
        }
    }
    assert_eq!(
        pending_sql(&mut window),
        ["UPDATE produtos SET foto = x'0AFF' WHERE id = 2;"]
    );
    run(&mut window, Command::Discard);
    // Of a result they are only read.
    run_sql(&mut window, "SELECT foto FROM produtos WHERE id = 7");
    window.get_by_role(Role::Grid).focus();
    window.run_ok();
    press(&mut window, Key::Enter);
    settle(&mut window);
    window.get_by_label("6.004 bytes");
    window.get_by_label("Só os primeiros 4.096 bytes aparecem aqui.");
    assert!(window.query_by_label("Carregar arquivo…").is_none());
}

// -------------------------------------------------------------- numbers

#[test]
fn numbers_with_a_fraction_are_typed_summed_and_checked() {
    let (mut window, _) = window();
    open(&mut window, "produtos");
    focus_cell(&mut window, 5, 2);
    type_text(&mut window, "dois");
    press(&mut window, Key::Enter);
    let error = edit_error(&mut window).unwrap();
    assert!(error.contains("só números, como 2.5"), "{error}");
    press(&mut window, Key::Escape);
    type_text(&mut window, "0,5");
    press(&mut window, Key::Enter);
    assert_eq!(
        pending_sql(&mut window),
        ["UPDATE produtos SET preco = 0.5 WHERE id = 6;"]
    );
    ctrl(&mut window, Key::Z);
    let corner = |row, column| ferrous_gui::grid::CellPos { row, column };
    grid(&mut window).select(corner(0, 2), corner(3, 2));
    settle(&mut window);
    window.get_by_label_contains("4 células, soma 272,15");
    // Both kinds of number at once.
    grid(&mut window).select(corner(0, 2), corner(1, 4));
    settle(&mut window);
    window.get_by_label_contains("soma 371,4");
}

/// Equal rows are told apart by their ids.
#[test]
fn rows_that_are_the_same_are_changed_one_by_one() {
    let (mut window, _) = window();
    open(&mut window, "medidas");
    let (table, _) = session(&mut window).active_table().unwrap();
    table.set_filter("sensor = 'a'");
    settle(&mut window);
    focus_cell(&mut window, 1, 1);
    type_text(&mut window, "9");
    press(&mut window, Key::Enter);
    focus_cell(&mut window, 2, 0);
    run(&mut window, Command::DeleteRow);
    assert_eq!(
        pending_sql(&mut window),
        [
            "DELETE FROM medidas WHERE rowid = 4;",
            "UPDATE medidas SET valor = 9.0 WHERE rowid = 2;"
        ]
    );
    ctrl(&mut window, Key::S);
    let db = database(&mut window);
    let kept: Vec<(i64, Option<&DataType>)> = (db.tables["medidas"].rows.iter())
        .map(|row| (row.id, row.get(1)))
        .collect();
    let real = |number| DataType::Real(ferrous_db::Real::new(number).unwrap());
    assert_eq!(
        kept,
        [
            (1, Some(&real(1.5))),
            (2, Some(&real(9.0))),
            (3, Some(&real(-0.25)))
        ]
    );
}
