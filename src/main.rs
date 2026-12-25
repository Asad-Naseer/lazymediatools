//! Lazy Media Tools — a Linux desktop toolbox for local media jobs powered by ffmpeg.

mod app;
mod ffmpeg;
mod tools;

use std::sync::Arc;

use crate::tools::{APP_ID, APP_NAME};

fn main() -> eframe::Result {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/lazymediatools.png"))
        .expect("bundled application icon must be a valid PNG");

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id(APP_ID)
            .with_title(APP_NAME)
            .with_inner_size([1180.0, 800.0])
            .with_min_inner_size([900.0, 600.0])
            .with_icon(Arc::new(icon)),
        centered: true,
        ..Default::default()
    };

    eframe::run_native(
        APP_NAME,
        options,
        Box::new(|cc| Ok(Box::new(app::LazyMediaApp::new(cc)))),
    )
}
