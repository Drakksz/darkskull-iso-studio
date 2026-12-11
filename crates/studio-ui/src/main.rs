#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod theme;

use eframe::egui;
use std::sync::Arc;

pub const WINDOW_TITLE: &str = "DarkSkull ISO Studio";

/// Generate a crisp 64x64 procedural Obsidian + Wine-Red Dark Skull emblem icon for the taskbar/window.
fn build_app_icon() -> Arc<egui::IconData> {
    const W: usize = 64;
    const H: usize = 64;
    let mut rgba = vec![0u8; W * H * 4];

    for y in 0..H {
        for x in 0..W {
            let fx = x as f32 + 0.5 - 32.0;
            let fy = y as f32 + 0.5 - 32.0;
            let r = (fx * fx + fy * fy).sqrt();
            let idx = (y * W + x) * 4;

            // Outer Obsidian rounded disc with Wine-Red rim
            if r <= 29.0 {
                let is_rim = r >= 25.5;
                let is_inner_ring = (r - 16.5).abs() <= 2.2;
                let is_hub = (2.2..=5.5).contains(&r);
                let is_center_hole = r < 2.2;

                let (cr, cg, cb, ca) = if is_center_hole {
                    (9, 9, 14, 255)
                } else if is_rim {
                    (205, 34, 76, 255) // Wine Red bright rim
                } else if is_inner_ring || is_hub {
                    (164, 24, 58, 255) // Wine Red ISO disc rings
                } else if fy < 0.0 && fx > 0.0 && (fx - (-fy)).abs() < 6.0 && r > 7.5 && r < 24.0 {
                    (139, 92, 246, 220) // Spectral Violet specular sheen on disc
                } else {
                    (21, 21, 32, 255) // Obsidian surface
                };
                rgba[idx] = cr;
                rgba[idx + 1] = cg;
                rgba[idx + 2] = cb;
                rgba[idx + 3] = ca;
            }
        }
    }

    Arc::new(egui::IconData {
        rgba,
        width: W as u32,
        height: H as u32,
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
