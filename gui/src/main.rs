// No console behind the window. Kept in debug builds, which print panics there.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;

use ferrous_gui::{
    app::App,
    i18n,
    settings::{self, Settings, WindowSize},
    theme,
};

/// The window the system shows.
struct Window {
    app: App,
    size: Option<WindowSize>,
    /// Database given in the command line.
    open: Option<PathBuf>,
}

impl eframe::App for Window {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if let Some(path) = self.open.take() {
            self.app.open(ui.ctx(), &path);
        }
        self.app.ui(ui);
        self.size = window_size(ui.ctx()).or(self.size);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.app.remember(self.size);
    }
}

fn window_size(ctx: &egui::Context) -> Option<WindowSize> {
    let zoom = ctx.zoom_factor();
    ctx.input(|i| {
        let viewport = i.viewport();
        let size = viewport.inner_rect?.size() * zoom;
        let maximized = viewport.maximized.unwrap_or(false);
        (size.x >= 1.0 && size.y >= 1.0).then_some(WindowSize {
            width: size.x,
            height: size.y,
            maximized,
        })
    })
}

/// Without one, eframe shows its own.
fn icon() -> egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon/ferrousdb-256.png"))
        .expect("the icon is a PNG file")
}

fn main() -> eframe::Result {
    let settings_path = settings::default_path();
    let settings = settings_path
        .as_deref()
        .map_or_else(Settings::default, Settings::load);
    let window = settings.window;
    let size = window.map_or([1360.0, 820.0], |size| {
        [size.width.max(720.0), size.height.max(480.0)]
    });
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("FerrousDB")
            .with_app_id("ferrousdb")
            .with_icon(icon())
            .with_inner_size(size)
            .with_maximized(window.is_some_and(|size| size.maximized))
            .with_min_inner_size([720.0, 480.0]),
        ..Default::default()
    };
    let open = std::env::args_os().nth(1).map(PathBuf::from);
    eframe::run_native(
        "FerrousDB",
        options,
        Box::new(move |cc| {
            theme::install(&cc.egui_ctx);
            Ok(Box::new(Window {
                app: App::new(settings_path).with_system_language(i18n::system()),
                size: None,
                open,
            }))
        }),
    )
}
