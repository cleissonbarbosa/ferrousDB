//! Taking data from files and giving it to them, in the whole window, driven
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
use ferrous_gui::{
    app::{App, Command},
    settings::Settings,
};

type Answers = Arc<Mutex<Vec<Option<PathBuf>>>>;

/// A window with a database, whose files are chosen by what is put in a list.
fn window_with(db: FerrousDB, mode: Theme, size: egui::Vec2) -> (Window, Answers) {
    let answers = answers(&[]);
    let mut app = App::new(None).with_picker(picker(&answers));
    app.show_database(Path::new("/dados/loja.ferrous"), db);
    (show_sized(app, mode, size), answers)
}

fn window() -> (Window, Answers) {
    window_with(shop(), Theme::Light, vec2(1360.0, 820.0))
}

fn run(window: &mut Window, command: Command) {
    let ctx = window.ctx.clone();
    window.state_mut().run(&ctx, command);
    wait(window);
}

/// Frames until nothing is being done, in dialogs either.
fn wait(window: &mut Window) {
    for _ in 0..6 {
        settle(window);
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
}

fn pick_file(answers: &Answers, path: &Path) {
    answers.lock().unwrap().push(Some(path.to_path_buf()));
}

/// Opens the window that takes the rows of a file.
fn import(window: &mut Window, answers: &Answers, path: &Path) {
    pick_file(answers, path);
    run(window, Command::Import);
}

fn choose(window: &mut Window, cell: &str, option: &str) {
    window.get_by_role_and_label(Role::ComboBox, cell).click();
    window.run_ok();
    window.run_ok();
    window
        .get_by_role_and_label(Role::ListBoxOption, option)
        .click();
    wait(window);
}

fn rows(window: &mut Window, sql: &str) -> Vec<Vec<String>> {
    let db = session(window).db.clone().unwrap();
    let text = |value: Option<DataType>| value.map_or("NULL".to_string(), |v| v.get_value());
    let rows = db.query(sql).unwrap().rows.into_iter();
    rows.map(|row| row.into_iter().map(text).collect())
        .collect()
}

fn told(window: &Window) -> String {
    window.state().notice().unwrap_or_default().to_string()
}

const PEOPLE: &str = "id;nome;nascida;cep;ativa\n1;Marina Couto;1988;01310-100;true\n2;\"Ravi; o velho\";1979;50030-230;false\n3;Odete;;90010;true\n";

// ---------------------------------------------------------------- looks

#[test]
fn looks_right() {
    let dir = TempDir::new("arquivos-imagens");
    let mut results = SnapshotResults::new();

    let (mut window, _) = window();
    session(&mut window)
        .active_table()
        .unwrap()
        .0
        .set_filter("idade > 60");
    settle(&mut window);
    run(&mut window, Command::Export);
    window.snapshot("exportar-claro");
    results.extend_harness(&mut window);

    let people = dir.join("clientes novos.csv");
    fs::write(&people, PEOPLE).unwrap();
    for (mode, name) in [
        (Theme::Light, "importar-claro"),
        (Theme::Dark, "importar-escuro"),
    ] {
        let (mut window, answers) = window_with(shop(), mode, vec2(1360.0, 820.0));
        import(&mut window, &answers, &people);
        window.snapshot(name);
        results.extend_harness(&mut window);
    }

    let bad = dir.join("clientes.csv");
    fs::write(
        &bad,
        "id,nome,idade,extra\n9001,Ana,trinta,a\n9002,Ivo,41,b\n9003,Zu,doze,c\n",
    )
    .unwrap();
    let (mut window, answers) = window_with(shop(), Theme::Light, vec2(1360.0, 820.0));
    import(&mut window, &answers, &bad);
    choose(&mut window, "Para onde vai extra", "email");
    window.snapshot("importar-nao-serve-claro");
    results.extend_harness(&mut window);

    let (mut window, answers) = window_with(shop(), Theme::Light, vec2(720.0, 520.0));
    import(&mut window, &answers, &people);
    window.snapshot("importar-pequena");
    results.extend_harness(&mut window);

    let script = dir.join("loja.sql");
    fs::write(&script, "-- Loja\nCREATE TABLE a (id INTEGER PRIMARY KEY);\nINSERT INTO a VALUES (1), (2);\nINSERT INTO a VALUES (1);\n").unwrap();
    let (mut window, answers) = window_with(shop(), Theme::Light, vec2(1360.0, 820.0));
    import(&mut window, &answers, &script);
    click(&mut window, "Executar tudo");
    wait(&mut window);
    window.snapshot("executar-arquivo-claro");
    results.extend_harness(&mut window);

    let (mut window, _) = window_with(damaged(), Theme::Light, vec2(1360.0, 820.0));
    run(&mut window, Command::Check);
    no_time(&mut window);
    window.snapshot("verificar-claro");
    results.extend_harness(&mut window);

    let (mut window, _) = window_with(shop(), Theme::Dark, vec2(1360.0, 820.0));
    press(&mut window, Key::F10);
    press(&mut window, Key::ArrowDown);
    window.snapshot("menu-arquivo-escuro");
    results.extend_harness(&mut window);
}

/// Times are never the same.
fn no_time(window: &mut Window) {
    window
        .state_mut()
        .set_check_time(std::time::Duration::from_millis(2));
    window.run_ok();
}

/// A database with rows that no statement would let in.
fn damaged() -> FerrousDB {
    let mut db = shop();
    let mut put = |table: &str, row: usize, column: &str, value: Option<DataType>| {
        let table = db.tables.get_mut(table).unwrap();
        let column = table.position(column).unwrap();
        table.rows[row].values[column] = value;
    };
    put("clientes", 4, "nome", None);
    put("clientes", 9, "nome", None);
    put("clientes", 20, "idade", Some(DataType::Integer(-5)));
    put(
        "leituras",
        2,
        "pressao",
        Some(DataType::Text("alta".into())),
    );
    db
}

// --------------------------------------------------------------- export

#[test]
fn a_table_is_exported_in_every_format() {
    let dir = TempDir::new("exportar");
    let (mut window, answers) = window();
    for (format, name, start) in [
        ("CSV", "a.csv", "id,nome,email,cidade,idade,ativo\r\n1,"),
        ("JSON", "a.json", "[\n{\"id\": 1, \"nome\": "),
        ("SQL", "a.sql", "CREATE TABLE clientes ("),
    ] {
        let path = dir.join(name);
        pick_file(&answers, &path);
        run(&mut window, Command::Export);
        if format != "CSV" {
            click(&mut window, format);
        }
        click(&mut window, "Escolher arquivo…");
        wait(&mut window);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(start), "{format}: {}", &text[..60]);
        assert_eq!(
            told(&window),
            format!("2.000 linhas exportadas para {name}.")
        );
    }
    // The last format is remembered.
    assert_eq!(window.state().settings().export.format.name(), "SQL");
}

