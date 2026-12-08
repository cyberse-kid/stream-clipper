#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ai;
mod cache;
mod config;
mod media;
mod models;
mod pipeline;
mod ui;

/// Carga el icono de ventana; si falla, la app arranca sin icono.
fn load_icon() -> Option<eframe::egui::IconData> {
    eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")).ok()
}

fn main() -> eframe::Result<()> {
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_inner_size([1000.0, 680.0])
        .with_min_inner_size([800.0, 520.0])
        .with_title("Stream Clipper");
    if let Some(icon) = load_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        glow_options: eframe::egui_glow::GlowConfiguration {
            vsync: true,
            ..Default::default()
        },
        renderer: eframe::Renderer::Glow,
        persist_window: false,
        ..Default::default()
    };
    eframe::run_native(
        "Stream Clipper",
        options,
        Box::new(|cc| Ok(Box::new(ui::StreamClipperApp::new(cc)))),
    )
}
