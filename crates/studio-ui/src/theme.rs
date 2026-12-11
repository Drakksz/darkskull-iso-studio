use egui::{
    pos2, vec2, Color32, CornerRadius, CursorIcon, FontData, FontDefinitions, FontFamily, FontId,
    Frame, Margin, Rect, Response, RichText, Sense, Shape, Stroke, StrokeKind, Style, TextStyle,
    Ui, Visuals,
};
use std::sync::Arc;

/// Uniform Windows 11 Fluent control height so inputs, combo boxes, and buttons align cleanly.
pub const CONTROL_HEIGHT: f32 = 30.0;

/// Windows 11 Fluent Obsidian Dark + Wine Red + Spectral Violet palette.
#[allow(dead_code)]
pub mod palette {
    use egui::Color32;

    // Deep Obsidian surfaces (Win11 Mica / Acrylic-inspired layered depth)
    pub const BG_VOID: Color32 = Color32::from_rgb(9, 9, 14);          // #09090E
    pub const BG_SIDEBAR: Color32 = Color32::from_rgb(15, 15, 22);     // #0F0F16
    pub const BG_SURFACE: Color32 = Color32::from_rgb(21, 21, 32);     // #151520
    pub const BG_ELEVATED: Color32 = Color32::from_rgb(29, 28, 43);    // #1D1C2B
    pub const BG_INPUT: Color32 = Color32::from_rgb(17, 17, 26);       // #11111A
    pub const BG_HOVER: Color32 = Color32::from_rgb(43, 27, 46);       // #2B1B2E
    pub const BG_SELECTED: Color32 = Color32::from_rgb(56, 20, 36);    // #381424

    // Fluent 2 borders
    pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(43, 37, 56);  // #2B2538
    pub const BORDER_STRONG: Color32 = Color32::from_rgb(62, 51, 80);  // #3E3350
    pub const BORDER_WINE_GLOW: Color32 = Color32::from_rgb(138, 30, 64); // #8A1E40

    // Crisp Win11 typography hierarchy
    pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(243, 241, 248);   // #F3F1F8
    pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(168, 162, 188); // #A8A2BC
    pub const TEXT_MUTED: Color32 = Color32::from_rgb(116, 110, 136);     // #746E88

    // Signature Wine Red + Spectral Violet + Semantic Accents
    pub const ACCENT_WINE: Color32 = Color32::from_rgb(164, 24, 58);        // #A4183A
    pub const ACCENT_WINE_BRIGHT: Color32 = Color32::from_rgb(205, 34, 76); // #CD224C
    pub const ACCENT_WINE_DEEP: Color32 = Color32::from_rgb(126, 17, 45);   // #7E112D
    pub const ACCENT_WINE_SOFT: Color32 = Color32::from_rgb(244, 114, 148); // #F47294
    pub const ACCENT_VIOLET: Color32 = Color32::from_rgb(139, 92, 246);     // #8B5CF6
    pub const ACCENT_VIOLET_DEEP: Color32 = Color32::from_rgb(97, 56, 189); // #6138BD
    pub const SUCCESS: Color32 = Color32::from_rgb(16, 185, 129);           // #10B981
    pub const WARNING: Color32 = Color32::from_rgb(245, 158, 11);           // #F59E0B
    pub const DANGER: Color32 = Color32::from_rgb(190, 18, 60);             // #BE123C
    pub const DANGER_BRIGHT: Color32 = Color32::from_rgb(220, 30, 75);      // #DC1E4B
}

pub use palette::*;