#[test]
fn only_the_rows_that_are_shown_are_exported_in_their_order() {
    let dir = TempDir::new("exportar-filtro");
    let (mut window, answers) = window();
    let (table, _) = session(&mut window).active_table().unwrap();
    table.set_filter("id < 4");
    table.sort_by_header(0, false);
    table.sort_by_header(0, false);
    settle(&mut window);
    let path = dir.join("sem-extensao");
    pick_file(&answers, &path);
    run(&mut window, Command::Export);
    click(&mut window, "Escolher arquivo…");
    wait(&mut window);
    let text = fs::read_to_string(dir.join("sem-extensao.csv")).unwrap();
    let ids: Vec<&str> = text
        .lines()
        .map(|line| line.split(',').next().unwrap())
        .collect();
    assert_eq!(ids, ["id", "3", "2", "1"]);

    // What the system did not ask about is asked about here.
    settle(&mut window);
    let before = focused(&window);
    assert!(before.is_some());
    pick_file(&answers, &path);
    run(&mut window, Command::Export);
    click(&mut window, "Escolher arquivo…");
    wait(&mut window);
    window.get_by_label("Substituir sem-extensao.csv?");
    assert_eq!(focused(&window).as_deref(), Some("Cancelar"));
    fs::write(dir.join("sem-extensao.csv"), "meu").unwrap();
    press(&mut window, Key::Enter);
    wait(&mut window);
    let kept = fs::read_to_string(dir.join("sem-extensao.csv")).unwrap();
    assert_eq!(kept, "meu");
    settle(&mut window);
    assert_eq!(focused(&window), before, "the rows have the keyboard again");
    pick_file(&answers, &path);
    run(&mut window, Command::Export);
    click(&mut window, "Escolher arquivo…");
    wait(&mut window);
    click(&mut window, "Substituir");
    wait(&mut window);
    let text = fs::read_to_string(dir.join("sem-extensao.csv")).unwrap();
    assert!(text.starts_with("id,"));

    pick_file(&answers, &dir.join("sem-extensao.csv"));
    run(&mut window, Command::Export);
    click(&mut window, "Todas (2.000)");
    click(&mut window, "Nomes na primeira linha");
    choose(&mut window, "Separador", "Ponto e vírgula");
    click(&mut window, "Escolher arquivo…");
    wait(&mut window);
    let text = fs::read_to_string(dir.join("sem-extensao.csv")).unwrap();
    assert!(text.starts_with("1;"));
    assert_eq!(text.lines().count(), 2_000);
}

