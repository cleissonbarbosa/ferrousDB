//! Films the scenes of the promotional video (`docs/promo`): the real window,
//! driven with the keyboard and the mouse as a person would, one picture
//! every thirtieth of a second, at twice the size of the window.
//!
//! `cargo run --release --example promo -- <folder> [scene]` writes
//! `<folder>/<scene>/0001.png` and on, and `<folder>/<name>.png` for the
//! scenes that are a single picture.

use std::{
    fs,
    path::{Path, PathBuf},
};

use egui::{accesskit::Role, vec2, Event, Key, Modifiers, Theme, Vec2};
use egui_kittest::{kittest::Queryable as _, Harness};
use ferrous_db::FerrousDB;
use ferrous_gui::{
    app::{App, Content},
    grid::{CellPos, GridState},
    i18n::Language,
    theme,
};

const FPS: f32 = 30.0;
const SIZE: Vec2 = vec2(1280.0, 800.0);
const PATH: &str = "/data/shop.ferrous";
const CUSTOMERS: usize = 2_000;

type Window = Harness<'static, App>;

/// A shop, with English names, and a table of customers longer than a screen.
fn shop() -> FerrousDB {
    const FIRST: [&str; 20] = [
        "Alice", "Bruno", "Clara", "David", "Elena", "Frank", "Grace", "Henry", "Iris", "Jack",
        "Kate", "Liam", "Maya", "Noah", "Olive", "Paul", "Quinn", "Rosa", "Sam", "Tess",
    ];
    const LAST: [&str; 16] = [
        "Adams", "Baker", "Clarke", "Davies", "Evans", "Fisher", "Green", "Hall", "Jones", "King",
        "Lewis", "Moore", "Nash", "Owen", "Price", "Reed",
    ];
    const CITIES: [&str; 10] = [
        "Austin", "Bath", "Boston", "Bristol", "Cardiff", "Denver", "Dublin", "Leeds", "Oxford",
        "York",
    ];
    const PRODUCTS: [(&str, f64); 8] = [
        ("Cast iron pan", 39.9),
        ("Steel kettle", 24.5),
        ("Iron trivet", 12.0),
        ("Wok", 31.75),
        ("Dutch oven", 74.0),
        ("Griddle", 28.4),
        ("Skillet lid", 9.9),
        ("Bread tin", 15.2),
    ];
    let mut db = FerrousDB::in_memory();
    for statement in [
        "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, email TEXT, city TEXT, age INTEGER CHECK (age >= 0), active BOOLEAN)",
        "CREATE TABLE products (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, price REAL CHECK (price > 0))",
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer INTEGER NOT NULL REFERENCES customers (id), placed TEXT, total REAL)",
        "CREATE TABLE order_items (id INTEGER PRIMARY KEY, order_id INTEGER NOT NULL REFERENCES orders (id), product INTEGER NOT NULL REFERENCES products (id), quantity INTEGER CHECK (quantity > 0))",
        "CREATE INDEX by_city ON customers (city)",
        "CREATE INDEX by_customer ON orders (customer)",
    ] {
        db.execute(statement).unwrap();
    }
    let ids: Vec<usize> = (1..=CUSTOMERS).collect();
    for chunk in ids.chunks(500) {
        let rows: Vec<String> = (chunk.iter())
            .map(|&id| {
                let (first, last) = (FIRST[id * 7 % 20], LAST[id * 11 % 16]);
                let city = match id % 13 {
                    0 => "NULL".to_string(),
                    n => format!("'{}'", CITIES[(n + id / 13) % 10]),
                };
                let email = format!("{first}.{last}@example.com").to_lowercase();
                let (age, active) = (18 + id * 7 % 61, id % 4 != 0);
                format!("({id}, '{first} {last}', '{email}', {city}, {age}, {active})")
            })
            .collect();
        let values = rows.join(", ");
        db.execute(&format!("INSERT INTO customers VALUES {values}"))
            .unwrap();
    }
    let products: Vec<String> = (PRODUCTS.iter().enumerate())
        .map(|(i, (name, price))| format!("({}, '{name}', {price})", i + 1))
        .collect();
    db.execute(&format!(
        "INSERT INTO products VALUES {}",
        products.join(", ")
    ))
    .unwrap();
    let orders: Vec<String> = (1..=600)
        .map(|id| {
            let day = 1 + id % 28;
            let total = (id * 37 % 200) as f64 + 0.5;
            let customer = 1 + id * 13 % CUSTOMERS;
            format!("({id}, {customer}, '2026-11-{day:02}', {total})")
        })
        .collect();
    db.execute(&format!("INSERT INTO orders VALUES {}", orders.join(", ")))
        .unwrap();
    let items: Vec<String> = (1..=1_200)
        .map(|id| format!("({id}, {}, {}, {})", 1 + id % 600, 1 + id % 8, 1 + id % 4))
        .collect();
    db.execute(&format!(
        "INSERT INTO order_items VALUES {}",
        items.join(", ")
    ))
    .unwrap();
    db
}