/// Load native Windows 11 `Segoe UI` (Proportional) and `Consolas` (Monospace) with safe fallback
/// to egui's built-in fonts if any font file is unavailable.
pub fn install_windows_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    let primary_bytes = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf")
        .ok()
        .or_else(|| std::fs::read(r"C:\Windows\Fonts\segoeuib.ttf").ok());

    if let Some(bytes) = primary_bytes {
        fonts
            .font_data
            .insert("segoe_ui".to_owned(), Arc::new(FontData::from_owned(bytes)));
        if let Some(prop) = fonts.families.get_mut(&FontFamily::Proportional) {
            prop.insert(0, "segoe_ui".to_owned());
        }
    }

    let bold_bytes = std::fs::read(r"C:\Windows\Fonts\seguisb.ttf")
        .ok()
        .or_else(|| std::fs::read(r"C:\Windows\Fonts\segoeuib.ttf").ok());

    if let Some(bytes) = bold_bytes {
        fonts.font_data.insert(
            "segoe_ui_bold".to_owned(),
            Arc::new(FontData::from_owned(bytes)),
        );
        fonts.families.insert(
            FontFamily::Name("SegoeBold".into()),
            vec!["segoe_ui_bold".to_owned()],
        );
    }

    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\consola.ttf") {
        fonts
            .font_data
            .insert("consolas".to_owned(), Arc::new(FontData::from_owned(bytes)));
        if let Some(mono) = fonts.families.get_mut(&FontFamily::Monospace) {
            mono.insert(0, "consolas".to_owned());
        }
    }

    ctx.set_fonts(fonts);
}

/// Apply Windows 11 Fluent Obsidian Dark + Wine Red theme to the egui context.
pub fn apply_obsidian_theme(ctx: &egui::Context) {
    let mut visuals = Visuals::dark();

    visuals.override_text_color = Some(TEXT_PRIMARY);
    visuals.panel_fill = BG_VOID;
    visuals.window_fill = BG_SURFACE;
    visuals.faint_bg_color = BG_INPUT;
    visuals.extreme_bg_color = BG_INPUT;
    visuals.code_bg_color = BG_ELEVATED;

    visuals.window_stroke = Stroke::new(1.0, BORDER_WINE_GLOW);
    visuals.window_corner_radius = CornerRadius::same(8);
    visuals.menu_corner_radius = CornerRadius::same(8);
    visuals.window_shadow = egui::epaint::Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: Color32::from_black_alpha(145),
    };
    visuals.popup_shadow = egui::epaint::Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: Color32::from_black_alpha(125),
    };

    visuals.selection.bg_fill = BG_SELECTED;
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_WINE_BRIGHT);

    visuals.widgets.noninteractive.bg_fill = BG_SURFACE;
    visuals.widgets.noninteractive.weak_bg_fill = BG_SURFACE;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_SECONDARY);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);
    visuals.widgets.noninteractive.expansion = 0.0;

    visuals.widgets.inactive.bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.weak_bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);
    visuals.widgets.inactive.expansion = 0.0;

    visuals.widgets.hovered.bg_fill = BG_HOVER;
    visuals.widgets.hovered.weak_bg_fill = BG_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_WINE_BRIGHT);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);
    visuals.widgets.hovered.expansion = 0.0;

    visuals.widgets.active.bg_fill = ACCENT_WINE;
    visuals.widgets.active.weak_bg_fill = ACCENT_WINE;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_WINE_BRIGHT);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.active.corner_radius = CornerRadius::same(8);
    visuals.widgets.active.expansion = 0.0;

    visuals.widgets.open.bg_fill = BG_SELECTED;
    visuals.widgets.open.weak_bg_fill = BG_SELECTED;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0, ACCENT_WINE_BRIGHT);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.open.corner_radius = CornerRadius::same(8);
    visuals.widgets.open.expansion = 0.0;

    visuals.striped = true;
    visuals.hyperlink_color = ACCENT_WINE_SOFT;

    let mut style = Style {
        visuals,
        ..Default::default()
    };
    style.spacing.item_spacing = vec2(8.0, 6.0);
    style.spacing.button_padding = vec2(12.0, 6.0);
    style.spacing.interact_size = vec2(40.0, CONTROL_HEIGHT);
    style.spacing.combo_height = 240.0;
    style.spacing.scroll.bar_width = 7.0;
    style.spacing.scroll.floating = true;

    style.text_styles.insert(TextStyle::Heading, FontId::proportional(19.0));
    style.text_styles.insert(TextStyle::Body, FontId::proportional(13.5));
    style.text_styles.insert(TextStyle::Button, FontId::proportional(12.5));
    style.text_styles.insert(TextStyle::Small, FontId::proportional(11.5));
    style.text_styles.insert(TextStyle::Monospace, FontId::monospace(12.0));

    ctx.set_style(style);
}