#[test]
fn a_result_is_exported() {
    let dir = TempDir::new("exportar-resultado");
    let (mut window, answers) = window();
    assert!(window.state().can(Command::Export));
    run_sql(&mut window, "SELECT id, nome FROM clientes WHERE id < 3");
    let path = dir.join("r.json");
    pick_file(&answers, &path);
    click(&mut window, "Exportar…");
    assert!(window.query_by_label("SQL").is_none(), "it is no table");
    click(&mut window, "JSON");
    click(&mut window, "Escolher arquivo…");
    wait(&mut window);
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 4, "{text}");
    session(&mut window).open_query("");
    settle(&mut window);
    assert!(!window.state().can(Command::Export));
}

#[test]
fn the_whole_database_goes_to_sql_and_back() {
    let dir = TempDir::new("exportar-banco");
    let (mut window, answers) = window();
    let path = dir.join("loja.sql");
    pick_file(&answers, &path);
    run(&mut window, Command::ExportDatabase);
    click(&mut window, "Escolher arquivo…");
    wait(&mut window);
    assert_eq!(told(&window), "3.000 linhas exportadas para loja.sql.");
    assert_eq!(
        window.state().settings().export.format.name(),
        "CSV",
        "for tables"
    );

    let (mut other, answers) =
        window_with(FerrousDB::in_memory(), Theme::Light, vec2(1100.0, 720.0));
    import(&mut other, &answers, &path);
    click(&mut other, "Executar tudo");
    wait(&mut other);
    assert!(told(&other).starts_with("loja.sql: "), "{}", told(&other));
    let (a, b) = (
        session(&mut window).db.clone(),
        session(&mut other).db.clone(),
    );
    assert_eq!(a.unwrap().tables, b.unwrap().tables);
}

#[test]
fn changes_that_were_not_written_are_told_and_left_out() {
    let dir = TempDir::new("exportar-pendente");
    let (mut window, answers) = window();
    focus_cell(&mut window, 0, 1);
    type_text(&mut window, "outro");
    press(&mut window, Key::Enter);
    let path = dir.join("a.csv");
    pick_file(&answers, &path);
    run(&mut window, Command::Export);
    window.get_by_label("1 alteração não gravada fica de fora do arquivo.");
    click(&mut window, "Escolher arquivo…");
    wait(&mut window);
    assert!(!fs::read_to_string(&path).unwrap().contains("outro"));
}

// --------------------------------------------------------------- import

#[test]
fn a_file_becomes_a_new_table() {
    let dir = TempDir::new("importar-nova");
    let path = dir.join("pessoas.csv");
    fs::write(&path, PEOPLE).unwrap();
    let (mut window, answers) = window();
    import(&mut window, &answers, &path);
    window.get_by_label("3 linhas, 5 colunas, UTF-8");
    click(&mut window, "Usar a coluna nascida");
    click(&mut window, "Importar 3 linhas");
    wait(&mut window);
    assert_eq!(told(&window), "3 linhas importadas em pessoas.");
    assert_eq!(active_name(&window), "pessoas");
    assert_eq!(
        rows(&mut window, "SELECT id, nome, cep, ativa FROM pessoas"),
        [
            ["1", "Marina Couto", "01310-100", "true"],
            ["2", "Ravi; o velho", "50030-230", "false"],
            ["3", "Odete", "90010", "true"],
        ]
    );
    let db = session(&mut window).db.clone().unwrap();
    let names: Vec<String> = (db.tables["pessoas"].schema.iter())
        .map(|column| column.to_sql())
        .collect();
    assert_eq!(
        names,
        ["id INTEGER", "nome TEXT", "cep TEXT", "ativa BOOLEAN"]
    );
}

