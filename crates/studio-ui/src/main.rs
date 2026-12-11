#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod theme;

use eframe::egui;
use std::sync::Arc;

pub const WINDOW_TITLE: &str = "DarkSkull ISO Studio v1.1 — Windows 11 26H2";

const ICON_64_RGBA: &[u8] = include_bytes!("../assets/darkskull_64.rgba");

/// Load the embedded 64x64 RGBA DarkSkull emblem icon for the taskbar and window frame.
fn build_app_icon() -> Arc<egui::IconData> {
    const W: u32 = 64;
    const H: u32 = 64;
    let expected = (W * H * 4) as usize;
    let rgba = if ICON_64_RGBA.len() == expected {
        ICON_64_RGBA.to_vec()
    } else {
        vec![0u8; expected]
    };

    Arc::new(egui::IconData {
        rgba,
        width: W,
        height: H,
    })
}

fn main() -> eframe::Result<()> {
    let viewport = egui::ViewportBuilder::default()
        .with_title(WINDOW_TITLE)
        .with_icon(build_app_icon())
        .with_inner_size([1280.0, 820.0])
        .with_min_inner_size([980.0, 660.0])
        .with_drag_and_drop(true);

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        WINDOW_TITLE,
        options,
        Box::new(|cc| {
            theme::install_windows_fonts(&cc.egui_ctx);
            theme::apply_obsidian_theme(&cc.egui_ctx);
            #[cfg(windows)]
            theme::apply_dark_titlebar_best_effort();
            Ok(Box::new(app::DarkSkullStudioApp::new(cc)))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_icon_is_64x64_rgba() {
        assert_eq!(ICON_64_RGBA.len(), 64 * 64 * 4);
        let icon = build_app_icon();
        assert_eq!(icon.width, 64);
        assert_eq!(icon.height, 64);
        assert_eq!(icon.rgba.len(), 16_384);
        assert_eq!(WINDOW_TITLE, "DarkSkull ISO Studio v1.1 — Windows 11 26H2");
    }
}