/// Standard Obsidian rounded card container (`CornerRadius::same(8)`).
pub fn card_frame() -> Frame {
    Frame::new()
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(14))
}

/// Highlighted hero card with subtle wine-red glow border.
pub fn hero_card_frame() -> Frame {
    Frame::new()
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0, BORDER_WINE_GLOW))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(14))
}

/// Compact toolbar surface.
pub fn toolbar_frame() -> Frame {
    Frame::new()
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 7))
}

fn paint_top_specular(painter: &egui::Painter, rect: Rect, inset: f32) {
    if rect.width() > inset * 2.0 {
        painter.add(Shape::line_segment(
            [
                pos2(rect.left() + inset, rect.top() + 1.0),
                pos2(rect.right() - inset, rect.top() + 1.0),
            ],
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 20)),
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn styled_button_impl(
    ui: &mut Ui,
    label: &str,
    fill: Color32,
    hover_fill: Color32,
    active_fill: Color32,
    border: Color32,
    text_color: Color32,
    min_width: f32,
) -> Response {
    let enabled = ui.is_enabled();
    let galley = ui.painter().layout_no_wrap(
        label.to_owned(),
        FontId::proportional(12.5),
        Color32::PLACEHOLDER,
    );
    let pad_x = 14.0;
    let width = (galley.size().x + pad_x * 2.0).max(min_width).max(CONTROL_HEIGHT);

    let (rect, mut resp) = ui.allocate_exact_size(vec2(width, CONTROL_HEIGHT), Sense::click());
    if enabled {
        resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    }

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = enabled && resp.hovered();
        let pressed = enabled && resp.is_pointer_button_down_on();

        let bg = if !enabled {
            BG_INPUT
        } else if pressed {
            active_fill
        } else if hovered {
            hover_fill
        } else {
            fill
        };

        let stroke_col = if !enabled {
            BORDER_SUBTLE
        } else if hovered || pressed {
            if border == BORDER_SUBTLE {
                ACCENT_WINE_BRIGHT
            } else {
                border
            }
        } else {
            border
        };

        p.rect_filled(rect, CornerRadius::same(8), bg);
        p.rect_stroke(
            rect,
            CornerRadius::same(8),
            Stroke::new(1.0, stroke_col),
            StrokeKind::Inside,
        );
        if enabled {
            paint_top_specular(p, rect, 7.0);
        }

        let tc = if !enabled {
            TEXT_MUTED
        } else if hovered {
            Color32::WHITE
        } else {
            text_color
        };

        p.galley_with_override_text_color(
            pos2(
                rect.center().x - galley.size().x * 0.5,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            tc,
        );
    }

    resp
}

/// Wine-Red primary accent CTA button (uniform 30px height).
pub fn accent_button(ui: &mut Ui, label: &str) -> Response {
    styled_button_impl(
        ui,
        label,
        ACCENT_WINE,
        ACCENT_WINE_BRIGHT,
        ACCENT_WINE_DEEP,
        ACCENT_WINE_BRIGHT,
        Color32::WHITE,
        96.0,
    )
}

/// Spectral Violet secondary accent CTA button (uniform 30px height).
pub fn violet_button(ui: &mut Ui, label: &str) -> Response {
    styled_button_impl(
        ui,
        label,
        ACCENT_VIOLET_DEEP,
        ACCENT_VIOLET,
        Color32::from_rgb(76, 42, 152),
        ACCENT_VIOLET,
        Color32::WHITE,
        88.0,
    )
}

/// Subtle Obsidian elevated secondary button (uniform 30px height).
pub fn secondary_button(ui: &mut Ui, label: &str) -> Response {
    styled_button_impl(
        ui,
        label,
        BG_ELEVATED,
        BG_HOVER,
        BG_SELECTED,
        BORDER_SUBTLE,
        TEXT_PRIMARY,
        72.0,
    )
}

/// Destructive crimson-wine button (uniform 30px height).
pub fn danger_button(ui: &mut Ui, label: &str) -> Response {
    styled_button_impl(
        ui,
        label,
        DANGER,
        DANGER_BRIGHT,
        ACCENT_WINE_DEEP,
        ACCENT_WINE_SOFT,
        Color32::WHITE,
        84.0,
    )
}

/// Rounded status pill badge with translucent tinted background and crisp border.
pub fn status_pill(ui: &mut Ui, text: &str, color: Color32) {
    let bg = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 26);
    let border = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 100);
    Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(color).size(11.5).strong());
        });
}