#[test]
fn rows_go_to_the_table_that_is_open_when_they_fit() {
    let dir = TempDir::new("importar-aberta");
    let path = dir.join("mais gente.json");
    fs::write(
        &path,
        "[{\"nome\": \"Zu\", \"id\": 9001, \"ativo\": null}, {\"id\": 9002, \"nome\": \"Ka\"}]",
    )
    .unwrap();
    let (mut window, answers) = window();
    import(&mut window, &answers, &path);
    window.get_by_label("2 linhas, 3 colunas, UTF-8");
    let separator = window.query_by_role_and_label(Role::ComboBox, "Separador");
    assert!(separator.is_none());
    click(&mut window, "Importar 2 linhas");
    wait(&mut window);
    assert_eq!(told(&window), "2 linhas importadas em clientes.");
    assert_eq!(
        rows(
            &mut window,
            "SELECT nome, ativo FROM clientes WHERE id > 9000"
        ),
        [["Zu", "NULL"], ["Ka", "NULL"]]
    );
}

#[test]
fn what_does_not_fit_is_told_before() {
    let dir = TempDir::new("importar-erro");
    let path = dir.join("clientes.csv");
    fs::write(&path, "id,nome,idade\n9001,Ana,trinta\n9002,Ivo,41\n").unwrap();
    let (mut window, answers) = window();
    import(&mut window, &answers, &path);
    window.get_by_label("Há valores que não são do tipo da coluna em que entram.");
    choose(&mut window, "Para onde vai idade", "Não importar");
    choose(&mut window, "Para onde vai nome", "Não importar");
    window.get_by_label("A coluna nome é obrigatória e não recebe nada.");
    choose(&mut window, "Para a tabela", "Nova tabela");
    window.get_by_label("Já existe uma tabela chamada clientes.");
    click(&mut window, "Cancelar");
    assert_eq!(session(&mut window).tables.len(), 3);
}

/// What only the rows of the table refuse brings the window back as it was,
/// with the line.
#[test]
fn what_is_refused_brings_the_choices_back() {
    let dir = TempDir::new("importar-recusa");
    let path = dir.join("clientes.csv");
    fs::write(&path, "id,nome,x\n9001,Ana,a\n7,Ivo,b\n").unwrap();
    let (mut window, answers) = window();
    import(&mut window, &answers, &path);
    choose(&mut window, "Para onde vai x", "email");
    click(&mut window, "Importar 2 linhas");
    wait(&mut window);
    window.get_by_label(
        "Nada foi importado. Linha 3: 7 já está na tabela, e a coluna id não aceita repetição.",
    );
    assert_eq!(
        rows(&mut window, "SELECT COUNT(*) FROM clientes"),
        [["2000"]]
    );
    let label = "Para onde vai x";
    let node = window.get_by_label(label);
    use egui_kittest::kittest::NodeT as _;
    assert_eq!(node.accesskit_node().value().as_deref(), Some("email"));
}

#[test]
fn a_file_is_read_in_another_way() {
    let dir = TempDir::new("importar-leitura");
    let path = dir.join("x.csv");
    fs::write(&path, b"a|b;c\n1|2;3\nS\xe3o|4;5\n").unwrap();
    let (mut window, answers) = window();
    import(&mut window, &answers, &path);
    window.get_by_label("2 linhas, 2 colunas, Windows-1252");
    choose(&mut window, "Separador", "Ponto e vírgula");
    window.get_by_label("Usar a coluna a|b");
    choose(&mut window, "Separador", "Barra vertical");
    click(&mut window, "Nomes na primeira linha");
    wait(&mut window);
    window.get_by_label("3 linhas, 2 colunas, Windows-1252");
    window.get_by_label("Usar a coluna coluna_1");
    choose(&mut window, "Separador", "Vírgula");
    window.get_by_label("3 linhas, 1 coluna, Windows-1252");
}

