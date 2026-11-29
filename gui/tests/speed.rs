//! How long a frame takes to build and tessellate.
//!
//! Run in release, where the limit is checked:
//! `cargo test --release --test speed -- --nocapture`

use std::time::{Duration, Instant};

use egui::{Event, Modifiers, MouseWheelUnit, Pos2, RawInput, Rect, Vec2};
use ferrous_db::{DataType, FerrousDB};
use ferrous_gui::{
    app::App,
    grid::{self, GridState, RowSource as _},
    sample::SampleTable,
    theme,
};

const FRAMES: usize = 400;

/// Frames of a full-window grid.
fn scroll_times(rows: usize) -> Vec<Duration> {
    let table = SampleTable::customers(rows);
    let mut state = GridState::default();
    frame_times(|ui| {
        grid::show(ui, "clientes", &mut state, &table);
    })
}

/// Builds frames while the wheel turns, each one showing rows that were not
/// on screen before.
fn frame_times(mut show: impl FnMut(&mut egui::Ui)) -> Vec<Duration> {
    let ctx = egui::Context::default();
    theme::install(&ctx);
    let size = Vec2::new(1920.0, 1080.0);
    let mut times = Vec::new();
    for frame in 0..FRAMES {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            time: Some(frame as f64 / 60.0),
            events: vec![
                Event::PointerMoved(Pos2::new(900.0, 500.0)),
                Event::MouseWheel {
                    unit: MouseWheelUnit::Page,
                    delta: Vec2::new(0.0, -1.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let start = Instant::now();
        let mut output = ctx.run_ui(input, &mut show);
        let meshes = ctx.tessellate(std::mem::take(&mut output.shapes), output.pixels_per_point);
        times.push(start.elapsed());
        // There is no graphics card here to upload the glyphs to.
        output.textures_delta.clear();
        assert!(!meshes.is_empty());
    }
    // The first frames load the fonts.
    times.drain(..20);
    times.sort();
    times
}

#[test]
fn a_frame_does_not_depend_on_the_number_of_rows() {
    let mut medians = Vec::new();
    // The smallest table still has a new page for every frame.
    for rows in [20_000, 100_000, 1_000_000, 10_000_000] {
        let times = scroll_times(rows);
        let median = times[times.len() / 2];
        let worst = times[times.len() * 99 / 100];
        println!("{rows:>10} rows: median {median:?}, 99% {worst:?}");
        medians.push(median);
        if !cfg!(debug_assertions) {
            // 60 frames a second leave 16.7 ms; half of it is the budget here.
            assert!(worst < Duration::from_millis(8), "{rows} rows: {worst:?}");
        }
    }
    let (small, huge) = (medians[0], medians[3]);
    assert!(
        huge < small * 3,
        "{small:?} with few rows, {huge:?} with many"
    );
}

/// A table of the engine, in memory, and many small ones.
fn large(rows: usize) -> FerrousDB {
    let sample = SampleTable::customers(rows);
    let mut db = FerrousDB::in_memory();
    db.execute("CREATE TABLE clientes (id INTEGER, nome TEXT, email TEXT, cidade TEXT, idade INTEGER, ativo BOOLEAN)")
        .unwrap();
    let columns = sample.columns();
    let table = db.tables.get_mut("clientes").unwrap();
    for row in 0..rows {
        let mut data = std::collections::HashMap::new();
        for (c, column) in columns.iter().enumerate() {
            if let Some(text) = sample.cell(row, c) {
                let value = match column.data_type.as_str() {
                    "INTEGER" => DataType::Integer(text.parse().unwrap()),
                    "BOOLEAN" => DataType::Boolean(text == "true"),
                    _ => DataType::Text(text),
                };
                data.insert(column.name.clone(), value);
            }
        }
        table.rows.push(ferrous_db::Row { data });
    }
    for n in 0..300 {
        db.execute(&format!("CREATE TABLE outra_{n:03} (a INTEGER)"))
            .unwrap();
    }
    db
}

fn rows() -> usize {
    if cfg!(debug_assertions) {
        20_000
    } else {
        200_000
    }
}

fn check(what: &str, times: &[Duration]) {
    let (median, worst) = (times[times.len() / 2], times[times.len() * 99 / 100]);
    println!("{what}: median {median:?}, 99% {worst:?}");
    if !cfg!(debug_assertions) {
        assert!(worst < Duration::from_millis(8), "{worst:?}");
    }
}

/// The whole window over a table of the engine.
#[test]
fn a_frame_of_the_window_is_quick_over_the_engine() {
    let mut app = App::new(None);
    app.show_database(std::path::Path::new("/dados/grande.ferrous"), large(rows()));
    let times = frame_times(|ui| app.ui(ui));
    check("the window", &times);
}

/// The same with the rows sorted and filtered, a text being found in many of
/// them, many selected and thousands changed.
#[test]
fn a_frame_is_quick_with_everything_on() {
    let mut app = App::new(None);
    app.show_database(std::path::Path::new("/dados/grande.ferrous"), large(rows()));
    let session = app.session_mut().unwrap();
    let (table, db) = session.active_table().unwrap();
    table.sort_by_header(3, false);
    table.sort_by_header(1, true);
    table.set_filter("idade > 30");
    table.find.show(true);
    table.find.wanted.text = "a".to_string();
    let last = grid::CellPos {
        row: 9_999,
        column: 5,
    };
    table.grid.select(grid::CellPos::default(), last);
    let area = table.grid.selection();
    table.set_null(&db, grid::Area { left: 4, ..area });
    drop(db);
    // The rows are read away from the screen. Wait for them.
    let ctx = egui::Context::default();
    theme::install(&ctx);
    let start = Instant::now();
    loop {
        let mut output = ctx.run_ui(RawInput::default(), |ui| app.ui(ui));
        output.textures_delta.clear();
        if !app.is_working() && start.elapsed() > Duration::from_millis(50) {
            break;
        }
    }
    println!("sorted, filtered and found in {:?}", start.elapsed());
    let times = frame_times(|ui| app.ui(ui));
    check("with everything on", &times);
}

/// The structure of a table with many columns, being changed, in a database
/// with many tables; and their diagram.
#[test]
fn a_frame_of_the_structure_and_of_the_diagram_is_quick() {
    let mut db = large(rows() / 10);
    let columns: Vec<String> = (0..400)
        .map(|n| format!("coluna_{n} INTEGER NOT NULL CHECK (coluna_{n} >= 0)"))
        .collect();
    db.execute(&format!(
        "CREATE TABLE larga (id INTEGER PRIMARY KEY, {})",
        columns.join(", ")
    ))
    .unwrap();
    for n in 0..200 {
        db.execute(&format!(
            "CREATE TABLE ligada_{n:03} (id INTEGER PRIMARY KEY, de INTEGER REFERENCES larga (id), a TEXT, b TEXT)"
        ))
        .unwrap();
    }
    let mut app = App::new(None);
    app.show_database(std::path::Path::new("/dados/grande.ferrous"), db);
    let session = app.session_mut().unwrap();
    session.open_structure("larga");
    let structure = session.active_structure().unwrap();
    structure.step(|draft| {
        for column in draft.columns.iter_mut().skip(1).step_by(3) {
            column.name += "_nova";
        }
        draft.settle_names();
    });
    let ctx = egui::Context::default();
    theme::install(&ctx);
    let start = Instant::now();
    let mut output = ctx.run_ui(RawInput::default(), |ui| app.ui(ui));
    output.textures_delta.clear();
    println!("the first frame of the structure: {:?}", start.elapsed());
    let times = frame_times(|ui| app.ui(ui));
    check("the structure", &times);

    app.session_mut().unwrap().open_diagram();
    let start = Instant::now();
    let mut output = ctx.run_ui(RawInput::default(), |ui| app.ui(ui));
    output.textures_delta.clear();
    println!("the first frame of the diagram: {:?}", start.elapsed());
    let times = frame_times(|ui| app.ui(ui));
    check("the diagram", &times);
}

/// Writing a table to a file and reading it back.
#[test]
fn files_are_written_and_read_quickly() {
    use ferrous_gui::exchange::{csv, export, import, json};
    let db = large(rows());
    let timed = |what: &str, start: Instant| {
        println!("{what}: {:?}", start.elapsed());
        assert!(start.elapsed() < Duration::from_secs(20), "{what}");
    };
    let write = |format| {
        let options = export::Options {
            format,
            ..Default::default()
        };
        let mut out = Vec::new();
        let start = Instant::now();
        export::table(&mut out, &db, "clientes", None, options).unwrap();
        timed(format.name(), start);
        String::from_utf8(out).unwrap()
    };
    let (as_csv, as_json) = (write(export::Format::Csv), write(export::Format::Json));
    write(export::Format::Sql);
    let start = Instant::now();
    let sheet = csv::read(&as_csv, csv::guess_separator(&as_csv), true).unwrap();
    timed("reading CSV", start);
    let start = Instant::now();
    assert_eq!(json::read(&as_json).unwrap().rows.len(), rows());
    timed("reading JSON", start);
    let start = Instant::now();
    let mut plan = import::Plan::new_table(&sheet, "copia");
    (0..sheet.columns.len()).for_each(|column| assert!(plan.misfits(&sheet, column).is_none()));
    timed("looking at the columns", start);
    plan.columns[0].to = Some("codigo".to_string());
    let mut other = FerrousDB::in_memory();
    let start = Instant::now();
    assert_eq!(import::run(&mut other, &sheet, &plan), Ok(rows()));
    timed("importing", start);
    let start = Instant::now();
    assert!(db.check_integrity().problems.is_empty());
    timed("checking", start);
    let start = Instant::now();
    let mut out = Vec::new();
    export::database(&mut out, &db, export::Options::default()).unwrap();
    timed("the database in SQL", start);
}

#[test]
fn arranging_and_finding_are_quick() {
    use ferrous_gui::engine::{arrange, Arrangement};
    use ferrous_gui::pending::SortKey;
    let db = large(rows());
    let time = |what: &str, arrangement: Arrangement| {
        let start = Instant::now();
        let positions = arrange(&db, "clientes", &arrangement).unwrap();
        println!("{what}: {} rows in {:?}", positions.len(), start.elapsed());
        assert!(start.elapsed() < Duration::from_secs(5));
    };
    let key = |column| SortKey {
        column,
        descending: false,
    };
    time(
        "sorted by a text",
        Arrangement {
            sort: vec![key(1)],
            ..Default::default()
        },
    );
    time(
        "sorted by two columns",
        Arrangement {
            sort: vec![key(3), key(4)],
            ..Default::default()
        },
    );
    time(
        "filtered",
        Arrangement {
            filter: "idade > 30 AND cidade = 'Recife'".to_string(),
            ..Default::default()
        },
    );
}

/// A frame while a long text of SQL is shown, with every line a statement.
#[test]
fn a_frame_is_quick_with_a_long_text() {
    let mut app = App::new(None);
    app.show_database(std::path::Path::new("/dados/grande.ferrous"), large(1_000));
    let session = app.session_mut().unwrap();
    let lines = if cfg!(debug_assertions) { 500 } else { 3_000 };
    let text: String = (0..lines)
        .map(|n| format!("SELECT nome, cidade FROM clientes WHERE id = {n}; -- linha\n"))
        .collect();
    session.open_query(&text);
    let times = frame_times(|ui| app.ui(ui));
    let (median, worst) = (times[times.len() / 2], times[times.len() * 99 / 100]);
    println!("{lines} statements: median {median:?}, 99% {worst:?}");
    if !cfg!(debug_assertions) {
        assert!(worst < Duration::from_millis(16), "{worst:?}");
    }
}
