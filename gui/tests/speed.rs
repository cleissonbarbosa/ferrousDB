//! How long a frame takes to build and tessellate.
//!
//! Run in release, where the limit is checked:
//! `cargo test --release --test speed -- --nocapture`

use std::time::{Duration, Instant};

use egui::{Event, Modifiers, MouseWheelUnit, Pos2, RawInput, Rect, Vec2};
use ferrous_gui::{
    grid::{self, GridState},
    sample::SampleTable,
    theme,
};

const FRAMES: usize = 400;

/// Builds frames of a full-window grid while the wheel turns, each one
/// showing rows that were not on screen before.
fn scroll_times(rows: usize) -> Vec<Duration> {
    let ctx = egui::Context::default();
    theme::install(&ctx);
    let table = SampleTable::customers(rows);
    let mut state = GridState::default();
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
        let mut output = ctx.run_ui(input, |ui| {
            grid::show(ui, "clientes", &mut state, &table);
        });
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