#[test]
fn a_file_that_makes_no_sense_is_told() {
    let dir = TempDir::new("importar-ruim");
    let (mut window, answers) = window();
    for (name, text, words) in [
        (
            "a.csv",
            "a,b\n1,2,3\n",
            "Linha 2: a linha tem 3 campos, e o arquivo tem 2 colunas.",
        ),
        (
            "b.json",
            "[1]",
            "Linha 1: cada item precisa ser um objeto, como {\"nome\": \"Ana\"}.",
        ),
        ("c.csv", "", "O arquivo está vazio."),
        (
            "d.sql",
            "-- nada\n",
            "Não há comando para executar neste arquivo.",
        ),
    ] {
        let path = dir.join(name);
        fs::write(&path, text).unwrap();
        import(&mut window, &answers, &path);
        window.get_by_label(words);
        click(&mut window, "Cancelar");
    }
    import(&mut window, &answers, &dir.join("sumiu.csv"));
    window.get_by_label("O arquivo ou a pasta não existe.");
    press(&mut window, Key::Escape);
    settle(&mut window);
    assert!(window.query_by_label("Cancelar").is_none());
}

#[test]
fn a_dropped_file_is_taken() {
    let dir = TempDir::new("importar-solto");
    let path = dir.join("pessoas.csv");
    fs::write(&path, PEOPLE).unwrap();
    let (mut window, _) = window();
    drop_file(&mut window, &path);
    window.get_by_label("Importar pessoas.csv");
    let mut empty = empty_window();
    drop_file(&mut empty, &path);
    assert_eq!(told(&empty), "Abra um banco antes de importar.");
}

#[derive(Debug)]
struct Dropped(PathBuf);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &Path {
        &self.0
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        Err("it is read from its path".to_string())
    }
}

fn drop_file(window: &mut Window, path: &Path) {
    let file = Dropped(path.to_path_buf());
    window.input_mut().dropped_files = vec![Arc::new(file)];
    window.step();
    window.input_mut().dropped_files.clear();
    wait(window);
}

#[test]
fn rows_that_were_not_written_come_first() {
    let dir = TempDir::new("importar-pendente");
    let path = dir.join("pessoas.csv");
    fs::write(&path, PEOPLE).unwrap();
    let (mut window, answers) = window();
    focus_cell(&mut window, 0, 1);
    type_text(&mut window, "outro");
    press(&mut window, Key::Enter);
    import(&mut window, &answers, &path);
    click(&mut window, "Importar 3 linhas");
    wait(&mut window);
    window
        .get_by_label("Há alterações não gravadas na grade. Grave ou descarte antes de continuar.");
    assert_eq!(session(&mut window).tables.len(), 3);
    assert_eq!(pending_sql(&mut window).len(), 1, "nothing is lost");
}

// ----------------------------------------------------------- sql, copies

#[test]
fn a_file_of_sql_is_run_whole_or_not_at_all() {
    let dir = TempDir::new("sql");
    let path = dir.join("muda.sql");
    fs::write(
        &path,
        "CREATE TABLE a (id INT);\nINSERT INTO a VALUES (1);\n\nINSERT INTO b\nVALUES (1);\n",
    )
    .unwrap();
    let (mut window, answers) = window();
    import(&mut window, &answers, &path);
    window.get_by_label("3 comandos: CREATE 1, INSERT 2.");
    click(&mut window, "Executar tudo");
    wait(&mut window);
    window.get_by_label(
        "Linha 4: A tabela b não existe. Nada foi gravado: o que veio antes do erro foi desfeito.",
    );
    assert_eq!(session(&mut window).tables.len(), 3);
    click(&mut window, "Abrir em uma consulta");
    let query = session(&mut window).active_query().unwrap();
    assert!(query.editor.text.starts_with("CREATE TABLE a"));
    fs::write(&path, "CREATE TABLE a (id INT);\nINSERT INTO a VALUES (1);").unwrap();
    import(&mut window, &answers, &path);
    // The one of the window that opened, and not the one of the query.
    let buttons = window.get_all_by_label("Executar tudo");
    let lowest = buttons.max_by(|a, b| a.rect().top().total_cmp(&b.rect().top()));
    lowest.unwrap().click();
    wait(&mut window);
    assert!(told(&window).starts_with("muda.sql: 2 comandos executados em "));
    assert_eq!(rows(&mut window, "SELECT id FROM a"), [["1"]]);
}

/// Every file in `dir` that has `secret` in it, but the lock file: on Windows,
/// where locks are mandatory, it cannot be read while the database is open.
/// Locking writes nothing in it.
fn files_with(dir: &Path, secret: &[u8]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "lock") {
            continue;
        }
        let bytes = fs::read(&path).unwrap();
        if bytes.windows(secret.len()).any(|w| w == secret) {
            found.push(path);
        }
    }
    found
}

