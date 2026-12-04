#![warn(clippy::all, rust_2018_idioms)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")] // hide console window on Windows in release

mod app;
mod apply;
mod discover;
mod install;
mod lockfile;
mod skillhash;
mod skills;
mod updates;

fn main() -> eframe::Result<()> {
    // Log to stderr (if you run with `RUST_LOG=debug`).
    env_logger::init();

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1200.0, 800.0])
            .with_min_inner_size([800.0, 500.0])
            .with_title("Rust Skill Manager"),
        ..Default::default()
    };

    eframe::run_native(
        "Rust Skill Manager",
        native_options,
        Box::new(|cc| Ok(Box::new(app::SkillManagerApp::new(cc)))),
    )
}
