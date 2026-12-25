//! Lazy Media Tools — a Linux desktop toolbox for local media jobs powered by ffmpeg.

mod app;
mod editor;
mod ffmpeg;
mod image;
mod tools;
mod update;
mod video;

use std::ffi::OsString;
use std::sync::Arc;

use crate::tools::{APP_ID, APP_NAME};

fn main() -> eframe::Result {
    let saved_wayland_env = prefer_x11_for_file_drag_and_drop();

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
        Box::new(move |cc| {
            restore_wayland_env(saved_wayland_env);
            Ok(Box::new(app::LazyMediaApp::new(cc)))
        }),
    )
}

/// winit's Wayland backend does not implement file drag-and-drop, so prefer
/// X11 (via XWayland) whenever an X display is available. The Wayland
/// variables are restored once the event loop has chosen its backend so
/// child processes such as the file dialog still see the Wayland session.
fn prefer_x11_for_file_drag_and_drop() -> Option<(OsString, Option<OsString>)> {
    let wayland_display = std::env::var_os("WAYLAND_DISPLAY").filter(|value| !value.is_empty())?;
    let has_x11 = std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty());
    if !has_x11 {
        return None;
    }
    let wayland_socket = std::env::var_os("WAYLAND_SOCKET").filter(|value| !value.is_empty());
    // SAFETY: called at the start of main before any threads are spawned.
    unsafe {
        std::env::remove_var("WAYLAND_DISPLAY");
        std::env::remove_var("WAYLAND_SOCKET");
    }
    Some((wayland_display, wayland_socket))
}

fn restore_wayland_env(saved: Option<(OsString, Option<OsString>)>) {
    let Some((wayland_display, wayland_socket)) = saved else {
        return;
    };
    // SAFETY: the windowing backend is already selected; restoring only
    // affects environment lookups in child processes started later.
    unsafe {
        std::env::set_var("WAYLAND_DISPLAY", wayland_display);
        if let Some(socket) = wayland_socket {
            std::env::set_var("WAYLAND_SOCKET", socket);
        }
    }
}