#[test]
fn an_encrypted_database_opens_with_its_key_and_stays_encrypted() {
    let dir = TempDir::new("cofre");
    let file = dir.join("cofre.ferrous");
    {
        let db = ferrous_db::Database::open_encrypted(&file, [0x42; 32]).unwrap();
        let mut conn = db.connect();
        conn.execute("CREATE TABLE pessoas (id INTEGER PRIMARY KEY, nome TEXT)")
            .unwrap();
        conn.execute("INSERT INTO pessoas VALUES (1, 'SEGREDO_DA_MARINA')")
            .unwrap();
    }
    let settings = dir.join("gui.json");
    let list = answers(&[]);
    let app = App::new(Some(settings.clone())).with_picker(picker(&list));
    let mut window = show(app, Theme::Light);
    let ctx = window.ctx.clone();
    let title = "cofre.ferrous está criptografado";

    // Given up, nothing is opened, and nothing is said.
    window.state_mut().open(&ctx, &file);
    wait(&mut window);
    assert!(window.query_by_label(title).is_some());
    click(&mut window, "Cancelar");
    assert!(window.query_by_label(title).is_none());
    assert!(window.state().session().is_none());
    assert_eq!(told(&window), "");

    window.state_mut().open(&ctx, &file);
    wait(&mut window);
    // What is not a key is told without trying it.
    type_text(&mut window, "abc");
    press(&mut window, Key::Enter);
    wait(&mut window);
    window.get_by_label_contains("esta tem 3");
    // A key that does not open it is told, and the field is empty again.
    ctrl(&mut window, Key::A);
    type_text(&mut window, &"99".repeat(32));
    press(&mut window, Key::Enter);
    wait(&mut window);
    window.get_by_label_contains("Esta chave não abre o banco");
    assert!(window.state().session().is_none());
    type_text(&mut window, &"42".repeat(32));
    press(&mut window, Key::Enter);
    wait(&mut window);
    assert!(window.query_by_label(title).is_none());
    assert_eq!(
        rows(&mut window, "SELECT nome FROM pessoas"),
        [["SEGREDO_DA_MARINA"]]
    );

    // What is written, and its copy, stay encrypted.
    run_sql(
        &mut window,
        "INSERT INTO pessoas VALUES (2, 'OUTRO_SEGREDO')",
    );
    wait(&mut window);
    assert_eq!(rows(&mut window, "SELECT id FROM pessoas"), [["1"], ["2"]]);
    pick_file(&list, &dir.join("copia"));
    run(&mut window, Command::SaveCopy);
    assert!(
        told(&window).starts_with("Cópia salva em "),
        "{}",
        told(&window)
    );
    for written in [&file, &dir.join("copia.ferrous")] {
        assert!(
            fs::read(written).unwrap().starts_with(b"FeENC001"),
            "{written:?}"
        );
    }
    // Nothing of it is kept outside the file, also when the window closes,
    // and the key is kept nowhere.
    window.state_mut().remember(None);
    let kept = fs::read_to_string(&settings).unwrap();
    assert!(kept.contains("cofre.ferrous"), "{kept}");
    let key = "42".repeat(32);
    for secret in [b"SEGREDO".as_slice(), b"pessoas", key.as_bytes()] {
        assert_eq!(files_with(&dir.join(""), secret), Vec::<PathBuf>::new());
    }
    drop(window);
    let db = ferrous_db::Database::open_encrypted(dir.join("copia.ferrous"), [0x42; 32]).unwrap();
    let rows = db.connect().query("SELECT id FROM pessoas").unwrap().rows;
    assert_eq!(rows.len(), 2);
}

