use builder::ui_builder;
use druid::Selector;
use druid::{AppLauncher, LocalizedString, PlatformError, WindowDesc};
use state::FerrousDBState;

mod app_controller;
mod builder;
mod database;
mod grid;
mod gui_widgets;
mod snippet_sql;
mod state;
mod statement;
mod table_form;
#[cfg(test)]
mod test_util;
mod theme;

const SELECT_TABLE: Selector<String> = Selector::new("app.select-table");

fn main() -> Result<(), PlatformError> {
    // A database file that cannot be read is reported instead of crashing,
    // and is left untouched.
    let db = match ferrous_db::FerrousDB::open("data.ferrous") {
        Ok(db) => db,
        Err(err) => {
            eprintln!("Error: {}", err);
            std::process::exit(1);
        }
    };
    let data = FerrousDBState::new(db);

    let window = WindowDesc::new(ui_builder())
        .title(LocalizedString::new("ferrousdb-win-title").with_placeholder("FerrousDB"))
        .window_size((1024.0, 768.0))
        .with_min_size((800.0, 600.0));

    AppLauncher::with_window(window)
        .configure_env(|env, _| {
            theme::configure_env(env);
        })
        .log_to_console()
        .launch(data)
}