/// A window in front of the camera, and the pictures taken of it.
struct Film {
    window: Window,
    dir: PathBuf,
    frame: usize,
}

impl Film {
    fn new(folder: &Path, scene: &str, theme: Theme, language: Language) -> Film {
        let mut app = App::new(None).with_system_language(language);
        app.show_database(Path::new(PATH), shop());
        let mut window = Harness::builder()
            .with_size(SIZE)
            .with_pixels_per_point(2.0)
            .with_theme(theme)
            .with_step_dt(1.0 / FPS)
            .with_context_setup(theme::install)
            .wgpu()
            .build_ui_state(|ui, app: &mut App| app.ui(ui), app);
        window.run_ok();
        let dir = folder.join(scene);
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(&dir).unwrap();
        let mut film = Film {
            window,
            dir,
            frame: 0,
        };
        film.settle();
        film
    }

    /// The next frame: time goes on by one thirtieth of a second.
    fn shot(&mut self) {
        self.window.step();
        let picture = self.window.render().expect("a picture of the window");
        self.frame += 1;
        picture
            .save(self.dir.join(format!("{:04}.png", self.frame)))
            .unwrap();
    }

    fn hold(&mut self, frames: usize) {
        for _ in 0..frames {
            self.shot();
        }
    }

    /// Lets work away from the screen end, without filming it.
    fn settle(&mut self) {
        for _ in 0..2_000 {
            self.window.run_ok();
            if !self.window.state().is_working() {
                self.window.run_ok();
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the work did not end");
    }

    /// Films until the work away from the screen is done.
    fn until_done(&mut self) {
        for _ in 0..300 {
            self.shot();
            if !self.window.state().is_working() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        panic!("the work did not end");
    }

    fn press(&mut self, key: Key) {
        self.window.key_press(key);
        self.shot();
    }

    fn press_with(&mut self, modifiers: Modifiers, key: Key) {
        self.window.key_press_modifiers(modifiers, key);
        self.shot();
    }

    /// Types `text`, `per_frame` letters at a time. A new line is Enter, after
    /// a space that closes what the editor offers.
    fn type_text(&mut self, text: &str, per_frame: usize) {
        for (i, line) in text.split('\n').enumerate() {
            if i > 0 {
                self.window.event(Event::Text(" ".to_string()));
                self.window.key_press(Key::Enter);
                self.shot();
            }
            let letters: Vec<char> = line.chars().collect();
            for chunk in letters.chunks(per_frame) {
                self.window.event(Event::Text(chunk.iter().collect()));
                self.shot();
            }
        }
    }

    fn grid(&mut self) -> &mut GridState {
        let session = self.window.state_mut().session_mut().expect("a database");
        match &mut session.active_tab_mut().expect("a tab").content {
            Content::Table(table) => &mut table.grid,
            _ => panic!("the tab has no grid"),
        }
    }

    /// Puts the keyboard in the grid, on a cell.
    fn focus_cell(&mut self, row: usize, column: usize) {
        self.window.get_by_role(Role::Grid).focus();
        self.window.step();
        self.grid().move_to(CellPos { row, column });
        self.window.step();
    }

    /// A picture of the window as it is, beside the scenes.
    fn still(mut self, name: &str) {
        self.hold(1);
        let folder = self.dir.parent().unwrap().to_path_buf();
        let from = self.dir.join(format!("{:04}.png", self.frame));
        fs::rename(from, folder.join(format!("{name}.png"))).unwrap();
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

/// The query of the video, and of the pictures of the result.
const QUERY: &str =
    "SELECT city, COUNT(*) AS customers\nFROM customers\nGROUP BY city\nORDER BY customers DESC";

/// An edit, a deletion and a new row, reviewed and written.
fn edit(folder: &Path) {
    let mut film = Film::new(folder, "edit", Theme::Light, Language::English);
    film.focus_cell(1, 3);
    film.hold(8);
    film.type_text("Leeds", 2);
    film.press(Key::Enter);
    film.hold(16);
    film.focus_cell(3, 3);
    film.hold(3);
    film.press_with(Modifiers::SHIFT, Key::Delete);
    film.hold(18);
    film.press_with(Modifiers::COMMAND | Modifiers::SHIFT, Key::N);
    film.hold(4);
    let row = film.grid().cursor().row;
    film.focus_cell(row, 0);
    film.type_text("2001", 2);
    film.press(Key::Enter);
    film.focus_cell(row, 1);
    film.type_text("Nora Quinn", 3);
    film.press(Key::Enter);
    film.hold(44);
    film.press_with(Modifiers::COMMAND, Key::S);
    film.until_done();
    film.hold(36);
}

/// A query typed, with a name taken from what the editor offers, and run.
fn sql(folder: &Path) {
    let (before, after) = QUERY.split_at(QUERY.find("tomers\nGROUP").unwrap());
    let after = &after["tomers".len()..];
    let mut film = Film::new(folder, "sql", Theme::Light, Language::English);
    film.press_with(Modifiers::COMMAND, Key::T);
    film.hold(6);
    film.type_text(before, 2);
    film.hold(12);
    film.press(Key::Tab);
    film.hold(3);
    film.type_text(after, 2);
    film.hold(6);
    film.press_with(Modifiers::COMMAND, Key::Enter);
    film.until_done();
    film.hold(36);
}

/// A query with a name that is not there.
fn error(folder: &Path) {
    let mut film = Film::new(folder, "error", Theme::Light, Language::English);
    film.press_with(Modifiers::COMMAND, Key::T);
    film.hold(4);
    film.type_text("SELECT name, cty FROM customers", 3);
    film.hold(6);
    film.press_with(Modifiers::COMMAND, Key::Enter);
    film.until_done();
    film.hold(40);
}

/// The diagram of the tables.
fn diagram(folder: &Path) {
    let mut film = Film::new(folder, "diagram", Theme::Light, Language::English);
    let session = film.window.state_mut().session_mut().unwrap();
    session.open_diagram();
    film.settle();
    film.hold(20);
}

/// The result of the query, in one look.
fn result(folder: &Path, theme: Theme, language: Language, name: &str) {
    let mut film = Film::new(folder, name, theme, language);
    let session = film.window.state_mut().session_mut().unwrap();
    session.open_query(QUERY);
    film.settle();
    film.window
        .key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    film.settle();
    film.hold(20);
    film.still(name);
}

fn main() {
    let folder = PathBuf::from(
        std::env::args()
            .nth(1)
            .unwrap_or_else(|| "footage".to_string()),
    );
    let only = std::env::args().nth(2);
    let wanted = |scene: &str| only.as_deref().is_none_or(|only| only == scene);
    fs::create_dir_all(&folder).unwrap();
    if wanted("edit") {
        edit(&folder);
    }
    if wanted("sql") {
        sql(&folder);
    }
    if wanted("error") {
        error(&folder);
    }
    if wanted("diagram") {
        diagram(&folder);
    }
    if wanted("result") {
        result(&folder, Theme::Light, Language::English, "result-en");
        result(&folder, Theme::Dark, Language::Portuguese, "result-dark-pt");
    }
    eprintln!("written to {}", folder.display());
}