/// Section header with a Wine-Red leading accent bar and optional muted subtitle.
pub fn section_header(ui: &mut Ui, title: &str, subtitle: Option<&str>) {
    ui.horizontal(|ui| {
        let (bar_rect, _) = ui.allocate_exact_size(vec2(3.5, 20.0), Sense::hover());
        if ui.is_rect_visible(bar_rect) {
            ui.painter()
                .rect_filled(bar_rect, CornerRadius::same(2), ACCENT_WINE_BRIGHT);
        }
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.label(RichText::new(title).size(15.0).color(TEXT_PRIMARY).strong());
            if let Some(sub) = subtitle {
                ui.label(RichText::new(sub).size(11.5).color(TEXT_MUTED));
            }
        });
    });
    ui.add_space(4.0);
}

/// Sidebar navigation button with left Wine-Red active indicator and optional pill tag.
pub fn sidebar_nav_item(
    ui: &mut Ui,
    label: &str,
    tag: Option<&str>,
    selected: bool,
) -> Response {
    let width = ui.available_width();
    let height = 34.0;
    let (rect, mut resp) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    resp = resp.on_hover_cursor(CursorIcon::PointingHand);

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = resp.hovered();

        let bg = if selected {
            BG_SELECTED
        } else if hovered {
            BG_HOVER
        } else {
            Color32::TRANSPARENT
        };

        let stroke = if selected {
            Stroke::new(1.0, BORDER_WINE_GLOW)
        } else if hovered {
            Stroke::new(1.0, BORDER_SUBTLE)
        } else {
            Stroke::NONE
        };

        p.rect_filled(rect, CornerRadius::same(8), bg);
        if stroke != Stroke::NONE {
            p.rect_stroke(rect, CornerRadius::same(8), stroke, StrokeKind::Inside);
        }

        if selected {
            let pill = Rect::from_min_size(
                pos2(rect.left() + 3.0, rect.top() + 7.0),
                vec2(3.0, rect.height() - 14.0),
            );
            p.rect_filled(pill, CornerRadius::same(2), ACCENT_WINE_BRIGHT);
        }

        let text_col = if selected {
            Color32::WHITE
        } else if hovered {
            TEXT_PRIMARY
        } else {
            TEXT_SECONDARY
        };

        let label_galley = p.layout_no_wrap(
            label.to_owned(),
            FontId::proportional(13.0),
            text_col,
        );
        p.galley(
            pos2(
                rect.left() + 14.0,
                rect.center().y - label_galley.size().y * 0.5,
            ),
            label_galley,
            text_col,
        );

        if let Some(tag_text) = tag {
            let tag_galley = p.layout_no_wrap(
                tag_text.to_owned(),
                FontId::proportional(10.0),
                if selected { ACCENT_WINE_SOFT } else { TEXT_MUTED },
            );
            let tw = tag_galley.size().x + 10.0;
            let th = 17.0;
            let tag_rect = Rect::from_min_size(
                pos2(rect.right() - tw - 8.0, rect.center().y - th * 0.5),
                vec2(tw, th),
            );
            p.rect_filled(
                tag_rect,
                CornerRadius::same(9),
                if selected {
                    Color32::from_rgba_unmultiplied(205, 34, 76, 48)
                } else {
                    BG_ELEVATED
                },
            );
            p.galley(
                pos2(
                    tag_rect.center().x - tag_galley.size().x * 0.5,
                    tag_rect.center().y - tag_galley.size().y * 0.5,
                ),
                tag_galley,
                if selected { ACCENT_WINE_SOFT } else { TEXT_MUTED },
            );
        }
    }

    resp
}