#[test]
fn a_copy_is_kept_and_never_over_the_database() {
    let dir = TempDir::new("copia");
    let file = dir.join("loja.ferrous");
    people_file(&file);
    let answers = answers(&[]);
    let app = App::new(None).with_picker(picker(&answers));
    let mut window = show(app, Theme::Light);
    let ctx = window.ctx.clone();
    window.state_mut().open(&ctx, &file);
    settle(&mut window);
    pick_file(&answers, &dir.join("copia"));
    run(&mut window, Command::SaveCopy);
    let copy = dir.join("copia.ferrous");
    assert!(
        told(&window).starts_with("Cópia salva em "),
        "{}",
        told(&window)
    );
    let kept = FerrousDB::open(&copy).unwrap();
    assert_eq!(
        kept.tables,
        session(&mut window).db.as_ref().unwrap().tables
    );
    drop(kept);

    let before = fs::read(&file).unwrap();
    pick_file(&answers, &file);
    run(&mut window, Command::SaveCopy);
    assert!(told(&window).contains("arquivo do banco que está aberto"));
    for beside in [
        "loja.ferrous.lock",
        "loja.ferrous.tmp",
        "ferrousdb-loja.ferrous.log",
    ] {
        pick_file(&answers, &dir.join(beside));
        run(&mut window, Command::SaveCopy);
        let refused = "arquivo do banco que está aberto";
        assert!(
            told(&window).contains(refused),
            "{beside}: {}",
            told(&window)
        );
    }
    fs::write(dir.join("velha.ferrous"), "preciosa").unwrap();
    pick_file(&answers, &dir.join("velha"));
    run(&mut window, Command::SaveCopy);
    click(&mut window, "Cancelar");
    let kept = fs::read(dir.join("velha.ferrous")).unwrap();
    assert_eq!(kept, b"preciosa");
    pick_file(&answers, &file);
    run(&mut window, Command::Export);
    click(&mut window, "Escolher arquivo…");
    wait(&mut window);
    assert!(told(&window).contains("arquivo do banco que está aberto"));
    assert_eq!(fs::read(&file).unwrap(), before);
    // One that is open in another window.
    let other = FerrousDB::open(&copy).unwrap();
    pick_file(&answers, &copy);
    run(&mut window, Command::SaveCopy);
    assert!(
        told(&window).contains("aberto em outro programa"),
        "{}",
        told(&window)
    );
    drop(other);
    // Nowhere to write.
    pick_file(&answers, &dir.join("nada/copia.ferrous"));
    run(&mut window, Command::SaveCopy);
    assert!(told(&window).starts_with("A cópia não foi feita."));
}

// ------------------------------------------------------------- integrity

#[test]
fn a_sound_database_has_no_problems() {
    let (mut window, _) = window();
    run(&mut window, Command::Check);
    window.get_by_label("Nenhum problema encontrado");
    assert_eq!(focused(&window).as_deref(), Some("Fechar"));
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert!(window
        .query_by_label("Nenhum problema encontrado")
        .is_none());
}

#[test]
fn problems_lead_to_their_rows() {
    let (mut window, _) = window_with(damaged(), Theme::Light, vec2(1360.0, 820.0));
    run(&mut window, Command::Check);
    window.get_by_label("3 problemas encontrados");
    assert_eq!(
        focused(&window).as_deref(),
        Some("Problemas, clientes.nome: 2 linhas sem valor em uma coluna obrigatória, a partir da linha 5.")
    );
    press(&mut window, Key::ArrowDown);
    press(&mut window, Key::ArrowDown);
    press(&mut window, Key::Enter);
    settle(&mut window);
    assert_eq!(active_name(&window), "leituras");
    let cursor = grid(&mut window).cursor();
    assert_eq!((cursor.row, cursor.column), (2, 3));
    run(&mut window, Command::Check);
    press(&mut window, Key::Escape);
    settle(&mut window);
    assert!(window.query_by_label("3 problemas encontrados").is_none());
}

#[test]
fn how_data_was_exported_is_remembered() {
    let dir = TempDir::new("exportar-lembra");
    let file = dir.join("loja.ferrous");
    people_file(&file);
    let settings = dir.join("gui.json");
    let list = answers(&[]);
    let app = App::new(Some(settings.clone())).with_picker(picker(&list));
    let mut window = show(app, Theme::Light);
    let ctx = window.ctx.clone();
    window.state_mut().open(&ctx, &file);
    settle(&mut window);
    pick_file(&list, &dir.join("a"));
    run(&mut window, Command::Export);
    choose(&mut window, "Separador", "Tabulação");
    click(&mut window, "Marca de UTF-8 para o Excel");
    click(&mut window, "Escolher arquivo…");
    wait(&mut window);
    let kept = Settings::load(&settings).export;
    assert_eq!((kept.separator, kept.mark), ('\t', true));
    assert!(fs::read(dir.join("a.csv"))
        .unwrap()
        .starts_with(b"\xef\xbb\xbfid\tnome"));
}