/// Crisp Fluent progress bar with Wine/Semantic fill and optional centered overlay caption.
pub fn progress_bar(ui: &mut Ui, fraction: f32, fill: Color32, caption: Option<&str>) {
    let clamped = fraction.clamp(0.0, 1.0);
    let width = ui.available_width().max(40.0);
    let height = if caption.is_some() { 18.0 } else { 10.0 };
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(6), BG_INPUT);
        p.rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0, BORDER_SUBTLE),
            StrokeKind::Inside,
        );

        if clamped > 0.002 {
            let fill_w = (rect.width() * clamped).max(8.0).min(rect.width());
            let fill_rect = Rect::from_min_size(rect.min, vec2(fill_w, rect.height()));
            p.rect_filled(fill_rect, CornerRadius::same(6), fill);
            paint_top_specular(p, fill_rect, 4.0);
        }

        if let Some(txt) = caption {
            let galley = p.layout_no_wrap(txt.to_owned(), FontId::proportional(11.0), TEXT_PRIMARY);
            p.galley(
                pos2(
                    rect.center().x - galley.size().x * 0.5,
                    rect.center().y - galley.size().y * 0.5,
                ),
                galley,
                TEXT_PRIMARY,
            );
        }
    }
}

/// Best-effort Windows 11 native DWM dark titlebar & Wine-Red window border styling.
/// Never panics if called before window creation or on unsupported Windows builds.
#[cfg(windows)]
pub fn apply_dark_titlebar_best_effort() {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, GetForegroundWindow};

    let wide: Vec<u16> = OsStr::new("DarkSkull ISO Studio")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let hwnd: HWND = unsafe {
        let found = FindWindowW(std::ptr::null(), wide.as_ptr());
        if !found.is_null() {
            found
        } else {
            GetForegroundWindow()
        }
    };

    if hwnd.is_null() {
        return;
    }

    let dark: i32 = 1;
    let round_corners: i32 = 2; // DWMWCP_ROUND
    let caption_obsidian: u32 = 0x0016_0F0F; // COLORREF 0x00BBGGRR -> #0F0F16
    let border_wine: u32 = 0x0040_1E8A; // COLORREF 0x00BBGGRR -> #8A1E40

    unsafe {
        let hr = DwmSetWindowAttribute(
            hwnd,
            20, // DWMWA_USE_IMMERSIVE_DARK_MODE
            &dark as *const i32 as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        if hr != 0 {
            let _ = DwmSetWindowAttribute(
                hwnd,
                19,
                &dark as *const i32 as *const _,
                std::mem::size_of::<i32>() as u32,
            );
        }
        let _ = DwmSetWindowAttribute(
            hwnd,
            33, // DWMWA_WINDOW_CORNER_PREFERENCE
            &round_corners as *const i32 as *const _,
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            35, // DWMWA_CAPTION_COLOR
            &caption_obsidian as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            34, // DWMWA_BORDER_COLOR
            &border_wine as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_matches_obsidian_wine_spec() {
        assert_eq!(BG_VOID, Color32::from_rgb(9, 9, 14));
        assert_eq!(BG_SIDEBAR, Color32::from_rgb(15, 15, 22));
        assert_eq!(BG_SURFACE, Color32::from_rgb(21, 21, 32));
        assert_eq!(ACCENT_WINE, Color32::from_rgb(164, 24, 58));
        assert_eq!(ACCENT_WINE_BRIGHT, Color32::from_rgb(205, 34, 76));
        assert_eq!(ACCENT_VIOLET, Color32::from_rgb(139, 92, 246));
        assert_eq!(CONTROL_HEIGHT, 30.0);
    }

    #[test]
    fn fonts_and_theme_initialize_without_panic() {
        let ctx = egui::Context::default();
        install_windows_fonts(&ctx);
        apply_obsidian_theme(&ctx);
        assert_eq!(ctx.style().visuals.panel_fill, BG_VOID);
        assert_eq!(ctx.style().visuals.selection.bg_fill, BG_SELECTED);
    }
}
